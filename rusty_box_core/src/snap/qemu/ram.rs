//! RAM section records for ordinary single-channel QEMU savevm streams.
//! The cursor checks page ranges against the declared inventory. A caller
//! installing state must also match those blocks to its own memory map.

use core::fmt;

use crate::snap::{ByteCount, ItemCount, SnapError, SnapRead, SnapWrite, StreamResult};

const ZERO: u64 = 0x02;
const MEM_SIZE: u64 = 0x04;
const PAGE: u64 = 0x08;
const EOS: u64 = 0x10;
const CONTINUE: u64 = 0x20;

/// Bound the storage used for RAM block names and lengths independently of
/// the stream. The supported PC and Arm fixture profiles fit this inventory.
pub(super) const MAX_RAM_BLOCKS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RamPageSize {
    Kib4,
    Kib16,
    Kib64,
}

impl RamPageSize {
    pub const fn bytes(self) -> usize {
        match self {
            Self::Kib4 => 4096,
            Self::Kib16 => 16384,
            Self::Kib64 => 65536,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RamBlockName {
    bytes: [u8; u8::MAX as usize],
    length: u8,
}

impl RamBlockName {
    pub fn new(name: &[u8]) -> Result<Self, RamFault> {
        let length = u8::try_from(name.len()).map_err(|_| RamFault::BlockNameTooLong {
            length: ByteCount::new(name.len() as u64),
        })?;
        if length == 0 {
            return Err(RamFault::EmptyBlockName);
        }
        if name.contains(&0) {
            return Err(RamFault::BlockNameContainsNul);
        }
        let mut bytes = [0; u8::MAX as usize];
        bytes[..usize::from(length)].copy_from_slice(name);
        Ok(Self { bytes, length })
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.length)]
    }

    fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        target.write_u8(self.length)?;
        target.write_bytes(self.as_bytes())
    }

    fn read<R: SnapRead>(source: &mut R) -> Result<Self, SnapError<RamFault, R::Error>> {
        let length = source.read_u8()?;
        let mut bytes = [0; u8::MAX as usize];
        source.read_bytes(&mut bytes[..usize::from(length)])?;
        Self::new(&bytes[..usize::from(length)]).map_err(SnapError::Rejected)
    }
}

macro_rules! unit {
    ($name:ident, $raw:ty, $accessor:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(transparent)]
        pub struct $name($raw);

        impl $name {
            pub const fn $accessor(self) -> $raw {
                self.0
            }
        }
    };
}

unit!(RamPageOffset, u64, bytes);
unit!(RamRecordFlags, u64, wire);
unit!(RamFillByte, u8, wire);

