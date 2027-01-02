//! QEMU 11.2 `i8254` v3 and `pcspk` v1 on the stock i440FX board.

use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};
use rusty_box_core::time::VmClock;
use rusty_box_devices::api::{DeviceCtx, IrqLine, TimerKey};

use super::wire::Wire;
use super::{PcStateFault, PcStateResult, read_subsection};
use crate::cpu::Instrumentation;
use crate::emulator::Emulator;
use crate::iodev::IoPort;
use crate::iodev::ioapic::{IOAPIC_NUM_PINS, IOAPIC_PENDING_DELIVERY_CAPACITY};
use crate::iodev::pit::{
    PIT_CONTROL, PIT_COUNTER0, PIT_COUNTER1, PIT_COUNTER2, PIT_SYSTEM_CONTROL_B,
};
use crate::pc_system::Repeat;

const PIT_HZ: u128 = 1_193_182;
const NS_PER_SECOND: u128 = 1_000_000_000;
const INACTIVE: i64 = -1;
// In the worst case, servicing one edge can enqueue a delivery from every pin.
const MAX_TRANSITIONS_PER_CALLBACK: usize = IOAPIC_PENDING_DELIVERY_CAPACITY / IOAPIC_NUM_PINS;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct PitInstant(u64);

impl PitInstant {
    pub const fn from_nanoseconds(nanoseconds: u64) -> Self {
        Self(nanoseconds)
    }

    pub const fn nanoseconds(self) -> u64 {
        self.0
    }
}

wire_state! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct PitChannelState {
        count: i32,
        latched_count: u16,
        count_latched: u8,
        status_latched: u8,
        status: u8,
        read_state: u8,
        write_state: u8,
        write_latch: u8,
        rw_mode: u8,
        mode: u8,
        bcd: u8,
        gate: u8,
        count_load_time: i64,
        next_transition: i64,
    }
}

impl PitChannelState {
    pub const fn reload_count(&self) -> u32 {
        self.count as u32
    }

    pub const fn mode(&self) -> u8 {
        self.mode
    }

    pub fn latched_count(&self) -> Option<u16> {
        (self.count_latched != 0).then_some(self.latched_count)
    }

    fn elapsed_ticks(&self, now: PitInstant) -> u128 {
        let elapsed_ns = now.0.saturating_sub(self.count_load_time as u64);
        u128::from(elapsed_ns) * PIT_HZ / NS_PER_SECOND
    }

    fn counter(&self, now: PitInstant) -> u16 {
        let elapsed = self.elapsed_ticks(now);
        let count = self.count as u128;
        (match self.mode {
            0 | 1 | 4 | 5 => count.wrapping_sub(elapsed),
            3 => count - (2 * elapsed) % count,
            _ => count - elapsed % count,
        }) as u16
    }

    fn output(&self, now: PitInstant) -> bool {
        let elapsed = self.elapsed_ticks(now);
        let count = self.count as u128;
        match self.mode {
            2 => elapsed != 0 && elapsed % count == 0,
            3 => elapsed % count < count.div_ceil(2),
            4 | 5 => elapsed == count,
            _ => elapsed >= count,
        }
    }

    fn next_transition(&self, now: PitInstant) -> i64 {
        let elapsed = self.elapsed_ticks(now);
        let count = self.count as u128;
        let phase = elapsed % count;
        let base = elapsed - phase;
        let half = count.div_ceil(2);
        let next = match self.mode {
            2 if phase == 0 && elapsed != 0 => base + count,
            2 => base + count + 1,
            3 if phase < half => base + half,
            3 => base + count,
            4 | 5 if elapsed == count => count + 1,
            _ if elapsed < count => count,
            _ => return INACTIVE,
        };
        let time = (self.count_load_time as u128 + next * NS_PER_SECOND / PIT_HZ)
            .max(u128::from(now.0) + 1);
        i64::try_from(time).unwrap_or(INACTIVE)
    }

    fn latch_count(&mut self, now: PitInstant) {
        if self.count_latched == 0 {
            self.latched_count = self.counter(now);
            self.count_latched = self.rw_mode;
        }
    }

