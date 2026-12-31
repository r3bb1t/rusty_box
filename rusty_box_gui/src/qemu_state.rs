//! Read-only inspection of QEMU state on a validated checkpoint set.

use rusty_box_bximage::checkpoint::{
    CheckpointSet, ReadCheckpointState, StateOffset, StateReadError,
};
use rusty_box_core::snap::qemu::configuration::{CheckpointFault, CheckpointPrefix};
pub use rusty_box_core::snap::qemu::configuration::{CheckpointInspection, MachineProfile};
use rusty_box_core::snap::{BoundedReader, ByteCount, SnapError, StreamOffset};

pub type InspectionError<E> = SnapError<CheckpointFault, StateReadError<E>>;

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
