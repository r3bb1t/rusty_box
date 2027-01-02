use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};

#[cfg(feature = "alloc")]
use super::X86CpuState;
use super::wire::Wire;
use super::{
    PcProcessor, PcStateFault, PcStateResult, check_subsection, read_subsection, write_subsection,
};
pub use crate::cpu::apic::{LocalApicRegister, LocalApicRestoreFault};
#[cfg(feature = "alloc")]
use crate::cpu::cpu::{BxCpuC, CpuActivityState};

const EXCEPTION_INDEX: &[u8] = b"cpu_common/exception_index";
const CRASH_OCCURRED: &[u8] = b"cpu_common/crash_occurred";
const APIC_SIPI: &[u8] = b"apic_sipi";

// QEMU 11.2 `include/exec/cpu-interrupt.h` and `target/i386/cpu.h`.
#[cfg(feature = "alloc")]
mod execution {
    pub(super) const HARD: u32 = 0x0002;
    pub(super) const POLL: u32 = 0x0010;
    pub(super) const SMI: u32 = 0x0040;
    pub(super) const NMI: u32 = 0x0200;
    pub(super) const INIT: u32 = 0x0400;
    pub(super) const SIPI: u32 = 0x0800;
    pub(super) const INTERNAL: u32 = 0x0001 | 0x0004 | POLL;
    pub(super) const HF_INHIBIT_IRQ: u32 = 1 << 3;
    pub(super) const HF_SMM_OR_NESTED_GUEST: u32 = (1 << 19) | (1 << 21);
    pub(super) const HF2_GIF: u32 = 1 << 0;
    pub(super) const HF2_NMI: u32 = 1 << 2;
    pub(super) const HF2_VGIF: u32 = 1 << 8;
    pub(super) const A20_CLOSED: i32 = !(1 << 20);
}

/// Clock offsets carried by QEMU's `timer` v2 record (`system/cpu-timers.c`).
#[derive(Debug, PartialEq, Eq)]
pub struct TimerState {
    pub cpu_ticks_offset: i64,
    pub virtual_clock_offset: i64,
}

impl Wire for TimerState {
    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> StreamResult<R::Error, Self> {
        let cpu_ticks_offset = i64::read(source)?;
        let mut unused = [0; 8];
        source.read_bytes(&mut unused)?;
        Ok(Self {
            cpu_ticks_offset,
            virtual_clock_offset: i64::read(source)?,
        })
    }

    fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.cpu_ticks_offset.write(target)?;
        target.write_bytes(&[0; 8])?;
        self.virtual_clock_offset.write(target)
    }
}

impl TimerState {
    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.write(target)
    }
}

/// Generic execution state (`hw/core/cpu-system.c`, `cpu_common` v1).
#[derive(Debug, PartialEq, Eq)]
pub struct CpuCommonState {
    pub halted: u32,
    pub interrupt_request: u32,
    pub exception_index: Option<i32>,
    pub crash_occurred: Option<bool>,
}

/// Processor, interrupt controller and clock records from one PC boundary.
#[cfg(feature = "alloc")]
#[derive(Debug)]
pub struct PcProcessorCapture {
    pub cpu: X86CpuState,
    pub common: CpuCommonState,
    pub local_apic: LocalApicState,
    pub timers: TimerState,
}