    fn read_counter(&mut self, now: PitInstant) -> u8 {
        if self.status_latched != 0 {
            self.status_latched = 0;
            return self.status;
        }
        if self.count_latched != 0 {
            let value = self.latched_count.to_le_bytes();
            return match core::mem::take(&mut self.count_latched) {
                2 => value[1],
                3 => {
                    self.count_latched = 2;
                    value[0]
                }
                _ => value[0],
            };
        }
        let value = self.counter(now).to_le_bytes();
        match self.read_state {
            2 => value[1],
            3 => {
                self.read_state = 4;
                value[0]
            }
            4 => {
                self.read_state = 3;
                value[1]
            }
            _ => value[0],
        }
    }

    /// Returns true when the write actually loaded a new count.
    fn write_counter(&mut self, value: u8, now: PitInstant) -> bool {
        let count = match self.write_state {
            2 => u16::from(value) << 8,
            3 => {
                self.write_latch = value;
                self.write_state = 4;
                return false;
            }
            4 => {
                self.write_state = 3;
                u16::from_le_bytes([self.write_latch, value])
            }
            _ => u16::from(value),
        };
        self.count = if count == 0 { 65_536 } else { i32::from(count) };
        self.count_load_time = now.0 as i64;
        true
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct PitState {
        irq_disabled: u32,
        pub channels: [PitChannelState; 3],
        irq_deadline: i64,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PitFault {
    IrqDisabled(u32),
    Channel { index: u8 },
    Deadline(i64),
    Speaker { data_on: u8, refresh: u8 },
}

fn rejected<E>(fault: PitFault) -> SnapError<PcStateFault, E> {
    SnapError::Rejected(PcStateFault::Pit(fault))
}

impl PitState {
    /// On load QEMU reads the last copy into channel zero's deadline.
    pub fn next_irq_transition(&self) -> Option<PitInstant> {
        u64::try_from(self.irq_deadline).ok().map(PitInstant)
    }

    pub fn irq_enabled(&self) -> bool {
        self.irq_disabled == 0
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let state = <Self as Wire>::read(source)?;
        if state.irq_disabled > 1 {
            return Err(rejected(PitFault::IrqDisabled(state.irq_disabled)));
        }
        for (index, channel) in state.channels.iter().enumerate() {
            if !(1..=65_536).contains(&channel.count)
                || channel.mode > 7
                || channel.rw_mode > 3
                || channel.read_state > 4
                || channel.write_state > 4
                || channel.count_latched > 3
                || channel.status_latched > 1
                || channel.gate > 1
                || channel.bcd > 1
                || channel.count_load_time < 0
                || channel.next_transition < INACTIVE
            {
                return Err(rejected(PitFault::Channel { index: index as u8 }));
            }
        }
        if state.irq_deadline < INACTIVE {
            return Err(rejected(PitFault::Deadline(state.irq_deadline)));
        }
        reject_subsection(source, b"i8254")?;
        Ok(state)
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.write(target)
    }
}

wire_state! {
    /// The two extra latches visible through port 0x61.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PcSpeakerState {
        data_on: u8,
        refresh: u8,
    }
}

impl PcSpeakerState {
    pub const fn data_enabled(self) -> bool {
        self.data_on != 0
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let state = <Self as Wire>::read(source)?;
        if state.data_on > 1 || state.refresh & !0x10 != 0 {
            return Err(rejected(PitFault::Speaker {
                data_on: state.data_on,
                refresh: state.refresh,
            }));
        }
        reject_subsection(source, b"pcspk")?;
        Ok(state)
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.write(target)
    }
}

fn reject_subsection<R: SnapRead>(
    source: &mut SectionReader<R>,
    name: &[u8],
) -> PcStateResult<(), R::Error> {
    if let Some(subsection) = read_subsection(source, name)? {
        return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
            subsection,
        }));
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct QemuPitRuntime {
    state: PitState,
    speaker: PcSpeakerState,
    source: PitInstant,
    native: VmClock,
}

impl QemuPitRuntime {
    fn capture(&self) -> PcPitCapture {
        PcPitCapture {
            counters: self.state.clone(),
            speaker: self.speaker,
        }
    }

