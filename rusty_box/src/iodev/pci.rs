//! PCI Host Bridge (i440FX PMC)
//!
//! Matches Bochs `iodev/pci.cc` (706 lines) + `pci.h` (85 lines).
//!
//! Implements:
//! - i440FX PMC (PCI/Memory Controller) — bus 0, device 0, function 0
//! - PCI configuration address register (port 0xCF8)
//! - PCI configuration data register (port 0xCFC-0xCFF)
//! - PAM (Programmable Attribute Map) registers (0x59-0x5F)
//! - SMRAM control register (0x72)
//! - DRAM Row Boundary Array (DRBA) registers (0x60-0x67)
//!
//! The host bridge is the root of the PCI bus and handles configuration
//! space routing for all PCI devices.

use rusty_box_devices::api::{ChipsetEffect, IoPort, PAM_AREAS, SmramControl};
use rusty_box_devices::pci::{
    ConfigAccess, ConfigOffset, ConfigRead, ConfigValue, DevFn, PciDevice, PciDeviceNumber,
    PciFunctionNumber,
};

#[cfg(feature = "std")]
use crate::snapshot::{
    SnapError, SnapRead, SnapResult, SnapWrite, bounds, checked_snapshot_len_add,
    checked_snapshot_len_mul,
};

#[cfg(feature = "std")]
const PCI_SNAPSHOT_IDENTITY_BYTES: [usize; 9] = [0, 1, 2, 3, 8, 9, 10, 11, 0x0E];

#[cfg(feature = "std")]
fn validate_bridge_snapshot_identity(
    saved: &[u8; PCI_CONF_SIZE],
    live: &[u8; PCI_CONF_SIZE],
) -> SnapResult<()> {
    for index in PCI_SNAPSHOT_IDENTITY_BYTES {
        if saved[index] != live[index] {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Pci(
                crate::snapshot::PciSnapshotFault::I440FXPCIIdentityDoesNotMatchLiveConfiguration,
            )));
        }
    }
    Ok(())
}

#[cfg(feature = "std")]
pub(super) fn check_native_pci_snapshot<E>(qemu_config: bool) -> SnapResult<(), E> {
    if qemu_config {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Pci(
            crate::snapshot::PciSnapshotFault::QemuProfile,
        )));
    }
    Ok(())
}
/// PCI configuration space size (256 bytes per device/function)
const PCI_CONF_SIZE: usize = 256;

/// PCI configuration address port (Bochs: devices.cc uses pci_conf_addr)
pub const PCI_CONFIG_ADDR: IoPort = IoPort::new(0x0CF8);
/// PCI configuration data window: [`PCI_CONFIG_DATA_PORT_COUNT`] ports from
/// 0xCFC, each landing that many bytes into the addressed dword.
pub const PCI_CONFIG_DATA: IoPort = IoPort::new(0x0CFC);
pub const PCI_CONFIG_DATA_PORT_COUNT: u16 = 4;

/// Deferred memory-subsystem updates a host-bridge config-space write
/// requires. Bochs applies PAM/SMRAM to the memory object synchronously
/// inside `pci_write_handler` (pci.cc); here the memory system lives outside
/// the bridge (borrow-separated), so `devices.rs` defers via
/// `PendingPlatformWork::PAM`/`PendingPlatformWork::SMRAM` and drains these
/// flags at the next shared machine boundary once memory is available.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PciBridgeWriteEffects {
    /// A PAM register (0x59-0x5F) changed; memory shadow-RAM types must be re-applied.
    pub pam_changed: bool,
    /// The SMRAM control register (0x72) was written; SMRAM routing must be re-applied.
    pub smram_changed: bool,
}

/// PCI interrupt pin constants (Bochs pci.h)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PciIntPin {
    IntA = 1,
    IntB = 2,
    IntC = 3,
    IntD = 4,
}

// ─── i440FX Host Bridge ─────────────────────────────────────────────────────

