//! Big-endian header layout from QEMU docs/interop/qcow2.rst.

use super::{FileSpan, QcowError, StoreFault, wire};
use crate::disk::{AddressFault, ByteCount, GuestCapacity};
use crate::storage::{FileLength, FileOffset, ReadStore};

pub(super) const MAX_SNAPSHOTS: u32 = 65_536;
pub(super) const MAX_DIRECTORY_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QcowVersion {
    V2,
    V3,
}

macro_rules! encoded {
    ($name:ident, $raw:ty) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct $name($raw);

        impl $name {
            pub const fn encoded(self) -> $raw {
                self.0
            }
        }
    };
}

encoded!(EncodedMagic, [u8; 4]);
encoded!(EncodedQcowVersion, u32);
encoded!(EncodedClusterBits, u32);
encoded!(EncodedRefcountOrder, u32);
encoded!(EncodedCompression, u8);
encoded!(EncodedEncryption, u32);
encoded!(EncodedExtension, u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClusterBits(u8);

impl ClusterBits {
    pub const DEFAULT: Self = Self(16);

    pub fn from_encoded(bits: u32) -> Result<Self, HeaderFault> {
        if (9..=21).contains(&bits) {
            Ok(Self(bits as u8))
        } else {
            Err(HeaderFault::ClusterBitsOutOfRange {
                found: EncodedClusterBits(bits),
            })
        }
    }

    pub const fn get(self) -> u8 {
        self.0
    }

    pub const fn size(self) -> ClusterSize {
        ClusterSize(1 << self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtendedClusterBits(ClusterBits);

impl ExtendedClusterBits {
    pub fn new(bits: ClusterBits) -> Result<Self, HeaderFault> {
        if bits.get() < 14 {
            Err(HeaderFault::ExtendedL2ClusterTooSmall { bits })
        } else {
            Ok(Self(bits))
        }
    }

    pub const fn cluster_bits(self) -> ClusterBits {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClusterSize(u32);

impl ClusterSize {
    pub const fn bytes(self) -> u64 {
        self.0 as u64
    }

    pub(super) const fn aligned(self, offset: FileOffset) -> bool {
        offset.bytes() & (self.bytes() - 1) == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Standard(ClusterBits),
    Extended(ExtendedClusterBits),
}

impl Layout {
    pub const fn cluster_bits(self) -> ClusterBits {
        match self {
            Self::Standard(bits) => bits,
            Self::Extended(bits) => bits.0,
        }
    }

    pub const fn cluster_size(self) -> ClusterSize {
        self.cluster_bits().size()
    }

    pub const fn l2_index_bits(self) -> u8 {
        self.cluster_bits().get() - self.l2_entry_bits()
    }

    const fn l2_entry_bits(self) -> u8 {
        match self {
            Self::Standard(_) => 3,
            Self::Extended(_) => 4,
        }
    }

    pub const fn l2_entry_size(self) -> ByteCount {
        ByteCount::from_bytes(1 << self.l2_entry_bits())
    }

    pub const fn l1_coverage(self) -> ByteCount {
        ByteCount::from_bytes(1 << (self.cluster_bits().get() + self.l2_index_bits()))
    }

    pub(super) fn round_extent(self, span: FileSpan) -> FileSpan {
        let cluster = self.cluster_size().bytes();
        FileSpan::new(
            span.offset(),
            ByteCount::from_bytes(
                span.length()
                    .bytes()
                    .div_ceil(cluster)
                    .saturating_mul(cluster),
            ),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RefcountWidth {
    One,
    Two,
    Four,
    Eight,
    Sixteen,
    ThirtyTwo,
    SixtyFour,
}

impl RefcountWidth {
    pub fn from_order(order: u32) -> Result<Self, HeaderFault> {
        match order {
            0 => Ok(Self::One),
            1 => Ok(Self::Two),
            2 => Ok(Self::Four),
            3 => Ok(Self::Eight),
            4 => Ok(Self::Sixteen),
            5 => Ok(Self::ThirtyTwo),
            6 => Ok(Self::SixtyFour),
            _ => Err(HeaderFault::RefcountOrderOutOfRange {
                found: EncodedRefcountOrder(order),
            }),
        }
    }

    pub const fn order(self) -> u8 {
        self as u8
    }

    pub const fn bits(self) -> u8 {
        1 << self.order()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressionKind {
    Deflate,
    Zstandard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encryption {
    Unencrypted,
    LegacyAes,
    Luks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataFile {
    Embedded,
    External,
    Raw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IncompatibleMask(u64);

impl IncompatibleMask {
    const COMPRESSION: u64 = 1 << 3;
    const EXTENDED: u64 = 1 << 4;
    const EXTERNAL: u64 = 1 << 2;
    const KNOWN: u64 = (1 << 5) - 1;

    pub const fn bits(self) -> u64 {
        self.0
    }

    pub const fn dirty(self) -> bool {
        self.0 & 1 != 0
    }

    pub const fn corrupt(self) -> bool {
        self.0 & 2 != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompatibleMask(u64);

impl CompatibleMask {
    pub const fn bits(self) -> u64 {
        self.0
    }

    pub const fn lazy_refcounts(self) -> bool {
        self.0 & 1 != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoclearMask(u64);

impl AutoclearMask {
    pub const fn bits(self) -> u64 {
        self.0
    }

    pub const fn bitmaps_consistent(self) -> bool {
        self.0 & 1 != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Features {
    incompatible: IncompatibleMask,
    compatible: CompatibleMask,
    autoclear: AutoclearMask,
}

impl Features {
    pub const fn incompatible(self) -> IncompatibleMask {
        self.incompatible
    }

    pub const fn compatible(self) -> CompatibleMask {
        self.compatible
    }

    pub const fn autoclear(self) -> AutoclearMask {
        self.autoclear
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableKind {
    ActiveL1,
    InactiveL1,
    Refcount,
    SnapshotDirectory,
    BitmapDirectory,
    EncryptionHeader,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableEntries(u32);

impl TableEntries {
    pub const fn get(self) -> u32 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotCount(u32);

impl SnapshotCount {
    pub const fn get(self) -> u32 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Table {
    span: FileSpan,
    entries: TableEntries,
}

impl Table {
    pub const fn offset(self) -> FileOffset {
        self.span.offset()
    }

    pub const fn span(self) -> FileSpan {
        self.span
    }

    pub const fn entries(self) -> TableEntries {
        self.entries
    }

    /// Keep the L1 entries that address guest data. QEMU places VM state
    /// after the guest's last L1 window.
    pub(super) fn guest_prefix(self, capacity: GuestCapacity, layout: Layout) -> Self {
        let entries = capacity
            .bytes()
            .div_ceil(layout.l1_coverage().bytes())
            .min(u64::from(self.entries.get()));
        Self {
            span: FileSpan::new(self.offset(), ByteCount::from_bytes(entries * 8)),
            entries: TableEntries(entries as u32),
        }
    }

    pub(super) fn l1(
        offset: FileOffset,
        entries: u32,
        kind: TableKind,
        layout: Layout,
        file_length: FileLength,
    ) -> Result<Self, HeaderFault> {
        let span = FileSpan::new(offset, ByteCount::from_bytes(u64::from(entries) * 8));
        validate_table(
            span,
            kind,
            layout,
            ByteCount::from_bytes(32 * 1024 * 1024),
            file_length,
        )?;
        Ok(Self {
            span,
            entries: TableEntries(entries),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionKind {
    BackingFormat,
    FeatureNames,
    Bitmaps,
    EncryptionHeader,
    ExternalDataName,
    Unknown(EncodedExtension),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extension {
    kind: ExtensionKind,
    payload: FileSpan,
}

impl Extension {
    pub const fn kind(self) -> ExtensionKind {
        self.kind
    }

    pub const fn payload(self) -> FileSpan {
        self.payload
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum HeaderFault {
    #[error("bad QCOW magic {found:?}")]
    BadMagic { found: EncodedMagic },
    #[error("unsupported QCOW version {found:?}")]
    UnsupportedVersion { found: EncodedQcowVersion },
    #[error("QCOW cluster bits out of range {found:?}")]
    ClusterBitsOutOfRange { found: EncodedClusterBits },
    #[error("extended L2 entries cannot use cluster bits {bits:?}")]
    ExtendedL2ClusterTooSmall { bits: ClusterBits },
    #[error("refcount order exceeds maximum {found:?}")]
    RefcountOrderOutOfRange { found: EncodedRefcountOrder },
    #[error("unknown incompatible feature bits {bits:?}")]
    UnknownIncompatibleFeatures { bits: IncompatibleMask },
    #[error("header length {found:?} is invalid for cluster size {cluster:?}")]
    HeaderLength {
        found: ByteCount,
        cluster: ClusterSize,
    },
    #[error("unrecognized compression type {found:?}")]
    UnrecognizedCompression { found: EncodedCompression },
    #[error("compression type {found:?} disagrees with incompatible features {features:?}")]
    CompressionFlagMismatch {
        found: CompressionKind,
        features: IncompatibleMask,
    },
    #[error("unrecognized encryption type {found:?}")]
    UnrecognizedEncryption { found: EncodedEncryption },
    #[error("encryption header extension disagrees with encryption mode {encryption:?}")]
    EncryptionExtensionMismatch { encryption: Encryption },
    #[error("raw external data is set without an external data file")]
    RawDataWithoutExternalFile,
    #[error("raw external data and a backing file cannot be combined")]
    BackingWithRawData,
    #[error("external data and internal snapshots cannot be combined")]
    ExternalDataWithSnapshots,
    #[error("backing file name lies outside the allowed header region: {name:?}")]
    BackingNameOutOfBounds { name: FileSpan },
    #[error("no refcount table")]
    MissingRefcountTable,
    #[error("too many snapshots {found:?}")]
    TooManySnapshots { found: SnapshotCount },
    #[error("{kind:?} at {offset:?} is not aligned to {cluster:?}")]
    TableNotAligned {
        kind: TableKind,
        offset: FileOffset,
        cluster: ClusterSize,
    },
    #[error("{kind:?} length {len:?} exceeds {max:?}")]
    TableTooLarge {
        kind: TableKind,
        len: ByteCount,
        max: ByteCount,
    },
    #[error("{kind:?} range {range:?} exceeds the file length {len:?}")]
    TableOutsideFile {
        kind: TableKind,
        range: FileSpan,
        len: FileLength,
    },
    #[error("{kind:?} range {range:?} overlaps metadata at {occupied:?}")]
    TableOverlap {
        kind: TableKind,
        range: FileSpan,
        occupied: FileSpan,
    },
    #[error("L1 table with {entries:?} cannot cover {capacity:?}")]
    L1DoesNotCoverDisk {
        entries: TableEntries,
        capacity: GuestCapacity,
    },
    #[error("extension {kind:?} payload {payload:?} exceeds the header area")]
    ExtensionOutsideHeader {
        kind: ExtensionKind,
        payload: FileSpan,
    },
    #[error("extension {kind:?} has invalid payload length {found:?}")]
    ExtensionLength {
        kind: ExtensionKind,
        found: ByteCount,
    },
    #[error("duplicate extension {kind:?}")]
    DuplicateExtension { kind: ExtensionKind },
    #[error("bitmap consistency bit is set but no bitmap extension is present")]
    BitmapExtensionMissing,
    #[error(transparent)]
    Capacity(#[from] AddressFault),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    version: QcowVersion,
    layout: Layout,
    capacity: GuestCapacity,
    features: Features,
    refcount_width: RefcountWidth,
    active_l1: Table,
    refcount_table: Table,
    snapshot_count: SnapshotCount,
    snapshots_offset: FileOffset,
    compression: CompressionKind,
    encryption: Encryption,
    data_file: DataFile,
    backing_name: Option<FileSpan>,
    backing_format: Option<FileSpan>,
    external_name: Option<FileSpan>,
    bitmap_directory: Option<FileSpan>,
    crypto_header: Option<FileSpan>,
    extension_area: FileSpan,
}

impl Header {
    pub fn read<S: ReadStore>(store: &mut S) -> Result<Self, QcowError<S::Error>> {
        let length = store
            .length()
            .map_err(|source| QcowError::Storage(StoreFault::Length { source }))?;
        Self::decode(store, length)
    }

    pub(super) fn decode<S: ReadStore, A>(
        store: &mut S,
        file_length: FileLength,
    ) -> Result<Self, QcowError<S::Error, A>> {
        let mut bytes = [0; 112];
        wire::read(store, file_length, FileOffset::ZERO, &mut bytes[..8])?;
        let magic = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if magic != *b"QFI\xfb" {
            return Err(HeaderFault::BadMagic {
                found: EncodedMagic(magic),
            }
            .into());
        }
        let version = match wire::be_u32(&bytes, 4) {
            2 => QcowVersion::V2,
            3 => QcowVersion::V3,
            value => {
                return Err(HeaderFault::UnsupportedVersion {
                    found: EncodedQcowVersion(value),
                }
                .into());
            }
        };
        let minimum = match version {
            QcowVersion::V2 => 72,
            QcowVersion::V3 => 104,
        };
        wire::read(
            store,
            file_length,
            FileOffset::from_bytes(8),
            &mut bytes[8..minimum],
        )?;
        let cluster_bits = ClusterBits::from_encoded(wire::be_u32(&bytes, 20))?;
        let cluster = cluster_bits.size();

        let features = Features {
            incompatible: IncompatibleMask(wire::be_u64(&bytes, 72)),
            compatible: CompatibleMask(wire::be_u64(&bytes, 80)),
            autoclear: AutoclearMask(wire::be_u64(&bytes, 88)),
        };
        let unknown = features.incompatible.0 & !IncompatibleMask::KNOWN;
        if unknown != 0 {
            return Err(HeaderFault::UnknownIncompatibleFeatures {
                bits: IncompatibleMask(unknown),
            }
            .into());
        }
        let layout = if features.incompatible.0 & IncompatibleMask::EXTENDED != 0 {
            Layout::Extended(ExtendedClusterBits::new(cluster_bits)?)
        } else {
            Layout::Standard(cluster_bits)
        };
        let header_length = match version {
            QcowVersion::V2 => 72,
            QcowVersion::V3 => u64::from(wire::be_u32(&bytes, 100)),
        };
        if header_length < minimum as u64
            || header_length > cluster.bytes()
            || header_length % 8 != 0
        {
            return Err(HeaderFault::HeaderLength {
                found: ByteCount::from_bytes(header_length),
                cluster,
            }
            .into());
        }
        if header_length > 104 {
            wire::read(
                store,
                file_length,
                FileOffset::from_bytes(104),
                &mut bytes[104..112],
            )?;
        }
        let compression = match bytes[104] {
            0 => CompressionKind::Deflate,
            1 => CompressionKind::Zstandard,
            value => {
                return Err(HeaderFault::UnrecognizedCompression {
                    found: EncodedCompression(value),
                }
                .into());
            }
        };
        if (features.incompatible.0 & IncompatibleMask::COMPRESSION != 0)
            != (compression != CompressionKind::Deflate)
        {
            return Err(HeaderFault::CompressionFlagMismatch {
                found: compression,
                features: features.incompatible,
            }
            .into());
        }

        let encryption = match wire::be_u32(&bytes, 32) {
            0 => Encryption::Unencrypted,
            1 => Encryption::LegacyAes,
            2 => Encryption::Luks,
            value => {
                return Err(HeaderFault::UnrecognizedEncryption {
                    found: EncodedEncryption(value),
                }
                .into());
            }
        };
        let data_file = if features.incompatible.0 & IncompatibleMask::EXTERNAL != 0 {
            if features.autoclear.0 & 2 != 0 {
                DataFile::Raw
            } else {
                DataFile::External
            }
        } else if features.autoclear.0 & 2 != 0 {
            return Err(HeaderFault::RawDataWithoutExternalFile.into());
        } else {
            DataFile::Embedded
        };
        let backing_offset = wire::be_u64(&bytes, 8);
        let backing_name = if backing_offset == 0 {
            None
        } else {
            if data_file == DataFile::Raw {
                return Err(HeaderFault::BackingWithRawData.into());
            }
            let name = FileSpan::new(
                FileOffset::from_bytes(backing_offset),
                ByteCount::from_bytes(u64::from(wire::be_u32(&bytes, 16))),
            );
            if backing_offset < header_length
                || name.length().bytes() > 1023
                || !name.fits(FileLength::from_bytes(
                    cluster.bytes().min(file_length.bytes()),
                ))
            {
                return Err(HeaderFault::BackingNameOutOfBounds { name }.into());
            }
            Some(name)
        };
        let extension_area = FileSpan::new(
            FileOffset::from_bytes(header_length),
            ByteCount::from_bytes(
                backing_name.map_or(cluster.bytes(), |span| span.offset().bytes()) - header_length,
            ),
        );
        let capacity =
            GuestCapacity::from_bytes(wire::be_u64(&bytes, 24)).map_err(HeaderFault::Capacity)?;
        let refcount_width = match version {
            QcowVersion::V2 => RefcountWidth::Sixteen,
            QcowVersion::V3 => RefcountWidth::from_order(wire::be_u32(&bytes, 96))?,
        };
        let active_l1 = Table::l1(
            FileOffset::from_bytes(wire::be_u64(&bytes, 40)),
            wire::be_u32(&bytes, 36),
            TableKind::ActiveL1,
            layout,
            file_length,
        )?;
        if capacity.bytes().div_ceil(layout.l1_coverage().bytes())
            > u64::from(active_l1.entries().get())
        {
            return Err(HeaderFault::L1DoesNotCoverDisk {
                entries: active_l1.entries(),
                capacity,
            }
            .into());
        }
        let refcount_clusters = wire::be_u32(&bytes, 56);
        if refcount_clusters == 0 {
            return Err(HeaderFault::MissingRefcountTable.into());
        }
        let refcount_span = FileSpan::new(
            FileOffset::from_bytes(wire::be_u64(&bytes, 48)),
            ByteCount::from_bytes(u64::from(refcount_clusters) * cluster.bytes()),
        );
        validate_table(
            refcount_span,
            TableKind::Refcount,
            layout,
            ByteCount::from_bytes(8 * 1024 * 1024),
            file_length,
        )?;
        let refcount_table = Table {
            span: refcount_span,
            entries: TableEntries((refcount_span.length().bytes() / 8) as u32),
        };

        let snapshot_count = SnapshotCount(wire::be_u32(&bytes, 60));
        let snapshots_offset = FileOffset::from_bytes(wire::be_u64(&bytes, 64));
        if snapshot_count.0 > MAX_SNAPSHOTS {
            return Err(HeaderFault::TooManySnapshots {
                found: snapshot_count,
            }
            .into());
        }
        if snapshot_count.0 != 0 && data_file != DataFile::Embedded {
            return Err(HeaderFault::ExternalDataWithSnapshots.into());
        }
        let snapshot_minimum = FileSpan::new(
            snapshots_offset,
            ByteCount::from_bytes(u64::from(snapshot_count.0) * 40),
        );
        validate_table(
            snapshot_minimum,
            TableKind::SnapshotDirectory,
            layout,
            ByteCount::from_bytes(MAX_DIRECTORY_BYTES),
            file_length,
        )?;

        let mut header = Self {
            version,
            layout,
            capacity,
            features,
            refcount_width,
            active_l1,
            refcount_table,
            snapshot_count,
            snapshots_offset,
            compression,
            encryption,
            data_file,
            backing_name,
            backing_format: None,
            external_name: None,
            bitmap_directory: None,
            crypto_header: None,
            extension_area,
        };
        header.read_extensions(store, file_length)?;
        header.validate_regions(snapshot_minimum)?;
        Ok(header)
    }

    fn read_extensions<S: ReadStore, A>(
        &mut self,
        store: &mut S,
        file_length: FileLength,
    ) -> Result<(), QcowError<S::Error, A>> {
        let mut cursor = ExtensionCursor::new(self.extension_area);
        let mut names = None;

        while let Some(extension) = cursor.next(store, file_length)? {
            let span = extension.payload;
            let kind = extension.kind;
            match kind {
                ExtensionKind::BackingFormat => set_once(&mut self.backing_format, span, kind)?,
                ExtensionKind::ExternalDataName => set_once(&mut self.external_name, span, kind)?,
                ExtensionKind::FeatureNames => set_once(&mut names, span, kind)?,
                ExtensionKind::Bitmaps => {
                    let mut data = [0; 24];
                    require_length(extension, data.len())?;
                    wire::read(store, file_length, span.offset(), &mut data)?;
                    let directory = FileSpan::new(
                        FileOffset::from_bytes(wire::be_u64(&data, 16)),
                        ByteCount::from_bytes(wire::be_u64(&data, 8)),
                    );
                    if self.features.autoclear().bitmaps_consistent() {
                        validate_table(
                            directory,
                            TableKind::BitmapDirectory,
                            self.layout,
                            ByteCount::from_bytes(1024 * 65_535),
                            file_length,
                        )?;
                    }
                    set_once(&mut self.bitmap_directory, directory, kind)?;
                }
                ExtensionKind::EncryptionHeader => {
                    let mut data = [0; 16];
                    require_length(extension, data.len())?;
                    wire::read(store, file_length, span.offset(), &mut data)?;
                    let crypto = FileSpan::new(
                        FileOffset::from_bytes(wire::be_u64(&data, 0)),
                        ByteCount::from_bytes(wire::be_u64(&data, 8)),
                    );
                    validate_table(
                        crypto,
                        TableKind::EncryptionHeader,
                        self.layout,
                        ByteCount::from_bytes(file_length.bytes()),
                        file_length,
                    )?;
                    set_once(&mut self.crypto_header, crypto, kind)?;
                }
                ExtensionKind::Unknown(_) => {}
            }
        }

        if self.features.autoclear().bitmaps_consistent() && self.bitmap_directory.is_none() {
            return Err(HeaderFault::BitmapExtensionMissing.into());
        }
        if (self.encryption == Encryption::Luks) != self.crypto_header.is_some() {
            return Err(HeaderFault::EncryptionExtensionMismatch {
                encryption: self.encryption,
            }
            .into());
        }
        Ok(())
    }

    pub(super) fn validate_regions(self, snapshots: FileSpan) -> Result<(), HeaderFault> {
        let mut occupied = [self.header_cluster(); 6];
        let mut count = 1;
        let bitmap = self
            .bitmap_directory
            .filter(|_| self.features.autoclear().bitmaps_consistent());
        for region in [
            Region::new(TableKind::ActiveL1, self.active_l1.span()),
            Region::new(TableKind::Refcount, self.refcount_table.span()),
            Region::new(TableKind::SnapshotDirectory, snapshots),
            bitmap.and_then(|span| Region::new(TableKind::BitmapDirectory, span)),
            self.crypto_header
                .and_then(|span| Region::new(TableKind::EncryptionHeader, span)),
        ]
        .into_iter()
        .flatten()
        {
            for other in &occupied[..count] {
                if region.span.overlaps(*other) {
                    return Err(HeaderFault::TableOverlap {
                        kind: region.kind,
                        range: region.span,
                        occupied: *other,
                    });
                }
            }
            occupied[count] = self.layout.round_extent(region.span);
            count += 1;
        }
        Ok(())
    }

    pub(super) fn header_cluster(self) -> FileSpan {
        FileSpan::new(
            FileOffset::ZERO,
            ByteCount::from_bytes(self.layout.cluster_size().bytes()),
        )
    }

    pub const fn version(self) -> QcowVersion {
        self.version
    }

    pub const fn layout(self) -> Layout {
        self.layout
    }

    pub const fn capacity(self) -> GuestCapacity {
        self.capacity
    }

    pub const fn features(self) -> Features {
        self.features
    }

    pub const fn refcount_width(self) -> RefcountWidth {
        self.refcount_width
    }

    pub const fn active_l1(self) -> Table {
        self.active_l1
    }

    pub const fn refcount_table(self) -> Table {
        self.refcount_table
    }

    pub const fn snapshot_count(self) -> SnapshotCount {
        self.snapshot_count
    }

    pub const fn snapshots_offset(self) -> FileOffset {
        self.snapshots_offset
    }

    pub const fn compression(self) -> CompressionKind {
        self.compression
    }

    pub const fn encryption(self) -> Encryption {
        self.encryption
    }

    pub const fn data_file(self) -> DataFile {
        self.data_file
    }

    pub const fn backing_name(self) -> Option<FileSpan> {
        self.backing_name
    }

    pub const fn backing_format(self) -> Option<FileSpan> {
        self.backing_format
    }

    pub const fn external_name(self) -> Option<FileSpan> {
        self.external_name
    }

    pub const fn bitmap_directory(self) -> Option<FileSpan> {
        self.bitmap_directory
    }

    pub const fn crypto_header(self) -> Option<FileSpan> {
        self.crypto_header
    }

    pub const fn extension_area(self) -> FileSpan {
        self.extension_area
    }
}

struct Region {
    kind: TableKind,
    span: FileSpan,
}

impl Region {
    fn new(kind: TableKind, span: FileSpan) -> Option<Self> {
        (span.length().bytes() != 0).then_some(Self { kind, span })
    }
}

fn require_length(extension: Extension, len: usize) -> Result<(), HeaderFault> {
    if extension.payload.length().bytes() != len as u64 {
        return Err(HeaderFault::ExtensionLength {
            kind: extension.kind,
            found: extension.payload.length(),
        });
    }
    Ok(())
}

fn set_once(
    target: &mut Option<FileSpan>,
    span: FileSpan,
    kind: ExtensionKind,
) -> Result<(), HeaderFault> {
    if target.is_some() {
        return Err(HeaderFault::DuplicateExtension { kind });
    }
    *target = Some(span);
    Ok(())
}

fn validate_table(
    span: FileSpan,
    kind: TableKind,
    layout: Layout,
    max: ByteCount,
    file_length: FileLength,
) -> Result<(), HeaderFault> {
    if !layout.cluster_size().aligned(span.offset()) {
        return Err(HeaderFault::TableNotAligned {
            kind,
            offset: span.offset(),
            cluster: layout.cluster_size(),
        });
    }
    if span.length().bytes() > max.bytes() {
        return Err(HeaderFault::TableTooLarge {
            kind,
            len: span.length(),
            max,
        });
    }
    if span.length().bytes() != 0 && !span.fits(file_length) {
        return Err(HeaderFault::TableOutsideFile {
            kind,
            range: span,
            len: file_length,
        });
    }
    Ok(())
}

pub(super) struct ExtensionCursor {
    next: u64,
    end: u64,
}

impl ExtensionCursor {
    pub(super) fn new(area: FileSpan) -> Self {
        Self {
            next: area.offset().bytes(),
            end: area.offset().bytes() + area.length().bytes(),
        }
    }

    pub(super) fn next<S: ReadStore, A>(
        &mut self,
        store: &mut S,
        file_length: FileLength,
    ) -> Result<Option<Extension>, QcowError<S::Error, A>> {
        if self.end - self.next < 8 {
            return Ok(None);
        }
        let mut descriptor = [0; 8];
        wire::read(
            store,
            file_length,
            FileOffset::from_bytes(self.next),
            &mut descriptor,
        )?;
        let kind = match wire::be_u32(&descriptor, 0) {
            0 => {
                self.next = self.end;
                return Ok(None);
            }
            0xE279_2ACA => ExtensionKind::BackingFormat,
            0x6803_F857 => ExtensionKind::FeatureNames,
            0x2385_2875 => ExtensionKind::Bitmaps,
            0x0537_BE77 => ExtensionKind::EncryptionHeader,
            0x4441_5441 => ExtensionKind::ExternalDataName,
            value => ExtensionKind::Unknown(EncodedExtension(value)),
        };
        let length = u64::from(wire::be_u32(&descriptor, 4));
        let offset = self.next + 8;
        let end = offset + length.next_multiple_of(8);
        let payload = FileSpan::new(
            FileOffset::from_bytes(offset),
            ByteCount::from_bytes(length),
        );
        if end > self.end {
            return Err(HeaderFault::ExtensionOutsideHeader { kind, payload }.into());
        }
        if !payload.fits(file_length) {
            return Err(QcowError::Storage(StoreFault::OutsideFile {
                extent: payload,
                file_length,
            }));
        }
        self.next = end;
        Ok(Some(Extension { kind, payload }))
    }
}
