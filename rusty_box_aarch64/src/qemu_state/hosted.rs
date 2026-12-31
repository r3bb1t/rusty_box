use std::io::{self, Write};
use std::path::Path;

use rusty_box_bximage::checkpoint::CheckpointFault;
use rusty_box_bximage::files::checkpoint::{
    CaptureRuntimeCheckpoint, HostedCheckpoint, HostedCheckpointError, HostedStateError,
    RuntimeCheckpointError, RuntimeCheckpointStage, RuntimeStateWriter,
};
use rusty_box_core::snap::{ItemCount, SnapWrite, StreamError, StreamResult};

use super::{
    ArmAuxiliaryRam, ArmCheckpointExportFault, ArmCheckpointResumeFault, ArmResumeInputs,
    ArmResumedCheckpoint, FirmwareCatalog, resume_arm_checkpoint,
};

#[derive(Debug)]
pub enum HostedArmResumeFault<C> {
    Store(HostedCheckpointError),
    DiskSet(CheckpointFault),
    MissingState,
    DiskCount(ItemCount),
    Machine(ArmCheckpointResumeFault<HostedStateError, C>),
}

impl<C: core::fmt::Debug> core::fmt::Display for HostedArmResumeFault<C> {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(out, "hosted QEMU Arm restore: {self:?}")
    }
}

impl<C: core::error::Error + 'static> core::error::Error for HostedArmResumeFault<C> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Store(source) => Some(source),
            Self::DiskSet(source) => Some(source),
            Self::Machine(source) => Some(source),
            Self::MissingState | Self::DiskCount(_) => None,
        }
    }
}

/// Open the native Arm interpreter over a private disk fork and the verified
/// machine state. Copying and validation finish before the guest can execute.
pub fn resume_hosted_arm_checkpoint<'a, C: FirmwareCatalog + ArmAuxiliaryRam>(
    checkpoint: &mut HostedCheckpoint,
    fork_directory: &Path,
    inputs: ArmResumeInputs<'a, C>,
    scratch: &mut [u8],
) -> Result<ArmResumedCheckpoint<'a, C>, HostedArmResumeFault<C::RestoreError>> {
    if checkpoint.state_owner().is_none() {
        return Err(HostedArmResumeFault::MissingState);
    }
    let mut disks = checkpoint
        .fork_for_runtime(fork_directory, scratch)
        .map_err(HostedArmResumeFault::Store)?;
    if disks.len() != 1 {
        return Err(HostedArmResumeFault::DiskCount(ItemCount::new(disks.len())));
    }
    let disk = disks
        .pop()
        .ok_or(HostedArmResumeFault::DiskCount(ItemCount::new(0)))?;
    let set = checkpoint
        .validate()
        .map_err(HostedArmResumeFault::DiskSet)?
        .ok_or(HostedArmResumeFault::MissingState)?;
    resume_arm_checkpoint(set, disk, inputs, scratch).map_err(HostedArmResumeFault::Machine)
}

#[derive(Debug)]
pub enum HostedArmCaptureFault<C> {
    MissingDisk,
    State(ArmCheckpointExportFault<C, io::Error>),
}

impl<C: core::fmt::Debug> core::fmt::Display for HostedArmCaptureFault<C> {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(out, "hosted QEMU Arm capture: {self:?}")
    }
}

impl<C: core::error::Error + 'static> core::error::Error for HostedArmCaptureFault<C> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::State(source) => Some(source),
            Self::MissingDisk => None,
        }
    }
}

impl<C: FirmwareCatalog + ArmAuxiliaryRam> CaptureRuntimeCheckpoint
    for ArmResumedCheckpoint<'_, C>
{
    type Error = HostedArmCaptureFault<C::RestoreError>;

    fn capture_checkpoint(
        &mut self,
        stage: &mut RuntimeCheckpointStage<'_, '_>,
    ) -> Result<(), RuntimeCheckpointError<Self::Error>> {
        stage.stage_snapshot_carrier(|writer| {
            self.write_qemu_checkpoint(&mut StateWriter(writer), &mut [0; 4096])
                .map_err(HostedArmCaptureFault::State)?;
            self.machine_mut()
                .disk_attachment_mut()
                .and_then(crate::disk::Disk::image_attachment_mut)
                .ok_or(HostedArmCaptureFault::MissingDisk)
        })?;
        Ok(())
    }
}

struct StateWriter<'a, 'file>(&'a mut RuntimeStateWriter<'file>);

impl SnapWrite for StateWriter<'_, '_> {
    type Error = io::Error;

    fn write_bytes(&mut self, data: &[u8]) -> StreamResult<Self::Error> {
        self.0
            .write_all(data)
            .map_err(|source| StreamError::Write { at: None, source })
    }
}
