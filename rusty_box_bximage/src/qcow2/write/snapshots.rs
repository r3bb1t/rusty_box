use core::convert::Infallible;

use super::super::header::{MAX_DIRECTORY_BYTES, MAX_SNAPSHOTS};
use super::super::snapshot::directory_span;
use super::super::{
    CompressionDecoder, FileSpan, Header, RecordedInstructions, RefcountWidth, SnapshotEntry,
    SnapshotFault, SnapshotId, SnapshotIdentity, SnapshotKey, SnapshotName, SnapshotTime, Table,
    ViewSize, VmClockNanos,
};
use super::bitmap::BitmapUpdate;
use super::compressed::PayloadClusters;
use super::geometry::{WriteGeometry, WriteLayout};
use super::{
    COPIED, MutationStatus, OFFSET_MASK, ReferenceCount, WritableImage, WriteError, read_word,
    write_at,
};
use crate::checkpoint::{ReadCheckpointState, StateLength, StateOffset};
use crate::disk::{ByteCount, GuestOffset, GuestRange};
use crate::storage::{FileLength, FileOffset, ReadStore, WriteStore};

const SNAPSHOT_ENTRY_BYTES: u64 = 40;
const SNAPSHOT_EXTRA_BYTES: u64 = 24;
const MAX_L1_ENTRIES: u64 = 32 * 1024 * 1024 / 8;

