use std::boxed::Box;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::vec::Vec;

use super::{
    DiskFormat, FileImageError, QcowFileWriter, detect, lock, parent_directory, same_file,
};
use crate::disk::{ByteCount, DiskAccess, GuestCapacity, GuestOffset, ReadDisk, WriteDisk};
use crate::qcow2::write::{BackingFormat, CommitAuxiliary, CommitFault, WritableImage, WriteError};
use crate::qcow2::{Auxiliary, DataFile, FileSpan, Header, Image, OwnedCompression, QcowError};
use crate::storage::{FileLength, FileOffset, FileStore, ReadStore, WriteStore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphEdge {
    Backing,
    ExternalData,
}

/// A file reached while resolving the active QCOW2 disk graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedGraphFile {
    path: PathBuf,
    edge: Option<GraphEdge>,
    length: FileLength,
    allocated: Option<ByteCount>,
}

impl HostedGraphFile {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The reference leading to this file, or `None` for the top image.
    pub const fn edge(&self) -> Option<GraphEdge> {
        self.edge
    }

    pub const fn length(&self) -> FileLength {
        self.length
    }

    /// Filesystem allocation, including metadata, when reported by the host.
    pub const fn allocated(&self) -> Option<ByteCount> {
        self.allocated
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainDepth(u8);

impl ChainDepth {
    pub const MAX: Self = Self(32);

    pub const fn levels(self) -> u8 {
        self.0
    }

    fn next(self) -> Option<Self> {
        (self.0 < Self::MAX.0).then_some(Self(self.0 + 1))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GraphFault {
    #[error("image references a non-file path through {edge:?}")]
    NonFileName { edge: GraphEdge },
    #[error("image references an empty path through {edge:?}")]
    EmptyName { edge: GraphEdge },
    #[error("external data filename is missing from the header")]
    ExternalNameMissing,
    #[error("unrecognized backing format {name:?}")]
    BackingFormat { name: Vec<u8> },
    #[error("the backing at {} should be {expected:?}, found {actual:?}", path.display())]
    FormatMismatch {
        path: PathBuf,
        expected: DiskFormat,
        actual: DiskFormat,
    },
    #[error("the image chain exceeds {limit:?}")]
    Depth { limit: ChainDepth },
    #[error("the disk chain references the same file twice at {}", path.display())]
    Alias { path: PathBuf },
    #[error("the selected commit target is not the backing file at {}", path.display())]
    CommitTargetMismatch { path: PathBuf },
    #[error("the path {} no longer refers to the leased disk file", path.display())]
    FileReplaced { path: PathBuf },
    #[error("could not read image reference for {edge:?}")]
    ReadReference {
        edge: GraphEdge,
        #[source]
        source: io::Error,
    },
    #[error("could not open {edge:?} image file {}", path.display())]
    OpenReference {
        edge: GraphEdge,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("could not identify image file {}", path.display())]
    Identity {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("raw backing size {length:?} cannot be rounded to a whole sector")]
    RawSize { length: FileLength },
}

#[derive(Debug, thiserror::Error)]
pub enum GraphReadFault {
    #[error("no backing disk was resolved")]
    NoBacking,
    #[error("no external data file was resolved")]
    NoDataFile,
    #[error("could not read the raw backing at {at:?}")]
    RawBacking {
        at: FileOffset,
        #[source]
        source: io::Error,
    },
    #[error("could not read an external data file at {at:?}")]
    ExternalData {
        at: FileOffset,
        #[source]
        source: io::Error,
    },
    #[error("could not read a QCOW2 backing image")]
    QcowBacking(#[source] Box<QcowError<io::Error, Self>>),
    #[error("could not read the QCOW2 commit target")]
    WritableBacking(#[source] Box<WriteError<io::Error>>),
}

#[cfg(unix)]
#[derive(PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

#[cfg(windows)]
type FileIdentity = same_file::Handle;

#[cfg(not(any(unix, windows)))]
#[derive(PartialEq, Eq)]
struct FileIdentity(PathBuf);

fn identity(store: &FileStore, path: &Path) -> Result<FileIdentity, GraphFault> {
    let source_fault = |source| GraphFault::Identity {
        path: path.to_path_buf(),
        source,
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = store.file().metadata().map_err(source_fault)?;
        Ok(FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    #[cfg(windows)]
    return store
        .file()
        .try_clone()
        .and_then(same_file::Handle::from_file)
        .map_err(source_fault);

    #[cfg(not(any(unix, windows)))]
    {
        let _ = store;
        path.canonicalize().map(FileIdentity).map_err(source_fault)
    }
}

pub(super) type HostedImage = Image<FileStore, HostedAux, OwnedCompression>;
type ReadError = QcowError<io::Error, GraphReadFault>;

enum Backing {
    Raw(RawBacking),
    Qcow(Box<HostedImage>),
    WritableQcow(Box<QcowFileWriter>),
}

struct RawBacking {
    store: FileStore,
    length: FileLength,
    capacity: GuestCapacity,
    access: DiskAccess,
}

impl RawBacking {
    fn new(store: FileStore, path: &Path, access: DiskAccess) -> Result<Self, GraphFault> {
        let length = store.length().map_err(|source| GraphFault::Identity {
            path: path.to_path_buf(),
            source,
        })?;
        let capacity = length
            .bytes()
            .checked_next_multiple_of(512)
            .and_then(|bytes| GuestCapacity::from_bytes(bytes).ok())
            .ok_or(GraphFault::RawSize { length })?;
        Ok(Self {
            store,
            length,
            capacity,
            access,
        })
    }

    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), GraphReadFault> {
        let prefix = self
            .length
            .bytes()
            .saturating_sub(at.bytes())
            .min(out.len() as u64) as usize;
        if prefix == 0 {
            out.fill(0);
            return Ok(());
        }
        let offset = FileOffset::from_bytes(at.bytes());
        self.store
            .read_exact_at(offset, &mut out[..prefix])
            .map_err(|source| GraphReadFault::RawBacking { at: offset, source })?;
        out[prefix..].fill(0);
        Ok(())
    }
}

struct DataFileSource {
    store: FileStore,
    length: FileLength,
    access: DiskAccess,
}

pub struct HostedAux {
    backing: Option<Backing>,
    data_file: Option<DataFileSource>,
}

impl crate::qcow2::write::WritableAuxiliary<io::Error> for HostedAux {
    fn storage_error(error: Self::Error) -> io::Error {
        io::Error::other(error)
    }

    fn external_access(&self) -> DiskAccess {
        self.data_file
            .as_ref()
            .map_or(DiskAccess::ReadOnly, |source| source.access)
    }

    fn write_external(
        &mut self,
        offset: FileOffset,
        data: &[u8],
    ) -> Result<(), WriteError<io::Error>> {
        let data_file = self.data_writer()?;
        data_file
            .store
            .write_all_at(offset, data)
            .map_err(|source| WriteError::DataFileWrite { offset, source })?;
        data_file.length = data_file
            .length
            .max(FileLength::from_bytes(offset.bytes() + data.len() as u64));
        Ok(())
    }

    fn resize_external(&mut self, length: FileLength) -> Result<(), WriteError<io::Error>> {
        let data = self.data_writer()?;
        data.store
            .resize(length)
            .map_err(|source| WriteError::DataFileResize { length, source })?;
        data.length = length;
        Ok(())
    }

    fn flush_external(&mut self) -> Result<(), WriteError<io::Error>> {
        self.data_writer()?
            .store
            .flush()
            .map_err(WriteError::DataFileFlush)
    }
}

impl HostedAux {
    pub(super) fn matches_direct_backing(&self, expected: &File) -> io::Result<bool> {
        match &self.backing {
            Some(Backing::Raw(parent)) => same_file(parent.store.file(), expected),
            Some(Backing::Qcow(parent)) => same_file(parent.store.file(), expected),
            Some(Backing::WritableQcow(_)) | None => Ok(false),
        }
    }

    fn data_writer(&mut self) -> Result<&mut DataFileSource, WriteError<io::Error>> {
        self.data_file
            .as_mut()
            .filter(|source| source.access == DiskAccess::ReadWrite)
            .ok_or(crate::qcow2::write::WritableProfileFault::ExternalData.into())
    }
}

impl CommitAuxiliary<io::Error> for HostedAux {
    fn writable_backing_capacity(&self) -> Option<GuestCapacity> {
        match self.backing.as_ref()? {
            Backing::Raw(raw) if raw.access == DiskAccess::ReadWrite => Some(raw.capacity),
            Backing::WritableQcow(disk) => Some(disk.capacity()),
            Backing::Raw(_) | Backing::Qcow(_) => None,
        }
    }

    fn grow_backing(&mut self, capacity: GuestCapacity) -> Result<(), WriteError<io::Error>> {
        match self.backing.as_mut() {
            Some(Backing::Raw(raw)) if raw.access == DiskAccess::ReadWrite => {
                let length = FileLength::from_bytes(capacity.bytes());
                raw.store
                    .resize(length)
                    .map_err(|source| WriteError::BackingGrow { capacity, source })?;
                raw.length = length;
                raw.capacity = capacity;
                Ok(())
            }
            Some(Backing::WritableQcow(disk)) => {
                disk.resize(capacity)
                    .map_err(|source| WriteError::BackingGrow {
                        capacity,
                        source: io::Error::other(source),
                    })
            }
            _ => Err(CommitFault::BackingUnavailable.into()),
        }
    }

    fn write_backing(
        &mut self,
        offset: GuestOffset,
        bytes: &[u8],
    ) -> Result<(), WriteError<io::Error>> {
        match self.backing.as_mut() {
            Some(Backing::Raw(raw)) if raw.access == DiskAccess::ReadWrite => {
                raw.store
                    .write_all_at(FileOffset::from_bytes(offset.bytes()), bytes)
                    .map_err(|source| WriteError::BackingWrite { offset, source })?;
                raw.length = raw
                    .length
                    .max(FileLength::from_bytes(offset.bytes() + bytes.len() as u64));
                Ok(())
            }
            Some(Backing::WritableQcow(disk)) => {
                disk.write(offset, bytes)
                    .map_err(|source| WriteError::BackingWrite {
                        offset,
                        source: io::Error::other(source),
                    })
            }
            _ => Err(CommitFault::BackingUnavailable.into()),
        }
    }

    fn flush_backing(&mut self) -> Result<(), WriteError<io::Error>> {
        match self.backing.as_mut() {
            Some(Backing::Raw(raw)) if raw.access == DiskAccess::ReadWrite => {
                raw.store.flush().map_err(WriteError::BackingFlush)
            }
            Some(Backing::WritableQcow(disk)) => disk
                .flush()
                .map_err(|source| WriteError::BackingFlush(io::Error::other(source))),
            _ => Err(CommitFault::BackingUnavailable.into()),
        }
    }
}

impl Auxiliary for HostedAux {
    type Error = GraphReadFault;

    fn backing_capacity(&self) -> Option<GuestCapacity> {
        self.backing.as_ref().map(|backing| match backing {
            Backing::Raw(raw) => raw.capacity,
            Backing::Qcow(image) => image.capacity(),
            Backing::WritableQcow(image) => image.capacity(),
        })
    }

    fn external_length(&self) -> Option<FileLength> {
        self.data_file.as_ref().map(|source| source.length)
    }

    fn read_backing(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        match self.backing.as_mut().ok_or(GraphReadFault::NoBacking)? {
            Backing::Raw(raw) => raw.read(at, out),
            Backing::Qcow(image) => image
                .read(at, out)
                .map_err(|source: ReadError| GraphReadFault::QcowBacking(Box::new(source))),
            Backing::WritableQcow(image) => image
                .read(at, out)
                .map_err(|source| GraphReadFault::WritableBacking(Box::new(source))),
        }
    }

    fn read_external(&mut self, at: FileOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        let source = self.data_file.as_mut().ok_or(GraphReadFault::NoDataFile)?;
        source
            .store
            .read_exact_at(at, out)
            .map_err(|source| GraphReadFault::ExternalData { at, source })
    }
}

/// Resolve local backing and external data files before lending the image
/// to the guest. The chain is bounded and retains each inspected handle.
pub(super) fn resolve(path: &Path, store: FileStore) -> Result<HostedImage, FileImageError> {
    resolve_from(path, path, store, DiskAccess::ReadOnly).map(|(image, _)| image)
}

pub(super) fn resolve_writable(
    path: &Path,
    store: FileStore,
) -> Result<HostedImage, FileImageError> {
    resolve_from(path, path, store, DiskAccess::ReadWrite).map(|(image, _)| image)
}

pub(super) struct BoundHostedImage {
    pub(super) image: HostedImage,
    pub(super) paths: ImagePaths,
}

#[derive(Default)]
pub(super) struct ImagePaths(Vec<OpenedPath>);

struct OpenedPath {
    path: PathBuf,
    handle: File,
    edge: Option<GraphEdge>,
}

impl ImagePaths {
    pub(super) fn root(path: &Path, file: &File) -> io::Result<Self> {
        Ok(Self(std::vec![OpenedPath {
            path: path.to_path_buf(),
            handle: file.try_clone()?,
            edge: None,
        }]))
    }

    pub(super) fn files(&self) -> impl Iterator<Item = (Option<GraphEdge>, &File)> {
        self.0.iter().map(|binding| (binding.edge, &binding.handle))
    }

    pub(super) fn verify(&self) -> io::Result<()> {
        for binding in &self.0 {
            let current = open_regular(&binding.path, DiskAccess::ReadOnly)?;
            if !same_file(&binding.handle, &current)? {
                return Err(io::Error::other(GraphFault::FileReplaced {
                    path: binding.path.clone(),
                }));
            }
        }
        Ok(())
    }
}

pub(super) fn resolve_checkpoint(
    path: &Path,
    store: FileStore,
) -> Result<BoundHostedImage, FileImageError> {
    resolve_with_paths(path, store, DiskAccess::ReadOnly, None)
}

pub(super) fn resolve_bound(
    path: &Path,
    store: FileStore,
    commit_target: Option<&File>,
) -> Result<BoundHostedImage, FileImageError> {
    resolve_with_paths(path, store, DiskAccess::ReadWrite, commit_target)
}

fn resolve_with_paths(
    path: &Path,
    store: FileStore,
    access: DiskAccess,
    commit_target: Option<&File>,
) -> Result<BoundHostedImage, FileImageError> {
    let mut paths = ImagePaths::default();
    let mut files = ResolvedFiles {
        paths: Some(&mut paths),
        immutable: access == DiskAccess::ReadOnly,
        ..ResolvedFiles::default()
    };
    files.register(&store, path, None, access)?;
    let image = resolve_qcow(
        path,
        store,
        ChainDepth(1),
        &mut files,
        access,
        commit_target,
    )?;
    Ok(BoundHostedImage { image, paths })
}

pub(super) fn inspect(
    path: &Path,
    store: FileStore,
) -> Result<(HostedImage, Vec<HostedGraphFile>), FileImageError> {
    let mut report = Vec::new();
    let mut files = ResolvedFiles {
        report: Some(&mut report),
        ..ResolvedFiles::default()
    };
    files.register(&store, path, None, DiskAccess::ReadOnly)?;
    let image = resolve_qcow(
        path,
        store,
        ChainDepth(1),
        &mut files,
        DiskAccess::ReadOnly,
        None,
    )?;
    Ok((image, report))
}

fn resolve_from(
    opened_path: &Path,
    reference_base: &Path,
    store: FileStore,
    data_access: DiskAccess,
) -> Result<(HostedImage, Vec<FileIdentity>), FileImageError> {
    let mut files = ResolvedFiles::default();
    files.register(&store, opened_path, None, data_access)?;
    let image = resolve_qcow(
        reference_base,
        store,
        ChainDepth(1),
        &mut files,
        data_access,
        None,
    )?;
    Ok((image, files.identities))
}

/// Keep both sets of reference handles open while the caller publishes the move.
pub(super) fn resolve_relocation(
    source: &Path,
    destination: &Path,
    original: FileStore,
    candidate: FileStore,
) -> Result<Option<(HostedImage, HostedImage)>, FileImageError> {
    let (original, current) = resolve_from(source, source, original, DiskAccess::ReadOnly)?;
    let (candidate, relocated) =
        resolve_from(source, destination, candidate, DiskAccess::ReadOnly)?;
    // Both traversals start with the same root. Every later element identifies
    // a backing or external data file reached from its respective location.
    Ok((current[1..] == relocated[1..]).then_some((original, candidate)))
}

pub(super) fn contains_file(
    path: &Path,
    store: FileStore,
    target: &Path,
    target_store: &FileStore,
) -> Result<bool, FileImageError> {
    let target = identity(target_store, target)?;
    let (_image, files) = resolve_from(path, path, store, DiskAccess::ReadOnly)?;
    Ok(files.contains(&target))
}

pub(super) struct BackingGraphLease {
    pub(super) paths: ImagePaths,
    _backing: Backing,
}

/// The would-be data file may be reached anywhere in the backing graph.
/// Register it first so alias detection runs before acquiring a graph lock.
pub(super) fn lease_overlay_backing(
    path: &Path,
    format: BackingFormat,
    data_path: &Path,
    data: &FileStore,
) -> Result<BackingGraphLease, FileImageError> {
    let access = DiskAccess::ReadOnly;
    let mut paths = ImagePaths::default();
    let mut files = ResolvedFiles {
        identities: std::vec![identity(data, data_path)?],
        paths: Some(&mut paths),
        immutable: true,
        ..ResolvedFiles::default()
    };
    let expected = match format {
        BackingFormat::Detect => None,
        BackingFormat::Qcow2 => Some(DiskFormat::Qcow2),
        BackingFormat::Raw => Some(DiskFormat::Raw),
    };
    let mut parent = open_reference(path, GraphEdge::Backing, &mut files, access)?;
    let backing = match resolve_backing_format(path, &mut parent, expected)? {
        DiskFormat::Qcow2 => {
            let image = resolve_qcow(path, parent, ChainDepth(2), &mut files, access, None)?;
            Backing::Qcow(Box::new(image))
        }
        DiskFormat::Raw => Backing::Raw(RawBacking::new(parent, path, access)?),
    };
    Ok(BackingGraphLease {
        paths,
        _backing: backing,
    })
}

#[derive(Default)]
struct ResolvedFiles<'a> {
    identities: Vec<FileIdentity>,
    report: Option<&'a mut Vec<HostedGraphFile>>,
    paths: Option<&'a mut ImagePaths>,
    immutable: bool,
}

impl ResolvedFiles<'_> {
    fn register(
        &mut self,
        store: &FileStore,
        path: &Path,
        edge: Option<GraphEdge>,
        access: DiskAccess,
    ) -> Result<(), FileImageError> {
        let id = identity(store, path)?;
        if self.identities.contains(&id) {
            return Err(GraphFault::Alias {
                path: path.to_path_buf(),
            }
            .into());
        }
        self.identities.push(id);
        if edge.is_some() {
            if self.immutable {
                super::lock_immutable(store.file())?;
            } else {
                lock(store.file(), access)?;
            }
        }
        if let Some(paths) = &mut self.paths {
            let handle = store
                .file()
                .try_clone()
                .map_err(|source| FileImageError::Reopen { source })?;
            paths.0.push(OpenedPath {
                path: path.to_path_buf(),
                handle,
                edge,
            });
        }
        if let Some(report) = &mut self.report {
            let metadata = store
                .file()
                .metadata()
                .map_err(|source| GraphFault::Identity {
                    path: path.to_path_buf(),
                    source,
                })?;
            #[cfg(unix)]
            let allocated = {
                use std::os::unix::fs::MetadataExt;
                metadata
                    .blocks()
                    .checked_mul(512)
                    .map(ByteCount::from_bytes)
            };
            #[cfg(not(unix))]
            let allocated = None;
            report.push(HostedGraphFile {
                path: path.to_path_buf(),
                edge,
                length: FileLength::from_bytes(metadata.len()),
                allocated,
            });
        }
        Ok(())
    }
}

fn resolve_qcow(
    path: &Path,
    mut store: FileStore,
    depth: ChainDepth,
    files: &mut ResolvedFiles<'_>,
    data_access: DiskAccess,
    commit_target: Option<&File>,
) -> Result<HostedImage, FileImageError> {
    let header = Header::read(&mut store).map_err(|source| FileImageError::Inspect { source })?;
    if commit_target.is_some() && header.snapshot_count().get() != 0 {
        return Err(FileImageError::Commit {
            source: CommitFault::OverlayHasSnapshots.into(),
        });
    }

    let data_file = if header.data_file() != DataFile::Embedded {
        let span = header
            .external_name()
            .ok_or(GraphFault::ExternalNameMissing)?;
        let edge = GraphEdge::ExternalData;
        let target = referenced_path(path, &read_reference(&mut store, span, edge)?, edge)?;
        let data = open_reference(&target, edge, files, data_access)?;
        let length = data.length().map_err(|source| GraphFault::Identity {
            path: target,
            source,
        })?;
        Some(DataFileSource {
            store: data,
            length,
            access: data_access,
        })
    } else {
        None
    };

    let backing = if let Some(span) = header.backing_name() {
        let edge = GraphEdge::Backing;
        let name = read_reference(&mut store, span, edge)?;
        let target = referenced_path(path, &name, edge)?;
        let expected = header
            .backing_format()
            .map(|span| read_reference(&mut store, span, edge))
            .transpose()?
            .map(|name| match &name[..] {
                b"raw" => Ok(DiskFormat::Raw),
                b"qcow2" => Ok(DiskFormat::Qcow2),
                _ => Err(GraphFault::BackingFormat { name }),
            })
            .transpose()?;
        let parent_access = if commit_target.is_some() {
            DiskAccess::ReadWrite
        } else {
            DiskAccess::ReadOnly
        };
        let mut parent = open_reference(&target, edge, files, parent_access)?;
        if let Some(expected) = commit_target {
            if !same_file(expected, parent.file())
                .map_err(|source| FileImageError::Reopen { source })?
            {
                return Err(GraphFault::CommitTargetMismatch { path: target }.into());
            }
        }
        let format = resolve_backing_format(&target, &mut parent, expected)?;
        let next = depth.next().ok_or(GraphFault::Depth {
            limit: ChainDepth::MAX,
        })?;
        Some(match format {
            DiskFormat::Qcow2 => {
                let image = resolve_qcow(&target, parent, next, files, parent_access, None)?;
                if parent_access == DiskAccess::ReadWrite {
                    let writer = WritableImage::open_file_image(image, parent_directory(&target))
                        .map_err(|source| FileImageError::Writer { source })?;
                    Backing::WritableQcow(Box::new(writer))
                } else {
                    Backing::Qcow(Box::new(image))
                }
            }
            DiskFormat::Raw => Backing::Raw(RawBacking::new(parent, &target, parent_access)?),
        })
    } else {
        None
    };

    Image::open_with(store, HostedAux { backing, data_file })
        .map(|image| image.with_compression(OwnedCompression::new()))
        .map_err(|source| FileImageError::Reader { source })
}

fn resolve_backing_format(
    path: &Path,
    store: &mut FileStore,
    expected: Option<DiskFormat>,
) -> Result<DiskFormat, FileImageError> {
    let actual = match expected {
        Some(DiskFormat::Raw) => DiskFormat::Raw,
        Some(DiskFormat::Qcow2) | None => detect(path, store)?,
    };
    if let Some(expected) = expected {
        if expected != actual {
            return Err(GraphFault::FormatMismatch {
                path: path.to_path_buf(),
                expected,
                actual,
            }
            .into());
        }
    }
    Ok(actual)
}

fn read_reference(
    store: &mut FileStore,
    span: FileSpan,
    edge: GraphEdge,
) -> Result<Vec<u8>, GraphFault> {
    // All filenames and format names have been bounded by Header.
    let mut bytes = std::vec![0; span.length().bytes() as usize];
    store
        .read_exact_at(span.offset(), &mut bytes)
        .map_err(|source| GraphFault::ReadReference { edge, source })?;
    Ok(bytes)
}

pub(super) fn referenced_path(
    parent: &Path,
    name: &[u8],
    edge: GraphEdge,
) -> Result<PathBuf, GraphFault> {
    if name.is_empty() {
        return Err(GraphFault::EmptyName { edge });
    }
    // Local file names cannot select QEMU protocols. On Windows only an
    // ASCII drive-letter colon is permitted.
    let non_file = name.contains(&0)
        || name
            .iter()
            .position(|&b| b == b':')
            .is_some_and(|colon| !(cfg!(windows) && colon == 1 && name[0].is_ascii_alphabetic()))
        || (cfg!(windows) && (name.starts_with(b"\\\\") || name.starts_with(b"//")));
    if non_file {
        return Err(GraphFault::NonFileName { edge });
    }
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        Path::new(std::ffi::OsStr::from_bytes(name))
    };
    #[cfg(not(unix))]
    let path = Path::new(core::str::from_utf8(name).map_err(|_| GraphFault::NonFileName { edge })?);

    Ok(parent.parent().unwrap_or_else(|| Path::new(".")).join(path))
}

fn open_reference(
    path: &Path,
    edge: GraphEdge,
    files: &mut ResolvedFiles<'_>,
    access: DiskAccess,
) -> Result<FileStore, FileImageError> {
    let fail = |source| GraphFault::OpenReference {
        edge,
        path: path.to_path_buf(),
        source,
    };
    if !path.metadata().map_err(fail)?.is_file() {
        return Err(GraphFault::NonFileName { edge }.into());
    }
    let file = open_regular(path, access).map_err(fail)?;
    let store = FileStore::new(file);
    files.register(&store, path, Some(edge), access)?;
    Ok(store)
}

pub(super) fn open_regular(path: &Path, access: DiskAccess) -> io::Result<File> {
    if !path.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut options = OpenOptions::new();
    options.read(true).write(access == DiskAccess::ReadWrite);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn every_path_must_still_name_its_leased_file() {
        let directory = tempfile::tempdir().unwrap();
        let overlay = directory.path().join("overlay.qcow2");
        let ancestor = directory.path().join("ancestor.raw");
        std::fs::write(&overlay, [0; 512]).unwrap();
        std::fs::write(&ancestor, [0; 512]).unwrap();
        let paths = ImagePaths(std::vec![
            OpenedPath {
                handle: File::open(&overlay).unwrap(),
                path: overlay,
                edge: None,
            },
            OpenedPath {
                handle: File::open(&ancestor).unwrap(),
                path: ancestor.clone(),
                edge: Some(GraphEdge::Backing),
            },
        ]);
        paths.verify().unwrap();
        std::fs::rename(&ancestor, directory.path().join("old.raw")).unwrap();
        std::fs::write(&ancestor, [0; 512]).unwrap();
        let error = paths.verify().unwrap_err();
        assert!(
            matches!(error.get_ref().and_then(|error| error.downcast_ref::<GraphFault>()), Some(GraphFault::FileReplaced { path }) if path == &ancestor)
        );
    }
}
