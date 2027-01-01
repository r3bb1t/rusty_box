#![allow(dead_code)]
//! PIIX4 ACPI Power Management Controller
//!
//! Matches Bochs `iodev/acpi.cc` (583 lines) + `acpi.h` (88 lines).
//!
//! Implements:
//! - PM1a Event Block (PMSTS, PMEN) — status and enable registers
//! - PM1a Control Block (PMCNTRL) — sleep/wake control
//! - PM Timer Block (PMTMR) — 24-bit free-running 3.579545 MHz timer
//! - General Purpose registers (GPSTS, GLBSTS, DEVSTS, etc.)
//! - SMBus controller (host interface registers)
//! - PCI configuration space (PIIX4 PM function, bus 0, dev 1, func 3)
//! - SCI interrupt generation on IRQ 9
//! - ACPI enable/disable via SMI command port (0xB2)
//!
//! The PM timer is the primary time source for ACPI-aware operating systems.
//! It runs at exactly 3,579,545 Hz (the NTSC color subcarrier frequency)
//! and wraps every ~4.69 seconds (24-bit counter); its top bit, which
//! raises TMROF_STS, flips every ~2.34 seconds.

use bitflags::bitflags;
use rusty_box_core::time::VmClock;
use rusty_box_devices::pci::{
    ConfigAccess, ConfigOffset, ConfigRead, ConfigValue, DevFn, PciDeviceNumber, PciFunctionNumber,
};

use super::IoPort;
#[cfg(feature = "qemu-state")]
mod qemu;
#[cfg(feature = "qemu-state")]
pub(crate) use qemu::QemuPmRuntime;

#[cfg(feature = "std")]
use crate::snapshot::{
    SNAPSHOT_SECTION_VERSION, SnapError, SnapRead, SnapResult, SnapWrite, bounds,
    checked_snapshot_len_add, checked_snapshot_len_mul,
};

/// PM timer frequency: 3.579545 MHz (ACPI spec, section 4.7.3.3)
const PM_FREQ: u64 = 3_579_545;

/// Debug I/O port address (Bochs acpi.cc)
pub(crate) const ACPI_DBG_IO_ADDR: IoPort = IoPort::new(0xB044);

/// SMI command port (ACPI spec — FADT SmiCmd field)
/// The BIOS writes ACPI_ENABLE/ACPI_DISABLE here.
const SMI_CMD_PORT: IoPort = IoPort::new(0x00B2);

/// ACPI enable command value (Bochs acpi.cc)
const ACPI_ENABLE: u8 = 0xF1;
/// ACPI disable command value (Bochs acpi.cc)
const ACPI_DISABLE: u8 = 0xF0;

// ─── PM Status Register bits (Bochs acpi.cc) ──────────────────────────

bitflags! {
    /// PM1 Status Register bits (offset 0x00 from PM base)
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct PmStatus: u16 {
        /// Timer overflow status (bit 0) — set when 24-bit timer wraps
        const TMROF_STS = 1 << 0;
        /// Bus master status (bit 4)
        const BM_STS    = 1 << 4;
        /// Global status (bit 5)
        const GBL_STS   = 1 << 5;
        /// Power button status (bit 8)
        const PWRBTN_STS = 1 << 8;
        /// Sleep button status (bit 9)
        const SLPBTN_STS = 1 << 9;
        /// RTC alarm status (bit 10)
        const RTC_STS   = 1 << 10;
        /// Resume status (bit 15) — set after wake from S3
        const RSM_STS   = 1 << 15;
    }
}

bitflags! {
    /// PM1 Enable Register bits (offset 0x02 from PM base)
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct PmEnable: u16 {
        /// Timer overflow enable (bit 0)
        const TMROF_EN  = 1 << 0;
        /// Global enable (bit 5)
        const GBL_EN    = 1 << 5;
        /// Power button enable (bit 8)
        const PWRBTN_EN = 1 << 8;
        /// RTC enable (bit 10)
        const RTC_EN    = 1 << 10;
    }
}

bitflags! {
    /// PM1 Control Register bits (offset 0x04 from PM base)
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct PmControl: u16 {
        /// SCI enable (bit 0) — when set, SCI interrupts are enabled
        const SCI_EN  = 1 << 0;
        /// Bus master reload (bit 1)
        const BM_RLD  = 1 << 1;
        /// Global release (bit 2)
        const GBL_RLS = 1 << 2;
        /// Suspend enable (bit 13) — triggers sleep state transition
        const SUS_EN  = 1 << 13;
    }
}

/// What an ACPI config-space write asks the machine to do. The PM and SMBus
/// register blocks each live at a programmable I/O base, and the controller
/// cannot move its own port registrations.
///
/// Bochs re-registers them inline in `pci_write_handler` (acpi.cc); here the
/// I/O bus lives outside the device, so the request travels back as data.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AcpiWriteEffects {
    pub pm_base_changed: bool,
    pub sm_base_changed: bool,
}

/// I/O access mask for PM register space (64 ports).
/// Each entry is a bitmask: bit 0 = byte, bit 1 = word, bit 2 = dword.
/// Bochs acpi.cc
const ACPI_PM_IOMASK: [u8; 64] = [
    3, 0, 3, 0, 3, 0, 0, 0, 4, 0, 0, 0, 3, 1, 3, 1, 7, 1, 3, 1, 1, 1, 0, 0, 3, 1, 0, 0, 7, 1, 3, 1,
    3, 1, 0, 0, 0, 0, 0, 0, 7, 1, 3, 1, 7, 1, 3, 1, 1, 1, 1, 0, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// I/O access mask for SMBus register space (16 ports).
/// Bochs acpi.cc
const ACPI_SM_IOMASK: [u8; 16] = [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 0, 2, 0, 0, 0];

#[cfg(feature = "qemu-state")]
pub(super) const QEMU_GPE_BASE: IoPort = IoPort::new(0xAFE0);
#[cfg(feature = "qemu-state")]
pub(super) const QEMU_GPE_PORT_COUNT: u16 = 4;
#[cfg(feature = "qemu-state")]
pub(super) const QEMU_CPU_HOTPLUG_BASE: IoPort = IoPort::new(0xAF00);
#[cfg(feature = "qemu-state")]
pub(super) const QEMU_CPU_HOTPLUG_PORT_COUNT: u16 = 12;

// ─── SMBus state ─────────────────────────────────────────────────────────────

/// SMBus host controller state (Bochs acpi.h)
#[derive(Debug, Clone, Default)]
pub struct SmBusState {
    pub stat: u8,
    pub ctl: u8,
    pub cmd: u8,
    pub addr: u8,
    pub data0: u8,
    pub data1: u8,
    pub index: u8,
    pub data: [u8; 32],
}

// ─── PCI Configuration Space ─────────────────────────────────────────────────

/// PCI configuration space size
const PCI_CONF_SIZE: usize = 256;

use super::realtime::RealtimeClock;

// ─── ACPI Controller ─────────────────────────────────────────────────────────

/// PIIX4 ACPI Power Management controller.
/// Bochs: bx_acpi_ctrl_c (acpi.h, acpi.cc)
#[derive(Debug)]
pub struct BxAcpiCtrl {
    /// PCI device/function number (PIIX4: bus 0, dev 1, func 3 = 0x0B)
    pub devfunc: u8,

    /// PM I/O base address (from PCI config 0x40-0x43, masked to 64-port alignment)
    pub pm_base: u32,
    /// SMBus I/O base address (from PCI config 0x90-0x93, masked to 16-port alignment)
    pub sm_base: u32,

    /// PM1 Status Register (Bochs: s.pmsts)
    pmsts: u16,
    /// PM1 Enable Register (Bochs: s.pmen)
    pmen: u16,
    /// PM1 Control Register (Bochs: s.pmcntrl)
    pmcntrl: u16,
    /// Next timer overflow time in PM timer ticks (24-bit wrap boundary)
    tmr_overflow_time: u64,
    /// Fixed PC-system timer registered for PM timer overflow ownership.
    ///
    /// This is initialized by the device manager and deliberately survives a
    /// soft reset, matching the lifetime of Bochs's virtual timer slot.
    pub(crate) overflow_timer_handle: Option<usize>,

    /// Generic PM register space (56 bytes, Bochs: s.pmreg[0x38])
    pmreg: [u8; 0x38],

    /// SMBus host controller state
    smbus: SmBusState,

    /// PCI configuration space (256 bytes)
    pub pci_conf: [u8; PCI_CONF_SIZE],

    /// Elapsed time supplied by the caller when external timing is enabled.
    /// A hardware reset leaves the reading alone.
    realtime: Option<RealtimeClock>,
    #[cfg(feature = "qemu-state")]
    qemu: Option<qemu::QemuPmRuntime>,

    /// IRQ 9 level (SCI) — the emulator loop syncs this to the PIC.
    pub irq9_level: bool,

    /// A `generate_smi` fired with APMC_EN set (Bochs acpi.cc
    /// `apic_bus_deliver_smi()`); the emulator drains this at the scheduler
    /// boundary and delivers the SMI to CPU 0. Transient (set by an OUT to
    /// SMI_CMD, consumed at the very next boundary before any further guest
    /// instruction), so it is deliberately not snapshotted — snapshots are
    /// taken at serviced boundaries where it is always clear.
    pub(crate) smi_request_pending: bool,

    /// The guest entered S5 (PM1_CNT SLP_EN with SLP_TYP=0). Bochs acpi.cc sets
    /// `bx_user_quit = 1` and BX_FATALs; the emulator drains this at the
    /// scheduler boundary and stops the run loop gracefully instead. Transient
    /// (consumed at the very next boundary), so not snapshotted — same argument
    /// as `smi_request_pending`.
    pub(crate) soft_off_pending: bool,

    /// The guest entered S3 (PM1_CNT SLP_EN with SLP_TYP=1). Bochs acpi.cc does
    /// `DEV_cmos_set_reg(0xF, 0xFE)` then `bx_pc_system.Reset(BX_RESET_HARDWARE)`.
    /// The CMOS byte is applied in the same I/O dispatch (DeviceManager can reach
    /// the CMOS there); this flag carries the reset request to the boundary.
    /// Transient — drained by `take_reset_request` at the next boundary.
    pub(crate) suspend_to_ram_pending: bool,

    /// A machine reset requested by the ACPI controller (S3). Drained by
    /// `DeviceManager::take_reset_request` alongside the port92/keyboard/PIIX3
    /// producers. Transient — never snapshotted (a snapshot is only taken at a
    /// serviced boundary, where the request has already been consumed).
    pub(crate) reset_request: Option<crate::cpu::ResetReason>,

    /// Whether PM I/O ports are registered (tracks pm_base changes)
    pub(crate) pm_ports_registered: bool,
    /// Whether SM I/O ports are registered (tracks sm_base changes)
    pub(crate) sm_ports_registered: bool,

    /// When true, seed QEMU-like PM base defaults for UEFI firmware (OVMF).
    pub uefi_enabled: bool,
}

/// Deferred ACPI topology and timer binding selected by a restored snapshot.
///
/// The parent restore transaction validates the timer owner and atomically
/// relocates from the live PM/SM I/O ranges before committing these bases.
#[cfg(feature = "std")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpiSnapshotRestore {
    pub(crate) pm_base: u32,
    pub(crate) sm_base: u32,
    pub(crate) overflow_timer_handle: Option<usize>,
}

