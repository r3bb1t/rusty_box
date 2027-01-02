#[cfg(feature = "std")]
use super::SLOWDOWN_QUANTUM_USEC;
use super::{DeviceClock, Emulator, SliceEngine, StopReason};
use crate::Result;
use crate::cpu::Result as CpuResult;
use crate::cpu::instrumentation::Instrumentation;
use crate::iodev::{DeviceTimerOwner, TimerRequest};
use crate::pc_system::{Activation, Repeat, TimerOwner};

/// Time input for the PC PIT, PM timer and VGA retrace.
#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
pub enum TimerSource {
    /// Follow the machine's virtual tick counter.
    #[default]
    Virtual,
    /// Wait for explicit [`Emulator::advance_external_timers`] calls.
    External,
}

/// Invalid timer inputs are refused before any device changes.
#[derive(Debug, PartialEq, Eq, Clone, Copy, thiserror::Error)]
pub enum TimerInputError {
    #[error("the PC uses virtual timers")]
    VirtualTimers,
    #[error("timer delta must be a whole number of microseconds")]
    FractionalMicrosecond,
    #[error("timer delta exceeds u32::MAX microseconds")]
    TooLarge,
}

/// What one advance of device time did (R0).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DeviceTime {
    /// The wheel's next deadline as an absolute tick, `None` with nothing
    /// armed. What a driver sleeps until.
    pub next_deadline: Option<u64>,
    /// A hardware reset was applied, and the advance was discarded with
    /// everything else the pre-reset machine had queued.
    pub reset_applied: bool,
    /// The machine's stop flag is up, and why. `None` while it is down.
    ///
    /// The same [`StopReason`] a batch reports, so a driver that already
    /// dispatches on one does not learn a second vocabulary for the same
    /// question.
    pub stop: Option<StopReason>,
}

impl<'a, T: Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Supply elapsed time to the PIT, PM timer and VGA between runs.
    /// Use [`TimerSource::External`] and supply the same sequence of whole
    /// microseconds at the same guest boundaries to replay a run.
    pub fn advance_external_timers(
        &mut self,
        elapsed: core::time::Duration,
    ) -> core::result::Result<(), TimerInputError> {
        if self.config.timer_source != TimerSource::External {
            return Err(TimerInputError::VirtualTimers);
        }
        if !elapsed.subsec_nanos().is_multiple_of(1000) {
            return Err(TimerInputError::FractionalMicrosecond);
        }
        let micros = u32::try_from(elapsed.as_micros()).map_err(|_| TimerInputError::TooLarge)?;
        if micros != 0 {
            self.device_manager.advance_realtime(micros);
            let ticks = self.pc_system.time_ticks();
            self.fire_pit_timer(ticks);
            self.fire_acpi_timer(1, ticks);
            self.sync_vga_vertical_timer();
        }
        Ok(())
    }

    /// Advance device time by `elapsed_ticks`, and do everything a scheduler
    /// boundary does with it.
    ///
    /// The same body the interpreter's boundary runs, for a machine whose
    /// guest is not on this thread: the wheel is fed in deadline-sized steps,
    /// so a periodic timer that fell several periods behind fires once per
    /// period it missed rather than once for the whole jump.
    ///
    /// # Errors
    /// Whatever the boundary could not complete — a chipset effect that would
    /// not settle, or a delivery this machine's engine refused.
    pub fn service_device_time(&mut self, elapsed_ticks: u64) -> CpuResult<DeviceTime> {
        let reset_applied = self.service_scheduler_boundary(elapsed_ticks)?;
        self.arm_the_serial_delay_if_owed();
        Ok(DeviceTime {
            next_deadline: self.pc_system.next_timer_deadline_at(),
            reset_applied,
            stop: self.stop_in_force().map(StopReason::from),
        })
    }

    /// How many serial-delay ticks the 8042 has taken.
    ///
    /// The guest-visible consequence of the arming below: a latched byte
    /// reaches the guest only when a tick carries it, so this counter rising
    /// is the evidence that one did. For a driver outside this crate that
    /// needs to assert the host's input actually got in.
    #[must_use]
    pub fn keyboard_serial_ticks(&self) -> u64 {
        self.device_manager.keyboard.serial_fires_seen
    }

    /// Give the 8042 a one-shot when it has something latched, on a machine
    /// that keeps device time on the host's clock (divergence H6).
    ///
    /// **Evaluated here, and not where the guest touches a port (R5).**
    /// `activate_timer` has six callers in `keyboard.rs`, and two of them —
    /// `kbd_enQ` and `mouse_enQ` — are reached when the HOST queues a
    /// keystroke or a mouse packet, which no guest port write passes through.
    /// Arming only on a port write would therefore drop host input entirely
    /// whenever the guest is idle: the byte sits latched, the one-shot is
    /// never armed, and IRQ1 never fires until some unrelated port access
    /// happens to arm it. At an idle shell prompt that is a dead keyboard.
    ///
    /// One site covers all six latch paths and any added later, which a
    /// port-dispatch tail structurally cannot. `fire_keyboard_timer` needs no
    /// special case either: the next service re-arms while
    /// `needs_serial_tick` still holds.
    fn arm_the_serial_delay_if_owed(&mut self) {
        if self.config.device_clock != DeviceClock::HostTime
            || !self.device_manager.keyboard.needs_serial_tick()
        {
            return;
        }
        let Some(handle) = self.device_manager.keyboard.timer_handle() else {
            return;
        };
        // Already counting down: re-arming would push the latched byte further
        // away every time a service ran, which on a busy machine is never
        // delivering it at all.
        if self.pc_system.timer_is_active(handle) {
            return;
        }
        if let Err(error) = self.pc_system.activate_timer_usec(
            handle,
            crate::iodev::keyboard::KBD_SERIAL_DELAY_USEC,
            Repeat::Once,
        ) {
            tracing::error!("failed to arm the 8042 serial-delay one-shot: {error:?}");
        }
    }
}

