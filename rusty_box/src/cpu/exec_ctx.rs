//! The machine state one CPU needs while it executes, held as borrows.
//!
//! The CPU and memory are borrowed from disjoint fields of their owner.
//! PC execution additionally borrows its hardware through `Hardware::Pc`;
//! CPU-only execution needs no device bus or PC clock. Neither profile stores
//! self-referential pointers on the CPU. The assembly choke point checks
//! backing identity and residency for both profiles before any cached offset
//! can be consumed.
//!
//! It `Deref`s to the CPU, so code written against `&mut BxCpuC` keeps reading
//! `self.rip()`, `self.get_gpr32(..)` and the rest verbatim; only the bus
//! accessors resolve to this type instead.
//!
//! Two hazards come with that `Deref`. A `BxCpuC` method named after a field
//! here (`memory`, `hardware`) would be silently shadowed, so those
//! names are reserved; and `Self::CONST` inside an `impl ExecCtx` block does
//! NOT reach the CPU's associated constants — `Deref` forwards methods, not
//! `Self` — so those are spelled `BxCpuC::<T>::CONST`.

use core::ops::{Deref, DerefMut};

use super::cpu::BxCpuC;
use super::instrumentation::Instrumentation;
use crate::emulator::PcIo;
use crate::iodev::BxDevicesC;
use crate::iodev::devices::DeviceManager;
use crate::memory::BxMemC;
use crate::memory::direct::DirectOffset;
use crate::memory::execution::ExecutionMemory;
#[cfg(test)]
use crate::memory::flat::FlatMemory;
use crate::memory::mapped::{LoanBacking, MemoryLoan};
use crate::pc_system::BxPcSystemC;

/// One CPU plus the machine it is executing against.
///
/// Keep the CPU and primary bases in short-displacement fields for scalar
/// accesses. The size of an optional backing must not move these fields.
#[repr(C)]
pub(crate) struct ExecCtx<'a, T: Instrumentation> {
    cpu: &'a mut BxCpuC<T>,
    /// Guest RAM as one host slice, or null when it is split or only partly
    /// resident. Untagged data TLB offsets are measured from this base.
    pub(crate) mem_host_base: *mut u8,
    pub(crate) mem_host_len: usize,
    /// The whole memory allocation — guest RAM, ROM and the bogus page. The
    /// VMCB and untagged instruction cache coordinates measure from here,
    /// because fetch also runs out of ROM and out of relocated blocks. This
    /// base is null for independently backed loans.
    pub(crate) mem_alloc_base: *mut u8,
    /// Guest memory. Disjoint from `cpu`, so both can be held at once — the
    /// property the raw `mem_bus` pointer existed to fake.
    pub(crate) memory: ExecutionMemory<'a>,
    pub(crate) hardware: Hardware<'a>,
    pub(super) pending_scalar_io: Option<super::memory_session::scalar_io::PendingScalarIo>,
    pub(super) external_scalar: Option<super::memory_session::ExternalScalar>,
}

/// PC-only services, borrowed separately from the processor and memory.
/// This is an internal migration seam, not a cross-ISA environment API.
pub(crate) enum Hardware<'a> {
    Pc {
        devices: &'a mut BxDevicesC,
        device_manager: &'a mut DeviceManager,
        pc_system: &'a mut BxPcSystemC,
    },
    CpuOnly,
}

/// Named disjoint projection used by translation, fetch and SMC handling.
pub(crate) struct CpuMemory<'a, 'mem, T: Instrumentation> {
    pub(crate) cpu: &'a mut BxCpuC<T>,
    pub(crate) memory: &'a mut ExecutionMemory<'mem>,
}

