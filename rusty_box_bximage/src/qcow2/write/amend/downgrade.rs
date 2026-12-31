use core::convert::Infallible;

use super::super::super::header::ExtensionCursor;
use super::super::super::snapshot::DirectoryCursor;
use super::super::super::{
    CompressionDecoder, CompressionKind, DataFile, ExtensionKind, Header, Layout, QcowVersion,
    RefcountWidth, Table,
};
use super::super::bitmap::{BitmapDirectory, BitmapPage};
use super::super::geometry::DirtyBit;
use super::super::snapshots::refresh_copied_flags;
use super::super::{
    COMPRESSED, COPIED, OFFSET_MASK, ReferenceCount, WritableAuxiliary, WritableImage, WriteError,
    WriteMappingFault, ZERO, read_at, read_word, write_at, zero_at,
};
use super::AmendFault;
use crate::disk::ByteCount;
use crate::storage::{FileLength, FileOffset, ReadStore, WriteStore};

const V2_HEADER_BYTES: usize = 72;
const EXTENSION_DESCRIPTOR_BYTES: usize = 8;

impl<S: WriteStore, C: CompressionDecoder, A: WritableAuxiliary<S::Error>> WritableImage<S, C, A> {
    /// Downgrade a compatible v3 image to v2, keeping active disk bytes and
    /// internal snapshots. Backed zero mappings become allocated zeros. V2
    /// cannot keep persistent dirty bitmaps, so downgrading discards them.
    ///
    /// Supply at least one cluster of scratch for the header. An image already
    /// at v2 needs no scratch. Keep a recoverable copy before changing versions
    /// in place. Failure during the final header write can tear the first cluster.
    pub fn downgrade_to_v2(&mut self, scratch: &mut [u8]) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let header = self.image.header();
        if header.version() == QcowVersion::V2 {
            return Ok(());
        }
        if header.data_file() != DataFile::Embedded {
            return Err(AmendFault::DowngradeExternalData.into());
        }
        if matches!(header.layout(), Layout::Extended(_)) {
            return Err(AmendFault::DowngradeExtendedL2.into());
        }
        if header.refcount_width() != RefcountWidth::Sixteen {
            return Err(AmendFault::RefcountWidthNeedsVersion3 {
                requested: header.refcount_width(),
            }
            .into());
        }
        let supplied = ByteCount::of(scratch);
        let cluster = self.geometry.cluster;
        let rewritten =
            scratch
                .get_mut(..cluster as usize)
                .ok_or(AmendFault::VersionWorkspace {
                    required: ByteCount::from_bytes(cluster),
                    supplied,
                })?;
        let length = self.image.store.length().map_err(WriteError::StoreLength)?;
        let mut snapshots = DirectoryCursor::new(header);
        while let Some(entry) = snapshots
            .next::<S, Infallible>(&mut self.image.store, length)
            .map_err(WriteError::ImageRead)?
        {
            if entry.capacity() != header.capacity()
                || entry.vm_state_length().bytes() > u64::from(u32::MAX)
            {
                return Err(AmendFault::DowngradeSnapshot {
                    snapshot: entry.index(),
                    capacity: entry.capacity(),
                    vm_state: entry.vm_state_length(),
                }
                .into());
            }
        }
        if header.compression() == CompressionKind::Zstandard {
            self.visit_downgrade_mappings(header, length, |_, _, entry, word| {
                if word & COMPRESSED != 0 {
                    return Err(AmendFault::DowngradeZstandard {
                        entry: FileOffset::from_bytes(entry),
                    }
                    .into());
                }
                Ok(())
            })?;
        }
        repack_header(
            &mut self.image.store,
            header,
            length,
            QcowVersion::V2,
            rewritten,
        )?;
        let bitmaps = BitmapDirectory::load(&mut self.image.store, header, length)?;

        self.begin_mutation()?;
        let backed = header.backing_name().is_some();
        self.visit_downgrade_mappings(header, length, |image, l2, entry, word| {
            if word & COMPRESSED == 0 && word & ZERO != 0 {
                image.expand_downgrade_zero(l2, entry, word & OFFSET_MASK, backed)?;
            }
            Ok(())
        })?;
        refresh_copied_flags(&mut self.image.store, self.geometry, header.active_l1())?;