impl Default for BxAcpiCtrl {
    fn default() -> Self {
        Self::new()
    }
}

impl BxAcpiCtrl {
    #[cfg(feature = "std")]
    #[cfg(feature = "std")]
    fn validate_snapshot_v3_pci_identity(pci_conf: &[u8; PCI_CONF_SIZE]) -> SnapResult<()> {
        const PIIX4_PM_IDENTITY: [(usize, u8); 8] = [
            (0x00, 0x86),
            (0x01, 0x80),
            (0x02, 0x13),
            (0x03, 0x71),
            (0x08, 0x03),
            (0x09, 0x00),
            (0x0A, 0x80),
            (0x0B, 0x06),
        ];

        for &(offset, expected) in &PIIX4_PM_IDENTITY {
            if pci_conf[offset] != expected {
                return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                    crate::snapshot::AcpiSnapshotFault::ImmutablePCIIdentityDiffers,
                )));
            }
        }
        Ok(())
    }

    #[cfg(feature = "std")]
    fn validate_snapshot_v3_bases(
        pm_base: u32,
        sm_base: u32,
        pci_conf: &[u8; PCI_CONF_SIZE],
    ) -> SnapResult<()> {
        let pmbar = u32::from_le_bytes([
            pci_conf[0x40],
            pci_conf[0x41],
            pci_conf[0x42],
            pci_conf[0x43],
        ]);
        let smbar = u32::from_le_bytes([
            pci_conf[0x90],
            pci_conf[0x91],
            pci_conf[0x92],
            pci_conf[0x93],
        ]);

        let pm_low = pmbar & 0x3F;
        if (pm_low != 0 && pm_low != 1)
            || pm_base & 0x3F != 0
            || pm_base > 0xFFC0
            || pm_base != pmbar & 0xFFC0
        {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                crate::snapshot::AcpiSnapshotFault::PMBaseMalformedOrDoesNotMatchPCIBAR,
            )));
        }

        let sm_low = smbar & 0x0F;
        if (sm_low != 0 && sm_low != 1)
            || sm_base & 0x0F != 0
            || sm_base > 0xFFF0
            || sm_base != smbar & 0xFFF0
        {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                crate::snapshot::AcpiSnapshotFault::SMBusBaseMalformedOrDoesNotMatchPCIBAR,
            )));
        }

        Ok(())
    }

    #[cfg(feature = "std")]
    #[allow(clippy::too_many_arguments)]
    fn validate_snapshot_v3_state(
        &self,
        devfunc: u8,
        uefi_enabled: bool,
        pmsts: u16,
        pmen: u16,
        pmcntrl: u16,
        smbus_index: u8,
        pci_conf: &[u8; PCI_CONF_SIZE],
        pm_base: u32,
        sm_base: u32,
    ) -> SnapResult<()> {
        const PM_STATUS_MASK: u16 = 0x8731;
        const PM_ENABLE_MASK: u16 = 0x0521;
        const PM_CONTROL_MASK: u16 = 0x3C07;

        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_pm() {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                crate::snapshot::AcpiSnapshotFault::QemuProfile,
            )));
        }
        if devfunc != self.devfunc {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                crate::snapshot::AcpiSnapshotFault::PCIDeviceFunctionDiffersFromLiveConfiguration,
            )));
        }
        if uefi_enabled != self.uefi_enabled {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                crate::snapshot::AcpiSnapshotFault::UEFIConfigurationDiffersFromLiveConfiguration,
            )));
        }
        if pmsts & !PM_STATUS_MASK != 0
            || pmen & !PM_ENABLE_MASK != 0
            || pmcntrl & !PM_CONTROL_MASK != 0
        {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                crate::snapshot::AcpiSnapshotFault::PMRegisterContainsReservedBits,
            )));
        }
        if usize::from(smbus_index) >= 32 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                crate::snapshot::AcpiSnapshotFault::SMBusBlockIndexInvalid,
            )));
        }

        Self::validate_snapshot_v3_pci_identity(pci_conf)?;
        Self::validate_snapshot_v3_bases(pm_base, sm_base, pci_conf)
    }
}

#[cfg(feature = "std")]
impl crate::snapshot::SnapshotSection for BxAcpiCtrl {
    type Fault = crate::snapshot::PcSnapshotFault;
    type Restored = AcpiSnapshotRestore;

    const TAG: rusty_box_core::snap::SectionTag =
        rusty_box_core::snap::SectionTag::new(crate::snapshot::SEC_ACPI);