#[cfg(feature = "alloc")]
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PcProcessorCaptureFault {
    #[error(transparent)]
    Runtime(#[from] PcCpuRuntimeFault),
    #[error(transparent)]
    Registers(#[from] super::RegisterImageFault),
    #[error(transparent)]
    LocalApic(#[from] LocalApicRestoreFault),
    #[error("the machine has no restored QEMU virtual-clock origin")]
    ClockOrigin,
    #[error("the virtual clock or TSC base is outside QEMU's signed timer range")]
    ClockRange,
    #[error("the machine has pending work at its execution boundary")]
    BoundaryPending,
    #[error("the processor owes a debug trap at its execution boundary")]
    DebugTrap,
    #[error("the processor is in unsupported activity {0:?}")]
    Activity(CpuActivityState),
    #[error("the processor has events outside the QEMU capture profile: {0:#x}")]
    PendingEvents(u32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PcCpuRuntimeFault {
    #[error("the destination processor does not match the QEMU 11.2 qemu64 profile")]
    NativeProfile,
    #[error("an application processor has an unexpected A20 address mask: {mask:#x}")]
    ApplicationA20Mask { mask: i32 },
    #[error("the saved A20 address mask is invalid: {mask:#x}")]
    A20Mask { mask: i32 },
    #[error("the saved HALT state is invalid: {halted}")]
    HaltState { halted: u32 },
    #[error("the saved processor is running while its LAPIC waits for a startup IPI")]
    RunningWhileWaitingForSipi,
    #[error("an interrupt can wake the saved processor before its startup IPI")]
    InterruptBeforeSipi,
    #[error("the saved processor has a pending INIT outside the supported startup state")]
    InitOutsideStartup,
    #[error("the saved processor has a pending exception {vector}")]
    Exception { vector: i32 },
    #[error("the saved processor has crashed")]
    Crashed,
    #[error("the saved processor has interrupt requests outside the supported profile: {bits:#x}")]
    InterruptRequest { bits: u32 },
    #[error("the saved CPU interrupt level disagrees with the restored interrupt controllers")]
    InterruptLevel,
    #[error("the saved processor has live SMM, nested virtualization, or extended execution state")]
    ExecutionMode,
    #[error("the saved processor has accelerator-specific interrupt or clock state")]
    AcceleratorState,
    #[error("the saved machine-check capability is outside the qemu64 profile: {capabilities:#x}")]
    MachineCheckCapabilities { capabilities: u64 },
    #[error("the saved MTRR default type is wider than 32 bits: {bits:#x}")]
    MtrrDefaultType { bits: u64 },
    #[error("the saved TSC_AUX is wider than 32 bits: {bits:#x}")]
    TscAux { bits: u64 },
}

#[cfg(feature = "alloc")]
#[derive(Clone, Copy)]
pub(crate) enum PcCpuRunState {
    Running,
    Halted,
    WaitingForSipi { pending: Option<u8> },
}

/// The QEMU-only execution state that architectural register import omits.
#[cfg(feature = "alloc")]
pub(crate) struct PcCpuRuntime<'a> {
    pub(crate) source: &'a X86CpuState,
    pub(crate) tsc: u64,
    pub(crate) a20_open: bool,
    pub(crate) activity: PcCpuRunState,
    pub(crate) init_pending: bool,
    pub(crate) irq_shadow: bool,
    pub(crate) nmi_masked: bool,
    pub(crate) nmi_pending: bool,
    pub(crate) smi_pending: bool,
    pub(crate) interrupt_poll_pending: bool,
    pub(crate) pic_or_apic_asserted: bool,
    pub(crate) mtrr_default_type: u32,
    pub(crate) tsc_aux: u32,
}

#[cfg(feature = "alloc")]
impl<'a> PcCpuRuntime<'a> {
    fn prepare(
        source: &'a X86CpuState,
        common: &CpuCommonState,
        apic: &LocalApicState,
        timers: &TimerState,
    ) -> Result<Self, PcCpuRuntimeFault> {
        use execution::*;

        let a20_open = match source.body.a20_mask {
            -1 => true,
            A20_CLOSED => false,
            mask => return Err(PcCpuRuntimeFault::A20Mask { mask }),
        };
        let halted = match common.halted {
            0 => false,
            1 => true,
            halted => return Err(PcCpuRuntimeFault::HaltState { halted }),
        };
        if let Some(vector) = common.exception_index.filter(|&vector| vector != -1) {
            return Err(PcCpuRuntimeFault::Exception { vector });
        }
        if common.crash_occurred == Some(true) {
            return Err(PcCpuRuntimeFault::Crashed);
        }
        let requests = common.interrupt_request;
        let unsupported = requests & !(HARD | SMI | NMI | INIT | SIPI | INTERNAL);
        if unsupported != 0 {
            return Err(PcCpuRuntimeFault::InterruptRequest { bits: unsupported });
        }
        let nmi_masked = source.body.hidden_flags2 & HF2_NMI != 0;
        let activity = if let Some(sipi) = &apic.sipi {
            if !halted {
                return Err(PcCpuRuntimeFault::RunningWhileWaitingForSipi);
            }
            let pending = (requests & SIPI != 0).then_some(sipi.vector as u8);
            if pending.is_none() && (requests & SMI != 0 || !nmi_masked && requests & NMI != 0) {
                return Err(PcCpuRuntimeFault::InterruptBeforeSipi);
            }
            PcCpuRunState::WaitingForSipi { pending }
        } else {
            if requests & INIT != 0 {
                return Err(PcCpuRuntimeFault::InitOutsideStartup);
            }
            if halted && requests & SIPI == 0 {
                PcCpuRunState::Halted
            } else {
                PcCpuRunState::Running
            }
        };
        if source.body.hidden_flags & HF_SMM_OR_NESTED_GUEST != 0
            || source.body.hidden_flags2 & HF2_GIF == 0
            || source.body.hidden_flags2 & !(HF2_GIF | HF2_NMI | HF2_VGIF) != 0
            || source.body.extended.xcr0 != 1
            || source.body.extended.state_bitmap & !3 != 0
            || source
                .body
                .extended
                .ymm_upper
                .iter()
                .any(|&lanes| lanes != [0; 2])
        {
            return Err(PcCpuRuntimeFault::ExecutionMode);
        }
        let interrupts = &source.body.interrupts;
        if interrupts.injected_vector != -1
            || interrupts.processor_state != 0
            || interrupts.tsc != 0
            || interrupts.exception_vector != -1
            || interrupts.software_interrupt != 0
            || interrupts.nmi_injected != 0
            || interrupts.nmi_pending != 0
            || interrupts.has_error_code != 0
            || interrupts.startup_vector != 0
            || source.body.paravirtual_clock.system_time_msr != 0
            || source.body.paravirtual_clock.wall_clock_msr != 0
            || source.poll_control.is_some_and(|value| value != 0)
            || source.tsc_adjust.is_some_and(|value| value != 0)
            || source.tsc_deadline.is_some_and(|value| value != 0)
            || source.feature_control.is_some_and(|value| value != 0)
        {
            return Err(PcCpuRuntimeFault::AcceleratorState);
        }
        let mtrr_default_type = u32::try_from(source.body.mtrr.default_type).map_err(|_| {
            PcCpuRuntimeFault::MtrrDefaultType {
                bits: source.body.mtrr.default_type,
            }
        })?;
        let tsc_aux =
            u32::try_from(source.body.tsc_aux).map_err(|_| PcCpuRuntimeFault::TscAux {
                bits: source.body.tsc_aux,
            })?;

        Ok(Self {
            source,
            // Outside icount, QEMU's TCG RDTSC reads the cpu-timers tick
            // counter plus the CPU's TSC offset. The env.tsc field is for KVM.
            tsc: timers.cpu_ticks_offset as u64,
            a20_open,
            activity,
            init_pending: requests & INIT != 0,
            irq_shadow: source.body.hidden_flags & HF_INHIBIT_IRQ != 0,
            nmi_masked,
            nmi_pending: requests & NMI != 0,
            smi_pending: requests & SMI != 0,
            interrupt_poll_pending: requests & POLL != 0,
            pic_or_apic_asserted: requests & HARD != 0,
            mtrr_default_type,
            tsc_aux,
        })
    }
}

impl CpuCommonState {
    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let mut state = Self {
            halted: source.read_be_u32()?,
            interrupt_request: source.read_be_u32()?,
            exception_index: None,
            crash_occurred: None,
        };
        while let Some(subsection) = read_subsection(source, b"cpu_common")? {
            check_subsection(subsection, 1)?;
            match subsection.name().as_bytes() {
                EXCEPTION_INDEX if state.exception_index.is_none() => {
                    state.exception_index = Some(i32::read(source)?);
                }
                CRASH_OCCURRED if state.crash_occurred.is_none() => {
                    state.crash_occurred = Some(source.read_bool()?);
                }
                EXCEPTION_INDEX | CRASH_OCCURRED => {
                    return Err(SnapError::Rejected(PcStateFault::DuplicateSubsection {
                        subsection,
                    }));
                }
                _ => {
                    return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                        subsection,
                    }));
                }
            }
        }
        Ok(state)
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        self.halted.write(target)?;
        self.interrupt_request.write(target)?;
        if let Some(value) = self.exception_index.as_ref() {
            write_subsection(target, EXCEPTION_INDEX, 1, value)?;
        }
        if let Some(value) = self.crash_occurred {
            write_subsection(target, CRASH_OCCURRED, 1, &u8::from(value))?;
        }
        Ok(())
    }
}

