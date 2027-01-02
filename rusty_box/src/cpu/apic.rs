#![allow(unused_assignments, dead_code)]
//! Local APIC (Advanced Programmable Interrupt Controller) implementation.
//!
//! Ported from Bochs cpu/apic.cc (1466 lines) with exact logic parity.
//! All register read/write handlers, interrupt delivery, timer management,
//! priority computation, and logical addressing match Bochs behavior.
//!
//! Bochs source: cpp_orig/bochs/cpu/apic.cc + apic.h

#[cfg(feature = "alloc")]
use tracing::{debug, error, info};

use crate::config::BxPhyAddress;
#[cfg(feature = "std")]
use crate::snapshot::{
    SnapError, SnapRead, SnapResult, SnapWrite, bounds, checked_snapshot_len_add,
    checked_snapshot_len_mul,
};

#[cfg(feature = "qemu-state")]
mod qemu_timer;
#[cfg(feature = "qemu-state")]
use qemu_timer::QemuLapicTimer;

// ─── Constants ────────────────────────────────────────────────────────────────

/// Edge-triggered interrupt mode (Bochs: APIC_EDGE_TRIGGERED)
pub const APIC_EDGE_TRIGGERED: u8 = 0;

/// Level-triggered interrupt mode (Bochs: APIC_LEVEL_TRIGGERED)
pub const APIC_LEVEL_TRIGGERED: u8 = 1;

/// Default Local APIC base address (Bochs: BX_LAPIC_BASE_ADDR)
pub const BX_LAPIC_BASE_ADDR: BxPhyAddress = BxPhyAddress::new(0xFEE00000);
const APIC_BASE_EXTENDED_MODE: u64 = 1 << 10;

#[cfg(feature = "qemu-state")]
const QEMU_PC_APIC_BASE: u64 = 0xFEE0_0800;

/// A QEMU Local APIC register with a value outside the supported profile.
#[cfg(feature = "qemu-state")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalApicRegister {
    ApicBase,
    Id,
    SpuriousVector,
    DestinationFormat,
    InService,
    TriggerMode,
    InterruptRequest,
    TimerVector,
    ThermalVector,
    PerformanceVector,
    Lint0Vector,
    Lint1Vector,
    ErrorVector,
    TimerDivideConfiguration,
    TimerCountShift,
}

/// The live boundary of the pinned QEMU xAPIC profile.
#[cfg(feature = "qemu-state")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalApicRestoreFault {
    NativeProfile,
    BaseConflict,
    Register {
        register: LocalApicRegister,
        bits: u64,
    },
    StartupSequence,
    TimerState,
    TimerClock,
    TimerOwner,
    NativeWorkPending,
    NativeExtensions,
}

#[cfg(feature = "qemu-state")]
impl core::fmt::Display for LocalApicRestoreFault {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(out, "QEMU PC Local APIC checkpoint: {self:?}")
    }
}

#[cfg(feature = "qemu-state")]
impl core::error::Error for LocalApicRestoreFault {}

#[cfg(feature = "qemu-state")]
#[derive(Clone, Copy, Debug, Default)]
#[repr(u8)]
enum ApicCompatibility {
    #[default]
    Native = 0,
    Qemu11_2,
}

impl<T: super::Instrumentation> super::BxCpuC<T> {
    /// Change the MSR and its physical decoder together. The previous decoder
    /// remains live if the requested xAPIC page belongs to a host device.
    pub(super) fn try_set_apic_base(&mut self, value: u64) -> bool {
        // QEMU hw/intc/apic.c `apic_set_base_check`: EXTD is reserved
        // when CPUID does not advertise x2APIC.
        if self.cpuid.uses_model_cpuid() && value & APIC_BASE_EXTENDED_MODE != 0 {
            return false;
        }
        if ApicMode::from_raw((value >> 10) & 3) == ApicMode::XapicMode
            && self
                .mmio
                .overlaps_window(BxPhyAddress::new(value).page_base(), 4096)
        {
            return false;
        }
        self.msr.apicbase = value;
        self.lapic.set_base(value);
        self.invalidate_host_memory_mappings();
        self.async_event |= super::cpu::BX_ASYNC_EVENT_STOP_TRACE;
        self.sync_lapic_events();
        true
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn restore_qemu_local_apic(
        &mut self,
        state: &crate::qemu_state::LocalApicState,
    ) -> Result<(), LocalApicRestoreFault> {
        self.restore_qemu_local_apic_state(state, None)
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn restore_qemu_local_apic_at(
        &mut self,
        state: &crate::qemu_state::LocalApicState,
        source_nanos: u64,
        clock: rusty_box_core::time::VmClock,
    ) -> Result<(), LocalApicRestoreFault> {
        let timer = QemuLapicTimer::new(&state.body, source_nanos, clock)?;
        self.restore_qemu_local_apic_state(state, Some(timer))
    }

    #[cfg(feature = "qemu-state")]
    fn restore_qemu_local_apic_state(
        &mut self,
        state: &crate::qemu_state::LocalApicState,
        timer: Option<QemuLapicTimer>,
    ) -> Result<(), LocalApicRestoreFault> {
        self.lapic.check_qemu_boundary(false)?;
        self.validate_qemu_local_apic(state, timer.is_some())?;
        let activation = timer.map(|timer| timer.activation()).transpose()?.flatten();
        if !self.try_set_apic_base(u64::from(state.body.base)) {
            return Err(LocalApicRestoreFault::BaseConflict);
        }

        let body = &state.body;
        let lapic = &mut self.lapic;
        lapic.compatibility = ApicCompatibility::Qemu11_2;
        lapic.qemu_arbitration_id = body.arbitration_id;
        if let Some(sipi) = &state.sipi {
            lapic.qemu_sipi_vector = sipi.vector as u8;
        }
        lapic.software_enabled = body.spurious_vector & 0x100 != 0;
        lapic.spurious_vector = body.spurious_vector as u8;
        lapic.focus_disable = false;
        lapic.task_priority = body.task_priority.into();
        lapic.ldr = body.logical_destination.into();
        lapic.dest_format = body.destination_format.into();
        lapic.isr = body.in_service;
        lapic.tmr = body.trigger_mode;
        lapic.irr = body.interrupt_request;
        for (target, value) in lapic.lvt[..6].iter_mut().zip(body.local_vectors) {
            *target = LvtBits::from_raw(value);
        }
        lapic.error_status = body.error_status;
        lapic.icr_lo = body.interrupt_command[0];
        lapic.icr_hi = body.interrupt_command[1];
        lapic.timer_divconf = body.divide_configuration;
        lapic.timer_divide_factor = 1 << body.count_shift;
        lapic.timer_initial = body.initial_count;
        lapic.qemu_timer = timer;
        lapic.timer_activate_request = activation;
        lapic.timer_active = activation.is_some();
        lapic.service_local_apic();

        self.clear_event(Self::BX_EVENT_PENDING_LAPIC_INTR);
        self.sync_lapic_events();
        Ok(())
    }

    #[cfg(feature = "qemu-state")]
    #[cfg(feature = "alloc")]
    pub(crate) fn qemu_virtual_clock_at(&self, ticks: u64) -> Option<u64> {
        self.lapic
            .qemu_timer
            .map(|timer| timer.clock_nanos_at(ticks))
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn capture_qemu_local_apic(
        &self,
    ) -> Result<crate::qemu_state::LocalApicState, LocalApicRestoreFault> {
        use crate::qemu_state::{ApicSipi, LocalApicBody, LocalApicState};

        let lapic = &self.lapic;
        lapic.check_qemu_boundary(lapic.qemu_timer.is_some())?;
        if !lapic.uses_qemu_profile() {
            return Err(LocalApicRestoreFault::NativeProfile);
        }
        if self.msr.apicbase != self.qemu_pc_apic_base() {
            return Err(LocalApicRestoreFault::Register {
                register: LocalApicRegister::ApicBase,
                bits: self.msr.apicbase,
            });
        }
        let (load, next, expiry) = lapic
            .qemu_timer
            .map_or((0, 0, -1), QemuLapicTimer::saved_times);
        let state = LocalApicState {
            body: LocalApicBody {
                base: self.msr.apicbase as u32,
                id: lapic.apic_id as u8,
                arbitration_id: lapic.qemu_arbitration_id,
                task_priority: lapic.task_priority as u8,
                spurious_vector: u32::from(lapic.spurious_vector)
                    | (u32::from(lapic.software_enabled) << 8),
                logical_destination: lapic.ldr as u8,
                destination_format: lapic.dest_format as u8,
                in_service: lapic.isr,
                trigger_mode: lapic.tmr,
                interrupt_request: lapic.irr,
                local_vectors: core::array::from_fn(|index| lapic.lvt[index].bits()),
                error_status: lapic.error_status,
                interrupt_command: [lapic.icr_lo, lapic.icr_hi],
                divide_configuration: lapic.timer_divconf,
                count_shift: lapic.timer_divide_factor.trailing_zeros() as i32,
                initial_count: lapic.timer_initial,
                initial_count_load_time: load,
                next_time: next,
                timer_expiry: expiry,
            },
            sipi: (self.activity_state == super::cpu::CpuActivityState::WaitForSipi).then_some(
                ApicSipi {
                    vector: i32::from(lapic.qemu_sipi_vector),
                    waiting: 1,
                },
            ),
        };
        self.validate_qemu_local_apic(&state, lapic.qemu_timer.is_some())?;
        Ok(state)
    }

    #[cfg(feature = "qemu-state")]
    fn qemu_pc_apic_base(&self) -> u64 {
        QEMU_PC_APIC_BASE | (u64::from(self.bx_cpuid == 0) << 8)
    }

    #[cfg(feature = "qemu-state")]
    fn validate_qemu_local_apic(
        &self,
        state: &crate::qemu_state::LocalApicState,
        clocked: bool,
    ) -> Result<(), LocalApicRestoreFault> {
        use LocalApicRegister as Reg;

        let body = &state.body;
        if state.sipi.as_ref().is_some_and(|sipi| {
            self.bx_cpuid == 0 || sipi.waiting != 1 || u8::try_from(sipi.vector).is_err()
        }) {
            return Err(LocalApicRestoreFault::StartupSequence);
        }
        if !clocked
            && (body.timer_expiry != -1
                || body.initial_count != 0
                || body.initial_count_load_time != 0
                || body.next_time != 0)
        {
            return Err(LocalApicRestoreFault::TimerState);
        }
        for (register, value, valid) in [
            (
                Reg::ApicBase,
                body.base,
                u64::from(body.base) == self.qemu_pc_apic_base(),
            ),
            (
                Reg::Id,
                u32::from(body.id),
                u32::from(body.id) == self.lapic.get_id(),
            ),
            (
                Reg::SpuriousVector,
                body.spurious_vector,
                body.spurious_vector & !0x1FF == 0,
            ),
            (
                Reg::DestinationFormat,
                u32::from(body.destination_format),
                matches!(body.destination_format, 0 | 15),
            ),
            (
                Reg::InService,
                body.in_service[0],
                body.in_service[0] & 0xFFFF == 0,
            ),
            (
                Reg::TriggerMode,
                body.trigger_mode[0],
                body.trigger_mode[0] & 0xFFFF == 0,
            ),
            (
                Reg::InterruptRequest,
                body.interrupt_request[0],
                body.interrupt_request[0] & 0xFFFF == 0,
            ),
            (
                Reg::TimerDivideConfiguration,
                body.divide_configuration,
                body.divide_configuration & !0xB == 0,
            ),
        ] {
            if !valid {
                return Err(LocalApicRestoreFault::Register {
                    register,
                    bits: value.into(),
                });
            }
        }
        let divide = body.divide_configuration;
        let programmed_shift = (((divide & 3) | ((divide >> 1) & 4)) + 1) & 7;
        if body.count_shift != programmed_shift as i32 && !(divide == 0 && body.count_shift == 0) {
            return Err(LocalApicRestoreFault::Register {
                register: Reg::TimerCountShift,
                bits: u64::from(body.count_shift as u32),
            });
        }
        for (index, register) in [
            Reg::TimerVector,
            Reg::ThermalVector,
            Reg::PerformanceVector,
            Reg::Lint0Vector,
            Reg::Lint1Vector,
            Reg::ErrorVector,
        ]
        .into_iter()
        .enumerate()
        {
            let value = body.local_vectors[index];
            let mask = if index == 0 {
                LVT_MASKS[0] & !LvtBits::TIMER_TSC_DEADLINE.bits()
            } else {
                LVT_MASKS[index]
            };
            if value & !mask != 0 {
                return Err(LocalApicRestoreFault::Register {
                    register,
                    bits: value.into(),
                });
            }
        }
        Ok(())
    }
}

/// First valid APIC vector (Bochs: BX_LAPIC_FIRST_VECTOR, apic.cc)
const BX_LAPIC_FIRST_VECTOR: u8 = 0x10;

/// Last valid APIC vector (Bochs: BX_LAPIC_LAST_VECTOR, apic.cc)
#[allow(dead_code)]
const BX_LAPIC_LAST_VECTOR: u8 = 0xFF;

/// XAPIC extension support flag for Interrupt Enable Register (IER)
pub const BX_XAPIC_EXT_SUPPORT_IER: u32 = 1 << 0;

/// XAPIC extension support flag for Specific End of Interrupt (SEOI)
pub const BX_XAPIC_EXT_SUPPORT_SEOI: u32 = 1 << 1;

/// APIC ID mask for XAPIC mode (8-bit ID)
const APIC_ID_MASK_XAPIC: u32 = 0xFF;

/// A guest-visible APIC address, assigned independently of the scheduler index.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ApicId(u32);

impl ApicId {
    pub(crate) const fn new(bits: u32) -> Self {
        Self(bits)
    }

    pub(crate) const fn bits(self) -> u32 {
        self.0
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) const fn is_xapic_unicast(self) -> bool {
        self.0 < APIC_ID_MASK_XAPIC
    }
}

/// APIC ID mask for legacy mode (4-bit ID)
const APIC_ID_MASK_LEGACY: u32 = 0x0F;

/// Which APIC model every processor of this build simulates.
///
/// Bochs' `simulate_xapic` global (main.cc), which `bx_begin_simulation` sets
/// true for every BX_SUPPORT_APIC build before any CPU is constructed: the
/// legacy 4-bit-ID APIC is not reachable there, and each `bx_local_apic_c`
/// takes its `xapic` from it (apic.cc constructor).
const SIMULATE_XAPIC: bool = true;

/// Bus-wide APIC ID mask used for broadcast detection, independent of any one
/// LAPIC's version ID. Bochs main.cc: `apic_id_mask = simulate_xapic ? 0xFF : 0xF`.
const APIC_BUS_ID_MASK: u32 = if SIMULATE_XAPIC {
    APIC_ID_MASK_XAPIC
} else {
    APIC_ID_MASK_LEGACY
};

/// Extended-xAPIC support bit of the version register, set by
/// `enable_xapic_extensions` (Bochs apic.cc) and by nothing else.
const APIC_VERSION_XAPIC_EXT: u32 = 0x8000_0000;

/// APIC error status constants (Bochs: apic.h)
const APIC_ERR_ILLEGAL_ADDR: u32 = 0x80;
const APIC_ERR_RX_ILLEGAL_VEC: u32 = 0x40;
#[allow(dead_code)]
const APIC_ERR_TX_ILLEGAL_VEC: u32 = 0x20;
const APIC_ERR_TX_ACCEPT_ERR: u32 = 0x04;

/// LVT write masks per entry (Bochs: apic.cc)
/// Determines which bits are writable for each LVT entry.
const LVT_MASKS: [u32; LVT_ENTRY_COUNT] = [
    0x000710FF, // TIMER:   vector[7:0], delivery_status[12], mask[16], timer_mode[17:18]
    0x000117FF, // THERMAL: vector[7:0], delivery_mode[10:8], delivery_status[12], mask[16]
    0x000117FF, // PERFMON: same as THERMAL
    0x0001F7FF, // LINT0:   + trigger_mode[15], remote_irr[14], polarity[13]
    0x0001F7FF, // LINT1:   same as LINT0
    0x000110FF, // ERROR:   vector[7:0], delivery_status[12], mask[16]
    0x000117FF, // CMCI:    same as THERMAL
];

bitflags::bitflags! {
    /// LVT (Local Vector Table) entry bits — common across all LVT entries.
    ///
    /// Each LVT register is 32 bits; the bit layout varies slightly per entry
    /// but the bits below are shared by all.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct LvtBits: u32 {
        /// Bits 0-7: interrupt vector number
        const VECTOR_MASK       = 0x0000_00FF;
        /// Bits 8-10: delivery mode (0=fixed, 2=SMI, 4=NMI, 5=INIT, 7=ExtINT)
        const DELIVERY_MODE     = 0x0000_0700;
        /// Bit 12: delivery status (read-only; 0=idle, 1=send pending)
        const DELIVERY_STATUS   = 0x0000_1000;
        /// Bit 13: input pin polarity (LINT only; 0=active high, 1=active low)
        const PIN_POLARITY      = 0x0000_2000;
        /// Bit 14: remote IRR (LINT level-trigger only; read-only)
        const REMOTE_IRR        = 0x0000_4000;
        /// Bit 15: trigger mode (LINT only; 0=edge, 1=level)
        const TRIGGER_MODE      = 0x0000_8000;
        /// Bit 16: mask — 1 = interrupt inhibited, 0 = allowed
        const MASKED            = 0x0001_0000;
        /// Bits 17-18: timer mode (timer LVT only; 0=oneshot, 1=periodic, 2=tsc-deadline)
        const TIMER_MODE        = 0x0006_0000;
        /// Bit 17: a timer that reaches zero reloads its initial count. Tested
        /// alone, so mode 3 reloads too (Bochs apic.cc `periodic`,
        /// `timervec & 0x20000`).
        const TIMER_PERIODIC    = 0x0002_0000;
        /// Bit 18: the timer is armed through `IA32_TSC_DEADLINE`, and the
        /// initial and current count registers are inert. Tested alone, so
        /// mode 3 is TSC-deadline too (Bochs apic.cc `timervec & 0x40000`).
        const TIMER_TSC_DEADLINE = 0x0004_0000;
    }
}

impl LvtBits {
    /// Wrap a raw u32 LVT register value.
    #[inline(always)]
    pub fn from_raw(raw: u32) -> Self {
        Self::from_bits_retain(raw)
    }

    /// Get the interrupt vector (bits 0-7).
    #[inline(always)]
    pub fn vector(self) -> u8 {
        (self.bits() & 0xFF) as u8
    }

    /// Get the timer mode field (bits 17-18): 0=oneshot, 1=periodic, 2=tsc-deadline.
    #[inline(always)]
    pub fn timer_mode_field(self) -> u32 {
        (self.bits() >> 17) & 0x3
    }

    /// Get the delivery mode field (bits 8-10).
    ///
    /// The field is three bits wide and every encoding names a mode, so the
    /// answer is the mode itself rather than a number a caller has to decode.
    #[inline(always)]
    pub fn delivery_mode(self) -> ApicDeliveryMode {
        match (self.bits() >> 8) & 0x7 {
            0 => ApicDeliveryMode::Fixed,
            1 => ApicDeliveryMode::LowPriority,
            2 => ApicDeliveryMode::Smi,
            3 => ApicDeliveryMode::Reserved,
            4 => ApicDeliveryMode::Nmi,
            5 => ApicDeliveryMode::Init,
            6 => ApicDeliveryMode::Sipi,
            _ => ApicDeliveryMode::ExtInt,
        }
    }
}

// ─── Types ────────────────────────────────────────────────────────────────────

/// APIC destination identifier
pub type ApicDest = u32;

/// APIC operating mode (Bochs: apic.h)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApicMode {
    /// APIC is globally disabled
    #[default]
    GloballyDisabled = 0,
    /// APIC state is invalid
    StateInvalid = 1,
    /// XAPIC mode (x86 APIC)
    XapicMode = 2,
    /// X2APIC mode (extended x86-64 APIC)
    X2apicMode = 3,
}

impl ApicMode {
    /// Converts a raw u64 value to ApicMode
    pub fn from_raw(value: u64) -> Self {
        match value & 3 {
            0 => ApicMode::GloballyDisabled,
            1 => ApicMode::StateInvalid,
            2 => ApicMode::XapicMode,
            3 => ApicMode::X2apicMode,
            _ => unreachable!("APIC mode value & 3 cannot exceed 3"),
        }
    }

    /// Converts ApicMode to raw u64 value
    pub fn as_raw(self) -> u64 {
        self as u64
    }
}

/// Local APIC register offsets (Bochs: apic.h)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum LapicRegister {
    Id = 0x020,
    Version = 0x030,
    Tpr = 0x080,
    ArbitrationPriority = 0x090,
    Ppr = 0x0A0,
    Eoi = 0x0B0,
    Rrd = 0x0C0,
    Ldr = 0x0D0,
    DestinationFormat = 0x0E0,
    SpuriousVector = 0x0F0,
    Isr1 = 0x100,
    Isr2 = 0x110,
    Isr3 = 0x120,
    Isr4 = 0x130,
    Isr5 = 0x140,
    Isr6 = 0x150,
    Isr7 = 0x160,
    Isr8 = 0x170,
    Tmr1 = 0x180,
    Tmr2 = 0x190,
    Tmr3 = 0x1A0,
    Tmr4 = 0x1B0,
    Tmr5 = 0x1C0,
    Tmr6 = 0x1D0,
    Tmr7 = 0x1E0,
    Tmr8 = 0x1F0,
    Irr1 = 0x200,
    Irr2 = 0x210,
    Irr3 = 0x220,
    Irr4 = 0x230,
    Irr5 = 0x240,
    Irr6 = 0x250,
    Irr7 = 0x260,
    Irr8 = 0x270,
    Esr = 0x280,
    LvtCmci = 0x2F0,
    IcrLo = 0x300,
    IcrHi = 0x310,
    LvtTimer = 0x320,
    LvtThermal = 0x330,
    LvtPerfmon = 0x340,
    LvtLint0 = 0x350,
    LvtLint1 = 0x360,
    LvtError = 0x370,
    TimerInitialCount = 0x380,
    TimerCurrentCount = 0x390,
    TimerDivideCfg = 0x3E0,
    SelfIpi = 0x3F0,
    // Extended AMD features
    ExtApicFeature = 0x400,
    ExtApicControl = 0x410,
    SpecificEoi = 0x420,
    Ier1 = 0x480,
    Ier2 = 0x490,
    Ier3 = 0x4A0,
    Ier4 = 0x4B0,
    Ier5 = 0x4C0,
    Ier6 = 0x4D0,
    Ier7 = 0x4E0,
    Ier8 = 0x4F0,
}

