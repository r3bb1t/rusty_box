use core::convert::Infallible;

use super::super::super::header::{ExtensionCursor, MAX_DIRECTORY_BYTES};
use super::super::super::snapshot::DirectoryCursor;
use super::super::super::{CompressionDecoder, Header, QcowVersion, SnapshotEntry};
use super::super::geometry::DirtyBit;
use super::super::{
    DIRTY, SnapshotMutationFault, WritableAuxiliary, WritableImage, WriteError, read_at, write_at,
};
use super::AmendFault;
use crate::disk::ByteCount;
use crate::storage::{FileLength, ReadStore, WriteStore};

const V2_HEADER_BYTES: usize = 72;
const V3_MIN_HEADER_BYTES: usize = 104;
const V3_HEADER_BYTES: usize = 112;
const EXTENSION_TERMINATOR_BYTES: usize = 8;
const SNAPSHOT_FIXED_BYTES: usize = 40;
const SNAPSHOT_V3_EXTRA_BYTES: u64 = 16;

impl<S: WriteStore, C: CompressionDecoder, A: WritableAuxiliary<S::Error>> WritableImage<S, C, A> {
    /// Upgrade a v2 image to v3 without changing its active or saved disk data.
    /// Supply at least one cluster of scratch space to stage the replacement
    /// header. An image that is already v3 can be upgraded with empty scratch.
    ///
    /// Once the store changes, a failure can leave leaked metadata in the v2
    /// image or a torn first cluster that cannot be opened. Keep a recoverable
    /// copy before upgrading in place. The published v3 header stays dirty until
    /// the old snapshot directory has been retired and the changes are synced.
    pub fn upgrade_to_v3(&mut self, scratch: &mut [u8]) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let header = self.image.header();
        if header.version() == QcowVersion::V3 {
            return Ok(());
        }
        let cluster = self.geometry.cluster as usize;
        let capacity = ByteCount::of(scratch);
        let rewritten = scratch
            .get_mut(..cluster)
            .ok_or(AmendFault::VersionWorkspace {
                required: ByteCount::from_bytes(cluster as u64),
                supplied: capacity,
            })?;
        let original_length = self.image.store.length().map_err(WriteError::StoreLength)?;
        prepare_header(&mut self.image.store, header, original_length, rewritten)?;
        let directory = replacement_directory_size(&mut self.image.store, header, original_length)?;
        let old_directory = self.image.snapshot_area;

        self.begin_mutation()?;
        if let Some(size) = directory {
            let replacement = self.claim_extent(size)?;
            let mut cursor = DirectoryCursor::new(header);
            let mut destination = replacement.bytes();
            while let Some(entry) = cursor
                .next::<S, Infallible>(&mut self.image.store, original_length)
                .map_err(WriteError::ImageRead)?
            {
                destination = destination.next_multiple_of(8);
                self.write_upgraded_snapshot(entry, destination)?;
                destination += upgraded_entry_bytes(entry);
            }
            rewritten[64..72].copy_from_slice(&replacement.bytes().to_be_bytes());
            // Allocating the replacement directory can grow the refcount
            // table and publish a new refcount root in the v2 header.
            read_at(&mut self.image.store, 48, &mut rewritten[48..60])?;
        }

        self.image.store.flush().map_err(WriteError::StoreFlush)?;
        write_at(&mut self.image.store, 0, rewritten)?;
        self.image.store.flush().map_err(WriteError::StoreFlush)?;

        self.geometry.dirty_bit = DirtyBit::Available { incompatible: 0 };
        if directory.is_some() {
            self.retire_span(old_directory)?;
        }
        self.complete_snapshot_mutation()
    }

    fn write_upgraded_snapshot(
        &mut self,
        entry: SnapshotEntry,
        destination: u64,
    ) -> Result<(), WriteError<S::Error>> {
        let source = entry.span.offset().bytes();
        if entry.extra_length().bytes() >= SNAPSHOT_V3_EXTRA_BYTES {
            return self.copy_store(source, destination, entry.span.length().bytes());
        }

        let mut bytes = [0; SNAPSHOT_FIXED_BYTES + SNAPSHOT_V3_EXTRA_BYTES as usize];
        read_at(
            &mut self.image.store,
            source,
            &mut bytes[..SNAPSHOT_FIXED_BYTES],
        )?;
        let state_length = entry.vm_state_length().bytes();
        bytes[32..36].copy_from_slice(&u32::try_from(state_length).unwrap_or(0).to_be_bytes());
        bytes[36..40].copy_from_slice(&(SNAPSHOT_V3_EXTRA_BYTES as u32).to_be_bytes());
        bytes[40..48].copy_from_slice(&state_length.to_be_bytes());
        bytes[48..56].copy_from_slice(&entry.capacity().bytes().to_be_bytes());
        write_at(&mut self.image.store, destination, &bytes)?;
        self.copy_store(
            entry.id.offset().bytes(),
            destination + bytes.len() as u64,
            entry.id_length().bytes() + entry.name_length().bytes(),
        )
    }
}