        // Keep the 32-bit size that v2 readers use consistent with the saved
        // 64-bit size. The extension, IDs and snapshot root remain in place.
        let mut snapshots = DirectoryCursor::new(header);
        while let Some(entry) = snapshots
            .next::<S, Infallible>(&mut self.image.store, length)
            .map_err(WriteError::ImageRead)?
        {
            let at = entry.span.offset().bytes() + 32;
            let state = (entry.vm_state_length().bytes() as u32).to_be_bytes();
            let mut original = [0; 4];
            read_at(&mut self.image.store, at, &mut original)?;
            if original != state {
                write_at(&mut self.image.store, at, &state)?;
            }
        }

        if let Some(bitmaps) = bitmaps {
            // Unpublish bitmap metadata while v3's dirty bit can still flag
            // leaked references. Once the v2 header is visible, all counts
            // must already account for the surviving structures only.
            repack_header(
                &mut self.image.store,
                header,
                length,
                QcowVersion::V3,
                rewritten,
            )?;
            rewritten[88..96].fill(0);
            self.publish_downgrade_header(rewritten)?;
            self.retire_downgrade_bitmaps(header, bitmaps, length)?;
            self.refresh_header()?;
        }
        let current_header = self.image.header();
        repack_header(
            &mut self.image.store,
            current_header,
            length,
            QcowVersion::V2,
            rewritten,
        )?;
        rewritten[4..8].copy_from_slice(&2u32.to_be_bytes());
        self.publish_downgrade_header(rewritten)?;
        self.geometry.dirty_bit = DirtyBit::Unavailable;
        self.complete_snapshot_mutation()
    }

    fn publish_downgrade_header(&mut self, header: &[u8]) -> Result<(), WriteError<S::Error>> {
        self.image.store.flush().map_err(WriteError::StoreFlush)?;
        write_at(&mut self.image.store, 0, header)?;
        self.image.store.flush().map_err(WriteError::StoreFlush)
    }

    fn visit_downgrade_mappings(
        &mut self,
        header: Header,
        length: FileLength,
        mut visit: impl FnMut(&mut Self, FileOffset, u64, u64) -> Result<(), WriteError<S::Error>>,
    ) -> Result<(), WriteError<S::Error>> {
        self.visit_downgrade_root(header.active_l1(), &mut visit)?;
        let mut snapshots = DirectoryCursor::new(header);
        while let Some(entry) = snapshots
            .next::<S, Infallible>(&mut self.image.store, length)
            .map_err(WriteError::ImageRead)?
        {
            self.visit_downgrade_root(entry.table, &mut visit)?;
        }
        Ok(())
    }

    fn visit_downgrade_root(
        &mut self,
        l1: Table,
        visit: &mut impl FnMut(&mut Self, FileOffset, u64, u64) -> Result<(), WriteError<S::Error>>,
    ) -> Result<(), WriteError<S::Error>> {
        let mut buffer = [0; 4096];
        for index in 0..u64::from(l1.entries().get()) {
            let at = l1.offset().bytes() + index * 8;
            let l2 = read_word(&mut self.image.store, at)? & OFFSET_MASK;
            if l2 == 0 {
                continue;
            }
            // Shared L2s are visited through each root. The first visit
            // removes the zero flags; later visits see the same new mappings.
            let cluster = self.geometry.cluster;
            for block in (0..cluster).step_by(buffer.len()) {
                let count = (cluster - block).min(buffer.len() as u64) as usize;
                let base = l2 + block;
                read_at(&mut self.image.store, base, &mut buffer[..count])?;
                for (index, word) in buffer[..count].as_chunks::<8>().0.iter().enumerate() {
                    let word = u64::from_be_bytes(*word);
                    visit(
                        self,
                        FileOffset::from_bytes(l2),
                        base + index as u64 * 8,
                        word,
                    )?;
                }
            }
        }
        Ok(())
    }

    fn expand_downgrade_zero(
        &mut self,
        l2: FileOffset,
        entry: u64,
        original: u64,
        backed: bool,
    ) -> Result<(), WriteError<S::Error>> {
        if original == 0 && !backed {
            return write_at(&mut self.image.store, entry, &0u64.to_be_bytes());
        }
        let geometry = self.geometry;
        let references = geometry.read_refcount(&mut self.image.store, l2)?;
        let old = FileOffset::from_bytes(original);
        let remaining = if original == 0 {
            0
        } else {
            let actual = geometry.read_refcount(&mut self.image.store, old)?;
            actual
                .0
                .checked_sub(references.0)
                .ok_or(WriteMappingFault::RefcountMismatch {
                    offset: old,
                    expected: references,
                    actual,
                })?
        };
        let offset = if original != 0 && remaining == 0 {
            let end = FileLength::from_bytes(original + geometry.cluster);
            let store = &mut self.image.store;
            if store.length().map_err(WriteError::StoreLength)? < end {
                store
                    .resize(end)
                    .map_err(|source| WriteError::StoreResize {
                        length: end,
                        source,
                    })?;
            }
            zero_at(store, original, geometry.cluster)?;
            old
        } else {
            // Another L2 can expose the same allocated host cluster as data.
            // Use a separate zero cluster so its payload stays intact.
            let offset = self.claim_extent(ByteCount::from_bytes(geometry.cluster))?;
            if references.0 > 1 {
                self.geometry
                    .set_existing_refcount(&mut self.image.store, offset, references)?;
            }
            offset
        };
        let copied = if references.0 == 1 { COPIED } else { 0 };
        let store = &mut self.image.store;
        store.flush().map_err(WriteError::StoreFlush)?;
        write_at(store, entry, &(offset.bytes() | copied).to_be_bytes())?;
        if remaining != 0 {
            store.flush().map_err(WriteError::StoreFlush)?;
            self.geometry
                .set_existing_refcount(store, old, ReferenceCount(remaining))?;
        }
        Ok(())
    }

    fn retire_downgrade_bitmaps(
        &mut self,
        header: Header,
        bitmaps: BitmapDirectory,
        length: FileLength,
    ) -> Result<(), WriteError<S::Error>> {
        let mut curs = bitmaps.entries(header);
        while let Some(bitmap) = curs.next(&mut self.image.store, length)? {
            for index in 0..bitmap.table.length().bytes() / 8 {
                let at = FileOffset::from_bytes(bitmap.table.offset().bytes() + index * 8);
                let word = read_word(&mut self.image.store, at.bytes())?;
                if let BitmapPage::Data(data) =
                    BitmapPage::decode(word, at, self.geometry.cluster, length)?
                {
                    self.geometry.release(&mut self.image.store, data)?;
                }
            }
            self.retire_span(bitmap.table)?;
        }
        self.retire_span(bitmaps.span)
    }
}

