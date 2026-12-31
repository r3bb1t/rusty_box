//! I/O APIC (82093AA) — Interrupt Redirection and Routing
//!
//! This module implements the Intel 82093AA I/O Advanced Programmable Interrupt
//! Controller. The I/O APIC receives interrupt signals from I/O devices and
//! routes them to Local APICs based on a programmable redirection table.
//!
//! ## MMIO Interface
//!
//! The I/O APIC is accessed through a memory-mapped register window at its
//! base address (default 0xFEC00000):
//!
//! - Offset 0x00: IOREGSEL — Index register (selects which internal register
//!   to access through the data register)
//! - Offset 0x10: IOWIN — Data register (read/write the register selected by
//!   IOREGSEL)
//!
//! ## Internal Registers (accessed via IOREGSEL/IOWIN)
//!
//! - 0x00: IOAPIC ID
//! - 0x01: IOAPIC Version
//! - 0x02: IOAPIC Arbitration ID
//! - 0x10-0x3F: I/O Redirection Table (24 entries, each 64 bits = 2 registers)
//!
//! ## Bochs Reference
//!
//! Ported from `cpp_orig/bochs/iodev/ioapic.cc` (370 lines) and
//! `cpp_orig/bochs/iodev/ioapic.h` (117 lines).

#[cfg(feature = "qemu-state")]
use rusty_box_devices::api::IrqLine;
use rusty_box_devices::api::WindowOffset;

use super::irq::ServiceRequest;
use crate::config::BxPhyAddress;
use crate::memory::BxMemC;
#[cfg(feature = "qemu-state")]
use crate::qemu_state::{IoApicRestoreFault, IoApicState};
#[cfg(feature = "std")]
use crate::snapshot::{
    SNAPSHOT_SECTION_VERSION, SnapError, SnapRead, SnapResult, SnapWrite, bounds,
    checked_snapshot_len_add, checked_snapshot_len_mul,
};

// ---------------------------------------------------------------------------
// Constants — matching Bochs ioapic.h
// ---------------------------------------------------------------------------

/// Base MMIO address for the I/O APIC (Intel 82093AA default).
/// Bochs: `#define BX_IOAPIC_BASE_ADDR (0xfec00000)` (ioapic.cc)
const IOAPIC_BASE_ADDR: u32 = 0xFEC0_0000;

/// Every byte the PIIX3 can route to the I/O APIC. Its six-bit selector moves
/// a 4 KiB window in 1 KiB steps, so the window can span two pages.
pub(crate) const IOAPIC_ROUTABLE_RANGE: core::ops::RangeInclusive<u64> =
    IOAPIC_BASE_ADDR as u64..=IOAPIC_BASE_ADDR as u64 + (0x3F << 10) + 0xFFF;

/// Number of interrupt input pins on the 82093AA.
/// Bochs: `#define BX_IOAPIC_NUM_PINS (0x18)` (ioapic.h)
pub const IOAPIC_NUM_PINS: usize = 0x18; // 24
/// Deferred APIC-bus deliveries only exist because the Rust device path cannot
/// always hold LAPIC references when Bochs would call the bus synchronously.
const IOAPIC_PENDING_DELIVERY_CAPACITY: usize = 256;

/// Version register value.
/// Low byte = APIC version (0x11 for 82093AA).
/// Bits [23:16] = maximum redirection entry index (NUM_PINS - 1).
/// Bochs: `const Bit32u BX_IOAPIC_VERSION_ID = (((BX_IOAPIC_NUM_PINS - 1) << 16) | 0x11)`
/// (ioapic.h)
const IOAPIC_VERSION_ID: u32 = ((IOAPIC_NUM_PINS as u32 - 1) << 16) | 0x11;
const QEMU_IOAPIC_VERSION_ID: u32 = ((IOAPIC_NUM_PINS as u32 - 1) << 16) | 0x20;

/// Default APIC ID assigned to the I/O APIC.
/// Bochs: `#define BX_IOAPIC_DEFAULT_ID (BX_SMP_PROCESSORS)` (ioapic.cc)
/// For a single-processor system, the I/O APIC gets ID 1.
const IOAPIC_DEFAULT_ID: u32 = 1;

/// APIC ID mask.
/// Rusty Box enables xAPIC-style IDs for SMP, matching Bochs
/// `apic_id_mask = 0xff` when `simulate_xapic` is true.
const APIC_ID_MASK: u32 = 0xFF;
const QEMU_APIC_ID_MASK: u32 = 0xF;

/// MMIO region size (4KB page).
const IOAPIC_MMIO_SIZE: u32 = 0x1000;

/// Redirect entry default: masked, all other bits zero.
/// Bochs: `bx_io_redirect_entry_t(): hi(0), lo(0x10000) {}` (ioapic.h)
const REDIRECT_ENTRY_DEFAULT_LO: u32 = 0x0001_0000;

/// Mask applied when writing the low 32 bits of a redirect entry.
/// Preserves read-only bits (delivery status bit 12, remote IRR bit 14).
/// Bochs: `lo = val_lo_part & 0xffffafff` (ioapic.h)
const REDIRECT_LO_WRITE_MASK: u32 = 0xFFFF_AFFF;

// ---------------------------------------------------------------------------
// IOREGSEL register indices
// ---------------------------------------------------------------------------

/// IOREGSEL value for APIC ID register.
const IOREGSEL_ID: u32 = 0x00;

/// IOREGSEL value for version register.
const IOREGSEL_VERSION: u32 = 0x01;

/// IOREGSEL value for arbitration ID register.
const IOREGSEL_ARB_ID: u32 = 0x02;

/// First IOREGSEL value for the redirection table.
/// Entry N: low word = 0x10 + 2*N, high word = 0x11 + 2*N.
const IOREGSEL_REDTBL_BASE: u32 = 0x10;

// ---------------------------------------------------------------------------
// Delivery mode (bits [10:8] of redirect entry low word)
// ---------------------------------------------------------------------------

/// Interrupt delivery mode from the I/O redirection table.
/// Bochs: `entry->delivery_mode()` returns `(lo >> 8) & 7` (ioapic.h)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IoApicDeliveryMode {
    /// Deliver to the INTR signal of all destination processors.
    Fixed = 0,
    /// Deliver to the processor with the lowest interrupt priority.
    LowPriority = 1,
    /// System Management Interrupt — vector field ignored.
    Smi = 2,
    /// Reserved.
    Reserved3 = 3,
    /// Non-Maskable Interrupt — vector field ignored.
    Nmi = 4,
    /// INIT level de-assert — vector field ignored.
    Init = 5,
    /// Reserved.
    Reserved6 = 6,
    /// External interrupt (PIC-compatible) — vector read from PIC via INTA cycle.
    /// Bochs: `if (entry->delivery_mode() == 7) vector = DEV_pic_iac()` (ioapic.cc)
    ExtInt = 7,
}

impl IoApicDeliveryMode {
    /// Convert a 3-bit raw value to a delivery mode.
    pub fn from_raw(val: u8) -> Self {
        match val & 0x07 {
            0 => Self::Fixed,
            1 => Self::LowPriority,
            2 => Self::Smi,
            3 => Self::Reserved3,
            4 => Self::Nmi,
            5 => Self::Init,
            6 => Self::Reserved6,
            7 => Self::ExtInt,
            _ => unreachable!("delivery mode 3-bit field cannot exceed 7"),
        }
    }
}

// ---------------------------------------------------------------------------
// I/O Redirection Table Entry (64-bit, split hi/lo)
// ---------------------------------------------------------------------------

/// A single I/O redirection table entry.
///
/// Each entry is 64 bits wide, stored as two 32-bit registers (lo and hi).
///
/// ## Low 32 bits (lo) layout:
/// - Bits `[7:0]`   — Interrupt vector
/// - Bits `[10:8]`  — Delivery mode (see [`IoApicDeliveryMode`])
/// - Bit  11      — Destination mode (0 = physical, 1 = logical)
/// - Bit  12      — Delivery status (read-only: 0 = idle, 1 = send pending)
/// - Bit  13      — Pin polarity (0 = active high, 1 = active low)
/// - Bit  14      — Remote IRR (read-only for level-triggered)
/// - Bit  15      — Trigger mode (0 = edge, 1 = level)
/// - Bit  16      — Mask (1 = masked/disabled)
///
/// ## High 32 bits (hi) layout:
/// - Bits `[31:24]` — Destination APIC ID (or logical destination)
///
/// Bochs: `class bx_io_redirect_entry_t` (ioapic.h)
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct IoRedirectEntry {
    lo: u32,
    hi: u32,
}

impl Default for IoRedirectEntry {
    /// Reset state: masked, all other fields zero.
    /// Bochs: `bx_io_redirect_entry_t(): hi(0), lo(0x10000) {}` (ioapic.h)
    fn default() -> Self {
        Self {
            lo: REDIRECT_ENTRY_DEFAULT_LO,
            hi: 0,
        }
    }
}

impl IoRedirectEntry {
    #[cfg(feature = "qemu-state")]
    pub(crate) const fn from_encoded(raw: u64) -> Self {
        Self {
            lo: raw as u32,
            hi: (raw >> 32) as u32,
        }
    }

    // -- Accessors matching Bochs ioapic.h --

    /// Destination APIC ID (bits `[31:24]` of hi word).
    /// Bochs: `Bit8u destination() const { return (Bit8u)(hi >> 24); }` (ioapic.h)
    pub fn destination(&self) -> u8 {
        (self.hi >> 24) as u8
    }

