//! Copy guest-visible bytes without knowing the source image format.
//!
//! Fresh outputs can omit all-zero regions. Copying into an existing disk
//! writes every byte, including zeros.

use crate::disk::{
    AddressFault, ByteCount, GuestCapacity, GuestOffset, GuestRange, ReadDisk, WriteDisk,
};
use crate::qcow2::ClusterSize;
use crate::qcow2::write::{self, CreateOptions, WritableImage, WriteError};
use crate::raw::{RawDisk, RawError};
use crate::storage::{FileLength, WriteStore};

const SECTOR_SIZE: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyReport {
    capacity: GuestCapacity,
    written: ByteCount,
    unmapped: ByteCount,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyRange {
    source: GuestOffset,
    destination: GuestOffset,
    length: ByteCount,
}

impl CopyRange {
    pub const fn new(source: GuestOffset, destination: GuestOffset, length: ByteCount) -> Self {
        Self {
            source,
            destination,
            length,
        }
    }

    fn whole(capacity: GuestCapacity) -> Self {
        Self::new(
            GuestOffset::ZERO,
            GuestOffset::ZERO,
            ByteCount::from_bytes(capacity.bytes()),
        )
    }
}

impl CopyReport {
    pub const fn capacity(self) -> GuestCapacity {
        self.capacity
    }

    pub const fn written(self) -> ByteCount {
        self.written
    }

    pub const fn unmapped(self) -> ByteCount {
        self.unmapped
    }
}

pub struct Converted<S> {
    store: S,
    report: CopyReport,
}

impl<S> Converted<S> {
    pub fn into_store(self) -> S {
        self.store
    }

    pub const fn report(&self) -> CopyReport {
        self.report
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CopyError<S, D> {
    #[error("source range is outside the disk")]
    SourceRange(#[source] AddressFault),
    #[error("destination range is outside the disk")]
    DestinationRange(#[source] AddressFault),
    #[error(
        "source capacity {source_capacity:?} differs from destination capacity {destination:?}"
    )]
    Capacity {
        source_capacity: GuestCapacity,
        destination: GuestCapacity,
    },
    #[error("copy buffer needs {required:?}, found {supplied:?}")]
    Workspace {
        required: ByteCount,
        supplied: ByteCount,
    },
    #[error("could not read source guest bytes at {offset:?}")]
    Read { offset: GuestOffset, source: S },
    #[error("could not write destination guest bytes at {offset:?}")]
    Write { offset: GuestOffset, source: D },
    #[error("could not sync destination disk")]
    Flush { source: D },
}

#[derive(Debug, thiserror::Error)]
pub enum QcowConversionError<S, D> {
    #[error("could not create the destination QCOW2 image")]
    Create {
        #[source]
        source: WriteError<D>,
    },
    #[error("could not open the freshly created QCOW2 image")]
    Open {
        #[source]
        source: WriteError<D>,
    },
    #[error(transparent)]
    Copy(#[from] CopyError<S, WriteError<D>>),
}

#[derive(Debug, thiserror::Error)]
pub enum RawConversionError<S, D> {
    #[error("could not determine the destination raw store length")]
    Length { source: D },
    #[error("conversion requires an empty destination store, found {length:?}")]
    StoreNotEmpty { length: FileLength },
    #[error("could not allocate the destination raw disk of {length:?}")]
    Resize { length: FileLength, source: D },
    #[error("could not open the destination raw disk")]
    Open {
        #[source]
        source: RawError<D>,
    },
    #[error(transparent)]
    Copy(#[from] CopyError<S, RawError<D>>),
}

/// Copy the complete guest address space between equally sized disks.
/// The caller provides independent source and destination storage.
pub fn copy_disk<R: ReadDisk, W: WriteDisk>(
    source: &mut R,
    destination: &mut W,
    scratch: &mut [u8],
) -> Result<CopyReport, CopyError<R::Error, W::Error>> {
    let source_capacity = source.capacity();
    let destination_capacity = destination.capacity();
    check_capacity(source_capacity, destination_capacity)?;
    let written = copy_range(
        source,
        destination,
        CopyRange::whole(source_capacity),
        scratch,
    )?;
    Ok(CopyReport {
        capacity: source_capacity,
        written,
        unmapped: ByteCount::from_bytes(0),
    })
}

/// Copy a range between independently held disks. Validate both ends before
/// writing any data, and flush the destination after the last write.
pub fn copy_range<R: ReadDisk, W: WriteDisk>(
    source: &mut R,
    destination: &mut W,
    range: CopyRange,
    scratch: &mut [u8],
) -> Result<ByteCount, CopyError<R::Error, W::Error>> {
    GuestRange::checked(range.source, range.length, source.capacity())
        .map_err(CopyError::SourceRange)?;
    GuestRange::checked(range.destination, range.length, destination.capacity())
        .map_err(CopyError::DestinationRange)?;
    let width = copy_width(scratch, range.length, Chunking::Sectors)?;
    transfer(
        source,
        destination,
        range,
        scratch,
        width,
        Destination::Existing,
    )
}

/// Flatten a disk or selected snapshot view into a new standalone QCOW2
/// image. The scratch buffer must hold one destination cluster. A failure can
/// leave a partially initialized destination store.
pub fn flatten_qcow2<R: ReadDisk, S: WriteStore>(
    source: &mut R,
    store: S,
    options: CreateOptions,
    scratch: &mut [u8],
) -> Result<Converted<S>, QcowConversionError<R::Error, S::Error>> {
    let capacity = source.capacity();
    check_capacity(capacity, options.capacity())?;
    let width = copy_width(
        scratch,
        ByteCount::from_bytes(capacity.bytes()),
        Chunking::Cluster(options.layout().cluster_size()),
    )?;
    let store =
        write::create(store, options).map_err(|source| QcowConversionError::Create { source })?;
    let mut image =
        WritableImage::open(store).map_err(|source| QcowConversionError::Open { source })?;
    let report = transfer_fresh(source, &mut image, capacity, scratch, width)?;
    Ok(Converted {
        store: image.into_store(),
        report,
    })
}

/// Flatten a disk or selected snapshot view into a new raw disk. The target
/// store must be empty and its growth operation must expose zero bytes.
pub fn flatten_raw<R: ReadDisk, S: WriteStore>(
    source: &mut R,
    mut store: S,
    scratch: &mut [u8],
) -> Result<Converted<S>, RawConversionError<R::Error, S::Error>> {
    let capacity = source.capacity();
    let width = copy_width(
        scratch,
        ByteCount::from_bytes(capacity.bytes()),
        Chunking::Sectors,
    )?;
    let previous = store
        .length()
        .map_err(|source| RawConversionError::Length { source })?;
    if previous.bytes() != 0 {
        return Err(RawConversionError::StoreNotEmpty { length: previous });
    }
    let length = FileLength::from_bytes(capacity.bytes());
    store
        .resize(length)
        .map_err(|source| RawConversionError::Resize { length, source })?;
    let mut image = RawDisk::open(store).map_err(|source| RawConversionError::Open { source })?;
    let report = transfer_fresh(source, &mut image, capacity, scratch, width)?;
    Ok(Converted {
        store: image.into_store(),
        report,
    })
}

enum Destination {
    Existing,
    Fresh,
}

fn check_capacity<S, D>(
    source_capacity: GuestCapacity,
    destination: GuestCapacity,
) -> Result<(), CopyError<S, D>> {
    if source_capacity != destination {
        return Err(CopyError::Capacity {
            source_capacity,
            destination,
        });
    }
    Ok(())
}

enum Chunking {
    Sectors,
    Cluster(ClusterSize),
}

fn copy_width<S, D>(
    scratch: &[u8],
    length: ByteCount,
    chunking: Chunking,
) -> Result<usize, CopyError<S, D>> {
    let minimum = match chunking {
        Chunking::Sectors => SECTOR_SIZE,
        Chunking::Cluster(cluster) => cluster.bytes() as usize,
    };
    let required = length.bytes().min(minimum as u64);
    if ByteCount::of(scratch).bytes() < required {
        return Err(CopyError::Workspace {
            required: ByteCount::from_bytes(required),
            supplied: ByteCount::of(scratch),
        });
    }

    // One target cluster per QCOW2 write, and as many sectors as the scratch
    // permits for the generic and raw destinations.
    let width = match chunking {
        Chunking::Sectors => scratch.len() / SECTOR_SIZE * SECTOR_SIZE,
        Chunking::Cluster(_) => minimum,
    };
    Ok(if width == 0 { scratch.len() } else { width })
}

fn transfer_fresh<R: ReadDisk, W: WriteDisk>(
    source: &mut R,
    writer: &mut W,
    capacity: GuestCapacity,
    scratch: &mut [u8],
    width: usize,
) -> Result<CopyReport, CopyError<R::Error, W::Error>> {
    let written = transfer(
        source,
        writer,
        CopyRange::whole(capacity),
        scratch,
        width,
        Destination::Fresh,
    )?;
    Ok(CopyReport {
        capacity,
        written,
        unmapped: ByteCount::from_bytes(capacity.bytes() - written.bytes()),
    })
}

fn transfer<R: ReadDisk, W: WriteDisk>(
    source: &mut R,
    writer: &mut W,
    range: CopyRange,
    scratch: &mut [u8],
    width: usize,
    destination: Destination,
) -> Result<ByteCount, CopyError<R::Error, W::Error>> {
    let mut copied = 0;
    let mut written = 0;
    while copied != range.length.bytes() {
        let offset = GuestOffset::from_bytes(range.source.bytes() + copied);
        let count = (range.length.bytes() - copied).min(width as u64);
        let bytes = &mut scratch[..count as usize];
        source
            .read(offset, bytes)
            .map_err(|source| CopyError::Read { offset, source })?;
        let write = match destination {
            Destination::Existing => true,
            Destination::Fresh => bytes.iter().any(|byte| *byte != 0),
        };
        if write {
            let offset = GuestOffset::from_bytes(range.destination.bytes() + copied);
            writer
                .write(offset, bytes)
                .map_err(|source| CopyError::Write { offset, source })?;
            written += count;
        }
        copied += count;
    }

    writer
        .flush()
        .map_err(|source| CopyError::Flush { source })?;
    Ok(ByteCount::from_bytes(written))
}