impl<'a, T: Instrumentation> ExecCtx<'a, T> {
    /// Borrow a CPU together with the machine it runs against.
    ///
    /// Both allocation bases are measured here, from this context's own
    /// `memory`, and they are measured together: the data TLB counts from the
    /// identity guest-RAM base and the instruction TLB from the allocation
    /// base, so a cached offset resolved against a base that was never taken
    /// is a wild pointer. Deriving them at assembly rather than storing them
    /// on the CPU is what makes a stale base unrepresentable — there is no
    /// window in which a context holds bases from a different memory. The
    /// offsets the CPU caches are the other half: they are checked here too,
    /// against the allocation they were filled from, and dropped when this
    /// memory is not it ([`BxCpuC::adopt_backing`]).
    ///
    /// The machine parts arrive as one [`PcIo`] because they are one loan: what
    /// this pairs with a processor is the same group an execution engine that
    /// runs the guest on hardware borrows, and the two must not be able to
    /// disagree about what it contains.
    #[inline]
    pub(crate) fn new(cpu: &'a mut BxCpuC<T>, io: PcIo<'a>) -> Self {
        let PcIo {
            memory,
            devices,
            device_manager,
            pc_system,
            ..
        } = io;
        let a20 = cpu.a20_routing();
        Self::assemble::<false>(
            cpu,
            ExecutionMemory::Pc(memory, a20),
            Hardware::Pc {
                devices,
                device_manager,
                pc_system,
            },
        )
    }

    /// Execute against memory alone. No devices, timer wheel or PC are built.
    ///
    /// Kept crate-private until an externally implementable memory contract is
    /// proven. The supplied memory retains its existing Bochs physical-map
    /// semantics, including legacy holes; this is not yet a flat address space.
    pub(crate) fn cpu_only(cpu: &'a mut BxCpuC<T>, memory: &'a mut BxMemC) -> super::Result<Self> {
        // Physical helper reads currently have infallible return types. Do not
        // let their fallback values disguise an unserviceable device access.
        if !memory.mmio.is_empty() {
            return Err(super::CpuError::UnsupportedCpuOperation {
                operation: "CPU-only execution with PC MMIO mappings",
            });
        }
        cpu.slice_clock = super::cpu::SliceClock::Detached;
        let a20 = cpu.a20_routing();
        Ok(Self::assemble::<false>(
            cpu,
            ExecutionMemory::Pc(memory, a20),
            Hardware::CpuOnly,
        ))
    }

    /// One exclusive flat-memory session, warm across multiple run calls.
    /// Every bind revalidates caches, including same-address backing reuse.
    #[cfg(test)]
    pub(crate) fn flat(cpu: &'a mut BxCpuC<T>, memory: &'a mut FlatMemory<'_>) -> Self {
        Self::borrowed(cpu, memory.loan())
    }

    pub(super) fn borrowed(cpu: &'a mut BxCpuC<T>, memory: MemoryLoan<'a>) -> Self {
        cpu.slice_clock = super::cpu::SliceClock::Detached;
        let memory = match memory.0 {
            LoanBacking::Arena(mem) => ExecutionMemory::Borrowed(mem),
            LoanBacking::Direct(mem) => ExecutionMemory::Direct(mem),
        };
        let ctx = Self::assemble::<false>(cpu, memory, Hardware::CpuOnly);
        ctx.cpu.smc_seq_seen = ctx.memory.smc_seq_next();
        ctx
    }

    /// Reborrow the private CPU and fixed dense allocation of a CpuEmulator.
    /// The owner keeps the code-write queue alive across these short loans.
    #[cfg(feature = "alloc")]
    pub(super) fn owned_flat(
        cpu: &'a mut BxCpuC<T>,
        memory: crate::memory::flat::FlatParts<'a>,
    ) -> Self {
        cpu.slice_clock = super::cpu::SliceClock::Detached;
        Self::assemble::<true>(cpu, ExecutionMemory::Borrowed(memory), Hardware::CpuOnly)
    }

    /// R3/R5: both profiles adopt backing and residency through this one door.
    fn assemble<const REUSE_DENSE: bool>(
        cpu: &'a mut BxCpuC<T>,
        mut memory: ExecutionMemory<'a>,
        hardware: Hardware<'a>,
    ) -> Self {
        let (mem_host_base, mem_host_len, mem_alloc_base, alloc_len) = match &mut memory {
            ExecutionMemory::Pc(mem, _) => {
                let (ram_base, ram_len) = mem.identity_guest_base();
                let (alloc_base, alloc_len) = mem.allocation_span();
                (ram_base, ram_len, alloc_base, alloc_len)
            }
            ExecutionMemory::Borrowed(mem) => {
                // Both coordinate types name this one arena. Derive one base
                // from the exclusive backing loan and share it between them.
                let base = mem.bytes.as_mut_ptr();
                let len = mem.bytes.len();
                (base, len, base, len)
            }
            ExecutionMemory::Direct(_) => (core::ptr::null_mut(), 0, core::ptr::null_mut(), 0),
        };
        cpu.adopt_backing(
            match &memory {
                ExecutionMemory::Direct(_) => {
                    super::cpu::CacheBacking::flat(mem_alloc_base, alloc_len)
                }
                ExecutionMemory::Borrowed(_) if !REUSE_DENSE => {
                    super::cpu::CacheBacking::flat(mem_alloc_base, alloc_len)
                }
                _ => super::cpu::CacheBacking::of(mem_alloc_base, alloc_len),
            },
            memory.swap_epoch(),
            memory.a20_mask(),
        );
        Self {
            cpu,
            memory,
            hardware,
            mem_host_base,
            mem_host_len,
            mem_alloc_base,
            pending_scalar_io: None,
            external_scalar: None,
        }
    }

