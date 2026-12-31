//! `acpi-ged` v1 in QEMU 11.2.0 `hw/acpi/generic_event_device.c` for
//! `virt` with fixed CPU and memory topology and a static PCI root bus.

use core::fmt;

use rusty_box_core::snap::qemu::{
    DeviceSection, DeviceSubsection, FramingFault, MigrationSectionVersion, SectionReader,
};
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite};

use crate::bus::{AccessWidth, BusFault, RegOffset};

pub(super) const GED: &[u8] = b"acpi-ged";
const MEMORY_HOTPLUG: &[u8] = b"acpi-ged/memhp";

type GedResult<T, E> = Result<T, SnapError<ArmGedFault, E>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmGedFault {
    Framing(FramingFault),
    Section(DeviceSection),
    Subsection(DeviceSubsection),
    EventSelector(u32),
    MemorySlotSelector(u32),
    MissingMemorySubsection,
}

impl fmt::Display for ArmGedFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU Arm ACPI GED state: {self:?}")
    }
}

impl core::error::Error for ArmGedFault {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Framing(source) => Some(source),
            _ => None,
        }
    }
}

/// Events `create_acpi_ged` enables in the fixed-topology profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GedEvent {
    PowerButton,
    HardwareError,
}

impl GedEvent {
    const fn mask(self) -> u32 {
        match self {
            Self::PowerButton => 1 << 1,
            Self::HardwareError => 1 << 5,
        }
    }
}

/// Pending event bits. With zero memory hotplug slots, the mandatory
/// memory-hotplug subsection contains only its idle slot selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArmGedSection(u32);

impl ArmGedSection {
    pub fn read<R: SnapRead>(
        section: &DeviceSection,
        src: &mut SectionReader<R>,
    ) -> GedResult<Self, R::Error> {
        if section.name().as_bytes() != GED
            || section.version().wire() != 1
            || section.instance().wire() != 0
        {
            return Err(SnapError::Rejected(ArmGedFault::Section(*section)));
        }
        let selector = src.read_be_u32()?;
        let supported = GedEvent::PowerButton.mask() | GedEvent::HardwareError.mask();
        if selector & !supported != 0 {
            return Err(SnapError::Rejected(ArmGedFault::EventSelector(selector)));
        }
        let memory = src
            .read_subsection(GED)
            .map_err(|error| error.map_fault(ArmGedFault::Framing))?
            .ok_or(SnapError::Rejected(ArmGedFault::MissingMemorySubsection))?;
        if memory.name().as_bytes() != MEMORY_HOTPLUG || memory.version().wire() != 1 {
            return Err(SnapError::Rejected(ArmGedFault::Subsection(memory)));
        }
        let memory_slot = src.read_be_u32()?;
        if memory_slot != 0 {
            return Err(SnapError::Rejected(ArmGedFault::MemorySlotSelector(
                memory_slot,
            )));
        }
        if let Some(extra) = src
            .read_subsection(GED)
            .map_err(|error| error.map_fault(ArmGedFault::Framing))?
        {
            return Err(SnapError::Rejected(ArmGedFault::Subsection(extra)));
        }
        Ok(Self(selector))
    }

    pub fn write_body<W: SnapWrite>(&self, dest: &mut W) -> GedResult<(), W::Error> {
        let memory = DeviceSubsection::new(MEMORY_HOTPLUG, MigrationSectionVersion::from_wire(1))
            .map_err(|error| SnapError::Rejected(ArmGedFault::Framing(error)))?;
        dest.write_bytes(&self.0.to_be_bytes())?;
        memory.write(dest)?;
        dest.write_bytes(&0_u32.to_be_bytes())?;
        Ok(())
    }

    /// Activate the saved selector. A GED pulse already raised by the source
    /// is carried by the saved GIC state.
    pub fn restore(&self) -> QemuVirtGed {
        QemuVirtGed { selector: self.0 }
    }
}

/// The GED selector at `virt`'s GED MMIO address in the compatibility profile.
pub struct QemuVirtGed {
    selector: u32,
}

impl QemuVirtGed {
    pub fn capture(&self) -> ArmGedSection {
        ArmGedSection(self.selector)
    }

    /// Post a platform event and pulse the board's GED interrupt wire.
    pub fn post<P: FnOnce()>(&mut self, event: GedEvent, pulse: P) {
        self.selector |= event.mask();
        pulse();
    }

    pub fn read(&mut self, offset: RegOffset, width: AccessWidth) -> Result<u64, BusFault> {
        Self::validate_access(offset, width)?;
        Ok(u64::from(core::mem::take(&mut self.selector)))
    }

    pub fn write(
        &mut self,
        offset: RegOffset,
        width: AccessWidth,
        _value: u64,
    ) -> Result<(), BusFault> {
        Self::validate_access(offset, width)
    }

    fn validate_access(offset: RegOffset, width: AccessWidth) -> Result<(), BusFault> {
        if offset.get() == 0 && width == AccessWidth::Word {
            Ok(())
        } else {
            Err(BusFault::Unmapped)
        }
    }
}