    /// Whether the entry is masked (bit 16 of lo word).
    /// Bochs: `bool is_masked() const { return (bool)((lo >> 16) & 1); }` (ioapic.h)
    pub fn is_masked(&self) -> bool {
        (self.lo >> 16) & 1 != 0
    }

    /// Trigger mode (0 = edge, 1 = level). Bit 15 of lo word.
    /// Bochs: `Bit8u trigger_mode() const { return (Bit8u)((lo >> 15) & 1); }` (ioapic.h)
    pub fn trigger_mode(&self) -> u8 {
        ((self.lo >> 15) & 1) as u8
    }

    /// Remote IRR flag (bit 14, read-only). Set when LAPIC accepts level-triggered
    /// interrupt; cleared when EOI is received.
    /// Bochs: `bool remote_irr() const { return (bool)((lo >> 14) & 1); }` (ioapic.h)
    pub fn remote_irr(&self) -> bool {
        (self.lo >> 14) & 1 != 0
    }

    /// Pin polarity (0 = active high, 1 = active low). Bit 13.
    /// Bochs: `Bit8u pin_polarity() const { return (Bit8u)((lo >> 13) & 1); }` (ioapic.h)
    pub fn pin_polarity(&self) -> u8 {
        ((self.lo >> 13) & 1) as u8
    }

    /// Delivery status (bit 12, read-only). 1 = send pending.
    /// Bochs: `bool delivery_status() const { return (bool)((lo >> 12) & 1); }` (ioapic.h)
    pub fn delivery_status(&self) -> bool {
        (self.lo >> 12) & 1 != 0
    }

    /// Destination mode (bit 11). 0 = physical, 1 = logical.
    /// Bochs: `Bit8u destination_mode() const { return (Bit8u)((lo >> 11) & 1); }` (ioapic.h)
    pub fn destination_mode(&self) -> u8 {
        ((self.lo >> 11) & 1) as u8
    }

    /// Delivery mode (bits `[10:8]`).
    /// Bochs: `Bit8u delivery_mode() const { return (Bit8u)((lo >> 8) & 7); }` (ioapic.h)
    pub fn delivery_mode(&self) -> u8 {
        ((self.lo >> 8) & 7) as u8
    }

    /// Interrupt vector (bits `[7:0]`).
    /// Bochs: `Bit8u vector() const { return (Bit8u)(lo & 0xff); }` (ioapic.h)
    pub fn vector(&self) -> u8 {
        (self.lo & 0xFF) as u8
    }

    // -- Mutators matching Bochs ioapic.h --

    /// Set delivery status bit (bit 12).
    /// Bochs: `void set_delivery_status() { lo |= (1<<12); }` (ioapic.h)
    pub fn set_delivery_status(&mut self) {
        self.lo |= 1 << 12;
    }

    /// Clear delivery status bit (bit 12).
    /// Bochs: `void clear_delivery_status() { lo &= ~(1<<12); }` (ioapic.h)
    pub fn clear_delivery_status(&mut self) {
        self.lo &= !(1 << 12);
    }

    /// Set remote IRR bit (bit 14).
    /// Bochs: `void set_remote_irr() { lo |= (1<<14); }` (ioapic.h)
    pub fn set_remote_irr(&mut self) {
        self.lo |= 1 << 14;
    }

    /// Clear remote IRR bit (bit 14).
    /// Bochs: `void clear_remote_irr() { lo &= ~(1<<14); }` (ioapic.h)
    pub fn clear_remote_irr(&mut self) {
        self.lo &= !(1 << 14);
    }

    /// Get low 32-bit register value.
    /// Bochs: `Bit32u get_lo_part() const { return lo; }` (ioapic.h)
    pub fn get_lo_part(&self) -> u32 {
        self.lo
    }

    /// Get high 32-bit register value.
    /// Bochs: `Bit32u get_hi_part() const { return hi; }` (ioapic.h)
    pub fn get_hi_part(&self) -> u32 {
        self.hi
    }

    /// Write the low 32-bit register, masking read-only bits.
    /// Bochs: `void set_lo_part(Bit32u val) { lo = val & 0xffffafff; }` (ioapic.h)
    pub fn set_lo_part(&mut self, value: u32) {
        self.lo = value & REDIRECT_LO_WRITE_MASK;
    }

    /// Write the high 32-bit register (destination field).
    /// Bochs: `void set_hi_part(Bit32u val) { hi = val; }` (ioapic.h)
    pub fn set_hi_part(&mut self, value: u32) {
        self.hi = value;
    }
}

// ---------------------------------------------------------------------------
// I/O APIC Device
// ---------------------------------------------------------------------------

/// 82093AA I/O Advanced Programmable Interrupt Controller.
///
/// The I/O APIC provides multi-processor interrupt management by routing
/// external interrupt signals to one or more Local APICs. It contains a
/// 24-entry I/O Redirection Table that programs the routing for each
/// interrupt input pin.
///
/// Bochs: `class bx_ioapic_c` (ioapic.h)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingIoApicDelivery {
    pub(crate) pin: u8,
    pub(crate) vector: u8,
    pub(crate) delivery_mode: u8,
    pub(crate) trigger_mode: u8,
    pub(crate) dest: u32,
    pub(crate) dest_mode: u8,
    pub(crate) needs_pic_iac: bool,
}

const EMPTY_PENDING_DELIVERY: PendingIoApicDelivery = PendingIoApicDelivery {
    pin: 0,
    vector: 0,
    delivery_mode: 0,
    trigger_mode: 0,
    dest: 0,
    dest_mode: 0,
    needs_pic_iac: false,
};

#[derive(Debug)]
pub struct BxIoApic {
    /// QEMU's userspace 0x20 model, selected when activating its VMState.
    #[cfg(feature = "qemu-state")]
    qemu_mode: bool,

    /// Whether the I/O APIC MMIO is enabled.
    /// Bochs: `bool enabled` (ioapic.h)
    enabled: bool,

    /// Base MMIO address. Default 0xFEC00000.
    /// Bochs: `bx_phy_address base_addr` (ioapic.h)
    base_addr: u32,

    /// I/O APIC identification register (4-bit ID in bits [27:24] when read).
    /// Bochs: `Bit32u id` (ioapic.h)
    id: u32,

    /// I/O Register Select — selects which register to access via the data window.
    /// Bochs: `Bit32u ioregsel` (ioapic.h)
    ioregsel: u32,

    /// Input pin level state (1 bit per pin). Tracks the actual level of each pin.
    /// Bochs: `Bit32u intin` (ioapic.h)
    intin: u32,

    /// Interrupt Request Register. Bits are set when an interrupt is triggered
    /// on a pin, and cleared when the interrupt is delivered (edge) or EOI'd (level).
    /// Bochs: `Bit32u irr` (ioapic.h)
    irr: u32,

    /// I/O Redirection Table — 24 entries, one per interrupt input pin.
    /// Bochs: `bx_io_redirect_entry_t ioredtbl[BX_IOAPIC_NUM_PINS]` (ioapic.h)
    ioredtbl: [IoRedirectEntry; IOAPIC_NUM_PINS],

    /// Stuck interrupt delivery counter for diagnostics.
    /// Bochs: `static unsigned int stuck` (ioapic.cc) — moved to instance field.
    stuck_count: u32,

    /// Pending interrupt deliveries queued when LAPIC is not available.
    /// Bochs delivers synchronously; the fixed queue preserves those bus calls
    /// until the emulator can route them without allocating in no_std builds.
    pub(crate) pending_deliveries: [PendingIoApicDelivery; IOAPIC_PENDING_DELIVERY_CAPACITY],
    pub(crate) num_pending_deliveries: usize,
}

impl Default for BxIoApic {
    fn default() -> Self {
        Self::new()
    }
}