    pub(super) fn registers(&mut self) -> super::registers::Registers<'_, T> {
        super::registers::Registers::with_pending(self.cpu, &mut self.pending_scalar_io)
    }

    /// A composed endpoint is only reachable through the software PC's
    /// registered MMIO route. Lend the selected device, RAM and interrupt
    /// fabric separately. No device or subscriber can borrow this context.
    #[cold]
    pub(super) fn write_composed_mmio(
        &mut self,
        address: crate::config::BxPhyAddress,
        len: usize,
        value: u64,
    ) {
        use crate::emulator::hardware::{
            ExecutionRequest, MmioSubscriberError, MmioWrite, PcDma, PcInterrupt, WindowOffset,
        };

        let (ExecutionMemory::Pc(memory, _), Hardware::Pc { device_manager, .. }) =
            (&mut self.memory, &mut self.hardware)
        else {
            unreachable!("composed MMIO is attached only to a software PC");
        };
        let Some((attached, exclusions)) = self.cpu.mmio.composed_at(address) else {
            unreachable!("the MMIO registry is unchanged since the write selected this route");
        };
        let offset = address - exclusions.start;
        let mut dma = PcDma {
            memory,
            exclusions,
            lapic: &self.cpu.lapic,
            wrote: false,
        };
        let mut irq = PcInterrupt {
            irq: &mut device_manager.irq,
            routes: attached.irqs,
            driven: false,
        };
        let access = MmioWrite {
            offset: WindowOffset(offset),
            len,
            value,
        };
        let result = attached.device.endpoint().write(access, &mut dma, &mut irq);

        // The machine already collects honored hook stops after each slice.
        // Mark this request before yielding so it survives a scheduler exit
        // that bypasses the next outer interpreter-loop stop check.
        let stop = match result {
            Ok(request) => request == ExecutionRequest::Stop,
            Err(source) => {
                device_manager
                    .mmio_subscriber_error
                    .get_or_insert(MmioSubscriberError { address, source });
                true
            }
        };
        self.cpu.instrumentation.stop_honored |= stop;
        if dma.wrote || irq.driven || stop {
            self.cpu.request_scheduler_boundary();
        }
    }

    /// The instruction-fetch window as bytes.
    ///
    /// The returned lifetime is deliberately not tied to `&self`. The bytes
    /// live in the memory allocation, not in the CPU, and their validity rests
    /// on the window being set and on the residency epoch not having moved —
    /// not on any borrow of this context. Tying it to `&self` would forbid the
    /// fetch paths from touching `self.i_cache` while holding the window,
    /// which is exactly what they must do.
    #[inline(always)]
    pub(super) fn fetch_window_bytes<'w>(&self) -> Option<&'w [u8]> {
        self.eip_fetch_window.map(|w| {
            let ptr = if let Some(offset) = DirectOffset::decode(w.start) {
                self.memory.fetch_ptr(offset)
            } else {
                self.mem_alloc_base.wrapping_add(w.start)
            };
            // SAFETY: the window is only ever set from a live directly-mapped
            // span, and `revalidate_allocation_caches` retires it whenever the
            // residency epoch moves. Direct loans also discard it on every
            // bind, and their coordinate resolves within the same slice.
            unsafe { core::slice::from_raw_parts(ptr, w.len) }
        })
    }

    /// Resolve a current DTLB entry directly against its original backing.
    #[inline(always)]
    pub(super) fn cached_ram_ptr(&mut self, page: Option<super::tlb::RamPage>) -> *mut u8 {
        let base = self.mem_host_base;
        if base.is_null() {
            self.region_ram_ptr(page)
        } else {
            super::tlb::host_page_ptr(base, page)
        }
    }

    #[cold]
    #[inline(never)]
    fn region_ram_ptr(&mut self, page: Option<super::tlb::RamPage>) -> *mut u8 {
        let Some(offset) = page.and_then(|page| DirectOffset::decode(page.ram_offset())) else {
            unreachable!("a cached RAM page without a primary base must name a direct region");
        };
        self.memory.ram_ptr(offset)
    }

    /// CPU and memory are disjoint in both profiles. No PC borrow is needed.
    #[inline]
    pub(crate) fn cpu_memory(&mut self) -> CpuMemory<'_, 'a, T> {
        CpuMemory {
            cpu: self.cpu,
            memory: &mut self.memory,
        }
    }

    /// The named projection for a PC dispatch; absent in CPU-only execution.
    #[inline]
    pub(crate) fn cpu_with_io(&mut self) -> Option<CpuWithIo<'_, T>> {
        match &mut self.hardware {
            Hardware::Pc {
                devices,
                device_manager,
                pc_system,
            } => match &mut self.memory {
                ExecutionMemory::Pc(memory, _) => Some(CpuWithIo {
                    cpu: self.cpu,
                    io: PcIo::new(memory, devices, device_manager, pc_system),
                }),
                ExecutionMemory::Borrowed(_) | ExecutionMemory::Direct(_) => None,
            },
            Hardware::CpuOnly => None,
        }
    }

    #[inline]
    pub(super) fn platform_ticks(&self) -> u64 {
        match &self.hardware {
            Hardware::Pc { pc_system, .. } => pc_system.time_ticks(),
            Hardware::CpuOnly => self.cpu.cpu_local_ticks(),
        }
    }

    /// Bochs event.cc's DMA hold path. There is no DMA controller in CPU-only.
    pub(super) fn acknowledge_dma_hold(&mut self) {
        if let Hardware::Pc {
            device_manager,
            pc_system,
            ..
        } = &mut self.hardware
        {
            if let ExecutionMemory::Pc(memory, _) = &mut self.memory {
                device_manager.acknowledge_dma(memory);
            }
            if let Some(level) = device_manager.dma.take_hrq_request() {
                pc_system.set_hrq(level);
            }
        }
    }

    pub(super) fn legacy_intr_asserted(&self) -> bool {
        match &self.hardware {
            Hardware::Pc { device_manager, .. } => device_manager.irq.int_pin_asserted(),
            Hardware::CpuOnly => false,
        }
    }

    pub(super) fn acknowledge_legacy_intr(&mut self) -> Option<u8> {
        match &mut self.hardware {
            Hardware::Pc { device_manager, .. } if device_manager.irq.int_pin_asserted() => {
                Some(device_manager.irq.acknowledge())
            }
            Hardware::Pc { .. } | Hardware::CpuOnly => None,
        }
    }

    pub(super) fn reconcile_legacy_intr(&mut self) {
        if let Hardware::Pc { device_manager, .. } = &mut self.hardware {
            device_manager.irq.pic_mut().reconcile_deasserted_intr();
        }
    }

    #[cfg(test)]
    pub(crate) fn test_pc_system(&mut self) -> &mut BxPcSystemC {
        match &mut self.hardware {
            Hardware::Pc { pc_system, .. } => pc_system,
            Hardware::CpuOnly => panic!("test requires PC services"),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_devices(&mut self) -> &mut BxDevicesC {
        match &mut self.hardware {
            Hardware::Pc { devices, .. } => devices,
            Hardware::CpuOnly => panic!("test requires PC services"),
        }
    }
}

/// A processor beside the machine parts it runs against, both borrowed from
/// one execution context.
pub(crate) struct CpuWithIo<'a, T: Instrumentation> {
    pub(crate) cpu: &'a mut BxCpuC<T>,
    pub(crate) io: PcIo<'a>,
}

