use core::fmt;

use super::configuration::{CheckpointFault, CheckpointPrefix, MachineProfile, RamLoadFault};
use super::ram::{RamBlock, RamPage, RamRecord};
use super::{
    DescriptionLength, DeviceSection, MigrationRecord, MigrationSectionId, SectionFooters,
    SectionReader,
};
use crate::snap::{ByteCount, ItemCount, SnapError, SnapRead, StreamError, StreamOffset};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeOptions {
    profile: MachineProfile,
    description: Option<DescriptionPolicy>,
    require_end: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DescriptionPolicy {
    Required(ByteCount),
    Optional(ByteCount),
}

impl DecodeOptions {
    pub const fn new(profile: MachineProfile) -> Self {
        Self {
            profile,
            description: None,
            require_end: false,
        }
    }

    /// Require and consume the optional metadata record after the end marker.
    /// Only the record's declared length is used, never its contents.
    pub const fn with_description_limit(mut self, maximum: ByteCount) -> Self {
        self.description = Some(DescriptionPolicy::Required(maximum));
        self
    }

    /// Accept EOF alone or consume one bounded QEMU VM description after EOF.
    /// Pair this with `with_required_end` for a standalone checkpoint.
    pub const fn with_optional_description_limit(mut self, maximum: ByteCount) -> Self {
        self.description = Some(DescriptionPolicy::Optional(maximum));
        self
    }

    /// Require the reader's exact boundary after EOF and any requested description.
    /// Use a reader that reports reads past its boundary as `StreamError::Truncated`.
    pub const fn with_required_end(mut self) -> Self {
        self.require_end = true;
        self
    }
}

/// A profile-specific sink for inactive machine state. Faults and transport
/// errors stop the decode without calling `finish`.
pub trait CheckpointSink {
    type Fault;

    fn ram_block(&mut self, block: RamBlock) -> Result<(), Self::Fault>;
    fn ram_page(&mut self, page: RamPage<'_>) -> Result<(), Self::Fault>;

    /// Decode exactly the known body, including owned subsections. A body
    /// has no universal byte length, so unknown versions and devices must
    /// be rejected at the current position.
    fn complete_section<R: SnapRead>(
        &mut self,
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> Result<(), SnapError<Self::Fault, R::Error>>;

    /// Check that the staged machine received every mandatory device and
    /// memory region before a caller is allowed to prepare it for activation.
    fn finish(&mut self, inventory: &CheckpointInventory<'_>) -> Result<(), Self::Fault>;
}

#[derive(Debug)]
pub enum DecodeFault<F> {
    Checkpoint(CheckpointFault),
    Destination(F),
    DuplicateSectionId {
        section: MigrationSectionId,
    },
    DuplicateDevice {
        section: DeviceSection,
    },
    InventoryFull {
        limit: ItemCount,
    },
    UnexpectedRecord {
        record: MigrationRecord,
    },
    MissingDescription {
        record: MigrationRecord,
    },
    DescriptionTooLong {
        declared: DescriptionLength,
        limit: ByteCount,
    },
    TrailingBytes {
        at: Option<StreamOffset>,
    },
}

impl<F: fmt::Debug> fmt::Display for DecodeFault<F> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU checkpoint decode: {self:?}")
    }
}

impl<F: core::error::Error + 'static> core::error::Error for DecodeFault<F> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Checkpoint(fault) => Some(fault),
            Self::Destination(fault) => Some(fault),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct CheckpointInventory<'a> {
    prefix: CheckpointPrefix,
    primary_ram: RamBlock,
    sections: &'a [Option<DeviceSection>],
}

impl<'a> CheckpointInventory<'a> {
    pub const fn prefix(&self) -> CheckpointPrefix {
        self.prefix
    }

    pub const fn primary_ram(&self) -> &RamBlock {
        &self.primary_ram
    }

    /// Filled entries from the caller's workspace, in stream order.
    pub const fn sections(&self) -> &'a [Option<DeviceSection>] {
        self.sections
    }
}

