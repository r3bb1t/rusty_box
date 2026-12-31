//! Version-3 streaming machine snapshot container.

#[cfg(feature = "std")]
use std::io::{self, Error, ErrorKind, Read, Write};

mod fault;
pub use fault::*;
pub use rusty_box_core::snap::StreamError;
use rusty_box_core::snap::{
    ByteCount, ItemCount, LengthFault, SectionLength, SectionTag, StreamOffset, StreamResult,
};
pub(crate) use rusty_box_core::snap::{SnapRead, SnapWrite, SnapshotSection};

pub type SnapError<E = core::convert::Infallible> =
    rusty_box_core::snap::SnapError<PcSnapshotFault, E>;
pub type SnapResult<T = (), E = core::convert::Infallible> = Result<T, SnapError<E>>;
pub type PcSnapshotError = SnapError<io::Error>;

#[cfg(feature = "std")]
use rusty_box_bximage::{
    checkpoint::{CheckpointFault, DiskBinding, DiskSlot},
    disk::DiskAccess,
    files::checkpoint::{CaptureRuntimeCheckpoint, RuntimeCheckpointError, RuntimeCheckpointStage},
};

#[cfg(feature = "std")]
use crate::{
    emulator::{AtaSlot, Emulator, SliceEngine},
    memory::{BxMemC, MemorySnapshotGeometry, MemorySnapshotResidency},
    pc_system::TimerOwner,
};

#[cfg(feature = "std")]
const SNAPSHOT_MAGIC: &[u8; 8] = b"RBXSNAP1";
/// Global container version. Version 6 adds the 17th canonical section,
/// `SEC_HPET` (Bochs iodev/hpet.cc state), plus the PIT/CMOS `irq_enabled`
/// legacy-replacement gate. Version 5 extended the v4 ratified contract with
/// the ATA seek-timing state (per-drive `curr_lsector`/`next_lsector`, the
/// per-drive seek-arm latches, and the `HdSeek` timer owner) — Bochs
/// harddrv.cc start_seek parity. Version 4 was: 16 canonical sections, every
/// known section at `SNAPSHOT_SECTION_VERSION == 1`, plus the deferred HRQ
/// latches in the PLATFORM/DMA payloads. Older versions are rejected
/// wholesale so no old layout can misdecode.
///
/// Version 7 adds the per-UART serial TX shift timer (Bochs serial.cc tx_timer):
/// the `SerialTx` timer owner plus each port's `tx_timer_handle` /
/// `tx_timer_delay_usec` / `tx_timer_request_pending` in the SERIAL section.
///
/// Version 9: the ACPI section carries no PM-timer count and no instruction
/// rate. The PM timer is read from the machine clock the PC-SYSTEM section
/// carries (Bochs acpi.cc `get_pmtmr`), and that section checks the rate; a
/// realtime PM clock alone travels here, as a flag and its reading at the save.
/// The I/O-bus part of the PLATFORM section carries no PCI configuration-address
/// latch: the device manager's, in the same section, is the machine's only one.
///
/// Version 10: the CPU section's fixed MSRs end with IA32_USER_MSR_CTL (Bochs
/// `msr.ia32_user_msr_ctrl`), and its VMCS carries the tertiary controls and
/// the IA32_SPEC_CTRL mask and shadow after the secondary controls.
///
/// Version 11: the CPU section's ISA-extension bitmask numbers its bits by the
/// Bochs `cpu/decoder/features.h` list that includes `BX_ISA_AMD`,
/// `BX_ISA_SYSENTER_SYSEXIT_LONGMODE`, `BX_ISA_LONG_MODE_AMD` and `BX_ISA_ACE`
/// (`X86Feature` declaration order).
///
/// Version 12: the CPU section's VMCS cache has no launch state; a VMCS's
/// launch state is in its region in guest memory, which the memory section
/// carries (Bochs vmx.cc `VMCS_LAUNCH_STATE_FIELD_ENCODING`).
#[cfg(feature = "std")]
pub(crate) const SNAPSHOT_V3_VERSION: u32 = 12;
#[cfg(feature = "std")]
const BOUND_SNAPSHOT_VERSION: u32 = 13;
#[cfg(feature = "std")]
const CHECKPOINT_ATA_SLOTS: [AtaSlot; 4] = [
    AtaSlot::PRIMARY_MASTER,
    AtaSlot::PRIMARY_SLAVE,
    AtaSlot::SECONDARY_MASTER,
    AtaSlot::SECONDARY_SLAVE,
];

#[cfg(feature = "std")]
#[derive(Clone, Copy)]
struct BoundAtaDisk {
    binding: DiskBinding,
    access: DiskAccess,
}
#[cfg(feature = "std")]
pub(crate) const SNAPSHOT_SECTION_VERSION: u32 = 1;

#[cfg(feature = "std")]
pub(crate) use rusty_box_core::snap::MAX_COUNT as MAX_SNAPSHOT_COUNT;
/// The section-length and item-count ceilings are the FORMAT's, so they live
/// with the format's traits and are named here under the spellings this port
/// already uses.
#[cfg(feature = "std")]
pub(crate) use rusty_box_core::snap::MAX_SECTION_LEN as MAX_SNAPSHOT_SECTION_LEN;
#[cfg(feature = "std")]
pub(crate) const MAX_SNAPSHOT_QUEUE_LEN: usize = 1 << 16;

#[cfg(feature = "std")]
pub(crate) mod bounds {
    pub(crate) use super::{MAX_SNAPSHOT_COUNT, MAX_SNAPSHOT_QUEUE_LEN, MAX_SNAPSHOT_SECTION_LEN};
}

#[cfg(feature = "std")]
pub(crate) const SEC_CPU: u32 = 1;
#[cfg(feature = "std")]
pub(crate) const SEC_MEMORY: u32 = 10;
#[cfg(feature = "std")]
pub(crate) const SEC_PIC: u32 = 20;
#[cfg(feature = "std")]
pub(crate) const SEC_PIT: u32 = 21;
#[cfg(feature = "std")]
pub(crate) const SEC_CMOS: u32 = 22;
#[cfg(feature = "std")]
pub(crate) const SEC_DMA: u32 = 23;
#[cfg(feature = "std")]
pub(crate) const SEC_VGA: u32 = 24;
#[cfg(feature = "std")]
pub(crate) const SEC_KEYBOARD: u32 = 25;
#[cfg(feature = "std")]
pub(crate) const SEC_SERIAL: u32 = 26;
#[cfg(feature = "std")]
pub(crate) const SEC_HARDDRV: u32 = 27;
#[cfg(feature = "std")]
pub(crate) const SEC_IOAPIC: u32 = 28;
#[cfg(feature = "std")]
pub(crate) const SEC_LAPIC: u32 = 29;
#[cfg(feature = "std")]
pub(crate) const SEC_PC_SYSTEM: u32 = 30;
#[cfg(feature = "std")]
pub(crate) const SEC_PCI: u32 = 31;
#[cfg(feature = "std")]
pub(crate) const SEC_ACPI: u32 = 32;
#[cfg(feature = "std")]
pub(crate) const SEC_PLATFORM: u32 = 33;
#[cfg(feature = "std")]
pub(crate) const SEC_HPET: u32 = 34;

#[cfg(feature = "std")]
pub(crate) const SNAPSHOT_V3_SECTION_ORDER: [u32; 17] = [
    SEC_MEMORY,
    SEC_PC_SYSTEM,
    SEC_PLATFORM,
    SEC_CPU,
    SEC_PIC,
    SEC_PIT,
    SEC_CMOS,
    SEC_DMA,
    SEC_KEYBOARD,
    SEC_SERIAL,
    SEC_HARDDRV,
    SEC_PCI,
    SEC_ACPI,
    SEC_VGA,
    SEC_IOAPIC,
    SEC_LAPIC,
    SEC_HPET,
];

pub(crate) fn checked_snapshot_len_add(lhs: u64, rhs: u64) -> Result<u64, LengthFault> {
    rusty_box_core::snap::checked_len_add(lhs, rhs, MAX_SNAPSHOT_SECTION_LEN)
}

pub(crate) fn checked_snapshot_len_mul(lhs: u64, rhs: u64) -> Result<u64, LengthFault> {
    rusty_box_core::snap::checked_len_mul(lhs, rhs, MAX_SNAPSHOT_SECTION_LEN)
}

pub(crate) struct IoSink<W> {
    inner: W,
    position: StreamOffset,
}

impl<W: Write> IoSink<W> {
    pub(crate) fn new(inner: W) -> Self {
        Self {
            inner,
            position: StreamOffset::new(0),
        }
    }
}

impl<W: Write> SnapWrite for IoSink<W> {
    type Error = Error;

    fn write_bytes(&mut self, bytes: &[u8]) -> StreamResult<Self::Error> {
        let start = self.position;
        // A failed host write may have written a prefix. Report the start of
        // the failed operation and preserve the original host error.
        self.inner
            .write_all(bytes)
            .map_err(|source| StreamError::Write {
                at: Some(start),
                source,
            })?;
        self.position = StreamOffset::new(start.bytes().saturating_add(bytes.len() as u64));
        Ok(())
    }
}

pub(crate) struct IoSource<R> {
    inner: R,
    position: StreamOffset,
}

impl<R: Read> IoSource<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self {
            inner,
            position: StreamOffset::new(0),
        }
    }

    pub(crate) fn at_end(&mut self) -> StreamResult<Error, bool> {
        let mut trailing = [0u8; 1];
        loop {
            match self.inner.read(&mut trailing) {
                Ok(n) => return Ok(n == 0),
                Err(source) if source.kind() == ErrorKind::Interrupted => continue,
                Err(source) => {
                    return Err(StreamError::Read {
                        at: Some(self.position),
                        source,
                    });
                }
            }
        }
    }
}

impl<R: Read> SnapRead for IoSource<R> {
    type Error = Error;

    fn position(&self) -> Option<StreamOffset> {
        Some(self.position)
    }

    fn read_bytes(&mut self, out: &mut [u8]) -> StreamResult<Self::Error> {
        let start = self.position;
        let mut available = 0;
        while available < out.len() {
            match self.inner.read(&mut out[available..]) {
                Ok(0) => {
                    return Err(StreamError::Truncated {
                        at: Some(start),
                        requested: ByteCount::new(out.len() as u64),
                        available: ByteCount::new(available as u64),
                    });
                }
                Ok(n) => {
                    available += n;
                    self.position =
                        StreamOffset::new(start.bytes().saturating_add(available as u64));
                }
                Err(source) if source.kind() == ErrorKind::Interrupted => continue,
                Err(source) => {
                    return Err(StreamError::Read {
                        at: Some(self.position),
                        source,
                    });
                }
            }
        }
        Ok(())
    }
}

/// Reader limited to one section (or one nested CPU/LAPIC record).
///
/// The bound is the point: a device asked to fill itself from a section can
/// only ever see that section's bytes, so a device that reads too far is
/// refused rather than silently eating the next device's state.
#[cfg(feature = "std")]
pub(crate) struct SnapshotReader<R> {
    inner: R,
    remaining: u64,
    section: Option<SectionTag>,
}

impl<R: SnapRead> SnapshotReader<R> {
    pub(crate) fn new(inner: R, remaining: u64) -> Result<Self, LengthFault> {
        Self::new_with_limit(inner, remaining, MAX_SNAPSHOT_SECTION_LEN)
    }

    fn new_with_limit(inner: R, remaining: u64, maximum: u64) -> Result<Self, LengthFault> {
        if remaining > maximum {
            return Err(LengthFault::BytesExceedLimit {
                found: ByteCount::new(remaining),
                limit: ByteCount::new(maximum),
            });
        }
        Ok(Self {
            inner,
            remaining,
            section: None,
        })
    }

    fn tagged(mut self, section: SectionTag) -> Self {
        self.section = Some(section);
        self
    }

    /// Skip a bounded extension without interpreting its payload.
    pub(crate) fn discard(&mut self) -> StreamResult<R::Error> {
        let mut scratch = [0u8; 64 * 1024];
        while self.remaining != 0 {
            let n = self.remaining.min(scratch.len() as u64) as usize;
            self.read_bytes(&mut scratch[..n])?;
        }
        Ok(())
    }

    pub(crate) fn finish_exact(&self) -> StreamResult<R::Error> {
        if self.remaining == 0 {
            Ok(())
        } else {
            Err(StreamError::TrailingBytes {
                section: self.section,
                remaining: ByteCount::new(self.remaining),
            })
        }
    }
}

impl<R: SnapRead> SnapRead for SnapshotReader<R> {
    type Error = R::Error;

    fn position(&self) -> Option<StreamOffset> {
        self.inner.position()
    }

