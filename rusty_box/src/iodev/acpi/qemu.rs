use rusty_box_core::time::{VmClock, VmInstant};
use rusty_box_devices::api::{DeviceCtx, IrqLine};
use rusty_box_devices::pci::{ConfigOffset, ConfigValue};

use super::{
    AcpiWriteEffects, BxAcpiCtrl, PM_FREQ, PmControl, PmStatus, QEMU_GPE_BASE, SmBusState,
};
use crate::iodev::IoPort;
use crate::qemu_state::{
    AcpiGpeState, AcpiPmRegisters, AcpiPmTimer, ApmState, I2cBusState, PcPmCapture,
    PiixPmRegisters, PiixPmState, PmCaptureFault, PmSmbusState, QemuVirtualClockDeadline,
    SMBUS_EEPROM_BASE, SMBUS_EEPROM_SLOTS, SmbusEepromState, SmbusMigrationLatches,
};

const NANOS_PER_SECOND: u64 = 1_000_000_000;
const PM_OVERFLOW: u64 = 1 << 23;
const SMBUS_BLOCK_BYTES: usize = 32;
const HOST_BUSY: u8 = 1;
const HOST_INTERRUPT: u8 = 1 << 1;
const DEVICE_ERROR: u8 = 1 << 2;
const KILL_FAILED: u8 = 1 << 4;
const BYTE_DONE: u8 = 1 << 7;
const INTERRUPT_ENABLE: u8 = 1;
const KILL: u8 = 1 << 1;
const LAST_BYTE: u8 = 1 << 5;
const START: u8 = 1 << 6;
const BLOCK_BUFFER: u8 = 1 << 1;

#[derive(Debug)]
pub(super) struct QemuPmRuntime {
    source: QemuVirtualClockDeadline,
    destination: VmClock,
    gpe: [u8; 4],
    smbus: QemuSmbus,
}

impl QemuPmRuntime {
    fn new(
        saved: &PiixPmState,
        source: QemuVirtualClockDeadline,
        destination: VmClock,
        eeprom: &[Option<SmbusEepromState>; SMBUS_EEPROM_SLOTS],
    ) -> Self {
        let status = saved.gpe.status.to_le_bytes();
        let enable = saved.gpe.enable.to_le_bytes();
        Self {
            source,
            destination,
            gpe: [status[0], status[1], enable[0], enable[1]],
            smbus: QemuSmbus::new(&saved.smbus, eeprom),
        }
    }

    fn time_at(&self, now: VmInstant) -> u64 {
        let elapsed = now.since(self.destination.now()).ticks();
        self.source.nanoseconds().saturating_add(
            self.destination
                .rate()
                .nanos_at(VmInstant::from_ticks(elapsed)),
        )
    }

    fn timer_ticks(&self, now: VmInstant) -> u64 {
        super::muldiv64(self.time_at(now), PM_FREQ as u32, NANOS_PER_SECOND as u32)
    }

    fn ticks_until(&self, deadline_ns: u64, now: VmInstant) -> u64 {
        let elapsed = deadline_ns.saturating_sub(self.source.nanoseconds());
        let ticks = (u128::from(elapsed) * u128::from(self.destination.rate().get()))
            .div_ceil(u128::from(NANOS_PER_SECOND));
        self.destination
            .now()
            .ticks()
            .saturating_add(u64::try_from(ticks).unwrap_or(u64::MAX))
            .saturating_sub(now.ticks())
            .max(1)
    }
}

#[derive(Debug)]
struct QemuSmbus {
    auxiliary: u8,
    block_data: u8,
    i2c_enabled: bool,
    operation_done: bool,
    deferred: bool,
    streaming_i2c: bool,
    spd: [SmbusEepromState; SMBUS_EEPROM_SLOTS],
}

impl QemuSmbus {
    fn new(saved: &PmSmbusState, eeprom: &[Option<SmbusEepromState>; SMBUS_EEPROM_SLOTS]) -> Self {
        Self {
            auxiliary: saved.auxiliary_control,
            block_data: saved.block_data,
            i2c_enabled: saved.i2c_enabled(),
            operation_done: saved.operation_done(),
            deferred: saved.start_on_status_read(),
            streaming_i2c: false,
            spd: core::array::from_fn(|slot| {
                eeprom[slot]
                    .clone()
                    .unwrap_or_else(|| SmbusEepromState::vacant(slot))
            }),
        }
    }

