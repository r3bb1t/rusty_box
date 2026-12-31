use core::fmt;

use super::configuration::{MachineProfile, write_savevm_prefix};
use super::ram::{self, RamBlock, RamBlockName, RamFault, RamPageOffset, RamPageSize};
use super::{
    DescriptionLength, DeviceSection, FramingFault, MigrationRecord, MigrationSectionId,
    SectionFooters,
};
use crate::snap::{ByteCount, ItemCount, SnapError, SnapWrite};

#[derive(Clone, Copy, Debug)]
pub struct EncodeOptions<'a> {
    pub profile: MachineProfile,
    pub ram_section: MigrationSectionId,
    pub description: Option<&'a [u8]>,
}

#[derive(Clone, Copy, Debug)]
pub struct CheckpointLayout<'a> {
    pub ram: &'a [RamBlock],
    pub devices: &'a [DeviceSection],
}

const PAGE_BYTES: usize = RamPageSize::Kib4.bytes();

/// Read a stopped machine in the layout qualified by its adapter.
pub trait CheckpointSource {
    type Fault;

    /// Fill one pinned 4 KiB page from the declared RAM block.
    fn read_ram_page(
        &mut self,
        block: &RamBlock,
        offset: RamPageOffset,
        page: &mut [u8; PAGE_BYTES],
    ) -> Result<(), Self::Fault>;

    /// Write only the versioned device body, including its subsections.
    fn write_device<W: SnapWrite>(
        &mut self,
        device: &DeviceSection,
        target: &mut W,
    ) -> Result<(), SnapError<Self::Fault, W::Error>>;
}

#[derive(Debug)]
pub enum EncodeFault<F> {
    Framing(FramingFault),
    Ram(RamFault),
    Source(F),
    MissingPrimaryRam,
    InvalidBlockLength {
        name: RamBlockName,
        length: ByteCount,
    },
    RamLengthOverflow,
    DuplicateSectionId {
        section: MigrationSectionId,
    },
    DuplicateDevice {
        section: DeviceSection,
    },
    DescriptionTooLong {
        length: ByteCount,
    },
}

impl<F: fmt::Debug> fmt::Display for EncodeFault<F> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU checkpoint encode: {self:?}")
    }
}

impl<F: core::error::Error + 'static> core::error::Error for EncodeFault<F> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Framing(fault) => Some(fault),
            Self::Ram(fault) => Some(fault),
            Self::Source(fault) => Some(fault),
            _ => None,
        }
    }
}

struct Description<'a> {
    length: DescriptionLength,
    bytes: &'a [u8],
}

/// Encode a QEMU 11.2 single-channel `savevm` stream. Validation of the
/// machine's platform state and publication of the resulting bytes belong
/// to the caller. A transport or source fault leaves an incomplete stream.
pub fn encode_checkpoint<W: SnapWrite, S: CheckpointSource>(
    target: &mut W,
    options: EncodeOptions<'_>,
    layout: CheckpointLayout<'_>,
    scratch: &mut [u8],
    source: &mut S,
) -> Result<(), SnapError<EncodeFault<S::Fault>, W::Error>> {
    let supplied = ByteCount::new(scratch.len() as u64);
    let page = scratch.first_chunk_mut::<PAGE_BYTES>().ok_or_else(|| {
        SnapError::Rejected(EncodeFault::Ram(RamFault::ScratchTooShort {
            required: RamPageSize::Kib4,
            supplied,
        }))
    })?;
    let page_bytes = PAGE_BYTES as u64;
    let total =
        validate_ram(options.profile, layout.ram, page_bytes).map_err(SnapError::Rejected)?;
    validate_devices(options.ram_section, layout.devices).map_err(SnapError::Rejected)?;
    let description = options
        .description
        .map(|description| {
            u32::try_from(description.len())
                .map(|size| Description {
                    length: DescriptionLength::from_wire(size),
                    bytes: description,
                })
                .map_err(|_| {
                    SnapError::Rejected(EncodeFault::DescriptionTooLong {
                        length: ByteCount::new(description.len() as u64),
                    })
                })
        })
        .transpose()?;

    let ram_id = options.ram_section;
    write_savevm_prefix(target, options.profile, ram_id)
        .map_err(|error| error.map_fault(EncodeFault::Framing))?;
    ram::write_inventory(target, layout.ram, ByteCount::new(total))?;
    SectionFooters::Present.write(target, ram_id)?;
    MigrationRecord::Finish(ram_id).write(target)?;
    for block in layout.ram {
        let mut cursor = 0;
        while cursor < block.length().bytes() {
            let offset = RamPageOffset::from_bytes(cursor);
            source
                .read_ram_page(block, offset, page)
                .map_err(|fault| SnapError::Rejected(EncodeFault::Source(fault)))?;
            ram::write_page(target, block.name(), offset, page)?;
            cursor += page_bytes;
        }
    }
    ram::write_end(target)?;
    SectionFooters::Present.write(target, ram_id)?;
    for device in layout.devices {
        MigrationRecord::Full(*device).write(target)?;
        source
            .write_device(device, target)
            .map_err(|error| error.map_fault(EncodeFault::Source))?;
        SectionFooters::Present.write(target, device.id())?;
    }
    MigrationRecord::End.write(target)?;
    if let Some(description) = description {
        MigrationRecord::Description(description.length).write(target)?;
        target.write_bytes(description.bytes)?;
    }
    Ok(())
}

fn validate_ram<F>(
    profile: MachineProfile,
    blocks: &[RamBlock],
    page_bytes: u64,
) -> Result<u64, EncodeFault<F>> {
    if blocks.len() > ram::MAX_RAM_BLOCKS {
        return Err(EncodeFault::Ram(RamFault::InventoryFull {
            limit: ItemCount::new(ram::MAX_RAM_BLOCKS),
        }));
    }
    if !blocks
        .iter()
        .any(|block| block.name().as_bytes() == profile.primary_ram_name())
    {
        return Err(EncodeFault::MissingPrimaryRam);
    }
    let mut total = 0_u64;
    for (index, block) in blocks.iter().enumerate() {
        let length = block.length();
        if length.bytes() == 0 || !length.bytes().is_multiple_of(page_bytes) {
            return Err(EncodeFault::InvalidBlockLength {
                name: *block.name(),
                length,
            });
        }
        if blocks[..index]
            .iter()
            .any(|earlier| earlier.name() == block.name())
        {
            return Err(EncodeFault::Ram(RamFault::DuplicateBlock {
                name: *block.name(),
            }));
        }
        total = total
            .checked_add(length.bytes())
            .ok_or(EncodeFault::RamLengthOverflow)?;
    }
    Ok(total)
}

fn validate_devices<F>(
    ram: MigrationSectionId,
    devices: &[DeviceSection],
) -> Result<(), EncodeFault<F>> {
    for (index, device) in devices.iter().enumerate() {
        let earlier = &devices[..index];
        if device.id() == ram || earlier.iter().any(|other| other.id() == device.id()) {
            return Err(EncodeFault::DuplicateSectionId {
                section: device.id(),
            });
        }
        if (device.name().as_bytes() == b"ram" && device.instance().wire() == 0)
            || earlier
                .iter()
                .any(|other| other.name() == device.name() && other.instance() == device.instance())
        {
            return Err(EncodeFault::DuplicateDevice { section: *device });
        }
    }
    Ok(())
}