    fn read_bytes(&mut self, bytes: &mut [u8]) -> StreamResult<Self::Error> {
        let len =
            u64::try_from(bytes.len()).map_err(|_| LengthFault::BufferLengthDoesNotFitWire)?;
        if len > self.remaining {
            return Err(StreamError::Truncated {
                at: self.position(),
                requested: ByteCount::new(len),
                available: ByteCount::new(self.remaining),
            });
        }
        self.inner.read_bytes(bytes)?;
        self.remaining -= len;
        Ok(())
    }
}

struct SectionWriter<'a, W> {
    inner: &'a mut W,
    id: SectionTag,
    declared: SectionLength,
    remaining: u64,
}

impl<W: SnapWrite> SnapWrite for SectionWriter<'_, W> {
    type Error = W::Error;

    fn write_bytes(&mut self, bytes: &[u8]) -> StreamResult<Self::Error> {
        let len =
            u64::try_from(bytes.len()).map_err(|_| LengthFault::BufferLengthDoesNotFitWire)?;
        if len > self.remaining {
            return Err(StreamError::SectionOverrun {
                section: self.id,
                declared: self.declared,
                attempted: SectionLength::new(
                    self.declared
                        .bytes()
                        .saturating_sub(self.remaining)
                        .saturating_add(len),
                ),
            });
        }
        self.inner.write_bytes(bytes)?;
        self.remaining -= len;
        Ok(())
    }
}

fn write_section_with_limit<W: SnapWrite>(
    writer: &mut W,
    id: SectionTag,
    len: SectionLength,
    maximum: SectionLength,
    body: impl FnOnce(&mut SectionWriter<'_, W>) -> SnapResult<(), W::Error>,
) -> SnapResult<(), W::Error> {
    if len > maximum {
        return Err(LengthFault::BytesExceedLimit {
            found: ByteCount::new(len.bytes()),
            limit: ByteCount::new(maximum.bytes()),
        }
        .into());
    }
    writer.write_u32(id.wire())?;
    writer.write_u64(len.bytes())?;
    let mut section = SectionWriter {
        inner: writer,
        id,
        declared: len,
        remaining: len.bytes(),
    };
    body(&mut section)?;
    if section.remaining == 0 {
        Ok(())
    } else {
        Err(StreamError::SectionUnderrun {
            section: id,
            declared: len,
            written: SectionLength::new(len.bytes() - section.remaining),
        }
        .into())
    }
}

fn write_section<W: SnapWrite>(
    writer: &mut W,
    id: SectionTag,
    len: SectionLength,
    body: impl FnOnce(&mut SectionWriter<'_, W>) -> SnapResult<(), W::Error>,
) -> SnapResult<(), W::Error> {
    write_section_with_limit(
        writer,
        id,
        len,
        SectionLength::new(MAX_SNAPSHOT_SECTION_LEN),
        body,
    )
}

fn write_device_section<W: SnapWrite, D: SnapshotSection>(
    writer: &mut W,
    device: &D,
) -> SnapResult<(), W::Error>
where
    D::Fault: Into<PcSnapshotFault>,
{
    let len = device
        .snapshot_len()
        .map_err(|error| error.map_fault(Into::into).with_transport())?;
    write_section(writer, D::TAG, len, |section| {
        device
            .save(section)
            .map_err(|error| error.map_fault(Into::into))
    })
}

#[cfg(feature = "std")]
fn memory_block_len(geometry: MemorySnapshotGeometry, block: u32) -> SnapResult<u64> {
    let start = u64::from(block)
        .checked_mul(geometry.block_size)
        .ok_or(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::MemoryBlockOffsetOverflows,
            ),
        ))?;
    if start >= geometry.guest_len {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::MemoryBlockExceedsGuestRAM,
            ),
        ));
    }
    Ok((geometry.guest_len - start).min(geometry.block_size))
}
#[cfg(feature = "std")]
fn memory_payload_len_for_geometry(geometry: MemorySnapshotGeometry) -> SnapResult<u64> {
    let descriptors = u64::from(geometry.num_blocks)
        .checked_mul(5)
        .ok_or(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::MemoryDescriptorLengthOverflows,
            ),
        ))?;
    44u64
        .checked_add(descriptors)
        .and_then(|len| len.checked_add(geometry.guest_len))
        .ok_or(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::MemoryPayloadLengthOverflows,
            ),
        ))
}

#[cfg(feature = "std")]
fn memory_payload_len(memory: &BxMemC) -> SnapResult<u64> {
    memory_payload_len_for_geometry(memory.snapshot_geometry())
}
#[cfg(feature = "std")]
fn save_memory<W: SnapWrite>(memory: &mut BxMemC, writer: &mut W) -> SnapResult<(), W::Error> {
    let g = memory.snapshot_geometry();
    writer.write_u32(SNAPSHOT_SECTION_VERSION)?;
    writer.write_u64(g.guest_len)?;
    writer.write_u64(g.host_ram_len)?;
    writer.write_u64(g.block_size)?;
    writer.write_u32(g.num_blocks)?;
    writer.write_u32(g.resident_capacity)?;
    writer.write_u32(g.used_blocks)?;
    writer.write_u32(g.next_swapout_guest_block)?;
    for block in 0..g.num_blocks {
        match memory
            .snapshot_residency(block)
            .map_err(crate::snapshot::SnapError::with_transport)?
        {
            MemorySnapshotResidency::Swapped => {
                writer.write_u8(0)?;
                writer.write_u32(u32::MAX)?;
            }
            MemorySnapshotResidency::Resident { slot } => {
                writer.write_u8(1)?;
                writer.write_u32(slot)?;
            }
        }
        memory.write_snapshot_block(block, writer)?;
    }
    Ok(())
}
#[cfg(feature = "std")]
fn restore_memory<R: SnapRead>(
    memory: &mut BxMemC,
    reader: &mut SnapshotReader<R>,
) -> SnapResult<(), R::Error> {
    if reader.read_u32()? != SNAPSHOT_SECTION_VERSION {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::UnsupportedMemorySectionVersion,
            ),
        ));
    }
    let saved = MemorySnapshotGeometry {
        guest_len: reader.read_u64()?,
        host_ram_len: reader.read_u64()?,
        block_size: reader.read_u64()?,
        num_blocks: reader.read_u32()?,
        resident_capacity: reader.read_u32()?,
        used_blocks: reader.read_u32()?,
        next_swapout_guest_block: reader.read_u32()?,
    };
    let live = memory.snapshot_geometry();
    let rounded = saved
        .guest_len
        .checked_add(saved.block_size.checked_sub(1).ok_or(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::MemoryBlockSizeZero,
            ),
        ))?)
        .ok_or(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::MemoryGeometryOverflows,
            ),
        ))?
        / saved.block_size;
    if saved.guest_len != live.guest_len
        || saved.host_ram_len != live.host_ram_len
        || saved.block_size != live.block_size
        || saved.num_blocks != live.num_blocks
        || saved.resident_capacity != live.resident_capacity
        || rounded != u64::from(saved.num_blocks)
        || saved.used_blocks > saved.resident_capacity
        || saved.used_blocks > saved.num_blocks
        || (saved.num_blocks == 0 && saved.next_swapout_guest_block != 0)
        || (saved.num_blocks != 0 && saved.next_swapout_guest_block >= saved.num_blocks)
    {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::MemoryGeometryDoesNotMatchMachine,
            ),
        ));
    }
    let count = usize::try_from(saved.num_blocks).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(
            crate::snapshot::ContainerSnapshotFault::MemoryBlockCountDoesNotFitUsize,
        ))
    })?;
    let slots = usize::try_from(saved.resident_capacity).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(
            crate::snapshot::ContainerSnapshotFault::ResidentCapacityDoesNotFitUsize,
        ))
    })?;
    let mut map = Vec::new();
    map.try_reserve_exact(count).map_err(|source| {
        SnapError::Rejected(PcSnapshotFault::Reservation {
            resource: SnapshotReservation::BlockDescriptors,
            count: ItemCount::new(count),
            source,
        })
    })?;
    let mut seen = Vec::new();
    seen.try_reserve_exact(slots).map_err(|source| {
        SnapError::Rejected(PcSnapshotFault::Reservation {
            resource: SnapshotReservation::ResidentSlots,
            count: ItemCount::new(slots),
            source,
        })
    })?;
    seen.resize(slots, false);
    let mut used = 0usize;
    for block in 0..saved.num_blocks {
        let tag = reader.read_u8()?;
        let slot = reader.read_u32()?;
        let residency =
            match (tag, slot) {
                (0, u32::MAX) => MemorySnapshotResidency::Swapped,
                (1, slot) => {
                    let index = usize::try_from(slot).map_err(|_| {
                        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(
                            crate::snapshot::ContainerSnapshotFault::ResidentSlotDoesNotFitUsize,
                        ))
                    })?;
                    if index >= slots || seen[index] {
                        return Err(SnapError::Rejected(
                        crate::snapshot::PcSnapshotFault::Container(
                            crate::snapshot::ContainerSnapshotFault::ResidentSlotInvalidOrDuplicate,
                        ),
                    ));
                    }
                    let offset = u64::from(slot).checked_mul(saved.block_size).ok_or(
                        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(
                            crate::snapshot::ContainerSnapshotFault::ResidentSlotOffsetOverflows,
                        )),
                    )?;
                    if offset
                    .checked_add(
                        memory_block_len(saved, block)
                            .map_err(crate::snapshot::SnapError::with_transport)?,
                    )
                    .ok_or(SnapError::Rejected(
                        crate::snapshot::PcSnapshotFault::Container(
                            crate::snapshot::ContainerSnapshotFault::ResidentSlotExtentOverflows,
                        ),
                    ))?
                    > saved.host_ram_len
                {
                    return Err(SnapError::Rejected(
                        crate::snapshot::PcSnapshotFault::Container(
                            crate::snapshot::ContainerSnapshotFault::ResidentSlotExceedsHostRAM,
                        ),
                    ));
                }
                    seen[index] = true;
                    used += 1;
                    MemorySnapshotResidency::Resident { slot }
                }
                _ => {
                    return Err(SnapError::Rejected(
                        crate::snapshot::PcSnapshotFault::Container(
                            crate::snapshot::ContainerSnapshotFault::MemoryResidencyTagInvalid,
                        ),
                    ));
                }
            };
        map.push(residency);
        memory.read_snapshot_block(block, residency, reader)?;
    }
    if used
        != usize::try_from(saved.used_blocks).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::UsedCountDoesNotFitUsize,
            ))
        })?
        || seen[..used].iter().any(|present| !present)
    {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::MemoryResidencyCountInconsistent,
            ),
        ));
    }
    memory
        .finish_snapshot_restore(saved, &map)
        .map_err(SnapError::with_transport)
}

#[cfg(feature = "std")]
fn cpu_len<T: crate::cpu::instrumentation::Instrumentation, E: SliceEngine<T>>(
    emu: &Emulator<T, E>,
) -> SnapResult<u64> {
    let count = u32::try_from(emu.cpu_count()).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(
            crate::snapshot::ContainerSnapshotFault::CPUCountDoesNotFit,
        ))
    })?;
    let mut len = 8u64;
    for index in 0..count as usize {
        len = checked_snapshot_len_add(
            len,
            checked_snapshot_len_add(12, emu.cpu_ref(index).snapshot_v3_body_len()?)?,
        )?;
    }
    Ok(len)
}
#[cfg(feature = "std")]
fn save_cpus<T: crate::cpu::instrumentation::Instrumentation, E: SliceEngine<T>, W: SnapWrite>(
    emu: &Emulator<T, E>,
    writer: &mut W,
) -> SnapResult<(), W::Error> {
    writer.write_u32(SNAPSHOT_SECTION_VERSION)?;
    writer.write_u32(u32::try_from(emu.cpu_count()).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(
            crate::snapshot::ContainerSnapshotFault::CPUCountDoesNotFit,
        ))
    })?)?;
    for index in 0..emu.cpu_count() {
        let cpu = emu.cpu_ref(index);
        writer.write_u32(cpu.snapshot_cpu_id())?;
        writer.write_u64(
            cpu.snapshot_v3_body_len()
                .map_err(crate::snapshot::SnapError::with_transport)?,
        )?;
        cpu.save_snapshot_v3_body(writer)?;
    }
    Ok(())
}
#[cfg(feature = "std")]
fn lapic_len<T: crate::cpu::instrumentation::Instrumentation, E: SliceEngine<T>>(
    emu: &Emulator<T, E>,
) -> SnapResult<u64> {
    let mut len = 8u64;
    for index in 0..emu.cpu_count() {
        len = checked_snapshot_len_add(
            len,
            checked_snapshot_len_add(12, emu.cpu_ref(index).lapic.snapshot_v3_body_len()?)?,
        )?;
    }
    Ok(len)
}
#[cfg(feature = "std")]
fn save_lapics<T: crate::cpu::instrumentation::Instrumentation, E: SliceEngine<T>, W: SnapWrite>(
    emu: &Emulator<T, E>,
    writer: &mut W,
) -> SnapResult<(), W::Error> {
    writer.write_u32(SNAPSHOT_SECTION_VERSION)?;
    writer.write_u32(u32::try_from(emu.cpu_count()).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(
            crate::snapshot::ContainerSnapshotFault::CPUCountDoesNotFit,
        ))
    })?)?;
    for index in 0..emu.cpu_count() {
        let cpu = emu.cpu_ref(index);
        writer.write_u32(cpu.snapshot_cpu_id())?;
        writer.write_u64(
            cpu.lapic
                .snapshot_v3_body_len()
                .map_err(crate::snapshot::SnapError::with_transport)?,
        )?;
        cpu.lapic.save_snapshot_v3_body(writer)?;
    }
    Ok(())
}

