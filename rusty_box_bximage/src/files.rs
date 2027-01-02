//! Hosted image detection and attachment. The inspected file descriptor is
//! retained when a QCOW2 image is attached.

use std::boxed::Box;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::vec::Vec;

use crate::checkpoint::CheckpointDiskIdentity;
use crate::disk::{
    AttachableDisk, Attachment, AttachmentError, ByteCount, DiskAccess, GuestCapacity, GuestOffset,
    ReadDisk, WriteDisk,
};
use crate::qcow2::write::{self, BitmapName, CreateOptions, WritableImage, WriteError};
use crate::qcow2::{
    Header, OwnedCompression, OwnedSnapshot, QcowError, SnapshotEntry, SnapshotGeneration,
    SnapshotId, SnapshotKey, SnapshotName, ViewSize, VmStateOffset,
};
use crate::raw::{RawDisk, RawError};

pub mod checkpoint;
mod conversion;
pub use conversion::{
    FileConversionSourceFault, FileConvertError, FileRebaseError, convert_file,
    convert_open_snapshot, convert_snapshot, rebase_qcow2_to,
};
mod external;
pub use external::{ExternalCreateError, create_external};
mod graph;
pub use graph::{ChainDepth, GraphEdge, GraphFault, GraphReadFault, HostedGraphFile};
mod publication;
mod relocation;
use publication::{PublicationDirectory, parent_directory, replacement_matches, same_file};
pub use relocation::{DiskMoveError, StagedDiskMove, stage_disk_move};

use crate::storage::{FileOffset, FileStore, ReadStore};

const QCOW_MAGIC: [u8; 4] = *b"QFI\xfb";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskFormat {
    Raw,
    Qcow2,
}

/// How to identify the format of an existing disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImageSelection {
    /// Detect QCOW2, requiring explicit consent before writing a headerless file.
    #[default]
    Detect,
    /// Preserve format detection for an existing configuration that permits raw writes.
    DetectWithRawFallback,
    Explicit(DiskFormat),
}

/// Select the active disk or a read-only saved view, with an optional stable
/// identity for future checkpoint captures.
#[derive(Clone, Copy, Debug)]
pub struct AttachmentOptions<'a> {
    view: AttachmentView<'a>,
    identity: Option<CheckpointDiskIdentity>,
}

#[derive(Clone, Copy, Debug)]
enum AttachmentView<'a> {
    Active(DiskAccess, ImageSelection),
    Saved(SnapshotKey<'a>, Option<SnapshotGeneration>),
}

impl<'a> AttachmentOptions<'a> {
    pub const fn active(access: DiskAccess) -> Self {
        Self::active_as(access, ImageSelection::Detect)
    }

    pub const fn active_as(access: DiskAccess, selection: ImageSelection) -> Self {
        Self {
            view: AttachmentView::Active(access, selection),
            identity: None,
        }
    }

    pub const fn saved(key: SnapshotKey<'a>) -> Self {
        Self {
            view: AttachmentView::Saved(key, None),
            identity: None,
        }
    }

    /// Require the saved generation from an earlier inspection of a
    /// standalone image.
    pub const fn saved_generation(key: SnapshotKey<'a>, generation: SnapshotGeneration) -> Self {
        Self {
            view: AttachmentView::Saved(key, Some(generation)),
            identity: None,
        }
    }