/// Machine parts for tests that drive instructions directly.
///
/// The dispatcher lives on [`ExecCtx`], so a test can no longer execute an
/// instruction against a bare `BxCpuC`. This owns the smallest machine that
/// satisfies the context and hands one out on demand — `ctx()` borrows from
/// `self`, which is why the parts must live in the caller's frame rather than
/// being returned alongside the context.
///
/// The CPU is still built exactly as these tests built it, so per-test model
/// selection and reset state are unchanged; only the surrounding bus is new.
#[cfg(all(test, feature = "alloc"))]
pub(crate) struct TestMachine {
    cpu: alloc::boxed::Box<BxCpuC<()>>,
    memory: BxMemC,
    /// `devices` (~332 KiB) and `device_manager` (~788 KiB) are boxed so the
    /// struct stays small and, more importantly, so building one never has
    /// their sizes live in the frame at once. Together they take a machine
    /// to ~1.4 MiB, which overflows a default test thread stack as soon as a
    /// test builds one per loop iteration. Test-only; off every execution
    /// path.
    devices: alloc::boxed::Box<BxDevicesC>,
    device_manager: alloc::boxed::Box<DeviceManager>,
    pc_system: BxPcSystemC,
}

#[cfg(all(test, feature = "alloc"))]
impl TestMachine {
    /// A machine whose CPU uses the default model.
    pub(crate) fn new() -> Self {
        Self::from_cpu(super::builder::BxCpuBuilder::new().build().unwrap())
    }