wire_state! {
    /// Fixed local APIC v3 body (`hw/intc/apic_common.c`).
    #[derive(Debug, PartialEq, Eq)]
    pub struct LocalApicBody {
        pub base: u32,
        pub id: u8,
        pub arbitration_id: u8,
        pub task_priority: u8,
        pub spurious_vector: u32,
        pub logical_destination: u8,
        pub destination_format: u8,
        pub in_service: [u32; 8],
        pub trigger_mode: [u32; 8],
        pub interrupt_request: [u32; 8],
        pub local_vectors: [u32; 6],
        pub error_status: u32,
        pub interrupt_command: [u32; 2],
        pub divide_configuration: u32,
        pub count_shift: i32,
        pub initial_count: u32,
        pub initial_count_load_time: i64,
        pub next_time: i64,
        pub timer_expiry: i64,
    }
}

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    pub struct ApicSipi {
        pub vector: i32,
        pub waiting: i32,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct LocalApicState {
    pub body: LocalApicBody,
    pub sipi: Option<ApicSipi>,
}

impl LocalApicState {
    /// Activate this state on its matching QEMU xAPIC processor. The
    /// processor's interrupt event is derived from the new IRR, ISR and TPR.
    /// Activation requires an unprogrammed timer. Scheduled work needs the
    /// machine clock.
    pub fn restore_into<T: crate::cpu::Instrumentation>(
        &self,
        cpu: &mut crate::cpu::BxCpuC<T>,
    ) -> Result<(), LocalApicRestoreFault> {
        cpu.restore_qemu_local_apic(self)
    }

    /// Capture the current QEMU xAPIC state at a processor boundary.
    pub fn capture_from<T: crate::cpu::Instrumentation>(
        cpu: &crate::cpu::BxCpuC<T>,
    ) -> Result<Self, LocalApicRestoreFault> {
        cpu.capture_qemu_local_apic()
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let mut state = Self {
            body: LocalApicBody::read(source)?,
            sipi: None,
        };
        while let Some(subsection) = read_subsection(source, b"apic")? {
            check_subsection(subsection, 1)?;
            if subsection.name().as_bytes() != APIC_SIPI {
                return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                    subsection,
                }));
            }
            if state.sipi.is_some() {
                return Err(SnapError::Rejected(PcStateFault::DuplicateSubsection {
                    subsection,
                }));
            }
            state.sipi = Some(ApicSipi::read(source)?);
        }
        Ok(state)
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        self.body.write(target)?;
        if let Some(sipi) = self.sipi.as_ref() {
            write_subsection(target, APIC_SIPI, 1, sipi)?;
        }
        Ok(())
    }
}