    /// Exact byte count for the single-section ACPI v3 payload.
    fn snapshot_len(&self) -> SnapResult<rusty_box_core::snap::SectionLength> {
        let len = (|| -> SnapResult<u64> {
            self.validate_snapshot_v3_state(
                self.devfunc,
                self.uefi_enabled,
                self.pmsts,
                self.pmen,
                self.pmcntrl,
                self.smbus.index,
                &self.pci_conf,
                self.pm_base,
                self.sm_base,
            )?;

            let pmreg_len = checked_snapshot_len_mul(
                u64::try_from(self.pmreg.len()).map_err(|_| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                        crate::snapshot::AcpiSnapshotFault::PMRegisterLengthDoesNotFit,
                    ))
                })?,
                1,
            )?;
            let smbus_data_len = checked_snapshot_len_mul(
                u64::try_from(self.smbus.data.len()).map_err(|_| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                        crate::snapshot::AcpiSnapshotFault::SMBusDataLengthDoesNotFit,
                    ))
                })?,
                1,
            )?;
            let pci_conf_len = checked_snapshot_len_mul(
                u64::try_from(self.pci_conf.len()).map_err(|_| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                        crate::snapshot::AcpiSnapshotFault::PCIConfigLengthDoesNotFit,
                    ))
                })?,
                1,
            )?;
            let pm_register_len = checked_snapshot_len_mul(3, 2)?;
            let smbus_register_len = checked_snapshot_len_mul(7, 1)?;
            let base_len = checked_snapshot_len_mul(2, 4)?;

            let mut len = 0;
            for component_len in [
                4,
                1,
                1,
                pm_register_len,
                8,
                1,
                pmreg_len,
                smbus_register_len,
                smbus_data_len,
                pci_conf_len,
                1,
                1,
                base_len,
            ] {
                len = checked_snapshot_len_add(len, component_len)?;
            }
            if let Some(handle) = self.overflow_timer_handle {
                u64::try_from(handle).map_err(|_| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                        crate::snapshot::AcpiSnapshotFault::TimerHandleDoesNotFit,
                    ))
                })?;
                len = checked_snapshot_len_add(len, 8)?;
            }
            if self.realtime.is_some() {
                len = checked_snapshot_len_add(len, 8)?;
            }
            if len > bounds::MAX_SNAPSHOT_SECTION_LEN {
                return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                    crate::snapshot::AcpiSnapshotFault::PayloadExceedsImplementationBound,
                )));
            }
            Ok(len)
        })()?;
        Ok(rusty_box_core::snap::SectionLength::new(len))
    }

    /// Stream all serializable ACPI state into a versioned v3 section payload.
    fn save<W: SnapWrite>(&self, writer: &mut W) -> SnapResult<(), W::Error> {
        self.snapshot_len()
            .map_err(crate::snapshot::SnapError::with_transport)?;

        writer.write_u32(SNAPSHOT_SECTION_VERSION)?;
        writer.write_u8(self.devfunc)?;
        writer.write_bool(self.uefi_enabled)?;
        writer.write_u16(self.pmsts)?;
        writer.write_u16(self.pmen)?;
        writer.write_u16(self.pmcntrl)?;
        writer.write_u64(self.tmr_overflow_time)?;
        writer.write_bool(self.overflow_timer_handle.is_some())?;
        if let Some(handle) = self.overflow_timer_handle {
            writer.write_u64(u64::try_from(handle).map_err(|_| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                    crate::snapshot::AcpiSnapshotFault::TimerHandleDoesNotFit,
                ))
            })?)?;
        }
        writer.write_bytes(&self.pmreg)?;
        writer.write_u8(self.smbus.stat)?;
        writer.write_u8(self.smbus.ctl)?;
        writer.write_u8(self.smbus.cmd)?;
        writer.write_u8(self.smbus.addr)?;
        writer.write_u8(self.smbus.data0)?;
        writer.write_u8(self.smbus.data1)?;
        writer.write_u8(self.smbus.index)?;
        writer.write_bytes(&self.smbus.data)?;
        writer.write_bytes(&self.pci_conf)?;
        // An emulated PM clock is the machine clock, which the PC-system
        // section carries. An external one is supplied time, which no other section
        // has, so its reading at the save travels here.
        writer.write_bool(self.realtime.is_some())?;
        if let Some(usec) = self.realtime_usec() {
            writer.write_u64(usec)?;
        }
        writer.write_bool(self.irq9_level)?;
        writer.write_u32(self.pm_base)?;
        Ok(writer.write_u32(self.sm_base)?)
    }

    /// Restore ACPI state without changing live I/O registrations.
    ///
    /// PM/SM bases and the raw timer slot are returned for parent-owned
    /// validation and atomic topology relocation.
    fn restore<R: SnapRead>(
        &mut self,
        reader: &mut R,
    ) -> SnapResult<AcpiSnapshotRestore, R::Error> {
        let section_version = reader.read_u32()?;
        if section_version != SNAPSHOT_SECTION_VERSION {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                crate::snapshot::AcpiSnapshotFault::UnsupportedACPISectionVersion,
            )));
        }

        let devfunc = reader.read_u8()?;
        let uefi_enabled = reader.read_bool()?;
        let pmsts = reader.read_u16()?;
        let pmen = reader.read_u16()?;
        let pmcntrl = reader.read_u16()?;
        let tmr_overflow_time = reader.read_u64()?;
        let overflow_timer_handle = if reader.read_bool()? {
            Some(usize::try_from(reader.read_u64()?).map_err(|_| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                    crate::snapshot::AcpiSnapshotFault::TimerHandleDoesNotFitHostIndex,
                ))
            })?)
        } else {
            None
        };
        let mut pmreg = [0; 0x38];
        reader.read_bytes(&mut pmreg)?;
        let smbus_stat = reader.read_u8()?;
        let smbus_ctl = reader.read_u8()?;
        let smbus_cmd = reader.read_u8()?;
        let smbus_addr = reader.read_u8()?;
        let smbus_data0 = reader.read_u8()?;
        let smbus_data1 = reader.read_u8()?;
        let smbus_index = reader.read_u8()?;
        let mut smbus_data = [0; 32];
        reader.read_bytes(&mut smbus_data)?;
        let mut pci_conf = [0; PCI_CONF_SIZE];
        reader.read_bytes(&mut pci_conf)?;
        let realtime_usec = if reader.read_bool()? {
            Some(reader.read_u64()?)
        } else {
            None
        };
        let irq9_level = reader.read_bool()?;
        let pm_base = reader.read_u32()?;
        let sm_base = reader.read_u32()?;

        self.validate_snapshot_v3_state(
            devfunc,
            uefi_enabled,
            pmsts,
            pmen,
            pmcntrl,
            smbus_index,
            &pci_conf,
            pm_base,
            sm_base,
        )
        .map_err(crate::snapshot::SnapError::with_transport)?;
        if realtime_usec.is_some() != self.realtime.is_some() {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Acpi(
                crate::snapshot::AcpiSnapshotFault::RealtimeConfigurationDoesNotMatch,
            )));
        }
        // The realtime PM clock resumes at the reading it was saved with: the
        // host time between the save and this restore is not guest time.
        let realtime = realtime_usec.map(RealtimeClock::reading);

        self.pmsts = pmsts;
        self.pmen = pmen;
        self.pmcntrl = pmcntrl;
        self.tmr_overflow_time = tmr_overflow_time;
        self.pmreg = pmreg;
        self.smbus = SmBusState {
            stat: smbus_stat,
            ctl: smbus_ctl,
            cmd: smbus_cmd,
            addr: smbus_addr,
            data0: smbus_data0,
            data1: smbus_data1,
            index: smbus_index,
            data: smbus_data,
        };
        self.pci_conf = pci_conf;
        self.realtime = realtime;
        self.irq9_level = irq9_level;

        Ok(AcpiSnapshotRestore {
            pm_base,
            sm_base,
            overflow_timer_handle,
        })
    }
}

impl BxAcpiCtrl {
    /// The device's single scheduler timer — the PM-clock overflow.
    pub(crate) const OVERFLOW_TIMER_LOCAL: u16 = 0;

    /// Derive SCI against the restored machine clock without injecting an edge.
    #[cfg(feature = "std")]
    pub(crate) fn post_restore_snapshot_v3(&mut self, clock: VmClock) -> bool {
        self.pm_update_sci(clock);
        self.irq9_level
    }

    /// Create a new ACPI controller instance.
    /// Bochs: bx_acpi_ctrl_c::bx_acpi_ctrl_c() (acpi.cc)
    pub fn new() -> Self {
        let mut ctrl = Self {
            devfunc: 0x0B, // BX_PCI_DEVICE(1, 3) = (1 << 3) | 3 = 0x0B
            pm_base: 0,
            sm_base: 0,
            pmsts: 0,
            pmen: 0,
            pmcntrl: 0,
            tmr_overflow_time: 0xFF_FFFF, // 24-bit max (Bochs acpi.cc)
            overflow_timer_handle: None,
            pmreg: [0; 0x38],
            smbus: SmBusState::default(),
            pci_conf: [0; PCI_CONF_SIZE],
            realtime: None,
            #[cfg(feature = "qemu-state")]
            qemu: None,
            irq9_level: false,
            smi_request_pending: false,
            soft_off_pending: false,
            suspend_to_ram_pending: false,
            reset_request: None,
            pm_ports_registered: false,
            sm_ports_registered: false,
            uefi_enabled: false,
        };
        ctrl.init_pci_conf();
        ctrl
    }

    /// Initialize PCI configuration space with PIIX4 PM identity.
    /// Bochs: init_pci_conf(0x8086, 0x7113, 0x03, 0x068000, 0x00, 0) (acpi.cc)
    fn init_pci_conf(&mut self) {
        // Vendor ID: Intel (0x8086)
        self.pci_conf[0x00] = 0x86;
        self.pci_conf[0x01] = 0x80;
        // Device ID: PIIX4 PM (0x7113)
        self.pci_conf[0x02] = 0x13;
        self.pci_conf[0x03] = 0x71;
        // Revision: 0x03
        self.pci_conf[0x08] = 0x03;
        // Class code: Bridge / Other (0x068000)
        self.pci_conf[0x09] = 0x00;
        self.pci_conf[0x0A] = 0x80;
        self.pci_conf[0x0B] = 0x06;
    }

    /// Reset the ACPI controller.
    /// Bochs: bx_acpi_ctrl_c::reset() (acpi.cc)
    /// The chipset store this controller is asking for, if any.
    ///
    /// Bochs acpi.cc PM1_CNT suspend-to-ram (S3) calls `DEV_cmos_set_reg(0xF,
    /// 0xFE)` — the shutdown-status byte the BIOS reads on the resume path —
    /// before requesting the hardware reset. A device reaches only its own
    /// state, so the store is described here and performed by the chipset.
    pub(crate) fn take_pending_effect(&mut self) -> Option<rusty_box_devices::api::ChipsetEffect> {
        core::mem::take(&mut self.suspend_to_ram_pending).then_some(
            rusty_box_devices::api::ChipsetEffect::CmosByte {
                index: 0x0F,
                value: 0xFE,
            },
        )
    }

