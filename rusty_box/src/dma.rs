#![allow(dead_code)]
//! 8237 DMA Controller Emulation
//!
//! Matches Bochs `iodev/dma.cc` and `iodev/dma.h`.
//!
//! The PC has two DMA controllers:
//! - DMA1 (8-bit): Channels 0-3 (ports 0x00-0x0F, page regs 0x87, 0x83, 0x81, 0x82)
//! - DMA2 (16-bit): Channels 4-7 (ports 0xC0-0xDF, page regs 0x8F, 0x8B, 0x89, 0x8A)
//!
//! Channel 4 is used for cascading DMA1 to DMA2.
//!
//! ## DMA Transfer Machinery
//!
//! The DMA transfer flow (Bochs dma.cc):
//! 1. Device asserts DRQ via `set_drq(channel, true)`
//! 2. `control_hrq()` checks for unmasked DRQ and files the desired HRQ level
//!    in `hrq_request`; the I/O dispatch / scheduler boundary applies it to
//!    `BxPcSystemC::set_hrq`, which raises `async_event` on the CPU
//! 3. CPU observes HRQ at its next instruction boundary and calls
//!    `raise_hlda()` with the block-aware memory bus and TLB pins
//! 4. `raise_hlda()` performs the actual data transfer:
//!    - Finds highest-priority channel with active DRQ
//!    - Calls registered device handler (dmaRead8/dmaWrite8 or dmaRead16/dmaWrite16)
//!    - Moves bytes through checked `read_ram`/`write_ram` (SMC-stamped)
//!    - Updates address/count; at terminal count sets TC status, re-masks
//!      non-autoinit channels, and files the HRQ deassert (Bochs
//!      dma.cc raise_HLDA: `bx_pc_system.set_HRQ(0)`)
use crate::config::BxPhyAddress;
use crate::iodev::IoPort;
use crate::memory::BxMemC;
#[cfg(feature = "qemu-state")]
use crate::qemu_state::{DmaRestoreFault, DmaState};
#[cfg(feature = "std")]
use crate::snapshot::{
    SNAPSHOT_SECTION_VERSION, SnapError, SnapRead, SnapResult, SnapWrite, checked_snapshot_len_add,
    checked_snapshot_len_mul,
};

/// DMA buffer size for transfers (Bochs dma.h BX_DMA_BUFFER_SIZE = 512)
const BX_DMA_BUFFER_SIZE: usize = 512;

/// DMA transfer mode constants (Bochs dma.cc enum)
const DMA_MODE_DEMAND: u8 = 0;
const DMA_MODE_SINGLE: u8 = 1;
const DMA_MODE_BLOCK: u8 = 2;
const DMA_MODE_CASCADE: u8 = 3;

/// Index to find channel from page register number (Bochs dma.cc)
/// channelindex[address - 0x81] maps page register port to channel number.
/// Only indices [0],[1],[2],[6] are used (ports 0x81,0x82,0x83,0x87).
const CHANNEL_INDEX: [u8; 7] = [2, 3, 1, 0, 0, 0, 0];

/// DMA channel mode fields (Bochs dma.h)
#[derive(Debug, Clone, Default)]
pub struct DmaChannelMode {
    /// Transfer mode type: 0=demand, 1=single, 2=block, 3=cascade
    pub(crate) mode_type: u8,
    /// Address decrement (0=increment, 1=decrement)
    pub(crate) address_decrement: bool,
    /// Auto-init enable
    pub(crate) autoinit_enable: bool,
    /// Transfer type: 0=verify, 1=write (I/O to memory), 2=read (memory to I/O), 3=invalid
    pub(crate) transfer_type: u8,
}

/// State for a single DMA channel (Bochs dma.h)
#[derive(Debug, Clone, Default)]
pub struct DmaChannel {
    /// Channel mode fields (Bochs dma.h)
    pub(crate) mode: DmaChannelMode,
    /// Base address register (Bochs dma.h)
    pub(crate) base_address: u16,
    /// Current address register (Bochs dma.h)
    pub(crate) current_address: u16,
    /// Base count register (Bochs dma.h)
    pub(crate) base_count: u16,
    /// Current count register (Bochs dma.h)
    pub(crate) current_count: u16,
    /// Page register (bits 16-23 of physical address, Bochs dma.h)
    pub(crate) page_reg: u8,
    /// Channel in use by a device (Bochs dma.h)
    pub(crate) used: bool,
}

/// 8237 DMA Controller state (one chip, Bochs dma.h)
#[derive(Debug, Clone)]
pub struct Dma8237 {
    /// DMA Request lines (Bochs dma.h)
    pub(crate) drq: [bool; 4],
    /// DMA Acknowledge lines (Bochs dma.h)
    pub(crate) dack: [bool; 4],
    /// Mask bits per channel (Bochs dma.h)
    pub(crate) mask: [bool; 4],
    /// Flip-flop for address/count byte access (Bochs dma.h)
    pub(crate) flip_flop: bool,
    /// Status register (Bochs dma.h)
    pub(crate) status_reg: u8,
    /// Command register (Bochs dma.h)
    pub(crate) command_reg: u8,
    /// Controller disabled (command register bit 2, Bochs dma.h)
    pub(crate) ctrl_disabled: bool,
    /// Channel state (Bochs dma.h)
    pub(crate) chan: [DmaChannel; 4],
}

impl Dma8237 {
    fn new() -> Self {
        Self {
            drq: [false; 4],
            dack: [false; 4],
            mask: [true, true, true, true], // Masked by default on reset
            flip_flop: false,
            status_reg: 0,
            command_reg: 0,
            ctrl_disabled: false,
            chan: [
                DmaChannel::default(),
                DmaChannel::default(),
                DmaChannel::default(),
                DmaChannel::default(),
            ],
        }
    }

    /// Reset controller (Bochs dma.cc reset_controller)
    fn reset(&mut self) {
        self.mask = [true, true, true, true];
        self.ctrl_disabled = false;
        self.command_reg = 0;
        self.status_reg = 0;
        self.flip_flop = false;
    }
}

/// DMA 8-bit channel handler function pointer types (Bochs dma.h)
///
/// dmaRead8: called during DMA read (memory-to-I/O). Device reads from buffer.
///   `data_byte`: buffer containing data read from memory
///   `maxlen`: maximum number of bytes
///   Returns: number of bytes actually consumed
///
/// dmaWrite8: called during DMA write (I/O-to-memory). Device fills buffer.
///   `data_byte`: buffer for device to fill with data
///   `maxlen`: maximum number of bytes
///   Returns: number of bytes written to buffer
pub type DmaRead8Handler = fn(data_byte: &[u8], maxlen: u16) -> u16;
pub type DmaWrite8Handler = fn(data_byte: &mut [u8], maxlen: u16) -> u16;

/// DMA 16-bit channel handler function pointer types (Bochs dma.h)
pub type DmaRead16Handler = fn(data_word: &[u16], maxlen: u16) -> u16;
pub type DmaWrite16Handler = fn(data_word: &mut [u16], maxlen: u16) -> u16;

/// Per-channel DMA handler registrations (Bochs dma.h)
#[derive(Debug, Default)]
struct DmaHandlers {
    dma_read8: Option<DmaRead8Handler>,
    dma_write8: Option<DmaWrite8Handler>,
    dma_read16: Option<DmaRead16Handler>,
    dma_write16: Option<DmaWrite16Handler>,
}

/// Dual DMA Controller System (Bochs dma.h)
#[derive(Debug)]
pub struct BxDmaC {
    /// Controller state: s[0] = DMA1, s[1] = DMA2 (Bochs dma.h)
    pub(crate) s: [Dma8237; 2],
    /// Hold Acknowledge (Bochs dma.h)
    hlda: bool,
    /// Terminal Count (Bochs dma.h)
    tc: bool,
    /// Extra page registers (Bochs dma.h)
    pub(crate) ext_page_reg: [u8; 16],
    /// Per-channel DMA handlers (Bochs dma.h, h[4])
    handlers: [DmaHandlers; 4],
    /// Latest desired HRQ level toward the CPU; last writer wins. Bochs
    /// dma.cc calls bx_pc_system.set_HRQ synchronously; here the level is
    /// filed as a deferred request because DMA runs behind a raw I/O borrow
    /// and cannot reach `BxPcSystemC` directly. Drained after I/O dispatch,
    /// after `raise_hlda`, and at the scheduler boundary.
    hrq_request: Option<bool>,
    #[cfg(feature = "qemu-state")]
    qemu_registers: Option<[DmaState; 2]>,
    // DMA physical transfers borrow the checked block-aware memory path at
    // the CPU event boundary. No guest-wide host pointer is retained.
}

impl Default for BxDmaC {
    fn default() -> Self {
        Self::new()
    }
}

