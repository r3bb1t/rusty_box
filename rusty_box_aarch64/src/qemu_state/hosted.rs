use std::io::{self, Write};
use std::path::Path;
use std::vec::Vec;

use rusty_box_bximage::checkpoint::{CheckpointFault, CheckpointSet, DiskSlot, StateReadError};
use rusty_box_bximage::disk::{DiskAccess, GuestCapacity};
use rusty_box_bximage::files::checkpoint::{
    CaptureRuntimeCheckpoint, HostedCheckpoint, HostedCheckpointDisk, HostedCheckpointError,
    HostedStateError, RuntimeCheckpointError, RuntimeCheckpointStage, RuntimeStateWriter,
};
use rusty_box_core::snap::qemu::ram::{RamBlock, RamPageSize, RamRecord};
use rusty_box_core::snap::qemu::{DecodeFault, DeviceSection};
use rusty_box_core::snap::{ByteCount, ItemCount, SnapError, SnapWrite, StreamError, StreamResult};

use super::checkpoint::{PreparedArmState, arm_state_reader};
use super::platform::{FLASH_NAMES, MAIN_RAM_NAME};
use super::{
    ArmAuxiliaryRam, ArmCheckpointExportFault, ArmCheckpointFault, ArmCheckpointResumeFault,
    ArmResumeInputs, ArmResumedCheckpoint, ArmVirtioBlockFault, FirmwareCatalog, QemuArmFlashBank,
    inspect_arm_checkpoint_with_ram_records,
};
use crate::Access;

/// A QEMU Arm stream uses one 4 KiB scratch page for decoding or capture.
pub const HOSTED_ARM_CHECKPOINT_MIN_SCRATCH: ByteCount =
    ByteCount::new(RamPageSize::Kib4.bytes() as u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostedArmCheckpointDisk {
    pub slot: DiskSlot,
    pub capacity: GuestCapacity,
    pub access: DiskAccess,
}

/// Storage requirements declared by the leased QEMU Arm checkpoint.
#[derive(Debug)]
pub struct HostedArmCheckpointInspection {
    pub disk: HostedArmCheckpointDisk,
    pub first_unsupported: Option<DeviceSection>,
    ram_blocks: Vec<RamBlock>,
}

impl HostedArmCheckpointInspection {
    pub fn ram(&self) -> Option<ByteCount> {
        self.ram_length(MAIN_RAM_NAME)
    }

    pub fn flash(&self, bank: QemuArmFlashBank) -> Option<ByteCount> {
        self.ram_length(FLASH_NAMES[bank.index()])
    }

    pub fn auxiliary_ram(&self) -> impl Iterator<Item = &RamBlock> {
        self.ram_blocks.iter().filter(|block| {
            let name = block.name().as_bytes();
            name != MAIN_RAM_NAME && !FLASH_NAMES.contains(&name)
        })
    }

    pub fn ram_blocks(&self) -> &[RamBlock] {
        &self.ram_blocks
    }

    fn ram_length(&self, name: &[u8]) -> Option<ByteCount> {
        self.ram_blocks
            .iter()
            .find(|block| block.name().as_bytes() == name)
            .map(RamBlock::length)
    }
}

#[derive(Debug)]
pub enum HostedArmInspectionFault {
    DiskSet(CheckpointFault),
    MissingState,
    DiskCount(ItemCount),
    Scratch {
        required: ByteCount,
        supplied: ByteCount,
    },
    Stream(SnapError<DecodeFault<ArmCheckpointFault>, StateReadError<HostedStateError>>),
}

impl core::fmt::Display for HostedArmInspectionFault {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(out, "hosted QEMU Arm checkpoint inspection: {self:?}")
    }
}

impl core::error::Error for HostedArmInspectionFault {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::DiskSet(source) => Some(source),
            Self::Stream(source) => Some(source),
            Self::MissingState | Self::DiskCount(_) | Self::Scratch { .. } => None,
        }
    }
}

#[derive(Debug)]
pub enum HostedArmResumeFault<C> {
    Store(HostedCheckpointError),
    Preflight(HostedArmInspectionFault),
    BlockProfile(ArmVirtioBlockFault),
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
            Self::Preflight(source) => Some(source),
            Self::BlockProfile(source) => Some(source),
            Self::Machine(source) => Some(source),
        }
    }
}

