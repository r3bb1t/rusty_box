use core::convert::Infallible;
use core::ops::Range;

use super::super::snapshot::DirectoryCursor;
use super::super::{DataFile, FileSpan, Header, QcowVersion, SnapshotIndex, Table};
use super::bitmap::{BitmapDirectory, BitmapPage};
use super::compressed::PayloadClusters;
use super::geometry::{WriteGeometry, WriteLayout};
use super::{
    COMPRESSED, COPIED, OFFSET_MASK, REFCOUNT_OFFSET_MASK, ReferenceCount, WritableProfileFault,
    WriteError, WriteMappingFault, ZERO, read_at,
};
use crate::storage::{FileLength, FileOffset, ReadStore};

const WINDOW_CLUSTERS: usize = 512;

#[cfg(feature = "std")]
mod indexed;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Unclaimed,
    ExclusiveMetadata,
    L2,
    Data,
    Compressed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveReference {
    None,
    Copied,
    Shared,
}

impl ActiveReference {
    fn from_word(word: u64) -> Self {
        if word & COPIED == 0 {
            Self::Shared
        } else {
            Self::Copied
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Root {
    Active,
    Snapshot(SnapshotIndex),
}

impl Root {
    fn reference(self, word: u64) -> ActiveReference {
        match self {
            Self::Active => ActiveReference::from_word(word),
            Self::Snapshot(_) => ActiveReference::None,
        }
    }
}

#[derive(Clone, Copy)]
struct Claim {
    owner: Owner,
    active: ActiveReference,
    root: Option<Root>,
}

impl Claim {
    const METADATA: Self = Self {
        owner: Owner::ExclusiveMetadata,
        active: ActiveReference::None,
        root: None,
    };
}

#[derive(Clone, Copy)]
struct ClusterClaims {
    count: ReferenceCount,
    owner: Owner,
    active: ActiveReference,
    last_root: Option<Root>,
}

impl ClusterClaims {
    const EMPTY: Self = Self {
        count: ReferenceCount(0),
        owner: Owner::Unclaimed,
        active: ActiveReference::None,
        last_root: None,
    };

    fn record<E>(&mut self, offset: FileOffset, claim: Claim) -> Result<(), WriteError<E>> {
        // A payload or L2 table can be shared across snapshot roots. Exclusive
        // metadata and different roles must never overlap. A repeated edge in
        // one root requires adjusting copied flags for the other edge when it
        // becomes exclusive. This writer currently accepts sharing across roots.
        if (self.owner != Owner::Unclaimed
            && (self.owner != claim.owner || self.owner == Owner::ExclusiveMetadata))
            || claim.root.is_some_and(|root| self.last_root == Some(root))
        {
            return Err(WriteMappingFault::AliasedCluster { offset }.into());
        }

        self.count.0 += 1;
        self.owner = claim.owner;
        self.last_root = claim.root;
        if claim.active != ActiveReference::None {
            self.active = claim.active;
        }
        Ok(())
    }

    fn reference(self, offset: FileOffset, actual: ReferenceCount) -> CountedCluster {
        CountedCluster {
            offset,
            expected: self.count,
            actual,
            active: self.active,
        }
    }
}

trait ClaimIndex<E> {
    fn range(&self) -> Range<u64>;
    fn record(
        &mut self,
        cluster: u64,
        offset: FileOffset,
        claim: Claim,
    ) -> Result<(), WriteError<E>>;
    fn claims(&mut self, cluster: u64) -> Result<ClusterClaims, WriteError<E>>;
}

struct Window {
    range: Range<u64>,
    entries: [ClusterClaims; WINDOW_CLUSTERS],
}

impl<E> ClaimIndex<E> for Window {
    fn range(&self) -> Range<u64> {
        self.range.clone()
    }

    fn record(
        &mut self,
        cluster: u64,
        offset: FileOffset,
        claim: Claim,
    ) -> Result<(), WriteError<E>> {
        self.entries[(cluster - self.range.start) as usize].record(offset, claim)
    }

    fn claims(&mut self, cluster: u64) -> Result<ClusterClaims, WriteError<E>> {
        Ok(self.entries[(cluster - self.range.start) as usize])
    }
}

pub(super) struct CountedCluster {
    pub(super) offset: FileOffset,
    pub(super) expected: ReferenceCount,
    pub(super) actual: ReferenceCount,
    active: ActiveReference,
}

impl CountedCluster {
    pub(super) fn copied_inconsistent(&self) -> bool {
        match self.active {
            ActiveReference::Copied => self.expected.0 != 1,
            ActiveReference::Shared => self.expected.0 < 2,
            ActiveReference::None => false,
        }
    }

    pub(super) fn verify<E>(&self) -> Result<(), WriteError<E>> {
        if self.actual != self.expected {
            return Err(WriteMappingFault::RefcountMismatch {
                offset: self.offset,
                expected: self.expected,
                actual: self.actual,
            }
            .into());
        }
        if self.copied_inconsistent() {
            return Err(WriteMappingFault::CopiedFlag {
                offset: self.offset,
                count: self.actual,
            }
            .into());
        }
        Ok(())
    }
}

impl WriteGeometry {
    // Re-scan all roots in bounded windows to check ownership, exact counts,
    // and copied flags without an allocation proportional to file length.
    pub(super) fn verify<S: ReadStore>(
        self,
        store: &mut S,
        header: Header,
        snapshots: FileSpan,
    ) -> Result<(), WriteError<S::Error>> {
        self.scan_counts(store, header, snapshots, |_, reference| reference.verify())
    }

    pub(super) fn scan_counts<S, F>(
        self,
        store: &mut S,
        header: Header,
        snapshots: FileSpan,
        mut visit: F,
    ) -> Result<(), WriteError<S::Error>>
    where
        S: ReadStore,
        F: FnMut(&mut S, CountedCluster) -> Result<(), WriteError<S::Error>>,
    {
        let length = verification_length(store)?;
        let bitmaps = BitmapDirectory::load(store, header, length)?;
        let clusters = length.bytes().div_ceil(self.cluster);
        let mut first = 0;
        while first < clusters {
            let limit = (first + WINDOW_CLUSTERS as u64).min(clusters);
            let mut index = Window {
                range: first..limit,
                entries: [ClusterClaims::EMPTY; WINDOW_CLUSTERS],
            };
            self.scan_claims(
                store, header, snapshots, bitmaps, length, &mut index, &mut visit,
            )?;
            self.compare_refcounts(store, &mut index, &mut visit)?;
            first = limit;
        }
        Ok(())
    }

    fn scan_claims<S, F>(
        self,
        store: &mut S,
        header: Header,
        snapshots: FileSpan,
        bitmaps: Option<BitmapDirectory>,
        length: FileLength,
        index: &mut impl ClaimIndex<S::Error>,
        visit: &mut F,
    ) -> Result<(), WriteError<S::Error>>
    where
        S: ReadStore,
        F: FnMut(&mut S, CountedCluster) -> Result<(), WriteError<S::Error>>,
    {
        let file_bytes = length.bytes();
        self.record_range(index, 0, self.cluster, file_bytes, Claim::METADATA)?;
        self.record_range(
            index,
            self.refs,
            self.ref_entries * 8,
            file_bytes,
            Claim::METADATA,
        )?;
        self.record_range(
            index,
            snapshots.offset().bytes(),
            snapshots.length().bytes(),
            file_bytes,
            Claim::METADATA,
        )?;
        if let Some(bitmaps) = bitmaps {
            self.visit_bitmap_storage(store, bitmaps, header, length, index)?;
        }
        self.visit_refcount_blocks(store, file_bytes, index, visit)?;
        self.visit_mappings(
            store,
            file_bytes,
            index,
            header.active_l1(),
            Root::Active,
            header.version(),
        )?;

        let mut cursor = DirectoryCursor::new(header);
        while let Some(entry) = cursor
            .next::<S, Infallible>(store, length)
            .map_err(WriteError::ImageRead)?
        {
            self.visit_mappings(
                store,
                file_bytes,
                index,
                entry.table,
                Root::Snapshot(entry.index()),
                header.version(),
            )?;
        }
        Ok(())
    }

    fn compare_refcounts<S, F>(
        self,
        store: &mut S,
        index: &mut impl ClaimIndex<S::Error>,
        visit: &mut F,
    ) -> Result<(), WriteError<S::Error>>
    where
        S: ReadStore,
        F: FnMut(&mut S, CountedCluster) -> Result<(), WriteError<S::Error>>,
    {
        let range = index.range();
        let mut cluster = range.start;
        while cluster < range.end {
            let slot = self.ref_slot(cluster);
            let block = self.find_ref_block(store, slot)?;
            let end = range
                .end
                .min(cluster + self.ref_geometry.entries() - slot.index);
            let count = end - cluster;
            let mut compare = |store: &mut S, actual| {
                let offset = FileOffset::from_bytes(cluster * self.cluster);
                visit(
                    store,
                    index
                        .claims(cluster)?
                        .reference(offset, ReferenceCount(actual)),
                )?;
                cluster += 1;
                Ok(())
            };
            if let Some(block) = block {
                self.ref_geometry
                    .visit(store, block, slot.index, count, &mut compare)?;
            } else {
                for _ in 0..count {
                    compare(store, 0)?;
                }
            }
        }
        Ok(())
    }

    fn visit_refcount_blocks<S, F>(
        self,
        store: &mut S,
        file_bytes: u64,
        window: &mut impl ClaimIndex<S::Error>,
        visit: &mut F,
    ) -> Result<(), WriteError<S::Error>>
    where
        S: ReadStore,
        F: FnMut(&mut S, CountedCluster) -> Result<(), WriteError<S::Error>>,
    {
        visit_entries(
            store,
            self.refs,
            self.ref_entries * 8,
            8,
            |store, entry, offset| {
                if offset != 0 {
                    if offset & !REFCOUNT_OFFSET_MASK != 0 || offset % self.cluster != 0 {
                        return Err(WriteMappingFault::RefcountBlock {
                            entry: FileOffset::from_bytes(entry),
                        }
                        .into());
                    }
                    self.record_range(window, offset, self.cluster, file_bytes, Claim::METADATA)?;
                    if window.range().start == 0 {
                        let base = ((entry - self.refs) / 8) * self.ref_geometry.entries();
                        let mut first_outside =
                            file_bytes.div_ceil(self.cluster).saturating_sub(base);
                        let block = FileOffset::from_bytes(offset);
                        while let Some(leak) =
                            self.ref_geometry
                                .first_set_after(store, block, first_outside)?
                        {
                            visit(
                                store,
                                CountedCluster {
                                    offset: FileOffset::from_bytes(
                                        (base + leak.index) * self.cluster,
                                    ),
                                    expected: ReferenceCount(0),
                                    actual: ReferenceCount(leak.count),
                                    active: ActiveReference::None,
                                },
                            )?;
                            first_outside = leak.index + 1;
                        }
                    }
                }
                Ok(())
            },
        )
    }

    fn visit_bitmap_storage<S: ReadStore>(
        self,
        store: &mut S,
        directory: BitmapDirectory,
        header: Header,
        length: FileLength,
        window: &mut impl ClaimIndex<S::Error>,
    ) -> Result<(), WriteError<S::Error>> {
        self.record_range(
            window,
            directory.span.offset().bytes(),
            directory.span.length().bytes(),
            length.bytes(),
            Claim::METADATA,
        )?;
        let mut cursor = directory.entries(header);
        while let Some(bitmap) = cursor.next(store, length)? {
            let at = bitmap.table.offset().bytes();
            let bytes = bitmap.table.length().bytes();
            self.record_range(window, at, bytes, length.bytes(), Claim::METADATA)?;
            visit_entries(store, at, bytes, 8, |_, entry, word| {
                let page =
                    BitmapPage::decode(word, FileOffset::from_bytes(entry), self.cluster, length)?;
                if let BitmapPage::Data(at) = page {
                    self.record_range(
                        window,
                        at.bytes(),
                        self.cluster,
                        length.bytes(),
                        Claim::METADATA,
                    )?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn visit_mappings<S: ReadStore>(
        self,
        store: &mut S,
        file_bytes: u64,
        window: &mut impl ClaimIndex<S::Error>,
        table: Table,
        root: Root,
        version: QcowVersion,
    ) -> Result<(), WriteError<S::Error>> {
        let table_at = table.offset().bytes();
        let table_bytes = table.span().length().bytes();
        self.record_range(window, table_at, table_bytes, file_bytes, Claim::METADATA)?;
        visit_entries(store, table_at, table_bytes, 8, |store, entry, word| {
            if word == 0 {
                return Ok(());
            }
            let l2 = word & OFFSET_MASK;
            if l2 == 0 || word & !(OFFSET_MASK | COPIED) != 0 || l2 % self.cluster != 0 {
                return Err(WriteMappingFault::Entry {
                    entry: FileOffset::from_bytes(entry),
                }
                .into());
            }
            self.record_range(
                window,
                l2,
                self.cluster,
                file_bytes,
                Claim {
                    owner: Owner::L2,
                    active: root.reference(word),
                    root: Some(root),
                },
            )?;
            let entry_bytes = self.layout.entry_bytes();
            let first_guest_cluster = (entry - table_at) / 8 * (self.cluster / entry_bytes);
            visit_entries(
                store,
                l2,
                self.cluster,
                entry_bytes,
                |store, entry, word| {
                    let guest_cluster = first_guest_cluster + (entry - l2) / entry_bytes;
                    self.verify_mapping(
                        store,
                        entry,
                        word,
                        file_bytes,
                        window,
                        root,
                        version,
                        guest_cluster,
                    )
                },
            )
        })
    }

    fn verify_mapping<S: ReadStore>(
        self,
        store: &mut S,
        entry: u64,
        word: u64,
        file_bytes: u64,
        window: &mut impl ClaimIndex<S::Error>,
        root: Root,
        version: QcowVersion,
        guest_cluster: u64,
    ) -> Result<(), WriteError<S::Error>> {
        let entry_offset = FileOffset::from_bytes(entry);
        if word & COMPRESSED != 0 {
            if self.data_file != DataFile::Embedded {
                return Err(WriteMappingFault::Entry {
                    entry: entry_offset,
                }
                .into());
            }
            let payload = PayloadClusters::decode(word, entry_offset, self.cluster)?;
            if let PayloadClusters::Compressed(span) = payload {
                span.checked(crate::storage::FileLength::from_bytes(file_bytes))?;
                if matches!(self.layout, WriteLayout::Extended)
                    && super::read_word(store, entry + 8)? != 0
                {
                    return Err(WriteMappingFault::Entry {
                        entry: entry_offset,
                    }
                    .into());
                }
                for offset in payload.clusters(self.cluster) {
                    let cluster = offset.bytes() / self.cluster;
                    if window.range().contains(&cluster) {
                        window.record(
                            cluster,
                            offset,
                            Claim {
                                owner: Owner::Compressed,
                                active: ActiveReference::None,
                                root: None,
                            },
                        )?;
                    }
                }
                return Ok(());
            }
        }
        let data = word & OFFSET_MASK;
        let copied = word & COPIED != 0;
        let embedded = self.data_file == DataFile::Embedded;
        let allocated = data != 0 || (!embedded && copied);
        let allowed_flags = match (self.layout, version) {
            (WriteLayout::Standard, QcowVersion::V3) => COPIED | ZERO,
            (WriteLayout::Standard, QcowVersion::V2) | (WriteLayout::Extended, _) => COPIED,
        };
        if word & !(OFFSET_MASK | allowed_flags) != 0
            || (embedded && data == 0 && copied)
            || (!embedded && allocated && (!copied || data != guest_cluster * self.cluster))
            || data % self.cluster != 0
        {
            return Err(WriteMappingFault::Entry {
                entry: entry_offset,
            }
            .into());
        }
        let mapped_bytes = if let WriteLayout::Extended = self.layout {
            let bitmaps = super::read_word(store, entry + 8)?;
            let allocated = bitmaps as u32;
            let zero = (bitmaps >> 32) as u32;
            if (data == 0 && (embedded || !copied) && allocated != 0) || allocated & zero != 0 {
                return Err(WriteMappingFault::Entry {
                    entry: entry_offset,
                }
                .into());
            }
            u64::from(u32::BITS - allocated.leading_zeros()) * (self.cluster / 32)
        } else if word & ZERO == 0 {
            self.cluster
        } else {
            0
        };
        if !embedded && allocated && mapped_bytes != 0 {
            if let Some(length) = self.external_length {
                let guest = guest_cluster * self.cluster;
                let mapped = mapped_bytes.min(self.guest_capacity.bytes().saturating_sub(guest));
                let required = FileLength::from_bytes(data + mapped);
                if mapped != 0 && required > length {
                    return Err(WritableProfileFault::TruncatedExternalMapping {
                        required,
                        length,
                    }
                    .into());
                }
            }
        }
        if embedded && data != 0 {
            // Metadata preallocation may end inside the last host cluster.
            // Only mapped bytes must exist past its start. The claim still
            // covers the entire cluster for ownership and refcount checks.
            self.record_range(
                window,
                data,
                mapped_bytes.max(1),
                file_bytes,
                Claim {
                    owner: Owner::Data,
                    active: root.reference(word),
                    root: Some(root),
                },
            )?;
        }
        Ok(())
    }

    fn record_range<E>(
        self,
        window: &mut impl ClaimIndex<E>,
        start: u64,
        length: u64,
        file_bytes: u64,
        claim: Claim,
    ) -> Result<(), WriteError<E>> {
        if start
            .checked_add(length)
            .filter(|end| *end <= file_bytes)
            .is_none()
        {
            return Err(WriteMappingFault::RangeOutsideStore {
                offset: FileOffset::from_bytes(start),
            }
            .into());
        }
        let range = window.range();
        let first = (start / self.cluster).max(range.start);
        let limit = (start / self.cluster + length.div_ceil(self.cluster)).min(range.end);
        for cluster in first..limit {
            window.record(
                cluster,
                FileOffset::from_bytes(cluster * self.cluster),
                claim,
            )?;
        }
        Ok(())
    }
}

fn verification_length<S: ReadStore>(store: &S) -> Result<FileLength, WriteError<S::Error>> {
    let length = store.length().map_err(WriteError::StoreLength)?;
    if length.bytes() > (OFFSET_MASK | 511) + 1 {
        return Err(WriteMappingFault::StoreTooLarge { length }.into());
    }
    Ok(length)
}

fn visit_entries<S: ReadStore, F>(
    store: &mut S,
    mut at: u64,
    mut length: u64,
    stride: u64,
    mut visit: F,
) -> Result<(), WriteError<S::Error>>
where
    F: FnMut(&mut S, u64, u64) -> Result<(), WriteError<S::Error>>,
{
    let mut buffer = [0; 1024];
    while length > 0 {
        let count = length.min(buffer.len() as u64) as usize;
        let bytes = &mut buffer[..count];
        read_at(store, at, bytes)?;
        for entry in bytes.chunks_exact(stride as usize) {
            let mut word = [0; 8];
            word.copy_from_slice(&entry[..8]);
            visit(store, at, u64::from_be_bytes(word))?;
            at += stride;
        }
        length -= count as u64;
    }
    Ok(())
}
