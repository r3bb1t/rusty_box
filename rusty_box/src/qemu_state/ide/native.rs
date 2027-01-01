//! Activate buffered disk transfers on the ATA and PIIX bus-master models.

use rusty_box_bximage::disk::{Lba, SectorCount};
use rusty_box_core::snap::{SnapError, StreamOffset, StreamResult};
use rusty_box_devices::api::IrqLine;

use super::{
    ConventionalPciState, DMA_COMPAT_RETRY_BITS, DiskDmaDirection, IdeBusState, IdeChannel,
    IdeDmaState, IdeDriveState, IdeMediaEvents, IdeRecovery, IdeRetryRange, IdeTaskFile,
    IdeTransferEnd, IdeTrayState, IdeUnit, PiixIdeState,
};
use crate::cpu::Instrumentation;
use crate::emulator::Emulator;
use crate::iodev::IoPort;
use crate::iodev::harddrv::{
    ATA_CMD_IDENTIFY, ATA_CMD_PACKET, ATA_CMD_READ_MULTIPLE, ATA_CMD_READ_SECTORS,
    ATA_CMD_READ_SECTORS_EXT, ATA_CMD_WRITE_MULTIPLE, ATA_CMD_WRITE_SECTORS,
    ATA_CMD_WRITE_SECTORS_EXT, AtaDrive, AtaError, AtaHob, AtaStatus, CONTROLLER_BUFFER_SIZE,
    DeviceType, MAX_MULTIPLE_SECTORS, PACKET_SIZE, QemuOpticalState, SECTOR_SIZE,
};
use crate::iodev::pci_ide::BxPciIde;
use crate::iodev::qemu_atapi::{AtapiBlockLayout, AtapiPhase, AtapiReadCommand, QemuAtapiReply};
use crate::iodev::qemu_dma::AtaDmaCommand;
use crate::pc_system::Repeat;
use crate::qemu_state::PicState;

const CHANNELS: [IdeChannel; 2] = [IdeChannel::Primary, IdeChannel::Secondary];
const UNITS: [IdeUnit; 2] = [IdeUnit::Master, IdeUnit::Slave];

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum IdeCaptureFault {
    #[error("the IDE controller is outside the QEMU PIIX profile")]
    Profile,
    #[error("the IDE controller has deferred timer work")]
    PendingTimers,
    #[error("the {0:?} IDE channel is held in software reset")]
    SoftwareReset(IdeChannel),
    #[error("the {0:?} bus-master channel has an outstanding transfer")]
    BusMaster(IdeChannel),
    #[error("the {channel:?} IDE {unit:?} drive has an outstanding transfer")]
    Transfer { channel: IdeChannel, unit: IdeUnit },
}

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
    #[error("{channel:?} IDE {unit:?} optical state cannot be activated: {fault}")]
    Atapi {
        channel: IdeChannel,
        unit: IdeUnit,
        fault: AtapiRestoreFault,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum AtapiRestoreFault {
    #[error("configure a CD-ROM at this socket")]
    MissingDrive,
    #[error("configure a hard disk at this socket as indicated by its IDENTIFY response")]
    DiskInOpticalSocket,
    #[error("ATAPI packet input has incompatible registers or buffer bounds")]
    Packet,
    #[error("ATAPI data reply has incompatible registers or buffer bounds")]
    Reply,
    #[error(
        "the stream carries another ATAPI burst of {remaining:?} without its optical read cursor"
    )]
    MissingReadCursor {
        remaining: rusty_box_core::snap::ByteCount,
    },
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

enum PendingAtapiDma {
    Read {
        command: AtapiReadCommand,
        first_block: u32,
        blocks: i32,
        layout: AtapiBlockLayout,
    },
    Reply {
        buffer: [u8; CONTROLLER_BUFFER_SIZE],
    },
}

struct AtapiDmaContinuation {
    unit: IdeUnit,
    bytes: i32,
    transfer: PendingAtapiDma,
}

