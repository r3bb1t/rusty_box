//! Prefix inspection for the QEMU 11.2 `savevm` PC and Arm fixture profiles.
//! The configuration records identify the machine class and target page size.
//! CPU model, device configuration and their state require device decoders.

use core::convert::Infallible;
use core::fmt;

use super::ram::{RamBlock, RamCursor, RamFault, RamPageSize, RamRecord};
use super::{
    DeviceSection, DeviceSubsection, EncodedMarker, FramingFault, MigrationInstanceId,
    MigrationRecord, MigrationSectionId, MigrationSectionVersion, MigrationVersion, SUBSECTION,
    SectionFooters, SectionName, be32,
};
use crate::snap::{ByteCount, SnapError, SnapRead, SnapWrite};

const MAX_MACHINE_NAME: usize = 64;
const TARGET_PAGE_BITS: &[u8] = b"configuration/target-page-bits";
const RAM_VERSION: MigrationSectionVersion = MigrationSectionVersion::from_wire(4);
const PAGE_BITS: TargetPageBits = TargetPageBits(12);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MachineProfile {
    PcI440FxV11_2,
    ArmVirtV11_2,
}

impl MachineProfile {
    pub const fn machine_name(self) -> &'static [u8] {
        match self {
            Self::PcI440FxV11_2 => b"pc-i440fx-11.2",
            Self::ArmVirtV11_2 => b"virt-11.2",
        }
    }

    const fn legacy_page_bits(self) -> TargetPageBits {
        match self {
            Self::PcI440FxV11_2 => PAGE_BITS,
            Self::ArmVirtV11_2 => TargetPageBits(10),
        }
    }

    pub const fn primary_ram_name(self) -> &'static [u8] {
        match self {
            Self::PcI440FxV11_2 => b"pc.ram",
            Self::ArmVirtV11_2 => b"mach-virt.ram",
        }
    }
}

pub(super) fn write_savevm_prefix<W: SnapWrite>(
    target: &mut W,
    profile: MachineProfile,
    ram_id: MigrationSectionId,
) -> Result<(), SnapError<FramingFault, W::Error>> {
    MigrationVersion::V3.write(target)?;
    MigrationRecord::Configuration.write(target)?;
    let name = profile.machine_name();
    target.write_bytes(&(name.len() as u32).to_be_bytes())?;
    target.write_bytes(name)?;
    if profile.legacy_page_bits() != PAGE_BITS {
        let version = MigrationSectionVersion::from_wire(1);
        DeviceSubsection::new(TARGET_PAGE_BITS, version)
            .map_err(SnapError::Rejected)?
            .write(target)?;
        target.write_bytes(&PAGE_BITS.bits().to_be_bytes())?;
    }
    let ram = DeviceSection::new(
        ram_id,
        b"ram",
        MigrationInstanceId::from_wire(0),
        RAM_VERSION,
    )
    .map_err(SnapError::Rejected)?;
    MigrationRecord::Start(ram).write(target)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetPageBits(u32);

impl TargetPageBits {
    pub const fn bits(self) -> u32 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MachineName {
    bytes: [u8; MAX_MACHINE_NAME],
    length: u8,
}

impl MachineName {
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.length)]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckpointFault {
    Framing(FramingFault),
    MissingConfiguration {
        found: EncodedMarker,
    },
    InvalidMachineNameLength {
        length: ByteCount,
    },
    MachineMismatch {
        expected: MachineProfile,
        found: MachineName,
    },
    UnsupportedConfigurationSubsection {
        found: SectionName,
    },
    RepeatedPageSize,
    PageSizeVersion {
        found: MigrationSectionVersion,
    },
    PageSizeMismatch {
        expected: TargetPageBits,
        found: TargetPageBits,
    },
    MissingRamStart {
        record: MigrationRecord,
    },
    UnsupportedRamSection {
        section: DeviceSection,
    },
    UnsupportedCompleteSection {
        section: DeviceSection,
    },
    UnexpectedRamRecord {
        record: MigrationRecord,
    },
    RamSectionId {
        expected: MigrationSectionId,
        found: MigrationSectionId,
    },
    Ram(RamFault),
    RamStartContainsPage,
    RamContinuationContainsBlock,
    DuplicatePrimaryRam,
    MissingPrimaryRam,
    MissingCompleteSection {
        record: MigrationRecord,
    },
}

impl fmt::Display for CheckpointFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU checkpoint inspection: {self:?}")
    }
}

