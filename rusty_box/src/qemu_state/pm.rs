//! QEMU 11.2 `hw/i2c/core.c` and `hw/acpi/piix4.c` for stock i440FX.

use rusty_box_core::snap::qemu::{DeviceSection, SectionReader};
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};
use rusty_box_devices::pci::PciDeviceNumber;

use super::chipset::{ConventionalPciState, PciIdentity, write_conventional_pci};
use super::wire::Wire;
use super::{
    PcCpuTopology, PcProcessor, PcStateFault, PcStateResult, check_subsection, read_subsection,
    write_subsection,
};
use crate::cpu::Instrumentation;
use crate::emulator::Emulator;
use crate::iodev::IoPort;
use crate::iodev::acpi::{PmControl, PmEnable, PmStatus, QemuPmRuntime, SmBusState};
use crate::pc_system::Repeat;

const PM: &[u8] = b"piix4_pm";
const MEMORY_HOTPLUG: &[u8] = b"piix4_pm/memhp";
const CPU_HOTPLUG: &[u8] = b"piix4_pm/cpuhp";
const PCI_HOTPLUG_BUSES: usize = 256;
const SMBUS_BLOCK_SIZE: usize = 32;
const INACTIVE_TIMER: i64 = -1;
pub(crate) const SMBUS_EEPROM_BASE: u8 = 0x50;
pub const SMBUS_EEPROM_SLOTS: usize = 8;
const SMBUS_SLAVE_BUFFER: usize = 34;
const SMBUS_SLAVE_IDLE: i32 = 0;
const SMBUS_SLAVE_WRITE: i32 = 1;
const SMBUS_SLAVE_READ: i32 = 2;
const SMBUS_SLAVE_DONE: i32 = 3;
const SMBUS_SLAVE_CONFUSED: i32 = -1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct I2cAddress(u8);

impl I2cAddress {
    pub const fn get(self) -> u8 {
        self.0
    }

    fn eeprom_slot(self) -> Option<usize> {
        let slot = usize::from(self.0.wrapping_sub(SMBUS_EEPROM_BASE));
        (slot < SMBUS_EEPROM_SLOTS).then_some(slot)
    }
}

impl Wire for I2cAddress {
    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> StreamResult<R::Error, Self> {
        u8::read(source).map(Self)
    }

    fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.0.write(target)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum I2cSelection {
    Idle,
    Broadcast,
    Device(I2cAddress),
}

/// Saved slave selection for the stock PIIX4 SMBus's I²C bus.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct I2cBusState(u8);

impl I2cBusState {
    pub const IDLE: Self = Self(0xFF);

    pub(crate) const fn eeprom(slot: usize) -> Self {
        Self(SmbusEepromState::slot_address(slot).get())
    }

    pub const fn selection(self) -> I2cSelection {
        match self.0 {
            0xFF => I2cSelection::Idle,
            0 => I2cSelection::Broadcast,
            address => I2cSelection::Device(I2cAddress(address)),
        }
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let address = u8::read(source)?;
        if let Some(subsection) = read_subsection(source, b"i2c_bus")? {
            return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                subsection,
            }));
        }
        Ok(Self(address))
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.0.write(target)
    }
}

macro_rules! pm_register {
    ($register:ty) => {
        impl Wire for $register {
            fn read<R: SnapRead>(source: &mut SectionReader<R>) -> StreamResult<R::Error, Self> {
                Ok(Self::from_bits_retain(u16::read(source)?))
            }

            fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
                self.bits().write(target)
            }
        }
    };
}

pm_register!(PmStatus);
pm_register!(PmEnable);
pm_register!(PmControl);

macro_rules! pm_scalar {
    ($(#[$attribute:meta])* $name:ident($value:ty), $getter:ident) => {
        $(#[$attribute])*
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub struct $name($value);

        impl $name {
            pub const fn $getter(self) -> $value {
                self.0
            }
        }

        impl Wire for $name {
            fn read<R: SnapRead>(source: &mut SectionReader<R>) -> StreamResult<R::Error, Self> {
                Ok(Self(<$value>::read(source)?))
            }

            fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
                self.0.write(target)
            }
        }
    };
}

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    pub struct AcpiPmRegisters {
        pub status: PmStatus,
        pub enable: PmEnable,
        pub control: PmControl,
    }
}

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    pub struct ApmState {
        pub control: u8,
        pub status: u8,
    }
}

// QEMU reads VMSTATE_BOOL with C's nonzero truth rule. Retain the original
// byte so the detached codec can re-emit the record without normalizing it.
wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct QemuBool { value: u8 }
}

impl QemuBool {
    const fn from_bool(value: bool) -> Self {
        Self { value: value as u8 }
    }

    const fn get(&self) -> bool {
        self.value != 0
    }
}

