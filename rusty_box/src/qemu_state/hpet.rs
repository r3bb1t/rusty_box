//! QEMU 11.2 `hpet` v2 on the stock i440FX board.

use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};

use super::wire::Wire;
use super::{
    PcStateFault, PcStateResult, QemuVirtualClockDeadline, check_subsection, read_subsection,
    write_subsection,
};
use crate::cpu::Instrumentation;
use crate::emulator::Emulator;
use crate::iodev::hpet::{
    BxHpetC, HPET_CFG_WRITE_MASK, HPET_CLK_PERIOD, HPET_NUM_TIMERS, HPET_TN_32BIT, HPET_TN_ENABLE,
    HPET_TN_FSB_ENABLE, HPET_TN_INT_ROUTE_MASK, HPET_TN_INT_ROUTE_SHIFT, HPET_TN_PERIODIC,
};
use crate::pc_system::Repeat;

const NAME: &[u8] = b"hpet";
const RTC_LEVEL: &[u8] = b"hpet/rtc_irq_level";
const OFFSET: &[u8] = b"hpet/offset";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HpetTicks(u64);

impl HpetTicks {
    pub const fn ticks(self) -> u64 {
        self.0
    }
}

impl Wire for HpetTicks {
    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> StreamResult<R::Error, Self> {
        Ok(Self(u64::read(source)?))
    }

    fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.0.write(target)
    }
}

wire_state! {
    #[derive(Debug, Default, PartialEq, Eq)]
    pub struct HpetComparatorState {
        number: u8,
        pub config: u64,
        pub compare: HpetTicks,
        pub fsb_route: u64,
        pub period: HpetTicks,
        wrapping: u8,
        deadline: i64,
    }
}

impl HpetComparatorState {
    pub fn deadline(&self) -> Option<QemuVirtualClockDeadline> {
        u64::try_from(self.deadline)
            .ok()
            .map(QemuVirtualClockDeadline::from_nanoseconds)
    }