impl BxDmaC {
    /// Create a new DMA controller system
    pub fn new() -> Self {
        Self {
            s: [Dma8237::new(), Dma8237::new()],
            hlda: false,
            tc: false,
            ext_page_reg: [0; 16],
            handlers: [
                DmaHandlers::default(),
                DmaHandlers::default(),
                DmaHandlers::default(),
                DmaHandlers::default(),
            ],
            hrq_request: None,
            #[cfg(feature = "qemu-state")]
            qemu_registers: None,
        }
    }

    /// Drain the latest desired HRQ level toward `BxPcSystemC::set_hrq`.
    #[inline]
    pub(crate) fn take_hrq_request(&mut self) -> Option<bool> {
        self.hrq_request.take()
    }

    /// Non-consuming test used by the scheduler's no-work fast path.
    #[inline]
    pub(crate) fn has_hrq_request(&self) -> bool {
        self.hrq_request.is_some()
    }

    /// Initialize the DMA controllers (Bochs dma.cc)
    pub fn init(&mut self) {
        tracing::debug!("DMA: Initializing 8237 DMA Controllers");

        for i in 0..2 {
            for j in 0..4 {
                self.s[i].drq[j] = false;
                self.s[i].dack[j] = false;
            }
        }
        self.hlda = false;
        self.tc = false;
        self.hrq_request = None;

        // Init all channel state (Bochs dma.cc)
        for i in 0..2 {
            for c in 0..4 {
                self.s[i].chan[c].mode.mode_type = 0;
                self.s[i].chan[c].mode.address_decrement = false;
                self.s[i].chan[c].mode.autoinit_enable = false;
                self.s[i].chan[c].mode.transfer_type = 0;
                self.s[i].chan[c].base_address = 0;
                self.s[i].chan[c].current_address = 0;
                self.s[i].chan[c].base_count = 0;
                self.s[i].chan[c].current_count = 0;
                self.s[i].chan[c].page_reg = 0;
                self.s[i].chan[c].used = false;
            }
        }
        self.ext_page_reg = [0; 16];

        // Channel 4 is cascade (Bochs dma.cc)
        self.s[1].chan[0].used = true;
        tracing::debug!("DMA: channel 4 used by cascade");
    }

    /// No persistent memory wiring is needed: the CPU supplies the checked
    /// block-aware memory borrow for each HLDA transfer.

    /// Reset the DMA controllers (Bochs dma.cc)
    pub fn reset(&mut self) {
        #[cfg(feature = "qemu-state")]
        if let Some(registers) = &mut self.qemu_registers {
            for (registers, native) in registers.iter_mut().zip(&mut self.s) {
                Self::clear_qemu_controller(registers, native);
                native.drq = [false; 4];
            }
            self.hrq_request = Some(false);
            return;
        }
        self.reset_controller(0);
        self.reset_controller(1);
        self.hrq_request = None;
    }

    /// Reset a single controller (Bochs dma.cc)
    fn reset_controller(&mut self, num: usize) {
        self.s[num].mask = [true, true, true, true];
        self.s[num].ctrl_disabled = false;
        self.s[num].command_reg = 0;
        self.s[num].status_reg = 0;
        self.s[num].flip_flop = false;
    }

    // -----------------------------------------------------------------------
    // DMA handler registration (Bochs dma.cc)
    // -----------------------------------------------------------------------

    /// Register an 8-bit DMA channel handler (Bochs dma.cc)
    pub fn register_dma8_channel(
        &mut self,
        channel: usize,
        dma_read: DmaRead8Handler,
        dma_write: DmaWrite8Handler,
        name: &str,
    ) -> bool {
        if self.uses_qemu_profile() {
            return false;
        }
        if channel > 3 {
            tracing::error!("registerDMA8Channel: invalid channel number({})", channel);
            return false;
        }
        if self.s[0].chan[channel].used {
            tracing::error!("registerDMA8Channel: channel({}) already in use", channel);
            return false;
        }
        tracing::debug!("DMA: channel {} used by {}", channel, name);
        self.handlers[channel].dma_read8 = Some(dma_read);
        self.handlers[channel].dma_write8 = Some(dma_write);
        self.s[0].chan[channel].used = true;
        true
    }

    /// Register a 16-bit DMA channel handler (Bochs dma.cc)
    pub fn register_dma16_channel(
        &mut self,
        channel: usize,
        dma_read: DmaRead16Handler,
        dma_write: DmaWrite16Handler,
        name: &str,
    ) -> bool {
        if self.uses_qemu_profile() {
            return false;
        }
        if !(4..=7).contains(&channel) {
            tracing::error!("registerDMA16Channel: invalid channel number({})", channel);
            return false;
        }
        let ch = channel & 0x03;
        if self.s[1].chan[ch].used {
            tracing::error!("registerDMA16Channel: channel({}) already in use", channel);
            return false;
        }
        tracing::debug!("DMA: channel {} used by {}", channel, name);
        self.handlers[ch].dma_read16 = Some(dma_read);
        self.handlers[ch].dma_write16 = Some(dma_write);
        self.s[1].chan[ch].used = true;
        true
    }

    /// Unregister a DMA channel (Bochs dma.cc)
    pub fn unregister_dma_channel(&mut self, channel: usize) -> bool {
        let ma_sl = if channel > 3 { 1 } else { 0 };
        let ch = channel & 0x03;
        self.s[ma_sl].chan[ch].used = false;
        tracing::debug!("DMA: channel {} no longer used", channel);
        true
    }