    pub fn reset(&mut self) {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_pm() {
            self.reset_qemu_pm();
            return;
        }
        // PCI command/status (acpi.cc)
        self.pci_conf[0x04] = 0x00;
        self.pci_conf[0x05] = 0x00;
        self.pci_conf[0x06] = 0x80; // status_devsel_medium
        self.pci_conf[0x07] = 0x02;
        self.pci_conf[0x3C] = 0x00; // IRQ

        // PM base 0x40-0x43 (acpi.cc)
        // When running with UEFI firmware (OVMF), seed QEMU-like defaults so the
        // ACPI PM timer is available very early.
        if !self.uefi_enabled {
            // Upstream-compatible reset behavior.
            self.pci_conf[0x40] = 0x01;
            self.pci_conf[0x41] = 0x00;
            self.pci_conf[0x42] = 0x00;
            self.pci_conf[0x43] = 0x00;
        } else {
            let pmbar = u32::from_le_bytes([
                self.pci_conf[0x40],
                self.pci_conf[0x41],
                self.pci_conf[0x42],
                self.pci_conf[0x43],
            ]);
            if (pmbar & 0xFFC0) == 0 {
                // Default to 0xB000 (I/O BAR => bit0 set).
                self.pci_conf[0x40] = 0x01;
                self.pci_conf[0x41] = 0xB0;
                self.pci_conf[0x42] = 0x00;
                self.pci_conf[0x43] = 0x00;
            } else {
                // Preserve base, keep read-only bit semantics on the low byte.
                self.pci_conf[0x40] = (self.pci_conf[0x40] & 0xC0) | 0x01;
            }
        }

        // Clear DEVACTB (acpi.cc)
        self.pci_conf[0x58] = 0x00;
        self.pci_conf[0x59] = 0x00;

        // Device resources (acpi.cc)
        self.pci_conf[0x5A] = 0x00;
        self.pci_conf[0x5B] = 0x00;
        self.pci_conf[0x5F] = 0x90;
        self.pci_conf[0x63] = 0x60;
        self.pci_conf[0x67] = 0x98;

        // SM base 0x90-0x93 (acpi.cc)
        if !self.uefi_enabled {
            // Upstream-compatible reset behavior.
            self.pci_conf[0x90] = 0x01;
            self.pci_conf[0x91] = 0x00;
            self.pci_conf[0x92] = 0x00;
            self.pci_conf[0x93] = 0x00;
        } else {
            let smbar = u32::from_le_bytes([
                self.pci_conf[0x90],
                self.pci_conf[0x91],
                self.pci_conf[0x92],
                self.pci_conf[0x93],
            ]);
            if (smbar & 0xFFF0) == 0 {
                // Default to 0xB100 (I/O BAR => bit0 set).
                self.pci_conf[0x90] = 0x01;
                self.pci_conf[0x91] = 0xB1;
                self.pci_conf[0x92] = 0x00;
                self.pci_conf[0x93] = 0x00;
            } else {
                // Preserve base, keep read-only bit semantics on the low byte.
                self.pci_conf[0x90] = (self.pci_conf[0x90] & 0xF0) | 0x01;
            }
        }

        // Clear PM state (acpi.cc)
        self.pmsts = 0;
        self.pmen = 0;
        self.pmcntrl = 0;
        self.tmr_overflow_time = 0xFF_FFFF;
        self.pmreg = [0; 0x38];
        // The PM timer is left running: it is read from the machine clock
        // (see `realtime`), which no reset rewinds. The overflow point
        // above goes back to the first wrap all the same, so a guest past it
        // finds TMROF_STS set on its next status read — as in Bochs.

        // Clear SMBus state (acpi.cc)
        self.smbus = SmBusState::default();

        self.irq9_level = false;
        self.smi_request_pending = false;
        // A machine reset discards any in-flight sleep-state request: Bochs
        // performs the S3 reset synchronously, so nothing survives into the
        // fresh machine.
        self.soft_off_pending = false;
        self.suspend_to_ram_pending = false;
        self.reset_request = None;

        // Map PM/SM I/O windows when the BAR is configured (e.g. UEFI defaults).
        let pmbar = u32::from_le_bytes([
            self.pci_conf[0x40],
            self.pci_conf[0x41],
            self.pci_conf[0x42],
            self.pci_conf[0x43],
        ]);
        if (pmbar & 0xFFC0) != 0 {
            self.pm_base = pmbar & 0xFFC0;
        }
        let smbar = u32::from_le_bytes([
            self.pci_conf[0x90],
            self.pci_conf[0x91],
            self.pci_conf[0x92],
            self.pci_conf[0x93],
        ]);
        if (smbar & 0xFFF0) != 0 {
            self.sm_base = smbar & 0xFFF0;
        }
    }

    /// Start an external clock at zero, preserving any previous reading.
    pub fn enable_realtime_sync(&mut self) {
        self.realtime
            .get_or_insert_with(|| RealtimeClock::reading(0));
    }

    pub(crate) fn advance_realtime(&mut self, usec: u32) {
        if let Some(clock) = &mut self.realtime {
            clock.advance(usec);
        }
    }

    // ─── PM Timer ────────────────────────────────────────────────────────

    /// The realtime PM clock's reading, in microseconds, when there is one.
    pub(crate) fn realtime_usec(&self) -> Option<u64> {
        self.realtime.map(|clock| clock.usec())
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) const fn has_realtime_clock(&self) -> bool {
        self.realtime.is_some()
    }

    /// The PM clock, in microseconds — Bochs acpi.cc
    /// `bx_virt_timer.time_usec(is_realtime)`: supplied time under `sync=realtime`, otherwise the machine clock `clock` reads.
    #[inline]
    fn live_time_usec(&self, clock: VmClock) -> u64 {
        if let Some(usec) = self.realtime_usec() {
            return usec;
        }
        clock.micros()
    }

    /// Get the 24-bit PM timer value.
    /// Bochs: get_pmtmr() (acpi.cc)
    fn get_pmtmr(&self, clock: VmClock) -> u32 {
        let value = muldiv64(self.live_time_usec(clock), PM_FREQ as u32, 1_000_000);
        (value & 0xFF_FFFF) as u32
    }

    /// Get PM status with timer overflow check.
    /// Bochs: get_pmsts() (acpi.cc)
    fn get_pmsts(&mut self, clock: VmClock) -> u16 {
        let value = muldiv64(self.live_time_usec(clock), PM_FREQ as u32, 1_000_000);
        if value >= self.tmr_overflow_time {
            self.pmsts |= PmStatus::TMROF_STS.bits();
        }
        self.pmsts
    }

    /// Update SCI interrupt level based on current status and enable.
    /// Bochs: pm_update_sci() (acpi.cc)
    fn pm_update_sci(&mut self, clock: VmClock) {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_pm() {
            self.update_qemu_sci(clock);
            return;
        }
        let pmsts = self.get_pmsts(clock);
        // SCI fires if any enabled status bit is set
        // Bochs acpi.cc: (pmsts & pmen) & (RTC_EN | PWRBTN_EN | GBL_EN | TMROF_EN)
        let sci_mask = PmEnable::RTC_EN.bits()
            | PmEnable::PWRBTN_EN.bits()
            | PmEnable::GBL_EN.bits()
            | PmEnable::TMROF_EN.bits();
        let sci_level = (pmsts & self.pmen & sci_mask) != 0;
        self.set_irq_level(sci_level);
    }

    #[inline]
    fn pm_timer_ticks_at_usec(time_usec: u64) -> u64 {
        muldiv64(time_usec, PM_FREQ as u32, 1_000_000)
    }

    #[inline]
    fn overflow_armed(&self) -> bool {
        self.pmen & PmEnable::TMROF_EN.bits() != 0 && self.pmsts & PmStatus::TMROF_STS.bits() == 0
    }

    #[inline]
    fn overflow_remaining_from_usec(&self, current_usec: u64) -> Option<u64> {
        if !self.overflow_armed() {
            return None;
        }

        // Bochs schedules the first whole microsecond whose PM tick value has
        // reached the current overflow boundary (acpi.cc).
        let expire_usec = muldiv64(self.tmr_overflow_time, 1_000_000, PM_FREQ as u32) + 1;
        (expire_usec > current_usec).then_some(expire_usec - current_usec)
    }

    /// Return the relative delay until the enabled PM timer overflow.
    ///
    /// The caller converts this microsecond delay to a fixed pc-system owner
    /// deadline. Re-evaluating after every PM1 register access makes both
    /// rearming and SCI changes visible before guest execution resumes.
    pub(crate) fn overflow_delay_usec(&mut self, clock: VmClock) -> Option<u64> {
        self.pm_update_sci(clock);
        self.overflow_remaining_from_usec(self.live_time_usec(clock))
    }

    #[inline]
    const fn overflow_timer_key() -> rusty_box_devices::api::TimerKey {
        rusty_box_devices::api::TimerKey {
            device: rusty_box_devices::api::DeviceKind::Acpi,
            local: Self::OVERFLOW_TIMER_LOCAL,
        }
    }

    /// Publish the SCI line and the freshly predicted overflow deadline.
    ///
    /// Bochs acpi.cc re-evaluates both after every PM1 register access, so the
    /// guest observes them before execution resumes; here they land on the
    /// interrupt and timer capabilities directly rather than being latched.
    fn drain_effects(
        &mut self,
        ctx: &mut rusty_box_devices::api::DeviceCtx<'_>,
        delay_usec: Option<u64>,
    ) {
        ctx.irq
            .set_level(rusty_box_devices::api::IrqLine(9), self.irq9_level);
        match delay_usec {
            Some(delay) => ctx
                .timers
                .arm_oneshot_usec(Self::overflow_timer_key(), delay),
            None => ctx.timers.cancel(Self::overflow_timer_key()),
        }
    }

    /// Service the ACPI PM-overflow timer owner and return a rearm delay.
    ///
    /// A realtime pc-system deadline is only a prediction. If its callback is
    /// early relative to the supplied clock, leave PM overflow
    /// state unchanged and return the newly predicted remaining delay.
    pub(crate) fn overflow_timer(&mut self, clock: VmClock) -> Option<u64> {
        if self.realtime.is_some() && self.overflow_armed() {
            let current_usec = self.live_time_usec(clock);
            if Self::pm_timer_ticks_at_usec(current_usec) < self.tmr_overflow_time {
                return self.overflow_remaining_from_usec(current_usec);
            }
        }

        self.overflow_delay_usec(clock)
    }

    /// Set IRQ 9 level (ACPI SCI).
    /// Bochs: set_irq_level() (acpi.cc)
    fn set_irq_level(&mut self, level: bool) {
        self.irq9_level = level;
    }

    /// The host pressed the machine's power button.
    ///
    /// Bochs acpi.cc raises `PWRBTN_STS` and re-evaluates SCI, which is all a
    /// power button physically does: an ACPI-aware guest sees the status bit,
    /// takes the interrupt if it enabled `PWRBTN_EN`, and decides for itself
    /// whether to shut down. A guest that ignores it keeps running — which is
    /// the behaviour a real machine has, and the reason this cannot be a
    /// "power off" verb.
    pub(crate) fn press_power_button(&mut self, clock: VmClock) {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_pm() && self.pmen & PmEnable::PWRBTN_EN.bits() == 0 {
            return;
        }
        self.pmsts |= PmStatus::PWRBTN_STS.bits();
        self.pm_update_sci(clock);
    }

    /// Handle SMI command (ACPI enable/disable).
    /// Bochs: generate_smi() (acpi.cc)
    /// Bochs acpi.cc `generate_smi`: the ACPI enable/disable commands toggle
    /// SCI_EN directly (ACPI specs 3.0, 4.7.2.5), and when APMC_EN
    /// (`pci_conf[0x5b]` bit 1, set by the BIOS via the SMI-control dword at
    /// config 0x58) is enabled, an SMI is delivered to CPU 0
    /// (`apic_bus_deliver_smi`) — the emulator drains `smi_request_pending`
    /// at the next scheduler boundary.
    pub fn generate_smi(&mut self, value: u8) {
        if value == ACPI_ENABLE {
            self.pmcntrl |= PmControl::SCI_EN.bits();
        } else if value == ACPI_DISABLE {
            self.pmcntrl &= !PmControl::SCI_EN.bits();
        }

        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_pm() && matches!(value, ACPI_ENABLE | ACPI_DISABLE) {
            return;
        }

        if (self.pci_conf[0x5B] & 0x02) != 0 {
            self.smi_request_pending = true;
        }
    }

