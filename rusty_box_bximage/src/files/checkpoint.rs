//! Publish complete hosted checkpoints into a dedicated local directory.
//!
//! The caller freezes the machine and drains I/O before capturing its disk
//! generations and state. The original source paths are only opened for
//! reading. Each managed member is an independent, standalone QCOW2 copy.

mod manifest;
mod runtime;
mod source;

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::vec::Vec;

use manifest::{Manifest, Member, StoredState};
pub use runtime::{
    CaptureRuntimeCheckpoint, PublishedRuntimeCheckpoint, RuntimeCheckpointError,
    RuntimeCheckpointRequest, RuntimeCheckpointStage, RuntimeStateWriter,
};
use source::{Source, SourceDisk, acquire, file_generation};

use super::publication::{PublicationDirectory, parent_directory, replacement_matches};
use super::relocation::copy_sparse;
use super::{
    FileConversionSourceFault, FileImageError, ImageSelection, QcowSnapshot, lock_immutable,
    snapshot_from_store,
};
use crate::checkpoint::{
    BoundDisk, CheckpointDiskIdentity, CheckpointFault, CheckpointSet, DiskBinding, DiskGeneration,
    DiskSlot, MediaIdentity, ReadCheckpointState, StateLength, StateOffset, validate_disk_bindings,
    validate_state_role,
};
use crate::conversion::{QcowConversionError, flatten_qcow2};
use crate::disk::{
    AttachableDisk, Attachment, AttachmentError, ByteCount, DiskAccess, GuestCapacity, GuestOffset,
    ReadDisk, WriteDisk,
};
use crate::qcow2::write::{
    CreateOptions, SnapshotCapture, SnapshotStateWriteError, WritableImage, WriteError,
};
use crate::qcow2::{DataFile, Header, SnapshotId, SnapshotKey, ViewSize};
use crate::storage::{FileOffset, FileStore, ReadStore};

const MANIFEST: &str = "manifest";
const STATE: &str = "state";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CheckpointId(u64);

impl CheckpointId {
    pub const fn new(id: u64) -> Self {
        Self(id)
    }
}

#[derive(Clone, Copy)]
pub enum CheckpointView<'a> {
    Active(ImageSelection),
    Snapshot(SnapshotKey<'a>),
}

#[derive(Clone, Copy)]
pub struct CheckpointSource<'a> {
    pub slot: DiskSlot,
    pub medium: MediaIdentity,
    pub path: &'a Path,
    pub view: CheckpointView<'a>,
    /// Guest access to a private runtime fork. Source files are opened read-only.
    pub access: DiskAccess,
}

/// Disk-only publication, preservation of an existing snapshot's state, or
/// storage of a caller-supplied state stream in its own file.
pub enum CheckpointState<'a> {
    DiskOnly,
    Snapshot(DiskSlot),
    Separate {
        carrier: DiskSlot,
        stream: &'a mut dyn ReadCheckpointState<Error = io::Error>,
    },
}