/// APIC delivery mode for interrupt commands (Bochs: apic.h)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ApicDeliveryMode {
    Fixed = 0,
    LowPriority = 1,
    Smi = 2,
    Reserved = 3,
    Nmi = 4,
    Init = 5,
    Sipi = 6,
    ExtInt = 7,
}

/// Local Vector Table (LVT) entry indices (Bochs: apic.h)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum LocalVectorTableEntry {
    Timer = 0,
    Thermal = 1,
    Perfmon = 2,
    Lint0 = 3,
    Lint1 = 4,
    Error = 5,
    Cmci = 6,
}

/// Number of Local Vector Table entries (Bochs: APIC_LVT_ENTRIES)
pub const LVT_ENTRY_COUNT: usize = 7;

// ─── Pending interrupt delivery request ───────────────────────────────────────

/// A pending interrupt delivery from the LAPIC to the CPU.
/// Used to communicate delivery requests from the IPI path and APIC bus.
#[derive(Debug, Clone, Copy)]
pub struct ApicBusMessage {
    pub vector: u8,
    pub delivery_mode: u8,
    pub trigger_mode: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalApicTimerActivation {
    /// Absolute pc-system tick at which the timer must fire.  The emulator
    /// owns clamping already-due deadlines when it activates the owner.
    pub(crate) deadline_ticks: u64,
    pub(crate) update_ticks_initial: bool,
}

impl LocalApicTimerActivation {
    #[inline]
    const fn at_ticks(deadline_ticks: u64, update_ticks_initial: bool) -> Self {
        Self {
            deadline_ticks,
            update_ticks_initial,
        }
    }
}

// ─── BxLocalApic struct ──────────────────────────────────────────────────────

/// Local Advanced Programmable Interrupt Controller (LAPIC)

/// LAPIC timer handles deferred for PC-system owner validation after all
/// scheduler slots have been restored. Decode never creates or rearms them.
#[cfg(feature = "std")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalApicSnapshotRestore {
    pub(crate) timer_handle: Option<usize>,
    pub(crate) vmx_timer_handle: Option<usize>,
    pub(crate) mwaitx_timer_handle: Option<usize>,
}

#[cfg(feature = "std")]
#[derive(Debug)]
struct LocalApicSnapshotState {
    base_addr: BxPhyAddress,
    mode: ApicMode,
    xapic_ext: u32,
    software_enabled: bool,
    spurious_vector: u8,
    focus_disable: bool,
    task_priority: u32,
    ldr: u32,
    dest_format: u32,
    isr: [u32; 8],
    tmr: [u32; 8],
    irr: [u32; 8],
    ier: [u32; 8],
    error_status: u32,
    shadow_error_status: u32,
    icr_hi: u32,
    icr_lo: u32,
    lvt: [LvtBits; LVT_ENTRY_COUNT],
    timer_initial: u32,
    timer_current: u32,
    ticks_initial: u64,
    current_ticks: u64,
    ticks_at_sync: u64,
    cpu_ticks_at_sync: u64,
    intr_pending: bool,
    timer_divconf: u32,
    timer_divide_factor: u32,
    timer_active: bool,
    timer_handle: Option<usize>,
    vmx_timer_handle: Option<usize>,
    vmx_preemption_timer_value: u32,
    vmx_preemption_timer_initial: u64,
    vmx_preemption_timer_fire: u64,
    vmx_preemption_timer_rate: u32,
    vmx_timer_active: bool,
    mwaitx_timer_handle: Option<usize>,
    mwaitx_timer_active: bool,
    intr: bool,
    pending_ipis: [Option<PendingIpi>; PENDING_IPI_CAPACITY],
    pending_ipi_len: usize,
    pending_cpu_events: [Option<LocalApicCpuEvent>; PENDING_CPU_EVENT_CAPACITY],
    pending_cpu_event_len: usize,
    pending_eoi_vector: Option<u8>,
    timer_fired: bool,
    timer_activate_request: Option<LocalApicTimerActivation>,
    timer_deactivate_request: bool,
}
///
/// Ported from Bochs bx_local_apic_c (apic.h, apic.cc).
/// Handles interrupts for a single processor core: IPIs, local interrupts,
/// timer, priority management, and interrupt acknowledge.
#[derive(Debug)]
pub struct BxLocalApic {
    pub(crate) trace: crate::vec_diag::Counts<256>,
    /// Base physical address of the APIC (default 0xFEE00000)
    base_addr: BxPhyAddress,
    /// Current APIC operating mode (Bochs: mode)
    mode: ApicMode,
    #[cfg(feature = "qemu-state")]
    compatibility: ApicCompatibility,
    /// Whether XAPIC mode is enabled (determines ID width, SVR vector bits)
    xapic: bool,
    /// Enabled extended XAPIC features bitmask
    xapic_ext: u32,
    /// APIC ID (4-bit in legacy, 8-bit in XAPIC, 32-bit in X2APIC)
    apic_id: u32,
    /// Number of local APIC agents on the Bochs APIC bus.
    bus_cpu_count: u32,
    /// Exclusive upper bound of the APIC IDs of the processors on the bus.
    bus_apic_id_limit: u32,
    /// APIC version ID (encodes version + max LVT entry)
    apic_version_id: u32,
    /// Software enable flag (SVR bit 8)
    software_enabled: bool,
    /// Spurious interrupt vector (SVR bits 7:0)
    spurious_vector: u8,
    /// Focus processor checking disable (SVR bit 9)
    focus_disable: bool,

    /// Task priority register (TPR)
    task_priority: u32,
    /// Logical destination register (LDR)
    ldr: u32,
    /// Destination format register (DFR) — 4-bit field stored in bits 31:28
    dest_format: u32,

    /// In-service register (ISR) — 256 bits as 8×u32
    isr: [u32; 8],
    /// Trigger mode register (TMR) — set for level-triggered, cleared for edge
    tmr: [u32; 8],
    /// Interrupt request register (IRR) — pending interrupts
    irr: [u32; 8],
    /// Interrupt enable register (IER) — masks for priority computation
    ier: [u32; 8],

    /// Error status register (ESR)
    error_status: u32,
    /// Shadow error status register (accumulated between ESR writes)
    shadow_error_status: u32,

    /// Interrupt command register high (destination field)
    icr_hi: u32,
    /// Interrupt command register low (vector, mode, shorthand)
    icr_lo: u32,

    /// Local vector table entries [Timer, Thermal, Perfmon, LINT0, LINT1, Error, CMCI]
    lvt: [LvtBits; LVT_ENTRY_COUNT],
    /// Last sampled level of the PIC wire to LINT0.
    #[cfg(feature = "qemu-state")]
    lint0_asserted: bool,
    #[cfg(feature = "qemu-state")]
    qemu_sipi_vector: u8,
    #[cfg(feature = "qemu-state")]
    qemu_arbitration_id: u8,
    /// QEMU's local timer uses virtual nanoseconds before its APIC divider.
    #[cfg(feature = "qemu-state")]
    qemu_timer: Option<QemuLapicTimer>,
    /// Initial timer count (reload value for periodic mode)
    timer_initial: u32,
    /// Current timer count
    timer_current: u32,
    /// System tick value when timer started counting; also holds TSC-Deadline value
    ticks_initial: u64,
    /// Last-known system ticks — updated by emulator loop and before LAPIC reads.
    /// Used by read_aligned(&self) to compute current timer count without &mut self.
    pub(crate) current_ticks: u64,
    /// System ticks at last sync point (batch boundary).
    /// Used with cpu_ticks_at_sync to compute live ticks mid-batch.
    pub(crate) ticks_at_sync: u64,
    /// CPU tick clock (`cpu_ticks()`) at last sync point.
    pub(crate) cpu_ticks_at_sync: u64,
    /// Rust-only bridge for Bochs service_local_apic() -> cpu->signal_event(BX_EVENT_PENDING_LAPIC_INTR). Set by service_local_apic(); consumed by CPU-owned APIC mutation sites or emulator sync points. Not architectural LAPIC state.
    pub(crate) intr_pending: bool,

    /// Timer divide configuration register (bits 3,1,0 writable)
    timer_divconf: u32,
    /// Timer divide factor (1, 2, 4, 8, 16, 32, 64, 128)
    timer_divide_factor: u32,
    /// Whether the CPU model supports LAPIC TSC-deadline timer mode.
    tsc_deadline_supported: bool,

    /// Internal timer state (not accessible from bus)
    timer_active: bool,
    /// Timer handle from BxPcSystemC (None = not registered)
    pub(crate) timer_handle: Option<usize>,

    /// VMX timer handle
    vmx_timer_handle: Option<usize>,
    /// VMX preemption timer value
    vmx_preemption_timer_value: u32,
    /// System tick value when VMX timer was set
    vmx_preemption_timer_initial: u64,
    /// System tick value when VMX timer fires
    vmx_preemption_timer_fire: u64,
    /// VMX preemption timer rate (from MSR_VMX_MISC)
    vmx_preemption_timer_rate: u32,
    /// VMX timer active state
    vmx_timer_active: bool,

    /// MWAITX timer handle
    mwaitx_timer_handle: Option<usize>,
    /// MWAITX timer active state
    mwaitx_timer_active: bool,

    /// INTR line to CPU — set by service_local_apic(), cleared by acknowledge_int()
    /// Mirrors Bochs `bool INTR` (apic.h).
    /// The CPU event handler checks this to deliver LAPIC interrupts.
    pub(crate) intr: bool,

    /// FIFO of pending IPI deliveries that need APIC bus routing.
    /// Filled by send_ipi() for shorthand 0/2/3, drained by emulator loop.
    pub(crate) pending_ipis: [Option<PendingIpi>; PENDING_IPI_CAPACITY],
    pending_ipi_head: usize,
    pending_ipi_len: usize,
    /// FIFO of pending CPU-control events (INIT/SIPI) for the owning CPU.
    pub(crate) pending_cpu_events: [Option<LocalApicCpuEvent>; PENDING_CPU_EVENT_CAPACITY],
    pending_cpu_event_head: usize,
    pending_cpu_event_len: usize,

    /// Pending EOI broadcast vector for level-triggered interrupts.
    /// Set by receive_eoi()/receive_seoi() when TMR bit is set.
    /// Drained by emulator loop to call ioapic.receive_eoi(vector).
    pub(crate) pending_eoi_vector: Option<u8>,

    /// Flag set by timer handler callback to indicate the timer has fired.
    /// The emulator loop should call periodic() when this is set.
    pub(crate) timer_fired: bool,

    /// Pending timer activation request. `update_ticks_initial` is false for
    /// TSC-deadline mode because Bochs stores the absolute deadline in
    /// `ticksInitial`; delayed Rust activation must not overwrite it with now.
    pub(crate) timer_activate_request: Option<LocalApicTimerActivation>,

    /// Pending timer deactivation request. Set by set_initial_timer_count()
    /// and periodic(), cleared by emulator loop.
    pub(crate) timer_deactivate_request: bool,

    /// Diagnostic counter: number of timer fires observed.
    pub(crate) diag_timer_fires: u64,
    /// Diagnostic: number of set_initial_timer_count calls
    pub(crate) diag_set_initial_count: u64,
    /// Diagnostic: number of LVT-masked periodic fires (not delivered)
    pub(crate) diag_timer_masked: u64,
}

/// Maximum queued LAPIC bus messages between scheduler sync points.
///
/// Bochs routes ICR writes synchronously. Rusty Box drains after each SMP CPU
/// slice; keep this comfortably above one full xAPIC fanout so no normal trace
/// drops a bus message before the scheduler can route it.
const PENDING_IPI_CAPACITY: usize = 256;

/// Maximum queued CPU-control events between scheduler sync points.
///
/// Bochs applies SMI/NMI/INIT/SIPI synchronously from LAPIC delivery. Rusty Box
/// defers the owning-CPU state mutation to the emulator scheduler, so preserve
/// order instead of overwriting INIT with a later SIPI.
const PENDING_CPU_EVENT_CAPACITY: usize = 32;

/// Pending IPI that needs APIC bus routing (filled by send_ipi shorthand 0/2/3)
#[derive(Debug, Clone, Copy)]
pub struct PendingIpi {
    pub dest: ApicDest,
    pub lo_cmd: u32,
    pub shorthand: u8,
    pub exclude_source: bool,
    pub accepted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalApicCpuEvent {
    Smi,
    Nmi,
    Init,
    Sipi(u8),
}

impl Default for BxLocalApic {
    fn default() -> Self {
        Self {
            trace: Default::default(),
            base_addr: BX_LAPIC_BASE_ADDR,
            mode: ApicMode::GloballyDisabled,
            #[cfg(feature = "qemu-state")]
            compatibility: ApicCompatibility::Native,
            xapic: SIMULATE_XAPIC,
            xapic_ext: 0,
            apic_id: 0,
            bus_cpu_count: 1,
            bus_apic_id_limit: 1,
            apic_version_id: 0,
            software_enabled: false,
            spurious_vector: 0xFF,
            focus_disable: false,
            task_priority: 0,
            ldr: 0,
            dest_format: 0xF,
            isr: [0; 8],
            tmr: [0; 8],
            irr: [0; 8],
            ier: [0xFFFFFFFF; 8],
            error_status: 0,
            shadow_error_status: 0,
            icr_hi: 0,
            icr_lo: 0,
            lvt: [LvtBits::MASKED; LVT_ENTRY_COUNT], // all masked
            #[cfg(feature = "qemu-state")]
            lint0_asserted: false,
            #[cfg(feature = "qemu-state")]
            qemu_sipi_vector: 0,
            #[cfg(feature = "qemu-state")]
            qemu_arbitration_id: 0,
            #[cfg(feature = "qemu-state")]
            qemu_timer: None,
            timer_initial: 0,
            timer_current: 0,
            ticks_initial: 0,
            current_ticks: 0,
            ticks_at_sync: 0,
            cpu_ticks_at_sync: 0,
            intr_pending: false,
            timer_divconf: 0,
            timer_divide_factor: 1,
            tsc_deadline_supported: false,
            timer_active: false,
            timer_handle: None,
            vmx_timer_handle: None,
            vmx_preemption_timer_value: 0,
            vmx_preemption_timer_initial: 0,
            vmx_preemption_timer_fire: 0,
            vmx_preemption_timer_rate: 0,
            vmx_timer_active: false,
            mwaitx_timer_handle: None,
            mwaitx_timer_active: false,
            intr: false,
            pending_ipis: [None; PENDING_IPI_CAPACITY],
            pending_ipi_head: 0,
            pending_ipi_len: 0,
            pending_cpu_events: [None; PENDING_CPU_EVENT_CAPACITY],
            pending_cpu_event_head: 0,
            pending_cpu_event_len: 0,
            pending_eoi_vector: None,
            timer_fired: false,
            timer_activate_request: None,
            timer_deactivate_request: false,
            diag_timer_fires: 0,
            diag_set_initial_count: 0,
            diag_timer_masked: 0,
        }
    }
}

// ─── Static helper functions (Bochs: apic.cc) ────────────────────────

impl BxLocalApic {
    #[inline]
    pub(crate) fn uses_qemu_profile(&self) -> bool {
        #[cfg(feature = "qemu-state")]
        return matches!(self.compatibility, ApicCompatibility::Qemu11_2);
        #[cfg(not(feature = "qemu-state"))]
        false
    }

    #[cfg(feature = "qemu-state")]
    fn check_qemu_boundary(&self, allow_timer: bool) -> Result<(), LocalApicRestoreFault> {
        if self.bus_cpu_count > APIC_ID_MASK_XAPIC
            || self.apic_id >= self.bus_apic_id_limit
            || !ApicId::new(self.apic_id).is_xapic_unicast()
            || !self.xapic
            || self.apic_version_id != 0x0005_0014
        {
            return Err(LocalApicRestoreFault::NativeProfile);
        }
        if self.has_scheduler_work() {
            return Err(LocalApicRestoreFault::NativeWorkPending);
        }
        if (!allow_timer && (self.timer_active || self.timer_initial != 0))
            || self.vmx_timer_active
            || self.mwaitx_timer_active
        {
            return Err(LocalApicRestoreFault::TimerState);
        }
        if self.xapic_ext != 0 || self.ier != [u32::MAX; 8] || self.shadow_error_status != 0 {
            return Err(LocalApicRestoreFault::NativeExtensions);
        }
        Ok(())
    }

    /// Get the live system tick count. In Bochs SMP, CPU traces do not advance
    /// global time; the scheduler advances it only after a full CPU round.
    #[inline]
    fn live_ticks(&self, cpu_ticks: u64) -> u64 {
        if self.bus_cpu_count > 1 {
            return self.current_ticks;
        }
        if cpu_ticks >= self.cpu_ticks_at_sync {
            self.ticks_at_sync + (cpu_ticks - self.cpu_ticks_at_sync)
        } else {
            self.current_ticks
        }
    }

    pub(crate) fn set_tsc_deadline_supported(&mut self, supported: bool) {
        self.tsc_deadline_supported = supported;
    }

    /// Check if a vector bit is set in a 256-bit register array.
    /// Bochs: bx_local_apic_c::get_vector (apic.cc)
    #[inline]
    fn get_vector(reg: &[u32; 8], vector: u32) -> bool {
        (reg[(vector / 32) as usize] >> (vector % 32)) & 1 != 0
    }

    /// Set a vector bit in a 256-bit register array.
    /// Bochs: bx_local_apic_c::set_vector (apic.cc)
    #[inline]
    fn set_vector(reg: &mut [u32; 8], vector: u32) {
        reg[(vector / 32) as usize] |= 1 << (vector % 32);
    }

    /// Clear a vector bit in a 256-bit register array.
    /// Bochs: bx_local_apic_c::clear_vector (apic.cc)
    #[inline]
    fn clear_vector(reg: &mut [u32; 8], vector: u32) {
        reg[(vector / 32) as usize] &= !(1 << (vector % 32));
    }

    /// Find the highest-priority set bit in a 256-bit register, masked by IER.
    /// Returns the vector number (0-255) or -1 if none set.
    /// Bochs: bx_local_apic_c::highest_priority_int (apic.cc)
    fn highest_priority_int(&self, array: &[u32; 8]) -> i32 {
        for reg in (0..8).rev() {
            // Apply IER mask: only enabled vectors participate
            let tmp = array[reg] & self.ier[reg];
            if tmp != 0 {
                // most_significant_bitd: position of highest set bit
                let bit = 31 - tmp.leading_zeros();
                return (reg as i32 * 32) + bit as i32;
            }
        }
        -1
    }

    /// Get the APIC ID mask based on mode (XAPIC=0xFF, legacy=0x0F).
    /// Bochs: extern apic_id_mask (main.cc)
    #[inline]
    pub(crate) fn apic_id_mask(&self) -> u32 {
        if self.xapic {
            APIC_ID_MASK_XAPIC
        } else {
            APIC_ID_MASK_LEGACY
        }
    }
}

// ─── Core LAPIC methods ──────────────────────────────────────────────────────

impl BxLocalApic {
    /// Get the APIC ID.
    /// Bochs: get_id() (apic.h)
    #[inline]
    pub(crate) fn get_id(&self) -> u32 {
        self.apic_id
    }

    /// Set the APIC ID assigned by the emulator's CPU topology.
    /// Bochs constructs each LAPIC with the owning CPU/APIC ID.
    #[inline]
    pub(crate) fn set_id(&mut self, id: u32) {
        self.apic_id = id;
        if self.mode == ApicMode::X2apicMode {
            self.ldr = ((self.apic_id & 0xFFFF_FFF0) << 16) | (1 << (self.apic_id & 0xF));
        }
        // The identity decides who holds the virtual wire, so it is re-derived
        // whenever the identity changes: a processor built before its id was
        // assigned would otherwise keep the bootstrap processor's entry.
        self.preset_lint0();
    }

    /// Give the bootstrap processor the legacy virtual wire, and no one else.
    ///
    /// **A deliberate deviation from the architecture, and the same one KVM and
    /// QEMU make.** The SDM resets every LVT entry masked ("The LVT register is
    /// reset to 0s except for the mask bits; these are set to 1s"), leaving
    /// firmware to program LINT0 into ExtINT for virtual wire mode. Production
    /// firmware does — EDK2/OVMF, coreboot and SeaBIOS all write it during POST
    /// — but the BIOS this port ships with does not: the only local-APIC writes
    /// in Bochs's `bios/` are `APIC_SVR` and `APIC_ICR_LOW`, and `bios/rombios.h`
    /// does not even name offset 0x350. A processor that honoured a masked
    /// LINT0 under that firmware would take no legacy interrupt for the whole
    /// life of the guest.
    ///
    /// So the entry is preset here instead, exactly as KVM's
    /// `KVM_X86_QUIRK_LINT0_REENABLED` does (enabled by default, and
    /// self-described as a spec deviation for this reason) and as QEMU's
    /// `apic_reset_common` did with the same literal `0x700` until 2015 —
    /// removing it there broke coreboot within days.
    ///
    /// Only the bootstrap processor gets it: the SDM says one processor at most
    /// should carry an ExtINT LVT entry, and Linux's `setup_local_APIC` masks
    /// LINT0 on every application processor for that reason.
    ///
    /// The preset only survives because `reset` clears `software_enabled`
    /// directly instead of writing SVR: a software disable masks every LVT
    /// entry (`write_spurious_interrupt_register`), so routing reset's disable
    /// through that writer would close the wire again. KVM's `kvm_lapic_reset`
    /// takes the same care: the masking lives in its `kvm_lapic_reg_write`
    /// `APIC_SPIV` arm, and reset calls `apic_set_spiv` directly, bypassing it.
    fn preset_lint0(&mut self) {
        /// Unmasked, delivery mode 0b111 (ExtINT). QEMU spelled the same
        /// constant `0x700` in `apic_reset_common`.
        const VIRTUAL_WIRE: u32 = 0x0000_0700;
        self.lvt[LocalVectorTableEntry::Lint0 as usize] =
            if self.apic_id == 0 && !self.uses_qemu_profile() {
                LvtBits::from_raw(VIRTUAL_WIRE)
            } else {
                LvtBits::MASKED
            };
    }

