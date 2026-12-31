use super::super::CompressionDecoder;
use super::geometry::WriteGeometry;
use super::{OFFSET_MASK, ReferenceCount, WritableImage, WriteError, WriteMappingFault, write_at};
use crate::disk::ByteCount;
use crate::storage::{FileLength, FileOffset, ReadStore, WriteStore};

struct Reservation {
    start: u64,
    new_blocks: u64,
    payload_clusters: u64,
}

impl Reservation {
    fn total(&self) -> u64 {
        self.new_blocks + self.payload_clusters
    }
}

impl<S: WriteStore, C: CompressionDecoder, A: super::WritableAuxiliary<S::Error>>
    WritableImage<S, C, A>
{
    /// Reserve a contiguous span for metadata, optionally with newly allocated
    /// refcount blocks before the span. All bytes in the span start at zero.
    pub(super) fn claim_extent(
        &mut self,
        length: ByteCount,
    ) -> Result<FileOffset, WriteError<S::Error>> {
        if length.bytes() == 0 {
            return Ok(FileOffset::ZERO);
        }
        let geometry = self.geometry;
        let clusters = length.bytes().div_ceil(geometry.cluster);
        let store = &mut self.image.store;
        let reservation = geometry.plan_extent(store, clusters)?;
        let grown = geometry.expand_for_allocation(store, reservation.total() + 2)?;
        if grown.refs != geometry.refs {
            self.geometry = grown;
            self.image.header = super::Header::read(store).map_err(WriteError::ImageRead)?;
        }
        let reservation = grown.plan_extent(store, clusters)?;
        grown.reserve_extent(store, reservation)
    }
}

impl WriteGeometry {
    fn plan_extent<S: ReadStore>(
        self,
        store: &mut S,
        clusters: u64,
    ) -> Result<Reservation, WriteError<S::Error>> {
        let length = store.length().map_err(WriteError::StoreLength)?;
        let start = length.bytes().div_ceil(self.cluster);
        let entries = self.ref_geometry.entries();
        let mut new_blocks = 0;
        loop {
            let end = start + clusters + new_blocks;
            let mut missing = 0;
            for index in start / entries..end.div_ceil(entries) {
                let slot = self.ref_slot(index * entries);
                if self.find_ref_block(store, slot)?.is_none() {
                    missing += 1;
                }
            }
            if missing == new_blocks {
                return Ok(Reservation {
                    start,
                    new_blocks,
                    payload_clusters: clusters,
                });
            }
            new_blocks = missing;
        }
    }

    fn reserve_extent<S: WriteStore>(
        self,
        store: &mut S,
        reservation: Reservation,
    ) -> Result<FileOffset, WriteError<S::Error>> {
        let first = reservation.start;
        let end = first + reservation.total();
        let length = FileLength::from_bytes(end * self.cluster);
        if length.bytes() - 1 > OFFSET_MASK | 511 {
            return Err(WriteMappingFault::StoreTooLarge { length }.into());
        }
        let entries = self.ref_geometry.entries();
        let payload = FileOffset::from_bytes((first + reservation.new_blocks) * self.cluster);
        if self.ref_slot(end - 1).entry_at >= self.refs + self.ref_entries * 8 {
            return Err(WriteMappingFault::RefcountTableFull { offset: payload }.into());
        }

        for cluster in first..end {
            let offset = FileOffset::from_bytes(cluster * self.cluster);
            let actual = self.read_refcount(store, offset)?;
            if actual.0 != 0 {
                return Err(WriteMappingFault::RefcountMismatch {
                    offset,
                    expected: ReferenceCount(0),
                    actual,
                }
                .into());
            }
        }

        store
            .resize(length)
            .map_err(|source| WriteError::StoreResize { length, source })?;
        // The entire extent is beyond the old EOF. WriteStore guarantees
        // zero-filled growth, so this also works with sparse stores.
        store.flush().map_err(WriteError::StoreFlush)?;

        let mut next = first;
        for index in first / entries..end.div_ceil(entries) {
            let slot = self.ref_slot(index * entries);
            if self.find_ref_block(store, slot)?.is_none() {
                write_at(store, slot.entry_at, &(next * self.cluster).to_be_bytes())?;
                next += 1;
            }
        }
        for cluster in first..end {
            self.set_existing_refcount(
                store,
                FileOffset::from_bytes(cluster * self.cluster),
                ReferenceCount(1),
            )?;
        }
        Ok(payload)
    }
}