/// Metadata supplied by the caller when saving the active disk view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotCapture<'a> {
    id: SnapshotId<'a>,
    name: SnapshotName<'a>,
    created: SnapshotTime,
    vm_clock: VmClockNanos,
    instructions: RecordedInstructions,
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
            instructions: RecordedInstructions::NotRecorded,
        }
    }

    pub const fn with_instructions(mut self, instructions: RecordedInstructions) -> Self {
        self.instructions = instructions;
        self
    }

    pub const fn id(self) -> SnapshotId<'a> {
        self.id
    }

    pub const fn name(self) -> SnapshotName<'a> {
        self.name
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
    #[error("the snapshot L1 table cannot address the supplied VM state of {length:?}")]
    StateTableLimit { length: StateLength },
    #[error("VM state transfer requires a nonempty buffer")]
    StateWorkspace,
    #[error("reference count {current:?} at {offset:?} cannot increase with {width:?}")]
    RefcountOverflow {
        offset: FileOffset,
        current: ReferenceCount,
        width: RefcountWidth,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotStateWriteError<D, R> {
    #[error(transparent)]
    Destination(#[from] WriteError<D>),
    #[error("could not read the snapshot state at {offset:?}")]
    Source { offset: StateOffset, source: R },
    #[error("could not discard unpublished state after a read failure at {offset:?}")]
    Rollback {
        offset: StateOffset,
        read_error: R,
        #[source]
        source: WriteError<D>,
    },
}

struct SnapshotRoot {
    l1: FileOffset,
    guest_entries: u64,
    state_l2: FileOffset,
    state_data: FileOffset,
}

impl<S: WriteStore, C: CompressionDecoder, A: super::WritableAuxiliary<S::Error>>
    WritableImage<S, C, A>
{
    pub fn snapshot_metadata(
        &mut self,
        key: SnapshotKey<'_>,
    ) -> Result<SnapshotEntry, WriteError<S::Error>> {
        self.require_ready()?;
        self.locate(key)
    }

    /// Capture the current disk generation while leaving the active disk
    /// writable. The new snapshot contains disk bytes only.
    pub fn create_snapshot(
        &mut self,
        capture: SnapshotCapture<'_>,
    ) -> Result<(), WriteError<S::Error>> {
        self.create_snapshot_inner::<Infallible>(capture, StateLength::from_bytes(0), |_, _| Ok(()))
            .map_err(|error| match error {
                SnapshotStateWriteError::Destination(error) => error,
                SnapshotStateWriteError::Source { source, .. } => match source {},
                SnapshotStateWriteError::Rollback { read_error, .. } => match read_error {},
            })
    }

    /// Save the active disk view and an opaque VM state stream supplied by
    /// the caller. The caller must pair the stream with the matching disk
    /// generation. Only the snapshot root addresses the supplied bytes.
    pub fn create_snapshot_with_state<R: ReadCheckpointState>(
        &mut self,
        capture: SnapshotCapture<'_>,
        state: &mut R,
        scratch: &mut [u8],
    ) -> Result<(), SnapshotStateWriteError<S::Error, R::Error>> {
        let length = state.state_length();
        if length.bytes() != 0 && scratch.is_empty() {
            return Err(WriteError::from(SnapshotMutationFault::StateWorkspace).into());
        }
        self.create_snapshot_inner(capture, length, |image, root| {
            image.write_snapshot_state(root, length, state, scratch)
        })
    }

    fn create_snapshot_inner<E>(
        &mut self,
        capture: SnapshotCapture<'_>,
        state_length: StateLength,
        write_state: impl FnOnce(
            &mut Self,
            SnapshotRoot,
        ) -> Result<(), SnapshotStateWriteError<S::Error, E>>,
    ) -> Result<(), SnapshotStateWriteError<S::Error, E>> {
        self.require_ready()?;
        self.validate_identity(SnapshotKey::Id(capture.id))?;
        self.validate_identity(SnapshotKey::Name(capture.name))?;

        let header = self.image.header();
        if header.data_file() != super::DataFile::Embedded {
            return Err(WriteError::from(super::WritableProfileFault::ExternalSnapshots).into());
        }
        let count = header.snapshot_count().get();
        if count == MAX_SNAPSHOTS {
            return Err(WriteError::from(SnapshotMutationFault::DirectoryEntryLimit).into());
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
            return Err(WriteError::from(SnapshotMutationFault::DirectoryByteLimit {
                required: new_bytes,
            })
            .into());
        }

        let table = header
            .active_l1()
            .guest_prefix(header.capacity(), header.layout());
        let guest_entries = u64::from(table.entries().get());
        let state_entries = state_length
            .bytes()
            .div_ceil(header.layout().l1_coverage().bytes());
        let root_entries = guest_entries + state_entries;
        if root_entries > MAX_L1_ENTRIES {
            return Err(WriteError::from(SnapshotMutationFault::StateTableLimit {
                length: state_length,
            })
            .into());
        }
        let cluster = self.geometry.cluster;
        let l1_bytes = (root_entries * 8).next_multiple_of(cluster);
        let data_start = l1_bytes + state_entries * cluster;
        let allocation =
            ByteCount::from_bytes(data_start + state_length.bytes().next_multiple_of(cluster));
        self.preflight_increment(table)?;
        self.begin_mutation()?;
        let root = self.claim_extent(allocation)?;
        let guest_span = table.span();
        self.copy_store(
            guest_span.offset().bytes(),
            root.bytes(),
            guest_span.length().bytes(),
        )?;
        let data = SnapshotRoot {
            l1: root,
            guest_entries,
            state_l2: FileOffset::from_bytes(root.bytes() + l1_bytes),
            state_data: FileOffset::from_bytes(root.bytes() + data_start),
        };
        match write_state(self, data) {
            Ok(()) => {}
            Err(SnapshotStateWriteError::Source { offset, source }) => {
                // No table or directory points into this extent yet. Neither
                // guest mappings nor their reference counts have changed.
                let rollback = self
                    .retire_span(FileSpan::new(root, allocation))
                    .and_then(|()| {
                        // The unpublished root and payload are at EOF. Any
                        // refcount blocks created for them precede this span.
                        let length = FileLength::from_bytes(root.bytes());
                        self.image
                            .store
                            .resize(length)
                            .map_err(|source| WriteError::StoreResize { length, source })
                    })
                    .and_then(|()| self.complete_snapshot_mutation());
                return match rollback {
                    Ok(()) => Err(SnapshotStateWriteError::Source { offset, source }),
                    Err(error) => Err(SnapshotStateWriteError::Rollback {
                        offset,
                        read_error: source,
                        source: error,
                    }),
                };
            }
            Err(error) => return Err(error),
        }
        let directory = self.claim_extent(new_bytes)?;
        self.copy_store(old_directory.offset().bytes(), directory.bytes(), old_bytes)?;
        let record_at = directory.bytes() + aligned;
        let mut record = [0; 64];
        record[..8].copy_from_slice(&root.bytes().to_be_bytes());
        record[8..12].copy_from_slice(&(root_entries as u32).to_be_bytes());
        record[12..14].copy_from_slice(&(id.len() as u16).to_be_bytes());
        record[14..16].copy_from_slice(&(name.len() as u16).to_be_bytes());
        record[16..20].copy_from_slice(&capture.created.seconds().to_be_bytes());
        record[20..24].copy_from_slice(&capture.created.subsecond_nanos().to_be_bytes());
        record[24..32].copy_from_slice(&capture.vm_clock.nanos().to_be_bytes());
        // QEMU's legacy field is zero when the value needs the 64-bit extension.
        let legacy_state_length = u32::try_from(state_length.bytes()).unwrap_or_default();
        record[32..36].copy_from_slice(&legacy_state_length.to_be_bytes());
        record[36..40].copy_from_slice(&(SNAPSHOT_EXTRA_BYTES as u32).to_be_bytes());
        record[40..48].copy_from_slice(&state_length.bytes().to_be_bytes());
        record[48..56].copy_from_slice(&header.capacity().bytes().to_be_bytes());
        let instructions = match capture.instructions {
            RecordedInstructions::NotRecorded => u64::MAX,
            RecordedInstructions::Count(count) => count.count(),
        };
        record[56..64].copy_from_slice(&instructions.to_be_bytes());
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
        self.complete_snapshot_mutation()?;
        Ok(())
    }

    fn write_snapshot_state<R: ReadCheckpointState>(
        &mut self,
        root: SnapshotRoot,
        length: StateLength,
        state: &mut R,
        scratch: &mut [u8],
    ) -> Result<(), SnapshotStateWriteError<S::Error, R::Error>> {
        let layout = self.geometry.layout;
        let cluster = self.geometry.cluster;
        let l2_stride = layout.entry_bytes();
        let coverage = cluster / l2_stride * cluster;
        let mut next = 0;
        while next < length.bytes() {
            let window = (length.bytes() - next).min(coverage);
            let l2_index = next / coverage;
            let l2 = root.state_l2.bytes() + l2_index * cluster;
            let data = root.state_data.bytes() + next;
            let mut written = 0;
            while written < window {
                let count = (window - written).min(scratch.len() as u64) as usize;
                let offset = StateOffset::from_bytes(next + written);
                let part = &mut scratch[..count];
                state
                    .read_checkpoint_state(offset, part)
                    .map_err(|source| SnapshotStateWriteError::Source { offset, source })?;
                write_at(&mut self.image.store, data + written, part)?;
                written += count as u64;
            }
            let mut entry = [0; 16];
            if matches!(layout, WriteLayout::Extended) {
                entry[8..].copy_from_slice(&u64::from(u32::MAX).to_be_bytes());
            }
            for index in 0..window.div_ceil(cluster) {
                let offset = data + index * cluster;
                entry[..8].copy_from_slice(&(offset | COPIED).to_be_bytes());
                write_at(
                    &mut self.image.store,
                    l2 + index * l2_stride,
                    &entry[..l2_stride as usize],
                )?;
            }
            write_at(
                &mut self.image.store,
                root.l1.bytes() + (root.guest_entries + l2_index) * 8,
                &(l2 | COPIED).to_be_bytes(),
            )?;
            next += window;
        }
        Ok(())
    }

    /// Set the active disk view to the selected saved generation. Machine
    /// continuation is a separate operation using the snapshot's VM state.
    pub fn apply_snapshot(&mut self, key: SnapshotKey<'_>) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let entry = self.locate(key)?;
        let capacity = entry.capacity();
        self.check_bitmap_resize(capacity)?;
        let header = self.image.header();
        let old_table = header.active_l1();
        let new_table = entry.table.guest_prefix(capacity, header.layout());
        self.preflight_increment(new_table)?;

        let resize = capacity != header.capacity();
        let bitmap_update = if resize {
            BitmapUpdate::BeginResize
        } else {
            BitmapUpdate::Begin
        };
        self.begin_mutation_with_bitmaps(bitmap_update)?;
        let replacement = self.copy_root(new_table)?;
        self.change_root_refs(new_table, ReferenceUpdate::Increase)?;
        self.publish_active_root(capacity, new_table.entries().get(), replacement)?;

        self.change_root_refs(old_table, ReferenceUpdate::Decrease)?;
        self.retire_span(old_table.span())?;
        if resize {
            self.resize_bitmaps(header, capacity)?;
        }
        self.refresh_header()?;
        let active = self.image.header().active_l1();
        refresh_copied_flags(&mut self.image.store, self.geometry, active)?;
        let changed = GuestRange::checked(
            GuestOffset::ZERO,
            ByteCount::from_bytes(capacity.bytes()),
            capacity,
        )?;
        self.track_guest_range(changed)?;
        self.complete_snapshot_mutation()
    }

    /// Drop the active mappings, keeping the capacity and internal snapshots.
    /// The active disk then reads from its backing image or as zeros.
    pub fn make_empty(&mut self) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let header = self.image.header();
        let capacity = header.capacity();
        let old_table = header.active_l1();
        let guest_table = old_table.guest_prefix(capacity, header.layout());
        let changed = GuestRange::checked(
            GuestOffset::ZERO,
            ByteCount::from_bytes(capacity.bytes()),
            capacity,
        )?;

        self.begin_mutation()?;
        if header.data_file() == super::DataFile::Raw {
            // Keep the positional mappings used by readers of the raw file.
            self.zero_payload(0, capacity.bytes())?;
            self.track_guest_range(changed)?;
            return self.finish_mutation();
        }
        let root = self.claim_extent(guest_table.span().length())?;
        self.publish_active_root(capacity, guest_table.entries().get(), root)?;
        self.change_root_refs(old_table, ReferenceUpdate::Decrease)?;
        self.retire_span(old_table.span())?;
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
            Err(error) => Err(Self::read_error(error)),
        }
    }

    fn locate(&mut self, key: SnapshotKey<'_>) -> Result<SnapshotEntry, WriteError<S::Error>> {
        let view = self
            .image
            .snapshot_view(key, ViewSize::Saved)
            .map_err(Self::read_error)?;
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
        self.begin_mutation_with_bitmaps(BitmapUpdate::Begin)
    }

    pub(super) fn begin_mutation_with_bitmaps(
        &mut self,
        update: BitmapUpdate,
    ) -> Result<(), WriteError<S::Error>> {
        self.status = MutationStatus::Active;
        self.geometry
            .set_dirty(&mut self.image.store, MutationStatus::Active)?;
        self.set_bitmap_update(update)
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
            let payload = geometry.embedded_payload(encoding, position)?;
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

impl<S: WriteStore, C: CompressionDecoder, A: super::WritableAuxiliary<S::Error>>
    WritableImage<S, C, A>
{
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