    fn capture(&self, registers: &SmBusState) -> Result<PmSmbusState, PmCaptureFault> {
        if self.streaming_i2c || (registers.stat & HOST_BUSY != 0 && !self.deferred) {
            return Err(PmCaptureFault::SmbusTransfer);
        }
        Ok(PmSmbusState::capture(
            registers,
            SmbusMigrationLatches {
                auxiliary: self.auxiliary,
                block_data: self.block_data,
                i2c_enabled: self.i2c_enabled,
                operation_done: self.operation_done,
                deferred: self.deferred,
            },
        ))
    }

    fn transaction(&mut self, regs: &mut SmBusState) {
        let address = usize::from((regs.addr >> 1).wrapping_sub(SMBUS_EEPROM_BASE));
        let protocol = (regs.ctl >> 2) & 7;
        let Some(spd) = self.spd.get_mut(address) else {
            regs.stat |= DEVICE_ERROR;
            return;
        };
        if regs.stat & DEVICE_ERROR != 0 {
            return;
        }
        let read = regs.addr & 1 != 0;
        match (protocol, read) {
            (0, _) => {}
            (1, false) => spd.send(regs.cmd, &[]),
            (1, true) => regs.data0 = spd.receive(),
            (2, false) => spd.send(regs.cmd, &[regs.data0]),
            (2, true) => {
                spd.send(regs.cmd, &[]);
                regs.data0 = spd.receive();
            }
            (3, false) => spd.send(regs.cmd, &[regs.data0, regs.data1]),
            (3, true) => {
                spd.send(regs.cmd, &[]);
                regs.data0 = spd.receive();
                regs.data1 = spd.receive();
            }
            (5, false) if self.auxiliary & BLOCK_BUFFER != 0 => {
                if regs.index != regs.data0 {
                    regs.index = 0;
                    regs.stat |= DEVICE_ERROR;
                    return;
                }
                self.finish_block_write(regs);
                return;
            }
            (5, false) => {
                regs.data[0] = self.block_data;
                regs.index = 0;
                regs.stat |= HOST_BUSY | BYTE_DONE;
                self.operation_done = false;
                return;
            }
            (5, true) => {
                if !self.i2c_enabled {
                    spd.send(regs.cmd, &[]);
                }
                let length = if self.i2c_enabled {
                    SMBUS_BLOCK_BYTES
                } else {
                    usize::from(spd.receive())
                };
                let length = if length <= SMBUS_BLOCK_BYTES {
                    length
                } else {
                    0
                };
                for byte in &mut regs.data[..length] {
                    *byte = spd.receive();
                }
                regs.data0 = length as u8;
                regs.index = 0;
                self.operation_done = false;
                if self.auxiliary & BLOCK_BUFFER != 0 {
                    regs.stat |= HOST_INTERRUPT;
                } else {
                    self.block_data = regs.data[0];
                    regs.stat |= HOST_BUSY | BYTE_DONE;
                }
                return;
            }
            (6, _) => {
                spd.send(regs.data1, &[]);
                self.block_data = spd.receive();
                self.streaming_i2c = true;
                self.operation_done = false;
                regs.stat |= HOST_BUSY | BYTE_DONE;
                return;
            }
            _ => {
                regs.stat |= DEVICE_ERROR;
                return;
            }
        }
        regs.stat |= HOST_INTERRUPT;
    }

    fn finish_block_write(&mut self, regs: &mut SmBusState) {
        let address = usize::from((regs.addr >> 1).wrapping_sub(SMBUS_EEPROM_BASE));
        let length = usize::from(regs.data0).min(SMBUS_BLOCK_BYTES);
        if address >= self.spd.len() {
            regs.stat |= DEVICE_ERROR;
            return;
        }
        let start = regs.cmd;
        let spd = &mut self.spd[address];
        if self.i2c_enabled {
            spd.send(start, &regs.data[..length]);
        } else {
            let mut data = [0; SMBUS_BLOCK_BYTES + 1];
            data[0] = length as u8;
            data[1..=length].copy_from_slice(&regs.data[..length]);
            spd.send(start, &data[..=length]);
        }
        if self.auxiliary & BLOCK_BUFFER != 0 {
            regs.index = 0;
        }
        regs.stat = (regs.stat | HOST_INTERRUPT) & !HOST_BUSY;
        self.operation_done = true;
    }