    /// Get Terminal Count state (Bochs dma.cc)
    pub fn get_tc(&self) -> bool {
        self.tc
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn floppy_channel_available(&self) -> bool {
        !self.s[0].chan[crate::iodev::floppy::DMA_CHANNEL].used
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn reserve_floppy_channel(&mut self) {
        self.s[0].chan[crate::iodev::floppy::DMA_CHANNEL].used = true;
    }

    // -----------------------------------------------------------------------
    // DMA control logic (Bochs dma.cc)
    // -----------------------------------------------------------------------

    /// Set DRQ line for a channel (Bochs dma.cc)
    pub fn set_drq(&mut self, channel: usize, val: bool) {
        if channel > 7 {
            tracing::error!("set_DRQ() channel > 7");
            return;
        }
        let ma_sl = if channel > 3 { 1 } else { 0 };
        let ch = channel & 0x03;
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_profile() {
            let chip = &mut self.s[ma_sl];
            if core::mem::replace(&mut chip.drq[ch], val) != val {
                let bit = 1 << (ch + 4);
                if val {
                    chip.status_reg |= bit;
                } else {
                    chip.status_reg &= !bit;
                }
                self.update_qemu_hrq();
            }
            return;
        }
        self.s[ma_sl].drq[ch] = val;

        if !self.s[ma_sl].chan[ch].used {
            tracing::error!("set_DRQ(): channel {} not connected to device", channel);
            return;
        }

        if !val {
            // Clear request bit in status reg (Bochs dma.cc)
            self.s[ma_sl].status_reg &= !(1 << (ch + 4));
            self.control_hrq(ma_sl);
            return;
        }

        // Set request bit in status reg (Bochs dma.cc)
        self.s[ma_sl].status_reg |= 1 << (ch + 4);

        // Validate mode type (Bochs dma.cc)
        let mode_type = self.s[ma_sl].chan[ch].mode.mode_type;
        if mode_type != DMA_MODE_SINGLE
            && mode_type != DMA_MODE_DEMAND
            && mode_type != DMA_MODE_CASCADE
        {
            tracing::error!("set_DRQ: mode_type({:#04x}) not handled", mode_type);
        }

        // Boundary check (Bochs dma.cc)
        let dma_base = ((self.s[ma_sl].chan[ch].page_reg as u32) << 16)
            | ((self.s[ma_sl].chan[ch].base_address as u32) << ma_sl);
        let dma_roof = if !self.s[ma_sl].chan[ch].mode.address_decrement {
            dma_base.wrapping_add((self.s[ma_sl].chan[ch].base_count as u32) << ma_sl)
        } else {
            dma_base.wrapping_sub((self.s[ma_sl].chan[ch].base_count as u32) << ma_sl)
        };
        let boundary_mask: u32 = 0x7FFF0000 << ma_sl;
        if (dma_base & boundary_mask) != (dma_roof & boundary_mask) {
            tracing::debug!("dma_base = {:#010x}", dma_base);
            tracing::debug!(
                "dma_base_count = {:#010x}",
                self.s[ma_sl].chan[ch].base_count
            );
            tracing::debug!("dma_roof = {:#010x}", dma_roof);
            tracing::warn!("request outside {}k boundary", 64 << ma_sl);
        }

        self.control_hrq(ma_sl);
    }

    /// Check DRQ lines and assert/deassert HRQ to CPU (Bochs dma.cc)
    fn control_hrq(&mut self, ma_sl: usize) {
        // Do nothing if controller is disabled (Bochs dma.cc)
        if self.s[ma_sl].ctrl_disabled {
            return;
        }

        // Deassert HRQ if no DRQ is pending (Bochs dma.cc)
        if (self.s[ma_sl].status_reg & 0xF0) == 0 {
            if ma_sl != 0 {
                // DMA2: deassert HRQ to CPU (Bochs dma.cc control_HRQ:
                // bx_pc_system.set_HRQ(0)).
                self.hrq_request = Some(false);
            } else {
                // DMA1: clear cascade DRQ on DMA2 channel 0
                self.set_drq(4, false);
            }
            return;
        }

        // Find highest priority channel with active unmasked DRQ (Bochs dma.cc)
        for ch in 0..4 {
            if (self.s[ma_sl].status_reg & (1 << (ch + 4))) != 0 && !self.s[ma_sl].mask[ch] {
                if ma_sl != 0 {
                    // DMA2: assert HRQ to CPU (Bochs dma.cc control_HRQ:
                    // bx_pc_system.set_HRQ(1)).
                    self.hrq_request = Some(true);
                } else {
                    // DMA1: send DRQ to cascade channel of the master
                    self.set_drq(4, true);
                }
                break;
            }
        }
    }

    /// Raise HLDA — perform the actual DMA transfer (Bochs dma.cc)
    ///
    /// Called by the CPU at instruction boundary when HRQ is asserted.
    /// Finds the highest-priority channel with active DRQ, performs data transfer
    /// via registered handlers, and updates address/count.
    ///
    /// The caller supplies the machine's memory borrow, so every hold
    /// acknowledge has somewhere to move bytes.
    pub(crate) fn raise_hlda(
        &mut self,
        mem: &mut BxMemC,
        #[cfg(feature = "qemu-state")] floppy: Option<&mut crate::iodev::floppy::FloppyController>,
    ) {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_profile() {
            self.raise_qemu_hlda(mem, floppy);
            return;
        }
        let mut ma_sl: usize = 0;

        self.hlda = true;

        // Find highest priority channel on DMA2 first (Bochs dma.cc)
        let mut channel: usize = 4; // sentinel: no channel found
        for ch in 0..4 {
            if (self.s[1].status_reg & (1 << (ch + 4))) != 0 && !self.s[1].mask[ch] {
                ma_sl = 1;
                channel = ch;
                break;
            }
        }

        // If channel 0 on DMA2 (cascade), look at DMA1 (Bochs dma.cc)
        if channel == 0 {
            self.s[1].dack[0] = true;
            channel = 4; // reset sentinel
            for ch in 0..4 {
                if (self.s[0].status_reg & (1 << (ch + 4))) != 0 && !self.s[0].mask[ch] {
                    ma_sl = 0;
                    channel = ch;
                    break;
                }
            }
        }

        // No channel found — wait till unmasked (Bochs dma.cc)
        if channel >= 4 {
            return;
        }

        #[cfg(feature = "qemu-state")]
        let floppy = floppy.filter(|_| ma_sl == 0 && channel == crate::iodev::floppy::DMA_CHANNEL);

        // Compute physical address (Bochs dma.cc)
        let phy_addr: u32 = ((self.s[ma_sl].chan[channel].page_reg as u32) << 16)
            | ((self.s[ma_sl].chan[channel].current_address as u32) << (ma_sl as u32));

        // Compute maxlen and TC (Bochs dma.cc)
        let mut maxlen: u16;
        if !self.s[ma_sl].chan[channel].mode.address_decrement {
            // Bochs dma.cc: maxlen is Bit16u = (count+1) << ma_sl. The C
            // arithmetic promotes to int, so count=0xFFFF doesn't overflow and
            // the assignment truncates back to 16 bits. Compute in u32 then
            // truncate to match — and to avoid a debug overflow panic.
            maxlen =
                (((self.s[ma_sl].chan[channel].current_count as u32) + 1) << (ma_sl as u32)) as u16;
            self.tc = (maxlen as usize) <= BX_DMA_BUFFER_SIZE;
            if (maxlen as usize) > BX_DMA_BUFFER_SIZE {
                maxlen = BX_DMA_BUFFER_SIZE as u16;
            }
        } else {
            self.tc = self.s[ma_sl].chan[channel].current_count == 0;
            maxlen = 1 << (ma_sl as u16);
        }

        #[cfg(feature = "qemu-state")]
        if floppy.is_some() && maxlen == 0 {
            maxlen = BX_DMA_BUFFER_SIZE as u16;
            self.tc = false;
        }

        let mut buffer = [0xFFu8; BX_DMA_BUFFER_SIZE];
        let len: u16;

        let transfer_type = self.s[ma_sl].chan[channel].mode.transfer_type;

        #[cfg(feature = "qemu-state")]
        let floppy_len = floppy.map(|floppy| {
            use crate::iodev::floppy::DmaTransfer;

            let address = BxPhyAddress::new(u64::from(phy_addr));
            let bytes = &mut buffer[..usize::from(maxlen)];
            match transfer_type {
                0 => floppy.dma_transfer(bytes, self.tc, DmaTransfer::ToMemory),
                1 => {
                    let moved = floppy.dma_transfer(bytes, self.tc, DmaTransfer::ToMemory);
                    if let Err(error) = mem.write_ram(address, &bytes[..moved]) {
                        tracing::error!("floppy DMA write at {phy_addr:#x} failed: {error:?}");
                    }
                    moved
                }
                2 => {
                    if let Err(error) = mem.read_ram(address, bytes) {
                        tracing::error!("floppy DMA read at {phy_addr:#x} failed: {error:?}");
                    }
                    floppy.dma_transfer(bytes, self.tc, DmaTransfer::FromMemory)
                }
                _ => floppy.fail_dma(),
            }
        });
        #[cfg(not(feature = "qemu-state"))]
        let floppy_len: Option<usize> = None;

        if let Some(moved) = floppy_len {
            if moved == 0 {
                self.hlda = false;
                self.tc = false;
                return;
            }
            len = moved as u16;
        } else {
            match transfer_type {
                1 => {
                    // Write: DMA controlled transfer of bytes from I/O to Memory
                    // (Bochs dma.cc)
                    if ma_sl == 0 {
                        if let Some(handler) = self.handlers[channel].dma_write8 {
                            len = handler(&mut buffer, maxlen);
                        } else {
                            tracing::error!("DMA: no dmaWrite handler for channel {}", channel);
                            return;
                        }
                    } else {
                        if let Some(handler) = self.handlers[channel].dma_write16 {
                            let word_buf = Self::buffer_as_word_slice_mut(&mut buffer);
                            len = handler(word_buf, maxlen / 2);
                        } else {
                            tracing::error!("DMA: no dmaWrite handler for channel {}", channel);
                            return;
                        }
                    }

                    // Short writes intentionally commit only the guest-RAM prefix.
                    // `write_ram` emits the matching SMC stamps for that prefix.
                    if let Err(error) = mem.write_ram(
                        BxPhyAddress::new(u64::from(phy_addr)),
                        &buffer[..len as usize],
                    ) {
                        tracing::error!("DMA: physical write at {phy_addr:#x} failed: {error:?}");
                    }
                }
                2 => {
                    // Read: DMA controlled transfer of bytes from Memory to I/O
                    // (Bochs dma.cc)

                    // Preserve the 0xff fill for an unavailable guest-RAM tail.
                    if let Err(error) = mem.read_ram(
                        BxPhyAddress::new(u64::from(phy_addr)),
                        &mut buffer[..maxlen as usize],
                    ) {
                        tracing::error!("DMA: physical read at {phy_addr:#x} failed: {error:?}");
                    }

                    if ma_sl == 0 {
                        if let Some(handler) = self.handlers[channel].dma_read8 {
                            len = handler(&buffer, maxlen);
                        } else {
                            len = maxlen;
                        }
                    } else {
                        if let Some(handler) = self.handlers[channel].dma_read16 {
                            let word_buf = Self::buffer_as_word_slice(&buffer);
                            len = handler(word_buf, maxlen / 2);
                        } else {
                            len = maxlen;
                        }
                    }
                }
                0 => {
                    // Verify transfer (Bochs dma.cc)
                    if ma_sl == 0 {
                        if let Some(handler) = self.handlers[channel].dma_write8 {
                            len = handler(&mut buffer, 1);
                        } else {
                            tracing::error!("DMA: no dmaWrite handler for channel {}", channel);
                            return;
                        }
                    } else {
                        if let Some(handler) = self.handlers[channel].dma_write16 {
                            let word_buf = Self::buffer_as_word_slice_mut(&mut buffer);
                            len = handler(word_buf, 1);
                        } else {
                            tracing::error!("DMA: no dmaWrite handler for channel {}", channel);
                            return;
                        }
                    }
                }
                _ => {
                    // transfer_type 3 is undefined (Bochs dma.cc)
                    tracing::error!("DMA: hlda: transfer_type 3 is undefined");
                    return;
                }
            }
        }

        // Set DACK (Bochs dma.cc)
        self.s[ma_sl].dack[channel] = true;

        // Update address and count (Bochs dma.cc)
        if !self.s[ma_sl].chan[channel].mode.address_decrement {
            self.s[ma_sl].chan[channel].current_address = self.s[ma_sl].chan[channel]
                .current_address
                .wrapping_add(len);
        } else {
            self.s[ma_sl].chan[channel].current_address =
                self.s[ma_sl].chan[channel].current_address.wrapping_sub(1);
        }
        self.s[ma_sl].chan[channel].current_count =
            self.s[ma_sl].chan[channel].current_count.wrapping_sub(len);

        // Check for count expiration (0xFFFF means underflow, Bochs dma.cc)
        if self.s[ma_sl].chan[channel].current_count == 0xFFFF {
            // Count expired — done with transfer
            // Assert TC, deassert HRQ & DACK
            self.s[ma_sl].status_reg |= 1 << channel; // Hold TC in status reg

            if !self.s[ma_sl].chan[channel].mode.autoinit_enable {
                // Set mask bit if not in autoinit mode (Bochs dma.cc)
                self.s[ma_sl].mask[channel] = true;
            } else {
                // Autoinit: reload count and base address (Bochs dma.cc)
                self.s[ma_sl].chan[channel].current_address =
                    self.s[ma_sl].chan[channel].base_address;
                self.s[ma_sl].chan[channel].current_count = self.s[ma_sl].chan[channel].base_count;
            }

            // Clear TC, HLDA, HRQ, DACK (Bochs dma.cc raise_HLDA:
            // bx_pc_system.set_HRQ(0) at count expiry).
            self.tc = false;
            self.hlda = false;
            self.hrq_request = Some(false);
            self.s[ma_sl].dack[channel] = false;
            if ma_sl == 0 {
                // Clear cascade (Bochs dma.cc)
                self.set_drq(4, false);
                self.s[1].dack[0] = false;
            }
        }
        if floppy_len.is_some() {
            self.hlda = false;
            self.s[ma_sl].dack[channel] = false;
            self.s[1].dack[0] = false;
        }
    }

    /// Reinterpret a byte DMA buffer as 16-bit words for DMA2 handlers.
    #[inline]
    fn buffer_as_word_slice(buffer: &[u8; BX_DMA_BUFFER_SIZE]) -> &[u16] {
        // SAFETY: the stack buffer has sufficient alignment and an even size.
        unsafe {
            core::slice::from_raw_parts(buffer.as_ptr() as *const u16, BX_DMA_BUFFER_SIZE / 2)
        }
    }

    /// Mutable 16-bit view of the byte DMA buffer for DMA2 handlers.
    #[inline]
    fn buffer_as_word_slice_mut(buffer: &mut [u8; BX_DMA_BUFFER_SIZE]) -> &mut [u16] {
        // SAFETY: the caller exclusively owns the stack buffer.
        unsafe {
            core::slice::from_raw_parts_mut(buffer.as_mut_ptr() as *mut u16, BX_DMA_BUFFER_SIZE / 2)
        }
    }

    // -----------------------------------------------------------------------
    // I/O port read handler (Bochs dma.cc)
    // -----------------------------------------------------------------------

    /// Read from DMA I/O port (Bochs dma.cc)
    pub fn read(&mut self, port: IoPort, _io_len: u8) -> u32 {
        #[cfg(feature = "qemu-state")]
        if let Some(registers) = &mut self.qemu_registers {
            let mut value = 0;
            for offset in 0.._io_len.min(4) {
                let byte = Self::qemu_read_byte(
                    registers,
                    &mut self.s,
                    port.get().wrapping_add(offset.into()),
                );
                value |= u32::from(byte) << (offset * 8);
            }
            return value;
        }
        let address = port.get();
        let ma_sl: usize = if address >= 0xC0 { 1 } else { 0 };

        match address {
            // Current address registers (Bochs dma.cc)
            0x00 | 0x02 | 0x04 | 0x06 | 0xC0 | 0xC4 | 0xC8 | 0xCC => {
                let channel = ((address >> (1 + ma_sl as u16)) & 0x03) as usize;
                if !self.s[ma_sl].flip_flop {
                    self.s[ma_sl].flip_flop = true;
                    (self.s[ma_sl].chan[channel].current_address & 0xFF) as u32
                } else {
                    self.s[ma_sl].flip_flop = false;
                    (self.s[ma_sl].chan[channel].current_address >> 8) as u32
                }
            }

            // Current count registers (Bochs dma.cc)
            0x01 | 0x03 | 0x05 | 0x07 | 0xC2 | 0xC6 | 0xCA | 0xCE => {
                let channel = ((address >> (1 + ma_sl as u16)) & 0x03) as usize;
                if !self.s[ma_sl].flip_flop {
                    self.s[ma_sl].flip_flop = true;
                    (self.s[ma_sl].chan[channel].current_count & 0xFF) as u32
                } else {
                    self.s[ma_sl].flip_flop = false;
                    (self.s[ma_sl].chan[channel].current_count >> 8) as u32
                }
            }

            // Status register (Bochs dma.cc)
            0x08 | 0xD0 => {
                let retval = self.s[ma_sl].status_reg;
                self.s[ma_sl].status_reg &= 0xF0; // Clear TC bits on read
                retval as u32
            }

            // Temporary register (Bochs dma.cc)
            0x0D | 0xDA => {
                tracing::trace!(
                    "DMA-{}: read of temporary register always returns 0",
                    ma_sl + 1
                );
                0
            }

            // DMA1 page registers (Bochs dma.cc)
            0x0081 | 0x0082 | 0x0083 | 0x0087 => {
                let channel = CHANNEL_INDEX[(address - 0x81) as usize] as usize;
                self.s[0].chan[channel].page_reg as u32
            }

            // DMA2 page registers (Bochs dma.cc)
            0x0089 | 0x008A | 0x008B | 0x008F => {
                let channel = CHANNEL_INDEX[(address - 0x89) as usize] as usize;
                self.s[1].chan[channel].page_reg as u32
            }

            // Extra page registers (Bochs dma.cc)
            0x0080 | 0x0084 | 0x0085 | 0x0086 | 0x0088 | 0x008C | 0x008D | 0x008E => {
                tracing::trace!("DMA: read extra page register {:#06x} (unused)", address);
                self.ext_page_reg[(address & 0x0F) as usize] as u32
            }

            // Read all mask bits (undocumented, Bochs dma.cc)
            0x0F | 0xDE => {
                let retval = (self.s[ma_sl].mask[0] as u8)
                    | ((self.s[ma_sl].mask[1] as u8) << 1)
                    | ((self.s[ma_sl].mask[2] as u8) << 2)
                    | ((self.s[ma_sl].mask[3] as u8) << 3);
                (0xF0 | retval) as u32
            }

            _ => {
                tracing::trace!("DMA: read unsupported address={:#06x}", address);
                0
            }
        }
    }

    // -----------------------------------------------------------------------
    // I/O port write handler (Bochs dma.cc)
    // -----------------------------------------------------------------------

    /// Write to DMA I/O port (Bochs dma.cc)
    pub fn write(&mut self, port: IoPort, value: u32, io_len: u8) {
        #[cfg(feature = "qemu-state")]
        if let Some(registers) = &mut self.qemu_registers {
            let mut reevaluate_hold = false;
            for offset in 0..io_len.min(4) {
                reevaluate_hold |= Self::qemu_write_byte(
                    registers,
                    &mut self.s,
                    port.get().wrapping_add(offset.into()),
                    (value >> (offset * 8)) as u8,
                );
            }
            if reevaluate_hold {
                self.update_qemu_hrq();
            }
            return;
        }
        let address = port.get();
        // Handle multi-byte writes (Bochs dma.cc write). The 0x0B word write
        // (master mode/mask via a 16-bit OUT) splits into two byte writes, the
        // high byte to the next port, 0x0C; every other wide write falls
        // through and is processed using the LSB (Bochs: `value &= 0xff`), NOT
        // dropped.
        if io_len > 1 {
            if io_len == 2 && address == 0x0B {
                self.write(port, value & 0xFF, 1);
                self.write(IoPort::new(0x0C), value >> 8, 1);
                return;
            }
            tracing::trace!(
                "DMA: io write to address {:#010x}, len={} (using LSB)",
                address,
                io_len
            );
        }

        let value = value as u8;
        let ma_sl: usize = if address >= 0xC0 { 1 } else { 0 };

        match address {
            // Address registers (Bochs dma.cc)
            0x00 | 0x02 | 0x04 | 0x06 | 0xC0 | 0xC4 | 0xC8 | 0xCC => {
                let channel = ((address >> (1 + ma_sl as u16)) & 0x03) as usize;
                if !self.s[ma_sl].flip_flop {
                    // 1st byte
                    self.s[ma_sl].chan[channel].base_address = value as u16;
                    self.s[ma_sl].chan[channel].current_address = value as u16;
                } else {
                    // 2nd byte
                    self.s[ma_sl].chan[channel].base_address |= (value as u16) << 8;
                    self.s[ma_sl].chan[channel].current_address |= (value as u16) << 8;
                }
                self.s[ma_sl].flip_flop = !self.s[ma_sl].flip_flop;
            }

            // Count registers (Bochs dma.cc)
            0x01 | 0x03 | 0x05 | 0x07 | 0xC2 | 0xC6 | 0xCA | 0xCE => {
                let channel = ((address >> (1 + ma_sl as u16)) & 0x03) as usize;
                if !self.s[ma_sl].flip_flop {
                    // 1st byte
                    self.s[ma_sl].chan[channel].base_count = value as u16;
                    self.s[ma_sl].chan[channel].current_count = value as u16;
                } else {
                    // 2nd byte
                    self.s[ma_sl].chan[channel].base_count |= (value as u16) << 8;
                    self.s[ma_sl].chan[channel].current_count |= (value as u16) << 8;
                }
                self.s[ma_sl].flip_flop = !self.s[ma_sl].flip_flop;
            }

            // Command register (Bochs dma.cc)
            0x08 | 0xD0 => {
                if (value & 0xFB) != 0x00 {
                    tracing::trace!(
                        "DMA: write to command register: value {:#04x} not supported",
                        value
                    );
                }
                self.s[ma_sl].command_reg = value;
                self.s[ma_sl].ctrl_disabled = (value >> 2) & 0x01 != 0;
                self.control_hrq(ma_sl);
            }

            // Request register (Bochs dma.cc)
            0x09 | 0xD2 => {
                let channel = (value & 0x03) as usize;
                if value & 0x04 != 0 {
                    // Set request bit in status reg
                    self.s[ma_sl].status_reg |= 1 << (channel + 4);
                    tracing::trace!("DMA-{}: set request bit for channel {}", ma_sl + 1, channel);
                } else {
                    // Clear request bit in status reg
                    self.s[ma_sl].status_reg &= !(1 << (channel + 4));
                    tracing::trace!(
                        "DMA-{}: cleared request bit for channel {}",
                        ma_sl + 1,
                        channel
                    );
                }
                self.control_hrq(ma_sl);
            }

            // Single mask register (Bochs dma.cc)
            0x0A | 0xD4 => {
                let channel = (value & 0x03) as usize;
                self.s[ma_sl].mask[channel] = (value & 0x04) != 0;
                tracing::trace!(
                    "DMA-{}: set_mask_bit={}, channel={}, mask now={:#04x}",
                    ma_sl + 1,
                    (value & 0x04) != 0,
                    channel,
                    self.s[ma_sl].mask[channel] as u8
                );
                self.control_hrq(ma_sl);
            }

            // Mode register (Bochs dma.cc)
            0x0B | 0xD6 => {
                let channel = (value & 0x03) as usize;
                self.s[ma_sl].chan[channel].mode.mode_type = (value >> 6) & 0x03;
                self.s[ma_sl].chan[channel].mode.address_decrement = (value >> 5) & 0x01 != 0;
                self.s[ma_sl].chan[channel].mode.autoinit_enable = (value >> 4) & 0x01 != 0;
                self.s[ma_sl].chan[channel].mode.transfer_type = (value >> 2) & 0x03;
                tracing::trace!(
                    "DMA-{}: mode register[{}] = {:#04x}",
                    ma_sl + 1,
                    channel,
                    value
                );
            }

            // Clear byte flip/flop (Bochs dma.cc)
            0x0C | 0xD8 => {
                tracing::trace!("DMA-{}: clear flip/flop", ma_sl + 1);
                self.s[ma_sl].flip_flop = false;
            }

            // Master clear (Bochs dma.cc)
            0x0D | 0xDA => {
                tracing::trace!("DMA-{}: master clear", ma_sl + 1);
                self.reset_controller(ma_sl);
            }

            // Clear mask register (Bochs dma.cc)
            0x0E | 0xDC => {
                tracing::trace!("DMA-{}: clear mask register", ma_sl + 1);
                self.s[ma_sl].mask = [false, false, false, false];
                self.control_hrq(ma_sl);
            }

            // Write all mask bits (Bochs dma.cc)
            0x0F | 0xDE => {
                tracing::trace!("DMA-{}: write all mask bits", ma_sl + 1);
                let mut v = value;
                self.s[ma_sl].mask[0] = v & 0x01 != 0;
                v >>= 1;
                self.s[ma_sl].mask[1] = v & 0x01 != 0;
                v >>= 1;
                self.s[ma_sl].mask[2] = v & 0x01 != 0;
                v >>= 1;
                self.s[ma_sl].mask[3] = v & 0x01 != 0;
                self.control_hrq(ma_sl);
            }

            // DMA1 page registers (Bochs dma.cc)
            0x81 | 0x82 | 0x83 | 0x87 => {
                let channel = CHANNEL_INDEX[(address - 0x81) as usize] as usize;
                self.s[0].chan[channel].page_reg = value;
                tracing::trace!("DMA-1: page register {} = {:#04x}", channel, value);
            }

            // DMA2 page registers (Bochs dma.cc)
            0x89 | 0x8A | 0x8B | 0x8F => {
                let channel = CHANNEL_INDEX[(address - 0x89) as usize] as usize;
                self.s[1].chan[channel].page_reg = value;
                tracing::trace!("DMA-2: page register {} = {:#04x}", channel + 4, value);
            }

            // Extra page registers (Bochs dma.cc)
            0x0080 | 0x0084 | 0x0085 | 0x0086 | 0x0088 | 0x008C | 0x008D | 0x008E => {
                tracing::trace!("DMA: write extra page register {:#06x} (unused)", address);
                self.ext_page_reg[(address & 0x0F) as usize] = value;
            }

            _ => {
                tracing::trace!("DMA: write ignored: {:#06x} = {:#04x}", address, value);
            }
        }
    }
}

impl BxDmaC {
    pub(crate) const fn uses_qemu_profile(&self) -> bool {
        #[cfg(feature = "qemu-state")]
        {
            self.qemu_registers.is_some()
        }
        #[cfg(not(feature = "qemu-state"))]
        {
            false
        }
    }
}

#[cfg(feature = "qemu-state")]
impl BxDmaC {
    pub(crate) fn install_qemu(&mut self, registers: [DmaState; 2]) -> Result<(), DmaRestoreFault> {
        self.check_qemu_handlers()?;
        if self.hlda
            || self.tc
            || self.hrq_request == Some(true)
            || self.s.iter().any(|chip| chip.drq.contains(&true))
        {
            return Err(DmaRestoreFault::PendingHold);
        }
        self.qemu_registers = Some(registers);
        self.hrq_request = None;
        for chip in &mut self.s {
            chip.status_reg = 0;
            chip.dack = [false; 4];
        }
        Ok(())
    }

    pub(crate) fn capture_qemu(&self) -> Result<[DmaState; 2], DmaRestoreFault> {
        let registers = self
            .qemu_registers
            .as_ref()
            .ok_or(DmaRestoreFault::InactiveProfile)?;
        self.check_qemu_handlers()?;
        if self.hrq_request.is_some()
            || self.hlda
            || self.tc
            || self.s.iter().any(|chip| chip.drq.contains(&true))
        {
            return Err(DmaRestoreFault::PendingHold);
        }
        for (chip, registers) in self.s.iter().zip(registers) {
            if chip.status_reg != 0 {
                return Err(DmaRestoreFault::Status {
                    controller: registers.controller,
                    status: chip.status_reg,
                });
            }
        }
        Ok(registers.clone())
    }

    fn check_qemu_handlers(&self) -> Result<(), DmaRestoreFault> {
        for (channel, handler) in self.handlers.iter().enumerate() {
            if self.s[0].chan[channel].used && handler.dma_read8.is_some() {
                return Err(DmaRestoreFault::NativeHandler(channel as u8));
            }
            if self.s[1].chan[channel].used && handler.dma_read16.is_some() {
                return Err(DmaRestoreFault::NativeHandler(channel as u8 + 4));
            }
        }
        Ok(())
    }

    fn clear_qemu_controller(registers: &mut DmaState, native: &mut Dma8237) {
        registers.command = 0;
        registers.mask = u8::MAX;
        registers.next_access_high = false;
        native.status_reg = 0;
    }

    fn qemu_register(port: u16) -> Option<(usize, usize)> {
        match port {
            0x00..=0x0F => Some((0, usize::from(port))),
            0xC0..=0xDF => Some((1, usize::from((port - 0xC0) >> 1))),
            _ => None,
        }
    }

    fn qemu_page(port: u16) -> Option<(usize, usize)> {
        let offset = usize::from(port & 7);
        ((0x80..=0x8F).contains(&port) && matches!(offset, 1 | 2 | 3 | 7)).then(|| {
            (
                usize::from((port >> 3) & 1),
                usize::from(CHANNEL_INDEX[offset - 1]),
            )
        })
    }

    fn qemu_read_byte(registers: &mut [DmaState; 2], native: &mut [Dma8237; 2], port: u16) -> u8 {
        if let Some((chip, channel)) = Self::qemu_page(port) {
            return registers[chip].channels[channel].page;
        }
        let Some((chip, reg)) = Self::qemu_register(port) else {
            return 0xFF;
        };
        let registers = &mut registers[chip];
        match reg {
            0..=7 => {
                let channel = &registers.channels[reg >> 1];
                let shift = registers.controller.address_shift();
                let value = if reg & 1 != 0 {
                    (i32::from(channel.base_count) << shift) - channel.transferred_bytes
                } else if channel.mode & 0x20 != 0 {
                    channel.initial_byte_address - channel.transferred_bytes
                } else {
                    channel.initial_byte_address + channel.transferred_bytes
                };
                let byte_shift = shift + if registers.next_access_high { 8 } else { 0 };
                registers.next_access_high = !registers.next_access_high;
                (value >> byte_shift) as u8
            }
            8 => {
                let status = native[chip].status_reg;
                native[chip].status_reg &= 0xF0;
                status
            }
            15 => registers.mask,
            _ => 0,
        }
    }

    fn qemu_write_byte(
        registers: &mut [DmaState; 2],
        native: &mut [Dma8237; 2],
        port: u16,
        value: u8,
    ) -> bool {
        if let Some((chip, channel)) = Self::qemu_page(port) {
            registers[chip].channels[channel].page = value;
            return false;
        }
        let Some((chip, reg)) = Self::qemu_register(port) else {
            return false;
        };
        let registers = &mut registers[chip];
        let selected = usize::from(value & 3);
        let bit = 1 << selected;
        let set = value & 4 != 0;
        match reg {
            0..=7 => {
                let channel = &mut registers.channels[reg >> 1];
                let base = if reg & 1 == 0 {
                    &mut channel.base_address
                } else {
                    &mut channel.base_count
                };
                if registers.next_access_high {
                    *base = (*base & 0xFF) | (u16::from(value) << 8);
                    channel.initial_byte_address =
                        i32::from(channel.base_address) << registers.controller.address_shift();
                    channel.transferred_bytes = 0;
                } else {
                    *base = (*base & 0xFF00) | u16::from(value);
                }
                registers.next_access_high = !registers.next_access_high;
            }
            8 if value & !4 == 0 => registers.command = value,
            9 => {
                let status = &mut native[chip].status_reg;
                *status &= !(bit | (bit << 4));
                if set {
                    *status |= bit << 4;
                }
            }
            10 => {
                if set {
                    registers.mask |= bit;
                } else {
                    registers.mask &= !bit;
                }
            }
            11 => registers.channels[selected].mode = value,
            12 => registers.next_access_high = false,
            13 => Self::clear_qemu_controller(registers, &mut native[chip]),
            14 => registers.mask = 0,
            15 => registers.mask = value,
            _ => return false,
        }
        matches!(reg, 8..=10 | 13..=15)
    }

    fn qemu_floppy_requested(&self) -> bool {
        use crate::iodev::floppy::DMA_CHANNEL;

        // The pinned PC routes its floppy directly to channel 2. Unconnected
        // channels still report software requests in the status registers.
        let Some([registers, _]) = self.qemu_registers.as_ref() else {
            return false;
        };
        registers.command & 4 == 0
            && registers.mask & (1 << DMA_CHANNEL) == 0
            && self.s[0].status_reg & (1 << (DMA_CHANNEL + 4)) != 0
            && self.s[0].drq[DMA_CHANNEL]
    }

    fn update_qemu_hrq(&mut self) {
        self.hrq_request = Some(self.qemu_floppy_requested());
    }

    fn raise_qemu_hlda(
        &mut self,
        mem: &mut BxMemC,
        floppy: Option<&mut crate::iodev::floppy::FloppyController>,
    ) {
        use crate::iodev::floppy::{DMA_CHANNEL, DmaTransfer};

        self.hrq_request = Some(false);
        let Some(floppy) = floppy.filter(|device| device.dma_requested()) else {
            return;
        };
        if !self.qemu_floppy_requested() {
            return;
        }
        let Some([registers, _]) = self.qemu_registers.as_mut() else {
            return;
        };
        let channel = &mut registers.channels[DMA_CHANNEL];
        let count = u32::from(channel.base_count) + 1;
        let range = floppy.dma_range();
        let end = range.end.min(count);
        let base = (u64::from(channel.high_page & 0x7F) << 24)
            | (u64::from(channel.page) << 16)
            | (channel.initial_byte_address as u64);
        let verify = channel.mode & 0x0C == 0;
        let decrement = channel.mode & 0x20 != 0;
        let direction = floppy.dma_direction();
        let start = if decrement {
            base.checked_sub(u64::from(end))
        } else {
            base.checked_add(u64::from(range.start))
        };
        let len = end.saturating_sub(range.start) as usize;
        if len == 0
            || (!verify
                && start.is_none_or(|start| {
                    mem.check_qemu_dma_ram(BxPhyAddress::new(start), len)
                        .is_err()
                }))
        {
            channel.transferred_bytes = 0;
            floppy.fail_dma();
            return;
        }

        let mut buffer = [0; BX_DMA_BUFFER_SIZE];
        let mut position = range.start;
        while position < end && floppy.dma_requested() {
            let sector_remaining = BX_DMA_BUFFER_SIZE - position as usize % BX_DMA_BUFFER_SIZE;
            let len = ((end - position) as usize).min(sector_remaining);
            let terminal = position + len as u32 == end;
            let bytes = &mut buffer[..len];
            let address = if decrement {
                base.wrapping_sub(u64::from(position) + len as u64)
            } else {
                base + u64::from(position)
            };
            if direction == DmaTransfer::FromMemory {
                if verify {
                    bytes.fill(0);
                } else {
                    if mem
                        .read_qemu_dma_ram(BxPhyAddress::new(address), bytes)
                        .is_err()
                    {
                        floppy.fail_dma();
                        break;
                    }
                    if decrement {
                        // QEMU's decrement read copies the second half of the
                        // block to the first in reverse order.
                        for index in 0..len / 2 {
                            bytes[index] = bytes[len - index - 1];
                        }
                    }
                }
            }
            let moved = floppy.dma_transfer(bytes, terminal, direction);
            if direction == DmaTransfer::ToMemory && !verify && moved != 0 {
                let address = if decrement {
                    address.wrapping_add((len - moved) as u64)
                } else {
                    address
                };
                if mem
                    .write_qemu_dma_ram(BxPhyAddress::new(address), &bytes[..moved])
                    .is_err()
                {
                    floppy.fail_dma();
                    break;
                }
            }
            if moved == 0 {
                break;
            }
            position += moved as u32;
        }
        let moved = position - range.start;
        channel.transferred_bytes = moved as i32;
        if moved == count {
            self.s[0].status_reg |= 1 << DMA_CHANNEL;
        }
    }
}

#[cfg(feature = "std")]
impl crate::snapshot::SnapshotSection for BxDmaC {
    type Fault = crate::snapshot::PcSnapshotFault;
    type Restored = ();

    const TAG: rusty_box_core::snap::SectionTag =
        rusty_box_core::snap::SectionTag::new(crate::snapshot::SEC_DMA);

    fn snapshot_len(&self) -> SnapResult<rusty_box_core::snap::SectionLength> {
        if self.uses_qemu_profile() {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Dma(
                crate::snapshot::DmaSnapshotFault::QemuProfile,
            )));
        }
        let len = (|| -> SnapResult<u64> {
            for controller in &self.s {
                validate_dma_controller(controller)?;
            }

            let channels = checked_snapshot_len_mul(4, 14)?;
            let controller = checked_snapshot_len_add(16, channels)?;
            let controllers = checked_snapshot_len_mul(2, controller)?;
            let prefix_and_controllers = checked_snapshot_len_add(4, controllers)?;
            let tail = if self.hrq_request.is_some() { 20 } else { 19 };
            Ok(checked_snapshot_len_add(prefix_and_controllers, tail)?)
        })()?;
        Ok(rusty_box_core::snap::SectionLength::new(len))
    }