impl<T: crate::cpu::Instrumentation> crate::Emulator<T> {
    pub(crate) fn qemu_processor_index(&self, processor: PcProcessor) -> Option<usize> {
        self.config()
            .cpu_params
            .occupied_cpu_slots()
            .position(|slot| slot.index() == processor.index())
            .filter(|&index| index < self.cpu_count())
    }

    /// Capture the QEMU processor records from a resumed single-CPU PC.
    /// Supply the CPU section of the original QEMU checkpoint as the template.
    /// This captures processor state only. A VM checkpoint also needs RAM,
    /// chipset, devices and disks from this same boundary.
    #[cfg(feature = "alloc")]
    pub fn capture_qemu_processor(
        &self,
        state: X86CpuState,
    ) -> Result<PcProcessorCapture, PcProcessorCaptureFault> {
        if self.cpu_count() != 1 {
            return Err(LocalApicRestoreFault::NativeProfile.into());
        }
        self.capture_qemu_processor_for(PcProcessor::Bootstrap, state)
    }

    /// Capture one processor from a resumed QEMU PC using that processor's
    /// original CPU section as the template.
    #[cfg(feature = "alloc")]
    pub fn capture_qemu_processor_for(
        &self,
        processor: PcProcessor,
        mut state: X86CpuState,
    ) -> Result<PcProcessorCapture, PcProcessorCaptureFault> {
        use execution::*;

        if self.devices.has_pending_boundary_work()
            || self.device_manager.has_pending_machine_boundary()
            || self.pc_system.has_fired_timers()
        {
            return Err(PcProcessorCaptureFault::BoundaryPending);
        }
        let index = self
            .qemu_processor_index(processor)
            .ok_or(LocalApicRestoreFault::NativeProfile)?;
        let cpu = self.cpu_ref(index);
        let local_apic = LocalApicState::capture_from(cpu)?;
        if cpu.owes_a_debug_trap() {
            return Err(PcProcessorCaptureFault::DebugTrap);
        }
        let now = self.pc_system.time_ticks();
        let virtual_clock_offset = i64::try_from(
            cpu.qemu_virtual_clock_at(now)
                .ok_or(PcProcessorCaptureFault::ClockOrigin)?,
        )
        .map_err(|_| PcProcessorCaptureFault::ClockRange)?;
        let cpu_ticks_offset =
            i64::try_from(cpu.get_tsc(now)).map_err(|_| PcProcessorCaptureFault::ClockRange)?;
        let halted = match cpu.activity_state {
            CpuActivityState::Active => 0,
            CpuActivityState::Hlt | CpuActivityState::WaitForSipi => 1,
            activity => return Err(PcProcessorCaptureFault::Activity(activity)),
        };
        let pending = cpu.pending_event;
        let other = pending
            & !(BxCpuC::<T>::BX_EVENT_PENDING_INTR
                | BxCpuC::<T>::BX_EVENT_PENDING_LAPIC_INTR
                | BxCpuC::<T>::BX_EVENT_NMI
                | BxCpuC::<T>::BX_EVENT_INIT
                | BxCpuC::<T>::BX_EVENT_SMI);
        if other != 0 {
            return Err(PcProcessorCaptureFault::PendingEvents(other));
        }
        let interrupt_request = (u32::from(cpu.has_deliverable_ext_int()) * HARD)
            | (u32::from(pending & BxCpuC::<T>::BX_EVENT_NMI != 0) * NMI)
            | (u32::from(pending & BxCpuC::<T>::BX_EVENT_INIT != 0) * INIT)
            | (u32::from(pending & BxCpuC::<T>::BX_EVENT_SMI != 0) * SMI);
        let mut registers = crate::cpu::arch_state::VcpuArchState::default();
        cpu.export_arch_state(&mut registers);
        state.update_architectural_registers(&registers)?;
        cpu.capture_qemu_runtime_registers(&mut state)?;
        state.body.a20_mask = if cpu.a20_routing().mask(self.pc_system.a20_mask()).is_open() {
            -1
        } else {
            A20_CLOSED
        };
        state.body.hidden_flags = (state.body.hidden_flags & !HF_INHIBIT_IRQ)
            | (u32::from(cpu.in_interrupt_shadow()) * HF_INHIBIT_IRQ);
        state.body.hidden_flags2 = (state.body.hidden_flags2 & !HF2_NMI)
            | (u32::from(cpu.event_mask & BxCpuC::<T>::BX_EVENT_NMI != 0) * HF2_NMI);
        let common = CpuCommonState {
            halted,
            interrupt_request,
            exception_index: None,
            crash_occurred: None,
        };
        let timers = TimerState {
            cpu_ticks_offset,
            virtual_clock_offset,
        };
        PcCpuRuntime::prepare(&state, &common, &local_apic, &timers)?;
        Ok(PcProcessorCapture {
            cpu: state,
            common,
            local_apic,
            timers,
        })
    }