    fn advance_block(&mut self, regs: &mut SmBusState) {
        regs.index = (regs.index + 1) % SMBUS_BLOCK_BYTES as u8;
        if self.streaming_i2c || regs.addr & 1 != 0 {
            self.block_data = if self.streaming_i2c {
                let address = usize::from((regs.addr >> 1).wrapping_sub(SMBUS_EEPROM_BASE));
                self.spd
                    .get_mut(address)
                    .map_or(0xFF, SmbusEepromState::receive)
            } else {
                regs.data[usize::from(regs.index)]
            };
            if regs.ctl & LAST_BYTE != 0 {
                regs.index = 0;
                regs.stat = (regs.stat | HOST_INTERRUPT) & !HOST_BUSY;
                self.streaming_i2c = false;
                self.operation_done = true;
            } else {
                regs.stat |= BYTE_DONE;
            }
        } else if regs.index == regs.data0 {
            self.finish_block_write(regs);
        } else {
            regs.data[usize::from(regs.index)] = self.block_data;
            regs.stat |= BYTE_DONE;
        }
    }

    fn read(&mut self, regs: &mut SmBusState, reg: u8) -> u8 {
        match reg {
            0 => {
                let value = regs.stat;
                if core::mem::take(&mut self.deferred) {
                    regs.stat &= !HOST_BUSY;
                    self.transaction(regs);
                }
                value
            }
            2 => regs.ctl & 0x1F,
            3 => regs.cmd,
            4 => regs.addr,
            5 => regs.data0,
            6 => regs.data1,
            7 if self.auxiliary & BLOCK_BUFFER != 0 && !self.streaming_i2c => {
                if usize::from(regs.index) >= SMBUS_BLOCK_BYTES {
                    regs.index = 0;
                }
                let byte = regs.data[usize::from(regs.index)];
                regs.index += 1;
                if !self.operation_done && regs.index == regs.data0 {
                    self.operation_done = true;
                    regs.index = 0;
                    regs.stat &= !HOST_BUSY;
                }
                byte
            }
            7 => self.block_data,
            0x0D => self.auxiliary,
            _ => 0,
        }
    }

    fn write(&mut self, regs: &mut SmBusState, reg: u8, byte: u8) {
        match reg {
            0 => {
                let advance = regs.stat & byte & BYTE_DONE != 0
                    && !self.operation_done
                    && (self.streaming_i2c || self.auxiliary & BLOCK_BUFFER == 0);
                regs.stat &= !(byte & !HOST_BUSY);
                if advance {
                    self.advance_block(regs);
                }
            }
            2 => {
                regs.ctl = byte & !START;
                if byte & START != 0 {
                    if !self.operation_done {
                        regs.index = 0;
                        self.operation_done = true;
                        self.streaming_i2c = false;
                    }
                    self.deferred = regs.ctl & INTERRUPT_ENABLE == 0;
                    if self.deferred {
                        regs.stat |= HOST_BUSY;
                    } else {
                        self.transaction(regs);
                    }
                }
                if regs.ctl & KILL != 0 {
                    self.operation_done = true;
                    regs.index = 0;
                    regs.stat = (regs.stat | KILL_FAILED) & !HOST_BUSY;
                }
            }
            3 => regs.cmd = byte,
            4 => regs.addr = byte,
            5 => regs.data0 = byte,
            6 => regs.data1 = byte,
            7 => {
                if usize::from(regs.index) >= SMBUS_BLOCK_BYTES {
                    regs.index = 0;
                }
                if self.auxiliary & BLOCK_BUFFER != 0 {
                    regs.data[usize::from(regs.index)] = byte;
                    regs.index += 1;
                } else {
                    self.block_data = byte;
                }
            }
            0x0D => self.auxiliary = byte & 3,
            _ => {}
        }
    }
}

impl BxAcpiCtrl {
    pub(crate) const fn uses_qemu_pm(&self) -> bool {
        self.qemu.is_some()
    }

