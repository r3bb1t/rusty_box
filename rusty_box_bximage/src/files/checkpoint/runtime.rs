use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::vec::Vec;

use super::{
    CheckpointId, CheckpointStore, HostedCheckpointError, Manifest, Member, STATE, StoredState,
    check_workspace, file_generation, member_path, new_file,
};
use crate::checkpoint::{
    CheckpointDiskIdentity, CheckpointFault, DiskBinding, DiskSlot, ReadCheckpointState,
    StateLength, StateOffset, validate_state_role,
};
use crate::conversion::flatten_qcow2;
use crate::disk::{Attachment, ByteCount, DiskAccess, ReadDisk, WriteDisk};
use crate::qcow2::write::{CreateOptions, SnapshotCapture, WritableImage};
use crate::storage::{FileOffset, FileStore, ReadStore};

/// A stopped machine with exclusive access to its writable media.
pub trait CaptureRuntimeCheckpoint {
    type Error;

    fn capture_checkpoint(
        &mut self,
        stage: &mut RuntimeCheckpointStage<'_, '_>,
    ) -> Result<(), RuntimeCheckpointError<Self::Error>>;
}

#[derive(Debug, thiserror::Error)]
pub enum RuntimeCheckpointError<E> {
    #[error(transparent)]
    Store(#[from] HostedCheckpointError),
    #[error("could not capture the machine state")]
    Machine(#[source] E),
}

#[derive(Clone, Copy)]
pub struct RuntimeCheckpointRequest<'a> {
    pub id: CheckpointId,
    pub carrier: DiskSlot,
    pub snapshot: SnapshotCapture<'a>,
}

/// The immutable generations published by a successful capture.
pub struct PublishedRuntimeCheckpoint {
    id: CheckpointId,
    bindings: Vec<DiskBinding>,
}

impl PublishedRuntimeCheckpoint {
    pub const fn id(&self) -> CheckpointId {
        self.id
    }

    pub fn bindings(&self) -> &[DiskBinding] {
        &self.bindings
    }
}

/// Private files for a checkpoint capture. The machine stays exclusively
/// borrowed until the disk set and its bound state have been published.
pub struct RuntimeCheckpointStage<'work, 'metadata> {
    path: &'work Path,
    scratch: &'work mut [u8],
    carrier: DiskSlot,
    snapshot: SnapshotCapture<'metadata>,
    members: Vec<Member>,
    state: Option<StoredState>,
}

struct RuntimeSnapshotReader {
    store: FileStore,
    length: StateLength,
}

impl ReadCheckpointState for RuntimeSnapshotReader {
    type Error = io::Error;

    fn state_length(&self) -> StateLength {
        self.length
    }

    fn read_checkpoint_state(&mut self, offset: StateOffset, out: &mut [u8]) -> io::Result<()> {
        self.store
            .read_exact_at(FileOffset::from_bytes(offset.bytes()), out)
    }
}

/// Sequential output for a staged state's contents.
pub struct RuntimeStateWriter<'a>(&'a mut File);

impl Write for RuntimeStateWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl RuntimeCheckpointStage<'_, '_> {
    /// Flush and copy a disk's current guest bytes into a new generation.
    /// The attachment's live identity and generation proof are left intact.
    pub fn stage_disk(
        &mut self,
        slot: DiskSlot,
        disk: &mut Attachment,
        access: DiskAccess,
    ) -> Result<DiskBinding, HostedCheckpointError> {
        self.stage_member(slot, disk, access, None)
    }

    /// Stage the carrier with its live VMState in the QCOW2 internal snapshot.
    /// Stage any peers first. The callback serializes the stopped machine
    /// before the destination is built and its final generation is calculated.
    pub fn stage_snapshot_carrier<'machine, E>(
        &mut self,
        capture: impl FnOnce(&mut RuntimeStateWriter<'_>) -> Result<&'machine mut Attachment, E>,
    ) -> Result<DiskBinding, RuntimeCheckpointError<E>> {
        if self.state.is_some() {
            return Err(HostedCheckpointError::RuntimeStageSealed.into());
        }
        let tag = self.snapshot.name().bytes();
        // QEMU finds the VMState by the listed tag, then compares it to
        // the complete tag stored in each QCOW2 snapshot table.
        if tag.len() > u8::MAX as usize {
            return Err(HostedCheckpointError::RuntimeSnapshotTagTooLong {
                length: ByteCount::of(tag),
            }
            .into());
        }
        let mut output = tempfile::tempfile_in(self.path).map_err(HostedCheckpointError::from)?;
        let disk = capture(&mut RuntimeStateWriter(&mut output))
            .map_err(RuntimeCheckpointError::Machine)?;
        let length = StateLength::from_bytes(
            output
                .metadata()
                .map_err(HostedCheckpointError::from)?
                .len(),
        );
        validate_state_role(Some(self.carrier), self.carrier, length)
            .map_err(HostedCheckpointError::from)?;
        let mut state = RuntimeSnapshotReader {
            store: FileStore::new(output),
            length,
        };
        let binding = self.stage_member(self.carrier, disk, disk.access(), Some(&mut state))?;
        self.state = Some(StoredState::RuntimeSnapshot(self.carrier));
        Ok(binding)
    }