/// i440FX PMC (PCI/Memory Controller Hub).
/// Bus 0, Device 0, Function 0.
/// Bochs: bx_pci_bridge_c (pci.h, pci.cc)
#[derive(Debug)]
pub struct BxPciBridge {
    /// PCI configuration space (256 bytes)
    pub pci_conf: [u8; PCI_CONF_SIZE],
    /// DRAM Row Boundary Array (8 entries)
    /// Bochs: DRBA[8] (pci.h)
    drba: [u8; 8],
    /// DRAM detection state (bitmask of changed DRBA registers)
    /// Bochs: dram_detect (pci.h)
    dram_detect: u8,
    #[cfg(feature = "qemu-state")]
    qemu_config: bool,
}

impl Default for BxPciBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl BxPciBridge {
    /// Create a new i440FX host bridge.
    /// Bochs: bx_pci_bridge_c::bx_pci_bridge_c() + init() (pci.cc)
    pub fn new() -> Self {
        let mut bridge = Self {
            pci_conf: [0; PCI_CONF_SIZE],
            drba: [0; 8],
            dram_detect: 0,
            #[cfg(feature = "qemu-state")]
            qemu_config: false,
        };
        bridge.init_pci_conf();
        bridge
    }

    /// Initialize PCI configuration space with i440FX identity.
    /// Bochs: init_pci_conf(0x8086, 0x1237, 0x00, 0x060000, 0x00, 0) (pci.cc)
    fn init_pci_conf(&mut self) {
        // Vendor ID: Intel (0x8086)
        self.pci_conf[0x00] = 0x86;
        self.pci_conf[0x01] = 0x80;
        // Device ID: i440FX (0x1237)
        self.pci_conf[0x02] = 0x37;
        self.pci_conf[0x03] = 0x12;
        // Revision: 0x00
        self.pci_conf[0x08] = 0x00;
        // Class code: Host bridge (0x060000)
        self.pci_conf[0x09] = 0x00;
        self.pci_conf[0x0A] = 0x00;
        self.pci_conf[0x0B] = 0x06;
        // Header type: 0x00 (single-function)
        self.pci_conf[0x0E] = 0x00;
    }

    /// Initialize DRAM row boundary registers based on RAM size.
    /// Bochs: pci.cc (i440FX path)
    pub fn init_dram(&mut self, ramsize_mb: u32) {
        let mut ramsize = ramsize_mb;
        let module_types: [u8; 3] = [128, 32, 8];

        if (ramsize & 0x07) != 0 {
            ramsize = (ramsize & !0x07) + 8;
        }
        if ramsize > 1024 {
            ramsize = 1024;
        }

        let mut drbval: u8 = 0;
        let mut row: usize = 0;
        let mut ti: usize = 0;

        while ramsize > 0 && row < 8 && ti < 3 {
            let mc = ramsize / module_types[ti] as u32;
            ramsize %= module_types[ti] as u32;
            for _ in 0..mc {
                drbval += module_types[ti] >> 3;
                self.drba[row] = drbval;
                row += 1;
                if row == 8 {
                    break;
                }
            }
            ti += 1;
        }
        while row < 8 {
            self.drba[row] = drbval;
            row += 1;
        }

        // Copy DRBA to config space registers 0x60-0x67
        for i in 0..8 {
            self.pci_conf[0x60 + i] = self.drba[i];
        }
    }

    /// Reset the host bridge.
    /// Bochs: bx_pci_bridge_c::reset() (pci.cc) — i440FX path
    pub fn reset(&mut self) {
        #[cfg(feature = "qemu-state")]
        if self.qemu_config {
            reset_qemu_type0_header(&mut self.pci_conf);
            return;
        }
        // Command register (pci.cc)
        self.pci_conf[0x04] = 0x06;
        self.pci_conf[0x05] = 0x00;
        // Status register (pci.cc)
        self.pci_conf[0x06] = 0x80;
        self.pci_conf[0x07] = 0x02;
        // Latency timer and header type
        self.pci_conf[0x0D] = 0x00;
        self.pci_conf[0x0F] = 0x00;
        // Host bridge control (pci.cc)
        self.pci_conf[0x50] = 0x00;
        self.pci_conf[0x51] = 0x01; // i440FX: pci.cc
        self.pci_conf[0x52] = 0x00;
        self.pci_conf[0x53] = 0x80;
        self.pci_conf[0x54] = 0x00;
        self.pci_conf[0x55] = 0x00;
        self.pci_conf[0x56] = 0x00;
        self.pci_conf[0x57] = 0x01;
        self.pci_conf[0x58] = 0x10; // i440FX: pci.cc
        // PAM registers 0x59-0x5F: all zeros (pci.cc)
        for i in 0x59..0x60 {
            self.pci_conf[i] = 0x00;
        }
        // SMRAM control (pci.cc)
        self.pci_conf[0x72] = 0x02;
        // ERRCMD/ERRSTS (pci.cc)
        self.pci_conf[0xB4] = 0x00;
        self.pci_conf[0xB9] = 0x00;
        self.pci_conf[0xBA] = 0x00;
        self.pci_conf[0xBB] = 0x00;

        self.dram_detect = 0;
    }
}

