use super::super::CompressionKind;
use super::refcount::RefcountGeometry;
use super::{
    COPIED, ClusterBits, Layout, OFFSET_MASK, RefcountMode, RefcountWidth, WriteError, ZERO_BUFFER,
    write_at, zero_at,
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
        refcount_mode: RefcountMode,
        compression: CompressionKind,
    },
}

/// QCOW2 capacity and on-disk format options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CreateOptions {
    capacity: GuestCapacity,
    format: CreationFormat,
}

impl CreateOptions {
    /// QEMU's ordinary v3 defaults with eager refcounts.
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
                refcount_mode: RefcountMode::Eager,
                compression,
            },
        }
    }

    /// Set the lazy-refcounts feature flag for QEMU and other readers.
    /// Rusty Box durably records refcount changes in either mode.
    pub const fn with_refcount_mode(mut self, mode: RefcountMode) -> Result<Self, CreationFault> {
        match &mut self.format {
            CreationFormat::V2(_) => {
                if matches!(mode, RefcountMode::Lazy) {
                    return Err(CreationFault::LazyNeedsVersion3);
                }
            }
            CreationFormat::V3 { refcount_mode, .. } => *refcount_mode = mode,
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preallocation {
    /// Leave guest clusters unmapped.
    Sparse,
    /// Preallocate guest cluster mappings and leave payload storage sparse.
    Metadata,
    /// Map guest clusters and reserve their physical storage in the backend.
    Fallocate,
    /// Preallocate guest cluster mappings and explicitly write payload zeros.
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
    let plan = InitialGeometry::new(options, preallocation, false)?;
    Ok(plan.measure(preallocation))
}

pub fn measure_backed(
    options: CreateOptions,
    backing: BackingFile<'_>,
    preallocation: Preallocation,
) -> Result<CreationMeasure, CreationFault> {
    validate_backing_preallocation(options, preallocation)?;
    HeaderExtensions::new(options, Some(backing), None)?;
    measure(options, preallocation)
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
    #[error("lazy refcounts require QCOW2 version 3")]
    LazyNeedsVersion3,
    #[error("the external data filename must be nonempty and contain no NUL")]
    ExternalDataName,
    #[error("external data files require QCOW2 version 3")]
    ExternalDataVersion,
    #[error("a raw external data file cannot be combined with a backing file")]
    ExternalRawBacking,
    #[error("a backing file and preallocation require extended L2 entries")]
    BackingPreallocation,
    #[error("keeping an external data file requires raw mode or metadata preallocation")]
    ExternalDataUnmapped,
    #[error("keeping an external data file is incompatible with fallocate or full preallocation")]
    ExternalDataOverwrite,
    #[error("creating an external data file needs an empty store, found {length:?}")]
    ExternalDataNotEmpty { length: FileLength },
    #[error("the external data and backing extensions exceed the header cluster")]
    ExternalHeaderSpace {
        required: ByteCount,
        cluster: ByteCount,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackingFormat {
    Raw,
    Qcow2,
    /// Omit the format extension and let the reader detect the backing format.
    Detect,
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

    fn encoded_format(self) -> Option<&'static [u8]> {
        match self.format {
            BackingFormat::Raw => Some(b"raw"),
            BackingFormat::Qcow2 => Some(b"qcow2"),
            BackingFormat::Detect => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalDataMode {
    Ordinary,
    Raw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalDataPolicy {
    /// Require an empty data store.
    CreateNew,
    /// Preserve existing bytes and extend the store if necessary.
    Keep,
    /// Keep the data and clear the padding immediately after the guest's end,
    /// as QEMU does. Later bytes in an oversized file remain intact.
    KeepAndZeroPadding,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExternalDataOptions<'a> {
    name: &'a [u8],
    mode: ExternalDataMode,
    policy: ExternalDataPolicy,
    backing: Option<BackingFile<'a>>,
}

impl<'a> ExternalDataOptions<'a> {
    /// Record the supplied filename verbatim. Readers determine how to resolve
    /// a relative filename.
    pub fn new(
        name: &'a [u8],
        mode: ExternalDataMode,
        policy: ExternalDataPolicy,
    ) -> Result<Self, CreationFault> {
        if name.is_empty() || name.contains(&0) {
            return Err(CreationFault::ExternalDataName);
        }
        Ok(Self {
            name,
            mode,
            policy,
            backing: None,
        })
    }

    pub const fn with_backing(mut self, backing: BackingFile<'a>) -> Self {
        self.backing = Some(backing);
        self
    }

    pub const fn name(self) -> &'a [u8] {
        self.name
    }

    pub const fn policy(self) -> ExternalDataPolicy {
        self.policy
    }

    #[cfg(feature = "std")]
    pub(crate) fn backing_reference(self) -> Option<(&'a [u8], BackingFormat)> {
        self.backing.map(|file| (file.name, file.format))
    }

    #[cfg(feature = "std")]
    pub(crate) fn with_name<'b>(
        self,
        name: &'b [u8],
    ) -> Result<ExternalDataOptions<'b>, CreationFault>
    where
        'a: 'b,
    {
        let mut options = ExternalDataOptions::new(name, self.mode, self.policy)?;
        options.backing = self.backing;
        Ok(options)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExternalCreationMeasure {
    metadata: CreationMeasure,
    data: CreationMeasure,
}

impl ExternalCreationMeasure {
    pub const fn metadata(self) -> CreationMeasure {
        self.metadata
    }

    /// The minimum data-file length. A kept data file may already be longer.
    pub const fn data(self) -> CreationMeasure {
        self.data
    }
}

pub fn measure_external(
    options: CreateOptions,
    external: ExternalDataOptions<'_>,
    preallocation: Preallocation,
) -> Result<ExternalCreationMeasure, CreationFault> {
    let initial = ExternalGeometry::new(options, external, preallocation)?;
    Ok(initial.measure())
}

struct ExternalGeometry<'a> {
    image: InitialGeometry,
    extensions: HeaderExtensions<'a>,
    preallocation: Preallocation,
    data_length: FileLength,
    zero_from: u64,
}

impl<'a> ExternalGeometry<'a> {
    fn new(
        options: CreateOptions,
        external: ExternalDataOptions<'a>,
        preallocation: Preallocation,
    ) -> Result<Self, CreationFault> {
        if matches!(options.format, CreationFormat::V2(_)) {
            return Err(CreationFault::ExternalDataVersion);
        }
        let raw = external.mode == ExternalDataMode::Raw;
        if raw && external.backing.is_some() {
            return Err(CreationFault::ExternalRawBacking);
        }
        if external.backing.is_some() {
            validate_backing_preallocation(options, preallocation)?;
        }
        let preallocation = if raw && preallocation == Preallocation::Sparse {
            Preallocation::Metadata
        } else {
            preallocation
        };
        if external.policy != ExternalDataPolicy::CreateNew {
            match preallocation {
                Preallocation::Sparse => return Err(CreationFault::ExternalDataUnmapped),
                Preallocation::Fallocate | Preallocation::Full => {
                    return Err(CreationFault::ExternalDataOverwrite);
                }
                Preallocation::Metadata => {}
            }
        }
        let capacity = options.capacity.bytes();
        if capacity > (OFFSET_MASK | 511) + 1 {
            return Err(CreationFault::FileTooLarge {
                capacity: options.capacity,
            });
        }
        let image = InitialGeometry::new(options, preallocation, true)?;
        let extensions = HeaderExtensions::new(options, external.backing, Some(external))?;
        let length = if preallocation == Preallocation::Sparse {
            capacity
        } else {
            let alignment = if matches!(options.layout(), Layout::Extended(_)) {
                image.cluster_size / 32
            } else {
                image.cluster_size
            };
            capacity.div_ceil(alignment) * alignment
        };
        let zero_from = if preallocation == Preallocation::Full {
            0
        } else if external.policy == ExternalDataPolicy::KeepAndZeroPadding {
            capacity
        } else {
            length
        };
        Ok(Self {
            image,
            extensions,
            preallocation,
            data_length: FileLength::from_bytes(length),
            zero_from,
        })
    }

    fn measure(&self) -> ExternalCreationMeasure {
        ExternalCreationMeasure {
            metadata: self.image.measure(self.preallocation),
            data: CreationMeasure {
                file_length: self.data_length,
                initialized: ByteCount::from_bytes(self.data_length.bytes() - self.zero_from),
            },
        }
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
    external: bool,
    l2_tables: u64,
    refcounts: RefcountGeometry,
}

impl InitialGeometry {
    fn new(
        options: CreateOptions,
        preallocation: Preallocation,
        external: bool,
    ) -> Result<Self, CreationFault> {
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
            let reachable_clusters = if external {
                metadata_clusters
            } else {
                metadata_clusters + data_clusters
            };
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
                    external,
                    l2_tables,
                    refcounts,
                });
            }

            block_count = blocks_needed;
            table_clusters = tables_needed;
        }
    }

    fn reachable_clusters(&self) -> u64 {
        self.metadata_clusters + if self.external { 0 } else { self.data_clusters }
    }

    fn measure(&self, preallocation: Preallocation) -> CreationMeasure {
        let metadata_bytes = self.metadata_clusters * self.cluster_size;
        let file_bytes = self.reachable_clusters() * self.cluster_size;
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
        let payload = if self.external { 0 } else { payload };
        let stride = layout.l2_entry_size().bytes() as usize;
        let coverage = cluster / stride as u64;
        let mut mapped_clusters = 0;
        // Extended L2 preallocates the host cluster and leaves both
        // subcluster bitmaps clear.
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
                    mapped_clusters += 1;
                }
                write_at(store, l2 + written * stride as u64, bytes)?;
                written += count;
            }
        }
        Ok(())
    }

    fn header(&self, options: CreateOptions, extensions: &HeaderExtensions<'_>) -> [u8; 112] {
        let mut header = [0; 112];
        header[..4].copy_from_slice(b"QFI\xfb");
        let version = match options.format {
            CreationFormat::V2(_) => 2u32,
            CreationFormat::V3 { .. } => 3,
        };
        header[4..8].copy_from_slice(&version.to_be_bytes());
        if let Some(backing) = extensions.backing {
            header[8..16].copy_from_slice(&extensions.backing_offset.to_be_bytes());
            header[16..20].copy_from_slice(&(backing.name.len() as u32).to_be_bytes());
        }
        header[20..24].copy_from_slice(&self.cluster_size.trailing_zeros().to_be_bytes());
        header[24..32].copy_from_slice(&options.capacity.bytes().to_be_bytes());
        header[36..40].copy_from_slice(&self.l1_entries.to_be_bytes());
        header[40..48].copy_from_slice(&self.l1_offset.to_be_bytes());
        header[48..56].copy_from_slice(&self.cluster_size.to_be_bytes());
        header[56..60].copy_from_slice(&self.table_clusters.to_be_bytes());
        if let CreationFormat::V3 {
            layout,
            refcounts,
            refcount_mode,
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
            let external = if self.external { 1 << 2 } else { 0 };
            header[72..80].copy_from_slice(&(extended | compression | external).to_be_bytes());
            if refcount_mode == RefcountMode::Lazy {
                header[80..88].copy_from_slice(&1u64.to_be_bytes());
            }
            if extensions
                .external
                .is_some_and(|file| file.mode == ExternalDataMode::Raw)
            {
                header[88..96].copy_from_slice(&2u64.to_be_bytes());
            }
            header[96..100].copy_from_slice(&super::refcount::order(refcounts).to_be_bytes());
            header[100..104].copy_from_slice(&112u32.to_be_bytes());
        }
        header
    }

    fn initialize<S: WriteStore>(
        &self,
        store: &mut S,
        options: CreateOptions,
        preallocation: Preallocation,
        extensions: &HeaderExtensions<'_>,
    ) -> Result<(), WriteError<S::Error>> {
        let measured = self.measure(preallocation);
        let length = measured.file_length();
        if preallocation == Preallocation::Fallocate && !self.external {
            store
                .reserve(length)
                .map_err(|source| WriteError::StoreReserve { length, source })?;
        } else {
            store
                .resize(length)
                .map_err(|source| WriteError::StoreResize { length, source })?;
        }
        zero_at(store, 0, measured.initialized().bytes())?;

        let mut remaining = self.reachable_clusters();
        for block_index in 0..self.block_count {
            let block = self.block_start + block_index * self.cluster_size;
            let table_entry = self.cluster_size + block_index * 8;
            write_at(store, table_entry, &block.to_be_bytes())?;
            let count = remaining.min(self.refcounts.entries());
            self.refcounts
                .initialize(store, FileOffset::from_bytes(block), count)?;
            remaining -= count;
        }

        self.write_mappings(store, options.layout())?;
        extensions.write(store)?;

        // Only the header makes the image discoverable. Initialize and sync
        // metadata and its extensions before publishing the header.
        store.flush().map_err(WriteError::StoreFlush)?;
        let end = extensions.start as usize;
        write_at(store, 0, &self.header(options, extensions)[..end])?;
        store.flush().map_err(WriteError::StoreFlush)
    }
}

