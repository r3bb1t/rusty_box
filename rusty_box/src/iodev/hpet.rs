//! High Precision Event Timer.
//!
//! Port of Bochs iodev/hpet.cc / hpet.h (itself derived from QEMU). The
//! guest-visible model is byte-for-byte Bochs: a 3-timer HPET at physical
//! 0xFED00000 with a 10 ns main counter, legacy-replacement routing, level
//! and edge interrupt modes, FSB (MSI-style) delivery, and the 0x8086
//! vendor id the rombios32 ACPI builder probes for.
//!
//! Structural difference from Bochs (documented, behavior-preserving):
//! Bochs mutates `bx_pc_system` and the PIC synchronously from inside the
//! MMIO handlers. rusty_box memory handlers run inside a CPU batch where
//! neither is borrowable, so every side effect is queued in `HpetPending`
//! with deadlines pre-anchored to the access instant (`now_ticks`), and the
//! emulator drains the queue at the scheduler boundary the access requests.
//! Fired timers are serviced in emulator context and drain immediately, so
//! all guest-visible times and IRQ edges match Bochs exactly.
//! An activated QEMU checkpoint uses the QEMU virtual clock and comparator
//! scheduling rules.

use rusty_box_core::time::{ClockHz, VmClock, VmInstant};

use crate::config::BxPhyAddress;
#[cfg(feature = "std")]
use crate::snapshot::{SnapError, SnapRead, SnapResult, SnapWrite, checked_snapshot_len_add};

/// Bochs hpet.cc `HPET_BASE`.
pub(crate) const HPET_BASE: BxPhyAddress = BxPhyAddress::new(0xFED0_0000);
/// Bochs hpet.cc `HPET_LEN`.
pub(crate) const HPET_LEN: u64 = 0x400;
/// Bochs hpet.h `HPET_MIN_TIMERS` — the number of timers Bochs instantiates.
pub(crate) const HPET_NUM_TIMERS: usize = 3;

/// Bochs hpet.cc `HPET_CLK_PERIOD` (nanoseconds per HPET tick).
pub(crate) const HPET_CLK_PERIOD: u64 = 10;
/// Bochs hpet.cc `FS_PER_NS`.
const FS_PER_NS: u64 = 1_000_000;
/// Bochs hpet.cc `HPET_ROUTING_CAP`.
const HPET_ROUTING_CAP: u64 = 0xFFFFFF;
/// Bochs hpet.cc `RTC_ISA_IRQ`.
const RTC_ISA_IRQ: u8 = 8;
/// Bochs hpet.cc clamp bounds for computed fire deltas (HPET ticks).
const HPET_MAX_ALLOWED_PERIOD: u64 = 0x0400_0000_0000_0000;
const HPET_MIN_ALLOWED_PERIOD: u64 = 1;

// Bochs hpet.h register offsets.
const HPET_ID: u16 = 0x000;
const HPET_PERIOD: u16 = 0x004;
const HPET_CFG: u16 = 0x010;
const HPET_STATUS: u16 = 0x020;
const HPET_COUNTER: u16 = 0x0F0;
const HPET_TN_CFG: u16 = 0x000;
const HPET_TN_CMP: u16 = 0x008;
const HPET_TN_ROUTE: u16 = 0x010;
const HPET_ID_HI: u16 = HPET_ID + 4;
const HPET_CFG_HI: u16 = HPET_CFG + 4;
const HPET_STATUS_HI: u16 = HPET_STATUS + 4;
const HPET_COUNTER_HI: u16 = HPET_COUNTER + 4;
const HPET_TN_CFG_HI: u16 = HPET_TN_CFG + 4;
const HPET_TN_CMP_HI: u16 = HPET_TN_CMP + 4;
const HPET_TN_ROUTE_HI: u16 = HPET_TN_ROUTE + 4;

// Bochs hpet.h configuration bits.
const HPET_CFG_ENABLE: u64 = 0x001;
const HPET_CFG_LEGACY: u64 = 0x002;
pub(crate) const HPET_CFG_WRITE_MASK: u64 = 0x3;
const HPET_TN_TYPE_LEVEL: u64 = 0x002;
pub(crate) const HPET_TN_ENABLE: u64 = 0x004;
pub(crate) const HPET_TN_PERIODIC: u64 = 0x008;
const HPET_TN_PERIODIC_CAP: u64 = 0x010;
const HPET_TN_SIZE_CAP: u64 = 0x020;
const HPET_TN_SETVAL: u64 = 0x040;
pub(crate) const HPET_TN_32BIT: u64 = 0x100;
pub(crate) const HPET_TN_INT_ROUTE_MASK: u64 = 0x3E00;
pub(crate) const HPET_TN_FSB_ENABLE: u64 = 0x4000;
const HPET_TN_CFG_WRITE_MASK: u64 = 0x7F4E;
pub(crate) const HPET_TN_INT_ROUTE_SHIFT: u64 = 9;

/// Queue capacities for side effects accumulated between drains. A single
/// register write produces at most a handful of entries; the bound covers a
/// full batch of back-to-back MMIO writes. Overflow is logged and dropped —
/// see `HpetPending::push_irq`.
const PENDING_IRQ_CAPACITY: usize = 32;
const PENDING_FSB_CAPACITY: usize = 8;

/// Bochs hpet.h `HPETTimer`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HpetTimer {
    pub(crate) config: u64,
    pub(crate) cmp: u64,
    pub(crate) fsb: u64,
    pub(crate) period: u64,
    pub(crate) last_checked: u64,
    #[cfg(feature = "qemu-state")]
    qemu: QemuHpetTimer,
}

impl HpetTimer {
    const fn new() -> Self {
        Self {
            config: 0,
            cmp: 0,
            fsb: 0,
            period: 0,
            last_checked: 0,
            #[cfg(feature = "qemu-state")]
            qemu: QemuHpetTimer::EMPTY,
        }
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn qemu_migration_progress(&self) -> (bool, Option<u64>) {
        (self.qemu.waiting_for_wrap, self.qemu.deadline_ns)
    }
}

/// One deferred pc-system timer operation for an HPET comparator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HpetTimerOp {
    /// Activate one-shot at this absolute pc-system tick deadline
    /// (pre-anchored at the MMIO access instant — Bochs
    /// `activate_timer_nsec` called synchronously).
    ArmAtTicks(u64),
    /// Bochs `deactivate_timer`.
    Deactivate,
}

/// Side effects queued by MMIO handlers for the emulator to apply.
#[derive(Debug)]
pub(crate) struct HpetPending {
    pub(crate) irq_ops: [(u8, bool); PENDING_IRQ_CAPACITY],
    pub(crate) irq_op_count: usize,
    pub(crate) fsb_writes: [(BxPhyAddress, u32); PENDING_FSB_CAPACITY],
    pub(crate) fsb_write_count: usize,
    pub(crate) timer_ops: [Option<HpetTimerOp>; HPET_NUM_TIMERS],
    /// Bochs `DEV_pit_enable_irq` / `DEV_cmos_enable_irq` calls (last wins).
    pub(crate) pit_irq_gate: Option<bool>,
    pub(crate) cmos_irq_gate: Option<bool>,
}

impl HpetPending {
    const fn new() -> Self {
        Self {
            irq_ops: [(0, false); PENDING_IRQ_CAPACITY],
            irq_op_count: 0,
            fsb_writes: [(BxPhyAddress::new(0), 0); PENDING_FSB_CAPACITY],
            fsb_write_count: 0,
            timer_ops: [None; HPET_NUM_TIMERS],
            pit_irq_gate: None,
            cmos_irq_gate: None,
        }
    }

    fn is_empty(&self) -> bool {
        self.irq_op_count == 0
            && self.fsb_write_count == 0
            && self.timer_ops.iter().all(Option::is_none)
            && self.pit_irq_gate.is_none()
            && self.cmos_irq_gate.is_none()
    }
}