impl PciDevice for BxPciBridge {
    type WriteEffects = PciBridgeWriteEffects;

    const DEVFUNC: DevFn = DevFn::new(PciDeviceNumber::ZERO, PciFunctionNumber::ZERO);

    /// Read from PCI configuration space.
    fn pci_read(&self, access: ConfigAccess) -> ConfigRead {
        ConfigRead::Value(access.read(&self.pci_conf))
    }

    /// Write to PCI configuration space.
    /// Bochs: bx_pci_bridge_c::pci_write_handler() (pci.cc) — i440FX path
    /// Returns which deferred memory-subsystem updates the caller must apply
    /// (PAM registers changed and/or the SMRAM control register was written).
    fn pci_write(&mut self, offset: ConfigOffset, value: ConfigValue) -> PciBridgeWriteEffects {
        #[cfg(feature = "qemu-state")]
        if self.qemu_config {
            let range = write_qemu_type0_config(&mut self.pci_conf, offset, value);
            return PciBridgeWriteEffects {
                pam_changed: range.start < 0x60 && range.end > 0x59,
                smram_changed: range.contains(&0x72),
            };
        }
        let address = offset.get();
        let io_len = value.width().bytes();
        let value = value.bits();
        let mut effects = PciBridgeWriteEffects::default();
        // BARs are read-only (pci.cc)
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
                // Command register (pci.cc) — i440FX
                0x04 => {
                    self.pci_conf[addr] = (value8 & 0x40) | 0x06;
                }
                // Command high byte (pci.cc)
                0x05 => {
                    self.pci_conf[addr] = value8 & 0x01;
                }
                // Status lo — read-only (pci.cc)
                0x06 | 0x0C | 0x0F => {}
                // Status hi — write-1-to-clear (pci.cc) — i440FX path:
                //   value8' = (pci_conf[0x07] & !value8) | 0x02;
                //   pci_conf[addr] &= !value8';
                // which reduces (per-bit) to (oldval & value8) & 0xFD: every
                // bit is old-AND-written, and bit1 is unconditionally forced
                // to 0 (not 1 — the previous formula here had this backwards).
                0x07 => {
                    self.pci_conf[addr] = (oldval & value8) & 0xFD;
                }
                // Latency timer (pci.cc)
                0x0D => {
                    self.pci_conf[addr] = value8 & 0xF8;
                }
                // NBXCFG (pci.cc) — i440FX
                0x50 => {
                    self.pci_conf[addr] = value8 & 0x70;
                }
                // NBXCFG+1 (pci.cc) — i440FX
                0x51 => {
                    self.pci_conf[addr] = (value8 & 0x80) | 0x01;
                }
                // PAM registers (pci.cc)
                0x59..=0x5F => {
                    if value8 != oldval {
                        self.pci_conf[addr] = value8;
                        effects.pam_changed = true;
                        tracing::debug!(
                            "i440FX PAM register {:#04x} = {:#04x} (memory shadowing changed)",
                            addr,
                            value8
                        );
                    }
                }
                // DRBA registers (pci.cc)
                0x60..=0x67 => {
                    self.pci_conf[addr] = value8;
                    let drba_reg = addr & 0x07;
                    let drba_changed = self.pci_conf[0x60 + drba_reg] != self.drba[drba_reg];
                    if drba_changed {
                        self.dram_detect |= 1 << drba_reg;
                    } else if self.dram_detect != 0 {
                        self.dram_detect &= !(1 << drba_reg);
                    }
                }
                // SMRAM control (pci.cc)
                0x72 => {
                    self.smram_control(value8);
                    // Bochs calls mem->disable_smram()/enable_smram() from
                    // inside smram_control() on every write, unconditionally
                    // (no oldval-vs-newval gate like PAM). Mirror that here
                    // via the deferred flag.
                    effects.smram_changed = true;
                }
                // ERRCMD (pci.cc) — preserve bits 1,3 from old, write bits 0,2,4-7 from new
                0x7A => {
                    self.pci_conf[addr] = (value8 & 0xF5) | (self.pci_conf[addr] & 0x0A);
                }
                // Extended SMRAM control (pci.cc case 0x73) — I440BX-only in
                // Bochs; the i440FX case has no matching `if`, so it falls to
                // an implicit no-op. Read-only here.
                0x73 => {}
                // ERRSTS (pci.cc) — read-only in i440FX
                0xB8 => {}
                // AGP aperture size (pci.cc case 0xb4) — I440BX-only; no-op on i440FX.
                0xB4 => {}
                // GART base address bytes (pci.cc case 0xb9/0xba/0xbb) —
                // I440BX-only; no-op on i440FX.
                0xB9 | 0xBA | 0xBB => {}
                // AGP misc control (pci.cc case 0xf0) — I440BX-only; no-op on i440FX.
                0xF0 => {}
                // Default: store value (pci.cc)
                _ => {
                    self.pci_conf[addr] = value8;
                }
            }
        }

        if self.dram_detect > 0 {
            tracing::trace!(
                "DRAM module detection triggered (detect={:#04x})",
                self.dram_detect
            );
        }
        effects
    }
}