/// Decode a QEMU 11.2 `savevm` checkpoint for a pinned machine class. The
/// RAM section uses START/PART/END records, followed by FULL device sections
/// and EOF. A particular machine's sink owns the acceptance policy and any
/// inactive state produced while decoding.
pub fn decode_checkpoint<'a, R: SnapRead, H: CheckpointSink>(
    source: R,
    options: DecodeOptions,
    scratch: &mut [u8],
    sections: &'a mut [Option<DeviceSection>],
    sink: &mut H,
) -> Result<CheckpointInventory<'a>, SnapError<DecodeFault<H::Fault>, R::Error>> {
    let mut source = SectionReader::new(source);
    let prefix = CheckpointPrefix::read(&mut source, options.profile)
        .map_err(|error| error.map_fault(DecodeFault::Checkpoint))?;
    let destination = |fault| SnapError::Rejected(DecodeFault::Destination(fault));
    let primary_ram = prefix
        .read_ram(&mut source, scratch, |record| match record {
            RamRecord::Block(block) => sink.ram_block(block),
            RamRecord::Page(page) => sink.ram_page(page),
            RamRecord::End => Ok(()),
        })
        .map_err(|error| {
            error.map_fault(|fault| match fault {
                RamLoadFault::Checkpoint(fault) => DecodeFault::Checkpoint(fault),
                RamLoadFault::Destination(fault) => DecodeFault::Destination(fault),
            })
        })?;

    let framing = |fault| DecodeFault::Checkpoint(CheckpointFault::Framing(fault));
    let mut count = 0;
    loop {
        let record =
            MigrationRecord::read(&mut source).map_err(|error| error.map_fault(framing))?;
        let section = match record {
            MigrationRecord::End => break,
            MigrationRecord::Full(section) => section,
            record => {
                return Err(SnapError::Rejected(DecodeFault::UnexpectedRecord {
                    record,
                }));
            }
        };
        if section.id() == prefix.ram_section().id()
            || sections[..count]
                .iter()
                .flatten()
                .any(|seen| seen.id() == section.id())
        {
            return Err(SnapError::Rejected(DecodeFault::DuplicateSectionId {
                section: section.id(),
            }));
        }
        if (section.name() == prefix.ram_section().name()
            && section.instance() == prefix.ram_section().instance())
            || sections[..count]
                .iter()
                .flatten()
                .any(|seen| seen.name() == section.name() && seen.instance() == section.instance())
        {
            return Err(SnapError::Rejected(DecodeFault::DuplicateDevice {
                section,
            }));
        }
        let limit = ItemCount::new(sections.len());
        let slot = sections
            .get_mut(count)
            .ok_or(SnapError::Rejected(DecodeFault::InventoryFull { limit }))?;
        sink.complete_section(&section, &mut source)
            .map_err(|error| error.map_fault(DecodeFault::Destination))?;
        SectionFooters::Present
            .read(&mut source, section.id())
            .map_err(|error| error.map_fault(framing))?;
        *slot = Some(section);
        count += 1;
    }

    let remaining_description = match options.description {
        None => None,
        Some(DescriptionPolicy::Required(limit)) => Some((
            MigrationRecord::read(&mut source).map_err(|error| error.map_fault(framing))?,
            limit,
        )),
        Some(DescriptionPolicy::Optional(limit)) => match source.read_u8() {
            Ok(marker) => Some((
                MigrationRecord::read_after_marker(&mut source, marker)
                    .map_err(|error| error.map_fault(framing))?,
                limit,
            )),
            Err(StreamError::Truncated { available, .. }) if available.bytes() == 0 => None,
            Err(error) => return Err(error.into()),
        },
    };
    if let Some((record, limit)) = remaining_description {
        let MigrationRecord::Description(declared) = record else {
            return Err(SnapError::Rejected(DecodeFault::MissingDescription {
                record,
            }));
        };
        let mut remaining = u64::from(declared.bytes());
        if remaining > limit.bytes() {
            return Err(SnapError::Rejected(DecodeFault::DescriptionTooLong {
                declared,
                limit,
            }));
        }
        while remaining != 0 {
            let count = remaining.min(scratch.len() as u64) as usize;
            source.read_bytes(&mut scratch[..count])?;
            remaining -= count as u64;
        }
    }
    if options.require_end {
        let at = source.position();
        match source.read_u8() {
            Err(StreamError::Truncated { available, .. }) if available.bytes() == 0 => {}
            Err(error) => return Err(error.into()),
            Ok(_) => return Err(SnapError::Rejected(DecodeFault::TrailingBytes { at })),
        }
    }

    let inventory = CheckpointInventory {
        prefix,
        primary_ram,
        sections: &sections[..count],
    };
    sink.finish(&inventory).map_err(destination)?;
    Ok(inventory)
}
