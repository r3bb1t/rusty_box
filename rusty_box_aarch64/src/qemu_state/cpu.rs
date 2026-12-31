//! `vmstate_arm_cpu` v22 in QEMU 11.2.0 `target/arm/machine.c`.

use core::fmt;

use rusty_box_core::snap::qemu::{
    DeviceSection, DeviceSubsection, FramingFault, MigrationSectionVersion, SectionReader,
};
use rusty_box_core::snap::{ItemCount, ItemLimit, SnapError, SnapRead, SnapWrite, StreamResult};
use rusty_box_core::{ClockHz, VmClock, VmInstant};

use super::platform::ArmExecutionState;
use crate::cpu::{Cpu, CpuConfig, CpuModel, NoEl2, Reg};
use crate::{CounterRate, El, Pstate, SysReg};

const CPU: &[u8] = b"cpu";
const VFP: &[u8] = b"cpu/vfp";
const FPCR_FPSR: &[u8] = b"cpu/vfp/fpcr_fpsr";
const IRQ_LINE_STATE: &[u8] = b"cpu/irq-line-state";
const WFXT_TIMER: &[u8] = b"cpu/wfxt-timer";
const SYNDROME64: &[u8] = b"cpu/syndrome64";
const PSTATE64: &[u8] = b"cpu/pstate64";
const EVENT: &[u8] = b"cpu/event";
const CPU_VERSION: u32 = 22;
const REG_LIMIT: usize = 512;
const FPSCR_STATUS: u32 = 0xF800_009F;
const FPSCR_CONTROL: u32 = 0x07FF_9F00;
const FIXED_ICOUNT_RATE: u64 = 1_000_000_000;
const QEMU_IRQ: u32 = 0x0002;
const QEMU_FIQ: u32 = 0x0010;
const QEMU_EXIT_TB: u32 = 0x0004;
// QEMU migrates PAR_EL1 through its nonsecure AArch32 CP15 64-bit alias.
const NONSECURE_AARCH32_PAR: KvmRegisterId = KvmRegisterId(0x4030_0000_200F_0380);
const EL1_SYSTEM_REGISTERS: &[SysReg] = &[
    SysReg::SCTLR_EL1,
    SysReg::ACTLR_EL1,
    SysReg::CPACR_EL1,
    SysReg::TTBR0_EL1,
    SysReg::TTBR1_EL1,
    SysReg::TCR_EL1,
    SysReg::ESR_EL1,
    SysReg::FAR_EL1,
    SysReg::PAR_EL1,
    SysReg::MAIR_EL1,
    SysReg::AMAIR_EL1,
    SysReg::VBAR_EL1,
    SysReg::CONTEXTIDR_EL1,
    SysReg::TPIDR_EL0,
    SysReg::TPIDRRO_EL0,
    SysReg::TPIDR_EL1,
    SysReg::CNTKCTL_EL1,
    SysReg::CNTFRQ_EL0,
    SysReg::CNTP_CVAL_EL0,
    SysReg::CNTV_CVAL_EL0,
    SysReg::CNTP_CTL_EL0,
    SysReg::CNTV_CTL_EL0,
];

type CpuResult<T, E> = Result<T, SnapError<ArmCpuFault, E>>;

/// A QEMU coprocessor register index from `cpreg_to_kvm_id`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct KvmRegisterId(u64);

impl KvmRegisterId {
    pub const fn wire(self) -> u64 {
        self.0
    }

    pub const fn of_sysreg(register: SysReg) -> Self {
        // KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM64_SYSREG.
        Self(0x6030_0000_0013_0000 | register.encoding() as u64)
    }
}

/// Rejection by the pinned Arm CPU section codec or register translation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmCpuFault {
    Framing(FramingFault),
    Section(DeviceSection),
    RegisterCount {
        found: ItemCount,
        maximum: ItemLimit,
    },
    RegisterOrder {
        previous: KvmRegisterId,
        found: KvmRegisterId,
    },
    NonzeroReservedField,
    Subsection(DeviceSubsection),
    RepeatedSubsection(DeviceSubsection),
    MissingVfp,
    MissingIrqLineState,
    ConflictingFpState,
    ConflictingPstate,
    ConflictingSyndrome,
    UnsupportedPstate {
        encoded: u64,
    },
    UnavailableEl2Bank,
    UnavailableRegister(SysReg),
    MissingSystemRegister(SysReg),
    ClockRate {
        found: ClockHz,
    },
    ClockRange {
        found: VmInstant,
    },
    CounterRate {
        found: CounterRate,
    },
    PoweredOff,
    Halted,
    PendingSynchronousException,
    Crashed,
    ActiveWaitTimer,
    ActiveExclusiveMonitor,
    UnsupportedInterruptLines,
    UnsupportedInterruptRequest,
    InconsistentInterruptLines,
    TimerSchedule {
        timer: ArmTimerKind,
    },
}

