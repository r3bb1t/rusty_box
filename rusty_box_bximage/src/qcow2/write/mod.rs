//! Writable QCOW2 images with ordered metadata updates.
//!
//! Embedded payloads may use standard or extended mappings and an optional
//! read-only backing chain. The header's data-file and encryption settings
//! determine which images need a different writer.
//! The caller supplies exclusive storage for the lifetime of the writer.

mod amend;
mod bitmap;
mod check;
mod commit;
mod compressed;
mod create;
mod extent;
mod geometry;
mod grow;
mod refcount;
mod resize;
mod snapshots;
mod verify;
mod zero;

pub use amend::{AmendFault, RefcountMode};
pub use bitmap::{
    BitmapBit, BitmapFault, BitmapGranularity, BitmapName, BitmapTracking, bitmap_bit,
};
pub use check::{CheckReport, ClusterCount, RepairFault, RepairMode, check, repair};
pub use commit::{CommitAuxiliary, CommitFault};
#[cfg(feature = "alloc")]
pub use compressed::DeflateEncoder;
use compressed::PayloadClusters;
#[cfg(all(feature = "zstd-encoder", not(target_arch = "wasm32")))]
pub use compressed::ZstandardEncoder;
pub use compressed::{CompressedWrite, CompressionEncoder, EncodeFault, ZstandardEncodeStatus};
pub use create::{
    BackingFile, BackingFormat, CreateOptions, CreationFault, CreationMeasure,
    ExternalCreationMeasure, ExternalDataMode, ExternalDataOptions, ExternalDataPolicy,
    ExternalStores, Preallocation, create, create_backed, create_backed_preallocated,
    create_external, create_preallocated, measure, measure_backed, measure_external,
};
use geometry::{MutationStatus, WriteGeometry, WriteLayout};
pub use resize::ResizeFault;
pub use snapshots::{SnapshotCapture, SnapshotMutationFault, SnapshotStateWriteError};
pub use zero::WriteZeroes;

use super::{
    Auxiliary, ClusterBits, CompressionDecoder, DataFile, FileSpan, Header, Image, Layout, NoAux,
    NoCompression, QcowError, RefcountWidth,
};
use crate::disk::{
    AddressFault, ByteCount, DiskAccess, GuestCapacity, GuestOffset, GuestRange, ReadDisk,
    WriteDisk,
};
use crate::storage::{FileLength, FileOffset, ReadStore, WriteStore};

