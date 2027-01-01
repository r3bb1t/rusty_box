//! Activate buffered disk transfers on the ATA and PIIX bus-master models.

use rusty_box_bximage::disk::{Lba, SectorCount};
use rusty_box_core::snap::{SnapError, StreamOffset, StreamResult};
use rusty_box_devices::api::IrqLine;

use super::{
    DiskDmaDirection, IdeChannel, IdeDriveState, IdeRecovery, IdeTransferEnd, IdeUnit, PiixIdeState,
};
use crate::cpu::Instrumentation;
use crate::emulator::Emulator;
use crate::iodev::IoPort;
use crate::iodev::harddrv::{
    ATA_CMD_IDENTIFY, ATA_CMD_READ_MULTIPLE, ATA_CMD_READ_SECTORS, ATA_CMD_READ_SECTORS_EXT,
    ATA_CMD_WRITE_MULTIPLE, ATA_CMD_WRITE_SECTORS, ATA_CMD_WRITE_SECTORS_EXT, AtaDrive, AtaError,
    AtaHob, AtaStatus, CONTROLLER_BUFFER_SIZE, DeviceType, MAX_MULTIPLE_SECTORS, SECTOR_SIZE,
};
use crate::iodev::pci_ide::BxPciIde;
use crate::iodev::qemu_dma::AtaDmaCommand;
use crate::pc_system::Repeat;
use crate::qemu_state::PicState;

const CHANNELS: [IdeChannel; 2] = [IdeChannel::Primary, IdeChannel::Secondary];
const UNITS: [IdeUnit; 2] = [IdeUnit::Master, IdeUnit::Slave];

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum IdeRestoreFault {
    #[error("destination IDE controller has pending work")]
    DestinationBusy,
    #[error("IDE BAR4 is not an x86 I/O base: {0:#x}")]
    BarEncoding(u32),
    #[error("IDE BAR4 overlaps I/O port {0:#06x}")]
    BarPortOccupied(IoPort),
    #[error("IDE PCI interrupt pins are asserted")]
    PciInterrupts,
    #[error("{0:?} IDE bus-master registers contain unsupported state")]
    BusMaster(IdeChannel),
    #[error("{channel:?} IDE recovery request cannot be resumed: {request:?}")]
    Recovery {
        channel: IdeChannel,
        request: IdeRecovery,
    },
    #[error("{0:?} IDE bus-master work could not be scheduled")]
    BusMasterTimer(IdeChannel),
    #[error("{0:?} IDE channel is held in software reset")]
    SoftwareReset(IdeChannel),
    #[error("ATA IRQ levels must come from the slave PIC")]
    PicController,
    #[error("{0:?} ATA IRQ disagrees with the destination interrupt fabric")]
    IrqLevel(IdeChannel),
    #[error("{channel:?} IDE {unit:?} drive state cannot be activated")]
    Drive { channel: IdeChannel, unit: IdeUnit },
    #[error("{channel:?} IDE {unit:?} PIO transfer cannot be activated")]
    Transfer { channel: IdeChannel, unit: IdeUnit },
}

struct PioContinuation {
    offset: usize,
    end: usize,
    command: u8,
    next_sector: Option<i64>,
    buffer: [u8; CONTROLLER_BUFFER_SIZE],
}

#[derive(Clone, Copy)]
struct DmaContinuation {
    unit: IdeUnit,
    command: AtaDmaCommand,
    first: Lba,
    count: SectorCount,
}