impl BxIoApic {
    /// Create a new I/O APIC with default settings.
    ///
    /// Bochs: `bx_ioapic_c::bx_ioapic_c()` (ioapic.cc)
    pub fn new() -> Self {
        Self {
            #[cfg(feature = "qemu-state")]
            qemu_mode: false,
            enabled: false,
            base_addr: IOAPIC_BASE_ADDR,
            id: IOAPIC_DEFAULT_ID,
            ioregsel: 0,
            intin: 0,
            irr: 0,
            ioredtbl: [IoRedirectEntry::default(); IOAPIC_NUM_PINS],
            stuck_count: 0,
            pending_deliveries: [EMPTY_PENDING_DELIVERY; IOAPIC_PENDING_DELIVERY_CAPACITY],
            num_pending_deliveries: 0,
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

    #[cfg(feature = "qemu-state")]
    pub(crate) fn restore_qemu(&mut self, saved: &IoApicState) -> Result<(), IoApicRestoreFault> {
        self.validate_qemu_mapping()?;
        let (pending, routes) = saved.routing();
        let level_pins = Self::validate_qemu_state(saved.id(), pending, routes)?;

        self.id = u32::from(saved.id());
        self.ioregsel = u32::from(saved.register_selector());
        self.irr = pending;
        self.intin = pending & level_pins;
        self.ioredtbl = *routes;
        self.qemu_mode = true;
        Ok(())
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn capture_qemu(&self) -> Result<IoApicState, IoApicRestoreFault> {
        if !self.qemu_mode {
            return Err(IoApicRestoreFault::InactiveProfile);
        }
        self.validate_qemu_mapping()?;
        let id = self.id as u8;
        Self::validate_qemu_state(id, self.irr, &self.ioredtbl)?;
        Ok(IoApicState::from_live(
            id,
            self.ioregsel as u8,
            self.irr,
            self.ioredtbl,
        ))
    }

    /// Validate the state shared by capture and restore and derive its level-pin mask.
    #[cfg(feature = "qemu-state")]
    fn validate_qemu_state(
        id: u8,
        pending: u32,
        routes: &[IoRedirectEntry; IOAPIC_NUM_PINS],
    ) -> Result<u32, IoApicRestoreFault> {
        if u32::from(id) > QEMU_APIC_ID_MASK {
            return Err(IoApicRestoreFault::Id(id));
        }
        if pending >> IOAPIC_NUM_PINS != 0 {
            return Err(IoApicRestoreFault::Pins(pending));
        }
        let mut level_pins = 0;
        for (pin, route) in routes.iter().enumerate() {
            let level = route.trigger_mode() != 0;
            if route.delivery_status()
                || (route.remote_irr() && !level)
                || (!route.is_masked()
                    && (route.get_hi_part() & 0x00FF_0000 != 0
                        || matches!(route.delivery_mode(), 3 | 6)))
            {
                return Err(IoApicRestoreFault::Route(IrqLine(pin as u8)));
            }
            if level {
                level_pins |= 1 << pin;
            }
        }

        Ok(level_pins)
    }

    #[cfg(feature = "qemu-state")]
    fn validate_qemu_mapping(&self) -> Result<(), IoApicRestoreFault> {
        if !self.enabled || self.base_addr != IOAPIC_BASE_ADDR {
            return Err(IoApicRestoreFault::Mapping);
        }
        if self.num_pending_deliveries != 0 {
            return Err(IoApicRestoreFault::PendingDelivery);
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn set_id(&mut self, id: u32) {
        self.id = id & APIC_ID_MASK;
    }

    /// Initialize the I/O APIC and register its MMIO handlers.
    ///
    /// Bochs: `bx_ioapic_c::init()` (ioapic.cc)
    ///
    /// This registers memory handlers for the MMIO range at `base_addr`.
    /// The `mem` parameter is the memory subsystem used for handler registration.
    pub fn init(&mut self, mem: &mut BxMemC) -> crate::Result<()> {
        tracing::debug!("initializing I/O APIC");
        // Bochs: set_enabled(1, 0x0000) (ioapic.cc)
        // Initial registration always maps the window; there is no CPU cache to
        // invalidate at device-init time, so the "mapping changed" result is
        // intentionally not propagated further here.
        let _mapped = self.set_enabled_with_mem(true, 0x0000, mem)?;
        Ok(())
    }

    /// Reset all I/O APIC state.
    /// All redirection entries are masked, IRR and input state are cleared.
    ///
    /// Bochs: `bx_ioapic_c::reset(unsigned type)` (ioapic.cc)
    pub fn reset(&mut self) {
        if self.qemu_mode() {
            self.id = 0;
        }
        // All interrupts masked
        // Bochs: for (int i=0; i<BX_IOAPIC_NUM_PINS; i++) { ... } (ioapic.cc)
        for entry in &mut self.ioredtbl {
            entry.set_lo_part(REDIRECT_ENTRY_DEFAULT_LO);
            entry.set_hi_part(0x0000_0000);
        }
        // Bochs: intin = 0; irr = 0; ioregsel = 0; (ioapic.cc)
        self.intin = 0;
        self.irr = 0;
        self.ioregsel = 0;
        self.stuck_count = 0;
        self.num_pending_deliveries = 0;
    }

    /// Get redirect entry state for diagnostics.
    pub fn redirect_entry_diag(&self, pin: usize) -> (u8, bool, u8, u8) {
        let e = &self.ioredtbl[pin];
        (
            e.vector(),
            e.is_masked(),
            e.trigger_mode(),
            e.delivery_mode(),
        )
    }

    /// Get the intin and irr state for a pin.
    pub fn pin_state(&self, pin: u8) -> (bool, bool) {
        let bit = 1u32 << pin;
        (self.intin & bit != 0, self.irr & bit != 0)
    }

    /// The first and last addresses of the register window at
    /// `base_addr` (Bochs ioapic.cc: `base_addr` to `base_addr + 0xfff`).
    fn window(&self) -> (BxPhyAddress, BxPhyAddress) {
        let base = BxPhyAddress::new(u64::from(self.base_addr));
        (base, base + u64::from(IOAPIC_MMIO_SIZE - 1))
    }

    /// Read an aligned 32-bit register.
    ///
    /// Address is masked to 8-bit offset within the MMIO page.
    /// Offset 0x00 reads IOREGSEL; offset 0x10 reads the register selected by IOREGSEL.
    ///
    /// Bochs: `Bit32u bx_ioapic_c::read_aligned(bx_phy_address address)` (ioapic.cc)
    pub fn read_aligned(&self, at: WindowOffset) -> u32 {
        let offset = (at.get() as u32) & 0xFF;
        tracing::trace!(
            "IOAPIC: read aligned at={:#010x} offset={:#04x}",
            at.get(),
            offset
        );

        if offset == 0x00 {
            // Select register — return current IOREGSEL value
            // Bochs: return ioregsel; (ioapic.cc)
            return self.ioregsel;
        }

        if offset != 0x10 {
            // Bochs: BX_PANIC(("IOAPIC: read from unsupported address")); (ioapic.cc)
            tracing::error!("IOAPIC: read from unsupported MMIO offset {:#04x}", offset);
            return 0;
        }

        // Data register read — dispatch based on IOREGSEL
        // Bochs: switch (ioregsel) { ... } (ioapic.cc)
        match self.ioregsel {
            IOREGSEL_ID => {
                // APIC ID register: ID in bits [27:24]
                // Bochs: data = ((id & apic_id_mask) << 24); (ioapic.cc)
                (self.id & APIC_ID_MASK) << 24
            }
            IOREGSEL_VERSION => {
                // Version register
                // Bochs: data = BX_IOAPIC_VERSION_ID; (ioapic.cc)
                if self.qemu_mode() {
                    QEMU_IOAPIC_VERSION_ID
                } else {
                    IOAPIC_VERSION_ID
                }
            }
            IOREGSEL_ARB_ID => {
                if self.qemu_mode() {
                    return self.id << 24;
                }
                // Arbitration ID — not meaningfully implemented in Bochs
                // Bochs: BX_INFO(("IOAPIC: arbitration ID unsupported, returned 0")); (ioapic.cc)
                tracing::debug!("IOAPIC: arbitration ID unsupported, returned 0");
                0
            }
            _ => {
                // Redirection table entry access
                // Bochs: int index = (ioregsel - 0x10) >> 1; (ioapic.cc)
                let raw_index = self.ioregsel.wrapping_sub(IOREGSEL_REDTBL_BASE) >> 1;
                if (raw_index as usize) < IOAPIC_NUM_PINS {
                    let entry = &self.ioredtbl[raw_index as usize];
                    // Odd IOREGSEL reads hi part, even reads lo part
                    // Bochs: data = (ioregsel&1) ? entry->get_hi_part() : entry->get_lo_part();
                    // (ioapic.cc)
                    if self.ioregsel & 1 != 0 {
                        entry.get_hi_part()
                    } else {
                        entry.get_lo_part()
                    }
                } else {
                    tracing::error!(
                        "IOAPIC: IOREGSEL points to undefined register {:#04x}",
                        self.ioregsel
                    );
                    0
                }
            }
        }
    }

    /// Write an aligned 32-bit value to a register.
    ///
    /// Address is masked to 8-bit offset within the MMIO page.
    /// Offset 0x00 writes IOREGSEL; offset 0x10 writes the register selected by IOREGSEL.
    /// After writing a redirection table entry, `service_ioapic()` is called to
    /// check for newly unmasked interrupts.
    ///
    /// Bochs: `void bx_ioapic_c::write_aligned(bx_phy_address address, Bit32u value)`
    /// (ioapic.cc)
    pub(crate) fn write_aligned(&mut self, at: WindowOffset, value: u32) -> ServiceRequest {
        let offset = (at.get() as u32) & 0xFF;
        tracing::trace!(
            "IOAPIC: write aligned at={:#010x} offset={:#04x} data={:#010x}",
            at.get(),
            offset,
            value
        );

        if offset == 0x00 {
            // Write to IOREGSEL
            // Bochs: ioregsel = value; return; (ioapic.cc)
            self.ioregsel = if self.qemu_mode() {
                value & 0xFF
            } else {
                value
            };
            return ServiceRequest::NotNeeded;
        }

        if offset == 0x40 && self.qemu_mode() {
            return self.qemu_eoi(value);
        }

        if offset != 0x10 {
            // Bochs: BX_PANIC(("IOAPIC: write to unsupported address")); (ioapic.cc)
            tracing::error!("IOAPIC: write to unsupported MMIO offset {:#04x}", offset);
            return ServiceRequest::NotNeeded;
        }

        // Data register write — dispatch based on IOREGSEL
        // Bochs: switch (ioregsel) { ... } (ioapic.cc)
        let mut service = ServiceRequest::NotNeeded;
        match self.ioregsel {
            IOREGSEL_ID => {
                // Set APIC ID from bits [27:24]
                // Bochs: Bit8u newid = (value >> 24) & apic_id_mask; (ioapic.cc)
                let id_mask = if self.qemu_mode() {
                    QEMU_APIC_ID_MASK
                } else {
                    APIC_ID_MASK
                };
                let new_id = (value >> 24) & id_mask;
                tracing::debug!("IOAPIC: setting id to {:#x}", new_id);
                self.id = new_id;
            }
            IOREGSEL_VERSION | IOREGSEL_ARB_ID => {
                // Version and arbitration ID are read-only
                // Bochs: BX_INFO(("IOAPIC: could not write, IOREGSEL=0x%02x", ioregsel));
                // (ioapic.cc)
                tracing::debug!(
                    "IOAPIC: could not write, IOREGSEL={:#04x} (read-only)",
                    self.ioregsel
                );
            }
            _ => {
                // Redirection table entry access
                // Bochs: int index = (ioregsel - 0x10) >> 1; (ioapic.cc)
                let raw_index = self.ioregsel.wrapping_sub(IOREGSEL_REDTBL_BASE) >> 1;
                if (raw_index as usize) < IOAPIC_NUM_PINS {
                    let qemu_mode = self.qemu_mode();
                    let entry = &mut self.ioredtbl[raw_index as usize];
                    // Bochs: (ioapic.cc)
                    if self.ioregsel & 1 != 0 {
                        entry.set_hi_part(value);
                    } else if qemu_mode {
                        entry.lo =
                            (entry.lo & !REDIRECT_LO_WRITE_MASK) | (value & REDIRECT_LO_WRITE_MASK);
                        if entry.trigger_mode() == 0 {
                            entry.clear_remote_irr();
                        }
                    } else {
                        entry.set_lo_part(value);
                    }
                    tracing::trace!(
                        "IOAPIC: entry[{}]: dest={:#04x} masked={} trig={} remote_irr={} \
                         polarity={} deliv_status={} dest_mode={} deliv_mode={} vector={:#04x}",
                        raw_index,
                        entry.destination(),
                        entry.is_masked() as u8,
                        entry.trigger_mode(),
                        entry.remote_irr() as u8,
                        entry.pin_polarity(),
                        entry.delivery_status() as u8,
                        entry.destination_mode(),
                        entry.delivery_mode(),
                        entry.vector(),
                    );
                    // Bochs: service_ioapic(); (ioapic.cc)
                    service = ServiceRequest::Needed;
                } else {
                    tracing::error!(
                        "IOAPIC: IOREGSEL points to undefined register {:#04x}",
                        self.ioregsel
                    );
                }
            }
        }
        service
    }

    /// Enable or disable the I/O APIC MMIO region, optionally changing the base offset.
    ///
    /// When enabled, MMIO handlers are registered at `IOAPIC_BASE_ADDR | base_offset`.
    /// When disabled, MMIO handlers are unregistered. Toggling `base_offset` while
    /// already enabled relocates the window (unregister old base, register new base).
    ///
    /// Returns `true` when the MMIO mapping actually changed, so callers can
    /// invalidate CPU caches (TLB/icache) that may reference the affected pages.
    ///
    /// Bochs: `void bx_ioapic_c::set_enabled(bool _enabled, Bit16u base_offset)`
    /// (ioapic.cc)
    pub(crate) fn set_enabled_with_mem(
        &mut self,
        new_enabled: bool,
        base_offset: u16,
        mem: &mut BxMemC,
    ) -> crate::Result<bool> {
        let device_id = crate::iodev::DevSlot::IOAPIC.mmio_token();
        let mut changed = false;
        if new_enabled != self.enabled {
            if new_enabled {
                // Bochs: base_addr = BX_IOAPIC_BASE_ADDR | base_offset;
                //        DEV_register_memory_handlers(..., base_addr, base_addr + 0xfff);
                // (ioapic.cc)
                self.base_addr = IOAPIC_BASE_ADDR | (base_offset as u32);
                let (base, end) = self.window();
                mem.register_memory_handlers(device_id, base, end)?;
            } else {
                // Bochs: DEV_unregister_memory_handlers(..., base_addr, base_addr + 0xfff);
                // (ioapic.cc)
                let (base, end) = self.window();
                mem.unregister_memory_handlers(device_id, base, end)?;
            }
            self.enabled = new_enabled;
            changed = true;
        } else if self.enabled && (base_offset as u32 != (self.base_addr & 0xFFFF)) {
            // Base offset changed while enabled — relocate the window.
            // Bochs: DEV_unregister_memory_handlers(old); base_addr = ...;
            //        DEV_register_memory_handlers(new) (ioapic.cc)
            let (old_base, old_end) = self.window();
            mem.unregister_memory_handlers(device_id, old_base, old_end)?;
            self.base_addr = IOAPIC_BASE_ADDR | (base_offset as u32);
            let (base, end) = self.window();
            mem.register_memory_handlers(device_id, base, end)?;
            changed = true;
        }

        tracing::debug!(
            "IOAPIC {}abled (base address = {:#010x})",
            if self.enabled { "en" } else { "dis" },
            self.base_addr,
        );
        Ok(changed)
    }

    /// Set the interrupt level on an input pin.
    ///
    /// IRQ 0 (system timer) is remapped to pin 2, matching the ISA-to-APIC mapping
    /// used by most chipsets and by Bochs.
    ///
    /// For **level-triggered** pins: asserting sets both `intin` and `irr`, deasserting
    /// clears both. Delivery is attempted on assert.
    ///
    /// For **edge-triggered** pins: a rising edge (0→1) sets `intin` and, if unmasked,
    /// also sets `irr` and attempts delivery. A falling edge only clears `intin`.
    ///
    /// Bochs: `void bx_ioapic_c::set_irq_level(Bit8u int_in, bool level)` (ioapic.cc)
    ///
    /// Servicing needs an 8259 to acknowledge ExtINT entries with, which this
    /// controller has no way to reach, so the need is reported to the caller —
    /// see [`IrqFabric`](super::irq::IrqFabric).
    pub(crate) fn set_pin_level(&mut self, mut int_in: u8, level: bool) -> ServiceRequest {
        // Bochs: if (int_in == 0) int_in = 2; // timer connected to pin #2 (ioapic.cc)
        if int_in == 0 {
            int_in = 2;
        }

        if (int_in as usize) >= IOAPIC_NUM_PINS {
            return ServiceRequest::NotNeeded;
        }

        let bit: u32 = 1 << int_in;
        if self.qemu_mode() {
            return self.set_qemu_pin(int_in as usize, bit, level);
        }
        let level_bit = if level { bit } else { 0 };
        let mut service = ServiceRequest::NotNeeded;

        // Only act on a change in pin level
        // Bochs: if (((Bit32u)level<<int_in) != (intin & bit)) { ... } (ioapic.cc)
        if level_bit != (self.intin & bit) {
            tracing::trace!(
                "IOAPIC: set_irq_level(): INTIN{}: level={}",
                int_in,
                level as u8
            );

            let entry = &self.ioredtbl[int_in as usize];
            if entry.trigger_mode() != 0 {
                // Level triggered
                // Bochs: (ioapic.cc)
                if level {
                    self.intin |= bit;
                    self.irr |= bit;
                    service = ServiceRequest::Needed;
                } else {
                    self.intin &= !bit;
                    self.irr &= !bit;
                }
            } else {
                // Edge triggered
                // Bochs: (ioapic.cc)
                if level {
                    self.intin |= bit;
                    if !entry.is_masked() {
                        self.irr |= bit;
                        service = ServiceRequest::Needed;
                    }
                } else {
                    self.intin &= !bit;
                }
            }
        }
        service
    }

    /// QEMU receives GSI notifications without a separate edge-detect latch.
    fn set_qemu_pin(&mut self, pin: usize, bit: u32, level: bool) -> ServiceRequest {
        let entry = &self.ioredtbl[pin];
        if level {
            self.intin |= bit;
            if entry.trigger_mode() != 0 || !entry.is_masked() {
                self.irr |= bit;
                if !entry.remote_irr() {
                    return ServiceRequest::Needed;
                }
            }
        } else {
            self.intin &= !bit;
            if entry.trigger_mode() != 0 {
                self.irr &= !bit;
            }
        }
        ServiceRequest::NotNeeded
    }

    pub(crate) fn qemu_eoi(&mut self, vector: u32) -> ServiceRequest {
        let mut service = ServiceRequest::NotNeeded;
        for (pin, entry) in self.ioredtbl.iter_mut().enumerate() {
            if entry.trigger_mode() != 0
                && u32::from(entry.vector()) == vector
                && entry.remote_irr()
            {
                entry.clear_remote_irr();
                if !entry.is_masked() && self.irr & (1 << pin) != 0 {
                    service = ServiceRequest::Needed;
                }
            }
        }
        service
    }

    /// Receive End-of-Interrupt for a specific vector.
    ///
    /// Called by the Local APIC when it receives an EOI for a level-triggered interrupt.
    /// In Bochs, this currently only logs.
    ///
    /// Bochs: `void bx_ioapic_c::receive_eoi(Bit8u vector)` (ioapic.cc)
    pub fn receive_eoi(&mut self, vector: u8) {
        tracing::trace!("IOAPIC: received EOI for vector {}", vector);
        // In a full implementation, we would clear the remote_irr bit for
        // any redirect table entry whose vector matches and that is level-triggered.
        // Bochs doesn't do this either — it just logs.
    }

    /// Whether some redirection entry carrying `vector` is level-triggered with
    /// its request still standing.
    ///
    /// The question an EOI asks of this controller when the Local APIC that
    /// took the interrupt is a backend's: a level entry keeps its IRR bit until
    /// its pin drops (`set_pin_level`), so a set bit here means the line is
    /// still asserted and the interrupt is owed again.
    pub(crate) fn has_asserted_level_entry(&self, vector: u8) -> bool {
        (0..IOAPIC_NUM_PINS).any(|pin| {
            let entry = &self.ioredtbl[pin];
            entry.vector() == vector && entry.trigger_mode() != 0 && self.irr & (1 << pin) != 0
        })
    }

    /// Scan the IRR for unmasked interrupts and attempt delivery via the APIC bus.
    ///
    /// For each unmasked pin with a pending interrupt (IRR bit set):
    /// - ExtINT mode (delivery_mode == 7): reads vector from PIC via INTA cycle.
    /// - All other modes: uses the vector from the redirection entry.
    ///
    /// If delivery succeeds:
    /// - Edge-triggered: IRR bit is cleared.
    /// - Level-triggered: IRR bit remains set (cleared by EOI).
    /// - Delivery status is cleared.
    ///
    /// If delivery fails, delivery status is set and a stuck counter increments.
    ///
    /// Bochs: `void bx_ioapic_c::service_ioapic()` (ioapic.cc)
    ///
    /// `extint` answers for a redirection entry in ExtINT delivery mode, where
    /// Bochs reads the vector with `DEV_pic_iac()`.
    ///
    /// Delivery to a Local APIC is never synchronous here: the LAPICs live on
    /// the CPUs, outside this fabric, so a message is queued and the machine
    /// routes it at the next boundary (`sync_final_event_levels`). That is why
    /// no branch below can report Bochs's `done` — `complete_deferred_delivery`
    /// applies exactly that bookkeeping once the answer is known.
    pub(crate) fn service<E: super::irq::ExtIntVector>(&mut self, extint: &mut E) {
        tracing::trace!("IOAPIC: servicing (irr={:#010x})", self.irr);
        let qemu_mode = self.qemu_mode();

        for pin in 0..IOAPIC_NUM_PINS {
            let mask: u32 = 1 << pin;
            if self.irr & mask == 0 {
                continue;
            }

            let entry = &self.ioredtbl[pin];
            let is_extint = entry.delivery_mode() == IoApicDeliveryMode::ExtInt as u8;
            // QEMU reads the PIC while parsing a pending ExtINT entry, before
            // testing its mask and deciding whether to coalesce a level IRQ.
            let qemu_vector = (qemu_mode && is_extint).then(|| extint.acknowledge());
            if entry.is_masked() {
                tracing::trace!("IOAPIC: service_ioapic(): INTIN{} is masked", pin);
                continue;
            }
            if qemu_mode && entry.remote_irr() {
                continue;
            }

            // Determine vector
            // Bochs: if (entry->delivery_mode() == 7) vector = DEV_pic_iac();
            // else vector = entry->vector(); (ioapic.cc)
            let vector = if is_extint {
                let v = qemu_vector.unwrap_or_else(|| extint.acknowledge());
                tracing::trace!(
                    "IOAPIC: ExtINT mode on pin {} — PIC IAC vector {:#04x}",
                    pin,
                    v
                );
                v
            } else {
                entry.vector()
            };

            // Attempt delivery via APIC bus → Local APIC. Bochs
            // apic_bus_deliver_interrupt rejects lowest-priority delivery in
            // physical destination mode; anything else is queued for the
            // machine to route.
            let trigger = entry.trigger_mode();
            let mut delivery_mode = entry.delivery_mode();
            if qemu_mode && delivery_mode == IoApicDeliveryMode::LowPriority as u8 {
                // QEMU chooses the first matching LAPIC. This profile has only one.
                delivery_mode = IoApicDeliveryMode::Fixed as u8;
            }
            let dest = entry.destination() as u32;
            let dest_mode = entry.destination_mode();
            let queued = !(delivery_mode == IoApicDeliveryMode::LowPriority as u8
                && dest_mode == 0)
                && self.enqueue_delivery(
                    pin as u8,
                    vector,
                    delivery_mode,
                    trigger,
                    dest,
                    dest_mode,
                );

            if qemu_mode {
                if queued {
                    if trigger == 0 {
                        self.irr &= !mask;
                    } else {
                        self.ioredtbl[pin].set_remote_irr();
                    }
                }
                continue;
            }

            // Bochs sets the delivery-status bit on both paths: the message is
            // either in flight or stuck. `complete_deferred_delivery` clears it
            // once the Local APICs have answered.
            self.ioredtbl[pin].set_delivery_status();
            if queued {
                // Edge-triggered: the request is consumed by the send. A
                // level-triggered pin keeps IRR until its EOI.
                if trigger == 0 {
                    self.irr &= !mask;
                }
            } else {
                self.stuck_count += 1;
                if self.stuck_count > 5 {
                    tracing::debug!("IOAPIC: vector {:#04x} stuck?", vector);
                }
            }
        }
    }

    /// Get a reference to a redirection table entry (for diagnostics).
    pub fn redirect_entry(&self, index: usize) -> Option<&IoRedirectEntry> {
        self.ioredtbl.get(index)
    }

    /// Enqueue an interrupt delivery for later drain by the emulator.
    fn enqueue_delivery(
        &mut self,
        pin: u8,
        vector: u8,
        delivery_mode: u8,
        trigger_mode: u8,
        dest: u32,
        dest_mode: u8,
    ) -> bool {
        if self.num_pending_deliveries < self.pending_deliveries.len() {
            self.pending_deliveries[self.num_pending_deliveries] = PendingIoApicDelivery {
                pin,
                vector,
                delivery_mode,
                trigger_mode,
                dest,
                dest_mode,
                // The vector is already resolved: an ExtINT entry acknowledged
                // the 8259 above, in this very call. Only a snapshot written
                // before the fabric existed can carry an unresolved message.
                needs_pic_iac: false,
            };
            self.num_pending_deliveries += 1;
            true
        } else {
            false
        }
    }

    /// Take all pending deliveries, resetting the queue.

    pub(crate) fn take_pending_deliveries(
        &mut self,
    ) -> (
        [PendingIoApicDelivery; IOAPIC_PENDING_DELIVERY_CAPACITY],
        usize,
    ) {
        let result = (self.pending_deliveries, self.num_pending_deliveries);
        self.num_pending_deliveries = 0;
        result
    }

    pub(crate) fn complete_deferred_delivery(
        &mut self,
        delivery: PendingIoApicDelivery,
        done: bool,
    ) {
        if self.qemu_mode() {
            return;
        }
        let pin = delivery.pin as usize;
        if pin >= IOAPIC_NUM_PINS {
            return;
        }

        let mask = 1u32 << pin;
        let entry = &mut self.ioredtbl[pin];
        if done {
            if delivery.trigger_mode == 0 {
                self.irr &= !mask;
            }
            entry.clear_delivery_status();
            self.stuck_count = 0;
        } else {
            if delivery.trigger_mode == 0 {
                self.irr |= mask;
            }
            entry.set_delivery_status();
            self.stuck_count += 1;
            if self.stuck_count > 5 {
                tracing::debug!("IOAPIC: vector {:#04x} stuck?", delivery.vector);
            }
        }
    }

    /// Dump IOAPIC state for HLT diagnostics.
    pub fn dump_hlt_state(&self) {
        tracing::trace!(
            "[HLT-STATE] IOAPIC: irr={:#010x} intin={:#010x}",
            self.irr,
            self.intin
        );
        for pin in 0..IOAPIC_NUM_PINS {
            let entry = &self.ioredtbl[pin];
            // Only show non-default entries (unmasked or configured)
            if !entry.is_masked() || entry.vector() != 0 {
                tracing::trace!(
                    "[HLT-STATE]   pin {:2}: lo={:#010x} hi={:#010x} vec={:#04x} masked={} trigger={} deliv={}",
                    pin,
                    entry.get_lo_part(),
                    entry.get_hi_part(),
                    entry.vector(),
                    entry.is_masked(),
                    entry.trigger_mode(),
                    entry.delivery_mode()
                );
            }
        }
    }

    /// Get the I/O APIC ID.
    pub fn apic_id(&self) -> u32 {
        self.id
    }

    /// Get the base MMIO address.
    pub fn base_address(&self) -> u32 {
        self.base_addr
    }

    /// Get whether the I/O APIC is enabled.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Get the current IRR value (for diagnostics).
    pub fn irr_value(&self) -> u32 {
        self.irr
    }

    /// Get the current INTIN value (for diagnostics).
    pub fn intin_value(&self) -> u32 {
        self.intin
    }
}

#[cfg(feature = "std")]
impl crate::snapshot::SnapshotSection for BxIoApic {
    type Fault = crate::snapshot::PcSnapshotFault;
    type Restored = ();

    const TAG: rusty_box_core::snap::SectionTag =
        rusty_box_core::snap::SectionTag::new(crate::snapshot::SEC_IOAPIC);

    fn snapshot_len(&self) -> SnapResult<rusty_box_core::snap::SectionLength> {
        if self.qemu_mode() {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::IoApic(
                    crate::snapshot::IoApicSnapshotFault::QemuProfile,
                ),
            ));
        }
        let len = (|| -> SnapResult<u64> {
            validate_ioapic_snapshot_state(self)?;
            let routes = checked_snapshot_len_mul(24, 8)?;
            let queue = checked_snapshot_len_mul(
                u64::try_from(self.num_pending_deliveries).map_err(|_| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::IoApic(
                        crate::snapshot::IoApicSnapshotFault::PendingQueueCountTooLarge,
                    ))
                })?,
                10,
            )?;
            let fields_and_routes = checked_snapshot_len_add(25, routes)?;
            let queue_prefix = checked_snapshot_len_add(fields_and_routes, 4)?;
            Ok(checked_snapshot_len_add(queue_prefix, queue)?)
        })()?;
        Ok(rusty_box_core::snap::SectionLength::new(len))
    }

    fn save<W: SnapWrite>(&self, writer: &mut W) -> SnapResult<(), W::Error> {
        self.snapshot_len()
            .map_err(crate::snapshot::SnapError::with_transport)?;
        writer.write_u32(SNAPSHOT_SECTION_VERSION)?;
        writer.write_bool(self.enabled)?;
        writer.write_u32(self.base_addr)?;
        writer.write_u32(self.id)?;
        writer.write_u32(self.ioregsel)?;
        writer.write_u32(self.intin)?;
        writer.write_u32(self.irr)?;
        for entry in &self.ioredtbl {
            writer.write_u32(entry.lo)?;
            writer.write_u32(entry.hi)?;
        }
        writer.write_u32(u32::try_from(self.num_pending_deliveries).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::IoApic(
                crate::snapshot::IoApicSnapshotFault::PendingQueueCountTooLarge,
            ))
        })?)?;
        let deliveries = self
            .pending_deliveries
            .get(..self.num_pending_deliveries)
            .ok_or_else(|| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::IoApic(
                    crate::snapshot::IoApicSnapshotFault::PendingQueueExceedsCapacity,
                ))
            })?;
        for delivery in deliveries {
            save_ioapic_delivery(writer, *delivery)?;
        }
        Ok(())
    }

    fn restore<R: SnapRead>(&mut self, reader: &mut R) -> SnapResult<(), R::Error> {
        if self.qemu_mode() {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::IoApic(
                    crate::snapshot::IoApicSnapshotFault::QemuProfile,
                ),
            ));
        }
        if reader.read_u32()? != SNAPSHOT_SECTION_VERSION {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::IoApic(
                    crate::snapshot::IoApicSnapshotFault::UnsupportedIOAPICSectionVersion,
                ),
            ));
        }

        let enabled = reader.read_bool()?;
        let base_addr = reader.read_u32()?;
        let id = reader.read_u32()?;
        let ioregsel = reader.read_u32()?;
        let intin = reader.read_u32()?;
        let irr = reader.read_u32()?;
        validate_ioapic_configuration(self, enabled, base_addr, id, intin, irr)
            .map_err(crate::snapshot::SnapError::with_transport)?;

        let mut ioredtbl = [IoRedirectEntry::default(); IOAPIC_NUM_PINS];
        for entry in &mut ioredtbl {
            let lo = reader.read_u32()?;
            let hi = reader.read_u32()?;
            validate_ioapic_route(lo, hi).map_err(crate::snapshot::SnapError::with_transport)?;
            *entry = IoRedirectEntry { lo, hi };
        }

        let pending_count = reader
            .read_count(rusty_box_core::snap::ItemLimit::new(
                ioapic_queue_capacity().map_err(crate::snapshot::SnapError::with_transport)?,
            ))?
            .items();
        let mut pending_deliveries = [EMPTY_PENDING_DELIVERY; IOAPIC_PENDING_DELIVERY_CAPACITY];
        for delivery in pending_deliveries.iter_mut().take(pending_count) {
            *delivery = restore_ioapic_delivery(reader)?;
        }

        // The configured MMIO registration, its base, and all host-facing
        // resources remain live. Do not service or drain restored deliveries.
        self.id = id;
        self.ioregsel = ioregsel;
        self.intin = intin;
        self.irr = irr;
        self.ioredtbl = ioredtbl;
        self.pending_deliveries = pending_deliveries;
        self.num_pending_deliveries = pending_count;
        Ok(())
    }
}