impl<T: Instrumentation> Emulator<T> {
    /// Capture the idle task files, optical state and bus-master registers.
    /// Keep the original hard-disk IDENTIFY responses from the source VM.
    pub fn capture_qemu_idle_ide(
        &self,
        source: &PiixIdeState,
    ) -> Result<PiixIdeState, IdeCaptureFault> {
        let controller = &self.device_manager.ide;
        let drives = &controller.drives;
        let pci = &controller.bus_master;
        if !drives.qemu_mode() || !pci.qemu_mode() {
            return Err(IdeCaptureFault::Profile);
        }
        if self.pc_system.has_fired_timers()
            || drives
                .pending_seek_arm_usec
                .iter()
                .flatten()
                .any(Option::is_some)
            || pci.pending_timer_arm.iter().any(Option::is_some)
            || drives
                .seek_timer_handles
                .iter()
                .flatten()
                .copied()
                .flatten()
                .chain(pci.bmdma.iter().filter_map(|channel| channel.timer_index))
                .any(|index| self.pc_system.is_timer_active(index))
        {
            return Err(IdeCaptureFault::PendingTimers);
        }
        for channel in CHANNELS {
            let i = channel as usize;
            let bus = &drives.channels[i];
            let engine = &pci.bmdma[i];
            if bus.selected_drive().controller.control & 4 != 0 {
                return Err(IdeCaptureFault::SoftwareReset(channel));
            }
            if engine.status & 1 != 0 || engine.data_ready {
                return Err(IdeCaptureFault::BusMaster(channel));
            }
            let selected = IdeUnit::from_retry(bus.drive_select);
            for unit in UNITS {
                let ata = &bus.drives[unit as usize].controller;
                if ata.status.intersects(AtaStatus::DRQ | AtaStatus::BSY)
                    || (unit == selected && bus.qemu_atapi_reply.is_some())
                {
                    return Err(IdeCaptureFault::Transfer { channel, unit });
                }
            }
        }

        let pci_state = ConventionalPciState {
            config: pci.pci_conf,
            interrupts: [false; 4],
        };
        let bus = core::array::from_fn(|i| IdeBusState {
            control: drives.channels[i].selected_drive().controller.control,
            selected_drive: IdeUnit::from_retry(drives.channels[i].drive_select),
            error: None,
        });
        let dma = core::array::from_fn(|i| {
            let channel = &pci.bmdma[i];
            IdeDmaState {
                command: u8::from(channel.cmd_ssbm) | (u8::from(channel.cmd_rwcon) << 3),
                descriptor_table: channel.dtpr,
                compatibility_status: channel.status & !DMA_COMPAT_RETRY_BITS,
                status_override: (channel.status & DMA_COMPAT_RETRY_BITS != 0)
                    .then_some(channel.status),
                compatibility_retry: IdeRetryRange {
                    sector: 0,
                    sector_count: 0,
                    unit: u8::MAX,
                },
                current: None,
            }
        });
        let drives = core::array::from_fn(|i| {
            core::array::from_fn(|j| {
                capture_idle_drive(
                    &drives.channels[i].drives[j],
                    bus[i].selected_drive,
                    &source.drives[i][j],
                )
            })
        });
        Ok(PiixIdeState {
            pci: pci_state,
            bus,
            dma,
            drives,
        })
    }

