use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use super::graph::{GraphEdge, GraphFault, lease_overlay_backing, open_regular, referenced_path};
use super::publication::{PublicationDirectory, parent_directory, replacement_matches, same_file};
use super::{FileImageError, lock};
use crate::disk::DiskAccess;
use crate::qcow2::write::{
    self, CreateOptions, ExternalDataOptions, ExternalDataPolicy, Preallocation,
};
use crate::storage::FileStore;

#[derive(Debug, thiserror::Error)]
pub enum ExternalCreateError {
    #[error(transparent)]
    Image(#[from] FileImageError),
    #[error(transparent)]
    Reference(#[from] GraphFault),
    #[error("could not access external image path {path:?}")]
    Path { path: PathBuf, source: io::Error },
    #[error("the metadata, external data and backing paths must be distinct")]
    AliasedPath,
    #[error("could not remove the published data file {path:?} after metadata publication failed")]
    Cleanup {
        path: PathBuf,
        #[source]
        source: io::Error,
        publication: FileImageError,
    },
}

/// Create QCOW2 metadata and either create or keep its local external data file.
/// The metadata path must be new. A new data file is published and synced
/// before its metadata file. Coordinate external renames of the paths and
/// their parent directories during creation. A kept file can grow before
/// publication. `KeepAndZeroPadding` can also clear its padding during staging.
/// Relative data paths resolve beside the metadata image. The header records
/// the absolute path so QEMU can open it from another working directory.
pub fn create_external(
    path: &Path,
    options: CreateOptions,
    external: ExternalDataOptions<'_>,
    preallocation: Preallocation,
) -> Result<(), ExternalCreateError> {
    let data_path = referenced_path(path, external.name(), GraphEdge::ExternalData)?;
    let data_path =
        std::path::absolute(&data_path).map_err(|source| path_error(&data_path, source))?;
    let data_name = data_path.as_os_str().as_encoded_bytes();
    referenced_path(path, data_name, GraphEdge::ExternalData)?;
    let external = external
        .with_name(data_name)
        .map_err(|fault| FileImageError::Create {
            source: fault.into(),
        })?;
    write::measure_external(options, external, preallocation).map_err(|fault| {
        FileImageError::Create {
            source: fault.into(),
        }
    })?;

    let image_destination = normalized_path(path)?;
    let data_destination = normalized_path(&data_path)?;
    if image_destination == data_destination {
        return Err(ExternalCreateError::AliasedPath);
    }
    let image = NewFile::stage(path)?;
    let data = match external.policy() {
        ExternalDataPolicy::CreateNew => DataFile::New(NewFile::stage(&data_path)?),
        ExternalDataPolicy::Keep | ExternalDataPolicy::KeepAndZeroPadding => {
            let file = open_regular(&data_path, DiskAccess::ReadWrite)
                .map_err(|source| path_error(&data_path, source))?;
            DataFile::Existing(file)
        }
    };
    let data_store = FileStore::new(data.file().try_clone().map_err(stage_error)?);
    let backing = if let Some((name, format)) = external.backing_reference() {
        let backing = referenced_path(path, name, GraphEdge::Backing)?;
        if normalized_path(&backing)
            .is_ok_and(|path| path == image_destination || path == data_destination)
        {
            return Err(ExternalCreateError::AliasedPath);
        }
        match lease_overlay_backing(&backing, format, &data_path, &data_store) {
            Ok(lease) => Some(lease),
            Err(FileImageError::Graph(GraphFault::Alias { .. })) => {
                return Err(ExternalCreateError::AliasedPath);
            }
            Err(source) => return Err(source.into()),
        }
    } else {
        None
    };
    if let DataFile::Existing(file) = &data {
        lock(file, DiskAccess::ReadWrite)?;
    }
    if let Some(backing) = &backing {
        backing.paths.verify().map_err(publish_error)?;
    }
    write::create_external(
        FileStore::new(image.file().try_clone().map_err(stage_error)?),
        data_store,
        options,
        external,
        preallocation,
    )
    .map_err(|source| FileImageError::Create { source })?;

    image.verify()?;
    if let Some(backing) = &backing {
        backing.paths.verify().map_err(publish_error)?;
    }
    let (created, _kept_lock) = match data {
        DataFile::New(data) => (Some(data.publish()?), None),
        DataFile::Existing(file) => {
            let current = open_regular(&data_path, DiskAccess::ReadOnly)
                .map_err(|source| path_error(&data_path, source))?;
            if !same_file(&file, &current).map_err(|source| path_error(&data_path, source))? {
                return Err(FileImageError::DestinationChanged.into());
            }
            (None, Some(file))
        }
    };
    let result = (|| {
        if let Some(data) = &created {
            data.sync()?;
        }
        image.publish()
    })();
    let published = match result {
        Ok(image) => image,
        Err(publication) => {
            if let Some(data) = created {
                if let Err(source) = data.remove() {
                    return Err(ExternalCreateError::Cleanup {
                        path: data_path,
                        source,
                        publication,
                    });
                }
            }
            return Err(publication.into());
        }
    };
    published.sync()?;
    Ok(())
}

enum DataFile<'a> {
    New(NewFile<'a>),
    Existing(File),
}

impl DataFile<'_> {
    fn file(&self) -> &File {
        match self {
            Self::New(file) => file.file(),
            Self::Existing(file) => file,
        }
    }
}

struct NewFile<'a> {
    path: &'a Path,
    folder: PublicationDirectory,
    staged: tempfile::NamedTempFile,
}

