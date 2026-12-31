use super::super::geometry::WriteGeometry;
use super::super::grow::MAX_REFCOUNT_TABLE_BYTES;
use super::super::refcount::RefcountGeometry;
use super::super::{OFFSET_MASK, WriteMappingFault, read_at, write_at, zero_at};
use super::{
    AmendFault, CompressionDecoder, QcowVersion, RefcountWidth, ReferenceCount, WritableAuxiliary,
    WritableImage, WriteError,
};
use crate::storage::{FileLength, FileOffset, ReadStore, WriteStore};

// QEMU block/qcow2-refcount.c qcow2_change_refcount_order. New refcount
// metadata describes its own storage before the header selects it.
const TABLE_ENTRY_BYTES: u64 = 8;

impl<S: WriteStore, C: CompressionDecoder, A: WritableAuxiliary<S::Error>> WritableImage<S, C, A> {
    /// Change the refcount width, preserving mappings, snapshots and auxiliary data.
    /// A width that cannot hold every live count is refused before writing.
    /// An interrupted header write leaves the image dirty and requires repair.
    pub fn amend_refcount_width(
        &mut self,
        width: RefcountWidth,
    ) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let header = self.image.header();
        if header.refcount_width() == width {
            return Ok(());
        }
        if header.version() == QcowVersion::V2 {
            return Err(AmendFault::RefcountWidthNeedsVersion3 { requested: width }.into());
        }

        let old = self.geometry;
        let length = self.image.store.length().map_err(WriteError::StoreLength)?;
        let original_clusters = length.bytes().div_ceil(old.cluster);
        let refcounts = RefcountGeometry::new(old.cluster, width);
        let maximum = u64::MAX >> (64 - width.bits());
        let mut occupied = OccupiedBlocks::default();
        visit_counts(
            old,
            &mut self.image.store,
            original_clusters,
            |_, index, count| {
                if count > maximum {
                    return Err(AmendFault::RefcountWidthTooSmall {
                        offset: FileOffset::from_bytes(index * old.cluster),
                        count: ReferenceCount(count),
                        requested: width,
                    }
                    .into());
                }
                occupied.observe(index / refcounts.entries());
                Ok(())
            },
        )?;
        let layout = ReplacementTable::plan(original_clusters, &occupied, old.cluster, refcounts)?;

        self.begin_mutation()?;
        let store = &mut self.image.store;
        let new_length = FileLength::from_bytes(layout.end * old.cluster);
        store
            .resize(new_length)
            .map_err(|source| WriteError::StoreResize {
                length: new_length,
                source,
            })?;
        zero_at(
            store,
            layout.start * old.cluster,
            (layout.end - layout.start) * old.cluster,
        )?;

        let mut sink = RefcountSink::new(layout, old.cluster, refcounts);
        visit_counts(old, store, original_clusters, |store, index, count| {
            sink.put(store, index, count)
        })?;
        for index in layout.start..layout.end {
            sink.put(store, index, 1)?;
        }
        store.flush().map_err(WriteError::StoreFlush)?;
        publish(store, layout, old.cluster, width)?;

        let grown = WriteGeometry {
            refs: layout.start * old.cluster,
            ref_entries: layout.table_clusters * old.cluster / TABLE_ENTRY_BYTES,
            ref_geometry: refcounts,
            ..old
        };
        // The published table still accounts for the superseded metadata.
        // Retiring it after publication keeps the old table valid up to the
        // header switch. A torn header remains subject to dirty-image repair.
        for slot in 0..old.ref_entries {
            if let Some(block) =
                old.find_ref_block(store, old.ref_slot(slot * old.ref_geometry.entries()))?
            {
                grown.set_existing_refcount(store, block, ReferenceCount(0))?;
            }
        }
        for index in 0..old.ref_entries * TABLE_ENTRY_BYTES / old.cluster {
            let offset = FileOffset::from_bytes(old.refs + index * old.cluster);
            grown.set_existing_refcount(store, offset, ReferenceCount(0))?;
        }
        self.geometry = grown;
        // A free cluster may have no block in the new sparse table.
        self.reusable = None;
        self.complete_snapshot_mutation()
    }
}