impl fmt::Display for ArmCpuFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU Arm CPU state: {self:?}")
    }
}

impl core::error::Error for ArmCpuFault {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Framing(source) => Some(source),
            _ => None,
        }
    }
}

/// The register file represented by the section's AArch64 state. The live
/// SP in X31 replaces the stale bank value for the selected exception level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArmCpuRegisters {
    pub x: [u64; 31],
    pub sp_el: [u64; 3],
    pub pc: u64,
    pub pstate: Pstate,
    pub elr_el1: u64,
    pub elr_el2: u64,
    pub spsr_el1: u64,
    pub spsr_el2: u64,
    pub v: [u128; 32],
    pub fpcr: u64,
    pub fpsr: u64,
}

impl ArmCpuRegisters {
    /// Create an isolated EL1 Cortex-A57 with this AArch64 register file.
    /// Its other system registers, clock, and execution state start at reset.
    pub fn cortex_a57_core(&self, ips: ClockHz) -> Result<Cpu<NoEl2>, ArmCpuFault> {
        self.cortex_a57_with_counter(ips, CounterRate::DEFAULT, self.pc)
    }

    fn cortex_a57_with_counter(
        &self,
        ips: ClockHz,
        counter: CounterRate,
        reset_pc: u64,
    ) -> Result<Cpu<NoEl2>, ArmCpuFault> {
        let config = CpuConfig { ips, reset_pc };
        let implementation = CpuModel::CortexA57.implementation().counting_at(counter);
        let mut cpu: Cpu<NoEl2> = Cpu::implementing(config, implementation);
        if self.pstate.el > El::El1 || cpu.held(self.pstate) != self.pstate {
            return Err(ArmCpuFault::UnsupportedPstate {
                encoded: self.pstate.to_spsr(),
            });
        }
        if self.sp_el[2] | self.elr_el2 | self.spsr_el2 != 0 {
            return Err(ArmCpuFault::UnavailableEl2Bank);
        }
        if self.spsr_el1 & !cpu.spsr_mask() != 0 {
            return Err(ArmCpuFault::UnavailableRegister(SysReg::SPSR_EL1));
        }
        cpu.set_reg(Reg::Fpcr, self.fpcr);
        cpu.set_reg(Reg::Fpsr, self.fpsr);
        if cpu.reg(Reg::Fpcr) != self.fpcr || cpu.reg(Reg::Fpsr) != self.fpsr {
            return Err(ArmCpuFault::ConflictingFpState);
        }
        cpu.x = self.x;
        cpu.sp_el0 = self.sp_el[0];
        cpu.sp_el1 = self.sp_el[1];
        cpu.set_reg(Reg::Pc, self.pc);
        cpu.set_pstate(self.pstate)
            .map_err(|_| ArmCpuFault::UnsupportedPstate {
                encoded: self.pstate.to_spsr(),
            })?;
        cpu.sys.elr_el1 = self.elr_el1;
        cpu.sys.spsr_el1 = self.spsr_el1;
        for (index, &value) in self.v.iter().enumerate() {
            cpu.write_v(index, value);
        }
        Ok(cpu)
    }
}

/// QEMU virtual-clock deadlines in nanoseconds. An absent timer is encoded
/// as -1. The deadlines need the stream's clock state for native scheduling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArmTimerDeadlines {
    pub physical_ns: Option<i64>,
    pub virtual_ns: Option<i64>,
    pub wait_ns: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmTimerKind {
    Physical,
    Virtual,
}

