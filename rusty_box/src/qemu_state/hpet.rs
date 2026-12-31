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
use crate::iodev::hpet::HPET_NUM_TIMERS;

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
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum HpetRestoreFault {
    #[error("saved HPET has running or pending work")]
    SourceActive,
    #[error("destination HPET has running or pending work")]
    DestinationActive,
}

impl<T: Instrumentation> Emulator<T> {
    /// Install a stopped HPET's counter and comparator registers without
    /// generating an interrupt or changing the PIT/RTC routing.
    /// Once enabled, its 64-bit one-shot comparators follow QEMU 11.2 timing.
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
        let hpet = &mut self.device_manager.hpet;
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

        hpet.hpet_counter = saved.counter.ticks();
        hpet.hpet_reference_value = 0;
        hpet.hpet_reference_time = 0;
        for (target, source) in hpet.timers.iter_mut().zip(&saved.comparators) {
            target.config = source.config;
            target.cmp = source.compare.ticks();
            target.fsb = source.fsb_route;
            target.period = source.period.ticks();
            target.last_checked = 0;
        }
        hpet.use_qemu_11_2_scheduling();
        self.device_manager.irq_mut().pic_mut().use_qemu_inputs();
        Ok(())
    }
}
