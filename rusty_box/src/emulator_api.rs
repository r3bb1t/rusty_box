//! Public API extensions for [`Emulator`]: Unicorn-style hook registration,
//! register/memory read-write, `emu_start`/`emu_stop` execution control, and
//! direct-binary CPU-mode builders.
//!
//! This module lives in its own file to keep the core orchestration in
//! `emulator.rs` readable. Everything here operates purely on the public
//! `&mut Emulator` surface.

#[cfg(feature = "alloc")]
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use crate::config::{A20Mask, BxLinAddress, BxPhyAddress};
use crate::cpu::api_bridge::FlatSegments;
#[cfg(feature = "alloc")]
use crate::cpu::instrumentation::EmuStopReason;
use crate::cpu::instrumentation::{CpuSetupMode, CpuSnapshot, X86Reg};
#[cfg(feature = "alloc")]
use crate::cpu::{CpuModel, ResetReason};
#[cfg(feature = "alloc")]
use crate::emulator::EmulatorConfig;
#[cfg(feature = "alloc")]
use crate::emulator::StopReason;
use crate::emulator::{Emulator, SliceEngine};
use crate::iodev::devices::DeviceManager;
use crate::iodev::serial::SerialTxDrain;
use crate::iodev::{BxDevicesC, DebugconDrain, Port80Drain};
use crate::{Error, Result};

// ─────────────────────────── StopHandle ───────────────────────────

/// Clonable cross-thread handle that stops a running [`Emulator`].
///
/// Obtain one with [`Emulator::stop_handle`] on the owning thread, move the
/// clone to another thread, and call [`StopHandle::stop`] to break the next
/// batch boundary of `emu_start`.
///
/// Backed by `Arc<AtomicBool>` with `Ordering::Relaxed` — single mov on x86
/// with no fence. See the plan's "Atomic Performance Analysis" section.
#[cfg(feature = "alloc")]
#[derive(Clone)]
pub struct StopHandle(pub(crate) Arc<AtomicBool>);

#[cfg(feature = "alloc")]
impl StopHandle {
    /// Signal the Emulator to stop at the next batch boundary. Non-blocking.
    #[inline]
    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Clear the stop signal (rare — intended for scenarios where the same
    /// Emulator is reused after a stop).
    #[inline]
    pub fn reset(&self) {
        self.0.store(false, Ordering::Relaxed);
    }

    /// True once `stop()` has been called and the flag hasn't been cleared.
    #[inline]
    pub fn is_stopping(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

// ─────────────────────────── Role handles ───────────────────────────
//
// Transient `&mut` borrows of one device role, obtained from the machine and
// dropped at the end of the expression. Machine internals stay crate-private
// (doctrine R3) — this is the supported path to device state.

/// Transient borrow of one UART, from [`Emulator::serial`].
pub struct Serial<'m> {
    devices: &'m mut DeviceManager,
    /// Host bytes waiting for this port's receiver.
    #[cfg(feature = "alloc")]
    input: &'m mut crate::gui::host_input::HostInputBacklog,
    port: usize,
}

impl Serial<'_> {
    /// Drain the bytes the guest has transmitted on this port, in write order.
    ///
    /// The buffer is bounded, so a host that never drains loses the oldest
    /// bytes rather than growing without limit.
    #[inline]
    pub fn take_output(&mut self) -> SerialTxDrain<'_> {
        self.devices.drain_serial_tx(self.port)
    }

    /// Send bytes for the guest to receive on this port, returning how many
    /// the machine took.
    ///
    /// The bytes stand where a Bochs serial backend's input does — a pipe, a
    /// socket, a file: the UART reads them one at a time, and only while its
    /// receiver has room (Bochs serial.cc `rx_timer`), at each input pump.
    /// [`Emulator::step`] pumps after every batch; a driver that advances the
    /// guest by other means calls [`Emulator::pump_gui_input`]. So a whole
    /// line can be sent at once and the guest reads it at its own pace, with
    /// nothing overrun.
    ///
    /// What the machine holds per port is bounded. A short count means the
    /// guest has stopped reading this port, and `bytes[sent..]` is what to
    /// send again once it has.
    #[cfg(feature = "alloc")]
    #[must_use = "a short count means the rest never reached the guest"]
    pub fn send(&mut self, bytes: &[u8]) -> usize {
        self.input.hold_serial(self.port, bytes)
    }
}

/// The serial verbs every rusty_box machine shares. Input needs the host
/// buffer an allocator gives, as [`Serial::send`] does.
#[cfg(feature = "alloc")]
impl rusty_box_core::machine::SerialPort for Serial<'_> {
    type Output<'a>
        = SerialTxDrain<'a>
    where
        Self: 'a;

    fn take_output(&mut self) -> SerialTxDrain<'_> {
        Serial::take_output(self)
    }

    fn send(&mut self, bytes: &[u8]) -> usize {
        Serial::send(self, bytes)
    }
}

/// The verbs every interpreted rusty_box machine shares, for code written
/// against any of them ([`rusty_box_core::machine`]).
///
/// Only the interpreter's machine has them. A machine on a hypervisor engine
/// runs through its own driver (`FastMachine`), not through slices, so it is
/// left out by type: code that tries to step one through this trait does not
/// compile, where an impl for every engine would compile and then refuse at
/// run time.
#[cfg(feature = "alloc")]
impl<T: crate::cpu::instrumentation::Instrumentation> rusty_box_core::machine::Machine
    for Emulator<T, crate::emulator::SoftwareEngine>
{
    type Error = Error;
    type Keyboard<'a>
        = crate::emulator::Keyboard<'a>
    where
        Self: 'a;
    type Outcome = crate::emulator::BatchOutcome;
    type Serial<'a>
        = Serial<'a>
    where
        Self: 'a;

    fn step(
        &mut self,
        budget: rusty_box_core::run::RunBudget,
    ) -> Result<crate::emulator::BatchOutcome> {
        Emulator::step(self, budget)
    }

    fn ticks(&self) -> u64 {
        Emulator::ticks(self)
    }

    fn serial(&mut self, port: usize) -> Option<Serial<'_>> {
        Emulator::serial(self, port)
    }

    fn keyboard(&mut self) -> crate::emulator::Keyboard<'_> {
        Emulator::keyboard(self)
    }
}

/// Transient borrow of the port-0xE9 debug console, from
/// [`Emulator::debug_port`].
///
/// Bochs `unmapped.cc` `port_e9_hack`, which a machine has only when its
/// configuration turns it on ([`EmulatorConfig::port_e9_hack`]).
/// BIOS/VGABIOS message ports (0x400-0x403, 0x500-0x503) are a separate
/// stream and never appear on this one, matching `biosdev.cc`.
pub struct DebugPort<'m> {
    devices: &'m mut BxDevicesC,
}

impl DebugPort<'_> {
    /// Drain the bytes the guest has written to port 0xE9, in write order.
    #[inline]
    pub fn take_output(&mut self) -> DebugconDrain<'_> {
        self.devices.drain_port_e9_output()
    }
}

/// Transient borrow of the BIOS POST-code stream, from
/// [`Emulator::post_codes`].
///
/// Firmware reports how far it has got by writing a code to port 0x80, and
/// some BIOSes to 0x84 as well. Both are extra DMA page registers (Bochs
/// dma.cc), which is what makes them free for firmware to scribble on; the
/// guest keeps them, and this only reads what went past. Bochs has no such
/// stream — it is a host observation this port adds (R7), registered as D16
/// in `docs/maintainers/bochs-parity.md`.
pub struct PostCodes<'m> {
    devices: &'m mut BxDevicesC,
}

impl PostCodes<'_> {
    /// Drain the codes the firmware has written, in write order.
    ///
    /// The buffer is bounded: a host that never drains loses the oldest codes
    /// rather than growing without limit.
    #[inline]
    pub fn take_output(&mut self) -> Port80Drain<'_> {
        self.devices.drain_port80_output()
    }
}

impl<T: crate::cpu::instrumentation::Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Borrow UART `port` (0-based; COM1 is 0). `None` unless this machine
    /// built that port.
    ///
    /// How many exist is the machine's, not the architecture's: Bochs
    /// serial.cc `init` builds a UART per `com<n>: enabled=` and registers I/O
    /// handlers for those alone, so an index past them answers nothing at
    /// 0x2F8/0x3E8/0x2E8 and has no transmit buffer to drain. A handle for one
    /// would be indistinguishable from a port the guest has simply not written
    /// to.
    #[inline]
    pub fn serial(&mut self, port: usize) -> Option<Serial<'_>> {
        (port < self.device_manager.serial.configured_port_count()).then(|| Serial {
            devices: &mut self.device_manager,
            #[cfg(feature = "alloc")]
            input: &mut self.host_input,
            port,
        })
    }

    /// Borrow the port-0xE9 debug console. `None` unless the machine was built
    /// with [`EmulatorConfig::port_e9_hack`] on.
    ///
    /// With the console off, port 0xE9 is unclaimed as on a PC — a guest's
    /// write goes nowhere — and a handle onto it would drain an empty stream
    /// for ever, which a host cannot tell from a guest that wrote nothing.
    #[inline]
    pub fn debug_port(&mut self) -> Option<DebugPort<'_>> {
        self.devices.port_e9_hack().is_on().then(|| DebugPort {
            devices: &mut self.devices,
        })
    }

    /// Borrow the BIOS POST-code stream (ports 0x80 and 0x84). Present on
    /// every machine: it watches a chipset register every machine has, so
    /// unlike [`Emulator::debug_port`] there is nothing to turn on.
    #[inline]
    pub fn post_codes(&mut self) -> PostCodes<'_> {
        PostCodes {
            devices: &mut self.devices,
        }
    }

    /// Share this machine's stop flag with another thread, replacing the one
    /// it was built with. The GUI path uses this so its own reset/close
    /// controls break the run loop.
    ///
    /// Prefer [`Emulator::stop_handle`] when a fresh handle is all that is
    /// needed; this exists for the case where the *caller* already owns the
    /// flag that other code watches.
    #[cfg(feature = "alloc")]
    #[inline]
    pub fn set_stop_flag(&mut self, flag: Arc<AtomicBool>) {
        self.stop_flag = flag;
    }

    /// Read access to the stop flag. Same shape under every feature setting
    /// (doctrine R0): `alloc` shares an `Arc`, no-alloc owns the atomic, and
    /// both hand out `&AtomicBool`.
    #[inline]
    pub fn stop_flag(&self) -> &AtomicBool {
        &self.stop_flag
    }

    /// A20 gate state (Bochs `pc_system.cc` `get_enable_a20`).
    #[inline]
    pub fn get_enable_a20(&self) -> bool {
        self.pc_system.get_enable_a20()
    }
}

// ─────────────────────────── The observer ───────────────────────────
//
// One observer per machine, chosen at COMPILE time as the tracer parameter
// `T`. It is a trait rather than a set of registered closures, which is what
// lets it work in every build this port ships: a `no_alloc` machine cannot
// box a closure, but it can name a type.

impl<'a, T: crate::cpu::instrumentation::Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Direct typed reference to the installed tracer. Zero-cost field access.
    pub fn instrumentation(&self) -> &T {
        &self.cpu().instrumentation.tracer
    }

    /// Configure an optional disk report for null-page write faults on the
    /// boot processor. The report path belongs to this machine.
    #[cfg(feature = "std")]
    pub fn set_null_write_report(&mut self, path: Option<std::path::PathBuf>) {
        self.cpu_mut().instrumentation.null_write_report = path;
    }

    /// Mutable reference to the installed tracer.
    pub fn instrumentation_mut(&mut self) -> &mut T {
        &mut self.cpu_mut().instrumentation.tracer
    }

    /// Recompute the active hook mask from the tracer's `active_hooks()`.
    /// Call this after mutating tracer state that changes which categories are active.
    pub fn refresh_hook_mask(&mut self) {
        self.cpu_mut().instrumentation.refresh_active();
    }
}

