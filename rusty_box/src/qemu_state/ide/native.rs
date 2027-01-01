//! Activate buffered disk transfers on the ATA and PIIX bus-master models.

use rusty_box_bximage::disk::{Lba, SectorCount};
use rusty_box_core::snap::{SnapError, StreamOffset, StreamResult};
use rusty_box_devices::api::IrqLine;

use super::{
    ConventionalPciState, DMA_COMPAT_RETRY_BITS, DiskDmaDirection, IdeBusError, IdeBusState,
    IdeChannel, IdeDmaProgress, IdeDmaState, IdeDriveState, IdeMediaEvents, IdePioSource,
    IdePioState, IdeRecovery, IdeRetryRange, IdeTaskFile, IdeTransferEnd, IdeTrayState, IdeUnit,
    PiixIdeState,
};
use crate::cpu::Instrumentation;
use crate::emulator::Emulator;
use crate::iodev::IoPort;
use crate::iodev::harddrv::{
    ATA_CMD_IDENTIFY, ATA_CMD_IDENTIFY_PACKET, ATA_CMD_PACKET, ATA_CMD_READ_MULTIPLE,
    ATA_CMD_READ_SECTORS, ATA_CMD_READ_SECTORS_EXT, ATA_CMD_WRITE_MULTIPLE, ATA_CMD_WRITE_SECTORS,
    ATA_CMD_WRITE_SECTORS_EXT, ATAPI_MECHANISM_STATUS_REPLY, AtaDrive, AtaError, AtaHob, AtaStatus,
    CONTROLLER_BUFFER_SIZE, DeviceType, MAX_MULTIPLE_SECTORS, PACKET_SIZE, QemuOpticalState,
    SECTOR_SIZE, SenseKey, atapi_capacity_reply,
};
use crate::iodev::pci_ide::{BmDmaChannel, BxPciIde};
use crate::iodev::qemu_atapi::{AtapiBlockLayout, AtapiPhase, AtapiReadCommand, QemuAtapiReply};
use crate::iodev::qemu_dma::AtaDmaCommand;
use crate::pc_system::Repeat;
use crate::qemu_state::PicState;

const CHANNELS: [IdeChannel; 2] = [IdeChannel::Primary, IdeChannel::Secondary];
const UNITS: [IdeUnit; 2] = [IdeUnit::Master, IdeUnit::Slave];
const ATAPI_READ_CAPACITY: u8 = 0x25;
const ATAPI_MECHANISM_STATUS: u8 = 0xBD;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureTransfers {
    Idle,
    #[cfg(feature = "alloc")]
    Pending,
}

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
    #[error("IDE BAR4 at {0:#06x} extends beyond I/O space")]
    BarPortRange(IoPort),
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
    Replay(AtapiMetadataReply),
}

struct AtapiDmaContinuation {
    unit: IdeUnit,
    bytes: i32,
    transfer: PendingAtapiDma,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AtapiDmaRecovery {
    Normal,
    ResavedMetadata,
}

/// A metadata reply that QEMU can reproduce without consuming any device state.
#[derive(Clone, Copy)]
enum AtapiMetadataReply {
    Capacity { last_block: u32 },
    MechanismStatus,
}

impl AtapiMetadataReply {
    fn new(command: u8, disk: &AtaDrive, saved: &IdeDriveState) -> Option<Self> {
        let medium_present =
            disk.has_optical_medium() && !saved.tray.as_ref().is_some_and(|tray| tray.open);
        if saved.task.sense_key == SenseKey::UnitAttention as u8
            || (medium_present && saved.task.media_changed != 0)
        {
            return None;
        }
        match command {
            ATAPI_READ_CAPACITY if medium_present => Some(Self::Capacity {
                last_block: disk.cdrom.max_lba,
            }),
            ATAPI_MECHANISM_STATUS => Some(Self::MechanismStatus),
            _ => None,
        }
    }