impl BxPciBridge {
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
    pub(crate) fn install_qemu_config(&mut self, config: &[u8; PCI_CONF_SIZE]) {
        self.pci_conf = *config;
        self.drba.copy_from_slice(&config[0x60..0x68]);
        self.dram_detect = 0;
        self.qemu_config = true;
    }

    /// Apply the SMRAM control register (0x72) to the memory subsystem.
    /// Bochs: bx_pci_bridge_c::smram_control() (pci.cc) — the
    /// mem->enable_smram()/disable_smram() half of that function. Idempotent:
    /// derives state from the already-committed `pci_conf[0x72]`, so it is
    /// safe to ask any number of times from the shared machine-boundary drain.
    pub fn smram_effect(&self) -> ChipsetEffect {
        let v = self.pci_conf[0x72];
        #[cfg(feature = "qemu-state")]
        if self.qemu_config {
            // D_OPEN exposes RAM outside SMM. G_SMRAME provides the SMM alias.
            let dopen = v & 0x40 != 0;
            let smm_alias = v & 0x08 != 0;
            return ChipsetEffect::Smram(if dopen || smm_alias {
                SmramControl::Enable { dopen, dcls: false }
            } else {
                SmramControl::Disable
            });
        }
        if (v & 0x08) == 0 {
            // SMRAME=0: the window is closed (Bochs pci.cc smram_control).
            return ChipsetEffect::Smram(SmramControl::Disable);
        }
        let dopen = (v & 0x40) != 0;
        let dcls = (v & 0x20) != 0;
        if dopen && dcls {
            // Bochs: BX_PANIC(("SMRAM control: DOPEN not mutually
            // exclusive with DCLS !")). Divergence (intentional, safer):
            // a guest-controlled register write must not crash the host,
            // so we log and treat the illegal combination as SMRAM
            // disabled instead of panicking.
            tracing::error!(
                "SMRAM control: DOPEN and DCLS both set (illegal combo per i440FX                  spec); Bochs would BX_PANIC — disabling SMRAM instead"
            );
            return ChipsetEffect::Smram(SmramControl::Disable);
        }
        ChipsetEffect::Smram(SmramControl::Enable { dopen, dcls })
    }

