//! `vmstate_rtc`, QEMU 11.2 `hw/rtc/mc146818rtc.c`.

use core::time::Duration;

use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite};
use rusty_box_core::time::{VmClock, VmInstant};

use super::wire::Wire;
use super::{PcStateFault, PcStateResult, check_subsection, read_subsection, write_subsection};
use crate::RtcEpoch;
use crate::cpu::Instrumentation;
use crate::emulator::{Emulator, SliceEngine};
use crate::iodev::cmos::{BxCmosC, REG_STAT_A, REG_STAT_B};
use crate::pc_system::Repeat;

const NAME: &[u8] = b"mc146818rtc";
const IRQ_REINJECT: &[u8] = b"mc146818rtc/irq_reinject_on_ack_count";
pub(crate) const RTC_NANOS_PER_SECOND: u64 = 1_000_000_000;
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
        let seconds = i128::from(body.base_rtc as i64) + i128::from(elapsed / RTC_NANOS_PER_SECOND);
        let seconds = i64::try_from(seconds).map_err(|_| RtcInterpolationFault::CalendarRange)?;
        let delay = |deadline: i64| {
            u64::try_from(deadline)
                .ok()
                .map(|ns| Duration::from_nanos(ns.saturating_sub(now)))
        };
        Ok(RtcClockProjection {
            oscillator_epoch: RtcEpoch::from_unix_seconds(seconds),
            subsecond: Duration::from_nanos(elapsed % RTC_NANOS_PER_SECOND),
            periodic_delay: delay(body.periodic_expiry),
            update_delay: delay(body.update_expiry),
            next_alarm_delay: Duration::from_nanos(body.next_alarm_time.saturating_sub(now)),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RtcRestoreFault {
    #[error(transparent)]
    Interpolation(#[from] RtcInterpolationFault),
    #[error("the saved RTC calendar lies outside the supported register range")]
    CalendarRange,
    #[error("the saved RTC contains coalesced or reinjected interrupts")]
    IrqReinjection,
    #[error("the saved RTC has an update expiry while the divider is held in reset")]
    StoppedUpdate,
    #[error("the saved RTC has a negative periodic oscillator deadline")]
    PeriodicDeadline,
    #[error("a CMOS timer owner is unavailable")]
    TimerOwner,
    #[error("the destination scheduler cannot represent the saved RTC deadline")]
    DeadlineRange,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RtcCaptureFault {
    #[error("the RTC does not have a restored QEMU clock")]
    ClockOrigin,
    #[error("the RTC has a pending interrupt line change")]
    PendingInterrupt,
    #[error("the machine has pending work at its execution boundary")]
    PendingBoundary,
    #[error("the scheduler disagrees with the QEMU RTC {0:?} deadline")]
    TimerDeadline(RtcTimer),
    #[error("the RTC time or deadline is outside the QEMU clock range")]
    ClockRange,
    #[error("the RTC calendar lies outside the supported register range")]
    CalendarRange,
}

/// A QEMU RTC clock on the destination wheel, with a separate anchor for
/// calendar writes that leave the periodic oscillator phase alone.
#[derive(Clone, Copy, Debug)]
pub(crate) struct QemuRtcRuntime {
    source: RtcClockInstant,
    native: VmClock,
    calendar_clock_ns: u64,
    epoch_seconds: i64,
    subsecond_ns: u64,
    pub(crate) periodic: Option<u64>,
    pub(crate) next_periodic_time: u64,
    pub(crate) update: Option<u64>,
    pub(crate) alarm: Option<u64>,
}

impl QemuRtcRuntime {
    pub(crate) fn capture(
        self,
        now_ns: u64,
        registers: [u8; 128],
        selected: u8,
        period_cycles: u32,
    ) -> Result<RtcState, RtcCaptureFault> {
        fn time(value: u64) -> Result<i64, RtcCaptureFault> {
            i64::try_from(value).map_err(|_| RtcCaptureFault::ClockRange)
        }
        fn expiry(value: Option<u64>) -> Result<i64, RtcCaptureFault> {
            value
                .map(time)
                .transpose()
                .map(|value| value.unwrap_or(INACTIVE_TIMER))
        }
        let (seconds, fraction) = self.calendar_at(now_ns);
        let alarm = self.alarm.unwrap_or(i64::MAX as u64);
        time(alarm)?;
        time(now_ns)?;
        Ok(RtcState {
            body: RtcBody {
                registers,
                selected,
                reserved_before_periodic: [0; 28],
                periodic_expiry: expiry(self.periodic)?,
                next_periodic_time: time(self.next_periodic_time)?,
                reserved_before_calendar: [0; 24],
                irq_coalesced: 0,
                period_cycles,
                base_rtc: seconds as u64,
                last_update: now_ns,
                offset_nanoseconds: fraction as i64,
                update_expiry: expiry(self.update)?,
                next_alarm_time: alarm,
            },
            irq_reinject_on_ack_count: None,
        })
    }

    fn new(
        saved: &RtcState,
        source: RtcClockInstant,
        native: VmClock,
    ) -> Result<Self, RtcRestoreFault> {
        let projection = saved.continuation_at(source)?;
        let epoch_seconds = projection.oscillator_epoch.unix_seconds();
        let binary = saved.registers()[usize::from(REG_STAT_B)] & 0x04 != 0;
        if !BxCmosC::calendar_epoch_fits(epoch_seconds, binary) {
            return Err(RtcRestoreFault::CalendarRange);
        }
        if saved.coalesced_interrupts() != 0 || saved.irq_reinject_on_ack_count().unwrap_or(0) != 0
        {
            return Err(RtcRestoreFault::IrqReinjection);
        }
        if projection.update_delay.is_some()
            && saved.registers()[usize::from(REG_STAT_A)] & 0x60 == 0x60
        {
            return Err(RtcRestoreFault::StoppedUpdate);
        }
        let next_periodic_time = u64::try_from(saved.body.next_periodic_time)
            .map_err(|_| RtcRestoreFault::PeriodicDeadline)?;
        Ok(Self {
            source,
            native,
            calendar_clock_ns: source.nanoseconds(),
            epoch_seconds,
            subsecond_ns: u64::from(projection.subsecond.subsec_nanos()),
            periodic: u64::try_from(saved.body.periodic_expiry).ok(),
            next_periodic_time,
            update: u64::try_from(saved.body.update_expiry).ok(),
            alarm: Some(saved.body.next_alarm_time),
        })
    }

    pub(crate) fn now_ns(self, clock: VmClock) -> u64 {
        let ticks = clock
            .now()
            .ticks()
            .saturating_sub(self.native.now().ticks());
        self.source
            .nanoseconds()
            .saturating_add(self.native.rate().nanos_at(VmInstant::from_ticks(ticks)))
    }

    pub(crate) fn deadline_tick(self, deadline_ns: u64, now: VmInstant) -> Option<u64> {
        let delay_ns = deadline_ns.saturating_sub(self.source.nanoseconds());
        let delay_ticks = (u128::from(delay_ns) * u128::from(self.native.rate().get()))
            .div_ceil(u128::from(RTC_NANOS_PER_SECOND));
        let deadline = self
            .native
            .now()
            .ticks()
            .checked_add(u64::try_from(delay_ticks).ok()?)?;
        Some(deadline.max(now.ticks().checked_add(1)?))
    }

    pub(crate) fn calendar_at(self, now_ns: u64) -> (i64, u64) {
        let elapsed = u128::from(now_ns.saturating_sub(self.calendar_clock_ns))
            + u128::from(self.subsecond_ns);
        let elapsed_sec = (elapsed / u128::from(RTC_NANOS_PER_SECOND)) as i64;
        let subsecond_ns = (elapsed % u128::from(RTC_NANOS_PER_SECOND)) as u64;
        (self.epoch_seconds.saturating_add(elapsed_sec), subsecond_ns)
    }

    pub(crate) const fn epoch_seconds(self) -> i64 {
        self.epoch_seconds
    }

    pub(crate) fn set_calendar(&mut self, now_ns: u64, epoch_seconds: i64, subsecond_ns: u64) {
        self.calendar_clock_ns = now_ns;
        self.epoch_seconds = epoch_seconds;
        self.subsecond_ns = subsecond_ns;
    }
}

impl<T: Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Capture the RTC at the current scheduler boundary in its restored clock domain.
    pub fn capture_qemu_rtc(&mut self) -> Result<RtcState, RtcCaptureFault> {
        if self.devices.has_pending_boundary_work() || self.pc_system.has_fired_timers() {
            return Err(RtcCaptureFault::PendingBoundary);
        }
        self.device_manager.cmos.capture_qemu_rtc(&self.pc_system)
    }

    /// Restore the PC RTC at a committed boundary using an explicit sample
    /// from the clock that drove the saved device. For `-rtc clock=vm` on
    /// non-icount TCG, use the saved virtual clock from the `timer` section.
    /// The restored clock advances from that sample as the destination runs.
    /// The PIC and I/O APIC records own their latched IRQ8 state.
    pub fn restore_qemu_rtc(
        &mut self,
        saved: &RtcState,
        source: RtcClockInstant,
    ) -> Result<(), RtcRestoreFault> {
        let now = self.pc_system.time_ticks();
        let clock = self.pc_system.clock_at(now);
        let runtime = QemuRtcRuntime::new(saved, source, clock)?;
        let cmos = &mut self.device_manager.cmos;
        let timers = [
            (cmos.periodic_timer_handle, runtime.periodic),
            (cmos.uip_timer_handle, runtime.update),
            (cmos.one_second_timer_handle, None),
        ];
        let mut schedule = [(0, None); 3];
        for ((handle, deadline), entry) in timers.into_iter().zip(&mut schedule) {
            let handle = handle
                .filter(|handle| *handle != 0 && *handle < self.pc_system.num_timers())
                .ok_or(RtcRestoreFault::TimerOwner)?;
            let tick = deadline
                .map(|ns| {
                    runtime
                        .deadline_tick(ns, clock.now())
                        .ok_or(RtcRestoreFault::DeadlineRange)
                })
                .transpose()?;
            *entry = (handle, tick);
        }
        for (handle, deadline) in schedule {
            if let Some(tick) = deadline {
                self.pc_system
                    .activate_timer_at_ticks(handle, tick, Repeat::Once)
            } else {
                self.pc_system.deactivate_timer(handle)
            }
            .map_err(|_| RtcRestoreFault::TimerOwner)?;
        }
        cmos.install_qemu_rtc(saved, runtime);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rusty_box_core::time::ClockHz;
    use rusty_box_devices::api::{
        DeviceCtx, IoLen, IrqLine, IrqSink, PioDevice, TimedDevice, TimerKey, TimerService,
    };

    use super::*;
    use crate::iodev::cmos::{
        CMOS_ADDR, CMOS_DATA, CMOS_EXT_DATA, REG_CENTURY, REG_HOUR_ALARM, REG_IBM_PS2_CENTURY_BYTE,
        REG_MIN_ALARM, REG_SEC, REG_SEC_ALARM, REG_STAT_C,
    };

    const SOURCE: RtcClockInstant = RtcClockInstant::from_nanoseconds(1_000_000_017);
    const FIRST_PERIODIC: i64 = 1_000_000_022;
    const FIRST_UPDATE: i64 = 1_250_000_000;

    fn saved_rtc() -> RtcState {
        let mut registers = [0; 128];
        registers[0x5B] = 0xA7;
        registers[REG_IBM_PS2_CENTURY_BYTE as usize] = 0xA5;
        registers[REG_STAT_A as usize] = 0x26;
        registers[REG_STAT_B as usize] = 0x72;
        registers[REG_SEC_ALARM as usize] = 6;
        registers[REG_MIN_ALARM as usize] = 4;
        registers[REG_HOUR_ALARM as usize] = 3;
        RtcState {
            body: RtcBody {
                registers,
                selected: 0x5B,
                reserved_before_periodic: [0; 28],
                periodic_expiry: FIRST_PERIODIC,
                next_periodic_time: FIRST_PERIODIC,
                reserved_before_calendar: [0; 24],
                irq_coalesced: 0,
                period_cycles: 32,
                base_rtc: 0x6593_7D25,
                last_update: 1_000_000_000,
                offset_nanoseconds: 750_000_000,
                update_expiry: FIRST_UPDATE,
                next_alarm_time: FIRST_UPDATE as u64,
            },
            irq_reinject_on_ack_count: None,
        }
    }

    fn native_clock(tick: u64) -> VmClock {
        VmClock::new(
            VmInstant::from_ticks(tick),
            ClockHz::new(100_000_000).unwrap(),
        )
    }

    #[derive(Default)]
    struct Irq8(bool);

    impl IrqSink for Irq8 {
        fn set_level(&mut self, line: IrqLine, level: bool) {
            assert_eq!(line, IrqLine(8));
            self.0 = level;
        }

        fn level(&self, line: IrqLine) -> bool {
            assert_eq!(line, IrqLine(8));
            self.0
        }
    }

    #[derive(Default)]
    struct OneShots([Option<u64>; 3]);

    impl TimerService for OneShots {
        fn arm_oneshot_usec(&mut self, _key: TimerKey, _delay_usec: u64) {
            panic!("the QEMU RTC projects nanoseconds directly to ticks");
        }

        fn arm_periodic_usec(&mut self, _key: TimerKey, _period_usec: u64) {
            panic!("the QEMU RTC re-arms from oscillator phase");
        }

        fn arm_oneshot_ticks(&mut self, key: TimerKey, delay_ticks: u64) {
            self.0[usize::from(key.local)] = Some(delay_ticks);
        }

        fn cancel(&mut self, key: TimerKey) {
            self.0[usize::from(key.local)] = None;
        }
    }

    fn read_register(cmos: &mut BxCmosC, reg: u8, ctx: &mut DeviceCtx<'_>) -> u32 {
        cmos.pio_write(CMOS_ADDR, u32::from(reg), IoLen::Byte, ctx);
        cmos.pio_read(CMOS_DATA, IoLen::Byte, ctx)
    }

    #[test]
    fn qemu_rtc_preserves_cmos_and_advances_calendar_and_irq_at_saved_deadlines() {
        let saved = saved_rtc();
        let native = native_clock(16);
        let clock = QemuRtcRuntime::new(&saved, SOURCE, native).unwrap();
        assert_eq!(
            clock.deadline_tick(clock.periodic.unwrap(), native.now()),
            Some(17)
        );
        let update_tick = clock
            .deadline_tick(clock.update.unwrap(), native.now())
            .unwrap();
        assert_eq!(update_tick, 25_000_015);

        let mut cmos = BxCmosC::new();
        cmos.install_qemu_rtc(&saved, clock);
        let mut irq = Irq8::default();
        let mut timers = OneShots::default();
        let mut ctx = DeviceCtx {
            clock: native,
            irq: &mut irq,
            timers: &mut timers,
        };
        assert_eq!(cmos.pio_read(CMOS_DATA, IoLen::Byte, &mut ctx), 0xA7);
        assert_eq!(cmos.pio_read(CMOS_EXT_DATA, IoLen::Byte, &mut ctx), 0xFF);
        assert_eq!(
            read_register(&mut cmos, REG_IBM_PS2_CENTURY_BYTE, &mut ctx),
            0x20
        );
        assert_eq!(cmos.address, REG_CENTURY);
        assert_eq!(cmos.ram[REG_IBM_PS2_CENTURY_BYTE as usize], 0xA5);
        assert_eq!(read_register(&mut cmos, REG_SEC, &mut ctx), 5);

        ctx.clock = native_clock(17);
        cmos.timer_fired(BxCmosC::PERIODIC_TIMER_LOCAL, 1, &mut ctx);
        assert!(ctx.irq.level(IrqLine(8)));
        assert_eq!(read_register(&mut cmos, REG_STAT_C, &mut ctx), 0xC0);
        assert!(!ctx.irq.level(IrqLine(8)));

        ctx.clock = native_clock(update_tick - 1);
        assert_eq!(read_register(&mut cmos, REG_STAT_A, &mut ctx), 0xA6);
        assert_eq!(read_register(&mut cmos, REG_SEC, &mut ctx), 5);
        ctx.clock = native_clock(update_tick);
        cmos.timer_fired(BxCmosC::UIP_TIMER_LOCAL, 1, &mut ctx);
        assert_eq!(read_register(&mut cmos, REG_STAT_A, &mut ctx), 0x26);
        assert_eq!(read_register(&mut cmos, REG_SEC, &mut ctx), 6);
        assert!(ctx.irq.level(IrqLine(8)));
        assert_eq!(read_register(&mut cmos, REG_STAT_C, &mut ctx), 0xB0);
        assert!(!ctx.irq.level(IrqLine(8)));
        assert_eq!(timers.0, [Some(97_654), None, Some(100_000_000)]);
    }

    #[test]
    fn qemu_rtc_refuses_irq_reinjection_and_update_with_divider_in_reset() {
        let mut saved = saved_rtc();
        saved.irq_reinject_on_ack_count = Some(2);
        assert!(matches!(
            QemuRtcRuntime::new(&saved, SOURCE, native_clock(16)),
            Err(RtcRestoreFault::IrqReinjection),
        ));
        saved.irq_reinject_on_ack_count = None;
        saved.registers_mut()[REG_STAT_A as usize] |= 0x60;
        assert!(matches!(
            QemuRtcRuntime::new(&saved, SOURCE, native_clock(16)),
            Err(RtcRestoreFault::StoppedUpdate),
        ));
    }
}