    pub const fn with_checkpoint_identity(mut self, identity: CheckpointDiskIdentity) -> Self {
        self.identity = Some(identity);
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageMetadata {
    format: DiskFormat,
    capacity: ByteCount,
}

impl ImageMetadata {
    pub const fn format(self) -> DiskFormat {
        self.format
    }

    pub const fn capacity(self) -> ByteCount {
        self.capacity
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FileImageError {
    #[error("could not open disk image")]
    Open {
        #[source]
        source: io::Error,
    },
    #[error("could not read disk image length")]
    Length {
        #[source]
        source: io::Error,
    },
    #[error("could not read disk image signature")]
    Signature {
        #[source]
        source: io::Error,
    },
    #[error("a .qcow2 path must contain a QCOW2 image")]
    MissingQcowSignature,
    #[error("specify the raw disk format to enable writes to this headerless image")]
    RawFormatRequired,
    #[error("selecting a snapshot requires a QCOW2 image")]
    SnapshotRequiresQcow,
    #[error("the selected QCOW2 snapshot no longer identifies the saved disk generation")]
    SnapshotGenerationChanged,
    #[error("the disk image at this path was replaced after it was inspected")]
    SnapshotImageChanged,
    #[error("a bound snapshot requires a standalone QCOW2 image")]
    SnapshotGenerationRequiresStandalone,
    #[error("could not select the QCOW2 snapshot")]
    Snapshot {
        #[source]
        source: QcowError<io::Error, GraphReadFault>,
    },
    #[error("could not lock disk image for {access:?}")]
    Lock {
        access: DiskAccess,
        #[source]
        source: io::Error,
    },
    #[error("the disk handle cannot write at file offsets")]
    WritableHandle {
        #[source]
        source: io::Error,
    },
    #[error("could not acquire an independent handle for the supplied disk image")]
    Reopen {
        #[source]
        source: io::Error,
    },
    #[error("QCOW2 header could not be inspected")]
    Inspect {
        #[source]
        source: QcowError<io::Error>,
    },
    #[error("QCOW2 image could not be opened for reading")]
    Reader {
        #[source]
        source: QcowError<io::Error, GraphReadFault>,
    },
    #[error(transparent)]
    Graph(#[from] GraphFault),
    #[cfg(feature = "luks")]
    #[error("could not unlock QCOW2 image")]
    Unlock {
        #[source]
        source: QcowError<io::Error>,
    },
    #[error("QCOW2 image could not be opened for writing")]
    Writer {
        #[source]
        source: WriteError<io::Error>,
    },
    #[error("could not commit the QCOW2 overlay")]
    Commit {
        #[source]
        source: WriteError<io::Error>,
    },
    #[error("could not merge the QCOW2 bitmaps")]
    BitmapMerge {
        #[source]
        source: WriteError<io::Error>,
    },
    #[error("QCOW2 disk capacity is invalid")]
    Capacity(#[from] crate::disk::AddressFault),
    #[error("raw disk image could not be attached")]
    RawAttachment(#[source] RawError<io::Error>),
    #[error("could not create a temporary disk")]
    Stage {
        #[source]
        source: io::Error,
    },
    #[error("the destination changed while the disk image was being staged")]
    DestinationChanged,
    #[error("could not publish the disk image")]
    Publish {
        #[source]
        source: io::Error,
    },
    #[error("the disk image was published but its parent directory could not be synced")]
    SyncDirectory {
        #[source]
        source: io::Error,
    },
    #[error("QCOW2 image could not be created")]
    Create {
        #[source]
        source: WriteError<io::Error>,
    },
}

/// The host's existing raw adapters and the shared QCOW2 driver each keep
/// the exact handle used for format detection.
pub enum FileImage {
    Raw(File),
    Qcow2(Attachment),
}

fn detect(path: &Path, store: &mut FileStore) -> Result<DiskFormat, FileImageError> {
    if store
        .length()
        .map_err(|source| FileImageError::Length { source })?
        .bytes()
        >= 4
    {
        let mut signature = [0; 4];
        store
            .read_exact_at(FileOffset::ZERO, &mut signature)
            .map_err(|source| FileImageError::Signature { source })?;
        if signature == QCOW_MAGIC {
            return Ok(DiskFormat::Qcow2);
        }
    }
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("qcow2"))
    {
        return Err(FileImageError::MissingQcowSignature);
    }
    Ok(DiskFormat::Raw)
}

fn selected(
    path: &Path,
    store: &mut FileStore,
    selection: ImageSelection,
) -> Result<DiskFormat, FileImageError> {
    match selection {
        ImageSelection::Detect | ImageSelection::DetectWithRawFallback => detect(path, store),
        ImageSelection::Explicit(format) => Ok(format),
    }
}

pub fn inspect(path: &Path) -> Result<ImageMetadata, FileImageError> {
    inspect_as(path, ImageSelection::Detect)
}

/// Inspect whether this image or one of its local backing or data files
/// identifies the target file.
pub fn disk_uses_file(
    image: &Path,
    selection: ImageSelection,
    target: &Path,
) -> Result<bool, FileImageError> {
    let open = |path: &Path| {
        let metadata = path
            .metadata()
            .map_err(|source| FileImageError::Open { source })?;
        if !metadata.is_file() {
            return Err(FileImageError::Open {
                source: io::ErrorKind::InvalidInput.into(),
            });
        }
        File::open(path).map_err(|source| FileImageError::Open { source })
    };
    let target_file = open(target)?;
    let file = open(image)?;
    if same_file(&file, &target_file).map_err(|source| FileImageError::Reopen { source })? {
        return Ok(true);
    }
    let mut store = FileStore::new(file);
    if selected(image, &mut store, selection)? == DiskFormat::Raw {
        return Ok(false);
    }
    lock(store.file(), DiskAccess::ReadOnly)?;
    graph::contains_file(image, store, target, &FileStore::new(target_file))
}

pub fn inspect_as(path: &Path, selection: ImageSelection) -> Result<ImageMetadata, FileImageError> {
    let file = File::open(path).map_err(|source| FileImageError::Open { source })?;
    let mut store = FileStore::new(file);
    let format = selected(path, &mut store, selection)?;
    let capacity = match format {
        DiskFormat::Qcow2 => {
            lock(store.file(), DiskAccess::ReadOnly)?;
            Header::read(&mut store)
                .map_err(|source| FileImageError::Inspect { source })?
                .capacity()
                .bytes()
        }
        DiskFormat::Raw => store
            .length()
            .map_err(|source| FileImageError::Length { source })?
            .bytes(),
    };
    Ok(ImageMetadata {
        format,
        capacity: ByteCount::from_bytes(capacity),
    })
}

pub fn open(path: &Path, access: DiskAccess) -> Result<FileImage, FileImageError> {
    open_as(path, access, ImageSelection::Detect)
}

/// Open a raw disk, QCOW2 disk, or saved QCOW2 view for machine attachment.
/// Raw attachments expose a fixed capacity in whole 512-byte sectors.
pub fn open_attachment(
    path: &Path,
    options: AttachmentOptions<'_>,
) -> Result<Attachment, FileImageError> {
    attach_selected(path, options, |access| {
        open_handle(path, access).map_err(|source| FileImageError::Open { source })
    })
}

/// Attach the selected view while retaining the identity of an acquired file.
/// The returned attachment holds its own lease on that file.
pub fn attachment_from_file(
    path: &Path,
    file: File,
    options: AttachmentOptions<'_>,
) -> Result<Attachment, FileImageError> {
    attach_selected(path, options, |access| reopen_image(path, file, access))
}

fn attach_selected(
    path: &Path,
    options: AttachmentOptions<'_>,
    acquire: impl FnOnce(DiskAccess) -> Result<File, FileImageError>,
) -> Result<Attachment, FileImageError> {
    let disk = match options.view {
        AttachmentView::Active(access, selection) => {
            match attach(path, acquire(access)?, access, selection)? {
                FileImage::Raw(file) => {
                    let raw = RawDisk::open(FileStore::new(file))
                        .map_err(FileImageError::RawAttachment)?;
                    let raw = AttachableDisk::new(raw);
                    match access {
                        DiskAccess::ReadOnly => Attachment::own_read_only(raw),
                        DiskAccess::ReadWrite => Attachment::own_writable(raw),
                    }
                }
                FileImage::Qcow2(disk) => disk,
            }
        }
        AttachmentView::Saved(key, generation) => {
            let snapshot =
                attach_snapshot(path, acquire(DiskAccess::ReadOnly)?, key, ViewSize::Saved)?;
            if let Some(generation) = generation {
                snapshot.require_standalone_generation(generation)?;
            }
            Attachment::own_read_only(snapshot)
        }
    };
    Ok(match options.identity {
        Some(identity) => disk.with_checkpoint_identity(identity),
        None => disk,
    })
}

pub fn open_as(
    path: &Path,
    access: DiskAccess,
    selection: ImageSelection,
) -> Result<FileImage, FileImageError> {
    let file = open_handle(path, access).map_err(|source| FileImageError::Open { source })?;
    attach(path, file, access, selection)
}

/// Open an image on an already acquired file handle.
pub fn from_file(path: &Path, file: File, access: DiskAccess) -> Result<FileImage, FileImageError> {
    from_file_as(path, file, access, ImageSelection::Detect)
}

/// Bind the supplied image with independent locking and the requested access.
/// Linux and Android prefer reopening the same inode through `/proc/self/fd`.
/// When the named path is used, it must still identify the supplied file.
pub fn from_file_as(
    path: &Path,
    file: File,
    access: DiskAccess,
    selection: ImageSelection,
) -> Result<FileImage, FileImageError> {
    attach(path, reopen_image(path, file, access)?, access, selection)
}

fn reopen_image(path: &Path, file: File, access: DiskAccess) -> Result<File, FileImageError> {
    let supplied = FileStore::new(file);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if access == DiskAccess::ReadWrite {
        supplied
            .validate_positional_write()
            .map_err(|source| FileImageError::WritableHandle { source })?;
    }
    reopen_handle(path, supplied.file(), access).map_err(|source| FileImageError::Reopen { source })
}

fn open_handle(path: &Path, access: DiskAccess) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(access == DiskAccess::ReadWrite)
        .open(path)
}

fn reopen_handle(path: &Path, supplied: &File, access: DiskAccess) -> io::Result<File> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let file = {
        // A duplicate descriptor would retain the same open-file-description
        // lock. Opening the descriptor path creates a separate description.
        use std::os::fd::AsRawFd;

        let descriptor_path = std::format!("/proc/self/fd/{}", supplied.as_raw_fd());
        open_handle(Path::new(&descriptor_path), access).or_else(|_| open_handle(path, access))?
    };
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let file = open_handle(path, access)?;

    if !same_file(supplied, &file)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the reopened file is a different disk image",
        ));
    }
    Ok(file)
}

fn attach(
    path: &Path,
    file: File,
    access: DiskAccess,
    selection: ImageSelection,
) -> Result<FileImage, FileImageError> {
    let mut store = FileStore::new(file);
    lock(store.file(), access)?;
    let format = selected(path, &mut store, selection)?;
    if access == DiskAccess::ReadWrite
        && format == DiskFormat::Raw
        && selection == ImageSelection::Detect
    {
        return Err(FileImageError::RawFormatRequired);
    }
    match format {
        DiskFormat::Raw => Ok(FileImage::Raw(store.into_file())),
        DiskFormat::Qcow2 => {
            let disk = match access {
                DiskAccess::ReadOnly => {
                    Attachment::own_read_only(QcowReader(graph::resolve(path, store)?))
                }
                DiskAccess::ReadWrite => {
                    Attachment::own_writable(QcowWriter(writable_qcow_graph(path, store)?))
                }
            };
            Ok(FileImage::Qcow2(disk))
        }
    }
}

/// A QCOW2 writer that retains the leases on its hosted storage graph.
pub type QcowFileWriter = WritableImage<FileStore, OwnedCompression, graph::HostedAux>;

/// Open the QCOW2 writer with the same leases and metadata verification used
/// for a writable disk attachment.
pub fn open_writable_qcow2(path: &Path) -> Result<QcowFileWriter, FileImageError> {
    let file = open_handle(path, DiskAccess::ReadWrite)
        .map_err(|source| FileImageError::Open { source })?;
    let store = qcow_snapshot_store(path, file, DiskAccess::ReadWrite)?;
    writable_qcow_graph(path, store)
}

/// Merge persistent bitmaps while retaining a stable lease on the source
/// and an exclusive lease on the destination.
/// Linux and Android use QEMU-compatible file locks.
pub fn merge_qcow2_bitmap(
    source_path: &Path,
    source: BitmapName<'_>,
    destination_path: &Path,
    destination: BitmapName<'_>,
) -> Result<(), FileImageError> {
    let file = open_handle(source_path, DiskAccess::ReadOnly)
        .map_err(|source| FileImageError::Open { source })?;
    lock_immutable(&file)?;
    let mut store = FileStore::new(file);
    let mut writer = open_writable_qcow2(destination_path)?;
    writer
        .merge_bitmap_from(&mut store, source, destination)
        .map_err(|source| FileImageError::BitmapMerge { source })
}

fn writable_qcow_graph(path: &Path, store: FileStore) -> Result<QcowFileWriter, FileImageError> {
    let image = graph::resolve_writable(path, store)?;
    WritableImage::open_file_image(image, parent_directory(path))
        .map_err(|source| FileImageError::Writer { source })
}

/// Commit an overlay to the explicitly selected direct backing file.
/// Both files are held under exclusive leases during the operation.
/// Other overlays sharing the parent will see the committed bytes.
/// Coordinate external renames of any graph member for the duration.
pub fn commit_qcow2(
    overlay: &Path,
    backing: &Path,
    scratch: &mut [u8],
) -> Result<(), FileImageError> {
    let file = open_handle(overlay, DiskAccess::ReadWrite)
        .map_err(|source| FileImageError::Open { source })?;
    let store = qcow_snapshot_store(overlay, file, DiskAccess::ReadWrite)?;
    let expected = graph::open_regular(backing, DiskAccess::ReadOnly)
        .map_err(|source| FileImageError::Open { source })?;
    let graph::BoundHostedImage { image, paths } =
        graph::resolve_bound(overlay, store, Some(&expected))?;
    let mut writer = WritableImage::open_file_image(image, parent_directory(overlay))
        .map_err(|source| FileImageError::Writer { source })?;
    writer
        .commit_backing_checked(scratch, || {
            paths.verify().map_err(WriteError::BackingBinding)
        })
        .map_err(|source| FileImageError::Commit { source })
}

/// One hosted catalog entry, including identifiers exactly as QEMU stored them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedSnapshotEntry {
    id: Box<[u8]>,
    name: Box<[u8]>,
    metadata: SnapshotEntry,
}

