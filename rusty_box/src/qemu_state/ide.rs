//! `vmstate_ide_pci`, QEMU 11.2 `hw/ide/{pci,core}.c`.

#[cfg(feature = "alloc")]
mod atapi;
mod native;
#[cfg(feature = "alloc")]
pub use atapi::{PcCdrom, PcCdromFault};
pub use native::{AtapiRestoreFault, IdeCaptureFault, IdeRestoreFault};
use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{ByteCount, SnapError, SnapRead, SnapWrite, StreamOffset, StreamResult};

use super::chipset::{ConventionalPciState, PciIdentity, write_conventional_pci};
use super::wire::Wire;
use super::{PcStateFault, PcStateResult, check_subsection, read_subsection, write_subsection};
use crate::config::BxPhyAddress;
use crate::emulator::AtaSlot;

const DMA: &[u8] = b"ide bmdma";
const DMA_CURRENT: &[u8] = b"ide bmdma_current";
const DMA_STATUS: &[u8] = b"ide bmdma/status";
const DMA_COMPAT_RETRY_BITS: u8 = 0x78;
const BUS: &[u8] = b"ide_bus";
const BUS_ERROR: &[u8] = b"ide_bus/error";
const DRIVE: &[u8] = b"ide_drive";
const DRIVE_PIO: &[u8] = b"ide_drive/pio_state";
const DRIVE_CHS: &[u8] = b"ide_drive/chs_translation";
const DRIVE_RESET: &[u8] = b"ide_drive/reset_reverts";
const DRIVE_TRAY: &[u8] = b"ide_drive/tray_state";
const DRIVE_MEDIA: &[u8] = b"ide_drive/atapi/gesn_state";

// QEMU hw/ide/core.c `ide_init_drive` allocates this exact extent, including
// the four guard bytes. VMSTATE_VARRAY_INT32 reads the length from the
// configured destination object, so the stream does not encode a length.
const PIO_BUFFER_BYTES: usize = 256 * 512 + 4;
const PIO_CHUNK_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdeFault {
    SelectedDrive(u8),
    PioPositionUnavailable,
    PioPositionOverflow(StreamOffset),
    PioWindow { offset: i32, remaining: i32 },
    PioCallback(u8),
}

fn reject<E>(fault: IdeFault) -> SnapError<PcStateFault, E> {
    SnapError::Rejected(PcStateFault::Ide(fault))
}

macro_rules! once {
    ($field:expr, $subsection:expr, $value:expr) => {{
        if $field.is_some() {
            return Err(SnapError::Rejected(PcStateFault::DuplicateSubsection {
                subsection: $subsection,
            }));
        }
        $field = Some($value);
    }};
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum IdeUnit {
    Master = 0,
    Slave = 1,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum IdeChannel {
    Primary = 0,
    Secondary = 1,
}

impl IdeUnit {
    fn from_retry(wire: u8) -> Self {
        // QEMU `ide_pci_post_load` accepts the low bit of legacy retry units.
        if wire & 1 == 0 {
            Self::Master
        } else {
            Self::Slave
        }
    }
}

wire_state! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct IdeRetryRange {
        pub sector: i64,
        pub sector_count: u32,
        unit: u8,
    }
}

impl IdeRetryRange {
    pub fn unit(&self) -> IdeUnit {
        IdeUnit::from_retry(self.unit)
    }
}

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    pub struct IdeDmaProgress {
        pub next_descriptor: u32,
        pub last_descriptor: u32,
        pub current_address: u32,
        pub bytes_remaining: u32,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct IdeDmaState {
    pub command: u8,
    compatibility_status: u8,
    descriptor_table: u32,
    pub compatibility_retry: IdeRetryRange,
    pub current: Option<IdeDmaProgress>,
    status_override: Option<u8>,
}

impl IdeDmaState {
    pub const fn descriptor_table_address(&self) -> BxPhyAddress {
        BxPhyAddress::new(self.descriptor_table as u64)
    }

    /// Guest bus-master status after QEMU unpacks the legacy retry bits.
    pub fn status(&self) -> u8 {
        self.status_override
            .filter(|status| *status != 0)
            .unwrap_or(self.compatibility_status & !DMA_COMPAT_RETRY_BITS)
    }

    pub fn compatibility_retry_flags(&self) -> u8 {
        if self.status_override.is_some_and(|status| status != 0) {
            0
        } else {
            self.compatibility_status & DMA_COMPAT_RETRY_BITS
        }
    }

    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> PcStateResult<Self, R::Error> {
        let mut state = Self {
            command: u8::read(source)?,
            compatibility_status: u8::read(source)?,
            descriptor_table: u32::read(source)?,
            compatibility_retry: IdeRetryRange::read(source)?,
            current: None,
            status_override: None,
        };
        while let Some(subsection) = read_subsection(source, DMA)? {
            check_subsection(subsection, 1)?;
            match subsection.name().as_bytes() {
                DMA_CURRENT => once!(state.current, subsection, IdeDmaProgress::read(source)?),
                DMA_STATUS => once!(state.status_override, subsection, u8::read(source)?),
                _ => {
                    return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                        subsection,
                    }));
                }
            }
        }
        Ok(state)
    }

    fn write<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        self.command.write(target)?;
        self.compatibility_status.write(target)?;
        self.descriptor_table.write(target)?;
        self.compatibility_retry.write(target)?;
        if let Some(current) = &self.current {
            write_subsection(target, DMA_CURRENT, 1, current)?;
        }
        if let Some(status) = &self.status_override {
            write_subsection(target, DMA_STATUS, 1, status)?;
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct IdeBusError {
    pub flags: i32,
    /// Wire copy from the bus error v2 subsection. PIIX post-load recovery
    /// uses the corresponding DMA compatibility range for either version.
    pub retry: Option<IdeRetryRange>,
}

/// Retry state after QEMU applies the PCI IDE post-load rules.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IdeRecovery {
    pub flags: i32,
    pub sector: i64,
    pub sector_count: u32,
    pub unit: IdeUnit,
}

