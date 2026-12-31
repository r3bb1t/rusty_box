//! Positional image storage, separate from guest disk addressing.

use crate::disk::ByteCount;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct FileOffset(u64);

impl FileOffset {
    pub const ZERO: Self = Self(0);

    pub const fn from_bytes(offset: u64) -> Self {
        Self(offset)
    }

    pub const fn bytes(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct FileLength(u64);

impl FileLength {
    pub const fn from_bytes(length: u64) -> Self {
        Self(length)
    }

    pub const fn bytes(self) -> u64 {
        self.0
    }
}

/// Exact reads at physical offsets within an image.
pub trait ReadStore {
    type Error;

    fn length(&self) -> Result<FileLength, Self::Error>;
    fn read_exact_at(&mut self, at: FileOffset, out: &mut [u8]) -> Result<(), Self::Error>;
}

/// Storage that can publish writes and provide a durability barrier.
pub trait WriteStore: ReadStore {
    fn write_all_at(&mut self, at: FileOffset, data: &[u8]) -> Result<(), Self::Error>;
    /// Change the logical length. Newly added bytes must read as zeros.
    fn resize(&mut self, length: FileLength) -> Result<(), Self::Error>;
    fn flush(&mut self) -> Result<(), Self::Error>;

    /// Reserve physical storage through `length`, keeping existing bytes.
    /// Newly added bytes must read as zeros.
    fn reserve(&mut self, _length: FileLength) -> Result<(), ReserveError<Self::Error>> {
        Err(ReserveError::Unsupported)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ReserveError<E> {
    #[error("the store cannot reserve physical storage")]
    Unsupported,
    #[error("the store cannot represent a reservation of {length:?}")]
    Length { length: FileLength },
    #[error("the store could not reserve physical storage")]
    Store(#[source] E),
}

impl<S: ReadStore + ?Sized> ReadStore for &mut S {
    type Error = S::Error;

    fn length(&self) -> Result<FileLength, Self::Error> {
        S::length(self)
    }

    fn read_exact_at(&mut self, at: FileOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        S::read_exact_at(self, at, out)
    }
}

impl<S: WriteStore + ?Sized> WriteStore for &mut S {
    fn write_all_at(&mut self, at: FileOffset, data: &[u8]) -> Result<(), Self::Error> {
        S::write_all_at(self, at, data)
    }

    fn resize(&mut self, length: FileLength) -> Result<(), Self::Error> {
        S::resize(self, length)
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        S::flush(self)
    }

    fn reserve(&mut self, length: FileLength) -> Result<(), ReserveError<Self::Error>> {
        S::reserve(self, length)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SliceError {
    #[error("image access at {offset:?} for {requested:?} exceeds {length:?}")]
    OutsideStorage {
        offset: FileOffset,
        requested: ByteCount,
        length: FileLength,
    },
    #[error("requested storage length {requested:?} exceeds buffer capacity {available:?}")]
    ExceededCapacity {
        available: FileLength,
        requested: FileLength,
    },
    #[error("fixed storage length is {available:?}, requested {requested:?}")]
    FixedLength {
        available: FileLength,
        requested: FileLength,
    },
}

fn checked_span(
    at: FileOffset,
    bytes: usize,
    capacity: usize,
) -> Result<core::ops::Range<usize>, SliceError> {
    let fault = || SliceError::OutsideStorage {
        offset: at,
        requested: ByteCount::from_bytes(bytes as u64),
        length: FileLength::from_bytes(capacity as u64),
    };
    let start = usize::try_from(at.0).map_err(|_| fault())?;
    let end = start.checked_add(bytes).ok_or_else(fault)?;
    if end > capacity {
        return Err(fault());
    }
    Ok(start..end)
}

pub struct SliceStore<'a> {
    bytes: &'a [u8],
}

impl<'a> SliceStore<'a> {
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }
}

impl ReadStore for SliceStore<'_> {
    type Error = SliceError;

    fn length(&self) -> Result<FileLength, Self::Error> {
        Ok(FileLength(self.bytes.len() as u64))
    }

    fn read_exact_at(&mut self, at: FileOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        let span = checked_span(at, out.len(), self.bytes.len())?;
        out.copy_from_slice(&self.bytes[span]);
        Ok(())
    }
}

pub struct SliceStoreMut<'a> {
    bytes: &'a mut [u8],
}

impl<'a> SliceStoreMut<'a> {
    pub fn new(bytes: &'a mut [u8]) -> Self {
        Self { bytes }
    }
}

impl ReadStore for SliceStoreMut<'_> {
    type Error = SliceError;

    fn length(&self) -> Result<FileLength, Self::Error> {
        Ok(FileLength(self.bytes.len() as u64))
    }

    fn read_exact_at(&mut self, at: FileOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        SliceStore::new(self.bytes).read_exact_at(at, out)
    }
}

impl WriteStore for SliceStoreMut<'_> {
    fn write_all_at(&mut self, at: FileOffset, data: &[u8]) -> Result<(), Self::Error> {
        let span = checked_span(at, data.len(), self.bytes.len())?;
        self.bytes[span].copy_from_slice(data);
        Ok(())
    }

    fn resize(&mut self, requested: FileLength) -> Result<(), Self::Error> {
        let available = self.length()?;
        if requested != available {
            return Err(SliceError::FixedLength {
                requested,
                available,
            });
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Hosted adapter for an already opened file. The caller must coordinate
/// exclusive write access with other processes for the lifetime of the image.
#[cfg(feature = "std")]
pub struct FileStore {
    file: std::fs::File,
}

#[cfg(feature = "std")]
impl FileStore {
    /// Wrap a file for positional I/O. Open the file without append mode
    /// when it will be used as a [`WriteStore`].
    pub fn new(file: std::fs::File) -> Self {
        Self { file }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn validate_positional_write(&self) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind};

        use nix::fcntl::{FcntlArg, OFlag, fcntl};

        let flags = fcntl(&self.file, FcntlArg::F_GETFL)
            .map(OFlag::from_bits_retain)
            .map_err(|errno| Error::from_raw_os_error(errno as i32))?;
        if flags.contains(OFlag::O_APPEND) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "an append-mode file cannot provide positional writes",
            ));
        }
        if flags & OFlag::O_ACCMODE == OFlag::O_RDONLY {
            return Err(Error::from(ErrorKind::PermissionDenied));
        }
        Ok(())
    }

