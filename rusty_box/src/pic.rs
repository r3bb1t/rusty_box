//! 8259A PIC (Programmable Interrupt Controller) Emulation
//!
//! Ported from Bochs `iodev/pic.cc` — behavior matches Bochs exactly.
//!
//! # Overview
//!
//! The 8259 PIC handles hardware interrupt routing in the IBM PC architecture.
//! A PC has two 8259 PIC chips in a cascaded configuration:
//! - **Master PIC**: ports 0x20-0x21, handles IRQ 0-7
//! - **Slave PIC**: ports 0xA0-0xA1, handles IRQ 8-15
//!
//! The slave's output (INT pin) is connected to the master's IRQ2 input,
//! giving 15 usable hardware IRQ lines (IRQ2 is consumed by the cascade).
//!
//! # Standard PC IRQ Assignments
//!
//! ```text
//! IRQ 0:  PIT Timer (System Timer, ~18.2 Hz or programmed rate)
//! IRQ 1:  Keyboard Controller (8042)
//! IRQ 2:  CASCADE from Slave PIC (not available to devices)
//! IRQ 3:  COM2 / COM4 (Serial Port)
//! IRQ 4:  COM1 / COM3 (Serial Port)
//! IRQ 5:  LPT2 or Sound Card
//! IRQ 6:  Floppy Disk Controller
//! IRQ 7:  LPT1 (Parallel Port) / Spurious
//! IRQ 8:  RTC (Real-Time Clock)
//! IRQ 9:  ACPI / Available
//! IRQ 10: Available
//! IRQ 11: Available
//! IRQ 12: PS/2 Mouse (8042 AUX port)
//! IRQ 13: FPU / Coprocessor
//! IRQ 14: Primary ATA (IDE)
//! IRQ 15: Secondary ATA (IDE)
//! ```
//!
//! # Initialization Sequence (ICW1-ICW4)
//!
//! The PIC is programmed through a strict 4-byte initialization sequence.
//! Writing a byte with bit 4 set to the command port triggers ICW1:
//!
//! ```text
//! ICW1 (command port, bit 4 = 1):
//!   Bit 0: IC4 — 1=ICW4 will be sent, 0=no ICW4
//!   Bit 1: SNGL — 1=single mode, 0=cascade mode (always 0 in PC)
//!   Bit 3: LTIM — 1=level triggered, 0=edge triggered (always 0 in PC)
//!   Effect: Resets ISR, IRR, IMR; clears auto-EOI; sets lowest_priority=7
//!
//! ICW2 (data port, after ICW1):
//!   Bits 7-3: Base interrupt vector (top 5 bits)
//!   Example: 0x08 for master (IRQ0 = INT 8), 0x70 for slave (IRQ8 = INT 0x70)
//!
//! ICW3 (data port, after ICW2):
//!   Master: bitmask of slave IRQ lines (0x04 = slave on IRQ2)
//!   Slave: slave ID number (0x02 = connected to master IRQ2)
//!
//! ICW4 (data port, after ICW3, only if IC4=1 in ICW1):
//!   Bit 0: uPM — must be 1 for 8086 mode
//!   Bit 1: AEOI — 1=auto EOI, 0=manual EOI (normal)
//!   Bit 2: BUF — buffered mode (not used)
//!   Bit 3: M/S — master/slave in buffered mode
//!   Bit 4: SFNM — specially fully nested mode
//! ```
//!
//! # Operation Command Words (OCW1-OCW3)
//!
//! After initialization, the PIC accepts operation commands:
//!
//! ```text
//! OCW1 (data port): Write IMR (Interrupt Mask Register)
//!   Each bit masks the corresponding IRQ line (1=masked, 0=enabled)
//!
//! OCW2 (command port, bits 4:3 = 00):
//!   0x20: Non-specific EOI — clears highest priority in-service bit
//!   0x60-0x67: Specific EOI for IRQ 0-7
//!   0xA0: Rotate on non-specific EOI
//!   0xE0-0xE7: Specific EOI + set priority rotation
//!   0xC0-0xC7: Set lowest priority (priority rotation)
//!   0x00/0x80: Clear/Set rotate-on-auto-EOI mode
//!
//! OCW3 (command port, bits 4:3 = 01):
//!   Bit 0-1: Read register select (0x02=IRR, 0x03=ISR)
//!   Bit 2: Poll command
//!   Bit 5-6: Special mask mode (0x40=clear, 0x60=set)
//! ```
//!
//! # Interrupt Priority and Service
//!
//! Priority is determined by `lowest_priority` (default 7), making IRQ0
//! the highest priority and IRQ7 the lowest. The `pic_service()` function
//! scans from highest priority through all IRQ lines, looking for unmasked
//! requests that are not blocked by an in-service interrupt of higher priority.
//!
//! When a request is found:
//! - Master: asserts INT to CPU (INTR pin)
//! - Slave: asserts cascade to master (triggers master IRQ2)
//!
//! # Interrupt Acknowledge (INTA) Cycle
//!
//! When the CPU acknowledges an interrupt (`iac()`):
//! 1. INT is deasserted
//! 2. Spurious check: if no unmasked requests, returns spurious vector (offset+7)
//! 3. For edge-triggered IRQs: clears IRR bit. For level-triggered: keeps it
//! 4. In manual EOI mode: sets ISR bit (host must send EOI to clear it)
//! 5. In auto-EOI mode: does not set ISR bit
//! 6. For cascade (IRQ2): delegates to slave PIC for the actual vector
//! 7. Returns interrupt vector number (interrupt_offset + irq)
//!
//! # Edge/Level Triggered Mode (ELCR)
//!
//! The Edge/Level Control Registers at ports 0x4D0-0x4D1 set per-IRQ
//! trigger mode. Edge-triggered IRQs must be deasserted before re-asserting
//! to create a new edge. Level-triggered IRQs remain asserted in IRR until
//! the device deasserts the line. IRQ0-2 and IRQ8,13 are always edge-triggered.
//!
//! Note: the ELCR ports themselves are NOT owned by the 8259 (Bochs pic.cc
//! never registers or handles 0x4D0/0x4D1) — they belong to the PIIX3
//! PCI-to-ISA bridge (Bochs `iodev/pci2isa.cc`), which stores `elcr1`/`elcr2`
//! and forwards mode changes here via [`BxPicC::set_mode`].

use crate::iodev::IoPort;
use crate::iodev::irq::IoApicEdge;

/// PIC I/O port addresses
pub const PIC_MASTER_CMD: IoPort = IoPort::new(0x0020);
pub const PIC_MASTER_DATA: IoPort = IoPort::new(0x0021);
pub const PIC_SLAVE_CMD: IoPort = IoPort::new(0x00A0);
pub const PIC_SLAVE_DATA: IoPort = IoPort::new(0x00A1);

/// How many unforwarded edges a pre-fabric snapshot could carry.
///
/// The 8259 no longer queues anything — [`IrqFabric`](crate::iodev::irq::IrqFabric)
/// forwards inside the raising call — but the v3 section still carries the
/// queue's length, so the bound the writer honoured is still the bound the
/// reader must enforce.
const PIC_IOAPIC_FORWARD_CAPACITY: usize = 256;

/// One I/O APIC pin edge the 8259 recorded but had not yet forwarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IoApicPinEdge {
    pub pin: u8,
    pub level: bool,
}

/// Edges a snapshot written before the interrupt fabric left undelivered.
///
/// Such a snapshot could be taken between an 8259 edge and the scheduler
/// boundary that forwarded it, so the I/O APIC state it carries predates those
/// edges. Nothing produces this any more, and it is empty for every snapshot
/// this build writes — but an older image still has to land correctly, so the
/// PIC section reports what it read and the machine drives the pins once the
/// I/O APIC section has restored too.
#[derive(Debug, Clone, Copy)]
pub struct DeferredIoApicEdges {
    edges: [IoApicPinEdge; PIC_IOAPIC_FORWARD_CAPACITY],
    len: usize,
}

impl Default for DeferredIoApicEdges {
    fn default() -> Self {
        Self {
            edges: [IoApicPinEdge::default(); PIC_IOAPIC_FORWARD_CAPACITY],
            len: 0,
        }
    }
}