    fn now(&self, clock: VmClock) -> PitInstant {
        let elapsed = clock
            .now()
            .ticks()
            .saturating_sub(self.native.now().ticks());
        let ns = u128::from(elapsed) * NS_PER_SECOND / u128::from(self.native.rate().get());
        PitInstant((u128::from(self.source.0) + ns).min(i64::MAX as u128) as u64)
    }

    fn native_tick(&self, source: PitInstant) -> Option<u64> {
        let elapsed = u128::from(source.0.saturating_sub(self.source.0));
        let ticks = (elapsed * u128::from(self.native.rate().get())).div_ceil(NS_PER_SECOND);
        self.native
            .now()
            .ticks()
            .checked_add(u64::try_from(ticks).ok()?)
    }

    pub(crate) fn reset(&mut self, ctx: &mut DeviceCtx<'_>, key: TimerKey) {
        let now = self.now(ctx.clock);
        for (index, channel) in self.state.channels.iter_mut().enumerate() {
            channel.mode = 3;
            channel.gate = u8::from(index != 2);
            channel.count_load_time = now.0 as i64;
            channel.count = 65_536;
        }
        if self.state.irq_enabled() {
            let channel = &mut self.state.channels[0];
            channel.next_transition = channel.next_transition(now);
            self.state.irq_deadline = channel.next_transition;
        }
        self.arm(ctx, key);
    }

    pub(crate) fn set_irq_enabled(
        &mut self,
        enabled: bool,
        ctx: &mut DeviceCtx<'_>,
        key: TimerKey,
    ) {
        self.state.irq_disabled = u32::from(!enabled);
        if enabled {
            self.update_irq(self.now(ctx.clock), ctx);
        }
        self.arm(ctx, key);
    }

    /// QEMU's PIT window accepts aligned accesses and splits them into byte
    /// operations. The speaker has its own one-register window.
    fn byte_ports(
        port: IoPort,
        width: rusty_box_devices::api::IoLen,
    ) -> impl Iterator<Item = IoPort> {
        let bytes = u16::from(width.bytes());
        let speaker = port == PIT_SYSTEM_CONTROL_B;
        let count = if speaker || port.get().is_multiple_of(bytes) {
            bytes
        } else {
            0
        };
        (0..count).map(move |offset| {
            if speaker {
                port
            } else {
                IoPort::new(port.get() + offset)
            }
        })
    }

    pub(crate) fn read(
        &mut self,
        port: IoPort,
        width: rusty_box_devices::api::IoLen,
        clock: VmClock,
    ) -> u32 {
        let now = self.now(clock);
        let mut bytes = [0; 4];
        for (port, byte) in Self::byte_ports(port, width).zip(&mut bytes) {
            *byte = self.read_byte(port, now);
        }
        u32::from_le_bytes(bytes)
    }

    fn read_byte(&mut self, port: IoPort, now: PitInstant) -> u8 {
        match port {
            PIT_COUNTER0 => self.state.channels[0].read_counter(now),
            PIT_COUNTER1 => self.state.channels[1].read_counter(now),
            PIT_COUNTER2 => self.state.channels[2].read_counter(now),
            PIT_CONTROL => 0,
            PIT_SYSTEM_CONTROL_B => {
                self.speaker.refresh ^= 0x10;
                self.state.channels[2].gate
                    | (self.speaker.data_on << 1)
                    | self.speaker.refresh
                    | (u8::from(self.state.channels[2].output(now)) << 5)
            }
            _ => 0xFF,
        }
    }

    pub(crate) fn write(
        &mut self,
        port: IoPort,
        value: u32,
        width: rusty_box_devices::api::IoLen,
        ctx: &mut DeviceCtx<'_>,
        key: TimerKey,
    ) {
        let now = self.now(ctx.clock);
        for (port, byte) in Self::byte_ports(port, width).zip(value.to_le_bytes()) {
            self.write_byte(port, byte, now, ctx, key);
        }
    }

