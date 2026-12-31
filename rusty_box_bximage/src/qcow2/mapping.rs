use super::{
    ClusterSize, DataFile, FileSpan, Header, Layout, LogicalOffset, QcowError, QcowVersion, Table,
    wire,
};
use crate::disk::{ByteCount, GuestOffset};
use crate::storage::{FileLength, FileOffset, ReadStore};

const OFFSET: u64 = 0x00FF_FFFF_FFFF_FE00;
const COPIED: u64 = 1 << 63;
const COMPRESSED: u64 = 1 << 62;
const ZERO: u64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct L1EntryPosition(FileOffset);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct L2EntryPosition(FileOffset);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryWord(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubclusterMask(u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WithinCluster(u32);

impl WithinCluster {
    pub const fn bytes(self) -> u32 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompressedExtent {
    bytes: FileSpan,
    within: WithinCluster,
    expanded: ClusterSize,
}

impl CompressedExtent {
    pub const fn span(self) -> FileSpan {
        self.bytes
    }

    pub const fn within(self) -> WithinCluster {
        self.within
    }

    pub const fn expanded(self) -> ClusterSize {
        self.expanded
    }
}

/// Physical offsets refer to the first byte of this mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClusterMapping {
    Unallocated,
    ExplicitZero,
    AllocatedZero(FileOffset),
    Data(FileOffset),
    Compressed(CompressedExtent),
    External(FileOffset),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappedRange {
    mapping: ClusterMapping,
    len: ByteCount,
}

impl MappedRange {
    fn new(mapping: ClusterMapping, len: u64) -> Self {
        Self {
            mapping,
            len: ByteCount::from_bytes(len),
        }
    }

    pub const fn mapping(self) -> ClusterMapping {
        self.mapping
    }

    pub const fn length(self) -> ByteCount {
        self.len
    }

    pub(super) fn limit_to(&mut self, max: ByteCount) {
        self.len = self.len.min(max);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MappingFault {
    #[error("reserved bits in L1 entry {entry:?}: {word:?}")]
    ReservedL1Bits {
        entry: L1EntryPosition,
        word: EntryWord,
    },
    #[error("reserved bits in L2 entry {entry:?}: {word:?}")]
    ReservedL2Bits {
        entry: L2EntryPosition,
        word: EntryWord,
    },
    #[error("L2 entry {entry:?} allocates and zeroes subclusters {conflicting:?}")]
    ConflictingSubclusters {
        entry: L2EntryPosition,
        conflicting: SubclusterMask,
    },
    #[error("allocated subclusters at {entry:?} need a host cluster")]
    MissingHostCluster {
        entry: L2EntryPosition,
        allocated: SubclusterMask,
    },
    #[error("copied bit at {entry:?} requires an allocated cluster")]
    CopiedWithoutCluster { entry: L2EntryPosition },
    #[error("compressed L2 entry {entry:?} in external-data image")]
    ExternalCompression { entry: L2EntryPosition },
    #[error("external L2 entry {entry:?} has {actual:?} instead of the guest cluster {expected:?}")]
    ExternalOffset {
        entry: L2EntryPosition,
        expected: GuestOffset,
        actual: FileOffset,
    },
    #[error("external L2 entry {entry:?} has no copied bit")]
    ExternalWithoutCopied { entry: L2EntryPosition },
    #[error("cluster offset {offset:?} is not aligned to {alignment:?}")]
    MisalignedCluster {
        offset: FileOffset,
        alignment: ClusterSize,
    },
    #[error("mapping range {requested:?} overlaps metadata at {occupied:?}")]
    MetadataOverlap {
        requested: FileSpan,
        occupied: FileSpan,
    },
}

pub(super) struct MappingReader {
    header: Header,
    table: Table,
    snapshot_area: FileSpan,
    file_length: FileLength,
}

impl MappingReader {
    pub(super) fn new(
        header: Header,
        table: Table,
        snapshot_area: FileSpan,
        file_length: FileLength,
    ) -> Self {
        Self {
            header,
            table,
            snapshot_area,
            file_length,
        }
    }

    pub(super) fn map<S: ReadStore, A>(
        &self,
        store: &mut S,
        address: LogicalOffset,
    ) -> Result<MappedRange, QcowError<S::Error, A>> {
        let guest = address.bytes();
        let layout = self.header.layout();
        let coverage = layout.l1_coverage().bytes();
        let cluster = layout.cluster_size().bytes();
        let l1 = guest / coverage;
        let within = guest % cluster;
        let remaining = cluster - within;
        let hole = MappedRange::new(ClusterMapping::Unallocated, remaining);
        if l1 >= u64::from(self.table.entries().get()) {
            return Ok(hole);
        }

        let l1_entry = self.table.offset().bytes() + l1 * 8;
        let mut bytes = [0; 16];
        wire::read(
            store,
            self.file_length,
            FileOffset::from_bytes(l1_entry),
            &mut bytes[..8],
        )?;
        let word = wire::be_u64(&bytes, 0);
        let l2 = word & OFFSET;
        if word & !(COPIED | OFFSET) != 0 || (l2 == 0 && word != 0) {
            return Err(MappingFault::ReservedL1Bits {
                entry: L1EntryPosition(FileOffset::from_bytes(l1_entry)),
                word: EntryWord(word),
            }
            .into());
        }
        if l2 == 0 {
            return Ok(hole);
        }
        let offset = self.aligned_cluster(l2)?;
        let l2_span = FileSpan::new(offset, ByteCount::from_bytes(cluster));
        self.check_overlap(l2_span, None)?;
        let displacement = (guest % coverage) / cluster * layout.l2_entry_size().bytes();
        let entry_offset = l2 + displacement;
        let count = layout.l2_entry_size().bytes() as usize;
        wire::read(
            store,
            self.file_length,
            FileOffset::from_bytes(entry_offset),
            &mut bytes[..count],
        )?;
        let entry = L2EntryPosition(FileOffset::from_bytes(entry_offset));
        let word = wire::be_u64(&bytes, 0);
        let bitmap = match layout {
            Layout::Standard(_) => 0,
            Layout::Extended(_) => wire::be_u64(&bytes, 8),
        };

        if word & COMPRESSED != 0 {
            if self.header.data_file() != DataFile::Embedded {
                return Err(MappingFault::ExternalCompression { entry }.into());
            }
            if word & COPIED != 0 || bitmap != 0 {
                return Err(MappingFault::ReservedL2Bits {
                    entry,
                    word: EntryWord(word),
                }
                .into());
            }
            let shift = 62 - (layout.cluster_bits().get() - 8);
            let start = word & ((1 << shift) - 1);
            if start == 0 || start & !((1 << 56) - 1) != 0 {
                return Err(MappingFault::ReservedL2Bits {
                    entry,
                    word: EntryWord(word),
                }
                .into());
            }
            let sectors = ((word & (COMPRESSED - 1)) >> shift) + 1;
            let extent = FileSpan::new(
                FileOffset::from_bytes(start),
                ByteCount::from_bytes(sectors * 512 - start % 512),
            );
            self.check_overlap(extent, Some(l2_span))?;
            return Ok(MappedRange::new(
                ClusterMapping::Compressed(CompressedExtent {
                    bytes: extent,
                    within: WithinCluster(within as u32),
                    expanded: layout.cluster_size(),
                }),
                remaining,
            ));
        }

        let zero_allowed =
            matches!(layout, Layout::Standard(_)) && self.header.version() == QcowVersion::V3;
        let allowed = OFFSET | COPIED | if zero_allowed { ZERO } else { 0 };
        if word & !allowed != 0 {
            return Err(MappingFault::ReservedL2Bits {
                entry,
                word: EntryWord(word),
            }
            .into());
        }
        let cluster_offset = word & OFFSET;
        let copied = word & COPIED != 0;
        let embedded = self.header.data_file() == DataFile::Embedded;
        let assigned = cluster_offset != 0 || (!embedded && copied);

        if assigned {
            let allocation = self.aligned_cluster(cluster_offset)?;
            if embedded {
                self.check_overlap(
                    FileSpan::new(allocation, ByteCount::from_bytes(cluster)),
                    Some(l2_span),
                )?;
            } else {
                if !copied {
                    return Err(MappingFault::ExternalWithoutCopied { entry }.into());
                }
                if cluster_offset != guest - within {
                    return Err(MappingFault::ExternalOffset {
                        entry,
                        expected: GuestOffset::from_bytes(guest - within),
                        actual: allocation,
                    }
                    .into());
                }
            }
        } else if copied {
            return Err(MappingFault::CopiedWithoutCluster { entry }.into());
        }

        let payload = FileOffset::from_bytes(cluster_offset + within);
        if let Layout::Extended(_) = layout {
            return Ok(subcluster_mapping(SubclusterDescriptor {
                bitmap,
                assigned,
                embedded,
                payload,
                cluster,
                within,
                entry,
            })?);
        }
        let mapping = if word & ZERO != 0 {
            zero_mapping(assigned, payload)
        } else if assigned {
            data_mapping(embedded, payload)
        } else {
            ClusterMapping::Unallocated
        };
        Ok(MappedRange::new(mapping, remaining))
    }

    fn aligned_cluster(&self, offset: u64) -> Result<FileOffset, MappingFault> {
        let alignment = self.header.layout().cluster_size();
        let offset = FileOffset::from_bytes(offset);
        if !alignment.aligned(offset) {
            return Err(MappingFault::MisalignedCluster { offset, alignment });
        }
        Ok(offset)
    }

    fn check_overlap(&self, requested: FileSpan, l2: Option<FileSpan>) -> Result<(), MappingFault> {
        let header = self.header;
        let bitmap = header
            .bitmap_directory()
            .filter(|_| header.features().autoclear().bitmaps_consistent());
        for occupied in [
            Some(header.header_cluster()),
            Some(header.active_l1().span()),
            Some(self.table.span()),
            Some(header.refcount_table().span()),
            Some(self.snapshot_area),
            bitmap,
            header.crypto_header(),
            l2,
        ]
        .into_iter()
        .flatten()
        {
            if requested.overlaps(header.layout().round_extent(occupied)) {
                return Err(MappingFault::MetadataOverlap {
                    requested,
                    occupied,
                });
            }
        }
        Ok(())
    }
}

struct SubclusterDescriptor {
    bitmap: u64,
    assigned: bool,
    embedded: bool,
    payload: FileOffset,
    cluster: u64,
    within: u64,
    entry: L2EntryPosition,
}

fn subcluster_mapping(desc: SubclusterDescriptor) -> Result<MappedRange, MappingFault> {
    let allocation = desc.bitmap as u32;
    let zero = (desc.bitmap >> 32) as u32;
    let conflict = allocation & zero;
    if conflict != 0 {
        return Err(MappingFault::ConflictingSubclusters {
            entry: desc.entry,
            conflicting: SubclusterMask(conflict),
        });
    }
    if !desc.assigned && allocation != 0 {
        return Err(MappingFault::MissingHostCluster {
            entry: desc.entry,
            allocated: SubclusterMask(allocation),
        });
    }
    let size = desc.cluster / 32;
    let mask = 1 << (desc.within / size);
    let mapping = if (allocation & mask) != 0 {
        data_mapping(desc.embedded, desc.payload)
    } else if (zero & mask) != 0 {
        zero_mapping(desc.assigned, desc.payload)
    } else {
        ClusterMapping::Unallocated
    };
    Ok(MappedRange::new(mapping, size - desc.within % size))
}

fn data_mapping(embedded: bool, payload: FileOffset) -> ClusterMapping {
    if embedded {
        ClusterMapping::Data(payload)
    } else {
        ClusterMapping::External(payload)
    }
}

fn zero_mapping(allocated: bool, payload: FileOffset) -> ClusterMapping {
    if allocated {
        ClusterMapping::AllocatedZero(payload)
    } else {
        ClusterMapping::ExplicitZero
    }
}
