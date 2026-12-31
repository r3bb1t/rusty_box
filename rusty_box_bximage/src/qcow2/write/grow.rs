use super::geometry::WriteGeometry;
use super::{
    OFFSET_MASK, ReferenceCount, WriteError, WriteMappingFault, read_at, write_at, zero_at,
};
use crate::storage::{FileLength, FileOffset, WriteStore};

pub(super) const MAX_REFCOUNT_TABLE_BYTES: u64 = 8 * 1024 * 1024;

impl WriteGeometry {
    // Grow the table before appending a data cluster or a missing refcount
    // block. Place the new table at the start of a fresh refcount-block range.
    // The new refcount blocks describe their own clusters and those of the new
    // table. Existing blocks remain reachable through identical table entries.
    pub(super) fn expand_for_append<S: WriteStore>(
        self,
        store: &mut S,
    ) -> Result<Self, WriteError<S::Error>> {
        self.expand_for_allocation(store, 2)
    }

    pub(super) fn expand_for_allocation<S: WriteStore>(
        self,
        store: &mut S,
        reserve_clusters: u64,
    ) -> Result<Self, WriteError<S::Error>> {
        let length = store.length().map_err(WriteError::StoreLength)?;
        let coverage = self.ref_entries * self.ref_geometry.entries();
        let file_clusters = length.bytes().div_ceil(self.cluster);
        if file_clusters + reserve_clusters < coverage {
            return Ok(self);
        }

        let entries = self.ref_geometry.entries();
        let start = file_clusters.max(coverage).div_ceil(entries) * entries;
        let old_table_bytes = self.ref_entries * 8;
        let old_table_clusters = old_table_bytes / self.cluster;
        let offset = FileOffset::from_bytes(start * self.cluster);
        let mut table_clusters = old_table_clusters * 2;
        let mut blocks;
        loop {
            if table_clusters * self.cluster > MAX_REFCOUNT_TABLE_BYTES {
                return Err(WriteMappingFault::RefcountTableFull { offset }.into());
            }
            blocks = table_clusters.div_ceil(entries);
            while (table_clusters + blocks).div_ceil(entries) > blocks {
                blocks += 1;
            }
            let table_entries = table_clusters * self.cluster / 8;
            let block_limit =
                (start + table_clusters + blocks + reserve_clusters).div_ceil(entries);
            // Keep capacity available for the next allocation as well.
            if block_limit + 1 <= table_entries {
                break;
            }
            table_clusters *= 2;
        }

        let metadata_clusters = table_clusters + blocks;
        let end = (start + metadata_clusters)
            .checked_mul(self.cluster)
            .ok_or(WriteMappingFault::StoreTooLarge { length })?;
        if end - 1 > OFFSET_MASK | 511 {
            return Err(WriteMappingFault::StoreTooLarge { length }.into());
        }
        let new_length = FileLength::from_bytes(end);
        store
            .resize(new_length)
            .map_err(|source| WriteError::StoreResize {
                length: new_length,
                source,
            })?;
        let table = offset.bytes();
        zero_at(store, table, metadata_clusters * self.cluster)?;

        let mut buffer = [0; 4096];
        let mut copied = 0;
        while copied < old_table_bytes {
            let count = (old_table_bytes - copied).min(buffer.len() as u64) as usize;
            read_at(store, self.refs + copied, &mut buffer[..count])?;
            write_at(store, table + copied, &buffer[..count])?;
            copied += count as u64;
        }

        let mut remaining = metadata_clusters;
        for block_index in 0..blocks {
            let block = table + (table_clusters + block_index) * self.cluster;
            let slot = (start / entries + block_index) * 8;
            let count = remaining.min(entries);
            self.ref_geometry
                .initialize(store, FileOffset::from_bytes(block), count)?;
            write_at(store, table + slot, &block.to_be_bytes())?;
            remaining -= count;
        }

        store.flush().map_err(WriteError::StoreFlush)?;
        let mut publication = [0; 12];
        publication[..8].copy_from_slice(&table.to_be_bytes());
        publication[8..].copy_from_slice(&(table_clusters as u32).to_be_bytes());
        write_at(store, 48, &publication)?;
        store.flush().map_err(WriteError::StoreFlush)?;

        let grown = Self {
            refs: table,
            ref_entries: table_clusters * self.cluster / 8,
            ..self
        };
        for index in 0..old_table_clusters {
            let at = FileOffset::from_bytes(self.refs + index * self.cluster);
            grown.set_existing_refcount(store, at, ReferenceCount(0))?;
        }
        Ok(grown)
    }
}