/// An owned, bounded QEMU CPU section, including the wire state beyond the
/// AArch64 register file. A decoded section can be written at any stream ID.
pub struct ArmCpuSection {
    aarch32_regs: [u32; 16],
    x: [u64; 32],
    pc: u64,
    cpsr: u32,
    aarch32_spsr: u32,
    banked_spsr: [u64; 8],
    banked_r13: [u32; 8],
    banked_r14: [u32; 8],
    user_regs: [u32; 5],
    fiq_regs: [u32; 5],
    elr_el: [u64; 4],
    sp_el: [u64; 4],
    cpreg_count: usize,
    cpreg_ids: [KvmRegisterId; REG_LIMIT],
    cpreg_values: [u64; REG_LIMIT],
    exclusive_addr: u64,
    exclusive_value: u64,
    exclusive_high: u64,
    syndrome: u32,
    fault_status: u32,
    fault_address: u64,
    physical_timer: u64,
    virtual_timer: u64,
    powered_off: bool,
    vfp: Vfp,
    irq_line_state: u32,
    wait_timer: Option<u64>,
    syndrome64: Option<u64>,
    pstate64: Option<u64>,
    event: Option<bool>,
}

struct Vfp {
    v: [u128; 32],
    aarch32_regs: [u32; 15],
    fpscr: u32,
    fpcr_fpsr: Option<(u64, u64)>,
}

impl ArmCpuSection {
    pub fn read<R: SnapRead>(
        section: &DeviceSection,
        src: &mut SectionReader<R>,
    ) -> CpuResult<Self, R::Error> {
        if section.name().as_bytes() != CPU
            || section.version().wire() != CPU_VERSION
            || section.instance().wire() != 0
        {
            return Err(SnapError::Rejected(ArmCpuFault::Section(*section)));
        }

        let aarch32_regs = read_words(src)?;
        let x = read_doublewords(src)?;
        let pc = src.read_be_u64()?;
        let cpsr = src.read_be_u32()?;
        let aarch32_spsr = src.read_be_u32()?;
        let banked_spsr = read_doublewords(src)?;
        let banked_r13 = read_words(src)?;
        let banked_r14 = read_words(src)?;
        let user_regs = read_words(src)?;
        let fiq_regs = read_words(src)?;
        let elr_el = read_doublewords(src)?;
        let sp_el = read_doublewords(src)?;
        let count = src.read_be_u32()?;
        if count as u64 > REG_LIMIT as u64 {
            return Err(SnapError::Rejected(ArmCpuFault::RegisterCount {
                found: ItemCount::new(count as usize),
                maximum: ItemLimit::new(REG_LIMIT),
            }));
        }
        let cpreg_count = count as usize;
        let mut cpreg_ids = [KvmRegisterId(0); REG_LIMIT];
        let mut previous = None;
        for id in &mut cpreg_ids[..cpreg_count] {
            *id = KvmRegisterId(src.read_be_u64()?);
            if let Some(previous) = previous.filter(|previous| *previous >= *id) {
                return Err(SnapError::Rejected(ArmCpuFault::RegisterOrder {
                    previous,
                    found: *id,
                }));
            }
            previous = Some(*id);
        }
        let mut cpreg_values = [0; REG_LIMIT];
        for value in &mut cpreg_values[..cpreg_count] {
            *value = src.read_be_u64()?;
        }

        let exclusive_addr = src.read_be_u64()?;
        let exclusive_value = src.read_be_u64()?;
        let exclusive_high = src.read_be_u64()?;
        if src.read_be_u64()? != 0 {
            return Err(SnapError::Rejected(ArmCpuFault::NonzeroReservedField));
        }
        let syndrome = src.read_be_u32()?;
        let fault_status = src.read_be_u32()?;
        let fault_address = src.read_be_u64()?;
        let physical_timer = src.read_be_u64()?;
        let virtual_timer = src.read_be_u64()?;
        let powered_off = src.read_bool()?;

        let mut vfp = None;
        let mut irq_line_state = None;
        let mut wait_timer = None;
        let mut syndrome64 = None;
        let mut pstate64 = None;
        let mut event = None;
        let mut last = 0;
        while let Some(subsection) = subsection(src, CPU)? {
            let (order, version) = match subsection.name().as_bytes() {
                VFP => (1, 3),
                IRQ_LINE_STATE => (2, 1),
                WFXT_TIMER => (3, 1),
                SYNDROME64 => (4, 1),
                PSTATE64 => (5, 1),
                EVENT => (6, 1),
                _ => return Err(SnapError::Rejected(ArmCpuFault::Subsection(subsection))),
            };
            match order.cmp(&last) {
                core::cmp::Ordering::Less => {
                    return Err(SnapError::Rejected(ArmCpuFault::Subsection(subsection)));
                }
                core::cmp::Ordering::Equal => {
                    return Err(SnapError::Rejected(ArmCpuFault::RepeatedSubsection(
                        subsection,
                    )));
                }
                core::cmp::Ordering::Greater => last = order,
            }
            if subsection.version().wire() != version {
                return Err(SnapError::Rejected(ArmCpuFault::Subsection(subsection)));
            }
            match subsection.name().as_bytes() {
                VFP => vfp = Some(Vfp::read(src)?),
                IRQ_LINE_STATE => irq_line_state = Some(src.read_be_u32()?),
                WFXT_TIMER => wait_timer = Some(src.read_be_u64()?),
                SYNDROME64 => syndrome64 = Some(src.read_be_u64()?),
                PSTATE64 => pstate64 = Some(src.read_be_u64()?),
                EVENT => event = Some(src.read_bool()?),
                _ => return Err(SnapError::Rejected(ArmCpuFault::Subsection(subsection))),
            }
        }
        let vfp = vfp.ok_or(SnapError::Rejected(ArmCpuFault::MissingVfp))?;
        let irq_line_state =
            irq_line_state.ok_or(SnapError::Rejected(ArmCpuFault::MissingIrqLineState))?;
        if cpsr & (1 << 4) == 0 && pstate64.is_some_and(|full| full as u32 != cpsr) {
            return Err(SnapError::Rejected(ArmCpuFault::ConflictingPstate));
        }
        if syndrome64.is_some_and(|full| full as u32 != syndrome) {
            return Err(SnapError::Rejected(ArmCpuFault::ConflictingSyndrome));
        }

        Ok(Self {
            aarch32_regs,
            x,
            pc,
            cpsr,
            aarch32_spsr,
            banked_spsr,
            banked_r13,
            banked_r14,
            user_regs,
            fiq_regs,
            elr_el,
            sp_el,
            cpreg_count,
            cpreg_ids,
            cpreg_values,
            exclusive_addr,
            exclusive_value,
            exclusive_high,
            syndrome,
            fault_status,
            fault_address,
            physical_timer,
            virtual_timer,
            powered_off,
            vfp,
            irq_line_state,
            wait_timer,
            syndrome64,
            pstate64,
            event,
        })
    }

