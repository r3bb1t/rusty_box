//! PIIX3 PCI-to-ISA Bridge
//!
//! Matches Bochs `iodev/pci2isa.cc` (463 lines) + `pci2isa.h` (69 lines).
//!
//! Implements:
//! - PCI-to-ISA bridge (PIIX3) — bus 0, device 1, function 0
//! - PCI IRQ routing: 4 PIRQ lines (A/B/C/D) → ISA IRQs via config 0x60-0x63
//! - Edge/Level Control Registers (ELCR) at ports 0x04D0-0x04D1
//! - APM (Advanced Power Management) ports 0x00B2-0x00B3
//! - CPU reset register at port 0x0CF9
//! - BIOS write enable and ROM access control
//!
//! The PIIX3 bridge routes PCI interrupts (INTA#-INTD#) to ISA IRQs
//! based on PIRQ routing registers. Each PIRQ can be mapped to any
//! ISA IRQ or disabled (bit 7 = 1).

use rusty_box_devices::api::{ChipsetEffect, IrqLine};
use rusty_box_devices::pci::{
    ConfigAccess, ConfigOffset, ConfigRead, ConfigValue, DevFn, PciDeviceNumber, PciFunctionNumber,
};

use super::pci::PciIntPin;
#[cfg(feature = "std")]
use super::pci::check_native_pci_snapshot;
#[cfg(feature = "qemu-state")]
use super::pci::{reset_qemu_type0_header, write_qemu_type0_config};
#[cfg(feature = "std")]
use crate::snapshot::{
    SnapError, SnapRead, SnapResult, SnapWrite, bounds, checked_snapshot_len_add,
    checked_snapshot_len_mul,
};

#[cfg(feature = "std")]
const PIIX3_SNAPSHOT_IDENTITY_BYTES: [usize; 9] = [0, 1, 2, 3, 8, 9, 10, 11, 0x0E];

#[cfg(feature = "std")]
fn validate_piix3_snapshot_identity(
    saved: &[u8; PCI_CONF_SIZE],
    live: &[u8; PCI_CONF_SIZE],
) -> SnapResult<()> {
    for index in PIIX3_SNAPSHOT_IDENTITY_BYTES {
        if saved[index] != live[index] {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::PciIsa(crate::snapshot::PciIsaSnapshotFault::PIIX3PCIIdentityDoesNotMatchLiveConfiguration)));
        }
    }
    Ok(())
}
use super::IoPort;
use crate::cpu::ResetReason;
/// PCI configuration space size
const PCI_CONF_SIZE: usize = 256;

/// APM command port (Bochs pci2isa.cc)
pub const APM_CMD_PORT: IoPort = IoPort::new(0x00B2);
/// APM status port (Bochs pci2isa.cc)
pub const APM_STS_PORT: IoPort = IoPort::new(0x00B3);
/// ELCR1 — Edge/Level Control Register for master PIC (Bochs pci2isa.cc)
pub const ELCR1_PORT: IoPort = IoPort::new(0x04D0);
/// ELCR2 — Edge/Level Control Register for slave PIC (Bochs pci2isa.cc)
pub const ELCR2_PORT: IoPort = IoPort::new(0x04D1);
/// CPU reset register (Bochs pci2isa.cc)
pub const PCI_RESET_PORT: IoPort = IoPort::new(0x0CF9);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PciInterruptLevel {
    Asserted,
    Lowered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoutedPciInterrupt {
    pub irq: IrqLine,
    pub level: PciInterruptLevel,
}

/// Valid IRQ mask for PCI routing (Bochs pci2isa.cc)
/// Bits set for IRQs that can be used: 3,4,5,6,7,9,10,11,12,14,15
const VALID_PCI_IRQ_MASK: u16 = 0xDEF8;

/// Deferred memory-subsystem update a PIIX3 config-space write requires.
/// Bochs applies the BIOS-write-enable state to the memory object
/// synchronously inside `pci_write_handler` (pci2isa.cc case 0x4e); here the
/// memory system lives outside the bridge (borrow-separated), so
/// `devices.rs` defers via `bios_write_needs_update` and drains it at the
/// shared machine boundary once memory is available, matching
/// `PciBridgeWriteEffects` in `pci.rs`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Piix3WriteEffects {
    /// The XBCS register (0x4E) changed a bit that affects BIOS-ROM
    /// write-enable state; must be re-applied to memory.
    pub bios_write_changed: bool,
    /// The XBCS/APIC register (0x4F) or APIC-base register (0x80) was written;
    /// the I/O APIC enable state and MMIO base must be re-synced. Bochs applies
    /// this synchronously via `DEV_ioapic_set_enabled` inside `pci_write_handler`
    /// (pci2isa.cc cases 0x4f/0x80); the IOAPIC + memory live outside the bridge
    /// here, so the drain uses [`BxPiix3::ioapic_enable_effect`] at the boundary.
    pub ioapic_enable_changed: bool,
    /// The 0x4F "1-meg extended BIOS enable" bit (bit 1) changed. Carries the
    /// new enable value; Bochs `DEV_mem_set_bios_rom_access(BIOS_ROM_1MEG, ...)`
    /// (pci2isa.cc case 0x4f). The value is not idempotently derivable from
    /// `pci_conf` (only bit 0 is stored, matching Bochs), so it is carried here.
    pub bios_1meg_access: Option<bool>,
}

/// PIIX3 PCI-to-ISA bridge state.
/// Bochs: bx_piix3_c (pci2isa.h)
#[derive(Debug)]
pub struct BxPiix3 {
    /// PCI device/function number (PIIX3: bus 0, dev 1, func 0 = 0x08)
    pub devfunc: DevFn,

