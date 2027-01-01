#![allow(unused_assignments, dead_code)]
//! ATA/IDE Hard Drive Controller Emulation
//!
//! Ported from Bochs `iodev/harddrv.cc` (AT Attachment with Packet Interface).
//! Reference: T13 ATA/ATAPI specification at www.t13.org.
//!
//! # I/O Port Layout
//!
//! Each ATA channel has two I/O address ranges:
//! - **Command Block** (8 ports): Data, Error/Features, Sector Count, Sector Number,
//!   Cylinder Low, Cylinder High, Drive/Head, Status/Command
//! - **Control Block** (2 ports): Alternate Status / Device Control, Drive Address
//!
//! | Channel   | Command Block | Control Block | IRQ |
//! |-----------|---------------|---------------|-----|
//! | Primary   | 0x1F0-0x1F7   | 0x3F6-0x3F7   | 14  |
//! | Secondary | 0x170-0x177   | 0x376-0x377   | 15  |
//!
//! # Register Descriptions
//!
//! ## Status Register (port+7 read) / Command Register (port+7 write)
//! ```text
//! Bit 7: BSY  - Busy (controller is executing a command)
//! Bit 6: DRDY - Drive Ready (drive is powered up and ready)
//! Bit 5: DWF  - Drive Write Fault
//! Bit 4: DSC  - Drive Seek Complete
//! Bit 3: DRQ  - Data Request (data is ready to transfer)
//! Bit 2: CORR - Corrected Data (ECC correction applied)
//! Bit 1: IDX  - Index (set once per disk revolution, simulated via counter)
//! Bit 0: ERR  - Error (check Error register for details)
//! ```
//!
//! ## Drive/Head Register (port+6)
//! ```text
//! Bit 7:   ECC data field (always 1)
//! Bit 6:   LBA mode (1=LBA, 0=CHS). Historically was sector size bit.
//! Bit 5:   Always 1 (historically 01b = 512 byte sectors)
//! Bit 4:   DRV - Drive select (0=master, 1=slave)
//! Bit 3-0: Head number (CHS mode) or LBA bits 24-27 (LBA mode)
//! ```
//!
//! ## Device Control Register (control port+6 write)
//! ```text
//! Bit 2: SRST - Software Reset (set to reset, then clear)
//! Bit 1: nIEN - Interrupt Enable (0=enabled, 1=disabled)
//! ```
//! Reading the Control Block Status register does NOT clear a pending interrupt.
//! Reading the Command Block Status register (port+7) DOES clear the pending IRQ.
//!
//! # ATA PIO Read Command State Machine (Bochs harddrv.cc)
//!
//! ```text
//! Host writes command (0x20 READ SECTORS) to port+7:
//!   1. Controller sets BSY=1, DRQ=0, clears error
//!   2. Controller reads first sector from disk into internal buffer
//!   3. Seek timer fires (simulated seek delay):
//!      - Sets BSY=0, DRQ=1, DRDY=1, DSC=1
//!      - Raises IRQ (if nIEN=0)
//!   4. Host reads 256 words (512 bytes) from Data register (port+0)
//!   5. After last word read from buffer:
//!      - If num_sectors > 0: read next sector, raise IRQ, goto step 4
//!      - If num_sectors == 0: set DRQ=0, transfer complete
//! ```
//!
//! # ATA PIO Write Command State Machine
//!
//! ```text
//! Host writes command (0x30 WRITE SECTORS) to port+7:
//!   1. Controller sets DRQ=1, BSY=0 immediately (implicit seek)
//!   2. Host writes 256 words to Data register (port+0)
//!   3. After buffer is full:
//!      - Controller writes sector to disk
//!      - Decrements num_sectors via increment_address()
//!      - If num_sectors > 0: keep DRQ=1, raise IRQ, goto step 2
//!      - If num_sectors == 0: set DRQ=0, raise IRQ, transfer complete
//! ```
//!
//! # Key Behavioral Notes from Bochs
//!
//! - **Shared registers**: On real hardware, controller registers are shared between
//!   master and slave on the same channel. The emulator must respond to reads even
//!   if the selected device is not present (e.g., minix2 uses this for drive detection).
//! - **Sector count of 0 means 256**: When sector_count register is 0, the transfer
//!   length is 256 sectors (Bochs `lba48_transform()`).
//! - **Index pulse simulation**: The IDX status bit is set once every
//!   `INDEX_PULSE_CYCLE` (10) status register reads, simulating disk rotation.
//! - **IRQ clearing**: Reading the Status register (port+7) clears the IRQ for that
//!   channel. Reading Alternate Status (control+6) does NOT clear the IRQ.
//! - **Drive/Head register writes go to both drives**: Writes to ports 0x1F2-0x1F5
//!   (sector count, sector number, cylinder low/high) update HOB (High Order Byte)
//!   registers on BOTH drives on the channel, supporting LBA48 addressing.

#[cfg(feature = "alloc")]
use alloc::format;
#[cfg(feature = "alloc")]
use alloc::string::String;
#[cfg(feature = "alloc")]
use alloc::vec::Vec;
#[cfg(feature = "std")]
use std::fs::File;
#[cfg(feature = "std")]
use std::io::{Read, Seek, SeekFrom};
#[cfg(feature = "std")]
use std::path::Path;

use bitflags::bitflags;
use rusty_box_devices::api::{IoPort, IrqLine};

#[cfg(feature = "std")]
use crate::iodev::hdimage::{DiskImage, ImageModified, Journal, VolatileDisk, VolatileImage};
use crate::ring_buffer::RingBuffer;
#[cfg(feature = "std")]
use crate::snapshot::{
    SNAPSHOT_SECTION_VERSION, SnapError, SnapRead, SnapResult, SnapWrite, bounds,
    checked_snapshot_len_add, checked_snapshot_len_mul,
};

/// Sector size in bytes
pub const SECTOR_SIZE: usize = 512;

/// Bochs harddrv.h MAX_MULTIPLE_SECTORS — the largest sectors-per-interrupt
/// count SET MULTIPLE MODE accepts and the HD controller buffer capacity.
pub(crate) const MAX_MULTIPLE_SECTORS: usize = 16;

/// Controller transfer-buffer capacity. Bochs harddrv.cc init() allocates
/// `new Bit8u[buffer_total_size + 4]` with buffer_total_size =
/// MAX_MULTIPLE_SECTORS * sect_size for disks and 2352 (one raw CD sector)
/// for CD-ROMs; this fixed array is sized to the larger of the two.
pub(crate) const CONTROLLER_BUFFER_SIZE: usize = MAX_MULTIPLE_SECTORS * SECTOR_SIZE + 4;

/// ATA I/O port offsets (from base address)
pub const ATA_DATA: u16 = 0; // Data register (R/W)
pub const ATA_ERROR: u16 = 1; // Error register (R) / Features (W)
pub const ATA_SECTOR_COUNT: u16 = 2; // Sector count
pub const ATA_SECTOR_NUM: u16 = 3; // Sector number / LBA low
pub const ATA_CYL_LOW: u16 = 4; // Cylinder low / LBA mid
pub const ATA_CYL_HIGH: u16 = 5; // Cylinder high / LBA high
pub const ATA_DRIVE_HEAD: u16 = 6; // Drive/Head / LBA top 4 bits
pub const ATA_STATUS: u16 = 7; // Status (R) / Command (W)
pub const ATA_ALT_STATUS: u16 = 0x206; // Alternate status / Device control

/// The primary channel's command block base, register [`ATA_DATA`] — Bochs
/// harddrv.cc channel 0 `ioaddr1`.
pub(crate) const ATA_PRIMARY_DATA_PORT: IoPort = IoPort::new(0x1F0);
/// The primary channel's alternate status / device control port, Bochs
/// channel 0 `ioaddr2 + 6`.
pub(crate) const ATA_PRIMARY_CONTROL_PORT: IoPort = IoPort::new(0x3F6);
/// The secondary channel's command block base — Bochs channel 1 `ioaddr1`.
pub(crate) const ATA_SECONDARY_DATA_PORT: IoPort = IoPort::new(0x170);
/// The secondary channel's alternate status / device control port, Bochs
/// channel 1 `ioaddr2 + 6`.
pub(crate) const ATA_SECONDARY_CONTROL_PORT: IoPort = IoPort::new(0x376);

bitflags! {
    /// ATA Status register bits (port+7 read)
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct AtaStatus: u8 {
        /// Error — check Error register for details
        const ERR  = 0x01;
        /// Index — set once per disk revolution (simulated)
        const IDX  = 0x02;
        /// Corrected data — ECC correction applied (always 0)
        const CORR = 0x04;
        /// Data Request — data is ready to transfer
        const DRQ  = 0x08;
        /// Drive Seek Complete
        const DSC  = 0x10;
        /// Drive Write Fault
        const DWF  = 0x20;
        /// Drive Ready — drive is powered up and ready
        const DRDY = 0x40;
        /// Busy — controller is executing a command
        const BSY  = 0x80;
    }
}

bitflags! {
    /// ATA Error register bits (port+1 read)
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct AtaError: u8 {
        /// Address mark not found
        const AMNF  = 0x01;
        /// Track 0 not found
        const TK0NF = 0x02;
        /// Command aborted
        const ABRT  = 0x04;
        /// ID not found
        const IDNF  = 0x10;
        /// Uncorrectable data error
        const UNC   = 0x40;
    }
}

/// ATA commands
pub const ATA_CMD_RECALIBRATE: u8 = 0x10;
pub const ATA_CMD_READ_SECTORS: u8 = 0x20;
pub const ATA_CMD_READ_SECTORS_EXT: u8 = 0x24;
pub const ATA_CMD_WRITE_SECTORS: u8 = 0x30;
pub const ATA_CMD_WRITE_SECTORS_EXT: u8 = 0x34;
pub const ATA_CMD_READ_VERIFY: u8 = 0x40;
pub const ATA_CMD_SEEK: u8 = 0x70;
pub const ATA_CMD_EXECUTE_DIAGNOSTICS: u8 = 0x90;
pub const ATA_CMD_INITIALIZE_PARAMS: u8 = 0x91;
pub const ATA_CMD_READ_MULTIPLE: u8 = 0xC4;
pub const ATA_CMD_WRITE_MULTIPLE: u8 = 0xC5;
pub const ATA_CMD_SET_MULTIPLE: u8 = 0xC6;
pub const ATA_CMD_IDENTIFY: u8 = 0xEC;
pub const ATA_CMD_SET_FEATURES: u8 = 0xEF;

fn is_pio_disk_write(command: u8) -> bool {
    matches!(
        command,
        ATA_CMD_WRITE_SECTORS | ATA_CMD_WRITE_SECTORS_EXT | ATA_CMD_WRITE_MULTIPLE | 0x39
    )
}

// ATAPI commands
pub const ATA_CMD_DEVICE_RESET: u8 = 0x08;
pub const ATA_CMD_PACKET: u8 = 0xA0;
pub const ATA_CMD_IDENTIFY_PACKET: u8 = 0xA1;
pub const PACKET_SIZE: usize = 12;

// CD-ROM sector size
pub const CDROM_SECTOR_SIZE: usize = 2048;

/// Device type
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DeviceType {
    None,
    Disk,
    Cdrom,
}

/// Drive geometry
#[derive(Debug, Clone)]
pub struct DriveGeometry {
    // Bochs stores the physical cylinder count as `unsigned` (hdimage.h `cylinders`),
    // allowing disks with more than 65535 cylinders (large disks addressed via LBA).
    // The 16-bit ATA cylinder *register* (`controller_t::cylinder_no`) stays u16; only
    // this physical geometry field is wide.
    pub(crate) cylinders: u32,
    pub(crate) heads: u8,
    pub(crate) sectors_per_track: u8,
    pub(crate) total_sectors: u64,
}

impl DriveGeometry {
    /// Create geometry from CHS values
    pub fn from_chs(cylinders: u32, heads: u8, spt: u8) -> Self {
        Self {
            cylinders,
            heads,
            sectors_per_track: spt,
            total_sectors: cylinders as u64 * heads as u64 * spt as u64,
        }
    }

    /// Convert LBA to CHS
    pub fn lba_to_chs(&self, lba: u32) -> (u16, u8, u8) {
        let spt = self.sectors_per_track as u32;
        let heads = self.heads as u32;

        let cylinder = lba / (heads * spt);
        let temp = lba % (heads * spt);
        let head = temp / spt;
        let sector = (temp % spt) + 1;

        (cylinder as u16, head as u8, sector as u8)
    }

    /// Convert CHS to LBA
    pub fn chs_to_lba(&self, cylinder: u16, head: u8, sector: u8) -> u32 {
        let spt = self.sectors_per_track as u32;
        let heads = self.heads as u32;

        // Bochs harddrv.cc computes the logical sector in Bit32u with silent
        // wraparound: `sector_no == 0` wraps `sector - 1` to ~0xFFFFFFFF (which
        // the caller's bounds check rejects), so every operator must wrap
        // rather than panic in debug builds.
        (cylinder as u32)
            .wrapping_mul(heads)
            .wrapping_mul(spt)
            .wrapping_add((head as u32).wrapping_mul(spt))
            .wrapping_add((sector as u32).wrapping_sub(1))
    }
}

/// Controller state for one ATA drive (Bochs `controller_t`, harddrv.h).
///
/// This struct holds the full state of one ATA controller — the task file registers
/// (visible to the host via I/O ports), the internal transfer buffer, and bookkeeping
/// for the current command in progress.
///
/// ## Task File Registers
///
/// The "task file" is the set of 8 registers at I/O offsets 0x00-0x07 that the host
/// CPU uses to communicate with the drive. On real hardware, these registers are
/// shared between master and slave on the same channel.
///
/// ```text
/// Offset 0: Data Register      — 16/32-bit data transfer port
/// Offset 1: Error (R) / Features (W)
/// Offset 2: Sector Count       — number of sectors to transfer (0 = 256)
/// Offset 3: Sector Number      — CHS sector / LBA[7:0]
/// Offset 4: Cylinder Low       — CHS cylinder low / LBA[15:8]
/// Offset 5: Cylinder High      — CHS cylinder high / LBA[23:16]
/// Offset 6: Drive/Head         — drive select + head/LBA[27:24]
/// Offset 7: Status (R) / Command (W)
/// ```
///
/// ## Transfer Tracking
///
/// - `num_sectors`: Internal counter set by `lba48_transform()` at command start.
///   Decremented by `increment_address()` after each sector is transferred.
///   When it reaches 0, the command is complete.
/// - `buffer_size`: For single-sector commands, equals `sect_size` (usually 512).
///   For READ/WRITE MULTIPLE, equals `min(multiple_sectors, num_sectors) * sect_size`.
/// - `buffer_index`: Current byte offset into the buffer. When it reaches
///   `buffer_size`, the next sector batch is loaded or the transfer completes.
pub struct AtaController {
    /// Status register (port+7 read).
    pub(crate) status: AtaStatus,
    /// Error register (port+1 read). Set when status ERR bit is set.
    /// After EXECUTE DEVICE DIAGNOSTIC: 0x01 = no error (diagnostic passed).
    pub(crate) error: AtaError,
    /// Features register (port+1 write). Used by SET FEATURES command.
    /// Also serves as Write Precompensation in legacy drives (0xFF = no precomp).
    pub(crate) features: u8,
    /// Sector count register (port+2 read/write). Number of sectors for the
    /// current command. A value of 0 means 256 sectors.
    pub(crate) sector_count: u8,
    /// Sector number (port+3). In CHS mode: sector within track (1-based).
    /// In LBA mode: LBA bits [7:0].
    pub(crate) sector_no: u8,
    /// Cylinder number (port+4 low, port+5 high). In CHS mode: cylinder.
    /// In LBA mode: LBA bits [23:8].
    pub(crate) cylinder_no: u16,
    /// Head number (port+6 bits [3:0]). In CHS mode: head.
    /// In LBA mode: LBA bits [27:24].
    pub(crate) head_no: u8,
    /// LBA mode flag (port+6 bit 6). When set, sector_no/cylinder_no/head_no
    /// are interpreted as a 28-bit LBA address instead of CHS.
    pub(crate) lba_mode: bool,
    /// Device control register (control port+6 write).
    /// Bit 1 (nIEN): 0=interrupts enabled, 1=interrupts disabled.
    /// Bit 2 (SRST): Software reset — set to reset both drives, then clear.
    pub(crate) control: u8,
    /// Interrupt pending flag — set by raise_interrupt(), cleared when the host
    /// reads the Status register (port+7) or writes a new command.
    pub(crate) interrupt_pending: bool,
    /// The ATA command currently being executed (last value written to port+7).
    /// Used to determine behavior when the Data register is read/written.
    pub(crate) current_command: u8,
    /// Multiple sector count, set by SET MULTIPLE MODE (0xC6) command.
    /// Determines how many sectors are transferred per IRQ for READ/WRITE MULTIPLE.
    /// Must be a power of 2 no larger than MAX_MULTIPLE_SECTORS (Bochs
    /// harddrv.cc SET MULTIPLE MODE). A value of 0 means SET MULTIPLE MODE
    /// has not been issued — READ/WRITE MULTIPLE commands will be aborted.
    pub(crate) multiple_sectors: u8,
    /// Internal data buffer for sector transfers — Bochs controller_t buffer,
    /// sized per [`CONTROLLER_BUFFER_SIZE`].
    pub(crate) buffer: [u8; CONTROLLER_BUFFER_SIZE],
    /// Current byte offset into the buffer. Incremented by each Data register
    /// read or write. When it reaches `buffer_size`, the next batch is processed.
    pub(crate) buffer_index: usize,
    /// DRQ cycle byte counter (Bochs controller_t::drq_index).
    /// Accumulates bytes read across multiple CD blocks within one DRQ cycle.
    /// When it reaches `drq_bytes`, the DRQ cycle is complete.
    pub(crate) drq_index: u32,
    /// Number of valid bytes in the buffer for the current transfer batch.
    /// For single-sector commands: 512 bytes.
    /// For IDENTIFY DEVICE: 512 bytes (256 words of device info).
    /// For multi-sector: `min(multiple_sectors, num_sectors) * sect_size`.
    pub(crate) buffer_size: usize,
    /// Internal remaining-sector counter (Bochs `controller_t::num_sectors`).
    /// Set at command start by `lba48_transform()` from `sector_count` register
    /// (0 means 256 in 28-bit mode, 65536 in 48-bit mode with both zero).
    /// Decremented by `increment_address()` after each sector.
    /// When it reaches 0, the transfer is complete and DRQ is cleared.
    pub(crate) num_sectors: u32,
    /// LBA48 flag (Bochs controller_t::lba48).
    /// Set to true when a 48-bit EXT command is issued (0x24, 0x29, 0x34, 0x39).
    pub(crate) lba48: bool,
    /// Reset in progress — set when SRST bit is written to Device Control register.
    /// Cleared when SRST is deasserted, at which point the drive signature is set.
    pub(crate) reset_in_progress: bool,
    /// Index pulse counter (Bochs harddrv.cc INDEX_PULSE_CYCLE).
    /// Incremented on each status register read. When it reaches 10,
    /// the IDX bit is set in the status byte and counter resets to 0.
    pub(crate) index_pulse_count: u8,
    /// High Order Byte registers for LBA48 (Bochs controller_t::hob).
    /// Stores the previous value of each register before a new write,
    /// allowing 48-bit addressing by reading back the previous values.
    pub(crate) hob: AtaHob,
    /// ATAPI DMA flag (Bochs controller_t::packet_dma).
    /// Set from features register bit 0 when PACKET command (0xA0) is issued.
    pub(crate) packet_dma: bool,
    /// Multiword DMA mode bitmask (Bochs controller_t::mdma_mode).
    /// Set by SET FEATURES (0xEF) sub-command 0x03 transfer mode type 0x04.
    pub(crate) mdma_mode: u8,
    /// Ultra DMA mode bitmask (Bochs controller_t::udma_mode).
    /// Set by SET FEATURES (0xEF) sub-command 0x03 transfer mode type 0x08.
    pub(crate) udma_mode: u8,
}
impl core::fmt::Debug for AtaController {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AtaController")
            .field("status", &self.status)
            .field("error", &self.error)
            .field("features", &self.features)
            .field("sector_count", &self.sector_count)
            .field("sector_no", &self.sector_no)
            .field("cylinder_no", &self.cylinder_no)
            .field("head_no", &self.head_no)
            .field("lba_mode", &self.lba_mode)
            .field("control", &self.control)
            .field("interrupt_pending", &self.interrupt_pending)
            .field("current_command", &self.current_command)
            .field("multiple_sectors", &self.multiple_sectors)
            .field("buffer", &format_args!("[u8; {}]", self.buffer.len()))
            .field("buffer_index", &self.buffer_index)
            .field("drq_index", &self.drq_index)
            .field("buffer_size", &self.buffer_size)
            .field("num_sectors", &self.num_sectors)
            .field("lba48", &self.lba48)
            .field("reset_in_progress", &self.reset_in_progress)
            .field("index_pulse_count", &self.index_pulse_count)
            .field("hob", &self.hob)
            .field("packet_dma", &self.packet_dma)
            .field("mdma_mode", &self.mdma_mode)
            .field("udma_mode", &self.udma_mode)
            .finish()
    }
}

/// High Order Byte (HOB) registers for LBA48 addressing.
/// Each field stores the previous value of the corresponding task file register.
#[derive(Debug, Default, Clone)]
pub struct AtaHob {
    pub(crate) feature: u8,
    pub(crate) nsector: u8,
    pub(crate) sector: u8,
    pub(crate) lcyl: u8,
    pub(crate) hcyl: u8,
}

/// SCSI sense keys (SPC3r23.pdf, page 41)
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(u8)]
pub enum SenseKey {
    None = 0,
    NotReady = 2,
    MediumError = 3,
    IllegalRequest = 5,
    UnitAttention = 6,
}

/// Additional Sense Code
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(u8)]
pub enum Asc {
    UnrecoveredReadError = 0x11,
    IllegalOpcode = 0x20,
    LogicalBlockOor = 0x21,
    InvFieldInCmdPacket = 0x24,
    MediumMayHaveChanged = 0x28,
    MediumNotPresent = 0x3A,
    MediaRemovalPrevented = 0x53,
}

/// ATAPI sense info (Bochs harddrv.h)
#[derive(Debug, Clone, Default)]
pub struct SenseInfo {
    pub sense_key: u8,
    pub information: [u8; 4],
    pub specific_inf: [u8; 4],
    pub key_spec: [u8; 3],
    pub fruc: u8,
    pub asc: u8,
    pub ascq: u8,
}

/// ATAPI command tracking (Bochs harddrv.h)
#[derive(Debug, Clone, Default)]
pub struct AtapiState {
    pub command: u8,
    pub drq_bytes: i32,
    pub total_bytes_remaining: i32,
}

/// CD-ROM state (Bochs harddrv.h)
#[derive(Debug, Clone, Default)]
pub struct CdromState {
    pub ready: bool,
    pub locked: bool,
    pub max_lba: u32,
    pub curr_lba: u32,
    pub next_lba: u32,
    pub remaining_blocks: i32,
}

#[cfg(feature = "qemu-state")]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct QemuOpticalState {
    pub(crate) tray_open: bool,
    pub(crate) new_media: bool,
    pub(crate) eject_requested: bool,
}

impl Default for AtaController {
    fn default() -> Self {
        Self {
            status: AtaStatus::DRDY | AtaStatus::DSC,
            error: AtaError::from_bits_retain(0x01), // Diagnostic passed
            features: 0,
            sector_count: 1,
            sector_no: 1,
            cylinder_no: 0,
            head_no: 0,
            lba_mode: false,
            control: 0,
            interrupt_pending: false,
            current_command: 0,
            multiple_sectors: 0,
            buffer: [0u8; CONTROLLER_BUFFER_SIZE],
            buffer_index: 0,
            drq_index: 0,
            buffer_size: 0,
            num_sectors: 0,
            lba48: false,
            reset_in_progress: false,
            index_pulse_count: 0,
            hob: AtaHob::default(),
            packet_dma: false,
            mdma_mode: 0,
            udma_mode: 0,
        }
    }
}

use rusty_box_bximage::disk::{
    Attachment, AttachmentError, GuestOffset, Lba, ReadDisk, SectorCount,
};

#[cfg(feature = "qemu-state")]
use super::qemu_atapi::AtapiPhase;

/// Host-visible reason an ATA transfer was aborted.
#[derive(Debug, thiserror::Error)]
pub enum AtaTransferFault {
    #[error("ATA request for {lba:?} exceeds {capacity:?}")]
    OutsideDisk {
        lba: Lba,
        capacity: rusty_box_bximage::disk::SectorCount,
    },
    #[error("ATA transfer has no attached hard disk")]
    MissingDisk,
    #[error(transparent)]
    Image(#[from] AttachmentError),
    #[cfg(feature = "std")]
    #[error("could not read ATA sector {lba:?}")]
    FileRead {
        lba: Lba,
        #[source]
        source: std::io::Error,
    },
    #[cfg(feature = "std")]
    #[error("could not write ATA sector {lba:?}")]
    FileWrite {
        lba: Lba,
        #[source]
        source: std::io::Error,
    },
    #[cfg(feature = "std")]
    #[error("could not flush ATA image file")]
    FileFlush {
        #[source]
        source: std::io::Error,
    },
}

#[derive(Clone, Copy)]
enum ImageTransfer {
    Read,
    Write,
}

/// ATA Drive
#[derive(Debug)]
pub struct AtaDrive {
    /// Device type
    pub(crate) device_type: DeviceType,
    /// Drive geometry
    pub(crate) geometry: DriveGeometry,
    /// Model name (max 40 bytes, ATA IDENTIFY words 27-46)
    pub(crate) model: [u8; 40],
    /// Length of valid bytes in model
    pub(crate) model_len: u8,
    /// Serial number (max 20 bytes, ATA IDENTIFY words 10-19)
    pub(crate) serial: [u8; 20],
    /// Length of valid bytes in serial
    pub(crate) serial_len: u8,
    /// Firmware revision (max 8 bytes, ATA IDENTIFY words 23-26)
    pub(crate) firmware: [u8; 8],
    /// Length of valid bytes in firmware
    pub(crate) firmware_len: u8,
    /// Controller state
    pub(crate) controller: AtaController,
    /// Image file path (only available with std feature)
    #[cfg(feature = "std")]
    pub(crate) image_path: Option<String>,
    /// The disk image, flat or volatile (Bochs `hdimage`), when a file backs
    /// the drive.
    #[cfg(feature = "std")]
    image: Option<DiskImage>,
    image_attachment: Option<Attachment>,
    image_error: Option<AtaTransferFault>,
    /// Raw disk/CD-ROM data for in-memory I/O (alloc path).
    #[cfg(feature = "alloc")]
    disk_data: Option<Vec<u8>>,
    /// Raw disk/CD-ROM data for read-only in-memory I/O (no-alloc path).
    disk_data_ref: Option<&'static [u8]>,
    /// ATAPI sense info
    pub(crate) sense: SenseInfo,
    /// ATAPI command tracking
    pub(crate) atapi: AtapiState,
    /// CD-ROM state
    pub(crate) cdrom: CdromState,
    #[cfg(feature = "qemu-state")]
    pub(crate) qemu_optical: QemuOpticalState,
    /// Media status_changed state machine (Bochs harddrv.h)
    /// 0 = no change, 1 = newly inserted (tray open sim), -1 = tray close sim
    pub(crate) status_changed: i32,
    /// IDENTIFY PACKET DEVICE response buffer
    pub(crate) id_drive: [u16; 256],
    /// Whether identify_atapi_drive() has been called
    pub(crate) identify_set: bool,
    /// Device number (0=master, 1=slave)
    pub(crate) device_num: u8,
    /// Logical sector the heads currently rest on — Bochs harddrv.h
    /// `curr_lsector`. Seed for the distance-proportional seek-time model
    /// (Bochs harddrv.cc start_seek). Media init sets it to the sector count
    /// (one past the last LBA), matching Bochs harddrv.cc init.
    pub(crate) curr_lsector: i64,
    /// Logical sector the active command targets — Bochs harddrv.h
    /// `next_lsector`. Advanced during ide_read_sector/ide_write_sector and
    /// committed to `curr_lsector` at command completion.
    pub(crate) next_lsector: i64,
    /// CD-ROM ISO image file (only available with std feature)
    #[cfg(feature = "std")]
    cdrom_file: Option<File>,
}

#[allow(clippy::new_without_default)]
impl AtaDrive {
    /// Create a new empty drive
    pub fn new() -> Self {
        Self {
            device_type: DeviceType::None,
            geometry: DriveGeometry::from_chs(0, 0, 0),
            model: [0; 40],
            model_len: 0,
            serial: [0; 20],
            serial_len: 0,
            firmware: [0; 8],
            firmware_len: 0,
            controller: AtaController::default(),
            #[cfg(feature = "std")]
            image_path: None,
            #[cfg(feature = "std")]
            image: None,
            image_attachment: None,
            image_error: None,
            #[cfg(feature = "alloc")]
            disk_data: None,
            disk_data_ref: None,
            sense: SenseInfo::default(),
            atapi: AtapiState::default(),
            cdrom: CdromState::default(),
            #[cfg(feature = "qemu-state")]
            qemu_optical: QemuOpticalState::default(),
            status_changed: 0,
            id_drive: [0u16; 256],
            identify_set: false,
            device_num: 0,
            curr_lsector: 0,
            next_lsector: 0,
            #[cfg(feature = "std")]
            cdrom_file: None,
        }
    }

    /// Create a hard disk drive
    pub fn create_disk(geometry: DriveGeometry) -> Self {
        let mut drive = Self {
            device_type: DeviceType::Disk,
            geometry,
            model: [0; 40],
            model_len: 0,
            serial: [0; 20],
            serial_len: 0,
            firmware: [0; 8],
            firmware_len: 0,
            controller: AtaController::default(),
            #[cfg(feature = "std")]
            image_path: None,
            #[cfg(feature = "std")]
            image: None,
            image_attachment: None,
            image_error: None,
            #[cfg(feature = "alloc")]
            disk_data: None,
            disk_data_ref: None,
            sense: SenseInfo::default(),
            atapi: AtapiState::default(),
            cdrom: CdromState::default(),
            #[cfg(feature = "qemu-state")]
            qemu_optical: QemuOpticalState::default(),
            status_changed: 0,
            id_drive: [0u16; 256],
            identify_set: false,
            device_num: 0,
            curr_lsector: 0,
            next_lsector: 0,
            #[cfg(feature = "std")]
            cdrom_file: None,
        };
        drive.set_model(b"RUSTY_BOX HARDDISK");
        drive.set_serial(b"RB000001");
        drive.set_firmware(b"1.0");
        drive
    }

    /// Create a CD-ROM drive
    pub fn create_cdrom() -> Self {
        let mut drive = Self {
            device_type: DeviceType::Cdrom,
            geometry: DriveGeometry::from_chs(0, 0, 0),
            model: [0; 40],
            model_len: 0,
            serial: [0; 20],
            serial_len: 0,
            firmware: [0; 8],
            firmware_len: 0,
            controller: AtaController::default(),
            #[cfg(feature = "std")]
            image_path: None,
            #[cfg(feature = "std")]
            image: None,
            image_attachment: None,
            image_error: None,
            #[cfg(feature = "alloc")]
            disk_data: None,
            disk_data_ref: None,
            sense: SenseInfo::default(),
            atapi: AtapiState::default(),
            cdrom: CdromState::default(),
            #[cfg(feature = "qemu-state")]
            qemu_optical: QemuOpticalState::default(),
            status_changed: 0,
            id_drive: [0u16; 256],
            identify_set: false,
            device_num: 0,
            curr_lsector: 0,
            next_lsector: 0,
            #[cfg(feature = "std")]
            cdrom_file: None,
        };
        // Bochs harddrv.cc config default: model "Generic 1234"; the ATAPI
        // IDENTIFY serial/firmware are fixed inside identify_ATAPI_drive.
        drive.set_model(b"Generic 1234");
        drive.set_serial(b"BXCD00000");
        drive.set_firmware(b"ALPHA1");
        drive
    }

    /// Set model name from bytes (truncated to 40 bytes).
    pub fn set_model(&mut self, s: &[u8]) {
        let len = s.len().min(40);
        self.model[..len].copy_from_slice(&s[..len]);
        self.model_len = len as u8;
    }

    /// Set serial number from bytes (truncated to 20 bytes).
    pub fn set_serial(&mut self, s: &[u8]) {
        let len = s.len().min(20);
        self.serial[..len].copy_from_slice(&s[..len]);
        self.serial_len = len as u8;
    }

    /// Set firmware revision from bytes (truncated to 8 bytes).
    pub fn set_firmware(&mut self, s: &[u8]) {
        let len = s.len().min(8);
        self.firmware[..len].copy_from_slice(&s[..len]);
        self.firmware_len = len as u8;
    }

    /// Get model name as a str slice.
    pub fn model_str(&self) -> &str {
        core::str::from_utf8(&self.model[..self.model_len as usize]).unwrap_or("")
    }

    /// Get serial number as a str slice.
    pub fn serial_str(&self) -> &str {
        core::str::from_utf8(&self.serial[..self.serial_len as usize]).unwrap_or("")
    }

    /// Get firmware revision as a str slice.
    pub fn firmware_str(&self) -> &str {
        core::str::from_utf8(&self.firmware[..self.firmware_len as usize]).unwrap_or("")
    }

    /// Get a read-only slice of the disk data, checking both ref and alloc paths.
    fn disk_slice(&self) -> Option<&[u8]> {
        if let Some(data) = self.disk_data_ref {
            return Some(data);
        }
        #[cfg(feature = "alloc")]
        if let Some(ref data) = self.disk_data {
            return Some(data.as_slice());
        }
        None
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn has_optical_medium(&self) -> bool {
        #[cfg(feature = "std")]
        if self.cdrom_file.is_some() {
            return true;
        }
        self.image_attachment.is_some() || self.disk_slice().is_some_and(|data| !data.is_empty())
    }

    /// Attach a CD-ROM ISO image (requires std feature)
    #[cfg(feature = "std")]
    pub fn attach_cdrom(&mut self, path: &str) -> std::io::Result<()> {
        let file = File::options().read(true).open(path)?;
        let size = file.metadata()?.len();
        let max_lba = (size / CDROM_SECTOR_SIZE as u64) as u32;

        tracing::debug!(
            "ATAPI: Attached CD-ROM '{}' ({} sectors, {} MB)",
            path,
            max_lba,
            size / (1024 * 1024)
        );

        self.image_path = Some(String::from(path));
        self.cdrom.ready = true;
        self.cdrom.max_lba = max_lba.saturating_sub(1);
        // Bochs harddrv.cc media init: curr_lba = capacity - 1 (heads parked
        // at the end of the disc) — the first seek distance depends on this.
        self.cdrom.curr_lba = self.cdrom.max_lba;
        self.cdrom_file = Some(file);
        // Bochs cdrom_status_handler (harddrv.cc) sets status_changed=1
        // when media is inserted, so kernel sees a media-change event on first probe
        self.status_changed = 1;
        Ok(())
    }

    /// Attach a disk image file the guest writes in place (Bochs `flat`).
    #[cfg(feature = "std")]
    pub fn attach_image(&mut self, path: &str) -> std::io::Result<()> {
        use rusty_box_bximage::disk::DiskAccess;
        use rusty_box_bximage::files::{self, FileImage, ImageSelection};
        let image = files::open_as(
            Path::new(path),
            DiskAccess::ReadWrite,
            ImageSelection::DetectWithRawFallback,
        )
        .map_err(std::io::Error::other)?;
        match image {
            FileImage::Raw(file) => self.attach_opened(path, DiskImage::Flat(file)),
            FileImage::Qcow2(disk) => {
                self.install_image_attachment(disk);
                Ok(())
            }
        }
    }

    /// Attach a disk image file the guest can write but never changes (Bochs
    /// `volatile`): the image is opened read-only and every sector written
    /// goes to a journal placed as `journal` says, removed when the drive
    /// closes.
    #[cfg(feature = "std")]
    pub fn attach_volatile_image(&mut self, path: &str, journal: &Journal) -> std::io::Result<()> {
        self.attach_volatile(VolatileDisk::open(path, journal)?)
    }

    /// Attach a volatile disk already open, or taken back from another drive
    /// ([`Self::take_volatile`]): its journal, and what the guest wrote to
    /// it, come with it.
    #[cfg(feature = "std")]
    pub fn attach_volatile(&mut self, disk: VolatileDisk) -> std::io::Result<()> {
        let VolatileDisk { image, path } = disk;
        self.attach_opened(&path, DiskImage::Volatile(image))
    }

    /// The drive's volatile disk, journal and all, taken back from it; the
    /// drive is left with no image. `None` for a drive whose image is not
    /// volatile, which keeps it.
    #[cfg(feature = "std")]
    pub fn take_volatile(&mut self) -> Option<VolatileDisk> {
        match self.image.take() {
            Some(DiskImage::Volatile(image)) => Some(VolatileDisk {
                image,
                path: self.image_path.take().unwrap_or_default(),
            }),
            other => {
                self.image = other;
                None
            }
        }
    }

    /// The part of attaching an image every mode shares: its sector count,
    /// its path, and the seek model's starting place. An image whose size
    /// cannot be read is not attached.
    #[cfg(feature = "std")]
    fn attach_opened(&mut self, path: &str, image: DiskImage) -> std::io::Result<()> {
        let size = image.size()?;
        self.replace_disk_backing(SectorCount::new(size / SECTOR_SIZE as u64));

        tracing::debug!(
            "ATA: Attached image '{}' ({} sectors, {} MB)",
            path,
            self.geometry.total_sectors,
            size / (1024 * 1024)
        );
        // Bochs harddrv.cc init compares the configured geometry with the
        // image. A geometry larger than the image is kept (D24): the sectors
        // past it are refused as each is addressed.
        let geometry_bytes = u64::from(self.geometry.cylinders)
            * u64::from(self.geometry.heads)
            * u64::from(self.geometry.sectors_per_track)
            * SECTOR_SIZE as u64;
        match geometry_bytes.cmp(&size) {
            core::cmp::Ordering::Greater => tracing::warn!(
                "ATA: geometry {}/{}/{} describes {} bytes, more than '{}' holds ({} bytes): \
                 sectors past the image are refused when addressed",
                self.geometry.cylinders,
                self.geometry.heads,
                self.geometry.sectors_per_track,
                geometry_bytes,
                path,
                size
            ),
            core::cmp::Ordering::Less => {
                tracing::info!("ATA: extra data outside of CHS address range in '{}'", path)
            }
            core::cmp::Ordering::Equal => {}
        }

        self.image_path = Some(String::from(path));
        self.image = Some(image);
        Ok(())
    }

    /// Attach disk data directly (alloc path).
    #[cfg(feature = "alloc")]
    pub fn attach_data(&mut self, data: Vec<u8>) {
        self.replace_disk_backing(SectorCount::new(data.len() as u64 / SECTOR_SIZE as u64));
        tracing::debug!(
            "ATA: Attached disk data ({} sectors, {} KB)",
            self.geometry.total_sectors,
            data.len() / 1024
        );
        self.disk_data = Some(data);
    }

    /// Attach disk data as a static ref (no-alloc path).
    pub fn attach_data_ref(&mut self, data: &'static [u8]) {
        self.replace_disk_backing(SectorCount::new(data.len() as u64 / SECTOR_SIZE as u64));
        tracing::debug!(
            "ATA: Attached disk data ref ({} sectors, {} KB)",
            self.geometry.total_sectors,
            data.len() / 1024
        );
        self.disk_data_ref = Some(data);
    }

    /// Attach CD-ROM ISO data directly (alloc path).
    #[cfg(feature = "alloc")]
    pub fn attach_cdrom_data(&mut self, data: Vec<u8>) {
        let size = data.len() as u64;
        let max_lba = (size / CDROM_SECTOR_SIZE as u64) as u32;
        tracing::debug!(
            "ATAPI: Attached CD-ROM data ({} sectors, {} MB)",
            max_lba,
            size / (1024 * 1024)
        );
        self.cdrom.ready = true;
        self.cdrom.max_lba = max_lba.saturating_sub(1);
        // Bochs harddrv.cc media init: curr_lba = capacity - 1
        self.cdrom.curr_lba = self.cdrom.max_lba;
        self.status_changed = 1;
        self.disk_data = Some(data);
    }

    /// Attach CD-ROM ISO data as a static ref (no-alloc path).
    pub fn attach_cdrom_data_ref(&mut self, data: &'static [u8]) {
        let size = data.len() as u64;
        let max_lba = (size / CDROM_SECTOR_SIZE as u64) as u32;
        tracing::debug!(
            "ATAPI: Attached CD-ROM data ref ({} sectors, {} MB)",
            max_lba,
            size / (1024 * 1024)
        );
        self.cdrom.ready = true;
        self.cdrom.max_lba = max_lba.saturating_sub(1);
        // Bochs harddrv.cc media init: curr_lba = capacity - 1
        self.cdrom.curr_lba = self.cdrom.max_lba;
        self.status_changed = 1;
        self.disk_data_ref = Some(data);
    }

    /// Read a single 2048-byte CD-ROM data block at the given LBA.
    /// Prefers in-memory data if available, falls back to file I/O.
    fn read_cdrom_block(&mut self, lba: u32, buf: &mut [u8]) -> bool {
        self.read_cdrom_block_sized(lba, buf, CDROM_SECTOR_SIZE)
    }

    /// Read a CD-ROM block using Bochs `cdrom_base_c::read_block` sizing.
    ///
    /// `block_size == 2048` returns the ISO data frame. `block_size == 2352`
    /// synthesizes a raw sector header/sync area and places the 2048-byte ISO
    /// data frame at byte 16, matching `cpp_orig/bochs/iodev/hdimage/cdrom.cc`.
    fn read_cdrom_block_sized(&mut self, lba: u32, buf: &mut [u8], block_size: usize) -> bool {
        let payload_offset = match block_size {
            CDROM_SECTOR_SIZE => {
                if buf.len() < CDROM_SECTOR_SIZE {
                    return false;
                }
                0
            }
            2352 => {
                if buf.len() < 2352 {
                    return false;
                }
                buf[..2352].fill(0);
                buf[1..11].fill(0xFF);
                let raw_block = u64::from(lba) + 150;
                buf[12] = ((raw_block / 75) / 60) as u8;
                buf[13] = ((raw_block / 75) % 60) as u8;
                buf[14] = (raw_block % 75) as u8;
                buf[15] = 0x01;
                16
            }
            _ => return false,
        };
        let payload_end = payload_offset + CDROM_SECTOR_SIZE;

        if let Some(image) = self.image_attachment.as_mut() {
            let offset = GuestOffset::from_bytes(u64::from(lba) * CDROM_SECTOR_SIZE as u64);
            let result = image.read(offset, &mut buf[payload_offset..payload_end]);
            return self.record_disk_result(result.map_err(AtaTransferFault::from));
        }

        // In-memory path (UEFI, WASM, or attach_cdrom_data)
        if let Some(data) = self.disk_slice() {
            let offset = lba as usize * CDROM_SECTOR_SIZE;
            let end = offset + CDROM_SECTOR_SIZE;
            if end > data.len() {
                return false;
            }
            buf[payload_offset..payload_end].copy_from_slice(&data[offset..end]);
            return true;
        }
        // File I/O path
        #[cfg(feature = "std")]
        {
            let offset = lba as u64 * CDROM_SECTOR_SIZE as u64;
            let file = match self.cdrom_file.as_mut() {
                Some(f) => f,
                None => return false,
            };
            if let Err(error) = file.seek(SeekFrom::Start(offset)) {
                tracing::warn!("CD-ROM: seek to block {lba} failed: {error}");
                return false;
            }
            if let Err(error) = file.read_exact(&mut buf[payload_offset..payload_end]) {
                tracing::warn!(
                    "CD-ROM: read of block {lba} failed: {error} ({:?})",
                    error.kind()
                );
                return false;
            }
            return true;
        }
        #[cfg(not(feature = "std"))]
        false
    }

    /// Read multiple consecutive CD-ROM blocks.
    /// Returns the number of blocks successfully read.
    /// Prefers in-memory data if available, falls back to file I/O.
    fn read_cdrom_blocks(&mut self, start_lba: u32, count: usize, buf: &mut [u8]) -> usize {
        let total_bytes = count * CDROM_SECTOR_SIZE;
        if buf.len() < total_bytes {
            return 0;
        }
        if let Some(image) = self.image_attachment.as_mut() {
            let offset = GuestOffset::from_bytes(u64::from(start_lba) * CDROM_SECTOR_SIZE as u64);
            let result = image.read(offset, &mut buf[..total_bytes]);
            return if self.record_disk_result(result.map_err(AtaTransferFault::from)) {
                count
            } else {
                0
            };
        }
        // In-memory path
        if let Some(data) = self.disk_slice() {
            let offset = start_lba as usize * CDROM_SECTOR_SIZE;
            let end = offset + total_bytes;
            if end > data.len() {
                return 0;
            }
            buf[..total_bytes].copy_from_slice(&data[offset..end]);
            return count;
        }
        // File I/O path
        #[cfg(feature = "std")]
        {
            let offset = start_lba as u64 * CDROM_SECTOR_SIZE as u64;
            let file = match self.cdrom_file.as_mut() {
                Some(f) => f,
                None => return 0,
            };
            if file.seek(SeekFrom::Start(offset)).is_err() {
                return 0;
            }
            match file.read_exact(&mut buf[..total_bytes]) {
                Ok(()) => return count,
                Err(_) => return 0,
            }
        }
        #[cfg(not(feature = "std"))]
        0
    }

    /// Fill the IDENTIFY PACKET DEVICE response — word-for-word port of Bochs
    /// harddrv.cc `identify_ATAPI_drive`.
    fn identify_atapi_drive(&mut self, bmdma_present: bool) {
        self.id_drive = [0u16; 256];

        // Removable CDROM, 50us response, 12 byte packets
        self.id_drive[0] = (2 << 14) | (5 << 8) | (1 << 7) | (2 << 5);

        // Words 10-19: serial "BXCD00000" space-padded; Bochs stores the RAW
        // device number byte (0/1, not ASCII) at position 8.
        let mut serial = *b"BXCD00000           "; // 20 chars
        serial[8] = self.device_num;
        for i in 0..10 {
            self.id_drive[10 + i] = ((serial[i * 2] as u16) << 8) | serial[i * 2 + 1] as u16;
        }

        // Words 23-26: firmware "ALPHA1  "
        let fw = b"ALPHA1  ";
        for i in 0..4 {
            self.id_drive[23 + i] = ((fw[i * 2] as u16) << 8) | fw[i * 2 + 1] as u16;
        }

        // Words 27-46: model, space-padded to 40 chars (Bochs BX_SELECTED_MODEL)
        let mut model = [b' '; 40];
        let len = usize::from(self.model_len).min(40);
        model[..len].copy_from_slice(&self.model[..len]);
        for i in 0..20 {
            self.id_drive[27 + i] = ((model[i * 2] as u16) << 8) | model[i * 2 + 1] as u16;
        }

        self.id_drive[47] = 0;
        self.id_drive[48] = 1; // 32 bits access

        // LBA always; DMA capability only with BM-DMA present
        self.id_drive[49] = if bmdma_present {
            (1 << 9) | (1 << 8)
        } else {
            1 << 9
        };

        self.id_drive[53] = 3; // words 64-70, 54-58 valid

        // Word 63: multiword DMA — Bochs always folds mdma_mode into bits 15-8
        if bmdma_present {
            self.id_drive[63] = 0x07 | ((self.controller.mdma_mode as u16) << 8);
        } else {
            self.id_drive[63] = 0;
        }

        self.id_drive[64] = 0x0001; // PIO
        self.id_drive[65] = 0x00B4;
        self.id_drive[66] = 0x00B4;
        self.id_drive[67] = 0x012C;
        self.id_drive[68] = 0x00B4;

        self.id_drive[71] = 30; // faked
        self.id_drive[72] = 30; // faked

        self.id_drive[80] = 0x1E; // supports up to ATA/ATAPI-4
        // Words 81-88: 0 — ATAPI advertises NO Ultra DMA (Bochs sets 88 = 0)

        self.identify_set = true;
    }

    /// Initialize `num_sectors` from the `sector_count` register.
    ///
    /// Matches Bochs `lba48_transform()` (harddrv.cc).
    /// Called at the start of every READ/WRITE/VERIFY command to set up the
    /// internal transfer counter.
    ///
    /// In the ATA spec, a sector count of 0 means 256 sectors (for 28-bit commands)
    /// or 65536 sectors (for 48-bit LBA48 commands). We only support 28-bit LBA,
    /// so `num_sectors = sector_count` or 256 if `sector_count == 0`.
    fn lba48_transform(&mut self, lba48: bool) {
        self.controller.lba48 = lba48;
        if !lba48 {
            // 28-bit mode: 0 means 256 sectors
            if self.controller.sector_count == 0 {
                self.controller.num_sectors = 256;
            } else {
                self.controller.num_sectors = self.controller.sector_count as u32;
            }
        } else {
            // 48-bit mode: use HOB (High Order Byte) nsector
            if self.controller.sector_count == 0 && self.controller.hob.nsector == 0 {
                self.controller.num_sectors = 65536;
            } else {
                self.controller.num_sectors = ((self.controller.hob.nsector as u32) << 8)
                    | self.controller.sector_count as u32;
            }
        }
    }

    /// Advance CHS/LBA registers to the next sector and decrement counters.
    ///
    /// Called after each sector is successfully read from or written to disk.
    /// Matches Bochs `increment_address()` (harddrv.cc).
    ///
    /// In **LBA mode**: increments the 28-bit LBA value spread across
    /// `sector_no` (bits 7:0), `cylinder_no` (bits 23:8), and `head_no` (bits 27:24).
    ///
    /// In **CHS mode**: increments sector number. If it exceeds sectors_per_track,
    /// wraps to sector 1 and increments head. If head exceeds max, wraps to head 0
    /// and increments cylinder.
    ///
    /// Both `sector_count` (the visible register) and `num_sectors` (the internal
    /// counter) are decremented. The transfer is complete when `num_sectors` reaches 0.
    fn increment_address(&mut self) {
        self.controller.sector_count = self.controller.sector_count.wrapping_sub(1);
        self.controller.num_sectors = self.controller.num_sectors.wrapping_sub(1);

        if self.controller.lba_mode {
            if !self.controller.lba48 {
                // LBA28: increment the 28-bit LBA value stored across registers
                let logical_sector = self.get_lba() as u64 + 1;
                self.controller.head_no = ((logical_sector >> 24) & 0xF) as u8;
                self.controller.cylinder_no = ((logical_sector >> 8) & 0xFFFF) as u16;
                self.controller.sector_no = (logical_sector & 0xFF) as u8;
            } else {
                // LBA48: update both current and HOB registers (Bochs harddrv.cc)
                let curr_lba = ((self.controller.hob.hcyl as u64) << 40)
                    | ((self.controller.hob.lcyl as u64) << 32)
                    | ((self.controller.hob.sector as u64) << 24)
                    | ((self.controller.cylinder_no as u64) << 8)
                    | (self.controller.sector_no as u64);
                let next_lba = curr_lba + 1;
                self.controller.hob.hcyl = ((next_lba >> 40) & 0xFF) as u8;
                self.controller.hob.lcyl = ((next_lba >> 32) & 0xFF) as u8;
                self.controller.hob.sector = ((next_lba >> 24) & 0xFF) as u8;
                self.controller.cylinder_no = ((next_lba >> 8) & 0xFFFF) as u16;
                self.controller.sector_no = (next_lba & 0xFF) as u8;
            }
        } else {
            // CHS mode: increment sector, wrap to next head/cylinder
            self.controller.sector_no += 1;
            if self.controller.sector_no > self.geometry.sectors_per_track {
                self.controller.sector_no = 1;
                self.controller.head_no += 1;
                if self.controller.head_no >= self.geometry.heads {
                    self.controller.head_no = 0;
                    self.controller.cylinder_no = self.controller.cylinder_no.wrapping_add(1);
                    // Bochs harddrv.cc increment_address: cylinder_no is Bit16u,
                    // hdimage->cylinders is unsigned; comparison promotes the register.
                    if u32::from(self.controller.cylinder_no) >= self.geometry.cylinders {
                        self.controller.cylinder_no = (self.geometry.cylinders - 1) as u16;
                    }
                }
            }
        }
    }

    fn replace_disk_backing(&mut self, sectors: SectorCount) {
        self.image_attachment = None;
        self.image_error = None;
        self.disk_data_ref = None;
        #[cfg(feature = "alloc")]
        {
            self.disk_data = None;
        }
        #[cfg(feature = "std")]
        {
            self.image = None;
            self.image_path = None;
        }

        // Bochs seeds the first seek from one sector past the last LBA.
        self.geometry.total_sectors = sectors.count();
        self.curr_lsector = sectors.count() as i64;
        self.next_lsector = 0;
    }

    fn install_image_attachment(&mut self, disk: Attachment) {
        self.replace_disk_backing(disk.capacity().sectors());
        self.image_attachment = Some(disk);
    }

    #[cfg(feature = "std")]
    pub(crate) fn uses_image_attachment(&self) -> bool {
        self.image_attachment.is_some()
            || matches!(&self.image, Some(DiskImage::Volatile(disk)) if disk.is_qcow2())
    }

    #[cfg(feature = "std")]
    pub(crate) fn image_attachment(&self) -> Option<&Attachment> {
        self.image_attachment.as_ref()
    }

    #[cfg(feature = "std")]
    pub(crate) fn image_attachment_mut(&mut self) -> Option<&mut Attachment> {
        self.image_attachment.as_mut()
    }

    #[cfg(feature = "std")]
    pub(crate) fn uses_legacy_disk_file(&self) -> bool {
        self.image.is_some()
    }

    fn out_of_disk(&self) -> AtaTransferFault {
        AtaTransferFault::OutsideDisk {
            lba: Lba::new(self.current_lba()),
            capacity: rusty_box_bximage::disk::SectorCount::new(self.geometry.total_sectors),
        }
    }

    fn transfer_attached(&mut self, transfer: ImageTransfer) -> Result<(), AtaTransferFault> {
        let sector_count = self.controller.buffer_size / SECTOR_SIZE;
        for index in 0..sector_count {
            let lba = self
                .calculate_logical_address()
                .and_then(|sector| u64::try_from(sector).ok())
                .ok_or_else(|| self.out_of_disk())?;
            let at = GuestOffset::from_lba(Lba::new(lba)).map_err(AttachmentError::Address)?;
            let disk = self
                .image_attachment
                .as_mut()
                .ok_or(AtaTransferFault::MissingDisk)?;
            let start = index * SECTOR_SIZE;
            let sector = &mut self.controller.buffer[start..start + SECTOR_SIZE];
            match transfer {
                ImageTransfer::Read => disk.read(at, sector)?,
                ImageTransfer::Write => disk.write(at, sector)?,
            }
            self.increment_address();
            self.next_lsector = lba as i64 + i64::from(self.controller.lba_mode);
        }
        Ok(())
    }

    fn flush_disk(&mut self) -> Result<(), AtaTransferFault> {
        if let Some(disk) = self.image_attachment.as_mut() {
            disk.flush()?;
        }

        #[cfg(feature = "std")]
        if let Some(image) = self.image.as_mut() {
            image
                .sync()
                .map_err(|source| AtaTransferFault::FileFlush { source })?;
        }
        Ok(())
    }

    // Retain the host fault and return the guest command's completion status.
    fn transfer_for_guest(&mut self, transfer: ImageTransfer) -> bool {
        let result = match transfer {
            ImageTransfer::Read => self.ide_read_sector(),
            ImageTransfer::Write => self.ide_write_sector(),
        };
        self.record_disk_result(result)
    }

    fn record_disk_result(&mut self, result: Result<(), AtaTransferFault>) -> bool {
        match result {
            Ok(()) => true,
            Err(fault) => {
                self.image_error = Some(fault);
                false
            }
        }
    }

    /// Read one or more sectors into the controller buffer from the disk image.
    ///
    /// Matches Bochs `ide_read_sector()` (harddrv.cc).
    ///
    /// Prefers in-memory data if available, falls back to file I/O.
    fn ide_read_sector(&mut self) -> Result<(), AtaTransferFault> {
        if self.image_attachment.is_some() {
            return self.transfer_attached(ImageTransfer::Read);
        }

        let sector_count = self.controller.buffer_size / SECTOR_SIZE;
        let mut buf_offset = 0;

        // In-memory path — try disk_data_ref first (no borrow conflict since it's &'static).
        if let Some(data) = self.disk_data_ref {
            for _ in 0..sector_count {
                let lba = self.current_lba();
                let Some(disk_offset) = Self::memory_disk_offset(lba) else {
                    return Err(self.out_of_disk());
                };

                if disk_offset
                    .checked_add(SECTOR_SIZE)
                    .is_none_or(|end| end > data.len())
                {
                    return Err(self.out_of_disk());
                }

                self.controller.buffer[buf_offset..buf_offset + SECTOR_SIZE]
                    .copy_from_slice(&data[disk_offset..disk_offset + SECTOR_SIZE]);

                tracing::trace!("ATA: read LBA {}", lba);
                self.increment_address();
                // Bochs harddrv.cc increment_address: the tracked logical
                // sector advances only in LBA mode; a CHS batch leaves
                // next_lsector at the final sector's own address.
                self.next_lsector = if self.controller.lba_mode {
                    lba as i64 + 1
                } else {
                    lba as i64
                };
                buf_offset += SECTOR_SIZE;
            }

            tracing::trace!(
                "ATA: ide_read_sector: read {} sector(s), num_sectors remaining={}",
                sector_count,
                self.controller.num_sectors
            );
            return Ok(());
        }

        // Alloc in-memory path — Vec<u8>
        #[cfg(feature = "alloc")]
        if self.disk_data.is_some() {
            for _ in 0..sector_count {
                let lba = self.current_lba();
                let Some(disk_offset) = Self::memory_disk_offset(lba) else {
                    return Err(self.out_of_disk());
                };
                // Re-borrowed each iteration because the loop mutates `self`
                // between them; a read with no image behind it fails the same
                // way a short one does.
                let Some(data) = self.disk_data.as_ref() else {
                    return Err(AtaTransferFault::MissingDisk);
                };

                if disk_offset
                    .checked_add(SECTOR_SIZE)
                    .is_none_or(|end| end > data.len())
                {
                    return Err(self.out_of_disk());
                }

                self.controller.buffer[buf_offset..buf_offset + SECTOR_SIZE]
                    .copy_from_slice(&data[disk_offset..disk_offset + SECTOR_SIZE]);

                tracing::trace!("ATA: read LBA {}", lba);
                self.increment_address();
                // Bochs harddrv.cc increment_address: the tracked logical
                // sector advances only in LBA mode; a CHS batch leaves
                // next_lsector at the final sector's own address.
                self.next_lsector = if self.controller.lba_mode {
                    lba as i64 + 1
                } else {
                    lba as i64
                };
                buf_offset += SECTOR_SIZE;
            }

            tracing::trace!(
                "ATA: ide_read_sector: read {} sector(s), num_sectors remaining={}",
                sector_count,
                self.controller.num_sectors
            );
            return Ok(());
        }

        // File I/O path
        #[cfg(feature = "std")]
        {
            for _ in 0..sector_count {
                // Bochs harddrv.cc ide_read_sector: every sector's address is
                // checked (calculate_logical_address); one past the disk
                // aborts the command.
                let Some(lba) = self
                    .calculate_logical_address()
                    .and_then(|sector| u64::try_from(sector).ok())
                else {
                    return Err(self.out_of_disk());
                };
                let Some(image) = self.image.as_mut() else {
                    return Err(AtaTransferFault::MissingDisk);
                };
                match image.read_sector(
                    lba,
                    &mut self.controller.buffer[buf_offset..buf_offset + SECTOR_SIZE],
                ) {
                    Ok(()) => {}
                    Err(source) => {
                        return Err(AtaTransferFault::FileRead {
                            lba: Lba::new(lba),
                            source,
                        });
                    }
                }

                tracing::trace!("ATA: read LBA {}", lba);

                self.increment_address();
                // Bochs harddrv.cc increment_address: the tracked logical
                // sector advances only in LBA mode; a CHS batch leaves
                // next_lsector at the final sector's own address.
                self.next_lsector = if self.controller.lba_mode {
                    lba as i64 + 1
                } else {
                    lba as i64
                };
                buf_offset += SECTOR_SIZE;
            }

            tracing::trace!(
                "ATA: ide_read_sector: read {} sector(s), num_sectors remaining={}",
                sector_count,
                self.controller.num_sectors
            );
            return Ok(());
        }

        #[cfg(not(feature = "std"))]
        Err(AtaTransferFault::MissingDisk)
    }

    /// Write buffer_size/512 sectors from controller buffer to disk at current register position.
    /// Matches Bochs ide_write_sector() (harddrv.cc).
    ///
    /// Prefers in-memory data if available, falls back to file I/O.
    fn ide_write_sector(&mut self) -> Result<(), AtaTransferFault> {
        if self.image_attachment.is_some() {
            return self.transfer_attached(ImageTransfer::Write);
        }

        let sector_count = self.controller.buffer_size / SECTOR_SIZE;
        #[cfg(any(feature = "alloc", feature = "std"))]
        let mut buf_offset = 0;

        // In-memory alloc path — mutable Vec<u8>
        #[cfg(feature = "alloc")]
        if self.disk_data.is_some() {
            for _ in 0..sector_count {
                let lba = self.current_lba();
                let Some(disk_offset) = Self::memory_disk_offset(lba) else {
                    return Err(self.out_of_disk());
                };
                // Re-borrowed each iteration because the loop mutates `self`
                // between them; a write with no image behind it fails the
                // same way one past the end does.
                let Some(data) = self.disk_data.as_mut() else {
                    return Err(AtaTransferFault::MissingDisk);
                };

                if disk_offset
                    .checked_add(SECTOR_SIZE)
                    .is_none_or(|end| end > data.len())
                {
                    return Err(self.out_of_disk());
                }

                data[disk_offset..disk_offset + SECTOR_SIZE]
                    .copy_from_slice(&self.controller.buffer[buf_offset..buf_offset + SECTOR_SIZE]);

                self.increment_address();
                // Bochs harddrv.cc increment_address: the tracked logical
                // sector advances only in LBA mode; a CHS batch leaves
                // next_lsector at the final sector's own address.
                self.next_lsector = if self.controller.lba_mode {
                    lba as i64 + 1
                } else {
                    lba as i64
                };
                buf_offset += SECTOR_SIZE;
            }

            return Ok(());
        }

        // Read-only ref path — silently succeed without persisting
        if self.disk_data_ref.is_some() {
            for _ in 0..sector_count {
                let lba = self.current_lba();
                self.increment_address();
                // Bochs harddrv.cc increment_address: LBA-mode-only advance
                self.next_lsector = if self.controller.lba_mode {
                    lba as i64 + 1
                } else {
                    lba as i64
                };
            }
            return Ok(());
        }

        // File I/O path
        #[cfg(feature = "std")]
        {
            for _ in 0..sector_count {
                // Bochs harddrv.cc ide_write_sector: every sector's address
                // is checked (calculate_logical_address); one past the disk
                // aborts the command, so a flat image never grows.
                let Some(lba) = self
                    .calculate_logical_address()
                    .and_then(|sector| u64::try_from(sector).ok())
                else {
                    return Err(self.out_of_disk());
                };
                let Some(image) = self.image.as_mut() else {
                    return Err(AtaTransferFault::MissingDisk);
                };
                // A volatile image routes the write to its journal; nothing
                // here reaches the image file itself.
                match image.write_sector(
                    lba,
                    &self.controller.buffer[buf_offset..buf_offset + SECTOR_SIZE],
                ) {
                    Ok(()) => {}
                    Err(source) => {
                        return Err(AtaTransferFault::FileWrite {
                            lba: Lba::new(lba),
                            source,
                        });
                    }
                }

                self.increment_address();
                // Bochs harddrv.cc increment_address: the tracked logical
                // sector advances only in LBA mode; a CHS batch leaves
                // next_lsector at the final sector's own address.
                self.next_lsector = if self.controller.lba_mode {
                    lba as i64 + 1
                } else {
                    lba as i64
                };
                buf_offset += SECTOR_SIZE;
            }

            let Some(image) = self.image.as_mut() else {
                return Err(AtaTransferFault::MissingDisk);
            };
            return image
                .flush()
                .map_err(|source| AtaTransferFault::FileFlush { source });
        }

        #[cfg(not(feature = "std"))]
        Err(AtaTransferFault::MissingDisk)
    }

    /// Fill identify buffer
    fn fill_identify_buffer(&mut self, bmdma_present: bool) {
        let buf = &mut self.controller.buffer;
        buf.fill(0);

        // Word 0: General configuration
        buf[0] = 0x40; // Fixed drive
        buf[1] = 0x00;

        // Word 1: Number of cylinders in default translation mode.
        // Bochs harddrv.cc identify_drive: if the physical cylinder count exceeds
        // 16383, this word (and the current-CHS word 54) is clamped to 16383.
        let cyls = self.geometry.cylinders.min(16383);
        buf[2] = (cyls & 0xFF) as u8;
        buf[3] = (cyls >> 8) as u8;

        // Word 3: Number of heads
        buf[6] = self.geometry.heads;
        buf[7] = 0;

        // Word 4: Unformatted bytes per track (sect_size * spt)
        let bytes_per_track = SECTOR_SIZE as u16 * self.geometry.sectors_per_track as u16;
        buf[8] = (bytes_per_track & 0xFF) as u8;
        buf[9] = (bytes_per_track >> 8) as u8;

        // Word 5: Unformatted bytes per sector (sect_size = 512) — used as blksize by BIOS
        buf[10] = (SECTOR_SIZE & 0xFF) as u8;
        buf[11] = ((SECTOR_SIZE >> 8) & 0xFF) as u8;

        // Word 6: Sectors per track
        buf[12] = self.geometry.sectors_per_track;
        buf[13] = 0;

        // Words 10-19: Serial number (20 ASCII chars)
        let serial_bytes = &self.serial[..self.serial_len as usize];
        for i in 0..10 {
            let idx = 20 + i * 2;
            if i * 2 < serial_bytes.len() {
                buf[idx + 1] = serial_bytes[i * 2];
            } else {
                buf[idx + 1] = b' ';
            }
            if i * 2 + 1 < serial_bytes.len() {
                buf[idx] = serial_bytes[i * 2 + 1];
            } else {
                buf[idx] = b' ';
            }
        }

        // Word 20: buffer type (3 = dual-ported multi-sector with read caching)
        buf[40] = 3;
        buf[41] = 0;

        // Word 21: buffer size in 512-byte increments (512 = 256kB cache)
        buf[42] = 0x00;
        buf[43] = 0x02; // 0x0200 = 512

        // Word 22: # of ECC bytes available on read/write long commands
        buf[44] = 4;
        buf[45] = 0;

        // Words 23-26: Firmware revision (8 ASCII chars)
        let fw_bytes = &self.firmware[..self.firmware_len as usize];
        for i in 0..4 {
            let idx = 46 + i * 2;
            if i * 2 < fw_bytes.len() {
                buf[idx + 1] = fw_bytes[i * 2];
            } else {
                buf[idx + 1] = b' ';
            }
            if i * 2 + 1 < fw_bytes.len() {
                buf[idx] = fw_bytes[i * 2 + 1];
            } else {
                buf[idx] = b' ';
            }
        }

        // Words 27-46: Model number (40 ASCII chars)
        let model_bytes = &self.model[..self.model_len as usize];
        for i in 0..20 {
            let idx = 54 + i * 2;
            if i * 2 < model_bytes.len() {
                buf[idx + 1] = model_bytes[i * 2];
            } else {
                buf[idx + 1] = b' ';
            }
            if i * 2 + 1 < model_bytes.len() {
                buf[idx] = model_bytes[i * 2 + 1];
            } else {
                buf[idx] = b' ';
            }
        }

        // Word 47: Maximum sectors per multiple command
        buf[94] = 16;
        buf[95] = 0x00; // Bochs: id_drive[47] = MAX_MULTIPLE_SECTORS = 16 (high byte must be 0x00)

        // Word 48: PIO32 support (1 = 32-bit PIO supported)
        buf[96] = 0x01;
        buf[97] = 0x00;

        // Word 49: Capabilities — bit 9 LBA, bit 8 DMA when BM-DMA present.
        // Bochs harddrv.cc identify_drive: id_drive[49] gated on bmdma_present().
        buf[98] = 0x00;
        buf[99] = if bmdma_present { 0x03 } else { 0x02 };

        // Word 51: PIO data transfer cycle timing mode (0x0200 = mode 2)
        buf[102] = 0x00;
        buf[103] = 0x02;

        // Word 52: DMA data transfer cycle timing mode (0x0200 = mode 2)
        buf[104] = 0x00;
        buf[105] = 0x02;

        // Word 53: Field validity
        buf[106] = 0x07;
        buf[107] = 0x00;

        // Word 54-56: Current CHS
        buf[108] = (cyls & 0xFF) as u8;
        buf[109] = (cyls >> 8) as u8;
        buf[110] = self.geometry.heads;
        buf[111] = 0;
        buf[112] = self.geometry.sectors_per_track;
        buf[113] = 0;

        // Word 57-58: Current capacity in sectors
        let total = self.geometry.total_sectors;
        buf[114] = (total & 0xFF) as u8;
        buf[115] = ((total >> 8) & 0xFF) as u8;
        buf[116] = ((total >> 16) & 0xFF) as u8;
        buf[117] = ((total >> 24) & 0xFF) as u8;

        // Word 59: Multiple sector setting (Bochs harddrv.cc)
        // Low byte = current multiple sector count, bit 8 = valid if multiple mode active
        if self.controller.multiple_sectors > 0 {
            let w59 = 0x0100u16 | self.controller.multiple_sectors as u16;
            buf[118] = (w59 & 0xFF) as u8;
            buf[119] = (w59 >> 8) as u8;
        }

        // Word 60-61: Total addressable sectors (LBA)
        buf[120] = (total & 0xFF) as u8;
        buf[121] = ((total >> 8) & 0xFF) as u8;
        buf[122] = ((total >> 16) & 0xFF) as u8;
        buf[123] = ((total >> 24) & 0xFF) as u8;

        // Word 63: multiword DMA modes — low byte supported (0-2), high byte
        // active. Bochs harddrv.cc identify_drive: gated on bmdma_present().
        if bmdma_present {
            buf[126] = 0x07;
            buf[127] = self.controller.mdma_mode;
        }

        // Word 64: PIO modes supported (0 = none beyond PIO2)
        // (buf[128-129] = 0 from fill)

        // Words 65-68: PIO/DMA cycle time in nanoseconds (120 ns each)
        buf[130] = 120;
        buf[131] = 0x00;
        buf[132] = 120;
        buf[133] = 0x00;
        buf[134] = 120;
        buf[135] = 0x00;
        buf[136] = 120;
        buf[137] = 0x00;

        // Word 80: Major ATA version number (Bochs harddrv.cc)
        // Bits 1-6: ATA-1 through ATA-6 supported
        buf[160] = 0x7E; // supports ATA-1 through ATA-6
        buf[161] = 0x00;

        // Word 82: Command set supported 1 (Bochs harddrv.cc)
        // Bit 14: NOP supported, bit 5: write cache, bit 4: packet, bit 0: SMART
        buf[164] = 0x00;
        buf[165] = 0x40; // NOP supported

        // Word 83: Command set supported 2 (Bochs harddrv.cc)
        // Bit 14: must be ONE, bit 13: FLUSH CACHE EXT, bit 12: FLUSH CACHE, bit 10: 48-bit LBA
        // = (1<<14)|(1<<13)|(1<<12)|(1<<10) = 0x7400
        buf[166] = 0x00;
        buf[167] = 0x74;

        // Word 84: Command set/feature supported extension (Bochs harddrv.cc)
        // Bit 14: must be 1
        buf[168] = 0x00;
        buf[169] = 0x40;

        // Word 85: Command set enabled 1 (Bochs harddrv.cc)
        buf[170] = 0x00;
        buf[171] = 0x40; // NOP enabled

        // Word 86: Command set enabled 2 (Bochs harddrv.cc)
        // Bit 14: must be ONE, bit 13: FLUSH CACHE EXT enabled, bit 12: FLUSH CACHE, bit 10: 48-bit LBA
        // = (1<<14)|(1<<13)|(1<<12)|(1<<10) = 0x7400
        buf[172] = 0x00;
        buf[173] = 0x74;

        // Word 87: Command set/feature default (Bochs harddrv.cc)
        buf[174] = 0x00;
        buf[175] = 0x40;

        // Word 88: ultra DMA modes — low byte supported (0-5), high byte
        // active. Bochs harddrv.cc identify_drive: gated on bmdma_present().
        if bmdma_present {
            buf[176] = 0x3F;
            buf[177] = self.controller.udma_mode;
        }

        // Word 93: Hardware reset result (Bochs harddrv.cc)
        // = 1 | (1<<14) | 0x2000 = 0x6001
        buf[186] = 0x01;
        buf[187] = 0x60;

        // Words 100-103: 48-bit total sector count (Bochs harddrv.cc)
        buf[200] = (total & 0xFF) as u8;
        buf[201] = ((total >> 8) & 0xFF) as u8;
        buf[202] = ((total >> 16) & 0xFF) as u8;
        buf[203] = ((total >> 24) & 0xFF) as u8;
        buf[204] = ((total >> 32) & 0xFF) as u8;
        buf[205] = ((total >> 40) & 0xFF) as u8;
        buf[206] = ((total >> 48) & 0xFF) as u8;
        buf[207] = ((total >> 56) & 0xFF) as u8;

        self.controller.buffer_size = 512;
        self.controller.buffer_index = 0;
    }

    /// Get current LBA from registers
    fn get_lba(&self) -> u32 {
        if self.controller.lba_mode {
            (self.controller.head_no as u32 & 0x0F) << 24
                | (self.controller.cylinder_no as u32) << 8
                | self.controller.sector_no as u32
        } else {
            self.geometry.chs_to_lba(
                self.controller.cylinder_no,
                self.controller.head_no,
                self.controller.sector_no,
            )
        }
    }

    pub(super) fn current_lba(&self) -> u64 {
        if self.controller.lba_mode && self.controller.lba48 {
            ((self.controller.hob.hcyl as u64) << 40)
                | ((self.controller.hob.lcyl as u64) << 32)
                | ((self.controller.hob.sector as u64) << 24)
                | ((self.controller.cylinder_no as u64) << 8)
                | (self.controller.sector_no as u64)
        } else {
            self.get_lba() as u64
        }
    }

    fn memory_disk_offset(lba: u64) -> Option<usize> {
        usize::try_from(lba).ok()?.checked_mul(SECTOR_SIZE)
    }

    /// Calculate logical sector address with bounds checking.
    /// Matches Bochs calculate_logical_address() (harddrv.cc).
    /// Returns None if the address is out of bounds.
    fn calculate_logical_address(&self) -> Option<i64> {
        let logical_sector: i64;
        if self.controller.lba_mode {
            if !self.controller.lba48 {
                // 28-bit LBA
                logical_sector = ((self.controller.head_no as i64) << 24)
                    | ((self.controller.cylinder_no as i64) << 8)
                    | (self.controller.sector_no as i64);
            } else {
                // 48-bit LBA
                logical_sector = ((self.controller.hob.hcyl as i64) << 40)
                    | ((self.controller.hob.lcyl as i64) << 32)
                    | ((self.controller.hob.sector as i64) << 24)
                    | ((self.controller.cylinder_no as i64) << 8)
                    | (self.controller.sector_no as i64);
            }
        } else {
            // CHS mode — Bochs harddrv.cc calculate_logical_address computes the
            // sector in Bit32u, so `sector_no == 0` wraps to a huge value the
            // bounds check below rejects (command aborted at issue). Computing
            // in i64 instead yielded -1 for CHS 0/0/0, which slipped through the
            // `>= sector_count` check. Route through the Bochs-exact helper.
            logical_sector = self.geometry.chs_to_lba(
                self.controller.cylinder_no,
                self.controller.head_no,
                self.controller.sector_no,
            ) as i64;
        }

        let sector_count = self.geometry.total_sectors as i64;
        if logical_sector >= sector_count {
            tracing::error!(
                "ATA: logical address out of bounds ({}/{}) - aborting command",
                logical_sector,
                sector_count
            );
            return None;
        }
        Some(logical_sector)
    }
}

/// ATA Channel (primary or secondary)
#[derive(Debug)]
pub struct AtaChannel {
    pub(crate) trace: crate::vec_diag::Counts<2>,
    /// Base I/O address
    pub(crate) ioaddr1: IoPort,
    /// Control I/O address
    pub(crate) ioaddr2: IoPort,
    /// IRQ number
    pub(crate) irq: u8,
    /// Master and slave drives
    pub(crate) drives: [AtaDrive; 2],
    /// Currently selected drive (0=master, 1=slave)
    pub(crate) drive_select: u8,
    #[cfg(feature = "qemu-state")]
    pub(crate) qemu_atapi_reply: Option<super::qemu_atapi::QemuAtapiReply>,
}

impl AtaChannel {
    /// Create a new ATA channel
    pub fn new(ioaddr1: IoPort, ioaddr2: IoPort, irq: u8) -> Self {
        Self {
            trace: Default::default(),
            ioaddr1,
            ioaddr2,
            irq,
            drives: [AtaDrive::new(), AtaDrive::new()],
            drive_select: 0,
            #[cfg(feature = "qemu-state")]
            qemu_atapi_reply: None,
        }
    }

    /// Get the currently selected drive
    pub fn selected_drive(&self) -> &AtaDrive {
        &self.drives[self.drive_select as usize]
    }

    /// Get the currently selected drive mutably
    pub fn selected_drive_mut(&mut self) -> &mut AtaDrive {
        &mut self.drives[self.drive_select as usize]
    }
}

/// ATA/IDE Hard Drive Controller
#[derive(Debug)]
pub struct BxHardDriveC {
    #[cfg(feature = "qemu-state")]
    pub(crate) qemu_mode: bool,
    /// ATA channels
    pub(crate) channels: [AtaChannel; 2],
    /// Seek-timer arm requests, `[channel][device]` — microseconds until the
    /// per-drive "HD/CD seek" timer (Bochs harddrv.cc start_seek →
    /// activate_timer) fires. Latched here because harddrv runs behind
    /// `&mut self` I/O dispatch; the device layer drains it right after the
    /// issuing OUT (same pattern as `pci_ide.pending_timer_arm`) so the
    /// deadline is anchored to the instruction that started the command.
    pub(crate) pending_seek_arm_usec: [[Option<u32>; 2]; 2],
    /// pc_system handles of the per-drive "HD/CD seek" timers,
    /// `[channel][device]` (Bochs harddrv.h `seek_timer_index`).
    pub(crate) seek_timer_handles: [[Option<usize>; 2]; 2],
    /// Command history ring buffer (last 256 commands) for diagnostics
    pub(crate) cmd_history: RingBuffer<(u8, u8, u32), 256>,
}

impl Default for BxHardDriveC {
    fn default() -> Self {
        Self::new()
    }
}

impl BxHardDriveC {
    /// Create a new hard drive controller
    pub fn new() -> Self {
        Self {
            #[cfg(feature = "qemu-state")]
            qemu_mode: false,
            channels: [
                AtaChannel::new(ATA_PRIMARY_DATA_PORT, IoPort::new(0x3F0), 14), // Primary
                AtaChannel::new(ATA_SECONDARY_DATA_PORT, IoPort::new(0x370), 15), // Secondary
            ],
            cmd_history: RingBuffer::new(),
            pending_seek_arm_usec: [[None; 2]; 2],
            seek_timer_handles: [[None; 2]; 2],
        }
    }

    pub(crate) const fn qemu_mode(&self) -> bool {
        #[cfg(feature = "qemu-state")]
        {
            self.qemu_mode
        }
        #[cfg(not(feature = "qemu-state"))]
        {
            false
        }
    }

    #[cfg(all(feature = "qemu-state", feature = "alloc"))]
    pub(crate) fn attach_qemu_cdrom(
        &mut self,
        slot: crate::emulator::AtaSlot,
        optical: crate::qemu_state::PcCdrom,
    ) {
        let mut drive = AtaDrive::create_cdrom();
        drive.device_num = slot.drive() as u8;
        if let Some((image, sectors)) = optical.into_medium() {
            drive.image_attachment = Some(image);
            drive.cdrom.ready = true;
            drive.cdrom.max_lba = sectors.get() - 1;
            drive.cdrom.curr_lba = drive.cdrom.max_lba;
        }
        drive.controller.cylinder_no = 0xEB14;
        self.channels[slot.channel()].drives[slot.drive()] = drive;
    }

    /// Initialize the hard drive controller
    pub fn init(&mut self) {
        tracing::debug!("HardDrive: Initializing ATA/IDE Controller");
        self.reset();
    }

    /// Reset the controller
    pub fn reset(&mut self) {
        for channel in &mut self.channels {
            #[cfg(feature = "qemu-state")]
            {
                channel.qemu_atapi_reply = None;
            }
            for drive in &mut channel.drives {
                drive.controller = AtaController::default();
                // Set drive signature (Bochs set_signature): head_no=0, sector_count=1, sector_no=1
                drive.controller.head_no = 0;
                drive.controller.sector_count = 1;
                drive.controller.sector_no = 1;
                // Reset HOB registers (Bochs harddrv.cc)
                drive.controller.hob.feature = 0;
                drive.controller.hob.nsector = 0;
                drive.controller.hob.sector = 0;
                drive.controller.hob.lcyl = 0;
                drive.controller.hob.hcyl = 0;
                // HD → cylinder_no=0, CDROM → 0xEB14 (ATAPI signature), absent → 0xFFFF
                match drive.device_type {
                    DeviceType::Disk => drive.controller.cylinder_no = 0,
                    DeviceType::Cdrom => drive.controller.cylinder_no = 0xEB14,
                    DeviceType::None => drive.controller.cylinder_no = 0xFFFF,
                }
            }
            channel.drive_select = 0;
        }
    }

    /// Attach a disk image to a drive (requires std feature)
    #[cfg(feature = "std")]
    pub fn attach_disk(
        &mut self,
        channel: usize,
        drive: usize,
        path: &str,
        cylinders: u32,
        heads: u8,
        spt: u8,
    ) -> std::io::Result<()> {
        let geometry = DriveGeometry::from_chs(cylinders, heads, spt);
        let mut replacement = AtaDrive::create_disk(geometry);
        replacement.attach_image(path)?;
        self.channels[channel].drives[drive] = replacement;
        Ok(())
    }

    /// Attach a disk image the guest can write but never changes (Bochs
    /// `volatile_image_t`): it is opened read-only and every sector written
    /// goes to a journal placed as `journal` says, removed when the drive
    /// closes.
    #[cfg(feature = "std")]
    #[allow(clippy::too_many_arguments)]
    pub fn attach_volatile_disk(
        &mut self,
        channel: usize,
        drive: usize,
        path: &str,
        journal: &Journal,
        cylinders: u32,
        heads: u8,
        spt: u8,
    ) -> std::io::Result<()> {
        let disk = VolatileDisk::open(path, journal)?;
        self.attach_open_volatile_disk(channel, drive, disk, cylinders, heads, spt)
    }

    /// Attach a volatile disk already open, or taken back from another
    /// machine's drive ([`Self::take_volatile_disk`]), with its journal and
    /// what the guest wrote to it.
    #[cfg(feature = "std")]
    pub fn attach_open_volatile_disk(
        &mut self,
        channel: usize,
        drive: usize,
        disk: VolatileDisk,
        cylinders: u32,
        heads: u8,
        spt: u8,
    ) -> std::io::Result<()> {
        let geometry = DriveGeometry::from_chs(cylinders, heads, spt);
        self.channels[channel].drives[drive] = AtaDrive::create_disk(geometry);
        self.channels[channel].drives[drive].attach_volatile(disk)
    }

    /// The volatile disk on `channel`/`drive`, journal and all, taken back
    /// for the next machine; `None` where that drive has none.
    #[cfg(feature = "std")]
    pub fn take_volatile_disk(&mut self, channel: usize, drive: usize) -> Option<VolatileDisk> {
        self.channels
            .get_mut(channel)?
            .drives
            .get_mut(drive)?
            .take_volatile()
    }

    #[cfg(feature = "std")]
    pub(crate) fn attach_open_raw_disk(
        &mut self,
        slot: crate::emulator::AtaSlot,
        file: File,
        path: &str,
        geometry: crate::emulator::DiskGeometry,
    ) -> std::io::Result<()> {
        let geometry = DriveGeometry::from_chs(
            geometry.cylinders().get(),
            geometry.heads().get(),
            geometry.sectors_per_track().get(),
        );
        let mut drive = AtaDrive::create_disk(geometry);
        drive.attach_opened(path, DiskImage::Flat(file))?;
        self.channels[slot.channel()].drives[slot.drive()] = drive;
        Ok(())
    }

    pub(crate) fn attach_disk_image(
        &mut self,
        slot: crate::emulator::AtaSlot,
        disk: Attachment,
        geometry: crate::emulator::DiskGeometry,
    ) {
        let geometry = DriveGeometry::from_chs(
            geometry.cylinders().get(),
            geometry.heads().get(),
            geometry.sectors_per_track().get(),
        );
        let mut drive = AtaDrive::create_disk(geometry);
        drive.install_image_attachment(disk);
        self.channels[slot.channel()].drives[slot.drive()] = drive;
    }

    pub(crate) fn take_disk_error(
        &mut self,
        slot: crate::emulator::AtaSlot,
    ) -> Option<AtaTransferFault> {
        self.channels[slot.channel()].drives[slot.drive()]
            .image_error
            .take()
    }

    /// Attach disk data to a drive (alloc path).
    #[cfg(feature = "alloc")]
    pub fn attach_disk_data(
        &mut self,
        channel: usize,
        drive: usize,
        data: Vec<u8>,
        cylinders: u32,
        heads: u8,
        spt: u8,
    ) {
        let geometry = DriveGeometry::from_chs(cylinders, heads, spt);
        self.channels[channel].drives[drive] = AtaDrive::create_disk(geometry);
        self.channels[channel].drives[drive].attach_data(data);
    }

    /// Attach disk data to a drive (no-alloc ref path).
    pub fn attach_disk_data_ref(
        &mut self,
        channel: usize,
        drive: usize,
        data: &'static [u8],
        cylinders: u32,
        heads: u8,
        spt: u8,
    ) {
        let geometry = DriveGeometry::from_chs(cylinders, heads, spt);
        self.channels[channel].drives[drive] = AtaDrive::create_disk(geometry);
        self.channels[channel].drives[drive].attach_data_ref(data);
    }

    /// Attach a CD-ROM ISO image to a drive (requires std feature)
    #[cfg(feature = "std")]
    pub fn attach_cdrom_image(
        &mut self,
        channel: usize,
        drive: usize,
        path: &str,
    ) -> std::io::Result<()> {
        self.channels[channel].drives[drive] = AtaDrive::create_cdrom();
        self.channels[channel].drives[drive].device_num = drive as u8;
        self.channels[channel].drives[drive].attach_cdrom(path)?;
        // Set ATAPI signature so kernel detects device type correctly
        // (reset() may have run before attach, so cylinder_no is still default 0)
        let d = &mut self.channels[channel].drives[drive];
        d.controller.head_no = 0;
        d.controller.sector_count = 1;
        d.controller.sector_no = 1;
        d.controller.cylinder_no = 0xEB14; // ATAPI signature
        d.controller.status = AtaStatus::DRDY | AtaStatus::DSC;
        Ok(())
    }

    /// Attach CD-ROM ISO data to a drive (alloc path).
    #[cfg(feature = "alloc")]
    pub fn attach_cdrom_data(&mut self, channel: usize, drive: usize, data: Vec<u8>) {
        self.channels[channel].drives[drive] = AtaDrive::create_cdrom();
        self.channels[channel].drives[drive].device_num = drive as u8;
        self.channels[channel].drives[drive].attach_cdrom_data(data);
        // Set ATAPI signature so kernel detects device type correctly
        let d = &mut self.channels[channel].drives[drive];
        d.controller.head_no = 0;
        d.controller.sector_count = 1;
        d.controller.sector_no = 1;
        d.controller.cylinder_no = 0xEB14; // ATAPI signature
        d.controller.status = AtaStatus::DRDY | AtaStatus::DSC;
    }

    /// Attach CD-ROM ISO data to a drive (no-alloc ref path).
    pub fn attach_cdrom_data_ref(&mut self, channel: usize, drive: usize, data: &'static [u8]) {
        self.channels[channel].drives[drive] = AtaDrive::create_cdrom();
        self.channels[channel].drives[drive].device_num = drive as u8;
        self.channels[channel].drives[drive].attach_cdrom_data_ref(data);
        // Set ATAPI signature so kernel detects device type correctly
        let d = &mut self.channels[channel].drives[drive];
        d.controller.head_no = 0;
        d.controller.sector_count = 1;
        d.controller.sector_no = 1;
        d.controller.cylinder_no = 0xEB14; // ATAPI signature
        d.controller.status = AtaStatus::DRDY | AtaStatus::DSC;
    }

    /// Determine which channel a port belongs to
    fn port_to_channel(&self, port: IoPort) -> Option<usize> {
        if (0x1F0..=0x1F7).contains(&port.get()) || port == ATA_PRIMARY_CONTROL_PORT {
            Some(0) // Primary
        } else if (0x170..=0x177).contains(&port.get()) || port == ATA_SECONDARY_CONTROL_PORT {
            Some(1) // Secondary
        } else {
            None
        }
    }

    /// Raise interrupt for a channel if interrupts are enabled (nIEN=0).
    ///
    /// Word-for-word port of Bochs `raise_interrupt()` (harddrv.cc): with
    /// nIEN=1 the interrupt is simply DROPPED — Bochs never latches it for
    /// later delivery, and the host is expected to poll status instead.
    /// `interrupt_pending` tracks only whether the line was actually raised
    /// (lowered again by status reads, command writes, and resets), mirroring
    /// the physical INTRQ line for restore-time validation.
    fn raise_interrupt(
        &mut self,
        channel_num: usize,
        irq: &mut super::irq::IrqFabric,
        pci_ide: &mut super::pci_ide::BxPciIde,
    ) {
        let channel = &mut self.channels[channel_num];
        channel.trace.count(0);
        let drive = channel.selected_drive_mut();

        // Bochs harddrv.cc: `if (!controller.control.disable_irq)`
        if (drive.controller.control & 0x02) == 0 {
            drive.controller.interrupt_pending = true;
            channel.trace.count(1);
            let line = match channel_num {
                0 => 14u8,
                _ => 15u8,
            };
            // Bochs harddrv.cc: DEV_ide_bmdma_set_irq(channel)
            pci_ide.bmdma_set_irq(channel_num as u8);
            // Bochs harddrv.cc: DEV_pic_raise_irq(irq)
            // PIC forwards to IOAPIC synchronously (Bochs pic.cc).
            tracing::debug!(target: "irq", "IDE: raising IRQ{line} (channel {channel_num})");
            irq.raise(IrqLine(line));
        } else {
            tracing::debug!(
                target: "irq",
                "IDE: dropping IRQ (channel {channel_num}, nIEN set, ctrl {:#04x})",
                drive.controller.control
            );
        }
    }

    /// Current INTRQ line level for a channel, for restore-time validation.
    ///
    /// High iff a `raise_interrupt` actually reached the PIC (nIEN was clear)
    /// and no status read / command write / reset has lowered it since. Later
    /// nIEN changes do not mask an already-raised line (Bochs harddrv.cc:
    /// `disable_irq` gates only `raise_interrupt` itself).
    pub fn get_irq_level(&self, channel_num: usize) -> bool {
        let drive = self.channels[channel_num].selected_drive();
        drive.controller.interrupt_pending
    }

    // ─── BM-DMA Callbacks (Bochs harddrv.cc) ──────────────────

    /// Read a sector/block for BM-DMA transfer.
    /// Bochs: bx_hard_drive_c::bmdma_read_sector() (harddrv.cc)
    ///
    /// For ATA READ DMA (0xC8/0x25): reads a 512-byte sector from disk.
    /// For ATAPI PACKET with packet_dma: reads a CD-ROM block.
    /// Returns false if no more data available.
    pub fn bmdma_read_sector(
        &mut self,
        channel: u8,
        buffer: &mut [u8],
        sector_size: &mut u32,
        irq: &mut super::irq::IrqFabric,
        pci_ide: &mut super::pci_ide::BxPciIde,
    ) -> bool {
        let ch = channel as usize;
        if ch >= 2 {
            return false;
        }
        let selected = self.channels[ch].drive_select;
        let current_command = self.channels[ch].drives[selected as usize]
            .controller
            .current_command;

        if current_command == 0xC8 || current_command == 0x25 {
            // ATA READ DMA / READ DMA EXT
            // Bochs harddrv.cc
            let drive = &mut self.channels[ch].drives[selected as usize];
            *sector_size = SECTOR_SIZE as u32;
            if drive.controller.num_sectors == 0 {
                return false;
            }
            // Bochs bmdma_read_sector: ide_read_sector(channel, buffer, 512)
            // — exactly one sector per callback; buffer_size may hold a stale
            // count from a previous PIO/ATAPI command.
            drive.controller.buffer_size = SECTOR_SIZE;
            if !drive.transfer_for_guest(ImageTransfer::Read) {
                return false;
            }
            let bs = drive.controller.buffer_size.min(buffer.len());
            buffer[..bs].copy_from_slice(&drive.controller.buffer[..bs]);
            return true;
        } else if current_command == ATA_CMD_PACKET {
            // ATAPI PACKET with packet_dma
            // Bochs harddrv.cc
            let drive = &mut self.channels[ch].drives[selected as usize];
            if !drive.controller.packet_dma {
                tracing::warn!("ATAPI: PACKET-DMA not active");
                self.command_aborted(ch, current_command, irq, pci_ide);
                return false;
            }
            let atapi_cmd = drive.atapi.command;
            match atapi_cmd {
                0x28 | 0xA8 | 0xBE => {
                    // READ(10), READ(12), READ CD
                    *sector_size = drive.controller.buffer_size as u32;
                    if !drive.cdrom.ready {
                        tracing::warn!("ATAPI: read with CD-ROM not ready");
                        return false;
                    }
                    let next_lba = drive.cdrom.next_lba;
                    let buf_size = drive.controller.buffer_size;
                    if buf_size > buffer.len() {
                        return false;
                    }
                    if !drive.read_cdrom_block_sized(next_lba, buffer, buf_size) {
                        tracing::warn!("ATAPI: DMA read block {} failed", next_lba);
                        return false;
                    }
                    drive.cdrom.next_lba += 1;
                    drive.cdrom.remaining_blocks -= 1;
                    if drive.cdrom.remaining_blocks <= 0 {
                        drive.cdrom.curr_lba = drive.cdrom.next_lba;
                    }
                    return true;
                }
                _ => {
                    // Other ATAPI commands: copy from the controller buffer.
                    // Bochs harddrv.cc bmdma_read_sector default case:
                    // memcpy(buffer, controller->buffer,
                    //        min(*sector_size, atapi.total_bytes_remaining))
                    // — *sector_size is left unchanged (the engine still
                    // advances by it), and there is no buffer_size clamp.
                    let remaining = drive.atapi.total_bytes_remaining as u32;
                    let copy_size = if *sector_size > remaining {
                        remaining as usize
                    } else {
                        *sector_size as usize
                    };
                    let copy_size = copy_size
                        .min(buffer.len())
                        .min(drive.controller.buffer.len());
                    buffer[..copy_size].copy_from_slice(&drive.controller.buffer[..copy_size]);
                    return true;
                }
            }
        }

        tracing::warn!(
            "BM-DMA read: command {:#04x} not a DMA command",
            current_command
        );
        self.command_aborted(channel as usize, current_command, irq, pci_ide);
        false
    }

    /// Write a sector for BM-DMA transfer.
    /// Bochs: bx_hard_drive_c::bmdma_write_sector() (harddrv.cc)
    pub fn bmdma_write_sector(
        &mut self,
        channel: u8,
        buffer: &[u8],
        irq: &mut super::irq::IrqFabric,
        pci_ide: &mut super::pci_ide::BxPciIde,
    ) -> bool {
        let ch = channel as usize;
        if ch >= 2 {
            return false;
        }
        let selected = self.channels[ch].drive_select;
        let current_command = self.channels[ch].drives[selected as usize]
            .controller
            .current_command;

        if current_command != 0xCA && current_command != 0x35 {
            tracing::warn!(
                "BM-DMA write: command {:#04x} not a DMA write",
                current_command
            );
            self.command_aborted(ch, current_command, irq, pci_ide);
            return false;
        }
        let drive = &mut self.channels[ch].drives[selected as usize];
        if drive.controller.num_sectors == 0 {
            return false;
        }
        // Copy data into controller buffer and write sector
        let copy_len = buffer.len().min(drive.controller.buffer.len());
        drive.controller.buffer[..copy_len].copy_from_slice(&buffer[..copy_len]);
        drive.controller.buffer_size = SECTOR_SIZE;
        if !drive.transfer_for_guest(ImageTransfer::Write) {
            return false;
        }
        true
    }

    /// Abort a BM-DMA transfer after an unrecoverable guest-memory failure.
    ///
    /// The ATA command reports ABRT. The Bochs profile also sets the
    /// bus-master ERROR bit.
    pub fn bmdma_abort(
        &mut self,
        channel: u8,
        irq: &mut super::irq::IrqFabric,
        pci_ide: &mut super::pci_ide::BxPciIde,
    ) {
        let ch = channel as usize;
        if ch >= 2 {
            return;
        }
        let command = self.channels[ch]
            .selected_drive()
            .controller
            .current_command;
        self.command_aborted(ch, command, irq, pci_ide);
        pci_ide.bmdma[ch].status &= !0x01;
        if self.qemu_mode() {
            self.channels[ch]
                .selected_drive_mut()
                .controller
                .status
                .remove(AtaStatus::DSC);
        } else {
            pci_ide.bmdma[ch].status |= 0x02;
        }
    }

    /// Complete a BM-DMA transfer — set final status and raise interrupt.
    /// Bochs: bx_hard_drive_c::bmdma_complete() (harddrv.cc)
    pub fn bmdma_complete(
        &mut self,
        channel: u8,
        irq: &mut super::irq::IrqFabric,
        pci_ide: &mut super::pci_ide::BxPciIde,
    ) {
        let ch = channel as usize;
        if ch >= 2 {
            return;
        }
        let selected = self.channels[ch].drive_select;
        let is_cdrom = self.channels[ch].drives[selected as usize].device_type == DeviceType::Cdrom;
        let drive = &mut self.channels[ch].drives[selected as usize];

        // Bochs harddrv.cc
        drive
            .controller
            .status
            .remove(AtaStatus::BSY | AtaStatus::DRQ | AtaStatus::ERR);
        drive.controller.status.insert(AtaStatus::DRDY);
        if is_cdrom {
            // Bochs harddrv.cc: set interrupt_reason I/O=1, C/D=1, REL=0
            drive.controller.sector_count = (drive.controller.sector_count & 0xF8) | 0x03;
            if pci_ide.qemu_mode() {
                drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC;
                drive.atapi.total_bytes_remaining = 0;
            }
        } else {
            // Bochs harddrv.cc bmdma_complete disk branch: write_fault=0,
            // seek_complete=1, corrected_data=0, curr_lsector = next_lsector
            drive
                .controller
                .status
                .remove(AtaStatus::DWF | AtaStatus::CORR);
            drive.controller.status.insert(AtaStatus::DSC);
            drive.curr_lsector = drive.next_lsector;
        }

        self.raise_interrupt(ch, irq, pci_ide);
    }

    /// Model the head-seek latency of the active command — Bochs harddrv.cc
    /// `start_seek`. Computes the distance-proportional delay (CD full-stroke
    /// base 80 ms, HD 5 ms, 10 µs floor) and latches it for the per-drive
    /// "HD/CD seek" timer. Completion status/DRQ/IRQ are applied by
    /// `seek_timer` when the deadline fires.
    fn start_seek(&mut self, channel: usize) {
        let channel_ref = &self.channels[channel];
        let device = channel_ref.drive_select as usize;
        let drive = channel_ref.selected_drive();
        let (max_pos, prev_pos, new_pos, f_seek_base): (i64, i64, i64, f64) =
            if drive.device_type == DeviceType::Cdrom {
                (
                    drive.cdrom.max_lba as i64,
                    drive.cdrom.curr_lba as i64,
                    drive.cdrom.next_lba as i64,
                    80000.0,
                )
            } else {
                (
                    drive.geometry.total_sectors as i64 - 1,
                    drive.curr_lsector,
                    drive.next_lsector,
                    5000.0,
                )
            };
        // Bochs harddrv.cc start_seek:
        //   fSeekTime = fSeekBase * (double)abs((int)(new_pos - prev_pos + 1))
        //             / (max_pos + 1);
        // The distance is truncated through a 32-bit int before abs();
        // replicate the C truncation exactly (wrapping_abs matches the x86
        // two's-complement result for INT_MIN).
        let distance = ((new_pos - prev_pos + 1) as i32).wrapping_abs() as f64;
        let f_seek_time = f_seek_base * distance / (max_pos + 1) as f64;
        let seek_time: u32 = if f_seek_time > 10.0 {
            f_seek_time as u32
        } else {
            10
        };
        #[cfg(feature = "std")]
        if tracing::enabled!(tracing::Level::TRACE) {
            let drive = self.channels[channel].selected_drive();
            let cmd = if drive.device_type == DeviceType::Cdrom {
                drive.atapi.command
            } else {
                drive.controller.current_command
            };
            tracing::trace!(
                "SEEK ch{channel} cmd={cmd:02x} prev={prev_pos} new={new_pos} t={seek_time}"
            );
        }
        self.pending_seek_arm_usec[channel][device] = Some(seek_time);
    }

    /// Number of configured CD-ROM drives (Bochs harddrv.h `cdrom_count`).
    fn cdrom_count(&self) -> usize {
        self.channels
            .iter()
            .flat_map(|channel| channel.drives.iter())
            .filter(|drive| drive.device_type == DeviceType::Cdrom)
            .count()
    }

    /// Drain one seek-timer arm request. Called by the device layer right
    /// after I/O dispatch (`iodev/mod.rs`), so the timer deadline is anchored
    /// to the OUT instruction that issued the command — the same contract
    /// Bochs gets from calling `activate_timer` inside the port write.
    pub(crate) fn take_pending_seek_arm(&mut self, channel: usize, device: usize) -> Option<u32> {
        self.pending_seek_arm_usec[channel][device].take()
    }

    /// Timer id for one drive's seek callback — Bochs harddrv.cc uses
    /// `setTimerParam((channel << 1) | device)` for the same purpose.
    #[inline]
    pub(crate) const fn seek_timer_local(channel: usize, device: usize) -> u16 {
        ((channel << 1) | device) as u16
    }

    /// Arm the seek deadlines this access produced. Bochs harddrv.cc
    /// `start_seek` calls `activate_timer` inline, so the deadline belongs to
    /// the instruction that issued the command.
    pub(crate) fn drain_seek_timers(&mut self, ctx: &mut rusty_box_devices::api::DeviceCtx<'_>) {
        for channel in 0..2usize {
            for device in 0..2usize {
                if let Some(seek_usec) = self.take_pending_seek_arm(channel, device) {
                    ctx.timers.arm_oneshot_usec(
                        rusty_box_devices::api::TimerKey {
                            device: rusty_box_devices::api::DeviceKind::Ide,
                            local: Self::seek_timer_local(channel, device),
                        },
                        u64::from(seek_usec),
                    );
                }
            }
        }
    }

    /// Seek-timer deadline handler — Bochs harddrv.cc `seek_timer`.
    /// `param` encodes `(channel << 1) | device` (Bochs `setTimerParam`).
    pub fn seek_timer(
        &mut self,
        param: u8,
        irq: &mut super::irq::IrqFabric,
        pci_ide: &mut super::pci_ide::BxPciIde,
    ) {
        let channel = usize::from(param >> 1) & 1;
        let device = usize::from(param & 1);

        enum SeekAction {
            RaiseIrq,
            StartBmdma,
            AtapiReady,
            None,
        }

        let action = {
            let drive = &mut self.channels[channel].drives[device];
            if drive.device_type == DeviceType::Disk {
                match drive.controller.current_command {
                    // READ SECTORS (EXT) / READ MULTIPLE (EXT): present the
                    // buffered data — error=0, busy=0, drive_ready=1,
                    // seek_complete=1, drq=1, corrected_data=0, buffer_index=0
                    0x24 | 0x29 | 0x20 | 0x21 | 0xC4 => {
                        drive.controller.error = AtaError::empty();
                        drive
                            .controller
                            .status
                            .remove(AtaStatus::BSY | AtaStatus::CORR);
                        drive
                            .controller
                            .status
                            .insert(AtaStatus::DRDY | AtaStatus::DSC | AtaStatus::DRQ);
                        drive.controller.buffer_index = 0;
                        SeekAction::RaiseIrq
                    }
                    // READ DMA (EXT): status as above, then hand off to the
                    // BM-DMA engine (Bochs DEV_ide_bmdma_start_transfer).
                    0x25 | 0xC8 => {
                        drive.controller.error = AtaError::empty();
                        drive
                            .controller
                            .status
                            .remove(AtaStatus::BSY | AtaStatus::CORR);
                        drive
                            .controller
                            .status
                            .insert(AtaStatus::DRDY | AtaStatus::DSC | AtaStatus::DRQ);
                        SeekAction::StartBmdma
                    }
                    // SEEK: heads arrive — commit the position, no DRQ.
                    0x70 => {
                        drive.curr_lsector = drive.next_lsector;
                        drive.controller.error = AtaError::empty();
                        drive
                            .controller
                            .status
                            .remove(AtaStatus::BSY | AtaStatus::DRQ | AtaStatus::CORR);
                        drive
                            .controller
                            .status
                            .insert(AtaStatus::DRDY | AtaStatus::DSC);
                        drive.controller.buffer_index = 0;
                        SeekAction::RaiseIrq
                    }
                    other => {
                        tracing::warn!("seek_timer(): ATA command {other:#04x} not supported");
                        SeekAction::None
                    }
                }
            } else {
                match drive.atapi.command {
                    // READ(10) / READ(12) / READ CD
                    0x28 | 0xA8 | 0xBE => SeekAction::AtapiReady,
                    other => {
                        tracing::warn!("seek_timer(): ATAPI command {other:#04x} not supported");
                        SeekAction::None
                    }
                }
            }
        };

        match action {
            SeekAction::RaiseIrq => self.raise_interrupt(channel, irq, pci_ide),
            SeekAction::StartBmdma => pci_ide.bmdma_start_transfer(channel as u8),
            SeekAction::AtapiReady => self.ready_to_send_atapi(channel, irq, pci_ide),
            SeekAction::None => {}
        }
    }

    /// Read from ATA I/O port (Bochs `bx_hard_drive_c::read`, harddrv.cc).
    ///
    /// ## Port Mapping (offsets from channel base address)
    ///
    /// | Offset | Port  | Register                                          |
    /// |--------|-------|---------------------------------------------------|
    /// | 0x00   | 0x1F0 | Data (16/32-bit reads from sector buffer)         |
    /// | 0x01   | 0x1F1 | Error Register (last error code)                  |
    /// | 0x02   | 0x1F2 | Sector Count (remaining sectors to transfer)      |
    /// | 0x03   | 0x1F3 | Sector Number / `LBA[7:0]`                        |
    /// | 0x04   | 0x1F4 | Cylinder Low / `LBA[15:8]`                        |
    /// | 0x05   | 0x1F5 | Cylinder High / `LBA[23:16]`                      |
    /// | 0x06   | 0x1F6 | Drive/Head: `1 LBA 1 DRV HD3 HD2 HD1 HD0`        |
    /// | 0x07   | 0x1F7 | Status (clears pending IRQ on read)               |
    /// | 0x16   | 0x3F6 | Alternate Status (does NOT clear pending IRQ)     |
    ///
    /// ## Data Port Read Protocol (offset 0x00)
    ///
    /// Returns data from the controller's internal buffer. DRQ must be set.
    /// After the last byte of a sector is read:
    /// - If `num_sectors > 0`: reads next sector into buffer, raises IRQ
    /// - If `num_sectors == 0`: clears DRQ, transfer complete
    ///
    /// For READ MULTIPLE (0xC4), multiple sectors are buffered at once.
    /// The buffer_size is set to `min(multiple_sectors, num_sectors) * sect_size`.
    pub fn read(
        &mut self,
        port: IoPort,
        io_len: u8,
        irq: &mut super::irq::IrqFabric,
        pci_ide: &mut super::pci_ide::BxPciIde,
    ) -> u32 {
        let channel_num = match self.port_to_channel(port) {
            Some(c) => c,
            None => return 0xFF,
        };
        let qemu_mode = self.qemu_mode();
        let base = self.channels[channel_num].ioaddr1;
        let offset = if port == ATA_PRIMARY_CONTROL_PORT || port == ATA_SECONDARY_CONTROL_PORT {
            ATA_ALT_STATUS
        } else {
            port.offset_from(base)
        };

        #[cfg(feature = "qemu-state")]
        if offset == ATA_DATA && self.channels[channel_num].qemu_atapi_reply.is_some() {
            let bytes = match io_len {
                1 | 2 => 2,
                4 => 4,
                _ => return 0,
            };
            let mut data = [0; 4];
            self.read_qemu_atapi_reply(channel_num, &mut data[..bytes], bytes, irq, pci_ide);
            return if io_len == 1 {
                u32::from(data[0])
            } else {
                u32::from_le_bytes(data)
            };
        }

        let channel = &mut self.channels[channel_num];
        let drive_select = channel.drive_select;

        // Bochs harddrv.cc read_handler distinguishes "no drive on the whole
        // channel" (`BX_ANY_IS_PRESENT`) from "the selected drive is absent"
        // (`BX_SELECTED_IS_PRESENT`). An absent drive's controller still holds
        // register values that OSes read to probe the channel, so we must not
        // blanket-0xFF whenever the selected drive is absent.
        let none_present = channel.drives[0].device_type == DeviceType::None
            && channel.drives[1].device_type == DeviceType::None;

        let drive = channel.selected_drive_mut();
        let read_hob =
            (qemu_mode || drive.controller.lba48) && drive.controller.control & 0x80 != 0;

        if drive.device_type == DeviceType::None {
            match offset {
                // Data: Bochs returns 0 (drq==0) for an absent selection.
                ATA_DATA => return 0,
                // Error/count/sector/cyl-low/cyl-high: 0 only when NO drive is
                // present on the channel; otherwise the selected controller's
                // register (fall through to the main match, which reads the
                // absent drive's stored register value — Bochs BX_ANY_IS_PRESENT).
                ATA_ERROR | ATA_SECTOR_COUNT | ATA_SECTOR_NUM | ATA_CYL_LOW | ATA_CYL_HIGH => {
                    if none_present {
                        return 0;
                    }
                }
                // Drive/head (0x1F6) is composed unconditionally — fall through.
                ATA_DRIVE_HEAD => {}
                // Status/alt-status: Bochs returns 0 for an absent selection
                // (overriding the controller), but 0x1F7 still lowers the
                // channel IRQ. Do NOT fall through — an absent drive's default
                // controller status is DRDY|DSC, not 0.
                ATA_STATUS | ATA_ALT_STATUS => {
                    if offset == ATA_STATUS {
                        let line = if channel_num == 0 { 14u8 } else { 15u8 };
                        irq.lower(IrqLine(line));
                    }
                    return 0;
                }
                // Obsolete 0x3F7 address register: Bochs reports all ones.
                _ => return 0xFF,
            }
        }

        match offset {
            ATA_DATA => {
                // Bochs harddrv.cc — data port read
                // Bochs harddrv.cc: DRQ check
                if !drive.controller.status.contains(AtaStatus::DRQ) {
                    tracing::trace!(
                        "ATA: IO read(0x{:04x}) with drq == 0: last cmd was {:02x}",
                        port,
                        drive.controller.current_command
                    );
                    return 0;
                }
                let current_command = drive.controller.current_command;
                if qemu_mode && is_pio_disk_write(current_command) {
                    return 0;
                }
                #[cfg(feature = "qemu-state")]
                if qemu_mode
                    && current_command == ATA_CMD_PACKET
                    && !AtapiPhase::DataIn.matches(drive.controller.sector_count)
                {
                    return 0;
                }
                // QEMU consumes one word for an INB, as required by the
                // pre-GRUB Solaris bootloader. Only its low byte is returned.
                let bytes = if qemu_mode && io_len == 1 {
                    2
                } else {
                    io_len as usize
                };

                // Bochs harddrv.cc — ATAPI lazy-load: when buffer_index >= buffer_size,
                // load the next CD block BEFORE reading data. Loads ONE block at a time,
                // matching Bochs exactly. This ensures remaining_blocks decrements in lockstep
                // with data delivery, so total_bytes_remaining always reaches 0 cleanly.
                if current_command == ATA_CMD_PACKET
                    && drive.controller.buffer_index >= drive.controller.buffer_size
                {
                    let atapi_cmd = drive.atapi.command;
                    match atapi_cmd {
                        0x28 | 0xA8 | 0xBE => {
                            // Bochs harddrv.cc: read ONE block
                            if !drive.cdrom.ready {
                                tracing::warn!("ATAPI: read with CD-ROM not ready");
                                return 0;
                            }
                            let next_lba = drive.cdrom.next_lba;
                            let block_size = drive.controller.buffer_size;
                            // Use temp buffer to avoid borrow conflict
                            // (read_cdrom_block_sized needs &mut self for file I/O)
                            let mut temp = [0u8; 2352];
                            if !drive.read_cdrom_block_sized(next_lba, &mut temp, block_size) {
                                tracing::warn!("ATAPI: read block {} failed", next_lba);
                                return 0;
                            }
                            drive.controller.buffer[..block_size]
                                .copy_from_slice(&temp[..block_size]);
                            drive.cdrom.next_lba += 1;
                            drive.cdrom.remaining_blocks -= 1;
                            if drive.cdrom.remaining_blocks <= 0 {
                                drive.cdrom.curr_lba = drive.cdrom.next_lba;
                            }
                            // Bochs harddrv.cc: index = 0
                            drive.controller.buffer_index = 0;
                        }
                        _ => {} // no need to load a new block
                    }
                }

                let idx = drive.controller.buffer_index;

                if idx + bytes > drive.controller.buffer_size {
                    // This can happen when the BIOS overshoots by one read after
                    // draining the IDENTIFY buffer — harmless, return 0.
                    return 0;
                }

                // Read bytes from buffer (little-endian)
                let mut value: u32 = 0;
                for b in 0..usize::from(io_len) {
                    value |= (drive.controller.buffer[idx + b] as u32) << (b * 8);
                }
                drive.controller.buffer_index += bytes;
                drive.controller.drq_index += bytes as u32;

                // Deferred interrupt flag — set when we need to raise_interrupt
                // after dropping the drive borrow.
                let mut need_raise_irq = false;
                let mut need_abort_cmd: Option<u8> = None;

                // Check if buffer completely read (CD block or ATA sector batch)
                if drive.controller.buffer_index >= drive.controller.buffer_size {
                    match current_command {
                        ATA_CMD_READ_SECTORS
                        | 0x21
                        | ATA_CMD_READ_SECTORS_EXT
                        | ATA_CMD_READ_MULTIPLE
                        | 0x29 => {
                            // Bochs harddrv.cc
                            if current_command == ATA_CMD_READ_MULTIPLE || current_command == 0x29 {
                                let ms = drive.controller.multiple_sectors as u32;
                                if drive.controller.num_sectors > ms {
                                    drive.controller.buffer_size = ms as usize * SECTOR_SIZE;
                                } else {
                                    drive.controller.buffer_size =
                                        drive.controller.num_sectors as usize * SECTOR_SIZE;
                                }
                            }

                            drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC;
                            drive.controller.error = AtaError::empty();

                            if drive.controller.num_sectors == 0 {
                                // All sectors transferred — command complete.
                                // Bochs harddrv.cc read handler: curr_lsector =
                                // next_lsector (heads now rest at transfer end).
                                drive.curr_lsector = drive.next_lsector;
                            } else {
                                drive.controller.status.insert(AtaStatus::DRQ);

                                if drive.transfer_for_guest(ImageTransfer::Read) {
                                    drive.controller.buffer_index = 0;
                                    need_raise_irq = true;
                                } else {
                                    need_abort_cmd = Some(drive.controller.current_command);
                                }
                            }
                        }
                        ATA_CMD_IDENTIFY | ATA_CMD_IDENTIFY_PACKET if !qemu_mode => {
                            drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC;
                            drive.controller.error = AtaError::empty();
                        }
                        ATA_CMD_PACKET => {
                            // In Bochs, ATAPI block reload happens at the TOP of the
                            // read handler (harddrv.cc), not here. The buffer_index
                            // reset is the only thing needed — the next read will trigger
                            // the lazy-load above.
                            drive.controller.buffer_index = drive.controller.buffer_size;
                        }
                        _ => {
                            drive.controller.status.remove(AtaStatus::DRQ);
                        }
                    }
                }

                // Bochs harddrv.cc: ATAPI DRQ cycle completion check
                // drq_index tracks total bytes read across multiple CD blocks.
                // When drq_index >= drq_bytes, one DRQ cycle is complete.
                if current_command == ATA_CMD_PACKET
                    && drive.controller.drq_index >= drive.atapi.drq_bytes as u32
                {
                    drive.controller.status.remove(AtaStatus::DRQ);
                    drive.controller.drq_index = 0;

                    drive.atapi.total_bytes_remaining -= drive.atapi.drq_bytes;

                    // Bochs harddrv.cc
                    if drive.atapi.total_bytes_remaining > 0 {
                        drive.controller.sector_count =
                            (drive.controller.sector_count & 0xF8) | 0x02;
                        drive
                            .controller
                            .status
                            .insert(AtaStatus::DRDY | AtaStatus::DRQ);
                        drive
                            .controller
                            .status
                            .remove(AtaStatus::BSY | AtaStatus::ERR);
                        if drive.atapi.total_bytes_remaining < drive.controller.cylinder_no as i32 {
                            drive.controller.cylinder_no = drive.atapi.total_bytes_remaining as u16;
                        }
                        drive.atapi.drq_bytes = drive.controller.cylinder_no as i32;
                    } else {
                        drive.atapi.total_bytes_remaining = 0;
                        drive.controller.sector_count =
                            (drive.controller.sector_count & 0xF8) | 0x03;
                        drive
                            .controller
                            .status
                            .remove(AtaStatus::BSY | AtaStatus::DRQ | AtaStatus::ERR);
                        drive.controller.status.insert(AtaStatus::DRDY);
                    }
                    need_raise_irq = true;
                }

                // drive borrow ends here (NLL); now we can call &mut self methods
                if let Some(cmd) = need_abort_cmd {
                    self.command_aborted(channel_num, cmd, irq, pci_ide);
                } else if need_raise_irq {
                    self.raise_interrupt(channel_num, irq, pci_ide);
                }

                value
            }
            ATA_ERROR => {
                // Bochs harddrv.cc: HOB read-back for LBA48
                if read_hob {
                    drive.controller.hob.feature as u32
                } else {
                    drive.controller.error.bits() as u32
                }
            }
            ATA_SECTOR_COUNT => {
                if read_hob {
                    drive.controller.hob.nsector as u32
                } else {
                    drive.controller.sector_count as u32
                }
            }
            ATA_SECTOR_NUM => {
                if read_hob {
                    drive.controller.hob.sector as u32
                } else {
                    drive.controller.sector_no as u32
                }
            }
            ATA_CYL_LOW => {
                if read_hob {
                    drive.controller.hob.lcyl as u32
                } else {
                    (drive.controller.cylinder_no & 0xFF) as u32
                }
            }
            ATA_CYL_HIGH => {
                if read_hob {
                    drive.controller.hob.hcyl as u32
                } else {
                    (drive.controller.cylinder_no >> 8) as u32
                }
            }
            ATA_DRIVE_HEAD => {
                let lba_bit = if drive.controller.lba_mode { 0x40 } else { 0 };
                let drive_bit = if drive_select != 0 { 0x10 } else { 0 };
                (0xA0 | lba_bit | drive_bit | (drive.controller.head_no & 0x0F)) as u32
            }
            ATA_STATUS | ATA_ALT_STATUS => {
                // Bochs harddrv.cc — build status byte with index pulse
                let mut status = drive.controller.status;

                // Index pulse simulation (Bochs harddrv.cc)
                // INDEX_PULSE_CYCLE = 10: set IDX bit once every 10 status reads
                drive.controller.index_pulse_count += 1;
                if drive.controller.index_pulse_count >= 10 {
                    status |= AtaStatus::IDX;
                    drive.controller.index_pulse_count = 0;
                }

                // Reading primary status clears the ATA-level interrupt flag
                // AND lowers the IRQ line (but not for alternate status port).
                // Bochs harddrv.cc: DEV_pic_lower_irq() on port 0x07.
                if offset == ATA_STATUS {
                    drive.controller.interrupt_pending = false;
                    let line = match channel_num {
                        0 => 14u8,
                        _ => 15u8,
                    };
                    // Bochs DEV_pic_lower_irq() — PIC forwards to IOAPIC synchronously.
                    tracing::debug!(
                        target: "irq",
                        "IDE: status read lowers IRQ{line}, status {:#04x}",
                        status.bits()
                    );
                    irq.lower(IrqLine(line));
                }
                tracing::trace!(
                    "ATA: Status read {:#04x} (port={:#06x}) cmd={:#04x} drq={}",
                    status.bits(),
                    port,
                    drive.controller.current_command,
                    status.contains(AtaStatus::DRQ),
                );
                status.bits() as u32
            }
            _ => 0xFF,
        }
    }

    /// Bulk-read up to `buf.len()` bytes from the IDE data port.
    ///
    /// Equivalent to calling `read(port, io_len)` in a loop but avoids
    /// per-element handler dispatch overhead. Returns only whole port elements;
    /// callers may safely fall back when zero bytes are returned.
    /// Handles ATAPI lazy-load, sector transitions, and DRQ completion.
    pub fn bulk_read_data(
        &mut self,
        port: IoPort,
        io_len: u8,
        buf: &mut [u8],
        irq: &mut super::irq::IrqFabric,
        pci_ide: &mut super::pci_ide::BxPciIde,
    ) -> usize {
        if io_len != 2 && io_len != 4 {
            return 0;
        }
        let channel_num = match self.port_to_channel(port) {
            Some(c) => c,
            None => return 0,
        };

        #[cfg(feature = "qemu-state")]
        if let Some(count) =
            self.read_qemu_atapi_reply(channel_num, buf, usize::from(io_len), irq, pci_ide)
        {
            return count;
        }

        let qemu_mode = self.qemu_mode();
        let selected = self.channels[channel_num].drive_select;
        let drive = &mut self.channels[channel_num].drives[selected as usize];

        if drive.device_type == DeviceType::None {
            return 0;
        }
        if !drive.controller.status.contains(AtaStatus::DRQ) {
            return 0;
        }

        let current_command = drive.controller.current_command;
        if qemu_mode && is_pio_disk_write(current_command) {
            return 0;
        }
        #[cfg(feature = "qemu-state")]
        if qemu_mode
            && current_command == ATA_CMD_PACKET
            && !AtapiPhase::DataIn.matches(drive.controller.sector_count)
        {
            return 0;
        }
        let mut total_copied = 0;
        let mut need_raise_irq = false;
        let mut need_abort_cmd: Option<u8> = None;

        while total_copied < buf.len() {
            // Bochs harddrv.cc — ATAPI lazy-load: load ONE block when
            // buffer is exhausted. Single-block loading keeps remaining_blocks
            // in lockstep with data delivery, preventing the hang where
            // remaining_blocks=0 but total_bytes_remaining > 0.
            if current_command == ATA_CMD_PACKET
                && drive.controller.buffer_index >= drive.controller.buffer_size
            {
                let atapi_cmd = drive.atapi.command;
                match atapi_cmd {
                    0x28 | 0xA8 | 0xBE => {
                        if drive.cdrom.remaining_blocks > 0 {
                            let next_lba = drive.cdrom.next_lba;
                            let block_size = drive.controller.buffer_size;
                            let mut temp = [0u8; 2352];
                            if !drive.read_cdrom_block_sized(next_lba, &mut temp, block_size) {
                                break;
                            }
                            drive.controller.buffer[..block_size]
                                .copy_from_slice(&temp[..block_size]);
                            drive.controller.buffer_size = block_size;
                            drive.cdrom.next_lba += 1;
                            drive.cdrom.remaining_blocks -= 1;
                            if drive.cdrom.remaining_blocks <= 0 {
                                drive.cdrom.curr_lba = drive.cdrom.next_lba;
                            }
                            drive.controller.buffer_index = 0;
                        } else {
                            break;
                        }
                    }
                    _ => break,
                }
            }

            // Copy available bytes from buffer
            let available = drive
                .controller
                .buffer_size
                .saturating_sub(drive.controller.buffer_index);
            if available == 0 {
                break;
            }
            let wanted = buf.len() - total_copied;
            let mut to_copy = available.min(wanted);
            if current_command == ATA_CMD_PACKET {
                let drq_remaining = (drive.atapi.drq_bytes as u32)
                    .saturating_sub(drive.controller.drq_index)
                    as usize;
                to_copy = to_copy.min(drq_remaining);
            }
            let element_size = usize::from(io_len);
            to_copy -= to_copy % element_size;
            if to_copy == 0 {
                break;
            }

            let idx = drive.controller.buffer_index;
            buf[total_copied..total_copied + to_copy]
                .copy_from_slice(&drive.controller.buffer[idx..idx + to_copy]);
            drive.controller.buffer_index += to_copy;
            drive.controller.drq_index += to_copy as u32;
            total_copied += to_copy;

            // Handle buffer drain
            if drive.controller.buffer_index >= drive.controller.buffer_size {
                match current_command {
                    ATA_CMD_READ_SECTORS
                    | 0x21
                    | ATA_CMD_READ_SECTORS_EXT
                    | ATA_CMD_READ_MULTIPLE
                    | 0x29 => {
                        if current_command == ATA_CMD_READ_MULTIPLE || current_command == 0x29 {
                            let ms = drive.controller.multiple_sectors as u32;
                            if drive.controller.num_sectors > ms {
                                drive.controller.buffer_size = ms as usize * SECTOR_SIZE;
                            } else {
                                drive.controller.buffer_size =
                                    drive.controller.num_sectors as usize * SECTOR_SIZE;
                            }
                        }
                        drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC;
                        drive.controller.error = AtaError::empty();
                        if drive.controller.num_sectors == 0 {
                            // Transfer complete.
                            // Bochs harddrv.cc read handler: curr_lsector = next_lsector
                            drive.curr_lsector = drive.next_lsector;
                            break;
                        } else {
                            drive.controller.status.insert(AtaStatus::DRQ);
                            if drive.transfer_for_guest(ImageTransfer::Read) {
                                drive.controller.buffer_index = 0;
                                need_raise_irq = true;
                                // Scalar data-port reads raise an interrupt at
                                // every completed ATA buffer. Stop this bulk
                                // call at the same boundary so REP can observe
                                // the IRQ before consuming the next buffer.
                                break;
                            } else {
                                need_abort_cmd = Some(current_command);
                                break;
                            }
                        }
                    }
                    ATA_CMD_IDENTIFY | ATA_CMD_IDENTIFY_PACKET if !qemu_mode => {
                        drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC;
                        drive.controller.error = AtaError::empty();
                        break;
                    }
                    ATA_CMD_PACKET => {
                        // Bochs: block reload happens at the lazy-load check at top
                        // of loop. Mark buffer as exhausted so next iteration triggers it.
                        drive.controller.buffer_index = drive.controller.buffer_size;
                    }
                    _ => {
                        drive.controller.status.remove(AtaStatus::DRQ);
                        break;
                    }
                }
            }

            // ATAPI DRQ cycle completion check
            if current_command == ATA_CMD_PACKET
                && drive.controller.drq_index >= drive.atapi.drq_bytes as u32
            {
                drive.controller.status.remove(AtaStatus::DRQ);
                drive.controller.drq_index = 0;
                drive.atapi.total_bytes_remaining -= drive.atapi.drq_bytes;
                // Bochs harddrv.cc
                if drive.atapi.total_bytes_remaining > 0 {
                    drive.controller.sector_count = (drive.controller.sector_count & 0xF8) | 0x02;
                    drive
                        .controller
                        .status
                        .insert(AtaStatus::DRDY | AtaStatus::DRQ);
                    drive
                        .controller
                        .status
                        .remove(AtaStatus::BSY | AtaStatus::ERR);
                    if drive.atapi.total_bytes_remaining < drive.controller.cylinder_no as i32 {
                        drive.controller.cylinder_no = drive.atapi.total_bytes_remaining as u16;
                    }
                    drive.atapi.drq_bytes = drive.controller.cylinder_no as i32;
                } else {
                    drive.controller.sector_count = (drive.controller.sector_count & 0xF8) | 0x03;
                    drive
                        .controller
                        .status
                        .remove(AtaStatus::BSY | AtaStatus::DRQ | AtaStatus::ERR);
                    drive.controller.status.insert(AtaStatus::DRDY);
                }
                need_raise_irq = true;
                // Stop after DRQ completion — caller should check status before continuing
                break;
            }
        }

        // Post-loop DRQ completion check: handles the case where the while loop
        // breaks early but drq_index has reached drq_bytes.
        // Matches Bochs harddrv.cc.
        if !need_raise_irq && need_abort_cmd.is_none() && current_command == ATA_CMD_PACKET {
            let drive = &mut self.channels[channel_num].drives[selected as usize];
            if drive.controller.drq_index >= drive.atapi.drq_bytes as u32
                && drive.atapi.drq_bytes > 0
            {
                drive.controller.status.remove(AtaStatus::DRQ);
                drive.controller.drq_index = 0;
                drive.atapi.total_bytes_remaining -= drive.atapi.drq_bytes;
                if drive.atapi.total_bytes_remaining > 0 {
                    // Bochs harddrv.cc
                    drive.controller.sector_count = (drive.controller.sector_count & 0xF8) | 0x02;
                    drive
                        .controller
                        .status
                        .insert(AtaStatus::DRDY | AtaStatus::DRQ);
                    drive
                        .controller
                        .status
                        .remove(AtaStatus::BSY | AtaStatus::ERR);
                    if drive.atapi.total_bytes_remaining < drive.controller.cylinder_no as i32 {
                        drive.controller.cylinder_no = drive.atapi.total_bytes_remaining as u16;
                    }
                    drive.atapi.drq_bytes = drive.controller.cylinder_no as i32;
                } else {
                    // Bochs harddrv.cc
                    drive.controller.sector_count = (drive.controller.sector_count & 0xF8) | 0x03;
                    drive
                        .controller
                        .status
                        .remove(AtaStatus::BSY | AtaStatus::DRQ | AtaStatus::ERR);
                    drive.controller.status.insert(AtaStatus::DRDY);
                }
                need_raise_irq = true;
            }
        }

        // Raise interrupt after drive borrow is released
        if let Some(cmd) = need_abort_cmd {
            self.command_aborted(channel_num, cmd, irq, pci_ide);
        } else if need_raise_irq {
            self.raise_interrupt(channel_num, irq, pci_ide);
        }

        total_copied
    }

    /// Write to ATA I/O port (Bochs `bx_hard_drive_c::write`, harddrv.cc+).
    ///
    /// ## Port Mapping (offsets from channel base address)
    ///
    /// | Offset | Port  | Register                                              |
    /// |--------|-------|-------------------------------------------------------|
    /// | 0x00   | 0x1F0 | Data (16/32-bit writes to sector buffer)              |
    /// | 0x01   | 0x1F1 | Features / Write Precompensation                      |
    /// | 0x02   | 0x1F2 | Sector Count                                          |
    /// | 0x03   | 0x1F3 | Sector Number / `LBA[7:0]`                            |
    /// | 0x04   | 0x1F4 | Cylinder Low / `LBA[15:8]`                            |
    /// | 0x05   | 0x1F5 | Cylinder High / `LBA[23:16]`                          |
    /// | 0x06   | 0x1F6 | Drive/Head (selects master/slave + LBA mode)          |
    /// | 0x07   | 0x1F7 | Command (clears pending IRQ, dispatches ATA command)  |
    /// | 0x16   | 0x3F6 | Device Control (nIEN, SRST)                           |
    ///
    /// ## Command Register Write (offset 0x07) — ATA Command Dispatch
    ///
    /// Writing to the command register clears any pending IRQ, then dispatches:
    /// - **0x10**: CALIBRATE DRIVE — moves head to cylinder 0
    /// - **0x20/0x21**: READ SECTORS (with/without retries) — PIO single-sector read
    /// - **0x30**: WRITE SECTORS — PIO single-sector write
    /// - **0x40/0x41**: READ VERIFY — verify sectors without data transfer
    /// - **0x70**: SEEK — move to specified CHS/LBA position
    /// - **0x90**: EXECUTE DEVICE DIAGNOSTIC — sets signature, returns error=0x01
    /// - **0x91**: INITIALIZE DRIVE PARAMETERS — sets logical CHS geometry
    /// - **0xC4**: READ MULTIPLE — PIO multi-sector read (multiple_sectors at a time)
    /// - **0xC5**: WRITE MULTIPLE — PIO multi-sector write
    /// - **0xC6**: SET MULTIPLE MODE — sets sectors-per-interrupt count
    /// - **0xEC**: IDENTIFY DEVICE — returns 512-byte device identification block
    /// - **0xEF**: SET FEATURES — sub-commands for transfer mode, cache control, etc.
    ///
    /// ## Data Port Write Protocol (offset 0x00)
    ///
    /// For WRITE SECTORS: host writes bytes into the controller buffer.
    /// When `buffer_index >= buffer_size`:
    /// - Writes sector(s) to disk image via `ide_write_sector()`
    /// - Decrements `num_sectors` via `increment_address()`
    /// - If `num_sectors > 0`: keeps DRQ=1, raises IRQ for next sector
    /// - If `num_sectors == 0`: clears DRQ, raises final completion IRQ
    pub fn write(
        &mut self,
        port: IoPort,
        value: u32,
        io_len: u8,
        irq: &mut super::irq::IrqFabric,
        pci_ide: &mut super::pci_ide::BxPciIde,
    ) {
        let channel_num = match self.port_to_channel(port) {
            Some(c) => c,
            None => return,
        };

        let qemu_mode = self.qemu_mode();
        let channel = &mut self.channels[channel_num];
        let base = channel.ioaddr1;
        let offset = if port == ATA_PRIMARY_CONTROL_PORT || port == ATA_SECONDARY_CONTROL_PORT {
            ATA_ALT_STATUS
        } else {
            port.offset_from(base)
        };
        if qemu_mode
            && (ATA_ERROR..ATA_STATUS).contains(&offset)
            && channel
                .selected_drive()
                .controller
                .status
                .intersects(AtaStatus::BSY | AtaStatus::DRQ)
        {
            return;
        }

        // Bochs harddrv.cc write(): "A write to any Command Block register
        // clears the HOB bit" — cleared unconditionally at the top of write()
        // for EVERY command-block port including the data register (0x00-0x07),
        // i.e. all except ATA_ALT_STATUS (0x206, the device-control port, whose
        // own write then re-derives read_hob from value bit 7).
        if (0..=7).contains(&offset) && !(qemu_mode && offset == ATA_DATA) {
            for drive in &mut channel.drives {
                drive.controller.control &= !0x80u8;
            }
        }

        match offset {
            ATA_DATA => {
                // Bochs harddrv.cc — data port write
                let drive = channel.selected_drive_mut();
                if drive.device_type == DeviceType::None {
                    return;
                }

                let bytes = io_len as usize;
                let idx = drive.controller.buffer_index;
                if idx + bytes > drive.controller.buffer.len() {
                    return;
                }
                let command = drive.controller.current_command;
                #[cfg(feature = "qemu-state")]
                if qemu_mode
                    && command == ATA_CMD_PACKET
                    && !AtapiPhase::Packet.matches(drive.controller.sector_count)
                {
                    return;
                }
                // QEMU accepts only full data-port words during an active PIO write.
                if qemu_mode
                    && (io_len == 1
                        || !drive.controller.status.contains(AtaStatus::DRQ)
                        || !(is_pio_disk_write(command) || command == ATA_CMD_PACKET)
                        || idx + bytes > drive.controller.buffer_size)
                {
                    return;
                }

                // Write bytes to buffer (little-endian)
                for b in 0..bytes {
                    drive.controller.buffer[idx + b] = ((value >> (b * 8)) & 0xFF) as u8;
                }
                drive.controller.buffer_index += bytes;

                // Check if buffer completely written
                if drive.controller.buffer_index >= drive.controller.buffer_size {
                    match command {
                        command if is_pio_disk_write(command) => {
                            // Bochs harddrv.cc
                            // Write sector(s) to disk
                            if drive.transfer_for_guest(ImageTransfer::Write) {
                                // Recalculate buffer_size for WRITE MULTIPLE
                                if command == ATA_CMD_WRITE_MULTIPLE || command == 0x39 {
                                    let ms = drive.controller.multiple_sectors as u32;
                                    if drive.controller.num_sectors > ms {
                                        drive.controller.buffer_size = ms as usize * SECTOR_SIZE;
                                    } else {
                                        drive.controller.buffer_size =
                                            drive.controller.num_sectors as usize * SECTOR_SIZE;
                                    }
                                }

                                drive.controller.buffer_index = 0;

                                if drive.controller.num_sectors != 0 {
                                    // More sectors to write — keep DRQ, raise IRQ
                                    drive.controller.status =
                                        AtaStatus::DRDY | AtaStatus::DSC | AtaStatus::DRQ;
                                    drive.controller.error = AtaError::empty();
                                } else {
                                    // All sectors written — clear DRQ
                                    drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC;
                                    drive.controller.error = AtaError::empty();
                                    // Bochs harddrv.cc write handler "no more
                                    // sectors to write": curr_lsector = next_lsector
                                    drive.curr_lsector = drive.next_lsector;
                                }

                                // Bochs harddrv.cc: raise_interrupt(channel)
                                // Raises for both "more sectors" and "done"
                                self.raise_interrupt(channel_num, irq, pci_ide);
                            } else {
                                // Bochs harddrv.cc: an ide_write_sector() failure
                                // routes through command_aborted, which clears
                                // current_command/buffer_index, sets DRDY|ERR (DSC
                                // preserved), and RAISES the interrupt — so a guest
                                // polling for the write-completion IRQ is not left
                                // hung. (Was a manual register poke with no IRQ.)
                                tracing::error!("ATA: ide_write_sector failed");
                                self.command_aborted(channel_num, command, irq, pci_ide);
                            }
                        }
                        ATA_CMD_PACKET => {
                            // ATAPI: 12-byte CDB completely written — dispatch ATAPI command
                            // Bochs harddrv.cc
                            self.handle_atapi_command(channel_num, irq, pci_ide);
                        }
                        _ => {
                            // Unknown command writing data — shouldn't happen
                            tracing::warn!("ATA: data write for unknown command {:#04x}", command);
                        }
                    }
                }
            }
            ATA_ERROR => {
                // Features register (write) — Bochs WRITE_FEATURES macro
                let val = value as u8;
                for drive in &mut channel.drives {
                    drive.controller.hob.feature = drive.controller.features;
                    drive.controller.features = val;
                }
            }
            ATA_SECTOR_COUNT => {
                // Bochs WRITE_SECTOR_COUNT macro — saves HOB on both drives
                let val = value as u8;
                for drive in &mut channel.drives {
                    drive.controller.hob.nsector = drive.controller.sector_count;
                    drive.controller.sector_count = val;
                }
            }
            ATA_SECTOR_NUM => {
                // Bochs WRITE_SECTOR_NUMBER macro — saves HOB on both drives
                let val = value as u8;
                for drive in &mut channel.drives {
                    drive.controller.hob.sector = drive.controller.sector_no;
                    drive.controller.sector_no = val;
                }
            }
            ATA_CYL_LOW => {
                // Bochs WRITE_CYLINDER_LOW macro — saves HOB on both drives
                let val = value as u8;
                for drive in &mut channel.drives {
                    drive.controller.hob.lcyl = (drive.controller.cylinder_no & 0xFF) as u8;
                    drive.controller.cylinder_no =
                        (drive.controller.cylinder_no & 0xFF00) | (val as u16);
                }
            }
            ATA_CYL_HIGH => {
                // Bochs WRITE_CYLINDER_HIGH macro — saves HOB on both drives
                let val = value as u8;
                for drive in &mut channel.drives {
                    drive.controller.hob.hcyl = (drive.controller.cylinder_no >> 8) as u8;
                    drive.controller.cylinder_no =
                        (drive.controller.cylinder_no & 0x00FF) | ((val as u16) << 8);
                }
            }
            ATA_DRIVE_HEAD => {
                let value = value as u8;
                channel.drive_select = if (value & 0x10) != 0 { 1 } else { 0 };
                for drive in &mut channel.drives {
                    drive.controller.lba_mode = (value & 0x40) != 0;
                    drive.controller.head_no = value & 0x0F;
                }
            }
            ATA_STATUS => {
                // Command register (write) — clears pending IRQ first
                // Bochs harddrv.cc

                // Bochs harddrv.cc: ignore command if slave selected but not present
                if channel.drive_select == 1 && channel.drives[1].device_type == DeviceType::None {
                    tracing::trace!(
                        "ATA ch{}: command {:#04x} ignored, slave not present",
                        channel_num,
                        value
                    );
                    return;
                }

                // Bochs harddrv.cc: DEV_pic_lower_irq() before command dispatch
                // Explicitly lower the IRQ line before dispatching a new command.
                {
                    let drive = channel.selected_drive_mut();
                    drive.controller.interrupt_pending = false;
                }
                {
                    let line = match channel_num {
                        0 => 14u8,
                        _ => 15u8,
                    };
                    // Bochs DEV_pic_lower_irq() — PIC forwards to IOAPIC synchronously.
                    irq.lower(IrqLine(line));
                }

                let drive = channel.selected_drive();
                let busy = drive.controller.status.contains(AtaStatus::BSY);
                let qemu_transfer = qemu_mode && drive.controller.status.contains(AtaStatus::DRQ);
                let packet_reset = qemu_mode
                    && drive.device_type == DeviceType::Cdrom
                    && value as u8 == ATA_CMD_DEVICE_RESET;
                if !packet_reset && (busy || qemu_transfer) {
                    tracing::trace!(
                        "ATA ch{}: command {:#04x} sent during an active command, ignoring",
                        channel_num,
                        value
                    );
                    return;
                }
                #[cfg(feature = "qemu-state")]
                if packet_reset {
                    channel.qemu_atapi_reply = None;
                }

                self.execute_command(channel_num, value as u8, irq, pci_ide);
            }
            ATA_ALT_STATUS => {
                // Device control register (Bochs harddrv.cc)
                // Writes go to BOTH drives on the channel
                let value = value as u8;
                let prev_nien = (channel.drives[0].controller.control & 0x02) != 0;
                let new_nien = (value & 0x02) != 0;
                if new_nien != prev_nien {
                    tracing::trace!(
                        "ATA: nIEN ch{} {} → {} (ctrl={:#04x})",
                        channel_num,
                        if prev_nien { "1" } else { "0" },
                        if new_nien { "1" } else { "0" },
                        value
                    );
                }
                let prev_reset = channel.drives[0].controller.control & 0x04;

                // Bochs harddrv.cc: Store control FIRST, then override
                // during reset transitions (Bochs uses struct fields; we use raw byte).
                for d in 0..2 {
                    channel.drives[d].controller.control = value;
                }
                tracing::debug!(
                    target: "irq",
                    "IDE: device control ch{channel_num} <- {value:#04x} (nIEN {})",
                    if (value & 0x02) != 0 { 1 } else { 0 }
                );

                // Bochs harddrv.cc: nIEN transitions have NO interrupt side
                // effects — an interrupt raised while nIEN=1 is dropped, never
                // latched for redelivery on 1→0. (rusty previously re-raised
                // here to paper over instant command completion; the seek
                // timer restored Bochs's async completion, so the redelivery
                // only injected stale edges into libata's frozen-port paths.)

                // Software reset — affects both drives
                if (value & 0x04) != 0 && prev_reset == 0 {
                    // Transition 0→1: Assert SRST (Bochs harddrv.cc)
                    tracing::trace!("ATA: Software reset asserted ch={}", channel_num);
                    if qemu_mode {
                        pci_ide.pending_timer_arm[channel_num] = None;
                        pci_ide.bmdma[channel_num].data_ready = false;
                    }
                    #[cfg(feature = "qemu-state")]
                    {
                        channel.qemu_atapi_reply = None;
                    }
                    for d in 0..2 {
                        // Bochs: BSY=1, DRDY=0, WF=0, DSC=1, DRQ=0, CORR=0, ERR=0
                        channel.drives[d].controller.status = AtaStatus::BSY | AtaStatus::DSC;
                        channel.drives[d].controller.reset_in_progress = true;
                        channel.drives[d].controller.error = AtaError::from_bits_retain(0x01); // diagnostic: no error
                        channel.drives[d].controller.current_command = 0;
                        channel.drives[d].controller.buffer_index = 0;
                        channel.drives[d].controller.multiple_sectors = 0;
                        channel.drives[d].controller.lba_mode = false;
                        // Bochs harddrv.cc: disable_irq = 0 (clear nIEN)
                        channel.drives[d].controller.control &= !0x02u8;
                        channel.drives[d].controller.interrupt_pending = false;
                    }
                    // Bochs harddrv.cc: DEV_pic_lower_irq()
                    let line = if channel_num == 0 { 14u8 } else { 15u8 };
                    // Bochs DEV_pic_lower_irq() — PIC forwards to IOAPIC synchronously.
                    irq.lower(IrqLine(line));
                } else if (value & 0x04) == 0 && channel.drives[0].controller.reset_in_progress {
                    // Transition 1→0: Deassert SRST (Bochs harddrv.cc)
                    tracing::trace!("ATA: Software reset deasserted ch={}", channel_num);
                    for d in 0..2 {
                        channel.drives[d].controller.reset_in_progress = false;
                        channel.drives[d].controller.status = AtaStatus::DRDY | AtaStatus::DSC;
                        // Bochs set_signature(): head_no=0, sector_count=1, sector_no=1
                        channel.drives[d].controller.head_no = 0;
                        channel.drives[d].controller.sector_count = 1;
                        channel.drives[d].controller.sector_no = 1;
                        // Bochs set_signature(): HD → cylinder_no=0, CDROM → 0xEB14, absent → 0xFFFF
                        match channel.drives[d].device_type {
                            DeviceType::Disk => {
                                channel.drives[d].controller.cylinder_no = 0;
                                // Bochs set_signature(): signing an HD also resets
                                // the channel's drive_select to 0 (master).
                                channel.drive_select = 0;
                            }
                            DeviceType::Cdrom => {
                                channel.drives[d].controller.cylinder_no = 0xEB14;
                            }
                            DeviceType::None => {
                                channel.drives[d].controller.cylinder_no = 0xFFFF;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Abort the current command (Bochs harddrv.cc).
    ///
    /// Sets error register to ABRT, clears BSY/DRQ/CORR, sets DRDY/ERR.
    /// Preserves DSC (seek_complete) — matches Bochs harddrv.cc.
    fn command_aborted(
        &mut self,
        channel_num: usize,
        _value: u8,
        irq: &mut super::irq::IrqFabric,
        pci_ide: &mut super::pci_ide::BxPciIde,
    ) {
        {
            let drive = self.channels[channel_num].selected_drive_mut();
            drive.controller.current_command = 0;
            // Bochs: clears busy, drq, corrected_data, write_fault; sets drive_ready, err
            // Does NOT touch seek_complete (DSC) — preserve it
            let dsc = drive.controller.status & AtaStatus::DSC;
            drive.controller.status = AtaStatus::DRDY | AtaStatus::ERR | dsc;
            drive.controller.error = AtaError::ABRT;
            drive.controller.buffer_index = 0;
        }
        // Bochs harddrv.cc: raise_interrupt(channel)
        self.raise_interrupt(channel_num, irq, pci_ide);
    }

    /// Initialize an ATAPI command response (Bochs init_send_atapi_command, harddrv.cc)
    fn init_send_atapi_command(
        &mut self,
        channel_num: usize,
        command: u8,
        req_length: i32,
        alloc_length: i32,
        lazy: bool,
    ) {
        let qemu_mode = self.qemu_mode();
        let drive = self.channels[channel_num].selected_drive_mut();
        // Bochs harddrv.cc
        let mut byte_count = drive.controller.cylinder_no as i32;
        if byte_count == 0xFFFF_i32 {
            byte_count = 0xFFFE;
        }
        if (byte_count & 1) != 0 && (alloc_length > byte_count) {
            byte_count -= 1;
        }

        let alloc_length = if alloc_length == 0 && !qemu_mode {
            byte_count
        } else {
            alloc_length
        };

        // Bochs sets individual fields: busy=1, drive_ready=1, drq=0, err=0
        // preserving other bits like seek_complete (DSC).
        drive
            .controller
            .status
            .remove(AtaStatus::DRQ | AtaStatus::ERR);
        drive
            .controller
            .status
            .insert(AtaStatus::BSY | AtaStatus::DRDY);

        if lazy {
            drive.controller.buffer_index = drive.controller.buffer_size;
        } else {
            drive.controller.buffer_index = 0;
        }
        drive.controller.drq_index = 0;

        if byte_count > req_length {
            byte_count = req_length;
        }
        if byte_count > alloc_length {
            byte_count = alloc_length;
        }

        if !(qemu_mode && drive.controller.packet_dma) {
            drive.controller.cylinder_no = byte_count as u16;
        }
        drive.atapi.command = command;
        drive.atapi.drq_bytes = byte_count;
        drive.atapi.total_bytes_remaining = if req_length < alloc_length {
            req_length
        } else {
            alloc_length
        };
    }

    /// Set ATAPI command error (Bochs atapi_cmd_error, harddrv.cc)
    ///
    /// Bochs sets individual fields: busy=0, drive_ready=1, write_fault=0, drq=0, err=1
    /// preserving other bits like seek_complete (DSC).
    fn atapi_cmd_error(&mut self, channel_num: usize, sense_key: SenseKey, asc: Asc) {
        let qemu_mode = self.qemu_mode();
        let drive = self.channels[channel_num].selected_drive_mut();
        drive.controller.error = AtaError::from_bits_retain((sense_key as u8) << 4);
        drive.controller.sector_count = (drive.controller.sector_count & 0xF8) | 0x03; // i_o=1, c_d=1
        drive
            .controller
            .status
            .remove(AtaStatus::BSY | AtaStatus::DWF | AtaStatus::DRQ);
        drive
            .controller
            .status
            .insert(AtaStatus::DRDY | AtaStatus::ERR);

        drive.sense.sense_key = sense_key as u8;
        drive.sense.asc = asc as u8;
        drive.sense.ascq = 0;
        if qemu_mode {
            drive.controller.status = AtaStatus::DRDY | AtaStatus::ERR;
        }
    }

    /// Set ATAPI command completed (no data) (Bochs atapi_cmd_nop, harddrv.cc)
    ///
    /// Bochs sets individual fields: busy=0, drive_ready=1, drq=0, err=0
    /// preserving other bits like seek_complete (DSC).
    fn atapi_cmd_nop(&mut self, channel_num: usize) {
        let qemu_mode = self.qemu_mode();
        let drive = self.channels[channel_num].selected_drive_mut();
        drive.controller.sector_count = (drive.controller.sector_count & 0xF8) | 0x03; // i_o=1, c_d=1
        drive
            .controller
            .status
            .remove(AtaStatus::BSY | AtaStatus::DRQ | AtaStatus::ERR);
        drive.controller.status.insert(AtaStatus::DRDY);
        if qemu_mode {
            drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC;
            drive.controller.error = AtaError::empty();
        }
    }

    #[cfg(feature = "qemu-state")]
    pub(super) fn atapi_dma_read_error(
        &mut self,
        channel: usize,
        irq: &mut super::irq::IrqFabric,
        pci: &mut super::pci_ide::BxPciIde,
    ) {
        let (key, asc) = if self.channels[channel].selected_drive().cdrom.ready {
            (SenseKey::IllegalRequest, Asc::LogicalBlockOor)
        } else {
            (SenseKey::NotReady, Asc::MediumNotPresent)
        };
        self.atapi_cmd_error(channel, key, asc);
        self.raise_interrupt(channel, irq, pci);
    }

    #[cfg(feature = "qemu-state")]
    fn read_qemu_atapi_reply(
        &mut self,
        channel: usize,
        out: &mut [u8],
        element: usize,
        irq: &mut super::irq::IrqFabric,
        pci: &mut super::pci_ide::BxPciIde,
    ) -> Option<usize> {
        let bus = &mut self.channels[channel];
        let reply = bus.qemu_atapi_reply.as_mut()?;
        let count = reply.read(out, element);
        if reply.complete() {
            bus.qemu_atapi_reply = None;
            let ata = &mut bus.selected_drive_mut().controller;
            ata.status = AtaStatus::DRDY | AtaStatus::DSC;
            ata.error = AtaError::empty();
            ata.sector_count = AtapiPhase::Complete.set(ata.sector_count);
            self.raise_interrupt(channel, irq, pci);
        }
        Some(count)
    }

    /// Signal data ready to send (Bochs ready_to_send_atapi, harddrv.cc)
    ///
    /// Bochs sets individual fields: busy=0, drq=1, err=0
    /// preserving other bits like drive_ready (DRDY) and seek_complete (DSC).
    ///
    /// If packet_dma is set (features bit 0 was 1 on PACKET command),
    /// signals DMA engine instead of raising interrupt for PIO.
    /// Bochs harddrv.cc
    pub(crate) fn ready_to_send_atapi(
        &mut self,
        channel_num: usize,
        irq: &mut super::irq::IrqFabric,
        pci_ide: &mut super::pci_ide::BxPciIde,
    ) {
        let drive = self.channels[channel_num].selected_drive_mut();
        if pci_ide.qemu_mode()
            && !drive.controller.packet_dma
            && drive.atapi.total_bytes_remaining == 0
        {
            self.atapi_cmd_nop(channel_num);
            self.raise_interrupt(channel_num, irq, pci_ide);
            return;
        }
        #[cfg(feature = "qemu-state")]
        if drive.controller.packet_dma && pci_ide.qemu_mode() {
            drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC | AtaStatus::DRQ;
            if super::qemu_atapi::AtapiReadCommand::from_opcode(drive.atapi.command).is_some() {
                drive.controller.status.insert(AtaStatus::BSY);
            }
            drive.controller.buffer_index = drive.controller.buffer_size;
            pci_ide.bmdma_start_transfer(channel_num as u8);
            return;
        }
        drive.controller.sector_count = (drive.controller.sector_count & 0xF8) | 0x02; // i_o=1, c_d=0
        drive
            .controller
            .status
            .remove(AtaStatus::BSY | AtaStatus::ERR);
        drive.controller.status.insert(AtaStatus::DRQ);

        // Bochs harddrv.cc: DMA vs PIO branch
        if drive.controller.packet_dma {
            tracing::trace!("ATAPI: ready_to_send_atapi DMA path ch={}", channel_num);
            pci_ide.bmdma_start_transfer(channel_num as u8);
        } else {
            self.raise_interrupt(channel_num, irq, pci_ide);
        }
    }

    #[cfg(feature = "qemu-state")]
    fn handle_qemu_atapi_control(
        &mut self,
        channel: usize,
        irq: &mut super::irq::IrqFabric,
        pci: &mut super::pci_ide::BxPciIde,
    ) -> bool {
        let drive = self.channels[channel].selected_drive_mut();
        let command = drive.controller.buffer[0];
        if !matches!(command, 0x03 | 0x12 | 0x46 | 0x4A) {
            if drive.sense.sense_key == SenseKey::UnitAttention as u8 {
                // QEMU reports CHECK CONDITION until REQUEST SENSE consumes it.
                drive.controller.error =
                    AtaError::from_bits_retain(0x20 | (SenseKey::UnitAttention as u8) << 4);
                drive.controller.status = AtaStatus::ERR;
                drive.controller.sector_count = 0;
                self.raise_interrupt(channel, irq, pci);
                return true;
            }
            if drive.cdrom.ready && drive.status_changed != 0 {
                let (key, asc, next) = if drive.status_changed == 1 {
                    (SenseKey::NotReady, Asc::MediumNotPresent, -1)
                } else {
                    (SenseKey::UnitAttention, Asc::MediumMayHaveChanged, 0)
                };
                drive.status_changed = next;
                self.atapi_cmd_error(channel, key, asc);
                self.raise_interrupt(channel, irq, pci);
                return true;
            }
        }

        match command {
            0x00 => {
                if drive.cdrom.ready {
                    self.atapi_cmd_nop(channel);
                } else {
                    self.atapi_cmd_error(channel, SenseKey::NotReady, Asc::MediumNotPresent);
                }
            }
            0x1B => {
                let control = drive.controller.buffer[4];
                let start = control & 1 != 0;
                let load_or_eject = control & 2 != 0 && control & 0xF0 == 0;
                let inserted = drive.has_optical_medium();
                if load_or_eject && !start && !drive.qemu_optical.tray_open && drive.cdrom.locked {
                    let key = if inserted {
                        SenseKey::NotReady
                    } else {
                        SenseKey::IllegalRequest
                    };
                    self.atapi_cmd_error(channel, key, Asc::MediaRemovalPrevented);
                } else {
                    if load_or_eject {
                        drive.qemu_optical.tray_open = !start;
                        drive.cdrom.ready = start && inserted;
                    }
                    self.atapi_cmd_nop(channel);
                }
            }
            0x1E => {
                drive.cdrom.locked = drive.controller.buffer[4] & 1 != 0;
                self.atapi_cmd_nop(channel);
            }
            0x4A if drive.controller.buffer[1] & 1 != 0 => {
                let cdb = &drive.controller.buffer;
                let allocation = i32::from(u16::from_be_bytes([cdb[7], cdb[8]]));
                let len = if cdb[4] & (1 << 4) != 0 {
                    let optical = &mut drive.qemu_optical;
                    let (event, status) = if optical.tray_open {
                        (0, 1)
                    } else {
                        let event = if core::mem::take(&mut optical.new_media) {
                            4
                        } else if core::mem::take(&mut optical.eject_requested) {
                            1
                        } else {
                            0
                        };
                        (event, u8::from(drive.cdrom.ready) << 1)
                    };
                    drive.controller.buffer[..8].copy_from_slice(&[
                        0,
                        4,
                        4,
                        1 << 4,
                        event,
                        status,
                        0,
                        0,
                    ]);
                    8
                } else {
                    drive.controller.buffer[..4].copy_from_slice(&[0, 0, 0x80, 1 << 4]);
                    4
                };
                if allocation != 0 {
                    self.init_send_atapi_command(channel, command, len, allocation, false);
                    self.ready_to_send_atapi(channel, irq, pci);
                    return true;
                }
                self.atapi_cmd_nop(channel);
            }
            _ => return false,
        }
        self.raise_interrupt(channel, irq, pci);
        true
    }

    /// Handle an ATAPI command (Bochs harddrv.cc)
    fn handle_atapi_command(
        &mut self,
        channel_num: usize,
        irq: &mut super::irq::IrqFabric,
        pci_ide: &mut super::pci_ide::BxPciIde,
    ) {
        #[cfg(feature = "qemu-state")]
        if self.qemu_mode() && self.handle_qemu_atapi_control(channel_num, irq, pci_ide) {
            return;
        }
        let qemu_mode = self.qemu_mode();
        let drive = self.channels[channel_num].selected_drive_mut();
        let atapi_command = drive.controller.buffer[0];
        drive.controller.buffer_size = CDROM_SECTOR_SIZE;

        tracing::trace!(
            "ATAPI: cmd={:#04x} ch={} sc={}",
            atapi_command,
            channel_num,
            drive.status_changed
        );

        // Clear sense unless REQUEST SENSE
        if !qemu_mode && atapi_command != 0x03 {
            drive.sense.sense_key = SenseKey::None as u8;
            drive.sense.asc = 0;
            drive.sense.ascq = 0;
        }

        match atapi_command {
            0x00 => {
                // TEST UNIT READY — Bochs harddrv.cc
                // Three-state media change simulation
                let sc = drive.status_changed;
                let ready = drive.cdrom.ready;
                if sc == 1 {
                    // Simulate tray open
                    self.atapi_cmd_error(channel_num, SenseKey::NotReady, Asc::MediumNotPresent);
                    self.channels[channel_num]
                        .selected_drive_mut()
                        .status_changed = -1;
                } else if sc == -1 {
                    // Simulate tray close — report UNIT_ATTENTION
                    self.atapi_cmd_error(
                        channel_num,
                        SenseKey::UnitAttention,
                        Asc::MediumMayHaveChanged,
                    );
                    // Set ascq=1 (Bochs harddrv.cc)
                    let d = self.channels[channel_num].selected_drive_mut();
                    d.sense.ascq = 1;
                    d.status_changed = 0;
                } else if ready {
                    self.atapi_cmd_nop(channel_num);
                } else {
                    self.atapi_cmd_error(channel_num, SenseKey::NotReady, Asc::MediumNotPresent);
                }
                self.raise_interrupt(channel_num, irq, pci_ide);
            }
            0x03 => {
                // REQUEST SENSE
                let drive = self.channels[channel_num].selected_drive_mut();
                let alloc_length = drive.controller.buffer[4] as i32;
                self.init_send_atapi_command(channel_num, atapi_command, 18, alloc_length, false);
                let drive = self.channels[channel_num].selected_drive_mut();
                // Fill sense data
                drive.controller.buffer[0] = 0x70 | (1 << 7);
                drive.controller.buffer[1] = 0;
                drive.controller.buffer[2] = drive.sense.sense_key;
                for i in 3..8 {
                    drive.controller.buffer[i] = 0;
                }
                drive.controller.buffer[7] = 17 - 7;
                for i in 8..12 {
                    drive.controller.buffer[i] = 0;
                }
                drive.controller.buffer[12] = drive.sense.asc;
                drive.controller.buffer[13] = drive.sense.ascq;
                drive.controller.buffer[14] = drive.sense.fruc;
                for i in 15..18 {
                    drive.controller.buffer[i] = 0;
                }

                if drive.sense.sense_key == SenseKey::UnitAttention as u8 {
                    drive.sense.sense_key = SenseKey::None as u8;
                }
                self.ready_to_send_atapi(channel_num, irq, pci_ide);
            }
            0x12 => {
                // INQUIRY
                let drive = self.channels[channel_num].selected_drive_mut();
                let alloc_length = drive.controller.buffer[4] as i32;
                self.init_send_atapi_command(channel_num, atapi_command, 36, alloc_length, false);
                let drive = self.channels[channel_num].selected_drive_mut();

                for i in 0..36 {
                    drive.controller.buffer[i] = 0;
                }
                drive.controller.buffer[0] = 0x05; // CD-ROM
                drive.controller.buffer[1] = 0x80; // Removable
                drive.controller.buffer[2] = 0x00; // Version
                drive.controller.buffer[3] = 0x21; // ATAPI-2
                drive.controller.buffer[4] = 31; // additional length

                // Bochs harddrv.cc INQUIRY: vendor "BOCHS   "
                let vendor = b"BOCHS   ";
                for (i, &b) in vendor.iter().enumerate() {
                    drive.controller.buffer[8 + i] = b;
                }
                // Product ID "Generic CD-ROM  "
                let product = b"Generic CD-ROM  ";
                for (i, &b) in product.iter().enumerate() {
                    drive.controller.buffer[16 + i] = b;
                }
                // Bochs harddrv.cc: with more than one CD-ROM configured, the
                // device number disambiguates the product ID's last byte.
                if self.cdrom_count() > 1 {
                    let device_num = self.channels[channel_num].selected_drive().device_num;
                    self.channels[channel_num]
                        .selected_drive_mut()
                        .controller
                        .buffer[31] = device_num;
                }
                let drive = self.channels[channel_num].selected_drive_mut();
                // Revision "1.0 "
                let rev = b"1.0 ";
                for (i, &b) in rev.iter().enumerate() {
                    drive.controller.buffer[32 + i] = b;
                }

                self.ready_to_send_atapi(channel_num, irq, pci_ide);
            }
            0x1B => {
                // START STOP UNIT — just succeed
                self.atapi_cmd_nop(channel_num);
                self.raise_interrupt(channel_num, irq, pci_ide);
            }
            0x1E => {
                // PREVENT/ALLOW MEDIUM REMOVAL
                let drive = self.channels[channel_num].selected_drive_mut();
                let prevent = (drive.controller.buffer[4] & 1) != 0;
                if drive.cdrom.ready {
                    drive.cdrom.locked = prevent;
                    self.atapi_cmd_nop(channel_num);
                } else {
                    self.atapi_cmd_error(channel_num, SenseKey::NotReady, Asc::MediumNotPresent);
                }
                self.raise_interrupt(channel_num, irq, pci_ide);
            }
            0x42 => {
                // READ SUB-CHANNEL — Bochs harddrv.cc case 0x42 delegates to
                // cdrom_base_c::read_sub_channel (cdrom.cc), which synthesizes
                // the response from constants (no audio support): a 4-byte
                // header, and with SubQ set a per-format data block. A format
                // outside 1..=3 makes it return 0, which Bochs reports as
                // ILLEGAL_REQUEST / invalid field in the command packet.
                let drive = self.channels[channel_num].selected_drive_mut();
                let ready = drive.cdrom.ready;
                let msf = (drive.controller.buffer[1] >> 1) & 1 != 0;
                let sub_q = (drive.controller.buffer[2] >> 6) & 1 != 0;
                let data_format = drive.controller.buffer[3];
                let alloc_length =
                    ((drive.controller.buffer[7] as i32) << 8) | drive.controller.buffer[8] as i32;

                if !ready {
                    self.atapi_cmd_error(channel_num, SenseKey::NotReady, Asc::MediumNotPresent);
                    self.raise_interrupt(channel_num, irq, pci_ide);
                    return;
                }

                // Bochs cdrom.cc read_sub_channel: `ret_len = 4` header first.
                let mut buf = [0u8; 24];
                buf[3] = 4;
                let mut ret_len: usize = 4;
                if sub_q {
                    // !sub_q == header only
                    match data_format {
                        1 => {
                            buf[2] = 0; // length (MSB -> LSB)
                            buf[3] = 12;
                            buf[4] = 1; // format code = 1
                            buf[5] = 0; // ADR | CONTROL
                            buf[6] = 1; // track number
                            buf[7] = 1; // index number
                            if msf {
                                // Bochs uses a hardcoded lba of 0 plus the
                                // 2-second (150 frame) lead-in.
                                let lba: u32 = 2 * 75;
                                let mins = ((lba / 75) / 60) as u8;
                                let secs = ((lba / 75) % 60) as u8;
                                let frames = (lba % 75) as u8;
                                buf[8] = 0; // Absolute CD address (H = 0)
                                buf[9] = mins;
                                buf[10] = secs;
                                buf[11] = frames;
                                buf[12] = 0; // Track-relative CD address (H = 0)
                                buf[13] = mins;
                                buf[14] = secs;
                                buf[15] = frames;
                            } else {
                                // LBA format
                                buf[8] = 0;
                                buf[9] = 0;
                                buf[10] = 0;
                                buf[11] = 1;
                                buf[12] = 0;
                                buf[13] = 0;
                                buf[14] = 0;
                                buf[15] = 1;
                            }
                            ret_len = 16;
                        }
                        2 => {
                            buf[3] = 20;
                            buf[4] = 2;
                            buf[8] = 0; // no MCN
                            buf[22] = 0; // zero
                            buf[23] = 0; // AFRAME
                            ret_len = 24;
                        }
                        3 => {
                            buf[3] = 20;
                            buf[4] = 3;
                            buf[5] = (1 << 4) | 4; // 0x14
                            buf[6] = 1;
                            buf[7] = 0; // reserved
                            buf[8] = 0; // no ISRC
                            buf[21] = 0; // zero
                            buf[22] = 0; // AFRAME
                            buf[23] = 0; // reserved
                            ret_len = 24;
                        }
                        _ => ret_len = 0,
                    }
                }

                if ret_len == 0 {
                    // Bochs: "Read sub-channel with SubQ not implemented".
                    self.atapi_cmd_error(
                        channel_num,
                        SenseKey::IllegalRequest,
                        Asc::InvFieldInCmdPacket,
                    );
                    self.raise_interrupt(channel_num, irq, pci_ide);
                    return;
                }

                self.init_send_atapi_command(
                    channel_num,
                    atapi_command,
                    ret_len as i32,
                    alloc_length,
                    false,
                );
                let drive = self.channels[channel_num].selected_drive_mut();
                drive.controller.buffer[..ret_len].copy_from_slice(&buf[..ret_len]);
                self.ready_to_send_atapi(channel_num, irq, pci_ide);
            }
            // Audio playback commands. Bochs harddrv.cc delegates each to the
            // cdrom backend (play_audio / play_audio_msf / stop_audio /
            // pause_resume_audio); cdrom_base_c implements none of them and
            // returns 0, so the disk-image backend always takes the failure
            // branch: ILLEGAL_REQUEST with "invalid field in command packet"
            // (NOT the illegal-opcode the default arm would produce).
            0x45 | 0xA5 | 0x47 | 0x4B | 0x4E => {
                self.atapi_cmd_error(
                    channel_num,
                    SenseKey::IllegalRequest,
                    Asc::InvFieldInCmdPacket,
                );
                self.raise_interrupt(channel_num, irq, pci_ide);
            }
            0x25 => {
                // READ CAPACITY
                let drive = self.channels[channel_num].selected_drive_mut();
                let ready = drive.cdrom.ready;
                let cap = drive.cdrom.max_lba;
                self.init_send_atapi_command(channel_num, atapi_command, 8, 8, false);
                let drive = self.channels[channel_num].selected_drive_mut();
                if ready {
                    drive.controller.buffer[0] = ((cap >> 24) & 0xFF) as u8;
                    drive.controller.buffer[1] = ((cap >> 16) & 0xFF) as u8;
                    drive.controller.buffer[2] = ((cap >> 8) & 0xFF) as u8;
                    drive.controller.buffer[3] = (cap & 0xFF) as u8;
                    drive.controller.buffer[4] = 0; // block size = 2048
                    drive.controller.buffer[5] = 0;
                    drive.controller.buffer[6] = (CDROM_SECTOR_SIZE >> 8) as u8;
                    drive.controller.buffer[7] = (CDROM_SECTOR_SIZE & 0xFF) as u8;
                    self.ready_to_send_atapi(channel_num, irq, pci_ide);
                } else {
                    self.atapi_cmd_error(channel_num, SenseKey::NotReady, Asc::MediumNotPresent);
                    self.raise_interrupt(channel_num, irq, pci_ide);
                }
            }
            0x28 | 0xA8 => {
                // READ (10) / READ (12)
                let drive = self.channels[channel_num].selected_drive_mut();
                let cdb = &drive.controller.buffer;
                let mut transfer_length = if atapi_command == 0x28 {
                    u32::from(u16::from_be_bytes([cdb[7], cdb[8]]))
                } else {
                    u32::from_be_bytes([cdb[6], cdb[7], cdb[8], cdb[9]])
                };
                let lba = ((drive.controller.buffer[2] as u32) << 24)
                    | ((drive.controller.buffer[3] as u32) << 16)
                    | ((drive.controller.buffer[4] as u32) << 8)
                    | drive.controller.buffer[5] as u32;
                let ready = drive.cdrom.ready;
                let max_lba = drive.cdrom.max_lba;

                if !ready {
                    self.atapi_cmd_error(channel_num, SenseKey::NotReady, Asc::MediumNotPresent);
                    self.raise_interrupt(channel_num, irq, pci_ide);
                    return;
                }
                if qemu_mode && transfer_length == 0 {
                    self.atapi_cmd_nop(channel_num);
                    self.raise_interrupt(channel_num, irq, pci_ide);
                    return;
                }
                if lba > max_lba
                    || (qemu_mode
                        && u64::from(lba) + u64::from(transfer_length) > u64::from(max_lba) + 1)
                {
                    self.atapi_cmd_error(
                        channel_num,
                        SenseKey::IllegalRequest,
                        Asc::LogicalBlockOor,
                    );
                    self.raise_interrupt(channel_num, irq, pci_ide);
                    return;
                }
                // Bochs harddrv.cc — clip transfer when read extends past end of disc
                transfer_length =
                    u64::from(transfer_length).min(u64::from(max_lba - lba) + 1) as u32;
                if transfer_length == 0 {
                    self.atapi_cmd_nop(channel_num);
                    self.raise_interrupt(channel_num, irq, pci_ide);
                    return;
                }

                tracing::trace!(
                    "ATAPI: READ({}) LBA={} len={} sectors",
                    if atapi_command == 0x28 { 10 } else { 12 },
                    lba,
                    transfer_length
                );

                let Ok(total_bytes) =
                    i32::try_from(u64::from(transfer_length) * CDROM_SECTOR_SIZE as u64)
                else {
                    self.atapi_cmd_error(
                        channel_num,
                        SenseKey::IllegalRequest,
                        Asc::InvFieldInCmdPacket,
                    );
                    self.raise_interrupt(channel_num, irq, pci_ide);
                    return;
                };
                self.init_send_atapi_command(
                    channel_num,
                    atapi_command,
                    total_bytes,
                    total_bytes,
                    true,
                );
                let drive = self.channels[channel_num].selected_drive_mut();
                drive.cdrom.remaining_blocks = total_bytes / CDROM_SECTOR_SIZE as i32;
                drive.cdrom.next_lba = lba;
                // Bochs harddrv.cc: start_seek(channel) — the seek timer
                // fires seek_timer, which calls ready_to_send_atapi().
                if qemu_mode && drive.controller.packet_dma {
                    self.ready_to_send_atapi(channel_num, irq, pci_ide);
                } else {
                    self.start_seek(channel_num);
                }
            }
            0x43 => {
                // READ TOC
                let drive = self.channels[channel_num].selected_drive_mut();
                let ready = drive.cdrom.ready;
                let msf = (drive.controller.buffer[1] >> 1) & 1;
                let format = drive.controller.buffer[9] >> 6;
                let alloc_length =
                    ((drive.controller.buffer[7] as i32) << 8) | drive.controller.buffer[8] as i32;
                let max_lba = drive.cdrom.max_lba;

                if !ready {
                    self.atapi_cmd_error(channel_num, SenseKey::NotReady, Asc::MediumNotPresent);
                    self.raise_interrupt(channel_num, irq, pci_ide);
                    return;
                }

                match format {
                    0 => {
                        // Standard TOC
                        let toc_length = 20; // 4 header + 8 track1 + 8 leadout
                        self.init_send_atapi_command(
                            channel_num,
                            atapi_command,
                            toc_length,
                            alloc_length,
                            false,
                        );
                        let drive = self.channels[channel_num].selected_drive_mut();
                        // Header
                        drive.controller.buffer[0] = 0; // TOC length MSB
                        drive.controller.buffer[1] = 18; // TOC length LSB
                        drive.controller.buffer[2] = 1; // first track
                        drive.controller.buffer[3] = 1; // last track
                        // Track 1 descriptor (Bochs cdrom.cc)
                        drive.controller.buffer[4] = 0; // reserved
                        drive.controller.buffer[5] = 0x15; // ADR=1, CONTROL=5 (data, incremental)
                        drive.controller.buffer[6] = 1; // track number
                        drive.controller.buffer[7] = 0; // reserved
                        if msf != 0 {
                            drive.controller.buffer[8] = 0; // reserved
                            drive.controller.buffer[9] = 0; // M
                            drive.controller.buffer[10] = 2; // S
                            drive.controller.buffer[11] = 0; // F
                        } else {
                            drive.controller.buffer[8] = 0;
                            drive.controller.buffer[9] = 0;
                            drive.controller.buffer[10] = 0;
                            drive.controller.buffer[11] = 0;
                        }
                        // Lead-out descriptor (Bochs cdrom.cc)
                        drive.controller.buffer[12] = 0;
                        drive.controller.buffer[13] = 0x16; // ADR=1, CONTROL=6
                        drive.controller.buffer[14] = 0xAA; // lead-out track
                        drive.controller.buffer[15] = 0;
                        // Lead-out position = capacity (max_lba + 1), matching Bochs
                        let blocks = max_lba + 1;
                        if msf != 0 {
                            // Bochs cdrom.cc: add 150-frame lead-in offset
                            let adj = u64::from(blocks) + 150;
                            let m = ((adj / 75) / 60) as u8;
                            let s = ((adj / 75) % 60) as u8;
                            let f = (adj % 75) as u8;
                            drive.controller.buffer[16] = 0;
                            drive.controller.buffer[17] = m;
                            drive.controller.buffer[18] = s;
                            drive.controller.buffer[19] = f;
                        } else {
                            drive.controller.buffer[16] = ((blocks >> 24) & 0xFF) as u8;
                            drive.controller.buffer[17] = ((blocks >> 16) & 0xFF) as u8;
                            drive.controller.buffer[18] = ((blocks >> 8) & 0xFF) as u8;
                            drive.controller.buffer[19] = (blocks & 0xFF) as u8;
                        }
                        self.ready_to_send_atapi(channel_num, irq, pci_ide);
                    }
                    1 => {
                        // Multi-session info — single session
                        self.init_send_atapi_command(
                            channel_num,
                            atapi_command,
                            12,
                            alloc_length,
                            false,
                        );
                        let drive = self.channels[channel_num].selected_drive_mut();
                        drive.controller.buffer[0] = 0;
                        drive.controller.buffer[1] = 0x0A;
                        drive.controller.buffer[2] = 1;
                        drive.controller.buffer[3] = 1;
                        for i in 4..12 {
                            drive.controller.buffer[i] = 0;
                        }
                        self.ready_to_send_atapi(channel_num, irq, pci_ide);
                    }
                    _ => {
                        self.atapi_cmd_error(
                            channel_num,
                            SenseKey::IllegalRequest,
                            Asc::InvFieldInCmdPacket,
                        );
                        self.raise_interrupt(channel_num, irq, pci_ide);
                    }
                }
            }
            0x46 => {
                // GET CONFIGURATION (MMC-4, mmc4r05a.pdf page 286)
                // Bochs harddrv.cc
                let drive = self.channels[channel_num].selected_drive_mut();
                let start_feature =
                    ((drive.controller.buffer[2] as u16) << 8) | drive.controller.buffer[3] as u16;
                let alloc_length =
                    ((drive.controller.buffer[7] as u16) << 8) | drive.controller.buffer[8] as u16;
                let inserted = drive.cdrom.ready;

                // The controller buffer is guaranteed to be at least 2048 bytes.
                // Build the full response, then truncate to alloc_length.
                if alloc_length >= 8 {
                    // Feature header (page 287)
                    // bytes [0..3] = data length (filled in at end)
                    drive.controller.buffer[4] = 0; // reserved
                    drive.controller.buffer[5] = 0; // reserved
                    drive.controller.buffer[6] = 0; // current profile: 0x0008 (CD-ROM)
                    drive.controller.buffer[7] = 0x08;
                    let mut ptr = 8usize;

                    // Profile 8 requires features: 0x0, 0x1, 0x2, 0x3, 0x10, 0x1E, 0x100, 0x105

                    // Profile List (feature 0x0000) (mmc4r05a.pdf page 174)
                    if start_feature == 0x0000 {
                        let inserted_bit = if inserted { 1u8 } else { 0u8 };
                        drive.controller.buffer[ptr] = 0x00; // Feature Code 0x000
                        drive.controller.buffer[ptr + 1] = 0x00;
                        drive.controller.buffer[ptr + 2] = (1 << 1) | inserted_bit; // persistent=1, current=inserted
                        drive.controller.buffer[ptr + 3] = 4; // additional length = 1*4
                        drive.controller.buffer[ptr + 4] = 0x00; // profile 0x0008
                        drive.controller.buffer[ptr + 5] = 0x08;
                        drive.controller.buffer[ptr + 6] = inserted_bit; // current=inserted
                        drive.controller.buffer[ptr + 7] = 0;
                        ptr += 8;
                    }

                    // Core Feature (feature 0x0001) (mmc4r05a.pdf page 174)
                    if start_feature <= 0x0001 {
                        drive.controller.buffer[ptr] = 0x00; // Feature Code 0x001
                        drive.controller.buffer[ptr + 1] = 0x01;
                        drive.controller.buffer[ptr + 2] = (1 << 2) | (1 << 1) | 1; // version=1, persistent=1, current=1
                        drive.controller.buffer[ptr + 3] = 8; // additional length = 8
                        drive.controller.buffer[ptr + 4] = 0; // physical interface: ATAPI = 2
                        drive.controller.buffer[ptr + 5] = 0;
                        drive.controller.buffer[ptr + 6] = 0;
                        drive.controller.buffer[ptr + 7] = 2;
                        drive.controller.buffer[ptr + 8] = 0; // DBE=0
                        drive.controller.buffer[ptr + 9] = 0;
                        drive.controller.buffer[ptr + 10] = 0;
                        drive.controller.buffer[ptr + 11] = 0;
                        ptr += 12;
                    }

                    // Morphing Feature (feature 0x0002) (mmc4r05a.pdf page 178)
                    if start_feature <= 0x0002 {
                        drive.controller.buffer[ptr] = 0x00; // Feature Code 0x002
                        drive.controller.buffer[ptr + 1] = 0x02;
                        drive.controller.buffer[ptr + 2] = (1 << 2) | (1 << 1) | 1; // version=1, persistent=1, current=1
                        drive.controller.buffer[ptr + 3] = 4; // additional length = 4
                        drive.controller.buffer[ptr + 4] = 0; // OCEvent=0, ASYNC=0
                        drive.controller.buffer[ptr + 5] = 0;
                        drive.controller.buffer[ptr + 6] = 0;
                        drive.controller.buffer[ptr + 7] = 0;
                        ptr += 8;
                    }

                    // Removable Medium Feature (feature 0x0003) (mmc4r05a.pdf page 179)
                    if start_feature <= 0x0003 {
                        drive.controller.buffer[ptr] = 0x00; // Feature Code 0x003
                        drive.controller.buffer[ptr + 1] = 0x03;
                        drive.controller.buffer[ptr + 2] = (1 << 1) | 1; // version=0, persistent=1, current=1
                        drive.controller.buffer[ptr + 3] = 4; // additional length = 4
                        drive.controller.buffer[ptr + 4] = 1 << 2; // Loading Mech: 0, No Eject: 0, No Pvnt Jumper: 1, Lock: 0
                        drive.controller.buffer[ptr + 5] = 0;
                        drive.controller.buffer[ptr + 6] = 0;
                        drive.controller.buffer[ptr + 7] = 0;
                        ptr += 8;
                    }

                    // Random Readable Feature (feature 0x0010) (mmc4r05a.pdf page 182)
                    if start_feature <= 0x0010 {
                        drive.controller.buffer[ptr] = 0x00; // Feature Code 0x010
                        drive.controller.buffer[ptr + 1] = 0x10;
                        drive.controller.buffer[ptr + 2] = (1 << 1) | 1; // version=0, persistent=1, current=1
                        drive.controller.buffer[ptr + 3] = 8; // additional length = 8
                        drive.controller.buffer[ptr + 4] = 0x00; // Logical Block Size: 2048 (0x800)
                        drive.controller.buffer[ptr + 5] = 0x00;
                        drive.controller.buffer[ptr + 6] = 0x08;
                        drive.controller.buffer[ptr + 7] = 0x00;
                        drive.controller.buffer[ptr + 8] = (MAX_MULTIPLE_SECTORS >> 8) as u8; // blocking
                        drive.controller.buffer[ptr + 9] = (MAX_MULTIPLE_SECTORS & 0xFF) as u8;
                        drive.controller.buffer[ptr + 10] = 0; // PP = 0
                        drive.controller.buffer[ptr + 11] = 0;
                        ptr += 12;
                    }

                    // CD Read Feature (feature 0x001E) (mmc4r05a.pdf page 185)
                    if start_feature <= 0x001E {
                        drive.controller.buffer[ptr] = 0x00; // Feature Code 0x01E
                        drive.controller.buffer[ptr + 1] = 0x1E;
                        drive.controller.buffer[ptr + 2] = (2 << 2) | (1 << 1) | 1; // version=2, persistent=1, current=1
                        drive.controller.buffer[ptr + 3] = 4; // additional length = 4
                        drive.controller.buffer[ptr + 4] = 0; // DAP=0, C2 Flags=0, CD-Text=0
                        drive.controller.buffer[ptr + 5] = 0;
                        drive.controller.buffer[ptr + 6] = 0;
                        drive.controller.buffer[ptr + 7] = 0;
                        ptr += 8;
                    }

                    // Power Management Feature (feature 0x0100) (mmc4r05a.pdf page 216)
                    if start_feature <= 0x0100 {
                        drive.controller.buffer[ptr] = 0x01; // Feature Code 0x100
                        drive.controller.buffer[ptr + 1] = 0x00;
                        drive.controller.buffer[ptr + 2] = (1 << 1) | 1; // version=0, persistent=1, current=1
                        drive.controller.buffer[ptr + 3] = 0; // additional length = 0
                        ptr += 4;
                    }

                    // Timeout Feature (feature 0x0105) (mmc4r05a.pdf page 222)
                    if start_feature <= 0x0105 {
                        drive.controller.buffer[ptr] = 0x01; // Feature Code 0x105
                        drive.controller.buffer[ptr + 1] = 0x05;
                        drive.controller.buffer[ptr + 2] = (1 << 2) | (1 << 1) | 1; // version=1, persistent=1, current=1
                        drive.controller.buffer[ptr + 3] = 4; // additional length = 4
                        drive.controller.buffer[ptr + 4] = 0; // Group 3 = 0
                        drive.controller.buffer[ptr + 5] = 0;
                        drive.controller.buffer[ptr + 6] = 0;
                        drive.controller.buffer[ptr + 7] = 0;
                        ptr += 8;
                    }

                    // Update the return length
                    // Data Length field = total data following this field (excludes first 4 bytes)
                    let return_length = (ptr - 4) as u16;
                    drive.controller.buffer[0] = 0;
                    drive.controller.buffer[1] = 0;
                    drive.controller.buffer[2] = (return_length >> 8) as u8;
                    drive.controller.buffer[3] = (return_length & 0xFF) as u8;

                    // Bochs comment: "I think the last parameter needs to be 'alloc_length',
                    // but ReactOS won't boot unless it is this:"
                    let total = (return_length + 4) as i32;
                    self.init_send_atapi_command(channel_num, atapi_command, total, total, false);
                    self.ready_to_send_atapi(channel_num, irq, pci_ide);
                } else {
                    self.atapi_cmd_error(
                        channel_num,
                        SenseKey::IllegalRequest,
                        Asc::InvFieldInCmdPacket,
                    );
                    self.raise_interrupt(channel_num, irq, pci_ide);
                }
            }
            0x4A => {
                // GET EVENT STATUS NOTIFICATION (Bochs harddrv.cc)
                let drive = self.channels[channel_num].selected_drive_mut();
                let polled = (drive.controller.buffer[1] & 1) != 0;
                let request = drive.controller.buffer[4];
                let alloc_length =
                    ((drive.controller.buffer[7] as i32) << 8) | drive.controller.buffer[8] as i32;
                let inserted = drive.cdrom.ready;

                if polled {
                    let event_length;
                    // We only support the MEDIA event (bit 4)
                    if request == (1 << 4) {
                        let drive = self.channels[channel_num].selected_drive_mut();
                        drive.controller.buffer[0] = 0;
                        drive.controller.buffer[1] = 4; // MEDIA event is 4 bytes long
                        drive.controller.buffer[2] = 4; // 4 = MEDIA event
                        drive.controller.buffer[3] = 1 << 4; // we only support MEDIA event (bit 4)
                        // Event code based on status_changed (Bochs harddrv.cc)
                        drive.controller.buffer[4] = if drive.status_changed == 0 {
                            0 // No change
                        } else if inserted {
                            4 // Media changed (inserted)
                        } else {
                            3 // Media removed
                        };
                        // Clear status_changed after reporting — prevents infinite
                        // media-change loop when kernel polls GESN without issuing TUR
                        drive.status_changed = 0;
                        // Media Status: bit 1 = Media Present
                        drive.controller.buffer[5] = if inserted { 1 << 1 } else { 0 };
                        drive.controller.buffer[6] = 0;
                        drive.controller.buffer[7] = 0;
                        event_length = if alloc_length <= 4 { 4 } else { 8 };
                    } else {
                        let drive = self.channels[channel_num].selected_drive_mut();
                        drive.controller.buffer[0] = 0;
                        drive.controller.buffer[1] = 0;
                        drive.controller.buffer[2] = (1 << 7) | request; // NEA=1 | requested class
                        drive.controller.buffer[3] = 1 << 4; // supported events: MEDIA only
                        event_length = 4;
                    }
                    self.init_send_atapi_command(
                        channel_num,
                        atapi_command,
                        event_length,
                        event_length,
                        false,
                    );
                    self.ready_to_send_atapi(channel_num, irq, pci_ide);
                } else {
                    tracing::trace!("ATAPI: Event Status Notification — polled only supported");
                    self.atapi_cmd_error(
                        channel_num,
                        SenseKey::IllegalRequest,
                        Asc::InvFieldInCmdPacket,
                    );
                    self.raise_interrupt(channel_num, irq, pci_ide);
                }
            }
            0x51 => {
                // READ DISC INFO — no-op to keep Linux CD-ROM driver happy
                // Bochs harddrv.cc
                self.atapi_cmd_error(
                    channel_num,
                    SenseKey::IllegalRequest,
                    Asc::InvFieldInCmdPacket,
                );
                self.raise_interrupt(channel_num, irq, pci_ide);
            }
            0xBD => {
                // MECHANISM STATUS
                let drive = self.channels[channel_num].selected_drive_mut();
                let alloc_length =
                    ((drive.controller.buffer[8] as i32) << 8) | drive.controller.buffer[9] as i32;
                self.init_send_atapi_command(channel_num, atapi_command, 8, alloc_length, false);
                let drive = self.channels[channel_num].selected_drive_mut();
                for i in 0..8 {
                    drive.controller.buffer[i] = 0;
                }
                drive.controller.buffer[5] = 1; // one slot
                self.ready_to_send_atapi(channel_num, irq, pci_ide);
            }
            0x1A => {
                // MODE SENSE (6) — Bochs harddrv.cc
                let drive = self.channels[channel_num].selected_drive_mut();
                let mode_alloc_length = drive.controller.buffer[4] as i32;
                let page_code = drive.controller.buffer[2] & 0x3F;
                let ready = drive.cdrom.ready;
                let locked = drive.cdrom.locked;
                match page_code {
                    0x01 => {
                        // Error recovery page (Bochs harddrv.cc)
                        self.init_send_atapi_command(
                            channel_num,
                            atapi_command,
                            16,
                            mode_alloc_length,
                            false,
                        );
                        let drive = self.channels[channel_num].selected_drive_mut();
                        drive.controller.buffer[0] = 14; // mode data length
                        drive.controller.buffer[1] = if ready { 0x12 } else { 0x70 }; // medium type
                        drive.controller.buffer[2] = 0; // device-specific
                        drive.controller.buffer[3] = 0; // block descriptor length
                        // error recovery page
                        drive.controller.buffer[4] = 0x01;
                        drive.controller.buffer[5] = 0x06;
                        drive.controller.buffer[6] = 0x00; // error recovery params
                        drive.controller.buffer[7] = 0x05; // read retry count
                        drive.controller.buffer[8] = 0x00;
                        drive.controller.buffer[9] = 0x00;
                        drive.controller.buffer[10] = 0x00;
                        drive.controller.buffer[11] = 0x00;
                        self.ready_to_send_atapi(channel_num, irq, pci_ide);
                    }
                    0x2A => {
                        // CD-ROM capabilities page (same as MODE SENSE 10)
                        self.init_send_atapi_command(
                            channel_num,
                            atapi_command,
                            24,
                            mode_alloc_length,
                            false,
                        );
                        let drive = self.channels[channel_num].selected_drive_mut();
                        drive.controller.buffer[0] = 22; // mode data length
                        drive.controller.buffer[1] = if ready { 0x12 } else { 0x70 };
                        drive.controller.buffer[2] = 0;
                        drive.controller.buffer[3] = 0;
                        drive.controller.buffer[4] = 0x2A;
                        drive.controller.buffer[5] = 0x12;
                        drive.controller.buffer[6] = 0x03;
                        drive.controller.buffer[7] = 0x00;
                        drive.controller.buffer[8] = 0x71;
                        drive.controller.buffer[9] = 3 << 5;
                        let locked_bit = if locked { 1 << 1 } else { 0 };
                        drive.controller.buffer[10] = 1 | locked_bit | (1 << 3) | (1 << 5);
                        drive.controller.buffer[11] = 0;
                        drive.controller.buffer[12] = ((16 * 176) >> 8) as u8;
                        drive.controller.buffer[13] = ((16 * 176) & 0xFF) as u8;
                        drive.controller.buffer[14] = 0;
                        drive.controller.buffer[15] = 2;
                        drive.controller.buffer[16] = (512 >> 8) as u8;
                        drive.controller.buffer[17] = (512 & 0xFF) as u8;
                        drive.controller.buffer[18] = ((16 * 176) >> 8) as u8;
                        drive.controller.buffer[19] = ((16 * 176) & 0xFF) as u8;
                        for i in 20..24 {
                            drive.controller.buffer[i] = 0;
                        }
                        self.ready_to_send_atapi(channel_num, irq, pci_ide);
                    }
                    0x0E => {
                        // CD-ROM audio control page (Bochs harddrv.cc)
                        self.init_send_atapi_command(
                            channel_num,
                            atapi_command,
                            16,
                            mode_alloc_length,
                            false,
                        );
                        let drive = self.channels[channel_num].selected_drive_mut();
                        drive.controller.buffer[0] = 0;
                        drive.controller.buffer[1] = 14;
                        drive.controller.buffer[2] = (1 << 2) | (0 << 1);
                        for i in 3..8 {
                            drive.controller.buffer[i] = 0;
                        } // reserved
                        drive.controller.buffer[8] = 3; // connect channels 0 and 1
                        drive.controller.buffer[9] = 0xFF; // volume
                        for i in 10..16 {
                            drive.controller.buffer[i] = 0;
                        } // ports muted
                        self.ready_to_send_atapi(channel_num, irq, pci_ide);
                    }
                    _ => {
                        self.atapi_cmd_error(
                            channel_num,
                            SenseKey::IllegalRequest,
                            Asc::InvFieldInCmdPacket,
                        );
                        self.raise_interrupt(channel_num, irq, pci_ide);
                    }
                }
            }
            0x5A => {
                // MODE SENSE (10) — Bochs harddrv.cc
                let drive = self.channels[channel_num].selected_drive_mut();
                let mode_alloc_length =
                    ((drive.controller.buffer[7] as i32) << 8) | drive.controller.buffer[8] as i32;
                let page_code = drive.controller.buffer[2] & 0x3F;
                let ready = drive.cdrom.ready;
                let locked = drive.cdrom.locked;
                match page_code {
                    0x01 => {
                        // Error recovery page (Bochs harddrv.cc)
                        self.init_send_atapi_command(
                            channel_num,
                            atapi_command,
                            20,
                            mode_alloc_length,
                            false,
                        );
                        let drive = self.channels[channel_num].selected_drive_mut();
                        drive.controller.buffer[0] = 0;
                        drive.controller.buffer[1] = 18; // mode data length
                        drive.controller.buffer[2] = if ready { 0x12 } else { 0x70 };
                        for i in 3..8 {
                            drive.controller.buffer[i] = 0;
                        }
                        // error recovery page
                        drive.controller.buffer[8] = 0x01;
                        drive.controller.buffer[9] = 0x06;
                        drive.controller.buffer[10] = 0x00;
                        drive.controller.buffer[11] = 0x05; // read retry count
                        drive.controller.buffer[12] = 0x00;
                        drive.controller.buffer[13] = 0x00;
                        drive.controller.buffer[14] = 0x00;
                        drive.controller.buffer[15] = 0x00;
                        for i in 16..20 {
                            drive.controller.buffer[i] = 0;
                        }
                        self.ready_to_send_atapi(channel_num, irq, pci_ide);
                    }
                    0x2A => {
                        // CD-ROM capabilities
                        self.init_send_atapi_command(
                            channel_num,
                            atapi_command,
                            28,
                            mode_alloc_length,
                            false,
                        );
                        let drive = self.channels[channel_num].selected_drive_mut();
                        let size = 20; // page size
                        drive.controller.buffer[0] = ((size + 6) >> 8) as u8;
                        drive.controller.buffer[1] = ((size + 6) & 0xFF) as u8;
                        drive.controller.buffer[2] = if ready { 0x12 } else { 0x70 };
                        for i in 3..8 {
                            drive.controller.buffer[i] = 0;
                        }
                        drive.controller.buffer[8] = 0x2A;
                        drive.controller.buffer[9] = 0x12;
                        drive.controller.buffer[10] = 0x03;
                        drive.controller.buffer[11] = 0x00;
                        drive.controller.buffer[12] = 0x71;
                        drive.controller.buffer[13] = 3 << 5;
                        let locked_bit = if locked { 1 << 1 } else { 0 };
                        drive.controller.buffer[14] = 1 | locked_bit | (1 << 3) | (1 << 5);
                        drive.controller.buffer[15] = 0;
                        drive.controller.buffer[16] = ((16 * 176) >> 8) as u8;
                        drive.controller.buffer[17] = ((16 * 176) & 0xFF) as u8;
                        drive.controller.buffer[18] = 0;
                        drive.controller.buffer[19] = 2;
                        drive.controller.buffer[20] = (512 >> 8) as u8;
                        drive.controller.buffer[21] = (512 & 0xFF) as u8;
                        drive.controller.buffer[22] = ((16 * 176) >> 8) as u8;
                        drive.controller.buffer[23] = ((16 * 176) & 0xFF) as u8;
                        for i in 24..28 {
                            drive.controller.buffer[i] = 0;
                        }
                        self.ready_to_send_atapi(channel_num, irq, pci_ide);
                    }
                    0x0E => {
                        // CD-ROM audio control page (Bochs harddrv.cc)
                        self.init_send_atapi_command(
                            channel_num,
                            atapi_command,
                            16,
                            mode_alloc_length,
                            false,
                        );
                        let drive = self.channels[channel_num].selected_drive_mut();
                        drive.controller.buffer[0] = 0;
                        drive.controller.buffer[1] = 14;
                        drive.controller.buffer[2] = (1 << 2) | (0 << 1);
                        for i in 3..8 {
                            drive.controller.buffer[i] = 0;
                        } // reserved
                        drive.controller.buffer[8] = 3; // connect channels 0 and 1
                        drive.controller.buffer[9] = 0xFF; // volume
                        for i in 10..16 {
                            drive.controller.buffer[i] = 0;
                        } // ports muted
                        self.ready_to_send_atapi(channel_num, irq, pci_ide);
                    }
                    _ => {
                        self.atapi_cmd_error(
                            channel_num,
                            SenseKey::IllegalRequest,
                            Asc::InvFieldInCmdPacket,
                        );
                        self.raise_interrupt(channel_num, irq, pci_ide);
                    }
                }
            }
            0xBE => {
                // READ CD
                let drive = self.channels[channel_num].selected_drive_mut();
                let lba = ((drive.controller.buffer[2] as u32) << 24)
                    | ((drive.controller.buffer[3] as u32) << 16)
                    | ((drive.controller.buffer[4] as u32) << 8)
                    | drive.controller.buffer[5] as u32;
                let transfer_length = ((drive.controller.buffer[6] as i32) << 16)
                    | ((drive.controller.buffer[7] as i32) << 8)
                    | drive.controller.buffer[8] as i32;
                let transfer_req = drive.controller.buffer[9] & 0xF8;
                let ready = drive.cdrom.ready;

                if !ready {
                    self.atapi_cmd_error(channel_num, SenseKey::NotReady, Asc::MediumNotPresent);
                    self.raise_interrupt(channel_num, irq, pci_ide);
                    return;
                }
                if qemu_mode
                    && transfer_length != 0
                    && u64::from(lba) + transfer_length as u64 > u64::from(drive.cdrom.max_lba) + 1
                {
                    self.atapi_cmd_error(
                        channel_num,
                        SenseKey::IllegalRequest,
                        Asc::LogicalBlockOor,
                    );
                    self.raise_interrupt(channel_num, irq, pci_ide);
                    return;
                }
                if transfer_length == 0 || transfer_req == 0 {
                    self.atapi_cmd_nop(channel_num);
                    self.raise_interrupt(channel_num, irq, pci_ide);
                    return;
                }
                if qemu_mode && !matches!(transfer_req, 0x10 | 0xF8) {
                    self.atapi_cmd_error(
                        channel_num,
                        SenseKey::IllegalRequest,
                        Asc::InvFieldInCmdPacket,
                    );
                    self.raise_interrupt(channel_num, irq, pci_ide);
                    return;
                }
                let sector_size = if transfer_req == 0xF8 { 2352 } else { 2048 };
                self.channels[channel_num]
                    .selected_drive_mut()
                    .controller
                    .buffer_size = sector_size as usize;
                let Some(total_bytes) = transfer_length.checked_mul(sector_size) else {
                    self.atapi_cmd_error(
                        channel_num,
                        SenseKey::IllegalRequest,
                        Asc::InvFieldInCmdPacket,
                    );
                    self.raise_interrupt(channel_num, irq, pci_ide);
                    return;
                };
                self.init_send_atapi_command(
                    channel_num,
                    atapi_command,
                    total_bytes,
                    total_bytes,
                    true,
                );
                let drive = self.channels[channel_num].selected_drive_mut();
                drive.cdrom.remaining_blocks = transfer_length;
                drive.cdrom.next_lba = lba;
                // Bochs harddrv.cc READ CD: start_seek(channel)
                if qemu_mode && drive.controller.packet_dma {
                    self.ready_to_send_atapi(channel_num, irq, pci_ide);
                } else {
                    self.start_seek(channel_num);
                }
            }
            0x2B => {
                // SEEK (Bochs harddrv.cc)
                let drive = self.channels[channel_num].selected_drive_mut();
                let lba = ((drive.controller.buffer[2] as u32) << 24)
                    | ((drive.controller.buffer[3] as u32) << 16)
                    | ((drive.controller.buffer[4] as u32) << 8)
                    | drive.controller.buffer[5] as u32;
                if !drive.cdrom.ready {
                    self.atapi_cmd_error(channel_num, SenseKey::NotReady, Asc::MediumNotPresent);
                    self.raise_interrupt(channel_num, irq, pci_ide);
                } else if lba > drive.cdrom.max_lba {
                    self.atapi_cmd_error(
                        channel_num,
                        SenseKey::IllegalRequest,
                        Asc::LogicalBlockOor,
                    );
                    self.raise_interrupt(channel_num, irq, pci_ide);
                } else {
                    drive.cdrom.curr_lba = lba;
                    self.atapi_cmd_nop(channel_num);
                    self.raise_interrupt(channel_num, irq, pci_ide);
                }
            }
            _ => {
                tracing::warn!("ATAPI: unknown command {:#04x}", atapi_command);
                self.atapi_cmd_error(channel_num, SenseKey::IllegalRequest, Asc::IllegalOpcode);
                self.raise_interrupt(channel_num, irq, pci_ide);
            }
        }
    }

    /// Execute an ATA command.
    ///
    /// READ SECTORS (0x20/0x21) protocol matches Bochs harddrv.cc:
    /// 1. lba48_transform → set num_sectors from sector_count register
    /// 2. buffer_size = 512 (one sector for single-sector reads)
    /// 3. ide_read_sector fills buffer with first sector (decrements num_sectors)
    /// 4. Set DRQ + raise IRQ (we skip seek timer emulation)
    /// 5. Host reads 256 words from data port
    /// 6. When buffer drained: if num_sectors > 0, load next sector + IRQ; else done
    ///
    /// WRITE SECTORS (0x30) protocol matches Bochs harddrv.cc:
    /// 1. lba48_transform → set num_sectors
    /// 2. buffer_size = 512, set DRQ (host will write data)
    /// 3. Host writes 256 words to data port
    /// 4. When buffer full: ide_write_sector writes to disk
    /// 5. If num_sectors > 0: keep DRQ for next sector; else clear DRQ
    fn execute_command(
        &mut self,
        channel_num: usize,
        command: u8,
        irq: &mut super::irq::IrqFabric,
        pci_ide: &mut super::pci_ide::BxPciIde,
    ) {
        let qemu_mode = self.qemu_mode();
        // Bochs harddrv.cc: RECALIBRATE range masking
        // Commands 0x10-0x1F all map to RECALIBRATE (only top nibble matters)
        let command = if (command & 0xF0) == 0x10 {
            0x10
        } else {
            command
        };

        let channel = &mut self.channels[channel_num];
        let ds = channel.drive_select;
        let drive = channel.selected_drive_mut();

        // Record command in history (ring buffer auto-drops oldest when full).
        let lba = drive.get_lba();
        self.cmd_history
            .push_back((channel_num as u8, command, lba));

        if drive.device_type == DeviceType::None {
            // Bochs harddrv.cc: a command to an absent selected drive is NOT
            // silently dropped (the slave-absent case was already filtered by
            // the command-register write). Per Bochs's command switch:
            //  - CALIBRATE (0x10) reports "track 0 not found" (error 0x02) with
            //    DRDY|ERR and raises the IRQ;
            //  - EXECUTE DEVICE DIAGNOSTIC (0x90) runs regardless of presence
            //    (its arm below composes the 0xFFFF "no device" signature) —
            //    fall through;
            //  - every other command aborts, which also raises the IRQ.
            // Raising the completion IRQ is what keeps a drive-detection probe
            // from hanging on an empty master.
            match command {
                ATA_CMD_RECALIBRATE => {
                    drive.controller.current_command = command;
                    drive.controller.error = AtaError::TK0NF; // 0x02 track 0 not found
                    drive.controller.status = AtaStatus::DRDY | AtaStatus::ERR;
                    drive.controller.interrupt_pending = true;
                    self.raise_interrupt(channel_num, irq, pci_ide);
                    return;
                }
                ATA_CMD_EXECUTE_DIAGNOSTICS => {
                    // Bochs runs this even for an absent drive — fall through
                    // to the command match below.
                }
                _ => {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
            }
        }

        drive.controller.current_command = command;
        // Bochs harddrv.cc command-write prologue clears ONLY the status ERR bit
        // (`controller->status.err = 0`); the error register is cleared per-command
        // (RECALIBRATE / READ* / WRITE* / SEEK / READ DMA / IDENTIFY / IDENTIFY
        // PACKET) so a prior error code persists across commands that Bochs does
        // not clear (SET FEATURES/MULTIPLE, READ VERIFY, WRITE DMA, power, ...).
        drive.controller.status.remove(AtaStatus::ERR);

        #[cfg(feature = "qemu-state")]
        if let Some(dma) = super::qemu_dma::AtaDmaCommand::from_opcode(command)
            .filter(|_| qemu_mode && drive.device_type == DeviceType::Disk)
        {
            drive.lba48_transform(dma.extended());
            drive.controller.current_command = dma as u8;
            drive.controller.error = AtaError::empty();
            drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC | AtaStatus::DRQ;
            drive.controller.buffer_index = 0;
            drive.controller.buffer_size = 0;
            pci_ide.bmdma_start_transfer(channel_num as u8);
            return;
        }

        tracing::trace!(
            "ATA: Command {:#04x} drive={} scount={} sno={} cyl={} head={} lba_mode={}",
            command,
            ds,
            drive.controller.sector_count,
            drive.controller.sector_no,
            drive.controller.cylinder_no,
            drive.controller.head_no,
            drive.controller.lba_mode
        );

        match command {
            ATA_CMD_RECALIBRATE => {
                // Bochs harddrv.cc
                if drive.device_type != DeviceType::Disk {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                drive.controller.error = AtaError::empty();
                drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC;
                drive.controller.cylinder_no = 0;
                drive.controller.interrupt_pending = true;
            }
            // 0x20 = READ SECTORS with retries, 0x21 = without retries, 0x24 = READ SECTORS EXT (LBA48)
            ATA_CMD_READ_SECTORS | 0x21 | ATA_CMD_READ_SECTORS_EXT => {
                // Bochs harddrv.cc — READ SECTORS (+ EXT variant)
                // "Lose98 accesses 0/0/0 in CHS mode" — abort reads from CHS 0/0/0.
                if !drive.controller.lba_mode
                    && drive.controller.head_no == 0
                    && drive.controller.cylinder_no == 0
                    && drive.controller.sector_no == 0
                {
                    tracing::debug!("ATA: read from 0/0/0, aborting command");
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                let is_lba48 = command == ATA_CMD_READ_SECTORS_EXT;
                drive.lba48_transform(is_lba48);
                // Single-sector reads: one sector per batch
                drive.controller.buffer_size = SECTOR_SIZE;
                drive.controller.buffer_index = 0;

                tracing::trace!(
                    "ATA: READ SECTORS lba={} num_sectors={}",
                    drive.get_lba(),
                    drive.controller.num_sectors
                );

                // Bochs harddrv.cc READ SECTORS: validate the LBA, record the
                // seek target, enter the busy/seeking state, arm the seek
                // timer, then read the first batch into the buffer. DRQ and
                // the IRQ are raised by seek_timer at the seek deadline.
                let Some(logical_sector) = drive.calculate_logical_address() else {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                };
                drive.next_lsector = logical_sector;
                drive.controller.error = AtaError::empty();
                drive
                    .controller
                    .status
                    .remove(AtaStatus::DSC | AtaStatus::DRQ | AtaStatus::CORR);
                drive
                    .controller
                    .status
                    .insert(AtaStatus::BSY | AtaStatus::DRDY);
                drive.controller.buffer_index = 0;
                self.start_seek(channel_num);
                let drive = self.channels[channel_num].selected_drive_mut();
                if !drive.transfer_for_guest(ImageTransfer::Read) {
                    // Bochs harddrv.cc: deactivate the seek timer and abort.
                    // The arm request has not reached pc_system yet (it is
                    // drained after this dispatch), so clearing it is the
                    // exact equivalent of deactivate_timer.
                    let device = self.channels[channel_num].drive_select as usize;
                    self.pending_seek_arm_usec[channel_num][device] = None;
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
            }
            ATA_CMD_READ_MULTIPLE | 0x29 => {
                // Bochs harddrv.cc — READ MULTIPLE / READ MULTIPLE EXT
                // "Lose98 accesses 0/0/0 in CHS mode" — abort reads from CHS 0/0/0.
                if !drive.controller.lba_mode
                    && drive.controller.head_no == 0
                    && drive.controller.cylinder_no == 0
                    && drive.controller.sector_no == 0
                {
                    tracing::debug!("ATA: read from 0/0/0, aborting command");
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                drive.lba48_transform(command == 0x29);
                // Bochs harddrv.cc: multiple_sectors == 0 aborts the command
                if drive.controller.multiple_sectors == 0 {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                let ms = drive.controller.multiple_sectors as u32;
                if drive.controller.num_sectors > ms {
                    drive.controller.buffer_size = ms as usize * SECTOR_SIZE;
                } else {
                    drive.controller.buffer_size =
                        drive.controller.num_sectors as usize * SECTOR_SIZE;
                }

                tracing::trace!(
                    "ATA: READ MULTIPLE lba={} num_sectors={} batch={}",
                    drive.get_lba(),
                    drive.controller.num_sectors,
                    drive.controller.buffer_size / SECTOR_SIZE
                );

                // Bochs harddrv.cc: seek target + busy/seeking state + seek
                // timer; DRQ/IRQ arrive via seek_timer at the deadline.
                let Some(logical_sector) = drive.calculate_logical_address() else {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                };
                drive.next_lsector = logical_sector;
                drive.controller.error = AtaError::empty();
                drive
                    .controller
                    .status
                    .remove(AtaStatus::DSC | AtaStatus::DRQ | AtaStatus::CORR);
                drive
                    .controller
                    .status
                    .insert(AtaStatus::BSY | AtaStatus::DRDY);
                drive.controller.buffer_index = 0;
                self.start_seek(channel_num);
                let drive = self.channels[channel_num].selected_drive_mut();
                if !drive.transfer_for_guest(ImageTransfer::Read) {
                    // Bochs harddrv.cc: deactivate the seek timer and abort
                    // (arm not yet drained to pc_system — clearing ≡ deactivate).
                    let device = self.channels[channel_num].drive_select as usize;
                    self.pending_seek_arm_usec[channel_num][device] = None;
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
            }
            // 0xC8 = READ DMA, 0x25 = READ DMA EXT (LBA48)
            0xC8 | 0x25 => {
                // Bochs harddrv.cc case 0xC8/0x25: disks with BM-DMA only.
                if drive.device_type == DeviceType::Disk && pci_ide.bmdma_present() {
                    drive.lba48_transform(command == 0x25);
                    let Some(logical_sector) = drive.calculate_logical_address() else {
                        self.command_aborted(channel_num, command, irq, pci_ide);
                        return;
                    };
                    // Bochs harddrv.cc: seek target + busy/seeking state +
                    // seek timer. seek_timer (case 0xC8/0x25) presents the
                    // final status and calls DEV_ide_bmdma_start_transfer.
                    drive.next_lsector = logical_sector;
                    drive.controller.error = AtaError::empty();
                    drive
                        .controller
                        .status
                        .remove(AtaStatus::DSC | AtaStatus::DRQ | AtaStatus::CORR);
                    drive
                        .controller
                        .status
                        .insert(AtaStatus::BSY | AtaStatus::DRDY);
                    tracing::trace!(
                        "ATA: READ DMA lba={} num_sectors={}",
                        drive.get_lba(),
                        drive.controller.num_sectors
                    );
                    self.start_seek(channel_num);
                } else {
                    // Bochs harddrv.cc: "write cmd 0x%02x (READ DMA) not supported"
                    tracing::debug!("ATA: READ DMA {command:#04x} rejected (no BM-DMA)");
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
            }
            // 0xCA = WRITE DMA, 0x35 = WRITE DMA EXT (LBA48)
            0xCA | 0x35 => {
                // Bochs harddrv.cc case 0xCA/0x35: disks with BM-DMA only.
                if drive.device_type == DeviceType::Disk && pci_ide.bmdma_present() {
                    drive.lba48_transform(command == 0x35);
                    let Some(logical_sector) = drive.calculate_logical_address() else {
                        self.command_aborted(channel_num, command, irq, pci_ide);
                        return;
                    };
                    // Bochs harddrv.cc case 0xCA/0x35: next_lsector = target;
                    // DRDY=1, DSC=1, DRQ=1 (no seek timer for writes);
                    // data flows when the guest starts the BM-DMA engine.
                    drive.next_lsector = logical_sector;
                    drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC | AtaStatus::DRQ;
                    tracing::trace!(
                        "ATA: WRITE DMA lba={} num_sectors={}",
                        drive.get_lba(),
                        drive.controller.num_sectors
                    );
                } else {
                    // Bochs harddrv.cc: "write cmd 0x%02x (WRITE DMA) not supported"
                    tracing::debug!("ATA: WRITE DMA {command:#04x} rejected (no BM-DMA)");
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
            }
            // 0x30 = WRITE SECTORS with retries, 0x34 = WRITE SECTORS EXT (LBA48).
            // 0x31 (WRITE SECTORS without retries) is NOT accepted — Bochs
            // harddrv.cc aborts it ("write cmd 0x31 ... not supported").
            ATA_CMD_WRITE_SECTORS | ATA_CMD_WRITE_SECTORS_EXT => {
                // Bochs harddrv.cc — WRITE SECTORS (+ EXT variant)
                if drive.device_type != DeviceType::Disk {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                let is_lba48 = command == ATA_CMD_WRITE_SECTORS_EXT;
                drive.lba48_transform(is_lba48);
                // Single-sector writes: one sector per batch
                drive.controller.buffer_size = SECTOR_SIZE;

                tracing::trace!(
                    "ATA: WRITE SECTORS lba={} num_sectors={}",
                    drive.get_lba(),
                    drive.controller.num_sectors
                );

                // Bochs harddrv.cc: record the seek target, then "implicit
                // seek done" — busy=0, seek_complete=1, drq=1 (drive_ready is
                // deliberately NOT touched upstream), error=0, buffer_index=0.
                let Some(logical_sector) = drive.calculate_logical_address() else {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                };
                drive.next_lsector = logical_sector;
                drive.controller.error = AtaError::empty();
                drive.controller.status.remove(AtaStatus::BSY);
                drive
                    .controller
                    .status
                    .insert(AtaStatus::DSC | AtaStatus::DRQ);
                drive.controller.buffer_index = 0;
                // No IRQ on initial write command (Bochs doesn't raise here)
            }
            // 0xC5 = WRITE MULTIPLE, 0x39 = WRITE MULTIPLE EXT (LBA48)
            ATA_CMD_WRITE_MULTIPLE | 0x39 => {
                // Bochs harddrv.cc — WRITE MULTIPLE (+ EXT variant)
                if drive.device_type != DeviceType::Disk {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                drive.lba48_transform(command == 0x39);
                // Bochs harddrv.cc: multiple_sectors == 0 aborts the command
                if drive.controller.multiple_sectors == 0 {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                let ms = drive.controller.multiple_sectors as u32;
                if drive.controller.num_sectors > ms {
                    drive.controller.buffer_size = ms as usize * SECTOR_SIZE;
                } else {
                    drive.controller.buffer_size =
                        drive.controller.num_sectors as usize * SECTOR_SIZE;
                }

                tracing::trace!(
                    "ATA: WRITE MULTIPLE lba={} num_sectors={} batch={}",
                    drive.get_lba(),
                    drive.controller.num_sectors,
                    drive.controller.buffer_size / SECTOR_SIZE
                );

                // Bochs harddrv.cc: seek target + "implicit seek done"
                let Some(logical_sector) = drive.calculate_logical_address() else {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                };
                drive.next_lsector = logical_sector;
                drive.controller.error = AtaError::empty();
                drive.controller.status.remove(AtaStatus::BSY);
                drive
                    .controller
                    .status
                    .insert(AtaStatus::DSC | AtaStatus::DRQ);
                drive.controller.buffer_index = 0;
            }
            // 0x40 = READ VERIFY, 0x41 = no retry, 0x42 = READ VERIFY EXT (LBA48)
            ATA_CMD_READ_VERIFY | 0x41 | 0x42 => {
                // Bochs harddrv.cc: verify aborts on a non-disk; otherwise clears
                // BSY/DRQ, sets DRDY, and raises the completion IRQ (0x42 is the
                // LBA48 form).
                if drive.device_type != DeviceType::Disk {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                drive.lba48_transform(command == 0x42);
                drive
                    .controller
                    .status
                    .remove(AtaStatus::BSY | AtaStatus::DRQ);
                drive.controller.status.insert(AtaStatus::DRDY);
                self.raise_interrupt(channel_num, irq, pci_ide);
            }
            // 0x27 = READ NATIVE MAX ADDRESS EXT, 0xF8 = READ NATIVE MAX ADDRESS
            0x27 | 0xF8 => {
                // Bochs harddrv.cc: HD + LBA mode only; reports the last sector's
                // address in the taskfile registers, then raises the IRQ.
                if drive.device_type != DeviceType::Disk {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                drive.lba48_transform(command == 0x27);
                if !drive.controller.lba_mode {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                let max_sector = drive.geometry.total_sectors as i64 - 1;
                if !drive.controller.lba48 {
                    drive.controller.head_no = ((max_sector >> 24) & 0xF) as u8;
                    drive.controller.cylinder_no = ((max_sector >> 8) & 0xFFFF) as u16;
                    drive.controller.sector_no = (max_sector & 0xFF) as u8;
                } else {
                    drive.controller.hob.hcyl = ((max_sector >> 40) & 0xFF) as u8;
                    drive.controller.hob.lcyl = ((max_sector >> 32) & 0xFF) as u8;
                    drive.controller.hob.sector = ((max_sector >> 24) & 0xFF) as u8;
                    drive.controller.cylinder_no = ((max_sector >> 8) & 0xFFFF) as u16;
                    drive.controller.sector_no = (max_sector & 0xFF) as u8;
                }
                drive
                    .controller
                    .status
                    .insert(AtaStatus::DRDY | AtaStatus::DSC);
                self.raise_interrupt(channel_num, irq, pci_ide);
            }
            // 0x37 = SET MAX ADDRESS EXT, 0xF9 = SET MAX ADDRESS
            0x37 | 0xF9 => {
                // Bochs harddrv.cc: HPA set-max is not truly supported; Bochs logs
                // and returns success by raising the completion IRQ.
                self.raise_interrupt(channel_num, irq, pci_ide);
            }
            ATA_CMD_SEEK => {
                // Bochs harddrv.cc case 0x70 (SEEK): HD only — record the
                // target, enter the busy/seeking state, arm the seek timer.
                // seek_timer case 0x70 commits curr_lsector and raises the IRQ.
                if drive.device_type != DeviceType::Disk {
                    tracing::debug!("ATA: SEEK not supported for non-disk");
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                let Some(logical_sector) = drive.calculate_logical_address() else {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                };
                drive.next_lsector = logical_sector;
                drive.controller.error = AtaError::empty();
                drive
                    .controller
                    .status
                    .remove(AtaStatus::DSC | AtaStatus::DRQ | AtaStatus::CORR);
                drive
                    .controller
                    .status
                    .insert(AtaStatus::BSY | AtaStatus::DRDY);
                self.start_seek(channel_num);
            }
            ATA_CMD_EXECUTE_DIAGNOSTICS => {
                // Bochs harddrv.cc case 0x90 (EXECUTE DEVICE DIAGNOSTIC):
                // set_signature() on the selected drive, error=0x01, then
                // raise_interrupt(channel). Bochs signs only the selected drive.
                drive.controller.head_no = 0;
                drive.controller.sector_count = 1;
                drive.controller.sector_no = 1;
                match drive.device_type {
                    DeviceType::Disk => drive.controller.cylinder_no = 0,
                    DeviceType::Cdrom => drive.controller.cylinder_no = 0xEB14,
                    DeviceType::None => drive.controller.cylinder_no = 0xFFFF,
                }
                drive.controller.status.remove(AtaStatus::DRQ); // Clear DRQ
                drive.controller.error = AtaError::from_bits_retain(0x01); // No error
                let is_disk = drive.device_type == DeviceType::Disk;
                if is_disk {
                    // Bochs set_signature(): signing an HD resets drive_select to 0.
                    self.channels[channel_num].drive_select = 0;
                }
                // Bochs raises the completion IRQ AFTER the (possible) selection
                // flip, so it is gated on and delivered to the now-selected drive
                // rather than the pre-flip drive the fall-through epilogue would
                // consult. Raise directly and skip the epilogue.
                self.raise_interrupt(channel_num, irq, pci_ide);
                return;
            }
            ATA_CMD_INITIALIZE_PARAMS => {
                // Bochs harddrv.cc — INITIALIZE DRIVE PARAMETERS
                let spt = drive.controller.sector_count;
                let head_no = drive.controller.head_no;
                let disk_spt = drive.geometry.sectors_per_track;
                let disk_heads = drive.geometry.heads;
                tracing::trace!("ATA: Initialize params sec={} head={}", spt, head_no);

                if spt != disk_spt {
                    tracing::error!(
                        "ATA: init drive params: logical sector count {} not supported (expected {})",
                        spt,
                        disk_spt
                    );
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                } else if head_no == 0 {
                    // Linux 2.6.x kernels use head_no=0 — log but don't abort (Bochs behavior)
                    tracing::trace!("ATA: init drive params: max. logical head number 0");
                    drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC;
                    drive.controller.interrupt_pending = true;
                } else if head_no != (disk_heads - 1) {
                    tracing::error!(
                        "ATA: init drive params: max. logical head number {} not supported (expected {})",
                        head_no,
                        disk_heads - 1
                    );
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                } else {
                    drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC;
                    drive.controller.interrupt_pending = true;
                }
            }
            ATA_CMD_IDENTIFY => {
                if drive.device_type == DeviceType::Cdrom {
                    // Bochs: CDROM drives abort regular IDENTIFY and set signature
                    drive.controller.head_no = 0;
                    drive.controller.sector_count = 1;
                    drive.controller.sector_no = 1;
                    drive.controller.cylinder_no = 0xEB14;
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                tracing::trace!("ATA: IDENTIFY command");
                // Bochs harddrv.cc case 0xec clears the error register (the
                // command-write prologue only clears status.ERR).
                drive.controller.error = AtaError::empty();
                drive.fill_identify_buffer(pci_ide.bmdma_present());
                if qemu_mode {
                    drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC | AtaStatus::DRQ;
                } else {
                    drive.controller.status.insert(AtaStatus::DRQ);
                }
                drive.controller.interrupt_pending = true;
            }
            ATA_CMD_SET_FEATURES => {
                // Bochs harddrv.cc — SET FEATURES sub-commands
                let subcommand = drive.controller.features;
                match subcommand {
                    0x02 => {
                        // Enable write cache — no-op, just succeed
                        tracing::trace!("ATA: SET FEATURES: enable write cache");
                    }
                    0x03 => {
                        // Set transfer mode (PIO/DMA) based on sector_count
                        // Bochs harddrv.cc
                        let xfer_type = drive.controller.sector_count >> 3;
                        let xfer_mode = drive.controller.sector_count & 0x07;
                        match xfer_type {
                            0x00 | 0x01 => {
                                // PIO default / PIO mode
                                tracing::trace!("ATA: SET FEATURES: set transfer mode to PIO");
                                drive.controller.mdma_mode = 0x00;
                                drive.controller.udma_mode = 0x00;
                            }
                            0x04 => {
                                // MDMA mode
                                tracing::trace!(
                                    "ATA: SET FEATURES: set transfer mode to MDMA{} ch={}",
                                    xfer_mode,
                                    channel_num
                                );
                                drive.controller.mdma_mode = 1 << xfer_mode;
                                drive.controller.udma_mode = 0x00;
                            }
                            0x08 => {
                                // UDMA mode
                                tracing::trace!(
                                    "ATA: SET FEATURES: set transfer mode to UDMA{} ch={}",
                                    xfer_mode,
                                    channel_num
                                );
                                drive.controller.mdma_mode = 0x00;
                                drive.controller.udma_mode = 1 << xfer_mode;
                            }
                            _ => {
                                tracing::trace!(
                                    "ATA: SET FEATURES: unknown transfer mode type {:#04x}",
                                    xfer_type
                                );
                                self.command_aborted(channel_num, command, irq, pci_ide);
                                return;
                            }
                        }
                        // Bochs harddrv.cc — force IDENTIFY re-generation
                        // on next IDENTIFY command to reflect new transfer mode
                        drive.identify_set = false;
                    }
                    0x82 => {
                        // Disable write cache — no-op, just succeed
                        tracing::trace!("ATA: SET FEATURES: disable write cache");
                    }
                    0xAA => {
                        // Enable read look-ahead — no-op
                        tracing::trace!("ATA: SET FEATURES: enable read look-ahead");
                    }
                    0x55 => {
                        // Disable read look-ahead — no-op
                        tracing::trace!("ATA: SET FEATURES: disable read look-ahead");
                    }
                    0xCC => {
                        // Enable reverting to power-on defaults — no-op
                    }
                    0x66 => {
                        // Disable reverting to power-on defaults — no-op
                    }
                    _ => {
                        tracing::trace!(
                            "ATA: SET FEATURES: unknown subcommand {:#04x}",
                            subcommand
                        );
                        self.command_aborted(channel_num, command, irq, pci_ide);
                        return;
                    }
                }
                drive.controller.interrupt_pending = true;
            }
            ATA_CMD_SET_MULTIPLE => {
                // Bochs harddrv.cc SET MULTIPLE MODE: non-disk aborts; the
                // count must be a nonzero power of 2 no larger than
                // MAX_MULTIPLE_SECTORS (16) — larger values abort.
                if drive.device_type != DeviceType::Disk {
                    tracing::debug!("ATA: set multiple mode issued to non-disk");
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                let count = drive.controller.sector_count;
                if count == 0 || count as usize > MAX_MULTIPLE_SECTORS || (count & (count - 1)) != 0
                {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                drive.controller.multiple_sectors = count;
                drive.controller.interrupt_pending = true;
            }
            // Bochs harddrv.cc: CHECK POWER MODE — returns 0xFF in sector count (active/idle)
            0xE5 => {
                drive.controller.sector_count = 0xFF;
                drive.controller.interrupt_pending = true;
            }
            // Bochs harddrv.cc: STANDBY NOW — no-op
            0xE0 => {
                drive.controller.interrupt_pending = true;
            }
            // Bochs harddrv.cc: IDLE IMMEDIATE — no-op
            0xE1 => {
                drive.controller.interrupt_pending = true;
            }
            // FLUSH CACHE and FLUSH CACHE EXT have the same cache barrier.
            0xE7 | 0xEA => {
                let flushed = drive.flush_disk();
                if !drive.record_disk_result(flushed) {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
                drive.controller.interrupt_pending = true;
            }
            ATA_CMD_IDENTIFY_PACKET => {
                // Bochs harddrv.cc — IDENTIFY PACKET DEVICE
                if drive.device_type == DeviceType::Cdrom {
                    drive.controller.current_command = command;
                    drive.controller.error = AtaError::empty();
                    drive.controller.status = AtaStatus::DRDY | AtaStatus::DSC | AtaStatus::DRQ;
                    // Set interrupt_reason: i_o=1, c_d=0 (data to host)
                    drive.controller.sector_count = (drive.controller.sector_count & 0xF8) | 0x02;
                    // Bochs harddrv.cc case 0xa1 (IDENTIFY PACKET DEVICE) does NOT
                    // touch the cylinder registers — the ATAPI signature (0xEB14)
                    // is established by set_signature() on SRST / EXECUTE DIAGNOSTIC
                    // / DEVICE RESET, which is what libata's ata_dev_classify()
                    // reads. (rusty previously wrote 0xEB14 here as an ata_piix
                    // compat shim; removed for strict parity.)
                    drive.controller.buffer_index = 0;

                    if !drive.identify_set {
                        drive.identify_atapi_drive(pci_ide.bmdma_present());
                    }
                    // Convert id_drive[] to controller buffer (byte-swapped)
                    for i in 0..256 {
                        let w = drive.id_drive[i];
                        drive.controller.buffer[i * 2] = (w & 0xFF) as u8;
                        drive.controller.buffer[i * 2 + 1] = (w >> 8) as u8;
                    }
                    drive.controller.buffer_size = 512;
                    drive.controller.interrupt_pending = true;
                } else {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
            }
            ATA_CMD_DEVICE_RESET => {
                // Bochs harddrv.cc — DEVICE RESET
                if drive.device_type == DeviceType::Cdrom {
                    drive.controller.head_no = 0;
                    drive.controller.sector_count = 1;
                    drive.controller.sector_no = 1;
                    drive.controller.cylinder_no = 0xEB14;
                    // Bochs harddrv.cc: clear all status bits
                    drive.controller.status = AtaStatus::empty();
                    drive.controller.error =
                        AtaError::from_bits_retain(drive.controller.error.bits() & !(1 << 7));
                } else {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
            }
            ATA_CMD_PACKET => {
                // Bochs harddrv.cc — SEND PACKET (ATAPI)
                if drive.device_type == DeviceType::Cdrom {
                    // Bochs harddrv.cc
                    let features = drive.controller.features;
                    drive.controller.packet_dma = (features & 1) != 0;
                    if drive.controller.packet_dma {
                        tracing::trace!(
                            "ATAPI: PACKET cmd with DMA flag (features={:#04x})",
                            features
                        );
                    }
                    if (features & (1 << 1)) != 0 {
                        tracing::trace!("ATA: PACKET-overlapped not supported");
                        self.command_aborted(channel_num, ATA_CMD_PACKET, irq, pci_ide);
                        return;
                    }
                    drive.controller.sector_count = 1; // c_d=1 (command)
                    // Bochs sets individual fields: busy=0, write_fault=0, drq=1
                    // preserving other bits like drive_ready (DRDY) and seek_complete (DSC).
                    drive
                        .controller
                        .status
                        .remove(AtaStatus::BSY | AtaStatus::DWF);
                    drive.controller.status.insert(AtaStatus::DRQ);
                    drive.controller.current_command = command;
                    drive.controller.buffer_index = 0;
                    drive.controller.buffer_size = PACKET_SIZE;
                    // No interrupt here (Bochs harddrv.cc)
                    return; // Don't raise interrupt
                } else {
                    self.command_aborted(channel_num, command, irq, pci_ide);
                    return;
                }
            }
            _ => {
                tracing::warn!("ATA: Unknown command {:#04x}", command);
                self.command_aborted(channel_num, command, irq, pci_ide);
                return;
            }
        }

        // Bochs harddrv.cc: Commands that want an interrupt set interrupt_pending=true.
        // In Bochs, these commands call raise_interrupt() which does DEV_pic_raise_irq().
        // We use raise_interrupt() here for proper PIC raise + diagnostic counting.
        if self.channels[channel_num]
            .selected_drive()
            .controller
            .interrupt_pending
        {
            self.raise_interrupt(channel_num, irq, pci_ide);
        }
    }

    #[cfg(feature = "alloc")]
    /// Get diagnostic string for the ATA controller state
    pub fn diag_string(&self) -> String {
        let mut s = String::new();
        for ch in 0..2 {
            for drv in 0..2 {
                let drive = &self.channels[ch].drives[drv];
                s.push_str(&format!(
                    "  ch{} drv{}: type={:?} cmd={:#04x} status={:#04x} ctrl={:#04x} irq_pend={} sec_cnt={} buf_idx={}\n",
                    ch, drv, drive.device_type,
                    drive.controller.current_command,
                    drive.controller.status.bits(),
                    drive.controller.control,
                    drive.controller.interrupt_pending,
                    drive.controller.sector_count,
                    drive.controller.buffer_index,
                ));
            }
        }
        s.push_str(&format!(
            "  irq14_level={} irq15_level={}\n",
            self.get_irq_level(0),
            self.get_irq_level(1),
        ));
        s.push_str(&format!("  cmd_history ({} cmds):", self.cmd_history.len()));
        for (i, (ch, cmd, lba)) in self.cmd_history.iter().enumerate() {
            if i % 8 == 0 {
                s.push('\n');
                s.push_str("    ");
            }
            s.push_str(&format!("ch{}:{:#04x}@{} ", ch, cmd, lba));
        }
        s
    }
}

#[cfg(feature = "std")]
const SNAPSHOT_MEDIA_NONE: u8 = 0;
#[cfg(feature = "std")]
const SNAPSHOT_MEDIA_OWNED: u8 = 1;
#[cfg(feature = "std")]
const SNAPSHOT_MEDIA_STATIC: u8 = 2;
#[cfg(feature = "std")]
const SNAPSHOT_MEDIA_DISK_FILE: u8 = 3;
#[cfg(feature = "std")]
const SNAPSHOT_MEDIA_CDROM_FILE: u8 = 4;
/// A volatile disk (Bochs hdimage.cc `volatile_image_t`): the read-only
/// image's identity, as `SNAPSHOT_MEDIA_DISK_FILE` carries it (`u64` length,
/// `u8` scheme, two `u64`s); the image's modification time when it was
/// opened (`u64` seconds and `u32` nanoseconds since the epoch, both zero
/// when unknown); then a `u64` count and that many records of a `u64` LBA and
/// the sector's 512 bytes, in ascending LBA order. Bochs hdimage.cc
/// `volatile_image_t::save_state` copies the redolog file, and
/// `volatile_image_t::restore_state` lets the copy over the image only when
/// `coherency_check` finds the image's size and modification time as they
/// were; here the section carries the sectors themselves and the same two
/// checks (D23).
///
/// A reader without this tag refuses a stream that holds it as an invalid
/// media tag; the container version does not rise for it, because no older
/// layout can be misread as this one.
#[cfg(feature = "std")]
const SNAPSHOT_MEDIA_VOLATILE_DISK_FILE: u8 = 5;
#[cfg(feature = "std")]
const SNAPSHOT_MEDIA_BOUND_IMAGE: u8 = 6;
/// The bytes of a volatile disk's media record before its sectors: the tag,
/// the image's identity, its modification time, and the sector count.
#[cfg(feature = "std")]
const SNAPSHOT_VOLATILE_MEDIA_FIXED: u64 = 1 + 8 + 1 + 8 + 8 + 8 + 4 + 8;
/// The bytes one written sector takes in the record: its LBA and its bytes.
#[cfg(feature = "std")]
const SNAPSHOT_WRITTEN_SECTOR_LEN: u64 = 8 + SECTOR_SIZE as u64;
/// The most written sectors one record can carry inside a section's ceiling.
#[cfg(feature = "std")]
const MAX_SNAPSHOT_WRITTEN_SECTORS: u64 = (bounds::MAX_SNAPSHOT_SECTION_LEN
    - SNAPSHOT_VOLATILE_MEDIA_FIXED)
    / SNAPSHOT_WRITTEN_SECTOR_LEN;
/// Why a save is refused when the volatile journals are what overflows the
/// HARDDRV section.
/// One drive's part of the HARDDRV section: its state and media record, and
/// the journal sectors that record carries.
#[cfg(feature = "std")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DriveSnapshotLen {
    fixed: u64,
    journal: u64,
}

/// The HARDDRV section's length: `fixed` bytes of channel, drive and media
/// state and `journals` bytes of volatile journal sectors. Past the section
/// ceiling it is refused, naming the journals when they are what does not
/// fit.
#[cfg(feature = "std")]
fn harddrv_section_len(fixed: u64, journals: u64) -> SnapResult<u64> {
    match fixed.checked_add(journals) {
        Some(len) if len <= bounds::MAX_SNAPSHOT_SECTION_LEN => Ok(len),
        Some(_) | None if fixed > bounds::MAX_SNAPSHOT_SECTION_LEN || journals == 0 => {
            Ok(crate::snapshot::checked_snapshot_len_add(fixed, journals)?)
        }
        Some(_) | None => Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
            crate::snapshot::AtaSnapshotFault::VolatileJournalsExceedSectionLimit,
        ))),
    }
}

#[cfg(feature = "std")]
#[derive(Clone, Copy)]
struct SnapshotMediaDescriptor {
    tag: u8,
    len: u64,
    identity_scheme: u8,
    identity_a: u64,
    identity_b: u64,
}

#[cfg(feature = "std")]
struct SnapshotControllerState {
    status: AtaStatus,
    error: AtaError,
    features: u8,
    sector_count: u8,
    sector_no: u8,
    cylinder_no: u16,
    head_no: u8,
    lba_mode: bool,
    control: u8,
    interrupt_pending: bool,
    current_command: u8,
    multiple_sectors: u8,
    buffer_index: usize,
    drq_index: u32,
    buffer_size: usize,
    num_sectors: u32,
    lba48: bool,
    reset_in_progress: bool,
    index_pulse_count: u8,
    hob: AtaHob,
    packet_dma: bool,
    mdma_mode: u8,
    udma_mode: u8,
}

#[cfg(feature = "std")]
struct SnapshotDriveState {
    controller: SnapshotControllerState,
    sense: SenseInfo,
    atapi: AtapiState,
    cdrom: CdromState,
    status_changed: i32,
    identify_set: bool,
    // Bochs harddrv.h curr_lsector/next_lsector (seek-time model positions)
    curr_lsector: i64,
    next_lsector: i64,
}

#[cfg(feature = "std")]
fn snapshot_add_len(total: &mut u64, part: u64) -> SnapResult<()> {
    *total = checked_snapshot_len_add(*total, part)?;
    Ok(())
}

#[cfg(feature = "std")]
fn snapshot_usize_to_u64(value: usize) -> SnapResult<u64> {
    u64::try_from(value).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
            crate::snapshot::AtaSnapshotFault::LengthDoesNotFitU64,
        ))
    })
}

#[cfg(feature = "std")]
fn snapshot_u64_to_usize(value: u64, maximum: usize) -> SnapResult<usize> {
    let value = usize::try_from(value).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
            crate::snapshot::AtaSnapshotFault::IndexDoesNotFitUsize,
        ))
    })?;
    if value > maximum {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
            crate::snapshot::AtaSnapshotFault::IndexExceedsFixedBuffer,
        )));
    }
    Ok(value)
}

#[cfg(feature = "std")]
fn snapshot_read_i32<R: SnapRead>(reader: &mut R) -> SnapResult<i32, R::Error> {
    i32::try_from(reader.read_i64()?).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
            crate::snapshot::AtaSnapshotFault::SignedValueDoesNotFitI32,
        ))
    })
}

#[cfg(feature = "std")]
fn snapshot_device_type(value: u8) -> SnapResult<DeviceType> {
    match value {
        0 => Ok(DeviceType::None),
        1 => Ok(DeviceType::Disk),
        2 => Ok(DeviceType::Cdrom),
        _ => Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
            crate::snapshot::AtaSnapshotFault::InvalidDeviceType,
        ))),
    }
}

#[cfg(feature = "std")]
fn snapshot_device_type_tag(device_type: DeviceType) -> u8 {
    match device_type {
        DeviceType::None => 0,
        DeviceType::Disk => 1,
        DeviceType::Cdrom => 2,
    }
}

#[cfg(feature = "std")]
fn snapshot_media_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xCBF2_9CE4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

#[cfg(feature = "std")]
#[allow(
    unused_variables,
    reason = "each platform reads one half: unix the (device, inode) in `metadata`, \
              elsewhere a hash of `path`"
)]
fn snapshot_file_identity(metadata: &std::fs::Metadata, path: &str) -> SnapResult<(u8, u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        return Ok((1, metadata.dev(), metadata.ino()));
    }

    // Only unix exposes a stable (device, inode) pair; elsewhere the path hash
    // is the strongest identity available.
    #[cfg(windows)]
    {
        Ok((3, snapshot_media_hash(path.as_bytes()), 0))
    }

    #[cfg(not(any(unix, windows)))]
    {
        Ok((3, snapshot_media_hash(path.as_bytes()), 0))
    }
}

#[cfg(feature = "std")]
impl SnapshotDriveState {
    fn read<R: SnapRead>(reader: &mut R) -> SnapResult<Self, R::Error> {
        let status_bits = reader.read_u8()?;
        let status = AtaStatus::from_bits(status_bits).ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::InvalidStatusFlags,
            ))
        })?;
        let error_bits = reader.read_u8()?;
        if error_bits & !0x77 != 0 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::InvalidErrorFlags,
            )));
        }

        let controller = SnapshotControllerState {
            status,
            error: AtaError::from_bits_retain(error_bits),
            features: reader.read_u8()?,
            sector_count: reader.read_u8()?,
            sector_no: reader.read_u8()?,
            cylinder_no: reader.read_u16()?,
            head_no: reader.read_u8()?,
            lba_mode: reader.read_bool()?,
            control: reader.read_u8()?,
            interrupt_pending: reader.read_bool()?,
            current_command: reader.read_u8()?,
            multiple_sectors: reader.read_u8()?,
            buffer_index: snapshot_u64_to_usize(reader.read_u64()?, CONTROLLER_BUFFER_SIZE)
                .map_err(crate::snapshot::SnapError::with_transport)?,
            drq_index: reader.read_u32()?,
            buffer_size: snapshot_u64_to_usize(reader.read_u64()?, CONTROLLER_BUFFER_SIZE)
                .map_err(crate::snapshot::SnapError::with_transport)?,
            num_sectors: reader.read_u32()?,
            lba48: reader.read_bool()?,
            reset_in_progress: reader.read_bool()?,
            index_pulse_count: reader.read_u8()?,
            hob: AtaHob {
                feature: reader.read_u8()?,
                nsector: reader.read_u8()?,
                sector: reader.read_u8()?,
                lcyl: reader.read_u8()?,
                hcyl: reader.read_u8()?,
            },
            packet_dma: reader.read_bool()?,
            mdma_mode: reader.read_u8()?,
            udma_mode: reader.read_u8()?,
        };

        let mut information = [0u8; 4];
        let mut specific_inf = [0u8; 4];
        let mut key_spec = [0u8; 3];
        let sense_key = reader.read_u8()?;
        reader.read_bytes(&mut information)?;
        reader.read_bytes(&mut specific_inf)?;
        reader.read_bytes(&mut key_spec)?;
        let sense = SenseInfo {
            sense_key,
            information,
            specific_inf,
            key_spec,
            fruc: reader.read_u8()?,
            asc: reader.read_u8()?,
            ascq: reader.read_u8()?,
        };

        let atapi = AtapiState {
            command: reader.read_u8()?,
            drq_bytes: snapshot_read_i32(reader)?,
            total_bytes_remaining: snapshot_read_i32(reader)?,
        };
        let cdrom = CdromState {
            ready: reader.read_bool()?,
            locked: reader.read_bool()?,
            max_lba: reader.read_u32()?,
            curr_lba: reader.read_u32()?,
            next_lba: reader.read_u32()?,
            remaining_blocks: snapshot_read_i32(reader)?,
        };
        let state = Self {
            controller,
            sense,
            atapi,
            cdrom,
            status_changed: snapshot_read_i32(reader)?,
            identify_set: reader.read_bool()?,
            curr_lsector: reader.read_i64()?,
            next_lsector: reader.read_i64()?,
        };
        state
            .validate()
            .map_err(crate::snapshot::SnapError::with_transport)?;
        Ok(state)
    }

    fn validate(&self) -> SnapResult<()> {
        let controller = &self.controller;
        if controller.buffer_index > controller.buffer_size {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::BufferIndexExceedsBufferSize,
            )));
        }
        if controller.control & !0x86 != 0 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::ReservedControlBitsSet,
            )));
        }
        if controller.head_no > 0x0F {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::HeadNumberExceedsTaskfileWidth,
            )));
        }
        if controller.multiple_sectors != 0
            && (!controller.multiple_sectors.is_power_of_two()
                || controller.multiple_sectors as usize > MAX_MULTIPLE_SECTORS)
        {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::InvalidMultipleSectorCount,
            )));
        }
        if controller.index_pulse_count >= 10 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::IndexPulseCounterOutRange,
            )));
        }
        if (controller.mdma_mode != 0 && !controller.mdma_mode.is_power_of_two())
            || (controller.udma_mode != 0 && !controller.udma_mode.is_power_of_two())
        {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::InvalidDMAModeBits,
            )));
        }
        if self.atapi.drq_bytes < 0 || self.atapi.total_bytes_remaining < 0 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::NegativeATAPITransferState,
            )));
        }
        let atapi_drq_len = usize::try_from(self.atapi.drq_bytes).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::ATAPIDRQLengthInvalid,
            ))
        })?;
        if atapi_drq_len > SECTOR_SIZE * 256 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::ATAPIDRQLengthExceedsBuffer,
            )));
        }
        let atapi_drq_cursor = u32::try_from(self.atapi.drq_bytes).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::ATAPIDRQCursorInvalid,
            ))
        })?;
        if controller.current_command == ATA_CMD_PACKET && controller.drq_index > atapi_drq_cursor {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::ATAPIDRQCursorExceedsCycle,
            )));
        }
        if self.cdrom.remaining_blocks < 0 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::NegativeCDBlockCount,
            )));
        }
        let max_cursor_lba = self.cdrom.max_lba.saturating_add(1);
        if self.cdrom.curr_lba > max_cursor_lba || self.cdrom.next_lba > max_cursor_lba {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::CDLBACursorExceedsMedia,
            )));
        }
        if !matches!(self.status_changed, -1..=1) {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::MediaChangeStateInvalid,
            )));
        }
        if !matches!(self.sense.sense_key, 0 | 2 | 3 | 5 | 6) {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::InvalidSCSISenseKey,
            )));
        }
        if !matches!(self.sense.asc, 0 | 0x11 | 0x20 | 0x21 | 0x24 | 0x28 | 0x3A) {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::InvalidSCSIASC,
            )));
        }
        if self.sense.ascq > 1 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::InvalidSCSIASCQ,
            )));
        }
        // Seek-model positions: non-negative; the upper bound (one past the
        // last LBA, Bochs harddrv.cc media init) is checked against the live
        // geometry by the caller since geometry is not part of this state.
        if self.curr_lsector < 0 || self.next_lsector < 0 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::NegativeSeekPosition,
            )));
        }
        Ok(())
    }

    fn apply(self, drive: &mut AtaDrive) {
        let controller = self.controller;
        drive.controller.status = controller.status;
        drive.controller.error = controller.error;
        drive.controller.features = controller.features;
        drive.controller.sector_count = controller.sector_count;
        drive.controller.sector_no = controller.sector_no;
        drive.controller.cylinder_no = controller.cylinder_no;
        drive.controller.head_no = controller.head_no;
        drive.controller.lba_mode = controller.lba_mode;
        drive.controller.control = controller.control;
        drive.controller.interrupt_pending = controller.interrupt_pending;
        drive.controller.current_command = controller.current_command;
        drive.controller.multiple_sectors = controller.multiple_sectors;
        drive.controller.buffer_index = controller.buffer_index;
        drive.controller.drq_index = controller.drq_index;
        drive.controller.buffer_size = controller.buffer_size;
        drive.controller.num_sectors = controller.num_sectors;
        drive.controller.lba48 = controller.lba48;
        drive.controller.reset_in_progress = controller.reset_in_progress;
        drive.controller.index_pulse_count = controller.index_pulse_count;
        drive.controller.hob = controller.hob;
        drive.controller.packet_dma = controller.packet_dma;
        drive.controller.mdma_mode = controller.mdma_mode;
        drive.controller.udma_mode = controller.udma_mode;
        drive.sense = self.sense;
        drive.atapi = self.atapi;
        drive.cdrom = self.cdrom;
        drive.status_changed = self.status_changed;
        drive.identify_set = self.identify_set;
        drive.curr_lsector = self.curr_lsector;
        drive.next_lsector = self.next_lsector;
    }
}

#[cfg(feature = "std")]
impl AtaDrive {
    /// The drive's volatile image, which a volatile media record needs.
    fn volatile_image(&self) -> SnapResult<&VolatileImage> {
        match &self.image {
            Some(DiskImage::Volatile(volatile)) => Ok(volatile),
            Some(DiskImage::Flat(_)) | None => {
                Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                    crate::snapshot::AtaSnapshotFault::VolatileMediaDisappeared,
                )))
            }
        }
    }

    fn volatile_image_mut(&mut self) -> SnapResult<&mut VolatileImage> {
        match &mut self.image {
            Some(DiskImage::Volatile(volatile)) => Ok(volatile),
            Some(DiskImage::Flat(_)) | None => {
                Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                    crate::snapshot::AtaSnapshotFault::VolatileMediaDisappeared,
                )))
            }
        }
    }

    /// The bytes the journal's sectors take in a snapshot.
    fn snapshot_volatile_journal_len(&self) -> SnapResult<u64> {
        u64::try_from(self.volatile_image()?.written_count())
            .ok()
            .and_then(|count| count.checked_mul(SNAPSHOT_WRITTEN_SECTOR_LEN))
            .ok_or_else(|| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                    crate::snapshot::AtaSnapshotFault::VolatileJournalsExceedSectionLimit,
                ))
            })
    }

    fn snapshot_media_descriptor(&self) -> SnapResult<SnapshotMediaDescriptor> {
        if let Some(disk) = self
            .image_attachment()
            .filter(|disk| disk.checkpoint_identity().is_some())
        {
            return Ok(SnapshotMediaDescriptor {
                tag: SNAPSHOT_MEDIA_BOUND_IMAGE,
                len: disk.capacity().bytes(),
                identity_scheme: 0,
                identity_a: 0,
                identity_b: 0,
            });
        }
        if self.uses_image_attachment() {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::UnboundImageAttachment,
            )));
        }
        #[cfg(feature = "alloc")]
        let owned = self.disk_data.as_deref();
        #[cfg(not(feature = "alloc"))]
        let owned: Option<&[u8]> = None;
        let static_data = self.disk_data_ref;
        let has_disk_file = self.image.is_some();
        let has_cdrom_file = self.cdrom_file.is_some();
        let media_count = usize::from(u8::from(owned.is_some()))
            + usize::from(u8::from(static_data.is_some()))
            + usize::from(u8::from(has_disk_file))
            + usize::from(u8::from(has_cdrom_file));
        if media_count > 1 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::DriveMultipleLiveMediaBackings,
            )));
        }
        if self.device_type == DeviceType::None && media_count != 0 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::AbsentDriveLiveMedia,
            )));
        }
        if media_count == 0 {
            if self.image_path.is_some() {
                return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                    crate::snapshot::AtaSnapshotFault::DrivePathExistsWithoutOpenMediaResource,
                )));
            }
            return Ok(SnapshotMediaDescriptor {
                tag: SNAPSHOT_MEDIA_NONE,
                len: 0,
                identity_scheme: 0,
                identity_a: 0,
                identity_b: 0,
            });
        }

        if let Some(data) = owned {
            let len = snapshot_usize_to_u64(data.len())?;
            return Ok(SnapshotMediaDescriptor {
                tag: SNAPSHOT_MEDIA_OWNED,
                len,
                identity_scheme: 0,
                identity_a: 0,
                identity_b: 0,
            });
        }
        if let Some(data) = static_data {
            let len = snapshot_usize_to_u64(data.len())?;
            return Ok(SnapshotMediaDescriptor {
                tag: SNAPSHOT_MEDIA_STATIC,
                len,
                identity_scheme: 0,
                identity_a: snapshot_media_hash(data),
                identity_b: 0,
            });
        }

        let path = self
            .image_path
            .as_deref()
            .filter(|path| !path.is_empty())
            .ok_or_else(|| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                    crate::snapshot::AtaSnapshotFault::FileMediaNoConfiguredIdentity,
                ))
            })?;
        let (tag, file) = match (&self.image, &self.cdrom_file) {
            (Some(image), _) => {
                if self.device_type != DeviceType::Disk {
                    return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                        crate::snapshot::AtaSnapshotFault::DiskFileDoesNotMatchDriveType,
                    )));
                }
                let tag = match image {
                    DiskImage::Flat(_) => SNAPSHOT_MEDIA_DISK_FILE,
                    DiskImage::Volatile(_) => SNAPSHOT_MEDIA_VOLATILE_DISK_FILE,
                };
                (tag, image.image_file())
            }
            (None, Some(file)) => {
                if self.device_type != DeviceType::Cdrom {
                    return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                        crate::snapshot::AtaSnapshotFault::CDROMFileDoesNotMatchDriveType,
                    )));
                }
                (SNAPSHOT_MEDIA_CDROM_FILE, file)
            }
            (None, None) => {
                return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                    crate::snapshot::AtaSnapshotFault::FileBackingDisappeared,
                )));
            }
        };
        let metadata = file.metadata().map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::CannotInspectLiveFileMedia,
            ))
        })?;
        let len = metadata.len();
        let (identity_scheme, identity_a, identity_b) = snapshot_file_identity(&metadata, path)?;
        Ok(SnapshotMediaDescriptor {
            tag,
            len,
            identity_scheme,
            identity_a,
            identity_b,
        })
    }

    fn snapshot_len(&self) -> SnapResult<DriveSnapshotLen> {
        let media = self.snapshot_media_descriptor()?;
        let mut len = 0;
        // Immutable drive identity: type, geometry, strings, and slot number.
        snapshot_add_len(&mut len, 87)?;
        // Taskfile/controller scalar state, ATAPI state, CD state, and flags.
        snapshot_add_len(&mut len, 48)?;
        snapshot_add_len(&mut len, 15)?;
        snapshot_add_len(&mut len, 17)?;
        snapshot_add_len(&mut len, 22)?;
        snapshot_add_len(&mut len, 8)?;
        snapshot_add_len(&mut len, 1)?;
        // Seek-model positions (curr_lsector + next_lsector, i64 each)
        snapshot_add_len(&mut len, 16)?;
        snapshot_add_len(&mut len, CONTROLLER_BUFFER_SIZE as u64)?;
        snapshot_add_len(&mut len, checked_snapshot_len_mul(256, 2)?)?;
        let media_len = match media.tag {
            SNAPSHOT_MEDIA_NONE => 1,
            SNAPSHOT_MEDIA_OWNED => {
                if media.len > bounds::MAX_SNAPSHOT_SECTION_LEN.saturating_sub(9) {
                    return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                        crate::snapshot::AtaSnapshotFault::OwnedMediaExceedsBound,
                    )));
                }
                checked_snapshot_len_add(9, media.len)?
            }
            SNAPSHOT_MEDIA_STATIC => 17,
            SNAPSHOT_MEDIA_BOUND_IMAGE => 9,
            SNAPSHOT_MEDIA_DISK_FILE | SNAPSHOT_MEDIA_CDROM_FILE => 26,
            SNAPSHOT_MEDIA_VOLATILE_DISK_FILE => SNAPSHOT_VOLATILE_MEDIA_FIXED,
            _ => {
                return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                    crate::snapshot::AtaSnapshotFault::DriveInvalidLiveMediaTag,
                )));
            }
        };
        snapshot_add_len(&mut len, media_len)?;
        let journal = match media.tag {
            SNAPSHOT_MEDIA_VOLATILE_DISK_FILE => self.snapshot_volatile_journal_len()?,
            _ => 0,
        };
        Ok(DriveSnapshotLen {
            fixed: len,
            journal,
        })
    }

    fn save<W: SnapWrite>(&self, writer: &mut W) -> SnapResult<(), W::Error> {
        let media = self
            .snapshot_media_descriptor()
            .map_err(crate::snapshot::SnapError::with_transport)?;
        if usize::from(self.model_len) > self.model.len()
            || usize::from(self.serial_len) > self.serial.len()
            || usize::from(self.firmware_len) > self.firmware.len()
        {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::DriveIdentityLengthExceedsFixedField,
            )));
        }
        writer.write_u8(snapshot_device_type_tag(self.device_type))?;
        writer.write_u32(self.geometry.cylinders)?;
        writer.write_u8(self.geometry.heads)?;
        writer.write_u8(self.geometry.sectors_per_track)?;
        writer.write_u64(self.geometry.total_sectors)?;
        writer.write_u8(self.model_len)?;
        writer.write_bytes(&self.model)?;
        writer.write_u8(self.serial_len)?;
        writer.write_bytes(&self.serial)?;
        writer.write_u8(self.firmware_len)?;
        writer.write_bytes(&self.firmware)?;
        writer.write_u8(self.device_num)?;

        let controller = &self.controller;
        writer.write_u8(controller.status.bits())?;
        writer.write_u8(controller.error.bits())?;
        writer.write_u8(controller.features)?;
        writer.write_u8(controller.sector_count)?;
        writer.write_u8(controller.sector_no)?;
        writer.write_u16(controller.cylinder_no)?;
        writer.write_u8(controller.head_no)?;
        writer.write_bool(controller.lba_mode)?;
        writer.write_u8(controller.control)?;
        writer.write_bool(controller.interrupt_pending)?;
        writer.write_u8(controller.current_command)?;
        writer.write_u8(controller.multiple_sectors)?;
        writer.write_u64(
            snapshot_usize_to_u64(controller.buffer_index)
                .map_err(crate::snapshot::SnapError::with_transport)?,
        )?;
        writer.write_u32(controller.drq_index)?;
        writer.write_u64(
            snapshot_usize_to_u64(controller.buffer_size)
                .map_err(crate::snapshot::SnapError::with_transport)?,
        )?;
        writer.write_u32(controller.num_sectors)?;
        writer.write_bool(controller.lba48)?;
        writer.write_bool(controller.reset_in_progress)?;
        writer.write_u8(controller.index_pulse_count)?;
        writer.write_u8(controller.hob.feature)?;
        writer.write_u8(controller.hob.nsector)?;
        writer.write_u8(controller.hob.sector)?;
        writer.write_u8(controller.hob.lcyl)?;
        writer.write_u8(controller.hob.hcyl)?;
        writer.write_bool(controller.packet_dma)?;
        writer.write_u8(controller.mdma_mode)?;
        writer.write_u8(controller.udma_mode)?;

        writer.write_u8(self.sense.sense_key)?;
        writer.write_bytes(&self.sense.information)?;
        writer.write_bytes(&self.sense.specific_inf)?;
        writer.write_bytes(&self.sense.key_spec)?;
        writer.write_u8(self.sense.fruc)?;
        writer.write_u8(self.sense.asc)?;
        writer.write_u8(self.sense.ascq)?;
        writer.write_u8(self.atapi.command)?;
        writer.write_i64(i64::from(self.atapi.drq_bytes))?;
        writer.write_i64(i64::from(self.atapi.total_bytes_remaining))?;
        writer.write_bool(self.cdrom.ready)?;
        writer.write_bool(self.cdrom.locked)?;
        writer.write_u32(self.cdrom.max_lba)?;
        writer.write_u32(self.cdrom.curr_lba)?;
        writer.write_u32(self.cdrom.next_lba)?;
        writer.write_i64(i64::from(self.cdrom.remaining_blocks))?;
        writer.write_i64(i64::from(self.status_changed))?;
        writer.write_bool(self.identify_set)?;
        writer.write_i64(self.curr_lsector)?;
        writer.write_i64(self.next_lsector)?;
        writer.write_bytes(&controller.buffer)?;
        for word in &self.id_drive {
            writer.write_u16(*word)?;
        }
        self.save_snapshot_media(writer, media)
    }

    fn save_snapshot_media<W: SnapWrite>(
        &self,
        writer: &mut W,
        media: SnapshotMediaDescriptor,
    ) -> SnapResult<(), W::Error> {
        writer.write_u8(media.tag)?;
        match media.tag {
            SNAPSHOT_MEDIA_NONE => Ok(()),
            SNAPSHOT_MEDIA_OWNED => {
                if media.len > bounds::MAX_SNAPSHOT_SECTION_LEN.saturating_sub(9) {
                    return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                        crate::snapshot::AtaSnapshotFault::OwnedMediaExceedsBound,
                    )));
                }
                checked_snapshot_len_add(9, media.len)?;
                writer.write_u64(media.len)?;
                #[cfg(feature = "alloc")]
                {
                    let data = self.disk_data.as_deref().ok_or_else(|| {
                        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                            crate::snapshot::AtaSnapshotFault::OwnedMediaDisappeared,
                        ))
                    })?;
                    Ok(writer.write_bytes(data)?)
                }
                #[cfg(not(feature = "alloc"))]
                {
                    Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                        crate::snapshot::AtaSnapshotFault::OwnedMediaUnavailableWithoutAllocation,
                    )))
                }
            }
            SNAPSHOT_MEDIA_STATIC => {
                writer.write_u64(media.len)?;
                Ok(writer.write_u64(media.identity_a)?)
            }
            SNAPSHOT_MEDIA_BOUND_IMAGE => Ok(writer.write_u64(media.len)?),
            SNAPSHOT_MEDIA_DISK_FILE | SNAPSHOT_MEDIA_CDROM_FILE => {
                writer.write_u64(media.len)?;
                writer.write_u8(media.identity_scheme)?;
                writer.write_u64(media.identity_a)?;
                Ok(writer.write_u64(media.identity_b)?)
            }
            SNAPSHOT_MEDIA_VOLATILE_DISK_FILE => {
                writer.write_u64(media.len)?;
                writer.write_u8(media.identity_scheme)?;
                writer.write_u64(media.identity_a)?;
                writer.write_u64(media.identity_b)?;
                // Bochs hdimage.cc volatile_image_t::save_state: the journal,
                // here as its sectors rather than a copy of its file (D23),
                // each read as it is written so one is in memory at a time.
                let volatile = self
                    .volatile_image()
                    .map_err(crate::snapshot::SnapError::with_transport)?;
                let modified = volatile.image_modified();
                writer.write_u64(modified.seconds)?;
                writer.write_u32(modified.nanos)?;
                let count = u64::try_from(volatile.written_count()).map_err(|_| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                        crate::snapshot::AtaSnapshotFault::LengthDoesNotFitU64,
                    ))
                })?;
                writer.write_u64(count)?;
                for sector in volatile.written() {
                    let sector = sector.map_err(|source| {
                        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Journal {
                            operation: crate::snapshot::JournalSnapshotOperation::ReadSector,
                            source,
                        })
                    })?;
                    writer.write_u64(sector.lba)?;
                    writer.write_bytes(&sector.bytes)?;
                }
                Ok(())
            }
            _ => Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::DriveInvalidLiveMediaTag,
            ))),
        }
    }

    fn restore<R: SnapRead>(&mut self, reader: &mut R) -> SnapResult<(), R::Error> {
        let device_type = snapshot_device_type(reader.read_u8()?)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        let geometry = DriveGeometry {
            cylinders: reader.read_u32()?,
            heads: reader.read_u8()?,
            sectors_per_track: reader.read_u8()?,
            total_sectors: reader.read_u64()?,
        };
        let model_len = reader.read_u8()?;
        if usize::from(model_len) > self.model.len() {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::ModelLengthExceedsFixedField,
            )));
        }
        let mut model = [0u8; 40];
        reader.read_bytes(&mut model)?;
        let serial_len = reader.read_u8()?;
        if usize::from(serial_len) > self.serial.len() {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::SerialLengthExceedsFixedField,
            )));
        }
        let mut serial = [0u8; 20];
        reader.read_bytes(&mut serial)?;
        let firmware_len = reader.read_u8()?;
        if usize::from(firmware_len) > self.firmware.len() {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::FirmwareLengthExceedsFixedField,
            )));
        }
        let mut firmware = [0u8; 8];
        reader.read_bytes(&mut firmware)?;
        let device_num = reader.read_u8()?;
        if device_type != self.device_type
            || geometry.cylinders != self.geometry.cylinders
            || geometry.heads != self.geometry.heads
            || geometry.sectors_per_track != self.geometry.sectors_per_track
            || geometry.total_sectors != self.geometry.total_sectors
            || model_len != self.model_len
            || model != self.model
            || serial_len != self.serial_len
            || serial != self.serial
            || firmware_len != self.firmware_len
            || firmware != self.firmware
            || device_num != self.device_num
        {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::DriveIdentityDoesNotMatchLiveConfiguration,
            )));
        }

        let state = SnapshotDriveState::read(reader)?;
        // Seek-model positions are bounded by the live geometry: at most one
        // past the last LBA (Bochs harddrv.cc media init parks the heads there).
        let seek_bound = self.geometry.total_sectors as i64;
        if state.curr_lsector > seek_bound || state.next_lsector > seek_bound {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::SeekPositionExceedsMedia,
            )));
        }
        reader.read_bytes(&mut self.controller.buffer)?;
        for word in &mut self.id_drive {
            *word = reader.read_u16()?;
        }
        self.restore_snapshot_media(reader)?;
        state.apply(self);
        Ok(())
    }

    fn restore_snapshot_media<R: SnapRead>(&mut self, reader: &mut R) -> SnapResult<(), R::Error> {
        let saved_tag = reader.read_u8()?;
        let live = self
            .snapshot_media_descriptor()
            .map_err(crate::snapshot::SnapError::with_transport)?;
        if saved_tag != live.tag {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::MediaBackingDoesNotMatchLiveMedia,
            )));
        }
        match saved_tag {
            SNAPSHOT_MEDIA_NONE => Ok(()),
            SNAPSHOT_MEDIA_OWNED => {
                let saved_len = reader.read_u64()?;
                if saved_len != live.len {
                    return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                        crate::snapshot::AtaSnapshotFault::OwnedMediaLengthDoesNotMatch,
                    )));
                }
                #[cfg(feature = "alloc")]
                {
                    let data = self.disk_data.as_deref_mut().ok_or_else(|| {
                        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                            crate::snapshot::AtaSnapshotFault::OwnedMediaDisappeared,
                        ))
                    })?;
                    Ok(reader.read_bytes(data)?)
                }
                #[cfg(not(feature = "alloc"))]
                {
                    Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                        crate::snapshot::AtaSnapshotFault::OwnedMediaUnavailableWithoutAllocation,
                    )))
                }
            }
            SNAPSHOT_MEDIA_STATIC => {
                let saved_len = reader.read_u64()?;
                let saved_hash = reader.read_u64()?;
                if saved_len != live.len || saved_hash != live.identity_a {
                    return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                        crate::snapshot::AtaSnapshotFault::StaticMediaDoesNotMatchLiveMedia,
                    )));
                }
                Ok(())
            }
            SNAPSHOT_MEDIA_BOUND_IMAGE => {
                if reader.read_u64()? != live.len {
                    return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                        crate::snapshot::AtaSnapshotFault::BoundMediaLengthDoesNotMatch,
                    )));
                }
                Ok(())
            }
            SNAPSHOT_MEDIA_DISK_FILE | SNAPSHOT_MEDIA_CDROM_FILE => {
                let saved_len = reader.read_u64()?;
                let saved_scheme = reader.read_u8()?;
                let saved_a = reader.read_u64()?;
                let saved_b = reader.read_u64()?;
                if saved_len != live.len
                    || saved_scheme != live.identity_scheme
                    || saved_a != live.identity_a
                    || saved_b != live.identity_b
                {
                    return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                        crate::snapshot::AtaSnapshotFault::FileMediaDoesNotMatchLiveResource,
                    )));
                }
                Ok(())
            }
            SNAPSHOT_MEDIA_VOLATILE_DISK_FILE => {
                let saved_len = reader.read_u64()?;
                let saved_scheme = reader.read_u8()?;
                let saved_a = reader.read_u64()?;
                let saved_b = reader.read_u64()?;
                // Bochs hdimage.cc volatile_image_t::restore_state refuses a
                // redolog that does not belong to the image: coherency_check
                // compares the image's size, and its modification time when
                // the redolog recorded one. The identity check is a further
                // one this port adds.
                if saved_len != live.len
                    || saved_scheme != live.identity_scheme
                    || saved_a != live.identity_a
                    || saved_b != live.identity_b
                {
                    return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                        crate::snapshot::AtaSnapshotFault::FileMediaDoesNotMatchLiveResource,
                    )));
                }
                let saved_modified = ImageModified {
                    seconds: reader.read_u64()?,
                    nanos: reader.read_u32()?,
                };
                if saved_modified != ImageModified::UNKNOWN
                    && saved_modified
                        != self
                            .volatile_image()
                            .map_err(crate::snapshot::SnapError::with_transport)?
                            .image_modified()
                {
                    return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(crate::snapshot::AtaSnapshotFault::VolatileJournalBelongsImageModifiedSinceItSaved)));
                }
                let count = reader.read_u64()?;
                if count > MAX_SNAPSHOT_WRITTEN_SECTORS {
                    return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                        crate::snapshot::AtaSnapshotFault::VolatileJournalExceedsBound,
                    )));
                }
                // Each record is a different sector of the image, so no more
                // of them than the image has sectors.
                if count > self.geometry.total_sectors {
                    return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                        crate::snapshot::AtaSnapshotFault::VolatileJournalHoldsMoreSectorsImage,
                    )));
                }
                // The records go into a new journal beside the live one, which
                // takes over only once every record is read and checked: a
                // refused snapshot leaves the live journal as it was, and no
                // record is held in memory past its own write.
                let mut refill = self
                    .volatile_image()
                    .map_err(crate::snapshot::SnapError::with_transport)?
                    .begin_refill()
                    .map_err(|source| {
                        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Journal {
                            operation: crate::snapshot::JournalSnapshotOperation::CreateReplacement,
                            source,
                        })
                    })?;
                let mut previous: Option<u64> = None;
                for _ in 0..count {
                    let lba = reader.read_u64()?;
                    if lba >= self.geometry.total_sectors {
                        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                            crate::snapshot::AtaSnapshotFault::VolatileJournalNamesSectorPastImage,
                        )));
                    }
                    if previous.is_some_and(|previous| previous >= lba) {
                        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                            crate::snapshot::AtaSnapshotFault::VolatileJournalNotSectorOrder,
                        )));
                    }
                    previous = Some(lba);
                    let mut bytes = [0u8; SECTOR_SIZE];
                    reader.read_bytes(&mut bytes)?;
                    refill.write(lba, &bytes).map_err(|source| {
                        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Journal {
                            operation: crate::snapshot::JournalSnapshotOperation::WriteSector,
                            source,
                        })
                    })?;
                }
                self.volatile_image_mut()
                    .map_err(crate::snapshot::SnapError::with_transport)?
                    .adopt(refill);
                Ok(())
            }
            _ => Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::InvalidMediaTag,
            ))),
        }
    }
}

#[cfg(feature = "std")]
impl crate::snapshot::SnapshotSection for BxHardDriveC {
    type Fault = crate::snapshot::PcSnapshotFault;
    type Restored = ();

    const TAG: rusty_box_core::snap::SectionTag =
        rusty_box_core::snap::SectionTag::new(crate::snapshot::SEC_HARDDRV);

    /// Exact payload length for the HARDDRV v3 section, including its version.
    fn snapshot_len(&self) -> SnapResult<rusty_box_core::snap::SectionLength> {
        let len = (|| -> SnapResult<u64> {
            let mut len = 4u64;
            let mut journals = 0u64;
            for channel in &self.channels {
                snapshot_add_len(&mut len, 6)?;
                for drive in &channel.drives {
                    let drive_len = drive.snapshot_len()?;
                    snapshot_add_len(&mut len, drive_len.fixed)?;
                    journals = journals.checked_add(drive_len.journal).ok_or_else(|| {
                        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                            crate::snapshot::AtaSnapshotFault::VolatileJournalsExceedSectionLimit,
                        ))
                    })?;
                }
            }
            // Seek-arm latches: presence bool per slot, plus 4 bytes when armed.
            for channel_arms in &self.pending_seek_arm_usec {
                for arm in channel_arms {
                    snapshot_add_len(&mut len, if arm.is_some() { 5 } else { 1 })?;
                }
            }
            harddrv_section_len(len, journals)
        })()?;
        Ok(rusty_box_core::snap::SectionLength::new(len))
    }

    /// Streams the complete HARDDRV v3 section without staging its fixed buffers or media.
    fn save<W: SnapWrite>(&self, writer: &mut W) -> SnapResult<(), W::Error> {
        writer.write_u32(SNAPSHOT_SECTION_VERSION)?;
        for channel in &self.channels {
            if usize::from(channel.drive_select) >= channel.drives.len() {
                return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                    crate::snapshot::AtaSnapshotFault::LiveDriveSelectionOutRange,
                )));
            }
            writer.write_u16(channel.ioaddr1.get())?;
            writer.write_u16(channel.ioaddr2.get())?;
            writer.write_u8(channel.irq)?;
            writer.write_u8(channel.drive_select)?;
            for drive in &channel.drives {
                drive.save(writer)?;
            }
        }
        // Seek-arm latches, [channel][device] — drained right after every I/O
        // dispatch, so a quiesced save normally records None; serialized like
        // pci_ide.pending_timer_arm for the same defensive reason.
        for channel_arms in &self.pending_seek_arm_usec {
            for arm in channel_arms {
                match arm {
                    Some(usec) => {
                        writer.write_bool(true)?;
                        writer.write_u32(*usec)?;
                    }
                    None => writer.write_bool(false)?,
                }
            }
        }
        Ok(())
    }

    /// Restores the HARDDRV v3 section while retaining the live media resources.
    fn restore<R: SnapRead>(&mut self, reader: &mut R) -> SnapResult<(), R::Error> {
        if reader.read_u32()? != SNAPSHOT_SECTION_VERSION {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::UnsupportedATASectionVersion,
            )));
        }
        for channel in &mut self.channels {
            let ioaddr1 = IoPort::new(reader.read_u16()?);
            let ioaddr2 = IoPort::new(reader.read_u16()?);
            let irq = reader.read_u8()?;
            let drive_select = reader.read_u8()?;
            if ioaddr1 != channel.ioaddr1 || ioaddr2 != channel.ioaddr2 || irq != channel.irq {
                return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                    crate::snapshot::AtaSnapshotFault::ChannelConfigurationDoesNotMatch,
                )));
            }
            if usize::from(drive_select) >= channel.drives.len() {
                return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                    crate::snapshot::AtaSnapshotFault::DriveSelectionOutRange,
                )));
            }
            for drive in &mut channel.drives {
                drive.restore(reader)?;
            }
            channel.drive_select = drive_select;
        }
        for channel_arms in &mut self.pending_seek_arm_usec {
            for arm in channel_arms.iter_mut() {
                *arm = if reader.read_bool()? {
                    Some(reader.read_u32()?)
                } else {
                    None
                };
            }
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use std::fs::{self, File};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::snapshot::{SnapError, SnapshotReader, SnapshotSection};

    #[cfg(feature = "alloc")]
    #[test]
    fn ata_flush_failure_reports_a_typed_error_and_aborts() {
        use rusty_box_bximage::disk::{GuestCapacity, StorageStatus, WriteDisk};

        use crate::emulator::{AtaSlot, DiskGeometry, EncodedChs};

        struct DiskWithFailedFlush;

        impl ReadDisk for DiskWithFailedFlush {
            type Error = AttachmentError;

            fn capacity(&self) -> GuestCapacity {
                GuestCapacity::from_bytes(512).unwrap()
            }

            fn read(&mut self, _: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
                out.fill(0);
                Ok(())
            }
        }

        impl WriteDisk for DiskWithFailedFlush {
            fn write(&mut self, _: GuestOffset, _: &[u8]) -> Result<(), Self::Error> {
                Ok(())
            }

            fn flush(&mut self) -> Result<(), Self::Error> {
                Err(AttachmentError::DeviceFlush {
                    status: StorageStatus::from_code(5),
                })
            }
        }

        let geometry = DiskGeometry::decode(EncodedChs {
            cylinders: 1,
            heads: 1,
            sectors_per_track: 1,
        })
        .unwrap();
        let slot = AtaSlot::PRIMARY_MASTER;
        let mut controller = BxHardDriveC::new();
        controller.attach_disk_image(
            slot,
            Attachment::own_writable(DiskWithFailedFlush),
            geometry,
        );
        let mut irq = crate::iodev::irq::IrqFabric::new();
        let mut pci_ide = crate::iodev::pci_ide::BxPciIde::new();
        for flush in [0xE7, 0xEA] {
            controller.execute_command(0, flush, &mut irq, &mut pci_ide);
            let drive = &controller.channels[0].drives[0];
            assert!(drive.controller.status.contains(AtaStatus::ERR));
            assert!(drive.controller.error.contains(AtaError::ABRT));
            assert!(matches!(
                controller.take_disk_error(slot),
                Some(AtaTransferFault::Image(AttachmentError::DeviceFlush { status }))
                    if status == StorageStatus::from_code(5)
            ));
        }
    }

    #[cfg(feature = "qemu-interop")]
    #[test]
    fn qemu_disk_uses_guest_capacity_for_pio_and_dma() {
        use std::process::Command;

        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("ata.qcow2");
        let qemu_img = std::env::var_os("QEMU_IMG").unwrap_or_else(|| "qemu-img".into());
        let qemu_io = std::env::var_os("QEMU_IO").unwrap_or_else(|| "qemu-io".into());
        let create = Command::new(&qemu_img)
            .args(["create", "-f", "qcow2"])
            .arg(&image)
            .arg("8M")
            .output()
            .unwrap();
        assert!(create.status.success(), "{:?}", create);
        let write = Command::new(&qemu_io)
            .args(["-f", "qcow2", "-c", "write -P 90 8388096 512"])
            .arg(&image)
            .output()
            .unwrap();
        assert!(write.status.success(), "{:?}", write);

        let mut controller = BxHardDriveC::new();
        let mut irq = crate::iodev::irq::IrqFabric::new();
        let mut pci_ide = crate::iodev::pci_ide::BxPciIde::new();
        controller
            .attach_disk(0, 0, image.to_str().unwrap(), 17, 16, 63)
            .unwrap();
        let drive = &mut controller.channels[0].drives[0];
        drive.fill_identify_buffer(true);
        assert_eq!(
            &drive.controller.buffer[200..208],
            &16_384_u64.to_le_bytes()
        );
        for (port, value) in [
            (0x1F2, 1),
            (0x1F3, 0xFF),
            (0x1F4, 0x3F),
            (0x1F5, 0),
            (0x1F6, 0xE0),
            (0x1F7, u32::from(ATA_CMD_READ_SECTORS)),
        ] {
            controller.write(IoPort::new(port), value, 1, &mut irq, &mut pci_ide);
        }
        let _seek = controller.take_pending_seek_arm(0, 0);
        controller.seek_timer(0, &mut irq, &mut pci_ide);

        for _ in 0..256 {
            assert_eq!(
                controller.read(IoPort::new(0x1F0), 2, &mut irq, &mut pci_ide),
                0x5A5A
            );
        }

        let drive = &mut controller.channels[0].drives[0];
        drive.controller.lba_mode = true;
        drive.controller.cylinder_no = 0x3F;
        drive.controller.sector_no = 0xFF;
        drive.controller.num_sectors = 1;
        drive.controller.current_command = 0xCA;
        assert!(controller.bmdma_write_sector(0, &[0x79; 512], &mut irq, &mut pci_ide));
        controller.execute_command(0, 0xE7, &mut irq, &mut pci_ide);
        assert!(
            !controller.channels[0].drives[0]
                .controller
                .status
                .contains(AtaStatus::ERR)
        );
        drop(controller);

        let read = Command::new(qemu_io)
            .args(["-f", "qcow2", "-c", "read -P 121 8388096 512"])
            .arg(&image)
            .output()
            .unwrap();
        assert!(read.status.success(), "{:?}", read);
        let check = Command::new(qemu_img)
            .arg("check")
            .arg(&image)
            .output()
            .unwrap();
        assert!(check.status.success(), "{:?}", check);
    }

    fn unique_temp_path(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock should be after Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("{name}-{}-{nanos}.img", std::process::id()))
    }

    #[cfg(windows)]
    fn make_sparse(file: &File) {
        use std::ffi::c_void;
        use std::os::windows::io::AsRawHandle;

        const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn DeviceIoControl(
                hDevice: *mut c_void,
                dwIoControlCode: u32,
                lpInBuffer: *mut c_void,
                nInBufferSize: u32,
                lpOutBuffer: *mut c_void,
                nOutBufferSize: u32,
                lpBytesReturned: *mut u32,
                lpOverlapped: *mut c_void,
            ) -> i32;
        }

        let mut bytes_returned = 0;
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_SET_SPARSE,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                0,
                &mut bytes_returned,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(
            ok,
            0,
            "FSCTL_SET_SPARSE failed: {}",
            std::io::Error::last_os_error()
        );
    }

    #[cfg(not(windows))]
    fn make_sparse(_: &File) {}

    #[test]
    fn test_geometry_conversion() {
        let geom = DriveGeometry::from_chs(306, 4, 17);

        // CHS to LBA
        let lba = geom.chs_to_lba(0, 0, 1);
        assert_eq!(lba, 0);

        let lba = geom.chs_to_lba(0, 0, 17);
        assert_eq!(lba, 16);

        let lba = geom.chs_to_lba(0, 1, 1);
        assert_eq!(lba, 17);

        // LBA to CHS
        let (c, h, s) = geom.lba_to_chs(0);
        assert_eq!((c, h, s), (0, 0, 1));
    }

    // Bochs harddrv.cc computes CHS→LBA in Bit32u with silent wraparound:
    // sector_no == 0 wraps `sector - 1` to ~0xFFFFFFFF, a value the caller's
    // bounds check rejects (command aborted). rusty must reproduce that wrap
    // rather than panic in debug or yield a value that passes the bounds check.
    #[test]
    fn chs_to_lba_wraps_on_zero_sector_like_bochs() {
        let geom = DriveGeometry::from_chs(1024, 16, 63);

        // Normal addressing is unaffected.
        assert_eq!(geom.chs_to_lba(0, 0, 1), 0);
        assert_eq!(geom.chs_to_lba(1, 0, 1), 16 * 63);

        // CHS 0/0/0: 0 + 0 + (0 - 1) wraps to 0xFFFFFFFF (Bit32u), which as i64
        // exceeds any total_sectors -> calculate_logical_address returns None.
        assert_eq!(geom.chs_to_lba(0, 0, 0), u32::MAX);

        // Non-zero cylinder with sector 0: base + 0xFFFFFFFF wraps to base - 1
        // (would overflow-panic in a debug build without wrapping arithmetic).
        assert_eq!(geom.chs_to_lba(1, 0, 0), 16u32 * 63 - 1);
    }

    #[test]
    fn attach_image_preserves_large_raw_sector_count() {
        let path = unique_temp_path("rusty-box-large-raw");
        let file = File::create(&path).unwrap();
        make_sparse(&file);
        file.set_len(5_u64 * 1024 * 1024 * 1024).unwrap();

        let mut drive = AtaDrive::create_disk(DriveGeometry::from_chs(10, 16, 63));
        let path_str = path.to_str().unwrap();
        drive.attach_image(path_str).unwrap();

        assert_eq!(drive.geometry.total_sectors, 10_485_760);
        drop(drive);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn lba48_file_io_uses_high_order_address_bytes() {
        const HIGH_LBA: u64 = 0x0100_0000;
        const HIGH_OFFSET: u64 = HIGH_LBA * SECTOR_SIZE as u64;

        let path = unique_temp_path("rusty-box-lba48-raw");
        let mut file = File::create(&path).unwrap();
        make_sparse(&file);
        file.set_len(HIGH_OFFSET + SECTOR_SIZE as u64).unwrap();
        file.seek(SeekFrom::Start(HIGH_OFFSET)).unwrap();
        file.write_all(&[0xA5; SECTOR_SIZE]).unwrap();
        drop(file);

        let mut drive = AtaDrive::create_disk(DriveGeometry::from_chs(10, 16, 63));
        drive.attach_image(path.to_str().unwrap()).unwrap();
        drive.controller.lba_mode = true;
        drive.controller.lba48 = true;
        drive.controller.hob.sector = 1;
        drive.controller.cylinder_no = 0;
        drive.controller.sector_no = 0;
        drive.controller.buffer_size = SECTOR_SIZE;
        drive.controller.num_sectors = 1;

        assert!(drive.ide_read_sector().is_ok());
        assert_eq!(
            &drive.controller.buffer[..SECTOR_SIZE],
            &[0xA5; SECTOR_SIZE]
        );

        drive.controller.hob.sector = 1;
        drive.controller.cylinder_no = 0;
        drive.controller.sector_no = 0;
        drive.controller.buffer_size = SECTOR_SIZE;
        drive.controller.num_sectors = 1;
        drive.controller.buffer[..SECTOR_SIZE].fill(0x5A);

        assert!(drive.ide_write_sector().is_ok());
        drop(drive);

        let mut file = File::open(&path).unwrap();
        file.seek(SeekFrom::Start(HIGH_OFFSET)).unwrap();
        let mut sector = [0u8; SECTOR_SIZE];
        file.read_exact(&mut sector).unwrap();
        assert_eq!(sector, [0x5A; SECTOR_SIZE]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_controller_creation() {
        // BxHardDriveC has 4 x 131KB buffers — too large for test stack.
        let layout = alloc::alloc::Layout::new::<BxHardDriveC>();
        let hd = unsafe {
            let ptr = alloc::alloc::alloc_zeroed(layout) as *mut BxHardDriveC;
            assert!(!ptr.is_null());
            // Write channel addresses (everything else is zeroed/default).
            core::ptr::addr_of_mut!((*ptr).channels[0]).write(AtaChannel::new(
                ATA_PRIMARY_DATA_PORT,
                IoPort::new(0x3F0),
                14,
            ));
            core::ptr::addr_of_mut!((*ptr).channels[1]).write(AtaChannel::new(
                ATA_SECONDARY_DATA_PORT,
                IoPort::new(0x370),
                15,
            ));
            alloc::boxed::Box::from_raw(ptr)
        };
        assert_eq!(hd.channels[0].ioaddr1, IoPort::new(0x1F0));
        assert_eq!(hd.channels[1].ioaddr1, IoPort::new(0x170));
    }

    #[test]
    fn test_lba48_transform() {
        let mut drive = AtaDrive::create_disk(DriveGeometry::from_chs(306, 4, 17));

        // 28-bit mode: sector_count = 5 → num_sectors = 5
        drive.controller.sector_count = 5;
        drive.lba48_transform(false);
        assert_eq!(drive.controller.num_sectors, 5);
        assert!(!drive.controller.lba48);

        // 28-bit mode: sector_count = 0 → num_sectors = 256
        drive.controller.sector_count = 0;
        drive.lba48_transform(false);
        assert_eq!(drive.controller.num_sectors, 256);

        // 48-bit mode: sector_count = 5, hob.nsector = 0 → num_sectors = 5
        drive.controller.sector_count = 5;
        drive.controller.hob.nsector = 0;
        drive.lba48_transform(true);
        assert_eq!(drive.controller.num_sectors, 5);
        assert!(drive.controller.lba48);

        // 48-bit mode: sector_count = 0, hob.nsector = 1 → num_sectors = 256
        drive.controller.sector_count = 0;
        drive.controller.hob.nsector = 1;
        drive.lba48_transform(true);
        assert_eq!(drive.controller.num_sectors, 256);

        // 48-bit mode: both zero → num_sectors = 65536
        drive.controller.sector_count = 0;
        drive.controller.hob.nsector = 0;
        drive.lba48_transform(true);
        assert_eq!(drive.controller.num_sectors, 65536);
    }

    #[test]
    fn identify_caps_cylinders_for_large_disk() {
        // 32 GiB flat disk → 66576 cylinders (16h/63s/512b), beyond the 16-bit ATA
        // cylinder register. Bochs harddrv.cc identify_drive clamps IDENTIFY words 1 and
        // 54 to 16383 while still reporting the full LBA sector count.
        let cylinders = 66_576u32;
        let total = cylinders as u64 * 16 * 63;
        let mut drive = AtaDrive::create_disk(DriveGeometry::from_chs(cylinders, 16, 63));
        assert_eq!(drive.geometry.total_sectors, total);

        drive.fill_identify_buffer(false);
        let buf = &drive.controller.buffer;

        // Word 1 (number of cylinders) and word 54 (current-CHS cylinders): clamped.
        assert_eq!(u16::from_le_bytes([buf[2], buf[3]]), 16_383);
        assert_eq!(u16::from_le_bytes([buf[108], buf[109]]), 16_383);

        // Words 60-61 (total addressable LBA sectors): NOT clamped.
        let lba = u32::from_le_bytes([buf[120], buf[121], buf[122], buf[123]]);
        assert_eq!(u64::from(lba), total);
    }

    #[test]
    fn test_increment_address_lba() {
        let mut drive = AtaDrive::create_disk(DriveGeometry::from_chs(306, 4, 17));
        drive.controller.lba_mode = true;
        drive.controller.sector_no = 0;
        drive.controller.cylinder_no = 0;
        drive.controller.head_no = 0;
        drive.controller.sector_count = 3;
        drive.controller.num_sectors = 3;

        // First increment: LBA 0 → 1
        drive.increment_address();
        assert_eq!(drive.controller.sector_no, 1);
        assert_eq!(drive.controller.num_sectors, 2);
        assert_eq!(drive.controller.sector_count, 2);

        // Second increment: LBA 1 → 2
        drive.increment_address();
        assert_eq!(drive.controller.sector_no, 2);
        assert_eq!(drive.controller.num_sectors, 1);
    }

    #[test]
    fn test_increment_address_chs() {
        let mut drive = AtaDrive::create_disk(DriveGeometry::from_chs(306, 4, 17));
        drive.controller.lba_mode = false;
        drive.controller.sector_no = 17; // Last sector in track
        drive.controller.cylinder_no = 0;
        drive.controller.head_no = 0;
        drive.controller.sector_count = 2;
        drive.controller.num_sectors = 2;

        // Should wrap to next head
        drive.increment_address();
        assert_eq!(drive.controller.sector_no, 1);
        assert_eq!(drive.controller.head_no, 1);
        assert_eq!(drive.controller.cylinder_no, 0);
        assert_eq!(drive.controller.num_sectors, 1);
    }

    #[test]
    fn chs_cylinder_register_wraps_at_u16_max() {
        let mut drive = AtaDrive::create_disk(DriveGeometry::from_chs(65_536, 1, 1));
        drive.controller.lba_mode = false;
        drive.controller.sector_no = 1;
        drive.controller.head_no = 0;
        drive.controller.cylinder_no = u16::MAX;

        drive.increment_address();

        assert_eq!(drive.controller.sector_no, 1);
        assert_eq!(drive.controller.head_no, 0);
        assert_eq!(drive.controller.cylinder_no, 0);
    }

    #[test]
    fn atapi_read_arms_the_bochs_distance_proportional_seek_delay() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let mut hd = BxHardDriveC::new();
                let mut irq = crate::iodev::irq::IrqFabric::new();
                let mut pci_ide = crate::iodev::pci_ide::BxPciIde::new();

                // 4-sector disc: max_lba = 3, media init parks curr_lba at 3
                // (Bochs harddrv.cc: curr_lba = capacity - 1).
                let iso = vec![0u8; CDROM_SECTOR_SIZE * 4];
                hd.attach_cdrom_data(0, 0, iso);
                assert_eq!(hd.channels[0].drives[0].cdrom.curr_lba, 3);

                // PACKET + READ(10) at LBA 0, 1 block.
                hd.write(
                    IoPort::new(0x1F7),
                    ATA_CMD_PACKET as u32,
                    1,
                    &mut irq,
                    &mut pci_ide,
                );
                let packet = [0x28u8, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0];
                for word in packet.chunks_exact(2) {
                    let value = u16::from_le_bytes([word[0], word[1]]) as u32;
                    hd.write(IoPort::new(0x1F0), value, 2, &mut irq, &mut pci_ide);
                }

                // Bochs harddrv.cc start_seek: fSeekTime =
                //   80000.0 * abs((int)(0 - 3 + 1)) / (3 + 1) = 40000 usec.
                assert_eq!(hd.take_pending_seek_arm(0, 0), Some(40_000));
                // No DRQ until the seek deadline (Bochs seek_timer →
                // ready_to_send_atapi).
                let drive = &hd.channels[0].drives[0];
                assert!(!drive.controller.status.contains(AtaStatus::DRQ));
                assert!(!drive.controller.interrupt_pending);

                hd.seek_timer(0b00, &mut irq, &mut pci_ide);
                let drive = &hd.channels[0].drives[0];
                assert!(drive.controller.status.contains(AtaStatus::DRQ));
                assert!(drive.controller.interrupt_pending);

                // Drain the transferred block so completion commits curr_lba.
                for _ in 0..CDROM_SECTOR_SIZE / 2 {
                    hd.read(IoPort::new(0x1F0), 2, &mut irq, &mut pci_ide);
                }
                assert_eq!(hd.channels[0].drives[0].cdrom.curr_lba, 1);

                // Second read from LBA 1: distance |1 - 1 + 1| = 1 → 20000 usec.
                hd.write(
                    IoPort::new(0x1F7),
                    ATA_CMD_PACKET as u32,
                    1,
                    &mut irq,
                    &mut pci_ide,
                );
                let packet = [0x28u8, 0, 0, 0, 0, 1, 0, 0, 1, 0, 0, 0];
                for word in packet.chunks_exact(2) {
                    let value = u16::from_le_bytes([word[0], word[1]]) as u32;
                    hd.write(IoPort::new(0x1F0), value, 2, &mut irq, &mut pci_ide);
                }
                assert_eq!(hd.take_pending_seek_arm(0, 0), Some(20_000));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn ata_pio_read_arms_the_hd_seek_base_and_clears_the_arm_on_failure() {
        let mut hd = BxHardDriveC::new();
        let mut irq = crate::iodev::irq::IrqFabric::new();
        let mut pci_ide = crate::iodev::pci_ide::BxPciIde::new();
        // 2-sector disk. Media init: curr_lsector = sector count = 2
        // (Bochs harddrv.cc: hd_size / sect_size).
        hd.attach_disk_data(0, 0, vec![0x5Au8; SECTOR_SIZE * 2], 1, 1, 2);
        assert_eq!(hd.channels[0].drives[0].curr_lsector, 2);

        for (port, value) in [
            (0x1F2u16, 1u32),
            (0x1F3, 0),
            (0x1F4, 0),
            (0x1F5, 0),
            (0x1F6, 0xE0),
            (0x1F7, u32::from(ATA_CMD_READ_SECTORS)),
        ] {
            hd.write(IoPort::new(port), value, 1, &mut irq, &mut pci_ide);
        }
        // Bochs harddrv.cc start_seek HD branch: fSeekTime =
        //   5000.0 * abs((int)(0 - 2 + 1)) / ((2 - 1) + 1) = 2500 usec.
        assert_eq!(hd.take_pending_seek_arm(0, 0), Some(2_500));
        // Busy/seeking, no DRQ until the deadline.
        let drive = &hd.channels[0].drives[0];
        assert!(drive.controller.status.contains(AtaStatus::BSY));
        assert!(!drive.controller.status.contains(AtaStatus::DRQ));

        hd.seek_timer(0b00, &mut irq, &mut pci_ide);
        let drive = &hd.channels[0].drives[0];
        assert!(!drive.controller.status.contains(AtaStatus::BSY));
        assert!(drive.controller.status.contains(AtaStatus::DRQ));
        assert!(drive.controller.interrupt_pending);

        // Failure path: make the LBA pass validation but the backing read
        // fail (geometry claims more sectors than the data holds). Bochs
        // harddrv.cc deactivates the seek timer and aborts the command.
        let drive = &mut hd.channels[0].drives[0];
        drive.controller.interrupt_pending = false;
        drive.geometry.total_sectors = 4;
        for (port, value) in [
            (0x1F2u16, 1u32),
            (0x1F3, 3), // LBA 3: valid per (forged) geometry, absent in data
            (0x1F4, 0),
            (0x1F5, 0),
            (0x1F6, 0xE0),
            (0x1F7, u32::from(ATA_CMD_READ_SECTORS)),
        ] {
            hd.write(IoPort::new(port), value, 1, &mut irq, &mut pci_ide);
        }
        assert_eq!(
            hd.take_pending_seek_arm(0, 0),
            None,
            "failed read must clear the arm"
        );
        let drive = &hd.channels[0].drives[0];
        assert!(drive.controller.status.contains(AtaStatus::ERR));
        assert!(drive.controller.error.contains(AtaError::ABRT));
    }

    // Bochs harddrv.cc case 0x42 (READ SUB-CHANNEL) delegates to
    // cdrom_base_c::read_sub_channel (cdrom.cc), which synthesizes a response
    // from constants: a 4-byte header alone when SubQ is clear, a 16-byte
    // format-1 / 24-byte format-2/3 block when set, and 0 (-> ILLEGAL_REQUEST)
    // for any other format. Audio commands always fail with the same sense.
    #[test]
    fn atapi_read_sub_channel_matches_bochs_cdrom_base() {
        let mut hd = BxHardDriveC::new();
        let mut irq = crate::iodev::irq::IrqFabric::new();
        let mut pci_ide = crate::iodev::pci_ide::BxPciIde::new();

        hd.channels[0].drives[0] = AtaDrive::create_cdrom();
        hd.channels[0].drives[0].attach_cdrom_data(vec![0u8; CDROM_SECTOR_SIZE * 4]);
        hd.channels[0].drive_select = 0;

        // Helper: load a 12-byte CDB and dispatch it.
        let run = |hd: &mut BxHardDriveC,
                   irq: &mut crate::iodev::irq::IrqFabric,
                   pci_ide: &mut crate::iodev::pci_ide::BxPciIde,
                   cdb: [u8; 12]| {
            let drive = hd.channels[0].selected_drive_mut();
            drive.controller.buffer[..12].copy_from_slice(&cdb);
            hd.handle_atapi_command(0, irq, pci_ide);
        };

        // SubQ clear -> header only (4 bytes), buf[3] = 4.
        let mut cdb = [0u8; 12];
        cdb[0] = 0x42;
        cdb[8] = 24; // allocation length
        run(&mut hd, &mut irq, &mut pci_ide, cdb);
        let drive = hd.channels[0].selected_drive();
        assert_eq!(drive.controller.buffer[3], 4, "header length byte");

        // SubQ set, format 1, LBA form -> 16 bytes, format code 1, track 1.
        let mut cdb = [0u8; 12];
        cdb[0] = 0x42;
        cdb[2] = 0x40; // SubQ
        cdb[3] = 0x01; // data format 1
        cdb[8] = 24;
        run(&mut hd, &mut irq, &mut pci_ide, cdb);
        let drive = hd.channels[0].selected_drive();
        assert_eq!(drive.controller.buffer[3], 12, "format 1 data length");
        assert_eq!(drive.controller.buffer[4], 1, "format code");
        assert_eq!(drive.controller.buffer[6], 1, "track number");
        assert_eq!(drive.controller.buffer[11], 1, "LBA-form absolute address");

        // SubQ set, format 1, MSF form -> the 2-second lead-in (150 frames).
        let mut cdb = [0u8; 12];
        cdb[0] = 0x42;
        cdb[1] = 0x02; // MSF
        cdb[2] = 0x40; // SubQ
        cdb[3] = 0x01;
        cdb[8] = 24;
        run(&mut hd, &mut irq, &mut pci_ide, cdb);
        let drive = hd.channels[0].selected_drive();
        assert_eq!(drive.controller.buffer[9], 0, "M field");
        assert_eq!(drive.controller.buffer[10], 2, "S field = 150/75 frames");
        assert_eq!(drive.controller.buffer[11], 0, "F field");

        // An unsupported format aborts (Bochs: ret_len == 0).
        let mut cdb = [0u8; 12];
        cdb[0] = 0x42;
        cdb[2] = 0x40; // SubQ
        cdb[3] = 0x07; // invalid data format
        cdb[8] = 24;
        run(&mut hd, &mut irq, &mut pci_ide, cdb);
        let drive = hd.channels[0].selected_drive();
        assert!(
            drive.controller.status.contains(AtaStatus::ERR),
            "invalid sub-channel format must abort"
        );

        // Audio playback: cdrom_base_c implements none, so Bochs reports
        // ILLEGAL_REQUEST / invalid field — not illegal opcode.
        for command in [0x45u8, 0xA5, 0x47, 0x4B, 0x4E] {
            let mut cdb = [0u8; 12];
            cdb[0] = command;
            run(&mut hd, &mut irq, &mut pci_ide, cdb);
            let drive = hd.channels[0].selected_drive();
            assert!(
                drive.controller.status.contains(AtaStatus::ERR),
                "audio command {command:#04x} must fail"
            );
            assert_eq!(
                drive.sense.asc,
                Asc::InvFieldInCmdPacket as u8,
                "audio command {command:#04x} sense must be invalid-field"
            );
        }
    }

    fn absent_selected_drive_reads_and_calibrate_match_bochs() {
        let mut hd = BxHardDriveC::new();
        let mut irq = crate::iodev::irq::IrqFabric::new();
        let mut pci_ide = crate::iodev::pci_ide::BxPciIde::new();

        // Channel 0: master (device 0) absent, slave (device 1) present.
        hd.attach_disk_data(0, 1, vec![0x5Au8; SECTOR_SIZE * 2], 1, 1, 2);
        assert_eq!(hd.channels[0].drives[0].device_type, DeviceType::None);
        assert_eq!(hd.channels[0].drive_select, 0, "master selected by default");

        // Bochs harddrv.cc BX_ANY_IS_PRESENT: with a drive present on the
        // channel, the taskfile registers return the selected (absent)
        // controller's value — not 0xFF (OSes probe the slave this way).
        hd.channels[0].drives[0].controller.sector_count = 0x5A;
        assert_eq!(
            hd.read(IoPort::new(0x1F2), 1, &mut irq, &mut pci_ide),
            0x5A,
            "absent master + present slave returns the register, not 0xFF"
        );
        // Status and alternate status still read 0 for an absent selection.
        assert_eq!(hd.read(IoPort::new(0x1F7), 1, &mut irq, &mut pci_ide), 0);
        assert_eq!(
            hd.read(ATA_PRIMARY_CONTROL_PORT, 1, &mut irq, &mut pci_ide),
            0
        );

        // CALIBRATE (0x10) to the absent selected master: Bochs reports track-0-
        // not-found (error 0x02, DRDY|ERR) and raises the IRQ — not a silent drop.
        hd.channels[0].drives[0].controller.interrupt_pending = false;
        hd.write(IoPort::new(0x1F7), 0x10, 1, &mut irq, &mut pci_ide);
        let drive = &hd.channels[0].drives[0];
        assert_eq!(drive.controller.error.bits(), 0x02, "track 0 not found");
        assert!(
            drive
                .controller
                .status
                .contains(AtaStatus::DRDY | AtaStatus::ERR)
        );
        assert!(
            drive.controller.interrupt_pending,
            "CALIBRATE to an absent drive raises the completion IRQ"
        );
    }

    #[test]
    fn atapi_read_cd_raw_sector_returns_bochs_header_and_payload() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let mut hd = BxHardDriveC::new();
                let mut irq = crate::iodev::irq::IrqFabric::new();
                let mut pci_ide = crate::iodev::pci_ide::BxPciIde::new();

                let mut iso = vec![0u8; CDROM_SECTOR_SIZE * 2];
                for (i, byte) in iso[..CDROM_SECTOR_SIZE].iter_mut().enumerate() {
                    *byte = (i & 0xFF) as u8;
                }
                hd.attach_cdrom_data(1, 0, iso);

                hd.write(
                    IoPort::new(0x177),
                    ATA_CMD_PACKET as u32,
                    1,
                    &mut irq,
                    &mut pci_ide,
                );
                let packet = [0xBE, 0, 0, 0, 0, 0, 0, 0, 1, 0xF8, 0, 0];
                for word in packet.chunks_exact(2) {
                    let value = u16::from_le_bytes([word[0], word[1]]) as u32;
                    hd.write(IoPort::new(0x170), value, 2, &mut irq, &mut pci_ide);
                }

                // Bochs harddrv.cc READ CD: start_seek latched a seek-timer
                // arm; the deadline (seek_timer) calls ready_to_send_atapi.
                assert!(hd.take_pending_seek_arm(1, 0).is_some());
                hd.seek_timer(0b10, &mut irq, &mut pci_ide);

                let mut out = [0u8; 32];
                for word_index in 0..16 {
                    let value = hd.read(IoPort::new(0x170), 2, &mut irq, &mut pci_ide);
                    out[word_index * 2] = value as u8;
                    out[word_index * 2 + 1] = (value >> 8) as u8;
                }

                assert_eq!(out[0], 0x00);
                assert_eq!(&out[1..11], &[0xFF; 10]);
                assert_eq!(out[11], 0x00);
                assert_eq!(&out[12..16], &[0x00, 0x02, 0x00, 0x01]);
                assert_eq!(
                    &out[16..32],
                    &[
                        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B,
                        0x0C, 0x0D, 0x0E, 0x0F,
                    ]
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn ata_snapshot_resumes_mid_pio_transfer_with_owned_media() {
        let mut hd = BxHardDriveC::new();
        let mut irq = crate::iodev::irq::IrqFabric::new();
        let mut pci_ide = crate::iodev::pci_ide::BxPciIde::new();
        let mut media = vec![0u8; SECTOR_SIZE * 2];
        media[..SECTOR_SIZE].fill(0x31);
        media[SECTOR_SIZE..].fill(0xA7);
        hd.attach_disk_data(0, 0, media, 1, 1, 2);

        for (port, value) in [
            (0x1F2, 2),
            (0x1F3, 0),
            (0x1F4, 0),
            (0x1F5, 0),
            (0x1F6, 0xE0),
            (0x1F7, ATA_CMD_READ_SECTORS),
        ] {
            hd.write(IoPort::new(port), value as u32, 1, &mut irq, &mut pci_ide);
        }
        // Bochs harddrv.cc: the read command arms the seek timer; DRQ (and
        // the buffered data) is presented by seek_timer at the deadline.
        assert!(hd.take_pending_seek_arm(0, 0).is_some());
        hd.seek_timer(0b00, &mut irq, &mut pci_ide);
        assert_eq!(
            hd.read(IoPort::new(0x1F0), 2, &mut irq, &mut pci_ide),
            0x3131
        );

        let saved_len = hd.snapshot_len().unwrap().bytes();
        let mut saved = Vec::with_capacity(saved_len as usize);
        hd.save(&mut saved).unwrap();
        assert_eq!(saved.len() as u64, saved_len);

        let drive = &mut hd.channels[0].drives[0];
        drive.controller.status = AtaStatus::DRDY;
        drive.controller.current_command = 0;
        drive.controller.buffer_index = 0;
        drive.controller.buffer[..SECTOR_SIZE].fill(0);
        drive.disk_data.as_mut().unwrap().fill(0xFF);

        let mut reader = SnapshotReader::new(saved.as_slice(), saved.len() as u64).unwrap();
        hd.restore(&mut reader).unwrap();
        reader.finish_exact().unwrap();

        let drive = &hd.channels[0].drives[0];
        assert_eq!(drive.controller.current_command, ATA_CMD_READ_SECTORS);
        assert!(drive.controller.status.contains(AtaStatus::DRQ));
        assert_eq!(drive.controller.buffer_index, 2);
        assert_eq!(drive.controller.num_sectors, 1);
        assert_eq!(&drive.controller.buffer[..2], &[0x31, 0x31]);
        assert_eq!(drive.disk_data.as_deref().unwrap()[SECTOR_SIZE], 0xA7);

        for _ in 0..255 {
            assert_eq!(
                hd.read(IoPort::new(0x1F0), 2, &mut irq, &mut pci_ide),
                0x3131
            );
        }
        let drive = &hd.channels[0].drives[0];
        assert_eq!(drive.controller.current_command, ATA_CMD_READ_SECTORS);
        assert!(drive.controller.status.contains(AtaStatus::DRQ));
        assert_eq!(drive.controller.buffer_index, 0);
        assert_eq!(drive.controller.num_sectors, 0);
        assert_eq!(
            hd.read(IoPort::new(0x1F0), 2, &mut irq, &mut pci_ide),
            0xA7A7
        );
    }

    #[test]
    fn ata_snapshot_rejects_different_static_media() {
        static SOURCE_MEDIA: [u8; SECTOR_SIZE] = [0x11; SECTOR_SIZE];
        static DIFFERENT_MEDIA: [u8; SECTOR_SIZE] = [0x22; SECTOR_SIZE];

        let mut source = BxHardDriveC::new();
        source.attach_disk_data_ref(0, 0, &SOURCE_MEDIA, 1, 1, 1);
        let mut saved = Vec::new();
        source.save(&mut saved).unwrap();

        let mut target = BxHardDriveC::new();
        target.attach_disk_data_ref(0, 0, &DIFFERENT_MEDIA, 1, 1, 1);
        let mut reader = SnapshotReader::new(saved.as_slice(), saved.len() as u64).unwrap();
        let error = target.restore(&mut reader).unwrap_err();
        assert!(
            matches!(error, SnapError::Rejected(_)),
            "a rejected device state names what was wrong: {error:?}"
        );
    }

    /// A disk image on the host, and the bytes it was made with.
    struct TestImage {
        path: PathBuf,
        bytes: Vec<u8>,
    }

    /// An image of `sectors` sectors, sector `n` filled with byte `n`.
    fn image_of(name: &str, sectors: u8) -> TestImage {
        let path = unique_temp_path(name);
        let mut bytes = Vec::new();
        for sector in 0..sectors {
            bytes.extend_from_slice(&[sector; SECTOR_SIZE]);
        }
        fs::write(&path, &bytes).unwrap();
        TestImage { path, bytes }
    }

    /// Points the drive's task file at `lba` for a one-sector LBA28 transfer:
    /// the registers `current_lba` composes the address from.
    fn address_lba28(drive: &mut AtaDrive, lba: u32) {
        drive.controller.lba_mode = true;
        drive.controller.lba48 = false;
        drive.controller.sector_no = lba as u8;
        drive.controller.cylinder_no = (lba >> 8) as u16;
        drive.controller.head_no = ((lba >> 24) & 0xF) as u8;
        drive.controller.buffer_size = SECTOR_SIZE;
        drive.controller.num_sectors = 1;
    }

    /// Every file beside `image` whose name is the image's name and a dot:
    /// where a journal named after it would be.
    fn beside(image: &Path) -> Vec<PathBuf> {
        let prefix = format!("{}.", image.file_name().unwrap().to_string_lossy());
        let mut found = Vec::new();
        for entry in fs::read_dir(image.parent().unwrap()).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                found.push(entry.path());
            }
        }
        found
    }

    #[test]
    fn a_volatile_drive_keeps_its_writes_in_the_journal_and_the_image_unchanged() {
        let TestImage { path, bytes } = image_of("rusty-box-volatile", 4);
        let mut hd = BxHardDriveC::new();
        hd.attach_volatile_disk(0, 0, path.to_str().unwrap(), &Journal::BesideImage, 1, 1, 4)
            .unwrap();
        // Unix removes an open file's name at once. Windows does with POSIX
        // delete semantics (NTFS, Windows 10 1903 and later) and otherwise at
        // close, so only the check after the drive closes holds everywhere.
        if cfg!(unix) {
            assert!(
                beside(&path).is_empty(),
                "the journal has no name once it is made"
            );
        }
        let drive = &mut hd.channels[0].drives[0];
        assert_eq!(drive.device_type, DeviceType::Disk);
        assert_eq!(drive.geometry.total_sectors, 4);
        assert_eq!(
            drive.curr_lsector, 4,
            "Bochs parks the heads one past the last LBA"
        );
        address_lba28(drive, 1);
        drive.controller.buffer[..SECTOR_SIZE].fill(0xAA);
        assert!(drive.ide_write_sector().is_ok());
        address_lba28(drive, 1);
        drive.controller.buffer[..SECTOR_SIZE].fill(0);
        assert!(drive.ide_read_sector().is_ok());
        assert_eq!(
            &drive.controller.buffer[..SECTOR_SIZE],
            &[0xAA; SECTOR_SIZE][..],
            "the journal's copy"
        );
        address_lba28(drive, 2);
        assert!(drive.ide_read_sector().is_ok());
        assert_eq!(
            &drive.controller.buffer[..SECTOR_SIZE],
            &[2u8; SECTOR_SIZE][..],
            "the image's copy"
        );
        drop(hd);
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "the image is never written"
        );
        assert!(
            beside(&path).is_empty(),
            "nothing of the journal outlives the drive"
        );
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_volatile_drive_refuses_a_sector_past_the_image() {
        let TestImage { path, .. } = image_of("rusty-box-volatile-end", 2);
        let mut drive = AtaDrive::create_disk(DriveGeometry::from_chs(1, 1, 2));
        drive
            .attach_volatile_image(path.to_str().unwrap(), &Journal::BesideImage)
            .unwrap();
        address_lba28(&mut drive, 2);
        assert!(drive.ide_write_sector().is_err());
        address_lba28(&mut drive, 2);
        assert!(drive.ide_read_sector().is_err());
        drop(drive);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_flat_drive_still_writes_its_image() {
        let TestImage { path, .. } = image_of("rusty-box-flat", 2);
        let mut drive = AtaDrive::create_disk(DriveGeometry::from_chs(1, 1, 2));
        drive.attach_image(path.to_str().unwrap()).unwrap();
        address_lba28(&mut drive, 1);
        drive.controller.buffer[..SECTOR_SIZE].fill(0xAA);
        assert!(drive.ide_write_sector().is_ok());
        drop(drive);
        assert_eq!(fs::read(&path).unwrap()[SECTOR_SIZE], 0xAA);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn replacing_an_attached_qcow2_disk_uses_the_new_image() {
        use rusty_box_bximage::disk::{DiskAccess, GuestCapacity};
        use rusty_box_bximage::files;
        use rusty_box_bximage::qcow2::write::CreateOptions;

        let dir = tempfile::tempdir().unwrap();
        let qcow = dir.path().join("previous.qcow2");
        let raw = dir.path().join("replacement.raw");
        let capacity = GuestCapacity::from_bytes(1024).unwrap();
        files::create(&qcow, CreateOptions::new(capacity)).unwrap();
        fs::write(&raw, [0x62; 1024]).unwrap();
        let mut drive = AtaDrive::create_disk(DriveGeometry::from_chs(1, 1, 2));

        drive.attach_image(qcow.to_str().unwrap()).unwrap();
        drive.attach_image(raw.to_str().unwrap()).unwrap();
        address_lba28(&mut drive, 0);
        drive.ide_read_sector().unwrap();
        assert_eq!(&drive.controller.buffer[..SECTOR_SIZE], &[0x62; 512]);
        assert!(files::open(&qcow, DiskAccess::ReadWrite).is_ok());
    }

    #[test]
    fn a_failed_disk_replacement_keeps_the_current_drive() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("current.raw");
        fs::write(&raw, [0x62; 1024]).unwrap();
        let mut controller = BxHardDriveC::new();
        controller
            .attach_disk(0, 0, raw.to_str().unwrap(), 1, 1, 2)
            .unwrap();

        let missing = dir.path().join("missing.raw");
        assert!(
            controller
                .attach_disk(0, 0, missing.to_str().unwrap(), 1, 1, 2)
                .is_err()
        );
        assert_eq!(first_byte_of(&mut controller, 0), 0x62);
    }

    #[test]
    fn snapshot_written_sector_bound_is_the_section_ceiling_in_records() {
        assert_eq!(MAX_SNAPSHOT_WRITTEN_SECTORS, 8_259_552);
    }

    /// One guest write of `byte` over sector `lba` of the primary master.
    fn write_sector_of(hd: &mut BxHardDriveC, lba: u32, byte: u8) {
        let drive = &mut hd.channels[0].drives[0];
        address_lba28(drive, lba);
        drive.controller.buffer[..SECTOR_SIZE].fill(byte);
        assert!(drive.ide_write_sector().is_ok());
    }

    /// The first byte the guest reads back from sector `lba` of the primary
    /// master.
    fn first_byte_of(hd: &mut BxHardDriveC, lba: u32) -> u8 {
        let drive = &mut hd.channels[0].drives[0];
        address_lba28(drive, lba);
        assert!(drive.ide_read_sector().is_ok());
        drive.controller.buffer[0]
    }

    #[test]
    fn ata_snapshot_carries_a_volatile_journal_and_refills_it() {
        let TestImage { path, .. } = image_of("rusty-box-volatile-snap", 4);
        let mut hd = BxHardDriveC::new();
        hd.attach_volatile_disk(0, 0, path.to_str().unwrap(), &Journal::BesideImage, 1, 1, 4)
            .unwrap();
        write_sector_of(&mut hd, 3, 0xBB);
        write_sector_of(&mut hd, 0, 0xAA);
        let saved_len = hd.snapshot_len().unwrap().bytes();
        let mut saved = Vec::new();
        hd.save(&mut saved).unwrap();
        assert_eq!(saved.len() as u64, saved_len);
        assert_eq!(
            hd.channels[0].drives[0]
                .snapshot_volatile_journal_len()
                .unwrap(),
            2 * 520
        );

        write_sector_of(&mut hd, 1, 0xCC);
        write_sector_of(&mut hd, 0, 0xDD);
        let mut reader = SnapshotReader::new(saved.as_slice(), saved.len() as u64).unwrap();
        hd.restore(&mut reader).unwrap();
        reader.finish_exact().unwrap();
        assert_eq!(first_byte_of(&mut hd, 0), 0xAA, "the saved write is back");
        assert_eq!(
            first_byte_of(&mut hd, 1),
            1,
            "a write after the save is gone: the image's byte again"
        );
        assert_eq!(first_byte_of(&mut hd, 3), 0xBB);
        drop(hd);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn ata_snapshot_refuses_a_volatile_journal_past_the_bound() {
        let TestImage { path, .. } = image_of("rusty-box-volatile-bound", 2);
        let mut drive = AtaDrive::create_disk(DriveGeometry::from_chs(1, 1, 2));
        drive
            .attach_volatile_image(path.to_str().unwrap(), &Journal::BesideImage)
            .unwrap();
        let descriptor = drive.snapshot_media_descriptor().unwrap();
        assert_eq!(descriptor.tag, SNAPSHOT_MEDIA_VOLATILE_DISK_FILE);
        let mut media = Vec::new();
        drive.save_snapshot_media(&mut media, descriptor).unwrap();
        assert_eq!(
            media.len() as u64,
            SNAPSHOT_VOLATILE_MEDIA_FIXED,
            "nothing written: the fixed part alone"
        );
        let count_at = SNAPSHOT_VOLATILE_MEDIA_FIXED as usize - 8;
        media[count_at..].copy_from_slice(&(MAX_SNAPSHOT_WRITTEN_SECTORS + 1).to_le_bytes());
        let mut reader = media.as_slice();
        assert!(matches!(
            drive.restore_snapshot_media(&mut reader),
            Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::VolatileJournalExceedsBound
            )))
        ));
        drop(drive);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn ata_snapshot_rejects_a_volatile_journal_for_a_flat_drive_or_another_image() {
        let TestImage { path, .. } = image_of("rusty-box-volatile-mismatch", 2);
        let TestImage { path: other, .. } = image_of("rusty-box-volatile-other", 2);
        let mut volatile = BxHardDriveC::new();
        volatile
            .attach_volatile_disk(0, 0, path.to_str().unwrap(), &Journal::BesideImage, 1, 1, 2)
            .unwrap();
        let mut saved = Vec::new();
        volatile.save(&mut saved).unwrap();
        drop(volatile);

        let mut flat = BxHardDriveC::new();
        flat.attach_disk(0, 0, path.to_str().unwrap(), 1, 1, 2)
            .unwrap();
        let mut reader = SnapshotReader::new(saved.as_slice(), saved.len() as u64).unwrap();
        assert!(matches!(
            flat.restore(&mut reader),
            Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::MediaBackingDoesNotMatchLiveMedia
            )))
        ));

        // The same size and geometry, so the drive identity passes; a different file.
        let mut elsewhere = BxHardDriveC::new();
        elsewhere
            .attach_volatile_disk(
                0,
                0,
                other.to_str().unwrap(),
                &Journal::BesideImage,
                1,
                1,
                2,
            )
            .unwrap();
        let mut reader = SnapshotReader::new(saved.as_slice(), saved.len() as u64).unwrap();
        assert!(matches!(
            elsewhere.restore(&mut reader),
            Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::FileMediaDoesNotMatchLiveResource
            )))
        ));
        drop(flat);
        drop(elsewhere);
        fs::remove_file(&path).unwrap();
        fs::remove_file(&other).unwrap();
    }

    /// Sets the file at `path` as last modified `seconds` after the epoch.
    fn touch(path: &Path, seconds: u64) {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
    }

    /// Bochs hdimage.cc `coherency_check`: a saved journal goes back over
    /// its image only while the image's modification time is the one it was
    /// saved with.
    #[test]
    fn ata_snapshot_rejects_a_volatile_journal_when_its_image_changed_since() {
        let TestImage { path, .. } = image_of("rusty-box-volatile-mtime", 2);
        let image = path.to_str().unwrap();
        touch(&path, 1_600_000_000);
        let mut saved = Vec::new();
        {
            let mut hd = BxHardDriveC::new();
            hd.attach_volatile_disk(0, 0, image, &Journal::BesideImage, 1, 1, 2)
                .unwrap();
            hd.save(&mut saved).unwrap();
        }
        let mut same = BxHardDriveC::new();
        same.attach_volatile_disk(0, 0, image, &Journal::BesideImage, 1, 1, 2)
            .unwrap();
        let mut reader = SnapshotReader::new(saved.as_slice(), saved.len() as u64).unwrap();
        assert!(
            same.restore(&mut reader).is_ok(),
            "the image as it was saved over"
        );
        drop(same);

        touch(&path, 1_700_000_000);
        let mut changed = BxHardDriveC::new();
        changed
            .attach_volatile_disk(0, 0, image, &Journal::BesideImage, 1, 1, 2)
            .unwrap();
        let mut reader = SnapshotReader::new(saved.as_slice(), saved.len() as u64).unwrap();
        assert!(matches!(
            changed.restore(&mut reader),
            Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::VolatileJournalBelongsImageModifiedSinceItSaved
            )))
        ));
        drop(changed);
        fs::remove_file(&path).unwrap();
    }

    /// Bochs harddrv.cc `ide_write_sector` checks every sector's address
    /// (`calculate_logical_address`) and aborts at the first past the disk.
    #[test]
    fn a_flat_drive_refuses_a_sector_past_the_image() {
        let TestImage { path, bytes } = image_of("rusty-box-flat-end", 2);
        let mut drive = AtaDrive::create_disk(DriveGeometry::from_chs(1, 1, 2));
        drive.attach_image(path.to_str().unwrap()).unwrap();
        address_lba28(&mut drive, 2);
        drive.controller.buffer[..SECTOR_SIZE].fill(0xAA);
        assert!(
            drive.ide_write_sector().is_err(),
            "one sector past the disk"
        );
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "the image neither grows nor changes"
        );

        address_lba28(&mut drive, 1);
        drive.controller.buffer_size = 2 * SECTOR_SIZE;
        drive.controller.num_sectors = 2;
        drive.controller.buffer[..SECTOR_SIZE].fill(0xAA);
        drive.controller.buffer[SECTOR_SIZE..2 * SECTOR_SIZE].fill(0xBB);
        assert!(
            drive.ide_write_sector().is_err(),
            "a batch that runs off the disk"
        );
        drop(drive);
        let after = fs::read(&path).unwrap();
        assert_eq!(after.len(), 2 * SECTOR_SIZE, "the image does not grow");
        assert_eq!(
            after[SECTOR_SIZE], 0xAA,
            "the sector inside the disk is written, as Bochs writes it"
        );
        fs::remove_file(&path).unwrap();
    }

    /// A journal cannot hold more sectors than its image has; a count that
    /// says it does is refused before any record is read.
    #[test]
    fn ata_snapshot_refuses_a_volatile_journal_larger_than_its_image() {
        let TestImage { path, .. } = image_of("rusty-box-volatile-count", 2);
        let mut drive = AtaDrive::create_disk(DriveGeometry::from_chs(1, 1, 2));
        drive
            .attach_volatile_image(path.to_str().unwrap(), &Journal::BesideImage)
            .unwrap();
        let descriptor = drive.snapshot_media_descriptor().unwrap();
        let mut media = Vec::new();
        drive.save_snapshot_media(&mut media, descriptor).unwrap();
        let count_at = SNAPSHOT_VOLATILE_MEDIA_FIXED as usize - 8;
        media[count_at..].copy_from_slice(&3u64.to_le_bytes());
        let mut reader = media.as_slice();
        assert!(matches!(
            drive.restore_snapshot_media(&mut reader),
            Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::VolatileJournalHoldsMoreSectorsImage
            )))
        ));
        drop(drive);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_harddrv_section_too_long_names_the_journals_when_they_are_why() {
        assert_eq!(harddrv_section_len(100, 520).unwrap(), 620);
        assert!(matches!(
            harddrv_section_len(bounds::MAX_SNAPSHOT_SECTION_LEN - 100, 520),
            Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Ata(
                crate::snapshot::AtaSnapshotFault::VolatileJournalsExceedSectionLimit
            )))
        ));
        assert!(matches!(
            harddrv_section_len(bounds::MAX_SNAPSHOT_SECTION_LEN + 1, 0),
            Err(SnapError::Stream(
                rusty_box_core::snap::StreamError::Length(_)
            ))
        ));
    }

    /// A front end that builds a new machine for a restart hands the same
    /// volatile disk to it, and what the guest wrote comes with it.
    #[test]
    fn a_volatile_disk_keeps_its_journal_from_drive_to_drive() {
        let TestImage { path, .. } = image_of("rusty-box-volatile-carry", 4);
        let image = path.to_str().unwrap();
        let mut first = BxHardDriveC::new();
        let disk = VolatileDisk::open(image, &Journal::BesideImage).unwrap();
        first
            .attach_open_volatile_disk(0, 0, disk, 1, 1, 4)
            .unwrap();
        write_sector_of(&mut first, 2, 0xAA);
        let disk = first
            .take_volatile_disk(0, 0)
            .expect("the drive gives its disk back");
        assert!(
            first.take_volatile_disk(0, 0).is_none(),
            "and has none left"
        );

        let mut next = BxHardDriveC::new();
        next.attach_open_volatile_disk(0, 0, disk, 1, 1, 4).unwrap();
        assert_eq!(
            first_byte_of(&mut next, 2),
            0xAA,
            "the guest's write outlives the drive that took it"
        );
        assert_eq!(first_byte_of(&mut next, 3), 3);
        drop(first);
        drop(next);
        assert_eq!(
            fs::read(&path).unwrap()[2 * SECTOR_SIZE],
            2,
            "the image is never written"
        );
        fs::remove_file(&path).unwrap();
    }
}
