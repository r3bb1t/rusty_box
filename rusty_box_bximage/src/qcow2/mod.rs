//! QEMU-compatible QCOW2 disk images, with caller-owned storage and scratch.

mod checkpoint;
mod compression;
mod header;
#[cfg(feature = "luks")]
pub mod luks;
mod mapping;
mod snapshot;
mod wire;

pub use compression::*;
pub use header::*;
pub use mapping::*;
pub use snapshot::*;
pub mod write;

use core::convert::Infallible;

use crate::disk::{AddressFault, ByteCount, GuestCapacity, GuestOffset, GuestRange, ReadDisk};
use crate::storage::{FileLength, FileOffset, ReadStore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileSpan {
    offset: FileOffset,
    length: ByteCount,
}

impl FileSpan {
    pub(super) const fn new(offset: FileOffset, length: ByteCount) -> Self {
        Self { offset, length }
    }

    pub const fn offset(self) -> FileOffset {
        self.offset
    }

    pub const fn length(self) -> ByteCount {
        self.length
    }

    pub(super) fn fits(self, length: FileLength) -> bool {
        self.offset
            .bytes()
            .checked_add(self.length.bytes())
            .is_some_and(|end| end <= length.bytes())
    }

    pub(super) fn overlaps(self, other: Self) -> bool {
        if self.length.bytes() == 0 || other.length.bytes() == 0 {
            return false;
        }
        let start = self.offset.bytes();
        let other_start = other.offset.bytes();
        if start <= other_start {
            other_start - start < self.length.bytes()
        } else {
            start - other_start < other.length.bytes()
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreFault<E> {
    #[error("could not read QCOW2 file length")]
    Length {
        #[source]
        source: E,
    },
    #[error("QCOW2 file range {extent:?} exceeds {file_length:?}")]
    OutsideFile {
        extent: FileSpan,
        file_length: FileLength,
    },
    #[error("could not read QCOW2 file range {extent:?}")]
    Read {
        extent: FileSpan,
        #[source]
        source: E,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum QcowError<E, A = Infallible> {
    #[error(transparent)]
    Header(#[from] HeaderFault),
    #[error(transparent)]
    Address(#[from] AddressFault),
    #[error(transparent)]
    Mapping(#[from] MappingFault),
    #[error(transparent)]
    Snapshot(#[from] SnapshotFault),
    #[error(transparent)]
    Storage(#[from] StoreFault<E>),
    #[error(transparent)]
    Compression(#[from] CompressionFault),
    #[error("QCOW2 image requires backing data")]
    BackingMissing { name: FileSpan },
    #[error("QCOW2 image requires an external data file")]
    ExternalDataMissing { name: Option<FileSpan> },
    #[error("backing read failed at {at:?}")]
    BackingRead {
        at: GuestOffset,
        #[source]
        source: A,
    },
    #[error("external data read failed at {at:?}")]
    ExternalDataRead {
        at: FileOffset,
        #[source]
        source: A,
    },
    #[error("external data range {extent:?} exceeds {file_length:?}")]
    ExternalDataTruncated {
        extent: FileSpan,
        file_length: FileLength,
    },
    #[error("QCOW2 payload requires {method:?} encryption support")]
    Encrypted { method: Encryption },
    #[cfg(feature = "luks")]
    #[error(transparent)]
    Luks(#[from] luks::LuksFault),
    #[error("QCOW2 image is marked corrupt")]
    MarkedCorrupt,
    #[error("scratch contains {supplied:?}, but {required:?} is required")]
    InsufficientBuffer {
        required: ByteCount,
        supplied: ByteCount,
    },
}

/// Backing and data files that the caller has resolved and bound to this image.
/// Missing sources are rejected when required by the header.
pub trait Auxiliary {
    type Error;

    fn backing_capacity(&self) -> Option<GuestCapacity>;
    fn external_length(&self) -> Option<FileLength>;

    fn read_backing(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error>;
    fn read_external(&mut self, at: FileOffset, out: &mut [u8]) -> Result<(), Self::Error>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoAux;

impl Auxiliary for NoAux {
    type Error = Infallible;

    fn backing_capacity(&self) -> Option<GuestCapacity> {
        None
    }

    fn external_length(&self) -> Option<FileLength> {
        None
    }

    fn read_backing(&mut self, _at: GuestOffset, _out: &mut [u8]) -> Result<(), Self::Error> {
        // With no backing capacity the image never dispatches a read here.
        Ok(())
    }

    fn read_external(&mut self, _at: FileOffset, _out: &mut [u8]) -> Result<(), Self::Error> {
        Ok(())
    }
}

pub struct Image<S, A = NoAux, C = NoCompression> {
    pub(super) store: S,
    auxiliary: A,
    codec: C,
    header: Header,
    snapshot_area: FileSpan,
    #[cfg(feature = "luks")]
    payload_key: Option<luks::PayloadKey>,
}

impl<S: ReadStore> Image<S> {
    pub fn open(store: S) -> Result<Self, QcowError<S::Error>> {
        Self::open_with(store, NoAux)
    }

    /// Open an encrypted, standalone image with an authorized passphrase.
    #[cfg(feature = "luks")]
    pub fn open_luks(
        store: S,
        passphrase: luks::Passphrase<'_>,
        limit: luks::KdfLimit,
    ) -> Result<Self, QcowError<S::Error>> {
        let mut image = Self::inspect_store(store, NoAux)?;
        let length = image.file_length()?;
        image.payload_key = Some(luks::unlock(
            &mut image.store,
            length,
            image.header,
            passphrase,
            limit,
        )?);
        Ok(image)
    }
}

impl<S: ReadStore, A: Auxiliary> Image<S, A> {
    pub fn open_with(store: S, auxiliary: A) -> Result<Self, QcowError<S::Error, A::Error>> {
        let image = Self::inspect_store(store, auxiliary)?;
        let method = image.header.encryption();
        if method != Encryption::Unencrypted {
            return Err(QcowError::Encrypted { method });
        }
        Ok(image)
    }

    fn inspect_store(mut store: S, auxiliary: A) -> Result<Self, QcowError<S::Error, A::Error>> {
        let length = store
            .length()
            .map_err(|source| StoreFault::Length { source })?;
        let header = Header::decode(&mut store, length)?;
        if header.features().incompatible().corrupt() {
            return Err(QcowError::MarkedCorrupt);
        }
        if let Some(name) = header.backing_name() {
            if auxiliary.backing_capacity().is_none() {
                return Err(QcowError::BackingMissing { name });
            }
        }
        if header.data_file() != DataFile::Embedded && auxiliary.external_length().is_none() {
            return Err(QcowError::ExternalDataMissing {
                name: header.external_name(),
            });
        }

        let snapshot_area = snapshot::directory_span(&mut store, length, header)?;
        header.validate_regions(snapshot_area)?;
        Ok(Self {
            store,
            auxiliary,
            codec: NoCompression,
            header,
            snapshot_area,
            #[cfg(feature = "luks")]
            payload_key: None,
        })
    }
}

impl<S: ReadStore, A: Auxiliary, C> Image<S, A, C> {
    pub const fn header(&self) -> Header {
        self.header
    }

    #[cfg(feature = "std")]
    pub(crate) const fn auxiliary(&self) -> &A {
        &self.auxiliary
    }

    pub fn into_store(self) -> S {
        self.store
    }

    pub fn with_compression<D: CompressionDecoder>(self, codec: D) -> Image<S, A, D> {
        Image {
            store: self.store,
            auxiliary: self.auxiliary,
            codec,
            header: self.header,
            snapshot_area: self.snapshot_area,
            #[cfg(feature = "luks")]
            payload_key: self.payload_key,
        }
    }

    fn file_length(&self) -> Result<FileLength, QcowError<S::Error, A::Error>> {
        self.store
            .length()
            .map_err(|source| QcowError::Storage(StoreFault::Length { source }))
    }

    /// Examine the contiguous mapping beginning at a guest byte offset.
    pub fn mapping(
        &mut self,
        at: GuestOffset,
    ) -> Result<MappedRange, QcowError<S::Error, A::Error>> {
        GuestRange::checked(at, ByteCount::from_bytes(1), self.header.capacity())?;
        let len = self.file_length()?;
        let reader = mapping::MappingReader::new(
            self.header,
            self.header.active_l1(),
            self.snapshot_area,
            len,
        );
        let mut mapped = reader.map(&mut self.store, LogicalOffset::from_guest(at))?;
        mapped.limit_to(ByteCount::from_bytes(self.capacity_bytes_after(at)));
        Ok(mapped)
    }

    fn capacity_bytes_after(&self, at: GuestOffset) -> u64 {
        self.header.capacity().bytes() - at.bytes()
    }
}

/// Logical address in an L1 mapping. The VM state region uses the same
/// table encoding and has a separate address space at the public boundary.
#[derive(Clone, Copy)]
struct LogicalOffset(u64);

impl LogicalOffset {
    const fn from_guest(at: GuestOffset) -> Self {
        Self(at.bytes())
    }

    fn from_state(base: VmStateBase, offset: VmStateOffset) -> Self {
        // Snapshot validation has already bounded the region and its end.
        Self(base.bytes() + offset.bytes())
    }

    const fn bytes(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy)]
enum ReadOrigin {
    Disk,
    VmState,
}

impl<S: ReadStore, A: Auxiliary, C: CompressionDecoder> Image<S, A, C> {
    fn read_unallocated(
        &mut self,
        origin: ReadOrigin,
        at: GuestOffset,
        out: &mut [u8],
    ) -> Result<(), QcowError<S::Error, A::Error>> {
        let parent = self
            .auxiliary
            .backing_capacity()
            .filter(|_| self.header.backing_name().is_some() && matches!(origin, ReadOrigin::Disk));
        let inherited = parent.map_or(0, |capacity| capacity.bytes().saturating_sub(at.bytes()));
        let parent_len = inherited.min(out.len() as u64) as usize;
        if parent_len != 0 {
            self.auxiliary
                .read_backing(at, &mut out[..parent_len])
                .map_err(|source| QcowError::BackingRead { at, source })?;
        }
        out[parent_len..].fill(0);
        Ok(())
    }

    fn read_data(
        &mut self,
        len: FileLength,
        offset: FileOffset,
        bytes: &mut [u8],
    ) -> Result<(), QcowError<S::Error, A::Error>> {
        #[cfg(feature = "luks")]
        if let Some(key) = &self.payload_key {
            return key.read(&mut self.store, len, offset, bytes);
        }
        wire::read(&mut self.store, len, offset, bytes)
    }

    fn read_mapped(
        &mut self,
        table: Table,
        origin: ReadOrigin,
        mut at: LogicalOffset,
        mut out: &mut [u8],
    ) -> Result<(), QcowError<S::Error, A::Error>> {
        let len = self.file_length()?;
        let reader = mapping::MappingReader::new(self.header, table, self.snapshot_area, len);
        while !out.is_empty() {
            let mapped = reader.map(&mut self.store, at)?;
            let n = (out.len() as u64).min(mapped.length().bytes()) as usize;
            let (target, rest) = out.split_at_mut(n);
            match mapped.mapping() {
                ClusterMapping::Unallocated => {
                    self.read_unallocated(origin, GuestOffset::from_bytes(at.bytes()), target)?;
                }
                ClusterMapping::ExplicitZero | ClusterMapping::AllocatedZero(_) => target.fill(0),
                ClusterMapping::Data(offset) => {
                    self.read_data(len, offset, target)?;
                }
                ClusterMapping::External(offset) => {
                    let file_length =
                        self.auxiliary
                            .external_length()
                            .ok_or(QcowError::ExternalDataMissing {
                                name: self.header.external_name(),
                            })?;
                    let extent = FileSpan::new(offset, ByteCount::of(target));
                    if !extent.fits(file_length) {
                        return Err(QcowError::ExternalDataTruncated {
                            extent,
                            file_length,
                        });
                    }
                    self.auxiliary
                        .read_external(offset, target)
                        .map_err(|source| QcowError::ExternalDataRead { at: offset, source })?;
                }
                ClusterMapping::Compressed(cluster) => {
                    #[cfg(feature = "luks")]
                    if self.payload_key.is_some() {
                        return Err(luks::LuksFault::CompressedPayload.into());
                    }
                    self.codec.decode(
                        &mut self.store,
                        len,
                        self.header.compression(),
                        cluster,
                        target,
                    )?;
                }
            }
            at.0 += n as u64;
            out = rest;
        }
        Ok(())
    }
}

impl<S: ReadStore, A: Auxiliary, C: CompressionDecoder> ReadDisk for Image<S, A, C> {
    type Error = QcowError<S::Error, A::Error>;

    fn capacity(&self) -> GuestCapacity {
        self.header.capacity()
    }

    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        GuestRange::checked(at, ByteCount::of(out), self.capacity())?;
        self.read_mapped(
            self.header.active_l1(),
            ReadOrigin::Disk,
            LogicalOffset::from_guest(at),
            out,
        )
    }
}
