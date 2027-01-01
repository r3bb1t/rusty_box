#![allow(unused_variables)]
//! PIIX3 PCI IDE Controller with Bus Master DMA
//!
//! Matches Bochs `iodev/pci_ide.cc` (459 lines) + `pci_ide.h` (84 lines).
//!
//! Implements:
//! - PCI IDE controller (PIIX3) — bus 0, device 1, function 1
//! - Bus Master DMA registers at configurable I/O base (BAR4)
//! - Two IDE channels (primary and secondary)
//! - BM-DMA command, status, and descriptor table pointer registers
//! - Physical Region Descriptor (PRD) table processing
//! - Timer-driven DMA transfers (Bochs pci_ide.cc)

use rusty_box_devices::api::IoLen;
use rusty_box_devices::pci::{
    ConfigAccess, ConfigOffset, ConfigRead, ConfigValue, DevFn, PciDeviceNumber, PciFunctionNumber,
};

use super::IoPort;
#[cfg(feature = "std")]
use crate::{
    pc_system::{BxPcSystemC, TimerOwner},
    snapshot::{
        SnapError, SnapRead, SnapResult, SnapWrite, bounds, checked_snapshot_len_add,
        checked_snapshot_len_mul,
    },
};

#[cfg(feature = "std")]
const PCI_IDE_SNAPSHOT_IDENTITY_BYTES: [usize; 9] = [0, 1, 2, 3, 8, 9, 10, 11, 0x0E];

#[cfg(feature = "std")]
fn validate_pci_ide_snapshot_identity(
    saved: &[u8; PCI_CONF_SIZE],
    live: &[u8; PCI_CONF_SIZE],
) -> SnapResult<()> {
    for index in PCI_IDE_SNAPSHOT_IDENTITY_BYTES {
        if saved[index] != live[index] {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::PciIde(crate::snapshot::PciIdeSnapshotFault::PCIIDEIdentityDoesNotMatchLiveConfiguration)));
        }
    }
    Ok(())
}

#[cfg(feature = "std")]
#[derive(Clone, Copy)]
struct BmDmaSnapshotState {
    cmd_ssbm: bool,
    cmd_rwcon: bool,
    status: u8,
    dtpr: u32,
    prd_current: u32,
    buffer_top: usize,
    buffer_idx: usize,
    data_ready: bool,
    timer_index: Option<usize>,
}
/// What a PIIX3 IDE config-space write asks the machine to do. BAR4, the
/// 16-port BM-DMA I/O window, is the controller's only relocatable resource,
/// and the controller cannot move its own port registrations.
///
/// Bochs applies this inline in `bx_pci_ide_c::pci_write_handler` (pci_ide.cc)
/// via `DEV_register_ioread_handler_range`; here the I/O bus lives outside the
/// device, so the request travels back as data.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PciIdeWriteEffects {
    pub bmdma_base_changed: bool,
}

/// PCI configuration space size
const PCI_CONF_SIZE: usize = 256;

/// BM-DMA I/O mask for the 16-port register block.
/// Bochs: bmdma_iomask[16] (pci_ide.cc)
const BMDMA_IOMASK: [u8; 16] = [1, 0, 1, 0, 4, 0, 0, 0, 1, 0, 1, 0, 4, 0, 0, 0];
const QEMU_BMDMA_IOMASK: [u8; 16] = [1, 0, 1, 0, 7, 3, 3, 1, 1, 0, 1, 0, 7, 3, 3, 1];

fn prdt_access(register: u8, width: u8) -> Option<(u8, u32)> {
    let bytes = IoLen::from_bytes(width)?.bytes();
    (register + bytes <= 8).then(|| ((register - 4) * 8, u32::MAX >> ((4 - bytes) * 8)))
}

/// BM-DMA buffer size per channel (128 KB)
const BMDMA_BUFFER_SIZE: usize = 0x20000;

/// BM-DMA channel state.
/// Bochs: pci_ide.h
pub struct BmDmaChannel {
    /// Start/Stop Bus Master (bit 0 of command register)
    pub cmd_ssbm: bool,
    /// Read/Write Control (bit 3 of command register): true = read (device→memory)
    pub cmd_rwcon: bool,
    /// Status register (bit 0=active, bit 2=IRQ, bits 5-6=simplex)
    pub status: u8,
    /// Descriptor Table Pointer Register (PRD list base address)
    pub dtpr: u32,
    /// Current PRD being processed
    pub prd_current: u32,
    /// DMA data buffer (128 KB)
    pub buffer: [u8; BMDMA_BUFFER_SIZE],
    /// Buffer write pointer offset
    pub buffer_top: usize,
    /// Buffer read pointer offset
    pub buffer_idx: usize,
    /// Data ready flag (set when disk has data for DMA transfer)
    pub data_ready: bool,
    /// Timer handle for pc_system (Bochs pci_ide.h)
    pub timer_index: Option<usize>,
}

impl core::fmt::Debug for BmDmaChannel {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BmDmaChannel")
            .field("cmd_ssbm", &self.cmd_ssbm)
            .field("cmd_rwcon", &self.cmd_rwcon)
            .field("status", &self.status)
            .field("dtpr", &self.dtpr)
            .field("prd_current", &self.prd_current)
            .field("buffer", &format_args!("[u8; {}]", self.buffer.len()))
            .field("buffer_top", &self.buffer_top)
            .field("buffer_idx", &self.buffer_idx)
            .field("data_ready", &self.data_ready)
            .field("timer_index", &self.timer_index)
            .finish()
    }
}

impl BmDmaChannel {
    fn new() -> Self {
        Self {
            cmd_ssbm: false,
            cmd_rwcon: false,
            status: 0,
            dtpr: 0,
            prd_current: 0,
            buffer: [0u8; BMDMA_BUFFER_SIZE],
            buffer_top: 0,
            buffer_idx: 0,
            data_ready: false,
            timer_index: None,
        }
    }