    /// The shadow-RAM routing the PAM registers currently describe.
    ///
    /// Bochs pci.cc calls `DEV_mem_set_memory_type` per area from inside the
    /// handler. Decoding stays here — which PAM bit means readable is i440FX
    /// knowledge — while the machine performs the routing change.
    ///
    /// Idempotent: derived from the already-committed `pci_conf`, so it is safe
    /// to ask any number of times from the shared machine-boundary drain.
    pub fn shadow_ram_effect(&self) -> ChipsetEffect {
        let mut areas = [[false; 2]; PAM_AREAS];
        areas[12] = self.pam_access(self.pci_conf[0x59] >> 4);

        for reg_idx in 0x5Au8..=0x5F {
            let pam_val = self.pci_conf[reg_idx as usize];
            let base_area = ((reg_idx - 0x5A) as usize) << 1;
            areas[base_area] = self.pam_access(pam_val);
            areas[base_area + 1] = self.pam_access(pam_val >> 4);
        }

        ChipsetEffect::ShadowRam(areas)
    }

    fn pam_access(&self, attributes: u8) -> [bool; 2] {
        let mode = attributes & 3;
        // QEMU's mode 2 uses an unrestricted RAM alias.
        [
            mode & 1 != 0 || (self.uses_qemu_config() && mode == 2),
            mode & 2 != 0,
        ]
    }

    /// SMRAM control register handler.
    /// Bochs: bx_pci_bridge_c::smram_control() (pci.cc)
    fn smram_control(&mut self, value8: u8) {
        let mut v = (value8 & 0x78) | 0x02; // ignore reserved bits

        // If DLCK is set, force DOPEN=0 and keep DLCK=1
        if self.pci_conf[0x72] & 0x10 != 0 {
            v &= 0xBF; // clear DOPEN
            v |= 0x10; // set DLCK
        }

        if (v & 0x08) == 0 {
            // SMRAME=0: disable SMRAM
            tracing::trace!("SMRAM disabled");
        } else {
            let dopen = (v & 0x40) != 0;
            let dcls = (v & 0x20) != 0;
            // Illegal DOPEN&&DCLS combo is logged once, where the state is
            // actually decided/dropped: smram_effect() (tracing::error!).
            tracing::trace!("SMRAM enabled: DOPEN={}, DCLS={}", dopen, dcls);
        }

        tracing::debug!("SMRAM control register set to {:#04x}", v);
        self.pci_conf[0x72] = v;
    }

    /// Exact byte count for this bridge's contribution to the combined PCI
    /// payload. The enclosing PCI codec owns the section-version prefix.
    #[cfg(feature = "std")]
    pub(crate) fn snapshot_v3_body_len(&self) -> SnapResult<u64> {
        check_native_pci_snapshot(self.uses_qemu_config())?;
        let config_len = u64::try_from(PCI_CONF_SIZE).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Pci(
                crate::snapshot::PciSnapshotFault::I440FXConfigSizeDoesNotFitU64,
            ))
        })?;
        let drba_len = u64::try_from(self.drba.len()).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Pci(
                crate::snapshot::PciSnapshotFault::I440FXDRBASizeDoesNotFitU64,
            ))
        })?;
        let mut len = checked_snapshot_len_mul(1, config_len)?;
        len = checked_snapshot_len_add(len, drba_len)?;
        len = checked_snapshot_len_add(len, 1)?;
        if len > bounds::MAX_SNAPSHOT_SECTION_LEN {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Pci(
                crate::snapshot::PciSnapshotFault::I440FXBodyExceedsSectionBound,
            )));
        }
        Ok(len)
    }

    /// Stream the mutable i440FX configuration and DRAM-detection state.
    #[cfg(feature = "std")]
    pub(crate) fn save_snapshot_v3_body<W: SnapWrite>(
        &self,
        writer: &mut W,
    ) -> SnapResult<(), W::Error> {
        check_native_pci_snapshot(self.uses_qemu_config())?;
        writer.write_bytes(&self.pci_conf)?;
        writer.write_bytes(&self.drba)?;
        Ok(writer.write_u8(self.dram_detect)?)
    }

    /// Restore this bridge's contribution to the combined PCI payload.
    ///
    /// This deliberately does not apply PAM or SMRAM side effects; the
    /// machine-level restore hook applies those only after the complete
    /// snapshot has been accepted.
    #[cfg(feature = "std")]
    pub(crate) fn restore_snapshot_v3_body<R: SnapRead>(
        &mut self,
        reader: &mut R,
    ) -> SnapResult<(), R::Error> {
        check_native_pci_snapshot(self.uses_qemu_config())?;
        let mut pci_conf = [0u8; PCI_CONF_SIZE];
        let mut drba = [0u8; 8];
        reader.read_bytes(&mut pci_conf)?;
        reader.read_bytes(&mut drba)?;
        let dram_detect = reader.read_u8()?;

        validate_bridge_snapshot_identity(&pci_conf, &self.pci_conf)
            .map_err(crate::snapshot::SnapError::with_transport)?;

        let mut expected_dram_detect = 0u8;
        for ((&configured, &row_boundary), bit) in pci_conf[0x60..0x68]
            .iter()
            .zip(drba.iter())
            .zip([1u8, 2, 4, 8, 16, 32, 64, 128])
        {
            if configured != row_boundary {
                expected_dram_detect |= bit;
            }
        }
        if dram_detect != expected_dram_detect {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Pci(
                crate::snapshot::PciSnapshotFault::I440FXDRAMDetectionBitsDoNotMatchDRBAState,
            )));
        }

        self.pci_conf = pci_conf;
        self.drba = drba;
        self.dram_detect = dram_detect;
        Ok(())
    }
}

