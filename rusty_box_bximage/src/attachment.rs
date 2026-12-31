//! Type erasure at the point where a concrete VM takes a disk.

use core::fmt;

use crate::checkpoint::{CheckpointDiskIdentity, DiskBinding, DiskGeneration};
use crate::disk::{
    AddressFault, ByteCount, GuestCapacity, GuestOffset, GuestRange, ReadDisk, WriteDisk,
};
use crate::raw::RawError;
use crate::storage::SliceError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskAccess {
    ReadOnly,
    ReadWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentOperation {
    Write,
}

/// A status from a caller-owned storage implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct StorageStatus(u32);

impl StorageStatus {
    pub const fn from_code(code: u32) -> Self {
        Self(code)
    }

    pub const fn code(self) -> u32 {
        self.0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AttachmentError {
    #[error(transparent)]
    Address(#[from] AddressFault),
    #[error("read-only disk refused {operation:?}")]
    ReadOnly { operation: AttachmentOperation },
    #[error(transparent)]
    RawMemory(#[from] RawError<SliceError>),
    #[error(transparent)]
    QcowMemoryRead(#[from] crate::qcow2::QcowError<SliceError>),
    #[error(transparent)]
    QcowMemoryWrite(#[from] crate::qcow2::write::WriteError<SliceError>),
    #[cfg(feature = "std")]
    #[error(transparent)]
    RawFile(#[from] RawError<std::io::Error>),
    #[cfg(feature = "std")]
    #[error(transparent)]
    QcowFileRead(#[from] crate::qcow2::QcowError<std::io::Error, crate::files::GraphReadFault>),
    #[cfg(feature = "std")]
    #[error(transparent)]
    QcowFileWrite(#[from] crate::qcow2::write::WriteError<std::io::Error>),
    #[cfg(all(feature = "std", feature = "luks"))]
    #[error(transparent)]
    QcowLuks(#[from] crate::qcow2::QcowError<std::io::Error>),
    #[error("storage backend could not read at {at:?} ({status:?})")]
    DeviceRead {
        at: GuestOffset,
        status: StorageStatus,
    },
    #[error("storage backend could not write at {at:?} ({status:?})")]
    DeviceWrite {
        at: GuestOffset,
        status: StorageStatus,
    },
    #[error("storage backend could not flush ({status:?})")]
    DeviceFlush { status: StorageStatus },
}

/// Adapt a disk with a supported concrete error to the machine attachment
/// boundary while retaining the original failure.
pub struct AttachableDisk<D>(D);

impl<D> AttachableDisk<D> {
    pub const fn new(disk: D) -> Self {
        Self(disk)
    }

    pub fn into_inner(self) -> D {
        self.0
    }
}

impl<D: ReadDisk> ReadDisk for AttachableDisk<D>
where
    D::Error: Into<AttachmentError>,
{
    type Error = AttachmentError;

    fn capacity(&self) -> GuestCapacity {
        self.0.capacity()
    }

    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        self.0.read(at, out).map_err(Into::into)
    }
}

impl<D: WriteDisk> WriteDisk for AttachableDisk<D>
where
    D::Error: Into<AttachmentError>,
{
    fn write(&mut self, at: GuestOffset, data: &[u8]) -> Result<(), Self::Error> {
        self.0.write(at, data).map_err(Into::into)
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.0.flush().map_err(Into::into)
    }
}

/// A disk lent or moved into a machine. Each constructor names its access
/// capability. Type erasure is confined to this adapter because PC and Arm
/// boards have concrete device slots (R8).
pub struct Attachment {
    backend: Backend,
    checkpoint: Option<CheckpointDisk>,
}

struct CheckpointDisk {
    identity: CheckpointDiskIdentity,
    generation: Option<DiskGeneration>,
}

enum Backend {
    BorrowedRead(&'static mut (dyn ReadDisk<Error = AttachmentError> + Send + Sync)),
    BorrowedWrite(&'static mut (dyn WriteDisk<Error = AttachmentError> + Send + Sync)),
    #[cfg(feature = "alloc")]
    OwnedRead(alloc::boxed::Box<dyn ReadDisk<Error = AttachmentError> + Send + Sync>),
    #[cfg(feature = "alloc")]
    OwnedWrite(alloc::boxed::Box<dyn WriteDisk<Error = AttachmentError> + Send + Sync>),
}

impl Attachment {
    pub fn borrow_read_only<D>(disk: &'static mut D) -> Self
    where
        D: ReadDisk<Error = AttachmentError> + Send + Sync,
    {
        Self::new(Backend::BorrowedRead(disk))
    }

    pub fn borrow_writable<D>(disk: &'static mut D) -> Self
    where
        D: WriteDisk<Error = AttachmentError> + Send + Sync,
    {
        Self::new(Backend::BorrowedWrite(disk))
    }

    #[cfg(feature = "alloc")]
    pub fn own_read_only<D>(disk: D) -> Self
    where
        D: ReadDisk<Error = AttachmentError> + Send + Sync + 'static,
    {
        Self::new(Backend::OwnedRead(alloc::boxed::Box::new(disk)))
    }

    #[cfg(feature = "alloc")]
    pub fn own_writable<D>(disk: D) -> Self
    where
        D: WriteDisk<Error = AttachmentError> + Send + Sync + 'static,
    {
        Self::new(Backend::OwnedWrite(alloc::boxed::Box::new(disk)))
    }

    const fn new(backend: Backend) -> Self {
        Self {
            backend,
            checkpoint: None,
        }
    }

    pub(crate) fn with_checkpoint_binding(mut self, binding: DiskBinding) -> Self {
        self.checkpoint = Some(CheckpointDisk {
            identity: binding.identity(),
            generation: Some(binding.generation()),
        });
        self
    }

    /// Assign a stable identity for future checkpoint captures.
    pub const fn with_checkpoint_identity(mut self, identity: CheckpointDiskIdentity) -> Self {
        self.checkpoint = Some(CheckpointDisk {
            identity,
            generation: None,
        });
        self
    }

    /// The identity used when capturing this disk after a guest write.
    pub const fn checkpoint_identity(&self) -> Option<CheckpointDiskIdentity> {
        match &self.checkpoint {
            Some(checkpoint) => Some(checkpoint.identity),
            None => None,
        }
    }

    /// Proof for the bytes at attachment time. Any nonempty guest write may
    /// invalidate it, even when the backend reports an I/O failure.
    pub const fn checkpoint_binding(&self) -> Option<DiskBinding> {
        match &self.checkpoint {
            Some(CheckpointDisk {
                identity,
                generation: Some(generation),
            }) => Some(identity.with_generation(*generation)),
            _ => None,
        }
    }

    pub const fn access(&self) -> DiskAccess {
        match &self.backend {
            Backend::BorrowedRead(_) => DiskAccess::ReadOnly,
            Backend::BorrowedWrite(_) => DiskAccess::ReadWrite,
            #[cfg(feature = "alloc")]
            Backend::OwnedRead(_) => DiskAccess::ReadOnly,
            #[cfg(feature = "alloc")]
            Backend::OwnedWrite(_) => DiskAccess::ReadWrite,
        }
    }

    pub fn write(&mut self, at: GuestOffset, data: &[u8]) -> Result<(), AttachmentError> {
        GuestRange::checked(at, ByteCount::of(data), self.capacity())?;
        if self.access() == DiskAccess::ReadWrite && !data.is_empty() {
            if let Some(checkpoint) = &mut self.checkpoint {
                checkpoint.generation = None;
            }
        }
        match &mut self.backend {
            Backend::BorrowedWrite(disk) => disk.write(at, data),
            #[cfg(feature = "alloc")]
            Backend::OwnedWrite(disk) => disk.write(at, data),
            Backend::BorrowedRead(_) => Err(AttachmentError::ReadOnly {
                operation: AttachmentOperation::Write,
            }),
            #[cfg(feature = "alloc")]
            Backend::OwnedRead(_) => Err(AttachmentError::ReadOnly {
                operation: AttachmentOperation::Write,
            }),
        }
    }

    pub fn flush(&mut self) -> Result<(), AttachmentError> {
        match &mut self.backend {
            Backend::BorrowedWrite(disk) => disk.flush(),
            #[cfg(feature = "alloc")]
            Backend::OwnedWrite(disk) => disk.flush(),
            Backend::BorrowedRead(_) => Ok(()),
            #[cfg(feature = "alloc")]
            Backend::OwnedRead(_) => Ok(()),
        }
    }
}

impl ReadDisk for Attachment {
    type Error = AttachmentError;

    fn capacity(&self) -> GuestCapacity {
        match &self.backend {
            Backend::BorrowedRead(disk) => disk.capacity(),
            Backend::BorrowedWrite(disk) => disk.capacity(),
            #[cfg(feature = "alloc")]
            Backend::OwnedRead(disk) => disk.capacity(),
            #[cfg(feature = "alloc")]
            Backend::OwnedWrite(disk) => disk.capacity(),
        }
    }

    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        GuestRange::checked(at, ByteCount::of(out), self.capacity())?;
        match &mut self.backend {
            Backend::BorrowedRead(disk) => disk.read(at, out),
            Backend::BorrowedWrite(disk) => disk.read(at, out),
            #[cfg(feature = "alloc")]
            Backend::OwnedRead(disk) => disk.read(at, out),
            #[cfg(feature = "alloc")]
            Backend::OwnedWrite(disk) => disk.read(at, out),
        }
    }
}

impl fmt::Debug for Attachment {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("Attachment")
            .field("access", &self.access())
            .field("capacity", &self.capacity())
            .finish()
    }
}