    fn reset(&mut self) {
        self.cmd_ssbm = false;
        self.cmd_rwcon = false;
        self.status = 0;
        self.dtpr = 0;
        self.prd_current = 0;
        self.buffer_top = 0;
        self.buffer_idx = 0;
        self.data_ready = false;
    }
}

/// PIIX3 PCI IDE controller.
/// Bochs: bx_pci_ide_c (pci_ide.h, pci_ide.cc)
#[derive(Debug)]
pub struct BxPciIde {
    #[cfg(feature = "qemu-state")]
    qemu_mode: bool,
    /// PCI configuration space (256 bytes)
    pub pci_conf: [u8; PCI_CONF_SIZE],

    /// BM-DMA state for 2 channels (primary and secondary)
    pub bmdma: [BmDmaChannel; 2],

    /// BAR4 I/O base address (BM-DMA registers)
    pub bmdma_base: u32,

    /// Deferred one-shot timer arm request per channel, in microseconds.
    /// Set by the BM-DMA command-register write (Bochs pci_ide.cc write:
    /// `bx_pc_system.activate_timer(timer_index, 1, 0)`); drained by the
    /// emulator loop, which owns `BxPcSystemC`. The I/O dispatch path has no
    /// pc_system access, so the arm is deferred by at most one CPU batch.
    pub(crate) pending_timer_arm: [Option<u32>; 2],
}

/// Desired BAR4 mapping decoded from a snapshot.
///
/// The snapshot codec intentionally leaves `bmdma_base` unchanged while
/// decoding so the parent can atomically relocate handlers from the captured
/// live range to this desired range.
#[cfg(feature = "std")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PciIdeSnapshotTopology {
    pub(crate) bmdma_base: u32,
}

#[cfg(feature = "std")]
fn write_bmdma_snapshot_state<W: SnapWrite>(
    writer: &mut W,
    state: &BmDmaChannel,
) -> SnapResult<(), W::Error> {
    writer.write_bool(state.cmd_ssbm)?;
    writer.write_bool(state.cmd_rwcon)?;
    writer.write_u8(state.status)?;
    writer.write_u32(state.dtpr)?;
    writer.write_u32(state.prd_current)?;
    writer.write_u64(u64::try_from(state.buffer_top).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::PciIde(
            crate::snapshot::PciIdeSnapshotFault::BMDMABufferTopDoesNotFitU64,
        ))
    })?)?;
    writer.write_u64(u64::try_from(state.buffer_idx).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::PciIde(
            crate::snapshot::PciIdeSnapshotFault::BMDMABufferIndexDoesNotFitU64,
        ))
    })?)?;
    writer.write_bool(state.data_ready)?;
    writer.write_bool(state.timer_index.is_some())?;
    Ok(writer.write_u32(match state.timer_index {
        Some(handle) => u32::try_from(handle).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::PciIde(
                crate::snapshot::PciIdeSnapshotFault::BMDMATimerHandleDoesNotFitU32,
            ))
        })?,
        None => 0,
    })?)
}

#[cfg(feature = "std")]
fn read_bmdma_snapshot_state<R: SnapRead>(
    reader: &mut R,
) -> SnapResult<BmDmaSnapshotState, R::Error> {
    let cmd_ssbm = reader.read_bool()?;
    let cmd_rwcon = reader.read_bool()?;
    let status = reader.read_u8()?;
    let dtpr = reader.read_u32()?;
    let prd_current = reader.read_u32()?;
    let buffer_top = reader.read_len(rusty_box_core::snap::LengthLimit::new(BMDMA_BUFFER_SIZE))?;
    let buffer_idx = reader.read_len(rusty_box_core::snap::LengthLimit::new(BMDMA_BUFFER_SIZE))?;
    let data_ready = reader.read_bool()?;
    let has_timer = reader.read_bool()?;
    let raw_timer = reader.read_u32()?;
    let timer_index = if has_timer {
        let timer_index = usize::try_from(raw_timer).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::PciIde(
                crate::snapshot::PciIdeSnapshotFault::BMDMATimerHandleDoesNotFitUsize,
            ))
        })?;
        if timer_index >= crate::pc_system::BX_MAX_TIMERS {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::PciIde(
                    crate::snapshot::PciIdeSnapshotFault::BMDMATimerHandleOutsideSchedulerCapacity,
                ),
            ));
        }
        Some(timer_index)
    } else {
        if raw_timer != 0 {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::PciIde(
                    crate::snapshot::PciIdeSnapshotFault::AbsentBMDMATimerHandleNonzeroValue,
                ),
            ));
        }
        None
    };

    Ok(BmDmaSnapshotState {
        cmd_ssbm,
        cmd_rwcon,
        status,
        dtpr,
        prd_current,
        buffer_top,
        buffer_idx,
        data_ready,
        timer_index,
    })
}

#[cfg(feature = "std")]
fn validate_bmdma_snapshot_state(state: &BmDmaSnapshotState) -> SnapResult<()> {
    if (state.status & !0x67) != 0 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::PciIde(
                crate::snapshot::PciIdeSnapshotFault::BMDMAStatusContainsReservedBits,
            ),
        ));
    }
    if ((state.status & 0x01) != 0) != state.cmd_ssbm {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::PciIde(
                crate::snapshot::PciIdeSnapshotFault::BMDMAActiveStatusDoesNotMatchCommandState,
            ),
        ));
    }
    if (state.dtpr & 0x03) != 0 || (state.prd_current & 0x03) != 0 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::PciIde(
                crate::snapshot::PciIdeSnapshotFault::BMDMAPRDPointerNotDwordAligned,
            ),
        ));
    }
    if state.buffer_idx > state.buffer_top || state.buffer_top > BMDMA_BUFFER_SIZE {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::PciIde(
                crate::snapshot::PciIdeSnapshotFault::BMDMABufferCursorsAreOutsideFixedBuffer,
            ),
        ));
    }
    Ok(())
}