    /// Activate the saved PIIX IDE task files, bus-master channels, and ATA
    /// disk transfers on this interpreter machine. Attach the
    /// checkpoint's disk generations before calling. The interrupt fabric
    /// must already hold the ATA input levels in `slave_pic`.
    ///
    /// Supports buffered ATA replies, LBA disk PIO and DMA, ATAPI packet
    /// input, final ATAPI PIO bursts, and optical DMA waiting for bus-master
    /// start. Configure the original optical drives and media before restore.
    /// Read saved buffers from the same stream origin used for IDE decode.
    /// An error leaves the existing controller and BAR4 mapping intact.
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
            .channels
            .iter()
            .any(|channel| channel.qemu_atapi_reply.is_some())
            || drives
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
        let mut atapi_replies = [None, None];
        let mut dma_transfers = [None, None];
        let mut optical_dma = [None, None];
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
                let disk = &drives.channels[i].drives[unit];
                let drive = &saved.drives[i][unit];
                let fault = || SnapError::Rejected(IdeRestoreFault::Recovery { channel, request });
                if request.is_atapi_dma() {
                    if dma.status() & 1 != 0 || request.unit != bus.selected_drive {
                        return Err(fault());
                    }
                    optical_dma[i] = Some(
                        prepare_atapi_dma(disk, drive, request.unit, &mut read_buffer)?
                            .ok_or_else(fault)?,
                    );
                } else {
                    dma_transfers[i] = Some(
                        prepare_dma(request, disk, drive, bus.selected_drive).ok_or_else(fault)?,
                    );
                }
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
                let atapi_fault = |fault| {
                    SnapError::Rejected(IdeRestoreFault::Atapi {
                        channel,
                        unit,
                        fault,
                    })
                };
                if disk.device_type != DeviceType::Cdrom && has_optical_state(drive) {
                    return Err(atapi_fault(AtapiRestoreFault::MissingDrive));
                }
                if disk.device_type == DeviceType::Cdrom
                    && drive
                        .identify_data()
                        .is_some_and(|bytes| !is_atapi_identify(bytes))
                {
                    return Err(atapi_fault(AtapiRestoreFault::DiskInOpticalSocket));
                }
                let uses_dma = dma_transfers[i].is_some_and(|transfer| transfer.unit == unit)
                    || optical_dma[i]
                        .as_ref()
                        .is_some_and(|transfer| transfer.unit == unit);
                validate_drive(disk, drive, uses_dma)
                    .then_some(())
                    .ok_or(SnapError::Rejected(IdeRestoreFault::Drive {
                        channel,
                        unit,
                    }))?;
                if let Some(pio) = drive.pio.as_ref().filter(|_| !uses_dma) {
                    let selected = bus.selected_drive == unit;
                    if pio.callback == IdeTransferEnd::AtapiReply {
                        let mut reply =
                            prepare_atapi_reply(drive, pio, selected).map_err(atapi_fault)?;
                        let position = StreamOffset::new(
                            pio.buffer_position().bytes() + pio.buffer_offset().bytes(),
                        );
                        read_buffer(position, reply.buffer())?;
                        atapi_replies[i] = Some(reply);
                        continue;
                    }
                    let mut transfer = if pio.callback == IdeTransferEnd::AtapiCommand {
                        prepare_atapi_packet(drive, pio, selected)
                            .ok_or_else(|| atapi_fault(AtapiRestoreFault::Packet))?
                    } else {
                        prepare_transfer(disk, drive, bus.selected_drive == unit).ok_or(
                            SnapError::Rejected(IdeRestoreFault::Transfer { channel, unit }),
                        )?
                    };
                    let saved_bytes = match pio.callback {
                        IdeTransferEnd::SectorWrite | IdeTransferEnd::AtapiCommand => {
                            transfer.offset
                        }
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
            bus.qemu_atapi_reply = atapi_replies[i].take();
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
                if let Some(dma) = optical_dma[i].take_if(|transfer| transfer.unit == unit) {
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
            dma.data_ready = dma_transfers[i].is_some()
                || saved
                    .effective_recovery(channel)
                    .is_some_and(IdeRecovery::is_atapi_dma);
        }
        manager.ide.drives.qemu_mode = true;
        manager.commit_qemu_ide_bar(&mut self.devices, base, saved.config());
        Ok(())
    }
}

fn capture_idle_drive(disk: &AtaDrive, selected: IdeUnit, source: &IdeDriveState) -> IdeDriveState {
    let task = &disk.controller;
    let [cylinder_low, cylinder_high] = task.cylinder_no.to_le_bytes();
    let identify = match disk.device_type {
        DeviceType::Disk => source.identify_data().copied(),
        DeviceType::Cdrom if disk.identify_set => Some(core::array::from_fn(|index| {
            disk.id_drive[index / 2].to_le_bytes()[index % 2]
        })),
        DeviceType::None | DeviceType::Cdrom => None,
    };
    let optical = disk.device_type == DeviceType::Cdrom;
    let tray = optical
        .then_some(IdeTrayState {
            open: disk.qemu_optical.tray_open,
            locked: disk.cdrom.locked,
        })
        .filter(|tray| tray.open || tray.locked);
    let media_events = optical
        .then_some(IdeMediaEvents {
            new_media: disk.qemu_optical.new_media,
            eject_request: disk.qemu_optical.eject_requested,
        })
        .filter(|events| events.new_media || events.eject_request);
    IdeDriveState {
        multiple_sectors: i32::from(task.multiple_sectors),
        identify_flag: i32::from(identify.is_some()),
        identify,
        task: IdeTaskFile {
            feature: task.features,
            error: task.error.bits(),
            sector_count: u32::from(task.sector_count),
            sector: task.sector_no,
            cylinder_low,
            cylinder_high,
            high_feature: task.hob.feature,
            high_sector: task.hob.sector,
            high_sector_count: task.hob.nsector,
            high_cylinder_low: task.hob.lcyl,
            high_cylinder_high: task.hob.hcyl,
            select: 0xA0 | (u8::from(task.lba_mode) << 6) | ((selected as u8) << 4) | task.head_no,
            status: task.status.bits(),
            lba48: u8::from(task.lba48),
            sense_key: disk.sense.sense_key,
            additional_sense: disk.sense.asc,
            media_changed: match disk.status_changed {
                1 => 1,
                -1 => 2,
                _ => 0,
            },
        },
        pio: None,
        chs: None,
        reset_reverts: None,
        tray,
        media_events,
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
    let optical = disk.device_type == DeviceType::Cdrom;
    if saved.chs.is_some()
        || saved.reset_reverts.is_some()
        || task.media_changed > if optical { 2 } else { 0 }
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
        DeviceType::Cdrom => true,
    }
}

fn has_optical_state(saved: &IdeDriveState) -> bool {
    saved.tray.is_some()
        || saved.media_events.is_some()
        || saved.task.media_changed != 0
        || saved.pio.as_ref().is_some_and(|pio| {
            matches!(
                pio.callback,
                IdeTransferEnd::AtapiCommand | IdeTransferEnd::AtapiReply
            )
        })
        || saved.identify_data().is_some_and(is_atapi_identify)
}

fn is_atapi_identify(bytes: &[u8; SECTOR_SIZE]) -> bool {
    bytes[1] & 0x9F == 0x85
}

fn prepare_atapi_packet(
    drive: &IdeDriveState,
    pio: &super::IdePioState,
    selected: bool,
) -> Option<PioContinuation> {
    let offset = usize::try_from(pio.buffer_offset().bytes()).ok()?;
    if !selected
        || !AtapiPhase::Packet.matches(drive.task.sector_count as u8)
        || drive.task.feature & 2 != 0
        || offset >= PACKET_SIZE
        || !offset.is_multiple_of(2)
        || pio.remaining().bytes() != (PACKET_SIZE - offset) as u64
    {
        return None;
    }
    Some(PioContinuation {
        offset,
        end: PACKET_SIZE,
        command: ATA_CMD_PACKET,
        next_sector: None,
        buffer: [0; CONTROLLER_BUFFER_SIZE],
    })
}

fn prepare_atapi_dma<E>(
    disk: &AtaDrive,
    saved: &IdeDriveState,
    unit: IdeUnit,
    read_buffer: &mut impl FnMut(StreamOffset, &mut [u8]) -> StreamResult<E>,
) -> StreamResult<E, Option<AtapiDmaContinuation>> {
    let Some(pio) = &saved.pio else {
        return Ok(None);
    };
    let status = AtaStatus::from_bits_retain(saved.task.status);
    if disk.device_type != DeviceType::Cdrom
        || saved.task.feature & 3 != 1
        || !status.contains(AtaStatus::DRQ)
        || !AtapiPhase::Packet.matches(saved.task.sector_count as u8)
        || pio.callback != IdeTransferEnd::AtapiCommand
        || pio.buffer_offset().bytes() != PACKET_SIZE as u64
        || pio.remaining().bytes() != 0
        || pio.packet_transfer_size < 0
    {
        return Ok(None);
    }
    let bytes = pio.packet_transfer_size;
    let transfer = if status.contains(AtaStatus::BSY) {
        // Before BM START the buffer still holds the packet for a disc read.
        let mut cdb = [0; PACKET_SIZE];
        read_buffer(pio.buffer_position(), &mut cdb)?;
        let first_block = u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]);
        let Some(command) = AtapiReadCommand::from_opcode(cdb[0]) else {
            return Ok(None);
        };
        let (blocks, layout) = match command {
            AtapiReadCommand::Read10 => (
                u32::from(u16::from_be_bytes([cdb[7], cdb[8]])),
                AtapiBlockLayout::UserData,
            ),
            AtapiReadCommand::Read12 => (
                u32::from_be_bytes([cdb[6], cdb[7], cdb[8], cdb[9]]),
                AtapiBlockLayout::UserData,
            ),
            AtapiReadCommand::ReadCd => {
                let layout = match cdb[9] & 0xF8 {
                    0x10 => AtapiBlockLayout::UserData,
                    0xF8 => AtapiBlockLayout::Raw,
                    _ => return Ok(None),
                };
                (u32::from_be_bytes([0, cdb[6], cdb[7], cdb[8]]), layout)
            }
        };
        if blocks == 0
            || saved.tray.as_ref().is_some_and(|tray| tray.open)
            || !disk.has_optical_medium()
            || u64::from(first_block) + u64::from(blocks) > u64::from(disk.cdrom.max_lba) + 1
            || u64::from(blocks) * layout as u64 != bytes as u64
        {
            return Ok(None);
        }
        PendingAtapiDma::Read {
            command,
            first_block,
            blocks: blocks as i32,
            layout,
        }
    } else {
        // QEMU has already replaced the packet with its complete reply.
        let mut buffer = [0; CONTROLLER_BUFFER_SIZE];
        let Some(reply) = buffer.get_mut(..bytes as usize) else {
            return Ok(None);
        };
        if pio.elementary_transfer_size != 0 {
            return Ok(None);
        }
        if !reply.is_empty() {
            read_buffer(pio.buffer_position(), reply)?;
        }
        PendingAtapiDma::Reply { buffer }
    };
    Ok(Some(AtapiDmaContinuation {
        unit,
        bytes,
        transfer,
    }))
}