    /// Install the remainder of a freshly imported qemu64 CPU after its
    /// architectural registers and interrupt controllers.
    #[cfg(feature = "alloc")]
    pub(crate) fn restore_qemu_cpu_runtime(
        &mut self,
        processor: PcProcessor,
        state: &X86CpuState,
        common: &CpuCommonState,
        apic: &LocalApicState,
        timers: &TimerState,
    ) -> Result<(), PcCpuRuntimeFault> {
        let index = self
            .qemu_processor_index(processor)
            .ok_or(PcCpuRuntimeFault::NativeProfile)?;
        let state = PcCpuRuntime::prepare(state, common, apic, timers)?;
        if processor != PcProcessor::Bootstrap && !state.a20_open {
            return Err(PcCpuRuntimeFault::ApplicationA20Mask {
                mask: state.source.body.a20_mask,
            });
        }
        let ticks = self.pc_system.time_ticks();
        self.cpu_mut_at(index).install_qemu_runtime(&state, ticks)?;
        if let PcCpuRunState::WaitingForSipi {
            pending: Some(vector),
        } = state.activity
        {
            self.exec_ctx(index).deliver_sipi(vector);
        }
        if processor == PcProcessor::Bootstrap {
            self.pc_system.set_enable_a20(state.a20_open);
            self.memory.set_a20_mask(self.pc_system.a20_mask());
        }
        self.rebuild_cpu_masks_from_scan();
        Ok(())
    }