    fn equivalent(disk: &AtaDrive, saved: &IdeDriveState, bytes: &[u8]) -> Option<Self> {
        // A QEMU-origin buffered reply has no CDB. A metadata query that
        // produces the entire saved reply can replay those same bytes without
        // consuming any of the restored drive state.
        [ATAPI_READ_CAPACITY, ATAPI_MECHANISM_STATUS]
            .into_iter()
            .filter_map(|command| Self::new(command, disk, saved))
            .find(|reply| reply.bytes() == bytes)
    }

    fn opcode(self) -> u8 {
        match self {
            Self::Capacity { .. } => ATAPI_READ_CAPACITY,
            Self::MechanismStatus => ATAPI_MECHANISM_STATUS,
        }
    }

    fn packet(self, length: i32) -> Option<[u8; PACKET_SIZE]> {
        let mut packet = [0; PACKET_SIZE];
        packet[0] = self.opcode();
        match self {
            Self::Capacity { .. } if length == 8 => {}
            Self::MechanismStatus if (0..=8).contains(&length) => packet[9] = length as u8,
            _ => return None,
        }
        Some(packet)
    }

    fn bytes(self) -> [u8; 8] {
        match self {
            Self::Capacity { last_block } => atapi_capacity_reply(last_block),
            Self::MechanismStatus => ATAPI_MECHANISM_STATUS_REPLY,
        }
    }
}

impl<T: Instrumentation> Emulator<T> {
    /// Capture the idle task files, optical state and bus-master registers.
    /// Keep the original hard-disk IDENTIFY responses from the source VM.
    pub fn capture_qemu_idle_ide(
        &self,
        source: &PiixIdeState,
    ) -> Result<PiixIdeState, IdeCaptureFault> {
        self.capture_ide(source, CaptureTransfers::Idle)
    }

    #[cfg(feature = "alloc")]
    pub(crate) fn capture_qemu_ide(
        &self,
        source: &PiixIdeState,
    ) -> Result<PiixIdeState, IdeCaptureFault> {
        self.capture_ide(source, CaptureTransfers::Pending)
    }