impl<T: Instrumentation> Emulator<T> {
    /// Activate the saved PIIX IDE task files, bus-master channels, and ATA
    /// disk transfers on this interpreter machine. Attach the
    /// checkpoint's disk generations before calling. The interrupt fabric
    /// must already hold the ATA input levels in `slave_pic`.
    ///
    /// The supported transfers include one-sector ATA command replies, LBA
    /// disk reads and writes with up to 16 sectors per DRQ, and restartable
    /// LBA disk DMA. A saved PIO buffer is restored before the transfer
    /// continues. The callback must
    /// read the same source, using the stream origin from IDE decode. An
    /// error leaves the existing controller and BAR4 mapping intact.
    pub fn restore_qemu_ide<E>(
        &mut self,
        saved: &PiixIdeState,
        slave_pic: &PicState,
        mut read_buffer: impl FnMut(StreamOffset, &mut [u8]) -> StreamResult<E>,
    ) -> Result<(), SnapError<IdeRestoreFault, E>> {
        let manager = &mut self.device_manager;
        let drives = &manager.ide.drives;
        let dma = &manager.ide.bus_master;
        let timer_handles = drives
            .seek_timer_handles
            .into_iter()
            .flatten()
            .chain(dma.bmdma.iter().map(|channel| channel.timer_index));
        if drives
            .pending_seek_arm_usec
            .iter()
            .flatten()
            .any(Option::is_some)
            || dma.pending_timer_arm.iter().any(Option::is_some)
            || timer_handles
                .flatten()
                .any(|id| self.pc_system.is_timer_active(id))
            || self.pc_system.has_fired_timers()
        {
            return Err(SnapError::Rejected(IdeRestoreFault::DestinationBusy));
        }

        if saved.interrupts().into_iter().any(|level| level) {
            return Err(SnapError::Rejected(IdeRestoreFault::PciInterrupts));
        }
        let base = bar4(saved.config()).map_err(SnapError::Rejected)?;
        manager
            .validate_qemu_ide_bar(&self.devices, base)
            .map_err(SnapError::Rejected)?;

        let mut pio_transfers = [None, None];
        let mut dma_transfers = [None, None];
        let mut dma_deadlines = [None, None];
        let mut irq_levels = [false; 2];
        for channel in CHANNELS {
            let i = channel as usize;
            let bus = &saved.bus[i];
            let dma = &saved.dma[i];
            if bus.control & 4 != 0 {
                return Err(SnapError::Rejected(IdeRestoreFault::SoftwareReset(channel)));
            }
            if dma.command & !9 != 0
                || dma.status() & !0x67 != 0
                || (dma.status() & 1 != 0 && dma.command & 1 == 0)
                || dma.descriptor_table_address().get() & 3 != 0
                || dma.current.is_some()
            {
                return Err(SnapError::Rejected(IdeRestoreFault::BusMaster(channel)));
            }
            if let Some(request) = saved.effective_recovery(channel) {
                let unit = request.unit as usize;
                let transfer = prepare_dma(
                    request,
                    &drives.channels[i].drives[unit],
                    &saved.drives[i][unit],
                    bus.selected_drive,
                )
                .ok_or(SnapError::Rejected(IdeRestoreFault::Recovery {
                    channel,
                    request,
                }))?;
                dma_transfers[i] = Some(transfer);
                if dma.status() & 1 != 0 {
                    let timer_fault =
                        || SnapError::Rejected(IdeRestoreFault::BusMasterTimer(channel));
                    let handle = manager.ide.bus_master.bmdma[i]
                        .timer_index
                        .ok_or_else(timer_fault)?;
                    self.pc_system
                        .validate_timer_index(handle)
                        .map_err(|_| timer_fault())?;
                    let deadline = self
                        .pc_system
                        .time_ticks()
                        .checked_add(1)
                        .ok_or_else(timer_fault)?;
                    dma_deadlines[i] = Some((handle, deadline));
                }
            }
            let irq = IrqLine(14 + i as u8);
            irq_levels[i] = slave_pic
                .input_level(irq)
                .ok_or(SnapError::Rejected(IdeRestoreFault::PicController))?;
            if manager.irq.line_level(irq) != irq_levels[i] {
                return Err(SnapError::Rejected(IdeRestoreFault::IrqLevel(channel)));
            }
            for unit in UNITS {
                let j = unit as usize;
                let disk = &drives.channels[i].drives[j];
                let drive = &saved.drives[i][j];
                let uses_dma = dma_transfers[i].is_some_and(|transfer| transfer.unit == unit);
                validate_drive(disk, drive, uses_dma)
                    .then_some(())
                    .ok_or(SnapError::Rejected(IdeRestoreFault::Drive {
                        channel,
                        unit,
                    }))?;
                if let Some(pio) = drive.pio.as_ref().filter(|_| !uses_dma) {
                    let mut transfer =
                        prepare_transfer(disk, drive, bus.selected_drive == unit).ok_or(
                            SnapError::Rejected(IdeRestoreFault::Transfer { channel, unit }),
                        )?;
                    let saved_bytes = match pio.callback {
                        IdeTransferEnd::SectorWrite => transfer.offset,
                        _ => transfer.end,
                    };
                    if saved_bytes != 0 {
                        read_buffer(pio.buffer_position(), &mut transfer.buffer[..saved_bytes])?;
                    }
                    pio_transfers[i] = Some(transfer);
                }
            }
        }

        for channel in CHANNELS {
            let i = channel as usize;
            if let Some((handle, deadline)) = dma_deadlines[i] {
                self.pc_system
                    .activate_timer_at_ticks(handle, deadline, Repeat::Once)
                    .map_err(|_| SnapError::Rejected(IdeRestoreFault::BusMasterTimer(channel)))?;
            }
            let saved_bus = &saved.bus[i];
            let bus = &mut manager.ide.drives.channels[i];
            bus.drive_select = saved_bus.selected_drive as u8;
            for unit in UNITS {
                let j = unit as usize;
                let selected = unit == saved_bus.selected_drive;
                let transfer = if selected {
                    pio_transfers[i].take()
                } else {
                    None
                };
                install_drive(
                    &mut bus.drives[j],
                    &saved.drives[i][j],
                    saved_bus.control,
                    selected && irq_levels[i],
                    transfer,
                );
                if let Some(dma) = dma_transfers[i].filter(|dma| dma.unit == unit) {
                    dma.install(&mut bus.drives[j]);
                }
            }

            let saved_dma = &saved.dma[i];
            let dma = &mut manager.ide.bus_master.bmdma[i];
            dma.cmd_ssbm = saved_dma.command & 1 != 0;
            dma.cmd_rwcon = saved_dma.command & 8 != 0;
            dma.status = saved_dma.status();
            dma.dtpr = saved_dma.descriptor_table_address().get() as u32;
            dma.prd_current = dma.dtpr;
            dma.buffer_top = 0;
            dma.buffer_idx = 0;
            dma.data_ready = dma_transfers[i].is_some();
        }
        manager.ide.drives.qemu_mode = true;
        manager.commit_qemu_ide_bar(&mut self.devices, base, saved.config());
        Ok(())
    }
}

