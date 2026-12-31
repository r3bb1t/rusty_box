use super::{FramingFault, MigrationSectionVersion, SUBSECTION, SectionName, be16, be32};
use crate::snap::{
    ByteCount, LengthFault, SnapError, SnapRead, SnapWrite, StreamError, StreamOffset, StreamResult,
};

const MAX_PREFIX: usize = 2 + u8::MAX as usize;

/// A QEMU VMState subsequence. Its body is decoded by its versioned owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceSubsection {
    name: SectionName,
    version: MigrationSectionVersion,
}

impl DeviceSubsection {
    pub fn new(name: &[u8], version: MigrationSectionVersion) -> Result<Self, FramingFault> {
        if name.is_empty() {
            return Err(FramingFault::EmptySubsectionName);
        }
        if name.len() > u8::MAX as usize {
            return Err(FramingFault::SubsectionNameTooLong {
                length: ByteCount::new(name.len() as u64),
            });
        }
        if name.contains(&0) {
            return Err(FramingFault::SubsectionNameContainsNul);
        }
        Ok(Self {
            name: SectionName::from_checked(name),
            version,
        })
    }

    pub const fn name(&self) -> &SectionName {
        &self.name
    }

    pub const fn version(&self) -> MigrationSectionVersion {
        self.version
    }

    pub fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        target.write_u8(SUBSECTION)?;
        target.write_u8(self.name.len)?;
        target.write_bytes(self.name.as_bytes())?;
        target.write_bytes(&self.version.wire().to_be_bytes())
    }
}

/// QEMU state reader with bounded lookahead for nested device subsections.
/// Keep using this reader for the section footer and later records.
/// Its cursor preserves the input's absolute position when supplied and
/// otherwise counts bytes from the reader's initial input position.
pub struct SectionReader<R> {
    source: R,
    fetched: u64,
    prefix: [u8; MAX_PREFIX],
    head: usize,
    tail: usize,
}

impl<R: SnapRead> SectionReader<R> {
    pub const fn new(source: R) -> Self {
        Self {
            source,
            fetched: 0,
            prefix: [0; MAX_PREFIX],
            head: 0,
            tail: 0,
        }
    }

    pub fn read_be_u16(&mut self) -> StreamResult<R::Error, u16> {
        be16(self)
    }

    pub fn read_be_u32(&mut self) -> StreamResult<R::Error, u32> {
        be32(self)
    }

    pub fn read_be_u64(&mut self) -> StreamResult<R::Error, u64> {
        let mut bytes = [0; 8];
        self.read_bytes(&mut bytes)?;
        Ok(u64::from_be_bytes(bytes))
    }

    /// Read a subsection belonging to `parent`. Subsections for a surrounding
    /// body, and the next top-level record or footer, stay in the stream.
    pub fn read_subsection(
        &mut self,
        parent: &[u8],
    ) -> Result<Option<DeviceSubsection>, SnapError<FramingFault, R::Error>> {
        if self.peek(1)?[0] != SUBSECTION {
            return Ok(None);
        }
        let length = usize::from(self.peek(2)?[1]);
        if length == 0 && parent.is_empty() {
            return Err(SnapError::Rejected(FramingFault::EmptySubsectionName));
        }
        // A nested fixed body may start with the subsection marker. QEMU
        // leaves that body alone unless a full name can belong to `parent`.
        if length <= parent.len() {
            return Ok(None);
        }
        let count = 2 + length;
        let name = &self.peek(count)?[2..];
        // QEMU's vmstate_subsection_load uses a prefix match. Legacy names
        // such as apic_sipi omit the usual slash.
        if !name.starts_with(parent) {
            return Ok(None);
        }
        if name.contains(&0) {
            return Err(SnapError::Rejected(FramingFault::SubsectionNameContainsNul));
        }
        let name = SectionName::from_checked(name);
        self.head += count;
        let version = MigrationSectionVersion::from_wire(self.read_be_u32()?);
        Ok(Some(DeviceSubsection { name, version }))
    }

    fn peek(&mut self, length: usize) -> StreamResult<R::Error, &[u8]> {
        let buffered = self.tail - self.head;
        if buffered < length {
            self.prefix.copy_within(self.head..self.tail, 0);
            self.head = 0;
            self.tail = buffered;
            read_counted(
                &mut self.source,
                &mut self.fetched,
                &mut self.prefix[buffered..length],
            )?;
            self.tail = length;
        }
        Ok(&self.prefix[self.head..self.head + length])
    }
}

impl<R: SnapRead> SnapRead for SectionReader<R> {
    type Error = R::Error;

    fn position(&self) -> Option<StreamOffset> {
        let offset = self
            .source
            .position()
            .unwrap_or_else(|| StreamOffset::new(self.fetched));
        offset
            .bytes()
            .checked_sub((self.tail - self.head) as u64)
            .map(StreamOffset::new)
    }

    fn read_bytes(&mut self, out: &mut [u8]) -> StreamResult<Self::Error> {
        let buffered = (self.tail - self.head).min(out.len());
        let (prefix, rest) = out.split_at_mut(buffered);
        prefix.copy_from_slice(&self.prefix[self.head..self.head + buffered]);
        self.head += buffered;
        if rest.is_empty() {
            return Ok(());
        }
        read_counted(&mut self.source, &mut self.fetched, rest)
    }
}

fn read_counted<R: SnapRead>(
    source: &mut R,
    fetched: &mut u64,
    out: &mut [u8],
) -> StreamResult<R::Error> {
    let addition = out.len() as u64;
    let next =
        fetched
            .checked_add(addition)
            .ok_or(StreamError::Length(LengthFault::SumOverflow {
                base: ByteCount::new(*fetched),
                addition: ByteCount::new(addition),
            }))?;
    source.read_bytes(out)?;
    *fetched = next;
    Ok(())
}