#[cfg(feature = "std")]
impl<T: crate::cpu::instrumentation::Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Save the built-in machine. Remove all host MMIO mappings before saving.
    pub fn save_snapshot<W: Write>(&mut self, writer: &mut W) -> Result<(), PcSnapshotError> {
        self.check_snapshot_attachments()?;
        let mut sink = IoSink::new(writer);
        sink.write_bytes(SNAPSHOT_MAGIC)?;
        sink.write_u32(SNAPSHOT_V3_VERSION)?;
        self.save_snapshot_body(&mut sink)
    }

    /// Save a native checkpoint with the verified generation of each attached image.
    ///
    /// Image attachments must be immutable generations or pristine writable forks.
    pub fn save_bound_snapshot<W: Write>(&mut self, writer: &mut W) -> Result<(), PcSnapshotError> {
        let disks = self.bound_snapshot_disks()?;
        self.write_bound_snapshot(writer, disks)
    }

    fn write_bound_snapshot<W: Write>(
        &mut self,
        writer: &mut W,
        disks: [Option<BoundAtaDisk>; CHECKPOINT_ATA_SLOTS.len()],
    ) -> Result<(), PcSnapshotError> {
        let mut sink = IoSink::new(writer);
        sink.write_bytes(SNAPSHOT_MAGIC)?;
        sink.write_u32(BOUND_SNAPSHOT_VERSION)?;
        for disk in disks {
            sink.write_bool(disk.is_some())?;
            if let Some(disk) = disk {
                sink.write_bytes(&disk.binding.encode())?;
                sink.write_bool(disk.access == DiskAccess::ReadWrite)?;
            }
        }
        self.save_snapshot_body(&mut sink)
    }

    fn save_snapshot_body<W: SnapWrite>(&mut self, writer: &mut W) -> SnapResult<(), W::Error> {
        writer.write_u32(SNAPSHOT_V3_SECTION_ORDER.len() as u32)?;
        let memory_len =
            memory_payload_len(&self.memory).map_err(crate::snapshot::SnapError::with_transport)?;
        write_section_with_limit(
            writer,
            SectionTag::new(SEC_MEMORY),
            SectionLength::new(memory_len),
            SectionLength::new(memory_len),
            |s| save_memory(&mut self.memory, s),
        )?;
        write_device_section(writer, &self.pc_system)?;
        let platform_len = checked_snapshot_len_add(
            4,
            checked_snapshot_len_add(
                self.device_manager
                    .fw_cfg
                    .snapshot_v3_body_len()
                    .map_err(crate::snapshot::SnapError::with_transport)?,
                checked_snapshot_len_add(
                    self.devices
                        .snapshot_v3_body_len()
                        .map_err(crate::snapshot::SnapError::with_transport)?,
                    self.device_manager
                        .snapshot_v3_body_len()
                        .map_err(crate::snapshot::SnapError::with_transport)?,
                )?,
            )?,
        )?;
        write_section(
            writer,
            SectionTag::new(SEC_PLATFORM),
            SectionLength::new(platform_len),
            |s| {
                s.write_u32(SNAPSHOT_SECTION_VERSION)?;
                self.device_manager.fw_cfg.save_snapshot_v3_body(s)?;
                self.devices.save_snapshot_v3_body(s)?;
                self.device_manager.save_snapshot_v3_body(s)
            },
        )?;
        write_section(
            writer,
            SectionTag::new(SEC_CPU),
            SectionLength::new(cpu_len(self).map_err(crate::snapshot::SnapError::with_transport)?),
            |s| save_cpus(self, s),
        )?;
        write_device_section(writer, self.device_manager.irq.pic())?;
        write_device_section(writer, &self.device_manager.pit)?;
        write_device_section(writer, &self.device_manager.cmos)?;
        write_device_section(writer, &self.device_manager.dma)?;
        write_device_section(writer, &self.device_manager.keyboard)?;
        write_device_section(writer, &self.device_manager.serial)?;
        write_device_section(writer, &self.device_manager.ide.drives)?;
        let pci_len = checked_snapshot_len_add(
            4,
            checked_snapshot_len_add(
                self.device_manager
                    .pci_bridge
                    .snapshot_v3_body_len()
                    .map_err(crate::snapshot::SnapError::with_transport)?,
                checked_snapshot_len_add(
                    self.device_manager
                        .pci2isa
                        .snapshot_v3_body_len()
                        .map_err(crate::snapshot::SnapError::with_transport)?,
                    self.device_manager
                        .ide
                        .bus_master
                        .snapshot_v3_body_len()
                        .map_err(crate::snapshot::SnapError::with_transport)?,
                )?,
            )?,
        )?;
        write_section(
            writer,
            SectionTag::new(SEC_PCI),
            SectionLength::new(pci_len),
            |s| {
                s.write_u32(SNAPSHOT_SECTION_VERSION)?;
                self.device_manager.pci_bridge.save_snapshot_v3_body(s)?;
                self.device_manager.pci2isa.save_snapshot_v3_body(s)?;
                self.device_manager.ide.bus_master.save_snapshot_v3_body(s)
            },
        )?;
        write_device_section(writer, &self.device_manager.acpi)?;
        write_device_section(writer, &self.device_manager.vga)?;
        write_device_section(writer, self.device_manager.irq.ioapic())?;
        write_section(
            writer,
            SectionTag::new(SEC_LAPIC),
            SectionLength::new(
                lapic_len(self).map_err(crate::snapshot::SnapError::with_transport)?,
            ),
            |s| save_lapics(self, s),
        )?;
        write_device_section(writer, &self.device_manager.hpet)
    }

    /// Restore the built-in machine. Remove all host MMIO mappings before restoring.
    pub fn restore_snapshot<R: Read>(&mut self, reader: &mut R) -> Result<(), PcSnapshotError> {
        self.check_snapshot_attachments()?;
        let mut source = IoSource::new(reader);
        let result = Self::read_snapshot_header(&mut source, SNAPSHOT_V3_VERSION)
            .and_then(|()| self.restore_snapshot_inner(&mut source));
        self.complete_snapshot_restore(result)
    }

    /// Restore a native checkpoint after every attached image has been verified.
    pub fn restore_bound_snapshot<R: Read>(
        &mut self,
        reader: &mut R,
    ) -> Result<(), PcSnapshotError> {
        let disks = self.bound_snapshot_disks()?;
        let mut source = IoSource::new(reader);
        Self::read_snapshot_header(&mut source, BOUND_SNAPSHOT_VERSION)?;
        for (index, (slot, disk)) in CHECKPOINT_ATA_SLOTS.into_iter().zip(disks).enumerate() {
            let disk_slot = DiskSlot::new(index as u16);
            match (source.read_bool()?, disk) {
                (true, Some(disk)) => {
                    let mut binding = [0; DiskBinding::ENCODED_BYTES];
                    source.read_bytes(&mut binding)?;
                    DiskBinding::decode(binding)
                        .require_match(disk.binding)
                        .map_err(|fault| {
                            SnapError::Rejected(PcSnapshotFault::DiskBinding(fault))
                        })?;
                    if source.read_bool()? != (disk.access == DiskAccess::ReadWrite) {
                        return Err(SnapError::Rejected(PcSnapshotFault::DiskAccessMismatch {
                            slot,
                        }));
                    }
                }
                (true, None) => {
                    return Err(SnapError::Rejected(PcSnapshotFault::DiskBinding(
                        CheckpointFault::MissingDisk { slot: disk_slot },
                    )));
                }
                (false, Some(_)) => {
                    return Err(SnapError::Rejected(PcSnapshotFault::DiskBinding(
                        CheckpointFault::UnexpectedDisk { slot: disk_slot },
                    )));
                }
                (false, None) => {}
            }
        }
        let result = self.restore_snapshot_inner(&mut source);
        self.complete_snapshot_restore(result)
    }

    fn complete_snapshot_restore(
        &mut self,
        result: Result<(), PcSnapshotError>,
    ) -> Result<(), PcSnapshotError> {
        if result.is_err() {
            self.mark_snapshot_restore_failed();
        } else {
            // Host input still waiting was typed for the guest this restore
            // replaced; the restored guest never asked for it.
            self.drop_held_host_input();
        }
        result
    }

    fn check_snapshot_mappings(&self) -> Result<(), PcSnapshotError> {
        if self.device_manager.ide.drives.qemu_mode() {
            return Err(SnapError::Rejected(PcSnapshotFault::Ata(
                AtaSnapshotFault::QemuProfile,
            )));
        }
        if self.device_manager.irq.ioapic().qemu_mode() {
            return Err(SnapError::Rejected(PcSnapshotFault::IoApic(
                IoApicSnapshotFault::QemuProfile,
            )));
        }
        if self.device_manager.hpet.qemu_mode() {
            return Err(SnapError::Rejected(PcSnapshotFault::Hpet(
                HpetSnapshotFault::QemuProfile,
            )));
        }
        if self.device_manager.pit.uses_qemu_timing() {
            return Err(SnapError::Rejected(PcSnapshotFault::Pit(
                PitSnapshotFault::QemuProfile,
            )));
        }
        if (0..self.cpu_count()).any(|index| self.cpu_ref(index).lapic.uses_qemu_profile()) {
            return Err(SnapError::Rejected(PcSnapshotFault::Lapic(
                LapicSnapshotFault::QemuProfile,
            )));
        }
        #[cfg(feature = "qemu-state")]
        {
            if self.device_manager.irq.pic().uses_qemu_inputs() {
                return Err(SnapError::Rejected(PcSnapshotFault::Pic(
                    PicSnapshotFault::QemuProfile,
                )));
            }
            if self.capture_qemu_fdc().is_some() {
                return Err(SnapError::Rejected(PcSnapshotFault::FloppyQemuProfile));
            }
            if self.device_manager.cmos.uses_qemu_timing() {
                return Err(SnapError::Rejected(PcSnapshotFault::Cmos(
                    CmosSnapshotFault::QemuClockAnchorUnsupported,
                )));
            }
            if self.device_manager.dma.uses_qemu_profile() {
                return Err(SnapError::Rejected(PcSnapshotFault::Dma(
                    DmaSnapshotFault::QemuProfile,
                )));
            }
            if self.device_manager.port92.uses_qemu_outport() {
                return Err(SnapError::Rejected(PcSnapshotFault::InputQemuProfile));
            }
            if self.device_manager.pci_bridge.uses_qemu_config()
                || self.device_manager.pci2isa.uses_qemu_config()
            {
                return Err(SnapError::Rejected(PcSnapshotFault::Pci(
                    PciSnapshotFault::QemuProfile,
                )));
            }
        }
        if !self.cpu().mmio.is_empty() {
            return Err(SnapError::Rejected(PcSnapshotFault::HostMappingsPresent));
        }
        Ok(())
    }

    fn check_snapshot_attachments(&self) -> Result<(), PcSnapshotError> {
        self.check_snapshot_mappings()?;
        for slot in CHECKPOINT_ATA_SLOTS {
            if self.device_manager.ide.drives.channels[slot.channel()].drives[slot.drive()]
                .uses_image_attachment()
            {
                return Err(SnapError::Rejected(PcSnapshotFault::UnboundDisk { slot }));
            }
        }
        Ok(())
    }

    fn bound_snapshot_disks(
        &self,
    ) -> Result<[Option<BoundAtaDisk>; CHECKPOINT_ATA_SLOTS.len()], PcSnapshotError> {
        self.check_snapshot_mappings()?;
        let mut disks: [Option<BoundAtaDisk>; CHECKPOINT_ATA_SLOTS.len()] =
            [None; CHECKPOINT_ATA_SLOTS.len()];
        for (index, slot) in CHECKPOINT_ATA_SLOTS.into_iter().enumerate() {
            let drive =
                &self.device_manager.ide.drives.channels[slot.channel()].drives[slot.drive()];
            if drive.uses_legacy_disk_file() {
                return Err(SnapError::Rejected(PcSnapshotFault::UnboundDisk { slot }));
            }
            let Some(disk) = drive.image_attachment() else {
                continue;
            };
            let binding = disk
                .checkpoint_binding()
                .ok_or(SnapError::Rejected(PcSnapshotFault::UnboundDisk { slot }))?;
            if binding.slot() != DiskSlot::new(index as u16) {
                return Err(SnapError::Rejected(PcSnapshotFault::DiskBinding(
                    CheckpointFault::UnexpectedDisk {
                        slot: binding.slot(),
                    },
                )));
            }
            if let Some(other) = disks[..index]
                .iter()
                .flatten()
                .find(|other| other.binding.medium() == binding.medium())
            {
                return Err(SnapError::Rejected(PcSnapshotFault::DiskBinding(
                    CheckpointFault::AliasedMedium {
                        first: other.binding.slot(),
                        second: binding.slot(),
                        medium: binding.medium(),
                    },
                )));
            }
            disks[index] = Some(BoundAtaDisk {
                binding,
                access: disk.access(),
            });
        }
        Ok(disks)
    }

    fn read_snapshot_header<R: Read>(
        reader: &mut IoSource<R>,
        expected_version: u32,
    ) -> Result<(), PcSnapshotError> {
        let mut magic = [0u8; 8];
        reader.read_bytes(&mut magic)?;
        if magic != *SNAPSHOT_MAGIC {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Container(
                    crate::snapshot::ContainerSnapshotFault::BadMagic { found: magic },
                ),
            ));
        }
        let version = reader.read_u32()?;
        if version != expected_version {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Container(
                    ContainerSnapshotFault::UnsupportedVersion {
                        found: rusty_box_core::snap::EncodedSnapshotVersion::new(version),
                    },
                ),
            ));
        }
        Ok(())
    }

    fn restore_snapshot_inner<R: Read>(
        &mut self,
        reader: &mut IoSource<R>,
    ) -> Result<(), PcSnapshotError> {
        let count = usize::try_from(reader.read_u32()?).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::SectionCountDoesNotFitUsize,
            ))
        })?;
        if !(SNAPSHOT_V3_SECTION_ORDER.len()..=MAX_SNAPSHOT_COUNT).contains(&count) {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Container(
                    ContainerSnapshotFault::SectionCountOutOfRange {
                        found: rusty_box_core::snap::ItemCount::new(count),
                    },
                ),
            ));
        }
        let live_bmdma = self.device_manager.bmdma_ports_base;
        let live_pm = self.device_manager.pm_ports_base;
        let live_sm = self.device_manager.sm_ports_base;
        let live_vga = self
            .device_manager
            .vga
            .snapshot_v3_committed_mapping_target();
        let mut expected = 0usize;
        let mut platform = None;
        let mut io_platform_decoded = false;
        // The 8259 section restores before the I/O APIC one, so edges an older
        // image left unforwarded have to wait until both have landed.
        let mut deferred_edges = None;
        let mut pit_decoded = false;
        let mut cmos_decoded = false;
        let mut keyboard = None;
        let mut acpi = None;
        let mut pci = None;
        let mut vga = None;
        for _ in 0..count {
            let id = reader.read_u32()?;
            let len = reader.read_u64()?;
            if expected == SNAPSHOT_V3_SECTION_ORDER.len()
                || id != SNAPSHOT_V3_SECTION_ORDER[expected]
            {
                if SNAPSHOT_V3_SECTION_ORDER.contains(&id) {
                    return Err(SnapError::Rejected(
                        crate::snapshot::PcSnapshotFault::Container(
                            ContainerSnapshotFault::SectionOutOfOrder {
                                found: SectionTag::new(id),
                                expected: SNAPSHOT_V3_SECTION_ORDER
                                    .get(expected)
                                    .copied()
                                    .map(SectionTag::new),
                            },
                        ),
                    ));
                }
                let mut extension = SnapshotReader::new(&mut *reader, len)?;
                extension.discard()?;
                continue;
            }
            let mut section = if id == SEC_MEMORY {
                SnapshotReader::new_with_limit(
                    &mut *reader,
                    len,
                    memory_payload_len(&self.memory)
                        .map_err(crate::snapshot::SnapError::with_transport)?,
                )
            } else {
                SnapshotReader::new(&mut *reader, len)
            }?
            .tagged(SectionTag::new(id));
            let decoded = (|| -> Result<(), PcSnapshotError> {
                match id {
                    SEC_MEMORY => restore_memory(&mut self.memory, &mut section)?,
                    SEC_PC_SYSTEM => self.pc_system.restore(&mut section)?,
                    SEC_PLATFORM => {
                        if section.read_u32()? != SNAPSHOT_SECTION_VERSION {
                            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(crate::snapshot::ContainerSnapshotFault::UnsupportedPlatformSectionVersion)));
                        }
                        self.device_manager
                            .fw_cfg
                            .restore_snapshot_v3_body(&mut section)?;
                        self.devices.restore_snapshot_v3_body(&mut section)?;
                        io_platform_decoded = true;
                        platform =
                            Some(self.device_manager.restore_snapshot_v3_body(&mut section)?);
                    }
                    SEC_CPU => self.restore_cpus(&mut section)?,
                    SEC_PIC => {
                        deferred_edges =
                            Some(self.device_manager.irq.pic_mut().restore(&mut section)?);
                    }
                    SEC_PIT => {
                        self.device_manager.pit.restore(&mut section)?;
                        pit_decoded = true;
                    }
                    SEC_CMOS => {
                        self.device_manager.cmos.restore(&mut section)?;
                        cmos_decoded = true;
                    }
                    SEC_DMA => self.device_manager.dma.restore(&mut section)?,
                    SEC_KEYBOARD => {
                        keyboard = Some(self.device_manager.keyboard.restore(&mut section)?);
                    }
                    SEC_SERIAL => self.device_manager.serial.restore(&mut section)?,
                    SEC_HARDDRV => self.device_manager.ide.drives.restore(&mut section)?,
                    SEC_PCI => {
                        if section.read_u32()? != SNAPSHOT_SECTION_VERSION {
                            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(crate::snapshot::ContainerSnapshotFault::UnsupportedPCISectionVersion)));
                        }
                        self.device_manager
                            .pci_bridge
                            .restore_snapshot_v3_body(&mut section)?;
                        self.device_manager
                            .pci2isa
                            .restore_snapshot_v3_body(&mut section)?;
                        pci = Some(
                            self.device_manager
                                .ide
                                .bus_master
                                .restore_snapshot_v3_body(&mut section)?,
                        );
                    }
                    SEC_ACPI => {
                        acpi = Some(self.device_manager.acpi.restore(&mut section)?);
                    }
                    SEC_VGA => {
                        vga = Some(
                            self.device_manager
                                .vga
                                .restore(&mut section)
                                .map_err(|error| error.map_fault(PcSnapshotFault::Vga))?,
                        );
                    }
                    SEC_IOAPIC => self.device_manager.irq.ioapic_mut().restore(&mut section)?,
                    SEC_LAPIC => self.restore_lapics(&mut section)?,
                    SEC_HPET => self.device_manager.hpet.restore(&mut section)?,
                    _ => unreachable!(),
                }
                Ok(())
            })();
            decoded?;
            section.finish_exact()?;
            expected += 1;
        }
        if expected != SNAPSHOT_V3_SECTION_ORDER.len() {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Container(
                    ContainerSnapshotFault::MissingRequiredSection {
                        expected: SectionTag::new(SNAPSHOT_V3_SECTION_ORDER[expected]),
                    },
                ),
            ));
        }
        if !reader.at_end()? {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Container(
                    crate::snapshot::ContainerSnapshotFault::TrailingBytes,
                ),
            ));
        }
        let platform = platform.ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::PlatformSectionNotDecoded,
            ))
        })?;
        if !pit_decoded {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Container(
                    crate::snapshot::ContainerSnapshotFault::PITSectionNotDecoded,
                ),
            ));
        }
        if !cmos_decoded {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Container(
                    crate::snapshot::ContainerSnapshotFault::CMOSSectionNotDecoded,
                ),
            ));
        }
        let keyboard = keyboard.ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::KeyboardSectionNotDecoded,
            ))
        })?;
        let acpi = acpi.ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::ACPISectionNotDecoded,
            ))
        })?;
        let pci = pci.ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::PCISectionNotDecoded,
            ))
        })?;
        let vga = vga.ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Container(
                crate::snapshot::ContainerSnapshotFault::VGASectionNotDecoded,
            ))
        })?;
        if !io_platform_decoded {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Container(
                    crate::snapshot::ContainerSnapshotFault::IOPlatformStateNotDecoded,
                ),
            ));
        }
        for index in 0..self.cpu_count() {
            let cpu = self.cpu_ref(index);
            if cpu.snapshot_a20_mask() != self.pc_system.a20_mask().bits() {
                return Err(SnapError::Rejected(
                    crate::snapshot::PcSnapshotFault::Container(
                        crate::snapshot::ContainerSnapshotFault::CPUAndPCSystemA20MasksDisagree,
                    ),
                ));
            }
            cpu.validate_snapshot_lapic_binding(
                cpu.lapic.get_base().get(),
                cpu.lapic.get_mode() as u64,
            )
            .map_err(crate::snapshot::SnapError::with_transport)?;
        }
        let pit = self.device_manager.pit.post_restore_snapshot_v3();
        let cmos = self.device_manager.cmos.post_restore_snapshot_v3();
        self.memory.set_a20_mask(self.pc_system.a20_mask());
        self.invalidate_all_cpu_host_mappings();
        self.validate_post_restore_handles(pit, cmos, keyboard, acpi)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        self.device_manager
            .ide
            .bus_master
            .validate_snapshot_v3_timer_owners(&self.pc_system)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        self.device_manager
            .serial
            .validate_snapshot_v3_timer_handles(
                |port, handle| {
                    self.pc_system
                        .validate_timer_handle_owner(handle, TimerOwner::SerialFifo(port))
                },
                |port, handle| {
                    self.pc_system
                        .validate_timer_handle_owner(handle, TimerOwner::SerialTx(port))
                },
            )
            .map_err(crate::snapshot::SnapError::with_transport)?;
        self.reanchor_slowdown_after_restore()
            .map_err(SnapError::with_transport)?;
        // Both interrupt controllers are restored now, so an older image's
        // unforwarded edges can finish the trip the fabric would have made
        // synchronously. Empty for anything this build wrote.
        if let Some(edges) = deferred_edges {
            for edge in edges.as_slice() {
                self.device_manager.irq.set_ioapic_pin(edge.pin, edge.level);
            }
        }
        if platform.desired_bmdma_base != pci.bmdma_base
            || platform.desired_pm_base != acpi.pm_base
            || platform.desired_sm_base != acpi.sm_base
            || platform.desired_vga_lfb_base != vga.lfb_base
            || platform.desired_vga_mmio_base != vga.mmio_base
        {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Container(
                    crate::snapshot::ContainerSnapshotFault::MappingTargetsDisagreeAcrossSections,
                ),
            ));
        }
        self.finish_snapshot_restore_v3(
            live_bmdma, live_pm, live_sm, live_vga, platform, keyboard, cmos, acpi, vga, pci,
        )
        .map_err(SnapError::with_transport)
    }

    fn restore_cpus<R: SnapRead>(
        &mut self,
        section: &mut SnapshotReader<R>,
    ) -> SnapResult<(), R::Error> {
        if section.read_u32()? != SNAPSHOT_SECTION_VERSION {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Container(
                    crate::snapshot::ContainerSnapshotFault::UnsupportedCPUSectionVersion,
                ),
            ));
        }
        let count = section
            .read_count(rusty_box_core::snap::ItemLimit::new(self.cpu_count()))?
            .items();
        if count != self.cpu_count() {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Container(
                    crate::snapshot::ContainerSnapshotFault::CPUCountDoesNotMatchMachine,
                ),
            ));
        }
        for index in 0..count {
            let id = section.read_u32()?;
            if id != self.cpu_ref(index).snapshot_cpu_id() {
                return Err(SnapError::Rejected(
                    crate::snapshot::PcSnapshotFault::Container(
                        crate::snapshot::ContainerSnapshotFault::CPUIDNotConfiguredOrder,
                    ),
                ));
            }
            let len = section.read_u64()?;
            let mut body = SnapshotReader::new(&mut *section, len)?;
            self.cpu_mut_at(index)
                .restore_snapshot_v3_body(&mut body, id)?;
            body.finish_exact()?;
        }
        Ok(())
    }

    fn restore_lapics<R: SnapRead>(
        &mut self,
        section: &mut SnapshotReader<R>,
    ) -> SnapResult<(), R::Error> {
        if section.read_u32()? != SNAPSHOT_SECTION_VERSION {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Container(
                    crate::snapshot::ContainerSnapshotFault::UnsupportedLAPICSectionVersion,
                ),
            ));
        }
        let count = section
            .read_count(rusty_box_core::snap::ItemLimit::new(self.cpu_count()))?
            .items();
        if count != self.cpu_count() {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Container(
                    crate::snapshot::ContainerSnapshotFault::LAPICCountDoesNotMatchMachine,
                ),
            ));
        }
        for index in 0..count {
            let id = section.read_u32()?;
            if id != self.cpu_ref(index).snapshot_cpu_id() {
                return Err(SnapError::Rejected(
                    crate::snapshot::PcSnapshotFault::Container(
                        crate::snapshot::ContainerSnapshotFault::LAPICCPUIDNotConfiguredOrder,
                    ),
                ));
            }
            let len = section.read_u64()?;
            let mut body = SnapshotReader::new(&mut *section, len)?;
            let restored = self
                .cpu_mut_at(index)
                .lapic
                .restore_snapshot_v3_body(&mut body)?;
            body.finish_exact()?;
            for handle in [
                restored.timer_handle,
                restored.vmx_timer_handle,
                restored.mwaitx_timer_handle,
            ]
            .into_iter()
            .flatten()
            {
                self.pc_system
                    .validate_timer_handle_owner(handle, TimerOwner::Lapic(index))
                    .map_err(crate::snapshot::SnapError::with_transport)?;
            }
        }
        Ok(())
    }

    fn validate_post_restore_handles(
        &self,
        pit: crate::iodev::pit::PitSnapshotRestoreState,
        cmos: crate::iodev::cmos::CmosSnapshotRestoreState,
        keyboard: crate::iodev::keyboard::KeyboardSnapshotRestore,
        acpi: crate::iodev::acpi::AcpiSnapshotRestore,
    ) -> SnapResult {
        if let Some(handle) = pit.timer_handle {
            self.pc_system
                .validate_timer_handle_owner(handle, TimerOwner::Pit)?;
        }
        for (handle, owner) in [
            (cmos.periodic_timer_handle, TimerOwner::CmosPeriodic),
            (cmos.one_second_timer_handle, TimerOwner::CmosOneSecond),
            (cmos.uip_timer_handle, TimerOwner::CmosUip),
            (keyboard.timer_handle, TimerOwner::Keyboard),
            (acpi.overflow_timer_handle, TimerOwner::AcpiPmOverflow),
        ] {
            if let Some(handle) = handle {
                self.pc_system.validate_timer_handle_owner(handle, owner)?;
            }
        }
        for (index, handle) in self.device_manager.hpet.timer_handles.iter().enumerate() {
            if let Some(handle) = handle {
                self.pc_system
                    .validate_timer_handle_owner(*handle, TimerOwner::Hpet(index))?;
            }
        }
        Ok(())
    }
}

