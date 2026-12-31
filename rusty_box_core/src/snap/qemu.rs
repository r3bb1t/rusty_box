//! QEMU migration v3 framing, based on QEMU 11.2.0 migration/savevm.h
//! and savevm.c. Device bodies require a matching machine profile.

use super::{ByteCount, SnapError, SnapRead, SnapWrite, StreamResult};
pub mod configuration;
mod decode;
mod encode;
pub mod global_state;
pub mod ram;
mod reader;

use core::fmt;

pub use decode::{
    CheckpointInventory, CheckpointSink, DecodeFault, DecodeOptions, decode_checkpoint,
};
pub use encode::{
    CheckpointLayout, CheckpointSource, EncodeFault, EncodeOptions, encode_checkpoint,
};
pub use reader::{DeviceSubsection, SectionReader};

const MAGIC: [u8; 4] = *b"QEVM";
const END: u8 = 0;
const START: u8 = 1;
const PART: u8 = 2;
const FINISH: u8 = 3;
const FULL: u8 = 4;
const SUBSECTION: u8 = 5;
const DESCRIPTION: u8 = 6;
const CONFIGURATION: u8 = 7;
const COMMAND: u8 = 8;
const FOOTER: u8 = 0x7E;

macro_rules! wire_unit {
    ($name:ident, $repr:ty, $accessor:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[repr(transparent)]
        pub struct $name($repr);

        impl $name {
            pub const fn from_wire(value: $repr) -> Self {
                Self(value)
            }

            pub const fn $accessor(self) -> $repr {
                self.0
            }
        }
    };
}

pub mod firmware;

wire_unit!(EncodedMigrationVersion, u32, wire);
wire_unit!(EncodedMarker, u8, byte);
wire_unit!(MigrationSectionId, u32, wire);
wire_unit!(MigrationInstanceId, u32, wire);
wire_unit!(MigrationSectionVersion, u32, wire);
wire_unit!(CommandCode, u16, wire);
wire_unit!(CommandLength, u16, bytes);
wire_unit!(DescriptionLength, u32, bytes);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationVersion {
    V3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FramingFault {
    BadMagic {
        found: [u8; 4],
    },
    UnsupportedVersion {
        found: EncodedMigrationVersion,
    },
    UnexpectedMarker {
        found: EncodedMarker,
    },
    MissingSectionName {
        section: MigrationSectionId,
    },
    NameContainsNul {
        section: MigrationSectionId,
    },
    SectionNameTooLong {
        section: MigrationSectionId,
        length: ByteCount,
    },
    EmptySubsectionName,
    SubsectionNameContainsNul,
    SubsectionNameTooLong {
        length: ByteCount,
    },
    UnexpectedFooter {
        found: EncodedMarker,
        section: MigrationSectionId,
    },
    FooterIdMismatch {
        expected: MigrationSectionId,
        found: MigrationSectionId,
    },
    UnsupportedCommand {
        code: CommandCode,
        length: CommandLength,
    },
}

impl fmt::Display for FramingFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU migration framing: {self:?}")
    }
}

impl core::error::Error for FramingFault {}

impl MigrationVersion {
    pub fn read<R: SnapRead>(source: &mut R) -> Result<Self, SnapError<FramingFault, R::Error>> {
        let mut found = [0; 4];
        source.read_bytes(&mut found)?;
        if found != MAGIC {
            return Err(SnapError::Rejected(FramingFault::BadMagic { found }));
        }

        let found = EncodedMigrationVersion(be32(source)?);
        if found.wire() != 3 {
            return Err(SnapError::Rejected(FramingFault::UnsupportedVersion {
                found,
            }));
        }
        Ok(Self::V3)
    }

    pub fn write<W: SnapWrite>(self, target: &mut W) -> StreamResult<W::Error> {
        target.write_bytes(&MAGIC)?;
        match self {
            Self::V3 => target.write_bytes(&3_u32.to_be_bytes()),
        }
    }
}

fn be32<R: SnapRead>(source: &mut R) -> StreamResult<R::Error, u32> {
    let mut bytes = [0; 4];
    source.read_bytes(&mut bytes)?;
    Ok(u32::from_be_bytes(bytes))
}

fn be16<R: SnapRead>(source: &mut R) -> StreamResult<R::Error, u16> {
    let mut bytes = [0; 2];
    source.read_bytes(&mut bytes)?;
    Ok(u16::from_be_bytes(bytes))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SectionName {
    bytes: [u8; u8::MAX as usize],
    len: u8,
}

impl SectionName {
    fn from_checked(bytes: &[u8]) -> Self {
        let mut name = Self {
            bytes: [0; u8::MAX as usize],
            len: bytes.len() as u8,
        };
        name.bytes[..bytes.len()].copy_from_slice(bytes);
        name
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }
}

/// A section identified by the stream ID and the device name, instance and
/// version. Only START and FULL records carry this information.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceSection {
    id: MigrationSectionId,
    name: SectionName,
    instance: MigrationInstanceId,
    version: MigrationSectionVersion,
}