impl AtapiDmaContinuation {
    fn install(self, drive: &mut AtaDrive) {
        let task = &mut drive.controller;
        task.current_command = ATA_CMD_PACKET;
        task.packet_dma = true;
        drive.atapi.total_bytes_remaining = self.bytes;
        match self.transfer {
            PendingAtapiDma::Read {
                command,
                first_block,
                blocks,
                layout,
            } => {
                drive.atapi.command = command as u8;
                drive.cdrom.next_lba = first_block;
                drive.cdrom.remaining_blocks = blocks;
                task.buffer_size = layout as usize;
            }
            PendingAtapiDma::Reply { buffer } => {
                drive.atapi.command = 0;
                task.buffer = buffer;
                task.buffer_size = self.bytes as usize;
            }
        }
        task.buffer_index = task.buffer_size;
    }
}

fn prepare_atapi_reply(
    drive: &IdeDriveState,
    pio: &super::IdePioState,
    selected: bool,
) -> Result<QemuAtapiReply, AtapiRestoreFault> {
    let cylinder = u16::from_le_bytes([drive.task.cylinder_low, drive.task.cylinder_high]);
    let remaining =
        usize::try_from(pio.remaining().bytes()).map_err(|_| AtapiRestoreFault::Reply)?;
    if !selected
        || !AtapiPhase::DataIn.matches(drive.task.sector_count as u8)
        || drive.task.feature & 1 != 0
        || pio.elementary_transfer_size != 0
        || pio.packet_transfer_size < 0
        || remaining > usize::from(cylinder)
    {
        return Err(AtapiRestoreFault::Reply);
    }
    if pio.packet_transfer_size != 0 {
        return Err(AtapiRestoreFault::MissingReadCursor {
            remaining: rusty_box_core::snap::ByteCount::new(pio.packet_transfer_size as u64),
        });
    }
    QemuAtapiReply::new(remaining).ok_or(AtapiRestoreFault::Reply)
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
    if disk.device_type == DeviceType::Cdrom {
        install_optical_state(disk, saved);
    }
    let ata = &mut disk.controller;
    if let Some(transfer) = transfer {
        ata.buffer[..transfer.end].copy_from_slice(&transfer.buffer[..transfer.end]);
        ata.buffer_index = transfer.offset;
        ata.buffer_size = transfer.end;
        ata.current_command = transfer.command;
        ata.packet_dma = transfer.command == ATA_CMD_PACKET && task.feature & 1 != 0;
        if let Some(next_sector) = transfer.next_sector {
            disk.next_lsector = next_sector;
        }
    } else {
        ata.buffer_index = 0;
        ata.buffer_size = 0;
        ata.current_command = 0;
    }
}

fn install_optical_state(disk: &mut AtaDrive, saved: &IdeDriveState) {
    disk.atapi = Default::default();
    disk.sense = crate::iodev::harddrv::SenseInfo {
        sense_key: saved.task.sense_key,
        asc: saved.task.additional_sense,
        ..Default::default()
    };
    disk.status_changed = match saved.task.media_changed {
        1 => 1,
        2 => -1,
        _ => 0,
    };
    disk.qemu_optical = QemuOpticalState {
        tray_open: saved.tray.as_ref().is_some_and(|tray| tray.open),
        new_media: saved
            .media_events
            .as_ref()
            .is_some_and(|event| event.new_media),
        eject_requested: saved
            .media_events
            .as_ref()
            .is_some_and(|event| event.eject_request),
    };
    disk.cdrom.locked = saved.tray.as_ref().is_some_and(|tray| tray.locked);
    disk.cdrom.ready = disk.has_optical_medium() && !disk.qemu_optical.tray_open;
    disk.identify_set = saved.identify_data().is_some();
    if let Some(identify) = saved.identify_data() {
        for (word, bytes) in disk.id_drive.iter_mut().zip(identify.chunks_exact(2)) {
            *word = u16::from_le_bytes([bytes[0], bytes[1]]);
        }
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