impl RamPageOffset {
    pub const fn from_bytes(offset: u64) -> Self {
        Self(offset)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RamBlock {
    name: RamBlockName,
    length: ByteCount,
}

impl RamBlock {
    pub const fn new(name: RamBlockName, length: ByteCount) -> Self {
        Self { name, length }
    }

    pub const fn name(&self) -> &RamBlockName {
        &self.name
    }

    pub const fn length(&self) -> ByteCount {
        self.length
    }
}

pub(super) fn write_inventory<W: SnapWrite>(
    target: &mut W,
    blocks: &[RamBlock],
    total: ByteCount,
) -> StreamResult<W::Error> {
    target.write_bytes(&(total.bytes() | MEM_SIZE).to_be_bytes())?;
    for block in blocks {
        block.name.write(target)?;
        target.write_bytes(&block.length.bytes().to_be_bytes())?;
    }
    write_end(target)
}

pub(super) fn write_page<W: SnapWrite>(
    target: &mut W,
    name: &RamBlockName,
    offset: RamPageOffset,
    data: &[u8],
) -> StreamResult<W::Error> {
    let zero = data.iter().all(|byte| *byte == 0);
    let continuation = if offset.bytes() == 0 { 0 } else { CONTINUE };
    let kind = if zero { ZERO } else { PAGE };
    target.write_bytes(&(offset.bytes() | kind | continuation).to_be_bytes())?;
    if continuation == 0 {
        name.write(target)?;
    }
    if zero {
        target.write_u8(0)
    } else {
        target.write_bytes(data)
    }
}

pub(super) fn write_end<W: SnapWrite>(target: &mut W) -> StreamResult<W::Error> {
    target.write_bytes(&EOS.to_be_bytes())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RamPage<'a> {
    name: RamBlockName,
    offset: RamPageOffset,
    data: &'a [u8],
}

impl<'a> RamPage<'a> {
    pub const fn name(&self) -> &RamBlockName {
        &self.name
    }

    pub const fn offset(&self) -> RamPageOffset {
        self.offset
    }

    pub const fn data(&self) -> &'a [u8] {
        self.data
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RamRecord<'a> {
    Block(RamBlock),
    Page(RamPage<'a>),
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RamFault {
    EmptyBlockName,
    BlockNameContainsNul,
    BlockNameTooLong {
        length: ByteCount,
    },
    BadBlockLength {
        found: ByteCount,
        inventory_remaining: ByteCount,
    },
    MissingInventory,
    RepeatedInventory,
    DuplicateBlock {
        name: RamBlockName,
    },
    InventoryFull {
        limit: ItemCount,
    },
    UnknownBlock {
        name: RamBlockName,
    },
    MissingInitialBlock,
    PageOutsideBlock {
        block: RamBlock,
        offset: RamPageOffset,
    },
    ScratchTooShort {
        required: RamPageSize,
        supplied: ByteCount,
    },
    UnsupportedRecord {
        flags: RamRecordFlags,
        offset: RamPageOffset,
    },
    NonZeroFill {
        value: RamFillByte,
    },
}

impl fmt::Display for RamFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU RAM record: {self:?}")
    }
}

impl core::error::Error for RamFault {}

/// Carries the current block between START, PART and END sections.
/// The inventory holds up to 32 blocks. Full and zero pages use the caller's
/// scratch buffer.
pub struct RamCursor {
    page_size: RamPageSize,
    active: Option<RamBlock>,
    inventory: InventoryState,
    blocks: [Option<RamBlock>; MAX_RAM_BLOCKS],
}

enum InventoryState {
    Pending,
    Reading(ByteCount),
    Finished,
}

impl RamCursor {
    pub const fn new(page_size: RamPageSize) -> Self {
        Self {
            page_size,
            active: None,
            inventory: InventoryState::Pending,
            blocks: [None; MAX_RAM_BLOCKS],
        }
    }

    fn block(&self, name: &RamBlockName) -> Option<RamBlock> {
        self.blocks
            .iter()
            .flatten()
            .find(|block| block.name() == name)
            .copied()
    }

    fn register(&mut self, block: RamBlock) -> Result<(), RamFault> {
        if self.block(block.name()).is_some() {
            return Err(RamFault::DuplicateBlock { name: block.name });
        }
        let entry = self.blocks.iter_mut().find(|entry| entry.is_none()).ok_or(
            RamFault::InventoryFull {
                limit: ItemCount::new(MAX_RAM_BLOCKS),
            },
        )?;
        *entry = Some(block);
        Ok(())
    }

    pub fn next<'a, R: SnapRead>(
        &mut self,
        source: &mut R,
        scratch: &'a mut [u8],
    ) -> Result<RamRecord<'a>, SnapError<RamFault, R::Error>> {
        let page_size = self.page_size.bytes() as u64;
        let supplied = ByteCount::new(scratch.len() as u64);
        let page = scratch
            .get_mut(..self.page_size.bytes())
            .ok_or(SnapError::Rejected(RamFault::ScratchTooShort {
                required: self.page_size,
                supplied,
            }))?;

        loop {
            if let InventoryState::Reading(remaining) = self.inventory {
                let name = RamBlockName::read(source)?;
                let length = be64(source)?;
                if length == 0 || length & (page_size - 1) != 0 || length > remaining.bytes() {
                    return Err(SnapError::Rejected(RamFault::BadBlockLength {
                        found: ByteCount::new(length),
                        inventory_remaining: remaining,
                    }));
                }
                let block = RamBlock {
                    name,
                    length: ByteCount::new(length),
                };
                self.register(block).map_err(SnapError::Rejected)?;
                self.inventory = if length == remaining.bytes() {
                    InventoryState::Finished
                } else {
                    InventoryState::Reading(ByteCount::new(remaining.bytes() - length))
                };
                return Ok(RamRecord::Block(block));
            }

            let word = be64(source)?;
            // The wire puts flags in the low bits of an aligned page address.
            // The exact flag combinations below reject unrecognized low bits.
            let flags = word & (page_size - 1);
            let offset = RamPageOffset(word & !(page_size - 1));
            match flags & !CONTINUE {
                MEM_SIZE if flags == MEM_SIZE => {
                    if !matches!(self.inventory, InventoryState::Pending) {
                        return Err(SnapError::Rejected(RamFault::RepeatedInventory));
                    }
                    self.inventory = if offset.0 == 0 {
                        InventoryState::Finished
                    } else {
                        InventoryState::Reading(ByteCount::new(offset.0))
                    };
                }
                ZERO | PAGE | EOS if matches!(self.inventory, InventoryState::Pending) => {
                    return Err(SnapError::Rejected(RamFault::MissingInventory));
                }
                ZERO | PAGE => {
                    let block = if flags & CONTINUE == 0 {
                        let name = RamBlockName::read(source)?;
                        self.block(&name)
                            .ok_or(SnapError::Rejected(RamFault::UnknownBlock { name }))?
                    } else {
                        self.active
                            .ok_or(SnapError::Rejected(RamFault::MissingInitialBlock))?
                    };

                    if offset
                        .bytes()
                        .checked_add(page_size)
                        .is_none_or(|end| end > block.length().bytes())
                    {
                        return Err(SnapError::Rejected(RamFault::PageOutsideBlock {
                            block,
                            offset,
                        }));
                    }

                    if flags & ZERO != 0 {
                        let found = source.read_u8()?;
                        if found != 0 {
                            return Err(SnapError::Rejected(RamFault::NonZeroFill {
                                value: RamFillByte(found),
                            }));
                        }
                        page.fill(0);
                    } else {
                        source.read_bytes(page)?;
                    }

                    self.active = Some(block);
                    return Ok(RamRecord::Page(RamPage {
                        name: block.name,
                        offset,
                        data: page,
                    }));
                }
                EOS if word == EOS => return Ok(RamRecord::End),
                _ => {
                    return Err(SnapError::Rejected(RamFault::UnsupportedRecord {
                        flags: RamRecordFlags(flags),
                        offset,
                    }));
                }
            }
        }
    }
}

fn be64<R: SnapRead>(source: &mut R) -> StreamResult<R::Error, u64> {
    let mut bytes = [0; 8];
    source.read_bytes(&mut bytes)?;
    Ok(u64::from_be_bytes(bytes))
}