impl HostedSnapshotEntry {
    pub fn id(&self) -> SnapshotId<'_> {
        SnapshotId::new(&self.id).expect("catalog identifier length was validated")
    }

    pub fn name(&self) -> SnapshotName<'_> {
        SnapshotName::new(&self.name).expect("catalog name length was validated")
    }

    pub const fn metadata(&self) -> SnapshotEntry {
        self.metadata
    }
}

/// List the saved generations in their on-disk order under a shared lease.
pub fn list_snapshots(path: &Path) -> Result<Vec<HostedSnapshotEntry>, FileImageError> {
    let file = File::open(path).map_err(|source| FileImageError::Open { source })?;
    let store = qcow_snapshot_store(path, file, DiskAccess::ReadOnly)?;
    let mut image = graph::resolve(path, store)?;
    read_snapshot_catalog(&mut image)
}

/// A point-in-time report from a single shared opening of the disk graph.
pub struct HostedSnapshotCatalog {
    pub capacity: GuestCapacity,
    pub files: Vec<HostedGraphFile>,
    pub snapshots: Vec<HostedSnapshotEntry>,
    identity: File,
}

impl HostedSnapshotCatalog {
    fn check_image(&self, store: &FileStore) -> Result<(), FileImageError> {
        if !same_file(&self.identity, store.file())
            .map_err(|source| FileImageError::Reopen { source })?
        {
            return Err(FileImageError::SnapshotImageChanged);
        }
        Ok(())
    }

