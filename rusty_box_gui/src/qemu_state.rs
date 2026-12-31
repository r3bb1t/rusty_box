//! Inspection and hosted restoration of QEMU checkpoints.

use rusty_box::qemu_state::{PcCheckpointSections, PcStateFault};
use rusty_box_aarch64::qemu_state::{ArmCheckpointFault, ArmCheckpointInspection};
pub use rusty_box_aarch64::qemu_state::{
    ArmResumeInputs, ArmResumedCheckpoint, HostedArmCaptureFault, HostedArmResumeFault,
    QemuArmFlashAccess, QemuArmFlashProfile, QemuArmMemory, QemuArmResumeProfile,
    resume_hosted_arm_checkpoint,
};
use rusty_box_bximage::checkpoint::{
    CheckpointSet, ReadCheckpointState, StateOffset, StateReadError,
};
use rusty_box_core::snap::qemu::configuration::{CheckpointFault, CheckpointPrefix};
pub use rusty_box_core::snap::qemu::configuration::{CheckpointInspection, MachineProfile};
use rusty_box_core::snap::qemu::{
    CheckpointInventory, DecodeFault, DecodeOptions, DeviceSection, decode_checkpoint,
};
use rusty_box_core::snap::{BoundedReader, ByteCount, SnapError, StreamOffset};

pub type InspectionError<E> = SnapError<CheckpointFault, StateReadError<E>>;
pub type MachineInspectionError<F, E> = SnapError<DecodeFault<F>, StateReadError<E>>;

/// Verify the machine class, page size and RAM framing before reporting the
/// first unsupported device section. The checkpoint remains read-only.
pub fn inspect_checkpoint<D: ReadCheckpointState>(
    checkpoint: &mut CheckpointSet<'_, D>,
    profile: MachineProfile,
    scratch: &mut [u8],
) -> Result<CheckpointInspection, InspectionError<D::Error>> {
    checkpoint.inspect(|state| {
        let length = ByteCount::new(state.length().bytes());
        let mut reader = BoundedReader::new(length, |offset: StreamOffset, out: &mut [u8]| {
            state.read(StateOffset::from_bytes(offset.bytes()), out)
        });
        CheckpointPrefix::read(&mut reader, profile)?.inspect(&mut reader, scratch)
    })
}

/// Read supported PC state from the leased carrier. The caller can inspect
/// the decoded sections when the stream reaches an unsupported device.
pub fn inspect_pc_checkpoint<'a, D: ReadCheckpointState>(
    checkpoint: &mut CheckpointSet<'_, D>,
    scratch: &mut [u8],
    sections: &'a mut [Option<DeviceSection>],
    state: &mut PcCheckpointSections,
) -> Result<CheckpointInventory<'a>, MachineInspectionError<PcStateFault, D::Error>> {
    checkpoint.inspect(|carrier| {
        let reader = BoundedReader::new(
            ByteCount::new(carrier.length().bytes()),
            |offset: StreamOffset, out: &mut [u8]| {
                carrier.read(StateOffset::from_bytes(offset.bytes()), out)
            },
        );
        decode_checkpoint(
            reader,
            DecodeOptions::new(MachineProfile::PcI440FxV11_2),
            scratch,
            sections,
            state,
        )
    })
}

/// Check the Arm stream and report the decoded machine state and the first
/// unsupported device directly from the leased state carrier.
pub fn inspect_arm_checkpoint<D: ReadCheckpointState>(
    checkpoint: &mut CheckpointSet<'_, D>,
    scratch: &mut [u8],
) -> Result<ArmCheckpointInspection, MachineInspectionError<ArmCheckpointFault, D::Error>> {
    checkpoint.inspect(|carrier| {
        let reader = BoundedReader::new(
            ByteCount::new(carrier.length().bytes()),
            |offset: StreamOffset, out: &mut [u8]| {
                carrier.read(StateOffset::from_bytes(offset.bytes()), out)
            },
        );
        rusty_box_aarch64::qemu_state::inspect_arm_checkpoint(reader, scratch)
    })
}