    fn write_byte(
        &mut self,
        port: IoPort,
        value: u8,
        now: PitInstant,
        ctx: &mut DeviceCtx<'_>,
        key: TimerKey,
    ) {
        match port {
            PIT_COUNTER0 => {
                if self.state.channels[0].write_counter(value, now) && self.state.irq_enabled() {
                    self.update_irq(now, ctx);
                    self.arm(ctx, key);
                }
            }
            PIT_COUNTER1 => {
                self.state.channels[1].write_counter(value, now);
            }
            PIT_COUNTER2 => {
                self.state.channels[2].write_counter(value, now);
            }
            PIT_CONTROL => self.write_control(value, now),
            PIT_SYSTEM_CONTROL_B => {
                self.speaker.data_on = (value >> 1) & 1;
                let channel = &mut self.state.channels[2];
                let gate = value & 1;
                if channel.gate < gate && matches!(channel.mode, 1 | 2 | 3 | 5) {
                    channel.count_load_time = now.0 as i64;
                }
                channel.gate = gate;
            }
            _ => {}
        }
    }

    fn write_control(&mut self, value: u8, now: PitInstant) {
        let select = usize::from(value >> 6);
        let access = (value >> 4) & 3;
        if select == 3 {
            for (index, channel) in self.state.channels.iter_mut().enumerate() {
                if value & (2 << index) != 0 {
                    if value & 0x20 == 0 {
                        channel.latch_count(now);
                    }
                    if value & 0x10 == 0 && channel.status_latched == 0 {
                        channel.status = (u8::from(channel.output(now)) << 7)
                            | (channel.rw_mode << 4)
                            | (channel.mode << 1)
                            | channel.bcd;
                        channel.status_latched = 1;
                    }
                }
            }
        } else {
            let channel = &mut self.state.channels[select];
            if access == 0 {
                channel.latch_count(now);
            } else {
                channel.rw_mode = access;
                channel.read_state = access;
                channel.write_state = access;
                channel.mode = (value >> 1) & 7;
                channel.bcd = value & 1;
            }
        }
    }

    fn update_irq(&mut self, now: PitInstant, ctx: &mut DeviceCtx<'_>) {
        let channel = &mut self.state.channels[0];
        let output = channel.output(now);
        ctx.irq.set_level(IrqLine(0), output);
        channel.next_transition = channel.next_transition(now);
        self.state.irq_deadline = channel.next_transition;
    }

    pub(crate) fn fire(&mut self, ctx: &mut DeviceCtx<'_>, key: TimerKey) {
        if self.state.irq_enabled() {
            let now = self.now(ctx.clock);
            for _ in 0..MAX_TRANSITIONS_PER_CALLBACK {
                let Some(deadline) = self
                    .state
                    .next_irq_transition()
                    .filter(|deadline| *deadline <= now)
                else {
                    break;
                };
                // QEMU samples at the stored transition, even if the host
                // scheduler's next tick spans two transitions.
                self.update_irq(deadline, ctx);
            }
        }
        // A checkpoint can carry overdue edges. If a batch leaves some to
        // replay, the next scheduler tick resumes at the still-pending edge.
        self.arm(ctx, key);
    }

