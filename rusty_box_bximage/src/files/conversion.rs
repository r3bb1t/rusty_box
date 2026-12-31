use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use super::publication::{PublicationDirectory, parent_directory};
use super::{
    DiskFormat, FileImage, FileImageError, ImageSelection, QcowSnapshot, open_as,
    open_snapshot_reader,
};
use crate::conversion::{
    CopyReport, QcowConversionError, RawConversionError, flatten_qcow2, flatten_raw,
};
use crate::disk::{Attachment, AttachmentError, DiskAccess, GuestCapacity, GuestOffset, ReadDisk};
use crate::qcow2::write::CreateOptions;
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

    let image = open_as(path, DiskAccess::ReadOnly, selection)
        .map_err(|source| FileConvertError::OpenSource { source })?;
    let source = match image {
        FileImage::Raw(file) => ConversionSource::Raw(
            RawDisk::open(FileStore::new(file))
                .map_err(|source| FileConvertError::OpenRawSource { source })?,
        ),
        FileImage::Qcow2(attachment) => ConversionSource::Image(attachment),
    };

    publish_conversion(source, destination, format, scratch)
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
    Ok(report)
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