    fn save<W: SnapWrite>(&self, writer: &mut W) -> SnapResult<(), W::Error> {
        self.snapshot_len()
            .map_err(crate::snapshot::SnapError::with_transport)?;
        writer.write_u32(SNAPSHOT_SECTION_VERSION)?;

        for controller in &self.s {
            save_dma_controller(writer, controller)?;
        }
        writer.write_bool(self.hlda)?;
        writer.write_bool(self.tc)?;
        writer.write_bytes(&self.ext_page_reg)?;
        writer.write_bool(self.hrq_request.is_some())?;
        if let Some(level) = self.hrq_request {
            writer.write_bool(level)?;
        }
        Ok(())
    }

    fn restore<R: SnapRead>(&mut self, reader: &mut R) -> SnapResult<(), R::Error> {
        if self.uses_qemu_profile() {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Dma(
                crate::snapshot::DmaSnapshotFault::QemuProfile,
            )));
        }
        if reader.read_u32()? != SNAPSHOT_SECTION_VERSION {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Dma(
                crate::snapshot::DmaSnapshotFault::UnsupportedDMASectionVersion,
            )));
        }

        let mut controllers = [Dma8237::new(), Dma8237::new()];
        for controller in &mut controllers {
            *controller = restore_dma_controller(reader)?;
        }
        let hlda = reader.read_bool()?;
        let tc = reader.read_bool()?;
        let mut ext_page_reg = [0u8; 16];
        reader.read_bytes(&mut ext_page_reg)?;
        let hrq_request = if reader.read_bool()? {
            Some(reader.read_bool()?)
        } else {
            None
        };

        for (controller_index, (saved, live)) in controllers.iter().zip(self.s.iter()).enumerate() {
            for (channel_index, (saved_channel, live_channel)) in
                saved.chan.iter().zip(live.chan.iter()).enumerate()
            {
                if saved_channel.used != live_channel.used {
                    let fault = if controller_index == 0 || channel_index != 0 {
                        crate::snapshot::DmaSnapshotFault::ChannelOwnershipMismatch
                    } else {
                        crate::snapshot::DmaSnapshotFault::CascadeOwnershipMismatch
                    };
                    return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Dma(
                        fault,
                    )));
                }
            }
        }

        // Handler registrations and memory/TLB pins are deliberately retained
        // from the live instance; only guest-visible controller registers move.
        self.s = controllers;
        self.hlda = hlda;
        self.tc = tc;
        self.ext_page_reg = ext_page_reg;
        self.hrq_request = hrq_request;
        Ok(())
    }
}

