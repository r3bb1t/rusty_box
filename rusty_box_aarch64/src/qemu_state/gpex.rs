//! QEMU 11.2.0 GPEX root, PCI host and root bus state. The profile has one
//! conventional PCI function at 00:00.0 and uses MMIO virtio transports.

use core::fmt;

use rusty_box_core::snap::qemu::{DeviceSection, SectionReader};
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};

use crate::bus::{AccessWidth, RegOffset, read_by_words, write_by_words};

pub(super) const ROOT: &[u8] = b"0000:00:00.0/gpex_root";
pub(super) const HOST: &[u8] = b"PCIHost";
pub(super) const BUS: &[u8] = b"PCIBUS";
const CONFIG_BYTES: usize = 256;
const INTERRUPT_PINS: u8 = 4;

// gpex_root_class_init and pci_set_default_subsystem_id in QEMU 11.2.0.
const ROOT_HEADER: [u8; 64] = [
    0x36, 0x1B, 0x08, 0, 0, 0, 0, 0, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xF4, 0x1A, 0, 0x11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0,
];

type PciResult<T, E> = Result<T, SnapError<ArmPciFault, E>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmPciFault {
    Section(DeviceSection),
    RootDeviceVersion(u32),
    RootHeader { register: RegOffset, value: u8 },
    AssertedRootPin { pin: u8, level: u32 },
    HostConfigLatch(u32),
    BusPinCount(u32),
    BusInterruptCount { pin: u8, count: u32 },
}

impl fmt::Display for ArmPciFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU Arm PCI state: {self:?}")
    }
}

impl core::error::Error for ArmPciFault {}

fn validate_section(section: &DeviceSection, name: &[u8]) -> Result<(), ArmPciFault> {
    if section.name().as_bytes() == name
        && section.version().wire() == 1
        && section.instance().wire() == 0
    {
        Ok(())
    } else {
        Err(ArmPciFault::Section(*section))
    }
}

// pci_init_wmask and pci_init_w1cmask for a type 0 function with no BARs.
fn write_mask(offset: usize) -> u8 {
    match offset {
        0x04 => 0x07,
        0x05 => 0x05,
        0x0C | 0x3C | 0x40..=0xFF => 0xFF,
        _ => 0,
    }
}

fn clear_mask(offset: usize) -> u8 {
    if offset == 0x07 { 0xF9 } else { 0 }
}

/// `vmstate_gpex_root` v1 (`hw/pci-host/gpex.c`), containing a version 2
/// `PCIDevice`. The bridge function has no BARs or interrupt outputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArmPciRootSection {
    config: [u8; CONFIG_BYTES],
}