impl core::error::Error for CheckpointFault {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Framing(source) => Some(source),
            Self::Ram(source) => Some(source),
            _ => None,
        }
    }
}

/// The validated configuration and RAM section head of a known machine class.
/// The stream is positioned at the RAM inventory body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointPrefix {
    profile: MachineProfile,
    page_bits: TargetPageBits,
    ram_section: DeviceSection,
}

pub(super) enum RamLoadFault<F> {
    Checkpoint(CheckpointFault),
    Destination(F),
}

impl CheckpointPrefix {
    pub fn read<R: SnapRead>(
        source: &mut R,
        profile: MachineProfile,
    ) -> Result<Self, SnapError<CheckpointFault, R::Error>> {
        MigrationVersion::read(source)
            .map_err(|error| error.map_fault(CheckpointFault::Framing))?;
        let marker = source.read_u8()?;
        if marker != super::CONFIGURATION {
            return Err(SnapError::Rejected(CheckpointFault::MissingConfiguration {
                found: EncodedMarker::from_wire(marker),
            }));
        }
        let length = be32(source)?;
        if length == 0 || length > MAX_MACHINE_NAME as u32 {
            return Err(SnapError::Rejected(
                CheckpointFault::InvalidMachineNameLength {
                    length: ByteCount::new(u64::from(length)),
                },
            ));
        }
        let mut name = MachineName {
            bytes: [0; MAX_MACHINE_NAME],
            length: length as u8,
        };
        source.read_bytes(&mut name.bytes[..length as usize])?;
        if name.as_bytes() != profile.machine_name() {
            return Err(SnapError::Rejected(CheckpointFault::MachineMismatch {
                expected: profile,
                found: name,
            }));
        }

        let mut page_bits = None;
        let next_marker = loop {
            let marker = source.read_u8()?;
            if marker != SUBSECTION {
                break marker;
            }
            let len = source.read_u8()?;
            let mut section = SectionName {
                bytes: [0; u8::MAX as usize],
                len,
            };
            source.read_bytes(&mut section.bytes[..usize::from(len)])?;
            if section.as_bytes() != TARGET_PAGE_BITS {
                return Err(SnapError::Rejected(
                    CheckpointFault::UnsupportedConfigurationSubsection { found: section },
                ));
            }
            if page_bits.is_some() {
                return Err(SnapError::Rejected(CheckpointFault::RepeatedPageSize));
            }
            let version = MigrationSectionVersion::from_wire(be32(source)?);
            if version.wire() != 1 {
                return Err(SnapError::Rejected(CheckpointFault::PageSizeVersion {
                    found: version,
                }));
            }
            page_bits = Some(TargetPageBits(be32(source)?));
        };
        let page_bits = page_bits.unwrap_or_else(|| profile.legacy_page_bits());
        if page_bits != PAGE_BITS {
            return Err(SnapError::Rejected(CheckpointFault::PageSizeMismatch {
                expected: PAGE_BITS,
                found: page_bits,
            }));
        }

        let record = MigrationRecord::read_after_marker(source, next_marker)
            .map_err(|error| error.map_fault(CheckpointFault::Framing))?;
        let ram_section = match record {
            MigrationRecord::Start(section) => section,
            MigrationRecord::Full(section) => {
                return Err(SnapError::Rejected(
                    CheckpointFault::UnsupportedCompleteSection { section },
                ));
            }
            record => {
                return Err(SnapError::Rejected(CheckpointFault::MissingRamStart {
                    record,
                }));
            }
        };
        if ram_section.name().as_bytes() != b"ram"
            || ram_section.instance().wire() != 0
            || ram_section.version() != RAM_VERSION
        {
            return Err(SnapError::Rejected(
                CheckpointFault::UnsupportedRamSection {
                    section: ram_section,
                },
            ));
        }
        Ok(Self {
            profile,
            page_bits,
            ram_section,
        })
    }

    pub const fn profile(self) -> MachineProfile {
        self.profile
    }

    pub const fn page_bits(self) -> TargetPageBits {
        self.page_bits
    }

    pub const fn ram_section(self) -> DeviceSection {
        self.ram_section
    }