    /// Activate QEMU's saved local interrupt controller on the sole CPU.
    pub fn restore_qemu_local_apic(
        &mut self,
        state: &LocalApicState,
    ) -> Result<(), LocalApicRestoreFault> {
        if self.cpu_count() != 1 {
            return Err(LocalApicRestoreFault::NativeProfile);
        }
        let pic_asserted = self.device_manager.irq().int_pin_asserted();
        let cpu = self.cpu_mut_at(0);
        state.restore_into(cpu)?;
        cpu.lapic.restore_qemu_lint0_level(pic_asserted);
        cpu.set_legacy_intr_level(pic_asserted);
        self.rebuild_cpu_masks_from_scan();
        Ok(())
    }

    /// Install the saved local APIC and translate its virtual nanosecond
    /// timer deadlines to this machine's scheduler.
    pub fn restore_qemu_local_apic_with_clock(
        &mut self,
        state: &LocalApicState,
        timers: &TimerState,
    ) -> Result<(), LocalApicRestoreFault> {
        if self.cpu_count() != 1 {
            return Err(LocalApicRestoreFault::NativeProfile);
        }
        self.restore_qemu_lapic_for_processor(PcProcessor::Bootstrap, state, timers)
    }

    pub(crate) fn restore_qemu_lapic_for_processor(
        &mut self,
        processor: PcProcessor,
        state: &LocalApicState,
        timers: &TimerState,
    ) -> Result<(), LocalApicRestoreFault> {
        let index = self
            .qemu_processor_index(processor)
            .ok_or(LocalApicRestoreFault::NativeProfile)?;
        if !self
            .cpu_ref(index)
            .lapic
            .timer_handle
            .is_some_and(|handle| handle != 0 && handle < self.pc_system.num_timers())
        {
            return Err(LocalApicRestoreFault::TimerOwner);
        }
        let source = u64::try_from(timers.virtual_clock_offset)
            .map_err(|_| LocalApicRestoreFault::TimerClock)?;
        let clock = self.pc_system.clock_at(self.pc_system.time_ticks());
        let pic_asserted = self.device_manager.irq().int_pin_asserted();
        let cpu = self.cpu_mut_at(index);
        cpu.restore_qemu_local_apic_at(state, source, clock)?;
        cpu.lapic.restore_qemu_lint0_level(pic_asserted);
        cpu.set_legacy_intr_level(pic_asserted);
        self.rebuild_cpu_masks_from_scan();
        Ok(())
    }

    /// Capture the sole CPU's QEMU local interrupt controller.
    pub fn capture_qemu_local_apic(&self) -> Result<LocalApicState, LocalApicRestoreFault> {
        if self.cpu_count() != 1 {
            return Err(LocalApicRestoreFault::NativeProfile);
        }
        LocalApicState::capture_from(self.cpu_ref(0))
    }
}
