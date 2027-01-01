//! ISA floppy controller used by the QEMU i440FX machine profile.

use rusty_box_bximage::checkpoint::DiskSlot;
use rusty_box_bximage::disk::{Attachment, DiskAccess, GuestOffset, ReadDisk};
use rusty_box_core::time::VmClock;
use rusty_box_devices::api::{DeviceCtx, DeviceKind, IoLen, IrqLine, IrqSink, PioDevice, TimerKey};

use super::IoPort;
use crate::cpu::Instrumentation;
use crate::emulator::{Emulator, SliceEngine};
use crate::pc_system::{Activation, Repeat, TimerOwner};
use crate::qemu_state::{FdcDirection, FdcPhase, FdcResultTimer, FdcState};

const BASE: u16 = 0x3F0;
pub(crate) const IRQ: IrqLine = IrqLine(6);
pub(crate) const DMA_CHANNEL: usize = 2;
const PORTS: [u16; 7] = [
    BASE,
    BASE + 1,
    BASE + 2,
    BASE + 3,
    BASE + 4,
    BASE + 5,
    BASE + 7,
];
const INTERRUPT_PENDING: u8 = 0x80;
const RESET_RELEASED: u8 = 0x04;
const DMA_ENABLED: u8 = 0x08;
const BUSY: u8 = 0x10;
const NON_DMA: u8 = 0x20;
const TO_HOST: u8 = 0x40;
const READY: u8 = 0x80;
const ABNORMAL: u8 = 0x40;
const SEEK_COMPLETE: u8 = 0x20;
const RESET_STATUS: u8 = 0xC0;
const ADDRESS_MARK_MISSING: u8 = 1;
const WRITE_PROTECTED: u8 = 2;
const END_OF_CYLINDER: u8 = 0x80;
const SECTOR_SIZE: usize = 512;
const READ_ID_DELAY_USEC: u64 = 20_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DmaTransfer {
    ToMemory,
    FromMemory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloppyDrive {
    A,
    B,
}

/// A reading of QEMU's virtual clock at the checkpoint boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FloppyClockInstant(u64);

impl FloppyClockInstant {
    pub const fn from_nanoseconds(nanoseconds: u64) -> Self {
        Self(nanoseconds)
    }
}

impl FloppyDrive {
    pub const ALL: [Self; 2] = [Self::A, Self::B];

    /// The PC checkpoint slots following the four IDE sockets.
    pub const fn checkpoint_slot(self) -> DiskSlot {
        DiskSlot::new(4 + self.index() as u16)
    }

    pub const fn from_checkpoint_slot(slot: DiskSlot) -> Option<Self> {
        match slot.index() {
            4 => Some(Self::A),
            5 => Some(Self::B),
            _ => None,
        }
    }

    pub(crate) const fn index(self) -> usize {
        match self {
            Self::A => 0,
            Self::B => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FloppyGeometry {
    cylinders: u8,
    sides: u8,
    sectors: u8,
    rate: u8,
}

impl FloppyGeometry {
    /// Autodetect the standard and extended sector layouts used by this profile.
    fn for_capacity(capacity: u64) -> Option<Self> {
        let (cylinders, sides, sectors, rate) = match capacity / 1024 {
            160 => (40, 1, 8, 2),
            180 => (40, 1, 9, 1),
            320 => (40, 2, 8, 2),
            360 => (40, 2, 9, 1),
            410 => (41, 2, 10, 1),
            420 => (42, 2, 10, 1),
            720 => (80, 2, 9, 2),
            800 => (80, 2, 10, 2),
            820 => (82, 2, 10, 2),
            830 => (83, 2, 10, 2),
            880 => (80, 2, 11, 2),
            1040 => (80, 2, 13, 2),
            1120 => (80, 2, 14, 2),
            1200 => (80, 2, 15, 0),
            1440 => (80, 2, 18, 0),
            1476 => (82, 2, 18, 0),
            1494 => (83, 2, 18, 0),
            1600 => (80, 2, 20, 0),
            1680 => (80, 2, 21, 0),
            1722 => (82, 2, 21, 0),
            1743 => (83, 2, 21, 0),
            1760 => (80, 2, 22, 0),
            1840 => (80, 2, 23, 0),
            1920 => (80, 2, 24, 0),
            2880 => (80, 2, 36, 3),
            3120 => (80, 2, 39, 3),
            3200 => (80, 2, 40, 3),
            3520 => (80, 2, 44, 3),
            3840 => (80, 2, 48, 3),
            _ => return None,
        };
        (capacity
            == u64::from(cylinders) * u64::from(sides) * u64::from(sectors) * SECTOR_SIZE as u64)
            .then_some(Self {
                cylinders,
                sides,
                sectors,
                rate,
            })
    }

    fn offset(self, cylinder: u8, head: u8, sector: u8) -> Option<GuestOffset> {
        if cylinder >= self.cylinders || head >= self.sides || !(1..=self.sectors).contains(&sector)
        {
            return None;
        }
        let track = u64::from(cylinder) * u64::from(self.sides) + u64::from(head);
        Some(GuestOffset::from_bytes(
            (track * u64::from(self.sectors) + u64::from(sector - 1)) * SECTOR_SIZE as u64,
        ))
    }

    #[cfg(feature = "alloc")]
    fn checkpoint_geometry(self) -> bool {
        // The standard 3½-inch layouts have the same CHS geometry whenever
        // QEMU identifies them at the matching saved data rate.
        matches!(
            (self.cylinders, self.sides, self.sectors),
            (80, 2, 9 | 18 | 36)
        )
    }
}

#[derive(Debug)]
struct Medium {
    image: Attachment,
    geometry: FloppyGeometry,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FloppyFault {
    #[error("the floppy size does not match a supported sector layout")]
    Geometry,
    #[error("floppy drive {drive:?} does not match a supported checkpoint layout")]
    CheckpointGeometry { drive: FloppyDrive },
    #[error("the floppy controller is transferring data")]
    ActiveTransfer,
    #[error("QEMU VMState cannot restore the pending floppy DMA request")]
    CheckpointDmaExecution,
    #[error("floppy PIO execution has direction {direction:?} and main status {status:#04x}")]
    CheckpointPioState { direction: FdcDirection, status: u8 },
    #[error("the floppy controller needs compatible mounted media")]
    Media,
    #[error("invalid floppy data cursor {position} for {phase:?} with length {length}")]
    Cursor {
        phase: FdcPhase,
        position: u32,
        length: u32,
    },
    #[error("the floppy DMA channel is already in use")]
    DmaChannel,
    #[error("floppy controller port {0:#x} is already in use")]
    Port(u16),
    #[error("IRQ6 is already in use")]
    Irq,
    #[error("the floppy result timer could not be installed")]
    Timer,
}

#[derive(Debug)]
struct ClockAnchor {
    source: FloppyClockInstant,
    native: VmClock,
}

#[derive(Debug)]
pub(crate) struct FloppyController {
    pub(crate) state: FdcState,
    media: [Option<Medium>; 2],
    last_sectors: [u8; 2],
    pub(crate) timer_handle: Option<usize>,
    anchor: Option<ClockAnchor>,
}

impl FloppyController {
    pub(crate) const RESULT_TIMER: TimerKey = TimerKey {
        device: DeviceKind::Floppy,
        local: Self::RESULT_TIMER_LOCAL,
    };
    pub(crate) const RESULT_TIMER_LOCAL: u16 = 0;

    #[cfg(feature = "alloc")]
    pub(crate) fn has_mounted_media(&self) -> bool {
        self.media.iter().any(Option::is_some)
    }

    #[cfg(feature = "std")]
    pub(crate) fn checkpoint_attachment_mut(
        &mut self,
        drive: FloppyDrive,
    ) -> Option<&mut Attachment> {
        self.media[drive.index()]
            .as_mut()
            .map(|medium| &mut medium.image)
    }

    #[cfg(feature = "std")]
    pub(crate) fn validate_checkpoint_capture(&self) -> Result<(), FloppyFault> {
        let state = &self.state;
        self.validate_checkpoint_media(state)?;
        if !self.has_mounted_media()
            || state.phase() != FdcPhase::Execution
            || state
                .result_timer
                .and_then(FdcResultTimer::deadline)
                .is_some()
        {
            return Ok(());
        }

        // The FDC record carries the PIO FIFO and byte position. QEMU's ISA
        // DMA record omits the request line, and its FDC post-load does not
        // reassert it, so exporting a queued DMA transfer would stall QEMU.
        if state.msr & NON_DMA == 0 {
            return Err(FloppyFault::CheckpointDmaExecution);
        }
        match (state.data_dir, state.msr & (READY | TO_HOST)) {
            (FdcDirection::Write, READY) => {}
            (FdcDirection::Read, status) if status == READY | TO_HOST => {}
            (direction, _) => {
                return Err(FloppyFault::CheckpointPioState {
                    direction,
                    status: state.msr,
                });
            }
        }
        if state.data_pos >= state.data_len {
            return Err(FloppyFault::Cursor {
                phase: FdcPhase::Execution,
                position: state.data_pos,
                length: state.data_len,
            });
        }
        self.validate_restore(state)
    }

    #[cfg(feature = "alloc")]
    pub(crate) fn validate_checkpoint_media(&self, state: &FdcState) -> Result<(), FloppyFault> {
        for drive in FloppyDrive::ALL {
            let index = drive.index();
            if let Some(medium) = &self.media[index] {
                // QEMU derives the geometry from the attached drive and
                // medium. Its VMState has no field for last_sect, which
                // guest commands can also change.
                if !medium.geometry.checkpoint_geometry()
                    || self.last_sectors[index] != medium.geometry.sectors
                    || state.drives[index].media_rate != Some(medium.geometry.rate)
                {
                    return Err(FloppyFault::CheckpointGeometry { drive });
                }
            }
        }
        Ok(())
    }

    pub(crate) fn new() -> Self {
        Self {
            state: FdcState::default(),
            media: [None, None],
            last_sectors: [0; 2],
            timer_handle: None,
            anchor: None,
        }
    }

    fn mount(
        &mut self,
        drive: FloppyDrive,
        image: Attachment,
        geometry: FloppyGeometry,
    ) -> Result<(), FloppyFault> {
        if self.state.phase() == FdcPhase::Execution {
            return Err(FloppyFault::ActiveTransfer);
        }
        let index = drive.index();
        self.media[index] = Some(Medium { image, geometry });
        self.last_sectors[index] = geometry.sectors;
        self.state.drives[index].media_changed = None;
        self.state.drives[index].media_rate = Some(geometry.rate);
        if index == 1 {
            self.state.sra &= !0x40;
        }
        Ok(())
    }

    fn validate_restore(&self, state: &FdcState) -> Result<(), FloppyFault> {
        let phase = state.phase();
        let timer_armed = state
            .result_timer
            .and_then(FdcResultTimer::deadline)
            .is_some();
        let bounded_fifo = matches!(phase, FdcPhase::Command | FdcPhase::Result);
        if (bounded_fifo
            && (state.data_len > SECTOR_SIZE as u32 || state.data_pos >= state.data_len))
            || (phase == FdcPhase::Execution && state.data_pos > state.data_len)
        {
            return Err(FloppyFault::Cursor {
                phase,
                position: state.data_pos,
                length: state.data_len,
            });
        }
        if phase == FdcPhase::Execution && !timer_armed {
            let drive = self.physical_drive(usize::from(state.dor & 1), state.tdr);
            let media = self.media[drive].as_ref().ok_or(FloppyFault::Media)?;
            let position = &state.drives[drive];
            if media
                .geometry
                .offset(position.track, position.head, position.sect)
                .is_none()
                || state.dsr & 3 != media.geometry.rate
                || (state.data_dir == FdcDirection::Write
                    && media.image.access() == DiskAccess::ReadOnly)
            {
                return Err(FloppyFault::Media);
            }
        }
        Ok(())
    }

    fn now(&self, clock: VmClock) -> u64 {
        self.anchor.as_ref().map_or_else(
            || clock.nanos(),
            |anchor| {
                anchor
                    .source
                    .0
                    .saturating_add(clock.nanos().saturating_sub(anchor.native.nanos()))
            },
        )
    }

    fn physical_drive(&self, logical: usize, tdr: u8) -> usize {
        logical ^ usize::from((tdr >> 2) & 1)
    }

    fn selected(&self) -> usize {
        self.physical_drive(usize::from(self.state.dor & 1), self.state.tdr)
    }

    fn select(&mut self, drive: u8) {
        self.state.dor = (self.state.dor & !1) | (drive & 1);
    }

    pub(crate) fn irq(&self) -> bool {
        self.state.sra & INTERRUPT_PENDING != 0
    }

    pub(crate) fn dma_requested(&self) -> bool {
        self.state.phase() == FdcPhase::Execution
            && self
                .state
                .result_timer
                .and_then(FdcResultTimer::deadline)
                .is_none()
            && self.state.dor & DMA_ENABLED != 0
            && self.state.msr & NON_DMA == 0
            && self.state.data_pos < self.state.data_len
    }

    pub(crate) fn dma_range(&self) -> core::ops::Range<u32> {
        self.state.data_pos..self.state.data_len
    }

    pub(crate) fn dma_direction(&self) -> DmaTransfer {
        match self.state.data_dir {
            FdcDirection::Read => DmaTransfer::ToMemory,
            _ => DmaTransfer::FromMemory,
        }
    }

    fn raise_irq(&mut self) {
        self.state.sra |= INTERRUPT_PENDING;
        self.state.reset_sensei = None;
    }

    fn clear_irq(&mut self) {
        self.state.sra &= !INTERRUPT_PENDING;
        self.state.status0 = 0;
    }

    pub(crate) fn reset(&mut self) {
        self.state.sra = if self.media[1].is_some() { 0 } else { 0x40 };
        self.state.srb = 0xC0;
        self.state.dor = RESET_RELEASED | DMA_ENABLED;
        self.state.msr = READY;
        self.state.status0 = 0;
        self.state.reset_sensei = None;
        self.state.result_timer = None;
        self.state.data_state = 0;
        for index in 0..2 {
            if self.media[index].is_some() {
                self.seek(index, 0, 0, 1);
            }
        }
        self.command_phase();
    }

    fn reset_from_port(&mut self, ctx: &mut DeviceCtx<'_>) {
        if self.irq() {
            ctx.irq.lower(IRQ);
        }
        self.reset();
        ctx.timers.cancel(Self::RESULT_TIMER);
        self.state.status0 = RESET_STATUS;
        self.raise_irq();
        self.state.reset_sensei = Some(4);
    }

    fn command_phase(&mut self) {
        self.state.phase_override = Some(FdcPhase::Command);
        self.state.data_dir = FdcDirection::Write;
        self.state.data_pos = 0;
        self.state.data_len = 1;
        self.state.msr = (self.state.msr & !(BUSY | TO_HOST | NON_DMA)) | READY;
    }

    fn result(&mut self, bytes: &[u8]) {
        self.state.fifo[..bytes.len()].copy_from_slice(bytes);
        self.state.phase_override = Some(FdcPhase::Result);
        self.state.data_dir = FdcDirection::Read;
        self.state.data_len = bytes.len() as u32;
        self.state.data_pos = 0;
        self.state.msr = (self.state.msr & !NON_DMA) | BUSY | TO_HOST | READY;
    }

    fn finish_transfer(&mut self, status0: u8, status1: u8, status2: u8, position: [u8; 3]) {
        self.state.status0 =
            (self.state.status0 & !7) | (self.state.dor & 1) | ((position[1] & 1) << 2) | status0;
        self.result(&[
            self.state.status0,
            status1,
            status2,
            position[0],
            position[1],
            position[2],
            2,
        ]);
        self.raise_irq();
    }

    fn position(&self) -> [u8; 3] {
        let drive = &self.state.drives[self.selected()];
        [drive.track, drive.head, drive.sect]
    }

    fn seek(&mut self, drive: usize, track: u8, head: u8, sector: u8) {
        let location = &mut self.state.drives[drive];
        if self.media[drive].is_some() && track != location.track {
            location.media_changed = Some(0);
        }
        location.track = track;
        location.head = head;
        location.sect = sector;
    }

    fn start_transfer(&mut self, direction: FdcDirection) {
        let [_, drive, cylinder, head, sector, size, last, _, length, ..] = self.state.fifo;
        self.select(drive);
        let index = self.selected();
        let location = [cylinder, head, sector];
        let Some(medium) = self.media[index].as_ref() else {
            self.finish_transfer(ABNORMAL, ADDRESS_MARK_MISSING, 0, location);
            return;
        };
        let geometry = medium.geometry;
        if cylinder >= geometry.cylinders || head >= geometry.sides {
            self.finish_transfer(ABNORMAL, 0, 0, location);
            return;
        }
        if sector == 0 || sector > self.last_sectors[index] {
            self.finish_transfer(ABNORMAL, END_OF_CYLINDER, 0, location);
            return;
        }
        if self.datarate(index) != self.state.dsr & 3
            || (size != 0 && u16::from(last) + 1 < u16::from(sector))
        {
            self.finish_transfer(ABNORMAL, ADDRESS_MARK_MISSING, 0, location);
            return;
        }
        if direction == FdcDirection::Write && medium.image.access() == DiskAccess::ReadOnly {
            self.finish_transfer(ABNORMAL | SEEK_COMPLETE, WRITE_PROTECTED, 0, location);
            return;
        }
        if self.state.drives[index].track != cylinder {
            self.state.status0 |= SEEK_COMPLETE;
        }
        self.seek(index, cylinder, head, sector);
        let multi = self.state.fifo[0] & 0x80 != 0;
        self.state.data_state = (self.state.data_state & !1) | u8::from(multi);
        self.state.data_len = if size == 0 {
            u32::from(length)
        } else {
            let count =
                (u32::from(last) + 1 - u32::from(sector)) + if multi { u32::from(last) } else { 0 };
            (128 << size.min(7)) * count
        };
        self.state.data_pos = 0;
        self.state.data_dir = direction;
        self.state.eot = last;
        if direction == FdcDirection::Verify || self.state.data_len == 0 {
            for _ in 0..self.state.data_len / SECTOR_SIZE as u32 {
                if !self.next_sector() {
                    break;
                }
            }
            self.finish_transfer(0, 0, 0, self.position());
        } else if self.state.dor & DMA_ENABLED != 0 {
            self.state.msr &= !READY;
        } else {
            self.state.msr |= READY | NON_DMA;
            if direction != FdcDirection::Write {
                self.state.msr |= TO_HOST;
            }
            self.raise_irq();
        }
    }

    fn datarate(&self, drive: usize) -> u8 {
        self.state.drives[drive].media_rate.unwrap_or(0)
    }

    fn next_sector(&mut self) -> bool {
        let index = self.selected();
        let [mut track, mut head, mut sector] = self.position();
        let Some(medium) = self.media[index].as_ref() else {
            return false;
        };
        let geometry = medium.geometry;
        let multi = self.state.data_state & 1 != 0;
        let mut more = true;
        if sector < self.last_sectors[index] && sector != self.state.eot {
            sector += 1;
        } else {
            sector = 1;
            if head == 0 && geometry.sides == 2 && multi {
                head = 1;
            } else {
                track = track.saturating_add(1);
                self.state.status0 |= SEEK_COMPLETE;
                if multi {
                    head = 0;
                }
                more = multi && geometry.sides == 2;
            }
        }
        if track <= geometry.cylinders {
            self.seek(index, track, head, sector);
        }
        more && track <= geometry.cylinders
    }

    fn read_sector(&mut self) -> bool {
        let [track, head, sector] = self.position();
        let index = self.selected();
        let sectors = self.last_sectors[index];
        self.media[index].as_mut().is_some_and(|medium| {
            FloppyGeometry {
                sectors,
                ..medium.geometry
            }
            .offset(track, head, sector)
            .is_some_and(|offset| medium.image.read(offset, &mut self.state.fifo).is_ok())
        })
    }

    fn write_sector(&mut self) -> bool {
        let [track, head, sector] = self.position();
        let index = self.selected();
        let sectors = self.last_sectors[index];
        self.media[index].as_mut().is_some_and(|medium| {
            FloppyGeometry {
                sectors,
                ..medium.geometry
            }
            .offset(track, head, sector)
            .is_some_and(|offset| medium.image.write(offset, &self.state.fifo).is_ok())
        })
    }

    pub(crate) fn fail_dma(&mut self) -> usize {
        self.finish_transfer(ABNORMAL, ADDRESS_MARK_MISSING, 0, self.position());
        0
    }

    /// Transfer one chunk through an already programmed ISA DMA channel.
    pub(crate) fn dma_transfer(
        &mut self,
        buffer: &mut [u8],
        terminal: bool,
        transfer: DmaTransfer,
    ) -> usize {
        if !self.dma_requested() {
            return 0;
        }
        let direction = self.state.data_dir;
        if (direction == FdcDirection::Read) != (transfer == DmaTransfer::ToMemory) {
            return self.fail_dma();
        }
        let mut done = 0;
        let scan = matches!(
            direction,
            FdcDirection::ScanEqual | FdcDirection::ScanLowOrEqual | FdcDirection::ScanHighOrEqual
        );
        while done < buffer.len() && self.state.data_pos < self.state.data_len {
            let position = (self.state.data_pos as usize) % SECTOR_SIZE;
            let length = (SECTOR_SIZE - position)
                .min(buffer.len() - done)
                .min((self.state.data_len - self.state.data_pos) as usize);
            if position == 0 && !self.read_sector() {
                self.state.fifo.fill(0);
            }
            let fifo = &mut self.state.fifo[position..position + length];
            let bytes = &mut buffer[done..done + length];
            match direction {
                FdcDirection::Read => bytes.copy_from_slice(fifo),
                FdcDirection::Write => fifo.copy_from_slice(bytes),
                _ => {
                    let order = (*bytes).cmp(fifo);
                    if order.is_eq()
                        || (direction == FdcDirection::ScanLowOrEqual && order.is_lt())
                        || (direction == FdcDirection::ScanHighOrEqual && order.is_gt())
                    {
                        self.finish_transfer(0, 0, 8, self.position());
                        break;
                    }
                }
            }
            self.state.data_pos += length as u32;
            done += length;
            let sector_complete = position + length == SECTOR_SIZE;
            let end =
                self.state.data_pos == self.state.data_len || (terminal && done == buffer.len());
            if direction == FdcDirection::Write && (sector_complete || end) && !self.write_sector()
            {
                self.finish_transfer(ABNORMAL | SEEK_COMPLETE, 0, 0, self.position());
                return done;
            }
            let cylinder_end = sector_complete && !self.next_sector();
            if end || cylinder_end {
                self.finish_transfer(0, 0, if scan { 8 } else { 0 }, self.position());
                break;
            }
        }
        done
    }

    fn read_fifo(&mut self) -> u8 {
        self.state.dsr &= !0x40;
        if self.state.msr & (READY | TO_HOST) != (READY | TO_HOST) {
            return 0;
        }
        let position = (self.state.data_pos as usize) % SECTOR_SIZE;
        match self.state.phase() {
            FdcPhase::Result => {
                let byte = self.state.fifo[position];
                self.state.data_pos += 1;
                if self.state.data_pos >= self.state.data_len {
                    self.command_phase();
                    self.clear_irq();
                }
                byte
            }
            FdcPhase::Execution if self.state.msr & NON_DMA != 0 => {
                if position == 0 {
                    if self.state.data_pos != 0 && !self.next_sector() {
                        return 0;
                    }
                    if !self.read_sector() {
                        self.state.fifo.fill(0);
                    }
                }
                self.state.data_pos += 1;
                if self.state.data_pos == self.state.data_len {
                    self.finish_transfer(0, 0, 0, self.position());
                }
                // QEMU reads the byte after writing the result into the FIFO.
                // A short transfer can overlap those result bytes.
                self.state.fifo[position]
            }
            _ => 0,
        }
    }

    fn write_fifo(&mut self, byte: u8, ctx: &mut DeviceCtx<'_>) {
        if self.state.dor & RESET_RELEASED == 0 || self.state.msr & (READY | TO_HOST) != READY {
            return;
        }
        self.state.dsr &= !0x40;
        let position = (self.state.data_pos as usize) % SECTOR_SIZE;
        self.state.fifo[position] = byte;
        self.state.data_pos += 1;
        match self.state.phase() {
            FdcPhase::Command => {
                if position == 0 {
                    self.state.data_len = Command::decode(byte).parameters() + 1;
                    self.state.msr |= BUSY;
                }
                if self.state.data_pos >= self.state.data_len {
                    self.state.phase_override = Some(FdcPhase::Execution);
                    self.state.msr &= !READY;
                    self.execute(Command::decode(self.state.fifo[0]), ctx);
                }
            }
            FdcPhase::Execution if self.state.msr & NON_DMA != 0 => {
                let end = self.state.data_pos == self.state.data_len;
                if end {
                    self.state.msr &= !READY;
                }
                // QEMU leaves the controller in Execution if the sector write
                // fails or a non-multitrack request reaches the end of track.
                if (end || position + 1 == SECTOR_SIZE)
                    && (!self.write_sector() || !self.next_sector())
                {
                    return;
                }
                if end {
                    self.finish_transfer(0, 0, 0, self.position());
                }
            }
            _ => {}
        }
    }

    pub(crate) fn result_timer_fired(&mut self, irq: &mut dyn IrqSink) {
        if self
            .state
            .result_timer
            .and_then(FdcResultTimer::deadline)
            .is_none()
        {
            return;
        }
        let previous = self.irq();
        self.state.result_timer = None;
        let index = self.selected();
        if self.media[index].is_some() {
            let drive = &mut self.state.drives[index];
            let sectors = self.last_sectors[index];
            if sectors != 0 {
                drive.sect = drive.sect % sectors + 1;
            }
            if self.state.dsr & 3 == self.datarate(index) {
                self.finish_transfer(0, 0, 0, self.position());
            } else {
                self.finish_transfer(ABNORMAL, ADDRESS_MARK_MISSING, 0, self.position());
            }
        } else {
            self.finish_transfer(ABNORMAL, ADDRESS_MARK_MISSING, 0, self.position());
        }
        self.publish_irq(previous, irq);
    }

    pub(crate) fn publish_irq(&self, previous: bool, irq: &mut dyn IrqSink) {
        if previous != self.irq() {
            irq.set_level(IRQ, self.irq());
        }
    }

    fn execute(&mut self, command: Command, ctx: &mut DeviceCtx<'_>) {
        let [opcode, p1, p2, p3, ..] = self.state.fifo;
        match command {
            Command::Transfer(direction) => self.start_transfer(direction),
            Command::Specify => {
                self.state.timer0 = p1 >> 4;
                self.state.timer1 = p2 >> 1;
                self.state.dor =
                    (self.state.dor & !DMA_ENABLED) | if p2 & 1 == 0 { DMA_ENABLED } else { 0 };
                self.command_phase();
            }
            Command::SenseInterrupt => {
                let status = if let Some(remaining @ 1..=4) = self.state.reset_sensei {
                    self.state.reset_sensei = (remaining > 1).then_some(remaining - 1);
                    RESET_STATUS + (4 - remaining) as u8
                } else if self.irq() {
                    (self.state.status0 & !7) | (self.state.dor & 1)
                } else {
                    self.result(&[0x80]);
                    return;
                };
                self.result(&[status, self.position()[0]]);
                self.clear_irq();
                self.state.status0 = RESET_STATUS;
            }
            Command::SenseDrive => {
                self.select(p1);
                let index = self.selected();
                self.state.drives[index].head = (p1 >> 2) & 1;
                let read_only = self.media[index]
                    .as_ref()
                    .is_none_or(|medium| medium.image.access() == DiskAccess::ReadOnly);
                let [track, head, _] = self.position();
                self.result(&[0x28
                    | (self.state.dor & 1)
                    | (head << 2)
                    | (u8::from(track == 0) << 4)
                    | (u8::from(read_only) << 6)]);
            }
            Command::Seek | Command::Recalibrate | Command::RelativeSeek(_) => {
                self.select(p1);
                let index = self.selected();
                let [track, head, sector] = self.position();
                if self.media[index].is_some() {
                    match command {
                        Command::Recalibrate => self.seek(index, 0, 0, 1),
                        Command::Seek => {
                            let cylinders = self.media[index].as_ref().unwrap().geometry.cylinders;
                            if p2 <= cylinders {
                                self.seek(index, p2, head, sector);
                            }
                        }
                        Command::RelativeSeek(forward) => {
                            let limit = self.media[index].as_ref().unwrap().geometry.cylinders - 1;
                            let next = if forward {
                                track.saturating_add(p2).min(limit)
                            } else {
                                track.saturating_sub(p2)
                            };
                            self.seek(index, next, head, sector);
                        }
                        _ => unreachable!(),
                    }
                }
                self.command_phase();
                self.state.status0 |= SEEK_COMPLETE;
                self.raise_irq();
            }
            Command::ReadId => {
                self.select(p1);
                let index = self.selected();
                self.state.drives[index].head = (p1 >> 2) & 1;
                let deadline = self
                    .now(ctx.clock)
                    .saturating_add(READ_ID_DELAY_USEC * 1000);
                self.state.result_timer =
                    FdcResultTimer::from_nanoseconds(deadline.min(i64::MAX as u64));
                ctx.timers
                    .arm_oneshot_usec(Self::RESULT_TIMER, READ_ID_DELAY_USEC);
            }
            Command::SpecifyDrive => {
                let index = (self.state.data_pos as usize - 1) % SECTOR_SIZE;
                let last = self.state.fifo[index];
                if last & 0x80 != 0 {
                    if last & 0x40 != 0 {
                        self.result(&[p1, 0, 0, 0]);
                    } else {
                        self.command_phase();
                    }
                } else if self.state.data_len > 7 {
                    self.result(&[0x80 | (self.position()[1] << 2) | (self.state.dor & 1)]);
                } else {
                    self.state.data_len += 1;
                    self.state.phase_override = Some(FdcPhase::Command);
                    self.state.msr |= READY;
                }
            }
            Command::FormatTrack => {
                self.select(p1);
                self.last_sectors[self.selected()] = p3;
                self.state.data_state = (self.state.data_state & !3) | (opcode >> 7);
                // QEMU's format-track command completes without changing the image.
                self.finish_transfer(0, 0, 0, self.position());
            }
            Command::Configure => {
                self.state.config = p2;
                self.state.precomp_trk = p3;
                self.command_phase();
            }
            Command::Perpendicular => {
                if p1 & 0x80 != 0 {
                    let index = self.selected();
                    self.state.drives[index].perpendicular = Some(p1 & 7);
                }
                self.command_phase();
            }
            Command::Lock => {
                self.state.lock = opcode >> 7;
                self.result(&[self.state.lock << 4]);
            }
            Command::PowerDown => {
                self.state.pwrd = p1;
                self.result(&[p1]);
            }
            Command::Dump | Command::Save => {
                let [first, second] = [
                    self.physical_drive(0, self.state.tdr),
                    self.physical_drive(1, self.state.tdr),
                ];
                let drive = self.selected();
                let sectors = self.last_sectors[drive];
                let lock = (self.state.lock << 7)
                    | (self.state.drives[drive].perpendicular.unwrap_or(0) << 2);
                let registers = [
                    self.state.drives[first].track,
                    self.state.drives[second].track,
                    0,
                    0,
                    self.state.timer0,
                    self.state.timer1,
                    sectors,
                    lock,
                    self.state.config,
                    self.state.precomp_trk,
                ];
                if command == Command::Dump {
                    let mut registers = registers;
                    registers[5] =
                        (self.state.timer1 << 1) | u8::from(self.state.dor & DMA_ENABLED != 0);
                    self.result(&registers);
                } else {
                    let mut bytes = [0; 15];
                    bytes[2..12].copy_from_slice(&registers);
                    bytes[12] = self.state.pwrd;
                    self.result(&bytes);
                }
            }
            Command::Restore => {
                let [first, second] = [
                    self.physical_drive(0, self.state.tdr),
                    self.physical_drive(1, self.state.tdr),
                ];
                self.state.drives[first].track = self.state.fifo[3];
                self.state.drives[second].track = self.state.fifo[4];
                self.state.timer0 = self.state.fifo[7];
                self.state.timer1 = self.state.fifo[8];
                let index = self.selected();
                self.last_sectors[index] = self.state.fifo[9];
                self.state.lock = self.state.fifo[10] >> 7;
                self.state.drives[index].perpendicular = Some((self.state.fifo[10] >> 2) & 0xF);
                self.state.config = self.state.fifo[11];
                self.state.precomp_trk = self.state.fifo[12];
                self.state.pwrd = self.state.fifo[13];
                self.command_phase();
            }
            Command::Version => self.result(&[0x90]),
            Command::PartId => self.result(&[0x41]),
            Command::Option => self.command_phase(),
            Command::DeletedTransfer => {
                self.finish_transfer(ABNORMAL | SEEK_COMPLETE, 0, 0, self.position())
            }
            Command::Unsupported(_) => self.result(&[0x80]),
        }
    }
}

impl<T: Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Attach storage for a floppy drive at a committed machine boundary.
    pub fn mount_qemu_floppy(
        &mut self,
        drive: FloppyDrive,
        image: Attachment,
    ) -> Result<(), FloppyFault> {
        let geometry =
            FloppyGeometry::for_capacity(image.capacity().bytes()).ok_or(FloppyFault::Geometry)?;
        self.install_qemu_floppy()?;
        self.device_manager.floppy.mount(drive, image, geometry)
    }

    /// Restore the controller and rebase its pending result timer on this machine's clock.
    /// An executing data transfer requires its matching media to be attached first.
    /// The PIC and I/O APIC records own their latched interrupts.
    pub fn restore_qemu_fdc(
        &mut self,
        state: &FdcState,
        source: FloppyClockInstant,
    ) -> Result<(), FloppyFault> {
        self.device_manager.floppy.validate_restore(state)?;
        let current_ticks = self.pc_system.time_ticks();
        let native = self.pc_system.clock_at(current_ticks);
        let deadline = if let Some(deadline) = state.result_timer.and_then(FdcResultTimer::deadline)
        {
            let delay = deadline.nanoseconds().saturating_sub(source.0);
            let ticks =
                (u128::from(delay) * u128::from(native.rate().get())).div_ceil(1_000_000_000);
            let ticks = u64::try_from(ticks).map_err(|_| FloppyFault::Timer)?;
            Some(
                current_ticks
                    .checked_add(ticks.max(1))
                    .ok_or(FloppyFault::Timer)?,
            )
        } else {
            None
        };
        let handle = self.install_qemu_floppy()?;
        if let Some(tick) = deadline {
            self.pc_system
                .activate_timer_at_ticks(handle, tick, Repeat::Once)
        } else {
            self.pc_system.deactivate_timer(handle)
        }
        .map_err(|_| FloppyFault::Timer)?;

        let manager = &mut self.device_manager;
        manager.floppy.state = state.clone();
        manager.floppy.last_sectors = manager
            .floppy
            .media
            .each_ref()
            .map(|medium| medium.as_ref().map_or(0, |medium| medium.geometry.sectors));
        manager.floppy.anchor = Some(ClockAnchor { source, native });
        manager.sync_floppy_dma();
        if let Some(level) = manager.dma.take_hrq_request() {
            self.pc_system.set_hrq(level);
        }
        Ok(())
    }

    /// Capture the controller at a committed machine boundary.
    pub fn capture_qemu_fdc(&self) -> Option<&FdcState> {
        self.device_manager
            .floppy
            .timer_handle
            .map(|_| &self.device_manager.floppy.state)
    }

    fn install_qemu_floppy(&mut self) -> Result<usize, FloppyFault> {
        let manager = &mut self.device_manager;
        if let Some(handle) = manager.floppy.timer_handle {
            return Ok(handle);
        }
        if !manager.dma.floppy_channel_available() {
            return Err(FloppyFault::DmaChannel);
        }
        if manager.irq.composed_line_reserved(IRQ) {
            return Err(FloppyFault::Irq);
        }
        for port in PORTS {
            if self.devices.port_is_mapped(IoPort::new(port)) {
                return Err(FloppyFault::Port(port));
            }
        }
        let handle = self
            .pc_system
            .register_timer(
                TimerOwner::Floppy,
                0,
                Repeat::Once,
                Activation::Inactive,
                "floppy result",
            )
            .map_err(|_| FloppyFault::Timer)?;
        for port in PORTS {
            self.devices.register_io_handler(
                super::DevSlot::FLOPPY,
                IoPort::new(port),
                super::DevSlot::FLOPPY.name(),
                1,
            );
        }
        manager.dma.reserve_floppy_channel();
        manager.floppy.timer_handle = Some(handle);
        Ok(handle)
    }
}

impl PioDevice for FloppyController {
    fn pio_read(&mut self, port: IoPort, _: IoLen, ctx: &mut DeviceCtx<'_>) -> u32 {
        let previous = self.irq();
        let value = match port.get() - BASE {
            0 => self.state.sra,
            1 => self.state.srb,
            2 => self.state.dor,
            3 => self.state.tdr,
            4 => {
                self.state.dsr &= !0x40;
                self.state.dor |= RESET_RELEASED;
                self.state.msr
            }
            5 => self.read_fifo(),
            7 => {
                u8::from(
                    self.state.drives[self.selected()]
                        .media_changed
                        .unwrap_or(1)
                        != 0,
                ) << 7
            }
            _ => 0xFF,
        };
        self.publish_irq(previous, ctx.irq);
        value.into()
    }

    fn pio_write(&mut self, port: IoPort, value: u32, _: IoLen, ctx: &mut DeviceCtx<'_>) {
        let mut previous = self.irq();
        let value = value as u8;
        match port.get() - BASE {
            2 => {
                if self.state.dor & RESET_RELEASED == 0 && value & RESET_RELEASED != 0 {
                    self.reset_from_port(ctx);
                    previous = false;
                    self.state.dsr &= !0x40;
                } else {
                    let outputs = (value >> 4) & 3 | ((value & 1) << 5);
                    self.state.srb = (self.state.srb & !0x23) | outputs;
                }
                self.state.dor = value;
            }
            3 if self.state.dor & RESET_RELEASED != 0 => self.state.tdr = value & 4,
            4 if self.state.dor & RESET_RELEASED != 0 => {
                if value & 0xC0 != 0 {
                    self.reset_from_port(ctx);
                    previous = false;
                }
                self.state.dsr = value;
            }
            5 => self.write_fifo(value, ctx),
            7 if self.state.dor & RESET_RELEASED != 0 => {
                self.state.dsr = (self.state.dsr & !3) | (value & 3);
            }
            _ => {}
        }
        self.publish_irq(previous, ctx.irq);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Transfer(FdcDirection),
    DeletedTransfer,
    Unsupported(u32),
    Specify,
    SenseDrive,
    Recalibrate,
    SenseInterrupt,
    ReadId,
    FormatTrack,
    Dump,
    Seek,
    Version,
    Perpendicular,
    Configure,
    Lock,
    PowerDown,
    PartId,
    Save,
    Restore,
    Option,
    SpecifyDrive,
    RelativeSeek(bool),
}

impl Command {
    fn decode(byte: u8) -> Self {
        match byte {
            0x03 => Self::Specify,
            0x04 => Self::SenseDrive,
            0x07 => Self::Recalibrate,
            0x08 => Self::SenseInterrupt,
            0x0E => Self::Dump,
            0x0F => Self::Seek,
            0x10 => Self::Version,
            0x12 => Self::Perpendicular,
            0x13 => Self::Configure,
            0x14 | 0x94 => Self::Lock,
            0x17 => Self::PowerDown,
            0x18 => Self::PartId,
            0x2E => Self::Save,
            0x33 => Self::Option,
            0x4E => Self::Restore,
            0x8E => Self::SpecifyDrive,
            0x8F => Self::RelativeSeek(false),
            0xCF => Self::RelativeSeek(true),
            0xCD => Self::Unsupported(10),
            0x0A | 0x4A => Self::ReadId,
            0x0D | 0x4D => Self::FormatTrack,
            0x02 | 0x42 => Self::Transfer(FdcDirection::Read),
            _ => match byte & 0x1F {
                0x05 => Self::Transfer(FdcDirection::Write),
                0x06 => Self::Transfer(FdcDirection::Read),
                0x0C => Self::DeletedTransfer,
                0x09 if byte & 0x20 == 0 => Self::DeletedTransfer,
                0x11 => Self::Transfer(FdcDirection::ScanEqual),
                0x16 => Self::Transfer(FdcDirection::Verify),
                0x19 => Self::Transfer(FdcDirection::ScanLowOrEqual),
                0x1D => Self::Transfer(FdcDirection::ScanHighOrEqual),
                _ => Self::Unsupported(0),
            },
        }
    }

    const fn parameters(self) -> u32 {
        match self {
            Self::Transfer(_) | Self::DeletedTransfer => 8,
            Self::Unsupported(n) => n,
            Self::Specify | Self::Seek | Self::RelativeSeek(_) | Self::PowerDown => 2,
            Self::SenseDrive
            | Self::Recalibrate
            | Self::ReadId
            | Self::Perpendicular
            | Self::Option => 1,
            Self::FormatTrack | Self::SpecifyDrive => 5,
            Self::Configure => 3,
            Self::Restore => 17,
            _ => 0,
        }
    }
}