    pub(crate) fn install_qemu_pm(
        &mut self,
        saved: &PiixPmState,
        source: QemuVirtualClockDeadline,
        clock: VmClock,
        threshold: u64,
        eeprom: &[Option<SmbusEepromState>; SMBUS_EEPROM_SLOTS],
    ) {
        self.pci_conf = *saved.config();
        self.pmsts = saved.registers.status.bits();
        self.pmen = saved.registers.enable.bits();
        self.pmcntrl = saved.registers.control.bits();
        self.tmr_overflow_time = threshold;
        let smbus = &saved.smbus;
        self.smbus = SmBusState {
            stat: smbus.status,
            ctl: smbus.control,
            cmd: smbus.command,
            addr: smbus.address_byte(),
            data0: smbus.data0,
            data1: smbus.data1,
            index: smbus.index.get() as u8,
            data: smbus.data,
        };
        self.qemu = Some(QemuPmRuntime::new(saved, source, clock, eeprom));
        self.update_qemu_sci(clock);
    }

    pub(crate) fn capture_qemu_pm(
        &self,
        apm: ApmState,
        clock: VmClock,
        countdown: Option<u64>,
    ) -> Result<PcPmCapture, PmCaptureFault> {
        let runtime = self.qemu.as_ref().ok_or(PmCaptureFault::Profile)?;
        if self.smi_request_pending
            || self.soft_off_pending
            || self.suspend_to_ram_pending
            || self.reset_request.is_some()
        {
            return Err(PmCaptureFault::PendingWork);
        }
        let threshold =
            i64::try_from(self.tmr_overflow_time).map_err(|_| PmCaptureFault::TimerDeadline)?;
        let expiry = self.overflow_armed().then(|| self.qemu_overflow_ns());
        if expiry.map(|ns| runtime.ticks_until(ns, clock.now())) != countdown {
            return Err(PmCaptureFault::TimerDeadline);
        }
        let deadline = expiry
            .map(i64::try_from)
            .transpose()
            .map_err(|_| PmCaptureFault::TimerDeadline)?;
        let [s0, s1, e0, e1] = runtime.gpe;
        Ok(PcPmCapture {
            controller: PiixPmState::capture(PiixPmRegisters {
                config: self.pci_conf,
                acpi: AcpiPmRegisters {
                    status: PmStatus::from_bits_retain(self.pmsts),
                    enable: super::PmEnable::from_bits_retain(self.pmen),
                    control: PmControl::from_bits_retain(self.pmcntrl),
                },
                apm,
                smbus: runtime.smbus.capture(&self.smbus)?,
                timer: AcpiPmTimer::capture(threshold, deadline),
                gpe: AcpiGpeState {
                    status: u16::from_le_bytes([s0, s1]),
                    enable: u16::from_le_bytes([e0, e1]),
                },
            }),
            bus: I2cBusState::IDLE,
            eeprom: core::array::from_fn(|slot| {
                let state = &runtime.smbus.spd[slot];
                state.accessed().then(|| state.clone())
            }),
        })
    }

    pub(super) fn reset_qemu_pm(&mut self) {
        let runtime = self.qemu.as_mut().expect("QEMU PM profile is active");
        let apmc_enabled = self.pci_conf[0x5B] & 2;
        self.pci_conf[0x58..0x5C].copy_from_slice(&[0, 0, 0, apmc_enabled]);
        self.pci_conf[0x40] = 1;
        self.pci_conf[0x80] = 0;
        self.pm_base = 0;
        self.pmsts = PmStatus::TMROF_STS.bits();
        self.pmen = 0;
        self.pmcntrl = 0;
        self.tmr_overflow_time = 0;
        self.irq9_level = false;
        self.smi_request_pending = false;
        self.soft_off_pending = false;
        self.suspend_to_ram_pending = false;
        self.reset_request = None;
        runtime.gpe = [0; 4];
        runtime.smbus.operation_done = true;
        runtime.smbus.streaming_i2c = false;
        runtime.smbus.deferred = false;
        for eeprom in &mut runtime.smbus.spd {
            eeprom.reset();
        }
        self.smbus.stat = 0;
        self.smbus.index = 0;
    }

