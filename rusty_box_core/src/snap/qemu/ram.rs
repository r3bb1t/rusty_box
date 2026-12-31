//! RAM section records for ordinary single-channel QEMU savevm streams.
//! Callers associate block names with their own memory map and validate
//! block lengths and page offsets before installing state.

use core::fmt;

use crate::snap::{ByteCount, SnapError, SnapRead, StreamResult};

const ZERO: u64 = 0x02;
const MEM_SIZE: u64 = 0x04;
const PAGE: u64 = 0x08;
const EOS: u64 = 0x10;
const CONTINUE: u64 = 0x20;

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
    pub const fn name(&self) -> &RamBlockName {
        &self.name
    }

    pub const fn length(&self) -> ByteCount {
        self.length
    }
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
    RepeatedInventory,
    MissingInitialBlock,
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
/// Full and zero pages use the caller's scratch buffer.
pub struct RamCursor {
    page_size: RamPageSize,
    active: Option<RamBlockName>,
    inventory: RamInventory,
}

enum RamInventory {
    Pending,
    Reading(ByteCount),
    Finished,
}

impl RamCursor {
    pub const fn new(page_size: RamPageSize) -> Self {
        Self {
            page_size,
            active: None,
            inventory: RamInventory::Pending,
        }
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
            if let RamInventory::Reading(remaining) = self.inventory {
                let name = RamBlockName::read(source)?;
                let length = be64(source)?;
                if length == 0 || length & (page_size - 1) != 0 || length > remaining.bytes() {
                    return Err(SnapError::Rejected(RamFault::BadBlockLength {
                        found: ByteCount::new(length),
                        inventory_remaining: remaining,
                    }));
                }
                self.inventory = if length == remaining.bytes() {
                    RamInventory::Finished
                } else {
                    RamInventory::Reading(ByteCount::new(remaining.bytes() - length))
                };
                return Ok(RamRecord::Block(RamBlock {
                    name,
                    length: ByteCount::new(length),
                }));
            }

            let word = be64(source)?;
            let flags = word & (page_size - 1);
            let offset = RamPageOffset(word & !(page_size - 1));
            match flags & !CONTINUE {
                MEM_SIZE if flags == MEM_SIZE => {
                    if !matches!(self.inventory, RamInventory::Pending) {
                        return Err(SnapError::Rejected(RamFault::RepeatedInventory));
                    }
                    self.inventory = if offset.0 == 0 {
                        RamInventory::Finished
                    } else {
                        RamInventory::Reading(ByteCount::new(offset.0))
                    };
                }
                ZERO | PAGE => {
                    let name = if flags & CONTINUE == 0 {
                        RamBlockName::read(source)?
                    } else {
                        self.active
                            .ok_or(SnapError::Rejected(RamFault::MissingInitialBlock))?
                    };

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

                    self.active = Some(name);
                    return Ok(RamRecord::Page(RamPage {
                        name,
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