    // ─── I/O Port Handlers ───────────────────────────────────────────────

    /// Read from PM or SMBus register space.
    /// Bochs: read_handler() / read() (acpi.cc)
    pub fn read(&mut self, port: IoPort, io_len: u8, clock: VmClock) -> u32 {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_pm() {
            return self.read_qemu_pm(port, io_len, clock);
        }
        let address = port.get();
        let mut value: u32 = 0xFFFF_FFFF;

        if self.pm_base != 0 && (address as u32 & 0xFFC0) == self.pm_base {
            // PM register space — check if PM decode is enabled (PCI config 0x80 bit 0)
            // Bochs acpi.cc
            if (self.pci_conf[0x80] & 0x01) == 0 {
                return value;
            }
            let reg = (address as u32 & 0x3F) as u8;
            match reg {
                // PM1 Status (acpi.cc)
                0x00 => {
                    value = self.get_pmsts(clock) as u32;
                }
                // PM1 Enable (acpi.cc)
                0x02 => {
                    value = self.pmen as u32;
                }
                // PM1 Control (acpi.cc)
                0x04 => {
                    value = self.pmcntrl as u32;
                }
                // PM Timer (acpi.cc)
                0x08 => {
                    value = self.get_pmtmr(clock);
                }
                // Generic PM registers (acpi.cc)
                _ => {
                    if (reg as usize) < self.pmreg.len() {
                        value = self.pmreg[reg as usize] as u32;
                        if io_len >= 2 && (reg as usize + 1) < self.pmreg.len() {
                            value |= (self.pmreg[reg as usize + 1] as u32) << 8;
                        }
                        if io_len == 4 {
                            if (reg as usize + 2) < self.pmreg.len() {
                                value |= (self.pmreg[reg as usize + 2] as u32) << 16;
                            }
                            if (reg as usize + 3) < self.pmreg.len() {
                                value |= (self.pmreg[reg as usize + 3] as u32) << 24;
                            }
                        }
                    }
                }
            }
            tracing::trace!(
                "ACPI PM read reg={:#04x} value={:#010x} len={}",
                reg,
                value,
                io_len
            );
        } else if self.sm_base != 0 && (address as u32 & 0xFFF0) == self.sm_base {
            // SMBus register space — check decode enable
            // Bochs acpi.cc
            if (self.pci_conf[0x04] & 0x01) == 0 && (self.pci_conf[0xD2] & 0x01) == 0 {
                return value;
            }
            let reg = (address as u32 & 0x0F) as u8;
            match reg {
                // SMBus status (acpi.cc)
                0x00 => value = self.smbus.stat as u32,
                // SMBus control (acpi.cc) — reading resets block index
                0x02 => {
                    self.smbus.index = 0;
                    value = (self.smbus.ctl & 0x1F) as u32;
                }
                // SMBus command (acpi.cc)
                0x03 => value = self.smbus.cmd as u32,
                // SMBus address (acpi.cc)
                0x04 => value = self.smbus.addr as u32,
                // SMBus data0 (acpi.cc)
                0x05 => value = self.smbus.data0 as u32,
                // SMBus data1 (acpi.cc)
                0x06 => value = self.smbus.data1 as u32,
                // SMBus block data (acpi.cc)
                0x07 => {
                    let idx = self.smbus.index as usize;
                    value = self.smbus.data[idx] as u32;
                    self.smbus.index = if self.smbus.index >= 31 {
                        0
                    } else {
                        self.smbus.index + 1
                    };
                }
                _ => {
                    value = 0;
                    tracing::trace!("ACPI SMBus read reg={:#04x} not implemented", reg);
                }
            }
            tracing::trace!("ACPI SMBus read reg={:#04x} value={:#010x}", reg, value);
        }

        value
    }

    /// Write to PM or SMBus register space.
    /// Bochs: write_handler() / write() (acpi.cc)
    pub fn write(&mut self, port: IoPort, value: u32, io_len: u8, clock: VmClock) {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_pm() {
            self.write_qemu_pm(port, value, io_len, clock);
            return;
        }
        let address = port.get();
        if self.pm_base != 0 && (address as u32 & 0xFFC0) == self.pm_base {
            // PM register space
            if (self.pci_conf[0x80] & 0x01) == 0 {
                return;
            }
            let reg = (address as u32 & 0x3F) as u8;
            tracing::trace!(
                "ACPI PM write reg={:#04x} value={:#010x} len={}",
                reg,
                value,
                io_len
            );
            match reg {
                // PM1 Status — write-1-to-clear (acpi.cc)
                0x00 => {
                    let pmsts = self.get_pmsts(clock);
                    // If clearing TMROF_STS, recompute next overflow time
                    if pmsts & (value as u16) & PmStatus::TMROF_STS.bits() != 0 {
                        let d = muldiv64(self.live_time_usec(clock), PM_FREQ as u32, 1_000_000);
                        self.tmr_overflow_time = (d + 0x80_0000) & !0x7F_FFFF;
                    }
                    self.pmsts &= !(value as u16);
                    self.pm_update_sci(clock);
                }
                // PM1 Enable (acpi.cc)
                0x02 => {
                    self.pmen = value as u16;
                    self.pm_update_sci(clock);
                }
                // PM1 Control (acpi.cc)
                0x04 => {
                    self.pmcntrl = (value as u16) & !PmControl::SUS_EN.bits();
                    if (value as u16) & PmControl::SUS_EN.bits() != 0 {
                        let sus_typ = (value >> 10) & 7;
                        match sus_typ {
                            0 => {
                                // Soft power off — Bochs acpi.cc case 0:
                                //   bx_user_quit = 1; BX_FATAL("ACPI control:
                                //   soft power off");
                                // Deferred to the scheduler boundary, which stops
                                // the run loop gracefully instead of aborting.
                                tracing::info!("ACPI control: soft power off");
                                self.soft_off_pending = true;
                            }
                            1 => {
                                // Suspend to RAM — Bochs acpi.cc case 1:
                                //   pmsts |= (RSM_STS | PWRBTN_STS);
                                //   DEV_cmos_set_reg(0xF, 0xFE);
                                //   bx_pc_system.Reset(BX_RESET_HARDWARE);
                                // The CMOS shutdown-status byte is written by the
                                // I/O dispatch (which can reach the CMOS) and the
                                // reset is drained at the boundary.
                                tracing::info!("ACPI control: suspend to ram");
                                self.pmsts |=
                                    PmStatus::RSM_STS.bits() | PmStatus::PWRBTN_STS.bits();
                                self.suspend_to_ram_pending = true;
                                self.reset_request = Some(crate::cpu::ResetReason::Hardware);
                            }
                            _ => {}
                        }
                    }
                    self.pm_update_sci(clock);
                }
                // Write-ignored registers (acpi.cc)
                0x0C | 0x0D | 0x14 | 0x15 | 0x18 | 0x19 | 0x1C | 0x1D | 0x1E | 0x1F | 0x30
                | 0x31 | 0x32 => {}
                // Generic PM registers (acpi.cc)
                _ => {
                    if (reg as usize) < self.pmreg.len() {
                        self.pmreg[reg as usize] = value as u8;
                        if io_len >= 2 && (reg as usize + 1) < self.pmreg.len() {
                            self.pmreg[reg as usize + 1] = (value >> 8) as u8;
                        }
                        if io_len == 4 {
                            if (reg as usize + 2) < self.pmreg.len() {
                                self.pmreg[reg as usize + 2] = (value >> 16) as u8;
                            }
                            if (reg as usize + 3) < self.pmreg.len() {
                                self.pmreg[reg as usize + 3] = (value >> 24) as u8;
                            }
                        }
                    }
                }
            }
        } else if self.sm_base != 0 && (address as u32 & 0xFFF0) == self.sm_base {
            // SMBus register space
            if (self.pci_conf[0x04] & 0x01) == 0 && (self.pci_conf[0xD2] & 0x01) == 0 {
                return;
            }
            let reg = (address as u32 & 0x0F) as u8;
            tracing::trace!("ACPI SMBus write reg={:#04x} value={:#04x}", reg, value);
            match reg {
                // SMBus status — clear on write (acpi.cc)
                0x00 => {
                    self.smbus.stat = 0;
                    self.smbus.index = 0;
                }
                // SMBus control (acpi.cc)
                0x02 => {
                    self.smbus.ctl = 0;
                    // Bochs acpi.cc also has "TODO: execute SMBus command" —
                    // SMBus transaction execution is unimplemented in Bochs itself.
                }
                // SMBus command (acpi.cc)
                0x03 => self.smbus.cmd = 0,
                // SMBus address (acpi.cc)
                0x04 => self.smbus.addr = 0,
                // SMBus data0 (acpi.cc)
                0x05 => self.smbus.data0 = 0,
                // SMBus data1 (acpi.cc)
                0x06 => self.smbus.data1 = 0,
                // SMBus block data (acpi.cc)
                0x07 => {
                    let idx = self.smbus.index as usize;
                    self.smbus.data[idx] = value as u8;
                    self.smbus.index = if self.smbus.index >= 31 {
                        0
                    } else {
                        self.smbus.index + 1
                    };
                }
                _ => {
                    tracing::trace!("ACPI SMBus write reg={:#04x} not implemented", reg);
                }
            }
        } else {
            // Debug port (0xB044) — Bochs acpi.cc
            tracing::trace!("ACPI DBG: {:#010x}", value);
        }
    }
}