struct HeaderExtensions<'a> {
    backing: Option<BackingFile<'a>>,
    external: Option<ExternalDataOptions<'a>>,
    start: u64,
    backing_offset: u64,
}

impl<'a> HeaderExtensions<'a> {
    fn new(
        options: CreateOptions,
        backing: Option<BackingFile<'a>>,
        external: Option<ExternalDataOptions<'a>>,
    ) -> Result<Self, CreationFault> {
        let start = match options.format {
            CreationFormat::V2(_) => 72,
            CreationFormat::V3 { .. } => 112,
        };
        let external_bytes =
            external.map_or(0, |file| 8 + (file.name.len() as u64).next_multiple_of(8));
        let format_bytes = if backing.and_then(BackingFile::encoded_format).is_some() {
            16
        } else {
            0
        };
        let backing_offset = start + 8 + external_bytes + format_bytes;
        let required = backing_offset + backing.map_or(0, |file| file.name.len() as u64);
        let cluster = options.layout().cluster_size().bytes();
        if required > cluster {
            let required = ByteCount::from_bytes(required);
            let cluster = ByteCount::from_bytes(cluster);
            return Err(if external.is_some() {
                CreationFault::ExternalHeaderSpace { required, cluster }
            } else {
                CreationFault::BackingHeaderSpace { required, cluster }
            });
        }
        Ok(Self {
            backing,
            external,
            start,
            backing_offset,
        })
    }

