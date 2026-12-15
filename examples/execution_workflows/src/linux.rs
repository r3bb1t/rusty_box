//! Scoped Linux/i386 observation workflows and shared executable metadata.

pub mod console;
pub mod host;
mod metadata;
pub mod semantic;

use std::sync::atomic::{AtomicU64, Ordering};

pub use metadata::MappedElf;
use rusty_box::Emulator;
use rusty_box::config::BxLinAddress;
use rusty_box::cpu::Instrumentation;

const ELF_HEADER: usize = 52;
const PROGRAM_HEADER: usize = 32;
const LOAD: u32 = 1;
const EXECUTE: u32 = 1;
static NEXT_IMAGE: AtomicU64 = AtomicU64::new(1);

/// A half-open file-backed guest mapping and its byte offset in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappedRegion {
    pub start: u64,
    pub end: u64,
    pub file_offset: u64,
}

impl MappedRegion {
    fn contains(self, address: u64) -> bool {
        (self.start..self.end).contains(&address)
    }
}

/// Scoped to this host process. Each observation gets a fresh generation
/// even when a guest reuses the PID and page-table root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddressSpace {
    pub page_table_root: u64,
    pub image_generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutableType {
    Executable,
    SharedObject,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramHeader {
    pub kind: u32,
    pub file_offset: u32,
    pub virtual_address: u32,
    pub file_size: u32,
    pub memory_size: u32,
    pub flags: u32,
    pub alignment: u32,
}

impl ProgramHeader {
    pub fn is_executable_load(&self) -> bool {
        self.kind == LOAD && self.flags & EXECUTE != 0
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AnalysisError {
    #[error("invalid or unsupported ELF: {0}")]
    Invalid(&'static str),
    #[error("guest image bytes at {address:#x} are unavailable")]
    Missing { address: u64 },
    #[error("the processor is outside the Linux/i386 image checkpoint")]
    WrongBoundary,
    #[error("image generation exhausted")]
    GenerationExhausted,
}

fn next_address_space(page_table_root: u64) -> Result<AddressSpace, AnalysisError> {
    let image_generation = NEXT_IMAGE
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| AnalysisError::GenerationExhausted)?;
    Ok(AddressSpace {
        page_table_root,
        image_generation,
    })
}

fn read_guest<T: Instrumentation>(
    machine: &mut Emulator<T>,
    mut address: u64,
    mut out: &mut [u8],
) -> Result<(), AnalysisError> {
    while !out.is_empty() {
        let linear = BxLinAddress::new(address);
        let physical = machine
            .debug_cpu(0)
            .and_then(|mut cpu| cpu.dbg_xlate_linear2phy(linear))
            .ok_or(AnalysisError::Missing { address })?;
        let len = (4096 - linear.page_offset() as usize).min(out.len());
        machine
            .mem_read(physical, &mut out[..len])
            .map_err(|_| AnalysisError::Missing { address })?;
        address += len as u64;
        out = &mut out[len..];
    }
    Ok(())
}

struct Elf {
    kind: ExecutableType,
    entry: u32,
    link_base: u32,
    headers: Vec<ProgramHeader>,
}

impl Elf {
    fn read(
        mut read: impl FnMut(u32, &mut [u8]) -> Result<(), AnalysisError>,
    ) -> Result<Self, AnalysisError> {
        let mut raw = [0; ELF_HEADER];
        read(0, &mut raw)?;
        if raw[..7] != *b"\x7fELF\x01\x01\x01"
            || half(&raw, 18) != 3
            || word(&raw, 20) != 1
            || half(&raw, 40) != ELF_HEADER as u16
        {
            return Err(AnalysisError::Invalid("expected ELF32 little-endian i386"));
        }
        let kind = match half(&raw, 16) {
            2 => ExecutableType::Executable,
            3 => ExecutableType::SharedObject,
            _ => return Err(AnalysisError::Invalid("unsupported ELF object type")),
        };
        let entry = word(&raw, 24);
        let phoff = word(&raw, 28);
        let count = u32::from(half(&raw, 44));
        if count == 0
            || count > 64
            || half(&raw, 42) != PROGRAM_HEADER as u16
            || phoff != ELF_HEADER as u32
        {
            return Err(AnalysisError::Invalid("unsupported program header table"));
        }
        let table_end = phoff + count * PROGRAM_HEADER as u32;
        let mut headers = Vec::with_capacity(count as usize);
        let mut link_base = None;
        for i in 0..count {
            let mut raw = [0; PROGRAM_HEADER];
            read(phoff + i * PROGRAM_HEADER as u32, &mut raw)?;
            let header = ProgramHeader {
                kind: word(&raw, 0),
                file_offset: word(&raw, 4),
                virtual_address: word(&raw, 8),
                file_size: word(&raw, 16),
                memory_size: word(&raw, 20),
                flags: word(&raw, 24),
                alignment: word(&raw, 28),
            };
            if header.kind == LOAD {
                if header.file_size > header.memory_size
                    || header
                        .virtual_address
                        .checked_add(header.memory_size)
                        .is_none()
                    || header.file_offset.checked_add(header.file_size).is_none()
                    || (header.alignment > 1
                        && (!header.alignment.is_power_of_two()
                            || header.virtual_address % header.alignment
                                != header.file_offset % header.alignment))
                {
                    return Err(AnalysisError::Invalid(
                        "invalid load segment extent or alignment",
                    ));
                }
                if header.file_offset == 0
                    && header.file_size >= table_end
                    && link_base.replace(header.virtual_address).is_some()
                {
                    return Err(AnalysisError::Invalid("ambiguous ELF header mapping"));
                }
            }
            headers.push(header);
        }
        if !headers.iter().any(|header| {
            header.is_executable_load()
                && entry.wrapping_sub(header.virtual_address) < header.file_size
        }) {
            return Err(AnalysisError::Invalid(
                "entry is outside file-backed executable code",
            ));
        }
        let link_base = link_base.ok_or(AnalysisError::Invalid(
            "ELF headers are not in a load segment",
        ))?;
        Ok(Self {
            kind,
            entry,
            link_base,
            headers,
        })
    }
}

fn half(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) const BASE: u64 = 0x1000;
    pub(super) const ENTRY: u64 = BASE + (ELF_HEADER + PROGRAM_HEADER) as u64;

    pub(super) fn elf() -> [u8; 128] {
        let mut mem = [0; 128];
        mem[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
        mem[16] = 2;
        mem[18] = 3;
        mem[20] = 1;
        mem[24..28].copy_from_slice(&(ENTRY as u32).to_le_bytes());
        mem[28] = ELF_HEADER as u8;
        mem[40] = ELF_HEADER as u8;
        mem[42] = PROGRAM_HEADER as u8;
        mem[44] = 1;
        mem[ELF_HEADER] = 1;
        mem[ELF_HEADER + 8..ELF_HEADER + 12].copy_from_slice(&(BASE as u32).to_le_bytes());
        mem[ELF_HEADER + 16] = 128;
        mem[ELF_HEADER + 20] = 128;
        mem[ELF_HEADER + 24] = 5;
        mem[ELF_HEADER + 29] = 0x10;
        mem
    }
}