impl ArmPciRootSection {
    pub fn read<R: SnapRead>(
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> PciResult<Self, R::Error> {
        validate_section(section, ROOT).map_err(SnapError::Rejected)?;
        let version = source.read_be_u32()?;
        if version != 2 {
            return Err(SnapError::Rejected(ArmPciFault::RootDeviceVersion(version)));
        }
        let mut config = [0; CONFIG_BYTES];
        source.read_bytes(&mut config)?;
        for (index, (&reset, &saved)) in ROOT_HEADER.iter().zip(&config).enumerate() {
            if (reset ^ saved) & !(write_mask(index) | clear_mask(index)) != 0 {
                return Err(SnapError::Rejected(ArmPciFault::RootHeader {
                    register: RegOffset::new(index as u64),
                    value: saved,
                }));
            }
        }
        for pin in 0..INTERRUPT_PINS {
            let level = source.read_be_u32()?;
            if level != 0 {
                return Err(SnapError::Rejected(ArmPciFault::AssertedRootPin {
                    pin,
                    level,
                }));
            }
        }
        Ok(Self { config })
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        target.write_bytes(&2_u32.to_be_bytes())?;
        target.write_bytes(&self.config)?;
        target.write_bytes(&[0; INTERRUPT_PINS as usize * 4])
    }

    /// Activate the root function once the host and bus sections establish
    /// the ECAM-only, endpoint-free topology of this profile.
    pub fn restore(&self, _: ArmPciHostSection, _: ArmPciBusSection) -> QemuVirtPci {
        QemuVirtPci {
            config: self.config,
        }
    }
}

/// Validated `PCIHost` v1 (`hw/pci/pci_host.c`). This host exposes ECAM
/// and keeps its conventional configuration address latch at zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArmPciHostSection(());

impl ArmPciHostSection {
    pub fn read<R: SnapRead>(
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> PciResult<Self, R::Error> {
        validate_section(section, HOST).map_err(SnapError::Rejected)?;
        let latch = source.read_be_u32()?;
        if latch != 0 {
            return Err(SnapError::Rejected(ArmPciFault::HostConfigLatch(latch)));
        }
        Ok(Self(()))
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        target.write_bytes(&0_u32.to_be_bytes())
    }
}

/// Validated `PCIBUS` v1 (`hw/pci/pci.c`). Each of the four INTx lines
/// remains idle on the endpoint-free bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArmPciBusSection(());

impl ArmPciBusSection {
    pub fn read<R: SnapRead>(
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> PciResult<Self, R::Error> {
        validate_section(section, BUS).map_err(SnapError::Rejected)?;
        let pins = source.read_be_u32()?;
        if pins != u32::from(INTERRUPT_PINS) {
            return Err(SnapError::Rejected(ArmPciFault::BusPinCount(pins)));
        }
        for pin in 0..INTERRUPT_PINS {
            let count = source.read_be_u32()?;
            if count != 0 {
                return Err(SnapError::Rejected(ArmPciFault::BusInterruptCount {
                    pin,
                    count,
                }));
            }
        }
        Ok(Self(()))
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        target.write_bytes(&u32::from(INTERRUPT_PINS).to_be_bytes())?;
        target.write_bytes(&[0; INTERRUPT_PINS as usize * 4])
    }
}

/// GPEX ECAM for the explicit QEMU compatibility profile. The ordinary
/// Rusty Box Arm board uses its empty PCI bus.
pub struct QemuVirtPci {
    config: [u8; CONFIG_BYTES],
}

impl QemuVirtPci {
    pub(super) fn reset(&mut self) {
        // QEMU pci_do_device_reset leaves device-specific registers alone.
        for index in [0x04, 0x05, 0x06, 0x07, 0x0C, 0x3C] {
            self.config[index] &= !(write_mask(index) | clear_mask(index));
        }
    }

    pub fn capture_root(&self) -> ArmPciRootSection {
        ArmPciRootSection {
            config: self.config,
        }
    }

    pub fn read_ecam(&self, offset: RegOffset, width: AccessWidth) -> u64 {
        // All offsets outside the 256-byte root configuration space address
        // either an absent function or an unsupported extended register.
        if offset.get() >= CONFIG_BYTES as u64 {
            return width.value_mask();
        }
        let bytes = width.bytes().min(4) as usize;
        read_by_words(offset, width, |offset| {
            let start = offset.get() as usize;
            if start >= CONFIG_BYTES {
                return u64::from(u32::MAX);
            }
            let source = &self.config[start..(start + bytes).min(CONFIG_BYTES)];
            let mut value = [0; 4];
            value[..source.len()].copy_from_slice(source);
            u64::from(u32::from_le_bytes(value))
        }) & width.value_mask()
    }

    pub fn write_ecam(&mut self, offset: RegOffset, width: AccessWidth, value: u64) {
        if offset.get() >= CONFIG_BYTES as u64 {
            return;
        }
        let bytes = width.bytes().min(4) as usize;
        write_by_words(
            offset,
            width,
            value & width.value_mask(),
            |offset, value| {
                let start = offset.get() as usize;
                for (index, byte) in
                    (start..(start + bytes).min(CONFIG_BYTES)).zip(value.to_le_bytes())
                {
                    let mask = write_mask(index);
                    let saved = self.config[index];
                    self.config[index] =
                        ((saved & !mask) | (byte & mask)) & !(byte & clear_mask(index));
                }
            },
        );
    }
}
