//! Reading and writing saved machine state, without naming a host.
//!
//! A device's snapshot body is a sequence of little-endian scalars and byte
//! arrays. Nothing about that needs `std::io` — but this port wrote it against
//! `io::Write`/`io::Read` and gated the whole surface on `std`, which puts it
//! out of reach of a device crate that must build `no_std`. These traits are
//! the same shape with the host removed: `std` supplies an adapter, and so
//! could a UEFI firmware volume, an in-memory buffer, or a replay log.
//!
//! Transport failures and device validation failures retain their types across
//! readers, nested sections and machines. This keeps streams usable without an
//! allocator and lets hosted adapters preserve the original I/O error.

mod bounded;
#[cfg(feature = "qemu-state")]
pub mod qemu;
use core::convert::Infallible;
use core::fmt;

pub use bounded::BoundedReader;

macro_rules! unit {
    ($name:ident, $raw:ty, $get:ident) => {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
        pub struct $name($raw);

        impl $name {
            pub const fn new(value: $raw) -> Self {
                Self(value)
            }

            pub const fn $get(self) -> $raw {
                self.0
            }
        }
    };
}

unit!(StreamOffset, u64, bytes);
unit!(ByteCount, u64, bytes);
unit!(SectionTag, u32, wire);
unit!(SectionLength, u64, bytes);
unit!(ItemCount, usize, items);
unit!(ItemLimit, usize, items);
unit!(LengthLimit, usize, bytes);
unit!(EncodedBoolean, u8, byte);
unit!(EncodedSnapshotVersion, u32, wire);

/// Why a length could not be interpreted on this host or in the format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LengthFault {
    CountExceedsLimit {
        found: u32,
        limit: ItemLimit,
    },
    BytesExceedLimit {
        found: ByteCount,
        limit: ByteCount,
    },
    CountDoesNotFitHost {
        found: u32,
    },
    BytesDoNotFitHost {
        found: ByteCount,
    },
    SumOverflow {
        base: ByteCount,
        addition: ByteCount,
    },
    ProductOverflow {
        part: ByteCount,
        count: u64,
    },
    BufferLengthDoesNotFitWire,
}

impl fmt::Display for LengthFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "snapshot length: {self:?}")
    }
}

impl core::error::Error for LengthFault {}

/// Failure in snapshot framing or transport. An offset is unknown for a
/// reborrowed slice whose original start was not recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamError<E> {
    Truncated {
        at: Option<StreamOffset>,
        requested: ByteCount,
        available: ByteCount,
    },
    TrailingBytes {
        section: Option<SectionTag>,
        remaining: ByteCount,
    },
    SectionOverrun {
        section: SectionTag,
        declared: SectionLength,
        attempted: SectionLength,
    },
    SectionUnderrun {
        section: SectionTag,
        declared: SectionLength,
        written: SectionLength,
    },
    NonCanonicalBoolean {
        at: Option<StreamOffset>,
        found: EncodedBoolean,
    },
    Length(LengthFault),
    Read {
        at: Option<StreamOffset>,
        source: E,
    },
    Write {
        at: Option<StreamOffset>,
        source: E,
    },
}

impl<E> StreamError<E> {
    pub fn map_source<F, C: FnOnce(E) -> F>(self, convert: C) -> StreamError<F> {
        match self {
            Self::Truncated {
                at,
                requested,
                available,
            } => StreamError::Truncated {
                at,
                requested,
                available,
            },
            Self::TrailingBytes { section, remaining } => {
                StreamError::TrailingBytes { section, remaining }
            }
            Self::SectionOverrun {
                section,
                declared,
                attempted,
            } => StreamError::SectionOverrun {
                section,
                declared,
                attempted,
            },
            Self::SectionUnderrun {
                section,
                declared,
                written,
            } => StreamError::SectionUnderrun {
                section,
                declared,
                written,
            },
            Self::NonCanonicalBoolean { at, found } => {
                StreamError::NonCanonicalBoolean { at, found }
            }
            Self::Length(source) => StreamError::Length(source),
            Self::Read { at, source } => StreamError::Read {
                at,
                source: convert(source),
            },
            Self::Write { at, source } => StreamError::Write {
                at,
                source: convert(source),
            },
        }
    }
}

