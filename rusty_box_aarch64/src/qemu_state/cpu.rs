//! `vmstate_arm_cpu` v22 in QEMU 11.2.0 `target/arm/machine.c`.

use core::fmt;

use rusty_box_core::snap::qemu::{
    DeviceSection, DeviceSubsection, FramingFault, MigrationSectionVersion, SectionReader,
};
use rusty_box_core::snap::{ItemCount, ItemLimit, SnapError, SnapRead, SnapWrite, StreamResult};
use rusty_box_core::{ClockHz, VmClock, VmInstant};

use super::platform::ArmExecutionState;
use crate::cpu::{Activity, Cpu, CpuConfig, CpuModel, GicCpuInterface, NoEl2, Reg};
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
const CORTEX_A57_COUNTER_HZ: u64 = 62_500_000;
const CORTEX_A57_CPREG_COUNT: usize = 274;
const QEMU_IRQ: u32 = 0x0002;
const QEMU_FIQ: u32 = 0x0010;
const QEMU_EXIT_TB: u32 = 0x0004;
// QEMU migrates PAR_EL1 through its nonsecure AArch32 CP15 64-bit alias.
const NONSECURE_AARCH32_PAR: KvmRegisterId = KvmRegisterId(0x4030_0000_200F_0380);
const EL1_SYSTEM_REGISTERS: &[SysReg] = &[
    SysReg::CSSELR_EL1,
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

// Some QEMU CP15 entries migrate even though their storage is shared with
// an AArch64 register. Emit the corresponding 32-bit slice for each one.
const NONSECURE_CP15_ALIASES: &[(SysReg, u16, u32)] = &[
    (SysReg::CPACR_EL1, 0x0802, 0),
    (SysReg::FAR_EL1, 0x3000, 0),
    (SysReg::FAR_EL1, 0x3002, 32),
    (SysReg::MAIR_EL1, 0x5100, 0),
    (SysReg::MAIR_EL1, 0x5101, 32),
    (SysReg::CONTEXTIDR_EL1, 0x6801, 0),
    (SysReg::TPIDR_EL0, 0x6802, 0),
    (SysReg::TPIDRRO_EL0, 0x6803, 0),
    (SysReg::TPIDR_EL1, 0x6804, 0),
    (SysReg::CNTKCTL_EL1, 0x7080, 0),
];

// Nonzero QEMU reset values outside the live projection, captured with
// QEMU 11.2 TCG, virt-11.2, Cortex-A57, GICv2, EL2 and EL3 disabled.
// This table includes model identity and inactive debug and PMU controls.
// The remaining non-projected coprocessor entries are zero at reset.
const CORTEX_A57_RESET_CPREGS: &[(u64, u64)] = &[
    (0x4020_0000_200E_0000, 0x3516_D000),
    (0x4020_0000_200E_0884, 0xA),
    (0x4020_0000_200E_3801, 0x2),
    (0x4020_0000_200E_3802, 0x0111_0F13),
    (0x4020_0000_200F_0001, 0x8444_C004),
    (0x4020_0000_200F_0009, 0x0A20_0023),
    (0x4020_0000_200F_0080, 0x131),
    (0x4020_0000_200F_0082, 0x0300_0006),
    (0x4020_0000_200F_0084, 0x1010_1105),
    (0x4020_0000_200F_0085, 0x4000_0000),
    (0x4020_0000_200F_0086, 0x0126_0000),
    (0x4020_0000_200F_0087, 0x0210_2211),
    (0x4020_0000_200F_0100, 0x0210_1110),
    (0x4020_0000_200F_0101, 0x1311_2111),
    (0x4020_0000_200F_0102, 0x2123_2042),
    (0x4020_0000_200F_0103, 0x0111_2131),
    (0x4020_0000_200F_0104, 0x0001_1142),
    (0x4020_0000_200F_0105, 0x0001_1121),
    (0x4020_0000_200F_0882, 0xC00),
    (0x4020_0000_200F_4E06, 0x0002_0101),
    (0x4020_0000_200F_6002, 0x1),
    (0x4020_0000_200F_7988, 0x0800_0000),
    (0x6030_0000_0013_808C, 0xA),
    (0x6030_0000_0013_C008, 0x131),
    (0x6030_0000_0013_C00A, 0x0300_0006),
    (0x6030_0000_0013_C00C, 0x1010_1105),
    (0x6030_0000_0013_C00D, 0x4000_0000),
    (0x6030_0000_0013_C00E, 0x0126_0000),
    (0x6030_0000_0013_C00F, 0x0210_2211),
    (0x6030_0000_0013_C010, 0x0210_1110),
    (0x6030_0000_0013_C011, 0x1311_2111),
    (0x6030_0000_0013_C012, 0x2123_2042),
    (0x6030_0000_0013_C013, 0x0111_2131),
    (0x6030_0000_0013_C014, 0x0001_1142),
    (0x6030_0000_0013_C015, 0x0001_1121),
    (0x6030_0000_0013_C018, 0x1011_0222),
    (0x6030_0000_0013_C019, 0x1211_1111),
    (0x6030_0000_0013_C01A, 0x43),
    (0x6030_0000_0013_C028, 0x1030_5106),
    (0x6030_0000_0013_C038, 0x1124),
    (0x6030_0000_0013_C602, 0x1),
    (0x6030_0000_0013_C801, 0x0A20_0023),
    (0x6030_0000_0013_CF98, 0x0800_0000),
    (0x6030_0000_0013_D801, 0x8444_C004),
    (0x6030_0000_0013_DCE0, 0x4101_3000),
    (0x6030_0000_0013_DCE6, 0x0002_0101),
];
const CORTEX_A57_AARCH32_VFP: [u32; 15] = [
    0x4103_4070,
    0,
    0,
    0,
    0x43,
    0x1211_1111,
    0x1011_0222,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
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
    MissingCoprocessorRegister(KvmRegisterId),
    UnsupportedCoprocessorState(KvmRegisterId),
    InconsistentCoprocessorAlias(KvmRegisterId),
    UnsupportedCpuModel,
    UnsupportedCpuTemplate,
    UnsupportedDebugState,
    UnsupportedPmuState,
    UnsupportedImplementationState,
    ResetVectorMismatch,
    ClockRate {
        found: ClockHz,
    },
    ClockRange {
        found: VmInstant,
    },
    CounterRate {
        found: CounterRate,
    },
    HardwareCounterRate {
        found: ClockHz,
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
        if self
            .system_register(SysReg::FPCR)
            .is_some_and(|value| value != fpcr)
            || self
                .system_register(SysReg::FPSR)
                .is_some_and(|value| value != fpsr)
        {
            return Err(ArmCpuFault::ConflictingFpState);
        }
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
        self.coprocessor_index(id)
            .map(|index| self.cpreg_values[index])
    }

    fn coprocessor_index(&self, id: KvmRegisterId) -> Option<usize> {
        self.cpreg_ids[..self.cpreg_count].binary_search(&id).ok()
    }

    /// Activate a complete CPU checkpoint only when every other field can
    /// retain the pinned destination's reset value.
    pub(super) fn project_cortex_a57_el1_strict(
        &self,
        execution: ArmExecutionState,
        clock: VmClock,
        counter: CounterRate,
    ) -> Result<Cpu<NoEl2>, ArmCpuFault> {
        if counter.hz().get() != CORTEX_A57_COUNTER_HZ {
            return Err(ArmCpuFault::HardwareCounterRate {
                found: counter.hz(),
            });
        }
        self.check_cortex_a57_template()?;
        for &(register, encoding, shift) in NONSECURE_CP15_ALIASES {
            let id = nonsecure_cp15_id(encoding);
            let source = self
                .system_register(register)
                .ok_or(ArmCpuFault::MissingSystemRegister(register))?;
            let alias = self
                .coprocessor_register(id)
                .ok_or(ArmCpuFault::MissingCoprocessorRegister(id))?;
            if alias != u64::from((source >> shift) as u32) {
                return Err(ArmCpuFault::InconsistentCoprocessorAlias(id));
            }
        }
        for register in [SysReg::CNTP_CTL_EL0, SysReg::CNTV_CTL_EL0] {
            if self
                .system_register(register)
                .is_some_and(|value| value & !7 != 0)
            {
                return Err(ArmCpuFault::UnavailableRegister(register));
            }
        }
        let mut cpu = self.project_cortex_a57_el1(execution, clock, counter)?;
        cpu.use_qemu_11_2_event_stream();
        Ok(cpu)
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
        check_clock(clock)?;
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
            let stored = if register == SysReg::CSSELR_EL1 {
                cpu.sys.csselr_el1
            } else {
                cpu.sysreg(register)
                    .map_err(|_| ArmCpuFault::UnavailableRegister(register))?
            };
            if stored & mask != value & mask {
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

    fn check_cortex_a57_template(&self) -> Result<(), ArmCpuFault> {
        if self.cpreg_count != CORTEX_A57_CPREG_COUNT
            || self.aarch32_regs != [0; 16]
            || self.aarch32_spsr != 0
            || self.banked_spsr[0] != 0
            || self.banked_spsr[2..].iter().any(|&value| value != 0)
            || self.banked_r13 != [0; 8]
            || self.banked_r14 != [0; 8]
            || self.user_regs != [0; 5]
            || self.fiq_regs != [0; 5]
            || self.elr_el[0] != 0
            || self.elr_el[2..] != [0; 2]
            || self.sp_el[2..] != [0; 2]
            || self.vfp.aarch32_regs != CORTEX_A57_AARCH32_VFP
            || self.timer_deadlines().wait_ns.is_some()
        {
            return Err(ArmCpuFault::UnsupportedCpuTemplate);
        }
        for register in [SysReg::ACTLR_EL1, SysReg::AMAIR_EL1] {
            if self.system_register(register) != Some(0) {
                return Err(ArmCpuFault::UnavailableRegister(register));
            }
        }
        for register in EL1_SYSTEM_REGISTERS
            .iter()
            .copied()
            .chain([SysReg::FPCR, SysReg::FPSR])
        {
            if self
                .coprocessor_index(projected_register_id(register))
                .is_none()
            {
                return Err(ArmCpuFault::MissingSystemRegister(register));
            }
        }
        for &(id, _) in CORTEX_A57_RESET_CPREGS {
            if self.coprocessor_index(KvmRegisterId(id)).is_none() {
                return Err(ArmCpuFault::MissingCoprocessorRegister(KvmRegisterId(id)));
            }
        }
        for (id, value) in self.coprocessor_registers() {
            let live = EL1_SYSTEM_REGISTERS
                .iter()
                .copied()
                .chain([SysReg::FPCR, SysReg::FPSR])
                .any(|register| projected_register_id(register) == id)
                || NONSECURE_CP15_ALIASES
                    .iter()
                    .any(|&(_, encoding, _)| nonsecure_cp15_id(encoding) == id);
            if live {
                continue;
            }
            let expected = CORTEX_A57_RESET_CPREGS
                .binary_search_by_key(&id.wire(), |&(id, _)| id)
                .map_or(0, |index| CORTEX_A57_RESET_CPREGS[index].1);
            if value != expected {
                return Err(ArmCpuFault::UnsupportedCoprocessorState(id));
            }
        }
        Ok(())
    }

    /// Replace the projected register file with the live state of a running
    /// Cortex-A57 from the pinned QEMU `virt-11.2` TCG/GICv2 profile. Returns
    /// the companion `cpu_common` state for the same instruction boundary.
    /// The caller samples the GIC outputs into `cpu` before this operation.
    /// The CPU section supplies the destination's coprocessor table and reset
    /// metadata. Debug, PMU and other unprojected registers must remain at
    /// reset. The original section stays intact if capture is refused.
    pub fn update_from_cortex_a57_el1(
        &mut self,
        cpu: &Cpu<NoEl2>,
    ) -> Result<ArmExecutionState, ArmCpuFault> {
        check_clock(cpu.clock())?;
        if cpu.imp.counter_hz.get() != CORTEX_A57_COUNTER_HZ {
            return Err(ArmCpuFault::HardwareCounterRate {
                found: cpu.imp.counter_hz,
            });
        }
        if cpu.imp.midr != CpuModel::CortexA57.implementation().midr
            || cpu.imp.gic != GicCpuInterface::Absent
        {
            return Err(ArmCpuFault::UnsupportedCpuModel);
        }
        if cpu.activity() != Activity::Running {
            return Err(ArmCpuFault::Halted);
        }
        if cpu.monitor.armed {
            return Err(ArmCpuFault::ActiveExclusiveMonitor);
        }
        cpu.check_qemu_unprojected_state()?;
        self.check_cortex_a57_template()?;
        if self.system_register(SysReg::RVBAR_EL1) != Some(cpu.sys.rvbar) {
            return Err(ArmCpuFault::ResetVectorMismatch);
        }

        let mut values = self.cpreg_values;
        let mut replace = |id, value| {
            let index = self
                .coprocessor_index(id)
                .ok_or(ArmCpuFault::MissingCoprocessorRegister(id))?;
            values[index] = value;
            Ok(())
        };
        let read = |register| {
            if register == SysReg::CSSELR_EL1 {
                return Ok(cpu.sys.csselr_el1);
            }
            cpu.sysreg(register)
                .map_err(|_| ArmCpuFault::UnavailableRegister(register))
        };
        let period = FIXED_ICOUNT_RATE / CORTEX_A57_COUNTER_HZ;
        let mut timer_deadlines = [u64::MAX; 2];
        for &register in EL1_SYSTEM_REGISTERS {
            let mut value = read(register)?;
            match register {
                SysReg::CNTP_CTL_EL0 | SysReg::CNTV_CTL_EL0 => {
                    let (index, compare) = if register == SysReg::CNTP_CTL_EL0 {
                        (0, SysReg::CNTP_CVAL_EL0)
                    } else {
                        (1, SysReg::CNTV_CVAL_EL0)
                    };
                    let (deadline, expired) =
                        timer_schedule(value, read(compare)?, cpu.now(), period);
                    timer_deadlines[index] = deadline.map_or(u64::MAX, |ns| ns as u64);
                    value = (value & 3) | if expired { 4 } else { 0 };
                }
                SysReg::ACTLR_EL1 | SysReg::AMAIR_EL1 => {
                    if value != 0 {
                        return Err(ArmCpuFault::UnavailableRegister(register));
                    }
                }
                _ => {}
            }
            replace(projected_register_id(register), value)?;
        }
        for &(register, encoding, shift) in NONSECURE_CP15_ALIASES {
            let id = nonsecure_cp15_id(encoding);
            replace(id, u64::from((read(register)? >> shift) as u32))?;
        }
        let (fpcr, fpsr) = (cpu.reg(Reg::Fpcr), cpu.reg(Reg::Fpsr));
        // QEMU restores the coprocessor list after it reads `cpu/vfp`.
        replace(KvmRegisterId::of_sysreg(SysReg::FPCR), fpcr)?;
        replace(KvmRegisterId::of_sysreg(SysReg::FPSR), fpsr)?;

        let split_fp =
            fpcr & !u64::from(FPSCR_CONTROL) != 0 || fpsr & !u64::from(FPSCR_STATUS) != 0;
        let irq_line_state =
            if cpu.irq_line { QEMU_IRQ } else { 0 } | if cpu.fiq_line { QEMU_FIQ } else { 0 };
        self.x[..31].copy_from_slice(&cpu.x);
        self.x[31] = cpu.sp();
        self.pc = cpu.pc();
        self.cpsr = cpu.pstate().to_spsr() as u32;
        self.pstate64 = None;
        self.sp_el[..2].copy_from_slice(&[cpu.sp_el0, cpu.sp_el1]);
        self.elr_el[1] = cpu.sys.elr_el1;
        self.banked_spsr[1] = cpu.sys.spsr_el1;
        self.cpreg_values = values;
        self.exclusive_addr = u64::MAX;
        self.exclusive_value = 0;
        self.exclusive_high = 0;
        self.syndrome = 0;
        self.syndrome64 = None;
        self.fault_status = 0;
        self.fault_address = 0;
        [self.physical_timer, self.virtual_timer] = timer_deadlines;
        self.powered_off = false;
        self.vfp.v = cpu.v;
        self.vfp.fpscr = if split_fp { 0 } else { (fpcr | fpsr) as u32 };
        self.vfp.fpcr_fpsr = split_fp.then_some((fpcr, fpsr));
        self.irq_line_state = irq_line_state;
        self.event = cpu.event_register().then_some(true);
        Ok(ArmExecutionState {
            halted: 0,
            interrupt_request: irq_line_state,
            exception_index: None,
            crash_occurred: None,
        })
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
        let (deadline, expired) = timer_schedule(control_word, compare_value, now, period_ns);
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

fn check_clock(clock: VmClock) -> Result<(), ArmCpuFault> {
    if clock.rate().get() != FIXED_ICOUNT_RATE {
        return Err(ArmCpuFault::ClockRate {
            found: clock.rate(),
        });
    }
    if i64::try_from(clock.now().ticks()).is_err() {
        return Err(ArmCpuFault::ClockRange { found: clock.now() });
    }
    Ok(())
}

fn projected_register_id(register: SysReg) -> KvmRegisterId {
    if register == SysReg::PAR_EL1 {
        NONSECURE_AARCH32_PAR
    } else {
        KvmRegisterId::of_sysreg(register)
    }
}

fn nonsecure_cp15_id(encoding: u16) -> KvmRegisterId {
    KvmRegisterId(0x4020_0000_200F_0000 | u64::from(encoding))
}

fn timer_schedule(
    control: u64,
    compare: u64,
    now: VmInstant,
    period_ns: u64,
) -> (Option<i64>, bool) {
    let enabled = control & 1 != 0;
    let expired = enabled && now.ticks() / period_ns >= compare;
    let deadline = if !enabled {
        None
    } else if expired {
        Some(i64::MAX)
    } else {
        Some(i64::try_from(compare.saturating_mul(period_ns)).unwrap_or(i64::MAX))
    };
    (deadline, expired)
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

#[cfg(all(test, feature = "std"))]
mod tests {
    use std::vec::Vec;

    use rusty_box_core::snap::qemu::{MigrationInstanceId, MigrationSectionId, SectionFooters};

    use super::*;

    fn cpu_fixture() -> (DeviceSection, ArmCpuSection) {
        let bytes: Vec<_> = include_str!("../../tests/qemu_arm_anchor.hex")
            .split_ascii_whitespace()
            .map(|byte| u8::from_str_radix(byte, 16).unwrap())
            .collect();
        let section = DeviceSection::new(
            MigrationSectionId::from_wire(6),
            CPU,
            MigrationInstanceId::from_wire(0),
            MigrationSectionVersion::from_wire(CPU_VERSION),
        )
        .unwrap();
        let state = ArmCpuSection::read(&section, &mut SectionReader::new(&bytes[..])).unwrap();
        (section, state)
    }

    #[test]
    fn qemu_guest_counter_and_tval_sample_the_current_instruction() {
        use crate::NoInstrumentation;
        use crate::bus::{AccessWidth, BusFault, PhysAddr, PhysBus};
        use crate::cpu::Step;

        struct CounterProgram {
            start: u64,
            words: [u32; 33],
        }

        impl PhysBus for CounterProgram {
            fn read(
                &mut self,
                at: PhysAddr,
                width: AccessWidth,
                _: VmClock,
            ) -> Result<u64, BusFault> {
                assert_eq!(width, AccessWidth::Word);
                let index = at.get().checked_sub(self.start).ok_or(BusFault::Unmapped)? / 4;
                self.words
                    .get(index as usize)
                    .copied()
                    .map(u64::from)
                    .ok_or(BusFault::Unmapped)
            }

            fn write(
                &mut self,
                _: PhysAddr,
                _: AccessWidth,
                _: u64,
                _: VmClock,
            ) -> Result<(), BusFault> {
                Err(BusFault::Unmapped)
            }
        }

        let (_, state) = cpu_fixture();
        let clock = VmClock::new(
            VmInstant::from_ticks(0),
            ClockHz::new(1_000_000_000).unwrap(),
        );
        let execution = ArmExecutionState {
            halted: 0,
            interrupt_request: 0,
            exception_index: None,
            crash_occurred: None,
        };
        let mut cpu = state
            .project_cortex_a57_el1_strict(
                execution,
                clock,
                CounterRate::new(CORTEX_A57_COUNTER_HZ).unwrap(),
            )
            .unwrap();
        let mut program = CounterProgram {
            start: cpu.pc(),
            words: [0xD503_201F; 33],
        };
        // Pinned QEMU TCG reads CNTVCT on instructions 15, 16, and 17.
        program.words[14..18].copy_from_slice(&[
            0xD53B_E042,
            0xD53B_E043,
            0xD53B_E044,
            0xD280_00A1,
        ]);
        // Write TVAL=5 on instruction 32 and read back CVAL.
        program.words[31..].copy_from_slice(&[0xD51B_E301, 0xD53B_E347]);
        for _ in 0..program.words.len() {
            assert_eq!(
                cpu.step(&mut program, &mut NoInstrumentation),
                Step::Retired
            );
        }
        assert_eq!(
            [cpu.xreg(2), cpu.xreg(3), cpu.xreg(4), cpu.xreg(7)],
            [0, 1, 1, 7]
        );
    }

    #[test]
    fn exports_live_registers_and_timer_state_into_qemu_11_2_cpu_body() {
        let (section, mut state) = cpu_fixture();
        let counter = CounterRate::new(CORTEX_A57_COUNTER_HZ).unwrap();
        let mut cpu = state
            .project_cortex_a57_el1_strict(
                ArmExecutionState {
                    halted: 0,
                    interrupt_request: 0,
                    exception_index: None,
                    crash_occurred: None,
                },
                VmClock::new(
                    VmInstant::from_ticks(1024),
                    ClockHz::new(FIXED_ICOUNT_RATE).unwrap(),
                ),
                counter,
            )
            .unwrap();
        cpu.set_reg(Reg::X0, 0x5678);
        cpu.set_reg(Reg::SpEl0, 0x5000);
        cpu.set_reg(Reg::SpEl1, 0x6000);
        cpu.set_reg(Reg::Pc, 0x80);
        cpu.set_reg(Reg::Nzcv, 0x8000_0000);
        cpu.set_reg(Reg::Fpcr, 0x0040_0000);
        cpu.set_reg(Reg::Fpsr, 1);
        cpu.write_v(4, 0x0123_4567_89AB_CDEF_FEDC_BA98_7654_3210);
        for (reg, value) in [
            (SysReg::ELR_EL1, 0x540),
            (SysReg::SPSR_EL1, 4),
            (SysReg::CPACR_EL1, 1 << 20),
            (SysReg::PAR_EL1, 0xBEEF),
            (SysReg::FAR_EL1, 0x8765_4321_ABC0_1234),
            (SysReg::MAIR_EL1, 0xFF00_AA00_DD00_EE00),
            (SysReg::TPIDR_EL1, 0x1234_BEEF_800D_0001),
            (SysReg::CNTP_CVAL_EL0, 67),
            (SysReg::CNTP_CTL_EL0, 3),
            (SysReg::CNTV_CVAL_EL0, 75),
            (SysReg::CNTV_CTL_EL0, 1),
        ] {
            cpu.host_sysreg_write(reg, value).unwrap();
        }
        cpu.wait_until(VmInstant::from_ticks(1105));
        cpu.set_interrupt_lines(true, true);
        cpu.restore_event_register(true);

        let execution = state.update_from_cortex_a57_el1(&cpu).unwrap();
        let mut written = Vec::new();
        state.write(&mut written).unwrap();
        SectionFooters::Present
            .write(&mut written, section.id())
            .unwrap();
        let mut reader = SectionReader::new(written.as_slice());
        let mut written = ArmCpuSection::read(&section, &mut reader).unwrap();
        SectionFooters::Present
            .read(&mut reader, section.id())
            .unwrap();
        let regs = written.registers().unwrap();
        assert_eq!(
            (regs.pc, regs.x[0], regs.pstate.nzcv()),
            (0x80, 0x5678, 0x8000_0000)
        );
        assert_eq!(regs.sp_el, [0x5000, 0x6000, 0]);
        assert_eq!((regs.elr_el1, regs.spsr_el1), (0x540, 4));
        assert_eq!(regs.v[4], cpu.vreg(4));
        assert_eq!((regs.fpcr, regs.fpsr), (0x0040_0000, 1));
        assert_eq!(written.system_register(SysReg::PAR_EL1), Some(0xBEEF));
        for (id, value) in [
            (0x4020_0000_200F_0802, 1 << 20),
            (0x4020_0000_200F_3000, 0xABC0_1234),
            (0x4020_0000_200F_3002, 0x8765_4321),
            (0x4020_0000_200F_5100, 0xDD00_EE00),
            (0x4020_0000_200F_5101, 0xFF00_AA00),
            (0x4020_0000_200F_6804, 0x800D_0001),
        ] {
            assert_eq!(written.coprocessor_register(KvmRegisterId(id)), Some(value));
        }
        assert_eq!(written.system_register(SysReg::CNTP_CTL_EL0), Some(7));
        assert_eq!(written.system_register(SysReg::CNTV_CTL_EL0), Some(1));
        assert_eq!(written.timer_deadlines().physical_ns, Some(i64::MAX));
        assert_eq!(written.timer_deadlines().virtual_ns, Some(1200));
        assert_eq!(written.irq_line_state(), QEMU_IRQ | QEMU_FIQ);
        assert_eq!(execution.interrupt_request, written.irq_line_state());
        assert!(written.event_register());
        let restored = written
            .project_cortex_a57_el1_strict(execution, cpu.clock(), counter)
            .unwrap();
        assert_eq!(restored.state(), cpu.state());

        let pmcr = KvmRegisterId::of_sysreg(SysReg::PMCR_EL0);
        let pmcr_index = written.coprocessor_index(pmcr).unwrap();
        written.cpreg_values[pmcr_index] |= 1;
        assert!(matches!(
            written.project_cortex_a57_el1_strict(execution, cpu.clock(), counter),
            Err(ArmCpuFault::UnsupportedCoprocessorState(id)) if id == pmcr
        ));
        assert!(
            written
                .project_cortex_a57_el1(execution, cpu.clock(), counter)
                .is_ok()
        );

        cpu.monitor.armed = true;
        assert!(matches!(
            state.update_from_cortex_a57_el1(&cpu),
            Err(ArmCpuFault::ActiveExclusiveMonitor)
        ));
        cpu.monitor.armed = false;
        cpu.host_sysreg_write(SysReg::PMCNTENSET_EL0, 1).unwrap();
        assert!(matches!(
            state.update_from_cortex_a57_el1(&cpu),
            Err(ArmCpuFault::UnsupportedPmuState)
        ));
        assert_eq!(state.registers().unwrap(), regs);
    }
}