    /// A machine whose CPU uses `model`, matching `BxCpuBuilder::new_with_model`.
    pub(crate) fn with_model(model: super::CpuModel) -> Self {
        Self::from_cpu(
            super::builder::BxCpuBuilder::new_with_model(model)
                .build()
                .unwrap(),
        )
    }

    fn from_cpu(cpu: alloc::boxed::Box<BxCpuC<()>>) -> Self {
        const MIB: usize = 1024 * 1024;
        let memory = BxMemC::new(
            crate::memory::BxMemoryStubC::create_and_init(MIB, MIB, 4096).unwrap(),
            false,
        );
        Self::from_parts(cpu, memory)
    }

    /// A machine over caller-supplied memory, for tests that need a specific
    /// size, backing contents, or A20 setting.
    pub(crate) fn from_parts(cpu: alloc::boxed::Box<BxCpuC<()>>, memory: BxMemC) -> Self {
        Self {
            cpu,
            memory,
            devices: alloc::boxed::Box::new(BxDevicesC::new()),
            device_manager: alloc::boxed::Box::new(DeviceManager::new()),
            pc_system: BxPcSystemC::new(),
        }
    }

    /// Borrow the machine as an execution context.
    ///
    /// The A20 mask is taken here for the same reason `cpu_loop_n_impl` takes
    /// it at slice entry: it is CPU-side state mirroring a chipset line, and a
    /// test context that skipped it would mask guest addresses differently
    /// from a real slice.
    pub(crate) fn ctx(&mut self) -> ExecCtx<'_, ()> {
        self.cpu.a20_mask = self.memory.a20_mask();
        ExecCtx::new(
            &mut self.cpu,
            PcIo::new(
                &mut self.memory,
                &mut self.devices,
                &mut self.device_manager,
                &mut self.pc_system,
            ),
        )
    }

    /// The machine's memory, for a test that prepares or inspects it outside
    /// an execution context.
    pub(crate) fn memory_mut(&mut self) -> &mut BxMemC {
        &mut self.memory
    }

    /// The machine's PC system, for a test that arms timers or advances the
    /// clock before taking a context.
    pub(crate) fn pc_system_mut(&mut self) -> &mut BxPcSystemC {
        &mut self.pc_system
    }
}