    /// PCI configuration space (256 bytes)
    pub pci_conf: [u8; PCI_CONF_SIZE],

    /// Edge/Level Control Register 1 (master PIC IRQs 0-7)
    /// Bochs: s.elcr1 (pci2isa.h)
    pub elcr1: u8,
    /// Edge/Level Control Register 2 (slave PIC IRQs 8-15)
    /// Bochs: s.elcr2 (pci2isa.h)
    pub elcr2: u8,

    /// APM command register (Bochs: s.apmc, pci2isa.h)
    pub apmc: u8,
    /// APM status register (Bochs: s.apms, pci2isa.h)
    pub apms: u8,

    /// Index by `[pirq_line][irq_number]`, as in Bochs `s.irq_level[4][16]` (pci2isa.h).
    /// Each entry is a bitmask of which devices are asserting that IRQ through that PIRQ
    pub irq_level: [[u32; 16]; 4],

    /// CPU reset register (Bochs: s.pci_reset, pci2isa.h)
    pub pci_reset: u8,

    /// Flag: ELCR1 changed — emulator should call pic.set_mode()
    pub elcr1_changed: bool,
    /// Flag: ELCR2 changed — emulator should call pic.set_mode()
    pub elcr2_changed: bool,
    /// Flag: reset requested — emulator should handle CPU reset
    pub reset_request: Option<ResetReason>,
    #[cfg(feature = "qemu-state")]
    qemu_config: bool,
    #[cfg(feature = "qemu-state")]
    qemu_irq_activity: bool,
}

impl Default for BxPiix3 {
    fn default() -> Self {
        Self::new()
    }
}

