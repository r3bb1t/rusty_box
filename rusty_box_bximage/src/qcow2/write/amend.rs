mod downgrade;
mod refcount_width;
mod version;

use super::super::{CompressionDecoder, QcowVersion, RefcountWidth, SnapshotIndex, VmStateLength};
use super::{ReferenceCount, WritableAuxiliary, WritableImage, WriteError, write_at};
use crate::disk::{ByteCount, GuestCapacity};
use crate::storage::{FileOffset, WriteStore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefcountMode {
    Eager,
    Lazy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AmendFault {
    #[error("lazy refcounts require QCOW2 version 3")]
    LazyNeedsVersion3,
    #[error("version amendment needs {required:?} of header workspace, supplied {supplied:?}")]
    VersionWorkspace {
        required: ByteCount,
        supplied: ByteCount,
    },
    #[error("the rewritten header needs {required:?}, which exceeds the cluster size {cluster:?}")]
    VersionHeaderSpace {
        required: ByteCount,
        cluster: ByteCount,
    },
    #[error("QCOW2 version 2 cannot use an external data file")]
    DowngradeExternalData,
    #[error("QCOW2 version 2 cannot use extended L2 entries")]
    DowngradeExtendedL2,
    #[error(
        "snapshot {snapshot:?} with capacity {capacity:?} and VM state length {vm_state:?} cannot be represented in version 2"
    )]
    DowngradeSnapshot {
        snapshot: SnapshotIndex,
        capacity: GuestCapacity,
        vm_state: VmStateLength,
    },
    #[error("QCOW2 version 2 cannot represent the Zstandard cluster at {entry:?}")]
    DowngradeZstandard { entry: FileOffset },
    #[error("QCOW2 version 2 requires sixteen-bit refcounts")]
    RefcountWidthNeedsVersion3 { requested: RefcountWidth },
    #[error("reference count {count:?} at {offset:?} exceeds {requested:?} width")]
    RefcountWidthTooSmall {
        offset: FileOffset,
        count: ReferenceCount,
        requested: RefcountWidth,
    },
}

impl<S: WriteStore, C: CompressionDecoder, A: WritableAuxiliary<S::Error>> WritableImage<S, C, A> {
    /// Set the compatible lazy-refcounts feature flag. This writer durably
    /// records all refcount changes in either mode.
    pub fn amend_refcount_mode(&mut self, mode: RefcountMode) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let header = self.image.header();
        let compatible = header.features().compatible();
        let lazy = matches!(mode, RefcountMode::Lazy);
        if compatible.lazy_refcounts() == lazy {
            return Ok(());
        }
        if header.version() == QcowVersion::V2 {
            return Err(AmendFault::LazyNeedsVersion3.into());
        }
        let flags = (compatible.bits() & !1) | u64::from(lazy);
        self.begin_mutation()?;
        write_at(&mut self.image.store, 80, &flags.to_be_bytes())?;
        self.complete_snapshot_mutation()
    }
}