#[cfg(feature = "std")]
fn validate_pending_bmdma_timer(request: Option<u32>) -> SnapResult<()> {
    if matches!(request, Some(delay) if delay != 1) {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::PciIde(
                crate::snapshot::PciIdeSnapshotFault::BMDMADeferredTimerRequestDelayInvalid,
            ),
        ));
    }
    Ok(())
}

#[cfg(feature = "std")]
fn write_pending_bmdma_timer<W: SnapWrite>(
    writer: &mut W,
    owner: u8,
    request: Option<u32>,
) -> SnapResult<(), W::Error> {
    validate_pending_bmdma_timer(request).map_err(crate::snapshot::SnapError::with_transport)?;
    writer.write_u8(owner)?;
    writer.write_bool(request.is_some())?;
    Ok(writer.write_u32(request.unwrap_or(0))?)
}

#[cfg(feature = "std")]
fn read_pending_bmdma_timer<R: SnapRead>(
    reader: &mut R,
    expected_owner: u8,
) -> SnapResult<Option<u32>, R::Error> {
    if reader.read_u8()? != expected_owner {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::PciIde(
                crate::snapshot::PciIdeSnapshotFault::BMDMADeferredTimerRequestWrongOwner,
            ),
        ));
    }
    let present = reader.read_bool()?;
    let delay = reader.read_u32()?;
    if !present && delay != 0 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::PciIde(
                crate::snapshot::PciIdeSnapshotFault::AbsentBMDMADeferredTimerRequestNonzeroDelay,
            ),
        ));
    }
    if present && delay != 1 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::PciIde(
                crate::snapshot::PciIdeSnapshotFault::BMDMADeferredTimerRequestDelayInvalid,
            ),
        ));
    }
    Ok(present.then_some(delay))
}

impl Default for BxPciIde {
    fn default() -> Self {
        Self::new()
    }
}

impl BxPciIde {
    /// Create a new PCI IDE controller.
    /// Bochs: bx_pci_ide_c::init() (pci_ide.cc)
    pub fn new() -> Self {
        let mut ide = Self {
            pci_conf: [0; PCI_CONF_SIZE],
            bmdma: [BmDmaChannel::new(), BmDmaChannel::new()],
            bmdma_base: 0,
            #[cfg(feature = "qemu-state")]
            qemu_mode: false,
            pending_timer_arm: [None; 2],
        };
        ide.init_pci_conf();
        ide
    }