    pub(super) fn file(&self) -> &std::fs::File {
        &self.file
    }

    pub fn into_file(self) -> std::fs::File {
        self.file
    }
}

#[cfg(feature = "std")]
impl ReadStore for FileStore {
    type Error = std::io::Error;

    fn length(&self) -> Result<FileLength, Self::Error> {
        let metadata = self.file.metadata()?;
        #[cfg(unix)]
        {
            use std::io::{Seek, SeekFrom};
            use std::os::unix::fs::FileTypeExt;

            if metadata.file_type().is_block_device() {
                return (&self.file).seek(SeekFrom::End(0)).map(FileLength);
            }
        }
        Ok(FileLength(metadata.len()))
    }

    fn read_exact_at(&mut self, at: FileOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_exact_at(out, at.0)
        }

        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek, SeekFrom};
            self.file.seek(SeekFrom::Start(at.0))?;
            self.file.read_exact(out)
        }
    }
}

#[cfg(feature = "std")]
impl WriteStore for FileStore {
    fn write_all_at(&mut self, at: FileOffset, data: &[u8]) -> Result<(), Self::Error> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        self.validate_positional_write()?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.write_all_at(data, at.0)
        }

        #[cfg(not(unix))]
        {
            use std::io::{Seek, SeekFrom, Write};
            self.file.seek(SeekFrom::Start(at.0))?;
            self.file.write_all(data)
        }
    }

    fn resize(&mut self, length: FileLength) -> Result<(), Self::Error> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        self.validate_positional_write()?;
        self.file.set_len(length.0)
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.file.sync_all()
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn reserve(&mut self, length: FileLength) -> Result<(), ReserveError<Self::Error>> {
        self.validate_positional_write()
            .map_err(ReserveError::Store)?;
        let bytes = nix::libc::off_t::try_from(length.bytes())
            .map_err(|_| ReserveError::Length { length })?;
        nix::fcntl::posix_fallocate(&self.file, 0, bytes)
            .map_err(|source| ReserveError::Store(source.into()))
    }
}