impl<'a> NewFile<'a> {
    fn stage(path: &'a Path) -> Result<Self, FileImageError> {
        let parent = parent_directory(path);
        let folder = PublicationDirectory::open(parent).map_err(stage_error)?;
        let staged = tempfile::NamedTempFile::new_in(parent).map_err(stage_error)?;
        lock(staged.as_file(), DiskAccess::ReadWrite)?;
        let destination = Self {
            path,
            folder,
            staged,
        };
        destination.verify()?;
        Ok(destination)
    }

    fn file(&self) -> &File {
        self.staged.as_file()
    }

    fn verify(&self) -> Result<(), FileImageError> {
        if !self
            .folder
            .matches(parent_directory(self.path))
            .map_err(publish_error)?
        {
            return Err(FileImageError::DestinationChanged);
        }
        match fs::symlink_metadata(self.path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(publish_error(source)),
            Ok(_) => Err(publish_error(io::ErrorKind::AlreadyExists.into())),
        }
    }

    fn publish(self) -> Result<PublishedFile<'a>, FileImageError> {
        self.verify()?;
        let file = self
            .staged
            .persist_noclobber(self.path)
            .map_err(|error| publish_error(error.error))?;
        Ok(PublishedFile {
            path: self.path,
            folder: self.folder,
            file,
        })
    }
}

struct PublishedFile<'a> {
    path: &'a Path,
    folder: PublicationDirectory,
    file: File,
}

impl PublishedFile<'_> {
    fn sync(&self) -> Result<(), FileImageError> {
        self.folder
            .sync()
            .map_err(|source| FileImageError::SyncDirectory { source })
    }

    fn remove(&self) -> io::Result<()> {
        if self.folder.matches(parent_directory(self.path))?
            && replacement_matches(self.path, &self.file)?
        {
            fs::remove_file(self.path)?;
            self.folder.sync()?;
        }
        Ok(())
    }
}

fn normalized_path(path: &Path) -> Result<PathBuf, ExternalCreateError> {
    let name = path
        .file_name()
        .ok_or_else(|| path_error(path, io::ErrorKind::InvalidInput.into()))?;
    Ok(fs::canonicalize(parent_directory(path))
        .map_err(|source| path_error(path, source))?
        .join(name))
}

fn path_error(path: &Path, source: io::Error) -> ExternalCreateError {
    ExternalCreateError::Path {
        path: path.to_path_buf(),
        source,
    }
}

fn stage_error(source: io::Error) -> FileImageError {
    FileImageError::Stage { source }
}

fn publish_error(source: io::Error) -> FileImageError {
    FileImageError::Publish { source }
}
