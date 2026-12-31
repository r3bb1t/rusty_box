use super::super::{ClusterMapping, CompressionDecoder};
use super::{WritableAuxiliary, WritableImage, WriteError};
use crate::disk::{GuestCapacity, GuestOffset, ReadDisk};
use crate::storage::WriteStore;

/// A graph whose direct parent is leased for exclusive writes.
pub trait CommitAuxiliary<E>: WritableAuxiliary<E> {
    fn writable_backing_capacity(&self) -> Option<GuestCapacity>;
    fn grow_backing(&mut self, overlay: GuestCapacity) -> Result<(), WriteError<E>> {
        let backing = self
            .writable_backing_capacity()
            .ok_or(CommitFault::BackingUnavailable)?;
        Err(CommitFault::ShortBacking { backing, overlay }.into())
    }
    fn write_backing(&mut self, at: GuestOffset, bytes: &[u8]) -> Result<(), WriteError<E>>;
    fn flush_backing(&mut self) -> Result<(), WriteError<E>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CommitFault {
    #[error("commit requires the overlay's direct backing disk opened for exclusive writes")]
    BackingUnavailable,
    #[error("committing would change the inherited data of an internal snapshot")]
    OverlayHasSnapshots,
    #[error("backing capacity {backing:?} is smaller than the overlay capacity {overlay:?}")]
    ShortBacking {
        backing: GuestCapacity,
        overlay: GuestCapacity,
    },
    #[error("committing requires a nonempty workspace")]
    WorkspaceEmpty,
}

impl<S: WriteStore, C: CompressionDecoder, A: CommitAuxiliary<S::Error>> WritableImage<S, C, A> {
    /// Commit mapped guest bytes to the leased direct parent. A destination
    /// write failure can leave partial changes in the parent, but the overlay
    /// retains all its mappings, so it remains the source of truth on retry.
    pub fn commit_backing(&mut self, scratch: &mut [u8]) -> Result<(), WriteError<S::Error>> {
        self.commit_backing_checked(scratch, || Ok(()))
    }

    pub(crate) fn commit_backing_checked<F>(
        &mut self,
        scratch: &mut [u8],
        check_bindings: F,
    ) -> Result<(), WriteError<S::Error>>
    where
        F: FnOnce() -> Result<(), WriteError<S::Error>>,
    {
        self.require_ready()?;
        let header = self.image.header();
        if header.snapshot_count().get() != 0 {
            return Err(CommitFault::OverlayHasSnapshots.into());
        }
        let overlay = self.capacity();
        let backing = self
            .image
            .auxiliary
            .writable_backing_capacity()
            .filter(|_| header.backing_name().is_some())
            .ok_or(CommitFault::BackingUnavailable)?;
        if scratch.is_empty() && overlay.bytes() != 0 {
            return Err(CommitFault::WorkspaceEmpty.into());
        }
        if backing < overlay {
            self.image.auxiliary.grow_backing(overlay)?;
        }

        let mut cursor = 0;
        while cursor < overlay.bytes() {
            let at = GuestOffset::from_bytes(cursor);
            let span = self.image.mapping(at).map_err(Self::read_error)?;
            let mapped = span.length().bytes().min(overlay.bytes() - cursor);
            if span.mapping() == ClusterMapping::Unallocated {
                cursor += mapped;
                continue;
            }
            let count = mapped.min(scratch.len() as u64) as usize;
            self.read_for_update(at, &mut scratch[..count])?;
            self.image.auxiliary.write_backing(at, &scratch[..count])?;
            cursor += count as u64;
        }
        self.image.auxiliary.flush_backing()?;
        check_bindings()?;
        self.make_empty()
    }
}