    /// Validate RAM framing, block names and page ranges through the first
    /// complete device header.
    /// A returned inspection identifies an unsupported body at the cursor.
    /// RAM is discarded after parsing and no machine is constructed.
    pub fn inspect<R: SnapRead>(
        self,
        source: &mut R,
        scratch: &mut [u8],
    ) -> Result<CheckpointInspection, SnapError<CheckpointFault, R::Error>> {
        let primary_ram = self
            .read_ram(source, scratch, |_| Ok::<(), Infallible>(()))
            .map_err(|error| {
                error.map_fault(|fault| match fault {
                    RamLoadFault::Checkpoint(fault) => fault,
                    RamLoadFault::Destination(impossible) => match impossible {},
                })
            })?;
        let record = MigrationRecord::read(source)
            .map_err(|error| error.map_fault(CheckpointFault::Framing))?;
        let MigrationRecord::Full(first_unsupported) = record else {
            return Err(SnapError::Rejected(
                CheckpointFault::MissingCompleteSection { record },
            ));
        };
        Ok(CheckpointInspection {
            prefix: self,
            primary_ram,
            first_unsupported,
        })
    }

    pub(super) fn read_ram<R, F, Observe>(
        self,
        source: &mut R,
        scratch: &mut [u8],
        mut observe: Observe,
    ) -> Result<RamBlock, SnapError<RamLoadFault<F>, R::Error>>
    where
        R: SnapRead,
        Observe: for<'a> FnMut(RamRecord<'a>) -> Result<(), F>,
    {
        let framing = |error: SnapError<FramingFault, R::Error>| {
            error.map_fault(|fault| RamLoadFault::Checkpoint(CheckpointFault::Framing(fault)))
        };
        let reject = |fault| SnapError::Rejected(RamLoadFault::Checkpoint(fault));
        let destination = |fault| SnapError::Rejected(RamLoadFault::Destination(fault));
        let mut cursor = RamCursor::new(RamPageSize::Kib4);
        let primary_name = self.profile.primary_ram_name();
        let mut primary_ram = None;
        loop {
            let record = cursor.next(source, scratch).map_err(|error| {
                error.map_fault(|fault| {
                    RamLoadFault::Checkpoint(match fault {
                        RamFault::DuplicateBlock { name } if name.as_bytes() == primary_name => {
                            CheckpointFault::DuplicatePrimaryRam
                        }
                        _ => CheckpointFault::Ram(fault),
                    })
                })
            })?;
            match record {
                RamRecord::Block(block) => {
                    if block.name().as_bytes() == primary_name {
                        primary_ram = Some(block);
                    }
                    observe(record).map_err(&destination)?;
                }
                RamRecord::Page(_) => {
                    return Err(reject(CheckpointFault::RamStartContainsPage));
                }
                RamRecord::End => break,
            }
        }
        let primary_ram = primary_ram.ok_or_else(|| reject(CheckpointFault::MissingPrimaryRam))?;
        let ram_id = self.ram_section.id();
        SectionFooters::Present
            .read(source, ram_id)
            .map_err(framing)?;
        loop {
            let record = MigrationRecord::read(source).map_err(framing)?;
            let id = match record {
                MigrationRecord::Part(id) | MigrationRecord::Finish(id) => id,
                MigrationRecord::Full(section) => {
                    return Err(reject(CheckpointFault::UnsupportedCompleteSection {
                        section,
                    }));
                }
                record => {
                    return Err(reject(CheckpointFault::UnexpectedRamRecord { record }));
                }
            };
            if id != ram_id {
                return Err(reject(CheckpointFault::RamSectionId {
                    expected: ram_id,
                    found: id,
                }));
            }
            loop {
                match cursor.next(source, scratch).map_err(|error| {
                    error.map_fault(|fault| RamLoadFault::Checkpoint(CheckpointFault::Ram(fault)))
                })? {
                    RamRecord::Block(_) => {
                        return Err(reject(CheckpointFault::RamContinuationContainsBlock));
                    }
                    record @ RamRecord::Page(_) => observe(record).map_err(&destination)?,
                    RamRecord::End => break,
                }
            }
            SectionFooters::Present.read(source, id).map_err(framing)?;
            if matches!(record, MigrationRecord::Finish(_)) {
                break;
            }
        }

        Ok(primary_ram)
    }
}

/// Findings for the parsed prefix. The complete device body and everything
/// following it remain opaque, and this result cannot authorize restoration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointInspection {
    prefix: CheckpointPrefix,
    primary_ram: RamBlock,
    first_unsupported: DeviceSection,
}

impl CheckpointInspection {
    pub const fn prefix(&self) -> &CheckpointPrefix {
        &self.prefix
    }

    pub const fn primary_ram(&self) -> &RamBlock {
        &self.primary_ram
    }

    pub const fn first_unsupported_section(&self) -> &DeviceSection {
        &self.first_unsupported
    }
}
