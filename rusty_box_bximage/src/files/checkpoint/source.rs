use std::fs::File;
use std::io;
use std::vec::Vec;

use sha2::{Digest, Sha256};

use super::{CheckpointSource, CheckpointView, HostedCheckpointError};
use crate::checkpoint::{DiskBinding, DiskGeneration, ReadCheckpointState, StateLength};
use crate::disk::{DiskAccess, GuestCapacity, GuestOffset, ReadDisk};
use crate::files::{
    DiskFormat, FileConversionSourceFault, FileImageError, GraphEdge, ImageSelection, QcowReader,
    QcowSnapshot, graph, lock_immutable, same_file, selected,
};
use crate::qcow2::ViewSize;
use crate::raw::RawDisk;
use crate::storage::{FileOffset, FileStore, ReadStore};

pub(super) struct Source {
    pub(super) disk: SourceDisk,
    pub(super) paths: graph::ImagePaths,
    pub(super) access: DiskAccess,
}

pub(super) enum SourceDisk {
    Raw(RawDisk<FileStore>),
    Active(QcowReader),
    Snapshot(QcowSnapshot),
}

impl SourceDisk {
    pub(super) fn state_length(&self) -> StateLength {
        match self {
            Self::Snapshot(snapshot) => snapshot.state_length(),
            _ => StateLength::from_bytes(0),
        }
    }
}

impl ReadDisk for SourceDisk {
    type Error = FileConversionSourceFault;

    fn capacity(&self) -> GuestCapacity {
        match self {
            Self::Raw(disk) => disk.capacity(),
            Self::Active(disk) => disk.capacity(),
            Self::Snapshot(disk) => disk.capacity(),
        }
    }

    fn read(&mut self, offset: GuestOffset, output: &mut [u8]) -> Result<(), Self::Error> {
        match self {
            Self::Raw(disk) => disk.read(offset, output).map_err(Into::into),
            Self::Active(disk) => disk.read(offset, output).map_err(Into::into),
            Self::Snapshot(disk) => disk.read(offset, output).map_err(Into::into),
        }
    }
}

pub(super) fn acquire(
    sources: &[CheckpointSource<'_>],
    scratch: &mut [u8],
) -> Result<Vec<(DiskBinding, Source)>, HostedCheckpointError> {
    let mut opened = Vec::<Source>::new();
    for (index, source) in sources.iter().enumerate() {
        let current = Source::open(source)?;
        for (earlier, previous) in opened.iter().zip(&sources[..index]) {
            if shares_writable_file(&current.paths, &earlier.paths)?
                || shares_writable_file(&earlier.paths, &current.paths)?
            {
                return Err(HostedCheckpointError::AliasedFiles {
                    first: previous.slot,
                    second: source.slot,
                });
            }
        }
        opened.push(current);
    }
    opened
        .into_iter()
        .zip(sources)
        .map(|(opened, source)| {
            let generation = opened.generation(scratch)?;
            let binding = DiskBinding::new(source.slot, source.medium, generation);
            Ok((binding, opened))
        })
        .collect()
}

fn shares_writable_file(
    current: &graph::ImagePaths,
    other: &graph::ImagePaths,
) -> io::Result<bool> {
    // The resolver reports the root and its external data before its first
    // backing file. Everything below that edge is a read-only dependency.
    for (_, file) in current
        .files()
        .take_while(|(edge, _)| *edge != Some(GraphEdge::Backing))
    {
        for (_, candidate) in other.files() {
            if same_file(file, candidate)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

impl Source {
    fn open(source: &CheckpointSource<'_>) -> Result<Self, HostedCheckpointError> {
        let file = graph::open_regular(source.path, DiskAccess::ReadOnly)?;
        lock_immutable(&file)?;
        let mut store = FileStore::new(file);
        let (disk, paths) = match source.view {
            CheckpointView::Active(selection) => {
                match selected(source.path, &mut store, selection)? {
                    DiskFormat::Raw => {
                        let paths = graph::ImagePaths::root(source.path, store.file())?;
                        let disk = RawDisk::open(store).map_err(FileConversionSourceFault::from)?;
                        (SourceDisk::Raw(disk), paths)
                    }
                    DiskFormat::Qcow2 => {
                        let graph::BoundHostedImage { image, paths } =
                            graph::resolve_checkpoint(source.path, store)?;
                        (SourceDisk::Active(QcowReader(image)), paths)
                    }
                }
            }
            CheckpointView::Snapshot(key) => {
                if selected(source.path, &mut store, ImageSelection::Detect)? != DiskFormat::Qcow2 {
                    return Err(FileImageError::SnapshotRequiresQcow.into());
                }
                let graph::BoundHostedImage { image, paths } =
                    graph::resolve_checkpoint(source.path, store)?;
                let snapshot = image
                    .into_snapshot(key, ViewSize::Saved)
                    .map_err(|source| FileImageError::Snapshot { source })?;
                (SourceDisk::Snapshot(QcowSnapshot(snapshot)), paths)
            }
        };

        Ok(Self {
            disk,
            paths,
            access: source.access,
        })
    }

    pub(super) fn verify(
        &self,
        binding: DiskBinding,
        scratch: &mut [u8],
    ) -> Result<(), HostedCheckpointError> {
        self.paths.verify()?;
        let current = self.generation(scratch)?;
        binding.require_match(DiskBinding::new(binding.slot(), binding.medium(), current))?;
        self.paths.verify()?;
        Ok(())
    }

    fn generation(&self, scratch: &mut [u8]) -> io::Result<DiskGeneration> {
        let mut hash = Sha256::new_with_prefix(b"Rusty Box source checkpoint generation v1");
        match &self.disk {
            SourceDisk::Raw(_) => hash.update([0]),
            SourceDisk::Active(_) => hash.update([1]),
            SourceDisk::Snapshot(snapshot) => {
                hash.update([2]);
                hash.update(snapshot.metadata().index().get().to_be_bytes());
                hash.update(snapshot.metadata().generation().root.bytes().to_be_bytes());
            }
        }
        for (edge, file) in self.paths.files() {
            hash.update([match edge {
                None => 0,
                Some(GraphEdge::Backing) => 1,
                Some(GraphEdge::ExternalData) => 2,
            }]);
            hash_file(&mut hash, file, scratch)?;
        }
        Ok(DiskGeneration::from_bytes(hash.finalize().into()))
    }
}

pub(super) fn file_generation(file: &File, scratch: &mut [u8]) -> io::Result<DiskGeneration> {
    let mut hash = Sha256::new_with_prefix(b"Rusty Box published checkpoint file v1");
    hash_file(&mut hash, file, scratch)?;
    Ok(DiskGeneration::from_bytes(hash.finalize().into()))
}

fn hash_file(hash: &mut Sha256, file: &File, scratch: &mut [u8]) -> io::Result<()> {
    let mut store = FileStore::new(file.try_clone()?);
    let length = store.length()?.bytes();
    hash.update(length.to_be_bytes());
    let mut cursor = 0;
    while cursor < length {
        let count = (length - cursor).min(scratch.len() as u64) as usize;
        let part = &mut scratch[..count];
        store.read_exact_at(FileOffset::from_bytes(cursor), part)?;
        hash.update(&*part);
        cursor += count as u64;
    }
    Ok(())
}
