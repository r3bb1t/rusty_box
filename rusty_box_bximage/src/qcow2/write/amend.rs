mod refcount_width;
mod version;

use super::super::{CompressionDecoder, QcowVersion, RefcountWidth};
use super::{ReferenceCount, WritableAuxiliary, WritableImage, WriteError, write_at};
use crate::disk::ByteCount;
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
    #[error("version upgrade needs {required:?} of header workspace, supplied {supplied:?}")]
    VersionWorkspace {
        required: ByteCount,
        supplied: ByteCount,
    },
    #[error("the upgraded header needs {required:?}, which exceeds the cluster size {cluster:?}")]
    VersionHeaderSpace {
        required: ByteCount,
        cluster: ByteCount,
    },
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