/// Bochs `bx_hpet_c`.
#[derive(Debug)]
pub struct BxHpetC {
    #[cfg(feature = "qemu-state")]
    schedule: HpetSchedule,
    pub(crate) capability: u64,
    pub(crate) config: u64,
    pub(crate) isr: u64,
    pub(crate) hpet_counter: u64,
    pub(crate) hpet_reference_value: u64,
    /// Reference epoch in NANOSECONDS (Bochs `hpet_reference_time`).
    pub(crate) hpet_reference_time: u64,
    pub(crate) timers: [HpetTimer; HPET_NUM_TIMERS],
    /// PC-system one-shot handles, one per comparator (Bochs `timer_id`).
    pub(crate) timer_handles: [Option<usize>; HPET_NUM_TIMERS],
    /// Emulated time at the current access — stamped by the CPU MMIO slow
    /// path or by the emulator before servicing a fire. Bochs reads
    /// `bx_pc_system.time_nsec()` directly; this carries the identical clock
    /// into handler context, rate included, so the nanosecond conversions
    /// below are the clock's own and not this device's arithmetic.
    clock: VmClock,
    pending: HpetPending,
}

#[cfg(feature = "qemu-state")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HpetSchedule {
    Native,
    Qemu11_2(QemuHpetClock),
}

#[cfg(feature = "qemu-state")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QemuHpetClock {
    source_ns: u64,
    native: VmClock,
    offset: u64,
}

#[cfg(feature = "qemu-state")]
impl QemuHpetClock {
    fn now(self, clock: VmClock) -> u64 {
        let elapsed = clock.now().since(self.native.now());
        self.source_ns.saturating_add(
            self.native
                .rate()
                .nanos_at(VmInstant::from_ticks(elapsed.ticks())),
        )
    }

    fn native_tick(self, source_ns: u64) -> Option<u64> {
        let nanos = u128::from(source_ns.saturating_sub(self.source_ns));
        let ticks = (nanos * u128::from(self.native.rate().get())).div_ceil(1_000_000_000);
        self.native
            .now()
            .ticks()
            .checked_add(u64::try_from(ticks).ok()?)
    }
}

#[cfg(feature = "qemu-state")]
#[derive(Debug, Clone, Copy)]
struct QemuHpetTimer {
    compare: u64,
    last_ns: u64,
    waiting_for_wrap: bool,
    deadline_ns: Option<u64>,
}

#[cfg(feature = "qemu-state")]
impl QemuHpetTimer {
    const EMPTY: Self = Self {
        compare: 0,
        last_ns: 0,
        waiting_for_wrap: false,
        deadline_ns: None,
    };
}

impl Default for BxHpetC {
    fn default() -> Self {
        Self::new()
    }
}

impl BxHpetC {
    pub fn new() -> Self {
        // Bochs hpet.cc init(): 3 timers, vendor 0x8086, revision 1,
        // 64-bit counter, legacy-replacement capable, 10 ns period.
        let mut capability: u64 = 0x8086_A001 | (((HPET_NUM_TIMERS as u64) - 1) << 8);
        capability |= (HPET_CLK_PERIOD * FS_PER_NS) << 32;
        Self {
            #[cfg(feature = "qemu-state")]
            schedule: HpetSchedule::Native,
            capability,
            config: 0,
            isr: 0,
            hpet_counter: 0,
            hpet_reference_value: 0,
            hpet_reference_time: 0,
            timers: [HpetTimer::new(); HPET_NUM_TIMERS],
            timer_handles: [None; HPET_NUM_TIMERS],
            clock: VmClock::new(VmInstant::from_ticks(0), ClockHz::BOCHS_DEFAULT),
            pending: HpetPending::new(),
        }
    }

    /// Bochs hpet.cc reset(): every comparator is stopped and re-armed to
    /// capability defaults, the main counter clears, and the PIT/RTC output
    /// pins are re-enabled.
    pub fn reset(&mut self) {
        let qemu = self.qemu_mode();
        for index in 0..HPET_NUM_TIMERS {
            self.hpet_del_timer(index);
            let timer = &mut self.timers[index];
            timer.cmp = u64::MAX;
            if qemu {
                timer.period = 0;
                // Firmware can read back the i440FX routing capabilities
                // after reset, including the saved FSB capability bit.
                timer.config &= !HPET_TN_CFG_WRITE_MASK;
                #[cfg(feature = "qemu-state")]
                {
                    timer.qemu.waiting_for_wrap = false;
                }
            } else {
                timer.period = u64::MAX;
                timer.config = HPET_TN_PERIODIC_CAP | HPET_TN_SIZE_CAP | (HPET_ROUTING_CAP << 32);
            }
            timer.last_checked = 0;
        }
        self.hpet_counter = 0;
        self.hpet_reference_value = 0;
        self.hpet_reference_time = 0;
        #[cfg(feature = "qemu-state")]
        if let HpetSchedule::Qemu11_2(clock) = &mut self.schedule {
            clock.offset = 0;
        }
        self.config = 0;
        self.isr = 0;
        // Bochs: DEV_pit_enable_irq(1); DEV_cmos_enable_irq(1);
        self.pending.pit_irq_gate = Some(true);
        self.pending.cmos_irq_gate = Some(true);
    }

    /// Stamp the emulated-time cursor for the next handler call.
    pub(crate) fn set_now(&mut self, clock: VmClock) {
        #[cfg(feature = "qemu-state")]
        if !self.enabled() {
            if let HpetSchedule::Qemu11_2(qemu) = &mut self.schedule {
                if qemu.native.rate() != clock.rate() {
                    qemu.source_ns = qemu.now(self.clock);
                    qemu.native = VmClock::new(self.clock.now(), clock.rate());
                }
            }
        }
        self.clock = clock;
    }

