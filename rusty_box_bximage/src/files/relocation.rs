use std::borrow::ToOwned;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::graph::{self, HostedImage};
use super::publication::{PublicationDirectory, parent_directory, replacement_matches};
use super::{DiskFormat, FileImageError, ImageSelection, lock, open_handle, selected};
use crate::disk::DiskAccess;
use crate::storage::FileStore;

#[derive(Debug, thiserror::Error)]
pub enum DiskMoveError {
    #[error("could not access disk path {path:?}")]
    Path { path: PathBuf, source: io::Error },
    #[error("the source disk {path:?} must be a regular file")]
    SourceKind { path: PathBuf },
    #[error("a file already exists at {path:?}")]
    DestinationExists { path: PathBuf },
    #[error("the move would change which backing or external data files the image uses")]
    DependenciesChanged,
    #[error("could not verify the disk and its dependencies")]
    Image(#[from] FileImageError),
    #[error("could not publish the disk at {path:?}")]
    Publish { path: PathBuf, source: io::Error },
    #[error("the file or directory at {path:?} changed during the move")]
    PathChanged { path: PathBuf },
    #[error("could not sync {path:?}")]
    Sync { path: PathBuf, source: io::Error },
    #[error("could not remove the disk at {path:?}")]
    Remove { path: PathBuf, source: io::Error },
}

/// Both names remain usable while the caller saves the new disk path. Dropping
/// this value releases the locks and preserves both names.
pub struct StagedDiskMove {
    source: PathBuf,
    destination: PathBuf,
    source_file: File,
    destination_file: Option<File>,
    source_directory: PublicationDirectory,
    destination_directory: PublicationDirectory,
    format: DiskFormat,
    _dependencies: Option<(HostedImage, HostedImage)>,
}

impl StagedDiskMove {
    pub fn destination(&self) -> &Path {
        &self.destination
    }

    pub fn format(&self) -> DiskFormat {
        self.format
    }

    /// Remove the original name after the caller has durably saved the new one.
    pub fn finish(self) -> Result<(), DiskMoveError> {
        self.verify_destination()?;
        remove_disk(&self.source, &self.source_file, &self.source_directory)
    }

    /// Remove the published name when saving the configuration fails.
    pub fn cancel(self) -> Result<(), DiskMoveError> {
        verify_path(&self.source, &self.source_file, &self.source_directory)?;
        remove_disk(
            &self.destination,
            self.destination_file.as_ref().unwrap_or(&self.source_file),
            &self.destination_directory,
        )
    }

    pub fn verify_destination(&self) -> Result<(), DiskMoveError> {
        verify_path(
            &self.destination,
            self.destination_file.as_ref().unwrap_or(&self.source_file),
            &self.destination_directory,
        )
    }
}

/// Publish an identical disk at a new path without replacing any existing
/// destination. Keep the original file locked and named until the caller has
/// saved the new configuration.
pub fn stage_disk_move(
    source: &Path,
    destination: &Path,
    selection: ImageSelection,
) -> Result<StagedDiskMove, DiskMoveError> {
    let source = canonical_parent(source)?;
    let destination = canonical_parent(destination)?;
    let metadata = fs::symlink_metadata(&source).map_err(|error| path_error(&source, error))?;
    if !metadata.is_file() {
        return Err(DiskMoveError::SourceKind { path: source });
    }
    match fs::symlink_metadata(&destination) {
        Ok(_) => return Err(DiskMoveError::DestinationExists { path: destination }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(path_error(&destination, error)),
    }
    let source_directory = open_directory(&source)?;
    let destination_directory = open_directory(&destination)?;
    let file =
        open_handle(&source, DiskAccess::ReadWrite).map_err(|error| path_error(&source, error))?;
    lock(&file, DiskAccess::ReadWrite)?;
    verify_path(&source, &file, &source_directory)?;

    let clone_store = || {
        file.try_clone()
            .map(FileStore::new)
            .map_err(|error| path_error(&source, error))
    };
    let format = selected(&source, &mut clone_store()?, selection)?;
    let dependencies = match format {
        DiskFormat::Raw => None,
        DiskFormat::Qcow2 => Some(
            graph::resolve_relocation(&source, &destination, clone_store()?, clone_store()?)?
                .ok_or(DiskMoveError::DependenciesChanged)?,
        ),
    };
    file.sync_all()
        .map_err(|source_error| DiskMoveError::Sync {
            path: source.clone(),
            source: source_error,
        })?;
    verify_path(&source, &file, &source_directory)?;
    verify_directory(&destination, &destination_directory)?;

    let destination_file = match fs::hard_link(&source, &destination) {
        Ok(()) => None,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(DiskMoveError::DestinationExists { path: destination });
        }
        Err(_) => Some(copy_to_destination(
            &file,
            &destination,
            &destination_directory,
        )?),
    };
    let staged = StagedDiskMove {
        source,
        destination,
        source_file: file,
        destination_file,
        source_directory,
        destination_directory,
        format,
        _dependencies: dependencies,
    };
    staged.verify_destination()?;
    sync_directory(&staged.destination, &staged.destination_directory)?;
    Ok(staged)
}

fn copy_to_destination(
    source: &File,
    destination: &Path,
    directory: &PublicationDirectory,
) -> Result<File, DiskMoveError> {
    let publish_error = |source| DiskMoveError::Publish {
        path: destination.to_owned(),
        source,
    };
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent_directory(destination)).map_err(publish_error)?;
    let file = temporary.as_file_mut();
    copy_sparse(source, file).map_err(publish_error)?;
    let permissions = source.metadata().map_err(publish_error)?.permissions();
    file.set_permissions(permissions).map_err(publish_error)?;
    file.sync_all().map_err(publish_error)?;
    lock(file, DiskAccess::ReadWrite)?;
    verify_directory(destination, directory)?;
    temporary.persist_noclobber(destination).map_err(|error| {
        if error.error.kind() == io::ErrorKind::AlreadyExists {
            DiskMoveError::DestinationExists {
                path: destination.to_owned(),
            }
        } else {
            publish_error(error.error)
        }
    })
}