/// PCI masks shared by the QEMU i440FX and PIIX3 Type 0 headers. Neither device
/// registers BARs or a PCI capability that adds writable header bytes.
#[cfg(feature = "qemu-state")]
pub(super) fn write_qemu_type0_config(
    config: &mut [u8; PCI_CONF_SIZE],
    offset: ConfigOffset,
    value: ConfigValue,
) -> core::ops::Range<usize> {
    let start = usize::from(offset.get());
    let end = (start + usize::from(value.width().bytes())).min(config.len());
    let bytes = value.bits().to_le_bytes();
    for (index, written) in (start..end).zip(bytes) {
        let writable = match index {
            0x04 => 0x07,
            0x05 => 0x05,
            0x0C | 0x3C | 0x40..=0xFF => 0xFF,
            _ => 0,
        };
        let clear = if index == 0x07 { written & 0xF9 } else { 0 };
        config[index] = ((config[index] & !writable) | (written & writable)) & !clear;
    }
    start..end
}

#[cfg(feature = "qemu-state")]
pub(super) fn reset_qemu_type0_header(config: &mut [u8; PCI_CONF_SIZE]) {
    config[0x04] &= !0x07;
    config[0x05] &= !0x05;
    config[0x07] &= !0xF9;
    config[0x0C] = 0;
    config[0x3C] = 0;
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "qemu-state")]
    #[test]
    fn qemu_host_bridge_keeps_its_header_and_programs_the_pam_aliases() {
        let mut bridge = BxPciBridge::new();
        let mut config = bridge.pci_conf;
        config[0x08] = 2;
        bridge.install_qemu_config(&config);

        bridge.pci_write(ConfigOffset::new(0x04), ConfigValue::Word(u16::MAX));
        bridge.pci_write(ConfigOffset::new(0x08), ConfigValue::Dword(u32::MAX));
        assert_eq!(&bridge.pci_conf[0x04..0x06], &[7, 5]);
        assert_eq!(&bridge.pci_conf[0x08..0x0C], &[2, 0, 0, 6]);

        let effects = bridge.pci_write(ConfigOffset::new(0x59), ConfigValue::Word(0x3120));
        assert!(effects.pam_changed);
        let ChipsetEffect::ShadowRam(areas) = bridge.shadow_ram_effect() else {
            panic!("expected PAM routing");
        };
        assert_eq!(&areas[..3], &[[true, false], [true, true], [false, false]]);
        assert_eq!(areas[12], [true, true]);

        let effects = bridge.pci_write(ConfigOffset::new(0x72), ConfigValue::Byte(0x6A));
        assert!(effects.smram_changed);
        assert_eq!(
            bridge.smram_effect(),
            ChipsetEffect::Smram(SmramControl::Enable {
                dopen: true,
                dcls: false,
            })
        );
    }

    #[test]
    fn test_pci_bridge_new() {
        let bridge = BxPciBridge::new();
        // Vendor ID: Intel
        assert_eq!(bridge.pci_conf[0x00], 0x86);
        assert_eq!(bridge.pci_conf[0x01], 0x80);
        // Device ID: i440FX
        assert_eq!(bridge.pci_conf[0x02], 0x37);
        assert_eq!(bridge.pci_conf[0x03], 0x12);
        // Class: Host bridge
        assert_eq!(bridge.pci_conf[0x0B], 0x06);
    }

    #[test]
    fn test_pci_bridge_reset() {
        let mut bridge = BxPciBridge::new();
        bridge.pci_conf[0x59] = 0xFF;
        bridge.reset();
        // PAM should be cleared
        assert_eq!(bridge.pci_conf[0x59], 0x00);
        // Command register
        assert_eq!(bridge.pci_conf[0x04], 0x06);
        // SMRAM
        assert_eq!(bridge.pci_conf[0x72], 0x02);
    }

    #[test]
    fn test_pci_device_macro() {
        assert_eq!(
            DevFn::new(PciDeviceNumber::ZERO, PciFunctionNumber::ZERO).encoded(),
            0x00
        ); // Device 0, Func 0
        assert_eq!(
            DevFn::new(PciDeviceNumber::ONE, PciFunctionNumber::ZERO).encoded(),
            0x08
        ); // Device 1, Func 0
        assert_eq!(
            DevFn::new(PciDeviceNumber::ONE, PciFunctionNumber::ONE).encoded(),
            0x09
        ); // Device 1, Func 1
        assert_eq!(
            DevFn::new(PciDeviceNumber::ONE, PciFunctionNumber::THREE).encoded(),
            0x0B
        ); // Device 1, Func 3
    }

    #[test]
    fn test_dram_init_32mb() {
        let mut bridge = BxPciBridge::new();
        bridge.init_dram(32);
        // 32MB = 4 * 8MB modules -> drbval increments by 1 (8>>3=1) per row
        // Actually: type[0]=128, 32/128=0; type[1]=32, 32/32=1 -> drbval=4
        assert_eq!(bridge.drba[0], 4); // 32 >> 3 = 4
        for i in 1..8 {
            assert_eq!(bridge.drba[i], 4);
        }
    }

    #[test]
    fn test_pci_write_command_reg() {
        let mut bridge = BxPciBridge::new();
        bridge.reset();
        // Write to command register — only bit 6 writable, others forced
        bridge.pci_write(ConfigOffset::new(0x04), ConfigValue::Byte(0xFF));
        assert_eq!(bridge.pci_conf[0x04], 0x46); // (0xFF & 0x40) | 0x06
    }

    #[test]
    fn test_pci_write_bar_region_ignored() {
        let mut bridge = BxPciBridge::new();
        bridge.reset();
        let old_10 = bridge.pci_conf[0x10];
        bridge.pci_write(ConfigOffset::new(0x10), ConfigValue::Dword(0xFFFFFFFF));
        // BAR region (0x10-0x33) writes are ignored
        assert_eq!(bridge.pci_conf[0x10], old_10);
    }

    #[test]
    fn test_smram_dlck() {
        let mut bridge = BxPciBridge::new();
        bridge.reset();
        // Set DLCK (bit 4) — should lock DOPEN to 0
        bridge.pci_write(ConfigOffset::new(0x72), ConfigValue::Byte(0x18)); // SMRAME=1, DLCK=1
        assert_ne!(bridge.pci_conf[0x72] & 0x10, 0); // DLCK set
        // Try to set DOPEN — should fail because DLCK is set
        bridge.pci_write(ConfigOffset::new(0x72), ConfigValue::Byte(0x48)); // DOPEN=1
        assert_eq!(bridge.pci_conf[0x72] & 0x40, 0); // DOPEN stays 0
    }

    // ─── status register (0x06/0x07) write-1-to-clear ────────────────────────
    //
    // Bochs pci.cc bx_pci_bridge_c::pci_write_handler case 0x07 (i440FX path):
    //   value8 = (pci_conf[0x07] & ~value8) | 0x02;
    //   pci_conf[addr] &= ~value8;
    // Algebraically this reduces to: new = (old & written) & 0xFD, so bit1
    // reads back 0 after any write even though reset() sets it.

    #[test]
    fn test_status_reg_write1_to_clear_matches_bochs_formula() {
        let mut bridge = BxPciBridge::new();
        bridge.reset();

        // Seed a known "before" state directly (bypassing pci_write).
        bridge.pci_conf[0x07] = 0xAA; // 1010_1010
        bridge.pci_write(ConfigOffset::new(0x07), ConfigValue::Byte(0xF0)); // write 1111_0000
        // Bochs: new = (0xAA & 0xF0) & 0xFD = 0xA0 & 0xFD = 0xA0
        assert_eq!(bridge.pci_conf[0x07], 0xA0);

        // Bit1 (0x02) is unconditionally cleared by the formula, even though
        // reset() sets it.
        bridge.pci_conf[0x07] = 0x02; // only the reset "always" bit set
        bridge.pci_write(ConfigOffset::new(0x07), ConfigValue::Byte(0xFF)); // guest clears everything
        assert_eq!(
            bridge.pci_conf[0x07], 0x00,
            "Bochs formula forces bit1 to 0 on any write, not 1"
        );

        // Writing 0x00 (guest "touches nothing" under naive RW1C intuition)
        // actually zeroes the whole byte per Bochs's exact formula — a
        // faithful (if surprising) parity requirement, not a bug to "fix".
        bridge.pci_conf[0x07] = 0xFD;
        bridge.pci_write(ConfigOffset::new(0x07), ConfigValue::Byte(0x00));
        assert_eq!(bridge.pci_conf[0x07], 0x00);
    }

    #[test]
    fn test_status_reg_low_byte_always_read_only() {
        let mut bridge = BxPciBridge::new();
        bridge.reset();
        let before = bridge.pci_conf[0x06];
        bridge.pci_write(ConfigOffset::new(0x06), ConfigValue::Byte(0xFF));
        assert_eq!(bridge.pci_conf[0x06], before);
    }

    // ─── i440FX read-only registers (pci.cc case list) ────────────────────────
    // Bochs's i440FX pci_write_handler falls through to a no-op for these
    // registers (their `case`s are guarded by `chipset == BX_PCI_CHIPSET_I440BX`,
    // which is never true for our i440FX-only bridge): 0x73, 0xB4, 0xB9, 0xBA,
    // 0xBB, 0xF0.

    #[test]
    fn test_i440fx_extra_read_only_registers_ignore_writes() {
        let mut bridge = BxPciBridge::new();
        bridge.reset();

        for addr in [0x73u8, 0xB4, 0xB9, 0xBA, 0xBB, 0xF0] {
            let before = bridge.pci_conf[addr as usize];
            bridge.pci_write(ConfigOffset::new(addr), ConfigValue::Byte(0xFF));
            assert_eq!(
                bridge.pci_conf[addr as usize], before,
                "register {addr:#04x} must be read-only on the i440FX bridge"
            );
        }
    }

    // ─── SMRAM control register (0x72) decodes to the SMRAM effect (Bochs
    // pci.cc bx_pci_bridge_c::smram_control) ─────────────────────────────────

    #[test]
    fn smram_effect_derives_state_from_register() {
        let mut bridge = BxPciBridge::new();
        bridge.reset();

        // SMRAME|DOPEN (0x48): SMRAM open, unrestricted (DOPEN=1, DCLS=0).
        let effects = bridge.pci_write(ConfigOffset::new(0x72), ConfigValue::Byte(0x48));
        assert!(effects.smram_changed);
        assert_eq!(
            bridge.smram_effect(),
            ChipsetEffect::Smram(SmramControl::Enable {
                dopen: true,
                dcls: false
            })
        );

        // SMRAME off (0x02): SMRAM fully disabled.
        let effects = bridge.pci_write(ConfigOffset::new(0x72), ConfigValue::Byte(0x02));
        assert!(effects.smram_changed);
        assert_eq!(
            bridge.smram_effect(),
            ChipsetEffect::Smram(SmramControl::Disable)
        );

        // Illegal DOPEN&&DCLS combo (SMRAME|DOPEN|DCLS = 0x68): Bochs
        // BX_PANICs here; we must not panic the host on a guest register
        // write, so we log and describe it as disabled instead.
        let effects = bridge.pci_write(ConfigOffset::new(0x72), ConfigValue::Byte(0x68));
        assert!(effects.smram_changed);
        assert_eq!(
            bridge.smram_effect(),
            ChipsetEffect::Smram(SmramControl::Disable)
        );
    }
}
