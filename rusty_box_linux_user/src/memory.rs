use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::CpuEmulator;

use crate::elf::Image;
use crate::{BufferLength, UserVa};

pub(crate) const PAGE: u32 = 4096;
pub(crate) const USER_MIN: u32 = 0x10000;
pub(crate) const STACK_TOP: u32 = 0xC000_0000;
pub(crate) const STACK_SIZE: u32 = 16 * PAGE;
pub(crate) const STACK_BASE: u32 = STACK_TOP - STACK_SIZE;
pub(crate) const STACK_GUARD: u32 = STACK_BASE - PAGE;
pub(crate) const PDPT: u32 = 3 * PAGE;

#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("guest buffer of {length:?} at {address:#x} extends beyond the address space")]
    AddressOverflow {
        address: UserVa,
        length: BufferLength,
    },
    #[error("guest buffer is unmapped at {address:#x}")]
    Unmapped { address: UserVa },
    #[error("guest buffer is read-only at {address:#x}")]
    ReadOnly { address: UserVa },
    #[error(transparent)]
    Backing(#[from] rusty_box::Error),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Permissions {
    Read,
    ReadWrite,
    ReadExecute,
}

impl Permissions {
    pub(crate) const fn writable(self) -> bool {
        matches!(self, Self::ReadWrite)
    }

