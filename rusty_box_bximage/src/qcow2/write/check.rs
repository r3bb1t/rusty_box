use core::convert::Infallible;

use super::super::snapshot::directory_span;
use super::super::{FileSpan, Header, QcowVersion, RefcountWidth};
use super::geometry::WriteGeometry;
use super::snapshots::refresh_copied_flags;
use super::verify::CountedCluster;
use super::{MutationStatus, ReferenceCount, WriteError, write_at};
use crate::storage::{FileOffset, ReadStore, WriteStore};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClusterCount(u64);

impl ClusterCount {
    pub const fn count(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CheckReport {
    overcounted: ClusterCount,
    undercounted: ClusterCount,
    copied_flags: ClusterCount,
}

impl CheckReport {
    pub const fn overcounted(self) -> ClusterCount {
        self.overcounted
    }

    pub const fn undercounted(self) -> ClusterCount {
        self.undercounted
    }

    pub const fn copied_flags(self) -> ClusterCount {
        self.copied_flags
    }

    fn observe(&mut self, reference: &CountedCluster) {
        use core::cmp::Ordering;

        match reference.actual.0.cmp(&reference.expected.0) {
            Ordering::Greater => self.overcounted.0 += 1,
            Ordering::Less => self.undercounted.0 += 1,
            Ordering::Equal => {}
        }
        if reference.copied_inconsistent() {
            self.copied_flags.0 += 1;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepairMode {
    /// Reduce overcounts when all reachable structures and copied flags agree.
    Leaks,
    /// Rebuild counts within existing refcount blocks and regenerate active
    /// copied flags.
    Refcounts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RepairFault {
    #[error("rebuilding the count at {offset:?} needs a missing refcount block")]
    MissingRefcountBlock { offset: FileOffset },
    #[error("required count {expected:?} at {offset:?} exceeds {width:?}")]
    RefcountOverflow {
        offset: FileOffset,
        expected: ReferenceCount,
        width: RefcountWidth,
    },
}

/// Scan the active disk and its snapshot roots without changing the image.
/// Structural faults are returned separately from repairable refcount findings.
pub fn check<S: ReadStore>(store: &mut S) -> Result<CheckReport, WriteError<S::Error>> {
    let context = CheckContext::parse(store)?;
    let mut report = CheckReport::default();
    context
        .geometry
        .scan_counts(store, context.header, context.snapshots, |_, reference| {
            report.observe(&reference);
            Ok(())
        })?;
    Ok(report)
}

/// Repair the reference counts of a supported standalone image. Perform a full
/// structural validation pass before touching refcounts or copied flags. The
/// caller must hold exclusive access to an image that it has backed up.
pub fn repair<S: WriteStore>(
    store: &mut S,
    mode: RepairMode,
) -> Result<CheckReport, WriteError<S::Error>> {
    let context = CheckContext::parse(store)?;
    let geometry = context.geometry;
    let width = context.header.refcount_width();
    let max = u64::MAX >> (64 - width.bits());
    let mut report = CheckReport::default();
    geometry.scan_counts(
        store,
        context.header,
        context.snapshots,
        |store, reference| {
            if let RepairMode::Leaks = mode {
                if reference.actual.0 < reference.expected.0 || reference.copied_inconsistent() {
                    reference.verify()?;
                }
            }
            if reference.expected.0 > max {
                return Err(RepairFault::RefcountOverflow {
                    offset: reference.offset,
                    expected: reference.expected,
                    width,
                }
                .into());
            }
            if reference.actual != reference.expected {
                let slot = geometry.ref_slot(reference.offset.bytes() / geometry.cluster);
                if geometry.find_ref_block(store, slot)?.is_none() {
                    return Err(RepairFault::MissingRefcountBlock {
                        offset: reference.offset,
                    }
                    .into());
                }
            }
            report.observe(&reference);
            Ok(())
        },
    )?;

    geometry.set_dirty(store, MutationStatus::Active)?;
    geometry.scan_counts(
        store,
        context.header,
        context.snapshots,
        |store, reference| {
            if reference.actual != reference.expected {
                geometry.set_existing_refcount(store, reference.offset, reference.expected)?;
            }
            Ok(())
        },
    )?;
    if let RepairMode::Refcounts = mode {
        refresh_copied_flags(store, geometry, context.header.active_l1())?;
    }

    store.flush().map_err(WriteError::StoreFlush)?;
    geometry.verify(store, context.header, context.snapshots)?;
    if context.header.version() == QcowVersion::V3 {
        let flags = context.header.features().incompatible().bits() & !3;
        write_at(store, 72, &flags.to_be_bytes())?;
        store.flush().map_err(WriteError::StoreFlush)?;
    }
    Ok(report)
}

struct CheckContext {
    geometry: WriteGeometry,
    header: Header,
    snapshots: FileSpan,
}

impl CheckContext {
    fn parse<S: ReadStore>(store: &mut S) -> Result<Self, WriteError<S::Error>> {
        let header = Header::read(store).map_err(WriteError::ImageRead)?;
        let geometry = WriteGeometry::from_header(header)?;
        let length = store.length().map_err(WriteError::StoreLength)?;
        let snapshots = directory_span::<S, Infallible>(store, length, header)
            .map_err(WriteError::ImageRead)?;
        header
            .validate_regions(snapshots)
            .map_err(super::QcowError::from)
            .map_err(WriteError::ImageRead)?;
        Ok(Self {
            geometry,
            header,
            snapshots,
        })
    }
}