fn prepare_header<S: ReadStore>(
    store: &mut S,
    header: Header,
    length: FileLength,
    rewritten: &mut [u8],
) -> Result<(), WriteError<S::Error>> {
    let mut extensions = ExtensionCursor::new(header.extension_area());
    let mut end = V2_HEADER_BYTES;
    while let Some(extension) = extensions
        .next::<S, Infallible>(store, length)
        .map_err(WriteError::ImageRead)?
    {
        let span = extension.payload();
        end = (span.offset().bytes() + span.length().bytes().next_multiple_of(8)) as usize;
    }
    let backing = header.backing_name();
    let tail_bytes = end - V2_HEADER_BYTES
        + EXTENSION_TERMINATOR_BYTES
        + backing.map_or(0, |span| span.length().bytes() as usize);
    let header_bytes = if V3_HEADER_BYTES + tail_bytes <= rewritten.len() {
        V3_HEADER_BYTES
    } else {
        V3_MIN_HEADER_BYTES
    };
    let required = header_bytes + tail_bytes;
    if required > rewritten.len() {
        return Err(AmendFault::VersionHeaderSpace {
            required: ByteCount::from_bytes(required as u64),
            cluster: ByteCount::of(rewritten),
        }
        .into());
    }

    let moved_end = header_bytes + end - V2_HEADER_BYTES;
    let backing_at = moved_end + EXTENSION_TERMINATOR_BYTES;
    read_at(store, 0, rewritten)?;
    if let Some(span) = backing {
        let start = span.offset().bytes() as usize;
        let end = start + span.length().bytes() as usize;
        rewritten.copy_within(start..end, backing_at);
        rewritten[8..16].copy_from_slice(&(backing_at as u64).to_be_bytes());
    }
    rewritten.copy_within(V2_HEADER_BYTES..end, header_bytes);
    rewritten[moved_end..backing_at].fill(0);
    rewritten[required..].fill(0);
    rewritten[V2_HEADER_BYTES..header_bytes].fill(0);
    rewritten[4..8].copy_from_slice(&3u32.to_be_bytes());
    rewritten[72..80].copy_from_slice(&DIRTY.to_be_bytes());
    rewritten[96..100].copy_from_slice(&u32::from(header.refcount_width().order()).to_be_bytes());
    rewritten[100..104].copy_from_slice(&(header_bytes as u32).to_be_bytes());
    Ok(())
}

fn replacement_directory_size<S: ReadStore>(
    store: &mut S,
    header: Header,
    length: FileLength,
) -> Result<Option<ByteCount>, WriteError<S::Error>> {
    let mut cursor = DirectoryCursor::new(header);
    let mut bytes = 0u64;
    let mut upgrade = false;
    while let Some(entry) = cursor
        .next::<S, Infallible>(store, length)
        .map_err(WriteError::ImageRead)?
    {
        upgrade |= entry.extra_length().bytes() < SNAPSHOT_V3_EXTRA_BYTES;
        bytes = bytes.next_multiple_of(8) + upgraded_entry_bytes(entry);
    }
    let required = ByteCount::from_bytes(bytes);
    if bytes > MAX_DIRECTORY_BYTES {
        return Err(SnapshotMutationFault::DirectoryByteLimit { required }.into());
    }
    Ok(upgrade.then_some(required))
}

fn upgraded_entry_bytes(entry: SnapshotEntry) -> u64 {
    entry.span.length().bytes()
        + SNAPSHOT_V3_EXTRA_BYTES.saturating_sub(entry.extra_length().bytes())
}