pm_scalar!(
    /// SMBus host buffer cursor. QEMU allows the one-past-end position between accesses.
    SmbusBlockIndex(u32),
    get
);

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    pub struct PmSmbusState {
        pub status: u8,
        pub control: u8,
        pub command: u8,
        address: u8,
        pub data0: u8,
        pub data1: u8,
        pub index: SmbusBlockIndex,
        pub data: [u8; SMBUS_BLOCK_SIZE],
        pub auxiliary_control: u8,
        pub block_data: u8,
        i2c_enable: QemuBool,
        operation_done: QemuBool,
        reading_i2c_block: QemuBool,
        start_on_status_read: QemuBool,
    }
}

impl PmSmbusState {
    pub(crate) fn capture(registers: &SmBusState, latches: SmbusMigrationLatches) -> Self {
        Self {
            status: registers.stat,
            control: registers.ctl,
            command: registers.cmd,
            address: registers.addr,
            data0: registers.data0,
            data1: registers.data1,
            index: SmbusBlockIndex(u32::from(registers.index)),
            data: registers.data,
            auxiliary_control: latches.auxiliary,
            block_data: latches.block_data,
            i2c_enable: QemuBool::from_bool(latches.i2c_enabled),
            operation_done: QemuBool::from_bool(latches.operation_done),
            reading_i2c_block: QemuBool::from_bool(latches.streaming_i2c),
            start_on_status_read: QemuBool::from_bool(latches.deferred),
        }
    }

    pub(crate) const fn address_byte(&self) -> u8 {
        self.address
    }

    pub const fn target_address(&self) -> I2cAddress {
        I2cAddress(self.address >> 1)
    }

    pub const fn is_read(&self) -> bool {
        self.address & 1 != 0
    }

    pub const fn i2c_enabled(&self) -> bool {
        self.i2c_enable.get()
    }

    pub const fn operation_done(&self) -> bool {
        self.operation_done.get()
    }

    pub const fn reading_i2c_block(&self) -> bool {
        self.reading_i2c_block.get()
    }

    pub const fn start_on_status_read(&self) -> bool {
        self.start_on_status_read.get()
    }
}

pub(crate) struct SmbusMigrationLatches {
    pub auxiliary: u8,
    pub block_data: u8,
    pub i2c_enabled: bool,
    pub operation_done: bool,
    pub deferred: bool,
    pub streaming_i2c: bool,
}

wire_state! {
    /// QEMU's i440FX SPD EEPROM migration body, including the backing bytes.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct SmbusEepromState {
        address: I2cAddress,
        mode: i32,
        length: i32,
        slave_buffer: [u8; SMBUS_SLAVE_BUFFER],
        bytes: [u8; 256],
        offset: u8,
        accessed: QemuBool,
    }
}

impl SmbusEepromState {
    pub(crate) fn vacant(slot: usize) -> Self {
        Self {
            address: Self::slot_address(slot),
            mode: SMBUS_SLAVE_IDLE,
            length: 0,
            slave_buffer: [0; SMBUS_SLAVE_BUFFER],
            bytes: [0; 256],
            offset: 0,
            accessed: QemuBool::from_bool(false),
        }
    }

    pub const fn address(&self) -> I2cAddress {
        self.address
    }

    const fn slot_address(slot: usize) -> I2cAddress {
        I2cAddress(SMBUS_EEPROM_BASE + slot as u8)
    }

    pub const fn offset(&self) -> u8 {
        self.offset
    }

    pub const fn bytes(&self) -> &[u8; 256] {
        &self.bytes
    }

    pub(crate) const fn migration_needed(&self) -> bool {
        self.accessed.get() || self.mode != SMBUS_SLAVE_IDLE
    }

    fn validate_native(&self, slot: usize) -> Result<(), PmRestoreFault> {
        if self.address != Self::slot_address(slot)
            || !(SMBUS_SLAVE_CONFUSED..=SMBUS_SLAVE_DONE).contains(&self.mode)
            || !(0..=SMBUS_SLAVE_BUFFER as i32).contains(&self.length)
        {
            return Err(PmRestoreFault::SmbusEeprom(self.address));
        }
        Ok(())
    }

    pub(crate) fn start(&mut self, read: bool) {
        self.mode = match (self.mode, read) {
            (SMBUS_SLAVE_IDLE, false) => SMBUS_SLAVE_WRITE,
            (SMBUS_SLAVE_IDLE, true) => SMBUS_SLAVE_READ,
            (SMBUS_SLAVE_WRITE, true) if self.length != 0 => {
                self.commit_write();
                SMBUS_SLAVE_READ
            }
            _ => SMBUS_SLAVE_CONFUSED,
        };
    }

    pub(crate) fn receive(&mut self) -> u8 {
        if self.mode != SMBUS_SLAVE_READ {
            self.mode = SMBUS_SLAVE_CONFUSED;
            return 0xFF;
        }
        let byte = self.bytes[usize::from(self.offset)];
        self.offset = self.offset.wrapping_add(1);
        self.accessed = QemuBool::from_bool(true);
        byte
    }