    /// Acquire a writer with leases on the disk graph, after checking the
    /// path still names the inspected root image.
    pub fn open_writer(&self, path: &Path) -> Result<QcowFileWriter, FileImageError> {
        let file = open_handle(path, DiskAccess::ReadWrite)
            .map_err(|source| FileImageError::Open { source })?;
        let store = qcow_snapshot_store(path, file, DiskAccess::ReadWrite)?;
        self.check_image(&store)?;
        writable_qcow_graph(path, store)
    }

    /// Open the selected snapshot and keep its backing files leased for use.
    pub fn open_view(
        &self,
        path: &Path,
        entry: &HostedSnapshotEntry,
    ) -> Result<QcowSnapshot, FileImageError> {
        let file = File::open(path).map_err(|source| FileImageError::Open { source })?;
        let store = qcow_snapshot_store(path, file, DiskAccess::ReadOnly)?;
        self.check_image(&store)?;
        let snapshot =
            snapshot_from_store(path, store, SnapshotKey::Id(entry.id()), ViewSize::Saved)?;
        if snapshot.metadata() != entry.metadata() {
            return Err(FileImageError::SnapshotGenerationChanged);
        }
        Ok(snapshot)
    }
}

pub fn inspect_snapshots(path: &Path) -> Result<HostedSnapshotCatalog, FileImageError> {
    let file = File::open(path).map_err(|source| FileImageError::Open { source })?;
    let store = qcow_snapshot_store(path, file, DiskAccess::ReadOnly)?;
    // Keep an independent unleased handle for exact file identity checks.
    let identity = reopen_handle(path, store.file(), DiskAccess::ReadOnly)
        .map_err(|source| FileImageError::Reopen { source })?;
    let (mut image, files) = graph::inspect(path, store)?;
    Ok(HostedSnapshotCatalog {
        capacity: image.capacity(),
        files,
        snapshots: read_snapshot_catalog(&mut image)?,
        identity,
    })
}