// ─── PCI Configuration Space ─────────────────────────────────────────────

impl rusty_box_devices::pci::PciDevice for BxAcpiCtrl {
    type WriteEffects = AcpiWriteEffects;

    const DEVFUNC: DevFn = DevFn::new(PciDeviceNumber::ONE, PciFunctionNumber::THREE);

    /// Write to PCI configuration space.
    /// Bochs: pci_write_handler() (acpi.cc)
    fn pci_write(&mut self, offset: ConfigOffset, value: ConfigValue) -> AcpiWriteEffects {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_pm() {
            return self.write_qemu_pm_pci_config(offset, value);
        }
        let address = offset.get();
        let io_len = value.width().bytes();
        let value = value.bits();
        let mut pm_base_change = false;
        let mut sm_base_change = false;

        // Addresses 0x10-0x33 are ignored (BAR region) — acpi.cc
        if (0x10..0x34).contains(&address) {
            return AcpiWriteEffects::default();
        }

        for i in 0..io_len as usize {
            let addr = address as usize + i;
            if addr >= PCI_CONF_SIZE {
                break;
            }
            let value8 = ((value >> (i * 8)) & 0xFF) as u8;
            let oldval = self.pci_conf[addr];

            match addr {
                // Command register (acpi.cc)
                0x04 => {
                    self.pci_conf[addr] = (value8 & 0xFE) | (value8 & 0x01);
                }
                // Status lo-byte — write disallowed (acpi.cc)
                0x06 => {}
                // PM base 0x40 (acpi.cc)
                0x40 => {
                    let v = (value8 & 0xC0) | 0x01;
                    pm_base_change |= v != oldval;
                    self.pci_conf[addr] = v;
                }
                // PM base 0x41-0x43 (acpi.cc)
                0x41..=0x43 => {
                    pm_base_change |= value8 != oldval;
                    self.pci_conf[addr] = value8;
                }
                // SM base 0x90 (acpi.cc)
                0x90 => {
                    let v = (value8 & 0xF0) | 0x01;
                    sm_base_change |= v != oldval;
                    self.pci_conf[addr] = v;
                }
                // SM base 0x91-0x93 (acpi.cc, fall-through to default)
                0x91..=0x93 => {
                    sm_base_change |= value8 != oldval;
                    self.pci_conf[addr] = value8;
                }
                // Default: store value (acpi.cc)
                _ => {
                    self.pci_conf[addr] = value8;
                }
            }
        }

        // Update base addresses if changed (acpi.cc). Bochs routes both through
        // devices.cc `pci_set_base_io`, which skips the remap entirely when
        //     ((newbase & 0xfffc) != mask) && (newbase != oldbase)
        // is false — i.e. a PCI *size probe* (the guest writes all-ones and the
        // masked read-back equals `mask`) or an unchanged base. Without that
        // guard a sizing write would strand the window at the mask address and
        // take the PM timer, SCI and S-state control with it.
        if pm_base_change {
            let new_base = u32::from_le_bytes([
                self.pci_conf[0x40],
                self.pci_conf[0x41],
                self.pci_conf[0x42],
                self.pci_conf[0x43],
            ]) & 0xFFC0; // Mask to 64-port alignment (Bochs mask = ~(64-1))
            if new_base == 0xFFC0 || new_base == self.pm_base {
                // Size probe or no change: leave the live window alone. The
                // probe pattern still reads back from pci_conf.
                pm_base_change = false;
            } else {
                self.pm_base = new_base;
                tracing::debug!("ACPI: new PM base address: {:#06x}", self.pm_base);
            }
        }

        if sm_base_change {
            let new_base = u32::from_le_bytes([
                self.pci_conf[0x90],
                self.pci_conf[0x91],
                self.pci_conf[0x92],
                self.pci_conf[0x93],
            ]) & 0xFFF0; // Mask to 16-port alignment (Bochs mask = ~(16-1))
            if new_base == 0xFFF0 || new_base == self.sm_base {
                sm_base_change = false;
            } else {
                self.sm_base = new_base;
                tracing::debug!("ACPI: new SM base address: {:#06x}", self.sm_base);
            }
        }

        AcpiWriteEffects {
            pm_base_changed: pm_base_change,
            sm_base_changed: sm_base_change,
        }
    }

    /// Read from PCI configuration space.
    fn pci_read(&self, access: ConfigAccess) -> ConfigRead {
        ConfigRead::Value(access.read(&self.pci_conf))
    }
}

impl BxAcpiCtrl {
    /// Check if an I/O port address falls within the PM base range.
    pub fn is_pm_port(&self, port: IoPort) -> bool {
        self.pm_base != 0 && (u32::from(port.get()) & 0xFFC0) == self.pm_base
    }

    /// Check if an I/O port address falls within the SM base range.
    pub fn is_sm_port(&self, port: IoPort) -> bool {
        self.sm_base != 0 && (u32::from(port.get()) & 0xFFF0) == self.sm_base
    }

    /// Get the I/O access mask for a PM register offset.
    pub fn pm_io_mask(&self, offset: u8) -> u8 {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_pm() {
            return match offset {
                0 | 2 | 4 | 10 => 0x3,
                8 => 0x7,
                _ => 0x1,
            };
        }
        if (offset as usize) < ACPI_PM_IOMASK.len() {
            ACPI_PM_IOMASK[offset as usize]
        } else {
            0
        }
    }

    /// Get the I/O access mask for a SMBus register offset.
    pub fn sm_io_mask(&self, offset: u8) -> u8 {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_pm() {
            return 1;
        }
        if (offset as usize) < ACPI_SM_IOMASK.len() {
            ACPI_SM_IOMASK[offset as usize]
        } else {
            0
        }
    }
}

// ─── Utility: 96-bit intermediate multiply-divide ────────────────────────────

/// Compute (a * b) / c using a 96-bit intermediate to avoid overflow.
/// Ported from QEMU/Bochs: muldiv64() (acpi.cc)
fn muldiv64(a: u64, b: u32, c: u32) -> u64 {
    let a_lo = a as u32 as u64;
    let a_hi = a >> 32;

    let rl = a_lo * b as u64;
    let mut rh = a_hi * b as u64;
    rh += rl >> 32;
    let rl = rl & 0xFFFF_FFFF;

    let c = c as u64;
    let res_hi = rh / c;
    let res_lo = ((rh % c) << 32 | rl) / c;

    (res_hi << 32) | res_lo
}

// ─── Device-API conversion ───────────────────────────────────────────────────

impl rusty_box_devices::api::PioDevice for BxAcpiCtrl {
    fn pio_read(
        &mut self,
        port: IoPort,
        len: rusty_box_devices::api::IoLen,
        ctx: &mut rusty_box_devices::api::DeviceCtx<'_>,
    ) -> u32 {
        let value = self.read(port, len.bytes(), ctx.clock);
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_pm() {
            self.drain_qemu_pm_effects(ctx);
            return value;
        }
        let delay = self.overflow_delay_usec(ctx.clock);
        self.drain_effects(ctx, delay);
        value
    }

    fn pio_write(
        &mut self,
        port: IoPort,
        value: u32,
        len: rusty_box_devices::api::IoLen,
        ctx: &mut rusty_box_devices::api::DeviceCtx<'_>,
    ) {
        self.write(port, value, len.bytes(), ctx.clock);
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_pm() {
            self.drain_qemu_pm_effects(ctx);
            return;
        }
        let delay = self.overflow_delay_usec(ctx.clock);
        self.drain_effects(ctx, delay);
    }
}

impl rusty_box_devices::api::TimedDevice for BxAcpiCtrl {
    /// The PM clock is free-running, so a coalesced expiry is serviced once
    /// per elapsed period — Bochs acpi.cc re-arms from inside the callback and
    /// each pass re-predicts the next overflow.
    fn timer_fired(
        &mut self,
        _local: u16,
        fires: u32,
        ctx: &mut rusty_box_devices::api::DeviceCtx<'_>,
    ) {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_pm() {
            self.drain_qemu_pm_effects(ctx);
            return;
        }
        let mut delay = None;
        for _ in 0..fires {
            delay = self.overflow_timer(ctx.clock);
        }
        self.drain_effects(ctx, delay);
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(all(test, feature = "std"))]
mod tests {
    use rusty_box_devices::pci::PciDevice;

    use super::*;

    /// Register `offset` of the power-management window the PM BAR names.
    fn pm_port(acpi: &BxAcpiCtrl, offset: u16) -> IoPort {
        IoPort::new(acpi.pm_base as u16)
            .checked_add(offset)
            .expect("the PM window fits in the port space")
    }

    /// Register `offset` of the SMBus window the SMBus BAR names.
    fn sm_port(acpi: &BxAcpiCtrl, offset: u16) -> IoPort {
        IoPort::new(acpi.sm_base as u16)
            .checked_add(offset)
            .expect("the SMBus window fits in the port space")
    }

    /// The machine clock `usec` microseconds after power-on, on a 1 MHz clock
    /// so one tick is one microsecond.
    fn clock_at_usec(usec: u64) -> VmClock {
        VmClock::new(
            rusty_box_core::time::VmInstant::from_ticks(usec),
            rusty_box_core::time::ClockHz::new(1_000_000).unwrap(),
        )
    }

    /// A power button is a request the guest may refuse, and the guest says
    /// whether it wants to hear about it by setting `PWRBTN_EN`. Pressing it
    /// always raises the status bit — that is the button being pressed — but
    /// raises SCI only for a guest that asked for the interrupt.
    ///
    /// Getting this wrong in the permissive direction would interrupt a guest
    /// that never armed the button; in the strict direction it would drop the
    /// press entirely and an ACPI-aware guest would never shut down.
    #[test]
    fn the_power_button_interrupts_only_a_guest_that_armed_it() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.pmen = 0;

