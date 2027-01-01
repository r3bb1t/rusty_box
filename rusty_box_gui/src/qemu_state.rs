//! Inspection and hosted restoration of QEMU checkpoints.

pub use rusty_box::params::CpuTopology;
use rusty_box::qemu_state::PcStateFault;
pub use rusty_box::qemu_state::{
    HostedPcResumeFault, PcCdrom, PcCdromFault, PcCheckpointInspection,
    PcCheckpointInspectionStatus, PcCpuPopulationFault, PcCpuTopology, PcIdeGeometry, PcProcessor,
    PcResumeInputs, UnsupportedPcCpuTopology, resume_hosted_pc_checkpoint,
};
use rusty_box_aarch64::qemu_state::{ArmCheckpointFault, ArmCheckpointInspection};
pub use rusty_box_aarch64::qemu_state::{
    ArmResumeInputs, ArmResumedCheckpoint, HostedArmCaptureFault, HostedArmCheckpointDisk,
    HostedArmCheckpointInspection, HostedArmInspectionFault, HostedArmResumeFault,
    QemuArmFlashAccess, QemuArmFlashBank, QemuArmFlashProfile, QemuArmMemory, QemuArmResumeProfile,
    inspect_hosted_arm_checkpoint, resume_hosted_arm_checkpoint,
};
use rusty_box_bximage::checkpoint::{
    CheckpointSet, ReadCheckpointState, StateOffset, StateReadError,
};
use rusty_box_core::snap::qemu::DecodeFault;
use rusty_box_core::snap::qemu::configuration::{CheckpointFault, CheckpointPrefix};
pub use rusty_box_core::snap::qemu::configuration::{CheckpointInspection, MachineProfile};
use rusty_box_core::snap::{BoundedReader, ByteCount, SnapError, StreamOffset};

pub type InspectionError<E> = SnapError<CheckpointFault, StateReadError<E>>;
pub type MachineInspectionError<F, E> = SnapError<DecodeFault<F>, StateReadError<E>>;

/// Verify the machine class, page size and RAM framing before reporting the
/// first device header. The checkpoint remains read-only.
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

/// Inspect PC state from the leased carrier through the first unsupported
/// device or the end of the stream. Supply at least 4 KiB of scratch space.
pub fn inspect_pc_checkpoint<D: ReadCheckpointState>(
    checkpoint: &mut CheckpointSet<'_, D>,
    scratch: &mut [u8],
) -> Result<PcCheckpointInspection, MachineInspectionError<PcStateFault, D::Error>> {
    inspect_pc_checkpoint_with_cpu_topology(checkpoint, scratch, PcCpuTopology::Single)
}

/// Inspect PC state using the CPU layout configured on the source machine.
pub fn inspect_pc_checkpoint_with_cpu_topology<D: ReadCheckpointState>(
    checkpoint: &mut CheckpointSet<'_, D>,
    scratch: &mut [u8],
    topology: PcCpuTopology,
) -> Result<PcCheckpointInspection, MachineInspectionError<PcStateFault, D::Error>> {
    checkpoint.inspect(|carrier| {
        let reader = BoundedReader::new(
            ByteCount::new(carrier.length().bytes()),
            |offset: StreamOffset, out: &mut [u8]| {
                carrier.read(StateOffset::from_bytes(offset.bytes()), out)
            },
        );
        rusty_box::qemu_state::inspect_pc_checkpoint_with_cpu_topology(reader, scratch, topology)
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