    /// Decode the AArch64 register file. EL3, AArch32 and PSTATE bits with
    /// no native representation are reported here even if their wire fields
    /// could be read and preserved.
    pub fn registers(&self) -> Result<ArmCpuRegisters, ArmCpuFault> {
        let encoded = self.pstate64.unwrap_or(u64::from(self.cpsr));
        let pstate = Pstate::from_spsr(encoded)
            .filter(|value| value.to_spsr() == encoded)
            .ok_or(ArmCpuFault::UnsupportedPstate { encoded })?;
        let sp_index = if pstate.sp_sel {
            match pstate.el {
                El::El0 => 0,
                El::El1 => 1,
                El::El2 => 2,
            }
        } else {
            0
        };
        let mut sp_el = [self.sp_el[0], self.sp_el[1], self.sp_el[2]];
        sp_el[sp_index] = self.x[31];
        let mut x = [0; 31];
        x.copy_from_slice(&self.x[..31]);
        let (fpcr, fpsr) = self.vfp.fpcr_fpsr.unwrap_or((
            u64::from(self.vfp.fpscr & FPSCR_CONTROL),
            u64::from(self.vfp.fpscr & FPSCR_STATUS),
        ));
        // aarch64_banked_spsr_index uses the SVC and HYP slots for EL1/2.
        Ok(ArmCpuRegisters {
            x,
            sp_el,
            pc: self.pc,
            pstate,
            elr_el1: self.elr_el[1],
            elr_el2: self.elr_el[2],
            spsr_el1: self.banked_spsr[1],
            spsr_el2: self.banked_spsr[6],
            v: self.vfp.v,
            fpcr,
            fpsr,
        })
    }