#[cfg(feature = "std")]
impl<T: crate::cpu::instrumentation::Instrumentation, E: SliceEngine<T>> CaptureRuntimeCheckpoint
    for Emulator<T, E>
{
    type Error = PcSnapshotError;

    fn capture_checkpoint(
        &mut self,
        stage: &mut RuntimeCheckpointStage<'_, '_>,
    ) -> Result<(), RuntimeCheckpointError<Self::Error>> {
        self.check_snapshot_mappings()
            .map_err(RuntimeCheckpointError::Machine)?;
        let mut captured = [None; CHECKPOINT_ATA_SLOTS.len()];
        for (index, slot) in CHECKPOINT_ATA_SLOTS.into_iter().enumerate() {
            let drive =
                &mut self.device_manager.ide.drives.channels[slot.channel()].drives[slot.drive()];
            if drive.uses_legacy_disk_file() {
                return Err(RuntimeCheckpointError::Machine(SnapError::Rejected(
                    PcSnapshotFault::UnboundDisk { slot },
                )));
            }
            if let Some(disk) = drive.image_attachment_mut() {
                let access = disk.access();
                let binding = stage.stage_disk(DiskSlot::new(index as u16), disk, access)?;
                captured[index] = Some(BoundAtaDisk { binding, access });
            }
        }
        stage.write_state(|target| self.write_bound_snapshot(target, captured))
    }
}