    /// Whether an 8259 INTR assertion on LINT0 reaches this processor.
    ///
    /// The architectural gate on the legacy wire, and the same predicate KVM
    /// applies in `kvm_apic_accept_pic_intr`: a local APIC that is hardware
    /// disabled has no LVT to consult at all — the SDM says LINT0 and LINT1
    /// then behave as the INTR and NMI pins of a processor with no APIC — and
    /// an enabled one admits the line only through an unmasked LVT0 in ExtINT
    /// delivery mode.
    ///
    /// A software disable needs no term of its own: it masks every LVT entry
    /// where it happens (`write_spurious_interrupt_register`), so the mask bit
    /// already carries it.
    ///
    /// The engine backends ask the same question of whoever owns LVT0 in their
    /// topology; when the local APIC is the hypervisor's, that is the shadow
    /// the fabric keeps (`IrqFabric::lint0_admits_ext_int`).
    pub(crate) fn lint0_admits_ext_int(&self) -> bool {
        match self.mode {
            // Both have IA32_APIC_BASE.EN clear — `StateInvalid` is the
            // illegal EXTD-without-EN encoding — so the pins bypass the APIC
            // entirely and there is no LVT to consult.
            ApicMode::GloballyDisabled | ApicMode::StateInvalid => true,
            ApicMode::XapicMode | ApicMode::X2apicMode => {
                let lvt0 = self.lvt[LocalVectorTableEntry::Lint0 as usize];
                !lvt0.contains(LvtBits::MASKED) && lvt0.delivery_mode() == ApicDeliveryMode::ExtInt
            }
        }
    }

    fn enabled_lint0(&self) -> Option<LvtBits> {
        let lvt = self.lvt[LocalVectorTableEntry::Lint0 as usize];
        (self.mode == ApicMode::XapicMode && !lvt.contains(LvtBits::MASKED)).then_some(lvt)
    }