impl DeviceSection {
    pub fn new(
        id: MigrationSectionId,
        name: &[u8],
        instance: MigrationInstanceId,
        version: MigrationSectionVersion,
    ) -> Result<Self, FramingFault> {
        if name.is_empty() {
            return Err(FramingFault::MissingSectionName { section: id });
        }
        if name.len() > u8::MAX as usize {
            return Err(FramingFault::SectionNameTooLong {
                section: id,
                length: ByteCount::new(name.len() as u64),
            });
        }
        if name.contains(&0) {
            return Err(FramingFault::NameContainsNul { section: id });
        }
        Ok(Self {
            id,
            name: SectionName::from_checked(name),
            instance,
            version,
        })
    }

    pub const fn id(&self) -> MigrationSectionId {
        self.id
    }

    pub const fn name(&self) -> &SectionName {
        &self.name
    }

    pub const fn instance(&self) -> MigrationInstanceId {
        self.instance
    }

    pub const fn version(&self) -> MigrationSectionVersion {
        self.version
    }

    fn read<R: SnapRead>(source: &mut R) -> Result<Self, SnapError<FramingFault, R::Error>> {
        let id = MigrationSectionId(be32(source)?);
        let len = source.read_u8()?;
        if len == 0 {
            return Err(SnapError::Rejected(FramingFault::MissingSectionName {
                section: id,
            }));
        }
        let mut name = SectionName {
            bytes: [0; u8::MAX as usize],
            len,
        };
        source.read_bytes(&mut name.bytes[..usize::from(len)])?;
        if name.as_bytes().contains(&0) {
            return Err(SnapError::Rejected(FramingFault::NameContainsNul {
                section: id,
            }));
        }
        Ok(Self {
            id,
            name,
            instance: MigrationInstanceId(be32(source)?),
            version: MigrationSectionVersion(be32(source)?),
        })
    }

    fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        target.write_bytes(&self.id.0.to_be_bytes())?;
        target.write_u8(self.name.len)?;
        target.write_bytes(self.name.as_bytes())?;
        target.write_bytes(&self.instance.0.to_be_bytes())?;
        target.write_bytes(&self.version.0.to_be_bytes())
    }
}

/// Top-level record heads. Section bodies, configuration subsections and
/// the VM description are consumed separately by the relevant profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationRecord {
    End,
    Start(DeviceSection),
    Part(MigrationSectionId),
    Finish(MigrationSectionId),
    Full(DeviceSection),
    Configuration,
    Description(DescriptionLength),
}

impl MigrationRecord {
    pub fn read<R: SnapRead>(source: &mut R) -> Result<Self, SnapError<FramingFault, R::Error>> {
        let marker = source.read_u8()?;
        Self::read_after_marker(source, marker)
    }

    fn read_after_marker<R: SnapRead>(
        source: &mut R,
        marker: u8,
    ) -> Result<Self, SnapError<FramingFault, R::Error>> {
        let record = match marker {
            END => Self::End,
            START => Self::Start(DeviceSection::read(source)?),
            PART => Self::Part(MigrationSectionId(be32(source)?)),
            FINISH => Self::Finish(MigrationSectionId(be32(source)?)),
            FULL => Self::Full(DeviceSection::read(source)?),
            CONFIGURATION => Self::Configuration,
            DESCRIPTION => Self::Description(DescriptionLength(be32(source)?)),
            COMMAND => {
                let code = CommandCode(be16(source)?);
                let length = CommandLength(be16(source)?);
                return Err(SnapError::Rejected(FramingFault::UnsupportedCommand {
                    code,
                    length,
                }));
            }
            _ => {
                return Err(SnapError::Rejected(FramingFault::UnexpectedMarker {
                    found: EncodedMarker(marker),
                }));
            }
        };
        Ok(record)
    }

    pub fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        match self {
            Self::End => target.write_u8(END),
            Self::Start(section) => {
                target.write_u8(START)?;
                section.write(target)
            }
            Self::Part(id) => {
                target.write_u8(PART)?;
                target.write_bytes(&id.0.to_be_bytes())
            }
            Self::Finish(id) => {
                target.write_u8(FINISH)?;
                target.write_bytes(&id.0.to_be_bytes())
            }
            Self::Full(section) => {
                target.write_u8(FULL)?;
                section.write(target)
            }
            Self::Configuration => target.write_u8(CONFIGURATION),
            Self::Description(len) => {
                target.write_u8(DESCRIPTION)?;
                target.write_bytes(&len.0.to_be_bytes())
            }
        }
    }
}

/// Whether the machine profile sends section footers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SectionFooters {
    Absent,
    Present,
}

impl SectionFooters {
    pub fn read<R: SnapRead>(
        self,
        source: &mut R,
        section: MigrationSectionId,
    ) -> Result<(), SnapError<FramingFault, R::Error>> {
        if self == Self::Absent {
            return Ok(());
        }
        let marker = source.read_u8()?;
        if marker != FOOTER {
            return Err(SnapError::Rejected(FramingFault::UnexpectedFooter {
                found: EncodedMarker(marker),
                section,
            }));
        }
        let found = MigrationSectionId(be32(source)?);
        if found != section {
            return Err(SnapError::Rejected(FramingFault::FooterIdMismatch {
                expected: section,
                found,
            }));
        }
        Ok(())
    }

    pub fn write<W: SnapWrite>(
        self,
        target: &mut W,
        section: MigrationSectionId,
    ) -> StreamResult<W::Error> {
        if self == Self::Present {
            target.write_u8(FOOTER)?;
            target.write_bytes(&section.0.to_be_bytes())?;
        }
        Ok(())
    }
}
