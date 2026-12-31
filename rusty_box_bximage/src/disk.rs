//! Guest disk capabilities and address units shared by image formats.

pub use crate::storage::{FileLength, FileOffset};

const SECTOR_BYTES: u64 = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct GuestOffset(u64);

impl GuestOffset {
    pub const ZERO: Self = Self(0);

    pub const fn from_bytes(bytes: u64) -> Self {
        Self(bytes)
    }

    pub const fn bytes(self) -> u64 {
        self.0
    }

    pub fn from_lba(lba: Lba) -> Result<Self, AddressFault> {
        lba.0
            .checked_mul(SECTOR_BYTES)
            .map(Self)
            .ok_or(AddressFault::LbaOverflow { lba })
    }

    pub fn checked_add(self, len: ByteCount) -> Result<Self, AddressFault> {
        self.0
            .checked_add(len.0)
            .map(Self)
            .ok_or(AddressFault::EndOverflow { start: self, len })
    }
}

/// A logical block address in 512-byte sectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct Lba(u64);

impl Lba {
    pub const fn new(index: u64) -> Self {
        Self(index)
    }

    pub const fn index(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct SectorCount(u64);

impl SectorCount {
    pub const fn new(count: u64) -> Self {
        Self(count)
    }

    pub const fn count(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct ByteCount(u64);

impl ByteCount {
    pub const fn from_bytes(count: u64) -> Self {
        Self(count)
    }

    pub const fn bytes(self) -> u64 {
        self.0
    }

    pub const fn of(buffer: &[u8]) -> Self {
        Self(buffer.len() as u64)
    }
}

/// The virtual size of a disk, which is always a whole number of sectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct GuestCapacity(u64);

impl GuestCapacity {
    pub const ZERO: Self = Self(0);

    pub const fn from_bytes(bytes: u64) -> Result<Self, AddressFault> {
        if bytes % SECTOR_BYTES != 0 {
            return Err(AddressFault::UnalignedCapacity {
                length: ByteCount(bytes),
            });
        }
        Ok(Self(bytes))
    }

    pub const fn bytes(self) -> u64 {
        self.0
    }

    pub const fn sectors(self) -> SectorCount {
        SectorCount(self.0 / SECTOR_BYTES)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestRange {
    start: GuestOffset,
    len: ByteCount,
}

impl GuestRange {
    pub fn checked(
        start: GuestOffset,
        len: ByteCount,
        capacity: GuestCapacity,
    ) -> Result<Self, AddressFault> {
        if start.checked_add(len)?.0 > capacity.0 {
            return Err(AddressFault::BeyondCapacity {
                start,
                len,
                capacity,
            });
        }
        Ok(Self { start, len })
    }

    pub const fn start(self) -> GuestOffset {
        self.start
    }

    pub const fn len(self) -> ByteCount {
        self.len
    }

    pub const fn is_empty(self) -> bool {
        self.len.0 == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AddressFault {
    #[error("512-byte sector index {lba:?} overflows a guest address")]
    LbaOverflow { lba: Lba },
    #[error("guest range at {start:?} with length {len:?} overflows")]
    EndOverflow { start: GuestOffset, len: ByteCount },
    #[error("guest range at {start:?} with length {len:?} exceeds {capacity:?}")]
    BeyondCapacity {
        start: GuestOffset,
        len: ByteCount,
        capacity: GuestCapacity,
    },
    #[error("disk length {length:?} is not a multiple of 512 bytes")]
    UnalignedCapacity { length: ByteCount },
}

/// A guest-visible disk. Reads fill the entire buffer or return an error.
pub trait ReadDisk {
    type Error;

    fn capacity(&self) -> GuestCapacity;
    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error>;
}

/// An attachment with explicit write access.
pub trait WriteDisk: ReadDisk {
    fn write(&mut self, at: GuestOffset, data: &[u8]) -> Result<(), Self::Error>;
    fn flush(&mut self) -> Result<(), Self::Error>;
}

pub use crate::attachment::{
    AttachableDisk, Attachment, AttachmentError, AttachmentOperation, DiskAccess, StorageStatus,
};

/// Guest offsets and physical file offsets cannot be interchanged.
///
/// ```compile_fail
/// use rusty_box_bximage::disk::{FileOffset, ReadDisk};
///
/// fn read_at_file_offset<D: ReadDisk>(disk: &mut D, at: FileOffset, out: &mut [u8]) {
///     let _ = disk.read(at, out);
/// }
/// ```
const _: () = ();
