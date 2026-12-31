use core::convert::Infallible;

use super::super::snapshot::DirectoryCursor;
use super::super::{FileSpan, Header, QcowVersion, SnapshotIndex, Table};
use super::bitmap::{BitmapDirectory, BitmapPage};
use super::compressed::PayloadClusters;
use super::geometry::{WriteGeometry, WriteLayout};
use super::{
    COMPRESSED, COPIED, OFFSET_MASK, REFCOUNT_OFFSET_MASK, ReferenceCount, WriteError,
    WriteMappingFault, ZERO, read_at,
};
use crate::storage::{FileLength, FileOffset, ReadStore};

const WINDOW_CLUSTERS: usize = 512;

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

struct Window {
    first: u64,
    limit: u64,
    cluster: u64,
    counts: [u64; WINDOW_CLUSTERS],
    owners: [Owner; WINDOW_CLUSTERS],
    active: [ActiveReference; WINDOW_CLUSTERS],
    last_root: [Option<Root>; WINDOW_CLUSTERS],
}

impl Window {
    fn record<E>(&mut self, offset: u64, claim: Claim) -> Result<(), WriteError<E>> {
        let cluster = offset / self.cluster;
        if !(self.first..self.limit).contains(&cluster) {
            return Ok(());
        }
        let index = (cluster - self.first) as usize;
        let owner = self.owners[index];
        // A payload or L2 table can be shared across snapshot roots. Exclusive
        // metadata and different roles must never overlap. A repeated edge in
        // one root requires adjusting copied flags for the other edge when it
        // becomes exclusive. This writer currently accepts sharing across roots.
        if (owner != Owner::Unclaimed
            && (owner != claim.owner || owner == Owner::ExclusiveMetadata))
            || claim
                .root
                .is_some_and(|root| self.last_root[index] == Some(root))
        {
            return Err(WriteMappingFault::AliasedCluster {
                offset: FileOffset::from_bytes(offset),
            }
            .into());
        }

        self.counts[index] += 1;
        self.owners[index] = claim.owner;
        self.last_root[index] = claim.root;
        if claim.active != ActiveReference::None {
            self.active[index] = claim.active;
        }
        Ok(())
    }

    fn reference(&self, cluster: u64, actual: ReferenceCount) -> CountedCluster {
        let index = (cluster - self.first) as usize;
        CountedCluster {
            offset: FileOffset::from_bytes(cluster * self.cluster),
            expected: ReferenceCount(self.counts[index]),
            actual,
            active: self.active[index],
        }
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
        let length = store.length().map_err(WriteError::StoreLength)?;
        let file_bytes = length.bytes();
        if file_bytes > (OFFSET_MASK | 511) + 1 {
            return Err(WriteMappingFault::StoreTooLarge { length }.into());
        }
        let bitmaps = BitmapDirectory::load(store, header, length)?;
        let clusters = file_bytes.div_ceil(self.cluster);
        let mut first = 0;
        while first < clusters {
            let limit = (first + WINDOW_CLUSTERS as u64).min(clusters);
            let mut window = Window {
                first,
                limit,
                cluster: self.cluster,
                counts: [0; WINDOW_CLUSTERS],
                owners: [Owner::Unclaimed; WINDOW_CLUSTERS],
                active: [ActiveReference::None; WINDOW_CLUSTERS],
                last_root: [None; WINDOW_CLUSTERS],
            };
            window.record(0, Claim::METADATA)?;
            self.record_range(
                &mut window,
                self.refs,
                self.ref_entries * 8,
                file_bytes,
                Claim::METADATA,
            )?;
            self.record_range(
                &mut window,
                snapshots.offset().bytes(),
                snapshots.length().bytes(),
                file_bytes,
                Claim::METADATA,
            )?;
            if let Some(bitmaps) = bitmaps {
                self.visit_bitmap_storage(store, bitmaps, header, length, &mut window)?;
            }
            self.visit_refcount_blocks(store, file_bytes, &mut window, &mut visit)?;
            self.visit_mappings(
                store,
                file_bytes,
                &mut window,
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
                    &mut window,
                    entry.table,
                    Root::Snapshot(entry.index()),
                    header.version(),
                )?;
            }

            let mut cluster = first;
            while cluster < limit {
                let slot = self.ref_slot(cluster);
                let block = self.find_ref_block(store, slot)?;
                let entries = self.ref_geometry.entries();
                let end = limit.min(cluster + entries - slot.index);
                let mut index = slot.index;
                while cluster < end {
                    let actual = match block {
                        Some(block) => ReferenceCount(self.ref_geometry.get(store, block, index)?),
                        None => ReferenceCount(0),
                    };
                    visit(store, window.reference(cluster, actual))?;
                    cluster += 1;
                    index += 1;
                }
            }
            first = limit;
        }
        Ok(())
    }

    fn visit_refcount_blocks<S, F>(
        self,
        store: &mut S,
        file_bytes: u64,
        window: &mut Window,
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
                    if window.first == 0 {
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
        window: &mut Window,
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
        window: &mut Window,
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
            visit_entries(
                store,
                l2,
                self.cluster,
                entry_bytes,
                |store, entry, word| {
                    self.verify_mapping(store, entry, word, file_bytes, window, root, version)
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
        window: &mut Window,
        root: Root,
        version: QcowVersion,
    ) -> Result<(), WriteError<S::Error>> {
        let entry_offset = FileOffset::from_bytes(entry);
        if word & COMPRESSED != 0 {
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
                    window.record(
                        offset.bytes(),
                        Claim {
                            owner: Owner::Compressed,
                            active: ActiveReference::None,
                            root: None,
                        },
                    )?;
                }
                return Ok(());
            }
        }
        let data = word & OFFSET_MASK;
        let allowed_flags = match (self.layout, version) {
            (WriteLayout::Standard, QcowVersion::V3) => COPIED | ZERO,
            (WriteLayout::Standard, QcowVersion::V2) | (WriteLayout::Extended, _) => COPIED,
        };
        if word & !(OFFSET_MASK | allowed_flags) != 0
            || (data == 0 && word & COPIED != 0)
            || data % self.cluster != 0
        {
            return Err(WriteMappingFault::Entry {
                entry: entry_offset,
            }
            .into());
        }
        if let WriteLayout::Extended = self.layout {
            let bitmaps = super::read_word(store, entry + 8)?;
            let allocated = bitmaps as u32;
            let zero = (bitmaps >> 32) as u32;
            if (data == 0 && allocated != 0) || allocated & zero != 0 {
                return Err(WriteMappingFault::Entry {
                    entry: entry_offset,
                }
                .into());
            }
        }
        if data != 0 {
            self.record_range(
                window,
                data,
                self.cluster,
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
        window: &mut Window,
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
        let first = (start / self.cluster).max(window.first);
        let limit = (start / self.cluster + length.div_ceil(self.cluster)).min(window.limit);
        for cluster in first..limit {
            window.record(cluster * self.cluster, claim)?;
        }
        Ok(())
    }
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
