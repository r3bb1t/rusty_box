use super::header::MAX_DIRECTORY_BYTES;
use super::{
    Auxiliary, CompressionDecoder, FileSpan, Header, Image, LogicalOffset, QcowError, ReadOrigin,
    Table, TableKind, wire,
};
use crate::disk::{ByteCount, GuestCapacity, GuestOffset, GuestRange, ReadDisk};
use crate::storage::{FileLength, FileOffset, ReadStore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotId<'a>(&'a [u8]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotName<'a>(&'a [u8]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotIdentity {
    Id,
    Name,
}

macro_rules! identity {
    ($type:ident, $kind:ident) => {
        impl<'a> $type<'a> {
            pub fn new(bytes: &'a [u8]) -> Result<Self, SnapshotFault> {
                if bytes.len() > u16::MAX as usize {
                    return Err(SnapshotFault::IdentityTooLarge {
                        identity: SnapshotIdentity::$kind,
                        found: ByteCount::of(bytes),
                    });
                }
                Ok(Self(bytes))
            }

            pub const fn bytes(self) -> &'a [u8] {
                self.0
            }
        }
    };
}

identity!(SnapshotId, Id);
identity!(SnapshotName, Name);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotKey<'a> {
    Id(SnapshotId<'a>),
    Name(SnapshotName<'a>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewSize {
    /// Use the capacity recorded when the snapshot was saved.
    Saved,
    /// Use the current active capacity, treating the region beyond the saved
    /// disk as unallocated.
    Active,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotIndex(pub(super) u32);

impl SnapshotIndex {
    pub const fn get(self) -> u32 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnixSeconds(u32);

impl UnixSeconds {
    pub const fn new(seconds: u32) -> Self {
        Self(seconds)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubsecondNanos(u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("subsecond value {found:?} is at least one second")]
pub struct TimestampPartFault {
    found: SubsecondNanos,
}

impl SubsecondNanos {
    pub const fn new(nanos: u32) -> Result<Self, TimestampPartFault> {
        if nanos < 1_000_000_000 {
            Ok(Self(nanos))
        } else {
            Err(TimestampPartFault { found: Self(nanos) })
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotTime {
    seconds: UnixSeconds,
    nanos: SubsecondNanos,
}

impl SnapshotTime {
    pub const fn new(seconds: UnixSeconds, nanos: SubsecondNanos) -> Self {
        Self { seconds, nanos }
    }

    pub const fn seconds(self) -> u32 {
        self.seconds.0
    }

    pub const fn subsecond_nanos(self) -> u32 {
        self.nanos.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmClockNanos(u64);

impl VmClockNanos {
    pub const fn new(nanos: u64) -> Self {
        Self(nanos)
    }

    pub const fn nanos(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstructionCount(u64);

impl InstructionCount {
    pub const fn count(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordedInstructions {
    NotRecorded,
    Count(InstructionCount),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmStateOffset(u64);

impl VmStateOffset {
    pub const ZERO: Self = Self(0);

    pub const fn from_bytes(offset: u64) -> Self {
        Self(offset)
    }

    pub const fn bytes(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmStateLength(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct VmStateBase(u64);

impl VmStateBase {
    pub(super) const fn bytes(self) -> u64 {
        self.0
    }
}

impl VmStateLength {
    pub const fn bytes(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotFault {
    #[error("snapshot identity {identity:?} is too long ({found:?})")]
    IdentityTooLarge {
        identity: SnapshotIdentity,
        found: ByteCount,
    },
    #[error("snapshot {index:?} has {found:?} bytes of extra data, exceeding the format limit")]
    ExtraDataTooLarge {
        index: SnapshotIndex,
        found: ByteCount,
    },
    #[error("snapshot directory entry {index:?} exceeds the table limit: {extent:?}")]
    DirectoryTooLarge {
        index: SnapshotIndex,
        extent: FileSpan,
    },
    #[error("snapshot directory position overflows at {at:?}")]
    DirectoryOffsetOverflow { at: FileOffset },
    #[error("snapshot {index:?} has an invalid timestamp")]
    Timestamp {
        index: SnapshotIndex,
        source: TimestampPartFault,
    },
    #[error("snapshot {index:?} does not cover its saved disk and VM state")]
    L1Coverage {
        index: SnapshotIndex,
        capacity: GuestCapacity,
        state: VmStateLength,
    },
    #[error("snapshot not found by {identity:?}")]
    NotFound { identity: SnapshotIdentity },
    #[error("snapshot {identity:?} matches entries {first:?} and {second:?}")]
    Ambiguous {
        identity: SnapshotIdentity,
        first: SnapshotIndex,
        second: SnapshotIndex,
    },
    #[error("VM state read at {at:?} for {requested:?} exceeds {length:?}")]
    VmStateOutside {
        at: VmStateOffset,
        requested: ByteCount,
        length: VmStateLength,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotEntry {
    index: SnapshotIndex,
    pub(super) table: Table,
    pub(super) span: FileSpan,
    pub(super) id: FileSpan,
    pub(super) name: FileSpan,
    extra: FileSpan,
    created: SnapshotTime,
    vm_clock: VmClockNanos,
    instructions: RecordedInstructions,
    capacity: GuestCapacity,
    state_length: VmStateLength,
    state_base: VmStateBase,
}

/// Identity of a saved root within the disk image that contains it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotGeneration {
    pub root: FileOffset,
    pub created: SnapshotTime,
}

impl SnapshotEntry {
    pub const fn index(self) -> SnapshotIndex {
        self.index
    }

    pub const fn capacity(self) -> GuestCapacity {
        self.capacity
    }

    pub const fn created(self) -> SnapshotTime {
        self.created
    }

    pub const fn vm_clock(self) -> VmClockNanos {
        self.vm_clock
    }

    pub const fn instructions(self) -> RecordedInstructions {
        self.instructions
    }

    pub const fn vm_state_length(self) -> VmStateLength {
        self.state_length
    }

    pub const fn generation(self) -> SnapshotGeneration {
        SnapshotGeneration {
            root: self.table.offset(),
            created: self.created,
        }
    }

    pub const fn id_length(self) -> ByteCount {
        self.id.length()
    }

    pub const fn name_length(self) -> ByteCount {
        self.name.length()
    }

    pub const fn extra_length(self) -> ByteCount {
        self.extra.length()
    }
}

pub(super) struct DirectoryCursor {
    header: Header,
    next: u64,
    index: u32,
}

impl DirectoryCursor {
    pub(super) fn new(header: Header) -> Self {
        Self {
            next: header.snapshots_offset().bytes(),
            header,
            index: 0,
        }
    }

    pub(super) fn next<S: ReadStore, A>(
        &mut self,
        store: &mut S,
        length: FileLength,
    ) -> Result<Option<SnapshotEntry>, QcowError<S::Error, A>> {
        if self.index == self.header.snapshot_count().get() {
            return Ok(None);
        }

        let overflow = SnapshotFault::DirectoryOffsetOverflow {
            at: FileOffset::from_bytes(self.next),
        };
        let start = self.next.checked_add(7).ok_or(overflow)? & !7;
        let mut bytes = [0; 40];
        wire::read(store, length, FileOffset::from_bytes(start), &mut bytes)?;
        let index = SnapshotIndex(self.index);
        let id_len = u64::from(wire::be_u16(&bytes, 12));
        let name_len = u64::from(wire::be_u16(&bytes, 14));
        let extra_len = u64::from(wire::be_u32(&bytes, 36));
        if extra_len > 1024 {
            return Err(SnapshotFault::ExtraDataTooLarge {
                index,
                found: ByteCount::from_bytes(extra_len),
            }
            .into());
        }
        let bytes_in_entry = 40 + extra_len + id_len + name_len;
        let end = start.checked_add(bytes_in_entry).ok_or(overflow)?;
        let size = end - self.header.snapshots_offset().bytes();
        let directory = FileSpan::new(self.header.snapshots_offset(), ByteCount::from_bytes(size));
        if size > MAX_DIRECTORY_BYTES {
            return Err(SnapshotFault::DirectoryTooLarge {
                index,
                extent: directory,
            }
            .into());
        }
        if !directory.fits(length) {
            return Err(super::StoreFault::OutsideFile {
                extent: directory,
                file_length: length,
            }
            .into());
        }

        let mut known_extra = [0; 24];
        let to_read = extra_len.min(known_extra.len() as u64) as usize;
        wire::read(
            store,
            length,
            FileOffset::from_bytes(start + 40),
            &mut known_extra[..to_read],
        )?;
        let state_length = VmStateLength(if extra_len >= 8 {
            wire::be_u64(&known_extra, 0)
        } else {
            u64::from(wire::be_u32(&bytes, 32))
        });
        let capacity = if extra_len >= 16 {
            GuestCapacity::from_bytes(wire::be_u64(&known_extra, 8))?
        } else {
            self.header.capacity()
        };
        let instructions = if extra_len >= 24 && wire::be_u64(&known_extra, 16) != u64::MAX {
            RecordedInstructions::Count(InstructionCount(wire::be_u64(&known_extra, 16)))
        } else {
            RecordedInstructions::NotRecorded
        };
        let nanos = SubsecondNanos::new(wire::be_u32(&bytes, 20))
            .map_err(|source| SnapshotFault::Timestamp { index, source })?;
        let table = Table::l1(
            FileOffset::from_bytes(wire::be_u64(&bytes, 0)),
            wire::be_u32(&bytes, 8),
            TableKind::InactiveL1,
            self.header.layout(),
            length,
        )?;
        let l1_coverage = self.header.layout().l1_coverage().bytes();
        let state_base = capacity
            .bytes()
            .div_ceil(l1_coverage)
            .checked_mul(l1_coverage)
            .ok_or(SnapshotFault::L1Coverage {
                index,
                capacity,
                state: state_length,
            })?;
        let total = state_base
            .checked_add(state_length.0)
            .ok_or(SnapshotFault::L1Coverage {
                index,
                capacity,
                state: state_length,
            })?;
        if total > u64::from(table.entries().get()) * l1_coverage {
            return Err(SnapshotFault::L1Coverage {
                index,
                capacity,
                state: state_length,
            }
            .into());
        }

        self.next = end;
        self.index += 1;
        Ok(Some(SnapshotEntry {
            index,
            table,
            capacity,
            state_length,
            state_base: VmStateBase(state_base),
            instructions,
            span: FileSpan::new(
                FileOffset::from_bytes(start),
                ByteCount::from_bytes(bytes_in_entry),
            ),
            id: FileSpan::new(
                FileOffset::from_bytes(start + 40 + extra_len),
                ByteCount::from_bytes(id_len),
            ),
            name: FileSpan::new(
                FileOffset::from_bytes(end - name_len),
                ByteCount::from_bytes(name_len),
            ),
            extra: FileSpan::new(
                FileOffset::from_bytes(start + 40),
                ByteCount::from_bytes(extra_len),
            ),
            created: SnapshotTime {
                seconds: UnixSeconds(wire::be_u32(&bytes, 16)),
                nanos,
            },
            vm_clock: VmClockNanos(wire::be_u64(&bytes, 24)),
        }))
    }
}

pub(super) fn directory_span<S: ReadStore, A>(
    store: &mut S,
    length: FileLength,
    header: Header,
) -> Result<FileSpan, QcowError<S::Error, A>> {
    let mut cursor = DirectoryCursor::new(header);
    while cursor.next::<S, A>(store, length)?.is_some() {}
    let start = header.snapshots_offset();
    Ok(FileSpan::new(
        start,
        ByteCount::from_bytes(cursor.next - start.bytes()),
    ))
}

pub struct SnapshotDirectory<'a, S, A, C> {
    image: &'a mut Image<S, A, C>,
    cursor: DirectoryCursor,
}

pub struct SnapshotRecord<'a, S, A, C> {
    image: &'a mut Image<S, A, C>,
    entry: SnapshotEntry,
}

impl<S: ReadStore, A: Auxiliary, C> SnapshotDirectory<'_, S, A, C> {
    pub fn next_entry(
        &mut self,
    ) -> Result<Option<SnapshotRecord<'_, S, A, C>>, QcowError<S::Error, A::Error>> {
        let length = self.image.file_length()?;
        let entry = self.cursor.next(&mut self.image.store, length)?;
        Ok(entry.map(|entry| SnapshotRecord {
            image: self.image,
            entry,
        }))
    }
}

impl<S: ReadStore, A: Auxiliary, C> SnapshotRecord<'_, S, A, C> {
    pub const fn metadata(&self) -> SnapshotEntry {
        self.entry
    }

    pub fn read_id<'a>(
        &mut self,
        scratch: &'a mut [u8],
    ) -> Result<SnapshotId<'a>, QcowError<S::Error, A::Error>> {
        Ok(SnapshotId::new(self.read_span(self.entry.id, scratch)?)?)
    }

    pub fn read_name<'a>(
        &mut self,
        scratch: &'a mut [u8],
    ) -> Result<SnapshotName<'a>, QcowError<S::Error, A::Error>> {
        Ok(SnapshotName::new(
            self.read_span(self.entry.name, scratch)?,
        )?)
    }

    pub fn read_extra<'a>(
        &mut self,
        scratch: &'a mut [u8],
    ) -> Result<&'a [u8], QcowError<S::Error, A::Error>> {
        self.read_span(self.entry.extra, scratch)
    }

    fn read_span<'a>(
        &mut self,
        span: FileSpan,
        scratch: &'a mut [u8],
    ) -> Result<&'a [u8], QcowError<S::Error, A::Error>> {
        let allocated = ByteCount::of(scratch);
        let target = scratch.get_mut(..span.length().bytes() as usize).ok_or(
            QcowError::InsufficientBuffer {
                required: span.length(),
                supplied: allocated,
            },
        )?;
        let length = self.image.file_length()?;
        wire::read(&mut self.image.store, length, span.offset(), target)?;
        Ok(target)
    }
}

impl<S: ReadStore, A: Auxiliary, C> Image<S, A, C> {
    pub fn snapshots(&mut self) -> SnapshotDirectory<'_, S, A, C> {
        let cursor = DirectoryCursor::new(self.header());
        SnapshotDirectory {
            image: self,
            cursor,
        }
    }

    pub fn snapshot_view(
        &mut self,
        key: SnapshotKey<'_>,
        size: ViewSize,
    ) -> Result<SnapshotView<'_, S, A, C>, QcowError<S::Error, A::Error>> {
        let selection = self.select_snapshot(key, size)?;
        Ok(SnapshotView {
            image: self,
            entry: selection.entry,
            capacity: selection.capacity,
        })
    }

    /// Retain the selected disk generation together with its bound stores.
    pub fn into_snapshot(
        mut self,
        key: SnapshotKey<'_>,
        size: ViewSize,
    ) -> Result<OwnedSnapshot<S, A, C>, QcowError<S::Error, A::Error>> {
        let selection = self.select_snapshot(key, size)?;
        Ok(OwnedSnapshot {
            image: self,
            selection,
        })
    }

    fn select_snapshot(
        &mut self,
        key: SnapshotKey<'_>,
        size: ViewSize,
    ) -> Result<SnapshotSelection, QcowError<S::Error, A::Error>> {
        let identity = match key {
            SnapshotKey::Id(_) => SnapshotIdentity::Id,
            SnapshotKey::Name(_) => SnapshotIdentity::Name,
        };
        let mut cursor = DirectoryCursor::new(self.header());
        let length = self.file_length()?;
        let mut found: Option<SnapshotEntry> = None;
        while let Some(entry) = cursor.next(&mut self.store, length)? {
            let matches = match key {
                SnapshotKey::Id(id) => matches_name(&mut self.store, length, entry.id, id.bytes())?,
                SnapshotKey::Name(name) => {
                    matches_name(&mut self.store, length, entry.name, name.bytes())?
                }
            };
            if matches {
                if let Some(first) = found {
                    return Err(SnapshotFault::Ambiguous {
                        identity,
                        first: first.index,
                        second: entry.index,
                    }
                    .into());
                }
                found = Some(entry);
            }
        }

        let entry = found.ok_or(SnapshotFault::NotFound { identity })?;
        let capacity = match size {
            ViewSize::Saved => entry.capacity,
            ViewSize::Active => self.header().capacity(),
        };
        Ok(SnapshotSelection { entry, capacity })
    }
}

pub(super) fn matches_name<S: ReadStore, A>(
    store: &mut S,
    length: FileLength,
    span: FileSpan,
    name: &[u8],
) -> Result<bool, QcowError<S::Error, A>> {
    if name.len() as u64 != span.length().bytes() {
        return Ok(false);
    }
    let mut buffer = [0; 128];
    let mut position = span.offset().bytes();
    for piece in name.chunks(buffer.len()) {
        let scratch = &mut buffer[..piece.len()];
        wire::read(store, length, FileOffset::from_bytes(position), scratch)?;
        if *scratch != *piece {
            return Ok(false);
        }
        position += piece.len() as u64;
    }
    Ok(true)
}

#[derive(Clone, Copy)]
struct SnapshotSelection {
    entry: SnapshotEntry,
    capacity: GuestCapacity,
}

pub struct OwnedSnapshot<S, A, C> {
    image: Image<S, A, C>,
    selection: SnapshotSelection,
}

impl<S: ReadStore, A: Auxiliary, C: CompressionDecoder> OwnedSnapshot<S, A, C> {
    pub const fn header(&self) -> Header {
        self.image.header()
    }

    pub const fn metadata(&self) -> SnapshotEntry {
        self.selection.entry
    }

    pub fn as_view(&mut self) -> SnapshotView<'_, S, A, C> {
        SnapshotView {
            image: &mut self.image,
            entry: self.selection.entry,
            capacity: self.selection.capacity,
        }
    }

    pub fn read_vm_state(
        &mut self,
        at: VmStateOffset,
        out: &mut [u8],
    ) -> Result<(), QcowError<S::Error, A::Error>> {
        self.as_view().read_vm_state(at, out)
    }

    pub fn into_image(self) -> Image<S, A, C> {
        self.image
    }
}

impl<S: ReadStore, A: Auxiliary, C: CompressionDecoder> ReadDisk for OwnedSnapshot<S, A, C> {
    type Error = QcowError<S::Error, A::Error>;

    fn capacity(&self) -> GuestCapacity {
        self.selection.capacity
    }

    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        self.as_view().read(at, out)
    }
}

pub struct SnapshotView<'a, S, A, C> {
    image: &'a mut Image<S, A, C>,
    entry: SnapshotEntry,
    capacity: GuestCapacity,
}

impl<S: ReadStore, A: Auxiliary, C: CompressionDecoder> SnapshotView<'_, S, A, C> {
    pub const fn metadata(&self) -> SnapshotEntry {
        self.entry
    }

    pub fn read_vm_state(
        &mut self,
        at: VmStateOffset,
        out: &mut [u8],
    ) -> Result<(), QcowError<S::Error, A::Error>> {
        let requested = ByteCount::of(out);
        let length = self.entry.state_length;
        if at
            .0
            .checked_add(requested.bytes())
            .is_none_or(|end| end > length.0)
        {
            return Err(SnapshotFault::VmStateOutside {
                at,
                requested,
                length,
            }
            .into());
        }
        self.image.read_mapped(
            self.entry.table,
            ReadOrigin::VmState,
            LogicalOffset::from_state(self.entry.state_base, at),
            out,
        )
    }
}

impl<S: ReadStore, A: Auxiliary, C: CompressionDecoder> ReadDisk for SnapshotView<'_, S, A, C> {
    type Error = QcowError<S::Error, A::Error>;

    fn capacity(&self) -> GuestCapacity {
        self.capacity
    }

    fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        GuestRange::checked(at, ByteCount::of(out), self.capacity)?;
        // A disk-only snapshot may come from an active root that still held
        // mappings above its guest capacity. Those mappings are outside it.
        let n = self
            .entry
            .capacity()
            .bytes()
            .saturating_sub(at.bytes())
            .min(out.len() as u64) as usize;
        let (disk, hidden) = out.split_at_mut(n);
        self.image.read_mapped(
            self.entry.table,
            ReadOrigin::Disk,
            LogicalOffset::from_guest(at),
            disk,
        )?;
        self.image.read_unallocated(
            ReadOrigin::Disk,
            GuestOffset::from_bytes(at.bytes() + n as u64),
            hidden,
        )
    }
}