    fn qemu_overflow_ns(&self) -> u64 {
        let ns =
            u128::from(self.tmr_overflow_time) * u128::from(NANOS_PER_SECOND) / u128::from(PM_FREQ);
        u64::try_from(ns).unwrap_or(u64::MAX)
    }

    pub(super) fn update_qemu_sci(&mut self, clock: VmClock) {
        let runtime = self.qemu.as_ref().expect("QEMU PM profile is active");
        if runtime.time_at(clock.now()) >= self.qemu_overflow_ns() {
            self.pmsts |= PmStatus::TMROF_STS.bits();
        }
        self.irq9_level =
            self.pmsts & self.pmen & 0x0521 != 0 || runtime.gpe[0] & runtime.gpe[2] != 0;
    }

    pub(super) fn drain_qemu_pm_effects(&mut self, ctx: &mut DeviceCtx<'_>) {
        self.update_qemu_sci(ctx.clock);
        ctx.irq.set_level(IrqLine(9), self.irq9_level);
        let key = Self::overflow_timer_key();
        if self.overflow_armed() {
            let runtime = self.qemu.as_ref().expect("QEMU PM profile is active");
            ctx.timers.arm_oneshot_ticks(
                key,
                runtime.ticks_until(self.qemu_overflow_ns(), ctx.clock.now()),
            );
        } else {
            ctx.timers.cancel(key);
        }
    }

    pub(super) fn read_qemu_pm(&mut self, port: IoPort, length: u8, clock: VmClock) -> u32 {
        self.update_qemu_sci(clock);
        let runtime = self.qemu.as_mut().expect("QEMU PM profile is active");
        let gpe = port.offset_from(QEMU_GPE_BASE) as usize;
        if let Some(bytes) = runtime.gpe.get(gpe..gpe + usize::from(length)) {
            let mut value = [0; 4];
            value[..bytes.len()].copy_from_slice(bytes);
            return u32::from_le_bytes(value);
        }
        let raw = u32::from(port.get());
        if self.pm_base != 0 && raw & 0xFFC0 == self.pm_base {
            let offset = raw & 0x3F;
            return match offset {
                0..=1 => u32::from(self.pmsts >> (8 * offset)),
                2..=3 => u32::from(self.pmen >> (8 * (offset - 2))),
                4..=5 => u32::from(self.pmcntrl >> (8 * (offset - 4))),
                8..=11 => {
                    ((runtime.timer_ticks(clock.now()) & 0xFFFFFF) as u32) >> (8 * (offset - 8))
                }
                _ => u32::MAX,
            };
        }
        if self.sm_base != 0 && raw & 0xFFC0 == self.sm_base {
            return u32::from(runtime.smbus.read(&mut self.smbus, (raw & 0x3F) as u8));
        }
        u32::MAX
    }