impl DeferredIoApicEdges {
    #[inline]
    pub fn as_slice(&self) -> &[IoApicPinEdge] {
        &self.edges[..self.len]
    }
}

/// Action returned by `Pic8259State::service()`.
///
/// Separates the PIC's internal state changes from external side effects,
/// avoiding the need to clone state or pass raw pointers (as Bochs does).
/// The Rust borrow checker prevents passing `&mut Pic8259State` to a method
/// that also needs `&mut self` — this enum bridges the gap cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PicServiceAction {
    /// No external action needed
    None,
    /// Master: raise INTR to CPU (Bochs `BX_RAISE_INTR`)
    RaiseIntr,
    /// Master: clear INTR from CPU (Bochs `BX_CLEAR_INTR`)
    ClearIntr,
    /// Slave: assert cascade on master IRQ2
    RaiseCascade,
    /// Slave: deassert cascade on master IRQ2
    LowerCascade,
}

/// State for a single 8259 PIC chip (Bochs `bx_pic_t`)
#[derive(Debug, Clone)]
pub struct Pic8259State {
    /// Is this the master PIC?
    pub(crate) master: bool,
    /// Programmable interrupt vector offset (ICW2, top 5 bits)
    pub(crate) interrupt_offset: u8,
    /// Specially fully nested mode (ICW4 bit 4)
    pub(crate) sfnm: bool,
    /// Buffered mode (ICW4 bit 2)
    pub(crate) buffered_mode: bool,
    /// Master/slave in buffered mode (ICW4 bit 3)
    pub(crate) master_slave: bool,
    /// Auto EOI mode — true=automatic, false=manual (ICW4 bit 1)
    pub(crate) auto_eoi: bool,
    /// Interrupt Mask Register (1=masked)
    pub(crate) imr: u8,
    /// In-Service Register (bit set when IRQ is being serviced)
    pub(crate) isr: u8,
    /// Interrupt Request Register (bit set on raise_irq)
    pub(crate) irr: u8,
    /// Read register select: false=IRR, true=ISR (OCW3 read_op)
    pub(crate) read_reg_select: bool,
    /// Current winning IRQ number (0-7), set by service()
    pub(crate) irq: u8,
    /// Current lowest priority IRQ (for rotating priority, default=7)
    pub(crate) lowest_priority: u8,
    /// INT output pin — true = asserting interrupt to CPU/cascade
    pub(crate) int_pin: bool,
    /// Per-line IRQ assertion flag.
    /// Bochs uses a bitmask of `irq_type` flags (ISA, PCI) to support
    /// shared IRQ lines. We simplify to 0/1 since we don't have PCI IRQ sharing.
    pub(crate) irq_in: [u8; 8],
    /// Initialization sequence state
    pub(crate) init: PicInitState,
    /// Special mask mode (OCW3)
    pub(crate) special_mask: bool,
    /// Poll command issued (OCW3 bit 2)
    pub(crate) polled: bool,
    /// Rotate on auto-EOI (OCW2 0x80/0x00)
    pub(crate) rotate_on_autoeoi: bool,
    /// Edge/level trigger mode bitmap (0=edge, 1=level per IRQ line)
    pub(crate) edge_level: u8,
    #[cfg(feature = "qemu-state")]
    pub(crate) qemu_level_triggered: bool,
    #[cfg(feature = "qemu-state")]
    pub(crate) qemu_single_mode: bool,
}

/// PIC initialization sequence state (Bochs `bx_pic_t::init`)
#[derive(Debug, Clone, Default)]
pub struct PicInitState {
    /// Currently in initialization sequence
    pub(crate) in_init: bool,
    /// ICW4 required (ICW1 bit 0)
    pub(crate) requires_4: bool,
    /// Which ICW byte is expected next (2, 3, or 4)
    pub(crate) byte_expected: u8,
}

impl Default for Pic8259State {
    fn default() -> Self {
        Self {
            master: false,
            interrupt_offset: 0,
            sfnm: false,
            buffered_mode: false,
            master_slave: false,
            auto_eoi: false,
            imr: 0xFF, // All IRQs masked initially
            isr: 0,
            irr: 0,
            read_reg_select: false,
            irq: 0,
            lowest_priority: 7,
            int_pin: false,
            irq_in: [0; 8],
            init: PicInitState::default(),
            special_mask: false,
            polled: false,
            rotate_on_autoeoi: false,
            edge_level: 0,
            #[cfg(feature = "qemu-state")]
            qemu_level_triggered: false,
            #[cfg(feature = "qemu-state")]
            qemu_single_mode: false,
        }
    }
}

impl Pic8259State {
    #[cfg(feature = "qemu-state")]
    pub(crate) fn pending_qemu_irq(&self) -> Option<u8> {
        let requests = self.irr & !self.imr;
        let mut in_service = self.isr;
        if self.special_mask {
            in_service &= !self.imr;
        }
        if self.master && self.sfnm {
            in_service &= !(1 << 2);
        }
        for priority in 1..=8 {
            let irq = (self.lowest_priority + priority) & 7;
            let bit = 1 << irq;
            if in_service & bit != 0 {
                break;
            }
            if requests & bit != 0 {
                return Some(irq);
            }
        }
        None
    }

    #[cfg(feature = "qemu-state")]
    fn service_qemu(&mut self, update_cascade: bool) -> PicServiceAction {
        let pending = self.pending_qemu_irq();
        if let Some(irq) = pending {
            self.irq = irq;
        }
        let was_asserted = core::mem::replace(&mut self.int_pin, pending.is_some());
        match (self.master, was_asserted, self.int_pin) {
            (true, false, true) => PicServiceAction::RaiseIntr,
            (true, true, false) => PicServiceAction::ClearIntr,
            // A slave update drives IRQ2 even if INT did not change. The
            // master may have cleared its input latch during initialization.
            (false, false, true) => PicServiceAction::RaiseCascade,
            (false, true, false) => PicServiceAction::LowerCascade,
            (false, _, true) if update_cascade => PicServiceAction::RaiseCascade,
            (false, _, false) if update_cascade => PicServiceAction::LowerCascade,
            _ => PicServiceAction::None,
        }
    }

    #[cfg(feature = "qemu-state")]
    fn qemu_is_level(&self, irq: u8) -> bool {
        self.qemu_level_triggered || self.edge_level & (1 << irq) != 0
    }

    #[cfg(feature = "qemu-state")]
    fn acknowledge_qemu_irq(&mut self, irq: u8) {
        let bit = 1 << irq;
        if !self.qemu_is_level(irq) {
            self.irr &= !bit;
        }
        if !self.auto_eoi {
            self.isr |= bit;
        } else if self.rotate_on_autoeoi {
            self.lowest_priority = irq;
        }
    }

    /// Clear the highest priority in-service interrupt (Bochs `clear_highest_interrupt`).
    ///
    /// Scans ISR from highest priority (lowest_priority + 1) wrapping around,
    /// clears the first set bit found.
    fn clear_highest_interrupt(&mut self) -> Option<u8> {
        let mut highest_priority = self.lowest_priority + 1;
        if highest_priority > 7 {
            highest_priority = 0;
        }

        let mut irq = highest_priority;
        loop {
            if (self.isr & (1 << irq)) != 0 {
                self.isr &= !(1 << irq);
                return Some(irq);
            }
            irq += 1;
            if irq > 7 {
                irq = 0;
            }
            if irq == highest_priority {
                return None;
            }
        }
    }