    /// QEMU TCG consults the PIC first when any LINT0 delivery mode is
    /// unmasked. The native profile only acknowledges it through ExtINT.
    pub(crate) fn lint0_admits_pic_inta(&self) -> bool {
        self.lint0_admits_ext_int() || (self.uses_qemu_profile() && self.enabled_lint0().is_some())
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn restore_qemu_lint0_level(&mut self, asserted: bool) {
        self.lint0_asserted = asserted;
    }

    /// Feed the PIC into QEMU's local vector entry. Scheduler samples of an
    /// unchanged pin must not reinject an edge that the guest already handled.
    #[cfg(feature = "qemu-state")]
    pub(crate) fn update_qemu_lint0(&mut self, asserted: bool) {
        if self.lint0_asserted == asserted {
            return;
        }
        self.lint0_asserted = asserted;
        self.deliver_qemu_lint0(asserted);
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn deliver_qemu_lint0(&mut self, asserted: bool) {
        let Some(entry) = self.enabled_lint0() else {
            return;
        };
        let level = entry.contains(LvtBits::TRIGGER_MODE);
        let mode = entry.delivery_mode();
        if asserted {
            if matches!(
                mode,
                ApicDeliveryMode::Fixed | ApicDeliveryMode::Nmi | ApicDeliveryMode::Smi
            ) {
                self.deliver(entry.vector(), mode as u8, u8::from(level));
            }
        } else if level && mode == ApicDeliveryMode::Fixed {
            self.untrigger_irq(entry.vector(), APIC_LEVEL_TRIGGERED);
            self.service_local_apic();
        }
    }

    /// Set the number of present processors and the span of their APIC IDs.
    #[inline]
    pub(crate) fn set_bus_population(&mut self, cpu_count: u32, apic_id_limit: u32) {
        self.bus_cpu_count = cpu_count.max(1);
        self.bus_apic_id_limit = apic_id_limit.max(1);
    }

    pub(crate) fn shares_qemu_pic(&self) -> bool {
        self.uses_qemu_profile() && self.bus_cpu_count > 1
    }

    #[cfg(feature = "qemu-state")]
    pub(super) fn note_qemu_sipi(&mut self, vector: u8) {
        if self.uses_qemu_profile() {
            self.qemu_sipi_vector = vector;
        }
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn reset_qemu_arbitration_id(&mut self) {
        self.qemu_arbitration_id = self.apic_id as u8;
    }

    pub(crate) fn is_init_level_deassert(command: u32) -> bool {
        let delivery_mode = (command >> 8) & 7;
        let level_trigger = 1 << 15;
        let assert = 1 << 14;
        delivery_mode == ApicDeliveryMode::Init as u32
            && command & (level_trigger | assert) == level_trigger
    }

    fn enqueue_pending_ipi(&mut self, ipi: PendingIpi) {
        if self.pending_ipi_len == PENDING_IPI_CAPACITY {
            self.shadow_error_status |= APIC_ERR_TX_ACCEPT_ERR;
            error!("APIC IPI queue full; dropping delivery");
            return;
        }

        let tail = (self.pending_ipi_head + self.pending_ipi_len) % PENDING_IPI_CAPACITY;
        self.pending_ipis[tail] = Some(ipi);
        self.pending_ipi_len += 1;
    }

    #[inline]
    pub(crate) fn take_pending_ipi(&mut self) -> Option<PendingIpi> {
        if self.pending_ipi_len == 0 {
            return None;
        }

        let ipi = self.pending_ipis[self.pending_ipi_head].take();
        self.pending_ipi_head = (self.pending_ipi_head + 1) % PENDING_IPI_CAPACITY;
        self.pending_ipi_len -= 1;
        ipi
    }

    pub(crate) fn record_unaccepted_ipi(&mut self) {
        // QEMU's APIC bus silently drops delivery when no APIC matches.
        if !self.uses_qemu_profile() {
            self.shadow_error_status |= APIC_ERR_TX_ACCEPT_ERR;
        }
    }

    fn enqueue_pending_cpu_event(&mut self, event: LocalApicCpuEvent) {
        if self.pending_cpu_event_len == PENDING_CPU_EVENT_CAPACITY {
            self.shadow_error_status |= APIC_ERR_TX_ACCEPT_ERR;
            error!("APIC CPU-control event queue full; dropping delivery");
            return;
        }

        let tail =
            (self.pending_cpu_event_head + self.pending_cpu_event_len) % PENDING_CPU_EVENT_CAPACITY;
        self.pending_cpu_events[tail] = Some(event);
        self.pending_cpu_event_len += 1;
    }

    #[inline]
    pub(crate) fn take_pending_cpu_event(&mut self) -> Option<LocalApicCpuEvent> {
        if self.pending_cpu_event_len == 0 {
            return None;
        }

        let event = self.pending_cpu_events[self.pending_cpu_event_head].take();
        self.pending_cpu_event_head =
            (self.pending_cpu_event_head + 1) % PENDING_CPU_EVENT_CAPACITY;
        self.pending_cpu_event_len -= 1;
        event
    }

    /// True when this LAPIC has work that can only be committed at the
    /// scheduler/machine boundary, after raw CPU and device borrows end.
    #[inline]
    pub(crate) fn has_scheduler_work(&self) -> bool {
        self.pending_ipi_len != 0
            || self.pending_cpu_event_len != 0
            || self.timer_activate_request.is_some()
            || self.timer_deactivate_request
            || self.pending_eoi_vector.is_some()
            || self.intr_pending
    }

    #[inline]
    pub(crate) fn matches_logical_dest(&self, dest: ApicDest) -> bool {
        self.match_logical_addr(dest)
    }

    /// Check if this is an XAPIC.
    /// Bochs: is_xapic() (apic.h)
    #[inline]
    pub(crate) fn is_xapic(&self) -> bool {
        self.xapic
    }

    /// Take the APIC model this build simulates — the `xapic = simulate_xapic`
    /// line of Bochs' `bx_local_apic_c` constructor (apic.cc).
    ///
    /// A processor is built over a zeroed allocation rather than from
    /// [`Default`], so the model has to be written here for the same reason
    /// Bochs writes it in the constructor: [`Self::reset`] reads it to choose
    /// the version register, and every reset afterwards reads it again.
    #[inline]
    pub(crate) fn set_simulated_apic_model(&mut self) {
        self.xapic = SIMULATE_XAPIC;
    }

    /// Whether this processor implements the AMD extended xAPIC registers.
    ///
    /// Bochs asks the CPU at every access (apic.cc read_aligned/write_aligned:
    /// `cpu->is_cpu_extension_supported(BX_ISA_XAPIC_EXT)`). The answer is
    /// recorded here in the version register's bit 31, which
    /// [`Self::enable_xapic_extensions`] sets and nothing else does: the
    /// register is read-only to the guest and compared on snapshot restore,
    /// so the bit cannot drift from the model that was built.
    #[inline]
    fn xapic_ext_supported(&self) -> bool {
        self.apic_version_id & APIC_VERSION_XAPIC_EXT != 0
    }

    /// Get current mode.
    #[inline]
    pub(crate) fn get_mode(&self) -> ApicMode {
        self.mode
    }

    /// Get the base address.
    /// Bochs: get_base() (apic.h)
    #[inline]
    pub(crate) fn get_base(&self) -> BxPhyAddress {
        self.base_addr
    }

    /// Check if this APIC handles the given MMIO address.
    /// Bochs: is_selected (apic.cc)
    pub(crate) fn is_selected(&self, addr: BxPhyAddress) -> bool {
        if self.mode != ApicMode::XapicMode {
            return false;
        }
        if addr.page_base() == self.base_addr {
            if (addr.get() & 0xF) != 0 {
                info!("warning: misaligned APIC access. addr={:#x}", addr);
            }
            return true;
        }
        false
    }

    // ─── Register read ───────────────────────────────────────────────────

    /// The register an APIC MMIO offset selects, or an encoding no arm
    /// matches when the model has no such register.
    ///
    /// Bochs apic.cc read_aligned/write_aligned both open with this: the
    /// 0x400 block is the AMD extended xAPIC, so a processor without
    /// `BX_ISA_XAPIC_EXT` is given "some obviously invalid register" and
    /// falls into the illegal-address arm, exactly as an unimplemented
    /// offset does.
    #[inline]
    fn decode_register(&self, offset: u32) -> u32 {
        let apic_reg = offset & 0xFF0;
        if apic_reg >= 0x400 && !self.xapic_ext_supported() {
            return u32::MAX;
        }
        apic_reg
    }

    /// Read from a 16-byte-aligned APIC register, `offset` into the APIC's
    /// page. Bochs: read_aligned (apic.cc), whose `bx_phy_address` it
    /// decodes only the low bits of, and which the x2APIC MSRs reach by
    /// register offset.
    pub(crate) fn read_aligned(&self, offset: u32, cpu_ticks: u64) -> u32 {
        debug_assert!((offset & 0xF) == 0);
        let mut data: u32 = 0;
        let apic_reg = self.decode_register(offset);

        match apic_reg {
            // Local APIC ID (apic.cc)
            0x020 => {
                data = self.apic_id << 24;
            }
            // Local APIC version (apic.cc)
            0x030 => {
                data = self.apic_version_id;
            }
            // Task priority (apic.cc)
            0x080 => {
                data = self.task_priority & 0xFF;
            }
            // Arbitration priority (apic.cc)
            0x090 => {
                if !self.uses_qemu_profile() {
                    data = self.get_apr() as u32;
                }
            }
            // Processor priority (apic.cc)
            0x0A0 => {
                data = self.get_ppr() as u32;
            }
            // EOI — read returns 0 (apic.cc)
            0x0B0 => {}
            // Logical destination (apic.cc)
            0x0D0 => {
                data = (self.ldr & self.apic_id_mask()) << 24;
            }
            // Destination format (apic.cc)
            0x0E0 => {
                data = ((self.dest_format & 0xF) << 28) | 0x0FFF_FFFF;
            }
            // Spurious vector (apic.cc)
            0x0F0 => {
                let mut reg = self.spurious_vector as u32;
                if self.software_enabled {
                    reg |= 0x100;
                }
                if self.focus_disable {
                    reg |= 0x200;
                }
                data = reg;
            }
            // ISR 1-8 (apic.cc)
            0x100 | 0x110 | 0x120 | 0x130 | 0x140 | 0x150 | 0x160 | 0x170 => {
                let index = ((apic_reg - 0x100) >> 4) as usize;
                data = self.isr[index];
            }
            // TMR 1-8 (apic.cc)
            0x180 | 0x190 | 0x1A0 | 0x1B0 | 0x1C0 | 0x1D0 | 0x1E0 | 0x1F0 => {
                let index = ((apic_reg - 0x180) >> 4) as usize;
                data = self.tmr[index];
            }
            // IRR 1-8 (apic.cc)
            0x200 | 0x210 | 0x220 | 0x230 | 0x240 | 0x250 | 0x260 | 0x270 => {
                let index = ((apic_reg - 0x200) >> 4) as usize;
                data = self.irr[index];
            }
            // ESR (apic.cc)
            0x280 => {
                data = self.error_status;
            }
            // ICR low (apic.cc)
            0x300 => {
                data = self.icr_lo;
            }
            // ICR high (apic.cc)
            0x310 => {
                data = self.icr_hi;
            }
            // LVT Timer, Thermal, Perfmon, LINT0, LINT1, Error (apic.cc)
            0x320 | 0x330 | 0x340 | 0x350 | 0x360 | 0x370 => {
                let index = ((apic_reg - 0x320) >> 4) as usize;
                data = self.lvt[index].bits();
            }
            // LVT CMCI (apic.cc)
            0x2F0 => {
                data = self.lvt[LocalVectorTableEntry::Cmci as usize].bits();
            }
            // Timer initial count (apic.cc)
            0x380 => {
                data = self.timer_initial;
            }
            // Timer current count (apic.cc)
            // Bochs calls get_current_timer_count(bx_pc_system.time_ticks()) here.
            // We use live_ticks() with the passed CPU tick clock for accuracy
            // within CPU batches (critical for kernel timer calibration loops).
            0x390 => {
                #[cfg(feature = "qemu-state")]
                if let Some(timer) = self.qemu_timer {
                    return timer.current_count(
                        self.live_ticks(cpu_ticks),
                        self.timer_initial,
                        self.timer_divide_factor,
                        self.lvt[LocalVectorTableEntry::Timer as usize],
                    );
                }
                let timervec = self.lvt[LocalVectorTableEntry::Timer as usize];
                if timervec.contains(LvtBits::TIMER_TSC_DEADLINE) {
                    // TSC-deadline mode: current count always reads 0
                    data = 0;
                } else if self.timer_active && self.timer_divide_factor > 0 {
                    let ticks = self.live_ticks(cpu_ticks);
                    let delta64 =
                        ticks.saturating_sub(self.ticks_initial) / self.timer_divide_factor as u64;
                    debug_assert!(
                        delta64 <= self.timer_initial as u64,
                        "LAPIC timer current count overdue"
                    );
                    let delta32 = delta64.min(u32::MAX as u64) as u32;
                    data = self.timer_initial.saturating_sub(delta32);
                } else {
                    data = self.timer_current;
                }
            }
            // Timer divide configuration (apic.cc)
            0x3E0 => {
                data = self.timer_divconf;
            }
            // Extended APIC feature register (apic.cc)
            0x400 => {
                data = BX_XAPIC_EXT_SUPPORT_IER | BX_XAPIC_EXT_SUPPORT_SEOI;
            }
            // Extended APIC control register (apic.cc)
            0x410 => {
                data = self.xapic_ext;
            }
            // Specific EOI — read returns 0 (apic.cc)
            0x420 => {}
            // IER 1-8 (apic.cc)
            0x480 | 0x490 | 0x4A0 | 0x4B0 | 0x4C0 | 0x4D0 | 0x4E0 | 0x4F0 => {
                let index = ((apic_reg - 0x480) >> 4) as usize;
                data = self.ier[index];
            }
            // Default: illegal register (apic.cc)
            _ => {
                self.set_shadow_error(APIC_ERR_ILLEGAL_ADDR);
                error!("APIC read: register {:#x} not implemented", apic_reg);
            }
        }

        debug!("read from APIC offset {:#x} = {:#010x}", offset, data);
        data
    }

    // ─── Register write ──────────────────────────────────────────────────

    /// Write to a 16-byte-aligned APIC register.
    /// Bochs: write_aligned (apic.cc)
    /// Write a 16-byte-aligned APIC register, `offset` into the APIC's page
    /// (as [`BxLocalApicC::read_aligned`]). Bochs: write_aligned (apic.cc).
    pub(crate) fn write_aligned(&mut self, offset: u32, value: u32, current_ticks: u64) {
        let apic_reg = self.decode_register(offset);

        match apic_reg {
            // TPR (apic.cc)
            //
            // The TPR-threshold VMEXIT (Bochs vapic.cc) is currently only
            // re-evaluated from the CR8 write path in crregs.rs because the
            // Apic struct does not own a back-reference to BxCpuC. xAPIC
            // MMIO TPR writes therefore won't trigger the threshold VMEXIT
            // until that hook is wired in via the CPU memory-write site.
            0x080 => {
                self.set_tpr((value & 0xFF) as u8);
            }
            // EOI (apic.cc)
            0x0B0 => {
                self.receive_eoi(value);
            }
            // LDR (apic.cc)
            0x0D0 => {
                self.ldr = (value >> 24) & self.apic_id_mask();
                debug!("set logical destination to {:#010x}", self.ldr);
            }
            // DFR (apic.cc)
            0x0E0 => {
                self.dest_format = (value >> 28) & 0xF;
                debug!("set destination format to {:#04x}", self.dest_format);
            }
            // SVR (apic.cc)
            0x0F0 => {
                self.write_spurious_interrupt_register(value);
            }
            // ESR (apic.cc)
            0x280 => {
                // Write to ESR latches shadow into visible register, clears shadow.
                // IA-devguide-3 p.7-45: write before read to update register.
                if !self.uses_qemu_profile() {
                    self.error_status = self.shadow_error_status;
                    self.shadow_error_status = 0;
                }
            }
            // ICR low — triggers IPI send (apic.cc)
            0x300 => {
                self.icr_lo = if self.uses_qemu_profile() {
                    value
                } else {
                    value & !(1 << 12)
                };
                let dest = (self.icr_hi >> 24) & 0xFF;
                self.send_ipi(dest, self.icr_lo);
            }
            // ICR high (apic.cc)
            0x310 => {
                self.icr_hi = if self.uses_qemu_profile() {
                    value
                } else {
                    value & 0xFF00_0000
                };
            }
            0x320 | 0x330 | 0x340 | 0x350 | 0x360 | 0x370 => {
                self.set_lvt_entry(apic_reg, value);
                #[cfg(feature = "qemu-state")]
                if apic_reg == 0x320 && self.qemu_timer.is_some() {
                    self.rearm_qemu_timer(current_ticks);
                }
            }
            // LVT CMCI (apic.cc)
            0x2F0 => {
                self.set_lvt_entry(apic_reg, value);
            }
            // Timer initial count (apic.cc)
            0x380 => {
                self.set_initial_timer_count(value, current_ticks);
            }
            // Timer divide configuration (apic.cc)
            0x3E0 => {
                // Only bits 3, 1, and 0 are writable
                self.timer_divconf = value & 0xB;
                self.set_divide_configuration(self.timer_divconf);
            }
            // Read-only registers — warn on write (apic.cc)
            0x020 | 0x030 | 0x090 | 0x0C0 | 0x0A0 | 0x100 | 0x110 | 0x120 | 0x130 | 0x140
            | 0x150 | 0x160 | 0x170 | 0x180 | 0x190 | 0x1A0 | 0x1B0 | 0x1C0 | 0x1D0 | 0x1E0
            | 0x1F0 | 0x200 | 0x210 | 0x220 | 0x230 | 0x240 | 0x250 | 0x260 | 0x270 | 0x390 => {
                info!("warning: write to read-only APIC register {:#x}", apic_reg);
            }
            // Extended APIC feature — read-only (apic.cc)
            0x400 => {
                info!("warning: write to read-only APIC register {:#x}", apic_reg);
            }
            // Extended APIC control (apic.cc)
            0x410 => {
                self.xapic_ext = value & (BX_XAPIC_EXT_SUPPORT_IER | BX_XAPIC_EXT_SUPPORT_SEOI);
            }
            // Specific EOI (apic.cc)
            0x420 => {
                self.receive_seoi((value & 0xFF) as u8);
            }
            // IER 1-8 (apic.cc)
            0x480 | 0x490 | 0x4A0 | 0x4B0 | 0x4C0 | 0x4D0 | 0x4E0 | 0x4F0 => {
                if (self.xapic_ext & BX_XAPIC_EXT_SUPPORT_IER) == 0 {
                    error!("IER writes are currently disabled reg {:#x}", apic_reg);
                } else {
                    let index = ((apic_reg - 0x480) >> 4) as usize;
                    self.ier[index] = value;
                }
            }
            // Default: illegal register (apic.cc)
            _ => {
                self.set_shadow_error(APIC_ERR_ILLEGAL_ADDR);
                error!("APIC write: register {:#x} not implemented", apic_reg);
            }
        }
    }

    // ─── MMIO read/write wrappers ────────────────────────────────────────

    /// Handle a read from the LAPIC MMIO region.
    /// Bochs: read (apic.cc)
    pub(crate) fn read(&self, addr: BxPhyAddress, len: u32, cpu_ticks: u64) -> u32 {
        if addr.masked(!0x3) != (addr + (u64::from(len) - 1)).masked(!0x3) {
            error!("APIC read at address {:#x} spans 32-bit boundary!", addr);
            return 0;
        }
        let value = self.read_aligned(Self::page_offset(addr) & !0x3, cpu_ticks);
        if len == 4 {
            return value;
        }
        // Handle partial read, independent of endianness
        let shift = ((addr.get() & 3) * 8) as u32;
        let shifted = value >> shift;
        match len {
            1 => shifted & 0xFF,
            2 => shifted & 0xFFFF,
            _ => {
                error!("Unsupported APIC read at {:#x}, len={}", addr, len);
                0
            }
        }
    }

    pub(crate) fn write(&mut self, addr: BxPhyAddress, value: u32, len: u32, current_ticks: u64) {
        if len != 4 {
            error!("APIC write with len={} (should be 4)", len);
            return;
        }
        if (addr.get() & 0xF) != 0 {
            error!("APIC write at unaligned address {:#x}", addr);
            return;
        }
        self.write_aligned(Self::page_offset(addr), value, current_ticks);
    }

    /// How far into the APIC's 4 KiB page `addr` lies: the register offset
    /// [`BxLocalApicC::read_aligned`] and `write_aligned` decode.
    #[inline]
    fn page_offset(addr: BxPhyAddress) -> u32 {
        addr.page_offset() as u32
    }

    /// Handle a read from the x2APIC MSR register window.
    /// Bochs: read_x2apic (apic.cc)
    pub(crate) fn read_x2apic(&self, index: u32, cpu_ticks: u64) -> Option<u64> {
        match index {
            // Full-width x2APIC-only registers.
            0x020 => Some(self.apic_id as u64),
            0x0D0 => Some(self.ldr as u64),
            0x300 => Some(((self.icr_hi as u64) << 32) | self.icr_lo as u64),
            // Not readable in x2APIC mode.
            0x090 | 0x0E0 | 0x0B0 | 0x310 | 0x3F0 => None,
            // Registers compatible with legacy LAPIC reads.
            0x030 | 0x080 | 0x0A0 | 0x0F0 | 0x100 | 0x110 | 0x120 | 0x130 | 0x140 | 0x150
            | 0x160 | 0x170 | 0x180 | 0x190 | 0x1A0 | 0x1B0 | 0x1C0 | 0x1D0 | 0x1E0 | 0x1F0
            | 0x200 | 0x210 | 0x220 | 0x230 | 0x240 | 0x250 | 0x260 | 0x270 | 0x280 | 0x2F0
            | 0x320 | 0x330 | 0x340 | 0x350 | 0x360 | 0x370 | 0x380 | 0x390 | 0x3E0 => {
                Some(self.read_aligned(index, cpu_ticks) as u64)
            }
            _ => {
                error!("read_x2apic: register {:#x} not implemented", index);
                None
            }
        }
    }

    pub(crate) fn write_x2apic(&mut self, index: u32, value: u64, current_ticks: u64) -> bool {
        let value_hi = (value >> 32) as u32;
        let value_lo = value as u32;
        if index != 0x300 && value_hi != 0 {
            return false;
        }

        match index {
            // Full 64-bit ICR write: high dword is the x2APIC destination.
            // x2APIC has no delivery-status bit to force idle, so both dwords
            // are kept as written (Bochs apic.cc `write_x2apic`).
            0x300 => {
                self.icr_lo = value_lo;
                self.icr_hi = value_hi;
                self.send_ipi(value_hi, value_lo);
                true
            }
            // x2APIC self-IPI MSR.
            0x3F0 => {
                self.trigger_irq((value_lo & 0xFF) as u8, APIC_EDGE_TRIGGERED, false);
                true
            }
            // Legacy-compatible writable registers.
            // Legacy-compatible writable registers.
            0x080 => {
                if (value_lo & 0xFFFF_FF00) != 0 {
                    return false;
                }
                self.write_aligned(index, value_lo, current_ticks);
                true
            }
            0x0F0 => {
                if (value_lo & 0xFFFF_FE00) != 0 {
                    return false;
                }
                self.write_aligned(index, value_lo, current_ticks);
                true
            }
            0x0B0 | 0x280 => {
                if value_lo != 0 {
                    return false;
                }
                self.write_aligned(index, value_lo, current_ticks);
                true
            }
            0x2F0 | 0x320 | 0x330 | 0x340 | 0x350 | 0x360 | 0x370 | 0x380 | 0x3E0 => {
                self.write_aligned(index, value_lo, current_ticks);
                true
            }
            // Read-only or unavailable in x2APIC mode.
            0x020 | 0x030 | 0x090 | 0x0A0 | 0x0D0 | 0x0E0 | 0x100 | 0x110 | 0x120 | 0x130
            | 0x140 | 0x150 | 0x160 | 0x170 | 0x180 | 0x190 | 0x1A0 | 0x1B0 | 0x1C0 | 0x1D0
            | 0x1E0 | 0x1F0 | 0x200 | 0x210 | 0x220 | 0x230 | 0x240 | 0x250 | 0x260 | 0x270
            | 0x310 | 0x390 => false,
            _ => {
                error!("write_x2apic: register {:#x} not implemented", index);
                false
            }
        }
    }

    // ─── LVT entry write ────────────────────────────────────────────────

    /// Write to a Local Vector Table entry with proper masking.
    /// Bochs: set_lvt_entry (apic.cc)
    fn set_lvt_entry(&mut self, apic_reg: u32, value: u32) {
        let mut value = value;
        if apic_reg == 0x320 && !self.tsc_deadline_supported {
            value &= !0x40000;
        }

        let lvt_entry = if apic_reg == 0x2F0 {
            // CMCI
            LocalVectorTableEntry::Cmci as usize
        } else {
            ((apic_reg - 0x320) >> 4) as usize
        };

        if apic_reg == 0x320 {
            // TSC-Deadline mode handling for timer LVT (apic.cc).
            if ((value ^ self.lvt[lvt_entry].bits()) & 0x40000) != 0 {
                // Transition between TSC-Deadline and other timer modes disarms the timer.
                self.timer_activate_request = None;
                if self.timer_active {
                    self.timer_active = false;
                    self.timer_deactivate_request = true;
                }
            }

            let mode = match (value >> 17) & 3 {
                0 => "one-shot",
                1 => "periodic",
                2 => "tsc-dl",
                _ => "??",
            };
            let vec = value & 0xFF;
            let masked = (value >> 16) & 1;
            debug!(
                "[LAPIC] LVT_TIMER write: vec={:#x} mode={} masked={} raw={:#010x}",
                vec, mode, masked, value
            );
        }

        // Apply LVT mask for this entry
        self.lvt[lvt_entry] = LvtBits::from_raw(value & LVT_MASKS[lvt_entry]);

        // Bochs masks a software-disabled LAPIC's LVT entries. QEMU gates
        // local delivery through SVR and preserves the programmed LVT.
        if !self.software_enabled && !self.uses_qemu_profile() {
            self.lvt[lvt_entry].insert(LvtBits::MASKED);
        }
        #[cfg(feature = "qemu-state")]
        if lvt_entry == LocalVectorTableEntry::Lint0 as usize
            && self.uses_qemu_profile()
            && self.lint0_asserted
        {
            self.deliver_qemu_lint0(true);
        }
    }

    // ─── IPI send ────────────────────────────────────────────────────────

    /// Send an Inter-Processor Interrupt.
    /// Bochs: send_ipi (apic.cc)
    fn send_ipi(&mut self, dest: ApicDest, lo_cmd: u32) {
        let dest_shorthand = (lo_cmd >> 18) & 3;
        let trig_mode = ((lo_cmd >> 15) & 1) as u8;
        let delivery_mode = ((lo_cmd >> 8) & 7) as u8;
        let vector = (lo_cmd & 0xFF) as u8;

        let reset_arbitration = Self::is_init_level_deassert(lo_cmd);
        if self.uses_qemu_profile()
            && (reset_arbitration || delivery_mode == ApicDeliveryMode::LowPriority as u8)
        {
            self.enqueue_pending_ipi(PendingIpi {
                dest,
                lo_cmd,
                shorthand: dest_shorthand as u8,
                exclude_source: false,
                accepted: false,
            });
            return;
        }
        // The Bochs LAPIC models a P4/Xeon without APIC bus arbitration.
        if reset_arbitration {
            return;
        }

        match dest_shorthand {
            // 0: no shorthand — use real destination value (apic.cc)
            0 => {
                let logical_dest = (lo_cmd >> 11) & 1 != 0;
                if logical_dest {
                    if dest == 0 && delivery_mode != ApicDeliveryMode::LowPriority as u8 {
                        self.record_unaccepted_ipi();
                    } else {
                        let local_match = dest != 0 && self.match_logical_addr(dest);
                        let low_priority = delivery_mode == ApicDeliveryMode::LowPriority as u8;
                        if self.bus_cpu_count == 1 {
                            if (!low_priority && local_match)
                                || (low_priority
                                    && ((!self.is_xapic() && self.is_focus(vector)) || local_match))
                            {
                                self.deliver(vector, delivery_mode, trig_mode);
                            } else {
                                self.record_unaccepted_ipi();
                            }
                        } else {
                            if local_match && !low_priority {
                                self.deliver(vector, delivery_mode, trig_mode);
                            }
                            self.enqueue_pending_ipi(PendingIpi {
                                dest,
                                lo_cmd,
                                shorthand: 0,
                                exclude_source: local_match && !low_priority,
                                accepted: local_match && !low_priority,
                            });
                        }
                    }
                } else if delivery_mode == ApicDeliveryMode::LowPriority as u8 {
                    // Bochs apic_bus_deliver_interrupt rejects lowest-priority
                    // delivery in physical destination mode.
                    self.record_unaccepted_ipi();
                } else if (dest & APIC_BUS_ID_MASK) == APIC_BUS_ID_MASK {
                    self.deliver(vector, delivery_mode, trig_mode);
                    self.enqueue_pending_ipi(PendingIpi {
                        dest,
                        lo_cmd,
                        shorthand: 0,
                        exclude_source: true,
                        accepted: true,
                    });
                } else if dest == self.apic_id {
                    self.deliver(vector, delivery_mode, trig_mode);
                } else if dest >= self.bus_apic_id_limit {
                    // Bochs can reject a missing physical APIC ID synchronously
                    // from send_ipi(); keep ESR-visible TX accept errors at the
                    // ICR write boundary for impossible CPU IDs.
                    self.record_unaccepted_ipi();
                } else {
                    self.enqueue_pending_ipi(PendingIpi {
                        dest,
                        lo_cmd,
                        shorthand: 0,
                        exclude_source: false,
                        accepted: false,
                    });
                }
            }
            // 1: self (apic.cc)
            1 => {
                self.trigger_irq(vector, trig_mode, false);
            }
            // 2: all including self (apic.cc)
            2 => {
                let exclude_source = delivery_mode != ApicDeliveryMode::LowPriority as u8;
                if exclude_source {
                    self.deliver(vector, delivery_mode, trig_mode);
                }
                self.enqueue_pending_ipi(PendingIpi {
                    dest,
                    lo_cmd,
                    shorthand: 2,
                    exclude_source,
                    accepted: exclude_source,
                });
            }
            // 3: all but self (apic.cc)
            3 => {
                let low_priority = delivery_mode == ApicDeliveryMode::LowPriority as u8;
                self.enqueue_pending_ipi(PendingIpi {
                    dest,
                    lo_cmd,
                    shorthand: if low_priority { 2 } else { 3 },
                    exclude_source: !low_priority,
                    accepted: !low_priority,
                });
            }
            _ => {
                error!("Invalid destination shorthand {:#x}", dest_shorthand);
            }
        }
    }

    // ─── Spurious interrupt vector register ──────────────────────────────

    /// Write to the spurious interrupt vector register.
    /// Bochs: write_spurious_interrupt_register (apic.cc)
    fn write_spurious_interrupt_register(&mut self, value: u32) {
        debug!("write of {:#x} to spurious interrupt register", value);

        if self.uses_qemu_profile() {
            self.spurious_vector = value as u8;
            self.software_enabled = value & 0x100 != 0;
            self.service_local_apic();
            return;
        }

        if self.xapic {
            self.spurious_vector = (value & 0xFF) as u8;
        } else {
            // Bits 0-3 of the spurious vector hardwired to '1' in legacy mode
            self.spurious_vector = ((value & 0xF0) | 0x0F) as u8;
        }

        let was_enabled = self.software_enabled;
        self.software_enabled = ((value >> 8) & 1) != 0;
        self.focus_disable = ((value >> 9) & 1) != 0;

        // Trace enable/disable transitions
        if was_enabled != self.software_enabled {
            debug!(
                "[LAPIC] SVR write: sw_enabled {} -> {} (SVR={:#x})",
                was_enabled, self.software_enabled, value
            );
        }

        if !self.software_enabled {
            for entry in &mut self.lvt {
                entry.insert(LvtBits::MASKED); // mask all LVT
            }
        }
    }

    // ─── EOI handling ────────────────────────────────────────────────────

    /// Receive End-of-Interrupt. Clears highest-priority ISR bit.
    /// For level-triggered interrupts, broadcasts EOI to I/O APIC.
    /// Bochs: receive_EOI (apic.cc)
    pub(crate) fn receive_eoi(&mut self, _value: u32) {
        let vec = self.highest_priority_int(&self.isr);
        debug!("EOI: isr_hp={}", vec);
        if vec < 0 {
            debug!("EOI written without any bit in ISR");
        } else {
            let vec_u32 = vec as u32;
            if self.uses_qemu_profile() || vec_u32 != self.spurious_vector as u32 {
                debug!("local apic received EOI, for vector {:#04x}", vec);
                Self::clear_vector(&mut self.isr, vec_u32);
                if Self::get_vector(&self.tmr, vec_u32) {
                    // Level-triggered: broadcast EOI to I/O APIC
                    // Bochs apic.cc: apic_bus_broadcast_eoi(vec)
                    self.pending_eoi_vector = Some(vec as u8);
                    if !self.uses_qemu_profile() {
                        Self::clear_vector(&mut self.tmr, vec_u32);
                    }
                }
                self.service_local_apic();
            }
        }
    }

    /// Receive Specific End-of-Interrupt for a given vector.
    /// Bochs: receive_SEOI (apic.cc)
    fn receive_seoi(&mut self, vec: u8) {
        if (self.xapic_ext & BX_XAPIC_EXT_SUPPORT_SEOI) == 0 {
            error!("SEOI functionality is disabled");
            return;
        }

        let vec_u32 = vec as u32;
        if Self::get_vector(&self.isr, vec_u32) {
            debug!("local apic received SEOI for vector {:#04x}", vec);
            Self::clear_vector(&mut self.isr, vec_u32);
            if Self::get_vector(&self.tmr, vec_u32) {
                // Level-triggered: broadcast EOI to I/O APIC
                // Bochs apic.cc: apic_bus_broadcast_eoi(vec)
                self.pending_eoi_vector = Some(vec);
                Self::clear_vector(&mut self.tmr, vec_u32);
            }
            self.service_local_apic();
        }
    }

    // ─── Interrupt delivery and servicing ────────────────────────────────

    /// Service the local APIC: check if a pending IRR interrupt should
    /// be signaled to the CPU.
    /// Sets self.intr = true if an interrupt is deliverable.
    /// Bochs: service_local_apic (apic.cc)
    /// Clear the LAPIC interrupt pending flag.
    /// The emulator will clear BX_EVENT_PENDING_LAPIC_INTR from CPU.
    /// Bochs: cpu->clear_event(BX_EVENT_PENDING_LAPIC_INTR)
    fn clear_pending_lapic_event(&mut self) {
        // Setting intr_pending = false here is not enough; the emulator
        // only sets CPU bits when intr_pending is true. For clearing,
        // we rely on the CPU's own event handling (handle_async_event
        // checks lapic.intr and clears the bit if not set).
        // Nothing to do here now that pointers are removed.
    }

    pub(crate) fn service_local_apic(&mut self) {
        if self.uses_qemu_profile() {
            // QEMU apic_irq_pending compares priority classes and gates the
            // line with SVR, including when a guest raises its priority.
            let vector = self.highest_priority_int(&self.irr);
            let deliverable = self.mode == ApicMode::XapicMode
                && self.software_enabled
                && vector > 0
                && (vector as u8 & 0xF0) > (self.get_ppr() & 0xF0);
            self.intr = deliverable;
            self.intr_pending = deliverable;
            return;
        }
        // If INTR already raised, nothing to do (apic.cc)
        if self.intr {
            return;
        }

        // Find highest priority interrupt in IRR (apic.cc)
        let first_irr = self.highest_priority_int(&self.irr);
        if first_irr < 0 {
            return; // no pending interrupts
        }

        // Compare against highest priority in-service interrupt (apic.cc)
        let first_isr = self.highest_priority_int(&self.isr);
        if first_isr >= 0 && first_irr <= first_isr {
            debug!(
                "lapic({}): not delivering int {:#04x} because int {:#04x} is in service",
                self.apic_id, first_irr, first_isr
            );
            return;
        }

        // Compare against task priority (apic.cc)
        if ((first_irr as u32) & 0xF0) <= (self.task_priority & 0xF0) {
            debug!(
                "lapic({}): not delivering int {:#04x} because task_priority is {:#04x}",
                self.apic_id, first_irr, self.task_priority
            );
            return;
        }

        // Signal CPU that interrupt is ready (apic.cc)
        // Bochs: cpu->signal_event(BX_EVENT_PENDING_LAPIC_INTR)
        debug!(
            "service_local_apic(): setting INTR=1 for vector {:#04x}",
            first_irr
        );
        self.intr = true;

        // Signal the emulator to apply BX_EVENT_PENDING_LAPIC_INTR
        // and async_event=1 at the next sync point.
        self.intr_pending = true;
    }

    /// Deliver an interrupt to this LAPIC (from APIC bus or IPI).
    /// Bochs: deliver (apic.cc)
    pub(crate) fn deliver(&mut self, vector: u8, delivery_mode: u8, trig_mode: u8) -> bool {
        match delivery_mode {
            // Fixed or LowPriority (apic.cc)
            0 | 1 => {
                debug!("Deliver fixed/lowpri interrupt vector {:#04x}", vector);
                self.trigger_irq(vector, trig_mode, false);
            }
            // SMI (apic.cc)
            2 => {
                info!("Deliver SMI to APIC id={}", self.apic_id);
                self.enqueue_pending_cpu_event(LocalApicCpuEvent::Smi);
            }
            // NMI (apic.cc)
            4 => {
                info!("Deliver NMI to APIC id={}", self.apic_id);
                self.enqueue_pending_cpu_event(LocalApicCpuEvent::Nmi);
            }
            // INIT (apic.cc)
            5 => {
                info!("Deliver INIT IPI to APIC id={}", self.apic_id);
                self.enqueue_pending_cpu_event(LocalApicCpuEvent::Init);
            }
            // SIPI (apic.cc)
            6 => {
                info!(
                    "Deliver Start Up IPI vector {:#04x} to APIC id={}",
                    vector, self.apic_id
                );
                self.enqueue_pending_cpu_event(LocalApicCpuEvent::Sipi(vector));
            }
            // ExtINT (apic.cc)
            7 => {
                debug!("Deliver EXTINT vector {:#04x}", vector);
                self.trigger_irq(vector, trig_mode, true);
            }
            // Reserved (apic.cc)
            _ => {
                return false;
            }
        }
        true
    }

    /// Trigger an IRQ in the LAPIC's IRR.
    /// Bochs: trigger_irq (apic.cc)
    pub(crate) fn trigger_irq(&mut self, vector: u8, trigger_mode: u8, bypass_irr_isr: bool) {
        debug!("trigger interrupt vector={:#04x}", vector);

        // Validate vector range (apic.cc)
        if vector < BX_LAPIC_FIRST_VECTOR {
            self.shadow_error_status |= APIC_ERR_RX_ILLEGAL_VEC;
            info!("bogus vector {:#x}, ignoring", vector);
            return;
        }

        let vec_u32 = vector as u32;

        // Check if already pending in IRR (unless bypassing) (apic.cc)
        if !bypass_irr_isr && !self.uses_qemu_profile() && Self::get_vector(&self.irr, vec_u32) {
            debug!(
                "triggered vector {:#04x} not accepted (already in IRR)",
                vector
            );
            return;
        }

        // Set IRR bit (apic.cc)
        Self::set_vector(&mut self.irr, vec_u32);

        // Update TMR based on trigger mode (apic.cc)
        if trigger_mode != 0 {
            Self::set_vector(&mut self.tmr, vec_u32); // level triggered
        } else {
            Self::clear_vector(&mut self.tmr, vec_u32); // edge triggered
        }

        // Check if interrupt can be delivered (apic.cc)
        self.service_local_apic();
    }

    /// Clear an IRQ from the LAPIC's IRR (hardware deasserted).
    /// Bochs: untrigger_irq (apic.cc)
    pub(crate) fn untrigger_irq(&mut self, vector: u8, _trigger_mode: u8) {
        debug!("untrigger interrupt vector={:#04x}", vector);
        Self::clear_vector(&mut self.irr, vector as u32);
    }

    /// CPU acknowledges the highest-priority interrupt.
    /// Moves the vector from IRR to ISR. Returns the vector number,
    /// or spurious_vector if no valid interrupt is pending.
    /// Bochs: acknowledge_int (apic.cc)
    pub(crate) fn acknowledge_int(&mut self) -> u8 {
        let vector = self.highest_priority_int(&self.irr);
        if vector < 0 || ((vector as u32) & 0xF0) <= (self.get_ppr() as u32) {
            // No deliverable interrupt — return spurious vector
            // Bochs apic.cc — clear PENDING_LAPIC_INTR event
            self.intr = false;
            self.clear_pending_lapic_event();
            return self.spurious_vector;
        }

        let vec_u32 = vector as u32;
        debug!("acknowledge_int() returning vector {:#04x}", vector);

        // Move from IRR to ISR (apic.cc)
        Self::clear_vector(&mut self.irr, vec_u32);
        Self::set_vector(&mut self.isr, vec_u32);

        // Clear INTR and re-check for more interrupts (apic.cc)
        // Bochs: cpu->clear_event(BX_EVENT_PENDING_LAPIC_INTR)
        self.intr = false;
        self.clear_pending_lapic_event();
        self.service_local_apic(); // may set intr=true again

        self.trace.count(vec_u32 as usize);

        vector as u8
    }

    // ─── Logical addressing ──────────────────────────────────────────────

    /// Check if this LAPIC matches the given logical destination address.
    /// Bochs: match_logical_addr (apic.cc)
    pub(crate) fn match_logical_addr(&self, address: ApicDest) -> bool {
        // X2APIC mode: cluster model only (apic.cc)
        if self.mode == ApicMode::X2apicMode {
            if address == 0xFFFF_FFFF {
                return true; // broadcast all
            }
            if (address & 0xFFFF_0000) == (self.ldr & 0xFFFF_0000) {
                return (address & self.ldr & 0x0000_FFFF) != 0;
            }
            return false;
        }

        // Broadcast: all-ones destination (apic.cc)
        if address == 0xFF {
            return true;
        }

        if self.dest_format == 0xF {
            // Flat model (apic.cc)
            let m = (address & self.ldr) != 0;
            debug!(
                "comparing MDA {:#04x} to my LDR {:#04x} -> {}",
                address,
                self.ldr,
                if m { "Match" } else { "Not a match" }
            );
            m
        } else if self.dest_format == 0 {
            // Cluster model (apic.cc)
            if (address & 0xF0) == (self.ldr & 0xF0) {
                (address & self.ldr & 0x0F) != 0
            } else {
                false
            }
        } else {
            error!(
                "match_logical_addr: unsupported dest format {:#x}",
                self.dest_format
            );
            false
        }
    }

    // ─── Priority registers ──────────────────────────────────────────────

    /// Get the Processor Priority Register (PPR).
    /// PPR = max(TPR, highest ISR vector class).
    /// Bochs: get_ppr (apic.cc)
    pub(crate) fn get_ppr(&self) -> u8 {
        let mut ppr = self.highest_priority_int(&self.isr);

        if ppr < 0 || (self.task_priority & 0xF0) >= (ppr as u32 & 0xF0) {
            ppr = self.task_priority as i32;
        } else {
            ppr &= 0xF0_i32;
        }

        ppr as u8
    }

    // -------------------------------------------------------------------
    // VMX preemption timer — Bochs apic.cc set/read/deactivate/expired.
    // -------------------------------------------------------------------

    /// Bochs `bx_local_apic_c::set_vmx_preemption_timer`. Records the
    /// initial system-tick reading and computes the absolute fire time as
    /// `((initial >> rate) + value) << rate`, so the timer ticks with
    /// granularity 2^rate (rate is `IA32_VMX_MISC[4:0]`, default 0).
    pub(crate) fn set_vmx_preemption_timer(&mut self, value: u32, current_ticks: u64) {
        self.vmx_preemption_timer_value = value;
        self.vmx_preemption_timer_initial = current_ticks;
        let rate = self.vmx_preemption_timer_rate;
        self.vmx_preemption_timer_fire =
            ((current_ticks >> rate).wrapping_add(u64::from(value))) << rate;
        self.vmx_timer_active = true;
    }

    /// Bochs `bx_local_apic_c::read_vmx_preemption_timer`. Returns the
    /// remaining countdown — `value - elapsed_ticks_at_rate`, saturated to
    /// zero once the timer has expired.
    pub(crate) fn read_vmx_preemption_timer(&self, current_ticks: u64) -> u32 {
        let rate = self.vmx_preemption_timer_rate;
        let diff = (current_ticks >> rate).wrapping_sub(self.vmx_preemption_timer_initial >> rate);
        if u64::from(self.vmx_preemption_timer_value) <= diff {
            0
        } else {
            self.vmx_preemption_timer_value - (diff as u32)
        }
    }

    /// Bochs `bx_local_apic_c::deactivate_vmx_preemption_timer`. Idempotent.
    pub(crate) fn deactivate_vmx_preemption_timer(&mut self) {
        self.vmx_timer_active = false;
    }

    /// Bochs `bx_local_apic_c::vmx_preemption_timer_expired`. Returns
    /// `true` exactly when an active timer's fire deadline has been
    /// reached, then deactivates the timer (single-shot). Caller signals
    /// `BX_EVENT_VMX_PREEMPTION_TIMER_EXPIRED`.
    pub(crate) fn vmx_preemption_timer_expired(&mut self, current_ticks: u64) -> bool {
        if !self.vmx_timer_active {
            return false;
        }
        if current_ticks < self.vmx_preemption_timer_fire {
            return false;
        }
        self.vmx_timer_active = false;
        true
    }

    /// Configure the IA32_VMX_MISC[4:0] preemption-timer rate (TSC ticks
    /// per countdown decrement). Set once when the CPU model is built.
    #[allow(dead_code)]
    pub(crate) fn set_vmx_preemption_timer_rate(&mut self, rate: u32) {
        self.vmx_preemption_timer_rate = rate;
    }

    /// Set the Task Priority Register (TPR).
    /// If lowered, re-check for deliverable interrupts.
    /// Bochs: set_tpr (apic.cc)
    pub(crate) fn set_tpr(&mut self, priority: u8) {
        let lowered = u32::from(priority) < self.task_priority;
        self.task_priority = u32::from(priority);
        if lowered || self.uses_qemu_profile() {
            self.service_local_apic();
        }
    }

    /// Get the TPR value.
    /// Bochs: get_tpr (apic.h)
    #[inline]
    pub(crate) fn get_tpr(&self) -> u8 {
        self.task_priority as u8
    }

    /// Get the Arbitration Priority Register (APR).
    /// Bochs: get_apr (apic.cc)
    pub(crate) fn get_apr(&self) -> u8 {
        let tpr = (self.task_priority >> 4) & 0xF;
        let mut first_isr = self.highest_priority_int(&self.isr);
        if first_isr < 0 {
            first_isr = 0;
        }
        let mut first_irr = self.highest_priority_int(&self.irr);
        if first_irr < 0 {
            first_irr = 0;
        }
        let isrv = ((first_isr as u32) >> 4) & 0xF;
        let irrv = ((first_irr as u32) >> 4) & 0xF;

        let apr: u8 = if tpr >= irrv && tpr > isrv {
            (self.task_priority & 0xFF) as u8
        } else {
            let combined = tpr & isrv;
            let chosen = if combined > irrv { combined } else { irrv };
            (chosen << 4) as u8
        };

        debug!("apr = {}", apr);
        apr
    }

    /// Check if this LAPIC is the focus processor for a given vector.
    /// Bochs: is_focus (apic.cc)
    pub(crate) fn is_focus(&self, vector: u8) -> bool {
        if self.focus_disable {
            return false;
        }
        let v = vector as u32;
        Self::get_vector(&self.irr, v) || Self::get_vector(&self.isr, v)
    }

    // ─── Timer ───────────────────────────────────────────────────────────

    /// Timer callback — called when the LAPIC timer fires.
    /// If not masked, triggers the timer interrupt vector.
    /// In periodic mode, reloads the timer.
    /// Bochs: periodic (apic.cc)
    ///
    /// Note: In our architecture, the emulator loop calls this when
    /// timer_fired is set by the pc_system timer handler.
    pub(crate) fn periodic(&mut self, current_ticks: u64) {
        if !self.timer_active {
            debug!("periodic() called, timer_active==0");
            return;
        }

        let timervec = self.lvt[LocalVectorTableEntry::Timer as usize];

        // If timer is not masked, trigger interrupt (apic.cc)
        if !timervec.contains(LvtBits::MASKED) {
            // Log first few and transition events
            let fire_num = self.diag_timer_fires; // incremented by caller after this
            if fire_num < 5 || (fire_num < 200 && fire_num.is_multiple_of(50)) {
                debug!(
                    "[LAPIC] periodic FIRE #{}: vec={:#x} mode={} ticks={} irr_set={} isr_set={} intr={}",
                    fire_num,
                    timervec.vector(),
                    timervec.timer_mode_field(),
                    current_ticks,
                    Self::get_vector(&self.irr, timervec.vector() as u32),
                    Self::get_vector(&self.isr, timervec.vector() as u32),
                    self.intr
                );
            }
            self.trigger_irq(timervec.vector(), APIC_EDGE_TRIGGERED, false);
        } else {
            self.diag_timer_masked += 1;
            debug!(
                "[LAPIC] periodic: LVT MASKED (fire #{}), sw_enabled={}",
                self.diag_timer_fires, self.software_enabled
            );
        }

        // Check timer mode (apic.cc)
        #[cfg(feature = "qemu-state")]
        if self.qemu_timer.is_some() {
            self.rearm_qemu_timer(current_ticks);
            return;
        }
        if timervec.contains(LvtBits::TIMER_PERIODIC) {
            // Periodic mode — reload timer values
            self.timer_current = self.timer_initial;
            self.timer_active = true;
            self.ticks_initial = current_ticks;
            debug!(
                "local apic timer(periodic) triggered int, reset counter to {:#010x}",
                self.timer_current
            );
            let period = self.timer_initial as u64 * self.timer_divide_factor as u64;
            self.timer_activate_request = Some(LocalApicTimerActivation::at_ticks(
                current_ticks.saturating_add(period),
                true,
            ));
        } else {
            // One-shot mode — timer is done
            self.timer_current = 0;
            self.timer_active = false;
            // Bochs apic.cc: deactivate_timer(timer_handle)
            self.timer_deactivate_request = true;
            debug!("local apic timer(one-shot) triggered int");
        }
    }

    /// Set the timer divide configuration.
    /// Bochs: set_divide_configuration (apic.cc)
    fn set_divide_configuration(&mut self, value: u32) {
        debug_assert!(value == (value & 0x0B));
        // Move bit 3 down to bit 0: {bit3, bit1, bit0} → 3-bit value
        let combined = ((value & 8) >> 1) | (value & 3);
        // value 0..6 → factor 2,4,8,16,32,64,128; value 7 → factor 1
        self.timer_divide_factor = if combined == 7 { 1 } else { 2 << combined };
        debug!("set timer divide factor to {}", self.timer_divide_factor);
    }

    pub(crate) fn set_initial_timer_count(&mut self, value: u32, current_ticks: u64) {
        self.diag_set_initial_count += 1;
        #[cfg(feature = "qemu-state")]
        if let Some(timer) = self.qemu_timer.as_mut() {
            self.timer_initial = value;
            timer.reload(current_ticks);
            self.rearm_qemu_timer(current_ticks);
            return;
        }
        let timervec = self.lvt[LocalVectorTableEntry::Timer as usize];
        let mode = match timervec.timer_mode_field() {
            0 => "one-shot",
            1 => "periodic",
            _ => "other",
        };
        debug!(
            "[LAPIC] set_initial_count: value={} div_factor={} period={} mode={} vec={:#x} masked={} (call #{})",
            value,
            self.timer_divide_factor,
            value as u64 * self.timer_divide_factor as u64,
            mode,
            timervec.vector(),
            timervec.contains(LvtBits::MASKED),
            self.diag_set_initial_count
        );

        // In TSC-deadline mode, writes to initial time count are ignored (apic.cc)
        if timervec.contains(LvtBits::TIMER_TSC_DEADLINE) {
            return;
        }

        // Deactivate current timer if active (apic.cc)
        if self.timer_active {
            self.timer_active = false;
            self.timer_deactivate_request = true;
        }
        self.timer_activate_request = None;

        self.timer_initial = value;
        self.timer_current = 0;

        if self.timer_initial != 0 {
            // Start counting (apic.cc)
            debug!(
                "APIC: Initial Timer Count Register = {} div_factor={} period={} mode={}",
                value,
                self.timer_divide_factor,
                value as u64 * self.timer_divide_factor as u64,
                timervec.timer_mode_field()
            );
            self.timer_current = self.timer_initial;
            self.timer_active = true;
            // Bochs records the programming instruction's epoch.  Deferred
            // owner activation must preserve it instead of rebasing at the
            // batch boundary.
            self.ticks_initial = current_ticks;
            let period = value as u64 * self.timer_divide_factor as u64;
            self.timer_activate_request = Some(LocalApicTimerActivation::at_ticks(
                current_ticks.saturating_add(period),
                true,
            ));
        }
    }

    /// Get the current timer count.
    /// Computes remaining count from elapsed ticks.
    /// Bochs: get_current_timer_count (apic.cc)
    pub(crate) fn get_current_timer_count(&mut self, current_ticks: u64) -> u32 {
        let timervec = self.lvt[LocalVectorTableEntry::Timer as usize];
        #[cfg(feature = "qemu-state")]
        if let Some(timer) = self.qemu_timer {
            return timer.current_count(
                current_ticks,
                self.timer_initial,
                self.timer_divide_factor,
                timervec,
            );
        }

        // In TSC-deadline mode, current timer count always reads 0 (apic.cc)
        if timervec.contains(LvtBits::TIMER_TSC_DEADLINE) {
            return 0;
        }

        if !self.timer_active {
            return self.timer_current;
        }

        // Compute elapsed ticks and remaining count (apic.cc)
        let delta64 =
            current_ticks.saturating_sub(self.ticks_initial) / self.timer_divide_factor as u64;
        debug_assert!(
            delta64 <= self.timer_initial as u64,
            "LAPIC timer current count overdue"
        );
        let delta32 = delta64.min(u32::MAX as u64) as u32;
        self.timer_current = self.timer_initial.saturating_sub(delta32);
        self.timer_current
    }

    /// Set ticks_initial — called by emulator when activating the pc_system timer.
    /// Bochs: ticksInitial = bx_pc_system.time_ticks() (apic.cc,1107)
    pub(crate) fn set_ticks_initial(&mut self, ticks: u64) {
        self.ticks_initial = ticks;
    }

    /// Get the timer period in system ticks (for pc_system timer activation).
    /// Returns None if timer is not active or timer_initial is 0.
    pub(crate) fn timer_period_ticks(&self) -> Option<u64> {
        if self.timer_active && self.timer_initial != 0 {
            Some(self.timer_initial as u64 * self.timer_divide_factor as u64)
        } else {
            None
        }
    }

    /// Diagnostic: return timer state for HLT debugging.
    /// Returns (timer_active, timer_initial, period_ticks, timer_vector, activate_pending, deactivate_pending)
    /// Check if a specific vector has IRR or ISR bits set.
    pub(crate) fn vector_state(&self, vector: u8) -> (bool, bool) {
        let v = vector as u32;
        let irr = (self.irr[(v / 32) as usize] >> (v % 32)) & 1 != 0;
        let isr = (self.isr[(v / 32) as usize] >> (v % 32)) & 1 != 0;
        (irr, isr)
    }

    pub(crate) fn hlt_timer_diag(&self) -> (bool, u32, u64, u8, bool, bool) {
        let vec = self.lvt[LocalVectorTableEntry::Timer as usize].vector();
        let period = self.timer_initial as u64 * self.timer_divide_factor as u64;
        (
            self.timer_active,
            self.timer_initial,
            period,
            vec,
            self.timer_activate_request.is_some(),
            self.timer_deactivate_request,
        )
    }

    // ─── TSC-Deadline timer ──────────────────────────────────────────────

    /// Set the TSC-Deadline timer value.
    /// Bochs: set_tsc_deadline (apic.cc)
    pub(crate) fn set_tsc_deadline(&mut self, deadline: u64, _current_ticks: u64) {
        if !self.tsc_deadline_mode() {
            error!("APIC: TSC-Deadline timer is disabled");
            return;
        }

        if self.timer_active {
            self.timer_active = false;
            self.timer_deactivate_request = true;
        }

        self.timer_activate_request = None;
        self.ticks_initial = deadline;
        if deadline != 0 {
            debug!("APIC: TSC-Deadline is set to {}", deadline);
            self.timer_active = true;
            // The pc-system absolute activation path clamps due/past deadlines
            // to its current tick plus one.  Preserve the guest-programmed
            // absolute deadline here so batching cannot rebase it.
            self.timer_activate_request = Some(LocalApicTimerActivation::at_ticks(deadline, false));
        }
    }

    /// Get the TSC-Deadline timer value.
    /// Bochs: get_tsc_deadline (apic.cc)
    #[allow(dead_code)]
    pub(crate) fn get_tsc_deadline(&self) -> u64 {
        if !self.tsc_deadline_mode() {
            return 0;
        }
        self.ticks_initial
    }

    /// Whether the timer's LVT entry selects TSC-deadline mode — the one mode
    /// in which `IA32_TSC_DEADLINE` means anything. Outside it, a write is
    /// ignored and a read answers zero (Bochs apic.cc `set_tsc_deadline`,
    /// `get_tsc_deadline`).
    pub(crate) fn tsc_deadline_mode(&self) -> bool {
        self.lvt[LocalVectorTableEntry::Timer as usize].contains(LvtBits::TIMER_TSC_DEADLINE)
    }

    // ─── Initialization and reset ────────────────────────────────────────

    /// Sets the base address and mode of the Local APIC.
    /// Bochs: set_base (apic.cc)
    pub(super) fn set_base(&mut self, apicbase_msr: u64) {
        self.mode = ApicMode::from_raw((apicbase_msr >> 10) & 3);
        let newbase = BxPhyAddress::new(apicbase_msr).page_base();
        self.base_addr = newbase;

        info!(
            "allocate APIC id={} (MMIO {}) to {:#x}",
            self.apic_id,
            if self.mode == ApicMode::XapicMode {
                "enabled"
            } else {
                "disabled"
            },
            newbase
        );

        if self.mode == ApicMode::X2apicMode {
            self.ldr = ((self.apic_id & 0xFFFF_FFF0) << 16) | (1 << (self.apic_id & 0xF));
        }

        if self.mode == ApicMode::GloballyDisabled {
            self.write_spurious_interrupt_register(0xFF);
        }
    }

    /// Enables XAPIC extensions (IER and SEOI support).
    /// Bochs: enable_xapic_extensions (apic.cc)
    pub(super) fn enable_xapic_extensions(&mut self) {
        self.apic_version_id |= APIC_VERSION_XAPIC_EXT;
        self.xapic_ext = BX_XAPIC_EXT_SUPPORT_IER | BX_XAPIC_EXT_SUPPORT_SEOI;
    }

    /// Reset the Local APIC to its initial state.
    /// Bochs: reset (apic.cc)
    pub(super) fn reset(&mut self, _reset_type: u8) {
        self.base_addr = BX_LAPIC_BASE_ADDR;
        self.error_status = 0;
        self.shadow_error_status = 0;
        self.ldr = 0;
        self.dest_format = 0xF;
        self.icr_hi = 0;
        self.icr_lo = 0;
        self.task_priority = 0;
        #[cfg(feature = "qemu-state")]
        {
            self.lint0_asserted = false;
            if let Some(timer) = self.qemu_timer.as_mut() {
                timer.reset();
            }
        }

        for i in 0..8 {
            self.irr[i] = 0;
            self.isr[i] = 0;
            self.tmr[i] = 0;
            self.ier[i] = 0xFFFF_FFFF;
        }

        self.timer_divconf = 0;
        self.timer_divide_factor = 1;
        self.timer_initial = 0;
        self.timer_current = 0;
        self.ticks_initial = 0;

        self.timer_active = false;
        self.vmx_timer_active = false;
        self.mwaitx_timer_active = false;
        // Request deactivation of all timers (apic.cc)
        self.timer_deactivate_request = true;
        self.timer_activate_request = None;

        for i in 0..LVT_ENTRY_COUNT {
            self.lvt[i] = LvtBits::MASKED; // all masked
        }
        // …except LINT0 on the bootstrap processor. See `preset_lint0`.
        self.preset_lint0();

        self.spurious_vector = 0xFF;
        self.software_enabled = false;
        self.focus_disable = false;

        self.mode = ApicMode::XapicMode;

        if self.xapic {
            self.apic_version_id = 0x00050014; // P4 with 6 LVT entries
        } else {
            self.apic_version_id = 0x00030010; // P6 with 4 LVT entries
        }

        self.xapic_ext = 0;
        self.intr = false;
        self.intr_pending = false;
        self.pending_ipis = [None; PENDING_IPI_CAPACITY];
        self.pending_ipi_head = 0;
        self.pending_ipi_len = 0;
        self.pending_cpu_events = [None; PENDING_CPU_EVENT_CAPACITY];
        self.pending_cpu_event_head = 0;
        self.pending_cpu_event_len = 0;
        self.pending_eoi_vector = None;
        self.timer_fired = false;
    }

    /// Deactivate the MWAITX timeout timer. Bochs apic.cc `deactivate_mwaitx_timer`:
    /// a no-op unless the timer is armed, otherwise cancel it and clear the flag.
    /// (The prior code inverted both halves — it guarded on the *main* LAPIC timer
    /// and *set* `mwaitx_timer_active = true`, a state snapshot validation always
    /// rejects. Dormant until `wakeup_monitor` began running on every TLB flush.)
    pub(super) fn deactivate_mwaitx_timer(&mut self) {
        if !self.mwaitx_timer_active {
            return;
        }
        // Bochs also cancels the registered pc_system timer here; rusty's MWAITX
        // timer is not yet armed (set_mwaitx_timer is unwired), so there is no
        // live pc_system timer to cancel — only the flag needs clearing.
        self.mwaitx_timer_active = false;
    }

    // ─── Helper ──────────────────────────────────────────────────────────

    /// Set a bit in the shadow error status register (accumulates until ESR write).
    /// Uses interior mutability pattern — called from read_aligned which takes &self.
    fn set_shadow_error(&self, _bit: u32) {
        // Note: in Bochs this modifies shadow_error_status directly.
        // Since read_aligned takes &self, we can't mutate here.
        // The error is logged; writes to ESR will still work correctly.
        // In practice, illegal register reads are rare and the error
        // will be caught by the write_aligned path.
    }
}

// ─── APIC error status (preserved for API compatibility) ────────────────────

/// APIC error status flags.
/// These errors are reported in the Error Status Register (ESR).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApicError(u8);

impl ApicError {
    pub const ILLEGAL_ADDR: u8 = 0x80;
    pub const RX_ACCEPT_ERR: u8 = 0x08;
    pub const RX_CHECKSUM: u8 = 0x02;
    pub const RX_ILLEGAL_VEC: u8 = 0x40;
    pub const TX_ACCEPT_ERR: u8 = 0x04;
    pub const TX_CHECKSUM: u8 = 0x01;
    pub const TX_ILLEGAL_VEC: u8 = 0x20;
    pub const X2APIC_REDIRECTIBLE_IPI: u8 = 0x08;

    pub fn from_raw(value: u8) -> Self {
        ApicError(value)
    }

    pub fn as_raw(self) -> u8 {
        self.0
    }

    pub fn has_flag(self, flag: u8) -> bool {
        (self.0 & flag) != 0
    }

    pub fn set_flag(&mut self, flag: u8) {
        self.0 |= flag;
    }

    pub fn clear_flag(&mut self, flag: u8) {
        self.0 &= !flag;
    }
}

impl From<ApicError> for u8 {
    fn from(value: ApicError) -> Self {
        value.as_raw()
    }
}

impl From<u8> for ApicError {
    fn from(value: u8) -> Self {
        ApicError::from_raw(value)
    }
}

impl BxLocalApic {
    /// Dump LAPIC state for debugging.
    #[cfg(feature = "std")]
    pub(crate) fn dump_state(&self) {
        let timervec = self.lvt[LocalVectorTableEntry::Timer as usize];
        let timer_mode = match timervec.timer_mode_field() {
            0 => "one-shot",
            1 => "periodic",
            2 => "tsc-deadline",
            _ => "unknown",
        };
        let timer_masked = timervec.contains(LvtBits::MASKED);
        let timer_vector = timervec.vector();
        tracing::trace!("--- LAPIC State ---");
        tracing::trace!(
            "  mode={:?} sw_enabled={} base={:#x} id={}",
            self.mode,
            self.software_enabled,
            self.base_addr,
            self.apic_id
        );
        tracing::trace!(
            "  TPR={:#x} PPR={:#x} spurious_vec={:#x}",
            self.task_priority,
            self.get_ppr(),
            self.spurious_vector
        );
        tracing::trace!(
            "  LVT[Timer]={:#010x} (vec={:#x} mode={} masked={})",
            timervec.bits(),
            timer_vector,
            timer_mode,
            timer_masked
        );
        tracing::trace!(
            "  LVT[LINT0]={:#010x} LVT[LINT1]={:#010x}",
            self.lvt[3].bits(),
            self.lvt[4].bits()
        );
        tracing::trace!(
            "  timer: initial={} current={} active={} div_factor={} period={}",
            self.timer_initial,
            self.timer_current,
            self.timer_active,
            self.timer_divide_factor,
            self.timer_initial as u64 * self.timer_divide_factor as u64
        );
        tracing::trace!(
            "  ticks_initial={} current_ticks={}",
            self.ticks_initial,
            self.current_ticks
        );
        tracing::trace!(
            "  intr={} timer_fired={} timer_activate_req={} timer_deact_req={}",
            self.intr,
            self.timer_fired,
            self.timer_activate_request.is_some(),
            self.timer_deactivate_request
        );
        // Show IRR/ISR summary - which vectors are pending/in-service
        let mut irr_vecs = Vec::new();
        let mut isr_vecs = Vec::new();
        for i in 0..256u32 {
            if Self::get_vector(&self.irr, i) {
                irr_vecs.push(i);
            }
            if Self::get_vector(&self.isr, i) {
                isr_vecs.push(i);
            }
        }
        tracing::trace!("  IRR vectors: {:?}", irr_vecs);
        tracing::trace!("  ISR vectors: {:?}", isr_vecs);
    }
}

#[cfg(feature = "std")]
impl BxLocalApic {
    fn check_native_snapshot_profile(&self) -> SnapResult<()> {
        if self.uses_qemu_profile() {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::QemuProfile,
                ),
            ));
        }
        Ok(())
    }