#[cfg(feature = "std")]
fn validate_dma_controller(controller: &Dma8237) -> SnapResult<()> {
    if controller.ctrl_disabled != (controller.command_reg & 0x04 != 0) {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Dma(
            crate::snapshot::DmaSnapshotFault::DisabledFlagDisagreesCommandRegister,
        )));
    }

    for channel in &controller.chan {
        if channel.mode.mode_type > DMA_MODE_CASCADE {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Dma(
                crate::snapshot::DmaSnapshotFault::TransferModeInvalid,
            )));
        }
        if channel.mode.transfer_type > 2 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Dma(
                crate::snapshot::DmaSnapshotFault::TransferTypeInvalid,
            )));
        }
    }
    Ok(())
}

#[cfg(feature = "std")]
fn save_dma_controller<W: SnapWrite>(
    writer: &mut W,
    controller: &Dma8237,
) -> SnapResult<(), W::Error> {
    validate_dma_controller(controller).map_err(crate::snapshot::SnapError::with_transport)?;
    for value in &controller.drq {
        writer.write_bool(*value)?;
    }
    for value in &controller.dack {
        writer.write_bool(*value)?;
    }
    for value in &controller.mask {
        writer.write_bool(*value)?;
    }
    writer.write_bool(controller.flip_flop)?;
    writer.write_u8(controller.status_reg)?;
    writer.write_u8(controller.command_reg)?;
    writer.write_bool(controller.ctrl_disabled)?;

    for channel in &controller.chan {
        writer.write_u8(channel.mode.mode_type)?;
        writer.write_bool(channel.mode.address_decrement)?;
        writer.write_bool(channel.mode.autoinit_enable)?;
        writer.write_u8(channel.mode.transfer_type)?;
        writer.write_u16(channel.base_address)?;
        writer.write_u16(channel.current_address)?;
        writer.write_u16(channel.base_count)?;
        writer.write_u16(channel.current_count)?;
        writer.write_u8(channel.page_reg)?;
        writer.write_bool(channel.used)?;
    }
    Ok(())
}