impl<E> From<LengthFault> for StreamError<E> {
    fn from(source: LengthFault) -> Self {
        Self::Length(source)
    }
}

impl<E: fmt::Display> fmt::Display for StreamError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated {
                at,
                requested,
                available,
            } => {
                write!(
                    f,
                    "snapshot ended mid-record: needed {} bytes, found {}",
                    requested.bytes(),
                    available.bytes()
                )?;
                if let Some(at) = at {
                    write!(f, " (read started at byte {})", at.bytes())?;
                }
                Ok(())
            }
            Self::TrailingBytes { section, remaining } => {
                write!(
                    f,
                    "snapshot section {section:?} has {} trailing bytes",
                    remaining.bytes()
                )
            }
            Self::SectionOverrun {
                section,
                declared,
                attempted,
            } => {
                write!(
                    f,
                    "snapshot section {} wrote {} of {} declared bytes",
                    section.wire(),
                    attempted.bytes(),
                    declared.bytes()
                )
            }
            Self::SectionUnderrun {
                section,
                declared,
                written,
            } => {
                write!(
                    f,
                    "snapshot section {} wrote {} of {} declared bytes",
                    section.wire(),
                    written.bytes(),
                    declared.bytes()
                )
            }
            Self::NonCanonicalBoolean { at, found } => {
                write!(
                    f,
                    "non-canonical snapshot boolean {} at {at:?}",
                    found.byte()
                )
            }
            Self::Length(source) => source.fmt(f),
            Self::Read { at, source } => write!(f, "reading snapshot at {at:?}: {source}"),
            Self::Write { at, source } => write!(f, "writing snapshot at {at:?}: {source}"),
        }
    }
}

impl<E: core::error::Error + 'static> core::error::Error for StreamError<E> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Length(source) => Some(source),
            Self::Read { source, .. } | Self::Write { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// A snapshot operation failed in the stream or in the machine or device
/// consuming it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapError<V, E = Infallible> {
    Stream(StreamError<E>),
    Rejected(V),
}

impl<V, E> SnapError<V, E> {
    pub fn map_fault<F, C: FnOnce(V) -> F>(self, convert: C) -> SnapError<F, E> {
        match self {
            Self::Stream(source) => SnapError::Stream(source),
            Self::Rejected(source) => SnapError::Rejected(convert(source)),
        }
    }

    pub fn map_source<F, C: FnOnce(E) -> F>(self, convert: C) -> SnapError<V, F> {
        match self {
            Self::Stream(source) => SnapError::Stream(source.map_source(convert)),
            Self::Rejected(source) => SnapError::Rejected(source),
        }
    }
}

impl<V> SnapError<V> {
    /// Lift a validation result into a fallible transport.
    pub fn with_transport<E>(self) -> SnapError<V, E> {
        self.map_source(|impossible| match impossible {})
    }
}

impl<V, E> From<StreamError<E>> for SnapError<V, E> {
    fn from(source: StreamError<E>) -> Self {
        Self::Stream(source)
    }
}

impl<V, E> From<LengthFault> for SnapError<V, E> {
    fn from(source: LengthFault) -> Self {
        Self::Stream(source.into())
    }
}

impl<V: fmt::Display, E: fmt::Display> fmt::Display for SnapError<V, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stream(source) => source.fmt(f),
            Self::Rejected(source) => source.fmt(f),
        }
    }
}

impl<V, E> core::error::Error for SnapError<V, E>
where
    V: core::error::Error + 'static,
    E: core::error::Error + 'static,
{
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Stream(source) => Some(source),
            Self::Rejected(source) => Some(source),
        }
    }
}

pub type SnapResult<T, V, E = Infallible> = Result<T, SnapError<V, E>>;
pub type StreamResult<E, T = ()> = Result<T, StreamError<E>>;

/// Somewhere a snapshot body can be written.
///
/// One required method; the scalars are provided, so an implementor supplies
/// bytes and inherits the encoding. Little-endian throughout, matching the
/// on-disk format this port already writes.
pub trait SnapWrite {
    type Error;

