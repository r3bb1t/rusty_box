//! PIIX bus-master disk transfers for the QEMU i440FX profile.

use rusty_box_bximage::disk::{Lba, SectorCount};

use super::harddrv::{ATA_CMD_PACKET, AtaDrive, AtaStatus, BxHardDriveC, DeviceType, SECTOR_SIZE};
use super::irq::IrqFabric;
use super::pci_ide::BxPciIde;
use super::qemu_atapi::{AtapiBlockLayout, AtapiReadCommand};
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

    pub(crate) const fn reads_disk(self) -> bool {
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
    missing: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DmaTransferKind {
    Disk,
    Packet,
}

#[derive(Debug)]
enum DmaFault {
    ShortTable,
    Memory(crate::error::Error),
    Sector,
}

impl DescriptorTable {
    fn read(
        mem: &mut BxMemC,
        base: u32,
        next: u32,
        mut needed: usize,
        kind: DmaTransferKind,
    ) -> Result<Self, DmaFault> {
        let mut table = Self {
            spans: [Span {
                address: BxPhyAddress::new(0),
                bytes: 0,
            }; PRD_LIMIT],
            len: 0,
            next,
            excess: false,
            missing: 0,
        };
        // QEMU walks at most one page of entries. Freeze the used ranges
        // before transferring data, since a destination may overlap the PRDs.
        while (kind == DmaTransferKind::Disk || needed != 0)
            && table.next.wrapping_sub(base) < (PRD_LIMIT * PRD_BYTES) as u32
        {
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
        if needed != 0 && kind == DmaTransferKind::Disk {
            return Err(DmaFault::ShortTable);
        }
        table.missing = needed;
        for span in &table.spans[..table.len] {
            mem.check_qemu_dma_ram(span.address, span.bytes)
                .map_err(DmaFault::Memory)?;
        }
        Ok(table)
    }
}

pub(super) fn service_dma(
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
    if controller.current_command == ATA_CMD_PACKET && drive.device_type == DeviceType::Cdrom {
        service_atapi_dma(channel, drives, pci, irq, mem);
        return;
    }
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
    let result = DescriptorTable::read(
        mem,
        engine.dtpr,
        engine.prd_current,
        bytes,
        DmaTransferKind::Disk,
    )
    .and_then(|mut table| {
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
    let mut cursor = DmaCursor { spans, next: 0 };
    for _ in 0..sectors.count() {
        let mut sector_size = SECTOR_SIZE as u32;
        if command.reads_disk()
            && !drives.bmdma_read_sector(channel, &mut buffer, &mut sector_size, irq, pci)
        {
            return Err(DmaFault::Sector);
        }
        cursor.copy(&mut buffer, |address, bytes| {
            if command.reads_disk() {
                mem.write_qemu_dma_ram(address, bytes)
            } else {
                mem.read_qemu_dma_ram(address, bytes)
            }
        })?;
        if !command.reads_disk() && !drives.bmdma_write_sector(channel, &buffer, irq, pci) {
            return Err(DmaFault::Sector);
        }
    }
    Ok(())
}

struct DmaCursor<'a> {
    spans: &'a mut [Span],
    next: usize,
}

impl DmaCursor<'_> {
    fn copy(
        &mut self,
        mut remaining: &mut [u8],
        mut transfer: impl FnMut(BxPhyAddress, &mut [u8]) -> Result<(), crate::error::Error>,
    ) -> Result<(), DmaFault> {
        while !remaining.is_empty() {
            let span = self.spans.get_mut(self.next).ok_or(DmaFault::ShortTable)?;
            let count = remaining.len().min(span.bytes);
            let (bytes, tail) = remaining.split_at_mut(count);
            transfer(span.address, bytes).map_err(DmaFault::Memory)?;
            remaining = tail;
            span.address = span.address + count as u64;
            span.bytes -= count;
            self.next += usize::from(span.bytes == 0);
        }
        Ok(())
    }
}

fn service_atapi_dma(
    channel: usize,
    drives: &mut BxHardDriveC,
    pci: &mut BxPciIde,
    irq: &mut IrqFabric,
    mem: &mut BxMemC,
) {
    let drive = drives.channels[channel].selected_drive();
    let engine = &pci.bmdma[channel];
    let total = usize::try_from(drive.atapi.total_bytes_remaining).unwrap_or(0);
    let reads_blocks = AtapiReadCommand::from_opcode(drive.atapi.command).is_some();
    let result = if drive.controller.packet_dma && pci.qemu_bus_master_enabled() {
        DescriptorTable::read(
            mem,
            engine.dtpr,
            engine.prd_current,
            total,
            DmaTransferKind::Packet,
        )
        .and_then(|mut table| {
            let mut cursor = DmaCursor {
                spans: &mut table.spans[..table.len],
                next: 0,
            };
            let mut copy = |address, bytes: &mut [u8]| mem.write_qemu_dma_ram(address, bytes);
            let covered = total - table.missing;
            if reads_blocks {
                let mut remaining = covered;
                let mut sector = [0; AtapiBlockLayout::Raw as usize];
                while remaining != 0 {
                    let mut sector_size = 0;
                    if !drives.bmdma_read_sector(
                        channel as u8,
                        &mut sector,
                        &mut sector_size,
                        irq,
                        pci,
                    ) {
                        return Err(DmaFault::Sector);
                    }
                    let count = (sector_size as usize).min(remaining);
                    if count == 0 {
                        return Err(DmaFault::Sector);
                    }
                    cursor.copy(&mut sector[..count], &mut copy)?;
                    remaining -= count;
                }
            } else {
                let drive = drives.channels[channel].selected_drive_mut();
                let reply = drive
                    .controller
                    .buffer
                    .get_mut(..total)
                    .ok_or(DmaFault::Sector)?;
                cursor.copy(&mut reply[..covered], &mut copy)?;
            }
            Ok(table)
        })
    } else {
        Err(DmaFault::Sector)
    };

    let engine = &mut pci.bmdma[channel];
    engine.data_ready = false;
    engine.status &= !1;
    match result {
        Ok(table) => {
            engine.prd_current = table.next;
            // A short ATAPI table receives the available prefix. QEMU clears
            // Active without a completion IRQ in that case.
            if table.missing == 0 {
                drives.bmdma_complete(channel as u8, irq, pci);
            }
        }
        Err(fault) => {
            tracing::debug!("QEMU ATAPI DMA channel {channel} failed: {fault:?}");
            if matches!(fault, DmaFault::Sector) {
                drives.atapi_dma_read_error(channel, irq, pci);
            } else {
                drives.bmdma_abort(channel as u8, irq, pci);
            }
        }
    }
}