        acpi.press_power_button(clock_at_usec(0));

        assert_ne!(
            acpi.pmsts & PmStatus::PWRBTN_STS.bits(),
            0,
            "the press is recorded whether or not the guest is listening"
        );
        assert!(
            !acpi.irq9_level,
            "a guest that never set PWRBTN_EN must not be interrupted"
        );

        let mut armed = BxAcpiCtrl::new();
        armed.pmen = PmEnable::PWRBTN_EN.bits();

        armed.press_power_button(clock_at_usec(0));

        assert_ne!(armed.pmsts & PmStatus::PWRBTN_STS.bits(), 0);
        assert!(
            armed.irq9_level,
            "a guest that armed the button must take the SCI"
        );
    }

    #[test]
    fn test_acpi_new() {
        let acpi = BxAcpiCtrl::new();
        assert_eq!(acpi.devfunc, 0x0B);
        assert_eq!(acpi.pm_base, 0);
        assert_eq!(acpi.sm_base, 0);
        assert_eq!(acpi.pmsts, 0);
        assert_eq!(acpi.pmen, 0);
        assert_eq!(acpi.pmcntrl, 0);
        // PCI identity
        assert_eq!(acpi.pci_conf[0x00], 0x86); // Intel vendor lo
        assert_eq!(acpi.pci_conf[0x01], 0x80); // Intel vendor hi
        assert_eq!(acpi.pci_conf[0x02], 0x13); // PIIX4 PM device lo
        assert_eq!(acpi.pci_conf[0x03], 0x71); // PIIX4 PM device hi
    }