    fn stage_member(
        &mut self,
        slot: DiskSlot,
        disk: &mut Attachment,
        access: DiskAccess,
        state: Option<&mut RuntimeSnapshotReader>,
    ) -> Result<DiskBinding, HostedCheckpointError> {
        if self.state.is_some() {
            return Err(HostedCheckpointError::RuntimeStageSealed);
        }
        let identity = disk
            .checkpoint_identity()
            .ok_or(HostedCheckpointError::MissingRuntimeIdentity { slot })?;
        if slot != identity.slot() {
            return Err(CheckpointFault::UnexpectedDisk {
                slot: identity.slot(),
            }
            .into());
        }
        for member in &self.members {
            if member.source.slot() == slot {
                return Err(CheckpointFault::DuplicateRequiredSlot { slot }.into());
            }
            if member.source.medium() == identity.medium() {
                return Err(CheckpointFault::AliasedMedium {
                    first: member.source.slot(),
                    second: slot,
                    medium: identity.medium(),
                }
                .into());
            }
        }
        if disk.access() == DiskAccess::ReadOnly && access == DiskAccess::ReadWrite {
            return Err(HostedCheckpointError::RuntimeAccess { slot });
        }
        disk.flush()
            .map_err(|source| HostedCheckpointError::RuntimeFlush { slot, source })?;
        let output = new_file(&member_path(self.path, slot))?;
        let options = CreateOptions::new(disk.capacity());
        let staged = flatten_qcow2(disk, FileStore::new(output), options, self.scratch)
            .map_err(|source| HostedCheckpointError::RuntimeCopy { slot, source })?;
        let mut writer = WritableImage::open(staged.into_store())?;
        if let Some(state) = state {
            writer.create_snapshot_with_state(self.snapshot, state, self.scratch)?;
        } else {
            writer.create_snapshot(self.snapshot)?;
        }
        writer.flush()?;
        let generation = file_generation(writer.into_store().file(), self.scratch)?;
        let binding = identity.with_generation(generation);
        self.members.push(Member {
            source: binding,
            generation,
            access,
        });
        Ok(binding)
    }

    /// Serialize the stopped machine with the bindings returned by
    /// `stage_disk`. The carrier has to be in the staged set.
    pub fn write_state<E, F>(&mut self, write: F) -> Result<(), RuntimeCheckpointError<E>>
    where
        F: FnOnce(&mut RuntimeStateWriter<'_>) -> Result<(), E>,
    {
        let store = RuntimeCheckpointError::Store;
        if self.state.is_some() {
            return Err(store(HostedCheckpointError::RuntimeStageSealed));
        }
        if !self
            .members
            .iter()
            .any(|member| member.source.slot() == self.carrier)
        {
            return Err(store(
                CheckpointFault::CarrierNotRequired { slot: self.carrier }.into(),
            ));
        }
        let mut output = new_file(&self.path.join(STATE)).map_err(HostedCheckpointError::from)?;
        write(&mut RuntimeStateWriter(&mut output)).map_err(RuntimeCheckpointError::Machine)?;
        output.sync_all().map_err(HostedCheckpointError::from)?;
        let length = output
            .metadata()
            .map_err(HostedCheckpointError::from)?
            .len();
        validate_state_role(
            Some(self.carrier),
            self.carrier,
            StateLength::from_bytes(length),
        )
        .map_err(HostedCheckpointError::from)?;
        self.state = Some(StoredState::Runtime(
            self.carrier,
            file_generation(&output, self.scratch).map_err(HostedCheckpointError::from)?,
        ));
        Ok(())
    }
}

impl CheckpointStore {
    /// Capture the current machine and all its disks while holding an exclusive
    /// machine borrow. A failed stage leaves the published sets intact.
    pub fn publish_runtime<M: CaptureRuntimeCheckpoint>(
        &self,
        request: RuntimeCheckpointRequest<'_>,
        machine: &mut M,
        scratch: &mut [u8],
    ) -> Result<PublishedRuntimeCheckpoint, RuntimeCheckpointError<M::Error>> {
        check_workspace(scratch)?;
        let mut transaction = self.begin_transaction(request.id)?;
        let mut stage = RuntimeCheckpointStage {
            path: &transaction.path,
            scratch,
            carrier: request.carrier,
            snapshot: request.snapshot,
            members: Vec::new(),
            state: None,
        };
        machine.capture_checkpoint(&mut stage)?;
        let state = stage
            .state
            .ok_or(HostedCheckpointError::RuntimeStateMissing)?;
        let bindings = stage.members.iter().map(|member| member.source).collect();
        let manifest = Manifest {
            id: request.id,
            snapshot_id: request.snapshot.id().bytes().into(),
            state,
            members: stage.members,
        };
        self.finish_transaction(&mut transaction, manifest)?;
        Ok(PublishedRuntimeCheckpoint {
            id: request.id,
            bindings,
        })
    }

    /// Reopen a captured runtime checkpoint by ID and the VM's configured
    /// media identities. The committed manifest supplies the immutable
    /// generations, so reopening does not need the in-memory publication receipt.
    pub fn open_runtime_checkpoint(
        &self,
        id: CheckpointId,
        required: &[CheckpointDiskIdentity],
        scratch: &mut [u8],
    ) -> Result<super::HostedCheckpoint, HostedCheckpointError> {
        self.open_checkpoint_with(id, scratch, |manifest| {
            if !matches!(
                manifest.state,
                StoredState::Runtime(..) | StoredState::RuntimeSnapshot(_)
            ) {
                return Err(HostedCheckpointError::NotRuntimeCheckpoint { id });
            }
            let mut bindings = Vec::with_capacity(required.len());
            for identity in required {
                let slot = identity.slot();
                let member = manifest
                    .members
                    .iter()
                    .find(|member| member.source.slot() == slot)
                    .ok_or(CheckpointFault::MissingDisk { slot })?;
                bindings.push(identity.with_generation(member.generation));
            }
            super::check_bindings(&bindings, manifest.members.len(), |index| {
                manifest.members[index].source
            })?;
            Ok(bindings)
        })
    }
}
