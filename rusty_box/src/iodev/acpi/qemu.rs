use rusty_box_core::time::{VmClock, VmInstant};
use rusty_box_devices::api::{DeviceCtx, IrqLine};
use rusty_box_devices::pci::{ConfigOffset, ConfigValue};

use super::{
    AcpiWriteEffects, BxAcpiCtrl, PM_FREQ, PmControl, PmStatus, QEMU_CPU_HOTPLUG_BASE,
    QEMU_CPU_HOTPLUG_PORT_COUNT, QEMU_GPE_BASE, SmBusState,
};
use crate::iodev::IoPort;
use crate::qemu_state::{
    AcpiGpeState, AcpiPmRegisters, AcpiPmTimer, ApmState, I2cBusState, PcCpuTopology, PcPmCapture,
    PiixPmRegisters, PiixPmState, PmCaptureFault, PmSmbusState, QemuCpuSlotController,
    QemuVirtualClockDeadline, SMBUS_EEPROM_BASE, SMBUS_EEPROM_SLOTS, SmbusEepromState,
    SmbusMigrationLatches,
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
pub(crate) struct QemuPmRuntime {
    source: QemuVirtualClockDeadline,
    destination: VmClock,
    gpe: [u8; 4],
    smbus: QemuSmbus,
    cpu_slots: QemuCpuSlotController,
}

impl QemuPmRuntime {
    pub(crate) fn new(
        saved: &PiixPmState,
        source: QemuVirtualClockDeadline,
        destination: VmClock,
        active_eeprom: Option<usize>,
        eeprom: &[Option<SmbusEepromState>; SMBUS_EEPROM_SLOTS],
        topology: PcCpuTopology,
    ) -> Self {
        let status = saved.gpe.status.to_le_bytes();
        let enable = saved.gpe.enable.to_le_bytes();
        Self {
            source,
            destination,
            gpe: [status[0], status[1], enable[0], enable[1]],
            smbus: QemuSmbus::new(&saved.smbus, active_eeprom, eeprom),
            cpu_slots: QemuCpuSlotController::new(topology, &saved.cpu_hotplug),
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
    // A repeated START keeps the existing selection, independently of SMBHSTADD.
    selected_eeproms: u8,
    broadcast: bool,
    spd: [SmbusEepromState; SMBUS_EEPROM_SLOTS],
}

impl QemuSmbus {
    fn new(
        saved: &PmSmbusState,
        active_eeprom: Option<usize>,
        eeprom: &[Option<SmbusEepromState>; SMBUS_EEPROM_SLOTS],
    ) -> Self {
        Self {
            auxiliary: saved.auxiliary_control,
            block_data: saved.block_data,
            i2c_enabled: saved.i2c_enabled(),
            operation_done: saved.operation_done(),
            deferred: saved.start_on_status_read(),
            streaming_i2c: saved.reading_i2c_block(),
            selected_eeproms: active_eeprom.map_or(0, |slot| 1 << slot),
            broadcast: false,
            spd: core::array::from_fn(|slot| {
                eeprom[slot]
                    .clone()
                    .unwrap_or_else(|| SmbusEepromState::vacant(slot))
            }),
        }
    }

    fn capture_bus(&self) -> Result<I2cBusState, PmCaptureFault> {
        if self.broadcast {
            return Err(PmCaptureFault::SmbusTransfer);
        }
        Ok(if self.selected_eeproms == 0 {
            I2cBusState::IDLE
        } else {
            I2cBusState::eeprom(self.selected_eeproms.trailing_zeros() as usize)
        })
    }

    fn capture(&self, registers: &SmBusState) -> PmSmbusState {
        PmSmbusState::capture(
            registers,
            SmbusMigrationLatches {
                auxiliary: self.auxiliary,
                block_data: self.block_data,
                i2c_enabled: self.i2c_enabled,
                operation_done: self.operation_done,
                deferred: self.deferred,
                streaming_i2c: self.streaming_i2c,
            },
        )
    }

    fn selected_eeproms(&mut self) -> impl Iterator<Item = &mut SmbusEepromState> {
        let selected = self.selected_eeproms;
        self.spd
            .iter_mut()
            .enumerate()
            .filter_map(move |(slot, spd)| (selected & (1 << slot) != 0).then_some(spd))
    }

    fn start_i2c(&mut self, address: u8, read: bool) -> bool {
        self.broadcast |= address == 0;
        if self.selected_eeproms == 0 {
            self.selected_eeproms = if self.broadcast {
                u8::MAX
            } else {
                let slot = address.wrapping_sub(SMBUS_EEPROM_BASE);
                1_u8.checked_shl(u32::from(slot)).unwrap_or(0)
            };
        }
        for spd in self.selected_eeproms() {
            spd.start(read);
        }
        self.selected_eeproms != 0
    }

    fn send_i2c(&mut self, byte: u8) {
        for spd in self.selected_eeproms() {
            spd.send(byte);
        }
    }

    fn receive_i2c(&mut self) -> u8 {
        if self.broadcast {
            return 0xFF;
        }
        self.selected_eeproms()
            .next()
            .map_or(0xFF, SmbusEepromState::receive)
    }

    fn finish_i2c(&mut self, nack: bool) {
        for spd in self.selected_eeproms() {
            spd.finish(nack);
        }
        self.selected_eeproms = 0;
        self.broadcast = false;
    }

    fn start_i2c_read(&mut self, address: u8, command: Option<u8>) -> bool {
        if let Some(command) = command {
            if !self.start_i2c(address, false) {
                return false;
            }
            self.send_i2c(command);
        }
        self.start_i2c(address, true)
    }

    fn read_i2c<const N: usize>(&mut self, address: u8, command: Option<u8>) -> Option<[u8; N]> {
        if !self.start_i2c_read(address, command) {
            return None;
        }
        let data = core::array::from_fn(|_| self.receive_i2c());
        self.finish_i2c(true);
        Some(data)
    }

    fn write_i2c(&mut self, address: u8, data: &[u8]) -> bool {
        if !self.start_i2c(address, false) {
            return false;
        }
        for &byte in data {
            self.send_i2c(byte);
        }
        self.finish_i2c(false);
        true
    }

    fn transaction(&mut self, regs: &mut SmBusState) {
        if regs.stat & DEVICE_ERROR != 0 {
            return;
        }
        let address = regs.addr >> 1;
        let protocol = (regs.ctl >> 2) & 7;
        let read = regs.addr & 1 != 0;
        let succeeded = match (protocol, read) {
            (0, _) => {
                let started = self.start_i2c(address, read);
                if started {
                    self.finish_i2c(false);
                }
                started
            }
            (1, false) => self.write_i2c(address, &[regs.cmd]),
            (1 | 2, true) => {
                let command = (protocol == 2).then_some(regs.cmd);
                if let Some([byte]) = self.read_i2c(address, command) {
                    regs.data0 = byte;
                    true
                } else {
                    false
                }
            }
            (2, false) => self.write_i2c(address, &[regs.cmd, regs.data0]),
            (3, false) => self.write_i2c(address, &[regs.cmd, regs.data0, regs.data1]),
            (3, true) => match self.read_i2c(address, Some(regs.cmd)) {
                Some([low, high]) => {
                    regs.data0 = low;
                    regs.data1 = high;
                    true
                }
                None => false,
            },
            (5, false) if self.auxiliary & BLOCK_BUFFER != 0 => {
                if regs.index != regs.data0 {
                    regs.index = 0;
                    regs.stat |= DEVICE_ERROR;
                    return;
                }
                regs.index = 0;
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
            (5, true) if self.start_i2c_read(address, (!self.i2c_enabled).then_some(regs.cmd)) => {
                let length = if self.i2c_enabled {
                    SMBUS_BLOCK_BYTES
                } else {
                    usize::from(self.receive_i2c())
                };
                let length = if length <= SMBUS_BLOCK_BYTES {
                    length
                } else {
                    0
                };
                for byte in &mut regs.data[..length] {
                    *byte = self.receive_i2c();
                }
                self.finish_i2c(true);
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
            (6, _) if self.start_i2c_read(address, Some(regs.data1)) => {
                self.block_data = self.receive_i2c();
                self.streaming_i2c = true;
                self.operation_done = false;
                regs.stat |= HOST_BUSY | BYTE_DONE;
                return;
            }
            _ => false,
        };
        regs.stat |= if succeeded {
            HOST_INTERRUPT
        } else {
            DEVICE_ERROR
        };
    }

    fn finish_block_write(&mut self, regs: &mut SmBusState) {
        let address = regs.addr >> 1;
        let length = usize::from(regs.data0).min(SMBUS_BLOCK_BYTES);
        let mut data = [0; SMBUS_BLOCK_BYTES + 2];
        data[0] = regs.cmd;
        let header = if self.i2c_enabled {
            1
        } else {
            data[1] = length as u8;
            2
        };
        data[header..header + length].copy_from_slice(&regs.data[..length]);
        if !self.write_i2c(address, &data[..header + length]) {
            regs.stat |= DEVICE_ERROR;
            return;
        }
        regs.stat = (regs.stat | HOST_INTERRUPT) & !HOST_BUSY;
        self.operation_done = true;
    }

    fn advance_block(&mut self, regs: &mut SmBusState) {
        regs.index += 1;
        if usize::from(regs.index) >= SMBUS_BLOCK_BYTES {
            regs.index = 0;
        }
        if self.streaming_i2c || regs.addr & 1 != 0 {
            self.block_data = if self.streaming_i2c {
                self.receive_i2c()
            } else {
                regs.data[usize::from(regs.index)]
            };
            if regs.ctl & LAST_BYTE != 0 {
                regs.index = 0;
                regs.stat = (regs.stat | HOST_INTERRUPT) & !HOST_BUSY;
                if self.streaming_i2c {
                    self.streaming_i2c = false;
                    self.finish_i2c(true);
                }
                self.operation_done = true;
            } else {
                regs.stat |= BYTE_DONE;
            }
        } else if regs.index == regs.data0 {
            if (regs.ctl >> 2) & 7 == 6 {
                regs.stat |= DEVICE_ERROR;
            } else {
                self.finish_block_write(regs);
            }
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
                        if self.streaming_i2c {
                            self.streaming_i2c = false;
                            self.finish_i2c(false);
                        }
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
        threshold: u64,
        runtime: QemuPmRuntime,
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
        let clock = runtime.destination;
        self.qemu = Some(runtime);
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
            controller: PiixPmState::capture(
                PiixPmRegisters {
                    config: self.pci_conf,
                    acpi: AcpiPmRegisters {
                        status: PmStatus::from_bits_retain(self.pmsts),
                        enable: super::PmEnable::from_bits_retain(self.pmen),
                        control: PmControl::from_bits_retain(self.pmcntrl),
                    },
                    apm,
                    smbus: runtime.smbus.capture(&self.smbus),
                    timer: AcpiPmTimer::capture(threshold, deadline),
                    gpe: AcpiGpeState {
                        status: u16::from_le_bytes([s0, s1]),
                        enable: u16::from_le_bytes([e0, e1]),
                    },
                },
                runtime.cpu_slots.capture()?,
            ),
            bus: runtime.smbus.capture_bus()?,
            eeprom: core::array::from_fn(|slot| {
                let state = &runtime.smbus.spd[slot];
                (state.migration_needed() || runtime.smbus.selected_eeproms & (1 << slot) != 0)
                    .then(|| state.clone())
            }),
        })
    }

    pub(super) fn reset_qemu_pm(&mut self) {
        let Some(runtime) = self.qemu.as_mut() else {
            return;
        };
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
        // PIIX4 resets the EEPROM contents but keeps the SMBus host and transfer latches.
        for eeprom in &mut runtime.smbus.spd {
            eeprom.reset();
        }
    }

    fn qemu_overflow_ns(&self) -> u64 {
        let ns =
            u128::from(self.tmr_overflow_time) * u128::from(NANOS_PER_SECOND) / u128::from(PM_FREQ);
        u64::try_from(ns).unwrap_or(u64::MAX)
    }

    pub(super) fn update_qemu_sci(&mut self, clock: VmClock) {
        let Some(runtime) = self.qemu.as_ref() else {
            return;
        };
        if runtime.time_at(clock.now()) >= self.qemu_overflow_ns() {
            self.pmsts |= PmStatus::TMROF_STS.bits();
        }
        self.irq9_level =
            self.pmsts & self.pmen & 0x0521 != 0 || runtime.gpe[0] & runtime.gpe[2] != 0;
    }

    pub(super) fn drain_qemu_pm_effects(&mut self, ctx: &mut DeviceCtx<'_>) {
        self.update_qemu_sci(ctx.clock);
        let Some(runtime) = self.qemu.as_ref() else {
            return;
        };
        ctx.irq.set_level(IrqLine(9), self.irq9_level);
        let key = Self::overflow_timer_key();
        if self.overflow_armed() {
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
        let Some(runtime) = self.qemu.as_mut() else {
            return u32::MAX;
        };
        let cpu_slot = port.offset_from(QEMU_CPU_HOTPLUG_BASE);
        if cpu_slot < QEMU_CPU_HOTPLUG_PORT_COUNT {
            return runtime.cpu_slots.read(cpu_slot);
        }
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
        let Some(runtime) = self.qemu.as_mut() else {
            return;
        };
        let cpu_slot = port.offset_from(QEMU_CPU_HOTPLUG_BASE);
        if cpu_slot < QEMU_CPU_HOTPLUG_PORT_COUNT {
            if cpu_slot.is_multiple_of(u16::from(length)) {
                runtime.cpu_slots.write(cpu_slot, value);
            }
            return;
        }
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
            cpu_slots: QemuCpuSlotController::idle_for_test(PcCpuTopology::Single),
            smbus: QemuSmbus {
                auxiliary: BLOCK_BUFFER,
                block_data: 0,
                i2c_enabled: false,
                operation_done: true,
                deferred: false,
                streaming_i2c: false,
                selected_eeproms: 0,
                broadcast: false,
                spd: core::array::from_fn(SmbusEepromState::vacant),
            },
        }
    }

    #[test]
    fn refuses_export_after_a_guest_requests_application_processor_ejection() {
        use crate::qemu_state::PcProcessor;

        let mut controller = QemuCpuSlotController::idle_for_test(PcCpuTopology::TwoCores);
        controller.write(4, 8);
        assert!(controller.capture().is_ok());

        controller.write(0, 1);
        controller.write(4, 8);
        assert_eq!(
            controller.capture(),
            Err(PmCaptureFault::CpuRemoval {
                processor: PcProcessor::Application,
            })
        );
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
    fn byte_by_byte_smbus_blocks_preserve_host_state_between_bytes() {
        let mut smbus = runtime().smbus;
        let mut regs = SmBusState::default();
        smbus.write(&mut regs, 0x0D, 0);
        smbus.write(&mut regs, 4, 0xA0);
        smbus.write(&mut regs, 3, 0xFE);
        smbus.write(&mut regs, 5, 3);
        smbus.write(&mut regs, 7, 0x11);
        smbus.write(&mut regs, 2, START | INTERRUPT_ENABLE | (5 << 2));
        smbus.write(&mut regs, 7, 0x22);
        smbus.write(&mut regs, 0, BYTE_DONE);
        let saved = smbus.capture(&regs);
        assert_eq!(saved.status, HOST_BUSY | BYTE_DONE);
        assert_eq!(saved.index.get(), 1);
        assert_eq!(&saved.data[..2], &[0x11, 0x22]);
        assert!(!saved.operation_done());

        let mut smbus = QemuSmbus::new(&saved, None, &[const { None }; SMBUS_EEPROM_SLOTS]);
        smbus.write(&mut regs, 7, 0x33);
        smbus.write(&mut regs, 0, BYTE_DONE);
        smbus.write(&mut regs, 0, BYTE_DONE);
        assert_eq!(smbus.read(&mut regs, 0), HOST_INTERRUPT);
        assert_eq!(smbus.spd[0].bytes()[0xFE..], [3, 0x11]);
        assert_eq!(smbus.spd[0].bytes()[..2], [0x22, 0x33]);

        smbus.write(&mut regs, 0, HOST_INTERRUPT);
        smbus.write(&mut regs, 4, 0xA1);
        smbus.write(&mut regs, 2, START | INTERRUPT_ENABLE | (5 << 2));
        assert_eq!(smbus.read(&mut regs, 7), 0x11);
        smbus.write(&mut regs, 0, BYTE_DONE);
        let saved = smbus.capture(&regs);
        assert_eq!(saved.status, HOST_BUSY | BYTE_DONE);
        assert_eq!(saved.index.get(), 1);
        assert_eq!(saved.block_data, 0x22);
        let mut smbus = QemuSmbus::new(
            &saved,
            None,
            &core::array::from_fn(|slot| (slot == 0).then(|| smbus.spd[slot].clone())),
        );
        smbus.write(&mut regs, 2, LAST_BYTE | (5 << 2));
        smbus.write(&mut regs, 0, BYTE_DONE);
        assert_eq!(smbus.read(&mut regs, 7), 0x33);
        assert_eq!(smbus.read(&mut regs, 0), HOST_INTERRUPT);
    }

    #[test]
    fn streaming_i2c_keeps_the_selected_eeprom_after_the_target_register_changes() {
        let mut smbus = runtime().smbus;
        let mut regs = SmBusState::default();
        smbus.write(&mut regs, 0x0D, 0);
        assert!(smbus.write_i2c(0x50, &[0xFE, 0x11, 0x22, 0x33]));
        smbus.write(&mut regs, 4, 0xA0);
        smbus.write(&mut regs, 6, 0xFE);
        smbus.write(&mut regs, 2, START | INTERRUPT_ENABLE | (6 << 2));
        assert_eq!(smbus.read(&mut regs, 7), 0x11);
        smbus.write(&mut regs, 4, 0xA2);
        let saved = smbus.capture(&regs);
        assert!(saved.reading_i2c_block());
        assert_eq!(saved.target_address().get(), 0x51);
        assert_eq!(smbus.capture_bus(), Ok(I2cBusState::eeprom(0)));

        let mut smbus = QemuSmbus::new(
            &saved,
            Some(0),
            &core::array::from_fn(|slot| (slot == 0).then(|| smbus.spd[slot].clone())),
        );

        smbus.write(&mut regs, 0, BYTE_DONE);
        assert_eq!(smbus.read(&mut regs, 7), 0x22);
        smbus.write(&mut regs, 2, LAST_BYTE | (6 << 2));
        smbus.write(&mut regs, 0, BYTE_DONE);
        assert_eq!(smbus.read(&mut regs, 7), 0x33);
        assert_eq!(smbus.read(&mut regs, 0), HOST_INTERRUPT);
        assert_eq!(smbus.capture_bus(), Ok(I2cBusState::IDLE));
        assert_eq!(smbus.spd[0].offset(), 1);
        assert!(!smbus.spd[1].migration_needed());
    }

    #[test]
    fn advancing_a_parked_block_wraps_a_full_buffer_to_its_first_byte() {
        let mut smbus = runtime().smbus;
        let mut regs = SmBusState::default();
        assert!(smbus.write_i2c(0x50, &[0x20, 2, 0x11, 0x22]));
        smbus.write(&mut regs, 0x0D, 0);
        smbus.write(&mut regs, 4, 0xA1);
        smbus.write(&mut regs, 3, 0x20);
        smbus.write(&mut regs, 2, START | INTERRUPT_ENABLE | (5 << 2));
        smbus.write(&mut regs, 0x0D, BLOCK_BUFFER);
        for byte in 0x40..0x60 {
            smbus.write(&mut regs, 7, byte);
        }
        smbus.write(&mut regs, 0x0D, 0);
        assert_eq!(smbus.capture(&regs).index.get(), 32);
        smbus.write(&mut regs, 0, BYTE_DONE);
        assert_eq!(smbus.read(&mut regs, 7), 0x40);
        assert_eq!(smbus.capture(&regs).index.get(), 0);
    }

    #[test]
    fn refuses_to_capture_qemu_inflight_broadcasts() {
        let mut smbus = runtime().smbus;
        let mut regs = SmBusState::default();
        smbus.write(&mut regs, 2, START | INTERRUPT_ENABLE | (6 << 2));
        assert_eq!(smbus.read(&mut regs, 7), 0xFF);
        assert_eq!(smbus.capture_bus(), Err(PmCaptureFault::SmbusTransfer));
        smbus.write(&mut regs, 2, LAST_BYTE | (6 << 2));
        smbus.write(&mut regs, 0, BYTE_DONE);
        assert_eq!(smbus.capture_bus(), Ok(I2cBusState::IDLE));
    }

    #[test]
    fn piix4_reset_keeps_the_transfer_and_clears_eeprom_contents() {
        let mut acpi = BxAcpiCtrl::new();
        let mut runtime = runtime();
        let smbus = &mut runtime.smbus;
        smbus.auxiliary = 0;
        assert!(smbus.write_i2c(0x50, &[0xFE, 0xAA, 0xBB]));
        smbus.write(&mut acpi.smbus, 4, 0xA0);
        smbus.write(&mut acpi.smbus, 6, 0xFE);
        smbus.write(&mut acpi.smbus, 2, START | INTERRUPT_ENABLE | (6 << 2));
        acpi.qemu = Some(runtime);

        acpi.reset_qemu_pm();
        let smbus = &mut acpi.qemu.as_mut().unwrap().smbus;
        assert_eq!(smbus.capture_bus(), Ok(I2cBusState::eeprom(0)));
        assert_eq!(smbus.read(&mut acpi.smbus, 0), HOST_BUSY | BYTE_DONE);
        assert_eq!(smbus.read(&mut acpi.smbus, 7), 0xAA);
        smbus.write(&mut acpi.smbus, 2, LAST_BYTE | (6 << 2));
        smbus.write(&mut acpi.smbus, 0, BYTE_DONE);
        assert_eq!(smbus.read(&mut acpi.smbus, 7), 0);
        assert_eq!(smbus.read(&mut acpi.smbus, 0), HOST_INTERRUPT);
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