impl BxPiix3 {
    pub(crate) const fn uses_qemu_config(&self) -> bool {
        #[cfg(feature = "qemu-state")]
        {
            self.qemu_config
        }
        #[cfg(not(feature = "qemu-state"))]
        {
            false
        }
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn install_qemu_config(&mut self, config: &[u8; PCI_CONF_SIZE], reset_control: u8) {
        self.pci_conf = *config;
        self.pci_reset = reset_control;
        self.qemu_config = true;
        self.qemu_irq_activity = false;
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn has_pci_irq_activity(&self) -> bool {
        self.qemu_irq_activity || self.irq_level.iter().flatten().any(|&level| level != 0)
    }

    pub(crate) fn routes_irq(&self, line: u8) -> bool {
        usize::from(line) < 16
            && (self.pci_conf[0x60..0x64].contains(&line)
                || self
                    .irq_level
                    .iter()
                    .any(|levels| levels[usize::from(line)] != 0))
    }

    /// Create a new PIIX3 bridge.
    /// Bochs: bx_piix3_c::init() (pci2isa.cc)
    pub fn new() -> Self {
        let mut bridge = Self {
            devfunc: DevFn::new(PciDeviceNumber::ONE, PciFunctionNumber::ZERO), // 0x08
            pci_conf: [0; PCI_CONF_SIZE],
            elcr1: 0,
            elcr2: 0,
            apmc: 0,
            apms: 0,
            irq_level: [[0; 16]; 4],
            pci_reset: 0,
            elcr1_changed: false,
            elcr2_changed: false,
            reset_request: None,
            #[cfg(feature = "qemu-state")]
            qemu_config: false,
            #[cfg(feature = "qemu-state")]
            qemu_irq_activity: false,
        };
        bridge.init_pci_conf();
        bridge
    }

    /// Initialize PCI configuration space with PIIX3 identity.
    /// Bochs: init_pci_conf(0x8086, 0x7000, 0x00, 0x060100, 0x80, 0) (pci2isa.cc)
    fn init_pci_conf(&mut self) {
        // Vendor ID: Intel (0x8086)
        self.pci_conf[0x00] = 0x86;
        self.pci_conf[0x01] = 0x80;
        // Device ID: PIIX3 (0x7000)
        self.pci_conf[0x02] = 0x00;
        self.pci_conf[0x03] = 0x70;
        // Revision: 0x00
        self.pci_conf[0x08] = 0x00;
        // Class code: ISA bridge (0x060100)
        self.pci_conf[0x09] = 0x00;
        self.pci_conf[0x0A] = 0x01;
        self.pci_conf[0x0B] = 0x06;
        // Header type: 0x80 (multi-function)
        self.pci_conf[0x0E] = 0x80;
        // Command register
        self.pci_conf[0x04] = 0x07;
        // PIRQ routing: disabled (bit 7 set)
        self.pci_conf[0x60] = 0x80;
        self.pci_conf[0x61] = 0x80;
        self.pci_conf[0x62] = 0x80;
        self.pci_conf[0x63] = 0x80;
    }

    /// Reset the PIIX3 bridge.
    /// Bochs: bx_piix3_c::reset() (pci2isa.cc)
    pub fn reset(&mut self) {
        self.pci_conf[0x05] = 0x00;
        self.pci_conf[0x06] = 0x00;
        self.pci_conf[0x07] = 0x02;
        self.pci_conf[0x4C] = 0x4D;
        self.pci_conf[0x4E] = 0x03;
        self.pci_conf[0x4F] = 0x00;
        self.pci_conf[0x69] = 0x02;
        self.pci_conf[0x70] = 0x80;
        self.pci_conf[0x76] = 0x0C;
        self.pci_conf[0x77] = 0x0C;
        self.pci_conf[0x78] = 0x02;
        self.pci_conf[0x79] = 0x00;
        self.pci_conf[0x80] = 0x00;
        self.pci_conf[0x82] = 0x00;
        self.pci_conf[0xA0] = 0x08;
        self.pci_conf[0xA2] = 0x00;
        self.pci_conf[0xA3] = 0x00;
        self.pci_conf[0xA4] = 0x00;
        self.pci_conf[0xA5] = 0x00;
        self.pci_conf[0xA6] = 0x00;
        self.pci_conf[0xA7] = 0x00;
        self.pci_conf[0xA8] = 0x0F;
        self.pci_conf[0xAA] = 0x00;
        self.pci_conf[0xAB] = 0x00;
        self.pci_conf[0xAC] = 0x00;
        self.pci_conf[0xAE] = 0x00;

        // Reset PIRQ routing to disabled (pci2isa.cc)
        for i in 0..4 {
            self.pci_conf[0x60 + i] = 0x80;
        }

        self.elcr1 = 0x00;
        self.elcr2 = 0x00;
        self.pci_reset = 0x00;
        self.apms = 0x00;
        self.apmc = 0x00;
        self.elcr1_changed = false;
        self.elcr2_changed = false;
        self.reset_request = None;

        // Clear IRQ levels
        self.irq_level = [[0; 16]; 4];
        #[cfg(feature = "qemu-state")]
        if self.qemu_config {
            reset_qemu_type0_header(&mut self.pci_conf);
            self.qemu_irq_activity = false;
        }
    }

    // ─── I/O Port Read Handler ───────────────────────────────────────────

    /// Read from PCI-to-ISA bridge I/O ports.
    /// Bochs: bx_piix3_c::read() (pci2isa.cc)
    pub fn read(&self, port: IoPort) -> u32 {
        match port {
            APM_CMD_PORT => self.apmc as u32,
            APM_STS_PORT => self.apms as u32,
            ELCR1_PORT => self.elcr1 as u32,
            ELCR2_PORT => self.elcr2 as u32,
            PCI_RESET_PORT => self.pci_reset as u32,
            _ => 0xFFFF_FFFF,
        }
    }

    /// Write to PCI-to-ISA bridge I/O ports.
    /// Bochs: bx_piix3_c::write() (pci2isa.cc)
    pub fn write(&mut self, port: IoPort, value: u32, io_len: u8) {
        match port {
            // APM command port (pci2isa.cc)
            APM_CMD_PORT => {
                // Note: In Bochs this forwards to ACPI generate_smi()
                // In our architecture, the ACPI device also listens on 0xB2
                self.apmc = value as u8;
                if io_len == 2 {
                    self.apms = (value >> 8) as u8;
                }
            }
            // APM status port (pci2isa.cc)
            APM_STS_PORT => {
                self.apms = value as u8;
            }
            // ELCR1 — master PIC edge/level (pci2isa.cc)
            ELCR1_PORT => {
                let v = (value as u8) & 0xF8; // bits 0-2 always edge
                if v != self.elcr1 {
                    self.elcr1 = v;
                    self.elcr1_changed = true;
                    tracing::debug!("ELCR1 = {:#04x}", self.elcr1);
                }
            }
            // ELCR2 — slave PIC edge/level (pci2isa.cc)
            ELCR2_PORT => {
                let v = (value as u8) & 0xDE; // bits 0 and 5 always edge
                if v != self.elcr2 {
                    self.elcr2 = v;
                    self.elcr2_changed = true;
                    tracing::debug!("ELCR2 = {:#04x}", self.elcr2);
                }
            }
            // CPU reset register (pci2isa.cc)
            PCI_RESET_PORT => {
                tracing::debug!("CPU reset register write: {:#04x}", value);
                #[cfg(feature = "qemu-state")]
                if self.qemu_config {
                    if value & 0x04 != 0 {
                        self.reset_request = Some(ResetReason::Hardware);
                    } else {
                        self.pci_reset = (value as u8) & 0x02;
                    }
                    return;
                }
                self.pci_reset = (value as u8) & 0x02;
                if (value as u8) & 0x04 != 0 {
                    if self.pci_reset != 0 {
                        self.reset_request = Some(ResetReason::Hardware);
                    } else {
                        self.reset_request = Some(ResetReason::Software);
                    }
                }
            }
            _ => {}
        }
    }
}

// ─── PCI Configuration Space ─────────────────────────────────────────────

impl rusty_box_devices::pci::PciDevice for BxPiix3 {
    type WriteEffects = Piix3WriteEffects;

    const DEVFUNC: DevFn = DevFn::new(PciDeviceNumber::ONE, PciFunctionNumber::ZERO);

    /// Read from PCI configuration space.
    fn pci_read(&self, access: ConfigAccess) -> ConfigRead {
        ConfigRead::Value(access.read(&self.pci_conf))
    }

    /// Write to PCI configuration space.
    /// Bochs: bx_piix3_c::pci_write_handler() (pci2isa.cc)
    /// Returns which deferred memory-subsystem updates the caller must apply
    /// (the XBCS register changed a bit affecting BIOS-ROM write-enable).
    fn pci_write(&mut self, offset: ConfigOffset, value: ConfigValue) -> Piix3WriteEffects {
        #[cfg(feature = "qemu-state")]
        if self.qemu_config {
            write_qemu_type0_config(&mut self.pci_conf, offset, value);
            return Piix3WriteEffects::default();
        }
        let address = offset.get();
        let io_len = value.width().bytes();
        let value = value.bits();
        let mut effects = Piix3WriteEffects::default();
        // BARs are read-only
        if (0x10..0x34).contains(&address) {
            return effects;
        }

        for i in 0..io_len as usize {
            let addr = address as usize + i;
            if addr >= PCI_CONF_SIZE {
                break;
            }
            let value8 = ((value >> (i * 8)) & 0xFF) as u8;
            let oldval = self.pci_conf[addr];

            match addr {
                // Command register (pci2isa.cc)
                0x04 => {
                    self.pci_conf[addr] = (value8 & 0x08) | 0x07;
                }
                // Command high byte (pci2isa.cc) — i440FX
                0x05 => {
                    self.pci_conf[addr] = value8 & 0x01;
                }
                // Status lo — read-only (pci2isa.cc)
                0x06 => {}
                // Status hi — write-1-to-clear (pci2isa.cc) — i440FX
                0x07 => {
                    let clear_bits = value8 & 0x78;
                    self.pci_conf[addr] = (oldval & !clear_bits) | 0x02;
                }
                // XBCS register (pci2isa.cc) — BIOS write enable / rom access
                0x4E => {
                    if (value8 & 0x04) != (oldval & 0x04) {
                        tracing::trace!("BIOS write support set to {}", (value8 & 0x04) != 0);
                        effects.bios_write_changed = true;
                    }
                    if (value8 & 0xC0) != (oldval & 0xC0) {
                        tracing::trace!(
                            "BIOS enable switches: lower={} extended={}",
                            (value8 >> 6) & 1,
                            (value8 >> 7) & 1
                        );
                        effects.bios_write_changed = true;
                    }
                    self.pci_conf[addr] = value8;
                }
                // APIC enable / BIOS extended access (pci2isa.cc case 0x4f)
                0x4F => {
                    // Bochs stores only bit 0; bits 1+ are transient.
                    self.pci_conf[addr] = value8 & 0x01;
                    // bit 0: I/O APIC enable — Bochs calls DEV_ioapic_set_enabled(
                    //   value8 & 0x01, (pci_conf[0x80] & 0x3f) << 10). Deferred so
                    //   the drain can reach the IOAPIC + memory subsystem.
                    effects.ioapic_enable_changed = true;
                    // bit 1: "1-meg extended BIOS enable" — Bochs updates BIOS_ROM_1MEG
                    //   access only when the bit changes. Since only bit 0 is stored,
                    //   `oldval & 0x02` is always 0, so this fires on any bit-1 write.
                    if (value8 & 0x02) != (oldval & 0x02) {
                        effects.bios_1meg_access = Some((value8 & 0x02) != 0);
                    }
                    tracing::trace!("PIIX3: APIC enable = {}", value8 & 0x01);
                }
                // PIRQ routing registers (pci2isa.cc)
                0x60..=0x63 => {
                    let v = value8 & 0x8F; // bits 4-6 reserved
                    if v != oldval {
                        self.pci_conf[addr] = v;
                        tracing::debug!(
                            "PCI IRQ routing: PIRQ{}# set to {:#04x}",
                            (b'A' + (addr as u8 - 0x60)) as char,
                            v
                        );
                    }
                }
                // USB function enable (pci2isa.cc)
                0x6A => {
                    self.pci_conf[addr] = value8 & 0xD7;
                }
                // APIC base address (pci2isa.cc case 0x80)
                0x80 => {
                    self.pci_conf[addr] = value8 & 0x7F;
                    // Bochs calls DEV_ioapic_set_enabled(pci_conf[0x4f] & 0x01,
                    //   (value8 & 0x3f) << 10) — relocate the IOAPIC MMIO window.
                    effects.ioapic_enable_changed = true;
                }
                // Default
                _ => {
                    self.pci_conf[addr] = value8;
                }
            }
        }
        effects
    }
}

impl BxPiix3 {
    /// Apply the XBCS register (0x4E) BIOS-write-enable bits to the memory
    /// subsystem. Bochs: bx_piix3_c::pci_write_handler() (pci2isa.cc) case
    /// 0x4e's `DEV_mem_set_bios_write`/`DEV_mem_set_bios_rom_access` calls.
    /// Idempotent: derives state from the already-committed
    /// `pci_conf[0x4E]`, so it is safe to call any number of times from the
    /// shared machine-boundary drain.
    pub fn bios_rom_effect(&self) -> ChipsetEffect {
        #[cfg(feature = "qemu-state")]
        if self.qemu_config {
            return ChipsetEffect::BiosRom {
                write_enabled: false,
                lower: false,
                extended: false,
            };
        }
        let v = self.pci_conf[0x4E];
        ChipsetEffect::BiosRom {
            write_enabled: (v & 0x04) != 0,
            lower: (v & 0x40) != 0,
            extended: (v & 0x80) != 0,
        }
    }

    /// Re-sync the I/O APIC enable state and MMIO base from the committed PIIX3
    /// configuration. Bochs: bx_piix3_c::pci_write_handler() (pci2isa.cc) cases
    /// 0x4f/0x80 call `DEV_ioapic_set_enabled(pci_conf[0x4f] & 0x01,
    /// (pci_conf[0x80] & 0x3f) << 10)`. Derived entirely from `pci_conf`, so this
    /// is idempotent and safe to call any number of times from the shared
    /// machine-boundary drain. The machine applies it and reports whether the
    /// MMIO mapping actually moved, so it can invalidate the affected pages.
    pub fn ioapic_enable_effect(&self) -> ChipsetEffect {
        #[cfg(feature = "qemu-state")]
        if self.qemu_config {
            return ChipsetEffect::IoApicEnable {
                enabled: true,
                base_offset: 0,
            };
        }
        ChipsetEffect::IoApicEnable {
            enabled: (self.pci_conf[0x4F] & 0x01) != 0,
            base_offset: ((self.pci_conf[0x80] as u16) & 0x3F) << 10,
        }
    }

    // ─── PCI IRQ Routing ─────────────────────────────────────────────────

    /// Route a PCI interrupt to an ISA IRQ.
    /// Bochs: bx_piix3_c::pci_set_irq() (pci2isa.cc)
    ///
    /// Return the interrupt change for the ISA PIC when routing succeeds.
    pub fn pci_set_irq(
        &mut self,
        devfunc: DevFn,
        pin: PciIntPin,
        level: PciInterruptLevel,
    ) -> Option<RoutedPciInterrupt> {
        let device = devfunc.device().get();
        if device == 0 {
            return None;
        }
        let line = pin as u8;

        #[cfg(feature = "qemu-state")]
        if self.qemu_config && level == PciInterruptLevel::Asserted {
            // The wire counter can include an INTx source with its route disabled.
            self.qemu_irq_activity = true;
        }

        // Compute PIRQ index from device slot and interrupt line
        // Bochs pci2isa.cc (i440FX path)
        let pirq = if self.uses_qemu_config() {
            (device + line - 2) & 3
        } else if device == 1 {
            (line - 1) & 3
        } else if device < 7 {
            ((device - 1) + line - 1) & 3 // slot + line - 1 (slot = device - 1 for simple mapping)
        } else {
            ((device - 1) + line - 2) & 3
        };

        let irq = self.pci_conf[0x60 + pirq as usize];

        // Check if IRQ is valid and routable
        if irq < 16 && (self.uses_qemu_config() || (1u16 << irq) & VALID_PCI_IRQ_MASK != 0) {
            if level == PciInterruptLevel::Asserted {
                // Check if no other device was asserting this IRQ through any PIRQ
                let was_asserted = self.irq_level[0][irq as usize] != 0
                    || self.irq_level[1][irq as usize] != 0
                    || self.irq_level[2][irq as usize] != 0
                    || self.irq_level[3][irq as usize] != 0;

                self.irq_level[pirq as usize][irq as usize] |= 1 << device;

                if !was_asserted {
                    tracing::trace!(
                        "INT{} -> PIRQ{} -> IRQ {} = 1",
                        (line + 64) as char, // 'A', 'B', etc.
                        (pirq + 65) as char,
                        irq
                    );
                    return Some(RoutedPciInterrupt {
                        irq: IrqLine(irq),
                        level,
                    });
                }
            } else {
                self.irq_level[pirq as usize][irq as usize] &= !(1 << device);

                // Only deassert if no other device is asserting through any PIRQ
                let still_asserted = self.irq_level[0][irq as usize] != 0
                    || self.irq_level[1][irq as usize] != 0
                    || self.irq_level[2][irq as usize] != 0
                    || self.irq_level[3][irq as usize] != 0;

                if !still_asserted {
                    tracing::trace!(
                        "INT{} -> PIRQ{} -> IRQ {} = 0",
                        (line + 64) as char,
                        (pirq + 65) as char,
                        irq
                    );
                    return Some(RoutedPciInterrupt {
                        irq: IrqLine(irq),
                        level,
                    });
                }
            }
        }

        None
    }

    /// Exact byte count for this ISA bridge's contribution to the combined
    /// PCI payload. The enclosing PCI codec owns the section-version prefix.
    #[cfg(feature = "std")]
    pub(crate) fn snapshot_v3_body_len(&self) -> SnapResult<u64> {
        check_native_pci_snapshot(self.uses_qemu_config())?;
        let config_len = u64::try_from(PCI_CONF_SIZE).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::PciIsa(
                crate::snapshot::PciIsaSnapshotFault::PIIX3ConfigSizeDoesNotFitU64,
            ))
        })?;
        let irq_cells = checked_snapshot_len_mul(4, 16)?;
        let irq_bytes = checked_snapshot_len_mul(irq_cells, 4)?;
        let mut len = checked_snapshot_len_add(1, config_len)?;
        len = checked_snapshot_len_add(len, 4)?;
        len = checked_snapshot_len_add(len, irq_bytes)?;
        len = checked_snapshot_len_add(len, 4)?;
        if len > bounds::MAX_SNAPSHOT_SECTION_LEN {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::PciIsa(
                    crate::snapshot::PciIsaSnapshotFault::PIIX3BodyExceedsSectionBound,
                ),
            ));
        }
        Ok(len)
    }

    /// Stream the mutable PIIX3 configuration, PIC-routing, and reset state.
    #[cfg(feature = "std")]
    pub(crate) fn save_snapshot_v3_body<W: SnapWrite>(
        &self,
        writer: &mut W,
    ) -> SnapResult<(), W::Error> {
        check_native_pci_snapshot(self.uses_qemu_config())?;
        writer.write_u8(self.devfunc.encoded())?;
        writer.write_bytes(&self.pci_conf)?;
        writer.write_u8(self.elcr1)?;
        writer.write_u8(self.elcr2)?;
        writer.write_u8(self.apmc)?;
        writer.write_u8(self.apms)?;
        for pirq_levels in &self.irq_level {
            for &level in pirq_levels {
                writer.write_u32(level)?;
            }
        }
        writer.write_u8(self.pci_reset)?;
        writer.write_bool(self.elcr1_changed)?;
        writer.write_bool(self.elcr2_changed)?;
        Ok(writer.write_u8(match self.reset_request {
            None => 0,
            Some(ResetReason::Software) => 1,
            Some(ResetReason::Hardware) => 2,
        })?)
    }

    /// Restore PIIX3 state without applying ELCR modes, reset requests, or
    /// PCI interrupt edges. Those effects are restored once every component
    /// of the enclosing PCI section has validated.
    #[cfg(feature = "std")]
    pub(crate) fn restore_snapshot_v3_body<R: SnapRead>(
        &mut self,
        reader: &mut R,
    ) -> SnapResult<(), R::Error> {
        check_native_pci_snapshot(self.uses_qemu_config())?;
        let devfunc = DevFn::from_register(reader.read_u8()?);
        let mut pci_conf = [0u8; PCI_CONF_SIZE];
        reader.read_bytes(&mut pci_conf)?;
        let elcr1 = reader.read_u8()?;
        let elcr2 = reader.read_u8()?;
        let apmc = reader.read_u8()?;
        let apms = reader.read_u8()?;
        let mut irq_level = [[0u32; 16]; 4];
        for pirq_levels in &mut irq_level {
            for level in pirq_levels {
                *level = reader.read_u32()?;
            }
        }
        let pci_reset = reader.read_u8()?;
        let elcr1_changed = reader.read_bool()?;
        let elcr2_changed = reader.read_bool()?;
        let reset_request = match reader.read_u8()? {
            0 => None,
            1 => Some(ResetReason::Software),
            2 => Some(ResetReason::Hardware),
            _ => {
                return Err(SnapError::Rejected(
                    crate::snapshot::PcSnapshotFault::PciIsa(
                        crate::snapshot::PciIsaSnapshotFault::PIIX3ResetReasonInvalid,
                    ),
                ));
            }
        };

        let expected_devfunc = DevFn::new(PciDeviceNumber::ONE, PciFunctionNumber::ZERO);
        if self.devfunc != expected_devfunc || devfunc != self.devfunc {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::PciIsa(crate::snapshot::PciIsaSnapshotFault::PIIX3DeviceFunctionDoesNotMatchLiveTopology)));
        }
        validate_piix3_snapshot_identity(&pci_conf, &self.pci_conf)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        for &pirq_route in &pci_conf[0x60..0x64] {
            if (pirq_route & 0x70) != 0 {
                return Err(SnapError::Rejected(
                    crate::snapshot::PcSnapshotFault::PciIsa(
                        crate::snapshot::PciIsaSnapshotFault::PIIX3PIRQRouteUsesReservedBits,
                    ),
                ));
            }
            if (pirq_route & 0x80) == 0 {
                let irq = pirq_route & 0x0F;
                if (VALID_PCI_IRQ_MASK & (1u16 << u32::from(irq))) == 0 {
                    return Err(SnapError::Rejected(
                        crate::snapshot::PcSnapshotFault::PciIsa(
                            crate::snapshot::PciIsaSnapshotFault::PIIX3PIRQRouteSelectsInvalidIRQ,
                        ),
                    ));
                }
            }
        }
        if (elcr1 & 0x07) != 0 || (elcr2 & !0xDE) != 0 {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::PciIsa(
                    crate::snapshot::PciIsaSnapshotFault::PIIX3ELCRContainsFixedEdgeTriggeredBits,
                ),
            ));
        }
        if (pci_reset & !0x02) != 0 {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::PciIsa(
                    crate::snapshot::PciIsaSnapshotFault::PIIX3ResetRegisterContainsReservedBits,
                ),
            ));
        }

        self.devfunc = devfunc;
        self.pci_conf = pci_conf;
        self.elcr1 = elcr1;
        self.elcr2 = elcr2;
        self.apmc = apmc;
        self.apms = apms;
        self.irq_level = irq_level;
        self.pci_reset = pci_reset;
        self.elcr1_changed = elcr1_changed;
        self.elcr2_changed = elcr2_changed;
        self.reset_request = reset_request;
        Ok(())
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use rusty_box_devices::pci::PciDevice;

    use super::*;

    #[cfg(feature = "qemu-state")]
    #[test]
    fn qemu_piix3_config_writes_leave_the_fixed_ioapic_in_place() {
        let mut bridge = BxPiix3::new();
        let config = bridge.pci_conf;
        bridge.install_qemu_config(&config, 2);
        assert_eq!(
            bridge.pci_write(ConfigOffset::new(0x4E), ConfigValue::Word(0x8304)),
            Piix3WriteEffects::default()
        );
        assert_eq!(&bridge.pci_conf[0x4E..=0x4F], &[4, 0x83]);
        assert_eq!(
            bridge.ioapic_enable_effect(),
            ChipsetEffect::IoApicEnable {
                enabled: true,
                base_offset: 0
            }
        );
        bridge.write(PCI_RESET_PORT, 4, 1);
        assert_eq!(bridge.read(PCI_RESET_PORT), 2);
        assert_eq!(bridge.reset_request, Some(ResetReason::Hardware));
    }

    #[test]
    fn test_piix3_new() {
        let bridge = BxPiix3::new();
        assert_eq!(bridge.devfunc.encoded(), 0x08);
        // Vendor: Intel
        assert_eq!(bridge.pci_conf[0x00], 0x86);
        assert_eq!(bridge.pci_conf[0x01], 0x80);
        // Device: PIIX3
        assert_eq!(bridge.pci_conf[0x02], 0x00);
        assert_eq!(bridge.pci_conf[0x03], 0x70);
        // Class: ISA bridge
        assert_eq!(bridge.pci_conf[0x0B], 0x06);
        assert_eq!(bridge.pci_conf[0x0A], 0x01);
        // Header: multi-function
        assert_eq!(bridge.pci_conf[0x0E], 0x80);
        // PIRQ disabled
        for i in 0..4 {
            assert_eq!(bridge.pci_conf[0x60 + i], 0x80);
        }
    }

    #[test]
    fn test_piix3_reset() {
        let mut bridge = BxPiix3::new();
        bridge.elcr1 = 0xFF;
        bridge.apmc = 0xFF;
        bridge.reset();
        assert_eq!(bridge.elcr1, 0x00);
        assert_eq!(bridge.apmc, 0x00);
        assert_eq!(bridge.pci_conf[0x07], 0x02);
    }

    #[test]
    fn test_elcr_write() {
        let mut bridge = BxPiix3::new();
        // ELCR1: bits 0-2 always edge (masked to 0xF8)
        bridge.write(ELCR1_PORT, 0xFF, 1);
        assert_eq!(bridge.elcr1, 0xF8);
        assert!(bridge.elcr1_changed);
        // ELCR2: bits 0 and 5 always edge (masked to 0xDE)
        bridge.write(ELCR2_PORT, 0xFF, 1);
        assert_eq!(bridge.elcr2, 0xDE);
        assert!(bridge.elcr2_changed);
    }

    #[test]
    fn test_apm_ports() {
        let mut bridge = BxPiix3::new();
        bridge.write(APM_CMD_PORT, 0x42, 1);
        assert_eq!(bridge.apmc, 0x42);
        assert_eq!(bridge.read(APM_CMD_PORT), 0x42);
        bridge.write(APM_STS_PORT, 0x55, 1);
        assert_eq!(bridge.apms, 0x55);
        assert_eq!(bridge.read(APM_STS_PORT), 0x55);
    }

    #[test]
    fn test_pirq_routing() {
        let mut bridge = BxPiix3::new();
        // Device 2 (slot 1), line INTA:
        // pirq = ((device-1) + line-1) & 3 = ((2-1)+1-1) & 3 = 1 -> PIRQB (0x61)
        // Set PIRQB to route to IRQ 10
        bridge.pci_write(ConfigOffset::new(0x61), ConfigValue::Byte(0x0A));
        assert_eq!(bridge.pci_conf[0x61], 0x0A);

        let result = bridge.pci_set_irq(
            DevFn::from_register(0x10),
            PciIntPin::IntA,
            PciInterruptLevel::Asserted,
        );
        assert_eq!(
            result,
            Some(RoutedPciInterrupt {
                irq: IrqLine(10),
                level: PciInterruptLevel::Asserted
            }),
        );
    }

    #[test]
    fn test_cpu_reset_register() {
        let mut bridge = BxPiix3::new();
        // Write reset type (bit 1) then trigger (bit 2)
        bridge.write(PCI_RESET_PORT, 0x02, 1); // Set reset type = hardware
        assert_eq!(bridge.pci_reset, 0x02);
        assert!(bridge.reset_request.is_none());
        bridge.write(PCI_RESET_PORT, 0x06, 1); // Set type + trigger
        assert!(bridge.reset_request.is_some());
        assert_eq!(bridge.reset_request, Some(ResetReason::Hardware));
    }

    // ─── XBCS (0x4E) BIOS write-enable wiring ────────────────────────────────
    //
    // Bochs pci2isa.cc bx_piix3_c::pci_write_handler case 0x4e:
    //   if ((value8 & 0x04) != (oldval & 0x04)) DEV_mem_set_bios_write(...)
    //   if ((value8 & 0xc0) != (oldval & 0xc0)) DEV_mem_set_bios_rom_access(...) x2
    //   pci_conf[address+i] = value8;   (always stored)

    #[test]
    fn test_xbcs_write_signals_effects_only_on_relevant_bit_change() {
        let mut bridge = BxPiix3::new();
        bridge.reset();
        // pci_conf[0x4e] == 0x03 after reset (bit2=0, bits6-7=0).

        // Writing the same "no relevant bits changed" pattern must not signal.
        let effects = bridge.pci_write(ConfigOffset::new(0x4E), ConfigValue::Byte(0x03));
        assert!(!effects.bios_write_changed);

        // Setting bit2 (BIOS write enable) must signal.
        let effects = bridge.pci_write(ConfigOffset::new(0x4E), ConfigValue::Byte(0x07)); // 0x03 | 0x04
        assert!(effects.bios_write_changed);
        assert_eq!(bridge.pci_conf[0x4E], 0x07, "byte is always stored");

        // Re-writing the identical value must not signal again.
        let effects = bridge.pci_write(ConfigOffset::new(0x4E), ConfigValue::Byte(0x07));
        assert!(!effects.bios_write_changed);

        // Changing only the rom-access bits (6-7) must also signal.
        let effects = bridge.pci_write(ConfigOffset::new(0x4E), ConfigValue::Byte(0xC7)); // 0x07 | 0xC0
        assert!(effects.bios_write_changed);
    }

    #[test]
    fn bios_rom_effect_describes_xbcs() {
        let mut bridge = BxPiix3::new();
        bridge.reset();

        // Bit2 set -> BIOS write enabled; bits 6-7 clear -> both rom-access
        // region bits disabled.
        bridge.pci_write(ConfigOffset::new(0x4E), ConfigValue::Byte(0x04));
        assert_eq!(
            bridge.bios_rom_effect(),
            ChipsetEffect::BiosRom {
                write_enabled: true,
                lower: false,
                extended: false
            }
        );

        // Bit2 clear, bits 6+7 set -> BIOS write disabled; both rom-access
        // region bits enabled.
        bridge.pci_write(ConfigOffset::new(0x4E), ConfigValue::Byte(0xC0));
        assert_eq!(
            bridge.bios_rom_effect(),
            ChipsetEffect::BiosRom {
                write_enabled: false,
                lower: true,
                extended: true
            }
        );
    }

    #[test]
    fn test_piix3_reset_does_not_touch_bios_write_enable() {
        // Bochs bx_piix3_c::reset() sets pci_conf[0x4e] = 0x03 directly,
        // WITHOUT going through pci_write_handler -- so it never calls
        // DEV_mem_set_bios_write(). The memory-side bios_write_enabled state
        // is deliberately left untouched by a guest reset in upstream Bochs;
        // rusty_box's reset() must not synthesize a deferred update either.
        let mut bridge = BxPiix3::new();
        bridge.pci_write(ConfigOffset::new(0x4E), ConfigValue::Byte(0x07)); // enable BIOS write
        bridge.reset();
        assert_eq!(bridge.pci_conf[0x4E], 0x03, "register value resets");
    }

    // ─── 0x4F / 0x80 I/O APIC enable wiring ──────────────────────────────────
    //
    // Bochs pci2isa.cc pci_write_handler (chipset != I430FX):
    //   case 0x4f: pci_conf[0x4f] = value8 & 0x01;
    //             DEV_ioapic_set_enabled(value8 & 0x01, (pci_conf[0x80]&0x3f)<<10);
    //             if ((value8 & 0x02) != (oldval & 0x02))
    //                 DEV_mem_set_bios_rom_access(BIOS_ROM_1MEG, (value8>>1)&1);
    //   case 0x80: pci_conf[0x80] = value8 & 0x7f;
    //             DEV_ioapic_set_enabled(pci_conf[0x4f]&0x01, (value8&0x3f)<<10);

    #[test]
    fn test_pci4f_signals_ioapic_enable_and_1meg_bit() {
        let mut bridge = BxPiix3::new();
        bridge.reset(); // pci_conf[0x4f] = 0

        // Writing 0x4F stores only bit 0 and always signals an IOAPIC re-sync.
        let effects = bridge.pci_write(ConfigOffset::new(0x4F), ConfigValue::Byte(0x01));
        assert!(effects.ioapic_enable_changed);
        assert_eq!(bridge.pci_conf[0x4F], 0x01);
        assert_eq!(effects.bios_1meg_access, None);

        // Writing bit 1 high signals the 1-meg BIOS access change (only bit 0
        // is stored, so `oldval & 0x02` is always 0 -> fires on any bit-1 write).
        let effects = bridge.pci_write(ConfigOffset::new(0x4F), ConfigValue::Byte(0x03));
        assert!(effects.ioapic_enable_changed);
        assert_eq!(bridge.pci_conf[0x4F], 0x01, "only bit 0 is stored");
        assert_eq!(effects.bios_1meg_access, Some(true));

        // Clearing bit 0 still signals a re-sync (to disable the IOAPIC).
        let effects = bridge.pci_write(ConfigOffset::new(0x4F), ConfigValue::Byte(0x00));
        assert!(effects.ioapic_enable_changed);
        assert_eq!(bridge.pci_conf[0x4F], 0x00);
    }

    #[test]
    fn test_pci80_signals_ioapic_relocate_and_masks_to_7f() {
        let mut bridge = BxPiix3::new();
        bridge.reset();
        let effects = bridge.pci_write(ConfigOffset::new(0x80), ConfigValue::Byte(0xFF));
        assert!(effects.ioapic_enable_changed);
        assert_eq!(bridge.pci_conf[0x80], 0x7F, "value8 & 0x7f");
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn test_apply_ioapic_enable_drives_ioapic_from_pci_conf() {
        use crate::iodev::ioapic::BxIoApic;
        use crate::memory::{BxMemC, BxMemoryStubC};
        let stub = BxMemoryStubC::create_and_init(1 << 20, 1 << 20, 4096).unwrap();
        let mut mem = BxMemC::new(stub, false);
        let mut ioapic = BxIoApic::new();
        ioapic.init(&mut mem).unwrap(); // enabled at 0xFEC00000, like devices.cc

        let mut bridge = BxPiix3::new();
        bridge.reset();

        // The bridge describes the state; the chipset carries it out. This
        // drives both steps by hand so the relocation behaviour stays covered
        // without a whole DeviceManager.
        let apply = |bridge: &BxPiix3, ioapic: &mut BxIoApic, mem: &mut BxMemC| {
            let ChipsetEffect::IoApicEnable {
                enabled,
                base_offset,
            } = bridge.ioapic_enable_effect()
            else {
                panic!("the PIIX3 must describe I/O APIC enable as such")
            };
            ioapic
                .set_enabled_with_mem(enabled, base_offset, mem)
                .unwrap()
        };

        // pci_conf[0x4f]=1, [0x80]=0 -> enabled at default base. Idempotent
        // no-op because init already enabled at 0xFEC00000.
        bridge.pci_conf[0x4F] = 0x01;
        bridge.pci_conf[0x80] = 0x00;
        assert!(!apply(&bridge, &mut ioapic, &mut mem));
        assert!(ioapic.is_enabled());
        assert_eq!(ioapic.base_address(), 0xFEC0_0000);

        // Relocate via 0x80: base offset (0x04 & 0x3f) << 10 = 0x1000.
        bridge.pci_conf[0x80] = 0x04;
        assert!(apply(&bridge, &mut ioapic, &mut mem));
        assert_eq!(ioapic.base_address(), 0xFEC0_1000);

        // Disable via 0x4f bit 0 = 0.
        bridge.pci_conf[0x4F] = 0x00;
        assert!(apply(&bridge, &mut ioapic, &mut mem));
        assert!(!ioapic.is_enabled());
    }
}