    /// Iterate over the saved coprocessor registers in their wire order.
    pub fn coprocessor_registers(
        &self,
    ) -> impl ExactSizeIterator<Item = (KvmRegisterId, u64)> + '_ {
        self.cpreg_ids[..self.cpreg_count]
            .iter()
            .copied()
            .zip(self.cpreg_values[..self.cpreg_count].iter().copied())
    }

    pub fn system_register(&self, register: SysReg) -> Option<u64> {
        self.coprocessor_register(KvmRegisterId::of_sysreg(register))
            .or_else(|| {
                if register == SysReg::PAR_EL1 {
                    self.coprocessor_register(NONSECURE_AARCH32_PAR)
                } else {
                    None
                }
            })
    }

    fn coprocessor_register(&self, id: KvmRegisterId) -> Option<u64> {
        let index = self.cpreg_ids[..self.cpreg_count].binary_search(&id).ok()?;
        Some(self.cpreg_values[index])
    }

    /// Project the AArch64 register file, EL1 translation and exception
    /// registers, thread pointers and architectural timers into a Cortex-A57.
    /// The caller sets the fixed shift-zero virtual clock and the configured
    /// hardware system-counter rate. CPU run statistics start on projection.
    /// The saved CPU must be running. Device interrupts still need the
    /// destination controller's routing.
    /// Debug, PMU and implementation-defined registers retain their reset state.
    pub fn project_cortex_a57_el1(
        &self,
        execution: ArmExecutionState,
        clock: VmClock,
        counter: CounterRate,
    ) -> Result<Cpu<NoEl2>, ArmCpuFault> {
        if clock.rate().get() != FIXED_ICOUNT_RATE {
            return Err(ArmCpuFault::ClockRate {
                found: clock.rate(),
            });
        }
        if i64::try_from(clock.now().ticks()).is_err() {
            return Err(ArmCpuFault::ClockRange { found: clock.now() });
        }
        if FIXED_ICOUNT_RATE % counter.hz().get() != 0 {
            return Err(ArmCpuFault::CounterRate { found: counter });
        }
        if self.powered_off {
            return Err(ArmCpuFault::PoweredOff);
        }
        if execution.halted != 0 {
            return Err(ArmCpuFault::Halted);
        }
        if execution.exception_index.is_some_and(|index| index != -1) {
            return Err(ArmCpuFault::PendingSynchronousException);
        }
        if execution.crash_occurred == Some(true) {
            return Err(ArmCpuFault::Crashed);
        }
        if self.timer_deadlines().wait_ns.is_some() {
            return Err(ArmCpuFault::ActiveWaitTimer);
        }
        if self.exclusive_addr != u64::MAX {
            return Err(ArmCpuFault::ActiveExclusiveMonitor);
        }
        if self.irq_line_state & !(QEMU_IRQ | QEMU_FIQ) != 0 {
            return Err(ArmCpuFault::UnsupportedInterruptLines);
        }
        if execution.interrupt_request & !(QEMU_IRQ | QEMU_FIQ | QEMU_EXIT_TB) != 0 {
            return Err(ArmCpuFault::UnsupportedInterruptRequest);
        }
        if execution.interrupt_request & (QEMU_IRQ | QEMU_FIQ) != self.irq_line_state {
            return Err(ArmCpuFault::InconsistentInterruptLines);
        }

        let period = FIXED_ICOUNT_RATE / counter.hz().get();
        self.check_timer_schedule(ArmTimerKind::Physical, clock.now(), period)?;
        self.check_timer_schedule(ArmTimerKind::Virtual, clock.now(), period)?;

        let reset_pc = self
            .system_register(SysReg::RVBAR_EL1)
            .ok_or(ArmCpuFault::MissingSystemRegister(SysReg::RVBAR_EL1))?;
        let mut cpu = self
            .registers()?
            .cortex_a57_with_counter(clock.rate(), counter, reset_pc)?;
        cpu.icount = clock.now().ticks();
        for &register in EL1_SYSTEM_REGISTERS {
            let value = self
                .system_register(register)
                .ok_or(ArmCpuFault::MissingSystemRegister(register))?;
            cpu.host_sysreg_write(register, value)
                .map_err(|_| ArmCpuFault::UnavailableRegister(register))?;

            // ISTATUS is derived from the scheduled architectural timer.
            let mask = match register {
                SysReg::CNTP_CTL_EL0 | SysReg::CNTV_CTL_EL0 => 3,
                _ => u64::MAX,
            };
            let restored = cpu
                .sysreg(register)
                .map_err(|_| ArmCpuFault::UnavailableRegister(register))?;
            if restored & mask != value & mask {
                return Err(ArmCpuFault::UnavailableRegister(register));
            }
        }
        cpu.restore_event_register(self.event_register());
        cpu.set_interrupt_lines(
            self.irq_line_state & QEMU_IRQ != 0,
            self.irq_line_state & QEMU_FIQ != 0,
        );
        Ok(cpu)
    }

    fn check_timer_schedule(
        &self,
        kind: ArmTimerKind,
        now: VmInstant,
        period_ns: u64,
    ) -> Result<(), ArmCpuFault> {
        let (control, compare, saved_deadline) = match kind {
            ArmTimerKind::Physical => (
                SysReg::CNTP_CTL_EL0,
                SysReg::CNTP_CVAL_EL0,
                self.physical_timer,
            ),
            ArmTimerKind::Virtual => (
                SysReg::CNTV_CTL_EL0,
                SysReg::CNTV_CVAL_EL0,
                self.virtual_timer,
            ),
        };
        let control_word = self
            .system_register(control)
            .ok_or(ArmCpuFault::MissingSystemRegister(control))?;
        let compare_value = self
            .system_register(compare)
            .ok_or(ArmCpuFault::MissingSystemRegister(compare))?;
        let enabled = control_word & 1 != 0;
        let expired = enabled && now.ticks() / period_ns >= compare_value;
        let deadline = if !enabled {
            None
        } else if expired {
            Some(i64::MAX)
        } else {
            Some(i64::try_from(compare_value.saturating_mul(period_ns)).unwrap_or(i64::MAX))
        };
        if timer(saved_deadline) != deadline || (control_word & 4 != 0) != expired {
            return Err(ArmCpuFault::TimerSchedule { timer: kind });
        }
        Ok(())
    }

    pub const fn timer_deadlines(&self) -> ArmTimerDeadlines {
        ArmTimerDeadlines {
            physical_ns: timer(self.physical_timer),
            virtual_ns: timer(self.virtual_timer),
            wait_ns: match self.wait_timer {
                Some(expires) => timer(expires),
                None => None,
            },
        }
    }

    pub const fn powered_off(&self) -> bool {
        self.powered_off
    }

    pub const fn irq_line_state(&self) -> u32 {
        self.irq_line_state
    }

    pub const fn event_register(&self) -> bool {
        matches!(self.event, Some(true))
    }

    /// Write the section body and its nested subsections. The caller owns
    /// the FULL record header and footer.
    pub fn write<W: SnapWrite>(&self, dest: &mut W) -> CpuResult<(), W::Error> {
        write_words(dest, &self.aarch32_regs)?;
        write_doublewords(dest, &self.x)?;
        write_doubleword(dest, self.pc)?;
        write_word(dest, self.cpsr)?;
        write_word(dest, self.aarch32_spsr)?;
        write_doublewords(dest, &self.banked_spsr)?;
        write_words(dest, &self.banked_r13)?;
        write_words(dest, &self.banked_r14)?;
        write_words(dest, &self.user_regs)?;
        write_words(dest, &self.fiq_regs)?;
        write_doublewords(dest, &self.elr_el)?;
        write_doublewords(dest, &self.sp_el)?;
        write_word(dest, self.cpreg_count as u32)?;
        for id in &self.cpreg_ids[..self.cpreg_count] {
            write_doubleword(dest, id.wire())?;
        }
        write_doublewords(dest, &self.cpreg_values[..self.cpreg_count])?;
        write_doubleword(dest, self.exclusive_addr)?;
        write_doubleword(dest, self.exclusive_value)?;
        write_doubleword(dest, self.exclusive_high)?;
        write_doubleword(dest, 0)?;
        write_word(dest, self.syndrome)?;
        write_word(dest, self.fault_status)?;
        write_doubleword(dest, self.fault_address)?;
        write_doubleword(dest, self.physical_timer)?;
        write_doubleword(dest, self.virtual_timer)?;
        dest.write_bool(self.powered_off)?;

        self.vfp.write(dest)?;
        write_subsection(dest, IRQ_LINE_STATE, 1)?;
        write_word(dest, self.irq_line_state)?;
        for (name, value) in [
            (WFXT_TIMER, self.wait_timer),
            (SYNDROME64, self.syndrome64),
            (PSTATE64, self.pstate64),
        ] {
            if let Some(value) = value {
                write_subsection(dest, name, 1)?;
                write_doubleword(dest, value)?;
            }
        }
        if let Some(event) = self.event {
            write_subsection(dest, EVENT, 1)?;
            dest.write_bool(event)?;
        }
        Ok(())
    }
}

