use super::super::{CompressionDecoder, QcowVersion, Table};
use super::bitmap::BitmapUpdate;
use super::{
    COPIED, ClusterPatch, OFFSET_MASK, Replacement, WritableImage, WriteError, read_word, write_at,
};
use crate::disk::{ByteCount, GuestCapacity, GuestOffset, ReadDisk};
use crate::storage::{FileLength, FileOffset, WriteStore};

const MAX_L1_ENTRIES: u64 = 32 * 1024 * 1024 / 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ResizeFault {
    #[error("QCOW2 v2 cannot resize an image containing internal snapshots")]
    Version2WithSnapshots,
    #[error("requested capacity {requested:?} needs an oversized L1 table")]
    OversizedL1 { requested: GuestCapacity },
}

struct RetainedMappings {
    complete_tables: u64,
    partial_entries: u64,
}

impl<S: WriteStore, C: CompressionDecoder, A: super::WritableAuxiliary<S::Error>>
    WritableImage<S, C, A>
{
    /// Resize the active disk. Saved snapshots retain their own capacity and
    /// data. Persistent bitmaps retain bits covering the surviving disk and
    /// start clean over newly added sectors beyond the last retained bit.
    pub fn resize(&mut self, capacity: GuestCapacity) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let current = self.capacity();
        if capacity == current {
            return Ok(());
        }
        let header = self.image.header();
        if header.version() == QcowVersion::V2 && header.snapshot_count().get() != 0 {
            return Err(ResizeFault::Version2WithSnapshots.into());
        }

        let coverage = header.layout().l1_coverage().bytes();
        let new_entries = capacity.bytes().div_ceil(coverage);
        if new_entries > MAX_L1_ENTRIES {
            return Err(ResizeFault::OversizedL1 {
                requested: capacity,
            }
            .into());
        }
        self.check_bitmap_resize(capacity)?;

        let cluster = self.geometry.cluster;
        let l2_entries = cluster / self.geometry.layout.entry_bytes();
        let cutoff = current.bytes().min(capacity.bytes());
        let surviving_clusters = cutoff.div_ceil(cluster);
        let retained = RetainedMappings {
            complete_tables: surviving_clusters / l2_entries,
            partial_entries: surviving_clusters % l2_entries,
        };

        self.begin_mutation_with_bitmaps(BitmapUpdate::BeginResize)?;
        let external = header.data_file() != super::DataFile::Embedded;
        if external && capacity > current {
            let prior_length = FileLength::from_bytes(current.bytes());
            if self
                .image
                .auxiliary
                .external_length()
                .is_some_and(|length| length > prior_length)
            {
                self.image.auxiliary.resize_external(prior_length)?;
            }
            self.image
                .auxiliary
                .resize_external(FileLength::from_bytes(capacity.bytes()))?;
        }
        if cutoff % cluster != 0 {
            let tail_end = current.bytes().min(cutoff.next_multiple_of(cluster));
            self.write_clipped(
                GuestOffset::from_bytes(cutoff),
                ClusterPatch::Zero(ByteCount::from_bytes(tail_end - cutoff)),
            )?;
        }

        let previous = header.active_l1();
        let new_size = ByteCount::from_bytes(new_entries * 8);
        let new_root = self.claim_extent(new_size)?;
        self.copy_store(
            previous.offset().bytes(),
            new_root.bytes(),
            retained.complete_tables * 8,
        )?;
        self.copy_partial_l2(previous, new_root, &retained)?;
        self.flush_payload()?;
        self.publish_active_root(capacity, new_entries as u32, new_root)?;
        if external && capacity < current {
            self.image
                .auxiliary
                .resize_external(FileLength::from_bytes(capacity.bytes()))?;
        }
        self.retire_truncated(previous, &retained)?;
        self.retire_span(previous.span())?;
        if capacity > current {
            self.map_grown_disk(header, current, capacity)?;
        }
        self.resize_bitmaps(header, capacity)?;
        self.complete_snapshot_mutation()
    }

    fn map_grown_disk(
        &mut self,
        header: super::Header,
        current: GuestCapacity,
        capacity: GuestCapacity,
    ) -> Result<(), WriteError<S::Error>> {
        let inherited = self
            .image
            .auxiliary
            .backing_capacity()
            .filter(|_| header.backing_name().is_some())
            .map_or(0, |parent| parent.bytes().min(capacity.bytes()));
        let raw = header.data_file() == super::DataFile::Raw;
        let limit = if raw { capacity.bytes() } else { inherited };
        let cluster = self.geometry.cluster;
        let start = current.bytes().next_multiple_of(cluster);
        if start >= limit {
            return Ok(());
        }
        self.refresh_header()?;
        for at in (start..limit).step_by(cluster as usize) {
            let guest = GuestOffset::from_bytes(at);
            if raw {
                self.publish_mapping(guest, Replacement::Data(FileOffset::from_bytes(at)))?;
            } else if header.version() == QcowVersion::V3 {
                self.publish_mapping(guest, Replacement::Zero)?;
            } else {
                let length = cluster.min(capacity.bytes() - at);
                self.write_clipped(guest, ClusterPatch::Zero(ByteCount::from_bytes(length)))?;
            }
        }
        Ok(())
    }

    fn copy_partial_l2(
        &mut self,
        old_root: Table,
        new_root: FileOffset,
        retained: &RetainedMappings,
    ) -> Result<(), WriteError<S::Error>> {
        if retained.partial_entries == 0 {
            return Ok(());
        }
        let displacement = retained.complete_tables * 8;
        let previous = read_word(
            &mut self.image.store,
            old_root.offset().bytes() + displacement,
        )? & OFFSET_MASK;
        if previous == 0 {
            return Ok(());
        }
        let replacement = self.claim_extent(ByteCount::from_bytes(self.geometry.cluster))?;
        let copy = retained.partial_entries * self.geometry.layout.entry_bytes();
        self.copy_store(previous, replacement.bytes(), copy)?;
        write_at(
            &mut self.image.store,
            new_root.bytes() + displacement,
            &(replacement.bytes() | COPIED).to_be_bytes(),
        )?;
        Ok(())
    }

    fn retire_truncated(
        &mut self,
        old_root: Table,
        retained: &RetainedMappings,
    ) -> Result<(), WriteError<S::Error>> {
        let geometry = self.geometry;
        let stride = geometry.layout.entry_bytes();
        for index in retained.complete_tables..u64::from(old_root.entries().get()) {
            let l1_entry = old_root.offset().bytes() + index * 8;
            let l2 = read_word(&mut self.image.store, l1_entry)? & OFFSET_MASK;
            if l2 == 0 {
                continue;
            }
            let preserved = if index == retained.complete_tables {
                retained.partial_entries
            } else {
                0
            };
            for entry in preserved..geometry.cluster / stride {
                let at = l2 + entry * stride;
                let word = read_word(&mut self.image.store, at)?;
                let payload = geometry.embedded_payload(word, FileOffset::from_bytes(at))?;
                for offset in payload.clusters(geometry.cluster) {
                    geometry.release(&mut self.image.store, offset)?;
                }
            }
            geometry.release(&mut self.image.store, FileOffset::from_bytes(l2))?;
        }
        Ok(())
    }

    pub(super) fn publish_active_root(
        &mut self,
        capacity: GuestCapacity,
        entries: u32,
        root: FileOffset,
    ) -> Result<(), WriteError<S::Error>> {
        self.image.store.flush().map_err(WriteError::StoreFlush)?;
        let mut publication = [0; 24];
        publication[..8].copy_from_slice(&capacity.bytes().to_be_bytes());
        publication[12..16].copy_from_slice(&entries.to_be_bytes());
        publication[16..24].copy_from_slice(&root.bytes().to_be_bytes());
        write_at(&mut self.image.store, 24, &publication)?;
        self.image.store.flush().map_err(WriteError::StoreFlush)?;
        Ok(())
    }
}
