use std::fs::{self, File};
use std::io;
use std::path::Path;

pub(super) fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(super) struct PublicationDirectory {
    #[cfg(unix)]
    directory: File,
    #[cfg(windows)]
    directory: same_file::Handle,
}

impl PublicationDirectory {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        #[cfg(not(any(unix, windows)))]
        let _ = path;
        Ok(Self {
            #[cfg(unix)]
            directory: File::open(path)?,
            #[cfg(windows)]
            directory: same_file::Handle::from_path(path)?,
        })
    }

    pub(super) fn matches(&self, path: &Path) -> io::Result<bool> {
        #[cfg(unix)]
        {
            Ok(same_metadata(
                &self.directory.metadata()?,
                &fs::metadata(path)?,
            ))
        }
        #[cfg(windows)]
        return Ok(self.directory == same_file::Handle::from_path(path)?);

        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            Ok(true)
        }
    }

    pub(super) fn sync(&self) -> io::Result<()> {
        #[cfg(unix)]
        self.directory.sync_all()?;
        Ok(())
    }
}

pub(super) fn replacement_matches(path: &Path, previous: &File) -> io::Result<bool> {
    let current = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };

    #[cfg(unix)]
    return Ok(same_metadata(&previous.metadata()?, &current));

    #[cfg(not(unix))]
    {
        let _ = current;
        same_file(previous, &File::open(path)?)
    }
}

#[cfg(unix)]
fn same_metadata(first: &fs::Metadata, second: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;

    first.dev() == second.dev() && first.ino() == second.ino()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn replacement_requires_the_original_regular_file() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("disk.qcow2");
        let original = directory.path().join("original.qcow2");
        fs::write(&destination, b"original").unwrap();
        let previous = File::open(&destination).unwrap();
        assert!(replacement_matches(&destination, &previous).unwrap());

        fs::rename(&destination, &original).unwrap();
        assert!(!replacement_matches(&destination, &previous).unwrap());
        std::os::unix::fs::symlink(&original, &destination).unwrap();
        assert!(!replacement_matches(&destination, &previous).unwrap());

        fs::remove_file(&destination).unwrap();
        fs::write(&destination, b"replacement").unwrap();
        assert!(!replacement_matches(&destination, &previous).unwrap());
        assert_eq!(fs::read(&destination).unwrap(), b"replacement");
    }
}

pub(super) fn same_file(first: &File, second: &File) -> io::Result<bool> {
    #[cfg(unix)]
    return Ok(same_metadata(&first.metadata()?, &second.metadata()?));

    #[cfg(windows)]
    return Ok(same_file::Handle::from_file(first.try_clone()?)?
        == same_file::Handle::from_file(second.try_clone()?)?);

    #[cfg(not(any(unix, windows)))]
    {
        let _ = (first, second);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}