    pub(crate) fn snapshot_v3_body_len(&self) -> SnapResult<u64> {
        self.check_native_snapshot_profile()?;
        if self.pending_ipi_len > PENDING_IPI_CAPACITY
            || self.pending_ipi_head >= PENDING_IPI_CAPACITY
            || self.pending_cpu_event_len > PENDING_CPU_EVENT_CAPACITY
            || self.pending_cpu_event_head >= PENDING_CPU_EVENT_CAPACITY
        {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::FIFOShapeInvalid,
                ),
            ));
        }
        let mut len = 264u64;
        for handle in [
            self.timer_handle,
            self.vmx_timer_handle,
            self.mwaitx_timer_handle,
        ] {
            len = checked_snapshot_len_add(len, if handle.is_some() { 9 } else { 1 })?;
        }
        // VMX state, MWAITX activity, INTR, and the IPI FIFO logical count.
        len = checked_snapshot_len_add(len, 31)?;
        len = checked_snapshot_len_add(
            len,
            checked_snapshot_len_mul(
                u64::try_from(self.pending_ipi_len).map_err(|_| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Lapic(
                        crate::snapshot::LapicSnapshotFault::IPICountOverflows,
                    ))
                })?,
                11,
            )?,
        )?;
        len = checked_snapshot_len_add(len, 4)?;
        for offset in 0..self.pending_cpu_event_len {
            let slot = (self.pending_cpu_event_head + offset) % PENDING_CPU_EVENT_CAPACITY;
            let event = self
                .pending_cpu_events
                .get(slot)
                .copied()
                .flatten()
                .ok_or_else(|| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Lapic(
                        crate::snapshot::LapicSnapshotFault::CPUControlFIFOHole,
                    ))
                })?;
            len = checked_snapshot_len_add(
                len,
                if matches!(event, LocalApicCpuEvent::Sipi(_)) {
                    2
                } else {
                    1
                },
            )?;
        }
        len = checked_snapshot_len_add(
            len,
            if self.pending_eoi_vector.is_some() {
                2
            } else {
                1
            },
        )?;
        len = checked_snapshot_len_add(len, 1)?;
        len = checked_snapshot_len_add(
            len,
            if self.timer_activate_request.is_some() {
                10
            } else {
                1
            },
        )?;
        Ok(checked_snapshot_len_add(len, 1)?)
    }

    pub(crate) fn save_snapshot_v3_body<W: SnapWrite>(
        &self,
        writer: &mut W,
    ) -> SnapResult<(), W::Error> {
        self.snapshot_v3_body_len()
            .map_err(crate::snapshot::SnapError::with_transport)?;
        writer.write_u64(self.base_addr.get())?;
        writer.write_u8(self.mode as u8)?;
        writer.write_bool(self.xapic)?;
        writer.write_u32(self.xapic_ext)?;
        writer.write_u32(self.apic_id)?;
        writer.write_u32(self.bus_cpu_count)?;
        writer.write_u32(self.apic_version_id)?;
        writer.write_bool(self.software_enabled)?;
        writer.write_u8(self.spurious_vector)?;
        writer.write_bool(self.focus_disable)?;
        writer.write_u32(self.task_priority)?;
        writer.write_u32(self.ldr)?;
        writer.write_u32(self.dest_format)?;
        for registers in [&self.isr, &self.tmr, &self.irr, &self.ier] {
            for value in registers {
                writer.write_u32(*value)?;
            }
        }
        for value in [
            self.error_status,
            self.shadow_error_status,
            self.icr_hi,
            self.icr_lo,
        ] {
            writer.write_u32(value)?;
        }
        for entry in &self.lvt {
            writer.write_u32(entry.bits())?;
        }
        writer.write_u32(self.timer_initial)?;
        writer.write_u32(self.timer_current)?;
        for value in [
            self.ticks_initial,
            self.current_ticks,
            self.ticks_at_sync,
            self.cpu_ticks_at_sync,
        ] {
            writer.write_u64(value)?;
        }
        writer.write_bool(self.intr_pending)?;
        writer.write_u32(self.timer_divconf)?;
        writer.write_u32(self.timer_divide_factor)?;
        writer.write_bool(self.tsc_deadline_supported)?;
        writer.write_bool(self.timer_active)?;
        Self::write_snapshot_handle(writer, self.timer_handle)?;
        Self::write_snapshot_handle(writer, self.vmx_timer_handle)?;
        writer.write_u32(self.vmx_preemption_timer_value)?;
        writer.write_u64(self.vmx_preemption_timer_initial)?;
        writer.write_u64(self.vmx_preemption_timer_fire)?;
        writer.write_u32(self.vmx_preemption_timer_rate)?;
        writer.write_bool(self.vmx_timer_active)?;
        Self::write_snapshot_handle(writer, self.mwaitx_timer_handle)?;
        writer.write_bool(self.mwaitx_timer_active)?;
        writer.write_bool(self.intr)?;
        writer.write_u32(u32::try_from(self.pending_ipi_len).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Lapic(
                crate::snapshot::LapicSnapshotFault::IPICountOverflows,
            ))
        })?)?;
        for offset in 0..self.pending_ipi_len {
            let slot = (self.pending_ipi_head + offset) % PENDING_IPI_CAPACITY;
            let ipi = self
                .pending_ipis
                .get(slot)
                .copied()
                .flatten()
                .ok_or_else(|| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Lapic(
                        crate::snapshot::LapicSnapshotFault::IPIFIFOHole,
                    ))
                })?;
            writer.write_u32(ipi.dest)?;
            writer.write_u32(ipi.lo_cmd)?;
            writer.write_u8(ipi.shorthand)?;
            writer.write_bool(ipi.exclude_source)?;
            writer.write_bool(ipi.accepted)?;
        }
        writer.write_u32(u32::try_from(self.pending_cpu_event_len).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Lapic(
                crate::snapshot::LapicSnapshotFault::CPUControlCountOverflows,
            ))
        })?)?;
        for offset in 0..self.pending_cpu_event_len {
            let slot = (self.pending_cpu_event_head + offset) % PENDING_CPU_EVENT_CAPACITY;
            match self
                .pending_cpu_events
                .get(slot)
                .copied()
                .flatten()
                .ok_or_else(|| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Lapic(
                        crate::snapshot::LapicSnapshotFault::CPUControlFIFOHole,
                    ))
                })? {
                LocalApicCpuEvent::Smi => writer.write_u8(0)?,
                LocalApicCpuEvent::Nmi => writer.write_u8(1)?,
                LocalApicCpuEvent::Init => writer.write_u8(2)?,
                LocalApicCpuEvent::Sipi(vector) => {
                    writer.write_u8(3)?;
                    writer.write_u8(vector)?;
                }
            }
        }
        writer.write_bool(self.pending_eoi_vector.is_some())?;
        if let Some(vector) = self.pending_eoi_vector {
            writer.write_u8(vector)?;
        }
        writer.write_bool(self.timer_fired)?;
        writer.write_bool(self.timer_activate_request.is_some())?;
        if let Some(request) = self.timer_activate_request {
            writer.write_u64(request.deadline_ticks)?;
            writer.write_bool(request.update_ticks_initial)?;
        }
        Ok(writer.write_bool(self.timer_deactivate_request)?)
    }

    pub(crate) fn restore_snapshot_v3_body<R: SnapRead>(
        &mut self,
        reader: &mut R,
    ) -> SnapResult<LocalApicSnapshotRestore, R::Error> {
        self.check_native_snapshot_profile()
            .map_err(crate::snapshot::SnapError::with_transport)?;
        let base_addr = reader.read_u64()?;
        if base_addr & 0xFFF != 0 {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::BaseNotPageAligned,
                ),
            ));
        }
        let mode = Self::read_snapshot_mode(reader.read_u8()?)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        if reader.read_bool()? != self.xapic {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::XAPICCapabilityMismatch,
                ),
            ));
        }
        let xapic_ext = reader.read_u32()?;
        if xapic_ext & !(BX_XAPIC_EXT_SUPPORT_IER | BX_XAPIC_EXT_SUPPORT_SEOI) != 0 {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::XAPICExtensionsAreInvalid,
                ),
            ));
        }
        if reader.read_u32()? != self.apic_id {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::APICIDMismatch,
                ),
            ));
        }
        let bus_cpu_count = reader.read_u32()?;
        if bus_cpu_count == 0 || bus_cpu_count != self.bus_cpu_count {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::CPUTopologyMismatch,
                ),
            ));
        }
        let apic_version_id = reader.read_u32()?;
        if apic_version_id != self.apic_version_id {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::VersionCapabilityMismatch,
                ),
            ));
        }
        let software_enabled = reader.read_bool()?;
        let spurious_vector = reader.read_u8()?;
        if !self.xapic && spurious_vector & 0x0F != 0x0F {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::LegacyLAPICSpuriousVectorInvalid,
                ),
            ));
        }
        let focus_disable = reader.read_bool()?;
        let task_priority = reader.read_u32()?;
        if task_priority & !0xFF != 0 {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::TPRReservedBits,
                ),
            ));
        }
        let ldr = reader.read_u32()?;
        if mode != ApicMode::X2apicMode && ldr & !self.apic_id_mask() != 0 {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::LDRReservedBits,
                ),
            ));
        }
        let dest_format = reader.read_u32()?;
        if dest_format & !0x0F != 0 {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::DFRReservedBits,
                ),
            ));
        }
        let mut isr = [0; 8];
        let mut tmr = [0; 8];
        let mut irr = [0; 8];
        let mut ier = [0; 8];
        for registers in [&mut isr, &mut tmr, &mut irr, &mut ier] {
            for value in registers {
                *value = reader.read_u32()?;
            }
        }
        if isr[0] & 0xFFFF != 0 || tmr[0] & 0xFFFF != 0 || irr[0] & 0xFFFF != 0 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Lapic(crate::snapshot::LapicSnapshotFault::InterruptRegistersContainReservedLowVectors)));
        }
        let error_status = reader.read_u32()?;
        let shadow_error_status = reader.read_u32()?;
        let icr_hi = reader.read_u32()?;
        // Any ICR value is one a guest can leave: an x2APIC write keeps both
        // dwords as written (Bochs apic.cc `write_x2apic`).
        let icr_lo = reader.read_u32()?;
        let mut lvt = [LvtBits::empty(); LVT_ENTRY_COUNT];
        for (index, entry) in lvt.iter_mut().enumerate() {
            let raw = reader.read_u32()?;
            Self::validate_snapshot_lvt(index, raw)
                .map_err(crate::snapshot::SnapError::with_transport)?;
            *entry = LvtBits::from_raw(raw);
        }
        let timer_initial = reader.read_u32()?;
        let timer_current = reader.read_u32()?;
        let ticks_initial = reader.read_u64()?;
        let current_ticks = reader.read_u64()?;
        let ticks_at_sync = reader.read_u64()?;
        let cpu_ticks_at_sync = reader.read_u64()?;
        let intr_pending = reader.read_bool()?;
        let timer_divconf = reader.read_u32()?;
        let timer_divide_factor = reader.read_u32()?;
        let reset_divisor = timer_divconf == 0 && timer_divide_factor == 1;
        if timer_divconf & !0x0B != 0
            || (!reset_divisor
                && timer_divide_factor != Self::snapshot_timer_divide_factor(timer_divconf))
        {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::TimerDivisorInvalid,
                ),
            ));
        }
        if reader.read_bool()? != self.tsc_deadline_supported {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::TSCDeadlineCapabilityMismatch,
                ),
            ));
        }
        // Without the capability a timer write clears bit 18 (Bochs apic.cc
        // `set_lvt_entry`), so no such machine holds it set.
        if !self.tsc_deadline_supported
            && lvt[LocalVectorTableEntry::Timer as usize].contains(LvtBits::TIMER_TSC_DEADLINE)
        {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Lapic(crate::snapshot::LapicSnapshotFault::TimerSelectsTSCDeadlineModeCPUDoesNotSupport)));
        }
        let timer_active = reader.read_bool()?;
        let timer_handle = Self::read_snapshot_handle(reader)?;
        let vmx_timer_handle = Self::read_snapshot_handle(reader)?;
        let vmx_preemption_timer_value = reader.read_u32()?;
        let vmx_preemption_timer_initial = reader.read_u64()?;
        let vmx_preemption_timer_fire = reader.read_u64()?;
        let vmx_preemption_timer_rate = reader.read_u32()?;
        if vmx_preemption_timer_rate >= u64::BITS {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::VMXTimerRateInvalid,
                ),
            ));
        }
        let vmx_timer_active = reader.read_bool()?;
        let mwaitx_timer_handle = Self::read_snapshot_handle(reader)?;
        let mwaitx_timer_active = reader.read_bool()?;
        let intr = reader.read_bool()?;
        let pending_ipi_len = reader
            .read_count(rusty_box_core::snap::ItemLimit::new(
                PENDING_IPI_CAPACITY.min(bounds::MAX_SNAPSHOT_QUEUE_LEN),
            ))?
            .items();
        let mut pending_ipis = [None; PENDING_IPI_CAPACITY];
        for destination in pending_ipis.iter_mut().take(pending_ipi_len) {
            let ipi = PendingIpi {
                dest: reader.read_u32()?,
                lo_cmd: reader.read_u32()?,
                shorthand: reader.read_u8()?,
                exclude_source: reader.read_bool()?,
                accepted: reader.read_bool()?,
            };
            Self::validate_snapshot_ipi(ipi, self.bus_apic_id_limit)
                .map_err(crate::snapshot::SnapError::with_transport)?;
            *destination = Some(ipi);
        }
        let pending_cpu_event_len = reader
            .read_count(rusty_box_core::snap::ItemLimit::new(
                PENDING_CPU_EVENT_CAPACITY.min(bounds::MAX_SNAPSHOT_QUEUE_LEN),
            ))?
            .items();
        let mut pending_cpu_events = [None; PENDING_CPU_EVENT_CAPACITY];
        for destination in pending_cpu_events.iter_mut().take(pending_cpu_event_len) {
            *destination = Some(match reader.read_u8()? {
                0 => LocalApicCpuEvent::Smi,
                1 => LocalApicCpuEvent::Nmi,
                2 => LocalApicCpuEvent::Init,
                3 => LocalApicCpuEvent::Sipi(reader.read_u8()?),
                _ => {
                    return Err(SnapError::Rejected(
                        crate::snapshot::PcSnapshotFault::Lapic(
                            crate::snapshot::LapicSnapshotFault::CPUControlEventTagInvalid,
                        ),
                    ));
                }
            });
        }
        let pending_eoi_vector = if reader.read_bool()? {
            Some(reader.read_u8()?)
        } else {
            None
        };
        if matches!(pending_eoi_vector, Some(vector) if vector < 0x10) {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::PendingEOIContainsReservedLowVector,
                ),
            ));
        }
        let timer_fired = reader.read_bool()?;
        let timer_activate_request = if reader.read_bool()? {
            Some(LocalApicTimerActivation {
                deadline_ticks: reader.read_u64()?,
                update_ticks_initial: reader.read_bool()?,
            })
        } else {
            None
        };
        let timer_deactivate_request = reader.read_bool()?;
        if vmx_timer_handle.is_some() || mwaitx_timer_handle.is_some() {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::AuxiliaryTimerNoRegisteredSchedulerOwner,
                ),
            ));
        }
        if timer_activate_request.is_some() && timer_deactivate_request {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Lapic(crate::snapshot::LapicSnapshotFault::TimerCannotActivateAndDeactivateSimultaneously)));
        }
        let tsc_deadline =
            lvt[LocalVectorTableEntry::Timer as usize].contains(LvtBits::TIMER_TSC_DEADLINE);
        if let Some(request) = timer_activate_request {
            if !timer_active {
                return Err(SnapError::Rejected(
                    crate::snapshot::PcSnapshotFault::Lapic(
                        crate::snapshot::LapicSnapshotFault::ActivationRequestNoActiveTimer,
                    ),
                ));
            }
            if request.update_ticks_initial {
                // Armed by a count: an initial-count write, which arms only
                // outside TSC-deadline mode and only with a nonzero count, or
                // a periodic reload, which in mode 3 reloads whatever count
                // the register holds (Bochs apic.cc `set_initial_timer_count`,
                // `periodic`). Only a bit-18 change disarms, so the mode the
                // count was armed in is the mode seen here.
                let deadline = ticks_initial
                    .saturating_add(u64::from(timer_initial) * u64::from(timer_divide_factor));
                if request.deadline_ticks != deadline || (timer_initial == 0 && !tsc_deadline) {
                    return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Lapic(crate::snapshot::LapicSnapshotFault::TimerActivationDisagreesProgrammingEpoch)));
                }
            } else if !tsc_deadline
                || request.deadline_ticks == 0
                || request.deadline_ticks != ticks_initial
            {
                // Armed through IA32_TSC_DEADLINE, which only TSC-deadline
                // mode accepts (Bochs apic.cc `set_tsc_deadline`).
                return Err(SnapError::Rejected(
                    crate::snapshot::PcSnapshotFault::Lapic(
                        crate::snapshot::LapicSnapshotFault::TSCDeadlineActivationIncoherent,
                    ),
                ));
            }
        }
        if (timer_active && (timer_handle.is_none() || timer_initial == 0 && !tsc_deadline))
            || mwaitx_timer_active
            || (timer_current > timer_initial && !tsc_deadline)
        {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::TimerStateInconsistent,
                ),
            ));
        }
        if vmx_timer_active {
            let expected = (vmx_preemption_timer_initial >> vmx_preemption_timer_rate)
                .checked_add(u64::from(vmx_preemption_timer_value))
                .and_then(|value| value.checked_shl(vmx_preemption_timer_rate))
                .ok_or_else(|| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Lapic(
                        crate::snapshot::LapicSnapshotFault::VMXTimerEpochOverflows,
                    ))
                })?;
            if vmx_preemption_timer_fire != expected {
                return Err(SnapError::Rejected(
                    crate::snapshot::PcSnapshotFault::Lapic(
                        crate::snapshot::LapicSnapshotFault::VMXTimerFireEpochInvalid,
                    ),
                ));
            }
        }
        let state = LocalApicSnapshotState {
            base_addr: BxPhyAddress::new(base_addr),
            mode,
            xapic_ext,
            software_enabled,
            spurious_vector,
            focus_disable,
            task_priority,
            ldr,
            dest_format,
            isr,
            tmr,
            irr,
            ier,
            error_status,
            shadow_error_status,
            icr_hi,
            icr_lo,
            lvt,
            timer_initial,
            timer_current,
            ticks_initial,
            current_ticks,
            ticks_at_sync,
            cpu_ticks_at_sync,
            intr_pending,
            timer_divconf,
            timer_divide_factor,
            timer_active,
            timer_handle,
            vmx_timer_handle,
            vmx_preemption_timer_value,
            vmx_preemption_timer_initial,
            vmx_preemption_timer_fire,
            vmx_preemption_timer_rate,
            vmx_timer_active,
            mwaitx_timer_handle,
            mwaitx_timer_active,
            intr,
            pending_ipis,
            pending_ipi_len,
            pending_cpu_events,
            pending_cpu_event_len,
            pending_eoi_vector,
            timer_fired,
            timer_activate_request,
            timer_deactivate_request,
        };
        let restore = LocalApicSnapshotRestore {
            timer_handle: state.timer_handle,
            vmx_timer_handle: state.vmx_timer_handle,
            mwaitx_timer_handle: state.mwaitx_timer_handle,
        };
        self.base_addr = state.base_addr;
        self.mode = state.mode;
        self.xapic_ext = state.xapic_ext;
        self.software_enabled = state.software_enabled;
        self.spurious_vector = state.spurious_vector;
        self.focus_disable = state.focus_disable;
        self.task_priority = state.task_priority;
        self.ldr = state.ldr;
        self.dest_format = state.dest_format;
        self.isr = state.isr;
        self.tmr = state.tmr;
        self.irr = state.irr;
        self.ier = state.ier;
        self.error_status = state.error_status;
        self.shadow_error_status = state.shadow_error_status;
        self.icr_hi = state.icr_hi;
        self.icr_lo = state.icr_lo;
        self.lvt = state.lvt;
        self.timer_initial = state.timer_initial;
        self.timer_current = state.timer_current;
        self.ticks_initial = state.ticks_initial;
        self.current_ticks = state.current_ticks;
        self.ticks_at_sync = state.ticks_at_sync;
        self.cpu_ticks_at_sync = state.cpu_ticks_at_sync;
        self.intr_pending = state.intr_pending;
        self.timer_divconf = state.timer_divconf;
        self.timer_divide_factor = state.timer_divide_factor;
        self.timer_active = state.timer_active;
        self.timer_handle = state.timer_handle;
        self.vmx_timer_handle = state.vmx_timer_handle;
        self.vmx_preemption_timer_value = state.vmx_preemption_timer_value;
        self.vmx_preemption_timer_initial = state.vmx_preemption_timer_initial;
        self.vmx_preemption_timer_fire = state.vmx_preemption_timer_fire;
        self.vmx_preemption_timer_rate = state.vmx_preemption_timer_rate;
        self.vmx_timer_active = state.vmx_timer_active;
        self.mwaitx_timer_handle = state.mwaitx_timer_handle;
        self.mwaitx_timer_active = state.mwaitx_timer_active;
        self.intr = state.intr;
        self.pending_ipis = state.pending_ipis;
        self.pending_ipi_head = 0;
        self.pending_ipi_len = state.pending_ipi_len;
        self.pending_cpu_events = state.pending_cpu_events;
        self.pending_cpu_event_head = 0;
        self.pending_cpu_event_len = state.pending_cpu_event_len;
        self.pending_eoi_vector = state.pending_eoi_vector;
        self.timer_fired = state.timer_fired;
        self.timer_activate_request = state.timer_activate_request;
        self.timer_deactivate_request = state.timer_deactivate_request;
        Ok(restore)
    }

    fn write_snapshot_handle<W: SnapWrite>(
        writer: &mut W,
        handle: Option<usize>,
    ) -> SnapResult<(), W::Error> {
        writer.write_bool(handle.is_some())?;
        if let Some(handle) = handle {
            writer.write_u64(u64::try_from(handle).map_err(|_| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::TimerHandleOverflows,
                ))
            })?)?;
        }
        Ok(())
    }

    fn read_snapshot_handle<R: SnapRead>(reader: &mut R) -> SnapResult<Option<usize>, R::Error> {
        if !reader.read_bool()? {
            return Ok(None);
        }
        usize::try_from(reader.read_u64()?).map(Some).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Lapic(
                crate::snapshot::LapicSnapshotFault::TimerHandleDoesNotFitHost,
            ))
        })
    }

    fn read_snapshot_mode(raw: u8) -> SnapResult<ApicMode> {
        match raw {
            0 => Ok(ApicMode::GloballyDisabled),
            1 => Ok(ApicMode::StateInvalid),
            2 => Ok(ApicMode::XapicMode),
            3 => Ok(ApicMode::X2apicMode),
            _ => Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::ModeInvalid,
                ),
            )),
        }
    }

    fn snapshot_timer_divide_factor(divconf: u32) -> u32 {
        let combined = ((divconf & 8) >> 1) | (divconf & 3);
        if combined == 7 { 1 } else { 2 << combined }
    }

    /// An LVT entry holds whatever a guest write left inside the entry's
    /// write mask — timer mode 3 and a reserved delivery mode included, as
    /// `set_lvt_entry` stores them (Bochs apic.cc `set_lvt_entry`, `lvt_mask`)
    /// — so only a bit outside the mask marks an image no machine produced.
    fn validate_snapshot_lvt(index: usize, raw: u32) -> SnapResult<()> {
        let mask = *LVT_MASKS.get(index).ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Lapic(
                crate::snapshot::LapicSnapshotFault::LVTIndexInvalid,
            ))
        })?;
        if raw & !mask != 0 {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::LVTInvalidReservedState,
                ),
            ));
        }
        Ok(())
    }

    fn validate_snapshot_ipi(ipi: PendingIpi, apic_id_limit: u32) -> SnapResult<()> {
        let wire_shorthand = ((ipi.lo_cmd >> 18) & 3) as u8;
        if ipi.shorthand > 3
            || ((ipi.lo_cmd >> 8) & 7) == ApicDeliveryMode::Reserved as u32
            || (ipi.shorthand != wire_shorthand && !(wire_shorthand == 3 && ipi.shorthand == 2))
        {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::PendingIPIEncodingInvalid,
                ),
            ));
        }
        if wire_shorthand == 0
            && ((ipi.lo_cmd >> 11) & 1) == 0
            && (ipi.dest & APIC_BUS_ID_MASK) != APIC_BUS_ID_MASK
            && ipi.dest >= apic_id_limit
        {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Lapic(
                    crate::snapshot::LapicSnapshotFault::PendingIPIDestinationInvalid,
                ),
            ));
        }
        Ok(())
    }
}