fn visit_counts<S, F>(
    geometry: WriteGeometry,
    store: &mut S,
    original_clusters: u64,
    mut visit: F,
) -> Result<(), WriteError<S::Error>>
where
    S: ReadStore,
    F: FnMut(&mut S, u64, u64) -> Result<(), WriteError<S::Error>>,
{
    let entries = geometry.ref_geometry.entries();
    for slot in 0..geometry
        .ref_entries
        .min(original_clusters.div_ceil(entries))
    {
        let mut index = slot * entries;
        let Some(block) = geometry.find_ref_block(store, geometry.ref_slot(index))? else {
            continue;
        };
        let count = (original_clusters - index).min(entries);
        geometry
            .ref_geometry
            .visit(store, block, 0, count, &mut |store, count| {
                if count != 0 {
                    visit(store, index, count)?;
                }
                index += 1;
                Ok(())
            })?;
    }
    Ok(())
}

#[derive(Default)]
struct OccupiedBlocks {
    count: u64,
    last: Option<u64>,
}

impl OccupiedBlocks {
    fn observe(&mut self, block: u64) {
        if self.last != Some(block) {
            self.count += 1;
            self.last = Some(block);
        }
    }
}

#[derive(Clone, Copy)]
struct ReplacementTable {
    start: u64,
    table_clusters: u64,
    end: u64,
}

impl ReplacementTable {
    fn plan<E>(
        start: u64,
        occupied: &OccupiedBlocks,
        cluster: u64,
        refcounts: RefcountGeometry,
    ) -> Result<Self, WriteError<E>> {
        let entries = refcounts.entries();
        let first = start / entries;
        let existing_blocks = occupied.count - u64::from(occupied.last == Some(first));
        let mut table_clusters = 1;
        let mut blocks = existing_blocks + 1;
        loop {
            let end = start + table_clusters + blocks;
            if end > (OFFSET_MASK | 511) / cluster + 1 {
                return Err(WriteMappingFault::StoreTooLarge {
                    length: FileLength::from_bytes(start * cluster),
                }
                .into());
            }
            let needed_entries = end.div_ceil(entries);
            let table_bytes = needed_entries * TABLE_ENTRY_BYTES;
            if table_bytes > MAX_REFCOUNT_TABLE_BYTES {
                return Err(WriteMappingFault::RefcountTableFull {
                    offset: FileOffset::from_bytes(start * cluster),
                }
                .into());
            }
            let required_table = table_bytes.div_ceil(cluster);
            let required_blocks = existing_blocks + needed_entries - first;
            if table_clusters == required_table && blocks == required_blocks {
                return Ok(Self {
                    start,
                    table_clusters,
                    end,
                });
            }
            table_clusters = required_table;
            blocks = required_blocks;
        }
    }
}

struct RefcountSink {
    layout: ReplacementTable,
    cluster: u64,
    refcounts: RefcountGeometry,
    next: u64,
    active: Option<AssignedBlock>,
}

struct AssignedBlock {
    slot: u64,
    at: FileOffset,
}

impl RefcountSink {
    fn new(layout: ReplacementTable, cluster: u64, refcounts: RefcountGeometry) -> Self {
        Self {
            layout,
            cluster,
            refcounts,
            next: layout.start + layout.table_clusters,
            active: None,
        }
    }

    fn put<S: WriteStore>(
        &mut self,
        store: &mut S,
        index: u64,
        count: u64,
    ) -> Result<(), WriteError<S::Error>> {
        let entries = self.refcounts.entries();
        let slot = index / entries;
        let at = match self.active.as_ref() {
            Some(block) if block.slot == slot => block.at,
            _ => {
                let at = FileOffset::from_bytes(self.next * self.cluster);
                if self.next >= self.layout.end {
                    return Err(WriteMappingFault::RefcountTableFull { offset: at }.into());
                }
                let entry = self.layout.start * self.cluster + slot * TABLE_ENTRY_BYTES;
                write_at(store, entry, &at.bytes().to_be_bytes())?;
                self.active = Some(AssignedBlock { slot, at });
                self.next += 1;
                at
            }
        };
        self.refcounts.set(store, at, index % entries, count)
    }
}

fn publish<S: WriteStore>(
    store: &mut S,
    layout: ReplacementTable,
    cluster: u64,
    width: RefcountWidth,
) -> Result<(), WriteError<S::Error>> {
    // The refcount root, its size and its encoding share one header write.
    let mut fields = [0; 52];
    read_at(store, 48, &mut fields)?;
    fields[..8].copy_from_slice(&(layout.start * cluster).to_be_bytes());
    fields[8..12].copy_from_slice(&(layout.table_clusters as u32).to_be_bytes());
    fields[48..].copy_from_slice(&u32::from(width.order()).to_be_bytes());
    write_at(store, 48, &fields)?;
    store.flush().map_err(WriteError::StoreFlush)
}