// ─────────────────────────── reg_read / reg_write ───────────────────────────

impl<'a, T: crate::cpu::instrumentation::Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Read any register by enum tag. Narrower registers are zero-extended
    /// into the returned `u64`.
    pub fn reg_read(&self, reg: X86Reg) -> u64 {
        self.cpu().api_reg_read(reg)
    }

    /// Write any register by enum tag. Width semantics:
    /// - 64-bit GPRs: replace full 64 bits.
    /// - 32-bit GPRs: replace low 32 bits, zero upper (x86-64 rule).
    /// - 16-bit GPRs: replace low 16 bits, preserve upper bits.
    /// - 8-bit GPRs: replace low/high byte, preserve rest.
    /// - RIP/EIP/IP: written to `rip`, truncated per width.
    /// - Segment selectors: updated without descriptor-cache reload.
    ///   For correct protected-mode operation use
    ///   `setup_cpu_mode` instead.
    pub fn reg_write(&mut self, reg: X86Reg, val: u64) {
        self.cpu_mut().api_reg_write(reg, val);
    }

    /// Read an MSR by index. Returns Err if the MSR is not modeled.
    pub fn msr_read(&self, msr: u32) -> Result<u64> {
        self.cpu().read_msr_for_api(msr).map_err(Error::Cpu)
    }

    /// Write an MSR by index. Returns Err if the MSR is not writable.
    pub fn msr_write(&mut self, msr: u32, val: u64) -> Result<()> {
        self.cpu_mut()
            .write_msr_for_api(msr, val)
            .map_err(Error::Cpu)
    }

    /// Build a CPU snapshot on demand. Not invoked by instrumentation — see
    /// [`CpuSnapshot`] docs for the design rationale (callbacks use
    /// primitives, not snapshots).
    pub fn cpu_snapshot(&self) -> CpuSnapshot {
        self.cpu().snapshot_for_api()
    }

    /// Restore CPU state from a previously captured snapshot.
    /// Writes all registers that `cpu_snapshot` captures.
    /// Note: `icount` and `cpl` are not restored (icount is monotonic,
    /// cpl is derived from segment descriptor state).
    pub fn restore_cpu_snapshot(&mut self, snap: &CpuSnapshot) {
        self.reg_write(X86Reg::Rax, snap.rax);
        self.reg_write(X86Reg::Rbx, snap.rbx);
        self.reg_write(X86Reg::Rcx, snap.rcx);
        self.reg_write(X86Reg::Rdx, snap.rdx);
        self.reg_write(X86Reg::Rsi, snap.rsi);
        self.reg_write(X86Reg::Rdi, snap.rdi);
        self.reg_write(X86Reg::Rbp, snap.rbp);
        self.reg_write(X86Reg::Rsp, snap.rsp);
        self.reg_write(X86Reg::R8, snap.r8);
        self.reg_write(X86Reg::R9, snap.r9);
        self.reg_write(X86Reg::R10, snap.r10);
        self.reg_write(X86Reg::R11, snap.r11);
        self.reg_write(X86Reg::R12, snap.r12);
        self.reg_write(X86Reg::R13, snap.r13);
        self.reg_write(X86Reg::R14, snap.r14);
        self.reg_write(X86Reg::R15, snap.r15);
        self.reg_write(X86Reg::Rip, snap.rip);
        self.reg_write(X86Reg::Rflags, snap.eflags as u64);
        self.reg_write(X86Reg::Cs, snap.cs as u64);
        self.reg_write(X86Reg::Ss, snap.ss as u64);
        self.reg_write(X86Reg::Ds, snap.ds as u64);
        self.reg_write(X86Reg::Es, snap.es as u64);
        self.reg_write(X86Reg::Fs, snap.fs as u64);
        self.reg_write(X86Reg::Gs, snap.gs as u64);
        self.reg_write(X86Reg::Cr0, snap.cr0);
        self.reg_write(X86Reg::Cr2, snap.cr2);
        self.reg_write(X86Reg::Cr3, snap.cr3);
        self.reg_write(X86Reg::Cr4, snap.cr4);
    }
}

// ─────────────────────────── Wide register read/write ───────────────────────────

impl<'a, T: crate::cpu::instrumentation::Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Read an x87 FPU register as 10 bytes (80-bit extended precision).
    /// `reg` must be Fpr0..Fpr7.
    pub fn reg_read_fp80(&self, reg: X86Reg) -> [u8; 10] {
        let index = match reg {
            X86Reg::Fpr0 => 0,
            X86Reg::Fpr1 => 1,
            X86Reg::Fpr2 => 2,
            X86Reg::Fpr3 => 3,
            X86Reg::Fpr4 => 4,
            X86Reg::Fpr5 => 5,
            X86Reg::Fpr6 => 6,
            X86Reg::Fpr7 => 7,
            _ => return [0u8; 10],
        };
        self.cpu().fpu_read_st(index)
    }

    pub fn reg_write_fp80(&mut self, reg: X86Reg, val: [u8; 10]) {
        let index = match reg {
            X86Reg::Fpr0 => 0,
            X86Reg::Fpr1 => 1,
            X86Reg::Fpr2 => 2,
            X86Reg::Fpr3 => 3,
            X86Reg::Fpr4 => 4,
            X86Reg::Fpr5 => 5,
            X86Reg::Fpr6 => 6,
            X86Reg::Fpr7 => 7,
            _ => return,
        };
        self.cpu_mut().fpu_write_st(index, val);
    }

    pub fn reg_read_xmm(&self, reg: X86Reg) -> [u8; 16] {
        let index = match reg {
            X86Reg::Xmm0 => 0,
            X86Reg::Xmm1 => 1,
            X86Reg::Xmm2 => 2,
            X86Reg::Xmm3 => 3,
            X86Reg::Xmm4 => 4,
            X86Reg::Xmm5 => 5,
            X86Reg::Xmm6 => 6,
            X86Reg::Xmm7 => 7,
            X86Reg::Xmm8 => 8,
            X86Reg::Xmm9 => 9,
            X86Reg::Xmm10 => 10,
            X86Reg::Xmm11 => 11,
            X86Reg::Xmm12 => 12,
            X86Reg::Xmm13 => 13,
            X86Reg::Xmm14 => 14,
            X86Reg::Xmm15 => 15,
            _ => return [0u8; 16],
        };
        self.cpu().xmm_read_for_api(index)
    }

    pub fn reg_write_xmm(&mut self, reg: X86Reg, val: [u8; 16]) {
        let index = match reg {
            X86Reg::Xmm0 => 0,
            X86Reg::Xmm1 => 1,
            X86Reg::Xmm2 => 2,
            X86Reg::Xmm3 => 3,
            X86Reg::Xmm4 => 4,
            X86Reg::Xmm5 => 5,
            X86Reg::Xmm6 => 6,
            X86Reg::Xmm7 => 7,
            X86Reg::Xmm8 => 8,
            X86Reg::Xmm9 => 9,
            X86Reg::Xmm10 => 10,
            X86Reg::Xmm11 => 11,
            X86Reg::Xmm12 => 12,
            X86Reg::Xmm13 => 13,
            X86Reg::Xmm14 => 14,
            X86Reg::Xmm15 => 15,
            _ => return,
        };
        self.cpu_mut().xmm_write_for_api(index, val);
    }

    pub fn reg_read_ymm(&self, reg: X86Reg) -> [u8; 32] {
        let index = match reg {
            X86Reg::Ymm0 => 0,
            X86Reg::Ymm1 => 1,
            X86Reg::Ymm2 => 2,
            X86Reg::Ymm3 => 3,
            X86Reg::Ymm4 => 4,
            X86Reg::Ymm5 => 5,
            X86Reg::Ymm6 => 6,
            X86Reg::Ymm7 => 7,
            X86Reg::Ymm8 => 8,
            X86Reg::Ymm9 => 9,
            X86Reg::Ymm10 => 10,
            X86Reg::Ymm11 => 11,
            X86Reg::Ymm12 => 12,
            X86Reg::Ymm13 => 13,
            X86Reg::Ymm14 => 14,
            X86Reg::Ymm15 => 15,
            _ => return [0u8; 32],
        };
        self.cpu().ymm_read_for_api(index)
    }

    pub fn reg_write_ymm(&mut self, reg: X86Reg, val: [u8; 32]) {
        let index = match reg {
            X86Reg::Ymm0 => 0,
            X86Reg::Ymm1 => 1,
            X86Reg::Ymm2 => 2,
            X86Reg::Ymm3 => 3,
            X86Reg::Ymm4 => 4,
            X86Reg::Ymm5 => 5,
            X86Reg::Ymm6 => 6,
            X86Reg::Ymm7 => 7,
            X86Reg::Ymm8 => 8,
            X86Reg::Ymm9 => 9,
            X86Reg::Ymm10 => 10,
            X86Reg::Ymm11 => 11,
            X86Reg::Ymm12 => 12,
            X86Reg::Ymm13 => 13,
            X86Reg::Ymm14 => 14,
            X86Reg::Ymm15 => 15,
            _ => return,
        };
        self.cpu_mut().ymm_write_for_api(index, val);
    }

    pub fn reg_read_zmm(&self, reg: X86Reg) -> [u8; 64] {
        let index = match reg {
            X86Reg::Zmm0 => 0,
            X86Reg::Zmm1 => 1,
            X86Reg::Zmm2 => 2,
            X86Reg::Zmm3 => 3,
            X86Reg::Zmm4 => 4,
            X86Reg::Zmm5 => 5,
            X86Reg::Zmm6 => 6,
            X86Reg::Zmm7 => 7,
            X86Reg::Zmm8 => 8,
            X86Reg::Zmm9 => 9,
            X86Reg::Zmm10 => 10,
            X86Reg::Zmm11 => 11,
            X86Reg::Zmm12 => 12,
            X86Reg::Zmm13 => 13,
            X86Reg::Zmm14 => 14,
            X86Reg::Zmm15 => 15,
            X86Reg::Zmm16 => 16,
            X86Reg::Zmm17 => 17,
            X86Reg::Zmm18 => 18,
            X86Reg::Zmm19 => 19,
            X86Reg::Zmm20 => 20,
            X86Reg::Zmm21 => 21,
            X86Reg::Zmm22 => 22,
            X86Reg::Zmm23 => 23,
            X86Reg::Zmm24 => 24,
            X86Reg::Zmm25 => 25,
            X86Reg::Zmm26 => 26,
            X86Reg::Zmm27 => 27,
            X86Reg::Zmm28 => 28,
            X86Reg::Zmm29 => 29,
            X86Reg::Zmm30 => 30,
            X86Reg::Zmm31 => 31,
            _ => return [0u8; 64],
        };
        self.cpu().zmm_read_for_api(index)
    }

    pub fn reg_write_zmm(&mut self, reg: X86Reg, val: [u8; 64]) {
        let index = match reg {
            X86Reg::Zmm0 => 0,
            X86Reg::Zmm1 => 1,
            X86Reg::Zmm2 => 2,
            X86Reg::Zmm3 => 3,
            X86Reg::Zmm4 => 4,
            X86Reg::Zmm5 => 5,
            X86Reg::Zmm6 => 6,
            X86Reg::Zmm7 => 7,
            X86Reg::Zmm8 => 8,
            X86Reg::Zmm9 => 9,
            X86Reg::Zmm10 => 10,
            X86Reg::Zmm11 => 11,
            X86Reg::Zmm12 => 12,
            X86Reg::Zmm13 => 13,
            X86Reg::Zmm14 => 14,
            X86Reg::Zmm15 => 15,
            X86Reg::Zmm16 => 16,
            X86Reg::Zmm17 => 17,
            X86Reg::Zmm18 => 18,
            X86Reg::Zmm19 => 19,
            X86Reg::Zmm20 => 20,
            X86Reg::Zmm21 => 21,
            X86Reg::Zmm22 => 22,
            X86Reg::Zmm23 => 23,
            X86Reg::Zmm24 => 24,
            X86Reg::Zmm25 => 25,
            X86Reg::Zmm26 => 26,
            X86Reg::Zmm27 => 27,
            X86Reg::Zmm28 => 28,
            X86Reg::Zmm29 => 29,
            X86Reg::Zmm30 => 30,
            X86Reg::Zmm31 => 31,
            _ => return,
        };
        self.cpu_mut().zmm_write_for_api(index, val);
    }

    // ── Exit set API ─────────────────────────────────────────────────────

    pub fn set_exits(&mut self, addrs: &[u64]) {
        self.exit_set.set(addrs);
    }

    pub fn clear_exits(&mut self) {
        self.exit_set.clear();
    }

    pub fn add_exit(&mut self, addr: u64) -> bool {
        self.exit_set.add(addr)
    }

    pub fn remove_exit(&mut self, addr: u64) -> bool {
        self.exit_set.remove(addr)
    }

    // ── MMIO API ─────────────────────────────────────────────────────────

    /// Register an MMIO region. Physical addresses in [addr, addr+size)
    /// dispatch to callbacks instead of RAM.
    ///
    /// Panics if the range wraps, is occupied by board MMIO or a mounted
    /// device, or intersects a reserved interrupt-controller range.
    #[cfg(feature = "alloc")]
    pub fn mmio_map(
        &mut self,
        addr: BxPhyAddress,
        size: u64,
        read_cb: alloc::boxed::Box<dyn FnMut(BxPhyAddress, usize) -> u64 + Send>,
        write_cb: alloc::boxed::Box<dyn FnMut(BxPhyAddress, usize, u64) + Send>,
    ) {
        if let Some(last_offset) = size.checked_sub(1) {
            let Some(end) = addr.get().checked_add(last_offset) else {
                panic!("callback MMIO address overflow");
            };
            assert!(
                !self.board_owns_mmio(addr, BxPhyAddress::new(end)),
                "callback MMIO overlaps board hardware"
            );
        }
        self.cpu_mut().mmio.map(addr, size, read_cb, write_cb);
        self.cpu_mut().invalidate_host_memory_mappings();
    }

    fn board_owns_mmio(&self, start: BxPhyAddress, end: BxPhyAddress) -> bool {
        use crate::cpu::apic::BX_LAPIC_BASE_ADDR;
        use crate::iodev::ioapic::IOAPIC_ROUTABLE_RANGE;

        let overlaps = |base: BxPhyAddress, last: BxPhyAddress| base <= end && start <= last;
        let overlaps_page =
            |page: BxPhyAddress| overlaps(page, BxPhyAddress::new(page.get() | 0xFFF));
        if overlaps_page(BX_LAPIC_BASE_ADDR)
            || (*IOAPIC_ROUTABLE_RANGE.start() <= end.get()
                && start.get() <= *IOAPIC_ROUTABLE_RANGE.end())
            || self
                .memory
                .mmio
                .regions()
                .any(|region| overlaps(region.begin, region.end))
        {
            return true;
        }
        let lapic = &self.cpu().lapic;
        let base = lapic.get_base();
        lapic.is_selected(base) && overlaps_page(base)
    }

    /// Remove MMIO regions overlapping [addr, addr+size).
    #[cfg(feature = "alloc")]
    pub fn mmio_unmap(&mut self, addr: BxPhyAddress, size: u64) {
        self.cpu_mut().mmio.unmap(addr, size);
        self.cpu_mut().invalidate_host_memory_mappings();
    }
}