#[cfg(feature = "std")]
fn ioapic_queue_capacity() -> SnapResult<usize> {
    if IOAPIC_PENDING_DELIVERY_CAPACITY > bounds::MAX_SNAPSHOT_QUEUE_LEN {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoApic(
                crate::snapshot::IoApicSnapshotFault::PendingQueueCapacityExceedsBounds,
            ),
        ));
    }
    Ok(IOAPIC_PENDING_DELIVERY_CAPACITY)
}

#[cfg(feature = "std")]
fn valid_ioapic_delivery_mode(mode: u8) -> bool {
    matches!(mode, 0 | 1 | 2 | 4 | 5 | 7)
}

#[cfg(feature = "std")]
fn ioapic_mode_requires_vector(mode: u8) -> bool {
    matches!(mode, 0 | 1)
}

#[cfg(feature = "std")]
fn validate_ioapic_configuration(
    live: &BxIoApic,
    enabled: bool,
    base_addr: u32,
    id: u32,
    intin: u32,
    irr: u32,
) -> SnapResult<()> {
    let pin_mask = (1u32 << IOAPIC_NUM_PINS) - 1;
    if enabled != live.enabled || base_addr != live.base_addr {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoApic(
                crate::snapshot::IoApicSnapshotFault::MMIOConfigurationDoesNotMatchLiveTopology,
            ),
        ));
    }
    if id & !APIC_ID_MASK != 0 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoApic(
                crate::snapshot::IoApicSnapshotFault::IDExceedsCapability,
            ),
        ));
    }
    if intin & !pin_mask != 0 || irr & !pin_mask != 0 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoApic(
                crate::snapshot::IoApicSnapshotFault::PinStateExceedsCapability,
            ),
        ));
    }
    Ok(())
}