fn bar4(config: &[u8; 256]) -> Result<Option<IoPort>, IdeRestoreFault> {
    let bar = u32::from_le_bytes([config[0x20], config[0x21], config[0x22], config[0x23]]);
    if bar & 0xF != 1 {
        return Err(IdeRestoreFault::BarEncoding(bar));
    }
    Ok(BxPciIde::qemu_bmdma_base(config))
}

fn validate_drive(disk: &AtaDrive, saved: &IdeDriveState, uses_dma: bool) -> bool {
    let task = &saved.task;
    let multiple = saved.multiple_sectors;
    if saved.chs.is_some()
        || saved.reset_reverts.is_some()
        || saved.tray.is_some()
        || saved.media_events.is_some()
        || task.media_changed != 0
        || task.lba48 > 1
        || multiple < 0
        || multiple as usize > MAX_MULTIPLE_SECTORS
        || (multiple != 0 && !(multiple as u32).is_power_of_two())
        || task.sector_count > 65_536
        || (!uses_dma && task.status & AtaStatus::BSY.bits() != 0)
        || (!uses_dma && (task.status & AtaStatus::DRQ.bits() != 0) != saved.pio.is_some())
    {
        return false;
    }
    match disk.device_type {
        DeviceType::None => saved.identify_data().is_none() && saved.pio.is_none(),
        DeviceType::Disk => disk.geometry.total_sectors != 0,
        DeviceType::Cdrom => false,
    }
}

