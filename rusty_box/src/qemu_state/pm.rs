//! QEMU 11.2 `hw/i2c/core.c` and `hw/acpi/piix4.c` for stock i440FX.

use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};
use rusty_box_devices::pci::PciDeviceNumber;

use super::chipset::{ConventionalPciState, PciIdentity, write_conventional_pci};
use super::wire::Wire;
use super::{PcStateFault, PcStateResult, check_subsection, read_subsection, write_subsection};
use crate::iodev::IoPort;
use crate::iodev::acpi::{PmControl, PmEnable, PmStatus};

const PM: &[u8] = b"piix4_pm";
const MEMORY_HOTPLUG: &[u8] = b"piix4_pm/memhp";
const CPU_HOTPLUG: &[u8] = b"piix4_pm/cpuhp";
const PCI_HOTPLUG_BUSES: usize = 256;
const SMBUS_BLOCK_SIZE: usize = 32;
const INACTIVE_TIMER: i64 = -1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct I2cAddress(u8);

impl I2cAddress {
    pub const fn get(self) -> u8 {
        self.0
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
    #[derive(Debug, PartialEq, Eq)]
    struct QemuBool { value: u8 }
}

impl QemuBool {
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

pm_scalar!(
    /// ACPI PM timer ticks at 3.579545 MHz.
    AcpiPmTicks(i64),
    ticks
);

/// A point on QEMU's virtual clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QemuVirtualClockDeadline(u64);

impl QemuVirtualClockDeadline {
    pub(super) const fn from_nanoseconds(nanoseconds: u64) -> Self {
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

wire_state! {
    /// Native QEMU ACPI CPU-hotplug record with one configured CPU slot.
    #[derive(Debug, PartialEq, Eq)]
    pub struct AcpiCpuHotplug {
        pub selector: AcpiCpuSelector,
        pub command: u8,
        inserting: QemuBool,
        removing: QemuBool,
        pub ost_event: u32,
        pub ost_status: u32,
    }
}

impl AcpiCpuHotplug {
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

/// PIIX4 PM v3 with stock bridge hotplug, one possible processor and zero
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
                    cpu_hotplug = Some(AcpiCpuHotplug::read(source)?);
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