    fn capture_ide(
        &self,
        source: &PiixIdeState,
        transfers: CaptureTransfers,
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
                .any(|index| self.pc_system.is_timer_active(index))
        {
            return Err(IdeCaptureFault::PendingTimers);
        }
        for channel in CHANNELS {
            let i = channel as usize;
            let bus = &drives.channels[i];
            if bus.selected_drive().controller.control & 4 != 0 {
                return Err(IdeCaptureFault::SoftwareReset(channel));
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
        let captured = core::array::from_fn(|i| {
            core::array::from_fn(|j| {
                capture_task_file(
                    &drives.channels[i].drives[j],
                    bus[i].selected_drive,
                    &source.drives[i][j],
                )
            })
        });
        let mut captured = PiixIdeState {
            pci: pci_state,
            bus,
            dma,
            drives: captured,
        };
        for channel in CHANNELS {
            let i = channel as usize;
            let native_bus = &drives.channels[i];
            let selected = captured.bus[i].selected_drive;
            let engine = &pci.bmdma[i];
            let timer_armed = engine
                .timer_index
                .is_some_and(|handle| self.pc_system.is_timer_active(handle));
            let active = engine.status & 1 != 0;
            if timer_armed && (transfers == CaptureTransfers::Idle || !active || !engine.data_ready)
            {
                return Err(IdeCaptureFault::PendingTimers);
            }
            if (active || engine.data_ready)
                && (transfers == CaptureTransfers::Idle
                    || !capture_dma_wait(
                        engine,
                        native_bus.selected_drive(),
                        &mut captured.bus[i],
                        &mut captured.dma[i],
                        &mut captured.drives[i][selected as usize],
                    ))
            {
                return Err(IdeCaptureFault::BusMaster(channel));
            }
            for unit in UNITS {
                if unit == selected && engine.data_ready {
                    continue;
                }
                let j = unit as usize;
                let disk = &native_bus.drives[j];
                let task = &disk.controller;
                if !task.status.intersects(AtaStatus::DRQ | AtaStatus::BSY)
                    && !(unit == selected && native_bus.qemu_atapi_reply.is_some())
                {
                    continue;
                }
                let record = &mut captured.drives[i][j];
                if transfers == CaptureTransfers::Idle
                    || unit != selected
                    || !capture_buffered_pio(disk, native_bus.qemu_atapi_reply.as_ref(), record)
                {
                    return Err(IdeCaptureFault::Transfer { channel, unit });
                }
            }
        }
        Ok(captured)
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
                || dma.current.as_ref().is_some_and(|progress| {
                    progress.next_descriptor != dma.descriptor_table
                        || progress.last_descriptor != 0
                        || progress.current_address != 0
                        || progress.bytes_remaining != 0
                })
            {
                return Err(SnapError::Rejected(IdeRestoreFault::BusMaster(channel)));
            }
            if let Some(request) = saved.effective_recovery(channel) {
                let unit = request.unit as usize;
                let disk = &drives.channels[i].drives[unit];
                let drive = &saved.drives[i][unit];
                let fault = || SnapError::Rejected(IdeRestoreFault::Recovery { channel, request });
                let optical_recovery = if request.is_atapi_dma() {
                    Some(AtapiDmaRecovery::Normal)
                } else if disk.device_type == DeviceType::Cdrom
                    && dma.status() & 1 == 0
                    && matches!(request.disk_dma_direction(), Some(DiskDmaDirection::Read))
                {
                    // QEMU's ATAPI restart leaves dma_cmd at its initial ATA
                    // read value. A second save can mislabel a pending packet.
                    Some(AtapiDmaRecovery::ResavedMetadata)
                } else {
                    None
                };
                if let Some(recovery) = optical_recovery {
                    if request.unit != bus.selected_drive {
                        return Err(fault());
                    }
                    optical_dma[i] = Some(
                        prepare_atapi_dma(disk, drive, request.unit, recovery, &mut read_buffer)?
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
            let has_optical_dma = optical_dma[i].is_some();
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
            dma.data_ready = dma_transfers[i].is_some() || has_optical_dma;
        }
        manager.ide.drives.qemu_mode = true;
        manager.commit_qemu_ide_bar(&mut self.devices, base, saved.config());
        Ok(())
    }
}

fn capture_dma_wait(
    engine: &BmDmaChannel,
    disk: &AtaDrive,
    bus: &mut IdeBusState,
    dma: &mut IdeDmaState,
    saved: &mut IdeDriveState,
) -> bool {
    let active = engine.status & 1 != 0;
    if engine.buffer_top != 0
        || engine.buffer_idx != 0
        || (active && engine.prd_current != engine.dtpr)
    {
        return false;
    }
    if !engine.data_ready {
        // START was written before the ATA command. The PRD cursor is live
        // even though the engine has not fetched an entry.
        dma.current = Some(IdeDmaProgress {
            next_descriptor: engine.prd_current,
            last_descriptor: 0,
            current_address: 0,
            bytes_remaining: 0,
        });
        return true;
    }
    let task = &disk.controller;
    if disk.device_type == DeviceType::Cdrom && task.current_command == ATA_CMD_PACKET {
        let Some(pio) =
            capture_atapi_dma_read(disk).or_else(|| capture_atapi_dma_reply(disk, saved))
        else {
            return false;
        };
        let retry = IdeRetryRange {
            sector: 0,
            sector_count: 0,
            unit: bus.selected_drive as u8,
        };
        record_dma_retry(bus, dma, 0x20, retry); // IDE_RETRY_ATAPI
        saved.pio = Some(pio);
        return true;
    }
    let Some(command) = AtaDmaCommand::from_opcode(task.current_command) else {
        return false;
    };
    let first = Lba::new(disk.current_lba());
    let count = SectorCount::new(u64::from(task.num_sectors));
    if disk.device_type != DeviceType::Disk
        || !task.lba_mode
        || task.lba48 != command.extended()
        || !task.status.intersects(AtaStatus::DRQ | AtaStatus::BSY)
        || !command.covers(first, count, SectorCount::new(disk.geometry.total_sectors))
    {
        return false;
    }
    let flags = if command.reads_disk() {
        0x28 // IDE_RETRY_DMA | IDE_RETRY_READ
    } else {
        0x08 // IDE_RETRY_DMA
    };
    let retry = IdeRetryRange {
        sector: first.index() as i64,
        sector_count: task.num_sectors,
        unit: bus.selected_drive as u8,
    };
    record_dma_retry(bus, dma, flags, retry);
    saved.task.sector_count = task.num_sectors;
    true
}

fn record_dma_retry(
    bus: &mut IdeBusState,
    dma: &mut IdeDmaState,
    flags: i32,
    retry: IdeRetryRange,
) {
    bus.error = Some(IdeBusError {
        flags,
        retry: Some(retry),
    });
    dma.compatibility_retry = retry;
    dma.compatibility_status |= flags as u8;
}

fn capture_atapi_dma_read(disk: &AtaDrive) -> Option<IdePioState> {
    let task = &disk.controller;
    let command = AtapiReadCommand::from_opcode(disk.atapi.command)?;
    let first = disk.cdrom.next_lba;
    let blocks = u32::try_from(disk.cdrom.remaining_blocks).ok()?;
    let bytes = u32::try_from(task.buffer_size).ok()?.checked_mul(blocks)?;
    if !task.packet_dma
        || task.features & 3 != 1
        || !AtapiPhase::Packet.matches(task.sector_count)
        || !task.status.contains(AtaStatus::BSY | AtaStatus::DRQ)
        || !disk.has_optical_medium()
        || disk.qemu_optical.tray_open
        || blocks == 0
        || u64::from(first) + u64::from(blocks) > u64::from(disk.cdrom.max_lba) + 1
        || i32::try_from(bytes).ok()? != disk.atapi.total_bytes_remaining
    {
        return None;
    }
    let mut packet = [0; PACKET_SIZE];
    packet[0] = command as u8;
    packet[2..6].copy_from_slice(&first.to_be_bytes());
    let user_data = AtapiBlockLayout::UserData as usize;
    let raw = AtapiBlockLayout::Raw as usize;
    match (command, task.buffer_size) {
        (AtapiReadCommand::Read10, size) if size == user_data => {
            packet[7..9].copy_from_slice(&u16::try_from(blocks).ok()?.to_be_bytes());
        }
        (AtapiReadCommand::Read12, size) if size == user_data => {
            packet[6..10].copy_from_slice(&blocks.to_be_bytes());
        }
        (AtapiReadCommand::ReadCd, size) if blocks <= 0xFF_FFFF => {
            packet[6..9].copy_from_slice(&blocks.to_be_bytes()[1..]);
            packet[9] = match size {
                size if size == user_data => 0x10,
                size if size == raw => 0xF8,
                _ => return None,
            };
        }
        _ => return None,
    }
    let mut pio = live_pio(IdeTransferEnd::AtapiCommand, PACKET_SIZE, 0, 0);
    // QEMU reinstalls this callback by restarting the read command from its CDB.
    pio.buffer = IdePioSource::OpticalPacket(packet);
    pio.packet_transfer_size = disk.atapi.total_bytes_remaining;
    Some(pio)
}

fn capture_atapi_dma_reply(disk: &AtaDrive, saved: &IdeDriveState) -> Option<IdePioState> {
    let task = &disk.controller;
    let length = disk.atapi.total_bytes_remaining;
    if !task.packet_dma
        || task.features & 3 != 1
        || !AtapiPhase::Packet.matches(task.sector_count)
        || task.status != AtaStatus::DRDY | AtaStatus::DSC | AtaStatus::DRQ
        || task.buffer_index != task.buffer_size
    {
        return None;
    }
    let bytes = task.buffer.get(..usize::try_from(length).ok()?)?;
    let reply = if disk.atapi.command == 0 {
        AtapiMetadataReply::equivalent(disk, saved, bytes)?
    } else {
        AtapiMetadataReply::new(disk.atapi.command, disk, saved)?
    };
    let packet = reply.packet(length)?;
    if reply.bytes().get(..bytes.len())? != bytes {
        return None;
    }
    // QEMU reinstalls the DMA callback by replaying the CDB. There is no
    // live data-port window: the buffer here holds the restart packet. A
    // QEMU buffered reply instead has its cursor at the end of the CDB.
    let mut pio = live_pio(IdeTransferEnd::AtapiCommand, 0, 0, 0);
    pio.buffer = IdePioSource::OpticalPacket(packet);
    pio.packet_transfer_size = length;
    Some(pio)
}

fn capture_task_file(disk: &AtaDrive, selected: IdeUnit, source: &IdeDriveState) -> IdeDriveState {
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

fn capture_buffered_pio(
    disk: &AtaDrive,
    optical_reply: Option<&QemuAtapiReply>,
    saved: &mut IdeDriveState,
) -> bool {
    let task = &disk.controller;
    if !task.status.contains(AtaStatus::DRQ) || task.status.contains(AtaStatus::BSY) {
        return false;
    }
    if let Some(reply) = optical_reply {
        let length = reply.pending_bytes().len();
        let cylinder = u16::from_le_bytes([saved.task.cylinder_low, saved.task.cylinder_high]);
        if disk.device_type != DeviceType::Cdrom
            || length == 0
            || length > usize::from(cylinder)
            || saved.task.feature & 1 != 0
            || !AtapiPhase::DataIn.matches(task.sector_count)
        {
            return false;
        }
        saved.pio = Some(live_pio(IdeTransferEnd::AtapiReply, 0, length, 0));
        return true;
    }
    if task.buffer_index >= task.buffer_size || task.buffer_size > task.buffer.len() {
        return false;
    }
    if disk.device_type == DeviceType::Cdrom
        && task.current_command == ATA_CMD_PACKET
        && AtapiPhase::DataIn.matches(task.sector_count)
    {
        return capture_native_atapi_reply(disk, saved);
    }
    let (callback, requested) = match (disk.device_type, task.current_command) {
        (DeviceType::Disk, ATA_CMD_IDENTIFY) | (DeviceType::Cdrom, ATA_CMD_IDENTIFY_PACKET) => {
            (IdeTransferEnd::Stop, 0)
        }
        (DeviceType::Cdrom, ATA_CMD_PACKET) => (IdeTransferEnd::AtapiCommand, 0),
        (DeviceType::Disk, ATA_CMD_READ_SECTORS | 0x21 | ATA_CMD_READ_SECTORS_EXT) => {
            (IdeTransferEnd::SectorRead, 1)
        }
        (DeviceType::Disk, ATA_CMD_WRITE_SECTORS | ATA_CMD_WRITE_SECTORS_EXT) => {
            (IdeTransferEnd::SectorWrite, 1)
        }
        (DeviceType::Disk, ATA_CMD_READ_MULTIPLE | 0x29) => {
            (IdeTransferEnd::SectorRead, task.multiple_sectors)
        }
        (DeviceType::Disk, ATA_CMD_WRITE_MULTIPLE | 0x39) => {
            (IdeTransferEnd::SectorWrite, task.multiple_sectors)
        }
        _ => return false,
    };
    if matches!(
        callback,
        IdeTransferEnd::SectorRead | IdeTransferEnd::SectorWrite
    ) {
        // QEMU stores the expanded nsector field, including 256 and 65536.
        saved.task.sector_count = task.num_sectors;
    }
    let pio = live_pio(
        callback,
        task.buffer_index,
        task.buffer_size - task.buffer_index,
        requested,
    );
    let packet = callback == IdeTransferEnd::AtapiCommand;
    if packet && prepare_atapi_packet(saved, &pio, true).is_none() {
        return false;
    }
    saved.pio = Some(pio);
    packet || prepare_transfer(disk, saved, true).is_some()
}

fn capture_native_atapi_reply(disk: &AtaDrive, saved: &mut IdeDriveState) -> bool {
    let task = &disk.controller;
    let Ok(unread) = usize::try_from(i64::from(disk.atapi.drq_bytes) - i64::from(task.drq_index))
    else {
        return false;
    };
    if task.packet_dma
        || task.features & 1 != 0
        || disk.atapi.total_bytes_remaining != disk.atapi.drq_bytes
        || unread == 0
        || !unread.is_multiple_of(2)
        || unread > task.buffer_size - task.buffer_index
        || unread > usize::from(task.cylinder_no)
    {
        return false;
    }
    saved.pio = Some(live_pio(
        IdeTransferEnd::AtapiReply,
        task.buffer_index,
        unread,
        0,
    ));
    true
}

fn live_pio(
    callback: IdeTransferEnd,
    offset: usize,
    remaining: usize,
    requested: u8,
) -> IdePioState {
    IdePioState {
        // The live encoder reads from this drive's buffer, whose origin is zero.
        buffer: IdePioSource::External(StreamOffset::new(0)),
        offset: offset as u32,
        remaining: remaining as u32,
        requested_sectors: i32::from(requested),
        callback,
        elementary_transfer_size: 0,
        packet_transfer_size: 0,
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
    recovery: AtapiDmaRecovery,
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
        || pio.remaining().bytes() != 0
        || pio.packet_transfer_size < 0
    {
        return Ok(None);
    }
    let bytes = pio.packet_transfer_size;
    let offset = pio.buffer_offset().bytes();
    let transfer = if offset == 0 && status == AtaStatus::DRDY | AtaStatus::DSC | AtaStatus::DRQ {
        if pio.elementary_transfer_size != 0 {
            return Ok(None);
        }
        let mut buffer = [0; PACKET_SIZE];
        read_buffer(pio.buffer_position(), &mut buffer)?;
        // After replay QEMU leaves the empty PIO window in place and the
        // command has replaced the packet with its full eight-byte reply.
        let from_buffer = AtapiMetadataReply::equivalent(disk, saved, &buffer[..8])
            .filter(|reply| reply.packet(bytes).is_some());
        let reply = match recovery {
            AtapiDmaRecovery::Normal => AtapiMetadataReply::new(buffer[0], disk, saved)
                .filter(|reply| reply.packet(bytes) == Some(buffer))
                .or(from_buffer),
            AtapiDmaRecovery::ResavedMetadata => from_buffer,
        };
        let Some(reply) = reply else {
            return Ok(None);
        };
        PendingAtapiDma::Replay(reply)
    } else if recovery == AtapiDmaRecovery::ResavedMetadata || offset != PACKET_SIZE as u64 {
        return Ok(None);
    } else if status.contains(AtaStatus::BSY) {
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
            PendingAtapiDma::Replay(reply) => {
                drive.atapi.command = reply.opcode();
                task.buffer_size = self.bytes as usize;
                task.buffer[..task.buffer_size].copy_from_slice(&reply.bytes()[..task.buffer_size]);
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
            command: if disk.device_type == DeviceType::Cdrom {
                ATA_CMD_IDENTIFY_PACKET
            } else {
                ATA_CMD_IDENTIFY
            },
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
                buffer: IdePioSource::External(StreamOffset::new(0)),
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