fn prepare_dma(
    retry: IdeRecovery,
    disk: &AtaDrive,
    saved: &IdeDriveState,
    selected: IdeUnit,
) -> Option<DmaContinuation> {
    // QEMU retries the original disk DMA request from the PRD table base.
    let command = match (retry.disk_dma_direction()?, saved.task.lba48 != 0) {
        (DiskDmaDirection::Read, false) => AtaDmaCommand::Read,
        (DiskDmaDirection::Read, true) => AtaDmaCommand::ReadExt,
        (DiskDmaDirection::Write, false) => AtaDmaCommand::Write,
        (DiskDmaDirection::Write, true) => AtaDmaCommand::WriteExt,
    };
    let first = Lba::new(u64::try_from(retry.sector).ok()?);
    let count = SectorCount::new(u64::from(retry.sector_count));
    let capacity = SectorCount::new(disk.geometry.total_sectors);
    if retry.unit != selected
        || disk.device_type != DeviceType::Disk
        || saved.task.select & 0x40 == 0
        || !AtaStatus::from_bits_retain(saved.task.status)
            .intersects(AtaStatus::BSY | AtaStatus::DRQ)
        || saved
            .pio
            .as_ref()
            .is_some_and(|pio| pio.remaining().bytes() != 0)
        || !command.covers(first, count, capacity)
    {
        return None;
    }
    Some(DmaContinuation {
        unit: retry.unit,
        command,
        first,
        count,
    })
}

impl DmaContinuation {
    fn install(self, drive: &mut AtaDrive) {
        self.command.set_task_range(drive, self.first, self.count);
        let task = &mut drive.controller;
        task.status = AtaStatus::DRDY | AtaStatus::DSC | AtaStatus::DRQ;
        task.current_command = self.command as u8;
    }
}

fn prepare_transfer(
    disk: &AtaDrive,
    saved: &IdeDriveState,
    selected: bool,
) -> Option<PioContinuation> {
    let pio = saved.pio.as_ref()?;
    let task = &saved.task;
    let offset = usize::try_from(pio.buffer_offset().bytes()).ok()?;
    let end = offset.checked_add(usize::try_from(pio.remaining().bytes()).ok()?)?;
    if !selected
        || pio.elementary_transfer_size != 0
        || pio.packet_transfer_size != 0
        || offset >= end
        || offset % 2 != 0
    {
        return None;
    }
    if pio.callback == IdeTransferEnd::Stop && end == SECTOR_SIZE {
        // IDENTIFY and other one-sector replies end by dropping DRQ. The
        // response is carried in the stream and never uses a disk address.
        return Some(PioContinuation {
            offset,
            end,
            command: ATA_CMD_IDENTIFY,
            next_sector: None,
            buffer: [0; CONTROLLER_BUFFER_SIZE],
        });
    }
    let scheduled = usize::try_from(pio.requested_sectors).ok()?;
    let batch = end / SECTOR_SIZE;
    if task.select & 0x40 == 0
        || !(1..=MAX_MULTIPLE_SECTORS).contains(&scheduled)
        || (scheduled > 1 && scheduled != saved.multiple_sectors as usize)
        || end % SECTOR_SIZE != 0
        || batch > scheduled
        || (task.lba48 == 0 && task.sector_count > 256)
    {
        return None;
    }
    let low = u32::from_le_bytes([task.sector, task.cylinder_low, task.cylinder_high, 0]);
    let high = if task.lba48 != 0 {
        u32::from_le_bytes([
            task.high_sector,
            task.high_cylinder_low,
            task.high_cylinder_high,
            0,
        ])
    } else {
        u32::from(task.select & 0xF)
    };
    let lba = u64::from(low) | (u64::from(high) << 24);
    let remaining = u64::from(task.sector_count);
    if lba + remaining > disk.geometry.total_sectors {
        return None;
    }
    let multiple = scheduled > 1;
    let extended = task.lba48 != 0;
    let command = match pio.callback {
        IdeTransferEnd::SectorRead => {
            // QEMU advances the task file as soon as a read fills the buffer.
            if lba < batch as u64 || (batch < scheduled && remaining != 0) {
                return None;
            }
            match (multiple, extended) {
                (false, false) => ATA_CMD_READ_SECTORS,
                (false, true) => ATA_CMD_READ_SECTORS_EXT,
                (true, false) => ATA_CMD_READ_MULTIPLE,
                (true, true) => 0x29, // READ MULTIPLE EXT
            }
        }
        IdeTransferEnd::SectorWrite => {
            // QEMU advances the task file only after committing the buffer.
            let address_limit = if extended { 1 << 48 } else { 1 << 28 };
            if batch as u64 != remaining.min(scheduled as u64) || lba + remaining > address_limit {
                return None;
            }
            match (multiple, extended) {
                (false, false) => ATA_CMD_WRITE_SECTORS,
                (false, true) => ATA_CMD_WRITE_SECTORS_EXT,
                (true, false) => ATA_CMD_WRITE_MULTIPLE,
                (true, true) => 0x39, // WRITE MULTIPLE EXT
            }
        }
        _ => return None,
    };
    Some(PioContinuation {
        offset,
        end,
        command,
        next_sector: Some(lba as i64),
        buffer: [0; CONTROLLER_BUFFER_SIZE],
    })
}