#[cfg(feature = "std")]
fn validate_ioapic_route(lo: u32, hi: u32) -> SnapResult<()> {
    if lo & !0x0001_FFFF != 0 || hi & 0x00FF_FFFF != 0 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoApic(
                crate::snapshot::IoApicSnapshotFault::RedirectionEntryContainsReservedBits,
            ),
        ));
    }
    let delivery_mode = u8::try_from((lo >> 8) & 0x07).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::IoApic(
            crate::snapshot::IoApicSnapshotFault::DeliveryModeDoesNotFit,
        ))
    })?;
    let vector = u8::try_from(lo & 0xFF).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::IoApic(
            crate::snapshot::IoApicSnapshotFault::VectorDoesNotFit,
        ))
    })?;
    let destination = u8::try_from(hi >> 24).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::IoApic(
            crate::snapshot::IoApicSnapshotFault::DestinationDoesNotFit,
        ))
    })?;
    if !valid_ioapic_delivery_mode(delivery_mode) {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoApic(
                crate::snapshot::IoApicSnapshotFault::DeliveryModeReserved,
            ),
        ));
    }
    if ioapic_mode_requires_vector(delivery_mode) && vector < 0x10 && lo & (1 << 16) == 0 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoApic(
                crate::snapshot::IoApicSnapshotFault::InterruptVectorInvalid,
            ),
        ));
    }
    if lo & (1 << 14) != 0 && lo & (1 << 15) == 0 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoApic(
                crate::snapshot::IoApicSnapshotFault::EdgeTriggeredRouteRemoteIRRSet,
            ),
        ));
    }
    if u32::from(destination) > APIC_ID_MASK {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoApic(
                crate::snapshot::IoApicSnapshotFault::DestinationExceedsCapability,
            ),
        ));
    }
    Ok(())
}