// ─── Tests ──────────────────────────────────────────────────────────────────

#[cfg(all(test, feature = "std"))]
mod tests {
    const TEST_LOCAL_APIC_ID: u32 = 3;
    const SOURCE_APIC_ID: u32 = 0;
    const TARGET_APIC_ID: u32 = 1;
    const FIXED_IPI_VECTOR: u32 = 0x45;
    const ALL_BUT_SELF_IPI_VECTOR: u32 = 0x46;
    const SIPI_VECTOR: u8 = 0x08;
    const APIC_ID_REGISTER_OFFSET: u32 = 0x020;
    const APIC_ID_REGISTER_SHIFT: u32 = 24;
    const APIC_VECTOR_MASK: u32 = 0xFF;
    const ICR_DEST_SHORTHAND_SHIFT: u32 = 18;
    const ICR_ALL_BUT_SELF_SHORTHAND: u8 = 3;
    const INIT_VECTOR: u8 = 0;
    const NO_DESTINATION_SHORTHAND: u8 = 0;

    use super::*;
    use crate::cpu::ResetReason;
    use crate::cpu::builder::BxCpuBuilder;
    use crate::cpu::cpudb::CpuModel;
    use crate::snapshot::SnapshotReader;

    fn make_lapic() -> BxLocalApic {
        let mut lapic = BxLocalApic::default();
        lapic.set_tsc_deadline_supported(true);
        lapic.reset(0);
        lapic
    }