    pub(crate) fn send(&mut self, byte: u8) {
        if self.mode == SMBUS_SLAVE_WRITE && (self.length as usize) < self.slave_buffer.len() {
            self.slave_buffer[self.length as usize] = byte;
            self.length += 1;
        }
    }

    pub(crate) fn finish(&mut self, nack: bool) {
        if !nack && self.mode == SMBUS_SLAVE_WRITE && self.length != 0 {
            self.commit_write();
        }
        self.mode = SMBUS_SLAVE_IDLE;
        self.length = 0;
    }

    fn commit_write(&mut self) {
        self.offset = self.slave_buffer[0];
        self.accessed = QemuBool::from_bool(true);
        for &byte in &self.slave_buffer[1..self.length as usize] {
            self.bytes[usize::from(self.offset)] = byte;
            self.offset = self.offset.wrapping_add(1);
        }
    }

    pub(crate) fn reset(&mut self) {
        self.bytes.fill(0);
        self.offset = 0;
    }

    pub(super) fn read_body<R: SnapRead>(
        section: &DeviceSection,
        slot: usize,
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let state = Self::read(source)?;
        state.validate_section(section, slot)?;
        Ok(state)
    }

    pub(super) fn validate_section<E>(
        &self,
        section: &DeviceSection,
        slot: usize,
    ) -> PcStateResult<(), E> {
        if self.address != Self::slot_address(slot) {
            return Err(SnapError::Rejected(PcStateFault::SmbusEepromAddress {
                section: *section,
                address: self.address(),
            }));
        }
        Ok(())
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.write(target)
    }
}

pm_scalar!(
    /// ACPI PM timer ticks at 3.579545 MHz.
    AcpiPmTicks(i64),
    ticks
);

/// A point on QEMU's virtual clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QemuVirtualClockDeadline(u64);

impl QemuVirtualClockDeadline {
    pub const fn from_nanoseconds(nanoseconds: u64) -> Self {
        Self(nanoseconds)
    }

    pub const fn nanoseconds(self) -> u64 {
        self.0
    }
}

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    pub struct AcpiPmTimer {
        expiry: i64,
        pub overflow_threshold: AcpiPmTicks,
    }
}

impl AcpiPmTimer {
    pub(crate) const fn capture(threshold: i64, expiry: Option<i64>) -> Self {
        Self {
            overflow_threshold: AcpiPmTicks(threshold),
            expiry: match expiry {
                Some(expiry) => expiry,
                None => INACTIVE_TIMER,
            },
        }
    }

    /// The scheduled QEMU virtual-clock deadline, if armed.
    pub fn deadline(&self) -> Option<QemuVirtualClockDeadline> {
        u64::try_from(self.expiry)
            .ok()
            .map(QemuVirtualClockDeadline)
    }
}

wire_state! {
    /// The two GPE words as emitted by QEMU. On a little-endian source host
    /// the low byte of each word holds the first GPE register byte.
    #[derive(Debug, PartialEq, Eq)]
    pub struct AcpiGpeState {
        pub status: u16,
        pub enable: u16,
    }
}

pm_scalar!(
    #[derive(Default)]
    AcpiPciSlotMask(u32),
    bits
);

impl AcpiPciSlotMask {
    pub const fn contains(self, slot: PciDeviceNumber) -> bool {
        self.0 & (1_u32 << slot.get()) != 0
    }
}

wire_state! {
    #[derive(Debug, Default, PartialEq, Eq)]
    pub struct AcpiPciSlotEvents {
        /// Bitmap of slots with a pending insertion notification.
        pub inserted: AcpiPciSlotMask,
        /// Bitmap of slots with a pending removal request.
        pub eject_requested: AcpiPciSlotMask,
    }
}

pm_scalar!(
    /// ACPI hotplug bus selector (BSEL) assigned by QEMU.
    AcpiPciBusSelector(u32),
    get
);

pm_scalar!(AcpiPciIndex(u32), get);

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    pub struct AcpiPciHotplug {
        pub bus_selector: AcpiPciBusSelector,
        pub events: [AcpiPciSlotEvents; PCI_HOTPLUG_BUSES],
        pub acpi_index: AcpiPciIndex,
    }
}

pm_scalar!(AcpiCpuSelector(u32), get);
pm_scalar!(AcpiMemorySlotSelector(u32), get);
pm_scalar!(
    /// Guest-selected operation of the ACPI CPU hotplug controller.
    AcpiCpuHotplugCommand(u8),
    get
);
pm_scalar!(
    /// ACPI _OST source event, kept as the guest reported it.
    AcpiOstEvent(u32),
    get
);
pm_scalar!(
    /// ACPI _OST status, kept as the guest reported it.
    AcpiOstStatus(u32),
    get
);

impl AcpiCpuHotplugCommand {
    pub const GET_CPU_ID: Self = Self(3);
    pub const GET_NEXT_EVENT: Self = Self(0);
    pub const REPORT_OST_EVENT: Self = Self(1);
    pub const REPORT_OST_STATUS: Self = Self(2);
}