    fn arm(&self, ctx: &mut DeviceCtx<'_>, key: TimerKey) {
        let deadline = self
            .state
            .next_irq_transition()
            .and_then(|at| self.native_tick(at));
        match deadline.filter(|_| self.state.irq_enabled()) {
            Some(tick) => ctx
                .timers
                .arm_oneshot_ticks(key, tick.saturating_sub(ctx.clock.now().ticks()).max(1)),
            None => ctx.timers.cancel(key),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PitRestoreFault {
    #[error("the PIT scheduler owner is unavailable")]
    TimerOwner,
    #[error("a channel count starts after the saved virtual clock")]
    ClockAnchor,
    #[error("the saved PIT deadline {deadline:?} predates its last count load {count_loaded:?}")]
    DeadlineBeforeCountLoad {
        deadline: PitInstant,
        count_loaded: PitInstant,
    },
    #[error("the destination PIT scheduler cannot represent the saved deadline")]
    DeadlineRange,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PcPitCapture {
    pub counters: PitState,
    pub speaker: PcSpeakerState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PitCaptureFault {
    #[error("the PIT does not have a restored QEMU clock")]
    ClockOrigin,
    #[error("the PIT scheduler owner is unavailable")]
    TimerOwner,
    #[error("the PIT scheduler disagrees with the recorded QEMU deadline")]
    TimerDeadline,
}

impl<T: Instrumentation> Emulator<T> {
    /// Capture QEMU's PIT counters and speaker latches at a committed boundary.
    pub fn capture_qemu_pit(&self) -> Result<PcPitCapture, PitCaptureFault> {
        let pit = &self.device_manager.pit;
        let runtime = pit.qemu_runtime().ok_or(PitCaptureFault::ClockOrigin)?;
        let capture = runtime.capture();
        let handle = pit
            .timer_handle()
            .filter(|&timer| timer != 0 && timer < self.pc_system.num_timers())
            .ok_or(PitCaptureFault::TimerOwner)?;
        let armed =
            capture.counters.irq_enabled() && capture.counters.next_irq_transition().is_some();
        let expected = capture
            .counters
            .next_irq_transition()
            .filter(|_| armed)
            .map(|deadline| {
                runtime
                    .native_tick(deadline)
                    .map(|tick| tick.saturating_sub(self.pc_system.time_ticks()).max(1))
                    .ok_or(PitCaptureFault::TimerDeadline)
            })
            .transpose()?;
        if self.devices.has_pending_boundary_work()
            || self.pc_system.has_fired_timers()
            || self.pc_system.is_timer_active(handle) != armed
            || self.pc_system.timer_countdown(handle) != expected.unwrap_or(0)
        {
            return Err(PitCaptureFault::TimerDeadline);
        }
        Ok(capture)
    }

    /// Install QEMU's counter and speaker latches and arm its saved IRQ0
    /// deadline on the existing PIT owner. The PIC/IOAPIC retain their own
    /// restored IRQ0 level until the first PIT callback.
    pub fn restore_qemu_pit(
        &mut self,
        saved: &PitState,
        speaker: PcSpeakerState,
        source: PitInstant,
    ) -> Result<(), PitRestoreFault> {
        if source.0 > i64::MAX as u64
            || saved
                .channels
                .iter()
                .any(|channel| channel.count_load_time as u64 > source.0)
        {
            return Err(PitRestoreFault::ClockAnchor);
        }
        let clock = self.pc_system.clock_at(self.pc_system.time_ticks());
        let pit = &mut self.device_manager.pit;
        let handle = pit.timer_handle().ok_or(PitRestoreFault::TimerOwner)?;
        let runtime = QemuPitRuntime {
            state: saved.clone(),
            speaker,
            source,
            native: clock,
        };
        if let Some(deadline) = saved.next_irq_transition().filter(|_| saved.irq_enabled()) {
            let count_loaded = PitInstant(saved.channels[0].count_load_time as u64);
            if deadline < count_loaded {
                return Err(PitRestoreFault::DeadlineBeforeCountLoad {
                    deadline,
                    count_loaded,
                });
            }
            // QEMU restores the pending deadline even when its clock has
            // already passed it. The scheduler arms it for the next tick.
            let tick = runtime
                .native_tick(deadline)
                .ok_or(PitRestoreFault::DeadlineRange)?;
            self.pc_system
                .activate_timer_at_ticks(handle, tick, Repeat::Once)
                .map_err(|_| PitRestoreFault::DeadlineRange)?;
        } else {
            self.pc_system
                .deactivate_timer(handle)
                .map_err(|_| PitRestoreFault::TimerOwner)?;
        }
        pit.enable_irq(saved.irq_enabled());
        pit.activate_qemu_timing(runtime);
        self.device_manager.irq_mut().pic_mut().use_qemu_inputs();
        for port in [
            PIT_COUNTER0,
            PIT_COUNTER1,
            PIT_COUNTER2,
            PIT_CONTROL,
            PIT_SYSTEM_CONTROL_B,
        ] {
            self.devices
                .register_io_handler(crate::iodev::DevSlot::PIT, port, "8254 PIT", 0x7);
        }
        Ok(())
    }
}