impl Vfp {
    fn read<R: SnapRead>(src: &mut SectionReader<R>) -> CpuResult<Self, R::Error> {
        let mut v = [0; 32];
        for register in &mut v {
            let low = u128::from(src.read_be_u64()?);
            let high = u128::from(src.read_be_u64()?);
            *register = low | (high << 64);
        }
        let aarch32_regs = read_words(src)?;
        let fpscr = src.read_be_u32()?;
        let mut fpcr_fpsr = None;
        while let Some(subsection) = subsection(src, VFP)? {
            if subsection.name().as_bytes() != FPCR_FPSR || subsection.version().wire() != 1 {
                return Err(SnapError::Rejected(ArmCpuFault::Subsection(subsection)));
            }
            if fpcr_fpsr.is_some() {
                return Err(SnapError::Rejected(ArmCpuFault::RepeatedSubsection(
                    subsection,
                )));
            }
            if fpscr != 0 {
                return Err(SnapError::Rejected(ArmCpuFault::ConflictingFpState));
            }
            fpcr_fpsr = Some((src.read_be_u64()?, src.read_be_u64()?));
        }
        Ok(Self {
            v,
            aarch32_regs,
            fpscr,
            fpcr_fpsr,
        })
    }

    fn write<W: SnapWrite>(&self, dest: &mut W) -> CpuResult<(), W::Error> {
        write_subsection(dest, VFP, 3)?;
        for register in self.v {
            write_doubleword(dest, register as u64)?;
            write_doubleword(dest, (register >> 64) as u64)?;
        }
        write_words(dest, &self.aarch32_regs)?;
        write_word(dest, self.fpscr)?;
        if let Some((fpcr, fpsr)) = self.fpcr_fpsr {
            write_subsection(dest, FPCR_FPSR, 1)?;
            write_doubleword(dest, fpcr)?;
            write_doubleword(dest, fpsr)?;
        }
        Ok(())
    }
}