    /// Service the PIC — find highest priority pending interrupt (Bochs `pic_service`).
    ///
    /// Returns an action indicating what external side effect is needed.
    /// The PIC's internal state (int_pin, irq) is updated before returning.
    ///
    /// Algorithm from Bochs `pic.cc`:
    /// 1. Compute `max_irq` — the boundary beyond which ISR blocks preemption
    /// 2. Scan from highest_priority to max_irq for unmasked, un-in-service requests
    /// 3. If found and INT not already asserted, assert INT and signal
    /// 4. If no requests and INT was asserted, deassert INT
    fn service(&mut self) -> PicServiceAction {
        let mut highest_priority = self.lowest_priority + 1;
        if highest_priority > 7 {
            highest_priority = 0;
        }

        let isr = self.isr;
        let mut max_irq = highest_priority;

        if self.special_mask {
            // Special mask mode: all priorities may be enabled.
            // Check all IRR bits except ones with corresponding ISR bits set.
            // max_irq stays at highest_priority (full scan).
        } else {
            // Normal mode: find the highest priority IRQ blocked by an in-service IRQ.
            if isr != 0 {
                while (isr & (1 << max_irq)) == 0 {
                    max_irq += 1;
                    if max_irq > 7 {
                        max_irq = 0;
                    }
                }
                // Highest priority interrupt is already in-service — no preemption possible.
                if max_irq == highest_priority {
                    return PicServiceAction::None;
                }
            }
        }

        let unmasked_requests = self.irr & !self.imr;
        if unmasked_requests != 0 {
            let mut irq = highest_priority;
            loop {
                // In special mask mode, skip IRQs already in-service
                if !(self.special_mask && ((isr >> irq) & 0x01) != 0) {
                    // Only signal if INT not already asserted (prevents double-assertion)
                    if !self.int_pin && (unmasked_requests & (1 << irq)) != 0 {
                        self.int_pin = true;
                        self.irq = irq;
                        return if self.master {
                            PicServiceAction::RaiseIntr
                        } else {
                            PicServiceAction::RaiseCascade
                        };
                    }
                }
                irq += 1;
                if irq > 7 {
                    irq = 0;
                }
                if irq == max_irq {
                    break;
                }
            }
        } else if self.int_pin {
            // No unmasked requests — deassert INT
            self.int_pin = false;
            return if self.master {
                PicServiceAction::ClearIntr
            } else {
                PicServiceAction::LowerCascade
            };
        }

        PicServiceAction::None
    }
}

#[cfg(feature = "qemu-state")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PicProfile {
    Native,
    QemuInputs,
    Qemu,
}

/// Dual 8259 PIC Controller — Master + Slave (Bochs `bx_pic_c`)
#[derive(Debug)]
pub struct BxPicC {
    #[cfg(feature = "qemu-state")]
    profile: PicProfile,
    pub(crate) trace: crate::vec_diag::Counts<256>,
    /// Master PIC state (ports 0x20-0x21)
    pub(crate) master: Pic8259State,
    /// Slave PIC state (ports 0xA0-0xA1)
    pub(crate) slave: Pic8259State,
    /// Flag: set when an external interrupt is pending (replaces raw pointer to CPU async_event).
    /// The emulator reads and clears this, applying BX_EVENT_PENDING_INTR to the CPU.
    pub(crate) irq_pending: bool,
    /// Flag: set when PIC wants to clear the pending interrupt signal.
    /// The emulator reads and clears this, removing BX_EVENT_PENDING_INTR from the CPU.
    pub(crate) irq_cleared: bool,
}

impl Default for BxPicC {
    fn default() -> Self {
        Self::new()
    }
}

impl BxPicC {
    /// Create a new PIC controller (Bochs `bx_pic_c::init`)
    pub fn new() -> Self {
        let master = Pic8259State {
            master: true,
            interrupt_offset: 0x08, // IRQ0 = INT 0x08
            master_slave: true,
            ..Pic8259State::default()
        };

        let slave = Pic8259State {
            master: false,
            interrupt_offset: 0x70, // IRQ8 = INT 0x70
            master_slave: false,
            ..Pic8259State::default()
        };

        Self {
            #[cfg(feature = "qemu-state")]
            profile: PicProfile::Native,
            trace: Default::default(),
            master,
            slave,
            irq_pending: false,
            irq_cleared: false,
        }
    }

    /// BX_RAISE_INTR — signal CPU that an external interrupt is pending.
    ///
    /// Sets `irq_pending` so the emulator can apply BX_EVENT_PENDING_INTR
    /// and async_event=1 to the CPU at the next sync point.
    #[inline]
    fn raise_intr(&mut self) {
        self.irq_pending = true;
    }

    /// BX_CLEAR_INTR — clear the external interrupt pending signal.
    ///
    /// Sets `irq_cleared` so the emulator can clear BX_EVENT_PENDING_INTR
    /// from the CPU at the next sync point.
    #[inline]
    fn clear_intr(&mut self) {
        self.irq_cleared = true;
    }

    /// Initialize the PIC (called during device init)
    pub fn init(&mut self) {
        tracing::debug!("PIC: Initializing 8259 Programmable Interrupt Controller");
        self.reset();
    }

    /// Reset the PIC to initial state (Bochs `bx_pic_c::reset`).
    ///
    /// Restores every field Bochs restores — not just imr/isr/irr — so a
    /// guest-triggered reset (0xCF9, triple fault) reverts the reprogrammed
    /// `interrupt_offset`, `lowest_priority`, `auto_eoi`, `special_mask`,
    /// `read_reg_select`, `polled`, and `rotate_on_autoeoi` to their power-on
    /// values. Leaving them stale gave wrong first reads of 0x20/0xA0 and a
    /// misplaced IRQ vector base after reboot.
    pub fn reset(&mut self) {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_profile() {
            let was_asserted = self.master.int_pin;
            self.master = Pic8259State {
                master: true,
                imr: 0,
                ..Pic8259State::default()
            };
            self.slave = Pic8259State {
                imr: 0,
                ..Pic8259State::default()
            };
            self.irq_pending = false;
            self.irq_cleared = was_asserted;
            return;
        }

        // Master (Bochs pic.cc reset(): master_pic.*)
        self.master.master = true;
        self.master.interrupt_offset = 0x08; // IRQ0 = INT 0x08
        self.master.sfnm = false;
        self.master.buffered_mode = false;
        self.master.master_slave = true;
        self.master.auto_eoi = false;
        self.master.imr = 0xFF;
        self.master.isr = 0;
        self.master.irr = 0;
        self.master.read_reg_select = false;
        self.master.irq = 0;
        self.master.int_pin = false;
        self.master.init = PicInitState::default();
        self.master.special_mask = false;
        self.master.lowest_priority = 7;
        self.master.polled = false;
        self.master.rotate_on_autoeoi = false;
        self.master.edge_level = 0;
        self.master.irq_in = [0; 8];

        // Slave (Bochs pic.cc reset(): slave_pic.*)
        self.slave.master = false;
        self.slave.interrupt_offset = 0x70; // IRQ8 = INT 0x70
        self.slave.sfnm = false;
        self.slave.buffered_mode = false;
        self.slave.master_slave = false;
        self.slave.auto_eoi = false;
        self.slave.imr = 0xFF;
        self.slave.isr = 0;
        self.slave.irr = 0;
        self.slave.read_reg_select = false;
        self.slave.irq = 0;
        self.slave.int_pin = false;
        self.slave.init = PicInitState::default();
        self.slave.special_mask = false;
        self.slave.lowest_priority = 7;
        self.slave.polled = false;
        self.slave.rotate_on_autoeoi = false;
        self.slave.edge_level = 0;
        self.slave.irq_in = [0; 8];
    }

    /// Dispatch `Pic8259State::service()` result, handling cascade side effects.
    ///
    /// For master: signal CPU via BX_RAISE_INTR / BX_CLEAR_INTR (Bochs pic.cc).
    /// For slave: cascade via `raise_irq(2)` / `lower_irq(2)` on the master.
    fn service_pic_dispatch(&mut self, is_master: bool) {
        #[cfg(feature = "qemu-state")]
        let profile = self.profile;
        let chip = if is_master {
            &mut self.master
        } else {
            &mut self.slave
        };
        #[cfg(feature = "qemu-state")]
        let action = if profile != PicProfile::Native {
            chip.service_qemu(profile == PicProfile::Qemu)
        } else {
            chip.service()
        };
        #[cfg(not(feature = "qemu-state"))]
        let action = chip.service();
        match action {
            PicServiceAction::RaiseIntr => self.raise_intr(),
            PicServiceAction::ClearIntr => self.clear_intr(),
            PicServiceAction::RaiseCascade => self.set_cascade_line(true),
            PicServiceAction::LowerCascade => self.set_cascade_line(false),
            PicServiceAction::None => {}
        }
    }

