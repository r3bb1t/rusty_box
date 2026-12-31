use super::{Auxiliary, CompressionDecoder, OwnedSnapshot, QcowError, SnapshotView, VmStateOffset};
use crate::checkpoint::{ReadCheckpointState, StateLength, StateOffset};
use crate::storage::ReadStore;

impl<S: ReadStore, A: Auxiliary, C: CompressionDecoder> ReadCheckpointState
    for OwnedSnapshot<S, A, C>
{
    type Error = QcowError<S::Error, A::Error>;

    fn state_length(&self) -> StateLength {
        StateLength::from_bytes(self.metadata().vm_state_length().bytes())
    }

    fn read_checkpoint_state(
        &mut self,
        offset: StateOffset,
        out: &mut [u8],
    ) -> Result<(), Self::Error> {
        self.read_vm_state(VmStateOffset::from_bytes(offset.bytes()), out)
    }
}

impl<S: ReadStore, A: Auxiliary, C: CompressionDecoder> ReadCheckpointState
    for SnapshotView<'_, S, A, C>
{
    type Error = QcowError<S::Error, A::Error>;

    fn state_length(&self) -> StateLength {
        StateLength::from_bytes(self.metadata().vm_state_length().bytes())
    }

    fn read_checkpoint_state(
        &mut self,
        offset: StateOffset,
        out: &mut [u8],
    ) -> Result<(), Self::Error> {
        self.read_vm_state(VmStateOffset::from_bytes(offset.bytes()), out)
    }
}

#[cfg(feature = "std")]
impl ReadCheckpointState for crate::files::QcowSnapshot {
    type Error = <Self as crate::disk::ReadDisk>::Error;

    fn state_length(&self) -> StateLength {
        StateLength::from_bytes(self.metadata().vm_state_length().bytes())
    }

    fn read_checkpoint_state(
        &mut self,
        offset: StateOffset,
        out: &mut [u8],
    ) -> Result<(), Self::Error> {
        self.read_vm_state(VmStateOffset::from_bytes(offset.bytes()), out)
    }
}