#[cfg(all(test, feature = "std", feature = "alloc"))]
mod tests {
    use crate::config::BxPhyAddress;

    /// Emulator construction needs a bigger stack than the default 2 MiB test
    /// thread: `Emulator` is ~4 MiB and the debug build materialises a few
    /// copies while boxing it. 64 MiB is ample; the previous 256 MiB made
    /// enough concurrent reservations to intermittently exhaust the process
    /// and fail unrelated tests with STATUS_STACK_OVERFLOW.
    const TEST_STACK_SIZE: usize = 64 * 1024 * 1024;
    use std::io::Cursor;

    use rusty_box_devices::pci::{ConfigOffset, ConfigValue, PciDevice};

    use super::*;
    use crate::cpu::X86Reg;
    use crate::cpu::cpu::CpuActivityState;
    use crate::cpu::instrumentation::CpuSetupMode;
    use crate::emulator::{EmulatorConfig, MemorySize};
    use crate::iodev::devices::PendingPlatformWork;
    use crate::params::BxParams;

    /// Every section-owning device claims a distinct tag, and every tag it
    /// claims is one the container actually expects. A device whose `TAG` was
    /// copied from a neighbour would otherwise surface only as a snapshot that
    /// fails to reload, at the byte where two sections collide.
    #[test]
    fn every_section_device_claims_a_distinct_expected_tag() {
        let claimed = [
            <crate::pc_system::BxPcSystemC as SnapshotSection>::TAG,
            <crate::pic::BxPicC as SnapshotSection>::TAG,
            <crate::iodev::pit::BxPitC as SnapshotSection>::TAG,
            <crate::iodev::cmos::BxCmosC as SnapshotSection>::TAG,
            <crate::dma::BxDmaC as SnapshotSection>::TAG,
            <crate::iodev::keyboard::BxKeyboardC as SnapshotSection>::TAG,
            <crate::iodev::serial::BxSerialC as SnapshotSection>::TAG,
            <crate::iodev::harddrv::BxHardDriveC as SnapshotSection>::TAG,
            <crate::iodev::acpi::BxAcpiCtrl as SnapshotSection>::TAG,
            <rusty_box_devices::display::card::VgaCard<rusty_box_devices::display::card::StdVga> as SnapshotSection>::TAG,
            <crate::iodev::ioapic::BxIoApic as SnapshotSection>::TAG,
            <crate::iodev::hpet::BxHpetC as SnapshotSection>::TAG,
        ];

        for (index, tag) in claimed.iter().enumerate() {
            assert!(
                SNAPSHOT_V3_SECTION_ORDER.contains(&tag.wire()),
                "section tag {tag:?} is claimed by a device but never written"
            );
            assert!(
                !claimed[..index].contains(tag),
                "section tag {tag:?} is claimed by two devices"
            );
        }
    }

    fn on_large_stack(f: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(TEST_STACK_SIZE)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap();
    }

    fn machine() -> Box<Emulator> {
        let config = EmulatorConfig {
            memory: MemorySize::bytes(4 * 1024 * 1024),
            ..EmulatorConfig::default()
        };
        let mut emu = Emulator::new(config).unwrap();
        emu.initialize().unwrap();
        emu.reset(crate::cpu::ResetReason::Hardware).unwrap();
        emu.setup_cpu_mode(CpuSetupMode::FlatProtected32).unwrap();
        emu
    }

    #[test]
    fn bound_checkpoint_resumes_with_the_matching_ata_generation() {
        use rusty_box_bximage::checkpoint::{BoundDisk, DiskGeneration, MediaIdentity};
        use rusty_box_bximage::disk::{AttachableDisk, Attachment};
        use rusty_box_bximage::raw::RawDisk;
        use rusty_box_bximage::storage::{SliceStore, SliceStoreMut};
        use rusty_box_core::InstructionCount;

        use crate::emulator::{DiskGeometry, EncodedChs, RunBudget};

        fn machine_with_disk(generation: u8, access: DiskAccess) -> Box<Emulator> {
            let mut machine = machine();
            let data = Box::leak(Box::new([0x42; 512]));
            let disk = match access {
                DiskAccess::ReadOnly => {
                    let raw = RawDisk::open(SliceStore::new(data)).unwrap();
                    Attachment::borrow_read_only(Box::leak(Box::new(AttachableDisk::new(raw))))
                }
                DiskAccess::ReadWrite => {
                    let raw = RawDisk::open(SliceStoreMut::new(data)).unwrap();
                    Attachment::borrow_writable(Box::leak(Box::new(AttachableDisk::new(raw))))
                }
            };
            let binding = DiskBinding::new(
                DiskSlot::new(0),
                MediaIdentity::from_bytes([7; 32]),
                DiskGeneration::from_bytes([generation; 32]),
            );
            let geometry = DiskGeometry::decode(EncodedChs {
                cylinders: 1,
                heads: 1,
                sectors_per_track: 1,
            })
            .unwrap();
            machine.attach_disk_image(
                AtaSlot::PRIMARY_MASTER,
                BoundDisk::new(binding, disk).into_attachment(),
                geometry,
            );
            machine
        }

        on_large_stack(|| {
            const CODE: u64 = 0x1000;
            let mut source = machine_with_disk(1, DiskAccess::ReadWrite);
            source
                .mem_write(BxPhyAddress::new(CODE), &[0x40, 0x40, 0xF4])
                .unwrap();
            source.reg_write(X86Reg::Rip, CODE);
            source.reg_write(X86Reg::Rax, 41);
            source
                .step(RunBudget::Instructions(InstructionCount::new(1)))
                .unwrap();
            assert_eq!(source.reg_read(X86Reg::Rax), 42);
            let mut checkpoint = Vec::new();
            assert!(matches!(
                source.save_snapshot(&mut checkpoint),
                Err(SnapError::Rejected(PcSnapshotFault::UnboundDisk { .. }))
            ));
            source.save_bound_snapshot(&mut checkpoint).unwrap();
            drop(source);

            let mut stale = machine_with_disk(2, DiskAccess::ReadWrite);
            stale.reg_write(X86Reg::Rax, 900);
            assert!(matches!(
                stale.restore_bound_snapshot(&mut checkpoint.as_slice()),
                Err(SnapError::Rejected(PcSnapshotFault::DiskBinding(
                    CheckpointFault::GenerationMismatch { .. }
                )))
            ));
            assert_eq!(stale.reg_read(X86Reg::Rax), 900);
            drop(stale);

            let mut read_only = machine_with_disk(1, DiskAccess::ReadOnly);
            assert!(matches!(
                read_only.restore_bound_snapshot(&mut checkpoint.as_slice()),
                Err(SnapError::Rejected(PcSnapshotFault::DiskAccessMismatch {
                    slot: AtaSlot::PRIMARY_MASTER
                }))
            ));
            drop(read_only);

            let mut restored = machine_with_disk(1, DiskAccess::ReadWrite);
            restored
                .restore_bound_snapshot(&mut checkpoint.as_slice())
                .unwrap();
            assert_eq!(restored.reg_read(X86Reg::Rip), CODE + 1);
            restored
                .step(RunBudget::Instructions(InstructionCount::new(1)))
                .unwrap();
            assert_eq!(restored.reg_read(X86Reg::Rax), 43);
        });
    }

    fn smp_machine() -> Box<Emulator> {
        let config = EmulatorConfig {
            memory: MemorySize::bytes(4 * 1024 * 1024),
            cpu_params: BxParams::default().with_topology(2, 1, 1).unwrap(),
            ..EmulatorConfig::default()
        };
        let mut emu = Emulator::new(config).unwrap();
        emu.initialize().unwrap();
        emu.reset(crate::cpu::ResetReason::Hardware).unwrap();
        emu
    }

    fn relocation_machine() -> Box<Emulator> {
        let config = EmulatorConfig {
            memory: MemorySize::bytes(4 * 1024 * 1024),
            pci_enabled: true,
            pci_vga: true,
            ..EmulatorConfig::default()
        };
        let mut emu = Emulator::new(config).unwrap();
        emu.initialize().unwrap();
        emu.reset(crate::cpu::ResetReason::Hardware).unwrap();
        emu
    }