fn repack_header<S: ReadStore>(
    store: &mut S,
    header: Header,
    length: FileLength,
    target: QcowVersion,
    rewritten: &mut [u8],
) -> Result<(), WriteError<S::Error>> {
    read_at(store, 0, rewritten)?;
    let area = header.extension_area();
    let mut extensions = ExtensionCursor::new(area);
    let mut at = match target {
        QcowVersion::V2 => V2_HEADER_BYTES,
        QcowVersion::V3 => area.offset().bytes() as usize,
    };
    while let Some(extension) = extensions
        .next::<S, Infallible>(store, length)
        .map_err(WriteError::ImageRead)?
    {
        if extension.kind() == ExtensionKind::Bitmaps
            || (target == QcowVersion::V2 && extension.kind() == ExtensionKind::FeatureNames)
        {
            continue;
        }
        let span = extension.payload();
        let start = span.offset().bytes() as usize - EXTENSION_DESCRIPTOR_BYTES;
        let end = (span.offset().bytes() + span.length().bytes().next_multiple_of(8)) as usize;
        rewritten.copy_within(start..end, at);
        at += end - start;
    }
    let backing_at = at + EXTENSION_DESCRIPTOR_BYTES;
    let backing = header.backing_name();
    let end = backing_at + backing.map_or(0, |span| span.length().bytes() as usize);
    if end > rewritten.len() {
        return Err(AmendFault::VersionHeaderSpace {
            required: ByteCount::from_bytes(end as u64),
            cluster: ByteCount::of(rewritten),
        }
        .into());
    }
    if let Some(span) = backing {
        let start = span.offset().bytes() as usize;
        rewritten.copy_within(start..start + span.length().bytes() as usize, backing_at);
        rewritten[8..16].copy_from_slice(&(backing_at as u64).to_be_bytes());
    }
    rewritten[at..backing_at].fill(0);
    rewritten[end..].fill(0);
    Ok(())
}