enum DiskDmaDirection {
    Read,
    Write,
}

impl IdeRecovery {
    const fn is_atapi_dma(self) -> bool {
        self.flags == 0x20 // IDE_RETRY_ATAPI
    }

    fn disk_dma_direction(self) -> Option<DiskDmaDirection> {
        match self.flags {
            0x28 => Some(DiskDmaDirection::Read), // IDE_RETRY_DMA | IDE_RETRY_READ
            0x08 => Some(DiskDmaDirection::Write), // IDE_RETRY_DMA
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct IdeBusState {
    pub control: u8,
    pub selected_drive: IdeUnit,
    pub error: Option<IdeBusError>,
}

impl IdeBusState {
    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> PcStateResult<Self, R::Error> {
        let control = u8::read(source)?;
        let selected_drive = match u8::read(source)? {
            0 => IdeUnit::Master,
            1 => IdeUnit::Slave,
            found => return Err(reject(IdeFault::SelectedDrive(found))),
        };
        let mut error = None;
        while let Some(subsection) = read_subsection(source, BUS)? {
            if subsection.name().as_bytes() != BUS_ERROR {
                return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                    subsection,
                }));
            }
            let has_retry_range = subsection.version().wire() != 1;
            if has_retry_range {
                check_subsection(subsection, 2)?;
            }
            once!(
                error,
                subsection,
                IdeBusError {
                    flags: i32::read(source)?,
                    retry: if has_retry_range {
                        Some(IdeRetryRange::read(source)?)
                    } else {
                        None
                    },
                }
            );
        }
        Ok(Self {
            control,
            selected_drive,
            error,
        })
    }