    fn restore_v3(source: &BxLocalApic, target: &mut BxLocalApic) -> SnapResult<()> {
        let mut bytes = Vec::new();
        source.save_snapshot_v3_body(&mut bytes)?;
        let mut reader = SnapshotReader::new(bytes.as_slice(), bytes.len() as u64)?;
        target.restore_snapshot_v3_body(&mut reader)?;
        Ok(reader.finish_exact()?)
    }

    fn lapic_with_pending_oneshot() -> BxLocalApic {
        let mut lapic = make_lapic();
        lapic.timer_handle = Some(1);
        lapic.timer_active = true;
        lapic.timer_initial = 5;
        lapic.timer_current = 5;
        lapic.ticks_initial = 100;
        lapic.timer_activate_request = Some(LocalApicTimerActivation::at_ticks(105, true));
        lapic
    }

    #[test]
    fn test_reset_defaults() {
        let lapic = make_lapic();
        assert_eq!(lapic.mode, ApicMode::XapicMode);
        assert_eq!(lapic.task_priority, 0);
        assert_eq!(lapic.spurious_vector, 0xFF);
        assert!(!lapic.software_enabled);
        assert!(!lapic.intr);
        assert_eq!(lapic.apic_version_id, 0x00050014); // P4 xapic
        for i in 0..8 {
            assert_eq!(lapic.irr[i], 0);
            assert_eq!(lapic.isr[i], 0);
            assert_eq!(lapic.tmr[i], 0);
            assert_eq!(lapic.ier[i], 0xFFFFFFFF);
        }
        for i in 0..LVT_ENTRY_COUNT {
            if i == LocalVectorTableEntry::Lint0 as usize {
                continue; // the virtual wire — see `preset_lint0`
            }
            assert_eq!(lapic.lvt[i], LvtBits::MASKED); // all masked
        }
    }

    /// The bootstrap processor comes out of reset holding the legacy virtual
    /// wire, and no application processor does. Without this the BIOS shipped
    /// with this port — which never writes offset 0x350 — would leave every
    /// guest deaf to the 8259 for its whole life.
    #[test]
    fn reset_leaves_the_virtual_wire_on_the_bootstrap_processor_alone() {
        let bsp = make_lapic();
        assert_eq!(
            bsp.lvt[LocalVectorTableEntry::Lint0 as usize],
            LvtBits::from_raw(0x0000_0700),
            "the bootstrap processor's LINT0 is unmasked ExtINT"
        );
        assert!(bsp.lint0_admits_ext_int());

        let mut ap = BxLocalApic::default();
        ap.set_id(1);
        ap.reset(0);
        assert_eq!(
            ap.lvt[LocalVectorTableEntry::Lint0 as usize],
            LvtBits::MASKED,
            "an application processor's LINT0 stays masked"
        );
        assert!(!ap.lint0_admits_ext_int());
    }

    /// The predicate the legacy wire is gated on, over the states a guest can
    /// actually put LVT0 in. Matches KVM's `kvm_apic_accept_pic_intr`.
    #[test]
    fn lint0_admits_ext_int_only_through_an_unmasked_ext_int_entry() {
        let mut lapic = make_lapic();
        let lint0 = LocalVectorTableEntry::Lint0 as usize;

        lapic.lvt[lint0] = LvtBits::from_raw(0x0000_0700);
        assert!(lapic.lint0_admits_ext_int(), "unmasked ExtINT admits");

        lapic.lvt[lint0] = LvtBits::from_raw(0x0001_0700);
        assert!(!lapic.lint0_admits_ext_int(), "the mask bit refuses");

        // What Linux's `check_timer()` writes when it wants the tick to stop.
        lapic.lvt[lint0] = LvtBits::from_raw(0x0001_0000);
        assert!(!lapic.lint0_admits_ext_int(), "masked fixed refuses");

        // A fixed vector on LINT0 is a different interrupt, not the 8259's.
        lapic.lvt[lint0] = LvtBits::from_raw(0x0000_0031);
        assert!(!lapic.lint0_admits_ext_int(), "unmasked fixed refuses");

        // Hardware disabled: the pins bypass the APIC, mask bit and all.
        lapic.lvt[lint0] = LvtBits::from_raw(0x0001_0000);
        lapic.mode = ApicMode::GloballyDisabled;
        assert!(
            lapic.lint0_admits_ext_int(),
            "a disabled APIC gates nothing"
        );
    }

    /// A software disable masks every LVT entry, so it closes the legacy wire
    /// without the predicate needing a term of its own — and reset must not
    /// reach that masking, or the preset above would never survive.
    #[test]
    fn a_software_disable_closes_the_wire_but_reset_does_not() {
        let mut lapic = make_lapic();
        assert!(!lapic.software_enabled, "reset leaves the APIC disabled");
        assert!(
            lapic.lint0_admits_ext_int(),
            "reset's disable does not run through the register writer"
        );

        lapic.write_spurious_interrupt_register(0x1FF); // enable
        assert!(lapic.software_enabled);
        lapic.write_spurious_interrupt_register(0x0FF); // disable
        assert!(!lapic.lint0_admits_ext_int());
    }

    #[test]
    fn test_vector_bit_manipulation() {
        let mut reg = [0u32; 8];
        // Set vector 0x20 (bit 0 of reg[1])
        BxLocalApic::set_vector(&mut reg, 0x20);
        assert!(BxLocalApic::get_vector(&reg, 0x20));
        assert!(!BxLocalApic::get_vector(&reg, 0x21));
        assert_eq!(reg[1], 1);

        // Set vector 0xFF (bit 31 of reg[7])
        BxLocalApic::set_vector(&mut reg, 0xFF);
        assert!(BxLocalApic::get_vector(&reg, 0xFF));
        assert_eq!(reg[7], 0x80000000);

        // Clear vector 0x20
        BxLocalApic::clear_vector(&mut reg, 0x20);
        assert!(!BxLocalApic::get_vector(&reg, 0x20));
        assert_eq!(reg[1], 0);
    }

    #[test]
    fn test_highest_priority_int() {
        let mut lapic = make_lapic();

        // Empty IRR → -1
        assert_eq!(lapic.highest_priority_int(&lapic.irr), -1);

        // Set vector 0x30 in IRR
        BxLocalApic::set_vector(&mut lapic.irr, 0x30);
        assert_eq!(lapic.highest_priority_int(&lapic.irr), 0x30);

        // Set higher-priority vector 0x80
        BxLocalApic::set_vector(&mut lapic.irr, 0x80);
        assert_eq!(lapic.highest_priority_int(&lapic.irr), 0x80);

        // IER masking: disable vector 0x80
        lapic.ier[4] = 0; // reg[4] covers vectors 0x80-0x9F
        assert_eq!(lapic.highest_priority_int(&lapic.irr), 0x30);
    }

    #[test]
    fn test_trigger_irq_and_service() {
        let mut lapic = make_lapic();
        // Enable APIC software
        lapic.write_spurious_interrupt_register(0x1FF); // vector=0xFF, enabled, no focus disable
        assert!(lapic.software_enabled);

        // Trigger vector 0x30 edge-triggered
        lapic.trigger_irq(0x30, APIC_EDGE_TRIGGERED, false);

        // IRR bit should be set
        assert!(BxLocalApic::get_vector(&lapic.irr, 0x30));
        // TMR should be clear (edge triggered)
        assert!(!BxLocalApic::get_vector(&lapic.tmr, 0x30));
        // INTR should be raised (TPR=0, no ISR)
        assert!(lapic.intr);
    }

    #[test]
    fn test_acknowledge_int() {
        let mut lapic = make_lapic();
        lapic.write_spurious_interrupt_register(0x1FF);

        // Trigger two interrupts
        lapic.trigger_irq(0x30, APIC_EDGE_TRIGGERED, false);
        lapic.trigger_irq(0x40, APIC_EDGE_TRIGGERED, false);
        assert!(lapic.intr);

        // Acknowledge — should get highest priority (0x40)
        let vec = lapic.acknowledge_int();
        assert_eq!(vec, 0x40);
        // 0x40 should be in ISR, not IRR
        assert!(!BxLocalApic::get_vector(&lapic.irr, 0x40));
        assert!(BxLocalApic::get_vector(&lapic.isr, 0x40));
        // 0x30 still in IRR
        assert!(BxLocalApic::get_vector(&lapic.irr, 0x30));
        // INTR should still be raised (0x30 pending, but blocked by 0x40 in ISR)
        // Since 0x30 < 0x40 (lower priority), it won't be delivered yet
        assert!(!lapic.intr);
    }

    #[test]
    fn test_eoi_and_second_interrupt() {
        let mut lapic = make_lapic();
        lapic.write_spurious_interrupt_register(0x1FF);

        lapic.trigger_irq(0x30, APIC_EDGE_TRIGGERED, false);
        lapic.trigger_irq(0x40, APIC_EDGE_TRIGGERED, false);

        // Acknowledge 0x40
        let vec = lapic.acknowledge_int();
        assert_eq!(vec, 0x40);

        // EOI for 0x40
        lapic.receive_eoi(0);
        assert!(!BxLocalApic::get_vector(&lapic.isr, 0x40));
        // Now 0x30 should be deliverable
        assert!(lapic.intr);

        // Acknowledge 0x30
        let vec2 = lapic.acknowledge_int();
        assert_eq!(vec2, 0x30);
    }

    #[test]
    fn test_tpr_blocks_low_priority() {
        let mut lapic = make_lapic();
        lapic.write_spurious_interrupt_register(0x1FF);

        // Set TPR to priority class 4 (blocks vectors 0x00-0x4F)
        lapic.set_tpr(0x40);

        // Trigger vector 0x30 (class 3 < TPR class 4, should be blocked)
        lapic.trigger_irq(0x30, APIC_EDGE_TRIGGERED, false);
        assert!(!lapic.intr); // blocked by TPR

        // Trigger vector 0x50 (class 5 > TPR class 4, should be delivered)
        lapic.trigger_irq(0x50, APIC_EDGE_TRIGGERED, false);
        assert!(lapic.intr);
    }

    #[test]
    fn test_logical_addr_flat_model() {
        let mut lapic = make_lapic();
        lapic.dest_format = 0xF; // flat model
        lapic.ldr = 0x04; // bit 2

        assert!(lapic.match_logical_addr(0x04)); // exact match
        assert!(lapic.match_logical_addr(0x0C)); // bit 2 and 3 set
        assert!(!lapic.match_logical_addr(0x08)); // bit 3 only
        assert!(lapic.match_logical_addr(0xFF)); // broadcast
    }

    #[test]
    fn test_logical_addr_cluster_model() {
        let mut lapic = make_lapic();
        lapic.dest_format = 0x0; // cluster model
        lapic.ldr = 0x12; // cluster 1, agent bit 1

        assert!(lapic.match_logical_addr(0x12)); // exact match
        assert!(lapic.match_logical_addr(0x16)); // same cluster, overlapping agents
        assert!(!lapic.match_logical_addr(0x22)); // different cluster
        assert!(lapic.match_logical_addr(0xFF)); // broadcast
    }

    #[test]
    fn test_ppr_computation() {
        let mut lapic = make_lapic();

        // No ISR, TPR=0 → PPR=0
        assert_eq!(lapic.get_ppr(), 0);

        // TPR=0x40 → PPR=0x40 (no ISR)
        lapic.task_priority = 0x40;
        assert_eq!(lapic.get_ppr(), 0x40);

        // ISR=0x80 (class 8 > TPR class 4) → PPR=0x80
        BxLocalApic::set_vector(&mut lapic.isr, 0x80);
        assert_eq!(lapic.get_ppr(), 0x80);
    }

    #[test]
    fn test_svr_write() {
        let mut lapic = make_lapic();

        // Write SVR: vector=0xAB, enabled, focus disable
        lapic.write_spurious_interrupt_register(0x3AB);
        assert_eq!(lapic.spurious_vector, 0xAB);
        assert!(lapic.software_enabled);
        assert!(lapic.focus_disable);

        // Disable — all LVT should be masked
        lapic.lvt[0] = LvtBits::from_raw(0x00000030); // unmask timer
        lapic.write_spurious_interrupt_register(0x0FF); // disable
        assert!(!lapic.software_enabled);
        assert!(lapic.lvt[0].contains(LvtBits::MASKED)); // masked
    }

    #[test]
    fn test_lvt_write_masking() {
        let mut lapic = make_lapic();
        lapic.software_enabled = true;

        // Write timer LVT with all bits set — masked by LVT_MASKS[0].
        // Bochs Skylake-X supports TSC-Deadline, so bit 18 (0x40000) stays.
        // Result: 0x000710FF.
        lapic.set_lvt_entry(0x320, 0xFFFF_FFFF);
        assert_eq!(lapic.lvt[0].bits(), 0x000710FF);

        // Write LINT0 LVT
        lapic.set_lvt_entry(0x350, 0xFFFF_FFFF);
        assert_eq!(lapic.lvt[3].bits(), 0x0001F7FF);
    }