impl<T: crate::cpu::Instrumentation> Emulator<T> {
    /// Typed register access for the software PC.
    pub fn regs(&mut self) -> crate::cpu::registers::Registers<'_, T> {
        crate::cpu::registers::Registers::for_processor(self.cpu_mut())
    }

    /// Attach an independently implemented device to one physical page of
    /// the single-CPU software PC. Dispatch uses the existing scalar MMIO
    /// route. The device owns its state and receives page-relative offsets.
    ///
    /// The caller supplies stable exclusive storage. This method allocates
    /// nothing and returns that loan on refusal. A machine may retrieve
    /// the live device with `detach_mmio_device`.
    pub fn attach_mmio_device(
        &mut self,
        address: BxPhyAddress,
        device: &'static mut dyn crate::memory::mmio::MmioDevice,
    ) -> core::result::Result<(), crate::memory::mmio::MmioAttachError> {
        use crate::memory::mmio::MmioAttachError;

        if let Err(reason) = self.check_external_mmio_page(address) {
            return Err(MmioAttachError { reason, device });
        }
        self.cpu_mut().mmio.attach_device(address, device)?;
        self.cpu_mut().invalidate_host_memory_mappings();
        Ok(())
    }

    fn check_external_mmio_page(
        &self,
        address: BxPhyAddress,
    ) -> core::result::Result<(), crate::memory::mmio::MmioAttachRefusal> {
        use crate::memory::mmio::MmioAttachRefusal;
        if self.cpu_count() != 1 {
            return Err(MmioAttachRefusal::MultipleProcessors);
        }
        if address.page_offset() != 0 {
            return Err(MmioAttachRefusal::Unaligned);
        }
        if self.board_owns_mmio(address, BxPhyAddress::new(address.get() | 0xFFF)) {
            return Err(MmioAttachRefusal::Overlap);
        }
        Ok(())
    }

    /// Place an endpoint on one MMIO page and route its output to an unused
    /// ISA line selected by the caller. A later guest IRQ remap can share
    /// the wire, with the line asserted while either output is high.
    /// Guest PCI BAR and LAPIC moves cannot take over this page.
    pub fn attach_composed_mmio(
        &mut self,
        address: BxPhyAddress,
        line: crate::emulator::hardware::IsaIrq,
        device: crate::emulator::hardware::PcDevice,
    ) -> core::result::Result<(), crate::emulator::hardware::PcDeviceAttachError> {
        use crate::emulator::hardware::PcDeviceAttachError;
        let slot = match self.composed_mmio_slot(address, line) {
            Ok(slot) => slot,
            Err(reason) => return Err(PcDeviceAttachError { reason, device }),
        };
        self.insert_composed_mmio(slot, address, line, device);
        Ok(())
    }

    pub(crate) fn composed_mmio_slot(
        &self,
        address: BxPhyAddress,
        line: crate::emulator::hardware::IsaIrq,
    ) -> core::result::Result<usize, crate::emulator::hardware::PcDeviceAttachRefusal> {
        use crate::emulator::hardware::{ComposedIrqs, PcDeviceAttachRefusal};
        self.check_external_mmio_page(address)?;
        if self.device_manager.irq.composed_line_reserved(line.into()) {
            return Err(PcDeviceAttachRefusal::IrqInUse);
        }
        let slot = self.cpu().mmio.vacant_window(address, 4096)?;
        self.check_composed_irqs(ComposedIrqs::Endpoint(line))?;
        Ok(slot)
    }

    pub(crate) fn mmio_bus_slot(
        &self,
        base: BxPhyAddress,
        size: u64,
        lines: u16,
    ) -> core::result::Result<usize, crate::emulator::hardware::MmioBusAttachRefusal> {
        use crate::emulator::hardware::{
            ComposedIrqs, MmioBusAttachRefusal, PcDeviceAttachRefusal,
        };
        use crate::memory::mmio::MmioAttachRefusal;

        self.check_external_mmio_page(base)
            .map_err(PcDeviceAttachRefusal::from)?;
        let end = base
            .get()
            .checked_add(size - 1)
            .map(BxPhyAddress::new)
            .ok_or(MmioBusAttachRefusal::AddressOverflow)?;
        if self.board_owns_mmio(base, end) {
            return Err(PcDeviceAttachRefusal::Address(MmioAttachRefusal::Overlap).into());
        }
        let slot = self
            .cpu()
            .mmio
            .vacant_window(base, size)
            .map_err(PcDeviceAttachRefusal::from)?;
        self.check_composed_irqs(ComposedIrqs::Bus(lines))?;
        Ok(slot)
    }

    fn check_composed_irqs(
        &self,
        irqs: crate::emulator::hardware::ComposedIrqs,
    ) -> core::result::Result<(), crate::emulator::hardware::PcDeviceAttachRefusal> {
        use crate::emulator::hardware::PcDeviceAttachRefusal;
        for line in irqs.lines() {
            if self.device_manager.irq.composed_line_reserved(line) {
                return Err(PcDeviceAttachRefusal::IrqInUse);
            }
            if self
                .device_manager
                .claims_isa_irq(line, self.devices.is_pci_enabled())
            {
                return Err(PcDeviceAttachRefusal::BoardIrqInUse);
            }
        }
        Ok(())
    }

    pub(crate) fn insert_composed_mmio(
        &mut self,
        slot: usize,
        address: BxPhyAddress,
        line: crate::emulator::hardware::IsaIrq,
        device: crate::emulator::hardware::PcDevice,
    ) {
        use crate::emulator::hardware::ComposedIrqs;
        self.insert_mmio_route(slot, address, 4096, ComposedIrqs::Endpoint(line), device);
    }

    pub(crate) fn insert_mmio_bus(
        &mut self,
        slot: usize,
        address: BxPhyAddress,
        size: u64,
        lines: u16,
        device: crate::emulator::hardware::PcDevice,
    ) {
        use crate::emulator::hardware::ComposedIrqs;
        self.insert_mmio_route(slot, address, size, ComposedIrqs::Bus(lines), device);
    }

    fn insert_mmio_route(
        &mut self,
        slot: usize,
        address: BxPhyAddress,
        size: u64,
        irqs: crate::emulator::hardware::ComposedIrqs,
        device: crate::emulator::hardware::PcDevice,
    ) {
        self.cpu_mut()
            .mmio
            .insert_composed(slot, address, size, irqs, device);
        for line in irqs.lines() {
            self.device_manager.irq.reserve_composed_line(line);
        }
        self.cpu_mut().invalidate_host_memory_mappings();
    }

    /// Remove the exact page, lower its IRQ output and return its endpoint.
    /// The PC interrupt fabric applies its normal line-deassertion semantics.
    /// The returned storage stays erased and may be placed again.
    pub fn detach_composed_mmio(
        &mut self,
        address: BxPhyAddress,
    ) -> Option<crate::emulator::hardware::PcDevice> {
        let (_, attached) = self.detach_mmio_route(address, false)?;
        Some(attached.device)
    }

    /// Remove a topology mounted at this exact base and release its IRQ outputs.
    pub fn detach_mmio_bus(
        &mut self,
        address: BxPhyAddress,
    ) -> Option<crate::emulator::hardware::DetachedMmioBus> {
        use crate::emulator::hardware::DetachedMmioBus;
        let (size, attached) = self.detach_mmio_route(address, true)?;
        Some(DetachedMmioBus {
            size,
            irqs: attached.irqs,
            device: attached.device,
        })
    }

    fn detach_mmio_route(
        &mut self,
        address: BxPhyAddress,
        bus: bool,
    ) -> Option<(u64, crate::memory::mmio::ComposedDevice)> {
        let (size, attached) = self.cpu_mut().mmio.detach_composed(address, bus)?;
        for line in attached.irqs.lines() {
            self.device_manager.irq.release_composed_line(line);
        }
        self.cpu_mut().invalidate_host_memory_mappings();
        Some((size, attached))
    }

    /// Detach the device at its exact physical base and return its loan.
    pub fn detach_mmio_device(
        &mut self,
        address: BxPhyAddress,
    ) -> Option<&'static mut dyn crate::memory::mmio::MmioDevice> {
        let device = self.cpu_mut().mmio.detach_device(address)?;
        self.cpu_mut().invalidate_host_memory_mappings();
        Some(device)
    }
}