    /// Drive the master's IRQ2 from the slave's INT pin — Bochs pic.cc
    /// `service_pic` cascade path.
    ///
    /// The one line change that never leaves the 8259 pair: IRQ2 is the
    /// cascade, so it has no I/O APIC pin and pic.cc skips it when forwarding.
    fn set_cascade_line(&mut self, level: bool) {
        match self.set_irq_level(2, level) {
            IoApicEdge::NotCrossed => {}
            IoApicEdge::Crossed => {
                tracing::error!("8259 cascade reported an I/O APIC edge on IRQ2")
            }
        }
    }

    // ---- Read handlers ----

    /// Read from PIC I/O port (Bochs `bx_pic_c::read`)
    ///
    /// Takes `&mut self` because poll mode read triggers an interrupt acknowledge
    /// which modifies PIC state (Bochs pic.cc).
    pub fn read(&mut self, port: IoPort, io_len: u8) -> u32 {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_profile() {
            let master = match port {
                PIC_MASTER_CMD | PIC_MASTER_DATA => true,
                PIC_SLAVE_CMD | PIC_SLAVE_DATA => false,
                _ => return 0xFF,
            };
            let chip = self.chip_mut(master);
            if core::mem::take(&mut chip.polled) {
                if let Some(irq) = chip.pending_qemu_irq() {
                    chip.acknowledge_qemu_irq(irq);
                    self.service_pic_dispatch(master);
                    return u32::from(0x80 | irq);
                }
                return 0;
            }
        }

        // Poll mode: read triggers interrupt acknowledge (Bochs pic.cc)
        if (port == PIC_MASTER_CMD || port == PIC_MASTER_DATA) && self.master.polled {
            let _ = self.master.clear_highest_interrupt();
            self.master.polled = false;
            self.service_pic_dispatch(true);
            // Bochs pic.cc: io_len==1 returns irq, io_len==2 returns (irq<<8)|irq
            let irq = self.master.irq as u32;
            return if io_len == 1 { irq } else { (irq << 8) | irq };
        }
        if (port == PIC_SLAVE_CMD || port == PIC_SLAVE_DATA) && self.slave.polled {
            let _ = self.slave.clear_highest_interrupt();
            self.slave.polled = false;
            self.service_pic_dispatch(false);
            // Bochs pic.cc: io_len==1 returns irq, io_len==2 returns (irq<<8)|irq
            let irq = self.slave.irq as u32;
            return if io_len == 1 { irq } else { (irq << 8) | irq };
        }

        match port {
            PIC_MASTER_CMD => {
                if self.master.read_reg_select {
                    self.master.isr as u32
                } else {
                    self.master.irr as u32
                }
            }
            PIC_MASTER_DATA => self.master.imr as u32,
            PIC_SLAVE_CMD => {
                if self.slave.read_reg_select {
                    self.slave.isr as u32
                } else {
                    self.slave.irr as u32
                }
            }
            PIC_SLAVE_DATA => self.slave.imr as u32,
            _ => {
                tracing::warn!("PIC: Unknown read port {:#06x}", port);
                0xFF
            }
        }
    }

    // ---- Write handlers ----

    /// Write to PIC I/O port (Bochs `bx_pic_c::write`)
    ///
    /// Note: this does NOT handle 0x4D0/0x4D1 (ELCR) — those ports belong to
    /// the PIIX3 bridge, which calls [`BxPicC::set_mode`] directly. See the
    /// module-level ELCR note.
    pub fn write(&mut self, port: IoPort, value: u32, _io_len: u8) {
        let value = value as u8;
        match port {
            PIC_MASTER_CMD => self.write_cmd(value, true),
            PIC_MASTER_DATA => self.write_data(value, true),
            PIC_SLAVE_CMD => self.write_cmd(value, false),
            PIC_SLAVE_DATA => self.write_data(value, false),
            _ => {
                tracing::warn!("PIC: Unknown write port {:#06x} value={:#04x}", port, value);
            }
        }
    }

    /// Handle command port write — ICW1, OCW2, or OCW3 (Bochs pic.cc).
    ///
    /// The command port multiplexes three different operations based on bit patterns:
    /// - **Bit 4 = 1**: ICW1 — starts a new initialization sequence
    /// - **Bits 4:3 = 00**: OCW2 — EOI commands and priority rotation
    /// - **Bits 4:3 = 01**: OCW3 — register read select, poll mode, special mask
    ///
    /// ## OCW2 Encoding (bits 7:5 select the operation)
    /// ```text
    /// 001: Non-specific EOI (clear highest priority ISR bit)
    /// 011: Specific EOI (clear ISR bit for IRQ in bits 2:0)
    /// 101: Rotate on non-specific EOI (EOI + rotate lowest_priority)
    /// 100: Rotate in auto-EOI mode SET
    /// 000: Rotate in auto-EOI mode CLEAR
    /// 111: Rotate on specific EOI (specific EOI + set lowest_priority)
    /// 110: Set priority command (set lowest_priority to bits 2:0)
    /// 010: (invalid/NOP)
    /// ```
    fn write_cmd(&mut self, value: u8, is_master: bool) {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_profile() {
            self.write_qemu_cmd(value, is_master);
            return;
        }

        if (value & 0x10) != 0 {
            // ICW1 — Initialization Command Word 1 (Bochs pic.cc)
            tracing::trace!(
                "PIC: ICW1 = {:#04x} ({})",
                value,
                if is_master { "master" } else { "slave" }
            );
            {
                let pic = if is_master {
                    &mut self.master
                } else {
                    &mut self.slave
                };
                pic.init.in_init = true;
                pic.init.requires_4 = (value & 0x01) != 0;
                pic.init.byte_expected = 2;
                pic.imr = 0x00; // Clear IRQ mask
                pic.isr = 0x00; // No IRQs in service
                pic.irr = 0x00; // No IRQs requested
                pic.lowest_priority = 7;
                pic.auto_eoi = false;
                pic.rotate_on_autoeoi = false;
                pic.int_pin = false; // Reprogramming clears previous INTR
            }
            // Bochs pic.cc ICW1: the master signals BX_CLEAR_INTR because
            // reprogramming clears any INTR already asserted to the CPU; the
            // slave instead deasserts its cascade line on the master.
            if is_master {
                self.clear_intr();
            } else {
                self.master.irq_in[2] = 0;
            }
        } else if (value & 0x18) == 0x08 {
            // OCW3 — Operation Command Word 3 (Bochs pic.cc)
            let special_mask = (value & 0x60) >> 5;
            let poll = (value & 0x04) >> 2;
            let read_op = value & 0x03;

            // Poll command: set polled flag and return early (Bochs pic.cc)
            if poll != 0 {
                let pic = if is_master {
                    &mut self.master
                } else {
                    &mut self.slave
                };
                pic.polled = true;
                return;
            }

            let mut needs_service = false;
            {
                let pic = if is_master {
                    &mut self.master
                } else {
                    &mut self.slave
                };
                if read_op == 0x02 {
                    pic.read_reg_select = false; // Read IRR
                } else if read_op == 0x03 {
                    pic.read_reg_select = true; // Read ISR
                }
                if special_mask == 0x02 {
                    pic.special_mask = false; // Cancel special mask
                } else if special_mask == 0x03 {
                    pic.special_mask = true; // Set special mask
                    needs_service = true; // Bochs calls pic_service after enabling SMM
                }
            }
            if needs_service {
                self.service_pic_dispatch(is_master);
            }
        } else {
            // OCW2 — EOI and priority commands (Bochs pic.cc)
            self.write_ocw2(value, is_master);
        }
    }

    #[cfg(feature = "qemu-state")]
    fn chip_mut(&mut self, master: bool) -> &mut Pic8259State {
        if master {
            &mut self.master
        } else {
            &mut self.slave
        }
    }