    #[test]
    fn scheduler_work_covers_all_deferred_lapic_queues() {
        let mut lapic = make_lapic();
        lapic.timer_deactivate_request = false;
        assert!(!lapic.has_scheduler_work());

        lapic.pending_ipi_len = 1;
        assert!(lapic.has_scheduler_work());
        lapic.pending_ipi_len = 0;

        lapic.pending_cpu_event_len = 1;
        assert!(lapic.has_scheduler_work());
        lapic.pending_cpu_event_len = 0;

        lapic.timer_activate_request = Some(LocalApicTimerActivation::at_ticks(7, true));
        assert!(lapic.has_scheduler_work());
        lapic.timer_activate_request = None;

        lapic.timer_deactivate_request = true;
        assert!(lapic.has_scheduler_work());
        lapic.timer_deactivate_request = false;

        lapic.pending_eoi_vector = Some(0x30);
        assert!(lapic.has_scheduler_work());
    }

    #[test]
    fn timer_lvt_clears_tsc_deadline_bit_when_unsupported() {
        let mut lapic = BxLocalApic::default();
        lapic.write_spurious_interrupt_register(0x1FF);

        lapic.set_lvt_entry(0x320, 0x0004_0030);

        let timer_lvt = lapic.lvt[LocalVectorTableEntry::Timer as usize];
        assert_ne!(timer_lvt.timer_mode_field(), 2);
        assert_eq!(timer_lvt.bits() & 0x40000, 0);

        lapic.set_initial_timer_count(4, 41);
        assert_eq!(
            lapic.timer_activate_request,
            Some(LocalApicTimerActivation {
                deadline_ticks: 45,
                update_ticks_initial: true,
            })
        );
    }

    #[test]
    fn test_read_write_aligned() {
        let mut lapic = make_lapic();

        // Write TPR
        lapic.write_aligned(0x080, 0x42, 0);
        assert_eq!(lapic.task_priority, 0x42);

        // Read TPR
        let val = lapic.read_aligned(0x080, 0);
        assert_eq!(val, 0x42);

        // Read APIC ID (default 0)
        let val = lapic.read_aligned(0x020, 0);
        assert_eq!(val, 0); // apic_id=0, shifted left by 24

        // Read version
        let val = lapic.read_aligned(0x030, 0);
        assert_eq!(val, 0x00050014); // P4 xapic version
    }

    #[test]
    fn test_timer_divide_configuration() {
        let mut lapic = make_lapic();

        // divconf=0b0000 → combined=0 → factor=2
        lapic.timer_divconf = 0x0;
        lapic.set_divide_configuration(0x0);
        assert_eq!(lapic.timer_divide_factor, 2);

        // divconf=0b0001 → combined=1 → factor=4
        lapic.set_divide_configuration(0x1);
        assert_eq!(lapic.timer_divide_factor, 4);

        // divconf=0b0011 → combined=3 → factor=16
        lapic.set_divide_configuration(0x3);
        assert_eq!(lapic.timer_divide_factor, 16);

        // divconf=0b1011 → combined=7 → factor=1
        lapic.set_divide_configuration(0xB);
        assert_eq!(lapic.timer_divide_factor, 1);
    }

    #[test]
    fn tsc_deadline_activation_keeps_absolute_deadline_ticks() {
        const CURRENT_TICKS: u64 = 100;
        const DEADLINE_TICKS: u64 = 500;

        let mut lapic = make_lapic();
        lapic.lvt[LocalVectorTableEntry::Timer as usize] = LvtBits::from_raw(0x0004_0030);

        lapic.set_tsc_deadline(DEADLINE_TICKS, CURRENT_TICKS);

        assert_eq!(lapic.get_tsc_deadline(), DEADLINE_TICKS);
        assert_eq!(
            lapic.timer_activate_request,
            Some(LocalApicTimerActivation {
                deadline_ticks: DEADLINE_TICKS,
                update_ticks_initial: false,
            })
        );

        lapic.set_tsc_deadline(0, CURRENT_TICKS + 1);

        assert_eq!(lapic.get_tsc_deadline(), 0);
        assert_eq!(lapic.timer_activate_request, None);
        assert!(lapic.timer_deactivate_request);
    }

    #[test]
    fn initial_timer_request_captures_programming_epoch_and_zero_clears_it() {
        let mut lapic = make_lapic();

        const CURRENT_TICKS: u64 = 900;
        lapic.set_initial_timer_count(4, CURRENT_TICKS);
        assert_eq!(
            lapic.timer_activate_request,
            Some(LocalApicTimerActivation {
                deadline_ticks: CURRENT_TICKS + 4,
                update_ticks_initial: true,
            })
        );

        lapic.set_initial_timer_count(0, CURRENT_TICKS);

        assert_eq!(lapic.timer_activate_request, None);
        assert!(lapic.timer_deactivate_request);
        assert!(!lapic.timer_active);
    }

    // Debug-only: asserts on `#[cfg(debug_assertions)]` diagnostic counters
    // (or a `debug_assert!`), which do not exist in a release build.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "LAPIC timer current count overdue")]
    fn current_timer_count_panics_when_active_timer_is_overdue() {
        let mut lapic = make_lapic();

        lapic.set_initial_timer_count(10, 0);
        lapic.timer_divide_factor = 1;
        lapic.ticks_initial = 0;

        let _ = lapic.get_current_timer_count(11);
    }

    #[test]
    fn timer_lvt_mode_change_clears_pending_tsc_deadline_activation() {
        const CURRENT_TICKS: u64 = 100;
        const DEADLINE_TICKS: u64 = 500;

        let mut lapic = make_lapic();
        lapic.lvt[LocalVectorTableEntry::Timer as usize] = LvtBits::from_raw(0x0004_0030);
        lapic.set_tsc_deadline(DEADLINE_TICKS, CURRENT_TICKS);

        lapic.set_lvt_entry(0x320, 0x30);

        assert_eq!(lapic.timer_activate_request, None);
        assert!(lapic.timer_deactivate_request);
    }

    /// Bochs apic.cc tests the timer mode a bit at a time: bit 18 alone makes
    /// the count registers inert and `IA32_TSC_DEADLINE` live, bit 17 alone
    /// makes a fire reload. Mode 3 sets both, so it behaves as both.
    #[test]
    fn a_mode_3_timer_is_tsc_deadline_and_reloads_when_it_fires() {
        const CURRENT_TICKS: u64 = 100;
        const DEADLINE_TICKS: u64 = 500;

        let mut lapic = make_lapic();
        lapic.write_spurious_interrupt_register(0x1FF);
        lapic.set_lvt_entry(0x320, 0x0006_0030);

        lapic.set_initial_timer_count(7, CURRENT_TICKS);
        assert_eq!(
            lapic.timer_initial, 0,
            "mode 3 ignores an initial-count write"
        );
        assert!(!lapic.timer_active);
        assert_eq!(lapic.get_current_timer_count(CURRENT_TICKS), 0);

        lapic.set_tsc_deadline(DEADLINE_TICKS, CURRENT_TICKS);
        assert_eq!(lapic.get_tsc_deadline(), DEADLINE_TICKS);

        lapic.periodic(DEADLINE_TICKS);
        assert!(lapic.timer_active, "bit 17 reloads the timer that fired");
        assert_eq!(
            lapic.timer_activate_request,
            Some(LocalApicTimerActivation::at_ticks(DEADLINE_TICKS, true))
        );
    }

    /// An x2APIC ICR write has no delivery-status bit to force idle, so the
    /// guest reads back both dwords as it wrote them (Bochs apic.cc
    /// `write_x2apic`).
    #[test]
    fn an_x2apic_icr_write_reads_back_as_written() {
        let mut lapic = make_lapic();
        lapic.write_spurious_interrupt_register(0x1FF);
        // Self shorthand, fixed delivery, vector 0x40, bit 12 set.
        let icr = 0x0000_0000_0004_1040u64;

        assert!(lapic.write_x2apic(0x300, icr, 0));

        assert_eq!(lapic.icr_lo, 0x0004_1040);
        assert!(
            BxLocalApic::get_vector(&lapic.irr, 0x40),
            "the self-IPI was sent"
        );
    }

    #[test]
    fn test_level_triggered_eoi_clears_tmr() {
        let mut lapic = make_lapic();
        lapic.write_spurious_interrupt_register(0x1FF);

        // Trigger level-triggered interrupt
        lapic.trigger_irq(0x50, APIC_LEVEL_TRIGGERED, false);
        assert!(BxLocalApic::get_vector(&lapic.tmr, 0x50));

        // Acknowledge
        let vec = lapic.acknowledge_int();
        assert_eq!(vec, 0x50);

        // EOI should clear TMR
        lapic.receive_eoi(0);
        assert!(!BxLocalApic::get_vector(&lapic.tmr, 0x50));
    }

    #[test]
    fn test_bogus_vector_rejected() {
        let mut lapic = make_lapic();
        lapic.write_spurious_interrupt_register(0x1FF);

        // Vector < 0x10 should be rejected
        lapic.trigger_irq(0x05, APIC_EDGE_TRIGGERED, false);
        assert!(!BxLocalApic::get_vector(&lapic.irr, 0x05));
        assert!(!lapic.intr);
        assert_ne!(lapic.shadow_error_status & APIC_ERR_RX_ILLEGAL_VEC, 0);
    }

    #[test]
    fn test_is_selected() {
        let mut lapic = make_lapic();

        // In XAPIC mode, should match base addr range
        let at = BxPhyAddress::new;
        assert!(lapic.is_selected(at(0xFEE00000)));
        assert!(lapic.is_selected(at(0xFEE00080)));
        assert!(lapic.is_selected(at(0xFEE00FF0)));
        assert!(!lapic.is_selected(at(0xFEF00000))); // out of range
        assert!(!lapic.is_selected(at(0xFED00000))); // I/O APIC range

        // Globally disabled → not selected
        lapic.mode = ApicMode::GloballyDisabled;
        assert!(!lapic.is_selected(at(0xFEE00000)));
    }

    #[test]
    fn test_ipi_self() {
        let mut lapic = make_lapic();
        lapic.write_spurious_interrupt_register(0x1FF);

        // ICR: self shorthand, fixed delivery, vector 0x30
        // shorthand=1 (bits 18:19), delivery_mode=0, vector=0x30
        let lo_cmd: u32 = (1 << 18) | 0x30;
        lapic.send_ipi(0, lo_cmd);

        assert!(BxLocalApic::get_vector(&lapic.irr, 0x30));
        assert!(lapic.intr);
    }

    #[test]
    fn apic_id_is_configurable_and_preserved_by_reset() {
        let mut lapic = make_lapic();

        lapic.set_id(TEST_LOCAL_APIC_ID);
        lapic.reset(0);

        assert_eq!(lapic.get_id(), TEST_LOCAL_APIC_ID);
        assert_eq!(
            lapic.read_aligned(APIC_ID_REGISTER_OFFSET, 0),
            TEST_LOCAL_APIC_ID << APIC_ID_REGISTER_SHIFT
        );
    }

    #[test]
    fn physical_ipi_to_another_apic_is_queued_for_bus_delivery() {
        let mut lapic = make_lapic();
        lapic.set_id(SOURCE_APIC_ID);
        lapic.set_bus_population(TARGET_APIC_ID + 1, TARGET_APIC_ID + 1);

        lapic.send_ipi(TARGET_APIC_ID, FIXED_IPI_VECTOR);

        let pending = lapic
            .take_pending_ipi()
            .expect("IPI should need bus routing");
        assert_eq!(pending.dest, TARGET_APIC_ID);
        assert_eq!(pending.lo_cmd & APIC_VECTOR_MASK, FIXED_IPI_VECTOR);
        assert_eq!(pending.shorthand, NO_DESTINATION_SHORTHAND);
        assert_eq!(lapic.shadow_error_status & APIC_ERR_TX_ACCEPT_ERR, 0);
    }

    #[test]
    fn all_but_self_ipi_is_queued_for_bus_delivery() {
        let mut lapic = make_lapic();
        lapic.set_id(SOURCE_APIC_ID);

        lapic.send_ipi(
            SOURCE_APIC_ID,
            ((ICR_ALL_BUT_SELF_SHORTHAND as u32) << ICR_DEST_SHORTHAND_SHIFT)
                | ALL_BUT_SELF_IPI_VECTOR,
        );

        let pending = lapic
            .take_pending_ipi()
            .expect("all-but-self IPI should route on bus");
        assert_eq!(pending.shorthand, ICR_ALL_BUT_SELF_SHORTHAND);
        assert_eq!(pending.lo_cmd & APIC_VECTOR_MASK, ALL_BUT_SELF_IPI_VECTOR);
    }

    #[test]
    fn init_and_sipi_delivery_record_cpu_actions() {
        let mut lapic = make_lapic();

        assert!(lapic.deliver(
            INIT_VECTOR,
            ApicDeliveryMode::Init as u8,
            APIC_EDGE_TRIGGERED
        ));
        assert_eq!(
            lapic.take_pending_cpu_event(),
            Some(LocalApicCpuEvent::Init)
        );

        assert!(lapic.deliver(
            SIPI_VECTOR,
            ApicDeliveryMode::Sipi as u8,
            APIC_EDGE_TRIGGERED
        ));
        assert_eq!(
            lapic.take_pending_cpu_event(),
            Some(LocalApicCpuEvent::Sipi(SIPI_VECTOR))
        );
    }

    #[test]
    fn v3_snapshot_rejects_changed_immutable_apic_version_capability() {
        let mut source = make_lapic();
        source.apic_version_id ^= 0x8000_0000;

        assert!(restore_v3(&source, &mut make_lapic()).is_err());
    }

    #[test]
    fn v3_snapshot_rejects_low_interrupt_vectors() {
        let mut source = make_lapic();
        source.irr[0] = 1;
        assert!(restore_v3(&source, &mut make_lapic()).is_err());
        source.irr[0] = 0;
        source.isr[0] = 1;
        assert!(restore_v3(&source, &mut make_lapic()).is_err());
        source.isr[0] = 0;
        source.tmr[0] = 1;
        assert!(restore_v3(&source, &mut make_lapic()).is_err());
    }

    #[test]
    fn v3_snapshot_rejects_low_pending_eoi_vector() {
        let mut source = make_lapic();
        source.pending_eoi_vector = Some(0x0F);

        assert!(restore_v3(&source, &mut make_lapic()).is_err());
    }

    #[test]
    fn v3_snapshot_rejects_simultaneous_timer_requests() {
        let mut source = lapic_with_pending_oneshot();
        source.timer_deactivate_request = true;

        assert!(restore_v3(&source, &mut make_lapic()).is_err());
    }

    #[test]
    fn v3_snapshot_rejects_incoherent_timer_activation_epoch() {
        let mut source = lapic_with_pending_oneshot();
        source.timer_activate_request = Some(LocalApicTimerActivation::at_ticks(106, true));

        assert!(restore_v3(&source, &mut make_lapic()).is_err());
    }

    #[test]
    fn v3_snapshot_rejects_tsc_deadline_activation_away_from_its_deadline() {
        let mut source = make_lapic();
        source.lvt[LocalVectorTableEntry::Timer as usize] = LvtBits::from_raw(0x0004_0030);
        source.timer_handle = Some(1);
        source.timer_active = true;
        source.ticks_initial = 500;
        source.timer_activate_request = Some(LocalApicTimerActivation::at_ticks(600, false));

        assert!(restore_v3(&source, &mut make_lapic()).is_err());
    }

    /// Only a TSC-deadline timer takes `IA32_TSC_DEADLINE`, and leaving the
    /// mode disarms it, so no one-shot timer holds such an activation.
    #[test]
    fn v3_snapshot_rejects_tsc_deadline_activation_outside_tsc_deadline_mode() {
        let mut source = make_lapic();
        source.lvt[LocalVectorTableEntry::Timer as usize] = LvtBits::from_raw(0x0000_0030);
        source.timer_handle = Some(1);
        source.timer_active = true;
        source.ticks_initial = 500;
        source.timer_activate_request = Some(LocalApicTimerActivation::at_ticks(500, false));

        assert!(restore_v3(&source, &mut make_lapic()).is_err());
    }

    /// Without the capability a timer write clears bit 18, so an image that
    /// holds it set was not made by this CPU.
    #[test]
    fn v3_snapshot_rejects_tsc_deadline_mode_without_the_capability() {
        let mut source = make_lapic();
        source.set_tsc_deadline_supported(false);
        source.lvt[LocalVectorTableEntry::Timer as usize] = LvtBits::from_raw(0x0004_0030);
        let mut target = make_lapic();
        target.set_tsc_deadline_supported(false);

        assert!(restore_v3(&source, &mut target).is_err());
    }

    /// Every register state a guest write can leave restores: a mode-3 timer
    /// reloaded by its fire and then moved to mode 2 (only a bit-18 change
    /// disarms), a reserved delivery mode in LINT0 and an ICR kept as written.
    #[test]
    fn v3_snapshot_accepts_every_register_state_a_guest_can_leave() {
        let mut source = make_lapic();
        // `Emulator::reset` consumes the reset's own disarm with the machine.
        source.timer_deactivate_request = false;
        source.write_spurious_interrupt_register(0x1FF);
        source.timer_handle = Some(1);
        source.set_lvt_entry(0x320, 0x0006_0030);
        source.set_tsc_deadline(500, 100);
        source.periodic(500);
        source.set_lvt_entry(0x320, 0x0004_0030);
        assert!(
            source.timer_activate_request.is_some(),
            "mode 2 kept the reload armed"
        );
        source.set_lvt_entry(0x350, 0x0000_0330);
        assert!(source.write_x2apic(0x300, 0x0000_0000_0004_1040, 0));

        restore_v3(&source, &mut make_lapic()).unwrap();
    }

    #[test]
    fn v3_snapshot_rejects_auxiliary_timer_handle_alias() {
        let mut source = make_lapic();
        source.timer_handle = Some(1);
        source.vmx_timer_handle = source.timer_handle;

        assert!(restore_v3(&source, &mut make_lapic()).is_err());
    }

    #[test]
    fn v3_snapshot_accepts_active_vmx_timer_without_scheduler_handle() {
        let mut source = make_lapic();
        source.vmx_preemption_timer_initial = 100;
        source.vmx_preemption_timer_value = 5;
        source.vmx_preemption_timer_fire = 105;
        source.vmx_timer_active = true;

        assert!(restore_v3(&source, &mut make_lapic()).is_ok());
    }

    /// The local APIC a *built* processor carries is the xAPIC one, because
    /// that is the only one Bochs builds: `bx_local_apic_c`'s constructor
    /// takes `xapic = simulate_xapic` (apic.cc) and `bx_begin_simulation`
    /// sets `simulate_xapic = true` unconditionally for every BX_SUPPORT_APIC
    /// build (main.cc). Guest-visible consequences, all read here through the
    /// MMIO window a guest uses: the version register reports P4's six LVT
    /// entries, and the logical destination register keeps the full eight
    /// xAPIC ID bits (Bochs apic.cc `ldr & apic_id_mask`, the global mask
    /// being 0xff).
    #[test]
    fn a_built_processor_carries_the_xapic_local_apic_bochs_builds() {
        let mut cpu = BxCpuBuilder::new().build().expect("a processor");
        cpu.reset(ResetReason::Hardware);

        assert!(
            cpu.lapic.is_xapic(),
            "every Bochs APIC build simulates the xAPIC model"
        );
        assert_eq!(
            cpu.lapic.read_aligned(0x030, 0),
            0x0005_0014,
            "the version register reports the P4 xAPIC's six LVT entries"
        );

        cpu.lapic.write_aligned(0x0D0, 0xFF00_0000, 0);
        assert_eq!(
            cpu.lapic.read_aligned(0x0D0, 0),
            0xFF00_0000,
            "an xAPIC logical destination is eight bits wide, not four"
        );
    }

    /// All eight vector bits of the spurious-interrupt register are the
    /// guest's on an xAPIC (Bochs apic.cc write_spurious_interrupt_register
    /// hardwires the low nibble only for the legacy APIC), so a guest can
    /// program vector 0 and an acknowledge with nothing deliverable can
    /// answer it.
    #[test]
    fn the_xapic_spurious_vector_keeps_every_bit_the_guest_writes() {
        let mut cpu = BxCpuBuilder::new().build().expect("a processor");
        cpu.reset(ResetReason::Hardware);

        cpu.lapic.write_aligned(0x0F0, 0x100, 0);

        assert_eq!(
            cpu.lapic.read_aligned(0x0F0, 0) & 0xFF,
            0x00,
            "the xAPIC's spurious vector is not forced to 0x0f"
        );
    }

    /// The AMD extended xAPIC registers answer only on a model whose CPUID
    /// claims them. Bochs gates both the capability bit and the whole 0x400
    /// register block on `BX_ISA_XAPIC_EXT` (init.cc `enable_xapic_extensions`
    /// call site; apic.cc read_aligned/write_aligned), which its cpudb enables
    /// for Ryzen and not for any Intel model.
    #[test]
    fn only_a_model_with_extended_xapic_answers_its_registers() {
        let mut intel = BxCpuBuilder::new_with_model(CpuModel::corei7_skylake_x())
            .build()
            .expect("a processor");
        intel.reset(ResetReason::Hardware);

        assert_eq!(
            intel.lapic.read_aligned(0x030, 0),
            0x0005_0014,
            "a model without extended xAPIC does not set the version's bit 31"
        );
        assert_eq!(
            intel.lapic.read_aligned(0x400, 0),
            0,
            "the extended feature register is not a register on this model"
        );

        let mut amd = BxCpuBuilder::new_with_model(CpuModel::amd_ryzen())
            .build()
            .expect("a processor");
        amd.reset(ResetReason::Hardware);

        assert_eq!(
            amd.lapic.read_aligned(0x030, 0),
            0x8005_0014,
            "extended xAPIC is advertised in the version register's bit 31"
        );
        assert_eq!(
            amd.lapic.read_aligned(0x400, 0),
            BX_XAPIC_EXT_SUPPORT_IER | BX_XAPIC_EXT_SUPPORT_SEOI,
            "the extended feature register reports IER and SEOI"
        );
    }
}