    /// Whether queued side effects await an emulator drain.
    pub(crate) fn has_pending_work(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Hand the queued side effects to the emulator and clear the queue.
    pub(crate) fn take_pending(&mut self) -> HpetPending {
        core::mem::replace(&mut self.pending, HpetPending::new())
    }

    // ── Bochs hpet.cc static helpers ─────────────────────────────────────

    /// Bochs `hpet_time_between` — start not later than end; wrap-aware.
    fn time_between(start: u64, end: u64, value: u64) -> bool {
        if start <= end {
            (start <= value) && (value <= end)
        } else {
            (start <= value) || (value <= end)
        }
    }

    /// Bochs `hpet_cmp32_to_cmp64`: earliest 64-bit tick after `reference`
    /// with the same low 32 bits as `value`.
    fn cmp32_to_cmp64(reference: u64, value: u32) -> u64 {
        if (reference as u32) <= value {
            (reference & 0xFFFF_FFFF_0000_0000) | u64::from(value)
        } else {
            (reference.wrapping_add(0x1_0000_0000) & 0xFFFF_FFFF_0000_0000) | u64::from(value)
        }
    }

    fn ticks_to_ns(value: u64) -> u64 {
        value.wrapping_mul(HPET_CLK_PERIOD)
    }

    fn ns_to_ticks(value: u64) -> u64 {
        value / HPET_CLK_PERIOD
    }

    /// Bochs `hpet_fixup_reg`.
    fn fixup_reg(new: u64, old: u64, mask: u64) -> u64 {
        (new & mask) | (old & !mask)
    }

    fn activating_bit(old: u64, new: u64, mask: u64) -> bool {
        (old & mask) == 0 && (new & mask) != 0
    }

    fn deactivating_bit(old: u64, new: u64, mask: u64) -> bool {
        (old & mask) != 0 && (new & mask) == 0
    }

    // ── Clock plumbing ───────────────────────────────────────────────────

    /// Emulated nanoseconds at the stamped cursor — the value Bochs reads
    /// from `bx_pc_system.time_nsec()` (pc_system.cc conversion).
    fn time_nsec(&self) -> u64 {
        self.clock.nanos()
    }

    /// Bochs `hpet_get_ticks`.
    fn hpet_get_ticks(&self) -> u64 {
        #[cfg(feature = "qemu-state")]
        if let HpetSchedule::Qemu11_2(clock) = self.schedule {
            return Self::ns_to_ticks(clock.now(self.clock).wrapping_add(clock.offset));
        }
        Self::ns_to_ticks(self.time_nsec().wrapping_sub(self.hpet_reference_time))
            .wrapping_add(self.hpet_reference_value)
    }

    /// Bochs `hpet_calculate_diff` — distance from `current` to the
    /// comparator in HPET ticks, with 32-bit wrap semantics when configured.
    fn calculate_diff(timer: &HpetTimer, current: u64) -> u64 {
        if timer.config & HPET_TN_32BIT != 0 {
            u64::from((timer.cmp as u32).wrapping_sub(current as u32))
        } else {
            timer.cmp.wrapping_sub(current)
        }
    }

    fn in_legacy_mode(&self) -> bool {
        self.config & HPET_CFG_LEGACY != 0
    }

    fn enabled(&self) -> bool {
        self.config & HPET_CFG_ENABLE != 0
    }

    fn timer_int_route(timer: &HpetTimer) -> u8 {
        ((timer.config & HPET_TN_INT_ROUTE_MASK) >> HPET_TN_INT_ROUTE_SHIFT) as u8
    }

    fn timer_fsb_route(timer: &HpetTimer) -> bool {
        timer.config & HPET_TN_FSB_ENABLE != 0
    }

    fn timer_is_periodic(timer: &HpetTimer) -> bool {
        timer.config & HPET_TN_PERIODIC != 0
    }

    fn timer_enabled(timer: &HpetTimer) -> bool {
        timer.config & HPET_TN_ENABLE != 0
    }

    pub(crate) const fn qemu_mode(&self) -> bool {
        #[cfg(feature = "qemu-state")]
        {
            matches!(self.schedule, HpetSchedule::Qemu11_2(_))
        }
        #[cfg(not(feature = "qemu-state"))]
        {
            false
        }
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn use_qemu_11_2_scheduling(&mut self) {
        self.set_qemu_clock(self.clock.nanos(), self.clock, 0);
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn set_qemu_clock(&mut self, source_ns: u64, native: VmClock, offset: u64) {
        self.set_now(native);
        self.schedule = HpetSchedule::Qemu11_2(QemuHpetClock {
            source_ns,
            native,
            offset,
        });
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn set_qemu_comparator_state(
        &mut self,
        index: usize,
        waiting_for_wrap: bool,
        deadline: Option<crate::qemu_state::QemuVirtualClockDeadline>,
    ) {
        let HpetSchedule::Qemu11_2(clock) = self.schedule else {
            return;
        };
        let timer = &mut self.timers[index];
        timer.qemu = QemuHpetTimer {
            compare: Self::qemu_compare(timer, self.hpet_counter),
            last_ns: clock.source_ns.wrapping_sub(1_000_000_000),
            waiting_for_wrap,
            deadline_ns: deadline.map(crate::qemu_state::QemuVirtualClockDeadline::nanoseconds),
        };
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn qemu_migration_counter(&self, current: VmClock) -> Option<(u64, Option<u64>)> {
        let HpetSchedule::Qemu11_2(clock) = self.schedule else {
            return None;
        };
        if self.enabled() {
            let counter = clock.now(current).wrapping_add(clock.offset) / HPET_CLK_PERIOD;
            Some((counter, Some(clock.offset)))
        } else {
            Some((self.hpet_counter, None))
        }
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn qemu_migration_deadline_tick(&self, deadline_ns: u64) -> Option<u64> {
        match self.schedule {
            HpetSchedule::Qemu11_2(clock) => clock.native_tick(deadline_ns),
            HpetSchedule::Native => None,
        }
    }

    #[cfg(feature = "qemu-state")]
    fn qemu_compare(timer: &HpetTimer, current: u64) -> u64 {
        if timer.config & HPET_TN_32BIT == 0 {
            timer.cmp
        } else {
            Self::cmp32_to_cmp64(current, timer.cmp as u32)
        }
    }

    #[cfg(feature = "qemu-state")]
    fn arm_qemu(&mut self, index: usize, counter: u64, clock: QemuHpetClock) {
        let timer = &mut self.timers[index];
        let mut deadline = Self::ticks_to_ns(counter).wrapping_sub(clock.offset);
        if Self::timer_is_periodic(timer) && deadline.wrapping_sub(timer.qemu.last_ns) < 1_000 {
            deadline = timer.qemu.last_ns.wrapping_add(1_000);
        }
        timer.qemu.last_ns = deadline;
        let deadline_ns = (deadline as i64).max(0) as u64;
        timer.qemu.deadline_ns = Some(deadline_ns);
        let deadline = clock.native_tick(deadline_ns).unwrap_or(u64::MAX);
        self.pending.timer_ops[index] = Some(HpetTimerOp::ArmAtTicks(deadline));
    }

    pub(crate) fn routes_irq(&self, line: u8) -> bool {
        self.timers.iter().enumerate().any(|(index, timer)| {
            (index > 1 || !self.in_legacy_mode())
                && !Self::timer_fsb_route(timer)
                && Self::timer_int_route(timer) == line
        })
    }

    // ── Queued side effects ──────────────────────────────────────────────

    fn push_irq(&mut self, route: u8, level: bool) {
        if self.pending.irq_op_count >= PENDING_IRQ_CAPACITY {
            tracing::error!("HPET: pending IRQ queue overflow, dropping edge");
            return;
        }
        self.pending.irq_ops[self.pending.irq_op_count] = (route, level);
        self.pending.irq_op_count += 1;
    }

    fn push_fsb(&mut self, address: BxPhyAddress, value: u32) {
        if self.pending.fsb_write_count >= PENDING_FSB_CAPACITY {
            tracing::error!("HPET: pending FSB queue overflow, dropping message");
            return;
        }
        self.pending.fsb_writes[self.pending.fsb_write_count] = (address, value);
        self.pending.fsb_write_count += 1;
    }

    /// Bochs `update_irq`.
    fn update_irq(&mut self, index: usize, set: bool) {
        let timer = self.timers[index];
        let route = if index <= 1 && self.in_legacy_mode() {
            // Bochs hpet.cc: legacy replacement routes timer 0 to IRQ0/pin2
            // and timer 1 to the RTC IRQ.
            if index == 0 { 0 } else { RTC_ISA_IRQ }
        } else {
            Self::timer_int_route(&timer)
        };
        let mask = 1u64 << index;
        if !set || !self.enabled() {
            if !self.qemu_mode() || !Self::timer_fsb_route(&timer) {
                self.push_irq(route, false);
            }
        } else {
            if timer.config & HPET_TN_TYPE_LEVEL != 0 {
                // Bochs: level timers latch status even with interrupts
                // disabled at the comparator.
                self.isr |= mask;
            }
            if Self::timer_enabled(&timer) {
                if Self::timer_fsb_route(&timer) {
                    self.push_fsb(BxPhyAddress::new(timer.fsb >> 32), timer.fsb as u32);
                } else if timer.config & HPET_TN_TYPE_LEVEL != 0 {
                    self.push_irq(route, true);
                } else {
                    let first_level = self.qemu_mode();
                    self.push_irq(route, first_level);
                    self.push_irq(route, !first_level);
                }
            }
        }
    }

    /// Bochs `hpet_set_timer` — compute the next fire distance and queue the
    /// one-shot activation, pre-anchored at the stamped access instant.
    fn hpet_set_timer(&mut self, index: usize) {
        let cur_tick = self.hpet_get_ticks();
        let timer = self.timers[index];
        #[cfg(feature = "qemu-state")]
        if let HpetSchedule::Qemu11_2(clock) = self.schedule {
            let compare = Self::qemu_compare(&timer, cur_tick);
            let wrap = (cur_tick | u64::from(u32::MAX)).wrapping_add(1);
            let waiting_for_wrap = timer.config & (HPET_TN_PERIODIC | HPET_TN_32BIT)
                == HPET_TN_32BIT
                && compare > wrap;
            self.timers[index].qemu.compare = compare;
            self.timers[index].qemu.waiting_for_wrap = waiting_for_wrap;
            self.arm_qemu(index, if waiting_for_wrap { wrap } else { compare }, clock);
            return;
        }
        let mut diff = Self::calculate_diff(&timer, cur_tick);
        if diff == 0 {
            diff = if timer.config & HPET_TN_32BIT != 0 {
                0x1_0000_0000
            } else {
                HPET_MAX_ALLOWED_PERIOD
            };
        }
        // Bochs: one-shot 32-bit mode also interrupts on counter wrap.
        if !Self::timer_is_periodic(&timer) && (timer.config & HPET_TN_32BIT != 0) {
            let wrap_diff = 0x1_0000_0000u64 - u64::from(cur_tick as u32);
            diff = diff.min(wrap_diff);
        }
        diff = diff.clamp(HPET_MIN_ALLOWED_PERIOD, HPET_MAX_ALLOWED_PERIOD);
        let deadline = self
            .clock
            .after_nanos_floor(Self::ticks_to_ns(diff))
            .ticks();
        self.pending.timer_ops[index] = Some(HpetTimerOp::ArmAtTicks(deadline));
    }

    /// Bochs `hpet_del_timer`.
    fn hpet_del_timer(&mut self, index: usize) {
        self.pending.timer_ops[index] = Some(HpetTimerOp::Deactivate);
        #[cfg(feature = "qemu-state")]
        {
            self.timers[index].qemu.deadline_ns = None;
        }
        // QEMU only lowers a route the comparator has asserted as a level.
        // An idle comparator configured for IRQ0 does not own the PIT wire.
        if !self.qemu_mode() || self.isr & (1 << index) != 0 {
            self.update_irq(index, false);
        }
    }

    /// Bochs `hpet_timer` — the pc-system one-shot for comparator `index`
    /// fired. The caller must stamp `set_now` first and drain afterwards.
    pub(crate) fn timer_fired(&mut self, index: usize) {
        let cur_time = self.time_nsec();
        let cur_tick = self.hpet_get_ticks();
        let timer = self.timers[index];
        #[cfg(feature = "qemu-state")]
        if let HpetSchedule::Qemu11_2(clock) = self.schedule {
            self.timers[index].qemu.deadline_ns = None;
            if Self::timer_is_periodic(&timer) && timer.period != 0 {
                let elapsed = cur_tick.wrapping_sub(timer.qemu.compare);
                let compare = if (elapsed as i64) > 0 {
                    timer
                        .qemu
                        .compare
                        .wrapping_add(elapsed.div_ceil(timer.period).wrapping_mul(timer.period))
                } else {
                    timer.qemu.compare
                };
                self.timers[index].qemu.compare = compare;
                self.timers[index].cmp = if timer.config & HPET_TN_32BIT == 0 {
                    compare
                } else {
                    u64::from(compare as u32)
                };
                self.arm_qemu(index, compare, clock);
            } else if timer.qemu.waiting_for_wrap {
                self.timers[index].qemu.waiting_for_wrap = false;
                self.arm_qemu(index, timer.qemu.compare, clock);
            }
            self.update_irq(index, true);
            return;
        }

        if Self::timer_is_periodic(&timer) {
            if timer.config & HPET_TN_32BIT != 0 {
                let mut cmp64 = Self::cmp32_to_cmp64(timer.last_checked, timer.cmp as u32);
                if Self::time_between(timer.last_checked, cur_tick, cmp64) {
                    self.update_irq(index, true);
                    let period32 = self.timers[index].period as u32;
                    if period32 != 0 {
                        loop {
                            cmp64 = cmp64.wrapping_add(u64::from(period32));
                            if !Self::time_between(self.timers[index].last_checked, cur_tick, cmp64)
                            {
                                break;
                            }
                        }
                        self.timers[index].cmp = u64::from(cmp64 as u32);
                    }
                }
            } else if Self::time_between(timer.last_checked, cur_tick, timer.cmp) {
                self.update_irq(index, true);
                if self.timers[index].period != 0 {
                    loop {
                        self.timers[index].cmp = self.timers[index]
                            .cmp
                            .wrapping_add(self.timers[index].period);
                        if !Self::time_between(
                            self.timers[index].last_checked,
                            cur_tick,
                            self.timers[index].cmp,
                        ) {
                            break;
                        }
                    }
                }
            }
        } else if timer.config & HPET_TN_32BIT != 0 {
            let cmp64 = Self::cmp32_to_cmp64(timer.last_checked, timer.cmp as u32);
            let wrap = Self::cmp32_to_cmp64(timer.last_checked, 0);
            if Self::time_between(timer.last_checked, cur_tick, cmp64)
                || Self::time_between(timer.last_checked, cur_tick, wrap)
            {
                self.update_irq(index, true);
            }
        } else if Self::time_between(timer.last_checked, cur_tick, timer.cmp) {
            self.update_irq(index, true);
        }
        self.hpet_set_timer(index);
        self.timers[index].last_checked = cur_tick;

        // Bochs hpet.cc: fold whole elapsed HPET ticks into the reference
        // pair so the ns remainder keeps accumulating precisely.
        let ticks_passed = Self::ns_to_ticks(cur_time.wrapping_sub(self.hpet_reference_time));
        if ticks_passed != 0 {
            self.hpet_reference_time = self
                .hpet_reference_time
                .wrapping_add(Self::ticks_to_ns(ticks_passed));
            self.hpet_reference_value = self.hpet_reference_value.wrapping_add(ticks_passed);
        }
    }

    // ── MMIO ─────────────────────────────────────────────────────────────

    /// Memory-system dispatch entry (Bochs static `hpet_read`).
    pub(crate) fn mem_read(&mut self, addr: BxPhyAddress, len: u32, data: &mut [u8]) {
        match len {
            4 if addr.get() & 0x3 == 0 => {
                let value = self.read_aligned(addr);
                data[..4].copy_from_slice(&value.to_le_bytes());
            }
            8 if addr.get() & 0x7 == 0 => {
                let low = self.read_aligned(addr);
                let high = self.read_aligned(addr + 4);
                let value = u64::from(low) | (u64::from(high) << 32);
                data[..8].copy_from_slice(&value.to_le_bytes());
            }
            2 => {
                tracing::error!("HPET: unsupported read at {:#x} with len=2", addr);
                data[..2].fill(0);
            }
            1 => {
                tracing::error!("HPET: unsupported read at {:#x} with len=1", addr);
                data[0] = 0;
            }
            _ => {
                tracing::error!("HPET: unaligned read at {:#x} len={}", addr, len);
                data[..len as usize].fill(0);
            }
        }
    }

    /// Memory-system dispatch entry (Bochs static `hpet_write`).
    /// A write whose buffer is shorter than the length it declares is
    /// rejected like every other malformed access here, rather than taken on
    /// trust. `len` is the caller's claim about the access; `data` is what it
    /// actually brought, and only the second can be read.
    pub(crate) fn mem_write(&mut self, addr: BxPhyAddress, len: u32, data: &[u8]) {
        match len {
            4 if addr.get() & 0x3 == 0 => {
                let Some(bytes) = data.first_chunk::<4>() else {
                    tracing::error!(
                        "HPET: 4-byte write at {:#x} carrying only {} bytes",
                        addr,
                        data.len()
                    );
                    return;
                };
                self.write_aligned(addr, u32::from_le_bytes(*bytes), true);
            }
            8 if addr.get() & 0x7 == 0 => {
                let Some(bytes) = data.first_chunk::<8>() else {
                    tracing::error!(
                        "HPET: 8-byte write at {:#x} carrying only {} bytes",
                        addr,
                        data.len()
                    );
                    return;
                };
                // Bochs hpet.cc splits a 64-bit write into its two dwords,
                // arming only on the upper one so a comparator sees the whole
                // value before it re-arms. Reading each dword straight out of
                // the buffer says that plainly, where assembling a u64 and
                // shifting it back apart spends two truncating casts to end
                // up in the same place.
                let low = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                let high = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
                self.write_aligned(addr, low, false);
                self.write_aligned(addr + 4, high, true);
            }
            _ => {
                tracing::error!("HPET: unsupported write at {:#x} len={}", addr, len);
            }
        }
    }

    /// Bochs `read_aligned`.
    pub(crate) fn read_aligned(&self, address: BxPhyAddress) -> u32 {
        let index = (address.get() & 0x3FF) as u16;
        if index < 0x100 {
            match index {
                HPET_ID => self.capability as u32,
                HPET_PERIOD => (self.capability >> 32) as u32,
                HPET_CFG => self.config as u32,
                HPET_CFG_HI => (self.config >> 32) as u32,
                HPET_STATUS => self.isr as u32,
                HPET_STATUS_HI => (self.isr >> 32) as u32,
                HPET_COUNTER => {
                    if self.enabled() {
                        self.hpet_get_ticks() as u32
                    } else {
                        self.hpet_counter as u32
                    }
                }
                HPET_COUNTER_HI => {
                    if self.enabled() {
                        (self.hpet_get_ticks() >> 32) as u32
                    } else {
                        (self.hpet_counter >> 32) as u32
                    }
                }
                _ => {
                    tracing::error!("HPET: read from reserved offset {:#06x}", index);
                    0
                }
            }
        } else {
            let id = ((index - 0x100) / 0x20) as usize;
            if id >= HPET_NUM_TIMERS {
                tracing::error!("HPET: read: timer id out of range");
                return 0;
            }
            let timer = &self.timers[id];
            match index & 0x1F {
                HPET_TN_CFG => timer.config as u32,
                HPET_TN_CFG_HI => (timer.config >> 32) as u32,
                HPET_TN_CMP => timer.cmp as u32,
                HPET_TN_CMP_HI => (timer.cmp >> 32) as u32,
                HPET_TN_ROUTE => timer.fsb as u32,
                HPET_TN_ROUTE_HI => (timer.fsb >> 32) as u32,
                _ => {
                    tracing::error!("HPET: read from reserved offset {:#06x}", index);
                    0
                }
            }
        }
    }

    /// Bochs `write_aligned`.
    pub(crate) fn write_aligned(
        &mut self,
        address: BxPhyAddress,
        value: u32,
        trailing_write: bool,
    ) {
        let index = (address.get() & 0x3FF) as u16;
        let new_val = u64::from(value);
        let old_val = u64::from(self.read_aligned(address));

        if index < 0x100 {
            match index {
                HPET_ID | HPET_ID_HI => {}
                HPET_CFG => {
                    let val = Self::fixup_reg(new_val, old_val, HPET_CFG_WRITE_MASK);
                    self.config = (self.config & 0xFFFF_FFFF_0000_0000) | val;
                    if Self::activating_bit(old_val, new_val, HPET_CFG_ENABLE) {
                        // Enable main counter and interrupt generation.
                        self.hpet_reference_value = self.hpet_counter;
                        self.hpet_reference_time = self.time_nsec();
                        #[cfg(feature = "qemu-state")]
                        if let HpetSchedule::Qemu11_2(clock) = &mut self.schedule {
                            clock.offset = Self::ticks_to_ns(self.hpet_counter)
                                .wrapping_sub(clock.now(self.clock));
                        }
                        for i in 0..HPET_NUM_TIMERS {
                            if Self::timer_enabled(&self.timers[i]) && (self.isr & (1 << i)) != 0 {
                                self.update_irq(i, true);
                            }
                            self.hpet_set_timer(i);
                        }
                    } else if Self::deactivating_bit(old_val, new_val, HPET_CFG_ENABLE) {
                        // Halt main counter and disable interrupt generation.
                        self.hpet_counter = self.hpet_get_ticks();
                        for i in 0..HPET_NUM_TIMERS {
                            self.hpet_del_timer(i);
                        }
                    }
                    // Bochs: i8254 and RTC output pins are disabled in
                    // legacy-replacement mode.
                    if Self::activating_bit(old_val, new_val, HPET_CFG_LEGACY) {
                        tracing::info!("HPET: entering legacy mode");
                        self.pending.pit_irq_gate = Some(false);
                        self.pending.cmos_irq_gate = Some(false);
                    } else if Self::deactivating_bit(old_val, new_val, HPET_CFG_LEGACY) {
                        tracing::info!("HPET: leaving legacy mode");
                        self.pending.pit_irq_gate = Some(true);
                        self.pending.cmos_irq_gate = Some(true);
                    }
                }
                HPET_CFG_HI => {}
                HPET_STATUS => {
                    let val = new_val & self.isr;
                    for i in 0..HPET_NUM_TIMERS {
                        if val & (1 << i) != 0 {
                            self.update_irq(i, false);
                            self.isr &= !(1u64 << i);
                        }
                    }
                }
                HPET_STATUS_HI => {}
                HPET_COUNTER => {
                    if self.enabled() {
                        tracing::error!("HPET: writing counter while enabled!");
                    } else {
                        self.hpet_counter = (self.hpet_counter & 0xFFFF_FFFF_0000_0000) | new_val;
                        for timer in &mut self.timers {
                            timer.last_checked = self.hpet_counter;
                        }
                    }
                }
                HPET_COUNTER_HI => {
                    if self.enabled() {
                        tracing::error!("HPET: writing counter while enabled!");
                    } else {
                        self.hpet_counter = (self.hpet_counter & 0xFFFF_FFFF) | (new_val << 32);
                        for timer in &mut self.timers {
                            timer.last_checked = self.hpet_counter;
                        }
                    }
                }
                _ => {
                    tracing::error!("HPET: write to reserved offset {:#06x}", index);
                }
            }
        } else {
            let id = ((index - 0x100) / 0x20) as usize;
            if id >= HPET_NUM_TIMERS {
                tracing::error!("HPET: write: timer id out of range");
                return;
            }
            match index & 0x1F {
                HPET_TN_CFG => {
                    let val = Self::fixup_reg(new_val, old_val, HPET_TN_CFG_WRITE_MASK);
                    let qemu = self.qemu_mode();
                    let mask = 1u64 << id;
                    if qemu && Self::deactivating_bit(old_val, val, HPET_TN_TYPE_LEVEL) {
                        // Lower the old route before changing the trigger mode or FSB routing.
                        self.isr &= !mask;
                        if !Self::timer_fsb_route(&self.timers[id]) {
                            self.update_irq(id, false);
                        }
                    }
                    let timer = &mut self.timers[id];
                    timer.config = (timer.config & 0xFFFF_FFFF_0000_0000) | val;
                    if timer.config & HPET_TN_32BIT != 0 {
                        timer.cmp = u64::from(timer.cmp as u32);
                        timer.period = u64::from(timer.period as u32);
                    }
                    if qemu {
                        if Self::activating_bit(old_val, val, HPET_TN_ENABLE)
                            && self.isr & mask != 0
                        {
                            self.update_irq(id, true);
                        }
                    } else {
                        if Self::timer_fsb_route(timer) || timer.config & HPET_TN_TYPE_LEVEL == 0 {
                            self.isr &= !mask;
                        }
                        if Self::timer_enabled(&self.timers[id]) && self.enabled() {
                            self.update_irq(id, self.isr & mask != 0);
                        }
                    }
                    if self.enabled() {
                        self.hpet_set_timer(id);
                    }
                }
                HPET_TN_CFG_HI => {}
                HPET_TN_CMP => {
                    let qemu = self.qemu_mode();
                    let timer = &mut self.timers[id];
                    if !Self::timer_is_periodic(timer) || (timer.config & HPET_TN_SETVAL) != 0 {
                        timer.cmp = (timer.cmp & 0xFFFF_FFFF_0000_0000) | new_val;
                    }
                    if !qemu || Self::timer_is_periodic(timer) {
                        timer.period = (timer.period & 0xFFFF_FFFF_0000_0000) | new_val;
                    }
                    if trailing_write {
                        timer.config &= !HPET_TN_SETVAL;
                    }
                    if self.enabled() {
                        self.hpet_set_timer(id);
                    }
                }
                HPET_TN_CMP_HI => {
                    let qemu = self.qemu_mode();
                    let timer = &mut self.timers[id];
                    if timer.config & HPET_TN_32BIT != 0 {
                        return;
                    }
                    if !Self::timer_is_periodic(timer) || (timer.config & HPET_TN_SETVAL) != 0 {
                        timer.cmp = (timer.cmp & 0xFFFF_FFFF) | (new_val << 32);
                    }
                    if !qemu || Self::timer_is_periodic(timer) {
                        timer.period = (timer.period & 0xFFFF_FFFF) | (new_val << 32);
                    }
                    if trailing_write {
                        timer.config &= !HPET_TN_SETVAL;
                    }
                    if self.enabled() {
                        self.hpet_set_timer(id);
                    }
                }
                HPET_TN_ROUTE => {
                    let timer = &mut self.timers[id];
                    timer.fsb = (timer.fsb & 0xFFFF_FFFF_0000_0000) | new_val;
                }
                HPET_TN_ROUTE_HI => {
                    let timer = &mut self.timers[id];
                    timer.fsb = (new_val << 32) | (timer.fsb & 0xFFFF_FFFF);
                }
                _ => {
                    tracing::error!("HPET: write to reserved offset {:#06x}", index);
                }
            }
        }
    }
}

// ── Snapshot ─────────────────────────────────────────────────────────────

#[cfg(feature = "std")]
const HPET_SNAPSHOT_VERSION: u32 = 1;

#[cfg(feature = "std")]
impl crate::snapshot::SnapshotSection for BxHpetC {
    type Fault = crate::snapshot::PcSnapshotFault;
    type Restored = ();

    const TAG: rusty_box_core::snap::SectionTag =
        rusty_box_core::snap::SectionTag::new(crate::snapshot::SEC_HPET);

    /// Byte length of the HPET snapshot section (fixed layout).
    fn snapshot_len(&self) -> SnapResult<rusty_box_core::snap::SectionLength> {
        let len = (|| -> SnapResult<u64> {
            // Bochs hpet.cc register_state(): config, isr, hpet_counter, plus
            // per-timer {config, cmp, fsb, period}. version u32 + 3 × u64 +
            // HPET_NUM_TIMERS × 4 × u64.
            let mut len = checked_snapshot_len_add(0, 4)?;
            len = checked_snapshot_len_add(len, 3 * 8)?;
            len = checked_snapshot_len_add(len, (HPET_NUM_TIMERS as u64) * 4 * 8)?;
            Ok(len)
        })()?;
        Ok(rusty_box_core::snap::SectionLength::new(len))
    }

    /// Stream the exact field set Bochs `register_state()` serializes:
    /// config, isr, hpet_counter, and per-timer {config, cmp, fsb, period}.
    /// The derived reference/last_checked fields are deliberately NOT saved —
    /// Bochs omits them, so a restore reconstructs the counter from a zero
    /// reference exactly as Bochs does. The comparator pc-system timers are
    /// re-registered by `register_timer_owners`, so their handles are not part
    /// of the format; the pending queue is always empty at a snapshot boundary.
    fn save<W: SnapWrite>(&self, writer: &mut W) -> SnapResult<(), W::Error> {
        debug_assert!(
            !self.has_pending_work(),
            "HPET snapshot taken with side effects still queued"
        );
        writer.write_u32(HPET_SNAPSHOT_VERSION)?;
        writer.write_u64(self.config)?;
        writer.write_u64(self.isr)?;
        writer.write_u64(self.hpet_counter)?;
        for timer in &self.timers {
            writer.write_u64(timer.config)?;
            writer.write_u64(timer.cmp)?;
            writer.write_u64(timer.fsb)?;
            writer.write_u64(timer.period)?;
        }
        Ok(())
    }

    /// Restore the Bochs `register_state()` field set. The pc-system timer
    /// table is restored separately, so this neither re-arms comparators nor
    /// emits IRQ edges. Bochs restores onto a freshly constructed device, so
    /// the omitted reference/last_checked fields start at zero; rusty_box
    /// restores in place, so it zeroes them explicitly to reproduce Bochs's
    /// counter-restore behavior exactly.
    fn restore<R: SnapRead>(&mut self, reader: &mut R) -> SnapResult<(), R::Error> {
        if reader.read_u32()? != HPET_SNAPSHOT_VERSION {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Hpet(
                crate::snapshot::HpetSnapshotFault::UnsupportedHPETSectionVersion,
            )));
        }
        self.config = reader.read_u64()?;
        self.isr = reader.read_u64()?;
        self.hpet_counter = reader.read_u64()?;
        for timer in &mut self.timers {
            timer.config = reader.read_u64()?;
            timer.cmp = reader.read_u64()?;
            timer.fsb = reader.read_u64()?;
            timer.period = reader.read_u64()?;
            // Bochs fresh-construct default (memset): the reference cursor is
            // rebuilt lazily on the next counter read / enable transition.
            timer.last_checked = 0;
        }
        self.hpet_reference_value = 0;
        self.hpet_reference_time = 0;
        // A restore must not leave stale queued work; the reset that precedes
        // it may have enqueued the PIT/RTC re-enable.
        self.pending = HpetPending::new();
        Ok(())
    }
}

/// The HPET register block as a memory-mapped device.
///
/// Bochs hpet.cc reads `bx_pc_system.time_nsec()` inside the handler, so the
/// counter a guest observes is the one live at the access; the context carries
/// that clock.
///
/// One window, so the id is not consulted. The register decode masks with
/// `& 0x3ff` and the window is the 1 KiB block at the fixed, 1 KiB-aligned
/// `HPET_BASE`: the physical address the handlers take, as Bochs's do, is
/// that base plus the offset.
impl rusty_box_devices::api::MmioDevice for BxHpetC {
    #[inline]
    fn mmio_read(
        &mut self,
        _window: rusty_box_devices::api::WindowId,
        at: rusty_box_devices::api::WindowOffset,
        len: u32,
        data: &mut [u8],
        ctx: &mut rusty_box_devices::api::DeviceCtx<'_>,
    ) {
        self.set_now(ctx.clock);
        self.mem_read(HPET_BASE + at.get(), len, data);
    }

    #[inline]
    fn mmio_write(
        &mut self,
        _window: rusty_box_devices::api::WindowId,
        at: rusty_box_devices::api::WindowOffset,
        len: u32,
        data: &[u8],
        ctx: &mut rusty_box_devices::api::DeviceCtx<'_>,
    ) {
        self.set_now(ctx.clock);
        self.mem_write(HPET_BASE + at.get(), len, data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tick reading under this module's IPS — what the HPET is handed now
    /// instead of the two numbers it used to divide for itself.
    fn clock_at(ticks: u64) -> VmClock {
        VmClock::new(VmInstant::from_ticks(ticks), ClockHz::new(IPS).unwrap())
    }
    #[cfg(feature = "std")]
    use crate::snapshot::SnapshotSection;

    const IPS: u64 = 1_000_000_000; // 1 tick per ns keeps conversions exact

    fn enabled_hpet() -> BxHpetC {
        let mut hpet = BxHpetC::new();
        hpet.reset();
        let _ = hpet.take_pending();
        hpet.set_now(clock_at(0));
        hpet.write_aligned(
            HPET_BASE + u64::from(HPET_CFG),
            HPET_CFG_ENABLE as u32,
            true,
        );
        hpet
    }

    #[test]
    fn capability_register_carries_the_bios_probe_vendor_id() {
        let hpet = BxHpetC::new();
        // rombios32.c: hpet_enabled = (readl(ACPI_HPET_ADDRESS) >> 16) == 0x8086.
        assert_eq!(
            hpet.read_aligned(HPET_BASE + u64::from(HPET_ID)) >> 16,
            0x8086
        );
        // Bochs hpet.cc: 3 timers, rev 1, 10 ns (100 MHz) period.
        assert_eq!((hpet.capability >> 8) & 0x1F, (HPET_NUM_TIMERS as u64) - 1);
        assert_eq!(hpet.capability >> 32, HPET_CLK_PERIOD * FS_PER_NS);
    }

    #[cfg(feature = "qemu-state")]
    #[test]
    fn qemu_past_64bit_comparator_fires_once_after_enable() {
        for (trigger, expected_isr, expected_irq) in [
            (0, 0, &[(4, true), (4, false)][..]),
            (HPET_TN_TYPE_LEVEL, 1, &[(4, true)][..]),
        ] {
            let mut hpet = BxHpetC::new();
            hpet.use_qemu_11_2_scheduling();
            hpet.hpet_counter = 2;
            hpet.timers[0].config = trigger | HPET_TN_ENABLE | (4 << HPET_TN_INT_ROUTE_SHIFT);
            hpet.timers[0].cmp = 1;
            hpet.set_now(clock_at(1_000));

            hpet.write_aligned(
                HPET_BASE + u64::from(HPET_CFG),
                HPET_CFG_ENABLE as u32,
                false,
            );
            let pending = hpet.take_pending();
            assert_eq!(pending.timer_ops[0], Some(HpetTimerOp::ArmAtTicks(990)));
            assert_eq!(pending.irq_op_count, 0);
            assert_eq!(hpet.isr, 0);

            // The PC timer queue delivers a past absolute deadline on the next tick.
            hpet.set_now(clock_at(1_001));
            hpet.timer_fired(0);
            let pending = hpet.take_pending();
            assert_eq!(pending.timer_ops[0], None);
            assert_eq!(&pending.irq_ops[..pending.irq_op_count], expected_irq);
            assert_eq!(hpet.isr, expected_isr);
        }
    }

    #[cfg(feature = "qemu-state")]
    #[test]
    fn qemu_counter_restores_the_fractional_tick() {
        let rate = ClockHz::new(1_000_000_000).unwrap();
        let anchor = VmClock::new(VmInstant::from_ticks(500), rate);
        let mut hpet = BxHpetC::new();
        hpet.set_qemu_clock(1_007, anchor, 0u64.wrapping_sub(1_002));
        hpet.config = HPET_CFG_ENABLE;
        hpet.set_now(VmClock::new(VmInstant::from_ticks(504), rate));
        assert_eq!(hpet.hpet_get_ticks(), 0);
        hpet.set_now(VmClock::new(VmInstant::from_ticks(505), rate));
        assert_eq!(hpet.hpet_get_ticks(), 1);
    }

    #[cfg(feature = "qemu-state")]
    #[test]
    fn qemu_32bit_one_shot_rearms_once_after_counter_wrap() {
        let rate = ClockHz::new(1_000_000_000).unwrap();
        let anchor = VmClock::new(VmInstant::ZERO, rate);
        let wrap_deadline = 42_949_671_960;
        let compare_deadline = wrap_deadline + 50;
        let mut hpet = BxHpetC::new();
        hpet.set_qemu_clock(1_000, anchor, 0);
        hpet.config = HPET_CFG_ENABLE;
        hpet.timers[0].config = HPET_TN_32BIT | HPET_TN_ENABLE | (4 << HPET_TN_INT_ROUTE_SHIFT);
        hpet.timers[0].cmp = 5;
        hpet.hpet_set_timer(0);
        assert_eq!(
            hpet.take_pending().timer_ops[0],
            Some(HpetTimerOp::ArmAtTicks(wrap_deadline))
        );

        hpet.set_now(VmClock::new(VmInstant::from_ticks(wrap_deadline), rate));
        hpet.timer_fired(0);
        let pending = hpet.take_pending();
        assert_eq!(
            pending.timer_ops[0],
            Some(HpetTimerOp::ArmAtTicks(compare_deadline))
        );
        assert_eq!(
            &pending.irq_ops[..pending.irq_op_count],
            &[(4, true), (4, false)]
        );

        hpet.set_now(VmClock::new(VmInstant::from_ticks(compare_deadline), rate));
        hpet.timer_fired(0);
        let pending = hpet.take_pending();
        assert_eq!(pending.timer_ops[0], None);
        assert_eq!(
            &pending.irq_ops[..pending.irq_op_count],
            &[(4, true), (4, false)]
        );
    }

    #[cfg(feature = "qemu-state")]
    #[test]
    fn qemu_periodic_comparator_skips_elapsed_periods_and_limits_rearming() {
        let mut hpet = BxHpetC::new();
        hpet.set_qemu_clock(1_000, clock_at(0), 0);
        hpet.config = HPET_CFG_ENABLE;
        hpet.timers[0].config = HPET_TN_PERIODIC | HPET_TN_ENABLE;
        hpet.timers[0].cmp = 130;
        hpet.timers[0].period = 50;
        hpet.hpet_set_timer(0);
        assert_eq!(
            hpet.take_pending().timer_ops[0],
            Some(HpetTimerOp::ArmAtTicks(300))
        );

        hpet.set_now(clock_at(1_450));
        hpet.timer_fired(0);
        assert_eq!(hpet.timers[0].cmp, 280);
        assert_eq!(
            hpet.take_pending().timer_ops[0],
            Some(HpetTimerOp::ArmAtTicks(1_800))
        );

        hpet.set_now(clock_at(1_800));
        hpet.timer_fired(0);
        assert_eq!(hpet.timers[0].cmp, 280);
        assert_eq!(
            hpet.take_pending().timer_ops[0],
            Some(HpetTimerOp::ArmAtTicks(2_800))
        );
    }

    #[cfg(feature = "qemu-state")]
    #[test]
    fn qemu_level_status_survives_global_disable_until_trigger_mode_changes() {
        let mut hpet = enabled_hpet();
        hpet.use_qemu_11_2_scheduling();
        hpet.take_pending();
        hpet.timers[0].config =
            HPET_TN_TYPE_LEVEL | HPET_TN_ENABLE | (4 << HPET_TN_INT_ROUTE_SHIFT);
        hpet.update_irq(0, true);
        let pending = hpet.take_pending();
        assert_eq!(&pending.irq_ops[..pending.irq_op_count], &[(4, true)]);
        assert_eq!(hpet.isr, 1);

        let config = HPET_BASE + u64::from(HPET_CFG);
        hpet.write_aligned(config, 0, true);
        let pending = hpet.take_pending();
        assert_eq!(&pending.irq_ops[..pending.irq_op_count], &[(4, false)]);
        assert_eq!(hpet.isr, 1);
        hpet.write_aligned(config, HPET_CFG_ENABLE as u32, true);
        let pending = hpet.take_pending();
        assert_eq!(&pending.irq_ops[..pending.irq_op_count], &[(4, true)]);

        hpet.write_aligned(
            HPET_BASE + 0x100 + u64::from(HPET_TN_CFG),
            7 << HPET_TN_INT_ROUTE_SHIFT,
            true,
        );
        let pending = hpet.take_pending();
        assert_eq!(&pending.irq_ops[..pending.irq_op_count], &[(4, false)]);
        assert_eq!(hpet.isr, 0);
    }

    #[cfg(feature = "qemu-state")]
    #[test]
    fn qemu_hpet_reset_keeps_the_restored_routing_capabilities() {
        let mut hpet = BxHpetC::new();
        hpet.use_qemu_11_2_scheduling();
        let capability = HPET_TN_PERIODIC_CAP | HPET_TN_SIZE_CAP | (4 << 32);
        let timer = &mut hpet.timers[0];
        timer.config = capability | HPET_TN_ENABLE | HPET_TN_PERIODIC;
        timer.period = 60;
        hpet.reset();
        assert_eq!(hpet.timers[0].config, capability);
        assert_eq!(hpet.timers[0].period, 0);
    }

    #[test]
    fn main_counter_follows_the_stamped_clock_only_while_enabled() {
        let mut hpet = enabled_hpet();
        let _ = hpet.take_pending();

        // 1000 ns at 10 ns per HPET tick = 100 counter ticks.
        hpet.set_now(clock_at(1_000));
        assert_eq!(hpet.read_aligned(HPET_BASE + u64::from(HPET_COUNTER)), 100);

        // Disabling latches the counter; time passing no longer moves it.
        hpet.write_aligned(HPET_BASE + u64::from(HPET_CFG), 0, true);
        hpet.set_now(clock_at(5_000));
        assert_eq!(hpet.read_aligned(HPET_BASE + u64::from(HPET_COUNTER)), 100);
    }

    #[test]
    fn oneshot_comparator_queues_an_exactly_anchored_deadline() {
        let mut hpet = enabled_hpet();
        let _ = hpet.take_pending();
        hpet.set_now(clock_at(1_000));

        // Timer 0: edge, enabled, 32-bit, comparator 150 HPET ticks. The
        // 32-bit CFG write truncates the ~0 reset comparator to 0 so the
        // subsequent low-dword write fully programs it (Bochs write_aligned).
        let t0 = HPET_BASE + 0x100;
        hpet.write_aligned(
            t0 + u64::from(HPET_TN_CFG),
            (HPET_TN_ENABLE | HPET_TN_32BIT) as u32,
            true,
        );
        hpet.write_aligned(t0 + u64::from(HPET_TN_CMP), 150, true);

        let pending = hpet.take_pending();
        // Counter is at 100; 50 HPET ticks away = 500 ns after now (1000).
        assert_eq!(
            pending.timer_ops[0],
            Some(HpetTimerOp::ArmAtTicks(1_500)),
            "deadline must be anchored at the write instant"
        );

        // The fire at that instant raises the routed IRQ as an edge pair.
        hpet.set_now(clock_at(1_500));
        hpet.timer_fired(0);
        let fired = hpet.take_pending();
        assert!(fired.irq_op_count >= 2);
        let route = fired.irq_ops[0].0;
        assert_eq!(
            fired.irq_ops[..fired.irq_op_count],
            [(route, false), (route, true)]
        );
    }

    #[test]
    fn legacy_mode_gates_pit_and_rtc_and_reroutes_timer0() {
        let mut hpet = enabled_hpet();
        let _ = hpet.take_pending();
        hpet.set_now(clock_at(0));

        hpet.write_aligned(
            HPET_BASE + u64::from(HPET_CFG),
            (HPET_CFG_ENABLE | HPET_CFG_LEGACY) as u32,
            true,
        );
        let pending = hpet.take_pending();
        assert_eq!(pending.pit_irq_gate, Some(false));
        assert_eq!(pending.cmos_irq_gate, Some(false));

        // Timer 0 in legacy mode routes to IRQ0 regardless of TN_ROUTE.
        let t0 = HPET_BASE + 0x100;
        hpet.write_aligned(
            t0 + u64::from(HPET_TN_CFG),
            (HPET_TN_ENABLE | HPET_TN_32BIT | (7 << HPET_TN_INT_ROUTE_SHIFT)) as u32,
            true,
        );
        hpet.write_aligned(t0 + u64::from(HPET_TN_CMP), 10, true);
        let _ = hpet.take_pending();
        hpet.set_now(clock_at(100));
        hpet.timer_fired(0);
        let fired = hpet.take_pending();
        assert_eq!(fired.irq_ops[..fired.irq_op_count], [(0, false), (0, true)]);

        // Leaving legacy mode re-enables the PIT/RTC pins (Bochs reset too).
        hpet.set_now(clock_at(100));
        hpet.write_aligned(
            HPET_BASE + u64::from(HPET_CFG),
            HPET_CFG_ENABLE as u32,
            true,
        );
        let pending = hpet.take_pending();
        assert_eq!(pending.pit_irq_gate, Some(true));
        assert_eq!(pending.cmos_irq_gate, Some(true));
    }

    #[test]
    fn periodic_timer_advances_its_comparator_past_the_current_tick() {
        let mut hpet = enabled_hpet();
        let _ = hpet.take_pending();
        hpet.set_now(clock_at(0));

        // Timer 0 periodic (32-bit): SETVAL, comparator 100, period 100.
        let t0 = HPET_BASE + 0x100;
        hpet.write_aligned(
            t0 + u64::from(HPET_TN_CFG),
            (HPET_TN_ENABLE | HPET_TN_PERIODIC | HPET_TN_SETVAL | HPET_TN_32BIT) as u32,
            true,
        );
        hpet.write_aligned(t0 + u64::from(HPET_TN_CMP), 100, true);
        let _ = hpet.take_pending();

        // Fire at HPET tick 100 (= 1000 ns): comparator steps to 200.
        hpet.set_now(clock_at(1_000));
        hpet.timer_fired(0);
        assert_eq!(hpet.timers[0].cmp, 200);
        let pending = hpet.take_pending();
        assert_eq!(pending.timer_ops[0], Some(HpetTimerOp::ArmAtTicks(2_000)));
    }

    #[test]
    fn level_timer_latches_isr_and_status_write_clears_it() {
        let mut hpet = enabled_hpet();
        let _ = hpet.take_pending();
        hpet.set_now(clock_at(0));

        let t0 = HPET_BASE + 0x100;
        hpet.write_aligned(
            t0 + u64::from(HPET_TN_CFG),
            (HPET_TN_ENABLE | HPET_TN_TYPE_LEVEL | HPET_TN_32BIT) as u32,
            true,
        );
        hpet.write_aligned(t0 + u64::from(HPET_TN_CMP), 10, true);
        let _ = hpet.take_pending();

        hpet.set_now(clock_at(200));
        hpet.timer_fired(0);
        assert_eq!(hpet.isr & 1, 1, "level mode must latch the status bit");
        let fired = hpet.take_pending();
        assert_eq!(
            fired.irq_ops[..fired.irq_op_count].last(),
            Some(&(0u8, true))
        );

        // Writing 1 to the status bit lowers the line and clears the latch.
        hpet.write_aligned(HPET_BASE + u64::from(HPET_STATUS), 1, true);
        assert_eq!(hpet.isr & 1, 0);
        let cleared = hpet.take_pending();
        assert_eq!(cleared.irq_ops[..cleared.irq_op_count], [(0, false)]);
    }

    #[cfg(feature = "std")]
    #[test]
    fn snapshot_round_trips_bochs_register_state_and_zeroes_reference_fields() {
        let mut hpet = enabled_hpet();
        let _ = hpet.take_pending();
        hpet.set_now(clock_at(0));

        // Program timer 0 (32-bit periodic) and timer 1 (edge), latch some
        // status, and let the reference cursor advance via a fire so the
        // omitted fields are genuinely non-zero at save time.
        let t0 = HPET_BASE + 0x100;
        hpet.write_aligned(
            t0 + u64::from(HPET_TN_CFG),
            (HPET_TN_ENABLE | HPET_TN_PERIODIC | HPET_TN_SETVAL | HPET_TN_32BIT) as u32,
            true,
        );
        hpet.write_aligned(t0 + u64::from(HPET_TN_CMP), 100, true);
        let t1 = HPET_BASE + 0x120;
        hpet.write_aligned(t1 + u64::from(HPET_TN_ROUTE), 0xDEAD_BEEF, true);
        hpet.set_now(clock_at(1_000));
        hpet.timer_fired(0);
        let _ = hpet.take_pending();

        assert_ne!(
            hpet.hpet_reference_time, 0,
            "reference cursor should have advanced"
        );

        let saved_config = hpet.config;
        let saved_isr = hpet.isr;
        let saved_timers: Vec<_> = hpet
            .timers
            .iter()
            .map(|t| (t.config, t.cmp, t.fsb, t.period))
            .collect();

        let mut blob = Vec::new();
        hpet.save(&mut blob).unwrap();
        assert_eq!(blob.len() as u64, hpet.snapshot_len().unwrap().bytes());

        let mut restored = BxHpetC::new();
        restored.reset();
        let _ = restored.take_pending();
        // Dirty the reference fields so the restore must actively zero them.
        restored.hpet_reference_time = 0x1234;
        restored.hpet_reference_value = 0x5678;
        restored.timers[0].last_checked = 0x9ABC;

        let mut reader =
            crate::snapshot::SnapshotReader::new(blob.as_slice(), blob.len() as u64).unwrap();
        restored.restore(&mut reader).unwrap();
        reader.finish_exact().unwrap();

        // Bochs register_state fields round-trip exactly.
        assert_eq!(restored.config, saved_config);
        assert_eq!(restored.isr, saved_isr);
        for (index, expected) in saved_timers.iter().enumerate() {
            let t = &restored.timers[index];
            assert_eq!(
                (t.config, t.cmp, t.fsb, t.period),
                *expected,
                "timer {index}"
            );
        }
        // Omitted derived fields are zeroed, matching Bochs's fresh-construct
        // restore (hpet.cc register_state does not serialize them).
        assert_eq!(restored.hpet_reference_time, 0);
        assert_eq!(restored.hpet_reference_value, 0);
        assert!(restored.timers.iter().all(|t| t.last_checked == 0));
    }
}