/// Growable logical storage inside a fixed, borrowed buffer. Newly visible
/// bytes are zeroed, including after a shrink followed by re-expansion.
pub struct BufferStore<'a> {
    bytes: &'a mut [u8],
    length: usize,
}

impl<'a> BufferStore<'a> {
    pub fn empty(bytes: &'a mut [u8]) -> Self {
        Self { bytes, length: 0 }
    }

    pub fn into_bytes(self) -> &'a mut [u8] {
        &mut self.bytes[..self.length]
    }
}

impl ReadStore for BufferStore<'_> {
    type Error = SliceError;

    fn length(&self) -> Result<FileLength, Self::Error> {
        Ok(FileLength(self.length as u64))
    }

    fn read_exact_at(&mut self, at: FileOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        SliceStore::new(&self.bytes[..self.length]).read_exact_at(at, out)
    }
}

impl WriteStore for BufferStore<'_> {
    fn write_all_at(&mut self, at: FileOffset, data: &[u8]) -> Result<(), Self::Error> {
        SliceStoreMut::new(&mut self.bytes[..self.length]).write_all_at(at, data)
    }

    fn resize(&mut self, requested: FileLength) -> Result<(), Self::Error> {
        let available = FileLength::from_bytes(self.bytes.len() as u64);
        let len = usize::try_from(requested.0)
            .ok()
            .filter(|&len| len <= self.bytes.len())
            .ok_or(SliceError::ExceededCapacity {
                available,
                requested,
            })?;
        if len > self.length {
            self.bytes[self.length..len].fill(0);
        }
        self.length = len;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Growable, owned image bytes for hosts that opt into allocation.
#[cfg(feature = "alloc")]
#[derive(Default)]
pub struct VecStore {
    bytes: alloc::vec::Vec<u8>,
}

#[cfg(feature = "alloc")]
#[derive(Debug, thiserror::Error)]
pub enum VecStoreError {
    #[error(transparent)]
    Bounds(#[from] SliceError),
    #[error("image length {length:?} does not fit the host address space")]
    Length { length: FileLength },
    #[error("could not reserve image storage for {length:?}")]
    Allocate {
        length: FileLength,
        #[source]
        source: alloc::collections::TryReserveError,
    },
}

#[cfg(feature = "alloc")]
impl VecStore {
    pub fn from_bytes(bytes: alloc::vec::Vec<u8>) -> Self {
        Self { bytes }
    }

    pub fn into_bytes(self) -> alloc::vec::Vec<u8> {
        self.bytes
    }
}

#[cfg(feature = "alloc")]
impl ReadStore for VecStore {
    type Error = VecStoreError;

    fn length(&self) -> Result<FileLength, Self::Error> {
        Ok(FileLength::from_bytes(self.bytes.len() as u64))
    }

    fn read_exact_at(&mut self, at: FileOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        SliceStore::new(&self.bytes).read_exact_at(at, out)?;
        Ok(())
    }
}

#[cfg(feature = "alloc")]
impl WriteStore for VecStore {
    fn write_all_at(&mut self, at: FileOffset, data: &[u8]) -> Result<(), Self::Error> {
        SliceStoreMut::new(&mut self.bytes).write_all_at(at, data)?;
        Ok(())
    }

    fn resize(&mut self, length: FileLength) -> Result<(), Self::Error> {
        let len = usize::try_from(length.bytes()).map_err(|_| VecStoreError::Length { length })?;
        let extra = len.saturating_sub(self.bytes.len());
        self.bytes
            .try_reserve_exact(extra)
            .map_err(|source| VecStoreError::Allocate { length, source })?;
        self.bytes.resize(len, 0);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}