impl AcpiOstEvent {
    pub const fn from_wire(value: u32) -> Self {
        Self(value)
    }
}

impl AcpiOstStatus {
    pub const fn from_wire(value: u32) -> Self {
        Self(value)
    }
}

wire_state! {
    /// QEMU ACPI state for one configured processor slot.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct AcpiCpuSlotState {
        inserting: QemuBool,
        removing: QemuBool,
        pub ost_event: AcpiOstEvent,
        pub ost_status: AcpiOstStatus,
    }
}

impl AcpiCpuSlotState {
    pub const fn inserting(&self) -> bool {
        self.inserting.get()
    }

    pub const fn removing(&self) -> bool {
        self.removing.get()
    }

    fn has_notification(&self) -> bool {
        self.inserting() || self.removing()
    }

    fn notification_flags(&self) -> u32 {
        (u32::from(self.inserting()) * CPU_INSERT_NOTIFICATION)
            | (u32::from(self.removing()) * CPU_REMOVE_NOTIFICATION)
    }
}

/// QEMU ACPI CPU-hotplug state. The stream omits the configured CPU slot count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcpiCpuHotplug {
    pub selector: AcpiCpuSelector,
    pub command: AcpiCpuHotplugCommand,
    inserting: QemuBool,
    removing: QemuBool,
    pub ost_event: AcpiOstEvent,
    pub ost_status: AcpiOstStatus,
    pub application_processor: Option<AcpiCpuSlotState>,
    /// ACPI slots starting at processor instance 2.
    pub additional_application_processors:
        [Option<AcpiCpuSlotState>; super::EXTRA_APPLICATION_PROCESSORS],
}

const CPU_SELECTOR: u16 = 0;
const CPU_FLAGS: u16 = 4;
const CPU_COMMAND: u16 = 5;
const CPU_DATA: u16 = 8;
const CPU_INSERT_NOTIFICATION: u32 = 0x02;
const CPU_REMOVE_NOTIFICATION: u32 = 0x04;
const CPU_EJECT_REQUEST: u32 = 0x18;

/// Slot discovery, pending notifications and _OST reporting for QEMU's PIIX4 CPU controller.
#[derive(Debug)]
pub(crate) struct QemuCpuSlotController {
    topology: PcCpuTopology,
    state: AcpiCpuHotplug,
    removal_requested: Option<PcProcessor>,
}