fn read_snapshot_catalog(
    image: &mut graph::HostedImage,
) -> Result<Vec<HostedSnapshotEntry>, FileImageError> {
    let mut directory = image.snapshots();
    let error = |source| FileImageError::Snapshot { source };
    let mut catalog = Vec::new();
    while let Some(mut record) = directory.next_entry().map_err(error)? {
        let metadata = record.metadata();
        let mut id = std::vec![0; metadata.id_length().bytes() as usize].into_boxed_slice();
        let mut name = std::vec![0; metadata.name_length().bytes() as usize].into_boxed_slice();
        record.read_id(&mut id).map_err(error)?;
        record.read_name(&mut name).map_err(error)?;
        catalog.push(HostedSnapshotEntry { id, name, metadata });
    }
    Ok(catalog)
}

/// Attach an internal snapshot using the capacity it recorded.
pub fn open_snapshot(path: &Path, key: SnapshotKey<'_>) -> Result<Attachment, FileImageError> {
    open_attachment(path, AttachmentOptions::saved(key))
}

/// Bind a snapshot and all of its backing files without copying guest data.
pub fn open_snapshot_reader(
    path: &Path,
    key: SnapshotKey<'_>,
    size: ViewSize,
) -> Result<QcowSnapshot, FileImageError> {
    let file = File::open(path).map_err(|source| FileImageError::Open { source })?;
    attach_snapshot(path, file, key, size)
}