const fn timer(wire: u64) -> Option<i64> {
    if wire == u64::MAX {
        None
    } else {
        Some(wire as i64)
    }
}

fn subsection<R: SnapRead>(
    src: &mut SectionReader<R>,
    parent: &[u8],
) -> CpuResult<Option<DeviceSubsection>, R::Error> {
    src.read_subsection(parent)
        .map_err(|error| error.map_fault(ArmCpuFault::Framing))
}

fn write_subsection<W: SnapWrite>(
    dest: &mut W,
    name: &[u8],
    version: u32,
) -> CpuResult<(), W::Error> {
    DeviceSubsection::new(name, MigrationSectionVersion::from_wire(version))
        .map_err(|error| SnapError::Rejected(ArmCpuFault::Framing(error)))?
        .write(dest)?;
    Ok(())
}

fn read_words<const N: usize, R: SnapRead>(
    src: &mut SectionReader<R>,
) -> StreamResult<R::Error, [u32; N]> {
    let mut values = [0; N];
    for value in &mut values {
        *value = src.read_be_u32()?;
    }
    Ok(values)
}

fn read_doublewords<const N: usize, R: SnapRead>(
    src: &mut SectionReader<R>,
) -> StreamResult<R::Error, [u64; N]> {
    let mut values = [0; N];
    for value in &mut values {
        *value = src.read_be_u64()?;
    }
    Ok(values)
}

fn write_word<W: SnapWrite>(dest: &mut W, value: u32) -> StreamResult<W::Error> {
    dest.write_bytes(&value.to_be_bytes())
}

fn write_doubleword<W: SnapWrite>(dest: &mut W, value: u64) -> StreamResult<W::Error> {
    dest.write_bytes(&value.to_be_bytes())
}

fn write_words<W: SnapWrite>(dest: &mut W, values: &[u32]) -> StreamResult<W::Error> {
    for &value in values {
        write_word(dest, value)?;
    }
    Ok(())
}

fn write_doublewords<W: SnapWrite>(dest: &mut W, values: &[u64]) -> StreamResult<W::Error> {
    for &value in values {
        write_doubleword(dest, value)?;
    }
    Ok(())
}