    /// Initialize PCI configuration space with PIIX3 IDE identity.
    /// Bochs: init_pci_conf(0x8086, 0x7010, 0x00, 0x010180, 0x00, 0) (pci_ide.cc)
    fn init_pci_conf(&mut self) {
        // Vendor ID: Intel (0x8086)
        self.pci_conf[0x00] = 0x86;
        self.pci_conf[0x01] = 0x80;
        // Device ID: PIIX3 IDE (0x7010)
        self.pci_conf[0x02] = 0x10;
        self.pci_conf[0x03] = 0x70;
        // Revision: 0x00
        self.pci_conf[0x08] = 0x00;
        // Class code 0x010180: IDE controller, ISA-compatible, bus-master
        // capable (prog-if 0x80). Bochs pci_ide.cc init_pci_conf(0x8086,
        // 0x7010, 0x00, 0x010180, 0x00, 0).
        self.pci_conf[0x09] = 0x80;
        self.pci_conf[0x0A] = 0x01;
        self.pci_conf[0x0B] = 0x01;
        // Header type: single function (but shared with ISA bridge)
        self.pci_conf[0x0E] = 0x00;
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn activate_qemu_config(&mut self, config: &[u8; PCI_CONF_SIZE]) {
        self.qemu_mode = true;
        self.pci_conf = *config;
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

    #[cfg(feature = "qemu-state")]
    pub(super) const fn qemu_bus_master_enabled(&self) -> bool {
        self.pci_conf[4] & 4 != 0
    }

    pub(crate) fn qemu_bmdma_base(config: &[u8; PCI_CONF_SIZE]) -> Option<IoPort> {
        let base = Self::encoded_bmdma_base(config);
        let base = u16::try_from(base).ok()?;
        (base != 0 && config[4] & 1 != 0).then(|| IoPort::new(base))
    }

    fn encoded_bmdma_base(config: &[u8; PCI_CONF_SIZE]) -> u32 {
        u32::from_le_bytes([config[0x20], config[0x21], config[0x22], config[0x23]]) & !0xF
    }

    /// Reset the PCI IDE controller.
    /// Bochs: bx_pci_ide_c::reset() (pci_ide.cc)
    pub fn reset(&mut self) {
        self.pci_conf[0x04] = 0x01; // I/O space enabled (no bus master until DMA works)
        self.pci_conf[0x06] = 0x80;
        self.pci_conf[0x07] = 0x02;
        // IDE timing registers (pci_ide.cc)
        self.pci_conf[0x40] = 0x00;
        self.pci_conf[0x41] = 0x80; // Channel 0 enabled
        self.pci_conf[0x42] = 0x00;
        self.pci_conf[0x43] = 0x80; // Channel 1 enabled
        self.pci_conf[0x44] = 0x00;

        // BAR4 (pci_conf[0x20..0x24]) and bmdma_base are NOT reset: BAR
        // assignments persist across reset, matching Bochs where reset()
        // leaves pci_bar[] untouched (pci_ide.cc reset).
        if self.qemu_mode() {
            self.pci_conf[0x04] = 0;
            self.pci_conf[0x20..0x24].copy_from_slice(&1_u32.to_le_bytes());
            self.bmdma_base = 0;
        }

        // Reset BM-DMA state
        for ch in self.bmdma.iter_mut() {
            ch.reset();
        }
        self.pending_timer_arm = [None; 2];
    }

    /// Check if BM-DMA is present (BAR4 configured).
    /// Bochs: bx_pci_ide_c::bmdma_present() (pci_ide.cc)
    pub fn bmdma_present(&self) -> bool {
        self.bmdma_base > 0
    }

    /// Signal that data is ready for DMA transfer on a channel.
    /// Bochs: bx_pci_ide_c::bmdma_start_transfer() (pci_ide.cc)
    pub fn bmdma_start_transfer(&mut self, channel: u8) {
        if channel < 2 {
            let index = usize::from(channel);
            self.bmdma[index].data_ready = true;
            if self.qemu_mode() && self.bmdma[index].status & 1 != 0 {
                self.pending_timer_arm[index] = Some(1);
            }
        }
    }

    /// Set IRQ pending bit in BM-DMA status register.
    /// Bochs: bx_pci_ide_c::bmdma_set_irq() (pci_ide.cc)
    pub fn bmdma_set_irq(&mut self, channel: u8) {
        if (channel as usize) < 2 {
            self.bmdma[channel as usize].status |= 0x04;
        }
    }

    /// Drain a deferred one-shot timer arm request (microseconds) for a
    /// channel. Set by the BM-DMA command-register write; the emulator loop
    /// (which owns `BxPcSystemC`) drains it and activates the channel timer.
    /// Timer id for a bus-master channel, offset past the four seek timers so
    /// both halves of the IDE controller share one id space.
    #[inline]
    pub(crate) const fn bmdma_timer_local(channel: usize) -> u16 {
        (4 + channel) as u16
    }

    /// Arm the bus-master callbacks this access produced. Tick-denominated:
    /// Bochs pci_ide.cc schedules the engine one tick out, and routing that
    /// through microseconds would round it away.
    pub(crate) fn drain_bmdma_timers(&mut self, ctx: &mut rusty_box_devices::api::DeviceCtx<'_>) {
        for channel in 0..2usize {
            if let Some(delay_ticks) = self.take_pending_timer_arm(channel) {
                ctx.timers.arm_oneshot_ticks(
                    rusty_box_devices::api::TimerKey {
                        device: rusty_box_devices::api::DeviceKind::Ide,
                        local: Self::bmdma_timer_local(channel),
                    },
                    u64::from(delay_ticks),
                );
            }
        }
    }

    pub(crate) fn take_pending_timer_arm(&mut self, channel: usize) -> Option<u32> {
        if channel < 2 {
            self.pending_timer_arm[channel].take()
        } else {
            None
        }
    }

    // ─── BM-DMA I/O Read ─────────────────────────────────────────────────

    /// Read from BM-DMA register space.
    /// Bochs: bx_pci_ide_c::read() (pci_ide.cc)
    pub fn bmdma_read(&self, port: IoPort, io_len: u8) -> u32 {
        if self.bmdma_base == 0 {
            return 0xFFFF_FFFF;
        }
        let offset = u32::from(port.get()).wrapping_sub(self.bmdma_base) as u8;
        let channel = (offset >> 3) as usize;
        let reg = offset & 0x07;

        if channel >= 2 {
            return 0xFFFF_FFFF;
        }

        match reg {
            // Command register (pci_ide.cc)
            0x00 => {
                let value = (self.bmdma[channel].cmd_ssbm as u32)
                    | ((self.bmdma[channel].cmd_rwcon as u32) << 3);
                tracing::trace!("BM-DMA read command ch={}, val={:#04x}", channel, value);
                value
            }
            // Status register (pci_ide.cc)
            0x02 => {
                let value = self.bmdma[channel].status as u32;
                tracing::trace!("BM-DMA read status ch={}, val={:#04x}", channel, value);
                value
            }
            // Descriptor Table Pointer (pci_ide.cc)
            0x04..=0x07 if self.qemu_mode() => prdt_access(reg, io_len)
                .map_or(u32::MAX, |(shift, mask)| {
                    (self.bmdma[channel].dtpr >> shift) & mask
                }),
            0x04 => {
                let value = self.bmdma[channel].dtpr;
                tracing::trace!("BM-DMA read DTPR ch={}, val={:#010x}", channel, value);
                value
            }
            _ => 0xFFFF_FFFF,
        }
    }

    // ─── BM-DMA I/O Write ────────────────────────────────────────────────

    /// Write to BM-DMA register space.
    /// Bochs: bx_pci_ide_c::write() (pci_ide.cc)
    pub fn bmdma_write(&mut self, port: IoPort, value: u32, io_len: u8) {
        if self.bmdma_base == 0 {
            return;
        }
        let offset = u32::from(port.get()).wrapping_sub(self.bmdma_base) as u8;
        let channel = (offset >> 3) as usize;
        let reg = offset & 0x07;

        if channel >= 2 {
            return;
        }

        match reg {
            // Command register (pci_ide.cc)
            0x00 => {
                tracing::trace!("BM-DMA write command ch={}, val={:#04x}", channel, value);
                self.bmdma[channel].cmd_rwcon = (value >> 3) & 1 != 0;
                if (value & 0x01 != 0) && !self.bmdma[channel].cmd_ssbm {
                    // Start DMA — Bochs pci_ide.cc
                    self.bmdma[channel].cmd_ssbm = true;
                    self.bmdma[channel].status |= 0x01;
                    self.bmdma[channel].prd_current = self.bmdma[channel].dtpr;
                    self.bmdma[channel].buffer_top = 0;
                    self.bmdma[channel].buffer_idx = 0;
                    tracing::debug!(
                        "BM-DMA start ch={}, DTPR={:#010x}, rwcon={}",
                        channel,
                        self.bmdma[channel].dtpr,
                        if self.bmdma[channel].cmd_rwcon {
                            "read"
                        } else {
                            "write"
                        },
                    );
                    // Bochs pci_ide.cc write:
                    // bx_pc_system.activate_timer(timer_index, 1, 0).
                    // Deferred: the emulator loop drains this and arms the
                    // one-shot (I/O dispatch has no pc_system access).
                    if !self.qemu_mode() || self.bmdma[channel].data_ready {
                        self.pending_timer_arm[channel] = Some(1);
                    }
                } else if (value & 0x01 == 0) && self.bmdma[channel].cmd_ssbm {
                    // Stop DMA — Bochs pci_ide.cc
                    self.bmdma[channel].cmd_ssbm = false;
                    self.bmdma[channel].status &= !0x01;
                    if self.qemu_mode() {
                        // QEMU keeps the ATA callback queued when no backend
                        // transfer has started. Starting again can release it.
                        self.pending_timer_arm[channel] = None;
                    } else {
                        self.bmdma[channel].data_ready = false;
                    }
                    tracing::debug!("BM-DMA stop ch={}", channel);
                }
            }
            // Status register — write (pci_ide.cc)
            0x02 => {
                tracing::trace!("BM-DMA write status ch={}, val={:#04x}", channel, value);
                // Bits 5-6 (simplex): writable
                // Bit 0 (active): read-only (preserved)
                // Bits 1-2 (error/IRQ): write-1-to-clear
                self.bmdma[channel].status = ((value as u8) & 0x60)
                    | (self.bmdma[channel].status & 0x01)
                    | (self.bmdma[channel].status & (!(value as u8) & 0x06));
            }
            // Descriptor Table Pointer (pci_ide.cc)
            0x04..=0x07 if self.qemu_mode() => {
                if let Some((shift, mask)) = prdt_access(reg, io_len) {
                    let dtpr = &mut self.bmdma[channel].dtpr;
                    *dtpr = ((*dtpr & !(mask << shift)) | ((value & mask) << shift)) & !3;
                }
            }
            0x04 => {
                self.bmdma[channel].dtpr = value & 0xFFFF_FFFC; // aligned to 4 bytes
                tracing::trace!(
                    "BM-DMA write DTPR ch={}, val={:#010x}",
                    channel,
                    self.bmdma[channel].dtpr
                );
            }
            _ => {}
        }
    }

    /// Get the I/O access mask for a BM-DMA register offset.
    pub fn bmdma_io_mask(&self, offset: u8) -> u8 {
        let masks = if self.qemu_mode() {
            &QEMU_BMDMA_IOMASK
        } else {
            &BMDMA_IOMASK
        };
        masks.get(usize::from(offset)).copied().unwrap_or(0)
    }
}

// ─── PCI Configuration Space ─────────────────────────────────────────────

impl rusty_box_devices::pci::PciDevice for BxPciIde {
    type WriteEffects = PciIdeWriteEffects;

    const DEVFUNC: DevFn = DevFn::new(PciDeviceNumber::ONE, PciFunctionNumber::ONE);

    /// Write to PCI configuration space.
    /// Bochs: bx_pci_ide_c::pci_write_handler() (pci_ide.cc)
    #[inline(never)]
    fn pci_write(&mut self, offset: ConfigOffset, value: ConfigValue) -> PciIdeWriteEffects {
        let address = offset.get();
        let io_len = value.width().bytes();
        let mut value = value.bits();
        // BAR0-BAR3 and reserved 0x24..0x40 are read-only (Bochs pci_ide.cc
        // pci_write_handler skips 0x10..0x20 and 0x24..0x40; BAR4 at
        // 0x20..0x24 IS writable — the 16-port BM-DMA I/O BAR).
        if (0x10..0x20).contains(&address) || (address > 0x23 && address < 0x40) {
            return PciIdeWriteEffects::default();
        }

        // BAR4 size probe: a full-dword write of >= 0xfffffff0 must read back
        // the size mask for the 16-port I/O BAR. Bochs devices.cc
        // pci_write_handler_common (generic BAR sizing for init_bar_io(4, 16)).
        const BAR4_SIZE: u32 = 16;
        let is_bar4 = (0x20..0x24).contains(&address);
        let mut probe = false;
        if is_bar4 && value >= 0xFFFF_FFF0 {
            value = (value & !(BAR4_SIZE - 1)) | 0x01; // I/O-space type bit
            probe = true;
        }

        let mut bar4_written = false;
        let mut command_written = false;
        for i in 0..io_len as usize {
            let addr = address as usize + i;
            if addr >= PCI_CONF_SIZE {
                break;
            }
            let mut value8 = ((value >> (i * 8)) & 0xFF) as u8;
            let oldval = self.pci_conf[addr];

            match addr {
                // Status registers — read-only (pci_ide.cc)
                0x05 | 0x06 => {}
                // Command register (pci_ide.cc): I/O enable + bus master only
                0x04 => {
                    self.pci_conf[addr] = value8 & 0x05;
                    command_written = self.pci_conf[addr] != oldval;
                }
                // BAR4 low byte: keep the I/O-space type bit (Bochs
                // devices.cc pci_write_handler_common BAR type preservation).
                0x20 => {
                    value8 = (value8 & 0xF0) | 0x01;
                    if value8 != oldval {
                        bar4_written = true;
                    }
                    self.pci_conf[addr] = value8;
                }
                // BAR4 upper bytes: stored verbatim
                0x21..=0x23 => {
                    if value8 != oldval {
                        bar4_written = true;
                    }
                    self.pci_conf[addr] = value8;
                }
                // Default: store (pci_ide.cc)
                _ => {
                    self.pci_conf[addr] = value8;
                }
            }
        }

        let desired_base = if self.qemu_mode() && (bar4_written || command_written) {
            // QEMU recomputes I/O decode after either PCI_COMMAND or BAR4
            // changes. A sizing probe cannot map outside the x86 port space.
            Some(Self::qemu_bmdma_base(&self.pci_conf).map_or(0, |base| u32::from(base.get())))
        } else if bar4_written && !probe {
            // Default Bochs behavior leaves the live mapping on a size probe.
            Some(Self::encoded_bmdma_base(&self.pci_conf))
        } else {
            None
        };
        let changed = desired_base.filter(|base| *base != self.bmdma_base);
        if let Some(base) = changed {
            self.bmdma_base = base;
            tracing::debug!("PCI IDE: new BM-DMA base address: {base:#06x}");
        }

        PciIdeWriteEffects {
            bmdma_base_changed: changed.is_some(),
        }
    }

    /// Read from PCI configuration space.
    fn pci_read(&self, access: ConfigAccess) -> ConfigRead {
        ConfigRead::Value(access.read(&self.pci_conf))
    }
}

impl BxPciIde {
    /// Exact byte count for this controller's contribution to the combined
    /// PCI payload. The enclosing PCI codec owns the section-version prefix.
    #[cfg(feature = "std")]
    pub(crate) fn snapshot_v3_body_len(&self) -> SnapResult<u64> {
        let config_len = u64::try_from(PCI_CONF_SIZE).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::PciIde(
                crate::snapshot::PciIdeSnapshotFault::PCIIDEConfigSizeDoesNotFitU64,
            ))
        })?;
        let mut channel_state_len = checked_snapshot_len_add(1, 1)?;
        channel_state_len = checked_snapshot_len_add(channel_state_len, 1)?;
        channel_state_len = checked_snapshot_len_add(channel_state_len, 4)?;
        channel_state_len = checked_snapshot_len_add(channel_state_len, 4)?;
        channel_state_len = checked_snapshot_len_add(channel_state_len, 8)?;
        channel_state_len = checked_snapshot_len_add(channel_state_len, 8)?;
        channel_state_len = checked_snapshot_len_add(channel_state_len, 1)?;
        channel_state_len = checked_snapshot_len_add(channel_state_len, 1)?;
        channel_state_len = checked_snapshot_len_add(channel_state_len, 4)?;
        let pending_request_len = checked_snapshot_len_add(2, 4)?;
        let per_channel_len = checked_snapshot_len_add(channel_state_len, pending_request_len)?;
        let channels_len = checked_snapshot_len_mul(2, per_channel_len)?;
        let buffer_len = checked_snapshot_len_mul(
            2,
            u64::try_from(BMDMA_BUFFER_SIZE).map_err(|_| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::PciIde(
                    crate::snapshot::PciIdeSnapshotFault::BMDMABufferSizeDoesNotFitU64,
                ))
            })?,
        )?;
        let mut len = checked_snapshot_len_add(config_len, 4)?;
        len = checked_snapshot_len_add(len, channels_len)?;
        len = checked_snapshot_len_add(len, buffer_len)?;
        if len > bounds::MAX_SNAPSHOT_SECTION_LEN {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::PciIde(
                    crate::snapshot::PciIdeSnapshotFault::PCIIDEBodyExceedsSectionBound,
                ),
            ));
        }
        Ok(len)
    }

    /// Stream PCI IDE state, including both fixed BM-DMA bounce buffers.
    #[cfg(feature = "std")]
    pub(crate) fn save_snapshot_v3_body<W: SnapWrite>(
        &self,
        writer: &mut W,
    ) -> SnapResult<(), W::Error> {
        writer.write_bytes(&self.pci_conf)?;
        writer.write_u32(self.bmdma_base)?;
        for channel in &self.bmdma {
            write_bmdma_snapshot_state(writer, channel)?;
        }
        write_pending_bmdma_timer(writer, 0, self.pending_timer_arm[0])?;
        write_pending_bmdma_timer(writer, 1, self.pending_timer_arm[1])?;
        for channel in &self.bmdma {
            writer.write_bytes(&channel.buffer)?;
        }
        Ok(())
    }

    /// Decode PCI IDE state without modifying the currently registered BM-DMA
    /// I/O base. The parent atomically relocates that live range to the
    /// returned desired base only after all snapshot sections validate.
    #[cfg(feature = "std")]
    pub(crate) fn restore_snapshot_v3_body<R: SnapRead>(
        &mut self,
        reader: &mut R,
    ) -> SnapResult<PciIdeSnapshotTopology, R::Error> {
        let mut pci_conf = [0u8; PCI_CONF_SIZE];
        reader.read_bytes(&mut pci_conf)?;
        let desired_bmdma_base = reader.read_u32()?;
        let bmdma_state = [
            read_bmdma_snapshot_state(reader)?,
            read_bmdma_snapshot_state(reader)?,
        ];
        let pending_timer_arm = [
            read_pending_bmdma_timer(reader, 0)?,
            read_pending_bmdma_timer(reader, 1)?,
        ];

        validate_pci_ide_snapshot_identity(&pci_conf, &self.pci_conf)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        if (desired_bmdma_base & 0x0F) != 0 {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::PciIde(
                    crate::snapshot::PciIdeSnapshotFault::PCIIDEBAR4BaseNot16ByteAligned,
                ),
            ));
        }
        let bar4_low = pci_conf[0x20] & 0x0F;
        if (desired_bmdma_base != 0 && bar4_low != 0x01)
            || (desired_bmdma_base == 0 && bar4_low != 0 && bar4_low != 0x01)
        {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::PciIde(
                    crate::snapshot::PciIdeSnapshotFault::PCIIDEBAR4EncodingInvalid,
                ),
            ));
        }
        for state in &bmdma_state {
            validate_bmdma_snapshot_state(state)
                .map_err(crate::snapshot::SnapError::with_transport)?;
        }
        if let (Some(first), Some(second)) =
            (bmdma_state[0].timer_index, bmdma_state[1].timer_index)
        {
            if first == second {
                return Err(SnapError::Rejected(
                    crate::snapshot::PcSnapshotFault::PciIde(
                        crate::snapshot::PciIdeSnapshotFault::PCIIDEChannelsShareTimerHandle,
                    ),
                ));
            }
        }

        // All scalar state has validated. Fixed buffers are deliberately read
        // directly from the section into their live fixed-capacity storage;
        // a later I/O error therefore makes the instance non-resumable.
        self.pci_conf = pci_conf;
        for (channel, state) in self.bmdma.iter_mut().zip(bmdma_state) {
            channel.cmd_ssbm = state.cmd_ssbm;
            channel.cmd_rwcon = state.cmd_rwcon;
            channel.status = state.status;
            channel.dtpr = state.dtpr;
            channel.prd_current = state.prd_current;
            channel.buffer_top = state.buffer_top;
            channel.buffer_idx = state.buffer_idx;
            channel.data_ready = state.data_ready;
            channel.timer_index = state.timer_index;
        }
        self.pending_timer_arm = pending_timer_arm;
        for channel in &mut self.bmdma {
            reader.read_bytes(&mut channel.buffer)?;
        }

        Ok(PciIdeSnapshotTopology {
            bmdma_base: desired_bmdma_base,
        })
    }

    /// Validate decoded timer handles against the already-restored scheduler.
    /// No callback registration or timer activation occurs here.
    #[cfg(feature = "std")]
    pub(crate) fn validate_snapshot_v3_timer_owners(
        &self,
        pc_system: &BxPcSystemC,
    ) -> SnapResult<()> {
        for (channel, owner) in self
            .bmdma
            .iter()
            .zip([TimerOwner::PciIdeCh0, TimerOwner::PciIdeCh1])
        {
            if let Some(handle) = channel.timer_index {
                pc_system.validate_timer_handle_owner(handle, owner)?;
            }
        }
        Ok(())
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use rusty_box_devices::pci::PciDevice;

    use super::*;
    #[cfg(feature = "std")]
    use crate::snapshot::SnapshotReader;

    #[test]
    fn test_pci_ide_new() {
        let ide = BxPciIde::new();
        // Vendor: Intel
        assert_eq!(ide.pci_conf[0x00], 0x86);
        assert_eq!(ide.pci_conf[0x01], 0x80);
        // Device: PIIX3 IDE
        assert_eq!(ide.pci_conf[0x02], 0x10);
        assert_eq!(ide.pci_conf[0x03], 0x70);
        // Class: IDE controller
        assert_eq!(ide.pci_conf[0x0B], 0x01);
        assert_eq!(ide.pci_conf[0x0A], 0x01);
        // DMA base not set
        assert_eq!(ide.bmdma_base, 0);
    }

    #[cfg(feature = "qemu-state")]
    #[test]
    fn qemu_bus_master_stop_preserves_the_waiting_disk_command() {
        let mut ide = BxPciIde::new();
        let config = ide.pci_conf;
        ide.activate_qemu_config(&config);
        ide.bmdma_base = 0xC000;
        let command = IoPort::new(0xC000);

        ide.bmdma_start_transfer(0);
        assert_eq!(ide.take_pending_timer_arm(0), None);
        ide.bmdma_write(command, 9, 1);
        ide.bmdma_write(command, 8, 1);
        assert_eq!(ide.take_pending_timer_arm(0), None);
        assert!(ide.bmdma[0].data_ready);
        assert_eq!(ide.bmdma[0].status & 1, 0);
        ide.bmdma_write(command, 9, 1);
        assert_eq!(ide.take_pending_timer_arm(0), Some(1));
    }

    #[cfg(feature = "qemu-state")]
    #[test]
    fn qemu_prdt_writes_update_only_the_addressed_bytes() {
        let mut ide = BxPciIde::new();
        let config = ide.pci_conf;
        ide.activate_qemu_config(&config);
        ide.bmdma_base = 0xC000;
        let pointer = IoPort::new(0xC004);
        let upper_word = IoPort::new(0xC006);
        let top_byte = IoPort::new(0xC007);

        ide.bmdma_write(pointer, 0x3456_7800, 4);
        ide.bmdma_write(pointer, 0x4413, 2);
        ide.bmdma_write(top_byte, 0x9A, 1);
        assert_eq!(ide.bmdma_read(pointer, 4), 0x9A56_4410);
        assert_eq!(ide.bmdma_read(upper_word, 2), 0x9A56);
        assert_eq!(ide.bmdma_read(top_byte, 1), 0x9A);
    }

    #[test]
    fn test_pci_ide_reset() {
        let mut ide = BxPciIde::new();
        ide.bmdma[0].cmd_ssbm = true;
        ide.bmdma[0].status = 0xFF;
        ide.reset();
        assert!(!ide.bmdma[0].cmd_ssbm);
        assert_eq!(ide.bmdma[0].status, 0);
        assert_eq!(ide.pci_conf[0x04], 0x01); // I/O enabled
        assert_eq!(ide.pci_conf[0x41], 0x80); // Channel 0 enabled
    }

    #[test]
    fn test_bmdma_status_write_clear() {
        let mut ide = BxPciIde::new();
        ide.bmdma_base = 0xC000;
        ide.bmdma[0].status = 0x05; // active + IRQ pending

        // Write 1 to bit 2 (IRQ) to clear it, but active (bit 0) is preserved
        ide.bmdma_write(IoPort::new(0xC002), 0x04, 1);
        assert_eq!(ide.bmdma[0].status, 0x01); // active preserved, IRQ cleared
    }

    #[test]
    fn test_bmdma_dtpr_alignment() {
        let mut ide = BxPciIde::new();
        ide.bmdma_base = 0xC000;
        ide.bmdma_write(IoPort::new(0xC004), 0xDEADBEEF, 4);
        // Low 2 bits should be masked
        assert_eq!(ide.bmdma[0].dtpr, 0xDEADBEEC);
    }

    #[test]
    fn test_bar4_pci_write_commits_base() {
        let mut ide = BxPciIde::new();
        ide.reset();
        // BIOS assigns the 16-port I/O BAR (Bochs init_bar_io(4, 16, ...)).
        let effects = ide.pci_write(ConfigOffset::new(0x20), ConfigValue::Dword(0x0000C001));
        assert!(effects.bmdma_base_changed);
        assert_eq!(ide.bmdma_base, 0xC000);
        assert!(ide.bmdma_present());
        // Low nibble keeps the I/O-space type bit.
        assert_eq!(ide.pci_conf[0x20] & 0x0F, 0x01);
    }

    #[test]
    fn test_bar4_size_probe_never_commits() {
        let mut ide = BxPciIde::new();
        ide.reset();
        // Size probe: full-ones write must read back the 16-port size mask
        // and must NOT move the committed base.
        let effects = ide.pci_write(ConfigOffset::new(0x20), ConfigValue::Dword(0xFFFF_FFFF));
        assert!(!effects.bmdma_base_changed);
        assert_eq!(ide.bmdma_base, 0);
        assert_eq!(
            ide.pci_read(ConfigAccess::new(ConfigOffset::new(0x20), IoLen::Dword))
                .bus_bits(),
            0xFFFF_FFF1
        );
        // The real base write right after the probe commits normally.
        let effects = ide.pci_write(ConfigOffset::new(0x20), ConfigValue::Dword(0x0000C001));
        assert!(effects.bmdma_base_changed);
        assert_eq!(ide.bmdma_base, 0xC000);
    }

    #[test]
    fn test_bar4_base_survives_reset() {
        let mut ide = BxPciIde::new();
        ide.reset();
        assert!(
            ide.pci_write(ConfigOffset::new(0x20), ConfigValue::Dword(0x0000C001))
                .bmdma_base_changed
        );
        ide.reset();
        // Bochs pci_ide.cc reset() leaves BAR assignments untouched.
        assert_eq!(ide.bmdma_base, 0xC000);
        assert!(ide.bmdma_present());
    }

    #[test]
    fn test_prog_if_advertises_bus_master() {
        let ide = BxPciIde::new();
        // Class code 0x010180 — prog-if bit 7 (bus master capable). Linux
        // ata_piix only probes BAR4 when this bit is set.
        assert_eq!(ide.pci_conf[0x09], 0x80);
        assert_eq!(ide.pci_conf[0x0A], 0x01);
        assert_eq!(ide.pci_conf[0x0B], 0x01);
    }

    #[test]
    fn test_bmdma_start_stop() {
        let mut ide = BxPciIde::new();
        ide.bmdma_base = 0xC000;
        ide.bmdma[0].dtpr = 0x1000;

        // Start DMA — requests the deferred 1 us one-shot timer arm
        // (Bochs pci_ide.cc write: activate_timer(timer_index, 1, 0)).
        ide.bmdma_write(IoPort::new(0xC000), 0x01, 1);
        assert!(ide.bmdma[0].cmd_ssbm);
        assert_eq!(ide.bmdma[0].status & 0x01, 0x01);
        assert_eq!(ide.bmdma[0].prd_current, 0x1000);
        assert_eq!(ide.take_pending_timer_arm(0), Some(1));
        assert_eq!(ide.take_pending_timer_arm(0), None); // drained

        // Stop DMA
        ide.bmdma_write(IoPort::new(0xC000), 0x00, 1);
        assert!(!ide.bmdma[0].cmd_ssbm);
        assert_eq!(ide.bmdma[0].status & 0x01, 0x00);
        assert!(!ide.bmdma[0].data_ready);
    }

    #[cfg(feature = "std")]
    #[test]
    fn pci_ide_snapshot_resumes_mid_bmdma_transfer() {
        let mut ide = BxPciIde::new();
        assert!(
            ide.pci_write(ConfigOffset::new(0x20), ConfigValue::Dword(0x0000_C001))
                .bmdma_base_changed
        );
        ide.bmdma_write(IoPort::new(0xC004), 0x0000_1200, 4);
        ide.bmdma_write(IoPort::new(0xC000), 0x09, 1);
        let channel = &mut ide.bmdma[0];
        channel.status |= 0x04;
        channel.prd_current = 0x0000_1240;
        channel.buffer_top = 64;
        channel.buffer_idx = 20;
        channel.data_ready = true;
        for (index, byte) in channel.buffer[..64].iter_mut().enumerate() {
            *byte = index as u8 ^ 0x5A;
        }

        let saved_len = ide.snapshot_v3_body_len().unwrap();
        let mut saved = Vec::with_capacity(saved_len as usize);
        ide.save_snapshot_v3_body(&mut saved).unwrap();
        assert_eq!(saved.len() as u64, saved_len);

        ide.bmdma_base = 0xD000;
        let channel = &mut ide.bmdma[0];
        channel.cmd_ssbm = false;
        channel.cmd_rwcon = false;
        channel.status = 0;
        channel.dtpr = 0;
        channel.prd_current = 0;
        channel.buffer_top = 0;
        channel.buffer_idx = 0;
        channel.data_ready = false;
        channel.buffer[..64].fill(0);
        ide.pending_timer_arm = [None; 2];

        let mut reader = SnapshotReader::new(saved.as_slice(), saved.len() as u64).unwrap();
        let topology = ide.restore_snapshot_v3_body(&mut reader).unwrap();
        reader.finish_exact().unwrap();

        assert_eq!(topology.bmdma_base, 0xC000);
        assert_eq!(ide.bmdma_base, 0xD000);
        assert_eq!(ide.bmdma_read(IoPort::new(0xD000), 1), 0x09);
        assert_eq!(ide.bmdma_read(IoPort::new(0xD002), 1), 0x05);
        assert_eq!(ide.bmdma_read(IoPort::new(0xD004), 4), 0x0000_1200);
        let channel = &ide.bmdma[0];
        assert_eq!(channel.prd_current, 0x0000_1240);
        assert_eq!((channel.buffer_top, channel.buffer_idx), (64, 20));
        assert!(channel.data_ready);
        for (index, &byte) in channel.buffer[..64].iter().enumerate() {
            assert_eq!(byte, index as u8 ^ 0x5A);
        }
        assert_eq!(ide.take_pending_timer_arm(0), Some(1));
    }
}