/// Resolve a snapshot on a handle already opened by the caller.
pub fn snapshot_from_file(
    path: &Path,
    file: File,
    key: SnapshotKey<'_>,
    size: ViewSize,
) -> Result<QcowSnapshot, FileImageError> {
    let file = reopen_handle(path, &file, DiskAccess::ReadOnly)
        .map_err(|source| FileImageError::Reopen { source })?;
    attach_snapshot(path, file, key, size)
}

fn attach_snapshot(
    path: &Path,
    file: File,
    key: SnapshotKey<'_>,
    size: ViewSize,
) -> Result<QcowSnapshot, FileImageError> {
    let store = qcow_snapshot_store(path, file, DiskAccess::ReadOnly)?;
    snapshot_from_store(path, store, key, size)
}

fn snapshot_from_store(
    path: &Path,
    store: FileStore,
    key: SnapshotKey<'_>,
    size: ViewSize,
) -> Result<QcowSnapshot, FileImageError> {
    let snapshot = graph::resolve(path, store)?
        .into_snapshot(key, size)
        .map_err(|source| FileImageError::Snapshot { source })?;
    Ok(QcowSnapshot(snapshot))
}

fn qcow_snapshot_store(
    path: &Path,
    file: File,
    access: DiskAccess,
) -> Result<FileStore, FileImageError> {
    let mut store = FileStore::new(file);
    lock(store.file(), access)?;
    if detect(path, &mut store)? != DiskFormat::Qcow2 {
        return Err(FileImageError::SnapshotRequiresQcow);
    }
    Ok(store)
}

/// A hosted read-only snapshot with access to its optional machine state.
pub struct QcowSnapshot(OwnedSnapshot<FileStore, graph::HostedAux, OwnedCompression>);

impl QcowSnapshot {
    pub const fn metadata(&self) -> SnapshotEntry {
        self.0.metadata()
    }

    pub fn require_standalone_generation(
        &self,
        generation: SnapshotGeneration,
    ) -> Result<(), FileImageError> {
        let header = self.0.header();
        if header.backing_name().is_some() || header.data_file() != crate::qcow2::DataFile::Embedded
        {
            return Err(FileImageError::SnapshotGenerationRequiresStandalone);
        }
        if self.metadata().generation() != generation {
            return Err(FileImageError::SnapshotGenerationChanged);
        }
        Ok(())
    }

    pub fn read_vm_state(
        &mut self,
        at: VmStateOffset,
        out: &mut [u8],
    ) -> Result<(), AttachmentError> {
        self.0
            .read_vm_state(at, out)
            .map_err(AttachmentError::QcowFileRead)
    }
}

impl ReadDisk for QcowSnapshot {
    type Error = AttachmentError;

    fn capacity(&self) -> GuestCapacity {
        self.0.capacity()
    }

    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        self.0.read(at, out).map_err(AttachmentError::QcowFileRead)
    }
}

/// Create a new sparse, standalone QCOW2 disk. An existing path is refused.
pub fn create(path: &Path, options: CreateOptions) -> Result<(), FileImageError> {
    create_with(path, options, crate::ExistingFilePolicy::CreateNew)
}