/// Run `f` against a context built over a caller-supplied CPU and memory.
///
/// For tests that prepare their own guest memory — page tables, specific
/// contents — and so cannot use [`TestMachine`]'s. The device bus and PC system
/// are supplied here because the context requires them, not because these tests
/// use them.
#[cfg(all(test, feature = "alloc"))]
pub(crate) fn exec_with<T: Instrumentation, R>(
    cpu: &mut BxCpuC<T>,
    memory: &mut BxMemC,
    f: impl FnOnce(&mut ExecCtx<'_, T>) -> R,
) -> R {
    // Boxed for the same reason `TestMachine` boxes them: together they are
    // over a megabyte, too much to place in a test's frame.
    let mut devices = alloc::boxed::Box::new(BxDevicesC::new());
    let mut device_manager = alloc::boxed::Box::new(DeviceManager::new());
    let mut pc_system = BxPcSystemC::new();
    let mut ctx = ExecCtx::new(
        cpu,
        PcIo::new(memory, &mut devices, &mut device_manager, &mut pc_system),
    );
    f(&mut ctx)
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use crate::config::A20Mask;
    use crate::emulator::{Emulator, EmulatorConfig};

    /// `Emulator` is several MiB; tests need an explicit stack.
    const TEST_STACK_SIZE: usize = 64 * 1024 * 1024;

    #[test]
    fn one_borrow_of_the_machine_yields_cpu_and_bus_at_once() {
        // The claim under test is not that this returns the right values, but
        // that it COMPILES while holding all of them: CPU, memory, devices and
        // PC system live simultaneously out of one `&mut Emulator`. That is
        // exactly what the stored raw pointers fake today, and it is the thing
        // that has to be true before the bus fields can leave `BxCpuC`.
        std::thread::Builder::new()
            .stack_size(TEST_STACK_SIZE)
            .spawn(|| {
                let mut emu = Emulator::new(EmulatorConfig::default()).unwrap();
                let mut ctx = emu.exec_ctx(0);

                // Reached through `Deref`, so every existing `self.<cpu thing>`
                // in a handler body keeps working unchanged.
                let rip = ctx.rip();

                // Memory and the device bus are reachable in the same scope,
                // with no pointer stored on the CPU and nothing wired first.
                ctx.memory.pc_mut().unwrap().set_a20_mask(A20Mask::OPEN);
                let _ = ctx.test_pc_system().get_enable_a20();

                // Assembling the context is what takes the allocation bases —
                // no separate install step can be forgotten.
                assert!(!ctx.mem_alloc_base.is_null());

                // All four at once, the CPU and memory both mutable. A handler
                // that translates an address and then touches the bytes needs
                // exactly this, and it is the combination the raw wiring
                // existed to fake.
                let super::CpuMemory { cpu, memory } = ctx.cpu_memory();
                memory.pc_mut().unwrap().set_a20_mask(A20Mask::OPEN);
                assert_eq!(cpu.rip(), rip, "deref must reach the same cpu");
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// A processor's fetch window is an offset into the memory it was filled
    /// from, and `fetch_window_bytes` resolves it against whatever memory the
    /// context holds. Assembled with any other memory, the context must start
    /// without it: from a larger machine, the offset indexes past a smaller
    /// one's end. The test only assembles the second context and inspects it,
    /// so it never reads through a stale window even when the check is missing.
    #[test]
    fn a_processor_assembled_with_other_memory_keeps_no_fetch_window_into_the_first() {
        use crate::cpu::builder::BxCpuBuilder;
        use crate::cpu::decoder::BxSegregs;
        use crate::memory::{BxMemC, BxMemoryStubC};

        const MIB: usize = 1024 * 1024;
        let memory = || {
            BxMemC::new(
                BxMemoryStubC::create_and_init(MIB, MIB, 4096).unwrap(),
                false,
            )
        };
        let mut cpu = BxCpuBuilder::new().build().unwrap();
        cpu.reset(crate::cpu::ResetReason::Hardware);
        let mut first = memory();
        let mut second = memory();

        super::exec_with(&mut cpu, &mut first, |ctx| {
            // The reset vector sits in the ROM window, which an empty stub
            // cannot fetch from directly; code in RAM can.
            ctx.load_seg_reg_real_mode(BxSegregs::Cs, 0);
            ctx.set_rip(0x2000);
            ctx.prefetch().unwrap();
        });
        assert!(
            cpu.eip_fetch_window.is_some(),
            "premise: the prefetch set a fetch window in the first memory"
        );

        super::exec_with(&mut cpu, &mut second, |ctx| {
            assert!(
                ctx.eip_fetch_window.is_none(),
                "a fetch window into the first memory survived into a context over the second"
            );
        });
    }
}

impl<T: Instrumentation> Deref for ExecCtx<'_, T> {
    type Target = BxCpuC<T>;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        self.cpu
    }
}

impl<T: Instrumentation> DerefMut for ExecCtx<'_, T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.cpu
    }
}