#[cfg(feature = "std")]
fn validate_ioapic_snapshot_state(ioapic: &BxIoApic) -> SnapResult<()> {
    validate_ioapic_configuration(
        ioapic,
        ioapic.enabled,
        ioapic.base_addr,
        ioapic.id,
        ioapic.intin,
        ioapic.irr,
    )?;
    for entry in &ioapic.ioredtbl {
        validate_ioapic_route(entry.lo, entry.hi)?;
    }
    if ioapic.num_pending_deliveries > ioapic_queue_capacity()? {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoApic(
                crate::snapshot::IoApicSnapshotFault::PendingQueueExceedsCapacity,
            ),
        ));
    }
    let deliveries = ioapic
        .pending_deliveries
        .get(..ioapic.num_pending_deliveries)
        .ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::IoApic(
                crate::snapshot::IoApicSnapshotFault::PendingQueueExceedsCapacity,
            ))
        })?;
    for delivery in deliveries {
        validate_ioapic_delivery(*delivery)?;
    }
    Ok(())
}

#[cfg(feature = "std")]
fn validate_ioapic_delivery(delivery: PendingIoApicDelivery) -> SnapResult<()> {
    if usize::from(delivery.pin) >= IOAPIC_NUM_PINS
        || !valid_ioapic_delivery_mode(delivery.delivery_mode)
        || delivery.trigger_mode > 1
        || delivery.dest_mode > 1
        || delivery.dest > APIC_ID_MASK
        || (ioapic_mode_requires_vector(delivery.delivery_mode) && delivery.vector < 0x10)
        || (delivery.needs_pic_iac && (delivery.delivery_mode != 7 || delivery.vector != 0))
    {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoApic(
                crate::snapshot::IoApicSnapshotFault::PendingDeliveryInvalid,
            ),
        ));
    }
    Ok(())
}

#[cfg(feature = "std")]
fn save_ioapic_delivery<W: SnapWrite>(
    writer: &mut W,
    delivery: PendingIoApicDelivery,
) -> SnapResult<(), W::Error> {
    validate_ioapic_delivery(delivery).map_err(crate::snapshot::SnapError::with_transport)?;
    writer.write_u8(delivery.pin)?;
    writer.write_u8(delivery.vector)?;
    writer.write_u8(delivery.delivery_mode)?;
    writer.write_u8(delivery.trigger_mode)?;
    writer.write_u32(delivery.dest)?;
    writer.write_u8(delivery.dest_mode)?;
    Ok(writer.write_bool(delivery.needs_pic_iac)?)
}

#[cfg(feature = "std")]
fn restore_ioapic_delivery<R: SnapRead>(
    reader: &mut R,
) -> SnapResult<PendingIoApicDelivery, R::Error> {
    let delivery = PendingIoApicDelivery {
        pin: reader.read_u8()?,
        vector: reader.read_u8()?,
        delivery_mode: reader.read_u8()?,
        trigger_mode: reader.read_u8()?,
        dest: reader.read_u32()?,
        dest_mode: reader.read_u8()?,
        needs_pic_iac: reader.read_bool()?,
    };
    validate_ioapic_delivery(delivery).map_err(crate::snapshot::SnapError::with_transport)?;
    Ok(delivery)
}