/// Stage creation before publishing so failure cannot truncate an existing image.
/// Replacement holds the existing image's lock and rechecks the name before
/// rename. Coordinate external renames of the destination during replacement.
/// On Unix, success includes syncing the parent directory after publication.
pub fn create_with(
    path: &Path,
    options: CreateOptions,
    policy: crate::ExistingFilePolicy,
) -> Result<(), FileImageError> {
    create_with_preallocation(path, options, write::Preallocation::Sparse, policy)
}

/// Create and stage an image with an explicit allocation layout.
pub fn create_with_preallocation(
    path: &Path,
    options: CreateOptions,
    preallocation: write::Preallocation,
    policy: crate::ExistingFilePolicy,
) -> Result<(), FileImageError> {
    let previous = match policy {
        crate::ExistingFilePolicy::CreateNew => None,
        crate::ExistingFilePolicy::Truncate => match open_handle(path, DiskAccess::ReadWrite) {
            Ok(file) => {
                lock(&file, DiskAccess::ReadWrite)?;
                ensure_destination(path, &file)?;
                Some(file)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(source) => return Err(FileImageError::Open { source }),
        },
    };
    let folder = parent_directory(path);
    let directory =
        PublicationDirectory::open(folder).map_err(|source| FileImageError::Stage { source })?;
    let temporary = tempfile::NamedTempFile::new_in(folder)
        .map_err(|source| FileImageError::Stage { source })?;
    let file = temporary
        .as_file()
        .try_clone()
        .map_err(|source| FileImageError::Stage { source })?;
    write::create_preallocated(FileStore::new(file), options, preallocation)
        .map_err(|source| FileImageError::Create { source })?;

    lock(temporary.as_file(), DiskAccess::ReadWrite)?;
    if !directory
        .matches(folder)
        .map_err(|source| FileImageError::Publish { source })?
    {
        return Err(FileImageError::DestinationChanged);
    }
    let result = match &previous {
        None => temporary.persist_noclobber(path),
        Some(file) => {
            ensure_destination(path, file)?;
            temporary.persist(path)
        }
    };
    let published = result.map_err(|error| FileImageError::Publish {
        source: error.error,
    })?;
    directory
        .sync()
        .map_err(|source| FileImageError::SyncDirectory { source })?;
    drop((published, previous));
    Ok(())
}

fn ensure_destination(path: &Path, file: &File) -> Result<(), FileImageError> {
    if !replacement_matches(path, file).map_err(|source| FileImageError::Publish { source })? {
        return Err(FileImageError::DestinationChanged);
    }
    Ok(())
}

/// Open a LUKS-protected disk for read-only access. The caller supplies
/// the passphrase directly, and the secret is never included in an error.
#[cfg(feature = "luks")]
pub fn open_luks(
    path: &Path,
    passphrase: crate::qcow2::luks::Passphrase<'_>,
    limit: crate::qcow2::luks::KdfLimit,
) -> Result<Attachment, FileImageError> {
    let file = File::open(path).map_err(|source| FileImageError::Open { source })?;
    lock(&file, DiskAccess::ReadOnly)?;
    let disk = crate::qcow2::Image::open_luks(FileStore::new(file), passphrase, limit)
        .map_err(|source| FileImageError::Unlock { source })?;
    Ok(Attachment::own_read_only(LuksFile(disk)))
}

#[cfg(feature = "luks")]
struct LuksFile(crate::qcow2::Image<FileStore>);

#[cfg(feature = "luks")]
impl ReadDisk for LuksFile {
    type Error = AttachmentError;

    fn capacity(&self) -> GuestCapacity {
        self.0.capacity()
    }

    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        self.0.read(at, out).map_err(AttachmentError::QcowLuks)
    }
}

struct QcowReader(graph::HostedImage);

impl ReadDisk for QcowReader {
    type Error = AttachmentError;

    fn capacity(&self) -> GuestCapacity {
        self.0.capacity()
    }

    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        self.0.read(at, out).map_err(AttachmentError::QcowFileRead)
    }
}

struct QcowWriter(QcowFileWriter);

impl ReadDisk for QcowWriter {
    type Error = AttachmentError;

    fn capacity(&self) -> GuestCapacity {
        self.0.capacity()
    }

    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        self.0.read(at, out).map_err(AttachmentError::QcowFileWrite)
    }
}

