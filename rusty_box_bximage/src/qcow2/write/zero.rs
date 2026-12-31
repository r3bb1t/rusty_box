use super::super::{CompressionDecoder, DataFile, QcowVersion};
use super::bitmap::BitmapUpdate;
use super::{
    ClusterPatch, MutationStatus, Replacement, WritableImage, WritableProfileFault, WriteError,
};
use crate::disk::{ByteCount, GuestOffset, GuestRange, ReadDisk};
use crate::storage::WriteStore;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteZeroes {
    /// Write zeros into allocated data clusters.
    Materialize,
    /// Release whole clusters where the image can represent zeros sparsely.
    AllowUnmap,
}

impl<S: WriteStore, C: CompressionDecoder, A: super::WritableAuxiliary<S::Error>>
    WritableImage<S, C, A>
{
    /// Zero exactly the requested guest byte range.
    pub fn write_zeroes(
        &mut self,
        range: GuestRange,
        mode: WriteZeroes,
    ) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let capacity = self.capacity();
        let start = range.start();
        let range = GuestRange::checked(start, range.len(), capacity)?;
        if range.is_empty() {
            return Ok(());
        }
        let cluster = self.geometry.cluster;
        let header = self.image.header();
        let backed = header.backing_name().is_some();
        let raw_external = header.data_file() == DataFile::Raw;
        let limit = start.checked_add(range.len())?.bytes();
        let mut cursor = start.bytes();
        self.begin_mutation()?;
        while cursor < limit {
            let at = GuestOffset::from_bytes(cursor);
            let cluster_end = ((cursor / cluster + 1) * cluster).min(capacity.bytes());
            let end = limit.min(cluster_end);
            let covers_cluster = cursor % cluster == 0 && end == cluster_end;
            match mode {
                WriteZeroes::AllowUnmap if covers_cluster && !backed && !raw_external => {
                    self.publish_mapping(at, Replacement::Hole)?
                }
                WriteZeroes::AllowUnmap
                    if covers_cluster && !raw_external && header.version() == QcowVersion::V3 =>
                {
                    self.publish_mapping(at, Replacement::Zero)?
                }
                WriteZeroes::AllowUnmap | WriteZeroes::Materialize => {
                    self.write_clipped(
                        at,
                        ClusterPatch::Zero(ByteCount::from_bytes(end - cursor)),
                    )?;
                }
            }
            cursor = end;
        }
        self.track_guest_range(range)?;
        self.finish_mutation()
    }

    /// Discard clusters fully contained in the requested guest byte range.
    /// Partial clusters remain unchanged.
    pub fn discard(&mut self, range: GuestRange) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let capacity = self.capacity();
        let range = GuestRange::checked(range.start(), range.len(), capacity)?;
        let cluster = self.geometry.cluster;
        let mut at = range.start().bytes().div_ceil(cluster) * cluster;
        let end = range.start().checked_add(range.len())?.bytes();
        let next = (at + cluster).min(capacity.bytes());
        if at >= end || next > end {
            return Ok(());
        }
        let header = self.image.header();
        let backed = header.backing_name().is_some();
        if backed && header.version() == QcowVersion::V2 {
            return Err(WritableProfileFault::BackedDiscardNeedsV3.into());
        }
        let first = at;
        self.begin_mutation()?;
        while at < end {
            let next = (at + cluster).min(capacity.bytes());
            if next > end {
                break;
            }
            if header.data_file() == DataFile::Raw {
                self.write_clipped(
                    GuestOffset::from_bytes(at),
                    ClusterPatch::Zero(ByteCount::from_bytes(next - at)),
                )?;
            } else {
                let replacement = if backed {
                    Replacement::Zero
                } else {
                    Replacement::Hole
                };
                self.publish_mapping(GuestOffset::from_bytes(at), replacement)?;
            }
            at = next;
        }
        let changed = GuestRange::checked(
            GuestOffset::from_bytes(first),
            ByteCount::from_bytes(at - first),
            capacity,
        )?;
        self.track_guest_range(changed)?;
        self.finish_mutation()
    }

    /// Copy bytes within the active disk. Overlapping ranges preserve source
    /// bytes by copying in the appropriate direction.
    pub fn copy_within(
        &mut self,
        source: GuestRange,
        destination: GuestOffset,
    ) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let capacity = self.capacity();
        let source = GuestRange::checked(source.start(), source.len(), capacity)?;
        let destination = GuestRange::checked(destination, source.len(), capacity)?;
        let start = source.start().bytes();
        let dest = destination.start().bytes();
        let length = source.len().bytes();
        if length == 0 || dest == start {
            return Ok(());
        }
        let mut buffer = [0; 4096];
        let mut copied = 0;
        self.begin_mutation()?;
        while copied < length {
            let amount = (length - copied).min(buffer.len() as u64);
            let offset = if (start..start + length).contains(&dest) {
                length - copied - amount
            } else {
                copied
            };
            let buffer = &mut buffer[..amount as usize];
            self.read_for_update(GuestOffset::from_bytes(start + offset), buffer)?;
            self.write_parts(GuestOffset::from_bytes(dest + offset), buffer)?;
            copied += amount;
        }
        self.track_guest_range(destination)?;
        self.finish_mutation()
    }

    pub(super) fn write_parts(
        &mut self,
        mut cursor: GuestOffset,
        mut data: &[u8],
    ) -> Result<(), WriteError<S::Error>> {
        let cluster = self.geometry.cluster;
        while !data.is_empty() {
            let available = cluster - cursor.bytes() % cluster;
            let amount = available.min(data.len() as u64) as usize;
            let (block, rest) = data.split_at(amount);
            self.write_clipped(cursor, ClusterPatch::Write(block))?;
            cursor = cursor.checked_add(ByteCount::of(block))?;
            data = rest;
        }
        Ok(())
    }

    pub(super) fn finish_mutation(&mut self) -> Result<(), WriteError<S::Error>> {
        self.flush_payload()?;
        self.image.store.flush().map_err(WriteError::StoreFlush)?;
        self.set_bitmap_update(BitmapUpdate::Finish)?;
        self.geometry
            .set_dirty(&mut self.image.store, MutationStatus::Ready)?;
        self.status = MutationStatus::Ready;
        Ok(())
    }
}
