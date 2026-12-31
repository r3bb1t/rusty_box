use core::convert::Infallible;

use super::super::header::{MAX_DIRECTORY_BYTES, MAX_SNAPSHOTS};
use super::super::snapshot::directory_span;
use super::super::{
    CompressionDecoder, FileSpan, Header, RefcountWidth, SnapshotEntry, SnapshotFault, SnapshotId,
    SnapshotIdentity, SnapshotKey, SnapshotName, SnapshotTime, Table, ViewSize, VmClockNanos,
};
use super::bitmap::BitmapUpdate;
use super::compressed::PayloadClusters;
use super::geometry::WriteGeometry;
use super::{
    COPIED, MutationStatus, OFFSET_MASK, ReferenceCount, WritableImage, WriteError, read_word,
    write_at,
};
use crate::disk::{ByteCount, GuestOffset, GuestRange};
use crate::storage::{FileOffset, ReadStore, WriteStore};

const SNAPSHOT_ENTRY_BYTES: u64 = 40;
const SNAPSHOT_EXTRA_BYTES: u64 = 24;

/// Metadata supplied by the caller when saving the active disk view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotCapture<'a> {
    id: SnapshotId<'a>,
    name: SnapshotName<'a>,
    created: SnapshotTime,
    vm_clock: VmClockNanos,
}