    pub(crate) const fn executable(self) -> bool {
        matches!(self, Self::ReadExecute)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Access {
    Read,
    Write,
}

/// A range with an exclusive upper bound. ELF parsing establishes alignment
/// and bounds before constructing a segment, and the stack range is fixed.
#[derive(Clone, Copy)]
pub(crate) struct UserRange {
    pub(crate) start: UserVa,
    pub(crate) end: UserVa,
}

impl UserRange {
    fn length(self) -> BufferLength {
        BufferLength::new((self.end.bits() - self.start.bits()) as usize)
    }

    fn contains(self, va: UserVa) -> bool {
        self.start <= va && va < self.end
    }
}

#[derive(Clone, Copy)]
struct FrameIndex(u32);

impl FrameIndex {
    fn advance(self, pages: u32) -> Self {
        Self(self.0 + pages)
    }

    fn physical(self) -> BxPhyAddress {
        self.within(0)
    }

    fn within(self, offset: u32) -> BxPhyAddress {
        BxPhyAddress::new(u64::from(self.0) * u64::from(PAGE) + u64::from(offset))
    }
}

#[derive(Clone, Copy)]
struct Region {
    range: UserRange,
    first_frame: FrameIndex,
    permissions: Permissions,
}

struct MappedSpan {
    physical: BxPhyAddress,
    length: BufferLength,
}

pub(crate) struct AddressSpace {
    regions: Vec<Region>,
    frames_end: FrameIndex,
}

impl AddressSpace {
    pub(crate) fn new(image: &Image<'_>) -> Self {
        let mut frames_end = FrameIndex(PDPT / PAGE + 1);
        let mut regions = Vec::with_capacity(image.segments.len() + 1);
        for seg in &image.segments {
            regions.push(Region {
                range: seg.pages,
                first_frame: frames_end,
                permissions: seg.permissions,
            });
            frames_end = frames_end.advance(seg.pages.length().bytes() as u32 / PAGE);
        }
        regions.push(Region {
            range: UserRange {
                start: UserVa::new(STACK_BASE),
                end: UserVa::new(STACK_TOP),
            },
            first_frame: frames_end,
            permissions: Permissions::ReadWrite,
        });
        Self {
            regions,
            frames_end: frames_end.advance(STACK_SIZE / PAGE),
        }
    }

    pub(crate) fn tables(&self) -> PageTables {
        let mut tables = PageTables {
            base: self.frames_end,
            pages: Vec::new(),
            directories: [None; 4],
            leaves: BTreeMap::new(),
        };
        tables.map(UserVa::new(0), FrameIndex(0), Mapping::SupervisorData);
        tables.map(UserVa::new(PAGE), FrameIndex(1), Mapping::SupervisorCode);
        tables.map(
            UserVa::new(2 * PAGE),
            FrameIndex(2),
            Mapping::SupervisorData,
        );
        for region in &self.regions {
            for offset in (0..region.range.length().bytes()).step_by(PAGE as usize) {
                tables.map(
                    UserVa::new(region.range.start.bits() + offset as u32),
                    region.first_frame.advance(offset as u32 / PAGE),
                    Mapping::User(region.permissions),
                );
            }
        }
        tables
    }

    pub(crate) fn load(&self, cpu: &mut CpuEmulator, image: &Image<'_>) -> rusty_box::Result<()> {
        for (region, segment) in self.regions.iter().zip(&image.segments) {
            let frame = region
                .first_frame
                .within(segment.start.bits() - region.range.start.bits());
            cpu.memory().write_phys(frame, segment.data)?;
        }
        Ok(())
    }

    fn span(&self, address: UserVa, access: Access) -> Result<MappedSpan, MemoryError> {
        let index = self
            .regions
            .partition_point(|region| region.range.start <= address);
        let region = index
            .checked_sub(1)
            .and_then(|index| self.regions.get(index))
            .filter(|region| region.range.contains(address))
            .ok_or(MemoryError::Unmapped { address })?;
        if matches!(access, Access::Write) && !region.permissions.writable() {
            return Err(MemoryError::ReadOnly { address });
        }
        Ok(MappedSpan {
            physical: region
                .first_frame
                .within(address.bits() - region.range.start.bits()),
            length: BufferLength::new((region.range.end.bits() - address.bits()) as usize),
        })
    }

    /// Verify the entire transfer before observing or changing any bytes.
    pub(crate) fn validate(
        &self,
        address: UserVa,
        length: BufferLength,
        access: Access,
    ) -> Result<(), MemoryError> {
        let end = u32::try_from(length.bytes())
            .ok()
            .and_then(|len| address.bits().checked_add(len))
            .ok_or(MemoryError::AddressOverflow { address, length })?;
        let mut at = address.bits();
        while at < end {
            let span = self.span(UserVa::new(at), access)?;
            at += (span.length.bytes() as u32).min(end - at);
        }
        Ok(())
    }

    pub(crate) fn read(
        &self,
        cpu: &mut CpuEmulator,
        address: UserVa,
        mut out: &mut [u8],
    ) -> Result<(), MemoryError> {
        self.validate(address, BufferLength::new(out.len()), Access::Read)?;
        let mut at = address.bits();
        while !out.is_empty() {
            let span = self.span(UserVa::new(at), Access::Read)?;
            let len = span.length.bytes().min(out.len());
            cpu.memory().read_phys(span.physical, &mut out[..len])?;
            at += len as u32;
            out = &mut out[len..];
        }
        Ok(())
    }

    pub(crate) fn write(
        &self,
        cpu: &mut CpuEmulator,
        address: UserVa,
        mut input: &[u8],
    ) -> Result<(), MemoryError> {
        self.validate(address, BufferLength::new(input.len()), Access::Write)?;
        let mut at = address.bits();
        while !input.is_empty() {
            let span = self.span(UserVa::new(at), Access::Write)?;
            let len = span.length.bytes().min(input.len());
            cpu.memory().write_phys(span.physical, &input[..len])?;
            at += len as u32;
            input = &input[len..];
        }
        Ok(())
    }
}

pub(crate) fn physical(address: u32) -> BxPhyAddress {
    BxPhyAddress::new(u64::from(address))
}

enum Mapping {
    SupervisorData,
    SupervisorCode,
    User(Permissions),
}

impl Mapping {
    /// The PAE present, writable, user and execute-disable bits.
    const fn leaf_bits(self) -> u64 {
        const PRESENT: u64 = 1;
        const WRITE: u64 = 1 << 1;
        const USER: u64 = 1 << 2;
        const NX: u64 = 1 << 63;
        match self {
            Self::SupervisorData => PRESENT | WRITE | NX,
            Self::SupervisorCode => PRESENT,
            Self::User(Permissions::Read) => PRESENT | USER | NX,
            Self::User(Permissions::ReadWrite) => PRESENT | USER | WRITE | NX,
            Self::User(Permissions::ReadExecute) => PRESENT | USER,
        }
    }
}

#[derive(Clone, Copy)]
struct TableIndex(usize);

/// Non-long-mode PAE paging with 4 KiB leaves (Intel SDM Vol. 3A, 4.4).
/// Non-leaf PDEs permit user reads and writes. Each PTE supplies its own
/// supervisor/user, write and NX permissions. The PDPT has four entries.
pub(crate) struct PageTables {
    base: FrameIndex,
    pages: Vec<[u64; 512]>,
    directories: [Option<TableIndex>; 4],
    leaves: BTreeMap<u32, TableIndex>,
}

impl PageTables {
    fn allocate(&mut self) -> TableIndex {
        let index = TableIndex(self.pages.len());
        self.pages.push([0; 512]);
        index
    }

    fn frame(&self, index: TableIndex) -> FrameIndex {
        self.base.advance(index.0 as u32)
    }

    fn map(&mut self, address: UserVa, frame: FrameIndex, mapping: Mapping) {
        let address = address.bits();
        let top = (address >> 30) as usize;
        let key = address >> 21;
        let pte = ((address >> 12) & 511) as usize;
        let leaf = match self.leaves.get(&key) {
            Some(&leaf) => leaf,
            None => {
                let dir = match self.directories[top] {
                    Some(dir) => dir,
                    None => {
                        let dir = self.allocate();
                        self.directories[top] = Some(dir);
                        dir
                    }
                };
                let leaf = self.allocate();
                self.pages[dir.0][(key & 511) as usize] = self.frame(leaf).physical().get() | 7;
                self.leaves.insert(key, leaf);
                leaf
            }
        };
        self.pages[leaf.0][pte] = frame.physical().get() | mapping.leaf_bits();
    }

    pub(crate) fn ram_size(&self) -> usize {
        self.frame(TableIndex(self.pages.len())).physical().get() as usize
    }

    pub(crate) fn install(&self, cpu: &mut CpuEmulator) -> rusty_box::Result<()> {
        let mut buffer = [0; PAGE as usize];
        let entries = buffer.as_chunks_mut::<8>().0;
        for (bytes, dir) in entries.iter_mut().zip(self.directories) {
            let value = dir.map_or(0, |index| self.frame(index).physical().get() | 1);
            bytes.copy_from_slice(&value.to_le_bytes());
        }
        cpu.memory().write_phys(physical(PDPT), &buffer[..32])?;
        for (index, table) in self.pages.iter().enumerate() {
            for (bytes, value) in buffer.as_chunks_mut::<8>().0.iter_mut().zip(table) {
                bytes.copy_from_slice(&value.to_le_bytes());
            }
            cpu.memory()
                .write_phys(self.frame(TableIndex(index)).physical(), &buffer)?;
        }
        Ok(())
    }
}