fn install_drive(
    disk: &mut AtaDrive,
    saved: &IdeDriveState,
    control: u8,
    irq: bool,
    transfer: Option<PioContinuation>,
) {
    let task = &saved.task;
    let ata = &mut disk.controller;
    ata.status = AtaStatus::from_bits_retain(task.status);
    ata.error = AtaError::from_bits_retain(task.error);
    ata.features = task.feature;
    ata.sector_count = task.sector_count as u8;
    ata.sector_no = task.sector;
    ata.cylinder_no = u16::from_le_bytes([task.cylinder_low, task.cylinder_high]);
    ata.head_no = task.select & 0xF;
    ata.lba_mode = task.select & 0x40 != 0;
    ata.control = control;
    ata.interrupt_pending = irq;
    ata.multiple_sectors = saved.multiple_sectors as u8;
    ata.num_sectors = task.sector_count;
    ata.lba48 = task.lba48 != 0;
    ata.reset_in_progress = false;
    ata.hob = AtaHob {
        feature: task.high_feature,
        nsector: task.high_sector_count,
        sector: task.high_sector,
        lcyl: task.high_cylinder_low,
        hcyl: task.high_cylinder_high,
    };
    ata.packet_dma = false;
    ata.drq_index = 0;
    ata.index_pulse_count = 0;
    if let Some(transfer) = transfer {
        ata.buffer[..transfer.end].copy_from_slice(&transfer.buffer[..transfer.end]);
        ata.buffer_index = transfer.offset;
        ata.buffer_size = transfer.end;
        ata.current_command = transfer.command;
        if let Some(next_sector) = transfer.next_sector {
            disk.next_lsector = next_sector;
        }
    } else {
        ata.buffer_index = 0;
        ata.buffer_size = 0;
        ata.current_command = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::super::{IdePioState, IdeTaskFile};
    use super::*;
    use crate::iodev::harddrv::DriveGeometry;

    #[test]
    fn rejects_a_buffered_lba28_write_that_would_wrap() {
        let disk = AtaDrive::create_disk(DriveGeometry::from_chs(1 << 20, 16, 63));
        let mut saved = IdeDriveState {
            task: IdeTaskFile {
                feature: 0,
                error: 0,
                sector_count: 2,
                sector: 0xFF,
                cylinder_low: 0xFF,
                cylinder_high: 0xFF,
                high_feature: 0,
                high_sector: 0,
                high_sector_count: 0,
                high_cylinder_low: 0,
                high_cylinder_high: 0,
                select: 0xEF,
                status: AtaStatus::DRQ.bits(),
                lba48: 0,
                sense_key: 0,
                additional_sense: 0,
                media_changed: 0,
            },
            pio: Some(IdePioState {
                buffer: StreamOffset::new(0),
                offset: 2,
                remaining: (2 * SECTOR_SIZE - 2) as u32,
                requested_sectors: 2,
                callback: IdeTransferEnd::SectorWrite,
                elementary_transfer_size: 0,
                packet_transfer_size: 0,
            }),
            multiple_sectors: 2,
            identify_flag: 0,
            identify: None,
            chs: None,
            reset_reverts: None,
            tray: None,
            media_events: None,
        };
        assert!(prepare_transfer(&disk, &saved, true).is_none());
        saved.task.sector = 0xFE;
        assert!(prepare_transfer(&disk, &saved, true).is_some());
    }
}