    #[cfg(feature = "qemu-state")]
    fn write_qemu_cmd(&mut self, value: u8, master: bool) {
        let chip = self.chip_mut(master);
        if value & 0x10 != 0 {
            *chip = Pic8259State {
                master,
                imr: 0,
                irr: chip.irr & chip.edge_level,
                int_pin: chip.int_pin,
                edge_level: chip.edge_level,
                init: PicInitState {
                    in_init: true,
                    requires_4: value & 1 != 0,
                    byte_expected: 2,
                },
                qemu_single_mode: value & 2 != 0,
                qemu_level_triggered: value & 8 != 0,
                ..Pic8259State::default()
            };
        } else if value & 8 != 0 {
            chip.polled |= value & 4 != 0;
            if value & 2 != 0 {
                chip.read_reg_select = value & 1 != 0;
            }
            if value & 0x40 != 0 {
                chip.special_mask = value & 0x20 != 0;
            }
            return;
        } else {
            let irq = value & 7;
            match value >> 5 {
                0 | 4 => {
                    chip.rotate_on_autoeoi = value & 0x80 != 0;
                    return;
                }
                command @ (1 | 5) => {
                    let Some(irq) = chip.clear_highest_interrupt() else {
                        return;
                    };
                    if command == 5 {
                        chip.lowest_priority = irq;
                    }
                }
                3 => chip.isr &= !(1 << irq),
                6 => chip.lowest_priority = irq,
                7 => {
                    chip.lowest_priority = irq;
                    chip.isr &= !(1 << irq);
                }
                _ => return,
            }
        }
        self.service_pic_dispatch(master);
    }

    /// Handle OCW2 commands — EOI and priority rotation (Bochs pic.cc)
    ///
    /// Uses full-value matching like Bochs, not bit-field extraction.
    fn write_ocw2(&mut self, value: u8, is_master: bool) {
        match value {
            // Rotate in auto-EOI mode: clear (0x00) or set (0x80)
            0x00 | 0x80 => {
                let pic = if is_master {
                    &mut self.master
                } else {
                    &mut self.slave
                };
                pic.rotate_on_autoeoi = value != 0;
            }

            // Non-specific EOI (0x20) or Rotate on non-specific EOI (0xA0)
            // Bochs pic.cc
            0x20 | 0xA0 => {
                {
                    let pic = if is_master {
                        &mut self.master
                    } else {
                        &mut self.slave
                    };
                    let _ = pic.clear_highest_interrupt();
                    if value == 0xA0 {
                        // Rotate: increment lowest_priority (wraps at 7)
                        pic.lowest_priority += 1;
                        if pic.lowest_priority > 7 {
                            pic.lowest_priority = 0;
                        }
                    }
                }
                self.service_pic_dispatch(is_master);
            }

            // No-op: Intel spec (0x40) and 386BSD compatibility (0x02)
            0x40 | 0x02 => {}

            // Specific EOI for IRQ 0-7 (Bochs pic.cc)
            0x60..=0x67 => {
                {
                    let pic = if is_master {
                        &mut self.master
                    } else {
                        &mut self.slave
                    };
                    pic.isr &= !(1 << (value - 0x60));
                }
                self.service_pic_dispatch(is_master);
            }

            // Set lowest priority (IRQ priority rotation) (Bochs pic.cc)
            0xC0..=0xC7 => {
                let pic = if is_master {
                    &mut self.master
                } else {
                    &mut self.slave
                };
                pic.lowest_priority = value - 0xC0;
            }

            // Specific EOI + rotate priority (Bochs pic.cc)
            0xE0..=0xE7 => {
                {
                    let pic = if is_master {
                        &mut self.master
                    } else {
                        &mut self.slave
                    };
                    pic.isr &= !(1 << (value - 0xE0));
                    pic.lowest_priority = value - 0xE0;
                }
                self.service_pic_dispatch(is_master);
            }

            _ => {
                tracing::warn!("PIC: unexpected OCW2 value: {:#04x}", value);
            }
        }
    }

    /// Handle data port write — ICW sequence or IMR (Bochs pic.cc).
    ///
    /// The data port is context-sensitive:
    /// - **During initialization** (`init.in_init == true`): receives ICW2, ICW3,
    ///   and ICW4 in sequence. The `byte_expected` field tracks which ICW is next.
    /// - **After initialization**: writes set the IMR (Interrupt Mask Register).
    ///   Each bit masks the corresponding IRQ line: 1=masked (disabled), 0=enabled.
    ///   After writing the IMR, `pic_service()` is called to check if any previously
    ///   masked IRQ can now be serviced.
    fn write_data(&mut self, value: u8, is_master: bool) {
        let in_init = if is_master {
            self.master.init.in_init
        } else {
            self.slave.init.in_init
        };

        if in_init {
            self.write_icw(value, is_master);
        } else {
            // OCW1 — Set IMR, then re-service for any unmasked pending IRQs
            {
                let pic = if is_master {
                    &mut self.master
                } else {
                    &mut self.slave
                };
                pic.imr = value;
            }
            self.service_pic_dispatch(is_master);
        }
    }

    /// Handle ICW2/3/4 during initialization sequence (Bochs pic.cc)
    fn write_icw(&mut self, value: u8, is_master: bool) {
        #[cfg(feature = "qemu-state")]
        let qemu = self.uses_qemu_profile();
        let pic = if is_master {
            &mut self.master
        } else {
            &mut self.slave
        };

        match pic.init.byte_expected {
            2 => {
                // ICW2 — Interrupt vector offset (top 5 bits)
                pic.interrupt_offset = value & 0xF8;
                tracing::trace!(
                    "PIC: ICW2 = {:#04x} (offset = {:#04x})",
                    value,
                    pic.interrupt_offset
                );
                #[cfg(feature = "qemu-state")]
                if qemu && pic.qemu_single_mode {
                    if pic.init.requires_4 {
                        pic.init.byte_expected = 4;
                    } else {
                        pic.init.in_init = false;
                        pic.init.byte_expected = 0;
                    }
                    return;
                }
                pic.init.byte_expected = 3;
            }
            3 => {
                // ICW3 — Cascade configuration
                tracing::trace!("PIC: ICW3 = {:#04x}", value);
                if pic.init.requires_4 {
                    pic.init.byte_expected = 4;
                } else {
                    pic.init.in_init = false;
                    #[cfg(feature = "qemu-state")]
                    if qemu {
                        pic.init.byte_expected = 0;
                    }
                }
            }
            4 => {
                // ICW4 — Mode configuration
                tracing::trace!("PIC: ICW4 = {:#04x}", value);
                pic.auto_eoi = (value & 0x02) != 0;
                pic.sfnm = (value & 0x10) != 0;
                pic.init.in_init = false;
                #[cfg(feature = "qemu-state")]
                if qemu {
                    pic.init.byte_expected = 0;
                    return;
                }
                pic.buffered_mode = (value & 0x04) != 0;
                pic.master_slave = (value & 0x08) != 0;
            }
            _ => {}
        }
    }

    // ---- IRQ management ----

    /// Raise an IRQ line (Bochs `bx_pic_c::raise_irq`)
    ///
    /// Sets the IRQ request register bit and calls `pic_service` if the IRQ
    /// was not already asserted. For edge-triggered IRQs, the device must
    /// call `lower_irq` first to create a new edge.
    ///
    /// The 8259 cannot reach the I/O APIC from here — it is a sibling of this
    /// controller, not a part of it — so the edge Bochs forwards inline is
    /// returned instead, and [`IrqFabric`](crate::iodev::irq::IrqFabric)
    /// delivers it in the same call.
    #[inline]
    pub(crate) fn raise_irq(&mut self, irq_no: u8) -> IoApicEdge {
        if irq_no < 8 {
            // Master PIC — Bochs pic.cc
            self.master.irq_in[irq_no as usize] = 1;
            if (self.master.irr & (1 << irq_no)) == 0 {
                self.master.irr |= 1 << irq_no;
                self.service_pic_dispatch(true);
                // Bochs pic.cc: forward to IOAPIC on LOW→HIGH edge
                if irq_no != 2 {
                    return IoApicEdge::Crossed;
                }
            }
        } else if irq_no < 16 {
            // Slave PIC — same logic
            let slave_irq = irq_no - 8;
            self.slave.irq_in[slave_irq as usize] = 1;
            if (self.slave.irr & (1 << slave_irq)) == 0 {
                self.slave.irr |= 1 << slave_irq;
                self.service_pic_dispatch(false);
                // Bochs pic.cc: forward to IOAPIC
                return IoApicEdge::Crossed;
            } else if irq_no == 15 {
                // IRQ 15 raise while slave IRR bit 7 already set — IOAPIC skipped!
            }
        }
        IoApicEdge::NotCrossed
    }

