//! Writable standalone QCOW2 images with ordered metadata updates.
//!
//! The writable profile currently accepts reference-count-checked standalone
//! sparse images with standard or compressed clusters. Other storage layouts and
//! encryption require additional format support.
//! The caller supplies exclusive storage for the lifetime of the writer.

mod bitmap;
mod check;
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

pub use bitmap::{
    BitmapBit, BitmapFault, BitmapGranularity, BitmapName, BitmapTracking, bitmap_bit,
};
pub use check::{CheckReport, ClusterCount, RepairFault, RepairMode, check, repair};
#[cfg(feature = "alloc")]
pub use compressed::DeflateEncoder;
use compressed::PayloadClusters;
#[cfg(all(feature = "zstd-encoder", not(target_arch = "wasm32")))]
pub use compressed::ZstandardEncoder;
pub use compressed::{CompressedWrite, CompressionEncoder, EncodeFault, ZstandardEncodeStatus};
pub use create::{
    CreateOptions, CreationFault, CreationMeasure, Preallocation, create, create_preallocated,
    measure,
};
use geometry::{MutationStatus, WriteGeometry, WriteLayout};
pub use resize::ResizeFault;
pub use snapshots::{SnapshotCapture, SnapshotMutationFault, SnapshotStateWriteError};
pub use zero::WriteZeroes;

use super::{
    ClusterBits, CompressionDecoder, FileSpan, Header, Image, Layout, NoAux, NoCompression,
    QcowError, RefcountWidth,
};
use crate::disk::{
    AddressFault, ByteCount, GuestCapacity, GuestOffset, GuestRange, ReadDisk, WriteDisk,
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
    #[error("writing images with parents requires a backing-chain writer")]
    BackedImage,
    #[error("writing images with external data requires an external-data writer")]
    ExternalData,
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
    #[error("read from QCOW2 image failed")]
    ImageRead(#[source] QcowError<E>),
    #[error("could not get QCOW2 store length")]
    StoreLength(#[source] E),
    #[error("could not resize QCOW2 store to {length:?}")]
    StoreResize { length: FileLength, source: E },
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
    Hole,
}

/// A standalone image with validated, non-overlapping metadata and exclusive
/// access to its store. A failed update makes the view unavailable for reads,
/// writes, and flushes. Use `into_store` to take the storage for recovery.
/// The reported capacity reflects the last successfully read header.
pub struct WritableImage<S, C = NoCompression> {
    image: Image<S, NoAux, C>,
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
impl<C: CompressionDecoder> WritableImage<crate::storage::FileStore, C> {
    pub(crate) fn open_file_with_compression(
        store: crate::storage::FileStore,
        codec: C,
        image_directory: &std::path::Path,
    ) -> Result<Self, WriteError<std::io::Error>> {
        Self::open_verified(store, codec, |geometry, store, header, snapshots| {
            geometry.verify_hosted(store, header, snapshots, image_directory)
        })
    }
}

impl<S: WriteStore, C: CompressionDecoder> WritableImage<S, C> {
    /// Open with an explicit decoder for reading or editing compressed clusters.
    pub fn open_with_compression(store: S, codec: C) -> Result<Self, WriteError<S::Error>> {
        Self::open_verified(store, codec, WriteGeometry::verify)
    }

    fn open_verified(
        store: S,
        codec: C,
        verify: impl FnOnce(WriteGeometry, &mut S, Header, FileSpan) -> Result<(), WriteError<S::Error>>,
    ) -> Result<Self, WriteError<S::Error>> {
        let mut image = Image::open(store)
            .map_err(WriteError::ImageRead)?
            .with_compression(codec);
        let header = image.header();
        let geometry =
            WriteGeometry::inspect(&mut image.store, header, image.snapshot_area, verify)?;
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
        let data_cluster = self.claim()?;
        // Copy the untouched byte ranges but stream them through a small
        // buffer. At the end of the virtual disk the unused tail remains zero.
        let guest_limit = self.capacity().bytes() - guest_base;
        self.copy_guest(guest_base, data_cluster.bytes(), within)?;
        let target = data_cluster.bytes() + within;
        let length = match patch {
            ClusterPatch::Write(data) => {
                write_at(&mut self.image.store, target, data)?;
                ByteCount::of(data)
            }
            ClusterPatch::Zero(length) => {
                zero_at(&mut self.image.store, target, length.bytes())?;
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
        zero_at(
            &mut self.image.store,
            data_cluster.bytes() + guest_end,
            cluster - guest_end,
        )?;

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
            PayloadClusters::decode(word, FileOffset::from_bytes(at), cluster)?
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
        self.image.read(at, out).map_err(WriteError::ImageRead)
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
            write_at(&mut self.image.store, destination, block)?;
            guest += amount as u64;
            destination += amount as u64;
            length -= amount as u64;
        }
        Ok(())
    }
}

impl<S: WriteStore, C: CompressionDecoder> ReadDisk for WritableImage<S, C> {
    type Error = WriteError<S::Error>;

    fn capacity(&self) -> GuestCapacity {
        self.image.capacity()
    }

    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        self.require_ready()?;
        self.read_for_update(at, out)
    }
}

impl<S: WriteStore, C: CompressionDecoder> WriteDisk for WritableImage<S, C> {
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
        self.image.store.flush().map_err(WriteError::StoreFlush)
    }
}