    pub const fn waiting_for_wrap(&self) -> bool {
        self.wrapping != 0
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct HpetState {
    pub config: u64,
    pub counter: HpetTicks,
    pub comparators: [HpetComparatorState; HPET_NUM_TIMERS],
    interrupt_status: u64,
    rtc_irq_level: Option<u8>,
    clock_offset: Option<u64>,
}

impl HpetState {
    pub const fn enabled(&self) -> bool {
        self.config & 1 != 0
    }

    pub const fn legacy_mode(&self) -> bool {
        self.config & 2 != 0
    }

    pub fn interrupt_pending(&self, comparator: usize) -> Option<bool> {
        (comparator < HPET_NUM_TIMERS).then(|| self.interrupt_status & (1 << comparator) != 0)
    }

    pub fn rtc_irq_high(&self) -> bool {
        self.rtc_irq_level.is_some_and(|level| level != 0)
    }

    /// Signed offset added to QEMU's virtual nanosecond clock before
    /// dividing by the HPET's 10 ns period.
    pub fn offset_nanoseconds(&self) -> Option<i64> {
        self.clock_offset.map(|offset| offset as i64)
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let config = u64::read(source)?;
        let interrupt_status = u64::read(source)?;
        let counter = HpetTicks::read(source)?;
        let count = u8::read(source)?;
        if usize::from(count) != HPET_NUM_TIMERS {
            return Err(SnapError::Rejected(PcStateFault::HpetComparatorCount {
                found: count,
            }));
        }
        let comparators = <[HpetComparatorState; HPET_NUM_TIMERS]>::read(source)?;
        for (index, timer) in comparators.iter().enumerate() {
            if timer.number as usize != index {
                return Err(SnapError::Rejected(PcStateFault::HpetComparatorNumber {
                    expected: index as u8,
                    found: timer.number,
                }));
            }
            if timer.deadline < -1 {
                return Err(SnapError::Rejected(PcStateFault::HpetDeadline {
                    comparator: timer.number,
                    found: timer.deadline,
                }));
            }
        }
        let mut rtc_irq_level = None;
        let mut clock_offset = None;
        while let Some(subsection) = read_subsection(source, NAME)? {
            check_subsection(subsection, 1)?;
            match subsection.name().as_bytes() {
                RTC_LEVEL if rtc_irq_level.is_none() => rtc_irq_level = Some(u8::read(source)?),
                OFFSET if clock_offset.is_none() => clock_offset = Some(u64::read(source)?),
                RTC_LEVEL | OFFSET => {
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
        Ok(Self {
            config,
            counter,
            comparators,
            interrupt_status,
            rtc_irq_level,
            clock_offset,
        })
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        self.config.write(target)?;
        self.interrupt_status.write(target)?;
        self.counter.write(target)?;
        (HPET_NUM_TIMERS as u8).write(target)?;
        self.comparators.write(target)?;
        if let Some(level) = &self.rtc_irq_level {
            write_subsection(target, RTC_LEVEL, 1, level)?;
        }
        if let Some(offset) = &self.clock_offset {
            write_subsection(target, OFFSET, 1, offset)?;
        }
        Ok(())
    }

    fn install_registers(&self, hpet: &mut BxHpetC) {
        hpet.config = self.config;
        hpet.isr = self.interrupt_status;
        hpet.hpet_counter = self.counter.ticks();
        for (index, saved) in self.comparators.iter().enumerate() {
            let target = &mut hpet.timers[index];
            target.config = saved.config;
            target.cmp = saved.compare.ticks();
            target.fsb = saved.fsb_route;
            target.period = saved.period.ticks();
            target.last_checked = 0;
            hpet.set_qemu_comparator_state(index, saved.waiting_for_wrap(), saved.deadline());
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum HpetRestoreFault {
    #[error("saved HPET has running or pending work")]
    SourceActive,
    #[error("destination HPET has running or pending work")]
    DestinationActive,
    #[error("saved HPET configuration or interrupt status has reserved bits")]
    GlobalRegisters,
    #[error("saved HPET counter does not match its virtual clock offset")]
    ClockOffset,
    #[error("saved HPET RTC input differs from the restored RTC output")]
    RtcInput,
    #[error("saved HPET {0:?} has an unsupported comparator mode or interrupt route")]
    Comparator(HpetComparatorIndex),
    #[error("the timer owner for HPET {0:?} is unavailable")]
    TimerOwner(HpetComparatorIndex),
    #[error("the saved deadline for HPET {0:?} does not fit the destination clock")]
    TimerDeadline(HpetComparatorIndex),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum HpetCaptureFault {
    #[error("the HPET does not have a restored QEMU clock")]
    ClockOrigin,
    #[error("the HPET has deferred timer or interrupt work")]
    PendingWork,
    #[error("the timer owner for HPET {0:?} is unavailable")]
    TimerOwner(HpetComparatorIndex),
    #[error("the scheduled HPET {0:?} disagrees with the recorded QEMU deadline")]
    TimerDeadline(HpetComparatorIndex),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HpetComparatorIndex(u8);

impl HpetComparatorIndex {
    pub const fn index(self) -> u8 {
        self.0
    }
}

impl<T: Instrumentation> Emulator<T> {
    /// Capture the HPET's running counter and exact comparator deadlines on the QEMU clock.
    pub fn capture_qemu_hpet(&self) -> Result<HpetState, HpetCaptureFault> {
        let hpet = &self.device_manager.hpet;
        if hpet.has_pending_work()
            || self.devices.has_pending_boundary_work()
            || self.pc_system.has_fired_timers()
        {
            return Err(HpetCaptureFault::PendingWork);
        }
        let clock = self.pc_system.clock_at(self.pc_system.time_ticks());
        let (counter, clock_offset) = hpet
            .qemu_migration_counter(clock)
            .ok_or(HpetCaptureFault::ClockOrigin)?;
        let mut comparators = core::array::from_fn(|_| HpetComparatorState::default());
        for (index, (timer, saved)) in hpet.timers.iter().zip(&mut comparators).enumerate() {
            let comparator = HpetComparatorIndex(index as u8);
            let handle = hpet.timer_handles[index]
                .filter(|handle| *handle != 0 && *handle < self.pc_system.num_timers())
                .ok_or(HpetCaptureFault::TimerOwner(comparator))?;
            let (waiting_for_wrap, deadline) = timer.qemu_migration_progress();
            let expected = deadline
                .map(|ns| {
                    hpet.qemu_migration_deadline_tick(ns)
                        .map(|tick| tick.saturating_sub(clock.now().ticks()).max(1))
                        .ok_or(HpetCaptureFault::TimerDeadline(comparator))
                })
                .transpose()?;
            if self.pc_system.is_timer_active(handle) != deadline.is_some()
                || self.pc_system.timer_countdown(handle) != expected.unwrap_or(0)
            {
                return Err(HpetCaptureFault::TimerDeadline(comparator));
            }
            *saved = HpetComparatorState {
                number: comparator.index(),
                config: timer.config,
                compare: HpetTicks(timer.cmp),
                fsb_route: timer.fsb,
                period: HpetTicks(timer.period),
                wrapping: u8::from(waiting_for_wrap),
                deadline: deadline.map_or(-1, |time| time as i64),
            };
        }
        Ok(HpetState {
            config: hpet.config,
            counter: HpetTicks(counter),
            comparators,
            interrupt_status: hpet.isr,
            rtc_irq_level: self.device_manager.cmos.irq_source_asserted().then_some(1),
            clock_offset,
        })
    }

    /// Install the saved HPET counter phase, comparator registers and
    /// scheduled work over the destination clock. Restore the matching RTC
    /// before this operation, then install the saved interrupt fabric.
    pub fn restore_qemu_hpet(
        &mut self,
        saved: &HpetState,
        source: QemuVirtualClockDeadline,
    ) -> Result<(), HpetRestoreFault> {
        self.check_qemu_hpet_destination()?;
        if saved.config & !HPET_CFG_WRITE_MASK != 0
            || saved.interrupt_status >> HPET_NUM_TIMERS != 0
        {
            return Err(HpetRestoreFault::GlobalRegisters);
        }
        if saved.rtc_irq_high() != self.device_manager.cmos.irq_source_asserted() {
            return Err(HpetRestoreFault::RtcInput);
        }
        let source_ns = source.nanoseconds();
        let offset = if saved.enabled() {
            let offset = saved.clock_offset.ok_or(HpetRestoreFault::ClockOffset)?;
            if source_ns.wrapping_add(offset) / HPET_CLK_PERIOD != saved.counter.ticks() {
                return Err(HpetRestoreFault::ClockOffset);
            }
            offset
        } else {
            0
        };
        let clock = self.pc_system.clock_at(self.pc_system.time_ticks());
        let mut timers = [None; HPET_NUM_TIMERS];
        let hpet = &self.device_manager.hpet;
        for (index, (state, arming)) in saved.comparators.iter().zip(&mut timers).enumerate() {
            let comparator = HpetComparatorIndex(index as u8);
            let is_periodic = state.config & HPET_TN_PERIODIC != 0;
            let is_32_bit = state.config & HPET_TN_32BIT != 0;
            let drives_pin =
                state.config & HPET_TN_ENABLE != 0 && state.config & HPET_TN_FSB_ENABLE == 0;
            let route = (state.config & HPET_TN_INT_ROUTE_MASK) >> HPET_TN_INT_ROUTE_SHIFT;
            if (drives_pin && !(saved.legacy_mode() && index < 2) && route >= 24)
                || (saved.enabled() && state.waiting_for_wrap() && (is_periodic || !is_32_bit))
                || (saved.enabled() && is_periodic && state.period.ticks() > i64::MAX as u64)
            {
                return Err(HpetRestoreFault::Comparator(comparator));
            }
            let Some(deadline) = state.deadline() else {
                continue;
            };
            if !saved.enabled() {
                return Err(HpetRestoreFault::Comparator(comparator));
            }
            let handle = hpet.timer_handles[index]
                .filter(|handle| *handle != 0 && *handle < self.pc_system.num_timers())
                .ok_or(HpetRestoreFault::TimerOwner(comparator))?;
            let nanos = u128::from(deadline.nanoseconds().saturating_sub(source_ns));
            let ticks = (nanos * u128::from(clock.rate().get())).div_ceil(1_000_000_000);
            let ticks =
                u64::try_from(ticks).map_err(|_| HpetRestoreFault::TimerDeadline(comparator))?;
            let absolute = clock
                .now()
                .ticks()
                .checked_add(ticks.max(1))
                .ok_or(HpetRestoreFault::TimerDeadline(comparator))?;
            *arming = Some((handle, absolute));
        }

        for (index, arming) in timers.into_iter().enumerate() {
            if let Some((handle, absolute)) = arming {
                self.pc_system
                    .activate_timer_at_ticks(handle, absolute, Repeat::Once)
                    .map_err(|_| HpetRestoreFault::TimerOwner(HpetComparatorIndex(index as u8)))?;
            }
        }
        let manager = &mut self.device_manager;
        let hpet = &mut manager.hpet;
        hpet.set_qemu_clock(source_ns, clock, offset);
        saved.install_registers(hpet);
        manager.pit.enable_irq(!saved.legacy_mode());
        manager.cmos.enable_irq(!saved.legacy_mode());
        manager.irq_mut().pic_mut().use_qemu_inputs();
        Ok(())
    }

    /// Install a stopped HPET's counter and comparator registers without
    /// generating an interrupt or changing the PIT/RTC routing.
    /// Once enabled, its comparators follow QEMU 11.2 timing.
    pub fn restore_qemu_hpet_quiescent(
        &mut self,
        saved: &HpetState,
    ) -> Result<(), HpetRestoreFault> {
        if saved.config != 0
            || saved.interrupt_status != 0
            || saved.rtc_irq_high()
            || saved.clock_offset.is_some()
            || saved
                .comparators
                .iter()
                .any(|timer| timer.deadline().is_some() || timer.waiting_for_wrap())
        {
            return Err(HpetRestoreFault::SourceActive);
        }
        self.check_qemu_hpet_destination()?;
        let clock = self.pc_system.clock_at(self.pc_system.time_ticks());
        let hpet = &mut self.device_manager.hpet;
        hpet.set_now(clock);
        hpet.use_qemu_11_2_scheduling();
        saved.install_registers(hpet);
        self.device_manager.irq_mut().pic_mut().use_qemu_inputs();
        Ok(())
    }

    fn check_qemu_hpet_destination(&self) -> Result<(), HpetRestoreFault> {
        let hpet = &self.device_manager.hpet;
        if hpet.config != 0
            || hpet.isr != 0
            || hpet.has_pending_work()
            || hpet
                .timer_handles
                .iter()
                .flatten()
                .any(|handle| self.pc_system.is_timer_active(*handle))
        {
            return Err(HpetRestoreFault::DestinationActive);
        }

        Ok(())
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use rusty_box_core::time::{VmClock, VmInstant};

    use super::*;
    use crate::config::BxPhyAddress;
    use crate::emulator::{EmulatorConfig, Ips, MachineBuilder, MemorySize};

    #[test]
    fn active_checkpoint_sets_comparator_deadline_and_counter_phase() {
        std::thread::Builder::new()
            .stack_size(32 * 1024 * 1024)
            .spawn(|| {
                let mut machine = MachineBuilder::new(EmulatorConfig {
                    memory: MemorySize::mib(4),
                    ips: Ips::new(1_000_000_000),
                    ..EmulatorConfig::default()
                })
                .build()
                .unwrap();
                let mut comparators: [HpetComparatorState; HPET_NUM_TIMERS] =
                    core::array::from_fn(|index| HpetComparatorState {
                        number: index as u8,
                        deadline: -1,
                        ..HpetComparatorState::default()
                    });
                comparators[0].config = HPET_TN_ENABLE | (4 << HPET_TN_INT_ROUTE_SHIFT);
                comparators[0].compare = HpetTicks(10);
                comparators[0].deadline = 1_100;
                let saved = HpetState {
                    config: 1,
                    counter: HpetTicks(0),
                    comparators,
                    interrupt_status: 0,
                    rtc_irq_level: None,
                    clock_offset: Some(0u64.wrapping_sub(1_000)),
                };
                let now = machine.pc_system.time_ticks();
                let rate = machine.pc_system.clock_at(now).rate();
                machine
                    .restore_qemu_hpet(&saved, QemuVirtualClockDeadline::from_nanoseconds(1_005))
                    .unwrap();
                let hpet = &mut machine.device_manager.hpet;
                let handle = hpet.timer_handles[0].unwrap();
                assert_eq!(machine.pc_system.timer_time_to_fire(handle), now + 95);
                let counter = BxPhyAddress::new(0xFED0_00F0);
                hpet.set_now(VmClock::new(VmInstant::from_ticks(now + 4), rate));
                assert_eq!(hpet.read_aligned(counter), 0);
                hpet.set_now(VmClock::new(VmInstant::from_ticks(now + 5), rate));
                assert_eq!(hpet.read_aligned(counter), 1);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