// ---------------------------------------------------------------------------
// APIC Bus Delivery Stub
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// MMIO Handler Functions
// ---------------------------------------------------------------------------

/// MMIO read handler for the I/O APIC.
///
/// Handles partial reads (1, 2, or 4 bytes) by reading the aligned 32-bit
/// register and shifting/masking as needed.
///
/// Bochs: `static bool ioapic_read(bx_phy_address a20addr, unsigned len, void *data, void *param)`
/// (ioapic.cc)
impl BxIoApic {
    /// Bochs's handler returns "claimed" unconditionally; the window is ours by
    /// the time we are called, so there is nothing for a verdict to say.
    pub(crate) fn mem_read(&self, at: WindowOffset, len: u32, data: &mut [u8]) {
        // How far into the register window the access landed, which Bochs
        // decodes from the low bits of the address.
        let addr = at.get();
        // Check that access doesn't span a 32-bit boundary
        // Bochs: if((a20addr & ~0x3) != ((a20addr+len-1) & ~0x3)) (ioapic.cc)
        if (addr & !0x3) != ((addr + len as u64 - 1) & !0x3) {
            tracing::error!(
                "IOAPIC: read at address {:#x} spans 32-bit boundary (len={})",
                addr,
                len
            );
            return;
        }

        let value = self.read_aligned(WindowOffset(addr & !0x3));

        // Write result to caller's data buffer (Bochs ioapic.cc)
        match len {
            4 => {
                data[..4].copy_from_slice(&value.to_ne_bytes());
            }
            2 => {
                let shifted = value >> ((addr & 3) * 8) as u32;
                data[..2].copy_from_slice(&(shifted as u16).to_ne_bytes());
            }
            1 => {
                let shifted = value >> ((addr & 3) * 8) as u32;
                data[0] = (shifted & 0xFF) as u8;
            }
            _ => {
                tracing::error!("IOAPIC: unsupported read len={} at addr={:#x}", len, addr);
            }
        }
    }

    /// MMIO write handler for the I/O APIC.
    ///
    /// Writes must be 16-byte aligned. Non-4-byte writes are zero-extended to 32 bits
    /// when writing to IOREGSEL (offset 0x00).
    ///
    /// Bochs: `static bool ioapic_write(bx_phy_address a20addr, unsigned len, void *data, void *param)`
    /// (ioapic.cc)
    pub(crate) fn mem_write(&mut self, at: WindowOffset, len: u32, data: &[u8]) -> ServiceRequest {
        // How far into the register window the access landed, which Bochs
        // decodes from the low bits of the address.
        let addr = at.get();
        // Bochs: if(a20addr & 0xf) { BX_PANIC(...); return 1; } (ioapic.cc)
        if addr & 0xF != 0 {
            tracing::error!("IOAPIC: write at unaligned address {:#x}", addr);
            return ServiceRequest::NotNeeded;
        }

        // Bochs: (ioapic.cc)
        // A buffer shorter than the declared length is rejected like every
        // other malformed access above: `len` is the caller's claim about the
        // access, `data` is what it actually brought, and only the second can
        // be read.
        if len == 4 {
            let Some(bytes) = data.first_chunk::<4>() else {
                tracing::error!(
                    "IOAPIC: 4-byte write at {:#x} carrying only {} bytes",
                    addr,
                    data.len()
                );
                return ServiceRequest::NotNeeded;
            };
            self.write_aligned(at, u32::from_ne_bytes(*bytes))
        } else {
            // Non-4-byte writes: only accepted at IOREGSEL offset (0x00)
            let data_offset = (addr & 0xFF) as u32;
            if data_offset != 0 {
                tracing::error!(
                    "IOAPIC: write with len={} (should be 4) at address {:#x}",
                    len,
                    addr
                );
                return ServiceRequest::NotNeeded;
            }

            // Bochs ioapic.cc zero-extends a narrow IOREGSEL write, so both
            // arms widen with `From` rather than casting.
            let value = match (len, data.first_chunk::<2>(), data.first()) {
                (2, Some(bytes), _) => u32::from(u16::from_ne_bytes(*bytes)),
                (1, _, Some(&byte)) => u32::from(byte),
                (1 | 2, _, _) => {
                    tracing::error!(
                        "IOAPIC: {}-byte write at {:#x} carrying only {} bytes",
                        len,
                        addr,
                        data.len()
                    );
                    return ServiceRequest::NotNeeded;
                }
                _ => {
                    tracing::error!("IOAPIC: unsupported write len={} at addr={:#x}", len, addr);
                    return ServiceRequest::NotNeeded;
                }
            };
            self.write_aligned(at, value)
        }
    }
}

// ---------------------------------------------------------------------------
// Debug dump
// ---------------------------------------------------------------------------