    /// Read the restored input line level of one IRQ (Bochs pic.h `IRQ_in`).
    ///
    /// Deliberately reads the line state, not IRR: edge-latch history such as
    /// an IRR bit consumed by interrupt acknowledge while the line stays high
    /// must not look like a device/PIC disagreement.
    #[inline]
    pub(crate) fn irq_line_level(&self, irq_no: u8) -> bool {
        if irq_no < 8 {
            self.master.irq_in[irq_no as usize] != 0
        } else if irq_no < 16 {
            self.slave.irq_in[(irq_no - 8) as usize] != 0
        } else {
            false
        }
    }

    /// Lower an IRQ line (Bochs `bx_pic_c::lower_irq`)
    ///
    /// Clears the IRQ assertion flag and the IRR bit. The I/O APIC edge is
    /// reported, exactly as in [`Self::raise_irq`].
    #[inline]
    pub(crate) fn lower_irq(&mut self, irq_no: u8) -> IoApicEdge {
        if irq_no < 8 {
            if self.master.irq_in[irq_no as usize] != 0 {
                self.master.irq_in[irq_no as usize] = 0;
                self.master.irr &= !(1 << irq_no);
                // Bochs pic.cc: forward to IOAPIC
                if irq_no != 2 {
                    return IoApicEdge::Crossed;
                }
            }
        } else if irq_no < 16 {
            let slave_irq = irq_no - 8;
            if self.slave.irq_in[slave_irq as usize] != 0 {
                self.slave.irq_in[slave_irq as usize] = 0;
                self.slave.irr &= !(1 << slave_irq);
                // Bochs pic.cc: forward to IOAPIC
                return IoApicEdge::Crossed;
            }
        }
        IoApicEdge::NotCrossed
    }