    pub(super) fn write_qemu_pm(&mut self, port: IoPort, value: u32, length: u8, clock: VmClock) {
        self.update_qemu_sci(clock);
        let runtime = self.qemu.as_mut().expect("QEMU PM profile is active");
        let gpe = port.offset_from(QEMU_GPE_BASE) as usize;
        if let Some(bytes) = runtime.gpe.get_mut(gpe..gpe + usize::from(length)) {
            for (index, (dest, byte)) in bytes.iter_mut().zip(value.to_le_bytes()).enumerate() {
                if gpe + index < 2 {
                    *dest &= !byte;
                } else {
                    *dest = byte;
                }
            }
            return;
        }
        let raw = u32::from(port.get());
        if self.sm_base != 0 && raw & 0xFFC0 == self.sm_base {
            runtime
                .smbus
                .write(&mut self.smbus, (raw & 0x3F) as u8, value as u8);
            return;
        }
        if self.pm_base == 0 || raw & 0xFFC0 != self.pm_base {
            return;
        }
        let offset = raw & 0x3F;
        let shift = (offset & 1) * 8;
        let mask = (if length == 1 { 0xFF } else { 0xFFFF }) << shift;
        let value = ((value << shift) & mask) as u16;
        match offset {
            0..=1 => {
                if self.pmsts & value & PmStatus::TMROF_STS.bits() != 0 {
                    self.tmr_overflow_time =
                        (runtime.timer_ticks(clock.now()) + PM_OVERFLOW) & !(PM_OVERFLOW - 1);
                }
                self.pmsts &= !value;
            }
            2..=3 => self.pmen = (self.pmen & !(mask as u16)) | value,
            4..=5 => {
                self.pmcntrl =
                    ((self.pmcntrl & !(mask as u16)) | value) & !PmControl::SUS_EN.bits();
                if value & PmControl::SUS_EN.bits() != 0 {
                    match (value >> 10) & 7 {
                        0 | 2 => self.soft_off_pending = true,
                        1 => {
                            self.pmsts |= PmStatus::RSM_STS.bits() | PmStatus::PWRBTN_STS.bits();
                            self.suspend_to_ram_pending = true;
                            self.reset_request = Some(crate::cpu::ResetReason::Hardware);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn write_qemu_pm_pci_config(
        &mut self,
        offset: ConfigOffset,
        value: ConfigValue,
    ) -> AcpiWriteEffects {
        let old = (self.pm_base, self.sm_base);
        crate::iodev::pci::write_qemu_type0_config(&mut self.pci_conf, offset, value);
        let decode = |offset, enabled| {
            if self.pci_conf[enabled] & 1 == 0 {
                0
            } else {
                u32::from(u16::from_le_bytes([
                    self.pci_conf[offset],
                    self.pci_conf[offset + 1],
                ])) & 0xFFC0
            }
        };
        self.pm_base = decode(0x40, 0x80);
        self.sm_base = decode(0x90, 0xD2);
        AcpiWriteEffects {
            pm_base_changed: old.0 != self.pm_base,
            sm_base_changed: old.1 != self.sm_base,
        }
    }
}

#[cfg(test)]
mod tests {
    use rusty_box_core::time::ClockHz;

    use super::*;

    const START_TICK: u64 = 500;
    const SOURCE_NS: u64 = 1_000_000_003;

    fn runtime() -> QemuPmRuntime {
        QemuPmRuntime {
            source: QemuVirtualClockDeadline::from_nanoseconds(SOURCE_NS),
            destination: VmClock::new(
                VmInstant::from_ticks(START_TICK),
                ClockHz::new(1_000_000_000).unwrap(),
            ),
            gpe: [0, 0, 0, 0],
            smbus: QemuSmbus {
                auxiliary: BLOCK_BUFFER,
                block_data: 0,
                i2c_enabled: false,
                operation_done: true,
                deferred: false,
                streaming_i2c: false,
                spd: core::array::from_fn(SmbusEepromState::vacant),
            },
        }
    }

    #[test]
    fn status_read_completes_the_deferred_stock_spd_transaction() {
        let mut smbus = runtime().smbus;
        let mut regs = SmBusState::default();
        smbus.write(&mut regs, 4, 0xA1);
        smbus.write(&mut regs, 3, 0x37);
        smbus.write(&mut regs, 5, 0x95);
        smbus.write(&mut regs, 2, 0x48);
        assert_eq!(smbus.read(&mut regs, 5), 0x95);
        assert_eq!(smbus.read(&mut regs, 0), 1);
        assert_eq!(smbus.read(&mut regs, 0), 2);
        assert_eq!(smbus.read(&mut regs, 5), 0);
    }

    #[test]
    fn the_pm_overflow_becomes_visible_at_the_saved_qemu_clock_phase() {
        let runtime = runtime();
        let rate = runtime.destination.rate();
        let just_before = VmClock::new(VmInstant::from_ticks(START_TICK + 275), rate);
        let expires = VmClock::new(VmInstant::from_ticks(START_TICK + 276), rate);
        let mut acpi = BxAcpiCtrl::new();
        acpi.qemu = Some(runtime);
        acpi.pmen = 1;
        acpi.tmr_overflow_time = 3_579_546;
        assert_eq!(acpi.qemu_overflow_ns(), 1_000_000_279);
        acpi.update_qemu_sci(just_before);
        assert_eq!(acpi.pmsts, 0);
        assert!(!acpi.irq9_level);
        acpi.update_qemu_sci(expires);
        assert_eq!(acpi.pmsts, 1);
        assert!(acpi.irq9_level);
    }
}
