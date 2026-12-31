use super::super::CompressionKind;
use super::refcount::RefcountGeometry;
use super::{
    COPIED, ClusterBits, Layout, OFFSET_MASK, RefcountWidth, WriteError, write_at, zero_at,
};
use crate::disk::{ByteCount, GuestCapacity};
use crate::storage::{FileLength, FileOffset, WriteStore};

const MAX_L1_BYTES: u64 = 32 * 1024 * 1024;
const MAX_REFCOUNT_TABLE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CreationFormat {
    V2(ClusterBits),
    V3 {
        layout: Layout,
        refcounts: RefcountWidth,
        compression: CompressionKind,
    },
}

/// Options for a sparse, standalone QCOW2 image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CreateOptions {
    capacity: GuestCapacity,
    format: CreationFormat,
}

impl CreateOptions {
    /// QEMU's ordinary v3 defaults, with sparse allocation and lazy refcounts off.
    pub fn new(capacity: GuestCapacity) -> Self {
        Self::v3(
            capacity,
            Layout::Standard(ClusterBits::DEFAULT),
            RefcountWidth::Sixteen,
        )
    }

    pub const fn capacity(self) -> GuestCapacity {
        self.capacity
    }

    pub const fn layout(self) -> Layout {
        match self.format {
            CreationFormat::V2(bits) => Layout::Standard(bits),
            CreationFormat::V3 { layout, .. } => layout,
        }
    }

    pub const fn v2(capacity: GuestCapacity, cluster_bits: ClusterBits) -> Self {
        Self {
            capacity,
            format: CreationFormat::V2(cluster_bits),
        }
    }

    pub const fn v3(capacity: GuestCapacity, layout: Layout, refcounts: RefcountWidth) -> Self {
        Self::v3_with_compression(capacity, layout, refcounts, CompressionKind::Deflate)
    }