    fn round_trip_smp(source: &mut Emulator) -> (Box<Emulator>, Vec<u8>) {
        source.service_scheduler_boundary(0).unwrap();
        let mut saved = Vec::new();
        source.save_snapshot(&mut saved).unwrap();
        let mut restored = smp_machine();
        restored.restore_snapshot(&mut Cursor::new(&saved)).unwrap();
        (restored, saved)
    }

    #[derive(Clone, Copy, Debug)]
    /// One section header as it appears in an encoded stream, located by byte
    /// offset — the reader's view, not a device's.
    struct ParsedSection {
        id: u32,
        header: usize,
        payload: usize,
        len: usize,
    }

    fn snapshot_sections(snapshot: &[u8]) -> Vec<ParsedSection> {
        assert!(snapshot.len() >= 16);
        let count = u32::from_le_bytes(snapshot[12..16].try_into().unwrap()) as usize;
        let mut cursor = 16usize;
        let mut sections = Vec::with_capacity(count);
        for _ in 0..count {
            assert!(cursor + 12 <= snapshot.len());
            let id = u32::from_le_bytes(snapshot[cursor..cursor + 4].try_into().unwrap());
            let len =
                u64::from_le_bytes(snapshot[cursor + 4..cursor + 12].try_into().unwrap()) as usize;
            let payload = cursor + 12;
            assert!(payload + len <= snapshot.len());
            sections.push(ParsedSection {
                id,
                header: cursor,
                payload,
                len,
            });
            cursor = payload + len;
        }
        assert_eq!(cursor, snapshot.len());
        sections
    }

