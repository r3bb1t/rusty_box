use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use super::publication::{PublicationDirectory, parent_directory};
use super::{
    DiskFormat, FileImage, FileImageError, ImageSelection, QcowSnapshot, graph, open_as,
    open_snapshot_reader,
};
use crate::conversion::{
    CopyReport, QcowConversionError, RawConversionError, flatten_qcow2, flatten_raw,
};
use crate::disk::{
    Attachment, AttachmentError, ByteCount, DiskAccess, GuestCapacity, GuestOffset, ReadDisk,
    WriteDisk,
};
use crate::qcow2::write::{
    BackingFile, BackingFormat, CreateOptions, CreationFault, WritableImage, WriteError,
    create_backed,
};
use crate::qcow2::{SnapshotKey, ViewSize};
use crate::raw::{RawDisk, RawError};
use crate::storage::FileStore;

#[derive(Debug, thiserror::Error)]
pub enum FileConversionSourceFault {
    #[error(transparent)]
    Raw(#[from] RawError<io::Error>),
    #[error(transparent)]
    Image(#[from] AttachmentError),
}

#[derive(Debug, thiserror::Error)]
pub enum FileConvertError {
    #[error("conversion destination already exists at {path:?}")]
    DestinationExists { path: PathBuf },
    #[error("could not inspect the conversion destination at {path:?}")]
    InspectDestination { path: PathBuf, source: io::Error },
    #[error("could not open the conversion source")]
    OpenSource {
        #[source]
        source: FileImageError,
    },
    #[error("could not open the raw source")]
    OpenRawSource {
        #[source]
        source: RawError<io::Error>,
    },
    #[error("could not stage the conversion destination")]
    Stage { source: io::Error },
    #[error(transparent)]
    Raw(#[from] RawConversionError<FileConversionSourceFault, io::Error>),
    #[error(transparent)]
    Qcow2(#[from] QcowConversionError<FileConversionSourceFault, io::Error>),
    #[error("could not publish converted disk at {path:?}")]
    Publish { path: PathBuf, source: io::Error },
    #[error("the destination directory changed while conversion was being staged at {path:?}")]
    DestinationChanged { path: PathBuf },
    #[error("the converted disk was published at {path:?} but its directory could not be synced")]
    SyncDirectory { path: PathBuf, source: io::Error },
}

#[derive(Debug, thiserror::Error)]
pub enum FileRebaseError {
    #[error(transparent)]
    Conversion(#[from] FileConvertError),
    #[error("could not resolve the replacement backing file")]
    Backing(#[source] io::Error),
    #[error("the replacement backing path now refers to a different file")]
    BackingChanged,
    #[error("the replacement backing path is not a local QCOW2 filename")]
    BackingPath,
    #[error(transparent)]
    BackingName(#[from] CreationFault),
    #[error("could not open the staged overlay and its replacement backing file")]
    OpenStaged(#[source] FileImageError),
    #[error("could not read the source disk")]
    ReadSource(#[source] FileConversionSourceFault),
    #[error("could not create, read, write, or flush the staged overlay")]
    Staged(#[from] WriteError<io::Error>),
    #[error("rebasing needs workspace for at least one byte from each disk")]
    WorkspaceEmpty,
}

/// Copy the active guest view from a read-only source into a new raw or
/// standalone QCOW2 image. Existing destinations are refused. Publish the
/// staged file only after all guest bytes and metadata have been synced.
/// On Unix, success includes syncing the parent directory after publication.
pub fn convert_file(
    path: &Path,
    selection: ImageSelection,
    destination: &Path,
    format: DiskFormat,
    scratch: &mut [u8],
) -> Result<CopyReport, FileConvertError> {
    require_new_destination(destination)?;
    let source = ConversionSource::open(path, selection)?;
    publish_conversion(source, destination, format, scratch)
}

/// Publish a new sparse overlay whose active bytes match the source, using
/// the specified backing file. The source and its snapshots remain usable
/// while the new overlay is staged and after it is published.
/// Coordinate external renames of the replacement graph during publication.
pub fn rebase_qcow2_to(
    source: &Path,
    selection: ImageSelection,
    destination: &Path,
    replacement_backing: &Path,
    format: DiskFormat,
    scratch: &mut [u8],
) -> Result<ByteCount, FileRebaseError> {
    require_new_destination(destination)?;
    let mut source = ConversionSource::open(source, selection)?;
    let (source_bytes, backing_bytes) = scratch.split_at_mut(scratch.len() / 2);
    let capacity = source.capacity();
    if source_bytes.is_empty() && capacity.bytes() != 0 {
        return Err(FileRebaseError::WorkspaceEmpty);
    }
    let backing_path = replacement_backing
        .canonicalize()
        .map_err(FileRebaseError::Backing)?;
    #[cfg(unix)]
    let name = std::os::unix::ffi::OsStrExt::as_bytes(backing_path.as_os_str());
    #[cfg(not(unix))]
    let name = backing_path
        .to_str()
        .ok_or(FileRebaseError::BackingPath)?
        .as_bytes();
    #[cfg(windows)]
    let name = name
        .strip_prefix(br"\\?\")
        .filter(|path| path.get(1) == Some(&b':') && path[0].is_ascii_alphabetic())
        .unwrap_or(name);
    if !cfg!(windows) && name.contains(&b':') {
        return Err(FileRebaseError::BackingPath);
    }
    let expected = graph::open_regular(&backing_path, DiskAccess::ReadOnly)
        .map_err(FileRebaseError::Backing)?;
    let format = match format {
        DiskFormat::Qcow2 => BackingFormat::Qcow2,
        DiskFormat::Raw => BackingFormat::Raw,
    };
    let backing = BackingFile::new(name, format)?;
    let folder = parent_directory(destination);
    let directory =
        PublicationDirectory::open(folder).map_err(|source| FileConvertError::Stage { source })?;
    let temporary = tempfile::NamedTempFile::new_in(folder)
        .map_err(|source| FileConvertError::Stage { source })?;
    let file = temporary
        .as_file()
        .try_clone()
        .map_err(|source| FileConvertError::Stage { source })?;
    let options = CreateOptions::new(capacity);
    let store = create_backed(FileStore::new(file), options, backing)?;
    let graph::BoundHostedImage { image, paths } =
        graph::resolve_bound(temporary.path(), store, None).map_err(FileRebaseError::OpenStaged)?;
    if !image
        .auxiliary()
        .matches_direct_backing(&expected)
        .map_err(FileRebaseError::Backing)?
    {
        return Err(FileRebaseError::BackingChanged);
    }
    let mut overlay = WritableImage::open_file_image(image, folder)?;
    let width = source_bytes.len() as u64;
    let cluster = options.layout().cluster_size().bytes();
    let mut written = 0;
    let mut cursor = 0;
    while cursor < capacity.bytes() {
        let count = (capacity.bytes() - cursor)
            .min(cluster - cursor % cluster)
            .min(width) as usize;
        let at = GuestOffset::from_bytes(cursor);
        let source_bytes = &mut source_bytes[..count];
        let backing_bytes = &mut backing_bytes[..count];
        source
            .read(at, source_bytes)
            .map_err(FileRebaseError::ReadSource)?;
        overlay.read(at, backing_bytes)?;
        if source_bytes != backing_bytes {
            overlay.write(at, source_bytes)?;
            written += count as u64;
        }
        cursor += count as u64;
    }
    overlay.flush()?;
    paths.verify().map_err(FileRebaseError::Backing)?;
    persist_conversion(temporary, destination, &directory)?;
    Ok(ByteCount::from_bytes(written))
}

/// Copy the saved disk bytes of an internal snapshot into a new image. The
/// source checkpoint and its machine-state stream remain in the original file.
pub fn convert_snapshot(
    path: &Path,
    key: SnapshotKey<'_>,
    destination: &Path,
    format: DiskFormat,
    scratch: &mut [u8],
) -> Result<CopyReport, FileConvertError> {
    require_new_destination(destination)?;
    let source = open_snapshot_reader(path, key, ViewSize::Saved)
        .map_err(|source| FileConvertError::OpenSource { source })?;
    convert_open_snapshot(source, destination, format, scratch)
}

/// Export the saved guest bytes from an already leased snapshot.
pub fn convert_open_snapshot(
    source: QcowSnapshot,
    destination: &Path,
    format: DiskFormat,
    scratch: &mut [u8],
) -> Result<CopyReport, FileConvertError> {
    require_new_destination(destination)?;
    publish_conversion(
        ConversionSource::Image(Attachment::own_read_only(source)),
        destination,
        format,
        scratch,
    )
}

fn require_new_destination(destination: &Path) -> Result<(), FileConvertError> {
    match fs::symlink_metadata(destination) {
        Ok(_) => {
            return Err(FileConvertError::DestinationExists {
                path: destination.to_path_buf(),
            });
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(FileConvertError::InspectDestination {
                path: destination.to_path_buf(),
                source,
            });
        }
    }

    Ok(())
}

fn publish_conversion(
    mut source: ConversionSource,
    destination: &Path,
    format: DiskFormat,
    scratch: &mut [u8],
) -> Result<CopyReport, FileConvertError> {
    let folder = parent_directory(destination);
    let directory =
        PublicationDirectory::open(folder).map_err(|source| FileConvertError::Stage { source })?;
    let temporary = tempfile::NamedTempFile::new_in(folder)
        .map_err(|source| FileConvertError::Stage { source })?;
    let file = temporary
        .as_file()
        .try_clone()
        .map_err(|source| FileConvertError::Stage { source })?;
    let report = convert_to_file(&mut source, file, format, scratch)?;
    persist_conversion(temporary, destination, &directory)?;
    Ok(report)
}

fn persist_conversion(
    temporary: tempfile::NamedTempFile,
    destination: &Path,
    directory: &PublicationDirectory,
) -> Result<(), FileConvertError> {
    let folder = parent_directory(destination);
    if !directory
        .matches(folder)
        .map_err(|source| FileConvertError::InspectDestination {
            path: destination.to_path_buf(),
            source,
        })?
    {
        return Err(FileConvertError::DestinationChanged {
            path: destination.to_path_buf(),
        });
    }
    temporary.persist_noclobber(destination).map_err(|error| {
        if error.error.kind() == io::ErrorKind::AlreadyExists {
            FileConvertError::DestinationExists {
                path: destination.to_path_buf(),
            }
        } else {
            FileConvertError::Publish {
                path: destination.to_path_buf(),
                source: error.error,
            }
        }
    })?;
    directory
        .sync()
        .map_err(|source| FileConvertError::SyncDirectory {
            path: destination.to_path_buf(),
            source,
        })?;
    Ok(())
}

fn convert_to_file(
    source: &mut ConversionSource,
    file: File,
    format: DiskFormat,
    scratch: &mut [u8],
) -> Result<CopyReport, FileConvertError> {
    let store = FileStore::new(file);
    match format {
        DiskFormat::Raw => Ok(flatten_raw(source, store, scratch)?.report()),
        DiskFormat::Qcow2 => {
            let options = CreateOptions::new(source.capacity());
            Ok(flatten_qcow2(source, store, options, scratch)?.report())
        }
    }
}

enum ConversionSource {
    Raw(RawDisk<FileStore>),
    Image(Attachment),
}

impl ConversionSource {
    fn open(path: &Path, selection: ImageSelection) -> Result<Self, FileConvertError> {
        let image = open_as(path, DiskAccess::ReadOnly, selection)
            .map_err(|source| FileConvertError::OpenSource { source })?;
        Ok(match image {
            FileImage::Raw(file) => Self::Raw(
                RawDisk::open(FileStore::new(file))
                    .map_err(|source| FileConvertError::OpenRawSource { source })?,
            ),
            FileImage::Qcow2(attachment) => Self::Image(attachment),
        })
    }
}

impl ReadDisk for ConversionSource {
    type Error = FileConversionSourceFault;

    fn capacity(&self) -> GuestCapacity {
        match self {
            Self::Raw(disk) => disk.capacity(),
            Self::Image(disk) => disk.capacity(),
        }
    }

    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        match self {
            Self::Raw(disk) => disk.read(at, out).map_err(Into::into),
            Self::Image(disk) => disk.read(at, out).map_err(Into::into),
        }
    }
}