// ─────────────────────────── mem_read / mem_write ───────────────────────────

impl<'a, T: crate::cpu::instrumentation::Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Read bytes from guest physical memory into the caller's buffer.
    /// Returns the number of bytes read (always `buf.len()` on success).
    /// Bypasses MMIO handlers — matches Unicorn `uc_mem_read` semantics.
    pub fn mem_read(&mut self, addr: BxPhyAddress, buf: &mut [u8]) -> Result<()> {
        let copied = self.memory.read_ram(addr, buf)?;
        if copied != buf.len() {
            return Err(Error::Memory(
                crate::memory::MemoryError::ReadPhysicalPage {
                    addr,
                    len: buf.len(),
                },
            ));
        }
        Ok(())
    }

    /// Read guest RAM by its offset in the RAM store instead of by physical
    /// address. Below 3 GiB an offset is its physical address; the RAM above
    /// sits from 4 GiB up, past the PCI hole (`bx_translate_gpa_to_linear`).
    /// Offsets `0..mem_size()` cover all of RAM exactly once, which is what a
    /// RAM image is.
    pub fn read_ram_image(
        &mut self,
        offset: crate::emulator::RamOffset,
        buf: &mut [u8],
    ) -> Result<()> {
        use crate::memory::memory_rusty_box::{bx_ram_stretch, bx_translate_linear_to_gpa};
        let crate::emulator::RamOffset(offset) = offset;
        let mut done = 0usize;
        while done < buf.len() {
            let at = offset
                .checked_add(u64::try_from(done)?)
                .ok_or(Error::Memory(
                    crate::memory::MemoryError::ReadPhysicalPage {
                        addr: bx_translate_linear_to_gpa(offset),
                        len: buf.len(),
                    },
                ))?;
            let stretch = bx_ram_stretch(at, buf.len() - done);
            self.mem_read(
                bx_translate_linear_to_gpa(at),
                &mut buf[done..done + stretch],
            )?;
            done += stretch;
        }
        Ok(())
    }

    #[cfg(feature = "alloc")]
    pub fn mem_read_vec(&mut self, addr: BxPhyAddress, size: usize) -> Result<Vec<u8>> {
        let mut v = alloc::vec![0u8; size];
        self.mem_read(addr, &mut v)?;
        Ok(v)
    }

    /// Write bytes to guest physical RAM, including swapped blocks.
    pub fn mem_write(&mut self, addr: BxPhyAddress, data: &[u8]) -> Result<()> {
        let copied = self.memory.write_ram(addr, data)?;
        if copied != data.len() {
            return Err(Error::Memory(
                crate::memory::MemoryError::WritePhysicalPage {
                    addr,
                    len: data.len(),
                },
            ));
        }
        Ok(())
    }

    pub fn mem_fill(&mut self, addr: BxPhyAddress, size: usize, byte: u8) -> Result<()> {
        let chunk = [byte; 4096];
        let mut offset = 0usize;
        while offset < size {
            let count = (size - offset).min(chunk.len());
            self.mem_write(
                addr.checked_add(u64::try_from(offset)?)
                    .ok_or(Error::Memory(
                        crate::memory::MemoryError::WritePhysicalPage { addr, len: size },
                    ))?,
                &chunk[..count],
            )?;
            offset += count;
        }
        Ok(())
    }

    /// Guest memory size in bytes.
    pub fn mem_size(&self) -> usize {
        self.memory.get_memory_len()
    }

    /// Set memory permissions for a physical address range.
    /// Creates the permissions bitmap on first call, sizing it to physical memory.
    pub fn mem_protect(
        &mut self,
        addr: BxPhyAddress,
        size: usize,
        perms: crate::cpu::instrumentation::MemPerms,
    ) {
        let mem_len = self.memory.get_memory_len();
        let pp = self.cpu_mut().page_permissions.get_or_insert_with(|| {
            crate::memory::permissions::PagePermissions::new(mem_len as u64)
        });
        pp.set(addr, size, perms);
    }

    // Typed helpers — reduce noise when loaders build page tables, GDT/IDT
    // entries, stack frames, or TEB/PEB scaffolding.

    pub fn mem_read_u8(&mut self, addr: BxPhyAddress) -> Result<u8> {
        let mut b = [0u8; 1];
        self.mem_read(addr, &mut b)?;
        Ok(b[0])
    }

    pub fn mem_read_u16_le(&mut self, addr: BxPhyAddress) -> Result<u16> {
        let mut b = [0u8; 2];
        self.mem_read(addr, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    pub fn mem_read_u32_le(&mut self, addr: BxPhyAddress) -> Result<u32> {
        let mut b = [0u8; 4];
        self.mem_read(addr, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    pub fn mem_read_u64_le(&mut self, addr: BxPhyAddress) -> Result<u64> {
        let mut b = [0u8; 8];
        self.mem_read(addr, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    pub fn mem_write_u8(&mut self, addr: BxPhyAddress, val: u8) -> Result<()> {
        self.mem_write(addr, &[val])
    }

    pub fn mem_write_u16_le(&mut self, addr: BxPhyAddress, val: u16) -> Result<()> {
        self.mem_write(addr, &val.to_le_bytes())
    }

    pub fn mem_write_u32_le(&mut self, addr: BxPhyAddress, val: u32) -> Result<()> {
        self.mem_write(addr, &val.to_le_bytes())
    }

    pub fn mem_write_u64_le(&mut self, addr: BxPhyAddress, val: u64) -> Result<()> {
        self.mem_write(addr, &val.to_le_bytes())
    }

    // ── Virtual (linear) memory access ──────────────────────────────────

    /// Translate a guest virtual address to guest physical address using
    /// the current page tables (CR3). Returns Err on page fault.
    ///
    /// Takes `&mut self` because the walk reads the guest's paging structures
    /// the same way an executing walk does — through the routed physical path,
    /// which can page a block back in under partial residency.
    pub fn virt_to_phys(&mut self, vaddr: BxLinAddress) -> Result<BxPhyAddress> {
        self.exec_ctx(0)
            .translate_linear_system_read(vaddr)
            .map_err(Error::Cpu)
    }

    /// Read bytes from guest VIRTUAL memory. Translates through current
    /// page tables, then reads from the resulting physical address.
    /// Handles page-crossing reads by translating each page separately.
    pub fn virt_read(&mut self, vaddr: BxLinAddress, buf: &mut [u8]) -> Result<()> {
        let mut offset = 0;
        while offset < buf.len() {
            let va = vaddr + offset as u64;
            let page_offset = va.page_offset() as usize;
            let chunk = (0x1000 - page_offset).min(buf.len() - offset);
            let pa = self.virt_to_phys(va)?;
            self.mem_read(pa, &mut buf[offset..offset + chunk])?;
            offset += chunk;
        }
        Ok(())
    }

    /// Read bytes from guest virtual memory using an explicit CR3 for
    /// translation instead of the current CR3. Useful for reading user-space
    /// strings after the kernel has swapped CR3 (KPTI).
    /// Long mode only. Returns `Err` on translation failure.
    pub fn virt_read_with_cr3(
        &mut self,
        vaddr: BxLinAddress,
        cr3: u64,
        buf: &mut [u8],
    ) -> Result<()> {
        let mut offset = 0;
        while offset < buf.len() {
            let va = vaddr + offset as u64;
            let page_offset = va.page_offset() as usize;
            let chunk = (0x1000 - page_offset).min(buf.len() - offset);
            let pa = self
                .exec_ctx(0)
                .translate_linear_with_cr3(va, cr3)
                .ok_or_else(|| Error::Memory(crate::memory::MemoryError::PageNotPresent))?;
            self.mem_read(pa, &mut buf[offset..offset + chunk])?;
            offset += chunk;
        }
        Ok(())
    }

    /// Write bytes to guest VIRTUAL memory. Translates through current
    /// page tables, then writes to the resulting physical address.
    /// Handles page-crossing writes by translating each page separately.
    pub fn virt_write(&mut self, vaddr: BxLinAddress, data: &[u8]) -> Result<()> {
        let mut offset = 0;
        while offset < data.len() {
            let va = vaddr + offset as u64;
            let page_offset = va.page_offset() as usize;
            let chunk = (0x1000 - page_offset).min(data.len() - offset);
            let pa = self.virt_to_phys(va)?;
            self.mem_write(pa, &data[offset..offset + chunk])?;
            offset += chunk;
        }
        Ok(())
    }

    /// Read bytes from guest virtual memory into a Vec.
    #[cfg(feature = "alloc")]
    pub fn virt_read_vec(&mut self, vaddr: BxLinAddress, size: usize) -> Result<Vec<u8>> {
        let mut v = alloc::vec![0u8; size];
        self.virt_read(vaddr, &mut v)?;
        Ok(v)
    }

    pub fn virt_read_u8(&mut self, vaddr: BxLinAddress) -> Result<u8> {
        let mut b = [0u8; 1];
        self.virt_read(vaddr, &mut b)?;
        Ok(b[0])
    }

    pub fn virt_read_u16_le(&mut self, vaddr: BxLinAddress) -> Result<u16> {
        let mut b = [0u8; 2];
        self.virt_read(vaddr, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    pub fn virt_read_u32_le(&mut self, vaddr: BxLinAddress) -> Result<u32> {
        let mut b = [0u8; 4];
        self.virt_read(vaddr, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    pub fn virt_read_u64_le(&mut self, vaddr: BxLinAddress) -> Result<u64> {
        let mut b = [0u8; 8];
        self.virt_read(vaddr, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    pub fn virt_write_u8(&mut self, vaddr: BxLinAddress, val: u8) -> Result<()> {
        self.virt_write(vaddr, &[val])
    }

    pub fn virt_write_u16_le(&mut self, vaddr: BxLinAddress, val: u16) -> Result<()> {
        self.virt_write(vaddr, &val.to_le_bytes())
    }

    pub fn virt_write_u32_le(&mut self, vaddr: BxLinAddress, val: u32) -> Result<()> {
        self.virt_write(vaddr, &val.to_le_bytes())
    }

    pub fn virt_write_u64_le(&mut self, vaddr: BxLinAddress, val: u64) -> Result<()> {
        self.virt_write(vaddr, &val.to_le_bytes())
    }

    /// Fill `size` bytes of guest virtual memory with `byte`.
    /// Translates through current page tables, handles page crossings.
    pub fn virt_fill(&mut self, vaddr: BxLinAddress, size: usize, byte: u8) -> Result<()> {
        let mut offset = 0;
        while offset < size {
            let va = vaddr + offset as u64;
            let page_offset = va.page_offset() as usize;
            let chunk = (0x1000 - page_offset).min(size - offset);
            let pa = self.virt_to_phys(va)?;
            self.mem_fill(pa, chunk, byte)?;
            offset += chunk;
        }
        Ok(())
    }
}

// ─────────────────────────── emu_start / emu_stop ───────────────────────────

impl<'a, T: crate::cpu::instrumentation::Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Obtain a cross-thread [`StopHandle`] that breaks the `emu_start` loop
    /// at its next batch boundary.
    #[cfg(feature = "alloc")]
    pub fn stop_handle(&self) -> StopHandle {
        StopHandle(self.stop_flag.clone())
    }

    /// Signal the running `emu_start` to stop. Call from within a hook
    /// callback (same thread that owns `&mut self`) or via `StopHandle` from
    /// another thread.
    pub fn emu_stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
    }

    /// Execute starting at `begin`. Every limit is optional — pass `None`
    /// for "no limit". Returns when:
    /// - RIP reaches `until` (if set)
    /// - `count` instructions have retired (if set) — exactly that many, not
    ///   approximately: a run with a count does not take the throughput path
    /// - `timeout` elapsed in virtual time (rounded up to a tick, checked at batch boundaries)
    /// - `emu_stop`/`StopHandle::stop` was called
    /// - CPU enters HLT/MWAIT with no pending interrupts
    /// - CPU enters the shutdown state — a triple fault does, on a machine
    ///   set up without firmware unless the configuration chose a reset
    ///   ([`OnTripleFault`](crate::params::OnTripleFault))
    #[cfg(feature = "alloc")]
    pub fn emu_start(
        &mut self,
        begin: u64,
        until: Option<u64>,
        timeout: Option<core::time::Duration>,
        count: Option<u64>,
    ) -> Result<EmuStopReason>
    where
        'a: 'static,
    {
        // Reset any prior stop signal and jump to entry.
        self.stop_flag.store(false, Ordering::Relaxed);
        self.cpu_mut().api_reg_write(X86Reg::Rip, begin);

        let deadline = timeout.map(|limit| {
            let ticks = limit
                .as_nanos()
                .saturating_mul(u128::from(self.config().ips.per_second()))
                .div_ceil(1_000_000_000);
            self.ticks()
                .saturating_add(u64::try_from(ticks).unwrap_or(u64::MAX))
        });

        // Counted from the boot processor's own retired-instruction counter,
        // not from what a batch reports. A multiprocessor batch reports elapsed
        // TIME — no single processor's instruction count describes a round in
        // which every processor got a quantum — and a caller asking to run N
        // instructions is asking about the processor it set RIP on.
        let started_at = self.cpu().icount_for_api();
        let executed_now = |machine: &Self| machine.cpu().icount_for_api() - started_at;
        const BATCH: u64 = 4096;

        // An address the caller wants execution to stop AT can only be
        // honoured by looking after every instruction: a batch that runs past
        // it leaves RIP somewhere else and the address is simply missed. So a
        // run that watches addresses single-steps, and one that does not keeps
        // the full batch. The caller opts into the cost by asking for the
        // precision.
        let watching_addresses = until.is_some() || !self.exit_set.is_empty();
        let stride = if watching_addresses { 1 } else { BATCH };

        // A limit the caller can count, or an address it watches, is honoured
        // one strict batch at a time. `step` holds its budget across as many
        // batches as it takes, and after each one it fast-forwards a halted
        // processor and delivers a pending 8259 vector, which moves RIP into a
        // handler before this loop can compare it with an address.
        // `step_exactly` runs one strict batch, with no fast-forward and no
        // 8259 delivery of its own, and returns; the loop re-measures the boot
        // processor's counter before asking for the next. `step_one` takes the
        // same path for a count of one.
        let bounded = watching_addresses || count.is_some() || deadline.is_some();

        loop {
            if self.stop_flag.load(Ordering::Relaxed) {
                return Ok(EmuStopReason::Stopped);
            }
            if count.is_some_and(|c| executed_now(self) >= c) {
                return Ok(EmuStopReason::CountExhausted);
            }
            if deadline.is_some_and(|end| self.ticks() >= end) {
                return Ok(EmuStopReason::TimedOut);
            }
            if self.cpu().is_in_shutdown() {
                return Ok(EmuStopReason::Shutdown);
            }

            let budget = match count {
                Some(c) => stride.min(c - executed_now(self)),
                None => stride,
            };
            let budget = deadline.map_or(budget, |end| budget.min(end - self.ticks()));
            let outcome = if bounded {
                self.step_exactly(budget)?
            } else {
                self.step(crate::emulator::RunBudget::Instructions(
                    rusty_box_core::InstructionCount::new(budget),
                ))?
            };

            // The addresses this wrapper watches are its own business, and they
            // outrank the batch's verdict: reaching `until` is why the caller
            // asked to run at all, so it is reported even on a batch that also
            // ran out of budget.
            if until.is_some_and(|a| self.cpu().rip() == a) {
                return Ok(EmuStopReason::ReachedUntil);
            }
            if !self.exit_set.is_empty() {
                let rip = self.cpu().rip();
                if self.exit_set.contains(rip) {
                    return Ok(EmuStopReason::ReachedExit(rip));
                }
            }

            // Everything else the batch already determined. Its stop reason
            // tells a guest power-off, a host stop, a shutdown and a halt
            // apart, which neither a retired-instruction count nor the CPU's
            // activity state can: a guest that powers off leaves the CPU
            // healthy, and a batch can retire nothing without being halted.
            match outcome.stop {
                // An engine refusal reaches a batch's verdict only when the
                // boundary's own error had nowhere to go; the flag it raised is
                // the same one this loop tests on entry, and answers `Stopped`
                // there. The fault itself travels as `CpuError::EngineFault`
                // out of `step_exactly`/`step` above, which is the path a
                // refusal takes on every machine that is running one.
                StopReason::GuestPowerOff | StopReason::StopRequested | StopReason::EngineFault => {
                    return Ok(EmuStopReason::Stopped);
                }
                StopReason::CpuShutdown => return Ok(EmuStopReason::Shutdown),
                StopReason::Halted => return Ok(EmuStopReason::Halted),
                StopReason::Breakpoint(hit) => return Ok(EmuStopReason::ReachedBreakpoint(hit)),
                StopReason::BudgetExhausted => {}
            }
        }
    }

    /// Execute exactly one instruction from the current RIP.
    #[cfg(feature = "alloc")]
    pub fn step_one(&mut self) -> Result<()>
    where
        'a: 'static,
    {
        self.stop_flag.store(false, Ordering::Relaxed);
        // The outcome is machine state the caller can read back at will — the
        // retired count through the CPU's instruction counter, the stop cause
        // through the activity state and the stop flag — so nothing is lost by
        // not returning it from a one-instruction step. It goes through the
        // strict path: `step` follows the instruction with its between-batch
        // work — a halt fast-forward and a pending 8259 vector's delivery —
        // which is more than one step.
        self.step_exactly(1)?;
        Ok(())
    }
}

// ─────────────────────────── CpuSetupMode builders ───────────────────────────

#[cfg(feature = "alloc")]
impl<'a, E: SliceEngine<()> + Default> Emulator<(), E> {
    /// Create a machine on a NAMED engine, with guest memory allocated but no
    /// BIOS loaded, pre-configured for the given CPU mode.
    ///
    /// `Emulator::<(), WhpEngine>::with_engine(config, CpuSetupMode::RealMode)`
    /// — the whole point being that the engine is spelled out.
    ///
    /// Two names rather than one generic function, because a defaulted type
    /// parameter binds its default in a TYPE and not in a path: written as
    /// `Emulator::new_with_mode(…)` into a `let` with no annotation there is
    /// nothing for the engine to be inferred from, so making that one generic
    /// would force every caller to name an engine it does not care about.
    /// [`Emulator::new_with_mode`] is this function with the interpreter
    /// named, and shares its body rather than repeating it.
    ///
    /// Returns `Box<Self>` because `Emulator` is ~1.4 MB — stack allocation
    /// would silently overflow on most platforms.
    pub fn with_engine(config: EmulatorConfig, mode: CpuSetupMode) -> Result<Box<Self>> {
        let mut emu = Self::with_tracer_factory(config, || (), CpuModel::default)?;
        // Minimal init: memory + CPU registers + async event flags. We skip
        // load_bios + pc_system.start etc. since the user will not run a BIOS.
        emu.init_memory_and_pc_system()?;
        emu.initialize_cpus_from_config()?;
        // Bring every configured CPU to reset state before applying the mode to the BSP.
        emu.reset(ResetReason::Hardware)?;
        emu.setup_cpu_mode(mode)?;
        Ok(emu)
    }
}

#[cfg(feature = "alloc")]
impl<'a> Emulator<()> {
    /// Create a new emulator with guest memory allocated but no BIOS loaded,
    /// pre-configured for the given CPU mode. See [`CpuSetupMode`].
    ///
    /// The interpreter's spelling of [`Emulator::with_engine`].
    pub fn new_with_mode(config: EmulatorConfig, mode: CpuSetupMode) -> Result<Box<Self>> {
        Self::with_engine(config, mode)
    }
}

#[cfg(feature = "alloc")]
impl<'a, T: crate::cpu::instrumentation::Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Create a new emulator pre-configured for the given CPU mode with a
    /// monomorphized tracer. Combines `new_with_instrumentation` + `setup_cpu_mode`.
    pub fn new_with_mode_and_instrumentation(
        config: EmulatorConfig,
        mode: CpuSetupMode,
        tracer: T,
    ) -> Result<Box<Self>>
    where
        E: Default,
    {
        let mut emu = Self::with_tracer(config, tracer, CpuModel::default())?;
        emu.init_memory_and_pc_system()?;
        emu.initialize_cpus_from_config()?;
        emu.reset(crate::cpu::ResetReason::Hardware)?;
        emu.setup_cpu_mode(mode)?;
        Ok(emu)
    }
}

impl<'a, T: crate::cpu::instrumentation::Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Reconfigure an existing emulator for the given CPU mode, skipping BIOS.
    /// The machine must already have memory and a PC system, which is what
    /// [`Emulator::new_with_mode`] arranges.
    ///
    /// A machine without firmware has nothing at its reset vector, so unless
    /// the configuration chose otherwise, a triple fault from here on shuts
    /// the processor down rather than resetting the machine
    /// ([`OnTripleFault`](crate::params::OnTripleFault)).
    pub fn setup_cpu_mode(&mut self, mode: CpuSetupMode) -> Result<()> {
        let on_triple_fault = self.config().cpu_params.on_triple_fault_without_firmware();
        for cpu_index in 0..self.cpu_count() {
            self.cpu_mut_at(cpu_index)
                .set_on_triple_fault(on_triple_fault);
        }
        match mode {
            CpuSetupMode::RealMode => self.setup_real_mode(),
            CpuSetupMode::Protected16 => self.setup_protected16(),
            CpuSetupMode::FlatProtected32 => self.setup_flat_protected32(),
            CpuSetupMode::FlatLong64 => self.setup_flat_long64(),
        }
    }

    /// Real mode with every segment based at zero, A20 enabled and EFLAGS
    /// sane — a machine where an address a caller loads code at is the address
    /// the guest fetches from.
    ///
    /// Reset alone is not enough, and the difference is not cosmetic. The
    /// architectural power-on value of CS is selector 0xF000 with base
    /// 0xFFFF0000, so a caller that loads code low and sets RIP fetches from
    /// the top of the ROM aperture instead. That aperture is filled with 0xFF,
    /// and `FF FF` is an invalid opcode, so such a guest takes #UD on its very
    /// first instruction and never executes a byte of what was loaded — while
    /// looking, from the outside, like a guest that ran and vectored somewhere.
    /// Every documented use of this mode (MBR, DOS binaries, real-mode
    /// shellcode) loads low, so the reset CS is wrong for all of them.
    fn setup_real_mode(&mut self) -> Result<()> {
        // Selector 0, base 0, the 64 KiB limit real mode gives every segment,
        // and 16-bit sizing on all six — Bochs cpu.cc `reset`. SS is the one
        // that bites: with B set, a push writes at ESP rather than SP, walks
        // straight off the 64 KiB limit and raises #SS, so the machine cannot
        // take an interrupt or make a call at all.
        self.cpu_mut().configure_real_segments();
        self.memory.set_a20_mask(A20Mask::OPEN);
        self.cpu_mut().set_rflags_for_api(0x0000_0202); // IF=1, bit1 reserved=1
        Ok(())
    }

    /// Build a minimal GDT, set descriptor caches, and switch to CR0.PE=1
    /// with 16-bit limits. Rarely used — most callers want `FlatProtected32`.
    fn setup_protected16(&mut self) -> Result<()> {
        self.install_flat_segments(FlatSegments::PROTECTED16)?;
        self.cpu_mut().enter_protected_mode_for_api();
        self.memory.set_a20_mask(A20Mask::OPEN);
        self.cpu_mut().set_rflags_for_api(0x0000_0202);
        Ok(())
    }

    /// Flat 32-bit protected mode: CR0.PE=1, segments base=0 limit=4GB,
    /// 32-bit default operand/address size.
    fn setup_flat_protected32(&mut self) -> Result<()> {
        self.install_flat_segments(FlatSegments::FLAT_PROTECTED32)?;
        self.cpu_mut().enter_protected_mode_for_api();
        self.memory.set_a20_mask(A20Mask::OPEN);
        self.cpu_mut().set_rflags_for_api(0x0000_0202);
        Ok(())
    }

    /// Flat 64-bit long mode with identity-mapped 2 MiB pages at CR3.
    /// Suitable for PE64, ELF64, kernel snapshots.
    fn setup_flat_long64(&mut self) -> Result<()> {
        // Page-table layout: from 0x1000 we place PML4, PDPT, then 4 PDs
        // (each covering 1 GiB, giving 4 GiB of identity-mapped RAM).
        const PML4: BxPhyAddress = BxPhyAddress::new(0x1000);
        const PDPT: BxPhyAddress = BxPhyAddress::new(0x2000);
        const PD0: BxPhyAddress = BxPhyAddress::new(0x3000);

        // PML4[0] = PDPT | P | RW
        self.mem_write_u64_le(PML4, PDPT.get() | 0x3)?;

        // PDPT[0..4] = PD_i | P | RW  (covers 4 GiB)
        for i in 0..4u64 {
            self.mem_write_u64_le(PDPT + i * 8, (PD0 + i * 0x1000).get() | 0x3)?;
        }

        // Each PD has 512 entries of 2 MiB pages: P | RW | PS
        for i in 0..4u64 {
            let pd = PD0 + i * 0x1000;
            for j in 0..512u64 {
                let phys = (i * 512 + j) * 0x0020_0000;
                self.mem_write_u64_le(pd + j * 8, phys | 0x83)?;
            }
        }

        self.install_flat_segments(FlatSegments::FLAT_LONG64)?;
        self.cpu_mut().enter_long_mode_for_api(PML4.get());
        self.memory.set_a20_mask(A20Mask::OPEN);
        self.cpu_mut().set_rflags_for_api(0x0000_0202);
        Ok(())
    }

    /// Install a flat GDT at 0x800 and load every segment's descriptor cache
    /// from the same description, so the two can never disagree about the
    /// machine they describe.
    ///
    /// Both halves in one place is the point. A guest that reloads a segment
    /// register reads the GDT; everything before that runs off the caches.
    /// When the two were written independently, a 16-bit setup handed its
    /// guest 16-bit caches over 32-bit descriptors, and the machine changed
    /// width the first time it touched its own segments.
    fn install_flat_segments(&mut self, segments: FlatSegments) -> Result<()> {
        for (index, descriptor) in segments.gdt().into_iter().enumerate() {
            self.mem_write_u64_le(FlatSegments::GDT_BASE + (index * 8) as u64, descriptor)?;
        }
        self.cpu_mut()
            .configure_flat_segments(segments, FlatSegments::GDT_BASE);
        Ok(())
    }
}

// ─────────────────────────── Tests ───────────────────────────

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::emulator::MemorySize;
    use crate::iodev::serial::SERIAL_PORT_COUNT;

    /// Reg read/write round-trip on a fresh emulator.
    #[test]
    fn reg_read_write_round_trip() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let config = EmulatorConfig::default();
                let mut emu = Emulator::new(config).unwrap();
                emu.reg_write(X86Reg::Rax, 0xDEAD_BEEF_CAFE_BABE);
                assert_eq!(emu.reg_read(X86Reg::Rax), 0xDEAD_BEEF_CAFE_BABE);
                assert_eq!(emu.reg_read(X86Reg::Eax), 0xCAFE_BABE);
                assert_eq!(emu.reg_read(X86Reg::Ax), 0xBABE);
                assert_eq!(emu.reg_read(X86Reg::Al), 0xBE);
                assert_eq!(emu.reg_read(X86Reg::Ah), 0xBA);
                emu.reg_write(X86Reg::Rip, 0x1234);
                assert_eq!(emu.reg_read(X86Reg::Rip), 0x1234);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// mem_write then mem_read returns the same bytes.
    #[test]
    fn mem_read_write_round_trip() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let config = EmulatorConfig::default();
                let mut emu = Emulator::new(config).unwrap();
                emu.initialize().unwrap();
                let data: [u8; 16] = [
                    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D,
                    0x0E, 0x0F, 0x10,
                ];
                emu.mem_write(BxPhyAddress::new(0x20_000), &data).unwrap();
                let mut buf = [0u8; 16];
                emu.mem_read(BxPhyAddress::new(0x20_000), &mut buf).unwrap();
                assert_eq!(buf, data);

                // Typed helpers
                emu.mem_write_u64_le(BxPhyAddress::new(0x20_000), 0xCAFE_BABE_DEAD_BEEF)
                    .unwrap();
                assert_eq!(
                    emu.mem_read_u64_le(BxPhyAddress::new(0x20_000)).unwrap(),
                    0xCAFE_BABE_DEAD_BEEF
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// StopHandle is Send + Sync + Clone. Static assertion.
    #[test]
    fn stop_handle_trait_bounds() {
        fn assert_send_sync<T: Send + Sync + Clone>() {}
        assert_send_sync::<StopHandle>();
    }

    /// Emulator is Send. Static assertion that `stop_handle` returns the
    /// Arc<AtomicBool> backing store (not a borrow).
    #[test]
    fn stop_handle_stops_flag() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let config = EmulatorConfig::default();
                let emu = Emulator::new(config).unwrap();
                let handle = emu.stop_handle();
                assert!(!handle.is_stopping());
                handle.stop();
                assert!(handle.is_stopping());
                assert!(emu.stop_flag.load(Ordering::Relaxed));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// CpuSetupMode::FlatProtected32 puts the CPU into PM with flat segments.
    #[test]
    fn flat_protected32_setup() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let cfg = EmulatorConfig::default();
                let emu = Emulator::new_with_mode(cfg, CpuSetupMode::FlatProtected32).unwrap();
                // CR0.PE should be set
                let cr0 = emu.reg_read(X86Reg::Cr0);
                assert!(
                    cr0 & 0x1 != 0,
                    "CR0.PE not set after FlatProtected32 setup: {:#x}",
                    cr0
                );
                // CS should be 0x08, DS 0x10
                assert_eq!(emu.reg_read(X86Reg::Cs), 0x08);
                assert_eq!(emu.reg_read(X86Reg::Ds), 0x10);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// CpuSetupMode::FlatLong64 enables CR0.PG, CR4.PAE, EFER.LME/LMA, CS.L=1.
    #[test]
    fn flat_long64_setup() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let cfg = EmulatorConfig::default();
                let emu = Emulator::new_with_mode(cfg, CpuSetupMode::FlatLong64).unwrap();
                let cr0 = emu.reg_read(X86Reg::Cr0);
                assert!(cr0 & 0x1 != 0, "CR0.PE not set");
                assert!(cr0 & 0x8000_0000 != 0, "CR0.PG not set: {:#x}", cr0);
                let cr4 = emu.reg_read(X86Reg::Cr4);
                assert!(cr4 & (1 << 5) != 0, "CR4.PAE not set: {:#x}", cr4);
                let efer = emu.reg_read(X86Reg::Efer);
                assert!(efer & (1 << 8) != 0, "EFER.LME not set: {:#x}", efer);
                assert!(efer & (1 << 10) != 0, "EFER.LMA not set: {:#x}", efer);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// FPU register round-trip: write FP80 bytes, read back.
    #[test]
    fn fpu_reg_round_trip() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let cfg = EmulatorConfig::default();
                let mut emu = Emulator::new(cfg).unwrap();
                let val: [u8; 10] = [1, 2, 3, 4, 5, 6, 7, 8, 0x00, 0x40]; // ~2.0 in FP80
                emu.reg_write_fp80(X86Reg::Fpr0, val);
                let read_back = emu.reg_read_fp80(X86Reg::Fpr0);
                assert_eq!(read_back, val, "FPU ST(0) round-trip failed");
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// XMM register round-trip.
    #[test]
    fn xmm_reg_round_trip() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let cfg = EmulatorConfig::default();
                let mut emu = Emulator::new(cfg).unwrap();
                let val: [u8; 16] = [
                    0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE, 0x01, 0x02, 0x03, 0x04, 0x05,
                    0x06, 0x07, 0x08,
                ];
                emu.reg_write_xmm(X86Reg::Xmm5, val);
                assert_eq!(
                    emu.reg_read_xmm(X86Reg::Xmm5),
                    val,
                    "XMM5 round-trip failed"
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// YMM register round-trip (256-bit).
    #[test]
    fn ymm_reg_round_trip() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let cfg = EmulatorConfig::default();
                let mut emu = Emulator::new(cfg).unwrap();
                let mut val = [0u8; 32];
                for (i, b) in val.iter_mut().enumerate() {
                    *b = i as u8;
                }
                emu.reg_write_ymm(X86Reg::Ymm3, val);
                assert_eq!(
                    emu.reg_read_ymm(X86Reg::Ymm3),
                    val,
                    "YMM3 round-trip failed"
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn vperm2f128_ubuntu_sha512_bytes_execute_bochs_ordering() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let cfg = EmulatorConfig::default();
                let mut emu = Emulator::new_with_mode(cfg, CpuSetupMode::FlatLong64).unwrap();
                let code_addr = 0x20_0000;

                // CR4.OSFXSR | CR4.OSXSAVE, then XSETBV to put XCR0 at
                // FPU|SSE|YMM. Both are needed: with CR4.OSXSAVE set but XCR0
                // still at its reset value, every AVX instruction #UDs — that is
                // what Bochs proc_ctrl.cc `BxNoAVX` tests, and rusty_box applies the same
                // gate at icache fill.
                emu.reg_write(
                    X86Reg::Cr4,
                    emu.reg_read(X86Reg::Cr4) | (1 << 9) | (1 << 18),
                );
                emu.reg_write(X86Reg::Rax, 0x7);
                emu.reg_write(X86Reg::Rcx, 0);
                emu.reg_write(X86Reg::Rdx, 0);
                emu.mem_write(BxPhyAddress::new(code_addr), &[0x0F, 0x01, 0xD1])
                    .unwrap();
                emu.emu_start(code_addr, None, None, Some(1)).unwrap();

                let mut ymm6 = [0u8; 32];
                let mut ymm7 = [0u8; 32];
                for i in 0..32 {
                    ymm6[i] = 0x20 + i as u8;
                    ymm7[i] = 0xA0 + i as u8;
                }
                emu.reg_write_ymm(X86Reg::Ymm6, ymm6);
                emu.reg_write_ymm(X86Reg::Ymm7, ymm7);

                emu.mem_write(
                    BxPhyAddress::new(code_addr),
                    &[0xC4, 0xE3, 0x45, 0x06, 0xC6, 0x03],
                )
                .unwrap();
                emu.emu_start(code_addr, None, None, Some(1)).unwrap();

                let mut expected = [0u8; 32];
                expected[..16].copy_from_slice(&ymm6[16..32]);
                expected[16..32].copy_from_slice(&ymm7[..16]);
                assert_eq!(emu.reg_read_ymm(X86Reg::Ymm0), expected);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// ExitSet basic operations.
    #[test]
    fn exit_set_operations() {
        use crate::cpu::instrumentation::ExitSet;
        let mut es = ExitSet::new();
        assert!(es.is_empty());
        assert!(es.add(0x1000));
        assert!(es.add(0x2000));
        assert!(!es.is_empty());
        assert!(es.contains(0x1000));
        assert!(es.contains(0x2000));
        assert!(!es.contains(0x3000));
        assert!(es.remove(0x1000));
        assert!(!es.contains(0x1000));
        es.clear();
        assert!(es.is_empty());
    }

    /// Multiple exits via set_exits.
    #[test]
    fn exit_set_bulk() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let cfg = EmulatorConfig::default();
                let mut emu = Emulator::new(cfg).unwrap();
                emu.set_exits(&[0x1000, 0x2000, 0x3000]);
                emu.remove_exit(0x2000);
                emu.add_exit(0x4000);
                emu.clear_exits();
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// Memory permissions basic operations.
    #[test]
    fn mem_permissions_basic() {
        use crate::cpu::instrumentation::MemPerms;
        use crate::memory::permissions::PagePermissions;
        let mut pp = PagePermissions::new(0x10_0000); // 1MB
        // Default: all permissions
        assert!(pp.check(BxPhyAddress::new(0x1000), MemPerms::READ));
        assert!(pp.check(BxPhyAddress::new(0x1000), MemPerms::WRITE));
        assert!(pp.check(BxPhyAddress::new(0x1000), MemPerms::EXEC));
        // Restrict to read-only
        pp.set(BxPhyAddress::new(0x1000), 0x1000, MemPerms::READ);
        assert!(pp.check(BxPhyAddress::new(0x1000), MemPerms::READ));
        assert!(!pp.check(BxPhyAddress::new(0x1000), MemPerms::WRITE));
        assert!(!pp.check(BxPhyAddress::new(0x1000), MemPerms::EXEC));
    }

    /// A UART handle exists for exactly the ports this machine built.
    ///
    /// The architecture has four COM ports and this machine builds one, as
    /// Bochs does with only `com1: enabled=1`. A handle for one of the other
    /// three would drain an empty buffer for ever and read as "the guest has
    /// sent nothing", which is not what a host asked.
    #[test]
    fn serial_handle_covers_exactly_the_ports_this_machine_built() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let mut emu = Emulator::new(EmulatorConfig::default()).unwrap();
                let built = emu.device_manager.serial.configured_port_count();
                assert!(
                    (1..=SERIAL_PORT_COUNT).contains(&built),
                    "a PC has at least COM1 and at most four UARTs, not {built}"
                );
                for port in 0..built {
                    assert!(
                        emu.serial(port).is_some(),
                        "COM{} is built and must be reachable",
                        port + 1
                    );
                }
                for port in built..SERIAL_PORT_COUNT {
                    assert!(
                        emu.serial(port).is_none(),
                        "COM{} was not built and must not hand out a handle",
                        port + 1
                    );
                }
                assert!(emu.serial(SERIAL_PORT_COUNT).is_none());
                assert!(emu.serial(usize::MAX).is_none());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    const COM1_RBR: crate::iodev::IoPort = crate::iodev::IoPort::new(0x03F8);
    const COM1_FCR: crate::iodev::IoPort = crate::iodev::IoPort::new(0x03FA);
    const COM1_LSR: crate::iodev::IoPort = crate::iodev::IoPort::new(0x03FD);
    const LSR_DATA_READY: u32 = 0x01;
    const LSR_OVERRUN: u32 = 0x02;

    /// Read COM1 the way a guest's driver does, until the receiver is empty,
    /// failing on an overrun.
    fn read_com1(emu: &mut Emulator<()>, received: &mut Vec<u8>) {
        loop {
            let lsr = emu.device_manager.serial.read(COM1_LSR, 1);
            assert_eq!(lsr & LSR_OVERRUN, 0, "host input overran the receiver");
            if lsr & LSR_DATA_READY == 0 {
                return;
            }
            received.push(emu.device_manager.serial.read(COM1_RBR, 1) as u8);
        }
    }

    /// A line far longer than the 16-byte receive FIFO reaches the guest
    /// whole, in order and without an overrun: the UART takes what it has
    /// room for at each pump and the rest waits, as Bochs serial.cc
    /// `rx_timer` reads its backend only while the receiver has room.
    #[test]
    fn serial_send_is_paced_by_the_guest_reading_its_receiver() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let mut emu = Emulator::new(EmulatorConfig::default()).unwrap();
                emu.initialize().unwrap();
                emu.reset(ResetReason::Hardware).unwrap();
                // FIFO on, as a 16550A driver sets it.
                emu.device_manager.serial.write(COM1_FCR, 0x01, 1);
                let line: Vec<u8> = (0..100u8).map(|i| b'a' + i % 26).collect();
                let sent = emu.serial(0).expect("COM1 is built").send(&line);
                assert_eq!(sent, line.len(), "an idle port takes a whole line");

                let mut received = Vec::new();
                read_com1(&mut emu, &mut received);
                assert!(
                    received.is_empty(),
                    "bytes reach the UART at an input pump, not at the send"
                );
                emu.pump_gui_input();
                read_com1(&mut emu, &mut received);
                assert_eq!(received.len(), 16, "one pump fills the FIFO and no more");
                for _ in 0..10 {
                    emu.pump_gui_input();
                    read_com1(&mut emu, &mut received);
                }
                assert_eq!(received, line);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// A guest that stops reading makes `send` take less than it was given,
    /// and the count is the resume point: sending the rest once the guest
    /// has read delivers every byte exactly once, in order.
    #[test]
    fn a_short_serial_send_is_the_point_to_resume_from() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let mut emu = Emulator::new(EmulatorConfig::default()).unwrap();
                emu.initialize().unwrap();
                emu.reset(ResetReason::Hardware).unwrap();
                emu.device_manager.serial.write(COM1_FCR, 0x01, 1);
                let burst: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();

                let mut offset = 0;
                let mut refusals = 0;
                let mut received = Vec::new();
                while received.len() < burst.len() {
                    let sent = emu.serial(0).expect("COM1 is built").send(&burst[offset..]);
                    if offset + sent < burst.len() {
                        refusals += 1;
                    }
                    offset += sent;
                    emu.pump_gui_input();
                    read_com1(&mut emu, &mut received);
                }
                assert!(
                    refusals > 0,
                    "the burst never met the bound it exists to test"
                );
                assert_eq!(received, burst);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// Port 0xE9 is unclaimed on a machine built with the defaults, as on a
    /// Bochs machine whose configuration leaves `port_e9_hack` off: guest
    /// code that reads it to find a console reads all ones, its writes go
    /// nowhere, and the host is offered no handle onto a stream that would
    /// never fill.
    #[test]
    fn the_debug_console_is_off_unless_the_machine_turns_it_on() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let mut emu =
                    Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatLong64)
                        .unwrap();
                let code_addr = 0x20_0000;

                // in al,0xe9; mov bl,al; mov al,'X'; out 0xe9,al
                emu.mem_write(
                    BxPhyAddress::new(code_addr),
                    &[0xE4, 0xE9, 0x88, 0xC3, 0xB0, b'X', 0xE6, 0xE9],
                )
                .unwrap();
                emu.emu_start(code_addr, None, None, Some(4)).unwrap();

                assert_eq!(
                    emu.reg_read(X86Reg::Rbx) & 0xFF,
                    0xFF,
                    "an unclaimed port reads all ones, so guest code finds no console"
                );
                assert!(
                    emu.debug_port().is_none(),
                    "there is no console to drain on a machine that has none"
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// With the console on, guest code that reads port 0xE9 finds the
    /// console — the read answers 0xE9, Bochs's detection convention — and
    /// every byte it writes comes back out of the debug-port handle in write
    /// order. A word write hands over its low byte, as Bochs's
    /// `putchar(value)` does.
    ///
    /// Asserts the guest-visible property (doctrine R9) rather than the
    /// buffer that carries it: the guest executes real `IN` and `OUT`
    /// instructions and the host reads them through the public role handle,
    /// so a mis-wired handle or a lost byte fails here.
    #[test]
    fn debug_port_handle_returns_guest_written_bytes() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let config = EmulatorConfig {
                    port_e9_hack: crate::iodev::PortE9Hack::On,
                    ..EmulatorConfig::default()
                };
                let mut emu = Emulator::new_with_mode(config, CpuSetupMode::FlatLong64).unwrap();
                let code_addr = 0x20_0000;

                emu.mem_write(
                    BxPhyAddress::new(code_addr),
                    &[
                        0xE4, 0xE9, // in al, 0xe9
                        0x88, 0xC3, // mov bl, al
                        0xB0, b'O', // mov al, 'O'
                        0xE6, 0xE9, // out 0xe9, al
                        0x66, 0xB8, b'K', b'!', // mov ax, '!K'
                        0x66, 0xE7, 0xE9, // out 0xe9, ax
                    ],
                )
                .unwrap();
                emu.emu_start(code_addr, None, None, Some(6)).unwrap();

                assert_eq!(
                    emu.reg_read(X86Reg::Rbx) & 0xFF,
                    0xE9,
                    "a guest that reads port 0xE9 must find the console"
                );
                let out: Vec<u8> = emu
                    .debug_port()
                    .expect("the console is on")
                    .take_output()
                    .collect();
                assert_eq!(out, b"OK", "port-0xE9 writes must survive in order");

                // Draining is destructive — a second read sees nothing new.
                assert!(
                    emu.debug_port()
                        .expect("the console is on")
                        .take_output()
                        .next()
                        .is_none()
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// MMIO registry map/unmap.
    #[test]
    fn mmio_registry_map_unmap() {
        use crate::memory::mmio::MmioRegistry;
        let mut reg = MmioRegistry::new();
        assert!(reg.is_empty());
        reg.map(
            BxPhyAddress::new(0xFEC0_0000),
            0x1000,
            Box::new(|_addr, _size| 0),
            Box::new(|_addr, _size, _val| {}),
        );
        assert!(!reg.is_empty());
        assert!(reg.find_mut(BxPhyAddress::new(0xFEC0_0000)).is_some());
        assert!(reg.find_mut(BxPhyAddress::new(0xFEC0_0FFF)).is_some());
        assert!(reg.find_mut(BxPhyAddress::new(0xFEC0_1000)).is_none()); // past end
        reg.unmap(BxPhyAddress::new(0xFEC0_0000), 0x1000);
        assert!(reg.is_empty());
    }

    /// Guest RAM larger than host RAM, with code and data in different guest
    /// blocks: every data access relocates a block, and the code block itself
    /// is a legal eviction victim. Forward progress here rests on the residency
    /// epoch (memory/mod.rs `swap_epoch`) retiring the stale fetch window.
    ///
    /// `setup_flat_long64` owns 0x1000..0x6000 for the page tables, so guest
    /// code goes above them — code written over the PML4 unmaps the address it
    /// is executing from and triple-faults before any of this is exercised.
    #[test]
    fn swap_regime_executes_across_blocks() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                const MIB: usize = 1024 * 1024;
                // 4 MiB guest over 2 MiB host = two resident 1 MiB slots.
                let cfg = EmulatorConfig {
                    memory: MemorySize::partially_resident(4 * MIB, 2 * MIB),
                    memory_block_size: MIB,
                    ..Default::default()
                };
                let mut emu = Emulator::new_with_mode(cfg, CpuSetupMode::FlatLong64).unwrap();
                let code = 0x10000u64;
                let resident_epoch = emu.memory.swap_epoch();
                emu.mem_write(
                    BxPhyAddress::new(code),
                    &[
                        0x8A, 0x04, 0x25, 0x00, 0x00, 0x10,
                        0x00, // mov al,[0x100000] (block 1)
                        0x8A, 0x04, 0x25, 0x00, 0x00, 0x20,
                        0x00, // mov al,[0x200000] (block 2)
                        0xBB, 0xED, 0x5E, 0x00, 0x00, // mov ebx,0x5EED
                        0xF4, // hlt
                    ],
                )
                .unwrap();
                assert_eq!(
                    emu.emu_start(code, None, None, Some(8)).unwrap(),
                    EmuStopReason::Halted
                );
                assert_eq!(emu.reg_read(X86Reg::Ebx), 0x5EED);
                assert!(
                    emu.memory.swap_epoch() > resident_epoch,
                    "the run must actually have relocated blocks, else this \
                     configuration is not testing the swap regime at all"
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// The same regime driven hard: four times as many guest blocks as resident
    /// slots, in a loop, so the code block is evicted and reloaded repeatedly
    /// and every data byte makes a round trip through the overflow file.
    #[test]
    fn swap_regime_survives_repeated_code_block_eviction() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                const MIB: usize = 1024 * 1024;
                // 8 MiB guest over 2 MiB host = eight blocks, two slots.
                let cfg = EmulatorConfig {
                    memory: MemorySize::partially_resident(8 * MIB, 2 * MIB),
                    memory_block_size: MIB,
                    ..Default::default()
                };
                let mut emu = Emulator::new_with_mode(cfg, CpuSetupMode::FlatLong64).unwrap();

                // One marker per non-code block, so a byte that survives an
                // eviction round trip is the only way to read it back.
                for block in 1..8u64 {
                    emu.mem_write_u8(
                        BxPhyAddress::new(block * MIB as u64),
                        0x10 * block as u8 + block as u8,
                    )
                    .unwrap();
                }

                let code = 0x10000u64;
                let mut program = vec![0xB9, 0x03, 0x00, 0x00, 0x00]; // mov ecx,3
                for block in 1..8u64 {
                    // mov al,[block * 1 MiB]
                    program.extend_from_slice(&[0x8A, 0x04, 0x25]);
                    program.extend_from_slice(&((block * MIB as u64) as u32).to_le_bytes());
                }
                program.extend_from_slice(&[0xFF, 0xC9]); // dec ecx
                let back = -((program.len() + 2 - 5) as i64) as i8; // to the loop top
                program.extend_from_slice(&[0x75, back as u8]); // jnz top
                program.extend_from_slice(&[0xBB, 0xED, 0x5E, 0x00, 0x00]); // mov ebx,0x5EED
                program.push(0xF4); // hlt
                emu.mem_write(BxPhyAddress::new(code), &program).unwrap();

                assert_eq!(
                    emu.emu_start(code, None, None, Some(200)).unwrap(),
                    EmuStopReason::Halted
                );
                assert_eq!(emu.reg_read(X86Reg::Ebx), 0x5EED);
                assert_eq!(
                    emu.reg_read(X86Reg::Ecx),
                    0,
                    "the loop must have run to zero"
                );
                assert_eq!(
                    emu.reg_read(X86Reg::Rax) & 0xFF,
                    0x77,
                    "the last load must read the marker its block was swapped out with"
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// The two residency topologies the tests above do not reach: a single
    /// resident slot, where code, page tables and operands all take turns in
    /// the same 1 MiB of host RAM; and code living in a guest block that is
    /// neither block 0 nor the block holding the page tables, so one fetch
    /// needs the page-table block and the code block resident in sequence.
    ///
    /// Capacity 1 is the interesting bound: every fetch is guaranteed to evict
    /// what the previous access just paged in, so nothing but the epoch
    /// handshake keeps the loop moving forward.
    #[test]
    fn swap_regime_converges_at_minimum_residency() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                const MIB: usize = 1024 * 1024;
                // (guest MiB, host MiB, code address, marker address, marker)
                let cases = [
                    (4usize, 1usize, 0x10000u64, 3 * MIB as u64, 0x33u8),
                    (8, 2, 5 * MIB as u64 + 0x10000, 7 * MIB as u64, 0x77),
                ];
                for (guest_mib, host_mib, code, marker_addr, marker) in cases {
                    let cfg = EmulatorConfig {
                        memory: MemorySize::partially_resident(guest_mib * MIB, host_mib * MIB),
                        memory_block_size: MIB,
                        ..Default::default()
                    };
                    let mut emu = Emulator::new_with_mode(cfg, CpuSetupMode::FlatLong64).unwrap();
                    emu.mem_write_u8(BxPhyAddress::new(marker_addr), marker)
                        .unwrap();
                    let far = (marker_addr as u32).to_le_bytes();
                    let mut program = vec![
                        0xB9, 0x02, 0x00, 0x00, 0x00, // mov ecx,2
                        0x8A, 0x04, 0x25, 0x00, 0x00, 0x10, 0x00, // mov al,[0x100000]
                        0x8A, 0x04, 0x25, // mov al,[marker]
                    ];
                    program.extend_from_slice(&far);
                    program.extend_from_slice(&[
                        0xFF, 0xC9, // dec ecx
                        0x75, 0xF3, // jnz back to the first load
                        0xBB, 0xED, 0x5E, 0x00, 0x00, // mov ebx,0x5EED
                        0xF4, // hlt
                    ]);
                    emu.mem_write(BxPhyAddress::new(code), &program).unwrap();

                    assert_eq!(
                        emu.emu_start(code, None, None, Some(100)).unwrap(),
                        EmuStopReason::Halted,
                        "{guest_mib} MiB guest over {host_mib} MiB host must still retire"
                    );
                    assert_eq!(emu.reg_read(X86Reg::Ebx), 0x5EED);
                    assert_eq!(
                        emu.reg_read(X86Reg::Rax) & 0xFF,
                        u64::from(marker),
                        "the marker must survive its block's eviction round trip"
                    );
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// An instruction whose own bytes straddle a guest-block boundary, at every
    /// residency from one slot to full. This is the `boundary_fetch` path: it
    /// copies the head of the instruction out of the current window, then calls
    /// `prefetch` again for the tail — a call that may itself relocate blocks
    /// while the instruction is half-fetched.
    ///
    /// The 2 MiB mark is the boundary to use: it crosses a 4 KiB page, a 2 MiB
    /// large page and a 1 MiB guest block at once. The 1 MiB mark would not —
    /// it is the top of the legacy 0xA0000..0xFFFFF VGA/BIOS window, which is
    /// not plain RAM, so code placed there never lands.
    #[test]
    fn swap_regime_fetches_instruction_across_a_block_boundary() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                const MIB: usize = 1024 * 1024;
                for host_mib in [1usize, 2, 4] {
                    let cfg = EmulatorConfig {
                        memory: MemorySize::partially_resident(4 * MIB, host_mib * MIB),
                        memory_block_size: MIB,
                        ..Default::default()
                    };
                    let mut emu = Emulator::new_with_mode(cfg, CpuSetupMode::FlatLong64).unwrap();
                    emu.mem_write_u8(BxPhyAddress::new(3 * MIB as u64), 0x33)
                        .unwrap();
                    // The load ends at 2 MiB - 2, so `mov ebx,imm32` straddles
                    // the block 1 / block 2 boundary and the HLT lands past it.
                    let code = 2 * MIB as u64 - 9;
                    emu.mem_write(
                        BxPhyAddress::new(code),
                        &[
                            0x8A, 0x04, 0x25, 0x00, 0x00, 0x30, 0x00, // mov al,[0x300000]
                            0xBB, 0xED, 0x5E, 0x00, 0x00, // mov ebx,0x5EED (straddles)
                            0xF4, // hlt
                        ],
                    )
                    .unwrap();
                    assert_eq!(
                        emu.emu_start(code, None, None, Some(20)).unwrap(),
                        EmuStopReason::Halted,
                        "{host_mib} MiB host: the split instruction must retire"
                    );
                    assert_eq!(
                        emu.reg_read(X86Reg::Ebx),
                        0x5EED,
                        "{host_mib} MiB host: the immediate comes from the second block"
                    );
                    assert_eq!(emu.reg_read(X86Reg::Rax) & 0xFF, 0x33);
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// A triple fault raised while FETCHING (not while executing) still stops
    /// the CPU. Writing code over the PML4 unmaps the very page RIP points at,
    /// so the fetch page walk faults, delivering #PF faults again on the IDT
    /// read, and the resulting #DF faults once more: shutdown before a single
    /// instruction retires.
    ///
    /// Bochs signals this through `enter_sleep_state` (proc_ctrl.cc), which
    /// raises the generic `async_event` flag so the top of `cpu_loop` observes
    /// the non-ACTIVE activity state no matter which longjmp arrived there.
    ///
    /// A machine set up straight into long mode has no firmware to reset
    /// into, so with nothing chosen its triple fault shuts the processor down
    /// rather than taking Bochs's default reset (`OnTripleFault`).
    #[test]
    fn triple_fault_during_fetch_reports_shutdown() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                const MIB: usize = 1024 * 1024;
                let cfg = EmulatorConfig {
                    memory: MemorySize::bytes(4 * MIB),
                    memory_block_size: MIB,
                    ..Default::default()
                };
                let mut emu = Emulator::new_with_mode(cfg, CpuSetupMode::FlatLong64).unwrap();
                // 0x1000 is the PML4 root: this write makes PML4[0] non-present.
                let code = 0x1000u64;
                emu.mem_write(
                    BxPhyAddress::new(code),
                    &[0xBB, 0xED, 0x5E, 0x00, 0x00, 0xF4],
                )
                .unwrap();
                assert_eq!(
                    emu.emu_start(code, None, None, Some(8)).unwrap(),
                    EmuStopReason::Shutdown,
                    "a triple fault during instruction fetch must stop the CPU"
                );
                assert!(emu.cpu().is_in_shutdown());
                // Bochs `enter_sleep_state` clears IF for SHUTDOWN, so nothing
                // but NMI/SMI/INIT can wake the CPU again.
                assert_eq!(
                    emu.reg_read(X86Reg::Eflags) & 0x200,
                    0,
                    "shutdown must mask interrupts"
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
