//! `vmstate_rtc`, QEMU 11.2 `hw/rtc/mc146818rtc.c`.

use core::time::Duration;

use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite};

use super::wire::Wire;
use super::{PcStateFault, PcStateResult, check_subsection, read_subsection, write_subsection};
use crate::RtcEpoch;

const NAME: &[u8] = b"mc146818rtc";
const IRQ_REINJECT: &[u8] = b"mc146818rtc/irq_reinject_on_ack_count";
const NANOS_PER_SECOND: u64 = 1_000_000_000;
const INACTIVE_TIMER: i64 = -1;

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    struct RtcBody {
        registers: [u8; 128],
        selected: u8,
        reserved_before_periodic: [u8; 28],
        periodic_expiry: i64,
        next_periodic_time: i64,
        reserved_before_calendar: [u8; 24],
        irq_coalesced: u32,
        period_cycles: u32,
        base_rtc: u64,
        last_update: u64,
        offset_nanoseconds: i64,
        update_expiry: i64,
        next_alarm_time: u64,
    }
}

/// The clock domain must match the source machine's `-rtc clock` setting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RtcClockInstant(u64);

impl RtcClockInstant {
    pub const fn from_nanoseconds(nanoseconds: u64) -> Self {
        Self(nanoseconds)
    }

    pub const fn nanoseconds(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RtcTimer {
    Periodic,
    Update,
}

/// Calendar and saved deadlines relative to one explicit clock sample.
/// A pending expiry at or before the sample has zero delay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RtcClockProjection {
    /// Oscillator time before the register B SET latch and register A divider
    /// gates determine when the visible calendar registers are updated.
    pub oscillator_epoch: RtcEpoch,
    pub subsecond: Duration,
    pub periodic_delay: Option<Duration>,
    pub update_delay: Option<Duration>,
    pub next_alarm_delay: Duration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RtcInterpolationFault {
    #[error("RTC input lies outside the signed QEMU clock range")]
    ClockRange,
    #[error("RTC sample and offset precede its calendar origin")]
    BeforeCalendarOrigin,
    #[error("RTC calendar falls outside the signed Unix seconds range")]
    CalendarRange,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RtcState {
    body: RtcBody,
    irq_reinject_on_ack_count: Option<u16>,
}

impl RtcState {
    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let body = RtcBody::read(source)?;
        if body.selected >= 128 {
            return Err(SnapError::Rejected(PcStateFault::RtcIndex {
                found: body.selected,
            }));
        }
        for (timer, found) in [
            (RtcTimer::Periodic, body.periodic_expiry),
            (RtcTimer::Update, body.update_expiry),
        ] {
            if found < INACTIVE_TIMER {
                return Err(SnapError::Rejected(PcStateFault::RtcDeadline {
                    timer,
                    found,
                }));
            }
        }
        let mut irq_reinject_on_ack_count = None;
        while let Some(subsection) = read_subsection(source, NAME)? {
            check_subsection(subsection, 1)?;
            if subsection.name().as_bytes() != IRQ_REINJECT {
                return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                    subsection,
                }));
            }
            if irq_reinject_on_ack_count.is_some() {
                return Err(SnapError::Rejected(PcStateFault::DuplicateSubsection {
                    subsection,
                }));
            }
            irq_reinject_on_ack_count = Some(u16::read(source)?);
        }
        Ok(Self {
            body,
            irq_reinject_on_ack_count,
        })
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        self.body.write(target)?;
        if let Some(count) = &self.irq_reinject_on_ack_count {
            write_subsection(target, IRQ_REINJECT, 1, count)?;
        }
        Ok(())
    }

    pub fn registers(&self) -> &[u8; 128] {
        &self.body.registers
    }

    pub fn registers_mut(&mut self) -> &mut [u8; 128] {
        &mut self.body.registers
    }

    pub const fn selected_register(&self) -> u8 {
        self.body.selected
    }

    pub const fn irq_reinject_on_ack_count(&self) -> Option<u16> {
        self.irq_reinject_on_ack_count
    }

    pub const fn coalesced_interrupts(&self) -> u32 {
        self.body.irq_coalesced
    }

    /// Cycles of the 32,768 Hz oscillator per periodic interrupt.
    pub const fn period_cycles(&self) -> u32 {
        self.body.period_cycles
    }

    /// Project the stored calendar and deadlines without consulting a host
    /// clock. For non-icount TCG with `-rtc clock=vm`, the frozen `timer`
    /// section's virtual clock offset supplies `sample`. The launch
    /// configuration identifies the clock domain for other RTC clocks.
    pub fn continuation_at(
        &self,
        sample: RtcClockInstant,
    ) -> Result<RtcClockProjection, RtcInterpolationFault> {
        let body = &self.body;
        let now = sample.nanoseconds();
        if [now, body.last_update, body.next_alarm_time]
            .into_iter()
            .any(|ns| ns > i64::MAX as u64)
        {
            return Err(RtcInterpolationFault::ClockRange);
        }
        // QEMU `get_rtc_ns_since_last_update` and `rtc_update_time`.
        let elapsed =
            i128::from(now) - i128::from(body.last_update) + i128::from(body.offset_nanoseconds);
        let elapsed =
            u64::try_from(elapsed).map_err(|_| RtcInterpolationFault::BeforeCalendarOrigin)?;
        let seconds = i128::from(body.base_rtc as i64) + i128::from(elapsed / NANOS_PER_SECOND);
        let seconds = i64::try_from(seconds).map_err(|_| RtcInterpolationFault::CalendarRange)?;
        let delay = |deadline: i64| {
            u64::try_from(deadline)
                .ok()
                .map(|ns| Duration::from_nanos(ns.saturating_sub(now)))
        };
        Ok(RtcClockProjection {
            oscillator_epoch: RtcEpoch::from_unix_seconds(seconds),
            subsecond: Duration::from_nanos(elapsed % NANOS_PER_SECOND),
            periodic_delay: delay(body.periodic_expiry),
            update_delay: delay(body.update_expiry),
            next_alarm_delay: Duration::from_nanos(body.next_alarm_time.saturating_sub(now)),
        })
    }
}