    #[test]
    fn test_acpi_reset() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.pmsts = 0xFFFF;
        acpi.pmen = 0xFFFF;
        acpi.pmcntrl = 0xFFFF;
        acpi.reset();
        assert_eq!(acpi.pmsts, 0);
        assert_eq!(acpi.pmen, 0);
        assert_eq!(acpi.pmcntrl, 0);
        assert_eq!(acpi.pci_conf[0x40], 0x01); // PM base I/O indicator
        assert_eq!(acpi.pci_conf[0x90], 0x01); // SM base I/O indicator
    }

    #[test]
    fn test_pm_timer_ticks() {
        let acpi = BxAcpiCtrl::new();
        // At time 0, timer should be 0
        assert_eq!(acpi.get_pmtmr(clock_at_usec(0)), 0);
        // After 1 second (1,000,000 usec), timer should be ~3,579,545
        let tmr = acpi.get_pmtmr(clock_at_usec(1_000_000));
        assert_eq!(tmr, PM_FREQ as u32 & 0xFF_FFFF);
        // Past ~4.69 seconds the 24-bit counter has wrapped
        let five_seconds = muldiv64(5_000_000, PM_FREQ as u32, 1_000_000);
        let tmr = acpi.get_pmtmr(clock_at_usec(5_000_000));
        assert_eq!(u64::from(tmr), five_seconds & 0xFF_FFFF);
    }

    /// A guest's PM timer read is the machine clock at the moment of the read,
    /// scaled to 3.579545 MHz — Bochs acpi.cc `get_pmtmr`. There is no count
    /// kept between reads for anything to freeze or rewind.
    #[test]
    fn a_pm_timer_read_is_the_machine_clock_at_the_pm_frequency() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.pm_base = 0xB000;
        acpi.pci_conf[0x80] = 0x01; // Enable PM decode

        let pm_addr = pm_port(&acpi, 0x08);
        assert_eq!(acpi.read(pm_addr, 4, clock_at_usec(0)), 0);
        assert_eq!(
            acpi.read(pm_addr, 4, clock_at_usec(1_000_000)),
            PM_FREQ as u32 & 0xFF_FFFF
        );
        assert_eq!(
            acpi.read(pm_addr, 4, clock_at_usec(1_000)),
            (PM_FREQ / 1_000) as u32,
            "a later read at an earlier clock reads the earlier time: nothing is cached"
        );
    }

    /// A reset leaves a PM timer on the machine clock reading the machine
    /// clock. Bochs acpi.cc `reset` does not touch the timer.
    #[test]
    fn a_reset_leaves_the_pm_timer_on_the_machine_clock() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.pm_base = 0xB000;
        acpi.pci_conf[0x80] = 0x01; // PMIOSE: decode the PM block
        let pm_timer = pm_port(&acpi, 0x08);

        let before = acpi.read(pm_timer, 4, clock_at_usec(10_000));
        acpi.reset();
        let after = acpi.read(pm_timer, 4, clock_at_usec(20_000));

        assert_eq!(before, (PM_FREQ / 100) as u32);
        assert_eq!(after, (PM_FREQ / 50) as u32);
    }

    #[test]
    fn test_muldiv64() {
        // Basic: (1_000_000 * 3_579_545) / 1_000_000 = 3_579_545
        assert_eq!(muldiv64(1_000_000, PM_FREQ as u32, 1_000_000), PM_FREQ);
        // Zero case
        assert_eq!(muldiv64(0, PM_FREQ as u32, 1_000_000), 0);
        // Large value test (shouldn't overflow)
        let result = muldiv64(10_000_000_000, PM_FREQ as u32, 1_000_000);
        assert!(result > 0);
    }

    #[test]
    fn test_pm_status_write_clear() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.pm_base = 0xB000;
        acpi.pci_conf[0x80] = 0x01; // Enable PM decode

        // Set some status bits
        acpi.pmsts = PmStatus::PWRBTN_STS.bits() | PmStatus::TMROF_STS.bits();

        // Write 1 to PWRBTN_STS to clear it (address = pm_base + 0x00)
        let pm_addr = pm_port(&acpi, 0x00);
        acpi.write(
            pm_addr,
            PmStatus::PWRBTN_STS.bits() as u32,
            2,
            clock_at_usec(0),
        );

        // PWRBTN_STS should be cleared, TMROF_STS may still be set (depends on timer)
        assert_eq!(acpi.pmsts & PmStatus::PWRBTN_STS.bits(), 0);
    }

    #[test]
    fn test_pm_control_sci_en() {
        let mut acpi = BxAcpiCtrl::new();
        // ACPI enable via SMI command
        acpi.generate_smi(ACPI_ENABLE);
        assert_ne!(acpi.pmcntrl & PmControl::SCI_EN.bits(), 0);
        // ACPI disable
        acpi.generate_smi(ACPI_DISABLE);
        assert_eq!(acpi.pmcntrl & PmControl::SCI_EN.bits(), 0);
    }

    #[test]
    fn test_pci_config_pm_base() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.reset();

        // Write PM base = 0xB000 via PCI config 0x40-0x43
        // Byte at 0x40: (0x00 & 0xC0) | 0x01 = 0x01
        // Byte at 0x41: 0xB0
        // Low byte with the I/O indicator: the window is still at 0, so
        // nothing has moved yet.
        assert_eq!(
            acpi.pci_write(ConfigOffset::new(0x40), ConfigValue::Byte(0x01)),
            AcpiWriteEffects::default()
        );
        let effects = acpi.pci_write(ConfigOffset::new(0x41), ConfigValue::Byte(0xB0));
        assert!(effects.pm_base_changed);
        assert_eq!(acpi.pm_base, 0xB000);
    }

    #[test]
    fn test_smbus_block_data_wrapping() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.sm_base = 0xB100;
        acpi.pci_conf[0x04] = 0x01; // Enable I/O decode

        let block_data = sm_port(&acpi, 0x07);

        // Write 33 bytes to block data register (0x07) — should wrap at 32
        for i in 0..33u32 {
            acpi.write(block_data, i, 1, clock_at_usec(0));
        }
        // Index should have wrapped: 33 mod 32 = 1
        assert_eq!(acpi.smbus.index, 1);
        // First byte should be 32 (the 33rd write overwrote index 0)
        assert_eq!(acpi.smbus.data[0], 32);
    }

    #[test]
    fn test_timer_overflow_detection() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.reset();

        // Set overflow time to a low value so we can trigger it
        acpi.tmr_overflow_time = 100;

        // At time 0, no overflow
        assert_eq!(
            acpi.get_pmsts(clock_at_usec(0)) & PmStatus::TMROF_STS.bits(),
            0
        );

        // Advance past overflow point
        // 100 PM ticks = 100 / 3_579_545 seconds = ~28 usec
        let pmsts = acpi.get_pmsts(clock_at_usec(100)); // ~358 PM ticks at 3.58 MHz
        assert_ne!(pmsts & PmStatus::TMROF_STS.bits(), 0);
    }

    #[test]
    fn generate_smi_delivers_only_with_apmc_en() {
        // Bochs acpi.cc generate_smi: SCI_EN toggles regardless; the SMI is
        // delivered to CPU 0 only when pci_conf[0x5b] bit 1 (APMC_EN, set by
        // the BIOS via the SMI-control dword at config 0x58) is enabled.
        let mut acpi = BxAcpiCtrl::new();

        acpi.generate_smi(0x00);
        assert!(!acpi.smi_request_pending, "no SMI without APMC_EN");

        acpi.generate_smi(ACPI_ENABLE);
        assert_ne!(acpi.pmcntrl & PmControl::SCI_EN.bits(), 0, "SCI_EN set");
        assert!(!acpi.smi_request_pending);

        // The BIOS smm_init: pci_config_writel(d, 0x58, value | (1 << 25)).
        // 0x58 is not a BAR, so nothing outside the device has to move.
        assert_eq!(
            acpi.pci_write(ConfigOffset::new(0x58), ConfigValue::Dword(1 << 25)),
            AcpiWriteEffects::default()
        );
        acpi.generate_smi(0x00);
        assert!(acpi.smi_request_pending, "APMC_EN set: SMI delivered");

        acpi.smi_request_pending = false;
        acpi.generate_smi(ACPI_DISABLE);
        assert_eq!(acpi.pmcntrl & PmControl::SCI_EN.bits(), 0, "SCI_EN cleared");
        assert!(
            acpi.smi_request_pending,
            "delivery is independent of the command value"
        );
    }

    // Bochs acpi.cc PM1_CNT (reg 0x04) with SUS_EN set:
    //   sus_typ 0 -> bx_user_quit = 1 (soft power off)
    //   sus_typ 1 -> pmsts |= RSM_STS|PWRBTN_STS; DEV_cmos_set_reg(0xF, 0xFE);
    //                bx_pc_system.Reset(BX_RESET_HARDWARE)
    #[test]
    fn acpi_s5_requests_soft_power_off() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.pm_base = 0xB000;
        acpi.pci_conf[0x80] = 0x01; // PM I/O space enable
        assert!(!acpi.soft_off_pending);

        // SUS_EN with SLP_TYP = 0.
        let value = PmControl::SUS_EN.bits() as u32;
        acpi.write(pm_port(&acpi, 0x04), value, 2, clock_at_usec(0));

        assert!(acpi.soft_off_pending, "S5 must request emulator shutdown");
        assert!(acpi.reset_request.is_none(), "S5 stops, it does not reset");
        // Bochs stores pmcntrl with SUS_EN masked off.
        assert_eq!(acpi.pmcntrl & PmControl::SUS_EN.bits(), 0);
    }

    #[test]
    fn acpi_s3_requests_hardware_reset() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.pm_base = 0xB000;
        acpi.pci_conf[0x80] = 0x01; // PM I/O space enable

        // SUS_EN with SLP_TYP = 1 (bits 10-12).
        let value = PmControl::SUS_EN.bits() as u32 | (1 << 10);
        acpi.write(pm_port(&acpi, 0x04), value, 2, clock_at_usec(0));

        assert!(!acpi.soft_off_pending, "S3 suspends, it does not power off");
        assert_eq!(
            acpi.reset_request,
            Some(crate::cpu::ResetReason::Hardware),
            "S3 must request a hardware reset"
        );
        assert!(
            acpi.suspend_to_ram_pending,
            "the CMOS 0xF=0xFE store is pending for the dispatcher"
        );
        assert_ne!(
            acpi.pmsts & (PmStatus::RSM_STS.bits() | PmStatus::PWRBTN_STS.bits()),
            0
        );
    }

    // Bochs devices.cc pci_set_base_io skips the remap when the masked write-back
    // equals `mask` (an all-ones size probe) or the base is unchanged.
    #[test]
    fn acpi_bar_size_probe_does_not_move_the_window() {
        let mut acpi = BxAcpiCtrl::new();

        // Establish a real PM base first.
        assert!(
            acpi.pci_write(ConfigOffset::new(0x40), ConfigValue::Dword(0x0000_B000))
                .pm_base_changed
        );
        assert_eq!(acpi.pm_base, 0xB000);

        // All-ones size probe must NOT relocate the window.
        let effects = acpi.pci_write(ConfigOffset::new(0x40), ConfigValue::Dword(0xFFFF_FFFF));
        assert!(
            !effects.pm_base_changed,
            "a size probe must not signal a base change"
        );
        assert_eq!(acpi.pm_base, 0xB000, "PM window must stay put");

        // Re-writing the same base is also not a change.
        let effects = acpi.pci_write(ConfigOffset::new(0x40), ConfigValue::Dword(0x0000_B000));
        assert!(!effects.pm_base_changed);
        assert_eq!(acpi.pm_base, 0xB000);

        // The SM BAR behaves identically (16-port alignment -> 0xFFF0 probe).
        assert!(
            acpi.pci_write(ConfigOffset::new(0x90), ConfigValue::Dword(0x0000_B100))
                .sm_base_changed
        );
        let sm_base = acpi.sm_base;
        assert_eq!(sm_base, 0xB100);
        let effects = acpi.pci_write(ConfigOffset::new(0x90), ConfigValue::Dword(0xFFFF_FFFF));
        assert!(
            !effects.sm_base_changed,
            "a size probe must not signal a base change"
        );
        assert_eq!(acpi.sm_base, 0xB100, "SM window must stay put");
    }

    #[test]
    fn acpi_tmrof_enable_arms_exact_overflow_sci() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.pm_base = 0xB000;
        acpi.pci_conf[0x80] = 0x01;

        acpi.write(
            pm_port(&acpi, 0x02),
            PmEnable::TMROF_EN.bits() as u32,
            2,
            clock_at_usec(0),
        );
        let delay = acpi
            .overflow_delay_usec(clock_at_usec(0))
            .expect("TMROF should arm");
        assert_eq!(delay, muldiv64(0xFF_FFFF, 1_000_000, PM_FREQ as u32) + 1);
        assert!(!acpi.irq9_level);

        assert_eq!(acpi.overflow_timer(clock_at_usec(delay)), None);
        assert_ne!(acpi.pmsts & PmStatus::TMROF_STS.bits(), 0);
        assert!(acpi.irq9_level);
    }

    #[cfg(feature = "std")]
    #[test]
    fn realtime_acpi_overflow_rearms_when_owner_arrives_early() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.enable_realtime_sync();
        acpi.pmen = PmEnable::TMROF_EN.bits();

        let predicted = acpi
            .overflow_delay_usec(clock_at_usec(0))
            .expect("future host overflow should be scheduled");
        let overflow_time = acpi.tmr_overflow_time;
        let pmsts = acpi.pmsts;

        let rearmed = acpi
            .overflow_timer(clock_at_usec(0))
            .expect("early callback should rearm from supplied time");
        assert!(rearmed > 0);
        assert!(rearmed <= predicted);
        assert_eq!(acpi.tmr_overflow_time, overflow_time);
        assert_eq!(acpi.pmsts, pmsts);
        assert!(!acpi.irq9_level);
    }

    #[cfg(feature = "std")]
    #[test]
    fn pm_timer_realtime_sync_advances_without_machine_clock_progress() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.pm_base = 0xB000;
        acpi.pci_conf[0x80] = 0x01; // Enable PM decode
        acpi.enable_realtime_sync();

        let pm_addr = pm_port(&acpi, 0x08);
        let before = acpi.read(pm_addr, 4, clock_at_usec(1_000));
        acpi.advance_realtime(10_000);
        let after = acpi.read(pm_addr, 4, clock_at_usec(1_000));

        assert!(
            after > before,
            "ACPI PM timer should consume explicit elapsed time even when the machine clock is still"
        );
    }

    /// A reset leaves a realtime PM timer counting from where it was. Bochs
    /// acpi.cc `reset` does not touch the timer: `get_pmtmr` reads
    /// `bx_virt_timer.time_usec(is_realtime)`, and no device reset rewinds it.
    #[cfg(feature = "std")]
    #[test]
    fn a_realtime_pm_timer_keeps_counting_across_a_reset() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.pm_base = 0xB000;
        acpi.pci_conf[0x80] = 0x01; // PMIOSE: decode the PM block
        acpi.enable_realtime_sync();
        let pm_timer = pm_port(&acpi, 0x08);

        acpi.advance_realtime(20_000);
        let before = acpi.read(pm_timer, 4, clock_at_usec(0));
        acpi.reset();
        let after = acpi.read(pm_timer, 4, clock_at_usec(0));

        assert!(
            after >= before,
            "the PM timer must not restart at a reset: read {after} after {before}"
        );
    }

    /// The realtime anchor is set once. Bringing the machine's clocks up a
    /// second time must not rewind the PM timer, which only a restore moves.
    #[test]
    fn a_second_realtime_start_does_not_rewind_the_pm_timer() {
        let mut acpi = BxAcpiCtrl::new();
        acpi.pm_base = 0xB000;
        acpi.pci_conf[0x80] = 0x01; // PMIOSE: decode the PM block
        acpi.enable_realtime_sync();
        let pm_timer = pm_port(&acpi, 0x08);

        acpi.advance_realtime(20_000);
        let before = acpi.read(pm_timer, 4, clock_at_usec(0));
        acpi.enable_realtime_sync();
        let after = acpi.read(pm_timer, 4, clock_at_usec(0));

        assert!(after >= before, "read {after} after {before}");
    }

    /// A realtime PM clock resumes at the reading it was saved with, however
    /// long the machine had run. Counting that back from the host's clock
    /// fails for a reading older than the clock's origin — on Linux, anything
    /// longer than the host has been up, the ordinary case for a snapshot
    /// taken before the host last rebooted. The reading here is past any
    /// host clock's origin, so the test holds on every host.
    #[test]
    fn a_realtime_pm_clock_restores_a_reading_older_than_the_host() {
        use crate::snapshot::{IoSink, SnapshotSection};
        const LONG_AGO_USEC: u64 = u64::MAX / 4;

        let mut saved = BxAcpiCtrl::new();
        saved.enable_realtime_sync();
        let mut bytes = Vec::new();
        saved.save(&mut IoSink::new(&mut bytes)).unwrap();
        // The reading is the eight bytes before `irq9_level` and the two port
        // bases (1 + 4 + 4).
        let at = bytes.len() - 17;
        bytes[at..at + 8].copy_from_slice(&LONG_AGO_USEC.to_le_bytes());

        let mut restored = BxAcpiCtrl::new();
        restored.enable_realtime_sync();
        restored
            .restore(&mut &bytes[..])
            .expect("a long-running machine's snapshot restores");

        let reading = restored.realtime_usec().unwrap();
        assert!(
            (LONG_AGO_USEC..LONG_AGO_USEC + 60_000_000).contains(&reading),
            "resumes at the saved reading, read {reading}"
        );
    }
}