    fn write_bytes(&mut self, bytes: &[u8]) -> StreamResult<Self::Error>;

    #[inline]
    fn write_u8(&mut self, value: u8) -> StreamResult<Self::Error> {
        self.write_bytes(&[value])
    }

    /// A bool occupies one byte, `1` or `0` — the encoding already on disk, and
    /// the only two [`SnapRead::read_bool`] will accept back.
    #[inline]
    fn write_bool(&mut self, value: bool) -> StreamResult<Self::Error> {
        self.write_u8(u8::from(value))
    }

    #[inline]
    fn write_u16(&mut self, value: u16) -> StreamResult<Self::Error> {
        self.write_bytes(&value.to_le_bytes())
    }

    #[inline]
    fn write_u32(&mut self, value: u32) -> StreamResult<Self::Error> {
        self.write_bytes(&value.to_le_bytes())
    }

    #[inline]
    fn write_u64(&mut self, value: u64) -> StreamResult<Self::Error> {
        self.write_bytes(&value.to_le_bytes())
    }

    #[inline]
    fn write_i64(&mut self, value: i64) -> StreamResult<Self::Error> {
        self.write_bytes(&value.to_le_bytes())
    }
}

/// Somewhere a snapshot body can be read from.
///
/// `read_bytes` fills the buffer or fails: a short read is a truncated
/// snapshot, never a partial success, because a device that got half its state
/// cannot tell which half.
pub trait SnapRead {
    type Error;

    fn position(&self) -> Option<StreamOffset> {
        None
    }

    fn read_bytes(&mut self, out: &mut [u8]) -> StreamResult<Self::Error>;

    #[inline]
    fn read_u8(&mut self) -> StreamResult<Self::Error, u8> {
        let mut byte = [0u8; 1];
        self.read_bytes(&mut byte)?;
        Ok(byte[0])
    }