impl<'a, T: Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Give every device that needs one a slot in the timer wheel, and hand
    /// each device its handle.
    ///
    /// Bochs registers these from the individual device `init` methods
    /// (pit.cc, keyboard.cc, …); here the wheel is machine-owned, so
    /// registration happens once, from device initialisation, and a device
    /// keeps only its handle.
    pub(super) fn register_timer_owners(&mut self) -> Result<()> {
        let pit = self.pc_system.register_timer(
            TimerOwner::Pit,
            0,
            Repeat::Once,
            Activation::Inactive,
            "PIT",
        )?;
        self.device_manager.pit.set_timer_handle(pit);

        let keyboard = self.pc_system.register_timer(
            TimerOwner::Keyboard,
            0,
            Repeat::Once,
            Activation::Inactive,
            "keyboard",
        )?;
        self.device_manager.keyboard.set_timer_handle(keyboard);

        // Bochs hpet.cc init(): one one-shot timer per comparator with the
        // comparator index as its param ("hpet").
        for index in 0..crate::iodev::hpet::HPET_NUM_TIMERS {
            let handle = self.pc_system.register_timer(
                TimerOwner::Hpet(index),
                0,
                Repeat::Once,
                Activation::Inactive,
                "hpet",
            )?;
            self.device_manager.hpet.timer_handles[index] = Some(handle);
        }

        // Bochs vgacore.cc registers a continuous "vga vertical timer" at the
        // vertical-retrace period; it latches the frame's CRTC start address and
        // re-anchors the 0x3DA phase. Armed once the retrace timing is known.
        self.vga_vertical_timer_handle = Some(self.pc_system.register_timer(
            TimerOwner::VgaVertical,
            0,
            Repeat::Once,
            Activation::Inactive,
            "vga vertical timer",
        )?);

        self.device_manager.cmos.periodic_timer_handle = Some(self.pc_system.register_timer(
            TimerOwner::CmosPeriodic,
            0,
            Repeat::Once,
            Activation::Inactive,
            "CMOS periodic",
        )?);
        self.device_manager.cmos.one_second_timer_handle = Some(self.pc_system.register_timer(
            TimerOwner::CmosOneSecond,
            0,
            Repeat::Once,
            Activation::Inactive,
            "CMOS second",
        )?);
        self.device_manager.cmos.uip_timer_handle = Some(self.pc_system.register_timer(
            TimerOwner::CmosUip,
            0,
            Repeat::Once,
            Activation::Inactive,
            "CMOS UIP",
        )?);

        self.device_manager.acpi.overflow_timer_handle = Some(self.pc_system.register_timer(
            TimerOwner::AcpiPmOverflow,
            0,
            Repeat::Once,
            Activation::Inactive,
            "ACPI overflow",
        )?);

        for port_index in 0..self.device_manager.serial.configured_port_count() {
            let handle = self.pc_system.register_timer(
                TimerOwner::SerialFifo(port_index),
                0,
                Repeat::Once,
                Activation::Inactive,
                "serial FIFO",
            )?;
            self.device_manager
                .serial
                .set_fifo_timer_handle(port_index, Some(handle));
            let tx_handle = self.pc_system.register_timer(
                TimerOwner::SerialTx(port_index),
                0,
                Repeat::Once,
                Activation::Inactive,
                "serial TX",
            )?;
            self.device_manager
                .serial
                .set_tx_timer_handle(port_index, Some(tx_handle));
        }

        for (owner, channel) in [
            (TimerOwner::PciIdeCh0, 0usize),
            (TimerOwner::PciIdeCh1, 1usize),
        ] {
            let handle = self.pc_system.register_timer(
                owner,
                0,
                Repeat::Once,
                Activation::Inactive,
                "PIIX IDE",
            )?;
            self.device_manager.ide.bus_master.bmdma[channel].timer_index = Some(handle);
        }

        // Bochs harddrv.cc init registers one "HD/CD seek" timer per
        // configured drive (param = channel<<1 | device). Media may attach
        // after device init here, so all four slots are registered up front;
        // a slot whose drive stays absent simply never activates.
        for channel in 0..2usize {
            for device in 0..2usize {
                let param = (channel << 1) | device;
                let handle = self.pc_system.register_timer(
                    TimerOwner::HdSeek(param),
                    0,
                    Repeat::Once,
                    Activation::Inactive,
                    "HD/CD seek",
                )?;
                self.device_manager.ide.drives.seek_timer_handles[channel][device] = Some(handle);
            }
        }

        for cpu_index in 0..self.cpu_count() {
            let handle = self.pc_system.register_timer(
                TimerOwner::Lapic(cpu_index),
                0,
                Repeat::Once,
                Activation::Inactive,
                "lapic",
            )?;
            self.cpu_mut_at(cpu_index).lapic.timer_handle = Some(handle);
        }

        #[cfg(feature = "std")]
        if self.config.sync_slowdown {
            let handle = self.pc_system.register_timer(
                TimerOwner::Slowdown,
                0,
                Repeat::Once,
                Activation::Inactive,
                "slowdown",
            )?;
            self.slowdown_timer
                .initialize(handle, self.pc_system.time_usec());
            self.pc_system.activate_timer_usec(
                handle,
                SLOWDOWN_QUANTUM_USEC as u32,
                Repeat::Once,
            )?;
        }
        let current_ticks = self.pc_system.time_ticks();
        if !self.device_manager.pit.uses_qemu_timing() {
            self.devices.request_timer_after_usec(
                DeviceTimerOwner::Pit,
                current_ticks,
                self.device_manager.pit.next_event_usec(),
            );
        }
        self.devices
            .apply_cmos_timer_sync(current_ticks, self.device_manager.cmos.timer_sync());
        self.drain_device_timer_requests();
        Ok(())
    }

    pub(super) fn rearm_device_timers_after_hardware_reset(&mut self) {
        let current_ticks = self.pc_system.time_ticks();
        #[cfg(feature = "qemu-state")]
        if let Some(handle) = self.device_manager.floppy.timer_handle {
            if let Err(error) = self.pc_system.deactivate_timer(handle) {
                tracing::error!("failed to cancel floppy result timer: {error:?}");
            }
        }
        for owner in [
            DeviceTimerOwner::Pit,
            DeviceTimerOwner::CmosOneSecond,
            DeviceTimerOwner::CmosUip,
            DeviceTimerOwner::AcpiPmOverflow,
            DeviceTimerOwner::PciIdeCh0,
            DeviceTimerOwner::PciIdeCh1,
        ] {
            self.devices.request_timer(owner, TimerRequest::Deactivate);
        }
        let keep_cmos_periodic = false;
        #[cfg(feature = "qemu-state")]
        let keep_cmos_periodic = keep_cmos_periodic || self.device_manager.cmos.uses_qemu_timing();
        if !keep_cmos_periodic {
            self.devices
                .request_timer(DeviceTimerOwner::CmosPeriodic, TimerRequest::Deactivate);
        }
        // The UARTs' own timers are not touched: Bochs `bx_pc_system_c::Reset`
        // disarms no timer and `bx_serial_c::reset` is empty, so a character
        // in flight or a FIFO timeout pending completes after the reset.

        self.devices.request_timer_after_usec(
            DeviceTimerOwner::Pit,
            current_ticks,
            self.device_manager.pit.next_event_usec(),
        );
        // Bochs keyboard.cc init(): the 8042 timer is CONTINUOUS at the
        // serial_delay period and never stops; (re)start it here where the
        // IPS-based tick conversion is valid.
        //
        // Not on a machine that keeps device time on the HOST's clock
        // (divergence H6). A continuous 150 µs timer is a device deadline
        // every 150 µs, which is a thread that wakes fifty thousand times a
        // second and never sleeps — and it is not what the 8042 needs, since
        // a tick with nothing latched carries nothing. Such a machine arms a
        // ONE-SHOT from `service_device_time` instead, whenever
        // `BxKeyboardC::needs_serial_tick` says there is something to carry.
        if self.config.device_clock == DeviceClock::Ticks {
            if let Some(handle) = self.device_manager.keyboard.timer_handle() {
                if let Err(error) = self.pc_system.activate_timer_usec(
                    handle,
                    crate::iodev::keyboard::KBD_SERIAL_DELAY_USEC,
                    Repeat::Periodic,
                ) {
                    tracing::error!("failed to start the 8042 serial-delay timer: {error:?}");
                }
            }
        }
        // Apply the timer-owner delta the CMOS produced during its own reset
        // (stashed by DeviceManager::reset because it can't reach the timers);
        // fall back to a fresh derivation if reset didn't run this path.
        let cmos_sync = self
            .device_manager
            .cmos_reset_timer_sync
            .take()
            .unwrap_or_else(|| self.device_manager.cmos.timer_sync());
        self.devices.apply_cmos_timer_sync(current_ticks, cmos_sync);
        self.devices.request_timer_after_usec(
            DeviceTimerOwner::AcpiPmOverflow,
            current_ticks,
            self.device_manager
                .acpi
                .overflow_delay_usec(self.pc_system.clock_at(current_ticks)),
        );
        self.drain_device_timer_requests();
        #[cfg(feature = "qemu-state")]
        self.with_pit_ctx(current_ticks, |pit, ctx| pit.reset_qemu_timing(ctx));
        // Bochs hpet.cc reset() queued comparator deactivations and the
        // PIT/RTC pin re-enables — apply them to the fresh machine.
        self.drain_hpet_pending();
    }

    /// Commit the ticks a CPU slice retired to device time.
    ///
    /// # Errors
    /// Whatever the boundary could not complete — a chipset effect that would
    /// not settle, or a refusal by this machine's engine. Propagated rather
    /// than logged: this is the per-slice commit, so it is the path an engine's
    /// refusal takes on every running machine, and a caller that runs on past
    /// one is running a guest whose interrupt was never delivered.
    #[inline]
    pub(super) fn advance_pc_system_after_cpu_ticks(&mut self, ticks: u64) -> CpuResult<()> {
        // On reset the boundary discards `ticks` itself; execution resumes at
        // the reset vector, so both outcomes continue identically here.
        self.service_scheduler_boundary(ticks)?;
        Ok(())
    }

    /// Dispatch timer fires accumulated by `pc_system.tickn()`.
    pub fn dispatch_timer_fires(&mut self) {
        let (owners, counts, count) = self.pc_system.take_fired_timers();
        let current_ticks = self.pc_system.time_ticks();
        let ips = self.config.ips.per_second_u64();
        for entry in 0..count {
            match owners[entry] {
                TimerOwner::NullTimer => {}
                TimerOwner::VgaVertical => {
                    // The wheel entry is the wake-up, not the retrace: the
                    // deadline it wakes for is kept in the clock the card
                    // itself runs on, which may be externally supplied.
                    // Every fire is serviced by
                    // `sync_vga_vertical_timer` at the boundary that follows,
                    // against that clock.
                }
                TimerOwner::PciIdeCh0 => {
                    for _ in 0..counts[entry] {
                        self.device_manager
                            .pci_ide_timer(0, &mut self.pc_system, &mut self.memory);
                    }
                }
                TimerOwner::PciIdeCh1 => {
                    for _ in 0..counts[entry] {
                        self.device_manager
                            .pci_ide_timer(1, &mut self.pc_system, &mut self.memory);
                    }
                }
                TimerOwner::HdSeek(param) => {
                    // Bochs harddrv.cc seek_timer — one-shot; the seek deadline
                    // completes the read command (DRQ/IRQ or BM-DMA start).
                    for _ in 0..counts[entry] {
                        let crate::iodev::devices::DeviceManager { ide, irq, .. } =
                            &mut self.device_manager;
                        ide.seek_timer(param as u8, irq);
                    }
                }
                // The PIT replays its own OUT transitions onto IRQ0 and re-arms
                // itself from inside the callback (Bochs pit.cc handle_timer).
                TimerOwner::Pit => {
                    for _ in 0..counts[entry] {
                        self.fire_pit_timer(current_ticks);
                    }
                }
                TimerOwner::Hpet(index) => {
                    // Bochs hpet.cc timer_handler → hpet_timer(): runs in
                    // emulator context, so the queued IRQ edges and the
                    // comparator re-arm drain immediately.
                    for _ in 0..counts[entry] {
                        let clock = self.pc_system.clock_at(current_ticks);
                        self.device_manager.hpet.set_now(clock);
                        self.device_manager.hpet.timer_fired(index);
                        self.drain_hpet_pending();
                    }
                }
                #[cfg(feature = "qemu-state")]
                TimerOwner::Floppy => {
                    let manager = &mut self.device_manager;
                    if let Some(handle) = manager.floppy.timer_handle {
                        if !self.pc_system.timer_is_active(handle) {
                            manager.floppy.result_timer_fired(&mut manager.irq);
                        }
                    }
                }
                TimerOwner::Keyboard => {
                    // Bochs keyboard.cc timer_handler: the continuous
                    // serial-delay timer runs periodic(1) every fire and
                    // raises whatever IRQs the controller latched since the
                    // previous fire. No rearm — pc_system reloads the period.
                    self.fire_keyboard_timer(counts[entry], current_ticks);
                }
                // The RTC raises IRQ8 and arms its own UIP pulse from inside
                // the callback, as Bochs cmos.cc does.
                TimerOwner::CmosPeriodic => self.fire_cmos_timer(
                    crate::iodev::cmos::BxCmosC::PERIODIC_TIMER_LOCAL,
                    counts[entry],
                    current_ticks,
                ),
                TimerOwner::CmosOneSecond => self.fire_cmos_timer(
                    crate::iodev::cmos::BxCmosC::ONE_SECOND_TIMER_LOCAL,
                    counts[entry],
                    current_ticks,
                ),
                TimerOwner::CmosUip => self.fire_cmos_timer(
                    crate::iodev::cmos::BxCmosC::UIP_TIMER_LOCAL,
                    counts[entry],
                    current_ticks,
                ),
                TimerOwner::AcpiPmOverflow => self.fire_acpi_timer(counts[entry], current_ticks),
                // Both UART timers run through the device API: the device
                // raises its own interrupts and re-arms itself from inside the
                // callback, as Bochs serial.cc tx_timer does.
                TimerOwner::SerialFifo(port_index) => {
                    self.fire_serial_timer(
                        port_index,
                        crate::iodev::serial::BxSerialC::fifo_timer_local(port_index),
                        counts[entry],
                        current_ticks,
                    );
                }
                TimerOwner::SerialTx(port_index) => {
                    self.fire_serial_timer(
                        port_index,
                        crate::iodev::serial::BxSerialC::tx_timer_local(port_index),
                        counts[entry],
                        current_ticks,
                    );
                }
                TimerOwner::Lapic(cpu_index) => {
                    if cpu_index < self.cpu_count() {
                        self.cpu_mut_at(cpu_index).lapic.timer_fired = true;
                        self.refresh_cpu_masks(cpu_index);
                    }
                }
                #[cfg(feature = "std")]
                TimerOwner::Slowdown => {
                    // Only the interactive host paces presentation. Keep
                    // the scheduler's wakeups independent of host load.
                    if let Some(handle) = self.slowdown_timer.timer_handle {
                        if let Err(error) = self.pc_system.activate_timer_usec(
                            handle,
                            SLOWDOWN_QUANTUM_USEC as u32,
                            Repeat::Once,
                        ) {
                            tracing::error!("slowdown timer reactivation failed: {error:?}");
                        }
                    }
                }
            }
        }
    }

    /// Run the VGA's vertical timer up to the present, and keep the wheel
    /// waking the machine for its next half-period.
    ///
    /// Bochs arms `vga_vtimer_id` on `bx_virt_timer`, which owns two clocks and
    /// picks the one `clock: sync=` gave the card at registration. This wheel
    /// runs on emulated time alone, so the deadline is held in the card's own
    /// clock — supplied microseconds in external mode — and the wheel entry
    /// only wakes the machine to look at it. Polled at every scheduler
    /// boundary, which is also every path that can reprogram the CRTC timing.
    pub(super) fn sync_vga_vertical_timer(&mut self) {
        /// Phases replayed in one boundary before the waveform is re-anchored
        /// at the present instead. A machine that stood still longer than a
        /// frame — a large external delta, a restore — has no
        /// missed retraces worth replaying, only a phase to pick up again;
        /// Bochs's realtime timer service clamps its own catch-up the same way.
        const MAX_PHASES_PER_BOUNDARY: u32 = 2;

        let Some(handle) = self.vga_vertical_timer_handle else {
            return;
        };
        let ticks = self.pc_system.time_ticks();
        let ips = self.config.ips.per_second_u64();
        let machine_usec = if ips > 0 {
            (u128::from(ticks) * 1_000_000 / u128::from(ips)) as u64
        } else {
            0
        };
        let now = self.device_manager.vga_clock_usec(machine_usec);

        // Bochs `calculate_retrace_timing()` ends in `start_vertical_timer()`:
        // a guest that reprogrammed the display timing restarts the waveform.
        if let Some(interval) = self.device_manager.vga.take_vertical_timer_restart() {
            self.vga_vertical_deadline_usec = Some(now.saturating_add(u64::from(interval)));
        }

        let was = self.vga_vertical_deadline_usec;
        let mut deadline = was;
        for _ in 0..MAX_PHASES_PER_BOUNDARY {
            let Some(due) = deadline.filter(|due| now >= *due) else {
                break;
            };
            // The deadline, not the reading, anchors the next half-period:
            // Bochs's timer service reports the time the deadline fell on, so
            // the waveform never drifts by however late the boundary came.
            let tick = self.device_manager.vga.vertical_timer(due, ticks);
            deadline = tick
                .next_usec
                .map(|next| due.saturating_add(u64::from(next)));
        }
        if deadline.is_some_and(|due| now >= due) {
            deadline = self
                .device_manager
                .vga
                .vertical_interval_usec()
                .map(|interval| now.saturating_add(u64::from(interval)));
        }
        self.vga_vertical_deadline_usec = deadline;

        let Some(deadline) = deadline else {
            return;
        };
        if was == Some(deadline) && self.pc_system.timer_is_active(handle) {
            return;
        }
        let wait = u32::try_from(deadline.saturating_sub(now))
            .unwrap_or(u32::MAX)
            .max(1);
        match self
            .pc_system
            .activate_timer_usec(handle, wait, Repeat::Once)
        {
            Ok(()) => {}
            Err(error) => {
                tracing::warn!("failed to arm the VGA vertical timer: {error:?}");
            }
        }
    }

    /// Apply the side effects the HPET queued from MMIO context — the calls
    /// Bochs hpet.cc performs synchronously inside its handlers
    /// (`update_irq`, `activate_timer_nsec`, `deactivate_timer`,
    /// `DEV_pit_enable_irq`, `DEV_cmos_enable_irq`, `DEV_MEM_WRITE_PHYSICAL`).
    /// Run `action` against the UART with the same capabilities it receives
    /// during port I/O, so interrupts it raises and timers it arms take effect
    /// immediately instead of being latched for a later boundary.
    pub(super) fn with_serial_ctx<R>(
        &mut self,
        port_index: usize,
        current_ticks: u64,
        action: impl FnOnce(
            &mut crate::iodev::serial::BxSerialC,
            &mut rusty_box_devices::api::DeviceCtx<'_>,
        ) -> R,
    ) -> R {
        let mut handles = crate::iodev::wiring::TimerHandles::default();
        handles.set(
            crate::iodev::serial::BxSerialC::fifo_timer_local(port_index),
            self.device_manager.serial.fifo_timer_handle(port_index),
        );
        handles.set(
            crate::iodev::serial::BxSerialC::tx_timer_local(port_index),
            self.device_manager.serial.tx_timer_handle(port_index),
        );

        let crate::iodev::devices::DeviceManager {
            ref mut serial,
            ref mut irq,
            ..
        } = self.device_manager;
        crate::iodev::wiring::with_device_ctx(
            irq,
            &mut self.pc_system,
            handles,
            current_ticks,
            |ctx| action(serial, ctx),
        )
    }

    /// Service the 8042's continuous serial-delay timer through the device API.
    fn fire_keyboard_timer(&mut self, fires: u32, current_ticks: u64) {
        let crate::iodev::devices::DeviceManager {
            ref mut keyboard,
            ref mut irq,
            ..
        } = self.device_manager;
        crate::iodev::wiring::with_device_ctx(
            irq,
            &mut self.pc_system,
            crate::iodev::wiring::TimerHandles::default(),
            current_ticks,
            |ctx| rusty_box_devices::api::TimedDevice::timer_fired(keyboard, 0, fires, ctx),
        );
    }

    /// Re-evaluate the overflow and SCI on either a scheduled wakeup or a
    /// supplied delta. The next predicted wakeup may be much later.
    fn fire_acpi_timer(&mut self, fires: u32, current_ticks: u64) {
        let mut handles = crate::iodev::wiring::TimerHandles::default();
        handles.set(
            crate::iodev::acpi::BxAcpiCtrl::OVERFLOW_TIMER_LOCAL,
            self.device_manager.acpi.overflow_timer_handle,
        );
        let crate::iodev::devices::DeviceManager {
            ref mut acpi,
            ref mut irq,
            ..
        } = self.device_manager;
        crate::iodev::wiring::with_device_ctx(
            irq,
            &mut self.pc_system,
            handles,
            current_ticks,
            |ctx| {
                rusty_box_devices::api::TimedDevice::timer_fired(
                    acpi,
                    crate::iodev::acpi::BxAcpiCtrl::OVERFLOW_TIMER_LOCAL,
                    fires,
                    ctx,
                )
            },
        );
    }

    /// Service one expiry of the PIT's event timer through the device API.
    fn fire_pit_timer(&mut self, current_ticks: u64) {
        let replaying = self.device_manager.pit.uses_qemu_timing();
        if replaying {
            self.drain_ioapic_deliveries();
        }
        self.with_pit_ctx(current_ticks, |pit, ctx| {
            rusty_box_devices::api::TimedDevice::timer_fired(
                pit,
                crate::iodev::pit::BxPitC::EVENT_TIMER_LOCAL,
                1,
                ctx,
            )
        });
        if replaying {
            // A timer replay can raise several edges between CPU slices.
            self.drain_ioapic_deliveries();
        }
    }

    fn with_pit_ctx(
        &mut self,
        current_ticks: u64,
        apply: impl FnOnce(&mut crate::iodev::pit::BxPitC, &mut rusty_box_devices::api::DeviceCtx<'_>),
    ) {
        let mut handles = crate::iodev::wiring::TimerHandles::default();
        handles.set(
            crate::iodev::pit::BxPitC::EVENT_TIMER_LOCAL,
            self.device_manager.pit.timer_handle,
        );
        let crate::iodev::devices::DeviceManager {
            ref mut pit,
            ref mut irq,
            ..
        } = self.device_manager;
        crate::iodev::wiring::with_device_ctx(
            irq,
            &mut self.pc_system,
            handles,
            current_ticks,
            |ctx| apply(pit, ctx),
        );
    }

    /// Service one expiry of an RTC timer through the device API.
    fn fire_cmos_timer(&mut self, local: u16, fires: u32, current_ticks: u64) {
        let mut handles = crate::iodev::wiring::TimerHandles::default();
        handles.set(
            crate::iodev::cmos::BxCmosC::PERIODIC_TIMER_LOCAL,
            self.device_manager.cmos.periodic_timer_handle,
        );
        handles.set(
            crate::iodev::cmos::BxCmosC::ONE_SECOND_TIMER_LOCAL,
            self.device_manager.cmos.one_second_timer_handle,
        );
        handles.set(
            crate::iodev::cmos::BxCmosC::UIP_TIMER_LOCAL,
            self.device_manager.cmos.uip_timer_handle,
        );
        let crate::iodev::devices::DeviceManager {
            ref mut cmos,
            ref mut irq,
            ..
        } = self.device_manager;
        crate::iodev::wiring::with_device_ctx(
            irq,
            &mut self.pc_system,
            handles,
            current_ticks,
            |ctx| rusty_box_devices::api::TimedDevice::timer_fired(cmos, local, fires, ctx),
        );
    }

    /// Service one expiry of a UART timer.
    fn fire_serial_timer(&mut self, port_index: usize, local: u16, fires: u32, current_ticks: u64) {
        self.with_serial_ctx(port_index, current_ticks, |serial, ctx| {
            rusty_box_devices::api::TimedDevice::timer_fired(serial, local, fires, ctx)
        });
    }

    /// Deliver interrupt and timer work the UART latched outside guest I/O —
    /// a host byte pushed into the receive path leaves the same state a
    /// guest-visible access would. Only a host frontend delivers such bytes,
    /// so this follows `pump_gui_input` behind the `alloc` gate.
    #[cfg(feature = "alloc")]
    pub(super) fn drain_serial_effects(&mut self, port_index: usize, current_ticks: u64) {
        self.with_serial_ctx(port_index, current_ticks, |serial, ctx| {
            serial.drain_pending_effects(ctx, port_index)
        });
    }

    fn apply_hpet_legacy_gates(
        &mut self,
        pending: &crate::iodev::hpet::HpetPending,
        qemu_legacy: bool,
    ) {
        if let Some(enabled) = pending.pit_irq_gate {
            self.with_pit_ctx(self.pc_system.time_ticks(), |pit, ctx| {
                if qemu_legacy && enabled {
                    ctx.irq.set_level(rusty_box_devices::api::IrqLine(0), false);
                }
                pit.set_irq_gate(enabled, ctx);
                if qemu_legacy {
                    if !enabled {
                        ctx.irq.set_level(rusty_box_devices::api::IrqLine(0), false);
                    } else if !pit.uses_qemu_timing() {
                        pit.publish_native_irq0(ctx);
                    }
                }
            });
        }
        if let Some(enabled) = pending.cmos_irq_gate {
            self.device_manager.cmos.enable_irq(enabled);
            let qemu_rtc = qemu_legacy;
            #[cfg(feature = "qemu-state")]
            let qemu_rtc = qemu_rtc || self.device_manager.cmos.uses_qemu_timing();
            if qemu_rtc {
                let level = enabled && self.device_manager.cmos.irq_source_asserted();
                self.device_manager
                    .irq
                    .set_isa_level(rusty_box_devices::api::IrqLine(8), level);
            }
        }
    }

    /// Comparator deadlines were pre-anchored at the access instant, so the
    /// drain point does not shift them.
    pub(super) fn drain_hpet_pending(&mut self) {
        if !self.device_manager.hpet.has_pending_work() {
            return;
        }
        let pending = self.device_manager.hpet.take_pending();
        let qemu_legacy =
            self.device_manager.hpet.qemu_mode() || self.device_manager.pit.uses_qemu_timing();
        if !qemu_legacy {
            self.apply_hpet_legacy_gates(&pending, false);
        }
        for &(route, level) in &pending.irq_ops[..pending.irq_op_count] {
            if route < 16 {
                // Bochs DEV_pic_raise_irq/DEV_pic_lower_irq: the legacy PIC
                // call also forwards the edge to the IOAPIC pin.
                self.device_manager
                    .irq
                    .set_isa_level(rusty_box_devices::api::IrqLine(route), level);
            } else if route < 24 {
                // GSI 16..23 exist only as IOAPIC pins here. PERMANENTLY
                // RATIFIED Bochs deviation (user decision 2026-07-25) — this
                // is a closed item, not an open one. Bochs update_irq() routes
                // EVERY HPET pin through bx_pic_c::raise_irq(route,
                // BX_IRQ_TYPE_ISA), whose unbounded `(irq_no < 8) ? master :
                // slave` indexing reads slave IRQ_in[route & 7] for route >= 16
                // — an out-of-range access that spuriously asserts ISA IRQ
                // 8..15 (e.g. route 20 -> IRQ12) AND can trip its
                // `BX_PANIC("ISA IRQ %d lost")` host abort. rusty_box declines
                // to reproduce that hardware bug (a phantom ISA edge + possible
                // host crash) and delivers only the architecturally correct
                // IOAPIC pin. Per CLAUDE.md, correctness trumps Bochs
                // literalness for a buggy/non-safe construct.
                self.device_manager.irq.set_ioapic_pin(route, level);
            } else {
                tracing::error!("HPET: interrupt route {route} beyond IOAPIC pins");
            }
        }
        for &(address, value) in &pending.fsb_writes[..pending.fsb_write_count] {
            // Bochs update_irq FSB path: DEV_MEM_WRITE_PHYSICAL of the
            // 32-bit message. Bochs never advertises the FSB capability bit,
            // so guests do not normally reach this.
            let mut bytes = value.to_le_bytes();
            match self.memory.write_physical_page(
                // DEV_MEM_WRITE_PHYSICAL — a device access, so it must not see
                // SMRAM (Bochs memory.cc `cpu == NULL`).
                crate::memory::CpuMemoryPolicy::device(),
                address,
                bytes.len(),
                &mut bytes,
            ) {
                Ok(crate::memory::PhysAccess::Done) => {}
                // A device writing into another device's window. Bochs would
                // recurse into the target's handler from inside the memory
                // write; the routing is explicit here instead.
                Ok(crate::memory::PhysAccess::Mmio(hit)) => {
                    // Through the same choke point a guest access takes, so
                    // the two cannot disagree about how a token is routed.
                    // Time is the wheel's, because this runs at the boundary
                    // rather than inside a batch.
                    let now_ticks = self.pc_system.time_ticks();
                    if !self.devices.mmio_write(
                        hit,
                        bytes.len() as u32,
                        &bytes,
                        now_ticks,
                        &mut self.pc_system,
                        &mut self.device_manager,
                    ) {
                        tracing::error!(
                            "HPET: FSB message to {address:#x} routed to a slot with no device"
                        );
                    }
                }
                Err(error) => {
                    tracing::error!("HPET: FSB message write to {address:#x} failed: {error:?}");
                }
            }
        }
        if qemu_legacy {
            // QEMU updates comparator routes before handing IRQ0 and IRQ8
            // between the HPET and the legacy devices.
            self.apply_hpet_legacy_gates(&pending, true);
        }
        for (index, op) in pending.timer_ops.iter().enumerate() {
            let (Some(op), Some(handle)) =
                (op.as_ref(), self.device_manager.hpet.timer_handles[index])
            else {
                continue;
            };
            let result = match op {
                crate::iodev::hpet::HpetTimerOp::ArmAtTicks(deadline) => self
                    .pc_system
                    .activate_timer_at_ticks(handle, *deadline, Repeat::Once),
                crate::iodev::hpet::HpetTimerOp::Deactivate => {
                    self.pc_system.deactivate_timer(handle)
                }
            };
            if let Err(error) = result {
                tracing::error!("HPET: comparator {index} timer update failed: {error:?}");
            }
        }
    }

    /// Apply fixed I/O owner requests after the raw device manager pointer has
    /// been cleared. Phase 2 owns the already registered IDE channels; later
    /// owners retain their table slots until Phase 3 registers their handles.
    pub(crate) fn drain_device_timer_requests(&mut self) {
        // I/O raises the boundary request to say it queued timer work, and this
        // is the boundary that services it — so the request is answered here,
        // not dropped. Nothing can raise it between the two halves: a device
        // timer callback reaches `request_timer`, never the port bus.
        let requests = self.devices.take_boundary_timer_requests();
        let owners = [
            (
                DeviceTimerOwner::Pit,
                self.device_manager.pit.timer_handle(),
                "PIT",
            ),
            (
                DeviceTimerOwner::Keyboard,
                self.device_manager.keyboard.timer_handle(),
                "keyboard",
            ),
            (
                DeviceTimerOwner::CmosPeriodic,
                self.device_manager.cmos.periodic_timer_handle,
                "CMOS periodic",
            ),
            (
                DeviceTimerOwner::CmosOneSecond,
                self.device_manager.cmos.one_second_timer_handle,
                "CMOS one-second",
            ),
            (
                DeviceTimerOwner::CmosUip,
                self.device_manager.cmos.uip_timer_handle,
                "CMOS UIP",
            ),
            (
                DeviceTimerOwner::AcpiPmOverflow,
                self.device_manager.acpi.overflow_timer_handle,
                "ACPI PM overflow",
            ),
            (
                DeviceTimerOwner::PciIdeCh0,
                self.device_manager.ide.bus_master.bmdma[0].timer_index,
                "BM-DMA ch0",
            ),
            (
                DeviceTimerOwner::PciIdeCh1,
                self.device_manager.ide.bus_master.bmdma[1].timer_index,
                "BM-DMA ch1",
            ),
            (
                DeviceTimerOwner::HdSeek(0),
                self.device_manager.ide.drives.seek_timer_handles[0][0],
                "HD/CD seek 0-0",
            ),
            (
                DeviceTimerOwner::HdSeek(1),
                self.device_manager.ide.drives.seek_timer_handles[0][1],
                "HD/CD seek 0-1",
            ),
            (
                DeviceTimerOwner::HdSeek(2),
                self.device_manager.ide.drives.seek_timer_handles[1][0],
                "HD/CD seek 1-0",
            ),
            (
                DeviceTimerOwner::HdSeek(3),
                self.device_manager.ide.drives.seek_timer_handles[1][1],
                "HD/CD seek 1-1",
            ),
        ];

        for (owner, handle, label) in owners {
            let Some(handle) = handle else {
                continue;
            };
            match requests.get(owner) {
                TimerRequest::Unchanged => {}
                TimerRequest::Deactivate => {
                    if let Err(error) = self.pc_system.deactivate_timer(handle) {
                        tracing::error!("{label}: timer deactivation failed: {error:?}");
                    }
                }
                TimerRequest::Activate {
                    deadline_ticks,
                    period_ticks,
                    repeat,
                } => {
                    let result = self.pc_system.activate_timer_at_ticks_with_period(
                        handle,
                        deadline_ticks,
                        period_ticks,
                        repeat,
                    );
                    if let Err(error) = result {
                        tracing::error!("{label}: timer activation failed: {error:?}");
                    }
                }
            }
        }
    }
}