#[cfg(feature = "alloc")]
impl BxIoApic {
    /// Generate a diagnostic dump of all redirection table entries.
    ///
    /// Bochs: `void bx_ioapic_c::debug_dump(int argc, char **argv)` (ioapic.cc)
    pub fn debug_dump(&self) -> alloc::string::String {
        use alloc::format;
        use alloc::string::String;

        let mut out = String::from("82093AA I/O APIC\n\n");
        for i in 0..IOAPIC_NUM_PINS {
            let entry = &self.ioredtbl[i];
            out.push_str(&format!(
                "entry[{:2}]: dest={:#04x} masked={} trig_mode={} remote_irr={} \
                 polarity={} deliv_status={} dest_mode={} deliv_mode={} vector={:#04x}\n",
                i,
                entry.destination(),
                entry.is_masked() as u8,
                entry.trigger_mode(),
                entry.remote_irr() as u8,
                entry.pin_polarity(),
                entry.delivery_status() as u8,
                entry.destination_mode(),
                entry.delivery_mode(),
                entry.vector(),
            ));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_redirect_entry_defaults() {
        let entry = IoRedirectEntry::default();
        assert!(entry.is_masked());
        assert_eq!(entry.vector(), 0);
        assert_eq!(entry.delivery_mode(), 0);
        assert_eq!(entry.destination(), 0);
        assert_eq!(entry.trigger_mode(), 0);
        assert!(!entry.remote_irr());
        assert!(!entry.delivery_status());
    }

    #[test]
    fn test_redirect_entry_accessors() {
        let mut entry = IoRedirectEntry::default();

        // Write a full configuration: vector=0x42, fixed mode, physical dest,
        // edge-triggered, active high, unmasked, destination ID=5
        entry.set_lo_part(0x0000_0042); // vector=0x42, unmasked (bit 16=0)
        entry.set_hi_part(0x0500_0000); // dest ID = 5

        assert_eq!(entry.vector(), 0x42);
        assert_eq!(entry.delivery_mode(), 0); // Fixed
        assert_eq!(entry.destination_mode(), 0); // Physical
        assert_eq!(entry.trigger_mode(), 0); // Edge
        assert_eq!(entry.pin_polarity(), 0); // Active high
        assert!(!entry.is_masked());
        assert_eq!(entry.destination(), 5);
    }

    #[test]
    fn test_redirect_entry_write_mask() {
        let mut entry = IoRedirectEntry::default();

        // Try to write delivery_status (bit 12) and remote_irr (bit 14) — should be masked
        entry.set_lo_part(0x0001_5042); // bits 12 and 14 set
        assert!(!entry.delivery_status()); // Bit 12 masked by 0xffffafff
        assert!(!entry.remote_irr()); // Bit 14 masked by 0xffffafff
        assert!(entry.is_masked()); // Bit 16 preserved
    }

    #[test]
    fn test_ioapic_new() {
        let ioapic = BxIoApic::new();
        assert!(!ioapic.enabled);
        assert_eq!(ioapic.base_addr, IOAPIC_BASE_ADDR);
        assert_eq!(ioapic.id, IOAPIC_DEFAULT_ID);
        assert_eq!(ioapic.ioregsel, 0);
        assert_eq!(ioapic.intin, 0);
        assert_eq!(ioapic.irr, 0);

        // All entries should be masked by default
        for entry in &ioapic.ioredtbl {
            assert!(entry.is_masked());
        }
    }

    #[test]
    fn test_ioapic_reset() {
        let mut ioapic = BxIoApic::new();
        ioapic.ioregsel = 0x42;
        ioapic.intin = 0xFF;
        ioapic.irr = 0xFF;
        ioapic.ioredtbl[0].set_lo_part(0x00000042);

        ioapic.reset();

        assert_eq!(ioapic.ioregsel, 0);
        assert_eq!(ioapic.intin, 0);
        assert_eq!(ioapic.irr, 0);
        assert!(ioapic.ioredtbl[0].is_masked());
    }

    #[cfg(feature = "qemu-state")]
    #[test]
    fn qemu_extint_acknowledges_masked_and_coalesced_requests() {
        struct Pic(u8);

        impl super::super::irq::ExtIntVector for Pic {
            fn acknowledge(&mut self) -> u8 {
                self.0 += 1;
                0x40 + self.0
            }
        }

        let mut ioapic = BxIoApic::new();
        ioapic.enabled = true;
        let mut routes = ioapic.ioredtbl;
        routes[3].set_lo_part(0x0001_8700); // Masked level ExtINT.
        routes[4].set_lo_part(0x0000_8700); // Coalesced level ExtINT.
        routes[4].set_remote_irr();
        routes[5].set_lo_part(0x0000_0700); // Unmasked edge ExtINT.
        let pending = (1 << 3) | (1 << 4) | (1 << 5);
        let saved = IoApicState::from_live(0, 0, pending, routes);

        ioapic.ioredtbl = routes;
        ioapic.irr = 1 << 3;
        let mut pic = Pic(0);
        ioapic.service(&mut pic);
        assert_eq!(pic.0, 0);

        ioapic.restore_qemu(&saved).unwrap();
        ioapic.service(&mut pic);
        assert_eq!(pic.0, 3);
        let (deliveries, count) = ioapic.take_pending_deliveries();
        assert_eq!(count, 1);
        assert_eq!((deliveries[0].pin, deliveries[0].vector), (5, 0x43));
        assert_eq!(ioapic.irr, pending & !(1 << 5));
    }

    #[cfg(feature = "qemu-state")]
    #[test]
    fn qemu_capture_refuses_routes_that_cannot_be_restored() {
        let mut ioapic = BxIoApic::new();
        ioapic.enabled = true;
        let reset = IoApicState::from_live(0, 0, 0, ioapic.ioredtbl);
        ioapic.restore_qemu(&reset).unwrap();
        assert_eq!(ioapic.capture_qemu(), Ok(reset));

        let pin = IrqLine(5);
        assert_eq!(
            ioapic.write_aligned(WindowOffset(0), IOREGSEL_REDTBL_BASE + 2 * u32::from(pin.0)),
            ServiceRequest::NotNeeded
        );
        assert_eq!(
            ioapic.write_aligned(WindowOffset(0x10), 0x0000_0342), // Unmasked reserved mode.
            ServiceRequest::Needed
        );
        assert_eq!(ioapic.capture_qemu(), Err(IoApicRestoreFault::Route(pin)));
        let invalid = IoApicState::from_live(0, 0, 0, ioapic.ioredtbl);
        assert_eq!(
            ioapic.restore_qemu(&invalid),
            Err(IoApicRestoreFault::Route(pin))
        );

        assert_eq!(
            ioapic.write_aligned(WindowOffset(0x10), 0x0001_0342), // Masked reserved mode.
            ServiceRequest::Needed
        );
        let masked = ioapic.capture_qemu().unwrap();
        ioapic.restore_qemu(&masked).unwrap();
        assert_eq!(ioapic.capture_qemu(), Ok(masked));
    }

    #[test]
    fn test_ioapic_read_id() {
        let ioapic = BxIoApic::new();
        // Select APIC ID register
        let mut ioapic = ioapic;
        ioapic.ioregsel = IOREGSEL_ID;
        let value = ioapic.read_aligned(WindowOffset(0x10));
        // ID = 1, masked to 4 bits, shifted to bits [27:24]
        assert_eq!(value, (IOAPIC_DEFAULT_ID & APIC_ID_MASK) << 24);
    }

    #[test]
    fn test_ioapic_read_version() {
        let mut ioapic = BxIoApic::new();
        ioapic.ioregsel = IOREGSEL_VERSION;
        let value = ioapic.read_aligned(WindowOffset(0x10));
        assert_eq!(value, IOAPIC_VERSION_ID);
        assert_eq!(value, 0x00170011);
    }

    /// The pin tests drive the controller through its fabric, because that is
    /// the only thing that can service it: the scan needs an 8259 to
    /// acknowledge an ExtINT entry with, and this controller has none.
    fn fabric() -> super::super::irq::IrqFabric {
        super::super::irq::IrqFabric::new()
    }

    #[test]
    fn test_ioapic_write_read_redirect() {
        let mut fabric = fabric();

        // Write low word of entry 0 (IOREGSEL = 0x10)
        fabric.ioapic_mut().ioregsel = 0x10;
        fabric.mmio_write(0x10, 4, &0x0000_0042u32.to_ne_bytes()); // vector=0x42, unmasked

        // Read it back
        fabric.ioapic_mut().ioregsel = 0x10;
        let lo = fabric.ioapic().read_aligned(WindowOffset(0x10));
        assert_eq!(lo & 0xFF, 0x42);
        assert_eq!(lo & 0x10000, 0); // unmasked

        // Write high word of entry 0 (IOREGSEL = 0x11)
        fabric.ioapic_mut().ioregsel = 0x11;
        fabric.mmio_write(0x10, 4, &0x0300_0000u32.to_ne_bytes()); // dest = 3

        // Read it back
        fabric.ioapic_mut().ioregsel = 0x11;
        let hi = fabric.ioapic().read_aligned(WindowOffset(0x10));
        assert_eq!(hi, 0x03000000);
    }

    #[test]
    fn test_irq0_remapped_to_pin2() {
        let mut fabric = fabric();
        // Unmask pin 2 (edge-triggered)
        fabric.ioapic_mut().ioredtbl[2].set_lo_part(0x00000020); // vector=0x20, unmasked

        // Assert IRQ 0 — should be remapped to pin 2
        fabric.set_ioapic_pin(0, true);
        assert_eq!(fabric.ioapic().intin & (1 << 2), 1 << 2);
        // IRR is cleared because servicing queued the message (edge-triggered)
        assert_eq!(fabric.ioapic().irr & (1 << 2), 0);

        // Deassert
        fabric.set_ioapic_pin(0, false);
        assert_eq!(fabric.ioapic().intin & (1 << 2), 0);
    }

    #[test]
    fn test_edge_triggered_irq() {
        let mut fabric = fabric();
        // Unmask pin 5, edge-triggered (bit 15 = 0), vector=0x25
        fabric.ioapic_mut().ioredtbl[5].set_lo_part(0x00000025);

        // Rising edge triggers interrupt — servicing queues the message, so
        // IRR is cleared for edge-triggered entries.
        fabric.set_ioapic_pin(5, true);
        assert_ne!(fabric.ioapic().intin & (1 << 5), 0);
        assert_eq!(fabric.ioapic().irr & (1 << 5), 0);

        // Falling edge clears input
        fabric.set_ioapic_pin(5, false);
        assert_eq!(fabric.ioapic().intin & (1 << 5), 0);
    }

    #[test]
    fn test_level_triggered_irq() {
        let mut fabric = fabric();
        // Unmask pin 10, level-triggered (bit 15 = 1), vector=0x2A
        fabric.ioapic_mut().ioredtbl[10].set_lo_part(0x0000802A); // bit 15 set

        // Assert level
        fabric.set_ioapic_pin(10, true);
        assert_ne!(fabric.ioapic().intin & (1 << 10), 0);
        assert_ne!(fabric.ioapic().irr & (1 << 10), 0);

        // Deassert level — both intin and irr cleared
        fabric.set_ioapic_pin(10, false);
        assert_eq!(fabric.ioapic().intin & (1 << 10), 0);
        assert_eq!(fabric.ioapic().irr & (1 << 10), 0);
    }

    #[test]
    fn test_masked_edge_no_irr() {
        let mut fabric = fabric();
        // Pin 3 is masked (default), edge-triggered
        assert!(fabric.ioapic().ioredtbl[3].is_masked());

        // Rising edge sets intin but NOT irr (because masked)
        fabric.set_ioapic_pin(3, true);
        assert_ne!(fabric.ioapic().intin & (1 << 3), 0);
        assert_eq!(fabric.ioapic().irr & (1 << 3), 0); // Not set because masked
    }

    #[test]
    fn test_delivery_mode_enum() {
        assert_eq!(IoApicDeliveryMode::from_raw(0), IoApicDeliveryMode::Fixed);
        assert_eq!(
            IoApicDeliveryMode::from_raw(1),
            IoApicDeliveryMode::LowPriority
        );
        assert_eq!(IoApicDeliveryMode::from_raw(4), IoApicDeliveryMode::Nmi);
        assert_eq!(IoApicDeliveryMode::from_raw(7), IoApicDeliveryMode::ExtInt);
    }

    // Bochs ioapic.cc set_enabled(_enabled, base_offset): enable registers the
    // MMIO window, disable unregisters it, and a base-offset change while
    // enabled relocates it. Returns whether the mapping actually changed.
    #[cfg(feature = "alloc")]
    #[test]
    fn set_enabled_with_mem_matches_bochs_state_machine() {
        use crate::memory::{BxMemC, BxMemoryStubC};
        let stub = BxMemoryStubC::create_and_init(1 << 20, 1 << 20, 4096).unwrap();
        let mut mem = BxMemC::new(stub, false);

        let mut ioapic = BxIoApic::new();
        assert!(!ioapic.is_enabled());

        // Enable at default base -> changed, mapped at 0xFEC00000.
        assert!(ioapic.set_enabled_with_mem(true, 0x0000, &mut mem).unwrap());
        assert!(ioapic.is_enabled());
        assert_eq!(ioapic.base_address(), 0xFEC0_0000);

        // Re-enable at the same base -> no change.
        assert!(!ioapic.set_enabled_with_mem(true, 0x0000, &mut mem).unwrap());
        assert!(ioapic.is_enabled());

        // Disable -> changed, window unregistered.
        assert!(
            ioapic
                .set_enabled_with_mem(false, 0x0000, &mut mem)
                .unwrap()
        );
        assert!(!ioapic.is_enabled());

        // Re-disable -> no change.
        assert!(
            !ioapic
                .set_enabled_with_mem(false, 0x0000, &mut mem)
                .unwrap()
        );

        // Enable at a relocated base -> changed, base moved.
        assert!(ioapic.set_enabled_with_mem(true, 0x0400, &mut mem).unwrap());
        assert_eq!(ioapic.base_address(), 0xFEC0_0400);

        // Relocate while enabled (Bochs: enabled && base_offset != base_addr&0xffff).
        assert!(ioapic.set_enabled_with_mem(true, 0x0800, &mut mem).unwrap());
        assert_eq!(ioapic.base_address(), 0xFEC0_0800);

        // Same base again -> no change.
        assert!(!ioapic.set_enabled_with_mem(true, 0x0800, &mut mem).unwrap());
    }
}