    /// Only `0` and `1` are accepted.
    ///
    /// A byte outside that is not a true-ish value, it is a stream that has
    /// desynchronised — the reader is at an offset the writer never wrote a
    /// bool to — and reading on would decode every later field from the wrong
    /// place. This is the format's rule, not an implementor's choice, so it
    /// lives in the default rather than in each reader.
    #[inline]
    fn read_bool(&mut self) -> StreamResult<Self::Error, bool> {
        let at = self.position();
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            found => Err(StreamError::NonCanonicalBoolean {
                at,
                found: EncodedBoolean::new(found),
            }),
        }
    }

    #[inline]
    fn read_u16(&mut self) -> StreamResult<Self::Error, u16> {
        let mut bytes = [0u8; 2];
        self.read_bytes(&mut bytes)?;
        Ok(u16::from_le_bytes(bytes))
    }

    #[inline]
    fn read_u32(&mut self) -> StreamResult<Self::Error, u32> {
        let mut bytes = [0u8; 4];
        self.read_bytes(&mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    #[inline]
    fn read_u64(&mut self) -> StreamResult<Self::Error, u64> {
        let mut bytes = [0u8; 8];
        self.read_bytes(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    #[inline]
    fn read_i64(&mut self) -> StreamResult<Self::Error, i64> {
        let mut bytes = [0u8; 8];
        self.read_bytes(&mut bytes)?;
        Ok(i64::from_le_bytes(bytes))
    }

    /// Read how many items follow, refusing a count the reader could not
    /// possibly satisfy.
    ///
    /// `maximum` is what this particular field can mean — a device's queue
    /// capacity, a machine's CPU count — and [`MAX_COUNT`] bounds it again, so
    /// a corrupt stream cannot make a caller loop billions of times before the
    /// truncation is noticed. Both bounds apply; the tighter one wins.
    #[inline]
    fn read_count(&mut self, maximum: ItemLimit) -> StreamResult<Self::Error, ItemCount> {
        let found = self.read_u32()?;
        let limit = ItemLimit::new(maximum.items().min(MAX_COUNT));
        let value =
            usize::try_from(found).map_err(|_| LengthFault::CountDoesNotFitHost { found })?;
        if value > limit.items() {
            return Err(LengthFault::CountExceedsLimit { found, limit }.into());
        }
        Ok(ItemCount::new(value))
    }

    /// Read a byte length within both the caller's and the format's limits.
    #[inline]
    fn read_len(&mut self, maximum: LengthLimit) -> StreamResult<Self::Error, usize> {
        let found = ByteCount::new(self.read_u64()?);
        let limit = ByteCount::new(
            u64::try_from(maximum.bytes())
                .unwrap_or(u64::MAX)
                .min(MAX_SECTION_LEN),
        );
        if found > limit {
            return Err(LengthFault::BytesExceedLimit { found, limit }.into());
        }
        usize::try_from(found.bytes()).map_err(|_| LengthFault::BytesDoNotFitHost { found }.into())
    }
}

/// A reborrow writes wherever the thing it borrows writes.
///
/// Nesting one bounded writer inside another is how a section that contains
/// records is written, and each level hands the next a `&mut` — without this
/// the inner level would have to take the outer one by value and give it back.
impl<T: SnapWrite + ?Sized> SnapWrite for &mut T {
    type Error = T::Error;

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) -> StreamResult<Self::Error> {
        (**self).write_bytes(bytes)
    }
}

/// A reborrow reads wherever the thing it borrows reads, for the same reason.
impl<T: SnapRead + ?Sized> SnapRead for &mut T {
    type Error = T::Error;

    fn position(&self) -> Option<StreamOffset> {
        (**self).position()
    }

    #[inline]
    fn read_bytes(&mut self, out: &mut [u8]) -> StreamResult<Self::Error> {
        (**self).read_bytes(out)
    }
}

/// Bytes already in memory are a snapshot source: reading consumes from the
/// front. This is the source a `no_std` machine restoring from a firmware
/// volume has, and the one a test that just saved into a buffer wants back.
impl SnapRead for &[u8] {
    type Error = Infallible;

    #[inline]
    fn read_bytes(&mut self, out: &mut [u8]) -> StreamResult<Self::Error> {
        if out.len() > self.len() {
            return Err(StreamError::Truncated {
                at: None,
                requested: ByteCount::new(out.len() as u64),
                available: ByteCount::new(self.len() as u64),
            });
        }
        let (head, tail) = self.split_at(out.len());
        out.copy_from_slice(head);
        *self = tail;
        Ok(())
    }
}

/// A growable buffer is a snapshot sink. Its only failure is the allocator's,
/// which `push`-shaped growth reports by aborting, so this never returns `Err`.
#[cfg(feature = "alloc")]
impl SnapWrite for alloc::vec::Vec<u8> {
    type Error = Infallible;

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) -> StreamResult<Self::Error> {
        self.extend_from_slice(bytes);
        Ok(())
    }
}

/// The largest byte length any single section may declare.
///
/// A ceiling on what a stream can ask a reader to believe: without it a corrupt
/// length turns straight into an allocation or a loop bound. It is a property
/// of the format, not of a host, which is why it lives beside the traits.
pub const MAX_SECTION_LEN: u64 = 4 * 1024 * 1024 * 1024;

/// The largest item count any field may declare, under the same rule.
pub const MAX_COUNT: usize = 1 << 20;

/// The version every device's section body carries as its first `u32`.
///
/// A device checks it before decoding a byte, so a body written by a build
/// that laid its state out differently is refused rather than misread. It is
/// the format's, not any one device's, which is why every device reads the
/// same constant.
pub const SECTION_VERSION: u32 = 1;

/// [`checked_len_add`] against the format's own ceiling.
///
/// Section lengths are almost always bounded by [`MAX_SECTION_LEN`] and by
/// nothing tighter, so a device says what it is adding and not, every time,
/// which ceiling it is adding under.
#[inline]
pub fn checked_section_len_add(lhs: u64, rhs: u64) -> Result<u64, LengthFault> {
    checked_len_add(lhs, rhs, MAX_SECTION_LEN)
}

/// [`checked_len_mul`] against the format's own ceiling.
#[inline]
pub fn checked_section_len_mul(lhs: u64, rhs: u64) -> Result<u64, LengthFault> {
    checked_len_mul(lhs, rhs, MAX_SECTION_LEN)
}

/// A device that owns exactly one section of the snapshot stream.
///
/// The tag travels with the device rather than with the call site, so a body
/// can never be written under another device's identity, and the declared
/// length can never be computed from a different device than the one that
/// fills it — the whole section is derived from a single `&D`.
pub trait SnapshotSection {
    /// This device's identity in the stream.
    const TAG: SectionTag;

    /// A device-specific validation error.
    type Fault;

    /// What a restore hands back for the machine to act on. `()` means the
    /// device's state is entirely its own: nothing outside it has to move.
    type Restored;

    /// The exact byte length [`Self::save`] will write. Validating the state it
    /// would serialize is part of the answer, so an unserializable device fails
    /// here rather than half-way through a section body.
    fn snapshot_len(&self) -> SnapResult<SectionLength, Self::Fault>;

    fn save<W: SnapWrite>(&self, writer: &mut W) -> SnapResult<(), Self::Fault, W::Error>;

    fn restore<R: SnapRead>(
        &mut self,
        reader: &mut R,
    ) -> SnapResult<Self::Restored, Self::Fault, R::Error>;
}

/// Add `len` to `base`, refusing a total that cannot be represented or that
/// exceeds `bound`.
///
/// Section lengths are computed from guest-influenced sizes, so the arithmetic
/// is checked rather than trusted: a length that wrapped would declare a small
/// section and then write a large one.
#[inline]
pub fn checked_len_add(base: u64, len: u64, bound: u64) -> Result<u64, LengthFault> {
    let found = base.checked_add(len).ok_or(LengthFault::SumOverflow {
        base: ByteCount::new(base),
        addition: ByteCount::new(len),
    })?;
    check_wire_bound(found, bound)
}

/// Multiply, with the same rule.
#[inline]
pub fn checked_len_mul(lhs: u64, rhs: u64, bound: u64) -> Result<u64, LengthFault> {
    let found = lhs.checked_mul(rhs).ok_or(LengthFault::ProductOverflow {
        part: ByteCount::new(lhs),
        count: rhs,
    })?;
    check_wire_bound(found, bound)
}

#[inline]
fn check_wire_bound(found: u64, limit: u64) -> Result<u64, LengthFault> {
    if found > limit {
        return Err(LengthFault::BytesExceedLimit {
            found: ByteCount::new(found),
            limit: ByteCount::new(limit),
        });
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_display_includes_the_read_offset_when_known() {
        extern crate std;

        let error = StreamError::<Infallible>::Truncated {
            at: Some(StreamOffset::new(12)),
            requested: ByteCount::new(4),
            available: ByteCount::new(1),
        };
        assert_eq!(
            std::format!("{error}"),
            "snapshot ended mid-record: needed 4 bytes, found 1 (read started at byte 12)"
        );
        let mut bytes = &[0][..];
        let error = bytes.read_u32().unwrap_err();
        assert_eq!(
            std::format!("{error}"),
            "snapshot ended mid-record: needed 4 bytes, found 1"
        );
    }

    struct Buffer {
        bytes: [u8; 64],
        len: usize,
        read: usize,
    }

    impl Default for Buffer {
        fn default() -> Self {
            Self {
                bytes: [0; 64],
                len: 0,
                read: 0,
            }
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct BufferFull;

    impl SnapWrite for Buffer {
        type Error = BufferFull;

        fn write_bytes(&mut self, bytes: &[u8]) -> StreamResult<Self::Error> {
            let end = self.len + bytes.len();
            let room = self
                .bytes
                .get_mut(self.len..end)
                .ok_or(StreamError::Write {
                    at: Some(StreamOffset::new(self.len as u64)),
                    source: BufferFull,
                })?;
            room.copy_from_slice(bytes);
            self.len = end;
            Ok(())
        }
    }

    impl SnapRead for Buffer {
        type Error = Infallible;

        fn read_bytes(&mut self, out: &mut [u8]) -> StreamResult<Self::Error> {
            let end = self.read + out.len();
            let taken = self
                .bytes
                .get(self.read..end)
                .filter(|_| end <= self.len)
                .ok_or(StreamError::Truncated {
                    at: Some(StreamOffset::new(self.read as u64)),
                    requested: ByteCount::new(out.len() as u64),
                    available: ByteCount::new(self.len.saturating_sub(self.read) as u64),
                })?;
            out.copy_from_slice(taken);
            self.read = end;
            Ok(())
        }
    }

    /// Every scalar comes back as it went in, in the order it went in — the
    /// property a saved machine's whole state rests on.
    #[test]
    fn every_scalar_round_trips_little_endian() {
        let mut buffer = Buffer::default();
        buffer.write_u8(0xA5).unwrap();
        buffer.write_bool(true).unwrap();
        buffer.write_bool(false).unwrap();
        buffer.write_u16(0x1234).unwrap();
        buffer.write_u32(0xDEAD_BEEF).unwrap();
        buffer.write_u64(0x0123_4567_89AB_CDEF).unwrap();
        buffer.write_i64(-2).unwrap();
        buffer.write_bytes(&[1, 2, 3]).unwrap();

        assert_eq!(buffer.read_u8().unwrap(), 0xA5);
        assert!(buffer.read_bool().unwrap());
        assert!(!buffer.read_bool().unwrap());
        assert_eq!(buffer.read_u16().unwrap(), 0x1234);
        assert_eq!(buffer.read_u32().unwrap(), 0xDEAD_BEEF);
        assert_eq!(buffer.read_u64().unwrap(), 0x0123_4567_89AB_CDEF);
        assert_eq!(buffer.read_i64().unwrap(), -2);
        let mut tail = [0u8; 3];
        buffer.read_bytes(&mut tail).unwrap();
        assert_eq!(tail, [1, 2, 3]);
    }

    /// A byte that is neither 0 nor 1 means the reader is at an offset the
    /// writer never wrote a bool to, so every later field would decode from the
    /// wrong place. Rejecting it is what stops a desynchronised stream from
    /// being silently accepted as a machine.
    #[test]
    fn a_non_canonical_boolean_is_a_desynchronised_stream() {
        let mut buffer = Buffer::default();
        buffer.write_u8(2).unwrap();
        assert_eq!(
            buffer.read_bool(),
            Err(StreamError::NonCanonicalBoolean {
                at: None,
                found: EncodedBoolean::new(2)
            })
        );
    }

    #[test]
    fn malformed_boolean_reports_the_encoded_byte() {
        let mut source: &[u8] = &[0xFF];
        assert!(matches!(
            source.read_bool(),
            Err(StreamError::NonCanonicalBoolean { found, .. }) if found.byte() == 0xff
        ));
    }

    /// The byte order is the format's, not the host's. Asserting it explicitly
    /// is what keeps a snapshot written on one machine readable on another.
    #[test]
    fn scalars_are_written_little_endian_on_every_host() {
        let mut buffer = Buffer::default();
        buffer.write_u32(0x1122_3344).unwrap();
        assert_eq!(&buffer.bytes[..4], &[0x44, 0x33, 0x22, 0x11]);
    }

    /// A short read is a truncated snapshot, never a partial success: a device
    /// handed half its state cannot tell which half it got.
    #[test]
    fn a_short_read_fails_rather_than_returning_less() {
        let mut buffer = Buffer::default();
        buffer.write_u16(0xBEEF).unwrap();
        let mut too_much = [0u8; 4];
        assert!(
            matches!(buffer.read_bytes(&mut too_much), Err(StreamError::Truncated { requested, available, .. }) if requested.bytes() == 4 && available.bytes() == 2)
        );
    }

    /// Saving into a buffer and reading it straight back is the round trip
    /// every device test performs, so the two in-memory endpoints must agree.
    #[cfg(feature = "alloc")]
    #[test]
    fn a_buffer_written_as_a_sink_reads_back_as_a_source() {
        let mut sink = alloc::vec::Vec::new();
        sink.write_u32(0xFEED_FACE).unwrap();
        sink.write_bool(true).unwrap();

        let mut source: &[u8] = &sink;
        assert_eq!(source.read_u32().unwrap(), 0xFEED_FACE);
        assert!(source.read_bool().unwrap());
        assert_eq!(source.len(), 0, "a source is consumed as it is read");
        assert!(matches!(
            source.read_u8(),
            Err(StreamError::Truncated { .. })
        ));
    }

    /// A count is bounded by what the field can mean AND by the format's own
    /// ceiling, so a corrupt stream cannot make a caller loop billions of times
    /// before the truncation it implies is noticed.
    #[test]
    fn a_count_is_refused_by_whichever_bound_is_tighter() {
        let mut buffer = Buffer::default();
        buffer.write_u32(4).unwrap();
        buffer.write_u32(9).unwrap();
        buffer.write_u32(u32::MAX).unwrap();

        assert_eq!(buffer.read_count(ItemLimit::new(8)), Ok(ItemCount::new(4)));
        assert_eq!(
            buffer.read_count(ItemLimit::new(8)),
            Err(StreamError::Length(LengthFault::CountExceedsLimit {
                found: 9,
                limit: ItemLimit::new(8)
            })),
            "the caller's own bound is the tighter one here"
        );
        assert_eq!(
            buffer.read_count(ItemLimit::new(usize::MAX)),
            Err(StreamError::Length(LengthFault::CountExceedsLimit {
                found: u32::MAX,
                limit: ItemLimit::new(MAX_COUNT)
            })),
            "MAX_COUNT still applies when the caller names no tighter bound"
        );
    }

    /// The same rule for byte lengths, against [`MAX_SECTION_LEN`].
    #[test]
    fn a_length_is_refused_by_whichever_bound_is_tighter() {
        let mut buffer = Buffer::default();
        buffer.write_u64(16).unwrap();
        buffer.write_u64(64).unwrap();
        buffer.write_u64(MAX_SECTION_LEN + 1).unwrap();

        assert_eq!(buffer.read_len(LengthLimit::new(32)), Ok(16));
        assert_eq!(
            buffer.read_len(LengthLimit::new(32)),
            Err(StreamError::Length(LengthFault::BytesExceedLimit {
                found: ByteCount::new(64),
                limit: ByteCount::new(32)
            }))
        );
        assert_eq!(
            buffer.read_len(LengthLimit::new(usize::MAX)),
            Err(StreamError::Length(LengthFault::BytesExceedLimit {
                found: ByteCount::new(MAX_SECTION_LEN + 1),
                limit: ByteCount::new(MAX_SECTION_LEN)
            }))
        );
    }

    /// Lengths are computed from guest-influenced sizes, so they are checked.
    #[test]
    fn length_arithmetic_refuses_to_wrap_or_exceed_its_bound() {
        assert_eq!(checked_len_add(2, 3, 16), Ok(5));
        assert!(matches!(
            checked_len_add(u64::MAX, 1, u64::MAX),
            Err(LengthFault::SumOverflow { .. })
        ));
        assert!(matches!(
            checked_len_add(10, 10, 16),
            Err(LengthFault::BytesExceedLimit { .. })
        ));
        assert_eq!(checked_len_mul(4, 4, 16), Ok(16));
        assert!(matches!(
            checked_len_mul(u64::MAX, 2, u64::MAX),
            Err(LengthFault::ProductOverflow { .. })
        ));
        assert!(matches!(
            checked_len_mul(5, 4, 16),
            Err(LengthFault::BytesExceedLimit { .. })
        ));
    }
}

/// Snapshot serialization for a specific machine and format.
///
/// Preparation takes ownership of an inactive machine. The codec returns its
/// prepared machine only after validating the state it read. The caller binds
/// the matching disks and decides when to activate it.
pub trait StateCodec<M> {
    type Profile;
    type Fault;
    type Prepared;

    fn prepare<R: SnapRead>(
        &self,
        reader: &mut R,
        profile: &Self::Profile,
        machine: M,
    ) -> SnapResult<Self::Prepared, Self::Fault, R::Error>;

    fn save<W: SnapWrite>(
        &self,
        machine: &mut M,
        profile: &Self::Profile,
        writer: &mut W,
    ) -> SnapResult<(), Self::Fault, W::Error>;
}