impl<'a> SnapshotCapture<'a> {
    pub const fn new(
        id: SnapshotId<'a>,
        name: SnapshotName<'a>,
        created: SnapshotTime,
        vm_clock: VmClockNanos,
    ) -> Self {
        Self {
            id,
            name,
            created,
            vm_clock,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotMutationFault {
    #[error("snapshot identity {identity:?} must be nonempty and contain no NUL bytes")]
    InvalidIdentity { identity: SnapshotIdentity },
    #[error("snapshot identity {identity:?} already exists")]
    DuplicateIdentity { identity: SnapshotIdentity },
    #[error("snapshot directory has reached its entry limit")]
    DirectoryEntryLimit,
    #[error("snapshot directory needs {required:?}")]
    DirectoryByteLimit { required: ByteCount },
    #[error("reference count {current:?} at {offset:?} cannot increase with {width:?}")]
    RefcountOverflow {
        offset: FileOffset,
        current: ReferenceCount,
        width: RefcountWidth,
    },
}

impl<S: WriteStore, C: CompressionDecoder> WritableImage<S, C> {
    /// Capture the current disk generation while leaving the active disk
    /// writable. The new snapshot contains disk bytes only.
    pub fn create_snapshot(
        &mut self,
        capture: SnapshotCapture<'_>,
    ) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        self.validate_identity(SnapshotKey::Id(capture.id))?;
        self.validate_identity(SnapshotKey::Name(capture.name))?;

        let header = self.image.header();
        let count = header.snapshot_count().get();
        if count == MAX_SNAPSHOTS {
            return Err(SnapshotMutationFault::DirectoryEntryLimit.into());
        }

        let old_directory = self.image.snapshot_area;
        let old_bytes = old_directory.length().bytes();
        let aligned = old_bytes.next_multiple_of(8);
        let id = capture.id.bytes();
        let name = capture.name.bytes();
        let record_bytes = SNAPSHOT_ENTRY_BYTES
            + SNAPSHOT_EXTRA_BYTES
            + ByteCount::of(id).bytes()
            + ByteCount::of(name).bytes();
        let new_bytes = ByteCount::from_bytes(aligned + record_bytes);
        if new_bytes.bytes() > MAX_DIRECTORY_BYTES {
            return Err(SnapshotMutationFault::DirectoryByteLimit {
                required: new_bytes,
            }
            .into());
        }

        let table = header
            .active_l1()
            .guest_prefix(header.capacity(), header.layout());
        self.preflight_increment(table)?;
        self.begin_mutation()?;
        let root = self.copy_root(table)?;
        let directory = self.claim_extent(new_bytes)?;
        self.copy_store(old_directory.offset().bytes(), directory.bytes(), old_bytes)?;
        let record_at = directory.bytes() + aligned;
        let mut record = [0; 64];
        record[..8].copy_from_slice(&root.bytes().to_be_bytes());
        record[8..12].copy_from_slice(&table.entries().get().to_be_bytes());
        record[12..14].copy_from_slice(&(id.len() as u16).to_be_bytes());
        record[14..16].copy_from_slice(&(name.len() as u16).to_be_bytes());
        record[16..20].copy_from_slice(&capture.created.seconds().to_be_bytes());
        record[20..24].copy_from_slice(&capture.created.subsecond_nanos().to_be_bytes());
        record[24..32].copy_from_slice(&capture.vm_clock.nanos().to_be_bytes());
        record[36..40].copy_from_slice(&(SNAPSHOT_EXTRA_BYTES as u32).to_be_bytes());
        record[48..56].copy_from_slice(&header.capacity().bytes().to_be_bytes());
        record[56..64].copy_from_slice(&u64::MAX.to_be_bytes());
        write_at(&mut self.image.store, record_at, &record)?;
        write_at(&mut self.image.store, record_at + record.len() as u64, id)?;
        write_at(
            &mut self.image.store,
            record_at + record.len() as u64 + id.len() as u64,
            name,
        )?;

        self.change_root_refs(table, ReferenceUpdate::Increase)?;
        refresh_copied_flags(&mut self.image.store, self.geometry, table)?;
        self.publish_directory(directory, count + 1)?;
        self.retire_span(old_directory)?;
        self.complete_snapshot_mutation()
    }

    /// Set the active disk view to the selected saved generation. Machine
    /// continuation is a separate operation using the snapshot's VM state.
    pub fn apply_snapshot(&mut self, key: SnapshotKey<'_>) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let entry = self.locate(key)?;
        self.check_bitmap_resize(entry.capacity())?;
        let header = self.image.header();
        let old_table = header.active_l1();
        let new_table = entry.table.guest_prefix(entry.capacity(), header.layout());
        self.preflight_increment(new_table)?;

        self.begin_mutation()?;
        let replacement = self.copy_root(new_table)?;
        self.change_root_refs(new_table, ReferenceUpdate::Increase)?;
        self.publish_active_root(entry.capacity(), new_table.entries().get(), replacement)?;

        self.change_root_refs(old_table, ReferenceUpdate::Decrease)?;
        self.retire_span(old_table.span())?;
        self.refresh_header()?;
        let active = self.image.header().active_l1();
        refresh_copied_flags(&mut self.image.store, self.geometry, active)?;
        let capacity = entry.capacity();
        let changed = GuestRange::checked(
            GuestOffset::ZERO,
            ByteCount::from_bytes(capacity.bytes()),
            capacity,
        )?;
        self.track_guest_range(changed)?;
        self.complete_snapshot_mutation()
    }

    /// Remove an internal snapshot while preserving the active disk view and
    /// all other directory entries, including unknown extra bytes.
    pub fn delete_snapshot(&mut self, key: SnapshotKey<'_>) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let entry = self.locate(key)?;
        let header = self.image.header();
        let count = header.snapshot_count().get();
        let old_directory = self.image.snapshot_area;
        let total = old_directory.length().bytes();
        let prefix = entry.span.offset().bytes() - old_directory.offset().bytes();
        let end = prefix + entry.span.length().bytes();
        let tail = end.next_multiple_of(8).min(total);
        let suffix = total - tail;
        let new_bytes = ByteCount::from_bytes(prefix + suffix);

        self.begin_mutation()?;
        let directory = if count == 1 {
            FileOffset::ZERO
        } else {
            let allocation = self.claim_extent(new_bytes)?;
            self.copy_store(old_directory.offset().bytes(), allocation.bytes(), prefix)?;
            self.copy_store(
                old_directory.offset().bytes() + tail,
                allocation.bytes() + prefix,
                suffix,
            )?;
            allocation
        };
        self.publish_directory(directory, count - 1)?;
        self.change_root_refs(entry.table, ReferenceUpdate::Decrease)?;
        self.retire_span(entry.table.span())?;
        self.retire_span(old_directory)?;

        let active = header.active_l1();
        refresh_copied_flags(&mut self.image.store, self.geometry, active)?;
        self.complete_snapshot_mutation()
    }

    fn validate_identity(&mut self, key: SnapshotKey<'_>) -> Result<(), WriteError<S::Error>> {
        let bytes = match key {
            SnapshotKey::Id(id) => id.bytes(),
            SnapshotKey::Name(name) => name.bytes(),
        };
        let identity = match key {
            SnapshotKey::Id(_) => SnapshotIdentity::Id,
            SnapshotKey::Name(_) => SnapshotIdentity::Name,
        };
        if bytes.is_empty() || bytes.contains(&0) {
            return Err(SnapshotMutationFault::InvalidIdentity { identity }.into());
        }
        match self.image.snapshot_view(key, ViewSize::Saved) {
            Err(super::QcowError::Snapshot(SnapshotFault::NotFound { .. })) => Ok(()),
            Ok(_) | Err(super::QcowError::Snapshot(SnapshotFault::Ambiguous { .. })) => {
                Err(SnapshotMutationFault::DuplicateIdentity { identity }.into())
            }
            Err(error) => Err(WriteError::ImageRead(error)),
        }
    }

    fn locate(&mut self, key: SnapshotKey<'_>) -> Result<SnapshotEntry, WriteError<S::Error>> {
        let view = self
            .image
            .snapshot_view(key, ViewSize::Saved)
            .map_err(WriteError::ImageRead)?;
        Ok(view.metadata())
    }

    fn copy_root(&mut self, table: Table) -> Result<FileOffset, WriteError<S::Error>> {
        let span = table.span();
        let copy = self.claim_extent(span.length())?;
        self.copy_store(span.offset().bytes(), copy.bytes(), span.length().bytes())?;
        Ok(copy)
    }

    pub(super) fn retire_span(&mut self, span: FileSpan) -> Result<(), WriteError<S::Error>> {
        let geometry = self.geometry;
        for index in 0..span.length().bytes().div_ceil(geometry.cluster) {
            let at = FileOffset::from_bytes(span.offset().bytes() + index * geometry.cluster);
            geometry.release(&mut self.image.store, at)?;
        }
        Ok(())
    }

    fn publish_directory(
        &mut self,
        offset: FileOffset,
        count: u32,
    ) -> Result<(), WriteError<S::Error>> {
        let mut publication = [0; 12];
        publication[..4].copy_from_slice(&count.to_be_bytes());
        publication[4..].copy_from_slice(&offset.bytes().to_be_bytes());
        self.image.store.flush().map_err(WriteError::StoreFlush)?;
        write_at(&mut self.image.store, 60, &publication)?;
        self.image.store.flush().map_err(WriteError::StoreFlush)?;
        Ok(())
    }

    pub(super) fn refresh_header(&mut self) -> Result<(), WriteError<S::Error>> {
        let store = &mut self.image.store;
        let header = Header::read(store).map_err(WriteError::ImageRead)?;
        let length = store.length().map_err(WriteError::StoreLength)?;
        let snapshot_area = directory_span::<S, Infallible>(store, length, header)
            .map_err(WriteError::ImageRead)?;
        header
            .validate_regions(snapshot_area)
            .map_err(super::QcowError::from)
            .map_err(WriteError::ImageRead)?;
        self.image.header = header;
        self.image.snapshot_area = snapshot_area;
        self.geometry.l1 = header.active_l1().offset().bytes();
        Ok(())
    }

    pub(super) fn require_ready(&self) -> Result<(), WriteError<S::Error>> {
        if let MutationStatus::Active = self.status {
            return Err(WriteError::WriterNeedsRecovery);
        }
        Ok(())
    }

    pub(super) fn begin_mutation(&mut self) -> Result<(), WriteError<S::Error>> {
        self.status = MutationStatus::Active;
        self.geometry
            .set_dirty(&mut self.image.store, MutationStatus::Active)?;
        self.set_bitmap_update(BitmapUpdate::Begin)
    }

    pub(super) fn complete_snapshot_mutation(&mut self) -> Result<(), WriteError<S::Error>> {
        // The published root and directory must be reflected in the live
        // view before clearing dirty state and accepting more disk operations.
        self.refresh_header()?;
        self.finish_mutation()
    }
}

#[derive(Clone, Copy)]
enum ReferenceUpdate {
    Increase,
    Decrease,
}

struct Edge {
    position: FileOffset,
    encoding: u64,
    target: FileOffset,
    kind: EdgeKind,
}

#[derive(Clone, Copy)]
enum EdgeKind {
    Standard,
    Compressed,
}

fn visit_edges<S: ReadStore, F>(
    store: &mut S,
    geometry: WriteGeometry,
    table: Table,
    mut visit: F,
) -> Result<(), WriteError<S::Error>>
where
    F: FnMut(&mut S, Edge) -> Result<(), WriteError<S::Error>>,
{
    let l1 = table.offset().bytes();
    let stride = geometry.layout.entry_bytes();
    for index in 0..u64::from(table.entries().get()) {
        let position = l1 + index * 8;
        let encoding = read_word(store, position)?;
        let target = encoding & OFFSET_MASK;
        if target == 0 {
            continue;
        }
        visit(
            store,
            Edge {
                position: FileOffset::from_bytes(position),
                encoding,
                target: FileOffset::from_bytes(target),
                kind: EdgeKind::Standard,
            },
        )?;
        for entry in 0..geometry.cluster / stride {
            let position = target + entry * stride;
            let encoding = read_word(store, position)?;
            let position = FileOffset::from_bytes(position);
            let payload = PayloadClusters::decode(encoding, position, geometry.cluster)?;
            let kind = match payload {
                PayloadClusters::Absent | PayloadClusters::Standard(_) => EdgeKind::Standard,
                PayloadClusters::Compressed(_) => EdgeKind::Compressed,
            };
            for target in payload.clusters(geometry.cluster) {
                visit(
                    store,
                    Edge {
                        position,
                        encoding,
                        target,
                        kind,
                    },
                )?;
            }
        }
    }
    Ok(())
}

pub(super) fn refresh_copied_flags<S: WriteStore>(
    store: &mut S,
    geometry: WriteGeometry,
    table: Table,
) -> Result<(), WriteError<S::Error>> {
    visit_edges(store, geometry, table, |store, edge| {
        if let EdgeKind::Compressed = edge.kind {
            return Ok(());
        }
        let refs = geometry.read_refcount(store, edge.target)?;
        let encoding = if refs.0 == 1 {
            edge.encoding | COPIED
        } else {
            edge.encoding & !COPIED
        };
        if encoding != edge.encoding {
            write_at(store, edge.position.bytes(), &encoding.to_be_bytes())?;
        }
        Ok(())
    })
}

impl<S: WriteStore, C: CompressionDecoder> WritableImage<S, C> {
    fn preflight_increment(&mut self, table: Table) -> Result<(), WriteError<S::Error>> {
        let geometry = self.geometry;
        let width = self.image.header().refcount_width();
        let limit = u64::MAX >> (64 - width.bits());
        visit_edges(&mut self.image.store, geometry, table, |store, edge| {
            let current = geometry.read_refcount(store, edge.target)?;
            let additional = match edge.kind {
                EdgeKind::Standard => 1,
                EdgeKind::Compressed if current.0 <= limit.saturating_sub(current.0) => {
                    // This root is already included in the observed count.
                    current.0
                }
                EdgeKind::Compressed => {
                    let mut references = 0u64;
                    visit_edges(store, geometry, table, |_, nested| {
                        if nested.target == edge.target {
                            references += 1;
                        }
                        Ok(())
                    })?;
                    references
                }
            };
            if additional > limit.saturating_sub(current.0) {
                return Err(SnapshotMutationFault::RefcountOverflow {
                    offset: edge.target,
                    current,
                    width,
                }
                .into());
            }
            Ok(())
        })
    }

    fn change_root_refs(
        &mut self,
        table: Table,
        update: ReferenceUpdate,
    ) -> Result<(), WriteError<S::Error>> {
        let geometry = self.geometry;
        let width = self.image.header().refcount_width();
        let limit = u64::MAX >> (64 - width.bits());
        visit_edges(&mut self.image.store, geometry, table, |store, edge| {
            match update {
                ReferenceUpdate::Increase => {
                    let current = geometry.read_refcount(store, edge.target)?;
                    if current.0 >= limit {
                        return Err(SnapshotMutationFault::RefcountOverflow {
                            offset: edge.target,
                            current,
                            width,
                        }
                        .into());
                    }
                    geometry.set_existing_refcount(
                        store,
                        edge.target,
                        ReferenceCount(current.0 + 1),
                    )?;
                }
                ReferenceUpdate::Decrease => {
                    geometry.release(store, edge.target)?;
                }
            }
            Ok(())
        })
    }
}