impl QemuCpuSlotController {
    pub(crate) fn new(topology: PcCpuTopology, state: &AcpiCpuHotplug) -> Self {
        Self {
            topology,
            state: state.clone(),
            removal_requested: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn idle_for_test(topology: PcCpuTopology) -> Self {
        let mut state = AcpiCpuHotplug {
            selector: AcpiCpuSelector(0),
            command: AcpiCpuHotplugCommand::GET_NEXT_EVENT,
            inserting: QemuBool::from_bool(false),
            removing: QemuBool::from_bool(false),
            ost_event: AcpiOstEvent(0),
            ost_status: AcpiOstStatus(0),
            application_processor: None,
            additional_application_processors: [const { None };
                super::EXTRA_APPLICATION_PROCESSORS],
        };
        for slot in state
            .application_slots_mut()
            .take(topology.slot_count() - 1)
        {
            *slot = Some(AcpiCpuSlotState {
                inserting: QemuBool::from_bool(false),
                removing: QemuBool::from_bool(false),
                ost_event: AcpiOstEvent(0),
                ost_status: AcpiOstStatus(0),
            });
        }
        Self::new(topology, &state)
    }

    pub(crate) fn read(&self, offset: u16) -> u32 {
        let selected = self.state.selector.get();
        if selected as usize >= self.topology.slot_count() {
            return 0;
        }
        match offset {
            CPU_FLAGS => {
                let slot = selected as usize;
                let present = u32::from(
                    PcProcessor::from_index(slot)
                        .is_some_and(|processor| self.topology.is_occupied(processor)),
                );
                // QEMU preserves notifications after ejection until the guest acknowledges them.
                let notifications = self
                    .state
                    .application_slot(slot)
                    .map_or(0, AcpiCpuSlotState::notification_flags);
                present | notifications
            }
            // Both operations return zero in the upper 32-bit data register.
            CPU_DATA => match self.state.command {
                AcpiCpuHotplugCommand::GET_CPU_ID => self.topology.slot_apic_id(selected).bits(),
                AcpiCpuHotplugCommand::GET_NEXT_EVENT => selected,
                _ => 0,
            },
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u16, value: u32) {
        if offset == CPU_SELECTOR {
            self.state.selector = AcpiCpuSelector(value);
            return;
        }
        let selected = self.state.selector.get() as usize;
        if selected >= self.topology.slot_count() {
            return;
        }
        match offset {
            CPU_COMMAND if value <= u32::from(AcpiCpuHotplugCommand::GET_CPU_ID.get()) => {
                self.state.command = AcpiCpuHotplugCommand(value as u8);
                if self.state.command == AcpiCpuHotplugCommand::GET_NEXT_EVENT {
                    self.select_next_notification(selected);
                }
            }
            CPU_FLAGS => self.write_flags(selected, value),
            CPU_DATA => self.report_ost(selected, value),
            _ => {}
        }
    }

    fn select_next_notification(&mut self, selected: usize) {
        let next = (selected..self.topology.slot_count())
            .chain(0..selected)
            .find(|&slot| {
                self.state
                    .application_slot(slot)
                    .is_some_and(AcpiCpuSlotState::has_notification)
            });
        if let Some(slot) = next {
            self.state.selector = AcpiCpuSelector(slot as u32);
        }
    }

    fn write_flags(&mut self, selected: usize, value: u32) {
        let Some(slot) = self.state.application_slot_mut(selected) else {
            return;
        };
        // QEMU gives insertion acknowledgement precedence over removal, and
        // handles ejection only when neither acknowledgement bit is set.
        if value & CPU_INSERT_NOTIFICATION != 0 {
            slot.inserting = QemuBool::from_bool(false);
        } else if value & CPU_REMOVE_NOTIFICATION != 0 {
            slot.removing = QemuBool::from_bool(false);
        } else if value & CPU_EJECT_REQUEST != 0 {
            if let Some(processor) = PcProcessor::from_index(selected)
                .filter(|&processor| self.topology.is_occupied(processor))
            {
                self.removal_requested = Some(processor);
            }
        }
    }

    fn report_ost(&mut self, selected: usize, value: u32) {
        let command = self.state.command;
        let (event, status) = if selected == 0 {
            (&mut self.state.ost_event, &mut self.state.ost_status)
        } else {
            let Some(slot) = self.state.application_slot_mut(selected) else {
                return;
            };
            (&mut slot.ost_event, &mut slot.ost_status)
        };
        match command {
            AcpiCpuHotplugCommand::REPORT_OST_EVENT => *event = AcpiOstEvent(value),
            AcpiCpuHotplugCommand::REPORT_OST_STATUS => *status = AcpiOstStatus(value),
            _ => {}
        }
    }

    pub(crate) fn capture(&self) -> Result<AcpiCpuHotplug, PmCaptureFault> {
        if let Some(processor) = self.removal_requested {
            return Err(PmCaptureFault::CpuRemoval { processor });
        }
        Ok(self.state.clone())
    }
}

impl Wire for AcpiCpuHotplug {
    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> StreamResult<R::Error, Self> {
        let selector = AcpiCpuSelector::read(source)?;
        let command = AcpiCpuHotplugCommand::read(source)?;
        let bsp = AcpiCpuSlotState::read(source)?;
        Ok(Self {
            selector,
            command,
            inserting: bsp.inserting,
            removing: bsp.removing,
            ost_event: bsp.ost_event,
            ost_status: bsp.ost_status,
            application_processor: None,
            additional_application_processors: [const { None };
                super::EXTRA_APPLICATION_PROCESSORS],
        })
    }

    fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.selector.write(target)?;
        self.command.write(target)?;
        self.inserting.write(target)?;
        self.removing.write(target)?;
        self.ost_event.write(target)?;
        self.ost_status.write(target)?;
        for slot in self.application_slots().flatten() {
            slot.write(target)?;
        }
        Ok(())
    }
}

impl AcpiCpuHotplug {
    fn application_slot(&self, index: usize) -> Option<&AcpiCpuSlotState> {
        self.application_slots()
            .nth(index.checked_sub(1)?)?
            .as_ref()
    }

    fn application_slot_mut(&mut self, index: usize) -> Option<&mut AcpiCpuSlotState> {
        self.application_slots_mut()
            .nth(index.checked_sub(1)?)?
            .as_mut()
    }

    fn application_slots(&self) -> impl Iterator<Item = &Option<AcpiCpuSlotState>> {
        core::iter::once(&self.application_processor)
            .chain(self.additional_application_processors.iter())
    }

    fn application_slots_mut(&mut self) -> impl Iterator<Item = &mut Option<AcpiCpuSlotState>> {
        core::iter::once(&mut self.application_processor)
            .chain(self.additional_application_processors.iter_mut())
    }

    pub(super) fn matches_topology(&self, topology: PcCpuTopology) -> bool {
        self.application_slots()
            .enumerate()
            .all(|(ordinal, slot)| slot.is_some() == (ordinal + 1 < topology.slot_count()))
    }

    pub const fn inserting(&self) -> bool {
        self.inserting.get()
    }

    pub const fn removing(&self) -> bool {
        self.removing.get()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PmSubsection {
    MemoryHotplug,
    CpuHotplug,
}

/// PIIX4 PM v3 with stock bridge hotplug, topology-defined CPU slots and zero
/// memory hotplug slots. QEMU takes those layout choices from the destination
/// object, so neither the bridge layout nor the slot counts appear on wire.
#[derive(Debug, PartialEq, Eq)]
pub struct PiixPmState {
    pci: ConventionalPciState,
    pub registers: AcpiPmRegisters,
    pub apm: ApmState,
    pub smbus: PmSmbusState,
    pub timer: AcpiPmTimer,
    pub gpe: AcpiGpeState,
    pub pci_hotplug: AcpiPciHotplug,
    pub memory_hotplug_selector: AcpiMemorySlotSelector,
    pub cpu_hotplug: AcpiCpuHotplug,
}

impl PiixPmState {
    pub const fn config(&self) -> &[u8; 256] {
        &self.pci.config
    }

    pub const fn interrupts(&self) -> [bool; 4] {
        self.pci.interrupts
    }

    pub fn pm_io_base(&self) -> Option<IoPort> {
        self.io_base(0x40, 0x80)
    }

    pub fn smbus_io_base(&self) -> Option<IoPort> {
        self.io_base(0x90, 0xD2)
    }

    fn io_base(&self, base: usize, enable: usize) -> Option<IoPort> {
        let config = self.config();
        (config[enable] & 1 != 0)
            .then(|| IoPort::new(u16::from_le_bytes([config[base], config[base + 1]]) & 0xFFC0))
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
        topology: PcCpuTopology,
    ) -> PcStateResult<Self, R::Error> {
        let pci = ConventionalPciState::read(
            source,
            PciIdentity {
                vendor: 0x8086,
                device: 0x7113,
            },
        )?;
        let registers = AcpiPmRegisters::read(source)?;
        let apm = ApmState::read(source)?;
        let smbus = PmSmbusState::read(source)?;
        let timer = AcpiPmTimer::read(source)?;
        if timer.expiry < INACTIVE_TIMER {
            return Err(SnapError::Rejected(PcStateFault::PmTimerDeadline {
                found: timer.expiry,
            }));
        }
        let gpe = AcpiGpeState::read(source)?;
        let pci_hotplug = AcpiPciHotplug::read(source)?;

        let mut memory_hotplug_selector = None;
        let mut cpu_hotplug = None;
        while let Some(subsection) = read_subsection(source, PM)? {
            check_subsection(subsection, 1)?;
            match subsection.name().as_bytes() {
                MEMORY_HOTPLUG if memory_hotplug_selector.is_none() => {
                    memory_hotplug_selector = Some(AcpiMemorySlotSelector::read(source)?);
                }
                CPU_HOTPLUG if cpu_hotplug.is_none() => {
                    let mut state = AcpiCpuHotplug::read(source)?;
                    for slot in state
                        .application_slots_mut()
                        .take(topology.slot_count() - 1)
                    {
                        *slot = Some(AcpiCpuSlotState::read(source)?);
                    }
                    cpu_hotplug = Some(state);
                }
                MEMORY_HOTPLUG | CPU_HOTPLUG => {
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
            pci,
            registers,
            apm,
            smbus,
            timer,
            gpe,
            pci_hotplug,
            memory_hotplug_selector: memory_hotplug_selector.ok_or(SnapError::Rejected(
                PcStateFault::MissingPmSubsection(PmSubsection::MemoryHotplug),
            ))?,
            cpu_hotplug: cpu_hotplug.ok_or(SnapError::Rejected(
                PcStateFault::MissingPmSubsection(PmSubsection::CpuHotplug),
            ))?,
        })
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        if self
            .cpu_hotplug
            .application_slots()
            .skip_while(|slot| slot.is_some())
            .any(Option::is_some)
        {
            return Err(SnapError::Rejected(PcStateFault::CpuHotplugSlotGap));
        }
        write_conventional_pci(target, self.config(), self.interrupts())?;
        self.registers.write(target)?;
        self.apm.write(target)?;
        self.smbus.write(target)?;
        self.timer.write(target)?;
        self.gpe.write(target)?;
        self.pci_hotplug.write(target)?;
        write_subsection(target, MEMORY_HOTPLUG, 1, &self.memory_hotplug_selector)?;
        write_subsection(target, CPU_HOTPLUG, 1, &self.cpu_hotplug)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PmRestoreFault {
    #[error("the destination CPU topology or the saved QEMU PIIX4 slot count is unsupported")]
    CpuTopology,
    #[error("the saved ACPI CPU hotplug state has a notification for the bootstrap processor")]
    BootstrapCpuNotification,
    #[error("the PIIX4 PM destination already has mapped windows or deferred device work")]
    DestinationBusy,
    #[error("a PIIX4 PM register window overlaps an occupied port at {0:?}")]
    PortOccupied(IoPort),
    #[error("a PIIX4 PM register window at {0:?} extends beyond I/O space")]
    PortWindowRange(IoPort),
    #[error("the saved PIIX4 PCI interrupt pin is asserted")]
    PciInterrupt,
    #[error("the saved {0:?} hotplug controller has state outside the static machine profile")]
    Hotplug(PmHotplugController),
    #[error("the saved PIIX4 SMBus has an unsupported I2C selection: {0:?}")]
    I2cTransfer(I2cSelection),
    #[error("the saved PIIX4 SMBus has an unfinished byte-by-byte operation")]
    SmbusTransfer,
    #[error("the saved PIIX4 SMBus index exceeds the 32-byte buffer: {0:?}")]
    SmbusIndex(SmbusBlockIndex),
    #[error("the saved PIIX4 SPD EEPROM cannot be restored at {0:?}")]
    SmbusEeprom(I2cAddress),
    #[error("the saved PIIX4 timer overflow threshold is out of range: {0:?}")]
    TimerThreshold(AcpiPmTicks),
    #[error("the saved PIIX4 timer does not fit the destination clock")]
    TimerDeadline,
    #[error("the destination PIIX4 PM overflow timer is unavailable")]
    TimerOwner,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PmCaptureFault {
    #[error("the destination CPU topology has no QEMU PIIX4 slot layout")]
    CpuTopology,
    #[error("the guest requested ejection of QEMU processor {processor:?}")]
    CpuRemoval { processor: PcProcessor },
    #[error("the PIIX4 PM does not have a restored QEMU clock")]
    Profile,
    #[error("the PIIX4 PM has pending interrupt, power or reset work")]
    PendingWork,
    #[error("the PIIX4 PM overflow timer is unavailable")]
    TimerOwner,
    #[error("the PIIX4 PM timer disagrees with the QEMU virtual clock")]
    TimerDeadline,
    #[error("QEMU cannot resume the active PIIX4 SMBus broadcast with its broadcast flag intact")]
    SmbusTransfer,
}

/// Live state of the PIIX4 PM function and its stock i440FX SMBus.
pub struct PcPmCapture {
    pub controller: PiixPmState,
    pub bus: I2cBusState,
    pub eeprom: [Option<SmbusEepromState>; SMBUS_EEPROM_SLOTS],
}

pub(crate) struct PiixPmRegisters {
    pub config: [u8; 256],
    pub acpi: AcpiPmRegisters,
    pub apm: ApmState,
    pub smbus: PmSmbusState,
    pub timer: AcpiPmTimer,
    pub gpe: AcpiGpeState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PmHotplugController {
    Memory,
    Pci,
}

impl PiixPmState {
    pub(crate) fn capture(registers: PiixPmRegisters, cpu_hotplug: AcpiCpuHotplug) -> Self {
        // The native profile requires idle INTx and PCI and memory hotplug state.
        Self {
            pci: ConventionalPciState {
                config: registers.config,
                interrupts: [false; 4],
            },
            registers: registers.acpi,
            apm: registers.apm,
            smbus: registers.smbus,
            timer: registers.timer,
            gpe: registers.gpe,
            pci_hotplug: AcpiPciHotplug {
                bus_selector: AcpiPciBusSelector(0),
                events: core::array::from_fn(|_| AcpiPciSlotEvents::default()),
                acpi_index: AcpiPciIndex(0),
            },
            memory_hotplug_selector: AcpiMemorySlotSelector(0),
            cpu_hotplug,
        }
    }

    fn validate_native(&self, topology: PcCpuTopology) -> Result<u64, PmRestoreFault> {
        if !self.cpu_hotplug.matches_topology(topology) {
            return Err(PmRestoreFault::CpuTopology);
        }
        if self.interrupts().into_iter().any(core::convert::identity) {
            return Err(PmRestoreFault::PciInterrupt);
        }
        if self.pci_hotplug.bus_selector.get() != 0
            || self.pci_hotplug.acpi_index.get() != 0
            || self
                .pci_hotplug
                .events
                .iter()
                .any(|event| event.inserted.bits() != 0 || event.eject_requested.bits() != 0)
        {
            return Err(PmRestoreFault::Hotplug(PmHotplugController::Pci));
        }
        if self.memory_hotplug_selector.get() != 0 {
            return Err(PmRestoreFault::Hotplug(PmHotplugController::Memory));
        }
        if self.cpu_hotplug.inserting() || self.cpu_hotplug.removing() {
            return Err(PmRestoreFault::BootstrapCpuNotification);
        }
        if self.smbus.index.get() > SMBUS_BLOCK_SIZE as u32 {
            return Err(PmRestoreFault::SmbusIndex(self.smbus.index));
        }
        u64::try_from(self.timer.overflow_threshold.ticks())
            .map_err(|_| PmRestoreFault::TimerThreshold(self.timer.overflow_threshold))
    }
}

impl<T: Instrumentation> Emulator<T> {
    /// Capture a restored PC's PM controller at a scheduler boundary.
    pub fn capture_qemu_pm(&self) -> Result<PcPmCapture, PmCaptureFault> {
        let topology = PcCpuTopology::from_params(&self.config().cpu_params)
            .ok_or(PmCaptureFault::CpuTopology)?;
        if self.devices.has_pending_boundary_work() || self.pc_system.has_fired_timers() {
            return Err(PmCaptureFault::PendingWork);
        }
        let manager = &self.device_manager;
        let handle = manager
            .acpi
            .overflow_timer_handle
            .filter(|handle| *handle != 0 && *handle < self.pc_system.num_timers())
            .ok_or(PmCaptureFault::TimerOwner)?;
        let clock = self.pc_system.clock_at(self.pc_system.time_ticks());
        let captured = manager.acpi.capture_qemu_pm(
            ApmState {
                control: manager.pci2isa.apmc,
                status: manager.pci2isa.apms,
            },
            clock,
            self.pc_system
                .is_timer_active(handle)
                .then(|| self.pc_system.timer_countdown(handle)),
        )?;
        if !captured.controller.cpu_hotplug.matches_topology(topology) {
            return Err(PmCaptureFault::CpuTopology);
        }
        Ok(captured)
    }

    /// Install PIIX4 PM with factory-zeroed EEPROMs on a QEMU PC.
    /// Use [`Self::restore_qemu_pm_with_eeprom`] if the stream includes SPD records.
    pub fn restore_qemu_pm(
        &mut self,
        saved: &PiixPmState,
        bus: I2cBusState,
        source: QemuVirtualClockDeadline,
    ) -> Result<(), PmRestoreFault> {
        self.restore_qemu_pm_with_eeprom(saved, bus, source, &[const { None }; SMBUS_EEPROM_SLOTS])
    }

    /// Install PIIX4 PM and its saved SPD EEPROMs. The restored PIC and I/O APIC
    /// already own the latched SCI, so installation emits no new interrupt.
    pub fn restore_qemu_pm_with_eeprom(
        &mut self,
        saved: &PiixPmState,
        bus: I2cBusState,
        source: QemuVirtualClockDeadline,
        eeprom: &[Option<SmbusEepromState>; SMBUS_EEPROM_SLOTS],
    ) -> Result<(), PmRestoreFault> {
        let topology = PcCpuTopology::from_params(&self.config().cpu_params)
            .ok_or(PmRestoreFault::CpuTopology)?;
        let threshold = saved.validate_native(topology)?;
        let active_eeprom = match bus.selection() {
            I2cSelection::Idle => None,
            selection @ I2cSelection::Device(address) => {
                let slot = address
                    .eeprom_slot()
                    .ok_or(PmRestoreFault::I2cTransfer(selection))?;
                if eeprom[slot].is_none() {
                    return Err(PmRestoreFault::SmbusEeprom(address));
                }
                Some(slot)
            }
            selection @ I2cSelection::Broadcast => {
                // QEMU saves address zero for a broadcast but its I2C post-load
                // hook only reinstates the slave list, leaving broadcast clear.
                return Err(PmRestoreFault::I2cTransfer(selection));
            }
        };
        for (slot, state) in eeprom
            .iter()
            .enumerate()
            .filter_map(|(slot, state)| state.as_ref().map(|state| (slot, state)))
        {
            state.validate_native(slot)?;
        }
        let clock = self.pc_system.clock_at(self.pc_system.time_ticks());
        let pm = saved.pm_io_base();
        let smbus = saved.smbus_io_base();
        let manager = &mut self.device_manager;
        manager.validate_qemu_pm_ports(&self.devices, pm, smbus)?;
        let handle = manager
            .acpi
            .overflow_timer_handle
            .ok_or(PmRestoreFault::TimerOwner)?;
        if manager.acpi.has_realtime_clock() || self.pc_system.is_timer_active(handle) {
            return Err(PmRestoreFault::DestinationBusy);
        }
        if let Some(deadline) = saved.timer.deadline() {
            let delay_ns = deadline.nanoseconds().saturating_sub(source.nanoseconds());
            let ticks = u64::try_from(
                (u128::from(delay_ns) * u128::from(clock.rate().get())).div_ceil(1_000_000_000),
            )
            .map_err(|_| PmRestoreFault::TimerDeadline)?;
            let deadline = clock
                .now()
                .ticks()
                .checked_add(ticks.max(1))
                .ok_or(PmRestoreFault::TimerDeadline)?;
            self.pc_system
                .activate_timer_at_ticks(handle, deadline, Repeat::Once)
                .map_err(|_| PmRestoreFault::TimerOwner)?;
        }
        let runtime = QemuPmRuntime::new(saved, source, clock, active_eeprom, eeprom, topology);
        manager.acpi.install_qemu_pm(saved, threshold, runtime);
        manager.pci2isa.apmc = saved.apm.control;
        manager.pci2isa.apms = saved.apm.status;
        manager.commit_qemu_pm_ports(&mut self.devices, pm, smbus);
        Ok(())
    }
}