    pub const fn v3_with_compression(
        capacity: GuestCapacity,
        layout: Layout,
        refcounts: RefcountWidth,
        compression: CompressionKind,
    ) -> Self {
        Self {
            capacity,
            format: CreationFormat::V3 {
                layout,
                refcounts,
                compression,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preallocation {
    /// Leave guest clusters unmapped.
    Sparse,
    /// Map guest clusters to zero-filled sparse storage.
    Metadata,
    /// Map guest clusters and reserve their physical storage in the backend.
    Fallocate,
    /// Map guest clusters and explicitly write all payload zeros.
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CreationMeasure {
    file_length: FileLength,
    initialized: ByteCount,
}

impl CreationMeasure {
    pub const fn file_length(self) -> FileLength {
        self.file_length
    }

    /// The span that creation explicitly initializes, independent of how a
    /// filesystem allocates sparse ranges.
    pub const fn initialized(self) -> ByteCount {
        self.initialized
    }
}

pub fn measure(
    options: CreateOptions,
    preallocation: Preallocation,
) -> Result<CreationMeasure, CreationFault> {
    let plan = InitialGeometry::new(options, preallocation)?;
    Ok(plan.measure(preallocation))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CreationFault {
    #[error("image creation needs an empty store, found {length:?}")]
    StoreNotEmpty { length: FileLength },
    #[error("capacity {capacity:?} requires an oversized L1 table")]
    OversizedL1 { capacity: GuestCapacity },
    #[error("capacity {capacity:?} needs an oversized refcount table")]
    OversizedRefcountTable { capacity: GuestCapacity },
    #[error("capacity {capacity:?} requires file offsets outside the QCOW2 mapping range")]
    FileTooLarge { capacity: GuestCapacity },
    #[error("the backing filename must contain 1 to 1023 bytes without NUL")]
    BackingName { length: ByteCount },
    #[error("the backing filename and its format extension exceed the header cluster")]
    BackingHeaderSpace {
        required: ByteCount,
        cluster: ByteCount,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackingFormat {
    Raw,
    Qcow2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackingFile<'a> {
    name: &'a [u8],
    format: BackingFormat,
}

impl<'a> BackingFile<'a> {
    pub fn new(name: &'a [u8], format: BackingFormat) -> Result<Self, CreationFault> {
        if name.is_empty() || name.len() > 1023 || name.contains(&0) {
            return Err(CreationFault::BackingName {
                length: ByteCount::of(name),
            });
        }
        Ok(Self { name, format })
    }
}

struct InitialGeometry {
    cluster_size: u64,
    l1_entries: u32,
    l1_offset: u64,
    table_clusters: u32,
    block_start: u64,
    block_count: u64,
    metadata_clusters: u64,
    data_clusters: u64,
    l2_tables: u64,
    refcounts: RefcountGeometry,
}

impl InitialGeometry {
    fn new(options: CreateOptions, preallocation: Preallocation) -> Result<Self, CreationFault> {
        let layout = options.layout();
        let width = match options.format {
            CreationFormat::V2(_) => RefcountWidth::Sixteen,
            CreationFormat::V3 { refcounts, .. } => refcounts,
        };
        let cluster_size = layout.cluster_size().bytes();
        let coverage = layout.l1_coverage().bytes();
        let l1_entries = options.capacity.bytes().div_ceil(coverage);
        if l1_entries > MAX_L1_BYTES / 8 {
            return Err(CreationFault::OversizedL1 {
                capacity: options.capacity,
            });
        }

        let data_clusters = match preallocation {
            Preallocation::Sparse => 0,
            Preallocation::Metadata | Preallocation::Fallocate | Preallocation::Full => {
                options.capacity.bytes().div_ceil(cluster_size)
            }
        };
        let l2_tables = match preallocation {
            Preallocation::Sparse => 0,
            Preallocation::Metadata | Preallocation::Fallocate | Preallocation::Full => l1_entries,
        };

        let l1_clusters = (l1_entries * 8).div_ceil(cluster_size);
        let refcounts = RefcountGeometry::new(cluster_size, width);
        let mut table_clusters = 1u64;
        let mut block_count = 1u64;

        // Reserve only enough refcount metadata to cover the initially reachable
        // clusters, including the refcount blocks and table themselves.
        loop {
            let metadata_clusters = 1 + table_clusters + block_count + l1_clusters + l2_tables;
            let reachable_clusters = metadata_clusters + data_clusters;
            if reachable_clusters > ((OFFSET_MASK | 511) + 1) / cluster_size {
                return Err(CreationFault::FileTooLarge {
                    capacity: options.capacity,
                });
            }
            let blocks_needed = reachable_clusters.div_ceil(refcounts.entries());
            let tables_needed = (blocks_needed * 8).div_ceil(cluster_size);

            if tables_needed * cluster_size > MAX_REFCOUNT_TABLE_BYTES {
                return Err(CreationFault::OversizedRefcountTable {
                    capacity: options.capacity,
                });
            }

            if table_clusters == tables_needed && block_count == blocks_needed {
                return Ok(Self {
                    cluster_size,
                    l1_entries: l1_entries as u32,
                    l1_offset: if l1_entries == 0 {
                        0
                    } else {
                        (1 + table_clusters + block_count) * cluster_size
                    },
                    table_clusters: table_clusters as u32,
                    block_start: (1 + table_clusters) * cluster_size,
                    block_count,
                    metadata_clusters,
                    data_clusters,
                    l2_tables,
                    refcounts,
                });
            }

            block_count = blocks_needed;
            table_clusters = tables_needed;
        }
    }

    fn measure(&self, preallocation: Preallocation) -> CreationMeasure {
        let metadata_bytes = self.metadata_clusters * self.cluster_size;
        let file_bytes = metadata_bytes + self.data_clusters * self.cluster_size;
        let initialized = match preallocation {
            Preallocation::Sparse | Preallocation::Metadata | Preallocation::Fallocate => {
                metadata_bytes
            }
            Preallocation::Full => file_bytes,
        };
        CreationMeasure {
            file_length: FileLength::from_bytes(file_bytes),
            initialized: ByteCount::from_bytes(initialized),
        }
    }

    fn write_mappings<S: WriteStore>(
        &self,
        store: &mut S,
        layout: Layout,
    ) -> Result<(), WriteError<S::Error>> {
        let cluster = self.cluster_size;
        let payload = self.metadata_clusters * cluster;
        let tables = payload - self.l2_tables * cluster;
        let stride = layout.l2_entry_size().bytes() as usize;
        let coverage = cluster / stride as u64;
        let mut mapped_clusters = 0;
        let mut buffer = [0; 4096];

        for index in 0..self.l2_tables {
            let l2 = tables + index * cluster;
            let l1 = self.l1_offset + index * 8;
            write_at(store, l1, &(l2 | COPIED).to_be_bytes())?;
            let limit = (self.data_clusters - mapped_clusters).min(coverage);
            let mut written = 0;

            while written < limit {
                let count = (limit - written).min((buffer.len() / stride) as u64);
                let bytes = &mut buffer[..count as usize * stride];
                for entry in bytes.chunks_exact_mut(stride) {
                    let offset = payload + mapped_clusters * cluster;
                    entry[..8].copy_from_slice(&(offset | COPIED).to_be_bytes());
                    if matches!(layout, Layout::Extended(_)) {
                        entry[8..16].copy_from_slice(&u64::from(u32::MAX).to_be_bytes());
                    }
                    mapped_clusters += 1;
                }
                write_at(store, l2 + written * stride as u64, bytes)?;
                written += count;
            }
        }
        Ok(())
    }

    fn header(&self, options: CreateOptions) -> [u8; 112] {
        let mut header = [0; 112];
        header[..4].copy_from_slice(b"QFI\xfb");
        let version = match options.format {
            CreationFormat::V2(_) => 2u32,
            CreationFormat::V3 { .. } => 3,
        };
        header[4..8].copy_from_slice(&version.to_be_bytes());
        header[20..24].copy_from_slice(&self.cluster_size.trailing_zeros().to_be_bytes());
        header[24..32].copy_from_slice(&options.capacity.bytes().to_be_bytes());
        header[36..40].copy_from_slice(&self.l1_entries.to_be_bytes());
        header[40..48].copy_from_slice(&self.l1_offset.to_be_bytes());
        header[48..56].copy_from_slice(&self.cluster_size.to_be_bytes());
        header[56..60].copy_from_slice(&self.table_clusters.to_be_bytes());
        if let CreationFormat::V3 {
            layout,
            refcounts,
            compression,
        } = options.format
        {
            let extended = if matches!(layout, Layout::Extended(_)) {
                1u64 << 4
            } else {
                0
            };
            let compression = match compression {
                CompressionKind::Deflate => 0u64,
                CompressionKind::Zstandard => {
                    header[104] = 1;
                    1 << 3
                }
            };
            header[72..80].copy_from_slice(&(extended | compression).to_be_bytes());
            header[96..100].copy_from_slice(&super::refcount::order(refcounts).to_be_bytes());
            header[100..104].copy_from_slice(&112u32.to_be_bytes());
        }
        header
    }
}

/// Create a sparse image in an empty store. The caller must exclusively own the
/// store. A failed initialization may leave a partially initialized store that
/// the caller can discard.
pub fn create<S: WriteStore>(store: S, options: CreateOptions) -> Result<S, WriteError<S::Error>> {
    create_preallocated(store, options, Preallocation::Sparse)
}

/// Create a sparse overlay in an empty store using a local or caller-resolved
/// backing filename. The referenced bytes do not need to be copied into it.
pub fn create_backed<S: WriteStore>(
    store: S,
    options: CreateOptions,
    backing: BackingFile<'_>,
) -> Result<S, WriteError<S::Error>> {
    let extension_start = match options.format {
        CreationFormat::V2(_) => 72u64,
        CreationFormat::V3 { .. } => 112,
    };
    let name_start = extension_start + 24;
    let cluster = options.layout().cluster_size().bytes();
    let required = name_start + backing.name.len() as u64;
    if required > cluster {
        return Err(CreationFault::BackingHeaderSpace {
            required: ByteCount::from_bytes(required),
            cluster: ByteCount::from_bytes(cluster),
        }
        .into());
    }
    let mut store = create(store, options)?;
    let format: &[u8] = match backing.format {
        BackingFormat::Raw => b"raw",
        BackingFormat::Qcow2 => b"qcow2",
    };
    // The aligned format payload is followed by the empty extension header.
    let mut extension = [0; 24];
    extension[..4].copy_from_slice(&0xE279_2ACAu32.to_be_bytes());
    extension[4..8].copy_from_slice(&(format.len() as u32).to_be_bytes());
    extension[8..8 + format.len()].copy_from_slice(format);
    write_at(&mut store, extension_start, &extension)?;
    write_at(&mut store, name_start, backing.name)?;
    store.flush().map_err(WriteError::StoreFlush)?;
    let mut link = [0; 12];
    link[..8].copy_from_slice(&name_start.to_be_bytes());
    link[8..].copy_from_slice(&(backing.name.len() as u32).to_be_bytes());
    write_at(&mut store, 8, &link)?;
    store.flush().map_err(WriteError::StoreFlush)?;
    Ok(store)
}

/// Initialize a new image and its selected logical allocation layout.
/// Choose `Metadata` for mapped zero ranges backed by sparse file extension,
/// or `Full` to explicitly write the complete payload.
pub fn create_preallocated<S: WriteStore>(
    mut store: S,
    options: CreateOptions,
    preallocation: Preallocation,
) -> Result<S, WriteError<S::Error>> {
    let length = store.length().map_err(WriteError::StoreLength)?;
    if length.bytes() != 0 {
        return Err(CreationFault::StoreNotEmpty { length }.into());
    }
    let initial = InitialGeometry::new(options, preallocation)?;
    let measured = initial.measure(preallocation);
    let length = measured.file_length();
    if preallocation == Preallocation::Fallocate {
        store
            .reserve(length)
            .map_err(|source| WriteError::StoreReserve { length, source })?;
    } else {
        store
            .resize(length)
            .map_err(|source| WriteError::StoreResize { length, source })?;
    }
    zero_at(&mut store, 0, measured.initialized().bytes())?;

    let mut remaining = initial.metadata_clusters + initial.data_clusters;
    for block_index in 0..initial.block_count {
        let block = initial.block_start + block_index * initial.cluster_size;
        let table_entry = initial.cluster_size + block_index * 8;
        write_at(&mut store, table_entry, &block.to_be_bytes())?;
        let count = remaining.min(initial.refcounts.entries());
        initial
            .refcounts
            .initialize(&mut store, FileOffset::from_bytes(block), count)?;
        remaining -= count;
    }

    initial.write_mappings(&mut store, options.layout())?;

    // Only the header makes the image discoverable. Initialize and sync the
    // metadata first, then publish the header and its extension terminator.
    store.flush().map_err(WriteError::StoreFlush)?;
    write_at(&mut store, 0, &initial.header(options))?;
    store.flush().map_err(WriteError::StoreFlush)?;
    Ok(store)
}
