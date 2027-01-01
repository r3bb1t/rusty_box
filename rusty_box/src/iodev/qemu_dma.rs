//! PIIX bus-master disk transfers for the QEMU i440FX profile.

use rusty_box_bximage::disk::{Lba, SectorCount};

use super::harddrv::{AtaDrive, AtaStatus, BxHardDriveC, SECTOR_SIZE};
use super::irq::IrqFabric;
use super::pci_ide::BxPciIde;
use crate::config::BxPhyAddress;
use crate::memory::BxMemC;

#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum AtaDmaCommand {
    Read = 0xC8,
    ReadExt = 0x25,
    Write = 0xCA,
    WriteExt = 0x35,
}

impl AtaDmaCommand {
    pub(crate) const fn from_opcode(opcode: u8) -> Option<Self> {
        match opcode {
            0xC8 | 0xC9 => Some(Self::Read),
            0x25 => Some(Self::ReadExt),
            0xCA | 0xCB => Some(Self::Write),
            0x35 => Some(Self::WriteExt),
            _ => None,
        }
    }

    pub(crate) const fn extended(self) -> bool {
        matches!(self, Self::ReadExt | Self::WriteExt)
    }

    const fn reads_disk(self) -> bool {
        matches!(self, Self::Read | Self::ReadExt)
    }

    pub(crate) fn covers(self, first: Lba, count: SectorCount, capacity: SectorCount) -> bool {
        let address_limit = if self.extended() { 1 << 48 } else { 1 << 28 };
        let count_limit = if self.extended() { 65_536 } else { 256 };
        (1..=count_limit).contains(&count.count())
            && first
                .index()
                .checked_add(count.count())
                .is_some_and(|end| end <= capacity.count().min(address_limit))
    }

    pub(crate) fn set_task_range(self, drive: &mut AtaDrive, first: Lba, count: SectorCount) {
        let lba = first.index().to_le_bytes();
        let task = &mut drive.controller;
        task.sector_count = count.count() as u8;
        task.num_sectors = count.count() as u32;
        task.sector_no = lba[0];
        task.cylinder_no = u16::from_le_bytes([lba[1], lba[2]]);
        if self.extended() {
            task.hob.sector = lba[3];
            task.hob.lcyl = lba[4];
            task.hob.hcyl = lba[5];
        } else {
            task.head_no = lba[3];
        }
        drive.next_lsector = first.index() as i64;
    }
}

const PRD_BYTES: usize = 8;
const PRD_LIMIT: usize = 4096 / PRD_BYTES;

#[derive(Clone, Copy)]
struct Span {
    address: BxPhyAddress,
    bytes: usize,
}

struct DescriptorTable {
    spans: [Span; PRD_LIMIT],
    len: usize,
    next: u32,
    excess: bool,
}

#[derive(Debug)]
enum DmaFault {
    ShortTable,
    Memory(crate::error::Error),
    Sector,
}

impl DescriptorTable {
    fn read(mem: &mut BxMemC, base: u32, next: u32, mut needed: usize) -> Result<Self, DmaFault> {
        let mut table = Self {
            spans: [Span {
                address: BxPhyAddress::new(0),
                bytes: 0,
            }; PRD_LIMIT],
            len: 0,
            next,
            excess: false,
        };
        // QEMU walks at most one page of entries. Freeze the used ranges
        // before transferring data, since a destination may overlap the PRDs.
        while table.next.wrapping_sub(base) < (PRD_LIMIT * PRD_BYTES) as u32 {
            let mut prd = [0; PRD_BYTES];
            mem.read_qemu_dma_ram(BxPhyAddress::new(u64::from(table.next)), &mut prd)
                .map_err(DmaFault::Memory)?;
            table.next = table.next.wrapping_add(PRD_BYTES as u32);
            let (address, flags) = prd.split_at(4);
            let flags = u32::from_le_bytes(flags.try_into().unwrap());
            let bytes = (flags & 0xFFFE) as usize;
            let bytes = if bytes == 0 { 0x10000 } else { bytes };
            let consumed = bytes.min(needed);
            if consumed != 0 {
                table.spans[table.len] = Span {
                    address: BxPhyAddress::new(u64::from(u32::from_le_bytes(
                        address.try_into().unwrap(),
                    ))),
                    bytes: consumed,
                };
                table.len += 1;
                needed -= consumed;
            }
            table.excess |= consumed < bytes;
            if flags & (1 << 31) != 0 {
                break;
            }
        }
        if needed != 0 {
            return Err(DmaFault::ShortTable);
        }
        for span in &table.spans[..table.len] {
            mem.check_qemu_dma_ram(span.address, span.bytes)
                .map_err(DmaFault::Memory)?;
        }
        Ok(table)
    }
}