pub(super) fn copy_sparse(mut source: &File, destination: &mut File) -> io::Result<()> {
    let length = source.metadata()?.len();
    source.seek(SeekFrom::Start(0))?;
    let mut remaining = length;
    let mut buffer = std::vec![0; 128 * 1024];
    while remaining != 0 {
        let length = remaining.min(buffer.len() as u64) as usize;
        let chunk = &mut buffer[..length];
        source.read_exact(chunk)?;
        if chunk.iter().all(|&byte| byte == 0) {
            destination.seek(SeekFrom::Current(length as i64))?;
        } else {
            destination.write_all(chunk)?;
        }
        remaining -= length as u64;
    }
    destination.set_len(length)
}

fn remove_disk(
    path: &Path,
    file: &File,
    directory: &PublicationDirectory,
) -> Result<(), DiskMoveError> {
    verify_path(path, file, directory)?;
    fs::remove_file(path).map_err(|source| DiskMoveError::Remove {
        path: path.to_owned(),
        source,
    })?;
    sync_directory(path, directory)
}

fn verify_path(
    path: &Path,
    file: &File,
    directory: &PublicationDirectory,
) -> Result<(), DiskMoveError> {
    verify_directory(path, directory)?;
    if !replacement_matches(path, file).map_err(|error| path_error(path, error))? {
        return Err(DiskMoveError::PathChanged {
            path: path.to_owned(),
        });
    }
    Ok(())
}

fn verify_directory(path: &Path, directory: &PublicationDirectory) -> Result<(), DiskMoveError> {
    let parent = parent_directory(path);
    if !directory
        .matches(parent)
        .map_err(|error| path_error(parent, error))?
    {
        return Err(DiskMoveError::PathChanged {
            path: parent.to_owned(),
        });
    }
    Ok(())
}

fn sync_directory(path: &Path, directory: &PublicationDirectory) -> Result<(), DiskMoveError> {
    directory.sync().map_err(|source| DiskMoveError::Sync {
        path: parent_directory(path).to_owned(),
        source,
    })
}

fn open_directory(path: &Path) -> Result<PublicationDirectory, DiskMoveError> {
    let parent = parent_directory(path);
    PublicationDirectory::open(parent).map_err(|error| path_error(parent, error))
}

fn canonical_parent(path: &Path) -> Result<PathBuf, DiskMoveError> {
    let name = path
        .file_name()
        .ok_or_else(|| path_error(path, io::Error::from(io::ErrorKind::InvalidInput)))?;
    let parent = parent_directory(path);
    let folder = parent
        .canonicalize()
        .map_err(|error| path_error(parent, error))?;
    Ok(folder.join(name))
}

fn path_error(path: &Path, source: io::Error) -> DiskMoveError {
    DiskMoveError::Path {
        path: path.to_owned(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_fallback_keeps_the_bytes_and_trailing_hole() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("moved.img");
        let mut source = tempfile::tempfile().unwrap();
        let length = 1024 * 1024;
        source.set_len(length).unwrap();
        source.seek(SeekFrom::Start(262_144)).unwrap();
        source.write_all(&[0x5C; 512]).unwrap();

        let directory = open_directory(&destination).unwrap();
        let copied = copy_to_destination(&source, &destination, &directory).unwrap();
        assert_eq!(copied.metadata().unwrap().len(), length);
        let mut expected = std::vec![0; length as usize];
        expected[262_144..262_656].fill(0x5C);
        assert_eq!(fs::read(destination).unwrap(), expected);
    }
}