    fn write_u32_at(snapshot: &mut [u8], offset: usize, value: u32) {
        snapshot[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn write_u64_at(snapshot: &mut [u8], offset: usize, value: u64) {
        snapshot[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn assert_restore_error<F: FnOnce(&PcSnapshotError) -> bool>(snapshot: &[u8], check: F) {
        let mut emu = machine();
        let error = emu
            .restore_snapshot(&mut Cursor::new(snapshot))
            .unwrap_err();
        assert!(check(&error), "unexpected restore error: {error:?}");
        let execution_error = emu.run_cpu_batch(1).unwrap_err();
        assert!(
            matches!(execution_error, crate::cpu::CpuError::CpuNotInitialized),
            "poisoned machine executed after restore failure: {execution_error}"
        );
    }

    struct SnapshotHeaderWriter {
        bytes: Vec<u8>,
    }

    /// A sink that keeps the container header and then refuses, so a section
    /// whose declared length exceeds what any host would hold can be observed
    /// at the point it is declared rather than after 4 GiB of writing.
    #[derive(Debug)]
    struct HeaderCaptured;

    impl SnapWrite for SnapshotHeaderWriter {
        type Error = HeaderCaptured;

        fn write_bytes(&mut self, bytes: &[u8]) -> StreamResult<Self::Error> {
            const HEADER_LEN: usize = 28;
            let remaining = HEADER_LEN.saturating_sub(self.bytes.len());
            if bytes.len() > remaining {
                return Err(StreamError::Write {
                    at: Some(StreamOffset::new(self.bytes.len() as u64)),
                    source: HeaderCaptured,
                });
            }
            self.bytes.extend_from_slice(bytes);
            Ok(())
        }
    }

    #[test]
    fn host_transport_preserves_errno_and_stream_position() {
        struct BrokenReader {
            prefix: bool,
        }

        impl Read for BrokenReader {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if self.prefix {
                    self.prefix = false;
                    out[0] = 0xFF;
                    Ok(1)
                } else {
                    Err(io::Error::from_raw_os_error(5))
                }
            }
        }

        struct BrokenWriter;

        impl Write for BrokenWriter {
            fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(28))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        assert!(matches!(
            IoSource::new(BrokenReader { prefix: true }).read_u16(),
            Err(StreamError::Read { at: Some(at), source })
                if at.bytes() == 1 && source.raw_os_error() == Some(5)
        ));
        assert!(matches!(
            IoSink::new(BrokenWriter).write_u16(42),
            Err(StreamError::Write { at: Some(at), source })
                if at.bytes() == 0 && source.raw_os_error() == Some(28)
        ));
    }

    #[test]
    fn same_instance_restore_does_not_lose_the_next_smc_invalidation() {
        on_large_stack(|| {
            const CODE_PAGE: BxPhyAddress = BxPhyAddress::new(0x1000);
            let mut emu = machine();

            for _ in 0..2 {
                emu.memory.smc_mark_icache_mask(CODE_PAGE, u32::MAX);
                emu.memory.smc_dec_write_stamp(CODE_PAGE, 4096);
                emu.service_scheduler_boundary(0).unwrap();
            }
            assert_eq!(emu.cpu_ref(0).smc_seq_seen, 2);

            let mut saved = Vec::new();
            emu.save_snapshot(&mut saved).unwrap();
            emu.restore_snapshot(&mut Cursor::new(saved)).unwrap();
            assert_eq!(emu.memory.smc_seq_next(), 0);
            assert_eq!(
                emu.cpu_ref(0).smc_seq_seen,
                0,
                "restoring reset memory SMC sequence must reset the CPU watermark"
            );

            emu.memory.smc_mark_icache_mask(CODE_PAGE, u32::MAX);
            emu.memory.smc_dec_write_stamp(CODE_PAGE, 4096);
            emu.service_scheduler_boundary(0).unwrap();

            assert_eq!(
                emu.cpu_ref(0).smc_seq_seen,
                emu.memory.smc_seq_next(),
                "the first post-restore SMC event must reach every CPU"
            );
        });
    }

    #[test]
    fn snapshot_memory_section_accepts_four_gib_guest_stream() {
        const MIB: u64 = 1024 * 1024;
        const FOUR_GIB: u64 = 4 * 1024 * MIB;
        let geometry = MemorySnapshotGeometry {
            guest_len: FOUR_GIB,
            host_ram_len: MIB,
            block_size: MIB,
            num_blocks: 4096,
            resident_capacity: 1,
            used_blocks: 0,
            next_swapout_guest_block: 0,
        };
        let declared = memory_payload_len_for_geometry(geometry).unwrap();
        assert!(declared > MAX_SNAPSHOT_SECTION_LEN);

        let mut writer = SnapshotHeaderWriter { bytes: Vec::new() };
        writer.bytes.extend_from_slice(SNAPSHOT_MAGIC);
        writer
            .bytes
            .extend_from_slice(&SNAPSHOT_V3_VERSION.to_le_bytes());
        writer
            .bytes
            .extend_from_slice(&(SNAPSHOT_V3_SECTION_ORDER.len() as u32).to_le_bytes());
        let write_error = write_section_with_limit(
            &mut writer,
            SectionTag::new(SEC_MEMORY),
            SectionLength::new(declared),
            SectionLength::new(declared),
            |section| Ok(section.write_u32(SNAPSHOT_SECTION_VERSION)?),
        )
        .unwrap_err();

        assert!(matches!(
            write_error,
            SnapError::Stream(StreamError::Write {
                source: HeaderCaptured,
                ..
            })
        ));
        assert_eq!(writer.bytes.len(), 28);
        assert_eq!(
            u32::from_le_bytes(writer.bytes[16..20].try_into().unwrap()),
            SEC_MEMORY
        );
        assert_eq!(
            u64::from_le_bytes(writer.bytes[20..28].try_into().unwrap()),
            declared
        );

        let mut empty: &[u8] = &[];
        let mut section = SnapshotReader::new_with_limit(&mut empty, declared, declared).unwrap();
        assert!(matches!(
            section.read_u32(),
            Err(StreamError::Truncated { .. })
        ));
    }

    #[test]
    fn snapshot_restores_an_in_flight_atapi_seek_and_completes_it() {
        // Bochs harddrv.cc start_seek arms the per-drive "HD/CD seek" timer;
        // a snapshot taken mid-seek must carry the armed timer (owner
        // HdSeek) and the drive command state so the read completes after
        // restore exactly as it would have without the save.
        on_large_stack(|| {
            let mut emu = machine();
            // 4-sector disc, media init parks curr_lba at 3: READ(10) of
            // LBA 0 arms |0 - 3 + 1| / 4 of the 80 ms stroke = 40000 us.
            emu.device_manager
                .ide
                .drives
                .attach_cdrom_data(0, 0, vec![0u8; 2048 * 4]);
            {
                let dm = &mut emu.device_manager;
                let crate::iodev::devices::DeviceManager { ide, irq, .. } = dm;
                ide.write(crate::iodev::IoPort::new(0x1F7), 0xA0, 1, irq); // PACKET
                let packet = [0x28u8, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0];
                for word in packet.chunks_exact(2) {
                    let value = u16::from_le_bytes([word[0], word[1]]) as u32;
                    ide.write(crate::iodev::IoPort::new(0x1F0), value, 2, irq);
                }
            }
            // Apply the arm the way the I/O layer does after the OUT.
            let now = emu.pc_system.time_ticks();
            let arm_usec = emu
                .device_manager
                .ide
                .drives
                .take_pending_seek_arm(0, 0)
                .expect("ATAPI READ must arm the seek timer");
            assert_eq!(arm_usec, 40_000);
            emu.devices.request_timer_after_usec(
                crate::iodev::DeviceTimerOwner::HdSeek(0),
                now,
                Some(u64::from(arm_usec)),
            );
            emu.drain_device_timer_requests();
            // `machine()` uses the default config, so convert with its rate.
            let seek_ticks = (u128::from(arm_usec)
                * u128::from(EmulatorConfig::default().ips.per_second()))
            .div_ceil(1_000_000) as u64;

            // Advance to mid-seek and snapshot with the timer still armed.
            emu.service_scheduler_boundary(seek_ticks / 2).unwrap();
            let drive = &emu.device_manager.ide.drives.channels[0].drives[0];
            assert!(
                !drive.controller.interrupt_pending,
                "seek must still be in flight"
            );

            let mut saved = Vec::new();
            emu.save_snapshot(&mut saved).unwrap();

            emu.restore_snapshot(&mut Cursor::new(&saved)).unwrap();

            // The restored machine completes the seek at the original
            // deadline: nothing right after restore, DRQ + IRQ14 once the
            // remaining seek time elapses.
            let drive = &emu.device_manager.ide.drives.channels[0].drives[0];
            assert!(!drive.controller.interrupt_pending);
            emu.service_scheduler_boundary(seek_ticks / 2 + 2).unwrap();
            let drive = &emu.device_manager.ide.drives.channels[0].drives[0];
            assert!(drive.controller.interrupt_pending);
            assert!(
                emu.device_manager
                    .irq
                    .line_level(rusty_box_devices::api::IrqLine(14))
            );
        });
    }

    #[test]
    fn snapshot_v3_round_trips_ram_and_all_target_device_state() {
        on_large_stack(|| {
            const DATA: u64 = 0x20_000;
            let mut emu = machine();
            emu.reg_write(X86Reg::Rax, 0x0123_4567_89AB_CDEF);
            emu.reg_write(X86Reg::Rcx, 0x0FED_CBA9_7654_3210);
            emu.mem_write(BxPhyAddress::new(DATA), &[0x10, 0x20, 0x30, 0x40])
                .unwrap();
            emu.device_manager.keyboard.kbd_controller.kbd_output_buffer = 0x5A;
            emu.device_manager.keyboard.kbd_controller.outb = true;
            // A real OBF fill raises IRQ1 (Bochs keyboard.cc periodic timer);
            // keep the machine self-consistent for the restore-time
            // device/PIC level validation.
            emu.device_manager
                .irq
                .raise(rusty_box_devices::api::IrqLine(1));
            // Non-default state across the remaining device families so the
            // round trip proves more than default images: a masked IOAPIC
            // redirect entry, a LAPIC TPR, a DMA extra page register, a
            // CMOS RAM byte, and the COM1 scratch register. (The PCI config
            // latch cross-check has its own dedicated rejection regression.)
            emu.device_manager
                .irq
                .mmio_write(0x00, 4, &0x12u32.to_ne_bytes());
            emu.device_manager
                .irq
                .mmio_write(0x10, 4, &0x0001_00E5u32.to_ne_bytes());
            emu.cpu_mut().lapic.write_aligned(0x80, 0x20, 0);
            emu.device_manager.dma.ext_page_reg[3] = 0x42;
            emu.device_manager.cmos.ram[0x30] = 0x99;
            emu.device_manager
                .serial
                .write(crate::iodev::IoPort::new(0x3FF), 0x77, 1);
            emu.service_scheduler_boundary(0).unwrap();

            let mut saved = Vec::new();
            emu.save_snapshot(&mut saved).unwrap();

            emu.reg_write(X86Reg::Rax, 0);
            emu.reg_write(X86Reg::Rcx, 0);
            emu.mem_fill(BxPhyAddress::new(DATA), 4, 0xCC).unwrap();
            emu.device_manager.keyboard.kbd_controller.kbd_output_buffer = 0;
            emu.device_manager.keyboard.kbd_controller.outb = false;
            emu.device_manager.dma.ext_page_reg[3] = 0;
            emu.device_manager.cmos.ram[0x30] = 0;

            emu.restore_snapshot(&mut Cursor::new(&saved)).unwrap();

            assert_eq!(emu.reg_read(X86Reg::Rax), 0x0123_4567_89AB_CDEF);
            assert_eq!(emu.reg_read(X86Reg::Rcx), 0x0FED_CBA9_7654_3210);
            assert_eq!(
                emu.mem_read_vec(BxPhyAddress::new(DATA), 4).unwrap(),
                [0x10, 0x20, 0x30, 0x40]
            );
            assert_eq!(
                emu.device_manager.keyboard.kbd_controller.kbd_output_buffer,
                0x5A
            );
            assert!(emu.device_manager.keyboard.kbd_controller.outb);
            // Non-default device families made it back.
            assert_eq!(
                emu.device_manager
                    .irq
                    .ioapic()
                    .read_aligned(rusty_box_devices::api::WindowOffset(0x00)),
                0x12,
                "IOAPIC IOREGSEL did not round-trip"
            );
            assert_eq!(
                emu.device_manager
                    .irq
                    .ioapic()
                    .read_aligned(rusty_box_devices::api::WindowOffset(0x10)),
                0x0001_00E5,
                "IOAPIC redirect entry did not round-trip"
            );
            assert_eq!(emu.cpu().lapic.read_aligned(0x80, 0), 0x20);
            assert_eq!(emu.device_manager.dma.ext_page_reg[3], 0x42);
            assert_eq!(emu.device_manager.cmos.ram[0x30], 0x99);
            assert_eq!(
                emu.device_manager
                    .serial
                    .read(crate::iodev::IoPort::new(0x3FF), 1),
                0x77
            );

            let mut resaved = Vec::new();
            emu.save_snapshot(&mut resaved).unwrap();
            let first_difference = resaved
                .iter()
                .zip(&saved)
                .position(|(resaved, saved)| resaved != saved);
            assert!(
                resaved == saved,
                "snapshot resave differs: first={first_difference:?}, resaved_len={}, saved_len={}, resaved={:?}, saved={:?}",
                resaved.len(),
                saved.len(),
                first_difference.map(|index| resaved[index]),
                first_difference.map(|index| saved[index]),
            );
        });
    }

    #[test]
    fn snapshot_rejects_wrong_ram_length_without_min_copy() {
        // A MEMORY section whose guest length disagrees with the configured
        // machine is rejected by the geometry validation before any block
        // byte is applied — never min-copied onto the live RAM.
        on_large_stack(|| {
            let mut source = machine();
            source
                .mem_write(BxPhyAddress::new(0x1000), &[0xAB, 0xCD])
                .unwrap();
            source.service_scheduler_boundary(0).unwrap();
            let mut saved = Vec::new();
            source.save_snapshot(&mut saved).unwrap();

            let memory = snapshot_sections(&saved)
                .into_iter()
                .find(|section| section.id == SEC_MEMORY)
                .unwrap();
            // Payload: section_version u32, then guest_len u64.
            write_u64_at(&mut saved, memory.payload + 4, (4 * 1024 * 1024) + 4096);

            assert_restore_error(&saved, |error| {
                matches!(
                    error,
                    SnapError::Rejected(PcSnapshotFault::Container(
                        ContainerSnapshotFault::MemoryGeometryDoesNotMatchMachine
                    ))
                )
            });
        });
    }

    #[test]
    fn restore_rejects_device_irq_level_disagreeing_with_pic() {
        // Bochs pic.cc register_state: PIC input levels restore from the
        // PIC's own state and no device re-raises its line. A snapshot whose
        // keyboard section implies IRQ1 high while the PIC section says the
        // line is low cannot come from a correct quiesced save — reject and
        // poison, never re-drive an artificial edge.
        on_large_stack(|| {
            let mut source = machine();
            source
                .device_manager
                .keyboard
                .kbd_controller
                .kbd_output_buffer = 0x5A;
            source.device_manager.keyboard.kbd_controller.outb = true;
            // Deliberately do NOT raise PIC IRQ1: device-high / PIC-low.
            source.service_scheduler_boundary(0).unwrap();

            let mut saved = Vec::new();
            source.save_snapshot(&mut saved).unwrap();

            assert_restore_error(&saved, |error| {
                matches!(
                    error,
                    SnapError::Rejected(PcSnapshotFault::IrqMismatch(SnapshotIrq::Keyboard))
                )
            });
        });
    }

    #[test]
    fn restore_preserves_consistent_pending_irq_levels_without_edges() {
        on_large_stack(|| {
            let mut source = machine();
            // Keyboard OBF with the line legitimately raised and unmasked so
            // the INT pin (and therefore the CPU event bit) asserts.
            source.device_manager.irq.pic_mut().master.imr = 0xFF & !0x02;
            source
                .device_manager
                .keyboard
                .kbd_controller
                .kbd_output_buffer = 0x5A;
            source.device_manager.keyboard.kbd_controller.outb = true;
            source
                .device_manager
                .irq
                .raise(rusty_box_devices::api::IrqLine(1));
            source.service_scheduler_boundary(0).unwrap();
            let source_pin = source.device_manager.irq.ioapic().pin_state(1);

            let mut saved = Vec::new();
            source.save_snapshot(&mut saved).unwrap();

            let mut restored = machine();
            restored.restore_snapshot(&mut Cursor::new(&saved)).unwrap();

            // The final level is preserved and no artificial edge is generated.
            // Both halves are read off the controllers themselves rather than
            // off a queue: an edge crossed during restore would drive the I/O
            // APIC pin and leave a delivery queued behind it, and the source's
            // own deliveries were drained before it was saved.
            assert!(
                restored
                    .device_manager
                    .irq
                    .line_level(rusty_box_devices::api::IrqLine(1))
            );
            assert_eq!(
                restored.device_manager.irq.ioapic().pin_state(1),
                source_pin,
                "restored I/O APIC pin does not match the saved one"
            );
            assert!(
                !restored.device_manager.irq.has_pending_deliveries(),
                "restore generated an artificial IRQ edge"
            );
            // The CPU observes the restored line through the republished
            // event bits (Bochs cpu.h BX_EVENT_PENDING_INTR).
            assert_ne!(
                restored.cpu().pending_event & crate::cpu::BxCpuC::<()>::BX_EVENT_PENDING_INTR,
                0,
                "restored PIC line did not republish the CPU event bit"
            );
        });
    }

    #[test]
    fn snapshot_v3_round_trips_smp_lapics_in_cpu_order() {
        on_large_stack(|| {
            let mut source = smp_machine();
            source.cpu_mut_at(0).lapic.write_aligned(0x80, 0x20, 0);
            source.cpu_mut_at(1).lapic.write_aligned(0x80, 0x40, 0);

            let (mut restored, saved) = round_trip_smp(&mut source);

            assert_eq!(restored.cpu_ref(0).snapshot_cpu_id(), 0);
            assert_eq!(restored.cpu_ref(1).snapshot_cpu_id(), 1);
            assert_eq!(restored.cpu_mut_at(0).lapic.read_aligned(0x80, 0), 0x20);
            assert_eq!(restored.cpu_mut_at(1).lapic.read_aligned(0x80, 0), 0x40);
            let mut resaved = Vec::new();
            restored.save_snapshot(&mut resaved).unwrap();
            let first_difference = resaved
                .iter()
                .zip(&saved)
                .position(|(resaved, saved)| resaved != saved);
            let divergent_section = first_difference.and_then(|index| {
                snapshot_sections(&saved)
                    .into_iter()
                    .find(|section| {
                        index >= section.header && index < section.payload + section.len
                    })
                    .map(|section| (section.id, index - section.payload))
            });
            assert!(
                resaved == saved,
                "SMP snapshot resave differs at {first_difference:?} ({divergent_section:?}): resaved={:?}, saved={:?}",
                first_difference.map(|index| resaved[index]),
                first_difference.map(|index| saved[index]),
            );
        });
    }

    #[test]
    fn snapshot_v3_round_trips_distinct_bsp_and_ap_architectural_activity_state() {
        on_large_stack(|| {
            let mut source = smp_machine();
            source.cpu_mut_at(0).set_rax(0x1111_2222_3333_4444);
            source.cpu_mut_at(1).set_rax(0xAAAA_BBBB_CCCC_DDDD);
            source.cpu_mut_at(0).activity_state = CpuActivityState::Hlt;
            source.cpu_mut_at(1).activity_state = CpuActivityState::WaitForSipi;
            source.rebuild_cpu_masks_from_scan();

            let (restored, _) = round_trip_smp(&mut source);

            assert_eq!(restored.cpu_ref(0).rax(), 0x1111_2222_3333_4444);
            assert_eq!(restored.cpu_ref(1).rax(), 0xAAAA_BBBB_CCCC_DDDD);
            assert_eq!(restored.cpu_ref(0).activity_state, CpuActivityState::Hlt);
            assert_eq!(
                restored.cpu_ref(1).activity_state,
                CpuActivityState::WaitForSipi
            );
        });
    }

    #[test]
    fn snapshot_relocates_ide_acpi_and_vga_from_different_live_bases() {
        on_large_stack(|| {
            const BMDMA: u32 = 0xC000;
            const PM: u32 = 0xB000;
            const SM: u32 = 0xB100;
            const LFB: u32 = 0xD000_0000;
            const MMIO: u32 = 0xF100_0000;

            let mut source = relocation_machine();
            assert!(
                source
                    .device_manager
                    .ide
                    .bus_master
                    .pci_write(ConfigOffset::new(0x20), ConfigValue::Dword(BMDMA | 1))
                    .bmdma_base_changed
            );
            source
                .device_manager
                .pending
                .insert(PendingPlatformWork::PCI_IDE_BAR4);
            let pm = source
                .device_manager
                .acpi
                .pci_write(ConfigOffset::new(0x40), ConfigValue::Dword(PM | 1));
            let sm = source
                .device_manager
                .acpi
                .pci_write(ConfigOffset::new(0x90), ConfigValue::Dword(SM | 1));
            assert!(pm.pm_base_changed && sm.sm_base_changed);
            source
                .device_manager
                .pending
                .insert(PendingPlatformWork::ACPI_PM_PORTS);
            source
                .device_manager
                .pending
                .insert(PendingPlatformWork::ACPI_SM_PORTS);
            let lfb_change = source
                .device_manager
                .vga
                .pci_write(ConfigOffset::new(0x10), ConfigValue::Dword(LFB));
            let mmio_change = source
                .device_manager
                .vga
                .pci_write(ConfigOffset::new(0x18), ConfigValue::Dword(MMIO));
            assert!(lfb_change.lfb && mmio_change.mmio);
            source
                .device_manager
                .pending
                .insert(PendingPlatformWork::VGA_BARS);
            source.service_scheduler_boundary(0).unwrap();

            let desired_vga = source
                .device_manager
                .vga
                .snapshot_v3_committed_mapping_target();
            assert_eq!(source.device_manager.ide.bus_master.bmdma_base, BMDMA);
            assert_eq!(source.device_manager.acpi.pm_base, PM);
            assert_eq!(source.device_manager.acpi.sm_base, SM);
            assert_eq!(desired_vga.lfb_base, LFB);
            assert_eq!(desired_vga.mmio_base, MMIO);

            let mut saved = Vec::new();
            source.save_snapshot(&mut saved).unwrap();
            let mut restored = relocation_machine();
            let old_vga = restored
                .device_manager
                .vga
                .snapshot_v3_committed_mapping_target();
            assert_ne!(old_vga.lfb_base, LFB);
            assert_ne!(restored.device_manager.ide.bus_master.bmdma_base, BMDMA);
            assert_ne!(restored.device_manager.acpi.pm_base, PM);
            assert_ne!(restored.device_manager.acpi.sm_base, SM);

            restored.restore_snapshot(&mut Cursor::new(saved)).unwrap();

            let restored_vga = restored
                .device_manager
                .vga
                .snapshot_v3_committed_mapping_target();
            assert_eq!(restored.device_manager.ide.bus_master.bmdma_base, BMDMA);
            assert_eq!(restored.device_manager.acpi.pm_base, PM);
            assert_eq!(restored.device_manager.acpi.sm_base, SM);
            assert_eq!(restored_vga, desired_vga);

            // The bases above are what the device recorded; these are what a
            // guest access does with them. Restore registers each aperture
            // under its own window's token, so an access carries the window it
            // landed in — routing the framebuffer through the token of the
            // legacy aperture would hand the card an LFB offset to decode as
            // planar memory.
            let routes =
                |base: u64, window: rusty_box_devices::display::vga::VgaWindow, at: u64| {
                    (
                        base,
                        restored.memory.mmio.lookup(BxPhyAddress::new(base)),
                        Some(crate::memory::mmio_map::MmioHit {
                            token: crate::iodev::DevSlot::VGA.mmio_window_token(window.id()),
                            offset: at,
                        }),
                    )
                };
            for (base, actual, expected) in [
                routes(
                    0xA_0000,
                    rusty_box_devices::display::vga::VgaWindow::Legacy,
                    0,
                ),
                routes(
                    u64::from(LFB) + 0x24,
                    rusty_box_devices::display::vga::VgaWindow::Lfb,
                    0x24,
                ),
                routes(
                    u64::from(MMIO) + 0x500,
                    rusty_box_devices::display::vga::VgaWindow::Registers,
                    0x500,
                ),
            ] {
                assert_eq!(actual, expected, "{base:#x} must route to its own window");
            }
            assert!(
                !restored
                    .device_manager
                    .pending
                    .contains(PendingPlatformWork::PCI_IDE_BAR4)
            );
            assert!(
                !restored
                    .device_manager
                    .pending
                    .contains(PendingPlatformWork::ACPI_PM_PORTS)
            );
            assert!(
                !restored
                    .device_manager
                    .pending
                    .contains(PendingPlatformWork::ACPI_SM_PORTS)
            );
            assert!(
                !restored
                    .device_manager
                    .pending
                    .contains(PendingPlatformWork::VGA_BARS)
            );
        });
    }

    #[test]
    fn snapshot_v3_rejects_old_platform_section_layout() {
        on_large_stack(|| {
            let mut source = machine();
            source.service_scheduler_boundary(0).unwrap();
            let mut saved = Vec::new();
            source.save_snapshot(&mut saved).unwrap();
            let platform = snapshot_sections(&saved)
                .into_iter()
                .find(|section| section.id == SEC_PLATFORM)
                .unwrap();
            // The pre-ratification PLATFORM payload carried section version 2;
            // the v4 container requires every known section at version 1.
            write_u32_at(&mut saved, platform.payload, 2);

            assert_restore_error(&saved, |error| {
                matches!(
                    error,
                    SnapError::Rejected(PcSnapshotFault::Container(
                        ContainerSnapshotFault::UnsupportedPlatformSectionVersion
                    ))
                )
            });
        });
    }

    #[test]
    fn snapshot_v3_rejects_cross_section_machine_state_mismatch() {
        on_large_stack(|| {
            let mut a20_source = machine();
            a20_source.service_scheduler_boundary(0).unwrap();
            a20_source.pc_system.set_enable_a20(false);
            let mut a20_snapshot = Vec::new();
            a20_source.save_snapshot(&mut a20_snapshot).unwrap();
            assert_restore_error(&a20_snapshot, |error| {
                matches!(
                    error,
                    SnapError::Rejected(PcSnapshotFault::Container(
                        ContainerSnapshotFault::CPUAndPCSystemA20MasksDisagree
                    ))
                )
            });

            let mut apic_source = machine();
            apic_source.service_scheduler_boundary(0).unwrap();
            let relocated = 0xFEE1_0000 | 0x900;
            apic_source.msr_write(0x1B, relocated).unwrap();
            let mut apic_snapshot = Vec::new();
            apic_source.save_snapshot(&mut apic_snapshot).unwrap();
            let mut restored = machine();
            restored
                .restore_snapshot(&mut Cursor::new(&apic_snapshot))
                .unwrap();
            assert_eq!(restored.msr_read(0x1B).unwrap(), relocated);

            let lapic = snapshot_sections(&apic_snapshot)
                .into_iter()
                .find(|section| section.id == SEC_LAPIC)
                .unwrap();
            // Section version, CPU count, CPU id and body length precede
            // the decoder base. Corrupt only that base.
            let base_offset = lapic.payload + 4 + 4 + 4 + 8;
            write_u64_at(&mut apic_snapshot, base_offset, 0xFEE2_0000);
            assert_restore_error(&apic_snapshot, |error| {
                matches!(
                    error,
                    SnapError::Rejected(PcSnapshotFault::Cpu(
                        CpuSnapshotFault::APICBaseMSRDisagreesRestoredLAPIC
                    ))
                )
            });

            let mut elcr_source = machine();
            elcr_source.service_scheduler_boundary(0).unwrap();
            elcr_source
                .device_manager
                .irq
                .pic_mut()
                .set_mode(true, 0x20);
            let mut elcr_snapshot = Vec::new();
            elcr_source.save_snapshot(&mut elcr_snapshot).unwrap();
            assert_restore_error(&elcr_snapshot, |error| {
                matches!(
                    error,
                    SnapError::Rejected(PcSnapshotFault::PicTriggerMismatch)
                )
            });
        });
    }

    #[test]
    fn snapshot_v3_rejects_malformed_container_and_poisons_machine() {
        on_large_stack(|| {
            let mut source = machine();
            source.service_scheduler_boundary(0).unwrap();
            let mut saved = Vec::new();
            source.save_snapshot(&mut saved).unwrap();
            let sections = snapshot_sections(&saved);
            let first = sections[0];
            let second = sections[1];
            let last = *sections.last().unwrap();

            let mut wrong_version = saved.clone();
            write_u32_at(&mut wrong_version, 8, SNAPSHOT_V3_VERSION - 1);
            assert_restore_error(
                &wrong_version,
                |error| matches!(error, SnapError::Rejected(PcSnapshotFault::Container(ContainerSnapshotFault::UnsupportedVersion { found })) if found.wire() == SNAPSHOT_V3_VERSION - 1),
            );

            let mut bad_count = saved.clone();
            write_u32_at(
                &mut bad_count,
                12,
                u32::try_from(SNAPSHOT_V3_SECTION_ORDER.len() - 1).unwrap(),
            );
            assert_restore_error(
                &bad_count,
                |error| matches!(error, SnapError::Rejected(PcSnapshotFault::Container(ContainerSnapshotFault::SectionCountOutOfRange { found })) if found.items() == SNAPSHOT_V3_SECTION_ORDER.len() - 1),
            );

            let mut duplicate = saved.clone();
            write_u32_at(&mut duplicate, second.header, first.id);
            assert_restore_error(&duplicate, |error| {
                matches!(
                    error,
                    SnapError::Rejected(PcSnapshotFault::Container(
                        ContainerSnapshotFault::SectionOutOfOrder { .. }
                    ))
                )
            });

            let mut out_of_order = saved.clone();
            write_u32_at(&mut out_of_order, first.header, second.id);
            assert_restore_error(&out_of_order, |error| {
                matches!(
                    error,
                    SnapError::Rejected(PcSnapshotFault::Container(
                        ContainerSnapshotFault::SectionOutOfOrder { .. }
                    ))
                )
            });

            let mut missing = saved.clone();
            write_u32_at(&mut missing, last.header, 0xFFFF_0001);
            assert_restore_error(&missing, |error| {
                matches!(
                    error,
                    SnapError::Rejected(PcSnapshotFault::Container(
                        ContainerSnapshotFault::MissingRequiredSection { .. }
                    ))
                )
            });

            assert_restore_error(&saved[..saved.len() - 1], |error| {
                matches!(error, SnapError::Stream(StreamError::Truncated { .. }))
            });

            let mut oversized = saved.clone();
            write_u64_at(
                &mut oversized,
                first.header + 4,
                MAX_SNAPSHOT_SECTION_LEN + 1,
            );
            assert_restore_error(&oversized, |error| {
                matches!(
                    error,
                    SnapError::Stream(StreamError::Length(LengthFault::BytesExceedLimit { .. }))
                )
            });

            let mut short_section = saved.clone();
            write_u64_at(
                &mut short_section,
                last.header + 4,
                u64::try_from(last.len - 1).unwrap(),
            );
            assert_restore_error(&short_section, |error| {
                matches!(error, SnapError::Stream(StreamError::Truncated { .. }))
            });

            let mut under_consumed = saved.clone();
            write_u64_at(
                &mut under_consumed,
                last.header + 4,
                u64::try_from(last.len + 1).unwrap(),
            );
            under_consumed.push(0);
            assert_restore_error(
                &under_consumed,
                |error| matches!(error, SnapError::Stream(StreamError::TrailingBytes { section: Some(tag), .. }) if tag.wire() == SEC_HPET),
            );

            let mut trailing = saved;
            trailing.push(0);
            assert_restore_error(&trailing, |error| {
                matches!(
                    error,
                    SnapError::Rejected(PcSnapshotFault::Container(
                        ContainerSnapshotFault::TrailingBytes
                    ))
                )
            });
        });
    }

    #[test]
    fn snapshot_v3_rejects_noncanonical_bool_and_invalid_enum() {
        on_large_stack(|| {
            let mut source = machine();
            let fw_cfg_len =
                usize::try_from(source.device_manager.fw_cfg.snapshot_v3_body_len().unwrap())
                    .unwrap();
            source.service_scheduler_boundary(0).unwrap();
            let mut saved = Vec::new();
            source.save_snapshot(&mut saved).unwrap();
            let platform = snapshot_sections(&saved)
                .into_iter()
                .find(|section| section.id == SEC_PLATFORM)
                .unwrap();
            let pci_enabled = platform.payload + 4 + fw_cfg_len;
            let mut pci_enable_mismatch = saved.clone();
            pci_enable_mismatch[pci_enabled] ^= 1;
            assert_restore_error(&pci_enable_mismatch, |error| {
                matches!(
                    error,
                    SnapError::Rejected(PcSnapshotFault::Devices(
                        DevicesSnapshotFault::PCIEnablementDoesNotMatchLiveConfiguration
                    ))
                )
            });

            assert!(saved[pci_enabled] <= 1);
            saved[pci_enabled] = 2;
            assert_restore_error(
                &saved,
                |error| matches!(error, SnapError::Stream(StreamError::NonCanonicalBoolean { found, .. }) if found.byte() == 2),
            );

            let mut enum_source = machine();
            enum_source.device_manager.port92.reset_request =
                Some(crate::cpu::ResetReason::Software);
            let fw_cfg_len = usize::try_from(
                enum_source
                    .device_manager
                    .fw_cfg
                    .snapshot_v3_body_len()
                    .unwrap(),
            )
            .unwrap();
            let devices_len =
                usize::try_from(enum_source.devices.snapshot_v3_body_len().unwrap()).unwrap();
            let mut invalid_enum = Vec::new();
            enum_source.save_snapshot(&mut invalid_enum).unwrap();
            let platform = snapshot_sections(&invalid_enum)
                .into_iter()
                .find(|section| section.id == SEC_PLATFORM)
                .unwrap();
            let port92 = platform.payload + 4 + fw_cfg_len + devices_len;
            assert_eq!(invalid_enum[port92 + 3], 1);
            assert_eq!(invalid_enum[port92 + 4], 0);
            invalid_enum[port92 + 4] = 2;
            assert_restore_error(&invalid_enum, |error| {
                matches!(
                    error,
                    SnapError::Rejected(PcSnapshotFault::IoBus(
                        IoBusSnapshotFault::Port92hResetReasonInvalid
                    ))
                )
            });
        });
    }

    #[test]
    fn snapshot_v3_bounded_unknown_extension_does_not_replace_required_sections() {
        on_large_stack(|| {
            let mut source = machine();
            source.reg_write(X86Reg::Rax, 0xA5A5_5A5A_DEAD_BEEF);
            source.service_scheduler_boundary(0).unwrap();
            let mut extended = Vec::new();
            source.save_snapshot(&mut extended).unwrap();
            write_u32_at(
                &mut extended,
                12,
                u32::try_from(SNAPSHOT_V3_SECTION_ORDER.len() + 1).unwrap(),
            );
            extended.extend_from_slice(&0xFFFF_0001u32.to_le_bytes());
            extended.extend_from_slice(&3u64.to_le_bytes());
            extended.extend_from_slice(&[0xA5, 0x5A, 0xC3]);

            let mut restored = machine();
            restored
                .restore_snapshot(&mut Cursor::new(&extended))
                .unwrap();
            assert_eq!(restored.reg_read(X86Reg::Rax), 0xA5A5_5A5A_DEAD_BEEF);
        });
    }
}