pub(super) fn service_disk_dma(
    channel: usize,
    drives: &mut BxHardDriveC,
    pci: &mut BxPciIde,
    irq: &mut IrqFabric,
    mem: &mut BxMemC,
) {
    let engine = &pci.bmdma[channel];
    if engine.status & 1 == 0 || !engine.data_ready {
        return;
    }
    let drive = drives.channels[channel].selected_drive();
    let controller = &drive.controller;
    let sectors = SectorCount::new(u64::from(controller.num_sectors));
    let start = Lba::new(drive.current_lba());
    let capacity = SectorCount::new(drive.geometry.total_sectors);
    let command = AtaDmaCommand::from_opcode(controller.current_command).filter(|command| {
        controller.lba_mode
            && command.covers(start, sectors, capacity)
            && pci.qemu_bus_master_enabled()
    });
    let Some(command) = command else {
        pci.bmdma[channel].data_ready = false;
        drives.bmdma_abort(channel as u8, irq, pci);
        return;
    };
    let bytes = sectors.count() as usize * SECTOR_SIZE;
    let result =
        DescriptorTable::read(mem, engine.dtpr, engine.prd_current, bytes).and_then(|mut table| {
            transfer(
                command,
                &mut table.spans[..table.len],
                sectors,
                channel as u8,
                drives,
                pci,
                irq,
                mem,
            )?;
            Ok(table)
        });
    let engine = &mut pci.bmdma[channel];
    engine.data_ready = false;
    match result {
        Ok(table) => {
            engine.prd_current = table.next;
            if !table.excess {
                engine.status &= !1;
            }
            drives.bmdma_complete(channel as u8, irq, pci);
        }
        Err(DmaFault::ShortTable) => {
            // QEMU clears Active without transferring any bytes or raising IRQ.
            engine.status &= !1;
            let drive = drives.channels[channel].selected_drive_mut();
            drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC;
        }
        Err(fault) => {
            match fault {
                DmaFault::Memory(error) => {
                    tracing::debug!("QEMU IDE DMA RAM access failed: {error:?}")
                }
                _ => tracing::debug!("QEMU IDE DMA disk transfer failed: {fault:?}"),
            }
            // The sector helpers advance the task file per sector. QEMU's
            // failing DMA request reports its original address and count.
            command.set_task_range(
                drives.channels[channel].selected_drive_mut(),
                start,
                sectors,
            );
            drives.bmdma_abort(channel as u8, irq, pci);
        }
    }
}

fn transfer(
    command: AtaDmaCommand,
    spans: &mut [Span],
    sectors: SectorCount,
    channel: u8,
    drives: &mut BxHardDriveC,
    pci: &mut BxPciIde,
    irq: &mut IrqFabric,
    mem: &mut BxMemC,
) -> Result<(), DmaFault> {
    let mut buffer = [0; SECTOR_SIZE];
    let mut next_span = 0;
    for _ in 0..sectors.count() {
        let mut sector_size = SECTOR_SIZE as u32;
        if command.reads_disk()
            && !drives.bmdma_read_sector(channel, &mut buffer, &mut sector_size, irq, pci)
        {
            return Err(DmaFault::Sector);
        }
        let mut left = buffer.as_mut_slice();
        while !left.is_empty() {
            let Some(span) = spans.get_mut(next_span) else {
                return Err(DmaFault::ShortTable);
            };
            let count = left.len().min(span.bytes);
            let (bytes, tail) = left.split_at_mut(count);
            if command.reads_disk() {
                mem.write_qemu_dma_ram(span.address, bytes)
                    .map_err(DmaFault::Memory)?;
            } else {
                mem.read_qemu_dma_ram(span.address, bytes)
                    .map_err(DmaFault::Memory)?;
            }
            left = tail;
            span.address = span.address + count as u64;
            span.bytes -= count;
            next_span += usize::from(span.bytes == 0);
        }
        if !command.reads_disk() && !drives.bmdma_write_sector(channel, &buffer, irq, pci) {
            return Err(DmaFault::Sector);
        }
    }
    Ok(())
}