#[cfg(feature = "std")]
fn restore_dma_controller<R: SnapRead>(reader: &mut R) -> SnapResult<Dma8237, R::Error> {
    let mut controller = Dma8237::new();
    for value in &mut controller.drq {
        *value = reader.read_bool()?;
    }
    for value in &mut controller.dack {
        *value = reader.read_bool()?;
    }
    for value in &mut controller.mask {
        *value = reader.read_bool()?;
    }
    controller.flip_flop = reader.read_bool()?;
    controller.status_reg = reader.read_u8()?;
    controller.command_reg = reader.read_u8()?;
    controller.ctrl_disabled = reader.read_bool()?;

    for channel in &mut controller.chan {
        channel.mode.mode_type = reader.read_u8()?;
        channel.mode.address_decrement = reader.read_bool()?;
        channel.mode.autoinit_enable = reader.read_bool()?;
        channel.mode.transfer_type = reader.read_u8()?;
        channel.base_address = reader.read_u16()?;
        channel.current_address = reader.read_u16()?;
        channel.base_count = reader.read_u16()?;
        channel.current_count = reader.read_u16()?;
        channel.page_reg = reader.read_u8()?;
        channel.used = reader.read_bool()?;
    }
    validate_dma_controller(&controller).map_err(crate::snapshot::SnapError::with_transport)?;
    Ok(controller)
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::config::A20Mask;
    #[cfg(feature = "std")]
    use crate::snapshot::SnapshotSection;
    use crate::snapshot::{SnapError, SnapshotReader};

    #[test]
    fn test_dma_creation() {
        let dma = BxDmaC::new();
        assert_eq!(dma.s[0].mask, [true, true, true, true]);
        assert_eq!(dma.s[1].mask, [true, true, true, true]);
    }

    #[test]
    fn test_dma_init_cascade() {
        let mut dma = BxDmaC::new();
        dma.init();
        // Channel 4 (s[1].chan[0]) should be marked as used (cascade)
        assert!(dma.s[1].chan[0].used);
    }

    #[test]
    fn test_dma_reset_controller() {
        let mut dma = BxDmaC::new();
        dma.init();
        dma.s[0].mask = [false, false, false, false];
        dma.s[0].status_reg = 0xFF;
        dma.reset_controller(0);
        assert_eq!(dma.s[0].mask, [true, true, true, true]);
        assert_eq!(dma.s[0].status_reg, 0);
        assert!(!dma.s[0].ctrl_disabled);
    }

    #[test]
    fn test_dma_address_count_write_read() {
        let mut dma = BxDmaC::new();
        dma.init();

        // Write address for DMA1 channel 0 (port 0x00): low byte then high byte
        dma.write(IoPort::new(0x00), 0x34, 1); // low byte
        dma.write(IoPort::new(0x00), 0x12, 1); // high byte
        assert_eq!(dma.s[0].chan[0].base_address, 0x1234);
        assert_eq!(dma.s[0].chan[0].current_address, 0x1234);

        // Clear flip-flop, then read back
        dma.write(IoPort::new(0x0C), 0, 1); // clear flip-flop
        let lo = dma.read(IoPort::new(0x00), 1);
        let hi = dma.read(IoPort::new(0x00), 1);
        assert_eq!(lo, 0x34);
        assert_eq!(hi, 0x12);
    }

    #[test]
    fn test_dma_mode_register() {
        let mut dma = BxDmaC::new();
        dma.init();

        // Write mode for channel 2: single mode, read, autoinit, increment
        // Channel = 2 (bits 0-1)
        // Transfer type = 2 (read, bits 2-3)
        // Autoinit = 1 (bit 4)
        // Decrement = 0 (bit 5)
        // Mode type = 1 (single, bits 6-7)
        let mode_val = 0x02 | (0x02 << 2) | (0x01 << 4) | (0x01 << 6); // 0x5A
        dma.write(IoPort::new(0x0B), mode_val as u32, 1);

        assert_eq!(dma.s[0].chan[2].mode.mode_type, 1); // single
        assert_eq!(dma.s[0].chan[2].mode.transfer_type, 2); // read
        assert!(dma.s[0].chan[2].mode.autoinit_enable);
        assert!(!dma.s[0].chan[2].mode.address_decrement);
    }

    #[test]
    fn test_dma_status_register_read_clears_tc() {
        let mut dma = BxDmaC::new();
        dma.init();

        // Set some TC bits in status register
        dma.s[0].status_reg = 0xF5; // TC bits = 0x05, request bits = 0xF0
        let status = dma.read(IoPort::new(0x08), 1);
        assert_eq!(status, 0xF5);
        // Lower 4 bits (TC) should be cleared after read
        assert_eq!(dma.s[0].status_reg, 0xF0);
    }

    #[test]
    fn test_dma_page_registers() {
        let mut dma = BxDmaC::new();
        dma.init();

        // Write page register for DMA1 channel 2 (port 0x81)
        dma.write(IoPort::new(0x81), 0x56, 1);
        assert_eq!(dma.s[0].chan[2].page_reg, 0x56);
        assert_eq!(dma.read(IoPort::new(0x81), 1), 0x56);

        // Write page register for DMA1 channel 0 (port 0x87)
        dma.write(IoPort::new(0x87), 0xAB, 1);
        assert_eq!(dma.s[0].chan[0].page_reg, 0xAB);
        assert_eq!(dma.read(IoPort::new(0x87), 1), 0xAB);
    }

    #[test]
    fn test_dma_mask_register() {
        let mut dma = BxDmaC::new();
        dma.init();

        // Clear all masks
        dma.write(IoPort::new(0x0E), 0, 1);
        assert_eq!(dma.s[0].mask, [false, false, false, false]);

        // Set mask for channel 1
        dma.write(IoPort::new(0x0A), 0x05, 1); // channel 1, set mask (bit 2 set)
        assert!(dma.s[0].mask[1]);
        assert!(!dma.s[0].mask[0]);

        // Write all mask bits
        dma.write(IoPort::new(0x0F), 0x0A, 1); // mask channels 1 and 3
        assert!(!dma.s[0].mask[0]);
        assert!(dma.s[0].mask[1]);
        assert!(!dma.s[0].mask[2]);
        assert!(dma.s[0].mask[3]);

        // Read all mask bits (undocumented)
        let mask_val = dma.read(IoPort::new(0x0F), 1);
        assert_eq!(mask_val & 0x0F, 0x0A);
        assert_eq!(mask_val & 0xF0, 0xF0); // upper nibble always 0xF0
    }

    #[test]
    fn test_dma_extra_page_registers() {
        let mut dma = BxDmaC::new();
        dma.init();

        dma.write(IoPort::new(0x80), 0x42, 1);
        assert_eq!(dma.ext_page_reg[0], 0x42);
        assert_eq!(dma.read(IoPort::new(0x80), 1), 0x42);

        dma.write(IoPort::new(0x84), 0x99, 1);
        assert_eq!(dma.ext_page_reg[4], 0x99);
        assert_eq!(dma.read(IoPort::new(0x84), 1), 0x99);
    }

    #[test]
    fn test_dma_get_tc() {
        let dma = BxDmaC::new();
        assert!(!dma.get_tc());
    }

    #[test]
    fn dma_wide_write_uses_lsb_and_0x0b_word_splits() {
        // Bochs dma.cc write: a multi-byte write to a non-0x0B register is
        // processed using its LSB, not dropped (the ports register with mask 7).
        let mut dma = BxDmaC::new();
        // 16-bit OUT to the single-mask register: LSB 0x06 => channel 2, mask set.
        dma.write(IoPort::new(0x0A), 0xFF06, 2);
        assert!(
            dma.s[0].mask[2],
            "wide write must apply the LSB (channel 2 masked), not drop it"
        );

        // The 0x0B word write still splits into two byte writes: low byte to the
        // mode register, high byte to the flip/flop-clear (0x0C).
        let mut dma = BxDmaC::new();
        dma.write(IoPort::new(0x0B), 0x0058, 2);
        // low byte 0x58 => channel 0, mode_type=(0x58>>6)&3=1.
        assert_eq!(dma.s[0].chan[0].mode.mode_type, 1);
    }

    #[test]
    fn test_dma_register_channel() {
        let mut dma = BxDmaC::new();
        dma.init();

        fn dummy_read(_data: &[u8], _maxlen: u16) -> u16 {
            0
        }
        fn dummy_write(_data: &mut [u8], _maxlen: u16) -> u16 {
            0
        }

        assert!(dma.register_dma8_channel(2, dummy_read, dummy_write, "floppy"));
        assert!(dma.s[0].chan[2].used);

        // Trying to register again should fail
        assert!(!dma.register_dma8_channel(2, dummy_read, dummy_write, "floppy2"));

        // Unregister
        assert!(dma.unregister_dma_channel(2));
        assert!(!dma.s[0].chan[2].used);
    }

    #[test]
    fn dma_snapshot_preserves_state_but_rejects_handler_ownership_change() {
        let mut source = BxDmaC::new();
        source.init();
        source.s[0].chan[0].current_address = 0x1234;
        source.s[0].chan[0].current_count = 0x5678;
        let mut saved = Vec::new();
        source.save(&mut saved).unwrap();

        let mut restored = BxDmaC::new();
        restored.init();
        let mut reader = SnapshotReader::new(saved.as_slice(), saved.len() as u64).unwrap();
        restored.restore(&mut reader).unwrap();
        reader.finish_exact().unwrap();
        assert_eq!(restored.s[0].chan[0].current_address, 0x1234);
        assert_eq!(restored.s[0].chan[0].current_count, 0x5678);

        const FIRST_CHANNEL_USED_OFFSET: usize = 4 + 16 + 13;
        saved[FIRST_CHANNEL_USED_OFFSET] = 1;
        let mut target = BxDmaC::new();
        target.init();
        let mut reader = SnapshotReader::new(saved.as_slice(), saved.len() as u64).unwrap();
        let error = target.restore(&mut reader).unwrap_err();
        assert!(
            matches!(error, SnapError::Rejected(_)),
            "a rejected device state names what was wrong: {error:?}"
        );
        assert!(error.to_string().contains("ownership"));
    }
    #[test]
    fn control_hrq_files_level_requests() {
        // Bochs dma.cc control_HRQ: DMA2 raises set_HRQ(1) for a pending
        // unmasked DRQ and set_HRQ(0) once no DRQ remains; DMA1 propagates
        // through the channel-4 cascade.
        fn dma_write(_data: &mut [u8], _maxlen: u16) -> u16 {
            0
        }
        fn dma_read(_data: &[u8], _maxlen: u16) -> u16 {
            0
        }

        let mut dma = BxDmaC::new();
        dma.init();
        assert!(dma.register_dma8_channel(2, dma_read, dma_write, "hrq test"));
        dma.s[0].mask[2] = false;
        dma.s[1].mask[0] = false;
        dma.s[0].chan[2].mode.mode_type = DMA_MODE_SINGLE;

        dma.set_drq(2, true);
        assert_eq!(dma.take_hrq_request(), Some(true));
        assert_eq!(dma.take_hrq_request(), None, "request must drain once");

        dma.set_drq(2, false);
        assert_eq!(dma.take_hrq_request(), Some(false));

        // A disabled DMA2 files nothing (Bochs dma.cc control_HRQ early
        // return on ctrl_disabled).
        dma.s[1].ctrl_disabled = true;
        dma.set_drq(2, true);
        assert_eq!(dma.take_hrq_request(), None);
    }

    #[test]
    fn legacy_dma_swapped_block_round_trip_and_smc() {
        use crate::memory::{BxMemC, BxMemoryStubC};

        fn dma_write(data: &mut [u8], maxlen: u16) -> u16 {
            let payload = [0xD1, 0xA5, 0x5E, 0x33];
            let len = payload.len().min(maxlen as usize);
            data[..len].copy_from_slice(&payload[..len]);
            len as u16
        }
        fn dma_read(_data: &[u8], _maxlen: u16) -> u16 {
            0
        }

        const MIB: usize = 1024 * 1024;
        let mut memory = BxMemC::new(
            BxMemoryStubC::create_and_init(4 * MIB, MIB, MIB).expect("swapped memory"),
            false,
        );
        memory.set_a20_mask(A20Mask::OPEN);
        memory.smc_mark_icache_mask(BxPhyAddress::new(2 * MIB as u64), u32::MAX);
        let before_smc = memory.smc_seq_next();

        let mut dma = BxDmaC::new();
        dma.init();
        assert!(dma.register_dma8_channel(2, dma_read, dma_write, "phase1 test"));
        dma.s[0].mask[2] = false;
        dma.s[1].mask[0] = false;
        dma.s[0].chan[2].page_reg = 0x20;
        dma.s[0].chan[2].current_count = 3;
        dma.s[0].chan[2].mode.transfer_type = 1;
        dma.set_drq(2, true);

        dma.raise_hlda(
            &mut memory,
            #[cfg(feature = "qemu-state")]
            None,
        );

        let mut received = [0; 4];
        assert_eq!(
            memory
                .read_ram(BxPhyAddress::new(2 * MIB as u64), &mut received)
                .unwrap(),
            4
        );
        assert_eq!(received, [0xD1, 0xA5, 0x5E, 0x33]);
        assert!(
            memory.smc_seq_next() > before_smc,
            "legacy DMA must stamp the exact guest write"
        );
    }
}