const OFFSET_MASK: u64 = 0x00FF_FFFF_FFFF_FE00;
const REFCOUNT_OFFSET_MASK: u64 = 0xFFFF_FFFF_FFFF_FE00;
const COPIED: u64 = 1 << 63;
const COMPRESSED: u64 = 1 << 62;
const ZERO: u64 = 1;
const DIRTY: u64 = 1;
const ZERO_BUFFER: [u8; 4096] = [0; 4096];

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WritableProfileFault {
    #[error("writing images that need refcount recovery requires repair")]
    NeedsRepair,
    #[error("writing images marked corrupt requires repair")]
    MarkedCorrupt,
    #[error("discarding on a backed QCOW2 v2 image requires explicit zero clusters")]
    BackedDiscardNeedsV3,
    #[error("the external data file must be opened for exclusive writes")]
    ExternalData,
    #[error("an external data file cannot hold internal snapshots")]
    ExternalSnapshots,
    #[error("an external data file cannot hold compressed clusters")]
    ExternalCompression,
    #[error("external data file length {length:?} is smaller than the guest capacity {capacity:?}")]
    ShortExternalData {
        length: FileLength,
        capacity: GuestCapacity,
    },
    #[error("mapped data ending at {required:?} exceeds external file length {length:?}")]
    TruncatedExternalMapping {
        required: FileLength,
        length: FileLength,
    },
    #[error("writing encrypted payloads requires an encryption-aware writer")]
    Encrypted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WriteMappingFault {
    #[error("file offset exceeds the QCOW2 mapping range")]
    StoreTooLarge { length: FileLength },
    #[error("refcount table cannot cover the allocated cluster at {offset:?}")]
    RefcountTableFull { offset: FileOffset },
    #[error("metadata points outside the image at {offset:?}")]
    RangeOutsideStore { offset: FileOffset },
    #[error("malformed L1 or L2 entry at {entry:?}")]
    Entry { entry: FileOffset },
    #[error("misaligned or malformed refcount block pointer at {entry:?}")]
    RefcountBlock { entry: FileOffset },
    #[error("multiple structures claim the cluster at {offset:?}")]
    AliasedCluster { offset: FileOffset },
    #[error("copied flag disagrees with reference count {count:?} at {offset:?}")]
    CopiedFlag {
        offset: FileOffset,
        count: ReferenceCount,
    },
    #[error("unexpected reference count at {offset:?}, expected {expected:?}, found {actual:?}")]
    RefcountMismatch {
        offset: FileOffset,
        expected: ReferenceCount,
        actual: ReferenceCount,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReferenceCount(u64);

impl ReferenceCount {
    pub const fn count(self) -> u64 {
        self.0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WriteError<E> {
    #[error(transparent)]
    Create(#[from] CreationFault),
    #[error(transparent)]
    Amend(#[from] AmendFault),
    #[error(transparent)]
    Profile(#[from] WritableProfileFault),
    #[error(transparent)]
    Address(#[from] AddressFault),
    #[error(transparent)]
    Mapping(#[from] WriteMappingFault),
    #[error(transparent)]
    Snapshot(#[from] SnapshotMutationFault),
    #[error(transparent)]
    Resize(#[from] ResizeFault),
    #[error(transparent)]
    Repair(#[from] RepairFault),
    #[error(transparent)]
    Compression(#[from] EncodeFault),
    #[error(transparent)]
    Bitmap(#[from] BitmapFault),
    #[error(transparent)]
    Commit(#[from] CommitFault),
    #[error("read from QCOW2 image failed")]
    ImageRead(#[source] QcowError<E>),
    #[error("could not read QCOW2 backing data at {offset:?}")]
    BackingRead { offset: GuestOffset, source: E },
    #[error("could not read QCOW2 external data at {offset:?}")]
    DataFileRead { offset: FileOffset, source: E },
    #[error("could not get QCOW2 external data file length")]
    DataFileLength(#[source] E),
    #[error("could not write QCOW2 external data at {offset:?}")]
    DataFileWrite { offset: FileOffset, source: E },
    #[error("could not resize the QCOW2 external data file to {length:?}")]
    DataFileResize { length: FileLength, source: E },
    #[error("could not reserve physical QCOW2 external data storage to {length:?}")]
    DataFileReserve {
        length: FileLength,
        source: crate::storage::ReserveError<E>,
    },
    #[error("could not sync the QCOW2 external data file")]
    DataFileFlush(#[source] E),
    #[error("could not write committed backing data at {offset:?}")]
    BackingWrite { offset: GuestOffset, source: E },
    #[error("could not grow the commit target to {capacity:?}")]
    BackingGrow { capacity: GuestCapacity, source: E },
    #[error("could not sync committed backing data")]
    BackingFlush(#[source] E),
    #[error("could not verify the disk paths before clearing the committed overlay")]
    BackingBinding(#[source] E),
    #[error("could not get QCOW2 store length")]
    StoreLength(#[source] E),
    #[error("could not resize QCOW2 store to {length:?}")]
    StoreResize { length: FileLength, source: E },
    #[error("could not reserve physical QCOW2 storage to {length:?}")]
    StoreReserve {
        length: FileLength,
        source: crate::storage::ReserveError<E>,
    },
    #[error("QCOW2 store read failed at {offset:?}")]
    StoreRead { offset: FileOffset, source: E },
    #[error("QCOW2 store write failed at {offset:?}")]
    StoreWrite { offset: FileOffset, source: E },
    #[error("QCOW2 durability barrier failed")]
    StoreFlush(#[source] E),
    #[cfg(feature = "std")]
    #[error("could not create the QCOW2 verification workspace")]
    WorkspaceCreate(#[source] E),
    #[cfg(feature = "std")]
    #[error("could not size the QCOW2 verification workspace")]
    WorkspaceResize(#[source] E),
    #[cfg(feature = "std")]
    #[error("could not read the QCOW2 verification workspace at {offset:?}")]
    WorkspaceRead { offset: FileOffset, source: E },
    #[cfg(feature = "std")]
    #[error("could not write the QCOW2 verification workspace at {offset:?}")]
    WorkspaceWrite { offset: FileOffset, source: E },
    #[error("a previous update did not finish and requires reopening and checking the image")]
    WriterNeedsRecovery,
}

pub(super) fn read_at<S: ReadStore>(
    store: &mut S,
    at: u64,
    out: &mut [u8],
) -> Result<(), WriteError<S::Error>> {
    let offset = FileOffset::from_bytes(at);
    store
        .read_exact_at(offset, out)
        .map_err(|source| WriteError::StoreRead { offset, source })
}

pub(super) fn write_at<S: WriteStore>(
    store: &mut S,
    at: u64,
    data: &[u8],
) -> Result<(), WriteError<S::Error>> {
    let offset = FileOffset::from_bytes(at);
    store
        .write_all_at(offset, data)
        .map_err(|source| WriteError::StoreWrite { offset, source })
}

pub(super) fn zero_at<S: WriteStore>(
    store: &mut S,
    mut at: u64,
    mut count: u64,
) -> Result<(), WriteError<S::Error>> {
    while count > 0 {
        let amount = count.min(ZERO_BUFFER.len() as u64) as usize;
        write_at(store, at, &ZERO_BUFFER[..amount])?;
        at += amount as u64;
        count -= amount as u64;
    }
    Ok(())
}

pub(super) fn read_word<S: ReadStore>(store: &mut S, at: u64) -> Result<u64, WriteError<S::Error>> {
    let mut bytes = [0; 8];
    read_at(store, at, &mut bytes)?;
    Ok(u64::from_be_bytes(bytes))
}

enum ClusterPatch<'a> {
    Write(&'a [u8]),
    Zero(ByteCount),
}

enum Replacement {
    Data(FileOffset),
    Compressed(u64),
    Zero,
    Hole,
}

/// Read-only dependencies of a writable image. Errors are carried by the
/// writer's error type alongside metadata and payload storage errors.
pub trait WritableAuxiliary<E>: Auxiliary {
    fn storage_error(error: Self::Error) -> E;

    fn external_access(&self) -> DiskAccess {
        DiskAccess::ReadOnly
    }

    fn write_external(&mut self, _at: FileOffset, _data: &[u8]) -> Result<(), WriteError<E>> {
        Err(WritableProfileFault::ExternalData.into())
    }

    fn resize_external(&mut self, _length: FileLength) -> Result<(), WriteError<E>> {
        Err(WritableProfileFault::ExternalData.into())
    }

    fn flush_external(&mut self) -> Result<(), WriteError<E>> {
        Err(WritableProfileFault::ExternalData.into())
    }
}

impl<E> WritableAuxiliary<E> for NoAux {
    fn storage_error(error: Self::Error) -> E {
        match error {}
    }
}

/// An image with validated, non-overlapping metadata and exclusive
/// access to its store. A failed update makes the view unavailable for reads,
/// writes, and flushes. Use `into_store` to take the storage for recovery.
/// The reported capacity reflects the last successfully read header.
pub struct WritableImage<S, C = NoCompression, A = NoAux> {
    image: Image<S, A, C>,
    geometry: WriteGeometry,
    status: MutationStatus,
    reusable: Option<FileOffset>,
}

impl<S: WriteStore> WritableImage<S> {
    /// The caller must prevent all concurrent access by another writer.
    pub fn open(store: S) -> Result<Self, WriteError<S::Error>> {
        Self::open_with_compression(store, NoCompression)
    }
}

#[cfg(feature = "std")]
impl<C: CompressionDecoder, A: WritableAuxiliary<std::io::Error>>
    WritableImage<crate::storage::FileStore, C, A>
{
    pub(crate) fn open_file_image(
        image: Image<crate::storage::FileStore, A, C>,
        image_directory: &std::path::Path,
    ) -> Result<Self, WriteError<std::io::Error>> {
        Self::open_verified(image, |geometry, store, header, snapshots| {
            geometry.verify_hosted(store, header, snapshots, image_directory)
        })
    }
}

impl<S: WriteStore, C: CompressionDecoder> WritableImage<S, C> {
    /// Open with an explicit decoder for reading or editing compressed clusters.
    pub fn open_with_compression(store: S, codec: C) -> Result<Self, WriteError<S::Error>> {
        Self::open_with_auxiliary(store, NoAux, codec)
    }
}

impl<S: WriteStore, C: CompressionDecoder, A: WritableAuxiliary<S::Error>> WritableImage<S, C, A> {
    /// Open with a caller-bound auxiliary graph. The caller must guarantee
    /// exclusive access to the image and stable read access to its backing data.
    pub fn open_with_auxiliary(
        store: S,
        auxiliary: A,
        codec: C,
    ) -> Result<Self, WriteError<S::Error>> {
        let image = Image::open_with(store, auxiliary)
            .map_err(Self::read_error)?
            .with_compression(codec);
        Self::open_verified(image, WriteGeometry::verify)
    }

    fn read_error(error: QcowError<S::Error, A::Error>) -> WriteError<S::Error> {
        WriteError::ImageRead(match error {
            QcowError::BackingRead { at, source } => {
                return WriteError::BackingRead {
                    offset: at,
                    source: A::storage_error(source),
                };
            }
            QcowError::ExternalDataRead { at, source } => {
                return WriteError::DataFileRead {
                    offset: at,
                    source: A::storage_error(source),
                };
            }
            QcowError::Header(error) => QcowError::Header(error),
            QcowError::Address(error) => QcowError::Address(error),
            QcowError::Mapping(error) => QcowError::Mapping(error),
            QcowError::Snapshot(error) => QcowError::Snapshot(error),
            QcowError::Storage(error) => QcowError::Storage(error),
            QcowError::Compression(error) => QcowError::Compression(error),
            QcowError::BackingMissing { name } => QcowError::BackingMissing { name },
            QcowError::ExternalDataMissing { name } => QcowError::ExternalDataMissing { name },
            QcowError::ExternalDataTruncated {
                extent,
                file_length,
            } => QcowError::ExternalDataTruncated {
                extent,
                file_length,
            },
            QcowError::Encrypted { method } => QcowError::Encrypted { method },
            #[cfg(feature = "luks")]
            QcowError::Luks(error) => QcowError::Luks(error),
            QcowError::MarkedCorrupt => QcowError::MarkedCorrupt,
            QcowError::InsufficientBuffer { required, supplied } => {
                QcowError::InsufficientBuffer { required, supplied }
            }
        })
    }

    fn open_verified(
        mut image: Image<S, A, C>,
        verify: impl FnOnce(WriteGeometry, &mut S, Header, FileSpan) -> Result<(), WriteError<S::Error>>,
    ) -> Result<Self, WriteError<S::Error>> {
        let header = image.header();
        if header.data_file() != DataFile::Embedded {
            let capacity = header.capacity();
            let length = image
                .auxiliary
                .external_length()
                .ok_or(WritableProfileFault::ExternalData)?;
            if image.auxiliary.external_access() != DiskAccess::ReadWrite {
                return Err(WritableProfileFault::ExternalData.into());
            }
            if header.data_file() == DataFile::Raw && length.bytes() < capacity.bytes() {
                return Err(WritableProfileFault::ShortExternalData { length, capacity }.into());
            }
        }
        let geometry = WriteGeometry::inspect(
            &mut image.store,
            header,
            image.snapshot_area,
            image.auxiliary.external_length(),
            verify,
        )?;
        Ok(Self {
            image,
            geometry,
            status: MutationStatus::Ready,
            reusable: None,
        })
    }

    pub fn into_store(self) -> S {
        self.image.into_store()
    }

    fn claim(&mut self) -> Result<FileOffset, WriteError<S::Error>> {
        let store = &mut self.image.store;
        if let Some(offset) = self.reusable.take() {
            self.geometry
                .set_existing_refcount(store, offset, ReferenceCount(1))?;
            Ok(offset)
        } else {
            let grown = self.geometry.expand_for_append(store)?;
            if self.geometry.refs != grown.refs {
                self.geometry = grown;
                self.image.header = Header::read(store).map_err(WriteError::ImageRead)?;
            }
            self.geometry.claim(store)
        }
    }

    fn write_clipped(
        &mut self,
        guest: GuestOffset,
        patch: ClusterPatch<'_>,
    ) -> Result<(), WriteError<S::Error>> {
        let cluster = self.geometry.cluster;
        let guest_base = guest.bytes() / cluster * cluster;
        let within = guest.bytes() - guest_base;
        let data_cluster = match self.geometry.data_file {
            DataFile::Embedded => self.claim()?,
            DataFile::External | DataFile::Raw => FileOffset::from_bytes(guest_base),
        };
        // Copy the untouched byte ranges but stream them through a small
        // buffer. At the end of the virtual disk the unused tail remains zero.
        let guest_limit = self.capacity().bytes() - guest_base;
        self.copy_guest(guest_base, data_cluster.bytes(), within)?;
        let target = data_cluster.bytes() + within;
        let length = match patch {
            ClusterPatch::Write(data) => {
                self.write_payload(target, data)?;
                ByteCount::of(data)
            }
            ClusterPatch::Zero(length) => {
                self.zero_payload(target, length.bytes())?;
                length
            }
        };
        let tail = within + length.bytes();
        let guest_end = cluster.min(guest_limit);
        self.copy_guest(
            guest_base + tail,
            data_cluster.bytes() + tail,
            guest_end - tail,
        )?;
        if self.geometry.data_file == DataFile::Embedded {
            zero_at(
                &mut self.image.store,
                data_cluster.bytes() + guest_end,
                cluster - guest_end,
            )?;
        }

        self.publish_mapping(guest, Replacement::Data(data_cluster))
    }

    fn publish_mapping(
        &mut self,
        guest: GuestOffset,
        replacement: Replacement,
    ) -> Result<(), WriteError<S::Error>> {
        let geometry = self.geometry;
        let cluster = geometry.cluster;
        let guest_index = guest.bytes() / cluster;
        let entry_bytes = geometry.layout.entry_bytes();
        let l2_entries = cluster / entry_bytes;
        let l1_entry = geometry.l1 + (guest_index / l2_entries) * 8;
        let l2_displacement = (guest_index % l2_entries) * entry_bytes;
        let old_l2 = read_word(&mut self.image.store, l1_entry)? & OFFSET_MASK;

        let old_data = if old_l2 != 0 {
            let at = old_l2 + l2_displacement;
            let word = read_word(&mut self.image.store, at)?;
            geometry.embedded_payload(word, FileOffset::from_bytes(at))?
        } else {
            if let Replacement::Hole = replacement {
                return Ok(());
            }
            PayloadClusters::Absent
        };

        let l2 = if old_l2 == 0 {
            let allocated = self.claim()?.bytes();
            zero_at(&mut self.image.store, allocated, cluster)?;
            allocated
        } else {
            let previous = FileOffset::from_bytes(old_l2);
            let refcount = self
                .geometry
                .read_refcount(&mut self.image.store, previous)?;
            if refcount.0 > 1 {
                let replacement = self.claim()?.bytes();
                self.copy_store(old_l2, replacement, cluster)?;
                replacement
            } else {
                old_l2
            }
        };

        self.flush_payload()?;
        self.image.store.flush().map_err(WriteError::StoreFlush)?;
        let mut entry = [0; 16];
        match replacement {
            Replacement::Data(data_cluster) => {
                entry[..8].copy_from_slice(&(data_cluster.bytes() | COPIED).to_be_bytes());
                if let WriteLayout::Extended = geometry.layout {
                    entry[8..].copy_from_slice(&u64::from(u32::MAX).to_be_bytes());
                }
            }
            Replacement::Compressed(word) => entry[..8].copy_from_slice(&word.to_be_bytes()),
            Replacement::Zero => match geometry.layout {
                WriteLayout::Standard => entry[..8].copy_from_slice(&ZERO.to_be_bytes()),
                WriteLayout::Extended => {
                    entry[8..].copy_from_slice(&(u64::from(u32::MAX) << 32).to_be_bytes());
                }
            },
            Replacement::Hole => {}
        }
        write_at(
            &mut self.image.store,
            l2 + l2_displacement,
            &entry[..entry_bytes as usize],
        )?;
        if l2 != old_l2 {
            self.image.store.flush().map_err(WriteError::StoreFlush)?;
            write_at(
                &mut self.image.store,
                l1_entry,
                &(l2 | COPIED).to_be_bytes(),
            )?;
        }

        self.image.store.flush().map_err(WriteError::StoreFlush)?;
        if old_l2 != 0 && l2 != old_l2 {
            self.geometry
                .release(&mut self.image.store, FileOffset::from_bytes(old_l2))?;
        }
        for old in old_data.clusters(cluster) {
            if self.geometry.release(&mut self.image.store, old)?.0 == 0 {
                self.reusable = Some(old);
            }
        }
        Ok(())
    }

    fn copy_store(
        &mut self,
        mut source: u64,
        mut destination: u64,
        mut length: u64,
    ) -> Result<(), WriteError<S::Error>> {
        let mut bytes = [0; 4096];
        while length != 0 {
            let amount = length.min(bytes.len() as u64) as usize;
            let block = &mut bytes[..amount];
            read_at(&mut self.image.store, source, block)?;
            write_at(&mut self.image.store, destination, block)?;
            source += amount as u64;
            destination += amount as u64;
            length -= amount as u64;
        }
        Ok(())
    }

    fn read_for_update(
        &mut self,
        at: GuestOffset,
        out: &mut [u8],
    ) -> Result<(), WriteError<S::Error>> {
        self.image.read(at, out).map_err(Self::read_error)
    }

    fn copy_guest(
        &mut self,
        mut guest: u64,
        mut destination: u64,
        mut length: u64,
    ) -> Result<(), WriteError<S::Error>> {
        let mut bytes = [0; 4096];
        while length != 0 {
            let amount = length.min(bytes.len() as u64) as usize;
            let block = &mut bytes[..amount];
            self.read_for_update(GuestOffset::from_bytes(guest), block)?;
            self.write_payload(destination, block)?;
            guest += amount as u64;
            destination += amount as u64;
            length -= amount as u64;
        }
        Ok(())
    }

    fn write_payload(&mut self, at: u64, data: &[u8]) -> Result<(), WriteError<S::Error>> {
        match self.geometry.data_file {
            DataFile::Embedded => write_at(&mut self.image.store, at, data),
            DataFile::External | DataFile::Raw => self
                .image
                .auxiliary
                .write_external(FileOffset::from_bytes(at), data),
        }
    }

    fn zero_payload(&mut self, mut at: u64, mut length: u64) -> Result<(), WriteError<S::Error>> {
        while length > 0 {
            let amount = length.min(ZERO_BUFFER.len() as u64) as usize;
            self.write_payload(at, &ZERO_BUFFER[..amount])?;
            at += amount as u64;
            length -= amount as u64;
        }
        Ok(())
    }

    fn flush_payload(&mut self) -> Result<(), WriteError<S::Error>> {
        if self.geometry.data_file != DataFile::Embedded {
            self.image.auxiliary.flush_external()?;
        }
        Ok(())
    }
}

impl<S: WriteStore, C: CompressionDecoder, A: WritableAuxiliary<S::Error>> ReadDisk
    for WritableImage<S, C, A>
{
    type Error = WriteError<S::Error>;

    fn capacity(&self) -> GuestCapacity {
        self.image.capacity()
    }

    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        self.require_ready()?;
        self.read_for_update(at, out)
    }
}

impl<S: WriteStore, C: CompressionDecoder, A: WritableAuxiliary<S::Error>> WriteDisk
    for WritableImage<S, C, A>
{
    fn write(&mut self, at: GuestOffset, data: &[u8]) -> Result<(), Self::Error> {
        self.require_ready()?;
        let range = GuestRange::checked(at, ByteCount::of(data), self.capacity())?;
        if range.is_empty() {
            return Ok(());
        }

        self.begin_mutation()?;
        self.write_parts(range.start(), data)?;
        self.track_guest_range(range)?;
        self.finish_mutation()
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.require_ready()?;
        self.flush_payload()?;
        self.image.store.flush().map_err(WriteError::StoreFlush)
    }
}