/// Inspect storage requirements without creating a runtime disk fork.
pub fn inspect_hosted_arm_checkpoint(
    checkpoint: &mut HostedCheckpoint,
    scratch: &mut [u8],
) -> Result<HostedArmCheckpointInspection, HostedArmInspectionFault> {
    let disk = preflight(checkpoint, scratch)?;
    let mut ram_blocks = Vec::new();
    let state = arm_checkpoint_set(checkpoint)?
        .inspect(|carrier| {
            inspect_arm_checkpoint_with_ram_records(arm_state_reader(carrier), scratch, |record| {
                if let RamRecord::Block(block) = record {
                    ram_blocks.push(block);
                }
            })
        })
        .map_err(HostedArmInspectionFault::Stream)?;
    Ok(HostedArmCheckpointInspection {
        disk,
        first_unsupported: state.first_unsupported,
        ram_blocks,
    })
}

/// Open the native Arm interpreter over a private disk fork and the verified
/// machine state. Profile validation and VMState decoding happen before the
/// disk fork. On failure the borrowed storage may contain partially loaded
/// state.
pub fn resume_hosted_arm_checkpoint<'a, C: FirmwareCatalog + ArmAuxiliaryRam>(
    checkpoint: &mut HostedCheckpoint,
    fork_directory: &Path,
    inputs: ArmResumeInputs<'a, C>,
    scratch: &mut [u8],
) -> Result<ArmResumedCheckpoint<'a, C>, HostedArmResumeFault<C::RestoreError>> {
    let disk = preflight(checkpoint, scratch).map_err(HostedArmResumeFault::Preflight)?;
    let access = match disk.access {
        DiskAccess::ReadOnly => Access::ReadOnly,
        DiskAccess::ReadWrite => Access::ReadWrite,
    };
    inputs
        .profile
        .block
        .validate(disk.capacity.sectors(), access)
        .map_err(HostedArmResumeFault::BlockProfile)?;
    let prepared = arm_checkpoint_set(checkpoint)
        .map_err(HostedArmResumeFault::Preflight)?
        .inspect(|carrier| PreparedArmState::decode(carrier, inputs, scratch))
        .map_err(HostedArmResumeFault::Machine)?;
    let mut disks = checkpoint
        .fork_for_runtime(fork_directory, scratch)
        .map_err(HostedArmResumeFault::Store)?;
    let disk = disks.pop().ok_or(HostedArmResumeFault::Preflight(
        HostedArmInspectionFault::DiskCount(ItemCount::new(0)),
    ))?;
    prepared
        .activate(
            arm_checkpoint_set(checkpoint).map_err(HostedArmResumeFault::Preflight)?,
            disk,
        )
        .map_err(HostedArmResumeFault::Machine)
}

fn arm_checkpoint_set(
    checkpoint: &mut HostedCheckpoint,
) -> Result<CheckpointSet<'_, HostedCheckpointDisk>, HostedArmInspectionFault> {
    checkpoint
        .validate()
        .map_err(HostedArmInspectionFault::DiskSet)?
        .ok_or(HostedArmInspectionFault::MissingState)
}

fn preflight(
    checkpoint: &HostedCheckpoint,
    scratch: &[u8],
) -> Result<HostedArmCheckpointDisk, HostedArmInspectionFault> {
    let count = checkpoint.disk_count().get();
    if count != 1 {
        return Err(HostedArmInspectionFault::DiskCount(ItemCount::new(count)));
    }
    let supplied = ByteCount::new(scratch.len() as u64);
    if supplied < HOSTED_ARM_CHECKPOINT_MIN_SCRATCH {
        return Err(HostedArmInspectionFault::Scratch {
            required: HOSTED_ARM_CHECKPOINT_MIN_SCRATCH,
            supplied,
        });
    }
    let slot = checkpoint
        .state_owner()
        .ok_or(HostedArmInspectionFault::MissingState)?;
    let missing = || HostedArmInspectionFault::DiskSet(CheckpointFault::MissingDisk { slot });
    let capacity = checkpoint.disk_capacity(slot).ok_or_else(missing)?;
    let access = checkpoint.disk_access(slot).ok_or_else(missing)?;
    Ok(HostedArmCheckpointDisk {
        slot,
        capacity,
        access,
    })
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
