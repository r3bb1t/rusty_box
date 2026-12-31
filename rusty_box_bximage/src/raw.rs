//! Raw disk images whose physical and guest byte layouts coincide.

use crate::disk::{
    AddressFault, ByteCount, GuestCapacity, GuestOffset, GuestRange, ReadDisk, WriteDisk,
};
use crate::storage::{FileOffset, ReadStore, WriteStore};

#[derive(Debug, thiserror::Error)]
pub enum RawError<E> {
    #[error(transparent)]
    Address(#[from] AddressFault),
    #[error("could not determine raw image length")]
    Length {
        #[source]
        source: E,
    },
    #[error("could not read raw image at {at:?}")]
    Read {
        at: FileOffset,
        #[source]
        source: E,
    },
    #[error("could not write raw image at {at:?}")]
    Write {
        at: FileOffset,
        #[source]
        source: E,
    },
    #[error("could not flush raw image")]
    Flush {
        #[source]
        source: E,
    },
}

pub struct RawDisk<S> {
    store: S,
    capacity: GuestCapacity,
}

impl<S: ReadStore> RawDisk<S> {
    pub fn open(store: S) -> Result<Self, RawError<S::Error>> {
        let length = store
            .length()
            .map_err(|source| RawError::Length { source })?;
        let capacity = GuestCapacity::from_bytes(length.bytes())?;
        Ok(Self { store, capacity })
    }

    pub fn into_store(self) -> S {
        self.store
    }
}

impl<S: ReadStore> ReadDisk for RawDisk<S> {
    type Error = RawError<S::Error>;

    fn capacity(&self) -> GuestCapacity {
        self.capacity
    }

    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        GuestRange::checked(at, ByteCount::of(out), self.capacity)?;
        let at = FileOffset::from_bytes(at.bytes());
        self.store
            .read_exact_at(at, out)
            .map_err(|source| RawError::Read { at, source })
    }
}

impl<S: WriteStore> WriteDisk for RawDisk<S> {
    fn write(&mut self, at: GuestOffset, data: &[u8]) -> Result<(), Self::Error> {
        GuestRange::checked(at, ByteCount::of(data), self.capacity)?;
        let at = FileOffset::from_bytes(at.bytes());
        self.store
            .write_all_at(at, data)
            .map_err(|source| RawError::Write { at, source })
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.store
            .flush()
            .map_err(|source| RawError::Flush { source })
    }
}