impl WriteDisk for QcowWriter {
    fn write(&mut self, at: GuestOffset, data: &[u8]) -> Result<(), Self::Error> {
        self.0
            .write(at, data)
            .map_err(AttachmentError::QcowFileWrite)
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.0.flush().map_err(AttachmentError::QcowFileWrite)
    }
}

fn lock(file: &File, access: DiskAccess) -> Result<(), FileImageError> {
    lock_file(file, access).map_err(|source| FileImageError::Lock { access, source })
}

fn lock_immutable(file: &File) -> Result<(), FileImageError> {
    lock(file, DiskAccess::ReadOnly)?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    lock_immutable_qemu(file).map_err(|source| FileImageError::Lock {
        access: DiskAccess::ReadOnly,
        source,
    })?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn lock_immutable_qemu(file: &File) -> io::Result<()> {
    use nix::fcntl::{FcntlArg, fcntl};
    use nix::libc::{F_RDLCK, F_UNLCK, F_WRLCK, SEEK_SET, flock};

    // Block WRITE, WRITE_UNCHANGED and RESIZE while sharing consistent reads.
    // These are the contiguous permissions at offsets 1 through 3 in QEMU's
    // file-posix permission and unshared-permission ranges.
    let request = flock {
        l_type: F_RDLCK as _,
        l_whence: SEEK_SET as _,
        l_start: 201,
        l_len: 3,
        l_pid: 0,
    };
    fcntl(file, FcntlArg::F_OFD_SETLK(&request))
        .map_err(|errno| io::Error::from_raw_os_error(errno as i32))?;
    let mut conflict = flock {
        l_start: 101,
        l_type: F_WRLCK as _,
        ..request
    };
    fcntl(file, FcntlArg::F_OFD_GETLK(&mut conflict))
        .map_err(|errno| io::Error::from_raw_os_error(errno as i32))?;
    if conflict.l_type != F_UNLCK as _ {
        return Err(io::Error::from(io::ErrorKind::WouldBlock));
    }
    Ok(())
}

/// QEMU file-posix uses byte ranges rooted at 100 and 200 for permissions
/// and unshared permissions. A Rusty Box writer excludes all QEMU users
/// conservatively. A reader requests consistent read permission and
/// refuses an existing user that denies sharing it.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn lock_file(file: &File, access: DiskAccess) -> io::Result<()> {
    use nix::errno::Errno;
    use nix::fcntl::{FcntlArg, fcntl};
    use nix::libc::{F_RDLCK, F_UNLCK, F_WRLCK, SEEK_SET, flock};

    const CONSISTENT_READ: i64 = 100;
    const SHARED_CONSISTENT_READ: i64 = 200;
    const LOCK_END: i64 = 204;

    let request = match access {
        DiskAccess::ReadWrite => flock {
            l_type: F_WRLCK as _,
            l_whence: SEEK_SET as _,
            l_start: CONSISTENT_READ as _,
            l_len: (LOCK_END - CONSISTENT_READ) as _,
            l_pid: 0,
        },
        DiskAccess::ReadOnly => flock {
            l_type: F_RDLCK as _,
            l_whence: SEEK_SET as _,
            l_start: CONSISTENT_READ as _,
            l_len: 1,
            l_pid: 0,
        },
    };
    // A concurrent process spawn can briefly retain this image's old open
    // description between fork and exec, even with close-on-exec set.
    // Retry only before acquiring the lock, so a denied sharing check never
    // blocks a peer while this caller is waiting.
    let acquire = || fcntl(file, FcntlArg::F_OFD_SETLK(&request));
    let mut result = acquire();
    for delay_ms in [1, 2, 4, 8, 16] {
        if !matches!(result, Err(Errno::EAGAIN | Errno::EACCES)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        result = acquire();
    }
    result.map_err(|errno| io::Error::from_raw_os_error(errno as i32))?;
    if access == DiskAccess::ReadOnly {
        let mut conflict = flock {
            l_start: SHARED_CONSISTENT_READ as _,
            l_type: F_WRLCK as _,
            ..request
        };
        fcntl(file, FcntlArg::F_OFD_GETLK(&mut conflict))
            .map_err(|errno| io::Error::from_raw_os_error(errno as i32))?;
        if conflict.l_type != F_UNLCK as _ {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        }
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn lock_file(file: &File, access: DiskAccess) -> io::Result<()> {
    let result = match access {
        DiskAccess::ReadOnly => file.try_lock_shared(),
        DiskAccess::ReadWrite => file.try_lock(),
    };
    result.map_err(io::Error::from)
}