    fn write<S: WriteStore>(&self, store: &mut S) -> Result<(), WriteError<S::Error>> {
        let mut at = self.start;
        if let Some(format) = self.backing.and_then(BackingFile::encoded_format) {
            Self::write_extension(store, at, 0xE279_2ACA, format)?;
            at += 16;
        }
        if let Some(file) = self.external {
            Self::write_extension(store, at, 0x4441_5441, file.name)?;
        }
        // Zero-initialization supplied extension padding and the terminator.
        if let Some(backing) = self.backing {
            write_at(store, self.backing_offset, backing.name)?;
        }
        Ok(())
    }

    fn write_extension<S: WriteStore>(
        store: &mut S,
        at: u64,
        magic: u32,
        data: &[u8],
    ) -> Result<(), WriteError<S::Error>> {
        let mut header = [0; 8];
        header[..4].copy_from_slice(&magic.to_be_bytes());
        header[4..].copy_from_slice(&(data.len() as u32).to_be_bytes());
        write_at(store, at, &header)?;
        write_at(store, at + 8, data)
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
    create_backed_preallocated(store, options, backing, Preallocation::Sparse)
}

/// Initialize an empty overlay with an explicit allocation layout. Extended
/// L2 metadata lets a preallocated cluster still read from the backing file.
pub fn create_backed_preallocated<S: WriteStore>(
    mut store: S,
    options: CreateOptions,
    backing: BackingFile<'_>,
    preallocation: Preallocation,
) -> Result<S, WriteError<S::Error>> {
    validate_backing_preallocation(options, preallocation)?;
    let extensions = HeaderExtensions::new(options, Some(backing), None)?;
    ensure_empty(&store)?;
    let initial = InitialGeometry::new(options, preallocation, false)?;
    initial.initialize(&mut store, options, preallocation, &extensions)?;
    Ok(store)
}

fn validate_backing_preallocation(
    options: CreateOptions,
    preallocation: Preallocation,
) -> Result<(), CreationFault> {
    if preallocation != Preallocation::Sparse && !matches!(options.layout(), Layout::Extended(_)) {
        return Err(CreationFault::BackingPreallocation);
    }
    Ok(())
}

/// Initialize a new image and its selected logical allocation layout.
/// Choose `Metadata` for mapped zero ranges backed by sparse file extension,
/// or `Full` to explicitly write the complete payload.
pub fn create_preallocated<S: WriteStore>(
    mut store: S,
    options: CreateOptions,
    preallocation: Preallocation,
) -> Result<S, WriteError<S::Error>> {
    ensure_empty(&store)?;
    let initial = InitialGeometry::new(options, preallocation, false)?;
    let extensions = HeaderExtensions::new(options, None, None)?;
    initial.initialize(&mut store, options, preallocation, &extensions)?;
    Ok(store)
}

fn ensure_empty<S: WriteStore>(store: &S) -> Result<(), WriteError<S::Error>> {
    let length = store.length().map_err(WriteError::StoreLength)?;
    if length.bytes() != 0 {
        return Err(CreationFault::StoreNotEmpty { length }.into());
    }
    Ok(())
}

/// The metadata and data stores returned after external image creation.
pub struct ExternalStores<S, D> {
    pub metadata: S,
    pub data: D,
}

/// Initialize an empty QCOW2 metadata store and a separately owned data store.
/// The caller must exclusively own both stores and ensure they refer to
/// distinct storage. The data store is synced before publishing the image
/// header. Failure can leave a newly created store partially initialized.
///
/// With extended L2 entries, QEMU leaves preallocated subclusters logically
/// unallocated. This also applies to kept data in raw mode: the raw bytes are
/// preserved while the QCOW2 view reads those subclusters as unallocated.
pub fn create_external<S: WriteStore, D: WriteStore<Error = S::Error>>(
    mut store: S,
    mut data: D,
    options: CreateOptions,
    external: ExternalDataOptions<'_>,
    preallocation: Preallocation,
) -> Result<ExternalStores<S, D>, WriteError<S::Error>> {
    let initial = ExternalGeometry::new(options, external, preallocation)?;
    ensure_empty(&store)?;
    let existing = data.length().map_err(WriteError::DataFileLength)?;
    if external.policy == ExternalDataPolicy::CreateNew && existing.bytes() != 0 {
        return Err(CreationFault::ExternalDataNotEmpty { length: existing }.into());
    }
    let length = initial.data_length;
    if length > existing {
        if initial.preallocation == Preallocation::Fallocate {
            data.reserve(length)
                .map_err(|source| WriteError::DataFileReserve { length, source })?;
        } else {
            data.resize(length)
                .map_err(|source| WriteError::DataFileResize { length, source })?;
        }
    }
    let mut at = initial.zero_from;
    while at < length.bytes() {
        let amount = (length.bytes() - at).min(ZERO_BUFFER.len() as u64) as usize;
        let offset = FileOffset::from_bytes(at);
        data.write_all_at(offset, &ZERO_BUFFER[..amount])
            .map_err(|source| WriteError::DataFileWrite { offset, source })?;
        at += amount as u64;
    }
    data.flush().map_err(WriteError::DataFileFlush)?;
    initial.image.initialize(
        &mut store,
        options,
        initial.preallocation,
        &initial.extensions,
    )?;
    Ok(ExternalStores {
        metadata: store,
        data,
    })
}