    fn write<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        self.control.write(target)?;
        (self.selected_drive as u8).write(target)?;
        if let Some(error) = &self.error {
            let version = 1 + u32::from(error.retry.is_some());
            write_header(target, BUS_ERROR, version)?;
            error.flags.write(target)?;
            if let Some(retry) = &error.retry {
                retry.write(target)?;
            }
        }
        Ok(())
    }
}

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    pub struct IdeTaskFile {
        pub feature: u8,
        pub error: u8,
        pub sector_count: u32,
        pub sector: u8,
        pub cylinder_low: u8,
        pub cylinder_high: u8,
        pub high_feature: u8,
        pub high_sector: u8,
        pub high_sector_count: u8,
        pub high_cylinder_low: u8,
        pub high_cylinder_high: u8,
        pub select: u8,
        pub status: u8,
        pub lba48: u8,
        pub sense_key: u8,
        pub additional_sense: u8,
        pub media_changed: u8,
    }
}

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    pub struct IdeChs {
        pub heads: i32,
        pub sectors_per_track: i32,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct IdeTrayState {
    pub open: bool,
    pub locked: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct IdeMediaEvents {
    pub new_media: bool,
    pub eject_request: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum IdeTransferEnd {
    SectorRead = 0,
    SectorWrite = 1,
    Stop = 2,
    AtapiReply = 3,
    AtapiCommand = 4,
    DummyStop = 5,
}

#[derive(Debug, PartialEq, Eq)]
enum IdePioSource {
    External(StreamOffset),
    OpticalPacket([u8; crate::iodev::harddrv::PACKET_SIZE]),
}

/// Saved program I/O progress. The fixed-size source buffer remains in the
/// checkpoint and is referenced by stream offset to keep decoding bounded.
/// Its position uses the input's cursor origin or the checkpoint start for
/// a positionless input such as a byte slice.
#[derive(Debug, PartialEq, Eq)]
pub struct IdePioState {
    buffer: IdePioSource,
    offset: u32,
    remaining: u32,
    pub requested_sectors: i32,
    pub callback: IdeTransferEnd,
    pub elementary_transfer_size: i32,
    pub packet_transfer_size: i32,
}

impl IdePioState {
    pub const fn buffer_position(&self) -> StreamOffset {
        match self.buffer {
            IdePioSource::External(position) => position,
            IdePioSource::OpticalPacket(_) => StreamOffset::new(0),
        }
    }

    pub const fn buffer_offset(&self) -> ByteCount {
        ByteCount::new(self.offset as u64)
    }

    pub const fn remaining(&self) -> ByteCount {
        ByteCount::new(self.remaining as u64)
    }

    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> PcStateResult<Self, R::Error> {
        let requested_sectors = i32::read(source)?;
        let buffer = source
            .position()
            .ok_or_else(|| reject(IdeFault::PioPositionUnavailable))?;
        buffer
            .bytes()
            .checked_add(PIO_BUFFER_BYTES as u64)
            .ok_or_else(|| reject(IdeFault::PioPositionOverflow(buffer)))?;
        let mut scratch = [0; PIO_CHUNK_BYTES];
        for at in (0..PIO_BUFFER_BYTES).step_by(PIO_CHUNK_BYTES) {
            let len = (PIO_BUFFER_BYTES - at).min(PIO_CHUNK_BYTES);
            source.read_bytes(&mut scratch[..len])?;
        }
        let offset = i32::read(source)?;
        let remaining = i32::read(source)?;
        if offset < 0
            || remaining < 0
            || i64::from(offset) + i64::from(remaining) > PIO_BUFFER_BYTES as i64
        {
            return Err(reject(IdeFault::PioWindow { offset, remaining }));
        }
        let callback = match u8::read(source)? {
            0 => IdeTransferEnd::SectorRead,
            1 => IdeTransferEnd::SectorWrite,
            2 => IdeTransferEnd::Stop,
            3 => IdeTransferEnd::AtapiReply,
            4 => IdeTransferEnd::AtapiCommand,
            5 => IdeTransferEnd::DummyStop,
            found => return Err(reject(IdeFault::PioCallback(found))),
        };
        Ok(Self {
            buffer: IdePioSource::External(buffer),
            offset: offset as u32,
            remaining: remaining as u32,
            requested_sectors,
            callback,
            elementary_transfer_size: i32::read(source)?,
            packet_transfer_size: i32::read(source)?,
        })
    }

    fn write<W, F>(&self, target: &mut W, read_buffer: &mut F) -> PcStateResult<(), W::Error>
    where
        W: SnapWrite,
        F: FnMut(StreamOffset, &mut [u8]) -> StreamResult<W::Error>,
    {
        write_header(target, DRIVE_PIO, 1)?;
        self.requested_sectors.write(target)?;
        let mut scratch = [0; PIO_CHUNK_BYTES];
        for at in (0..PIO_BUFFER_BYTES).step_by(PIO_CHUNK_BYTES) {
            let len = (PIO_BUFFER_BYTES - at).min(PIO_CHUNK_BYTES);
            match &self.buffer {
                IdePioSource::External(base) => {
                    read_buffer(
                        StreamOffset::new(base.bytes() + at as u64),
                        &mut scratch[..len],
                    )?;
                }
                IdePioSource::OpticalPacket(packet) => {
                    scratch[..len].fill(0);
                    if at == 0 {
                        scratch[..packet.len()].copy_from_slice(packet);
                    }
                }
            }
            target.write_bytes(&scratch[..len])?;
        }
        self.offset.write(target)?;
        self.remaining.write(target)?;
        (self.callback as u8).write(target)?;
        self.elementary_transfer_size.write(target)?;
        self.packet_transfer_size.write(target)?;
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct IdeDriveState {
    pub multiple_sectors: i32,
    identify_flag: i32,
    identify: Option<[u8; 512]>,
    pub task: IdeTaskFile,
    pub pio: Option<IdePioState>,
    pub chs: Option<IdeChs>,
    pub reset_reverts: Option<bool>,
    pub tray: Option<IdeTrayState>,
    pub media_events: Option<IdeMediaEvents>,
}

impl IdeDriveState {
    pub fn identify_data(&self) -> Option<&[u8; 512]> {
        self.identify.as_ref()
    }

    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> PcStateResult<Self, R::Error> {
        let multiple_sectors = i32::read(source)?;
        let identify_flag = i32::read(source)?;
        let identify = if identify_flag != 0 {
            let mut data = [0; 512];
            source.read_bytes(&mut data)?;
            Some(data)
        } else {
            None
        };
        let mut state = Self {
            multiple_sectors,
            identify_flag,
            identify,
            task: IdeTaskFile::read(source)?,
            pio: None,
            chs: None,
            reset_reverts: None,
            tray: None,
            media_events: None,
        };
        while let Some(subsection) = read_subsection(source, DRIVE)? {
            check_subsection(subsection, 1)?;
            match subsection.name().as_bytes() {
                DRIVE_PIO => once!(state.pio, subsection, IdePioState::read(source)?),
                DRIVE_CHS => once!(state.chs, subsection, IdeChs::read(source)?),
                DRIVE_RESET => once!(state.reset_reverts, subsection, source.read_bool()?),
                DRIVE_TRAY => once!(
                    state.tray,
                    subsection,
                    IdeTrayState {
                        open: source.read_bool()?,
                        locked: source.read_bool()?,
                    }
                ),
                DRIVE_MEDIA => once!(
                    state.media_events,
                    subsection,
                    IdeMediaEvents {
                        new_media: source.read_bool()?,
                        eject_request: source.read_bool()?,
                    }
                ),
                _ => {
                    return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                        subsection,
                    }));
                }
            }
        }
        Ok(state)
    }

    fn write<W, F>(&self, target: &mut W, read_buffer: &mut F) -> PcStateResult<(), W::Error>
    where
        W: SnapWrite,
        F: FnMut(StreamOffset, &mut [u8]) -> StreamResult<W::Error>,
    {
        self.multiple_sectors.write(target)?;
        self.identify_flag.write(target)?;
        if let Some(identify) = &self.identify {
            target.write_bytes(identify)?;
        }
        self.task.write(target)?;
        if let Some(pio) = &self.pio {
            pio.write(target, read_buffer)?;
        }
        if let Some(chs) = &self.chs {
            write_subsection(target, DRIVE_CHS, 1, chs)?;
        }
        if let Some(reset) = self.reset_reverts {
            write_subsection(target, DRIVE_RESET, 1, &u8::from(reset))?;
        }
        if let Some(tray) = &self.tray {
            write_subsection(
                target,
                DRIVE_TRAY,
                1,
                &[u8::from(tray.open), u8::from(tray.locked)],
            )?;
        }
        if let Some(events) = &self.media_events {
            write_subsection(
                target,
                DRIVE_MEDIA,
                1,
                &[u8::from(events.new_media), u8::from(events.eject_request)],
            )?;
        }
        Ok(())
    }
}

/// i440FX PIIX3 IDE controller, with primary and secondary channels in
/// order and master then slave within each channel.
pub struct PiixIdeState {
    pci: ConventionalPciState,
    pub dma: [IdeDmaState; 2],
    pub bus: [IdeBusState; 2],
    pub drives: [[IdeDriveState; 2]; 2],
}

impl core::fmt::Debug for PiixIdeState {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        out.debug_struct("PiixIdeState")
            .field("dma", &self.dma)
            .field("bus", &self.bus)
            .field("drives", &self.drives)
            .finish_non_exhaustive()
    }
}

impl PiixIdeState {
    pub const fn config(&self) -> &[u8; 256] {
        &self.pci.config
    }

    pub const fn interrupts(&self) -> [bool; 4] {
        self.pci.interrupts
    }

    /// QEMU `ide_bmdma_post_load` merges the legacy retry bits when the
    /// explicit bus-master status is zero or absent. Any resulting bus
    /// error flags select the bus-master retry copy over the bus error's
    /// own sector, count and unit, including on bus error v2.
    pub fn effective_recovery(&self, channel: IdeChannel) -> Option<IdeRecovery> {
        let index = channel as usize;
        let dma = &self.dma[index];
        let bus_flags = self.bus[index]
            .error
            .as_ref()
            .map_or(0, |error| error.flags);
        let flags = bus_flags | i32::from(dma.compatibility_retry_flags());
        (flags != 0).then(|| IdeRecovery {
            flags,
            sector: dma.compatibility_retry.sector,
            sector_count: dma.compatibility_retry.sector_count,
            unit: dma.compatibility_retry.unit(),
        })
    }

    #[cfg(feature = "alloc")]
    pub(super) fn has_disk_dma_recovery(&self) -> bool {
        [IdeChannel::Primary, IdeChannel::Secondary]
            .into_iter()
            .any(|channel| {
                self.effective_recovery(channel).is_some_and(|retry| {
                    let drive = &self.drives[channel as usize][retry.unit as usize];
                    retry.disk_dma_direction().is_some()
                        && !drive
                            .pio
                            .as_ref()
                            .is_some_and(|pio| pio.callback == IdeTransferEnd::AtapiCommand)
                })
            })
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let state = Self {
            pci: ConventionalPciState::read(
                source,
                PciIdentity {
                    vendor: 0x8086,
                    device: 0x7010,
                },
            )?,
            dma: [IdeDmaState::read(source)?, IdeDmaState::read(source)?],
            bus: [IdeBusState::read(source)?, IdeBusState::read(source)?],
            drives: [
                [IdeDriveState::read(source)?, IdeDriveState::read(source)?],
                [IdeDriveState::read(source)?, IdeDriveState::read(source)?],
            ],
        };
        if let Some(subsection) = read_subsection(source, b"ide")? {
            return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                subsection,
            }));
        }
        Ok(state)
    }

    /// Write the decoded body. The caller supplies the pinned source stream
    /// through `read_buffer` to copy any active PIO buffer in bounded chunks.
    pub fn write_body<W, F>(
        &self,
        target: &mut W,
        mut read_buffer: F,
    ) -> PcStateResult<(), W::Error>
    where
        W: SnapWrite,
        F: FnMut(StreamOffset, &mut [u8]) -> StreamResult<W::Error>,
    {
        self.write_body_with_sources(target, |_, offset, bytes| read_buffer(offset, bytes))
    }

    pub(super) fn write_body_with_sources<W, F>(
        &self,
        target: &mut W,
        mut read_buffer: F,
    ) -> PcStateResult<(), W::Error>
    where
        W: SnapWrite,
        F: FnMut(AtaSlot, StreamOffset, &mut [u8]) -> StreamResult<W::Error>,
    {
        write_conventional_pci(target, &self.pci.config, self.pci.interrupts)?;
        for dma in &self.dma {
            dma.write(target)?;
        }
        for bus in &self.bus {
            bus.write(target)?;
        }
        for (slot, drive) in AtaSlot::ALL.into_iter().zip(self.drives.iter().flatten()) {
            drive.write(target, &mut |offset, bytes| {
                read_buffer(slot, offset, bytes)
            })?;
        }
        Ok(())
    }
}

fn write_header<W: SnapWrite>(
    target: &mut W,
    name: &[u8],
    version: u32,
) -> PcStateResult<(), W::Error> {
    let version = rusty_box_core::snap::qemu::MigrationSectionVersion::from_wire(version);
    let subsection = rusty_box_core::snap::qemu::DeviceSubsection::new(name, version)
        .map_err(|fault| SnapError::Rejected(PcStateFault::Framing(fault)))?;
    subsection.write(target)?;
    Ok(())
}