    /// Set IRQ level — raise or lower based on level (Bochs `bx_pic_c::set_irq_level`)
    ///
    /// Convenience wrapper used by devices that track IRQ state as a bool.
    pub(crate) fn set_irq_level(&mut self, irq_no: u8, level: bool) -> IoApicEdge {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_inputs() && irq_no < 16 {
            let master = irq_no < 8;
            let chip = self.chip_mut(master);
            let irq = usize::from(irq_no & 7);
            let bit = 1 << irq;
            let previous = core::mem::replace(&mut chip.irq_in[irq], u8::from(level)) != 0;
            let level_triggered = chip.qemu_is_level(irq_no & 7);
            if level && (!previous || level_triggered) {
                chip.irr |= bit;
            } else if !level && level_triggered {
                chip.irr &= !bit;
            }
            self.service_pic_dispatch(master);
            return if previous != level && irq_no != 2 {
                IoApicEdge::Crossed
            } else {
                IoApicEdge::NotCrossed
            };
        }
        if level {
            self.raise_irq(irq_no)
        } else {
            self.lower_irq(irq_no)
        }
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn use_qemu_inputs(&mut self) {
        if self.profile == PicProfile::Native {
            self.profile = PicProfile::QemuInputs;
        }
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn use_qemu_profile(&mut self) {
        self.profile = PicProfile::Qemu;
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn uses_qemu_profile(&self) -> bool {
        self.profile == PicProfile::Qemu
    }

    pub(crate) const fn uses_qemu_inputs(&self) -> bool {
        #[cfg(feature = "qemu-state")]
        {
            !matches!(self.profile, PicProfile::Native)
        }
        #[cfg(not(feature = "qemu-state"))]
        {
            false
        }
    }

    /// Set edge/level trigger mode for a PIC (Bochs `bx_pic_c::set_mode`)
    ///
    /// Called by the PCI-to-ISA bridge when ELCR registers are written.
    /// `is_master`: true = master PIC, false = slave PIC
    /// `mode`: bitmap where each bit represents an IRQ line (0=edge, 1=level)
    pub fn set_mode(&mut self, is_master: bool, mode: u8) {
        if is_master {
            self.master.edge_level = mode;
        } else {
            self.slave.edge_level = mode;
        }
    }

    /// Check if an interrupt is pending (master INT pin asserted)
    #[inline]
    pub fn has_interrupt(&self) -> bool {
        self.master.int_pin
    }

    /// Consume deferred edge notifications after the CPU observes the current
    /// PIC INT pin deasserted. A later assertion records a fresh irq_pending.
    #[inline]
    pub(crate) fn reconcile_deasserted_intr(&mut self) {
        debug_assert!(!self.master.int_pin);
        self.irq_pending = false;
        self.irq_cleared = false;
    }

    /// Interrupt Acknowledge — CPU INTA cycle (Bochs `bx_pic_c::IAC`)
    ///
    /// Returns the interrupt vector number. Handles:
    /// - Spurious interrupt detection (returns offset+7 if no unmasked requests)
    /// - Edge vs level-triggered IRR clearing
    /// - Auto-EOI with optional priority rotation
    /// - Slave cascade via IRQ2
    /// - Re-service after acknowledge
    pub fn iac(&mut self) -> u8 {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_inputs() {
            let Some(irq) = self.master.pending_qemu_irq() else {
                return self.master.interrupt_offset + 7;
            };
            let vector = if irq == 2 {
                if let Some(slave_irq) = self.slave.pending_qemu_irq() {
                    self.slave.acknowledge_qemu_irq(slave_irq);
                    self.service_pic_dispatch(false);
                    self.slave.interrupt_offset + slave_irq
                } else {
                    self.slave.interrupt_offset + 7
                }
            } else {
                self.master.interrupt_offset + irq
            };
            self.master.acknowledge_qemu_irq(irq);
            self.service_pic_dispatch(true);
            self.trace.count(usize::from(vector));
            return vector;
        }
        // The one place an interrupt is taken off the 8259, and therefore the
        // one place worth watching when a guest reports an interrupt it did
        // not ask for. `RUST_LOG=irq=debug` turns this on with the rest of the
        // path; it is off by default and costs a level test when it is.
        tracing::debug!(
            target: "irq",
            "INTA: master irq={} irr={:#04x} imr={:#04x} isr={:#04x} | slave irr={:#04x} imr={:#04x} isr={:#04x}",
            self.master.irq,
            self.master.irr,
            self.master.imr,
            self.master.isr,
            self.slave.irr,
            self.slave.imr,
            self.slave.isr,
        );
        // Bochs pic.cc: BX_CLEAR_INTR(); master_pic.INT = 0;
        self.clear_intr(); // Signal CPU to clear pending interrupt event
        self.master.int_pin = false;

        // Spurious interrupt check: if no unmasked requests, return spurious vector
        // (Bochs pic.cc)
        if (self.master.irr & !self.master.imr) == 0 {
            tracing::debug!(
                target: "irq",
                "INTA: nothing unmasked pending — returning the SPURIOUS vector {}",
                self.master.interrupt_offset + 7
            );
            return self.master.interrupt_offset + 7;
        }

        // Edge-triggered: clear IRR bit. Level-triggered: keep it.
        // (Bochs pic.cc) — Bochs does NOT clear irq_in here.
        if (self.master.edge_level & (1 << self.master.irq)) == 0 {
            self.master.irr &= !(1 << self.master.irq);
        }

        // Auto-EOI: don't set ISR. Manual EOI: set ISR bit.
        // (Bochs pic.cc)
        if !self.master.auto_eoi {
            self.master.isr |= 1 << self.master.irq;
        } else if self.master.rotate_on_autoeoi {
            self.master.lowest_priority = self.master.irq;
        }

        let vector;

        if self.master.irq != 2 {
            // Direct master IRQ (0, 1, 3-7)
            vector = self.master.irq + self.master.interrupt_offset;
        } else {
            // IRQ2 = slave cascade (IRQ8-15)
            // (Bochs pic.cc)
            self.slave.int_pin = false;
            // Bochs pic.cc: IRQ_in[2] &= ~BX_IRQ_TYPE_ISA
            // Clear cascade assertion (single-type model: set to 0)
            self.master.irq_in[2] = 0;

            // Slave spurious interrupt check (Bochs pic.cc)
            if (self.slave.irr & !self.slave.imr) == 0 {
                return self.slave.interrupt_offset + 7;
            }

            vector = self.slave.irq + self.slave.interrupt_offset;

            // Edge-triggered: clear slave IRR bit. Level: keep it.
            // (Bochs pic.cc) — Bochs does NOT clear irq_in here.
            if (self.slave.edge_level & (1 << self.slave.irq)) == 0 {
                self.slave.irr &= !(1 << self.slave.irq);
            }

            // Slave auto-EOI handling
            if !self.slave.auto_eoi {
                self.slave.isr |= 1 << self.slave.irq;
            } else if self.slave.rotate_on_autoeoi {
                self.slave.lowest_priority = self.slave.irq;
            }

            // Re-service slave after acknowledge (Bochs pic.cc)
            self.service_pic_dispatch(false);
        }

        // Re-service master after acknowledge (Bochs pic.cc)
        self.service_pic_dispatch(true);

        self.trace.count(usize::from(vector));

        tracing::debug!(target: "irq", "INTA: took vector {vector:#04x}");
        vector
    }
}

#[cfg(feature = "std")]
impl crate::snapshot::SnapshotSection for BxPicC {
    type Fault = crate::snapshot::PcSnapshotFault;
    type Restored = DeferredIoApicEdges;

    const TAG: rusty_box_core::snap::SectionTag =
        rusty_box_core::snap::SectionTag::new(crate::snapshot::SEC_PIC);

    fn snapshot_len(&self) -> crate::snapshot::SnapResult<rusty_box_core::snap::SectionLength> {
        if self.uses_qemu_inputs() {
            return Err(crate::snapshot::SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Pic(
                    crate::snapshot::PicSnapshotFault::QemuProfile,
                ),
            ));
        }
        // Fixed body, then the v3 forwarding-queue length — always zero now
        // that the fabric forwards inside the raising call, and kept only so
        // the section layout does not move under existing images.
        Ok(rusty_box_core::snap::SectionLength::new(
            crate::snapshot::checked_snapshot_len_add(4 + 2 * 28 + 2, 4)?,
        ))
    }

    fn save<W: crate::snapshot::SnapWrite>(
        &self,
        writer: &mut W,
    ) -> crate::snapshot::SnapResult<(), W::Error> {
        self.snapshot_len()
            .map_err(crate::snapshot::SnapError::with_transport)?;
        writer.write_u32(crate::snapshot::SNAPSHOT_SECTION_VERSION)?;
        for chip in [&self.master, &self.slave] {
            writer.write_bool(chip.master)?;
            writer.write_u8(chip.interrupt_offset)?;
            writer.write_bool(chip.sfnm)?;
            writer.write_bool(chip.buffered_mode)?;
            writer.write_bool(chip.master_slave)?;
            writer.write_bool(chip.auto_eoi)?;
            writer.write_u8(chip.imr)?;
            writer.write_u8(chip.isr)?;
            writer.write_u8(chip.irr)?;
            writer.write_bool(chip.read_reg_select)?;
            writer.write_u8(chip.irq)?;
            writer.write_u8(chip.lowest_priority)?;
            writer.write_bool(chip.int_pin)?;
            writer.write_bytes(&chip.irq_in)?;
            writer.write_bool(chip.init.in_init)?;
            writer.write_bool(chip.init.requires_4)?;
            writer.write_u8(chip.init.byte_expected)?;
            writer.write_bool(chip.special_mask)?;
            writer.write_bool(chip.polled)?;
            writer.write_bool(chip.rotate_on_autoeoi)?;
            writer.write_u8(chip.edge_level)?;
        }
        writer.write_bool(self.irq_pending)?;
        writer.write_bool(self.irq_cleared)?;
        // The v3 forwarding-queue length. It is zero by construction: an edge
        // reaches the I/O APIC before the call that produced it returns, so
        // there is never a moment at which one is outstanding.
        Ok(writer.write_u32(0)?)
    }

    fn restore<R: crate::snapshot::SnapRead>(
        &mut self,
        reader: &mut R,
    ) -> crate::snapshot::SnapResult<DeferredIoApicEdges, R::Error> {
        if self.uses_qemu_inputs() {
            return Err(crate::snapshot::SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Pic(
                    crate::snapshot::PicSnapshotFault::QemuProfile,
                ),
            ));
        }
        if reader.read_u32()? != crate::snapshot::SNAPSHOT_SECTION_VERSION {
            return Err(crate::snapshot::SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Pic(
                    crate::snapshot::PicSnapshotFault::UnsupportedPICSectionVersion,
                ),
            ));
        }
        let mut chips = [self.master.clone(), self.slave.clone()];
        for (index, chip) in chips.iter_mut().enumerate() {
            let master = reader.read_bool()?;
            if master != (index == 0) {
                return Err(crate::snapshot::SnapError::Rejected(
                    crate::snapshot::PcSnapshotFault::Pic(
                        crate::snapshot::PicSnapshotFault::ChipTopologyDoesNotMatch,
                    ),
                ));
            }
            chip.master = master;
            chip.interrupt_offset = reader.read_u8()?;
            chip.sfnm = reader.read_bool()?;
            chip.buffered_mode = reader.read_bool()?;
            chip.master_slave = reader.read_bool()?;
            chip.auto_eoi = reader.read_bool()?;
            chip.imr = reader.read_u8()?;
            chip.isr = reader.read_u8()?;
            chip.irr = reader.read_u8()?;
            chip.read_reg_select = reader.read_bool()?;
            chip.irq = reader.read_u8()?;
            chip.lowest_priority = reader.read_u8()?;
            chip.int_pin = reader.read_bool()?;
            reader.read_bytes(&mut chip.irq_in)?;
            chip.init.in_init = reader.read_bool()?;
            chip.init.requires_4 = reader.read_bool()?;
            chip.init.byte_expected = reader.read_u8()?;
            chip.special_mask = reader.read_bool()?;
            chip.polled = reader.read_bool()?;
            chip.rotate_on_autoeoi = reader.read_bool()?;
            chip.edge_level = reader.read_u8()?;
            let init_phase_valid = if chip.init.in_init {
                matches!(chip.init.byte_expected, 2 | 3)
                    || (chip.init.byte_expected == 4 && chip.init.requires_4)
            } else {
                matches!(chip.init.byte_expected, 0 | 3 | 4)
            };
            if chip.irq > 7 || chip.lowest_priority > 7 || !init_phase_valid {
                return Err(crate::snapshot::SnapError::Rejected(
                    crate::snapshot::PcSnapshotFault::Pic(
                        crate::snapshot::PicSnapshotFault::StateMalformed,
                    ),
                ));
            }
        }
        let irq_pending = reader.read_bool()?;
        let irq_cleared = reader.read_bool()?;
        let mut deferred = DeferredIoApicEdges {
            len: reader
                .read_count(rusty_box_core::snap::ItemLimit::new(
                    PIC_IOAPIC_FORWARD_CAPACITY,
                ))?
                .items(),
            ..DeferredIoApicEdges::default()
        };
        for entry in deferred.edges.iter_mut().take(deferred.len) {
            let pin = reader.read_u8()?;
            if pin >= 16 {
                return Err(crate::snapshot::SnapError::Rejected(
                    crate::snapshot::PcSnapshotFault::Pic(
                        crate::snapshot::PicSnapshotFault::ForwardingIRQInvalid,
                    ),
                ));
            }
            *entry = IoApicPinEdge {
                pin,
                level: reader.read_bool()?,
            };
        }
        self.master = chips[0].clone();
        self.slave = chips[1].clone();
        self.irq_pending = irq_pending;
        self.irq_cleared = irq_cleared;
        Ok(deferred)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pic_creation() {
        let pic = BxPicC::new();
        assert!(pic.master.master);
        assert!(!pic.slave.master);
        assert_eq!(pic.master.interrupt_offset, 0x08);
        assert_eq!(pic.slave.interrupt_offset, 0x70);
    }

    #[test]
    fn test_pic_imr() {
        let mut pic = BxPicC::new();
        pic.write(PIC_MASTER_DATA, 0x00, 1);
        assert_eq!(pic.master.imr, 0x00);
        pic.write(PIC_MASTER_DATA, 0xFF, 1);
        assert_eq!(pic.master.imr, 0xFF);
    }

    #[test]
    fn test_pic_irq() {
        let mut pic = BxPicC::new();
        pic.master.imr = 0x00; // Unmask all
        let _ = pic.raise_irq(0);
        assert!(pic.has_interrupt());
        let vector = pic.iac();
        assert_eq!(vector, 0x08); // IRQ0 -> INT 0x08
    }

    #[test]
    fn reconciled_clear_cannot_erase_a_later_pic_assertion() {
        let mut pic = BxPicC::new();
        pic.irq_pending = true;
        pic.irq_cleared = true;
        pic.master.int_pin = false;

        pic.reconcile_deasserted_intr();
        assert!(!pic.irq_pending);
        assert!(!pic.irq_cleared);

        pic.master.imr = 0;
        let _ = pic.raise_irq(0);
        assert!(pic.irq_pending);
        assert!(pic.has_interrupt());
        assert!(!pic.irq_cleared);
    }

    #[test]
    fn test_pic_spurious() {
        let mut pic = BxPicC::new();
        pic.master.int_pin = true; // Fake an interrupt assertion
        pic.master.imr = 0xFF; // But all masked — no unmasked requests
        let vector = pic.iac();
        assert_eq!(vector, 0x08 + 7); // Spurious vector = offset + 7
    }

    #[test]
    fn test_pic_specific_eoi() {
        let mut pic = BxPicC::new();
        pic.master.imr = 0x00;
        let _ = pic.raise_irq(3);
        assert!(pic.has_interrupt());
        let vector = pic.iac();
        assert_eq!(vector, 0x08 + 3);
        assert_eq!(pic.master.isr, 1 << 3); // IRQ3 in service
        // Specific EOI for IRQ3 (0x63)
        pic.write(PIC_MASTER_CMD, 0x63, 1);
        assert_eq!(pic.master.isr, 0); // Cleared
    }

    #[test]
    fn test_pic_nonspecific_eoi() {
        let mut pic = BxPicC::new();
        pic.master.imr = 0x00;
        let _ = pic.raise_irq(0);
        pic.iac();
        assert_eq!(pic.master.isr, 1 << 0); // IRQ0 in service
        // Non-specific EOI (0x20)
        pic.write(PIC_MASTER_CMD, 0x20, 1);
        assert_eq!(pic.master.isr, 0); // Cleared highest priority (IRQ0)
    }

    #[test]
    fn test_clear_highest_interrupt() {
        let mut state = Pic8259State::default();
        state.isr = 0b0000_1010; // IRQ1 and IRQ3 in service
        state.lowest_priority = 7; // Priority order: 0,1,2,3,4,5,6,7
        assert_eq!(state.clear_highest_interrupt(), Some(1));
        // Should clear IRQ1 (highest priority in service)
        assert_eq!(state.isr, 0b0000_1000); // Only IRQ3 remains
    }

    #[test]
    fn test_pic_service_priority() {
        let mut state = Pic8259State::default();
        state.master = true;
        state.imr = 0x00;
        state.irr = 0b0000_0101; // IRQ0 and IRQ2 pending
        state.lowest_priority = 7;
        let action = state.service();
        assert_eq!(action, PicServiceAction::RaiseIntr);
        assert_eq!(state.irq, 0); // IRQ0 wins (highest priority)
        assert!(state.int_pin);
    }

    #[test]
    fn test_pic_service_no_double_assert() {
        let mut state = Pic8259State::default();
        state.master = true;
        state.imr = 0x00;
        state.irr = 0b0000_0101;
        state.lowest_priority = 7;
        // First service: asserts INT
        let action = state.service();
        assert_eq!(action, PicServiceAction::RaiseIntr);
        assert!(state.int_pin);
        // Second service: INT already asserted, no action
        let action = state.service();
        assert_eq!(action, PicServiceAction::None);
    }

    #[test]
    fn test_pic_icw1_resets() {
        let mut pic = BxPicC::new();
        pic.master.auto_eoi = true;
        pic.master.rotate_on_autoeoi = true;
        pic.master.lowest_priority = 3;
        // Send ICW1 (0x11 = init + ICW4 required)
        pic.write(PIC_MASTER_CMD, 0x11, 1);
        assert!(pic.master.init.in_init);
        assert!(!pic.master.auto_eoi);
        assert!(!pic.master.rotate_on_autoeoi);
        assert_eq!(pic.master.lowest_priority, 7);
        assert_eq!(pic.master.imr, 0x00);
    }

    #[test]
    fn test_pic_master_icw1_signals_clear_intr() {
        // Bochs pic.cc ICW1: the master calls BX_CLEAR_INTR so any INTR already
        // asserted to the CPU is withdrawn when the PIC is reprogrammed.
        let mut pic = BxPicC::new();
        pic.irq_cleared = false;
        pic.write(PIC_MASTER_CMD, 0x11, 1);
        assert!(pic.irq_cleared, "master ICW1 must signal BX_CLEAR_INTR");

        // The slave side must NOT signal the CPU — it deasserts its cascade
        // line on the master instead.
        let mut pic = BxPicC::new();
        pic.master.irq_in[2] = 1;
        pic.irq_cleared = false;
        pic.write(PIC_SLAVE_CMD, 0x11, 1);
        assert!(!pic.irq_cleared, "slave ICW1 must not signal BX_CLEAR_INTR");
        assert_eq!(pic.master.irq_in[2], 0, "slave ICW1 deasserts cascade IRQ2");
    }

    #[test]
    fn test_pic_reset_restores_bochs_defaults() {
        // A guest reset (0xCF9, triple fault) must revert every reprogrammed
        // field to its power-on value, not just imr/isr/irr.
        let mut pic = BxPicC::new();
        pic.master.interrupt_offset = 0x50;
        pic.master.lowest_priority = 2;
        pic.master.auto_eoi = true;
        pic.master.special_mask = true;
        pic.master.read_reg_select = true;
        pic.master.polled = true;
        pic.master.rotate_on_autoeoi = true;
        pic.slave.interrupt_offset = 0x90;
        pic.slave.lowest_priority = 4;

        pic.reset();

        assert_eq!(pic.master.interrupt_offset, 0x08);
        assert_eq!(pic.master.lowest_priority, 7);
        assert!(!pic.master.auto_eoi);
        assert!(!pic.master.special_mask);
        assert!(!pic.master.read_reg_select);
        assert!(!pic.master.polled);
        assert!(!pic.master.rotate_on_autoeoi);
        assert!(pic.master.master);
        assert!(pic.master.master_slave);
        assert_eq!(pic.slave.interrupt_offset, 0x70);
        assert_eq!(pic.slave.lowest_priority, 7);
        assert!(!pic.slave.master);
        assert!(!pic.slave.master_slave);
    }

    #[test]
    fn test_pic_rotate_nonspecific_eoi() {
        let mut pic = BxPicC::new();
        pic.master.imr = 0x00;
        pic.master.lowest_priority = 7; // Priority: 0 highest
        let _ = pic.raise_irq(0);
        pic.iac();
        assert_eq!(pic.master.isr, 1 << 0);
        // Rotate on non-specific EOI (0xA0): clears highest ISR, increments lowest_priority
        pic.write(PIC_MASTER_CMD, 0xA0, 1);
        assert_eq!(pic.master.isr, 0);
        assert_eq!(pic.master.lowest_priority, 0); // 7+1 = 0 (wrapped)
    }
}