impl CheckpointState<'_> {
    fn carrier(&self) -> Option<DiskSlot> {
        match *self {
            Self::DiskOnly => None,
            Self::Snapshot(slot) | Self::Separate { carrier: slot, .. } => Some(slot),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HostedCheckpointError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Image(#[from] FileImageError),
    #[error(transparent)]
    Binding(#[from] CheckpointFault),
    #[error("a checkpoint needs at least one disk")]
    NoMembers,
    #[error("a checkpoint needs a nonempty workspace")]
    WorkspaceEmpty,
    #[error("checkpoint disk slots {first:?} and {second:?} share a writable file")]
    AliasedFiles { first: DiskSlot, second: DiskSlot },
    #[error("checkpoint source could not be opened")]
    Source(#[from] FileConversionSourceFault),
    #[error("checkpoint disk could not be copied")]
    Copy(#[from] QcowConversionError<FileConversionSourceFault, io::Error>),
    #[error("could not copy checkpoint disk {slot:?} into the runtime workspace")]
    RuntimeFork {
        slot: DiskSlot,
        source: QcowConversionError<AttachmentError, io::Error>,
    },
    #[error("runtime disk {slot:?} has no checkpoint identity")]
    MissingRuntimeIdentity { slot: DiskSlot },
    #[error("runtime disk {slot:?} cannot provide write access")]
    RuntimeAccess { slot: DiskSlot },
    #[error("could not flush runtime disk {slot:?}")]
    RuntimeFlush {
        slot: DiskSlot,
        source: AttachmentError,
    },
    #[error("could not stage a copy of runtime disk {slot:?}")]
    RuntimeCopy {
        slot: DiskSlot,
        source: QcowConversionError<AttachmentError, io::Error>,
    },
    #[error("the runtime checkpoint already has machine state")]
    RuntimeStageSealed,
    #[error("runtime checkpoint capture ended without machine state")]
    RuntimeStateMissing,
    #[error("runtime snapshot tag is {length:?}; QEMU accepts at most 255 bytes")]
    RuntimeSnapshotTagTooLong { length: ByteCount },
    #[error("checkpoint {id:?} lacks a native runtime capture")]
    NotRuntimeCheckpoint { id: CheckpointId },
    #[error("checkpoint {id:?} contains a native runtime capture")]
    NotImportedCheckpoint { id: CheckpointId },
    #[error("checkpoint slot {slot:?} has a separate machine-state file")]
    SeparateStateExport { slot: DiskSlot },
    #[error("checkpoint disk could not be saved")]
    Save(#[from] WriteError<io::Error>),
    #[error("checkpoint snapshot state could not be preserved")]
    SnapshotState(#[from] SnapshotStateWriteError<io::Error, AttachmentError>),
    #[error("could not embed live machine state in checkpoint snapshot")]
    RuntimeSnapshot(#[from] SnapshotStateWriteError<io::Error, io::Error>),
    #[error("could not read checkpoint state at {offset:?}")]
    StateRead {
        offset: StateOffset,
        source: io::Error,
    },
    #[error("checkpoint manifest is invalid")]
    InvalidManifest,
    #[error("checkpoint manifest version {version} is unsupported")]
    ManifestVersion { version: u16 },
    #[error("checkpoint member for slot {slot:?} references an external QCOW2 file")]
    MemberUsesExternalFiles { slot: DiskSlot },
    #[error("checkpoint state file content has changed")]
    StateChanged,
    #[error("published checkpoint directory changed while it was open")]
    DirectoryChanged,
    #[error("checkpoint {id:?} was published but its directory could not be synced")]
    SyncPublished { id: CheckpointId, source: io::Error },
    #[error("QCOW2 export {path:?} was published but its directory could not be synced")]
    SyncExportedMember { path: PathBuf, source: io::Error },
}

/// Acquire all source media and record their generations using the inspected
/// file handles. Identities cover the selected root, every file in its backing
/// chain and any external data file. This hashes complete files, so edits to
/// sibling roots also invalidate the source bindings.
pub fn checkpoint_source_bindings(
    sources: &[CheckpointSource<'_>],
    scratch: &mut [u8],
) -> Result<Vec<DiskBinding>, HostedCheckpointError> {
    check_workspace(scratch)?;
    let sources = acquire(sources, scratch)?;
    let bindings: Vec<_> = sources.iter().map(|(binding, _)| *binding).collect();
    check_bindings(&bindings, bindings.len(), |index| bindings[index])?;
    for (binding, source) in &sources {
        source.verify(*binding, scratch)?;
    }
    Ok(bindings)
}

/// A durable publication ID and the original source generations it captured.
#[derive(Debug)]
pub struct ImportedCheckpoint {
    id: CheckpointId,
    bindings: Vec<DiskBinding>,
}

impl ImportedCheckpoint {
    pub const fn id(&self) -> CheckpointId {
        self.id
    }

    pub fn bindings(&self) -> &[DiskBinding] {
        &self.bindings
    }

    /// Reopen the exact source generations captured by this receipt.
    pub fn open(
        &self,
        store: &CheckpointStore,
        scratch: &mut [u8],
    ) -> Result<HostedCheckpoint, HostedCheckpointError> {
        store.open_checkpoint(self.id, &self.bindings, scratch)
    }
}

/// An exclusively opened checkpoint directory. A successful reopen discards
/// interrupted transactions in this store's namespace.
pub struct CheckpointStore {
    root: PathBuf,
    directory: PublicationDirectory,
    lease: File,
}

impl CheckpointStore {
    /// Open an existing directory reserved for managed checkpoints. The lease
    /// excludes other checkpoint stores for the lifetime of this handle.
    pub fn open(root: &Path) -> Result<Self, HostedCheckpointError> {
        let root = root.canonicalize()?;
        let directory = PublicationDirectory::open(&root)?;
        let path = root.join(".checkpoint-lock");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        lock.try_lock().map_err(io::Error::from)?;
        if !replacement_matches(&path, &lock)? || !directory.matches(&root)? {
            return Err(HostedCheckpointError::DirectoryChanged);
        }
        let store = Self {
            root,
            directory,
            lease: lock,
        };
        store.recover()?;
        Ok(store)
    }

    /// Verify the expected source set under leases, stage independent copies,
    /// and publish the directory after its versioned manifest and members are durable.
    /// On Unix, publication also syncs the checkpoint and store directories.
    /// The caller keeps a live machine frozen and I/O drained throughout this
    /// operation. Sources may also be offline saved snapshots.
    pub fn publish(
        &self,
        id: CheckpointId,
        required: &[DiskBinding],
        inputs: &[CheckpointSource<'_>],
        capture: SnapshotCapture<'_>,
        state: CheckpointState<'_>,
        scratch: &mut [u8],
    ) -> Result<(), HostedCheckpointError> {
        check_workspace(scratch)?;
        let mut sources = acquire(inputs, scratch)?;
        check_bindings(required, sources.len(), |index| sources[index].0)?;
        self.publish_acquired(id, required, &mut sources, capture, state, scratch)
    }

    /// Import an offline snapshot set and preserve the carrier's embedded state.
    /// Each source graph is opened once and retains its leases through staging
    /// and the final generation check. Use [`Self::publish`] to require source
    /// generations supplied by the caller.
    pub fn import_snapshot(
        &self,
        id: CheckpointId,
        inputs: &[CheckpointSource<'_>],
        carrier: DiskSlot,
        capture: SnapshotCapture<'_>,
        scratch: &mut [u8],
    ) -> Result<ImportedCheckpoint, HostedCheckpointError> {
        check_workspace(scratch)?;
        let mut sources = acquire(inputs, scratch)?;
        let bindings: Vec<_> = sources.iter().map(|(binding, _)| *binding).collect();
        check_bindings(&bindings, sources.len(), |index| sources[index].0)?;
        self.publish_acquired(
            id,
            &bindings,
            &mut sources,
            capture,
            CheckpointState::Snapshot(carrier),
            scratch,
        )?;
        Ok(ImportedCheckpoint { id, bindings })
    }

    fn publish_acquired(
        &self,
        id: CheckpointId,
        bindings: &[DiskBinding],
        sources: &mut [(DiskBinding, Source)],
        capture: SnapshotCapture<'_>,
        state: CheckpointState<'_>,
        scratch: &mut [u8],
    ) -> Result<(), HostedCheckpointError> {
        check_carrier(bindings, state.carrier())?;
        let (snapshot_carrier, separate_length) = match &state {
            CheckpointState::Snapshot(slot) => (Some(*slot), StateLength::from_bytes(0)),
            CheckpointState::DiskOnly => (None, StateLength::from_bytes(0)),
            CheckpointState::Separate { carrier, stream } => {
                let length = stream.state_length();
                validate_state_role(Some(*carrier), *carrier, length)?;
                (None, length)
            }
        };
        for (binding, source) in sources.iter() {
            validate_state_role(snapshot_carrier, binding.slot(), source.disk.state_length())?;
            source.paths.verify()?;
        }

        let mut transaction = self.begin_transaction(id)?;
        let mut members = Vec::with_capacity(sources.len());
        for (binding, source) in sources.iter_mut() {
            members.push(stage_disk(
                &transaction.path,
                *binding,
                source,
                capture,
                snapshot_carrier,
                scratch,
            )?);
        }
        let state = match state {
            CheckpointState::DiskOnly => StoredState::DiskOnly,
            CheckpointState::Snapshot(slot) => StoredState::Snapshot(slot),
            CheckpointState::Separate { carrier, stream } => StoredState::Separate(
                carrier,
                stage_state(&transaction.path, stream, separate_length, scratch)?,
            ),
        };
        for (binding, source) in sources.iter() {
            source.verify(*binding, scratch)?;
        }
        self.finish_transaction(
            &mut transaction,
            Manifest {
                id,
                snapshot_id: capture.id().bytes().into(),
                state,
                members,
            },
        )
    }

    fn begin_transaction(&self, id: CheckpointId) -> Result<Transaction, HostedCheckpointError> {
        self.verify_root()?;
        let destination = self.checkpoint_path(id);
        let path = self.root.join(std::format!("stage-{:016x}", id.0));
        let transaction = Transaction::begin(path, destination)?;
        self.directory.sync()?;
        Ok(transaction)
    }

    fn finish_transaction(
        &self,
        transaction: &mut Transaction,
        manifest: Manifest,
    ) -> Result<(), HostedCheckpointError> {
        self.verify_root()?;
        let id = manifest.id;
        transaction.commit(manifest)?;
        self.directory
            .sync()
            .map_err(|source| HostedCheckpointError::SyncPublished { id, source })
    }

    /// Reopen a published set against the original configuration's required
    /// source bindings. The returned read-only leases retain every member.
    pub fn open_checkpoint(
        &self,
        id: CheckpointId,
        required: &[DiskBinding],
        scratch: &mut [u8],
    ) -> Result<HostedCheckpoint, HostedCheckpointError> {
        self.open_checkpoint_with(id, scratch, |manifest| {
            check_bindings(required, manifest.members.len(), |index| {
                manifest.members[index].source
            })?;
            Ok(required.to_vec())
        })
    }

    /// Reopen an externally published set by ID and the VM's configured disk
    /// identities. The committed manifest supplies the original source bindings
    /// and each managed member is checked against its stored generation.
    pub fn open_imported_checkpoint(
        &self,
        id: CheckpointId,
        required: &[CheckpointDiskIdentity],
        scratch: &mut [u8],
    ) -> Result<HostedCheckpoint, HostedCheckpointError> {
        self.open_checkpoint_with(id, scratch, |manifest| {
            if matches!(
                manifest.state,
                StoredState::Runtime(..) | StoredState::RuntimeSnapshot(_)
            ) {
                return Err(HostedCheckpointError::NotImportedCheckpoint { id });
            }
            checkpoint_identity_bindings(required, manifest, |member| member.source.generation())
        })
    }

    fn open_checkpoint_with<F>(
        &self,
        id: CheckpointId,
        scratch: &mut [u8],
        verify: F,
    ) -> Result<HostedCheckpoint, HostedCheckpointError>
    where
        F: FnOnce(&Manifest) -> Result<Vec<DiskBinding>, HostedCheckpointError>,
    {
        check_workspace(scratch)?;
        self.verify_root()?;
        let path = self.checkpoint_path(id);
        if !fs::symlink_metadata(&path)?.is_dir() {
            return Err(HostedCheckpointError::DirectoryChanged);
        }
        let directory = PublicationDirectory::open(&path)?;
        let manifest = Manifest::read(&mut open_regular(&path.join(MANIFEST))?, id)?;
        let bindings = verify(&manifest)?;
        let carrier = manifest.state.carrier();
        check_carrier(&bindings, carrier)?;
        let mut checkpoint = HostedCheckpoint {
            carrier,
            bindings,
            disks: Vec::with_capacity(manifest.members.len()),
        };
        let snapshot_id = manifest.snapshot_id()?;
        for member in &manifest.members {
            let disk = open_member(&path, member, snapshot_id, manifest.state, scratch)?;
            checkpoint.disks.push(BoundDisk::new(member.source, disk));
        }
        if !directory.matches(&path)? {
            return Err(HostedCheckpointError::DirectoryChanged);
        }
        self.verify_root()?;
        Ok(checkpoint)
    }

    fn recover(&self) -> Result<(), HostedCheckpointError> {
        self.verify_root()?;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let transaction = name.to_str().and_then(|name| name.strip_prefix("stage-"));
            if !transaction.is_some_and(|id| {
                id.len() == 16
                    && id
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            }) || !entry.file_type()?.is_dir()
            {
                continue;
            }
            fs::remove_dir_all(entry.path())?;
        }
        self.directory.sync()?;
        Ok(())
    }

    fn verify_root(&self) -> Result<(), HostedCheckpointError> {
        if !self.directory.matches(&self.root)?
            || !replacement_matches(&self.root.join(".checkpoint-lock"), &self.lease)?
        {
            return Err(HostedCheckpointError::DirectoryChanged);
        }
        Ok(())
    }

    fn checkpoint_path(&self, id: CheckpointId) -> PathBuf {
        self.root.join(std::format!("set-{:016x}", id.0))
    }
}

/// Leased disks from a verified checkpoint manifest.
pub struct HostedCheckpoint {
    carrier: Option<DiskSlot>,
    bindings: Vec<DiskBinding>,
    disks: Vec<BoundDisk<HostedCheckpointDisk>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CheckpointDiskCount(usize);

impl CheckpointDiskCount {
    pub const fn get(self) -> usize {
        self.0
    }
}

impl HostedCheckpoint {
    pub const fn state_owner(&self) -> Option<DiskSlot> {
        self.carrier
    }

    pub fn disk_count(&self) -> CheckpointDiskCount {
        CheckpointDiskCount(self.disks.len())
    }

    pub fn disk_capacity(&self, slot: DiskSlot) -> Option<GuestCapacity> {
        self.disk_at(slot).map(ReadDisk::capacity)
    }

    /// Return the guest access recorded for a runtime fork of the member.
    pub fn disk_access(&self, slot: DiskSlot) -> Option<DiskAccess> {
        self.disk_at(slot).map(|disk| disk.access)
    }

    fn disk_at(&self, slot: DiskSlot) -> Option<&HostedCheckpointDisk> {
        self.disks
            .iter()
            .find(|member| member.binding().slot() == slot)
            .map(BoundDisk::disk)
    }

    pub fn validate(
        &mut self,
    ) -> Result<Option<CheckpointSet<'_, HostedCheckpointDisk>>, CheckpointFault> {
        self.carrier
            .map(|slot| CheckpointSet::validate(&self.bindings, slot, &mut self.disks))
            .transpose()
    }

    pub fn into_disks(self) -> Vec<BoundDisk<HostedCheckpointDisk>> {
        self.disks
    }

    /// Publish an independent QCOW2 copy for another tool to open for writing.
    /// Keeps the internal snapshot and any embedded machine state. For a
    /// multi-disk checkpoint, copy all members before resuming the guest.
    /// QEMU 11.2.0 requires a snapshot name of at most 255 bytes for
    /// `snapshot-load`. An exported member keeps its stored snapshot name.
    /// A [`HostedCheckpointError::SyncExportedMember`] means the complete
    /// destination is visible, but its directory entry may not be durable.
    pub fn export_qcow2_member(
        &mut self,
        slot: DiskSlot,
        destination: &Path,
        scratch: &mut [u8],
    ) -> Result<(), HostedCheckpointError> {
        check_workspace(scratch)?;
        let member = self
            .disks
            .iter_mut()
            .find(|member| member.binding().slot() == slot)
            .ok_or(CheckpointFault::MissingDisk { slot })?
            .disk_mut();
        if member.state.is_some() {
            return Err(HostedCheckpointError::SeparateStateExport { slot });
        }
        require_unused_path(destination)?;
        let parent = parent_directory(destination);
        let directory = PublicationDirectory::open(parent)?;
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        copy_sparse(&member.file, staged.as_file_mut())?;
        verify_generation(staged.as_file(), member.generation, slot, scratch)?;
        staged.as_file().sync_all()?;
        if !directory.matches(parent)? {
            return Err(HostedCheckpointError::DirectoryChanged);
        }
        staged
            .persist_noclobber(destination)
            .map_err(|error| error.error)?;
        directory
            .sync()
            .map_err(|source| HostedCheckpointError::SyncExportedMember {
                path: destination.to_path_buf(),
                source,
            })
    }

    /// Stage a private, standalone QCOW2 copy for each leased disk, with
    /// the access mode recorded in the manifest.
    /// The temporary files live through their attachments. A pristine copy
    /// carries the source binding verified by the publication manifest. Guest
    /// writes invalidate that binding on the affected attachment.
    pub fn fork_for_runtime(
        &mut self,
        directory: &Path,
        scratch: &mut [u8],
    ) -> Result<Vec<BoundDisk<Attachment>>, HostedCheckpointError> {
        check_workspace(scratch)?;
        self.verify_files(scratch)?;
        let mut forks = Vec::with_capacity(self.disks.len());
        for member in &mut self.disks {
            let binding = member.binding();
            let disk = member.disk_mut();
            let access = disk.access;
            let options = CreateOptions::new(disk.capacity());
            let target = FileStore::new(tempfile::tempfile_in(directory)?);
            let fork = flatten_qcow2(disk, target, options, scratch).map_err(|source| {
                HostedCheckpointError::RuntimeFork {
                    slot: binding.slot(),
                    source,
                }
            })?;
            let writer = WritableImage::open(fork.into_store())?;
            let disk = AttachableDisk::new(writer);
            let attachment = match access {
                DiskAccess::ReadOnly => Attachment::own_read_only(disk),
                DiskAccess::ReadWrite => Attachment::own_writable(disk),
            };
            forks.push(BoundDisk::new(binding, attachment));
        }
        self.verify_files(scratch)?;
        Ok(forks)
    }

    fn verify_files(&mut self, scratch: &mut [u8]) -> Result<(), HostedCheckpointError> {
        for member in &mut self.disks {
            let slot = member.binding().slot();
            let disk = member.disk_mut();
            verify_generation(&disk.file, disk.generation, slot, scratch)?;
            if let Some(state) = &disk.state {
                verify_state(state.store.file(), state.generation, scratch)?;
            }
        }
        Ok(())
    }
}

pub struct HostedCheckpointDisk {
    disk: QcowSnapshot,
    file: File,
    generation: DiskGeneration,
    access: DiskAccess,
    state: Option<SeparateState>,
}

struct SeparateState {
    store: FileStore,
    length: StateLength,
    generation: DiskGeneration,
}

impl ReadDisk for HostedCheckpointDisk {
    type Error = AttachmentError;

    fn capacity(&self) -> GuestCapacity {
        self.disk.capacity()
    }

    fn read(&mut self, offset: GuestOffset, output: &mut [u8]) -> Result<(), Self::Error> {
        self.disk.read(offset, output)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HostedStateError {
    #[error(transparent)]
    Snapshot(#[from] AttachmentError),
    #[error("could not read the checkpoint state file")]
    Separate(#[from] io::Error),
}

impl ReadCheckpointState for HostedCheckpointDisk {
    type Error = HostedStateError;

    fn state_length(&self) -> StateLength {
        self.state
            .as_ref()
            .map_or_else(|| self.disk.state_length(), |state| state.length)
    }

    fn read_checkpoint_state(
        &mut self,
        offset: StateOffset,
        out: &mut [u8],
    ) -> Result<(), Self::Error> {
        if let Some(state) = &mut self.state {
            state
                .store
                .read_exact_at(FileOffset::from_bytes(offset.bytes()), out)?;
        } else {
            self.disk.read_checkpoint_state(offset, out)?;
        }
        Ok(())
    }
}

struct Transaction {
    path: PathBuf,
    destination: PathBuf,
    directory: PublicationDirectory,
    published: bool,
}

impl Transaction {
    fn begin(path: PathBuf, destination: PathBuf) -> io::Result<Self> {
        require_unused_path(&destination)?;
        fs::create_dir(&path)?;
        let directory = PublicationDirectory::open(&path).inspect_err(|_| {
            // Staging has not written anything yet. An empty-directory
            // removal leaves files intact if another actor used the path.
            let _ = fs::remove_dir(&path);
        })?;
        Ok(Self {
            path,
            destination,
            directory,
            published: false,
        })
    }

    fn commit(&mut self, manifest: Manifest) -> Result<(), HostedCheckpointError> {
        let mut file = new_file(&self.path.join(MANIFEST))?;
        manifest.write(&mut file)?;
        file.sync_all()?;
        drop(file);
        self.directory.sync()?;
        if !self.directory.matches(&self.path)? {
            return Err(HostedCheckpointError::DirectoryChanged);
        }
        publish_directory(&self.path, &self.destination)?;
        self.published = true;
        Ok(())
    }
}

fn require_unused_path(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(io::Error::from(io::ErrorKind::AlreadyExists)),
    }
}

fn publish_directory(staging: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        use nix::fcntl::{AT_FDCWD, RenameFlags, renameat2};
        renameat2(
            AT_FDCWD,
            staging,
            AT_FDCWD,
            destination,
            RenameFlags::RENAME_NOREPLACE,
        )
        .map_err(|error| io::Error::from_raw_os_error(error as i32))
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        // The store lease excludes other publishers on this directory.
        require_unused_path(destination)?;
        fs::rename(staging, destination)
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if !self.published && matches!(self.directory.matches(&self.path), Ok(true)) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn stage_disk(
    path: &Path,
    binding: DiskBinding,
    source: &mut Source,
    capture: SnapshotCapture<'_>,
    carrier: Option<DiskSlot>,
    scratch: &mut [u8],
) -> Result<Member, HostedCheckpointError> {
    let output = new_file(&member_path(path, binding.slot()))?;
    let options = CreateOptions::new(source.disk.capacity());
    let staged = flatten_qcow2(&mut source.disk, FileStore::new(output), options, scratch)?;
    let mut disk = WritableImage::open(staged.into_store())?;
    match &mut source.disk {
        SourceDisk::Snapshot(snapshot) if carrier == Some(binding.slot()) => {
            disk.create_snapshot_with_state(capture, snapshot, scratch)?;
        }
        _ => disk.create_snapshot(capture)?,
    }
    disk.flush()?;
    let generation = file_generation(disk.into_store().file(), scratch)?;
    Ok(Member {
        source: binding,
        generation,
        access: source.access,
    })
}

fn stage_state(
    path: &Path,
    stream: &mut dyn ReadCheckpointState<Error = io::Error>,
    length: StateLength,
    scratch: &mut [u8],
) -> Result<DiskGeneration, HostedCheckpointError> {
    let mut output = new_file(&path.join(STATE))?;
    let length = length.bytes();
    let mut cursor = 0;
    while cursor < length {
        let count = (length - cursor).min(scratch.len() as u64) as usize;
        let part = &mut scratch[..count];
        let offset = StateOffset::from_bytes(cursor);
        stream
            .read_checkpoint_state(offset, part)
            .map_err(|source| HostedCheckpointError::StateRead { offset, source })?;
        output.write_all(part)?;
        cursor += count as u64;
    }
    output.sync_all()?;
    Ok(file_generation(&output, scratch)?)
}

fn open_member(
    path: &Path,
    member: &Member,
    snapshot: SnapshotId<'_>,
    state: StoredState,
    scratch: &mut [u8],
) -> Result<HostedCheckpointDisk, HostedCheckpointError> {
    let slot = member.source.slot();
    let member_path = member_path(path, slot);
    let file = match open_regular(&member_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(CheckpointFault::MissingDisk { slot }.into());
        }
        Err(error) => return Err(error.into()),
    };
    lock_immutable(&file)?;
    verify_generation(&file, member.generation, slot, scratch)?;
    let mut store = FileStore::new(file.try_clone()?);
    let header = Header::read(&mut store).map_err(|source| FileImageError::Inspect { source })?;
    if header.backing_name().is_some() || header.data_file() != DataFile::Embedded {
        return Err(HostedCheckpointError::MemberUsesExternalFiles { slot });
    }
    let disk = snapshot_from_store(
        &member_path,
        store,
        SnapshotKey::Id(snapshot),
        ViewSize::Saved,
    )?;
    let embedded = match state {
        StoredState::Snapshot(owner) | StoredState::RuntimeSnapshot(owner) => Some(owner),
        _ => None,
    };
    validate_state_role(embedded, slot, disk.state_length())?;
    let separate = match state {
        StoredState::Separate(owner, expected) | StoredState::Runtime(owner, expected)
            if owner == slot =>
        {
            let file = open_regular(&path.join(STATE))?;
            lock_immutable(&file)?;
            verify_state(&file, expected, scratch)?;
            let length = StateLength::from_bytes(file.metadata()?.len());
            validate_state_role(Some(owner), slot, length)?;
            Some(SeparateState {
                store: FileStore::new(file),
                length,
                generation: expected,
            })
        }
        _ => None,
    };
    Ok(HostedCheckpointDisk {
        disk,
        file,
        generation: member.generation,
        access: member.access,
        state: separate,
    })
}

fn verify_generation(
    file: &File,
    expected: DiskGeneration,
    slot: DiskSlot,
    scratch: &mut [u8],
) -> Result<(), HostedCheckpointError> {
    let found = file_generation(file, scratch)?;
    if found != expected {
        return Err(CheckpointFault::GenerationMismatch {
            slot,
            expected,
            found,
        }
        .into());
    }
    Ok(())
}

fn verify_state(
    file: &File,
    expected: DiskGeneration,
    scratch: &mut [u8],
) -> Result<(), HostedCheckpointError> {
    if file_generation(file, scratch)? != expected {
        return Err(HostedCheckpointError::StateChanged);
    }
    Ok(())
}

fn check_workspace(scratch: &[u8]) -> Result<(), HostedCheckpointError> {
    if scratch.is_empty() {
        return Err(HostedCheckpointError::WorkspaceEmpty);
    }
    Ok(())
}

fn check_bindings(
    required: &[DiskBinding],
    count: usize,
    found: impl Fn(usize) -> DiskBinding,
) -> Result<(), HostedCheckpointError> {
    if required.is_empty() {
        return Err(HostedCheckpointError::NoMembers);
    }
    Ok(validate_disk_bindings(required, count, found)?)
}

fn checkpoint_identity_bindings(
    required: &[CheckpointDiskIdentity],
    manifest: &Manifest,
    generation: impl Fn(&Member) -> DiskGeneration,
) -> Result<Vec<DiskBinding>, HostedCheckpointError> {
    let mut bindings = Vec::with_capacity(required.len());
    for identity in required {
        let slot = identity.slot();
        let member = manifest
            .members
            .iter()
            .find(|member| member.source.slot() == slot)
            .ok_or(CheckpointFault::MissingDisk { slot })?;
        bindings.push(identity.with_generation(generation(member)));
    }
    check_bindings(&bindings, manifest.members.len(), |index| {
        manifest.members[index].source
    })?;
    Ok(bindings)
}

fn check_carrier(
    required: &[DiskBinding],
    carrier: Option<DiskSlot>,
) -> Result<(), CheckpointFault> {
    if let Some(slot) = carrier.filter(|&slot| !required.iter().any(|entry| entry.slot() == slot)) {
        return Err(CheckpointFault::CarrierNotRequired { slot });
    }
    Ok(())
}

fn member_path(path: &Path, slot: DiskSlot) -> PathBuf {
    path.join(std::format!("disk-{:04x}.qcow2", slot.index()))
}

fn open_regular(path: &Path) -> io::Result<File> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular checkpoint file",
        ));
    }
    let file = File::open(path)?;
    if !replacement_matches(path, &file)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "checkpoint file was replaced while opening it",
        ));
    }
    Ok(file)
}

fn new_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
}
