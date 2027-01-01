#![allow(unused_assignments, dead_code)]
//! Device Initialization and Management
//!
//! This module implements the device initialization sequence from Bochs,
//! including the Port 0x92 System Control handler for A20 line control.
//!
//! ## Device Architecture
//!
//! The device system mirrors Bochs' plugin architecture:
//! - Core devices (PIC, PIT, DMA, CMOS, Keyboard) are always present
//! - Standard devices (HardDrive, Floppy, VGA) are configurable
//! - Each device registers its own I/O port handlers

#[cfg(feature = "alloc")]
use alloc::format;
#[cfg(feature = "alloc")]
use alloc::string::String;

use rusty_box_devices::api::{
    ChipsetEffect, DeviceCtx, IoLen, IoPort, MmioDevice, PioDevice, SmramControl, WindowId,
    WindowOffset,
};
use rusty_box_devices::display::card::{StdVga, VgaCard};
use rusty_box_devices::pci::{
    ConfigAccess, ConfigOffset, ConfigRead, ConfigValue, DevFn, PciDevice,
};

use super::acpi::BxAcpiCtrl;
use super::cmos::{BxCmosC, CMOS_ADDR, CMOS_DATA};
use super::dma::BxDmaC;
use super::fw_cfg::BxFwCfg;
use super::irq::IrqFabric;
use super::keyboard::{BxKeyboardC, KBD_DATA_PORT, KBD_STATUS_PORT};
use super::pci::{BxPciBridge, PCI_CONFIG_ADDR, PCI_CONFIG_DATA, PCI_CONFIG_DATA_PORT_COUNT};
use super::pci_ide::BxPciIde;
use super::pci2isa::{APM_CMD_PORT, APM_STS_PORT, BxPiix3, ELCR1_PORT, ELCR2_PORT, PCI_RESET_PORT};
use super::pic::{PIC_MASTER_CMD, PIC_MASTER_DATA, PIC_SLAVE_CMD, PIC_SLAVE_DATA};
use super::pit::{
    BxPitC, PIT_CONTROL, PIT_COUNTER0, PIT_COUNTER1, PIT_COUNTER2, PIT_SYSTEM_CONTROL_B,
};
use super::serial::{BxSerialC, SerialTxDrain};
use super::{BxDevicesC, DevSlot, wiring};
use crate::Result;
use crate::config::BxPhyAddress;
use crate::cpu::ResetReason;
use crate::memory::BxMemC;
use crate::memory::mmio::MmioRegistry;
use crate::pc_system::{BxPcSystemC, Repeat};
#[cfg(feature = "std")]
use crate::snapshot::{SnapError, SnapRead, SnapResult, SnapWrite, checked_snapshot_len_add};

/// Whichever port-mapped device a slot named, borrowed out of the manager.
///
/// A machine's device set is closed — these are the slots this chipset has —
/// so the choice among them is an enum and the dispatch is an exhaustive match
/// (R5, R8). Adding a device is then a compile error at every site that routes
/// one, which is the property a trait object cannot offer: it would accept the
/// new device silently and leave the sites that must learn about it unchanged.
pub(crate) enum PioTarget<'a> {
    Serial(&'a mut BxSerialC),
    Acpi(&'a mut BxAcpiCtrl),
    Cmos(&'a mut BxCmosC),
    Pit(&'a mut BxPitC),
    Keyboard(&'a mut BxKeyboardC),
    #[cfg(feature = "qemu-state")]
    Floppy(&'a mut super::floppy::FloppyController),
    Vga(&'a mut VgaCard<StdVga>),
}

impl PioDevice for PioTarget<'_> {
    fn pio_read(&mut self, port: IoPort, len: IoLen, ctx: &mut DeviceCtx<'_>) -> u32 {
        match self {
            Self::Serial(device) => device.pio_read(port, len, ctx),
            Self::Acpi(device) => device.pio_read(port, len, ctx),
            Self::Cmos(device) => device.pio_read(port, len, ctx),
            Self::Pit(device) => device.pio_read(port, len, ctx),
            Self::Keyboard(device) => device.pio_read(port, len, ctx),
            #[cfg(feature = "qemu-state")]
            Self::Floppy(device) => device.pio_read(port, len, ctx),
            Self::Vga(device) => device.pio_read(port, len, ctx),
        }
    }

    fn pio_write(&mut self, port: IoPort, value: u32, len: IoLen, ctx: &mut DeviceCtx<'_>) {
        match self {
            Self::Serial(device) => device.pio_write(port, value, len, ctx),
            Self::Acpi(device) => device.pio_write(port, value, len, ctx),
            Self::Cmos(device) => device.pio_write(port, value, len, ctx),
            Self::Pit(device) => device.pio_write(port, value, len, ctx),
            Self::Keyboard(device) => device.pio_write(port, value, len, ctx),
            #[cfg(feature = "qemu-state")]
            Self::Floppy(device) => device.pio_write(port, value, len, ctx),
            Self::Vga(device) => device.pio_write(port, value, len, ctx),
        }
    }
}

/// Whichever memory-mapped device a token named — the memory-side twin of
/// [`PioTarget`], closed for the same reason.
pub(crate) enum MmioTarget<'a> {
    Vga(&'a mut VgaCard<StdVga>),
    Hpet(&'a mut super::hpet::BxHpetC),
}

impl MmioDevice for MmioTarget<'_> {
    fn mmio_read(
        &mut self,
        window: WindowId,
        at: WindowOffset,
        len: u32,
        data: &mut [u8],
        ctx: &mut DeviceCtx<'_>,
    ) {
        match self {
            Self::Vga(device) => device.mmio_read(window, at, len, data, ctx),
            Self::Hpet(device) => device.mmio_read(window, at, len, data, ctx),
        }
    }

    fn mmio_write(
        &mut self,
        window: WindowId,
        at: WindowOffset,
        len: u32,
        data: &[u8],
        ctx: &mut DeviceCtx<'_>,
    ) {
        match self {
            Self::Vga(device) => device.mmio_write(window, at, len, data, ctx),
            Self::Hpet(device) => device.mmio_write(window, at, len, data, ctx),
        }
    }
}

/// One port-mapped device bound to the machine parts its context is built from.
///
/// The device and the interrupt controller are disjoint borrows out of the same
/// [`DeviceManager`], which is why they travel together: the borrow checker has
/// to see the split, and the only place that can perform it is the manager
/// itself.
pub(crate) struct PioBinding<'a> {
    pub(crate) device: PioTarget<'a>,
    pub(crate) irq: &'a mut IrqFabric,
    pub(crate) handles: wiring::TimerHandles,
    /// The clock the device's access reads — see
    /// [`DeviceManager::access_clock_for`].
    pub(crate) clock: wiring::AccessClock,
}

/// One memory-mapped device bound to the machine parts its context is built
/// from — the memory-side twin of [`PioBinding`], split for the same reason.
pub(crate) struct MmioBinding<'a> {
    pub(crate) device: MmioTarget<'a>,
    pub(crate) irq: &'a mut IrqFabric,
    pub(crate) handles: wiring::TimerHandles,
    /// As [`PioBinding::clock`]: the VGA's register window answers Input
    /// Status 1 through memory as well as through port 0x3DA.
    pub(crate) clock: wiring::AccessClock,
}

/// Port 0x92 - System Control Port
/// Bit 0: Fast A20 gate control (1 = A20 enabled)
/// Bit 1: Fast reset (writing 1 triggers CPU reset)
const PORT_92H: IoPort = IoPort::new(0x0092);

/// How many ports the PIIX3 IDE bus-master window at BAR4 spans.
const BMDMA_PORT_COUNT: u16 = 16;
/// How many ports the PIIX4 ACPI power-management window spans.
const ACPI_PM_PORT_COUNT: u16 = 64;
/// How many ports the PIIX4 SMBus window spans.
const ACPI_SM_PORT_COUNT: u16 = 16;
#[cfg(feature = "qemu-state")]
const QEMU_ACPI_SM_PORT_COUNT: u16 = 64;

/// The first port of the I/O window a base address register names, or `None`
/// while it names none: a BAR of zero is unprogrammed, which is what Bochs's
/// `if (base == 0)` guards around every relocation test.
fn bar_ports(bar: u32) -> Option<IoPort> {
    match bar as u16 {
        0 => None,
        base => Some(IoPort::new(base)),
    }
}

/// The port `offset` into the window that starts at `base`.
///
/// Every window here either sits at a fixed place (the PCI configuration data
/// ports, fw_cfg's DMA ports) or starts where its BAR's mask put it, aligned
/// to the window's own size, so it ends at or before port 0xFFFF and the port
/// exists. A window that did not fit would come from a BAR this chipset
/// cannot produce; its ports past the end are reported and skipped, never
/// wrapped onto port 0.
fn window_port(base: IoPort, offset: u16) -> Option<IoPort> {
    let port = base.checked_add(offset);
    if port.is_none() {
        tracing::error!("I/O window at {base:#06x} runs past port 0xFFFF at offset {offset:#x}");
    }
    port
}

/// A window in the BAR's own encoding — its first port, zero for none — which
/// is how the v3 PLATFORM section stores a committed window. The inverse of
/// [`bar_ports`].
fn bar_ports_code(base: Option<IoPort>) -> u16 {
    base.map_or(0, IoPort::get)
}

/// Configuration mechanism #1 address latch. Even disabled or reserved bits
/// are retained for guest readback and native snapshot compatibility.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PciConfigAddress(u32);

#[derive(Clone, Copy)]
struct ConfigDataLane(u8);

struct PciConfigTarget {
    device: DevFn,
    offset: ConfigOffset,
}

impl PciConfigAddress {
    pub(crate) const fn from_bus(bits: u32) -> Self {
        Self(bits)
    }

    pub(crate) const fn bus_bits(self) -> u32 {
        self.0
    }

    fn target(self, lane: ConfigDataLane, qemu_config: bool) -> Option<PciConfigTarget> {
        let enabled = self.0 & 0x8000_0000 != 0;
        let bus = (self.0 >> 16) as u8;
        if !enabled || bus != 0 {
            return None;
        }
        let register = if qemu_config {
            self.0 as u8
        } else {
            (self.0 & 0xFC) as u8
        };
        Some(PciConfigTarget {
            device: DevFn::from_register((self.0 >> 8) as u8),
            offset: ConfigOffset::new(register | lane.0),
        })
    }
}

/// Which register of the PCI host's port block an access names.
///
/// The one decode `pci_io_read` and `pci_write` share, in the order Bochs's
/// handlers claim them: the configuration mechanism's address and data ports,
/// the PIIX3's own ports, then the IDE bus-master window at BAR4.
#[derive(Clone, Copy)]
enum PciHostPort {
    ConfigAddress,
    /// How many bytes into the addressed configuration dword the access lands.
    ConfigData(ConfigDataLane),
    Piix3,
    BusMaster,
    Unclaimed,
}

/// Port 92h state storage
#[derive(Debug, Default, Clone)]
pub struct Port92State {
    /// Current value of port 92h
    pub(crate) value: u8,
}

/// The first and last addresses of a `size`-byte window a BAR places at
/// `base`, or `None` for a BAR of zero, which places it nowhere.
fn bar_window(base: u32, size: u64) -> Option<(BxPhyAddress, BxPhyAddress)> {
    let first = BxPhyAddress::new(u64::from(base));
    (base != 0).then_some((first, first + (size - 1)))
}

/// Fetch a BM-DMA PRD entry (physical address, raw size dword) from guest
/// RAM. Reads past a hole or the configured guest length are zero-filled.
fn read_bmdma_prd(mem: &mut BxMemC, prd_addr: u32) -> (u32, u32) {
    let mut raw = [0u8; 8];
    match mem.read_ram(BxPhyAddress::new(u64::from(prd_addr)), &mut raw) {
        Ok(_) => {}
        Err(error) => tracing::error!("BM-DMA PRD read at {prd_addr:#x} failed: {error:?}"),
    }
    (
        u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
        u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]),
    )
}

/// Bochs devices.cc `bx_pci_device_c::pci_write_handler_common` — config-space
/// bytes that are always read-only, regardless of which device is targeted:
/// vendor/device ID (0x00-0x03), revision + class code (0x08-0x0B), header
/// type (0x0E), and interrupt pin (0x3D). Applied uniformly BEFORE any
/// device's own `pci_write` runs. BARs, command/status, cache-line/latency,
/// expansion ROM, and interrupt line are untouched by this filter.
fn pci_common_reg_is_readonly(addr: ConfigOffset) -> bool {
    matches!(addr.get(), 0x00..=0x03 | 0x08..=0x0B | 0x0E | 0x3D)
}

/// Bochs devices.cc `bx_pci_device_c::pci_write_handler_common` — gate a raw
/// PCI config-space write BEFORE it reaches the device-specific `pci_write`.
/// Bochs checks only the write's STARTING offset (`address`, i.e. `reg_addr`
/// here); there is no per-byte mid-span filtering, so a multi-byte write
/// that starts on a writable register reaches the device unfiltered even if
/// it spills into a read-only byte (e.g. a dword write starting at 0x0C
/// still overwrites the read-only header-type byte at 0x0E — an obscure
/// upstream quirk, not a bug to "fix").
///
/// The interrupt-line register processes one byte even on a wider write.
struct ConfigWrite {
    offset: ConfigOffset,
    value: ConfigValue,
}

fn pci_write_common_gate(write: ConfigWrite) -> Option<ConfigWrite> {
    if pci_common_reg_is_readonly(write.offset) {
        None
    } else if write.offset.get() == 0x3C {
        Some(ConfigWrite {
            offset: write.offset,
            value: ConfigValue::Byte(write.value.bits() as u8),
        })
    } else {
        Some(write)
    }
}

/// Apply the common gate before handing a config access to the device.
#[must_use]
fn pci_config_write<D: PciDevice>(device: &mut D, write: ConfigWrite) -> Option<D::WriteEffects> {
    let write = pci_write_common_gate(write)?;
    Some(device.pci_write(write.offset, write.value))
}

bitflags::bitflags! {
    /// Work a guest I/O write asked for that cannot be done from inside the
    /// I/O dispatch path, because it needs the memory bus or the I/O bus that
    /// the writing device deliberately cannot reach.
    ///
    /// Bochs performs each of these synchronously inside the config-space
    /// handler (pci.cc, pci2isa.cc, pci_ide.cc, acpi.cc); this port defers them
    /// to the next machine boundary, where memory and the I/O bus are both in
    /// hand. One value rather than one bool per item so the pending set is a
    /// single thing to pass, snapshot, and clear.
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct PendingPlatformWork: u16 {
        /// PCI IDE BAR4 moved: re-register the BM-DMA I/O ports.
        const PCI_IDE_BAR4      = 1 << 0;
        /// ACPI PM base moved: re-register the PM I/O ports.
        const ACPI_PM_PORTS     = 1 << 1;
        /// ACPI SMBus base moved: re-register the SMBus I/O ports.
        const ACPI_SM_PORTS     = 1 << 2;
        /// PAM registers changed: re-derive shadow-RAM memory types.
        const PAM               = 1 << 3;
        /// SMRAM control register written: re-apply SMRAM routing.
        const SMRAM             = 1 << 4;
        /// PIIX3 XBCS changed: re-apply BIOS-ROM write-enable to memory.
        const BIOS_WRITE        = 1 << 5;
        /// A VGA PCI BAR moved: re-register its memory handlers.
        const VGA_BARS          = 1 << 6;
        /// PIIX3 0x4F/0x80 written: re-sync I/O APIC enable state and base.
        const IOAPIC_ENABLE     = 1 << 7;
    }
}

/// The v3 PLATFORM section's pending-work layout: one bool per item, in this
/// order. Fixed by the on-disk format, so it is written down once and both the
/// encoder and the decoder walk it rather than each listing the fields.
#[cfg(feature = "std")]
pub(crate) const SNAPSHOT_PENDING_ORDER: [PendingPlatformWork; 7] = [
    PendingPlatformWork::PCI_IDE_BAR4,
    PendingPlatformWork::ACPI_PM_PORTS,
    PendingPlatformWork::ACPI_SM_PORTS,
    PendingPlatformWork::PAM,
    PendingPlatformWork::SMRAM,
    PendingPlatformWork::BIOS_WRITE,
    PendingPlatformWork::VGA_BARS,
];

impl PendingPlatformWork {
    /// The items a snapshot carries. `IOAPIC_ENABLE` is deliberately absent:
    /// Bochs applies it synchronously and its ioapic.cc `reset()` does not
    /// re-sync, so it is live-only transient state with nothing to restore.
    pub(crate) const SNAPSHOTTED: Self = Self::PCI_IDE_BAR4
        .union(Self::ACPI_PM_PORTS)
        .union(Self::ACPI_SM_PORTS)
        .union(Self::PAM)
        .union(Self::SMRAM)
        .union(Self::BIOS_WRITE)
        .union(Self::VGA_BARS);

    /// Sets or clears `item` according to `wanted`, so a re-derivation reads
    /// as one statement instead of a branch.
    pub(crate) fn set_to(&mut self, item: Self, wanted: bool) {
        self.set(item, wanted);
    }
}

/// Mapping effects committed by one scheduler-boundary pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MachineBoundaryEffects {
    pub(crate) memory_mapping_changed: bool,
}

/// Desired PLATFORM effects and mapping targets decoded from `DeviceManager`.
///
/// The decoder deliberately leaves all live registrations and committed bases
/// untouched. The machine-level restore path cross-checks these targets against
/// the PCI, ACPI, and VGA sections, then relocates from captured live topology
/// before committing them.
#[cfg(feature = "std")]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PlatformSnapshotRestore {
    pub(crate) pci_conf_addr: PciConfigAddress,
    pub(crate) port92_a20_gate: bool,
    pub(crate) port92_a20_change_pending: bool,
    pub(crate) port92_reset_request: Option<ResetReason>,
    pub(crate) pending: PendingPlatformWork,
    pub(crate) committed_bmdma_ports_base: Option<IoPort>,
    pub(crate) committed_pm_ports_base: Option<IoPort>,
    pub(crate) committed_sm_ports_base: Option<IoPort>,
    pub(crate) desired_bmdma_base: u32,
    pub(crate) desired_pm_base: u32,
    pub(crate) desired_sm_base: u32,
    pub(crate) committed_vga_lfb_base: u32,
    pub(crate) committed_vga_mmio_base: u32,
    pub(crate) desired_vga_lfb_base: u32,
    pub(crate) desired_vga_mmio_base: u32,
}
/// Unified Device Manager
///
/// Holds all hardware devices and manages their initialization,
/// reset, and I/O port registration. This mirrors Bochs' `bx_devices_c`.
#[derive(Debug)]
pub struct DeviceManager {
    /// The 8259 pair and the I/O APIC, as one part — Bochs pic.cc forwards
    /// between them inside every line change, which is only expressible if one
    /// owner holds both.
    pub(crate) irq: IrqFabric,
    /// First subscriber failure since the interpreter entered this slice.
    /// The scheduler retrieves it after committing the slice's effects.
    pub(crate) mmio_subscriber_error: Option<crate::emulator::hardware::MmioSubscriberError>,
    /// 8254 PIT (Programmable Interval Timer)
    pub(crate) pit: BxPitC,
    /// CMOS/RTC
    pub(crate) cmos: BxCmosC,
    /// 8237 DMA Controller
    pub(crate) dma: BxDmaC,
    #[cfg(feature = "qemu-state")]
    pub(crate) floppy: super::floppy::FloppyController,
    /// 8042 Keyboard Controller
    pub(crate) keyboard: BxKeyboardC,
    /// High Precision Event Timer (Bochs iodev/hpet.cc)
    pub(crate) hpet: super::hpet::BxHpetC,
    /// ATA/IDE Hard Drive Controller
    pub(crate) ide: super::ide::IdeSubsystem,
    /// VGA Display Controller
    pub(crate) vga: VgaCard<StdVga>,
    /// PIIX4 ACPI Power Management controller
    /// Bochs: `bx_acpi_ctrl_c *pluginACPIController` (iodev/iodev.h)
    pub(crate) acpi: BxAcpiCtrl,
    /// i440FX PCI Host Bridge (bus 0, dev 0, func 0)
    /// Bochs: `bx_pci_bridge_c *pluginPciBridge` (iodev/iodev.h)
    pub(crate) pci_bridge: BxPciBridge,
    /// PIIX3 PCI-to-ISA Bridge (bus 0, dev 1, func 0)
    /// Bochs: `bx_piix3_c *pluginPci2IsaBridge` (iodev/iodev.h)
    pub(crate) pci2isa: BxPiix3,
    /// PIIX3 PCI IDE Controller (bus 0, dev 1, func 1)
    /// Bochs: `bx_pci_ide_c *pluginPciIdeController` (iodev/iodev.h)
    /// 16550 UART Serial Port Controller (COM1-COM4)
    /// Bochs: `bx_serial_c *pluginSerial` (iodev/iodev.h)
    pub(crate) serial: BxSerialC,
    /// QEMU fw_cfg Firmware Configuration Device
    /// Bochs: `bx_fw_cfg_c *theFwCfgDevice` (iodev/fw_cfg.h)
    pub(crate) fw_cfg: BxFwCfg,
    /// PCI configuration-address register, port 0xCF8 — the machine's only
    /// copy, which port 0xCFC–0xCFF dispatch reads and a snapshot carries.
    /// Bochs: bx_devices_c::pci.confAddr (devices.cc)
    pub(crate) pci_conf_addr: PciConfigAddress,
    /// Work a guest I/O write asked for that needs the memory or I/O bus, so
    /// it waits for the next machine boundary. See [`PendingPlatformWork`].
    pub(crate) pending: PendingPlatformWork,
    /// Deferred: the PIIX3 0x4F "1-meg extended BIOS enable" bit changed;
    /// carries the new BIOS_ROM_1MEG access value (Bochs pci2isa.cc case 0x4f's
    /// DEV_mem_set_bios_rom_access(BIOS_ROM_1MEG, ...)). Not derivable from
    /// pci_conf (only bit 0 is stored, matching Bochs), so carried as a transient.
    pub(crate) bios_1meg_access_pending: Option<bool>,
    /// Deferred: the CMOS timer-owner delta produced by `cmos.reset()` on a
    /// hardware reset. `BxCmosC::reset` can't reach the machine timers, so the
    /// emulator drains this in `rearm_device_timers_after_hardware_reset`
    /// (transient — set and consumed within a single reset, never snapshotted).
    pub(crate) cmos_reset_timer_sync: Option<super::cmos::CmosTimerSync>,
    /// First port the BM-DMA ports are currently registered at, if any.
    /// Lets a BAR4 move unregister the old range first, matching Bochs
    /// devices.cc pci_write_handler_common BAR remapping.
    pub(crate) bmdma_ports_base: Option<IoPort>,
    /// First port of the ACPI PM ports registered in the I/O dispatcher.
    pub(crate) pm_ports_base: Option<IoPort>,
    /// First port of the ACPI SMBus ports registered in the I/O dispatcher.
    pub(crate) sm_ports_base: Option<IoPort>,
    /// BM-DMA sector staging buffer. Bochs pci_ide.cc timer() hands the drive
    /// a pointer into the channel bounce buffer; here the drive callbacks need
    /// `&mut BxPciIde` (abort/IRQ paths) while that buffer lives inside it, so
    /// sectors stage through this scratch instead. Sized to the largest PRD
    /// System Control Port (Port 92h) — A20 gate and fast reset
    pub(crate) port92: SystemControlPort,
}

impl Default for DeviceManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceManager {
    #[cfg(feature = "qemu-state")]
    const QEMU_CHIPSET_MAPPING_WORK: PendingPlatformWork = PendingPlatformWork::PAM
        .union(PendingPlatformWork::SMRAM)
        .union(PendingPlatformWork::BIOS_WRITE);

    #[cfg(feature = "qemu-state")]
    pub(crate) fn stage_qemu_chipset_mapping(&mut self) {
        self.pending.insert(Self::QEMU_CHIPSET_MAPPING_WORK);
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn qemu_chipset_mapping_pending(&self) -> bool {
        self.pending
            .intersects(Self::QEMU_CHIPSET_MAPPING_WORK | PendingPlatformWork::IOAPIC_ENABLE)
            || self.bios_1meg_access_pending.is_some()
    }

    /// Fixed PC wiring plus currently selected guest-programmable sources.
    /// Reserve fixed routes even when their controller is idle or masked.
    pub(crate) fn claims_isa_irq(&self, line: rusty_box_devices::api::IrqLine, pci: bool) -> bool {
        #[cfg(feature = "qemu-state")]
        if line == super::floppy::IRQ && self.floppy.timer_handle.is_some() {
            return true;
        }
        // PIT, keyboard, UARTs, RTC, ACPI SCI, mouse and both IDE channels.
        matches!(line.0, 0 | 1 | 3 | 4 | 8 | 9 | 12 | 14 | 15)
            || self.irq.line_level(line)
            || self.hpet.routes_irq(line.0)
            || (pci && self.pci2isa.routes_irq(line.0))
    }

    /// Set the pre-boot VBE display mode on the VGA controller: raises the DISPI
    /// capability ceiling and seeds the power-on dimensions. Preserved across
    /// guest resets.
    pub fn set_vga_preferred_mode(&mut self, width: u16, height: u16, bpp: u16) {
        self.vga.set_preferred_mode(width, height, bpp);
    }

    /// The machine's interrupt fabric.
    ///
    /// Offered outside the crate because an engine whose backend owns the
    /// guest's Local APIC has to reach it: the LINT0 the guest programmed, the
    /// EOI it wrote and the 8259's INT pin all live here, and an engine is
    /// handed [`PcIo`](crate::emulator::PcIo) rather than the machine.
    #[inline]
    pub fn irq(&self) -> &IrqFabric {
        &self.irq
    }

    /// The machine's interrupt fabric, mutably. See [`Self::irq`].
    #[inline]
    pub fn irq_mut(&mut self) -> &mut IrqFabric {
        &mut self.irq
    }

    pub(crate) fn acknowledge_dma(&mut self, memory: &mut BxMemC) {
        #[cfg(feature = "qemu-state")]
        let floppy_irq = self.floppy.irq();
        self.dma.raise_hlda(
            memory,
            #[cfg(feature = "qemu-state")]
            (self.floppy.timer_handle.is_some()).then_some(&mut self.floppy),
        );
        #[cfg(feature = "qemu-state")]
        if self.floppy.timer_handle.is_some() {
            self.sync_floppy_dma();
            self.floppy.publish_irq(floppy_irq, &mut self.irq);
        }
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn sync_floppy_dma(&mut self) {
        self.dma
            .set_drq(super::floppy::DMA_CHANNEL, self.floppy.dma_requested());
    }

    /// Whether any I/O-produced machine effect must be applied before the
    /// next guest instruction.
    pub(crate) fn has_pending_machine_boundary(&self) -> bool {
        !self.pending.is_empty()
            || self.bios_1meg_access_pending.is_some()
            || self.port92.a20_change_pending
            || self.keyboard.a20_change_pending
            || self.port92.reset_request.is_some()
            || self.keyboard.reset_requested.is_some()
            || self.pci2isa.reset_request.is_some()
            // Bochs acpi.cc PM1_CNT: S3 resets the machine, S5 terminates it.
            // Both must end the CPU slice so the boundary can act on them.
            || self.acpi.reset_request.is_some()
            || self.acpi.soft_off_pending
            // Bochs acpi.cc apic_bus_deliver_smi is synchronous with the OUT
            // to SMI_CMD; ending the slice here delivers the SMI to CPU 0
            // before the guest's next instruction. Drained by the emulator's
            // service_scheduler_boundary BEFORE the apply/quiesce loop.
            || self.acpi.smi_request_pending
    }

    /// Whether a reset producer has asked for a reset the machine has not
    /// taken.
    pub(crate) fn has_reset_request(&self) -> bool {
        self.port92.reset_request.is_some()
            || self.keyboard.reset_requested.is_some()
            || self.pci2isa.reset_request.is_some()
            || self.acpi.reset_request.is_some()
    }

    /// Drain all reset producers, with hardware reset taking precedence over
    /// any software request issued in the same boundary.
    pub(crate) fn take_reset_request(&mut self) -> Option<ResetReason> {
        let port92 = self.port92.reset_request.take();
        let keyboard = self.keyboard.reset_requested.take();
        let pci = self.pci2isa.reset_request.take();
        // Bochs acpi.cc S3 (suspend to ram) -> bx_pc_system.Reset(BX_RESET_HARDWARE).
        let acpi = self.acpi.reset_request.take();
        if matches!(port92, Some(ResetReason::Hardware))
            || matches!(keyboard, Some(ResetReason::Hardware))
            || matches!(pci, Some(ResetReason::Hardware))
            || matches!(acpi, Some(ResetReason::Hardware))
        {
            Some(ResetReason::Hardware)
        } else if port92.is_some() || keyboard.is_some() || pci.is_some() || acpi.is_some() {
            Some(ResetReason::Software)
        } else {
            None
        }
    }

    /// Create a new device manager with all devices.
    pub fn new() -> Self {
        Self {
            irq: IrqFabric::new(),
            mmio_subscriber_error: None,
            pit: BxPitC::new(),
            cmos: BxCmosC::new(),
            dma: BxDmaC::new(),
            #[cfg(feature = "qemu-state")]
            floppy: super::floppy::FloppyController::new(),
            keyboard: BxKeyboardC::new(),
            hpet: super::hpet::BxHpetC::new(),
            ide: super::ide::IdeSubsystem::new(),
            vga: VgaCard::with_extension(StdVga::new()),
            acpi: BxAcpiCtrl::new(),
            pci_bridge: BxPciBridge::new(),
            pci2isa: BxPiix3::new(),
            serial: BxSerialC::new(1), // COM1 only
            fw_cfg: BxFwCfg::new(),
            pci_conf_addr: PciConfigAddress::default(),
            pending: PendingPlatformWork::empty(),
            bios_1meg_access_pending: None,
            cmos_reset_timer_sync: None,
            bmdma_ports_base: None,
            pm_ports_base: None,
            sm_ports_base: None,
            port92: SystemControlPort::new(),
        }
    }

    /// Put the display's declared ports and windows onto the two buses.
    ///
    /// The device says what it answers on; this is the only code that maps it.
    /// Bochs has `bx_vgacore_c::init` call the bus itself, which is why its
    /// display model cannot be built without one.
    fn install_display(
        vga: &rusty_box_devices::display::card::VgaCard<rusty_box_devices::display::vga::StdVga>,
        io: &mut BxDevicesC,
        mem: &mut BxMemC,
    ) -> Result<()> {
        for decl in vga.ports() {
            io.register_io_handler(DevSlot::VGA, decl.port, decl.name, decl.widths);
        }
        let windows = vga.windows().map_err(|_| {
            crate::memory::MemoryError::Internal("display declares more windows than a device may")
        })?;
        for decl in windows.as_slice() {
            mem.register_memory_handlers(
                DevSlot::VGA.mmio_window_token(decl.id),
                decl.base,
                decl.end,
            )?;
        }
        Ok(())
    }

    /// Bring every device to its power-on state and register its I/O
    /// handlers — the devices Bochs devices.cc bx_devices_c::init loads as
    /// plugins.
    pub fn init(&mut self, io: &mut BxDevicesC, mem: &mut BxMemC) -> Result<()> {
        tracing::debug!("Initializing device manager");

        // 1. CMOS
        self.cmos.init();
        // 2. DMA
        self.dma.init();
        // 3. PIC
        self.irq.pic_mut().init();
        // 4. PIT
        self.pit.init();
        // 5. VGA — the display states what it answers on and the set does the
        // registering, so the model itself never names either bus.
        Self::install_display(&self.vga, io, mem)?;
        // 6. Keyboard
        self.keyboard.init();
        // 7. Hard drive
        self.ide.drives.init();
        // 8. I/O APIC (Bochs: pluginIOAPIC->init() in devices.cc)
        self.irq.ioapic_mut().init(mem)?;
        // 8b. HPET (Bochs: PLUGTYPE_STANDARD hpet plugin — hpet.cc init()
        // registers the fixed MMIO window; the rombios32 ACPI builder then
        // probes 0xFED00000 for the 0x8086 vendor id).
        {
            use super::hpet::{HPET_BASE, HPET_LEN};
            let device_id = DevSlot::HPET.mmio_token();
            mem.register_memory_handlers(device_id, HPET_BASE, HPET_BASE + (HPET_LEN - 1))?;
        }
        // 9. ACPI Power Management (Bochs: pluginACPIController->init() in devices.cc)
        self.acpi.reset();
        // 10. PCI bus devices (Bochs: pluginPciBridge->init(), pluginPci2IsaBridge->init(), etc.)
        {
            self.pci_bridge.reset();
            self.pci2isa.reset();
            self.ide.bus_master.reset();
        }

        // Register I/O handlers for each device (order doesn't matter for handlers)
        self.register_cmos_handlers(io);
        self.register_dma_handlers(io);
        self.register_pic_handlers(io);
        self.register_pit_handlers(io);
        self.register_keyboard_handlers(io);
        self.register_harddrv_handlers(io);
        self.register_serial_handlers(io);
        self.register_acpi_handlers(io);
        self.register_pci_handlers(io);
        self.register_fw_cfg_handlers(io);
        // Register BM-DMA ports if BAR4 is pre-configured (for direct boot without BIOS)
        if self.ide.bus_master.bmdma_base > 0 {
            self.register_pci_ide_bmdma_ports(io);
        }

        tracing::debug!("Device manager initialization complete");
        Ok(())
    }

    /// Reset all devices
    pub fn reset(&mut self, reset_type: ResetReason) -> Result<()> {
        tracing::debug!("Device manager reset: {:?}", reset_type);

        self.irq.pic_mut().reset();
        // Deliberate no-op: Bochs pit82c54.cc reset(type) is empty — the
        // PIT counters keep their programming across a guest reset.
        self.pit.reset();
        // Bochs cmos.cc reset returns the periodic/one-second/UIP timer-owner
        // delta. This code path can't reach the machine timers, so stash it for
        // rearm_device_timers_after_hardware_reset to apply once reset finishes.
        self.cmos_reset_timer_sync = Some(self.cmos.reset());
        self.dma.reset();
        #[cfg(feature = "qemu-state")]
        if self.floppy.timer_handle.is_some() {
            self.floppy.reset();
        }
        self.keyboard.reset();
        self.ide.drives.reset();
        self.vga.reset();
        // Nothing for the UARTs: Bochs serial.h `reset(unsigned type) {}` is
        // empty, so a hardware reset leaves their programming, their FIFOs,
        // the output the host has not drained and their timers as they were;
        // the firmware reprograms them.
        self.irq.ioapic_mut().reset();
        self.irq.reset_composed_levels();
        self.irq.reset_bsp_lint0();
        // Bochs hpet.cc reset(): comparators stop, state clears, and the
        // PIT/RTC pins re-enable (queued; the emulator drains after reset).
        self.hpet.reset();
        self.acpi.reset();
        self.fw_cfg.reset();
        {
            self.pci_bridge.reset();
            self.pci2isa.reset();
            self.ide.bus_master.reset();
            self.pci_conf_addr = PciConfigAddress::default();
            self.pending.set_to(
                PendingPlatformWork::PCI_IDE_BAR4,
                self.bmdma_ports_base != bar_ports(self.ide.bus_master.bmdma_base),
            );
            self.pending.set_to(
                PendingPlatformWork::ACPI_PM_PORTS,
                self.pm_ports_base != bar_ports(self.acpi.pm_base),
            );
            self.pending.set_to(
                PendingPlatformWork::ACPI_SM_PORTS,
                self.sm_ports_base != bar_ports(self.acpi.sm_base),
            );
            self.pending.set_to(
                PendingPlatformWork::VGA_BARS,
                self.vga.peek_pending_lfb_relocate().is_some()
                    || self.vga.peek_pending_mmio_relocate().is_some(),
            );
            // Bochs ioapic.cc reset() does NOT re-sync the IOAPIC enable state
            // (unlike PAM/SMRAM/XBCS, which pci.cc/pci2isa.cc re-apply below):
            // the IOAPIC keeps its last-applied enable/base across a guest
            // reset. Drop any pending 0x4f/0x80 enable write rather than
            // re-deriving from the reset pci_conf[0x4f]=0 (which would
            // spuriously disable the IOAPIC).
            self.pending.remove(PendingPlatformWork::IOAPIC_ENABLE);
            self.bios_1meg_access_pending = None;
            // Re-apply the reset SMRAM/XBCS state synchronously before the
            // guest resumes. Hardware reset may already have disabled SMRAM;
            // the operation is idempotent.
            self.pending
                .insert(PendingPlatformWork::SMRAM | PendingPlatformWork::BIOS_WRITE);
            // Bochs pci.cc bx_pci_bridge_c::reset() re-applies memory type
            // for every PAM area directly (DEV_mem_set_memory_type loop)
            // right after zeroing the PAM config bytes, so the shadow-RAM
            // state matches the reset PAM config immediately. rusty_box
            // can't touch memory here (BxMemC isn't available to
            // DeviceManager::reset), so defer it the same way pci_write's
            // PAM branch does; drained by the next shared machine boundary.
            self.pending.insert(PendingPlatformWork::PAM);
        }

        Ok(())
    }

    /// Register PIC I/O handlers.
    /// Note: ELCR1/ELCR2 (0x4D0/0x4D1) are NOT PIC ports in Bochs — they
    /// belong to the PIIX3 PCI-to-ISA bridge (pci2isa.cc), which forwards
    /// mode changes to `BxPicC::set_mode()`. See `register_pci_handlers`.
    fn register_pic_handlers(&mut self, io: &mut BxDevicesC) {
        for port in [
            PIC_MASTER_CMD,
            PIC_MASTER_DATA,
            PIC_SLAVE_CMD,
            PIC_SLAVE_DATA,
        ] {
            io.register_io_handler(DevSlot::PIC, port, "8259 PIC", 0x1);
        }
    }

    /// Register PIT I/O handlers
    fn register_pit_handlers(&mut self, io: &mut BxDevicesC) {
        // Bochs pit.cc bx_pit_c::init registers 0x40-0x43 AND 0x61 (System
        // Control Port B) for the PIT.
        for port in [
            PIT_COUNTER0,
            PIT_COUNTER1,
            PIT_COUNTER2,
            PIT_CONTROL,
            PIT_SYSTEM_CONTROL_B,
        ] {
            io.register_io_handler(DevSlot::PIT, port, "8254 PIT", 0x1);
        }
    }

    /// Register CMOS I/O handlers
    fn register_cmos_handlers(&mut self, io: &mut BxDevicesC) {
        io.register_io_handler(DevSlot::CMOS, CMOS_ADDR, "CMOS Address", 0x1);
        io.register_io_handler(DevSlot::CMOS, CMOS_DATA, "CMOS Data", 0x1);
        // Bochs cmos.cc init() registers the extended-bank ports 0x72/0x73
        // ONLY when a 256-byte `cmosimage` is configured (s.max_reg == 255).
        // With the default 128-byte CMOS (no image) those ports are left
        // unmapped and fall to the default handler (0xFF byte reads / ignored
        // writes). rusty_box has no `cmosimage` config, so — matching Bochs's
        // default — 0x72/0x73 stay unregistered. The cmos.rs read()/write()
        // arms for them remain: they are the correct behavior once cmosimage
        // support is added, and they anchor the snapshot's cmos_ext_mem_addr.
    }

    /// Register DMA I/O handlers (Bochs dma.cc)
    fn register_dma_handlers(&mut self, io: &mut BxDevicesC) {
        // DMA1 ports 0x0000-0x000F (Bochs dma.cc)
        for port in 0x0000..=0x000F_u16 {
            io.register_io_handler(DevSlot::DMA, IoPort::new(port), "DMA controller", 0x7);
        }

        // Page registers 0x0080-0x008F (Bochs dma.cc)
        for port in 0x0080..=0x008F_u16 {
            io.register_io_handler(DevSlot::DMA, IoPort::new(port), "DMA controller", 0x7);
        }

        // DMA2 ports 0x00C0-0x00DE, step 2 (Bochs dma.cc)
        for port in (0x00C0..=0x00DE_u16).step_by(2) {
            io.register_io_handler(DevSlot::DMA, IoPort::new(port), "DMA controller", 0x7);
        }
    }

    /// Register Keyboard I/O handlers
    fn register_keyboard_handlers(&mut self, io: &mut BxDevicesC) {
        // Issue #610 — Darwin boot fix: allow 1/2/4-byte reads (width 7), write stays 1-byte
        io.register_io_read_handler(DevSlot::KEYBOARD, KBD_DATA_PORT, "Keyboard Data", 0x7);
        io.register_io_write_handler(DevSlot::KEYBOARD, KBD_DATA_PORT, "Keyboard Data", 0x1);
        io.register_io_read_handler(
            DevSlot::KEYBOARD,
            KBD_STATUS_PORT,
            "Keyboard Status/Command",
            0x7,
        );
        io.register_io_write_handler(
            DevSlot::KEYBOARD,
            KBD_STATUS_PORT,
            "Keyboard Status/Command",
            0x1,
        );
        // Port 0x61 (System Control B) belongs to the PIT — Bochs pit.cc
        // bx_pit_c::init registers it; see register_pit_handlers.
    }

    /// Register Hard Drive I/O handlers
    fn register_harddrv_handlers(&mut self, io: &mut BxDevicesC) {
        // Primary ATA (0x1F0-0x1F7, 0x3F6)
        for port in 0x1F0..=0x1F7_u16 {
            io.register_io_handler(DevSlot::IDE, IoPort::new(port), "ATA Primary", 0x7);
        }
        io.register_io_handler(
            DevSlot::IDE,
            super::harddrv::ATA_PRIMARY_CONTROL_PORT,
            "ATA Primary Control",
            0x1,
        );

        // Secondary ATA (0x170-0x177, 0x376)
        for port in 0x170..=0x177_u16 {
            io.register_io_handler(DevSlot::IDE, IoPort::new(port), "ATA Secondary", 0x7);
        }
        io.register_io_handler(
            DevSlot::IDE,
            super::harddrv::ATA_SECONDARY_CONTROL_PORT,
            "ATA Secondary Control",
            0x1,
        );
    }

    /// Register Serial Port I/O handlers
    fn register_serial_handlers(&mut self, io: &mut BxDevicesC) {
        // COM1: 0x3F8-0x3FF (8 registers)
        for port in 0x3F8..=0x3FF_u16 {
            io.register_io_handler(DevSlot::SERIAL, IoPort::new(port), "16550 COM1", 0x1);
        }
    }

    /// Register ACPI I/O handlers.
    /// Static port: ACPI debug (0xB044).
    /// Dynamic ports (PM/SM base) are re-registered when PCI config changes.
    fn register_acpi_handlers(&mut self, io: &mut BxDevicesC) {
        // ACPI debug port (0xB044) — Bochs acpi.cc init():
        //   DEV_register_iowrite_handler(..., ACPI_DBG_IO_ADDR, "ACPI", 4)
        // WRITE only, and only 4-byte accesses. Reads and 1/2-byte writes are
        // unmapped in Bochs (default handler: 0xFFFFFFFF / ignored).
        io.register_io_write_handler(
            DevSlot::ACPI,
            super::acpi::ACPI_DBG_IO_ADDR,
            "ACPI Debug",
            0x4,
        );
        // NOTE: the SMI command port (0xB2) is NOT registered by Bochs acpi.cc —
        // it belongs to the PIIX3 bridge (pci2isa.cc), which forwards writes to
        // DEV_acpi_generate_smi. rusty registers it in register_pci_handlers.
    }

    /// Register ACPI PM I/O port range (called when PM base changes via PCI config).
    pub fn register_acpi_pm_ports(&mut self, io: &mut BxDevicesC) {
        let Some(base) = bar_ports(self.acpi.pm_base) else {
            return;
        };
        // Register 64 ports at PM base — Bochs acpi.cc
        for offset in 0..ACPI_PM_PORT_COUNT {
            let mask = self.acpi.pm_io_mask(offset as u8);
            if mask != 0 {
                if let Some(port) = window_port(base, offset) {
                    io.register_io_handler(DevSlot::ACPI, port, "ACPI PM", mask);
                }
            }
        }
        self.acpi.pm_ports_registered = true;
        self.pm_ports_base = Some(base);
    }

    /// Register ACPI SMBus I/O port range (called when SM base changes via PCI config).
    pub fn register_acpi_sm_ports(&mut self, io: &mut BxDevicesC) {
        let Some(base) = bar_ports(self.acpi.sm_base) else {
            return;
        };
        // Bochs registers 16 ports. QEMU decodes the full 64-port SMB window.
        for offset in 0..self.acpi_sm_port_count() {
            let mask = self.acpi.sm_io_mask(offset as u8);
            if mask != 0 {
                if let Some(port) = window_port(base, offset) {
                    io.register_io_handler(DevSlot::ACPI, port, "ACPI SMBus", mask);
                }
            }
        }
        self.acpi.sm_ports_registered = true;
        self.sm_ports_base = Some(base);
    }

    fn acpi_sm_port_count(&self) -> u16 {
        #[cfg(feature = "qemu-state")]
        if self.acpi.uses_qemu_pm() {
            return QEMU_ACPI_SM_PORT_COUNT;
        }
        ACPI_SM_PORT_COUNT
    }

    /// Register PCI bus I/O handlers.
    /// Ports: 0xCF8 (config address), 0xCFC-0xCFF (config data),
    /// PIIX3 I/O ports (ELCR, CPU reset), and PCI IDE BM-DMA ports.
    /// Bochs: devices.cc (PCI bridge init order)
    fn register_pci_handlers(&mut self, io: &mut BxDevicesC) {
        // PCI config address register (0xCF8) — 4-byte write only
        io.register_io_handler(DevSlot::PCI, PCI_CONFIG_ADDR, "PCI Config Addr", 0x4);

        // PCI config data register (0xCFC-0xCFF) — 1/2/4-byte
        for offset in 0..PCI_CONFIG_DATA_PORT_COUNT {
            if let Some(port) = window_port(PCI_CONFIG_DATA, offset) {
                io.register_io_handler(DevSlot::PCI, port, "PCI Config Data", 0x7);
            }
        }

        // PIIX3 I/O ports: APM (0xB2-0xB3), ELCR (0x4D0-0x4D1), CPU reset
        // (0xCF9). Bochs pci2isa.cc init(): the APM command port (0xB2) WRITE
        // handler is registered with mask 3 so the 16-bit `outw 0xB2, ax`
        // idiom reaches the handler (apms loads from the high byte); all
        // other ports and the 0xB2 read side are 1-byte.
        io.register_io_read_handler(DevSlot::PCI, APM_CMD_PORT, "PIIX3", 0x1);
        io.register_io_write_handler(DevSlot::PCI, APM_CMD_PORT, "PIIX3", 0x3);
        for port in [APM_STS_PORT, ELCR1_PORT, ELCR2_PORT, PCI_RESET_PORT] {
            io.register_io_handler(DevSlot::PCI, port, "PIIX3", 0x1);
        }
    }

    /// Register fw_cfg I/O handlers.
    /// Ports: 0x510 (selector), 0x511 (data), 0x514-0x51B (DMA).
    fn register_fw_cfg_handlers(&mut self, io: &mut BxDevicesC) {
        use super::fw_cfg::{
            FW_CFG_DATA_PORT, FW_CFG_DMA_BASE, FW_CFG_DMA_PORT_COUNT, FW_CFG_IO_BASE,
        };
        // Selector port: 1-byte read, 2-byte write
        io.register_io_read_handler(DevSlot::FW_CFG, FW_CFG_IO_BASE, "fw_cfg selector", 0x1);
        io.register_io_write_handler(DevSlot::FW_CFG, FW_CFG_IO_BASE, "fw_cfg selector", 0x3);
        // Data port: 1-byte read and write
        io.register_io_read_handler(DevSlot::FW_CFG, FW_CFG_DATA_PORT, "fw_cfg data", 0x1);
        io.register_io_write_handler(DevSlot::FW_CFG, FW_CFG_DATA_PORT, "fw_cfg data", 0x3);
        // DMA ports: 0x514-0x51B, 1/2/4-byte read and write
        for offset in 0..FW_CFG_DMA_PORT_COUNT {
            if let Some(port) = window_port(FW_CFG_DMA_BASE, offset) {
                io.register_io_handler(DevSlot::FW_CFG, port, "fw_cfg dma", 0x7);
            }
        }
    }

    /// Which register of the PCI host's port block `port` names — see
    /// [`PciHostPort`].
    fn decode_pci_port(&self, port: IoPort) -> PciHostPort {
        match port {
            PCI_CONFIG_ADDR => PciHostPort::ConfigAddress,
            APM_CMD_PORT | APM_STS_PORT | ELCR1_PORT | ELCR2_PORT | PCI_RESET_PORT => {
                PciHostPort::Piix3
            }
            _ => {
                let data_offset = port.offset_from(PCI_CONFIG_DATA);
                if data_offset < PCI_CONFIG_DATA_PORT_COUNT {
                    PciHostPort::ConfigData(ConfigDataLane(data_offset as u8))
                } else if self.bmdma_window_holds(port) {
                    PciHostPort::BusMaster
                } else {
                    PciHostPort::Unclaimed
                }
            }
        }
    }

    /// Whether `port` lies in the bus-master window BAR4 names: the sixteen
    /// ports `register_pci_ide_bmdma_ports` registers, a window at the top of
    /// the port space (BAR4 = 0xFFF0) included. Bochs pci_ide.cc
    /// bx_pci_ide_c::read_handler takes the register as `address - bmdma_addr`.
    fn bmdma_window_holds(&self, port: IoPort) -> bool {
        match bar_ports(self.ide.bus_master.bmdma_base) {
            Some(base) => port.offset_from(base) < BMDMA_PORT_COUNT,
            None => false,
        }
    }

    /// Route a PCI config space read to the correct device.
    /// Bochs: devices.cc bx_devices_c::pci_read_handler() (inline in read_handler)
    fn pci_io_read(&self, port: IoPort, width: IoLen) -> u32 {
        match self.decode_pci_port(port) {
            // Config address register (0xCF8)
            PciHostPort::ConfigAddress => self.pci_conf_addr.bus_bits(),
            // Config data register (0xCFC-0xCFF)
            PciHostPort::ConfigData(lane) => {
                let Some(target) = self
                    .pci_conf_addr
                    .target(lane, self.pci_bridge.uses_qemu_config())
                else {
                    return u32::MAX;
                };
                self.pci_device_read(target.device, ConfigAccess::new(target.offset, width))
                    .bus_bits()
            }
            // APM + ELCR + CPU reset ports → PIIX3
            PciHostPort::Piix3 => self.pci2isa.read(port),
            PciHostPort::BusMaster => self.ide.bus_master.bmdma_read(port, width.bytes()),
            PciHostPort::Unclaimed => 0xFFFF_FFFF,
        }
    }

    /// Dispatch a PCI config read to the correct device by devfunc.
    /// Bochs: DEV_pci_rd_memtype() routing in devices.cc
    fn pci_device_read(&self, devfunc: DevFn, access: ConfigAccess) -> ConfigRead {
        match devfunc {
            // i440FX host bridge
            BxPciBridge::DEVFUNC => self.pci_bridge.pci_read(access),
            // PIIX3 PCI-to-ISA bridge
            BxPiix3::DEVFUNC => self.pci2isa.pci_read(access),
            // PIIX3 IDE controller
            BxPciIde::DEVFUNC => self.ide.bus_master.pci_read(access),
            // PIIX4 ACPI controller
            BxAcpiCtrl::DEVFUNC => self.acpi.pci_read(access),
            // PCI VGA (returns 0xFFFFFFFF itself when pci_vga is off)
            VgaCard::<StdVga>::DEVFUNC => self.vga.pci_read(access),
            // Unpopulated devfunc: enumeration reads all-ones
            _ => ConfigRead::Unclaimed,
        }
    }

    /// Relocate PCI IDE BM-DMA I/O ports to the currently programmed BAR4.
    fn register_pci_ide_bmdma_ports(&mut self, io: &mut BxDevicesC) {
        let old_base = self.bmdma_ports_base;
        let new_base = bar_ports(self.ide.bus_master.bmdma_base);
        if old_base == new_base {
            return;
        }
        if let Some(old_base) = old_base {
            for offset in 0..BMDMA_PORT_COUNT {
                if self.ide.bus_master.bmdma_io_mask(offset as u8) != 0 {
                    if let Some(port) = window_port(old_base, offset) {
                        io.unregister_io_handler(port);
                    }
                }
            }
        }
        if let Some(new_base) = new_base {
            for offset in 0..BMDMA_PORT_COUNT {
                let mask = self.ide.bus_master.bmdma_io_mask(offset as u8);
                if mask != 0 {
                    let Some(port) = window_port(new_base, offset) else {
                        continue;
                    };
                    // The bus-master window registers to the PCI slot, not a
                    // slot of its own: `pci_io_read`/`pci_write` recognise it
                    // by range against the live BAR4 value, which keeps the
                    // routing correct even between a BAR write and the
                    // re-registration below. Bochs gives `bx_pci_ide_c` its own
                    // handler instead, so a dedicated slot is the more faithful
                    // shape — it needs the stale-registration window closed
                    // first, which is why it is not one yet.
                    io.register_io_handler(DevSlot::PCI, port, "PCI IDE BM-DMA", mask);
                }
            }
        }
        self.bmdma_ports_base = new_base;
        tracing::debug!(
            "PCI IDE BM-DMA ports relocated {:#06x} -> {:#06x}",
            bar_ports_code(old_base),
            bar_ports_code(new_base)
        );
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn validate_qemu_ide_bar(
        &self,
        io: &BxDevicesC,
        base: Option<IoPort>,
    ) -> core::result::Result<(), crate::qemu_state::IdeRestoreFault> {
        use crate::qemu_state::IdeRestoreFault;

        if self.pending.contains(PendingPlatformWork::PCI_IDE_BAR4) {
            return Err(IdeRestoreFault::DestinationBusy);
        }
        if let Some(base) = base {
            for offset in 0..BMDMA_PORT_COUNT {
                let port = base
                    .checked_add(offset)
                    .ok_or(IdeRestoreFault::BarPortRange(base))?;
                let index = usize::from(port.get());
                let owned = self.bmdma_ports_base == Some(base)
                    && self.ide.bus_master.bmdma_io_mask(offset as u8) != 0;
                for slot in [io.read_handlers[index].slot, io.write_handlers[index].slot] {
                    if slot != DevSlot::NONE && !(owned && slot == DevSlot::PCI) {
                        return Err(IdeRestoreFault::BarPortOccupied(port));
                    }
                }
            }
        }
        Ok(())
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn commit_qemu_ide_bar(
        &mut self,
        io: &mut BxDevicesC,
        base: Option<IoPort>,
        config: &[u8; 256],
    ) {
        if !self.ide.bus_master.qemu_mode() {
            // Unregister the old BAR using its original port widths, even
            // when both profiles place the BAR at the same address.
            self.ide.bus_master.bmdma_base = 0;
            self.register_pci_ide_bmdma_ports(io);
        }
        self.ide.bus_master.activate_qemu_config(config);
        self.ide.bus_master.bmdma_base = base.map_or(0, |port| u32::from(port.get()));
        self.register_pci_ide_bmdma_ports(io);
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn validate_qemu_pm_ports(
        &self,
        io: &BxDevicesC,
        pm: Option<IoPort>,
        smbus: Option<IoPort>,
    ) -> core::result::Result<(), crate::qemu_state::PmRestoreFault> {
        use super::acpi::{
            QEMU_CPU_HOTPLUG_BASE, QEMU_CPU_HOTPLUG_PORT_COUNT, QEMU_GPE_BASE, QEMU_GPE_PORT_COUNT,
        };
        use crate::qemu_state::PmRestoreFault;

        if self.acpi.uses_qemu_pm()
            || self.pm_ports_base.is_some()
            || self.sm_ports_base.is_some()
            || self
                .pending
                .intersects(PendingPlatformWork::ACPI_PM_PORTS | PendingPlatformWork::ACPI_SM_PORTS)
        {
            return Err(PmRestoreFault::DestinationBusy);
        }
        let windows = [
            (pm, ACPI_PM_PORT_COUNT),
            (smbus, QEMU_ACPI_SM_PORT_COUNT),
            (Some(QEMU_GPE_BASE), QEMU_GPE_PORT_COUNT),
            (Some(QEMU_CPU_HOTPLUG_BASE), QEMU_CPU_HOTPLUG_PORT_COUNT),
        ];
        for (window, &(base, width)) in windows.iter().enumerate() {
            let Some(base) = base else {
                continue;
            };
            for offset in 0..width {
                let port = base
                    .checked_add(offset)
                    .ok_or(PmRestoreFault::PortWindowRange(base))?;
                let index = usize::from(port.get());
                let overlaps = windows[..window].iter().any(|&(earlier, size)| {
                    earlier.is_some_and(|earlier| port.offset_from(earlier) < size)
                });
                if overlaps
                    || io.read_handlers[index].slot != DevSlot::NONE
                    || io.write_handlers[index].slot != DevSlot::NONE
                {
                    return Err(PmRestoreFault::PortOccupied(port));
                }
            }
        }
        Ok(())
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn commit_qemu_pm_ports(
        &mut self,
        io: &mut BxDevicesC,
        pm: Option<IoPort>,
        smbus: Option<IoPort>,
    ) {
        use super::acpi::{QEMU_CPU_HOTPLUG_BASE, QEMU_CPU_HOTPLUG_PORT_COUNT, QEMU_GPE_BASE};

        self.acpi.pm_base = pm.map_or(0, |port| u32::from(port.get()));
        self.acpi.sm_base = smbus.map_or(0, |port| u32::from(port.get()));
        self.relocate_acpi_pm_ports(io);
        self.relocate_acpi_sm_ports(io);
        for (offset, mask) in [7, 3, 3, 1].into_iter().enumerate() {
            if let Some(port) = window_port(QEMU_GPE_BASE, offset as u16) {
                io.register_io_handler(DevSlot::ACPI, port, "ACPI GPE", mask);
            }
        }
        for offset in 0..QEMU_CPU_HOTPLUG_PORT_COUNT {
            if let Some(port) = window_port(QEMU_CPU_HOTPLUG_BASE, offset) {
                io.register_io_handler(DevSlot::ACPI, port, "ACPI CPU hotplug", 7);
            }
        }
    }

    fn relocate_acpi_pm_ports(&mut self, io: &mut BxDevicesC) {
        let old_base = self.pm_ports_base;
        let new_base = bar_ports(self.acpi.pm_base);
        if old_base == new_base {
            return;
        }
        if let Some(old_base) = old_base {
            for offset in 0..ACPI_PM_PORT_COUNT {
                if self.acpi.pm_io_mask(offset as u8) != 0 {
                    if let Some(port) = window_port(old_base, offset) {
                        io.unregister_io_handler(port);
                    }
                }
            }
        }
        self.acpi.pm_ports_registered = false;
        self.pm_ports_base = None;
        if new_base.is_some() {
            self.register_acpi_pm_ports(io);
        }
    }

    fn relocate_acpi_sm_ports(&mut self, io: &mut BxDevicesC) {
        let old_base = self.sm_ports_base;
        let new_base = bar_ports(self.acpi.sm_base);
        if old_base == new_base {
            return;
        }
        if let Some(old_base) = old_base {
            for offset in 0..self.acpi_sm_port_count() {
                if self.acpi.sm_io_mask(offset as u8) != 0 {
                    if let Some(port) = window_port(old_base, offset) {
                        io.unregister_io_handler(port);
                    }
                }
            }
        }
        self.acpi.sm_ports_registered = false;
        self.sm_ports_base = None;
        if new_base.is_some() {
            self.register_acpi_sm_ports(io);
        }
    }

    /// Refuse guest BAR assignments that would shadow host-mounted devices.
    fn refuse_external_bar_conflicts(&mut self, external: &MmioRegistry) {
        use rusty_box_devices::display::vga::PCI_VGA_MMIO_SIZE;

        if external.is_empty() {
            return;
        }
        let overlaps = |(_, base), size| {
            base != 0 && external.overlaps_window(BxPhyAddress::new(u64::from(base)), size)
        };
        if self
            .vga
            .peek_pending_lfb_relocate()
            .is_some_and(|request| overlaps(request, u64::from(self.vga.lfb_size())))
        {
            self.vga.refuse_pending_lfb_relocate();
        }
        if self
            .vga
            .peek_pending_mmio_relocate()
            .is_some_and(|request| overlaps(request, u64::from(PCI_VGA_MMIO_SIZE)))
        {
            self.vga.refuse_pending_mmio_relocate();
        }
    }

    /// Apply every queued PCI/memory effect in Bochs-observable order.
    ///
    /// Each producer flag is cleared only after its operation succeeds. A
    /// failed VGA relocation therefore retains both the committed old mapping
    /// and the pending BAR request.
    pub(crate) fn apply_pending_machine_boundary(
        &mut self,
        io: &mut BxDevicesC,
        mem: &mut crate::memory::BxMemC,
        external: &MmioRegistry,
    ) -> Result<MachineBoundaryEffects> {
        let mut effects = MachineBoundaryEffects::default();

        // Every arm clears its item only AFTER the work has succeeded. A
        // relocation can fail — a target range may already be claimed — and
        // the caller retries the boundary, so clearing first would drop the
        // request and leave the guest's BAR write silently unhonoured.
        if self.pending.contains(PendingPlatformWork::PCI_IDE_BAR4) {
            self.register_pci_ide_bmdma_ports(io);
            self.pending.remove(PendingPlatformWork::PCI_IDE_BAR4);
        }
        if self.pending.contains(PendingPlatformWork::ACPI_PM_PORTS) {
            self.relocate_acpi_pm_ports(io);
            self.pending.remove(PendingPlatformWork::ACPI_PM_PORTS);
        }
        if self.pending.contains(PendingPlatformWork::ACPI_SM_PORTS) {
            self.relocate_acpi_sm_ports(io);
            self.pending.remove(PendingPlatformWork::ACPI_SM_PORTS);
        }
        if self.pending.contains(PendingPlatformWork::PAM) {
            let effect = self.pci_bridge.shadow_ram_effect();
            self.apply_chipset_effect(effect, mem)?;
            self.pending.remove(PendingPlatformWork::PAM);
            effects.memory_mapping_changed = true;
        }
        if self.pending.contains(PendingPlatformWork::SMRAM) {
            let effect = self.pci_bridge.smram_effect();
            self.apply_chipset_effect(effect, mem)?;
            self.pending.remove(PendingPlatformWork::SMRAM);
            effects.memory_mapping_changed = true;
        }
        if self.pending.contains(PendingPlatformWork::BIOS_WRITE) {
            let effect = self.pci2isa.bios_rom_effect();
            self.apply_chipset_effect(effect, mem)?;
            self.pending.remove(PendingPlatformWork::BIOS_WRITE);
            effects.memory_mapping_changed = true;
        }
        if self.pending.contains(PendingPlatformWork::IOAPIC_ENABLE) {
            // Only flag a memory-map change when the IOAPIC MMIO window was
            // actually (un)registered or moved.
            let effect = self.pci2isa.ioapic_enable_effect();
            if self.apply_chipset_effect(effect, mem)? {
                effects.memory_mapping_changed = true;
            }
            self.pending.remove(PendingPlatformWork::IOAPIC_ENABLE);
        }
        if let Some(enabled) = self.bios_1meg_access_pending.take() {
            // Tracked-but-inert bitmask (Bochs logs "not supported"), so no
            // memory_mapping_changed.
            self.apply_chipset_effect(ChipsetEffect::BiosRom1Meg(enabled), mem)?;
        }
        if self.pending.contains(PendingPlatformWork::VGA_BARS) {
            self.refuse_external_bar_conflicts(external);
            effects.memory_mapping_changed |= self.reregister_vga_bars(mem)?;
            self.pending.remove(PendingPlatformWork::VGA_BARS);
        }

        Ok(effects)
    }

    /// Carry out one [`ChipsetEffect`] against the machine.
    ///
    /// The single place a chipset request becomes a change to memory or another
    /// device. Devices describe what they want; this performs it, so no device
    /// holds the memory bus. Returns whether the physical memory map moved, so
    /// the caller can invalidate CPU caches over the affected pages.
    fn apply_chipset_effect(
        &mut self,
        effect: ChipsetEffect,
        mem: &mut crate::memory::BxMemC,
    ) -> Result<bool> {
        match effect {
            // Bochs pci.cc reset()/pci_write_handler: DEV_mem_set_memory_type
            // per PAM area.
            ChipsetEffect::ShadowRam(areas) => {
                for (area, [readable, writable]) in areas.iter().enumerate() {
                    mem.set_memory_type(area, 0, *readable);
                    mem.set_memory_type(area, 1, *writable);
                }
                Ok(true)
            }
            // Bochs pci.cc smram_control.
            ChipsetEffect::Smram(SmramControl::Disable) => {
                mem.disable_smram();
                Ok(true)
            }
            ChipsetEffect::Smram(SmramControl::Enable { dopen, dcls }) => {
                mem.enable_smram(dopen, dcls);
                Ok(true)
            }
            // Bochs pci2isa.cc case 0x4e: DEV_mem_set_bios_write() +
            // DEV_mem_set_bios_rom_access().
            ChipsetEffect::BiosRom {
                write_enabled,
                lower,
                extended,
            } => {
                mem.set_bios_write_enabled(write_enabled);
                mem.set_bios_rom_access(crate::memory::BIOS_ROM_LOWER, lower);
                mem.set_bios_rom_access(crate::memory::BIOS_ROM_EXTENDED, extended);
                Ok(true)
            }
            ChipsetEffect::BiosRom1Meg(enabled) => {
                mem.set_bios_rom_access(crate::memory::BIOS_ROM_1MEG, enabled);
                Ok(false)
            }
            // Bochs pci2isa.cc cases 0x4f/0x80: DEV_ioapic_set_enabled().
            ChipsetEffect::IoApicEnable {
                enabled,
                base_offset,
            } => self
                .irq
                .ioapic_mut()
                .set_enabled_with_mem(enabled, base_offset, mem),
            // Bochs DEV_cmos_set_reg — one device storing into another.
            ChipsetEffect::CmosByte { index, value } => {
                match self.cmos.ram.get_mut(usize::from(index)) {
                    Some(byte) => *byte = value,
                    None => tracing::error!("CMOS index {index:#x} is out of range"),
                }
                Ok(false)
            }
        }
    }

    /// Transactionally relocate both VGA PCI memory BARs.
    fn reregister_vga_bars(&mut self, mem: &mut crate::memory::BxMemC) -> Result<bool> {
        use rusty_box_devices::display::vga::{PCI_VGA_MMIO_SIZE, VgaWindow};
        let mut changed = false;

        if let Some((old_base, new_base)) = self.vga.peek_pending_lfb_relocate() {
            let device_id = DevSlot::VGA.mmio_window_token(VgaWindow::Lfb.id());
            let size = u64::from(self.vga.lfb_size());
            let old_range = bar_window(old_base, size);
            let new_range = bar_window(new_base, size);
            mem.relocate_memory_handlers(device_id, old_range, new_range)?;
            self.vga.commit_pending_lfb_relocate();
            changed = old_base != new_base;
            tracing::info!("VGA LFB relocated {old_base:#010x} -> {new_base:#010x}");
        }

        if let Some((old_base, new_base)) = self.vga.peek_pending_mmio_relocate() {
            let device_id = DevSlot::VGA.mmio_window_token(VgaWindow::Registers.id());
            let size = u64::from(PCI_VGA_MMIO_SIZE);
            let old_range = bar_window(old_base, size);
            let new_range = bar_window(new_base, size);
            mem.relocate_memory_handlers(device_id, old_range, new_range)?;
            self.vga.commit_pending_mmio_relocate();
            changed |= old_base != new_base;
            tracing::info!("VGA MMIO relocated {old_base:#010x} -> {new_base:#010x}");
        }

        Ok(changed)
    }

    /// BM-DMA timer — walks the PRD table and pumps data between the drive
    /// and guest RAM. Bochs pci_ide.cc `bx_pci_ide_c::timer()`.
    ///
    /// Bochs transfers directly between the drive and the channel bounce
    /// buffer; here each sector passes through a small stack buffer because
    /// the drive callbacks need `&mut BxPciIde` (abort/IRQ paths) while the
    /// bounce buffer also lives in `BxPciIde::bmdma[channel]`.
    pub(crate) fn pci_ide_timer<'c>(
        &mut self,
        channel: usize,
        pcs: &mut crate::pc_system::BxPcSystemC,
        mem: &mut crate::memory::BxMemC,
    ) {
        if channel >= 2 {
            return;
        }
        let DeviceManager {
            ref mut ide,
            ref mut irq,
            ..
        } = *self;
        let (harddrv, pci_ide, ide_scratch) = ide.split();

        #[cfg(feature = "qemu-state")]
        if pci_ide.qemu_mode() {
            super::qemu_dma::service_dma(channel, harddrv, pci_ide, irq, mem);
            return;
        }

        // Bochs pci_ide.cc timer: engine stopped or no PRD — nothing to do.
        if (pci_ide.bmdma[channel].status & 0x01) == 0 || pci_ide.bmdma[channel].prd_current == 0 {
            return;
        }
        let timer_index = match pci_ide.bmdma[channel].timer_index {
            Some(index) => index,
            None => {
                tracing::error!("BM-DMA ch={channel}: timer fired without a registered handle");
                return;
            }
        };
        // Bochs pci_ide.cc timer: READ DMA waits for the drive's data_ready
        // handshake (bmdma_start_transfer), re-polling at 1 us.
        if pci_ide.bmdma[channel].cmd_rwcon && !pci_ide.bmdma[channel].data_ready {
            if let Err(error) = pcs.activate_timer_usec(timer_index, 1, Repeat::Once) {
                tracing::error!("BM-DMA ch={channel}: data-ready re-arm failed: {error:?}");
            }
            return;
        }

        // Fetch the current PRD entry (8 bytes: physical addr, size) from
        // guest RAM. Bochs pci_ide.cc timer: DEV_MEM_READ_PHYSICAL.
        let (prd_addr, prd_size_raw) = read_bmdma_prd(mem, pci_ide.bmdma[channel].prd_current);
        let mut size = (prd_size_raw & 0xFFFE) as usize;
        if size == 0 {
            size = 0x10000;
        }

        if pci_ide.bmdma[channel].cmd_rwcon {
            // READ DMA: drive -> bounce buffer -> guest RAM (pci_ide.cc timer)
            tracing::trace!("BM-DMA read ch={channel} addr={prd_addr:#010x} size={size:#x}");
            let buffered = pci_ide.bmdma[channel].buffer_top - pci_ide.bmdma[channel].buffer_idx;
            let mut count = size as i64 - buffered as i64;
            while count > 0 {
                let mut sector_size = count as u32;
                if harddrv.bmdma_read_sector(
                    channel as u8,
                    ide_scratch,
                    &mut sector_size,
                    irq,
                    pci_ide,
                ) {
                    let top = pci_ide.bmdma[channel].buffer_top;
                    let len = (sector_size as usize).min(ide_scratch.len());
                    let end = (top + len).min(pci_ide.bmdma[channel].buffer.len());
                    pci_ide.bmdma[channel].buffer[top..end]
                        .copy_from_slice(&ide_scratch[..end - top]);
                    pci_ide.bmdma[channel].buffer_top = end;
                    count -= sector_size as i64;
                } else {
                    break;
                }
            }
            if count > 0 {
                // Drive ran dry mid-PRD: abort (pci_ide.cc timer).
                harddrv.bmdma_complete(channel as u8, irq, pci_ide);
                return;
            }
            let idx = pci_ide.bmdma[channel].buffer_idx;
            let end = (idx + size).min(pci_ide.bmdma[channel].buffer.len());
            let payload = &pci_ide.bmdma[channel].buffer[idx..end];
            match mem.write_ram(BxPhyAddress::new(u64::from(prd_addr)), payload) {
                Ok(copied) if copied == payload.len() => {
                    pci_ide.bmdma[channel].buffer_idx = end;
                }
                Ok(copied) => {
                    tracing::error!(
                        "BM-DMA read ch={channel}: guest write accepted {copied}/{} bytes",
                        payload.len()
                    );
                    harddrv.bmdma_abort(channel as u8, irq, pci_ide);
                    return;
                }
                Err(error) => {
                    tracing::error!("BM-DMA read ch={channel}: guest write failed: {error:?}");
                    harddrv.bmdma_abort(channel as u8, irq, pci_ide);
                    return;
                }
            }
        } else {
            // WRITE DMA: guest RAM -> bounce buffer -> drive (pci_ide.cc timer)
            tracing::trace!("BM-DMA write ch={channel} addr={prd_addr:#010x} size={size:#x}");
            let top = pci_ide.bmdma[channel].buffer_top;
            let end = (top + size).min(pci_ide.bmdma[channel].buffer.len());
            let guest_buffer = &mut pci_ide.bmdma[channel].buffer[top..end];
            guest_buffer.fill(0);
            let copied = match mem.read_ram(BxPhyAddress::new(u64::from(prd_addr)), guest_buffer) {
                Ok(copied) => copied,
                Err(error) => {
                    tracing::error!("BM-DMA write ch={channel}: guest read failed: {error:?}");
                    0
                }
            };
            // Guest PRD holes/out-of-range tails are deterministic zeroes.
            guest_buffer[copied..].fill(0);
            pci_ide.bmdma[channel].buffer_top = end;

            let mut count =
                (pci_ide.bmdma[channel].buffer_top - pci_ide.bmdma[channel].buffer_idx) as i64;
            while count > 511 {
                let idx = pci_ide.bmdma[channel].buffer_idx;
                ide_scratch[..512].copy_from_slice(&pci_ide.bmdma[channel].buffer[idx..idx + 512]);
                if harddrv.bmdma_write_sector(channel as u8, &ide_scratch[..512], irq, pci_ide) {
                    pci_ide.bmdma[channel].buffer_idx += 512;
                    count -= 512;
                } else {
                    break;
                }
            }
            if count >= 512 {
                // Drive refused a sector mid-PRD: abort (pci_ide.cc timer).
                harddrv.bmdma_complete(channel as u8, irq, pci_ide);
                return;
            }
        }

        if prd_size_raw & 0x8000_0000 != 0 {
            // End of PRD table: transfer done (pci_ide.cc timer).
            pci_ide.bmdma[channel].status &= !0x01;
            pci_ide.bmdma[channel].status |= 0x04;
            pci_ide.bmdma[channel].prd_current = 0;
            harddrv.bmdma_complete(channel as u8, irq, pci_ide);
        } else {
            // Compact residue to the buffer start and move to the next PRD
            // (pci_ide.cc timer: memmove + prd_current += 8 + re-arm).
            let idx = pci_ide.bmdma[channel].buffer_idx;
            let top = pci_ide.bmdma[channel].buffer_top;
            let residue = top - idx;
            if residue > 0 {
                pci_ide.bmdma[channel].buffer.copy_within(idx..top, 0);
            }
            pci_ide.bmdma[channel].buffer_top = residue;
            pci_ide.bmdma[channel].buffer_idx = 0;
            pci_ide.bmdma[channel].prd_current += 8;
            let (_, next_size_raw) = read_bmdma_prd(mem, pci_ide.bmdma[channel].prd_current);
            let mut next_size = next_size_raw & 0xFFFE;
            if next_size == 0 {
                next_size = 0x10000;
            }
            if let Err(error) =
                pcs.activate_timer_usec(timer_index, (next_size >> 4) | 0x10, Repeat::Once)
            {
                tracing::error!("BM-DMA ch={channel}: next-PRD re-arm failed: {error:?}");
            }
        }
    }

    /// Check if an interrupt is pending
    pub fn has_interrupt(&self) -> bool {
        self.irq.int_pin_asserted()
    }

    /// Acknowledge interrupt and get vector
    pub fn iac(&mut self) -> u8 {
        self.irq.acknowledge()
    }

    /// Get A20 state from keyboard controller
    pub fn get_a20_from_keyboard(&self) -> bool {
        self.keyboard.get_a20_enabled()
    }

    #[cfg(feature = "alloc")]
    /// Get PIC diagnostic string
    pub fn pic_diag(&self) -> String {
        let pic = self.irq.pic();
        format!(
            "ISR={:#04x} IRR={:#04x} IMR={:#04x} int_pin={} irq_in[0]={} master_offset={:#04x} slave_offset={:#04x} master_auto_eoi={} slave_auto_eoi={} master_edge_level={:#04x} slave_edge_level={:#04x}",
            pic.master.isr,
            pic.master.irr,
            pic.master.imr,
            pic.master.int_pin,
            pic.master.irq_in[0],
            pic.master.interrupt_offset,
            pic.slave.interrupt_offset,
            pic.master.auto_eoi,
            pic.slave.auto_eoi,
            pic.master.edge_level,
            pic.slave.edge_level,
        )
    }

    /// Drain serial port TX output for diagnostics
    pub fn drain_serial_tx(&mut self, port_index: usize) -> SerialTxDrain<'_> {
        self.serial.drain_tx_output(port_index)
    }

    /// Get keyboard diagnostic info
    pub fn kbd_diag(&self) -> (u64, u8, bool, bool, bool, bool) {
        (
            self.keyboard.diag_port60_read_count,
            self.keyboard.diag_port60_last_value,
            self.keyboard.kbd_controller.kbd_clock_enabled,
            self.keyboard.kbd_internal_buffer.scanning_enabled,
            self.keyboard.kbd_controller.scancodes_translate,
            self.keyboard.kbd_controller.outb,
        )
    }

    #[cfg(feature = "alloc")]
    /// Get ATA controller diagnostic string
    pub fn ata_diag(&self) -> String {
        self.ide.drives.diag_string()
    }

    #[cfg(feature = "alloc")]
    /// Get full interrupt chain diagnostic summary (for end-of-run reporting)
    pub fn interrupt_chain_diag(&self) -> String {
        let c0 = &self.pit.counters[0];
        let pic = self.irq.pic();
        format!(
            "PIT: pit_fires={} irq0_latched={} irq0_already_high={}\n\
             PIT counter0: mode={:?} inlatch={} count={} count_written={} gate={} output={} first_pass={}\n\
             PIC master: ISR={:#04x} IRR={:#04x} IMR={:#04x} int_pin={} irq_in[0..8]=[{},{},{},{},{},{},{},{}]\n\
             PIC slave:  ISR={:#04x} IRR={:#04x} IMR={:#04x} int_pin={} irq_in[0..8]=[{},{},{},{},{},{},{},{}]\n\
             PIC master_offset={:#04x} slave_offset={:#04x}\n\
             IAC calls={} vector_hist[0x20]={} vector_hist[0x21]={} vector_hist[0x08]={} vector_hist[0x2E]={}",
            self.pit.diag_fires,
            self.pit.diag_irq0_latched,
            self.pit.diag_irq0_already_high,
            c0.mode,
            c0.inlatch,
            c0.count,
            c0.count_written,
            c0.gate,
            c0.output,
            c0.first_pass,
            pic.master.isr,
            pic.master.irr,
            pic.master.imr,
            pic.master.int_pin,
            pic.master.irq_in[0],
            pic.master.irq_in[1],
            pic.master.irq_in[2],
            pic.master.irq_in[3],
            pic.master.irq_in[4],
            pic.master.irq_in[5],
            pic.master.irq_in[6],
            pic.master.irq_in[7],
            pic.slave.isr,
            pic.slave.irr,
            pic.slave.imr,
            pic.slave.int_pin,
            pic.slave.irq_in[0],
            pic.slave.irq_in[1],
            pic.slave.irq_in[2],
            pic.slave.irq_in[3],
            pic.slave.irq_in[4],
            pic.slave.irq_in[5],
            pic.slave.irq_in[6],
            pic.slave.irq_in[7],
            pic.master.interrupt_offset,
            pic.slave.interrupt_offset,
            self.irq.acknowledge_count(),
            self.irq.vectors_acknowledged(0x20),
            self.irq.vectors_acknowledged(0x21),
            self.irq.vectors_acknowledged(0x08),
            self.irq.vectors_acknowledged(0x2E),
        )
    }

    pub(crate) fn advance_realtime(&mut self, usec: u32) {
        self.pit.advance_realtime(usec);
        self.acpi.advance_realtime(usec);
    }

    /// The VGA's clock now, in microseconds: supplied time under
    /// `clock: sync=realtime`, and `machine_usec` — the machine's own reading,
    /// which only a caller holding the scheduler can take — otherwise. Bochs
    /// vgacore.cc reads `bx_virt_timer.time_usec(vsync_realtime)` for both the
    /// retrace waveform and its vertical timer, so both go through here.
    pub(crate) fn vga_clock_usec(&self, machine_usec: u64) -> u64 {
        match self.access_clock_for(DevSlot::VGA) {
            wiring::AccessClock::Machine => machine_usec,
            wiring::AccessClock::SuppliedMicros(usec) => usec,
        }
    }

    /// VGA shares the ACPI elapsed clock so both resume at the same instant
    /// after a restore. Other slots receive the machine clock.
    pub(crate) fn access_clock_for(&self, slot: DevSlot) -> wiring::AccessClock {
        if slot == DevSlot::VGA {
            if let Some(usec) = self.acpi.realtime_usec() {
                return wiring::AccessClock::SuppliedMicros(usec);
            }
        }
        wiring::AccessClock::Machine
    }

    /// Bind `slot` to the device that owns it, together with the machine parts
    /// its context is built from.
    ///
    /// `None` means the slot has no device-API device behind it — either it is
    /// unclaimed, or it belongs to a device still on the legacy dispatch path.
    /// This is the sole statement of which slots are on the device API; the
    /// legacy dispatch answers exactly the complement.
    ///
    /// The interrupt controller comes out alongside the device because every
    /// context needs it and it lives in this same struct; returning both from
    /// one place is what lets the caller build a context without knowing which
    /// field the device came from.
    ///
    /// Each arm also snapshots the scheduler handles its device may arm during
    /// the access. Those handles live on the device, which is mutably borrowed
    /// for the duration of its call, so the bus reads them here and hands them
    /// to the timer service instead — see [`wiring::TimerHandles`]. Reading
    /// them per arm rather than up front keeps the cost off the slots that do
    /// not bind, which is most accesses.
    pub(crate) fn bind_pio(&mut self, slot: DevSlot, port: IoPort) -> Option<PioBinding<'_>> {
        let clock = self.access_clock_for(slot);
        let Self {
            ref mut irq,
            ref mut pit,
            ref mut cmos,
            ref mut keyboard,
            #[cfg(feature = "qemu-state")]
            ref mut floppy,
            ref mut acpi,
            ref mut serial,
            ref mut vga,
            ..
        } = *self;
        let mut handles = wiring::TimerHandles::default();
        let device = match slot {
            DevSlot::SERIAL => {
                if let Some(index) = serial.port_index_for_address(port) {
                    handles.set(
                        BxSerialC::fifo_timer_local(index),
                        serial.fifo_timer_handle(index),
                    );
                    handles.set(
                        BxSerialC::tx_timer_local(index),
                        serial.tx_timer_handle(index),
                    );
                }
                PioTarget::Serial(serial)
            }
            DevSlot::ACPI => {
                handles.set(BxAcpiCtrl::OVERFLOW_TIMER_LOCAL, acpi.overflow_timer_handle);
                PioTarget::Acpi(acpi)
            }
            DevSlot::CMOS => {
                handles.set(BxCmosC::PERIODIC_TIMER_LOCAL, cmos.periodic_timer_handle);
                handles.set(
                    BxCmosC::ONE_SECOND_TIMER_LOCAL,
                    cmos.one_second_timer_handle,
                );
                handles.set(BxCmosC::UIP_TIMER_LOCAL, cmos.uip_timer_handle);
                PioTarget::Cmos(cmos)
            }
            DevSlot::PIT => {
                handles.set(BxPitC::EVENT_TIMER_LOCAL, pit.timer_handle);
                PioTarget::Pit(pit)
            }
            // The 8042's timer is continuous and registered by the machine, so
            // the device never arms it itself and its context carries none.
            DevSlot::KEYBOARD => PioTarget::Keyboard(keyboard),
            #[cfg(feature = "qemu-state")]
            DevSlot::FLOPPY => {
                handles.set(
                    super::floppy::FloppyController::RESULT_TIMER_LOCAL,
                    floppy.timer_handle,
                );
                PioTarget::Floppy(floppy)
            }
            // The VGA's vertical-retrace timer is likewise machine-owned and
            // re-armed at the scheduler boundary from the CRTC timing, so a
            // port write never arms it from in here.
            DevSlot::VGA => PioTarget::Vga(vga),
            _ => return None,
        };
        Some(PioBinding {
            device,
            irq,
            handles,
            clock,
        })
    }

    /// Bind `slot` to the device behind its memory-mapped range.
    ///
    /// The memory counterpart of [`Self::bind_pio`], and the sole statement of
    /// which slots answer a physical address. It carries the same interrupt
    /// controller and timer slots, because Bochs devices reached through memory
    /// drive both from inside the access — hpet.cc arms a comparator and raises
    /// its interrupt within the write that programmed it.
    ///
    /// The I/O APIC is deliberately absent: it is part of the interrupt fabric,
    /// so it cannot be handed a device context built over the fabric that holds
    /// it. Its window is answered by [`IrqFabric::mmio_write`] instead, the way
    /// the 8259's ports are — an interrupt controller is not a device on the
    /// bus it implements.
    pub(crate) fn bind_mmio(&mut self, slot: DevSlot) -> Option<MmioBinding<'_>> {
        let clock = self.access_clock_for(slot);
        let Self {
            ref mut irq,
            ref mut vga,
            ref mut hpet,
            ..
        } = *self;
        let handles = wiring::TimerHandles::default();
        let device = match slot {
            DevSlot::VGA => MmioTarget::Vga(vga),
            DevSlot::HPET => MmioTarget::Hpet(hpet),
            _ => return None,
        };
        Some(MmioBinding {
            device,
            irq,
            handles,
            clock,
        })
    }

    /// Apply the chipset effects devices raised during a port dispatch.
    ///
    /// Drained on the same schedule as the interrupt and DMA latches. Only
    /// effects a device can raise from inside a port access land here; the
    /// memory-routing ones are deferred to the machine boundary, where memory
    /// is borrowable, and drained by `apply_machine_boundary`.
    #[inline]
    pub(crate) fn apply_dispatch_effects(&mut self) {
        if let Some(ChipsetEffect::CmosByte { index, value }) = self.acpi.take_pending_effect() {
            match self.cmos.ram.get_mut(usize::from(index)) {
                Some(byte) => *byte = value,
                None => tracing::error!("CMOS index {index:#x} is out of range"),
            }
        }
    }

    // ─── Dispatch methods called from BxDevicesC via DevSlot ───

    /// Port 92h read dispatch (System Control Port)
    pub(crate) fn port92_read(&self, _port: IoPort, _io_len: u8) -> u32 {
        self.port92.read() as u32
    }

    /// Port 92h write dispatch (System Control Port)
    pub(crate) fn port92_write(&mut self, _port: IoPort, value: u32, _io_len: u8) {
        self.port92.write(value as u8);
    }

    /// PCI I/O read dispatch
    pub(crate) fn pci_read(&self, port: IoPort, width: IoLen) -> u32 {
        self.pci_io_read(port, width)
    }

    /// PCI I/O write dispatch
    pub(crate) fn pci_write(&mut self, port: IoPort, value: u32, width: IoLen) {
        let io_len = width.bytes();
        match self.decode_pci_port(port) {
            PciHostPort::ConfigAddress => {
                if !self.pci_bridge.uses_qemu_config() || io_len == 4 {
                    self.pci_conf_addr = PciConfigAddress::from_bus(value);
                }
            }
            PciHostPort::ConfigData(lane) => {
                let Some(target) = self
                    .pci_conf_addr
                    .target(lane, self.pci_bridge.uses_qemu_config())
                else {
                    return;
                };
                let write = ConfigWrite {
                    offset: target.offset,
                    value: ConfigValue::from_bus(value, width),
                };
                // Bochs devices.cc pci_write_handler_common: gate on the
                // write's STARTING offset only (pci_write_common_gate), then
                // dispatch the (possibly 0x3C-clamped) write to the target
                // device's pci_write exactly once, for every devfunc.
                match target.device {
                    BxPciBridge::DEVFUNC => {
                        let effects = if self.pci_bridge.uses_qemu_config() {
                            Some(self.pci_bridge.pci_write(write.offset, write.value))
                        } else {
                            pci_config_write(&mut self.pci_bridge, write)
                        };
                        if let Some(effects) = effects {
                            if effects.pam_changed {
                                self.pending.insert(PendingPlatformWork::PAM);
                            }
                            if effects.smram_changed {
                                self.pending.insert(PendingPlatformWork::SMRAM);
                            }
                        }
                    }
                    BxPiix3::DEVFUNC => {
                        let effects = if self.pci2isa.uses_qemu_config() {
                            Some(self.pci2isa.pci_write(write.offset, write.value))
                        } else {
                            pci_config_write(&mut self.pci2isa, write)
                        };
                        if let Some(effects) = effects {
                            if effects.bios_write_changed {
                                self.pending.insert(PendingPlatformWork::BIOS_WRITE);
                            }
                            if effects.ioapic_enable_changed {
                                self.pending.insert(PendingPlatformWork::IOAPIC_ENABLE);
                            }
                            if let Some(v) = effects.bios_1meg_access {
                                self.bios_1meg_access_pending = Some(v);
                            }
                        }
                    }
                    BxPciIde::DEVFUNC => {
                        let effects = pci_config_write(&mut self.ide.bus_master, write);
                        if let Some(effects) = effects {
                            if effects.bmdma_base_changed {
                                self.pending.insert(PendingPlatformWork::PCI_IDE_BAR4);
                            }
                        }
                    }
                    BxAcpiCtrl::DEVFUNC => {
                        #[cfg(feature = "qemu-state")]
                        let effects = if self.acpi.uses_qemu_pm() {
                            Some(self.acpi.pci_write(write.offset, write.value))
                        } else {
                            pci_config_write(&mut self.acpi, write)
                        };
                        #[cfg(not(feature = "qemu-state"))]
                        let effects = pci_config_write(&mut self.acpi, write);
                        if let Some(effects) = effects {
                            if effects.pm_base_changed {
                                self.pending.insert(PendingPlatformWork::ACPI_PM_PORTS);
                            }
                            if effects.sm_base_changed {
                                self.pending.insert(PendingPlatformWork::ACPI_SM_PORTS);
                            }
                        }
                    }
                    VgaCard::<StdVga>::DEVFUNC => {
                        let effects = pci_config_write(&mut self.vga, write);
                        if let Some(effects) = effects {
                            if effects.lfb || effects.mmio {
                                self.pending.insert(PendingPlatformWork::VGA_BARS);
                            }
                        }
                    }
                    _ => {}
                }
            }
            PciHostPort::Piix3 => {
                self.pci2isa.write(port, value, io_len);
                if port == APM_CMD_PORT {
                    // Bochs pci2isa.cc case 0x00b2: apmc/apms are stored by
                    // pci2isa.write above; DEV_acpi_generate_smi delivers the
                    // SMI (when APMC_EN is set) and the GUEST's SMM handler is
                    // what acknowledges the command — e.g. the BIOS relocation
                    // handler's `out 0xb3, 0`. apms is never cleared here.
                    self.acpi.generate_smi(value as u8);
                }
                // Bochs pci2isa.cc write case 0x04d0/0x04d1:
                // DEV_pic_set_mode(is_master, elcr) — forward the new
                // edge/level trigger mode to the 8259 whose ELCR changed.
                if self.pci2isa.elcr1_changed {
                    self.pci2isa.elcr1_changed = false;
                    let elcr1 = self.pci2isa.elcr1;
                    self.irq.pic_mut().set_mode(true, elcr1);
                }
                if self.pci2isa.elcr2_changed {
                    self.pci2isa.elcr2_changed = false;
                    let elcr2 = self.pci2isa.elcr2;
                    self.irq.pic_mut().set_mode(false, elcr2);
                }
            }
            PciHostPort::BusMaster => self.ide.bus_master.bmdma_write(port, value, io_len),
            PciHostPort::Unclaimed => {}
        }
    }

    /// fw_cfg I/O write dispatch. The guest DMA descriptor names guest RAM,
    /// so the port write carries the machine's memory borrow with it.
    pub(crate) fn fw_cfg_write(&mut self, port: IoPort, value: u32, io_len: u8, mem: &mut BxMemC) {
        self.fw_cfg.write_port(port, value, io_len, mem);
    }
}

impl BxDevicesC {
    /// Initialize all devices
    ///
    /// This is the main device initialization function corresponding to
    /// `DEV_init_devices()` / `bx_devices_c::init()` in Bochs.
    ///
    /// # Arguments
    /// * `mem` - Memory subsystem reference
    /// * `port92_state` - Optional pointer to SystemControlPort for Port 92h handling
    pub fn init(&mut self, _mem: &mut BxMemC) -> Result<()> {
        tracing::debug!("Initializing device subsystem");

        // Register Port 92h - System Control Port (A20 gate, fast reset)
        self.register_io_handler(DevSlot::PORT92, PORT_92H, "Port 92h System Control", 0x1);

        tracing::debug!("Device initialization complete");
        Ok(())
    }

    /// Initialize devices with PC system reference for A20 control
    ///
    /// This variant allows devices to control the A20 line during operation.
    pub fn init_with_pc_system(
        &mut self,
        _mem: &mut BxMemC,
        _pc_system: &mut BxPcSystemC,
    ) -> Result<()> {
        self.init(_mem)
    }

    /// Register device state for save/restore functionality
    pub fn register_state(&mut self) -> Result<()> {
        tracing::trace!("Device state registered");
        Ok(())
    }
}

/// Helper structure for managing Port 92h state
/// This is used by the Emulator to track and respond to Port 92h changes
#[derive(Debug, Default)]
pub struct SystemControlPort {
    /// Last written value to port 92h
    pub value: u8,
    /// Most recently requested A20 gate value from port 92h. The central
    /// boundary synchronizes this mirror to the machine gate after quiescing.
    pub a20_gate: bool,
    /// Set only on an actual A20 gate transition. The central boundary keeps
    /// this mirror in sync with the machine gate after every quiesce, so a
    /// compare against the mirror is a compare against the machine state.
    pub(crate) a20_change_pending: bool,
    /// Reset request type from port 92h bit 0 (Bochs treats it as software reset).
    pub reset_request: Option<ResetReason>,
    #[cfg(feature = "qemu-state")]
    qemu_outport: bool,
}

impl SystemControlPort {
    /// Create a new System Control Port state
    pub fn new() -> Self {
        Self {
            value: 0,
            a20_gate: true, // A20 enabled by default on modern systems
            a20_change_pending: false,
            reset_request: None,
            #[cfg(feature = "qemu-state")]
            qemu_outport: false,
        }
    }

    pub(crate) fn hardware_reset(&mut self) {
        #[cfg(feature = "qemu-state")]
        if self.qemu_outport {
            self.restore_qemu_outport(self.value & !1, true);
            return;
        }
        *self = Self::new();
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn restore_qemu_outport(&mut self, value: u8, effective_a20: bool) {
        self.value = value;
        self.a20_gate = effective_a20;
        self.a20_change_pending = false;
        self.reset_request = None;
        self.qemu_outport = true;
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) const fn uses_qemu_outport(&self) -> bool {
        self.qemu_outport
    }

    /// Queue a port 92h A20/reset request for the central machine boundary.
    /// Callers observe latched work through `a20_change_pending` and
    /// `reset_request` (also aggregated by `has_pending_machine_boundary`).
    pub fn write(&mut self, value: u8) {
        #[cfg(feature = "qemu-state")]
        let reset_rising = self.value & 1 == 0 && value & 1 != 0;
        self.value = value;
        // Bochs pc_system.cc bx_pc_system_c::set_enable_a20 fires
        // MemoryMappingChanged() only "If there has been a transition"; a
        // repeated same-value write is architecturally a no-op. The mirror is
        // re-synced from the machine gate at every boundary quiesce, so the
        // transition compare below is against real machine state.
        let new_gate = (value & 0x02) != 0;
        if new_gate != self.a20_gate {
            self.a20_gate = new_gate;
            self.a20_change_pending = true;
        }
        #[cfg(feature = "qemu-state")]
        if self.qemu_outport {
            if reset_rising {
                self.reset_request = Some(ResetReason::Hardware);
            }
            return;
        }
        self.reset_request = if (value & 0x01) != 0 {
            Some(ResetReason::Software)
        } else {
            None
        };
    }

    /// Read current port 92h value
    /// Bochs devices.cc: return(BX_GET_ENABLE_A20() << 1)
    pub fn read(&self) -> u8 {
        #[cfg(feature = "qemu-state")]
        if self.qemu_outport {
            return self.value;
        }
        // Bit 1 = A20 gate state, Bit 0 = 0 (reset trigger write-only)
        if self.a20_gate { 0x02 } else { 0x00 }
    }
}

#[cfg(feature = "std")]
fn validate_snapshot_io_base(base: u32, alignment: u32, span: u32) -> SnapResult<()> {
    if base == 0 {
        return Ok(());
    }
    if alignment == 0 || !alignment.is_power_of_two() || span == 0 || base & (alignment - 1) != 0 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoBus(
                crate::snapshot::IoBusSnapshotFault::IOMappingBaseNotCanonicallyAligned,
            ),
        ));
    }
    let end = base.checked_add(span - 1).ok_or_else(|| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::IoBus(
            crate::snapshot::IoBusSnapshotFault::IOMappingRangeOverflows,
        ))
    })?;
    if end > u32::from(u16::MAX) {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoBus(
                crate::snapshot::IoBusSnapshotFault::IOMappingRangeExceedsPortSpace,
            ),
        ));
    }
    Ok(())
}

#[cfg(feature = "std")]
fn validate_snapshot_memory_bar(base: u32, size: u32) -> SnapResult<()> {
    if base == 0 {
        return Ok(());
    }
    if size == 0 || !size.is_power_of_two() || base & (size - 1) != 0 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoBus(
                crate::snapshot::IoBusSnapshotFault::PCIMemoryBARNotCanonicallyAligned,
            ),
        ));
    }
    base.checked_add(size - 1).ok_or_else(|| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::IoBus(
            crate::snapshot::IoBusSnapshotFault::PCIMemoryBARRangeOverflows,
        ))
    })?;
    Ok(())
}

#[cfg(feature = "std")]
fn validate_snapshot_mapping_flag(pending: bool, committed: u32, desired: u32) -> SnapResult<()> {
    if pending != (committed != desired) {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::IoBus(
                crate::snapshot::IoBusSnapshotFault::MappingFlagAndBasesAreIncoherent,
            ),
        ));
    }
    Ok(())
}

#[cfg(feature = "std")]
impl SystemControlPort {
    /// Number of bytes emitted by the PLATFORM port-92 component body.
    pub(crate) fn snapshot_v3_body_len(&self) -> SnapResult<u64> {
        self.validate_snapshot_v3_state()?;
        Ok(checked_snapshot_len_add(
            4,
            u64::from(self.reset_request.is_some()),
        )?)
    }

    /// Stream the desired A20 state, its pending boundary bit, and a pending
    /// reset request. This is state capture only; it never updates the
    /// machine-wide A20 view or executes a reset.
    pub(crate) fn save_snapshot_v3_body<W: SnapWrite>(
        &self,
        writer: &mut W,
    ) -> SnapResult<(), W::Error> {
        self.validate_snapshot_v3_state()
            .map_err(crate::snapshot::SnapError::with_transport)?;

        writer.write_u8(self.value)?;
        writer.write_bool(self.a20_gate)?;
        writer.write_bool(self.a20_change_pending)?;
        writer.write_bool(self.reset_request.is_some())?;
        if self.reset_request.is_some() {
            // Port 92h can only originate a software reset. The validation
            // above rejects any other enum value before output begins.
            writer.write_u8(0)?;
        }
        Ok(())
    }

    /// Decode port-92 continuation state without applying the desired A20
    /// value or consuming the pending reset request.
    pub(crate) fn restore_snapshot_v3_body<R: SnapRead>(
        &mut self,
        reader: &mut R,
    ) -> SnapResult<(), R::Error> {
        let value = reader.read_u8()?;
        let a20_gate = reader.read_bool()?;
        let a20_change_pending = reader.read_bool()?;
        let reset_request = if reader.read_bool()? {
            match reader.read_u8()? {
                0 => Some(ResetReason::Software),
                _ => {
                    return Err(SnapError::Rejected(
                        crate::snapshot::PcSnapshotFault::IoBus(
                            crate::snapshot::IoBusSnapshotFault::Port92hResetReasonInvalid,
                        ),
                    ));
                }
            }
        } else {
            None
        };

        self.value = value;
        self.a20_gate = a20_gate;
        self.a20_change_pending = a20_change_pending;
        self.reset_request = reset_request;
        #[cfg(feature = "qemu-state")]
        {
            self.qemu_outport = false;
        }
        Ok(())
    }

    fn validate_snapshot_v3_state(&self) -> SnapResult<()> {
        if matches!(self.reset_request, Some(ResetReason::Hardware)) {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::IoBus(
                    crate::snapshot::IoBusSnapshotFault::Port92hCannotCarryHardwareResetRequest,
                ),
            ));
        }
        Ok(())
    }
}

#[cfg(feature = "std")]
impl DeviceManager {
    /// Number of bytes emitted by the PLATFORM DeviceManager component body.
    ///
    /// Dynamic port and memory registrations remain live topology. This body
    /// instead records their saved committed identities, desired targets, and
    /// the exact deferred effects that the parent must resume in order.
    pub(crate) fn snapshot_v3_body_len(&self) -> SnapResult<u64> {
        let desired_vga = self.vga.snapshot_v3_mapping_target();
        let committed_vga = self.vga.snapshot_v3_committed_mapping_target();
        self.validate_snapshot_v3_state(desired_vga, committed_vga)?;

        let port92_len = self.port92.snapshot_v3_body_len()?;
        // PCI latch (4), seven deferred flags, three committed I/O bases
        // (6), three desired I/O bases (12), and two committed plus two
        // desired VGA BAR bases (16).
        Ok(checked_snapshot_len_add(port92_len, 45)?)
    }

    /// Stream deferred mapping/routing state. No device codec is nested here:
    /// fw_cfg, PCI/ACPI/VGA, and the other device families own their own
    /// section bodies.
    pub(crate) fn save_snapshot_v3_body<W: SnapWrite>(
        &self,
        writer: &mut W,
    ) -> SnapResult<(), W::Error> {
        let desired_vga = self.vga.snapshot_v3_mapping_target();
        let committed_vga = self.vga.snapshot_v3_committed_mapping_target();
        self.validate_snapshot_v3_state(desired_vga, committed_vga)
            .map_err(crate::snapshot::SnapError::with_transport)?;

        self.port92.save_snapshot_v3_body(writer)?;
        writer.write_u32(self.pci_conf_addr.bus_bits())?;
        // One bool per item, in this order — the v3 wire layout predates
        // `PendingPlatformWork` and is not changed by it. IOAPIC_ENABLE is
        // absent by design; see `PendingPlatformWork::SNAPSHOTTED`.
        for item in SNAPSHOT_PENDING_ORDER {
            writer.write_bool(self.pending.contains(item))?;
        }
        writer.write_u16(bar_ports_code(self.bmdma_ports_base))?;
        writer.write_u16(bar_ports_code(self.pm_ports_base))?;
        writer.write_u16(bar_ports_code(self.sm_ports_base))?;
        writer.write_u32(self.ide.bus_master.bmdma_base)?;
        writer.write_u32(self.acpi.pm_base)?;
        writer.write_u32(self.acpi.sm_base)?;
        writer.write_u32(committed_vga.lfb_base)?;
        writer.write_u32(committed_vga.mmio_base)?;
        writer.write_u32(desired_vga.lfb_base)?;
        Ok(writer.write_u32(desired_vga.mmio_base)?)
    }

    /// Decode pending PLATFORM effects without altering live I/O or memory
    /// registrations. The returned targets are committed only after the
    /// machine-level decoder has cross-validated every device section and
    /// relocated the captured live topology.
    pub(crate) fn restore_snapshot_v3_body<R: SnapRead>(
        &mut self,
        reader: &mut R,
    ) -> SnapResult<PlatformSnapshotRestore, R::Error> {
        self.port92.restore_snapshot_v3_body(reader)?;
        let pci_conf_addr = PciConfigAddress::from_bus(reader.read_u32()?);
        let mut pending = PendingPlatformWork::empty();
        for item in SNAPSHOT_PENDING_ORDER {
            pending.set_to(item, reader.read_bool()?);
        }
        let committed_bmdma_ports_base = bar_ports(u32::from(reader.read_u16()?));
        let committed_pm_ports_base = bar_ports(u32::from(reader.read_u16()?));
        let committed_sm_ports_base = bar_ports(u32::from(reader.read_u16()?));
        let desired_bmdma_base = reader.read_u32()?;
        let desired_pm_base = reader.read_u32()?;
        let desired_sm_base = reader.read_u32()?;
        let committed_vga_lfb_base = reader.read_u32()?;
        let committed_vga_mmio_base = reader.read_u32()?;
        let desired_vga_lfb_base = reader.read_u32()?;
        let desired_vga_mmio_base = reader.read_u32()?;

        Self::validate_snapshot_v3_topology(
            pending,
            committed_bmdma_ports_base,
            committed_pm_ports_base,
            committed_sm_ports_base,
            desired_bmdma_base,
            desired_pm_base,
            desired_sm_base,
            committed_vga_lfb_base,
            committed_vga_mmio_base,
            desired_vga_lfb_base,
            desired_vga_mmio_base,
            self.vga.lfb_size(),
        )
        .map_err(crate::snapshot::SnapError::with_transport)?;

        Ok(PlatformSnapshotRestore {
            pci_conf_addr,
            port92_a20_gate: self.port92.a20_gate,
            port92_a20_change_pending: self.port92.a20_change_pending,
            port92_reset_request: self.port92.reset_request,
            pending,
            committed_bmdma_ports_base,
            committed_pm_ports_base,
            committed_sm_ports_base,
            desired_bmdma_base,
            desired_pm_base,
            desired_sm_base,
            committed_vga_lfb_base,
            committed_vga_mmio_base,
            desired_vga_lfb_base,
            desired_vga_mmio_base,
        })
    }

    fn validate_snapshot_v3_state(
        &self,
        desired_vga: rusty_box_devices::display::vga::VgaSnapshotRestoreTarget,
        committed_vga: rusty_box_devices::display::vga::VgaSnapshotRestoreTarget,
    ) -> SnapResult<()> {
        self.port92.validate_snapshot_v3_state()?;
        if self.acpi.pm_ports_registered != self.pm_ports_base.is_some()
            || self.acpi.sm_ports_registered != self.sm_ports_base.is_some()
        {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::IoBus(
                    crate::snapshot::IoBusSnapshotFault::LiveACPIPortRegistrationStateIncoherent,
                ),
            ));
        }
        Self::validate_snapshot_v3_topology(
            self.pending,
            self.bmdma_ports_base,
            self.pm_ports_base,
            self.sm_ports_base,
            self.ide.bus_master.bmdma_base,
            self.acpi.pm_base,
            self.acpi.sm_base,
            committed_vga.lfb_base,
            committed_vga.mmio_base,
            desired_vga.lfb_base,
            desired_vga.mmio_base,
            self.vga.lfb_size(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_snapshot_v3_topology(
        pending: PendingPlatformWork,
        committed_bmdma: Option<IoPort>,
        committed_pm: Option<IoPort>,
        committed_sm: Option<IoPort>,
        desired_bmdma: u32,
        desired_pm: u32,
        desired_sm: u32,
        committed_vga_lfb: u32,
        committed_vga_mmio: u32,
        desired_vga_lfb: u32,
        desired_vga_mmio: u32,
        vga_lfb_size: u32,
    ) -> SnapResult<()> {
        let committed_bmdma = bar_ports_code(committed_bmdma);
        let committed_pm = bar_ports_code(committed_pm);
        let committed_sm = bar_ports_code(committed_sm);
        validate_snapshot_io_base(desired_bmdma, 16, 16)?;
        validate_snapshot_io_base(u32::from(committed_bmdma), 16, 16)?;
        validate_snapshot_io_base(desired_pm, 64, 64)?;
        validate_snapshot_io_base(u32::from(committed_pm), 64, 64)?;
        validate_snapshot_io_base(desired_sm, 16, 16)?;
        validate_snapshot_io_base(u32::from(committed_sm), 16, 16)?;
        validate_snapshot_memory_bar(desired_vga_lfb, vga_lfb_size)?;
        validate_snapshot_memory_bar(committed_vga_lfb, vga_lfb_size)?;
        validate_snapshot_memory_bar(
            desired_vga_mmio,
            rusty_box_devices::display::vga::PCI_VGA_MMIO_SIZE,
        )?;
        validate_snapshot_memory_bar(
            committed_vga_mmio,
            rusty_box_devices::display::vga::PCI_VGA_MMIO_SIZE,
        )?;

        validate_snapshot_mapping_flag(
            pending.contains(PendingPlatformWork::PCI_IDE_BAR4),
            u32::from(committed_bmdma),
            desired_bmdma,
        )?;
        validate_snapshot_mapping_flag(
            pending.contains(PendingPlatformWork::ACPI_PM_PORTS),
            u32::from(committed_pm),
            desired_pm,
        )?;
        validate_snapshot_mapping_flag(
            pending.contains(PendingPlatformWork::ACPI_SM_PORTS),
            u32::from(committed_sm),
            desired_sm,
        )?;
        if pending.contains(PendingPlatformWork::VGA_BARS)
            != (committed_vga_mmio != desired_vga_mmio || committed_vga_lfb != desired_vga_lfb)
        {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::IoBus(
                    crate::snapshot::IoBusSnapshotFault::VGAMappingFlagAndBasesAreIncoherent,
                ),
            ));
        }
        Ok(())
    }
}

#[cfg(feature = "std")]
impl DeviceManager {
    /// Applies only snapshot-decoded machine effects.  Unlike the scheduler
    /// boundary path this never polls devices, drains work, or synthesizes
    /// timer requests.
    pub(crate) fn apply_snapshot_v3_restore(
        &mut self,
        io: &mut BxDevicesC,
        mem: &mut BxMemC,
        live_bmdma: Option<IoPort>,
        live_pm: Option<IoPort>,
        live_sm: Option<IoPort>,
        live_vga: rusty_box_devices::display::vga::VgaSnapshotRestoreTarget,
        platform: PlatformSnapshotRestore,
        pci: super::pci_ide::PciIdeSnapshotTopology,
        acpi: super::acpi::AcpiSnapshotRestore,
        vga: rusty_box_devices::display::vga::VgaSnapshotRestoreTarget,
    ) -> SnapResult {
        if self.bmdma_ports_base != live_bmdma
            || self.pm_ports_base != live_pm
            || self.sm_ports_base != live_sm
            || self.vga.snapshot_v3_committed_mapping_target() != live_vga
        {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::LiveMappingChanged,
            ));
        }

        let (elcr1, elcr2) = (self.pci2isa.elcr1, self.pci2isa.elcr2);
        if (!self.pci2isa.elcr1_changed && self.irq.pic().master.edge_level != elcr1)
            || (!self.pci2isa.elcr2_changed && self.irq.pic().slave.edge_level != elcr2)
        {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::PicTriggerMismatch,
            ));
        }
        self.irq.pic_mut().set_mode(true, elcr1);
        self.irq.pic_mut().set_mode(false, elcr2);
        self.pci2isa.elcr1_changed = false;
        self.pci2isa.elcr2_changed = false;

        // Restore re-applies the chipset's routing from the config it just
        // loaded, through the same applier the boundary drain uses.
        for effect in [
            self.pci_bridge.shadow_ram_effect(),
            self.pci_bridge.smram_effect(),
            self.pci2isa.bios_rom_effect(),
        ] {
            self.apply_chipset_effect(effect, mem).map_err(|source| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::Apply(source))
            })?;
        }
        self.pending.remove(
            PendingPlatformWork::PAM | PendingPlatformWork::SMRAM | PendingPlatformWork::BIOS_WRITE,
        );

        self.ide.bus_master.bmdma_base = pci.bmdma_base;
        self.register_pci_ide_bmdma_ports(io);
        self.pending.remove(PendingPlatformWork::PCI_IDE_BAR4);

        self.acpi.pm_base = acpi.pm_base;
        self.relocate_acpi_pm_ports(io);
        self.pending.remove(PendingPlatformWork::ACPI_PM_PORTS);
        self.acpi.sm_base = acpi.sm_base;
        self.relocate_acpi_sm_ports(io);
        self.pending.remove(PendingPlatformWork::ACPI_SM_PORTS);

        // Each aperture relocates under its own window's token, the same ones
        // `reregister_vga_bars` mints: the token is what names the window an
        // access landed in, so sharing one across the framebuffer and the
        // register block would route an LFB access into the legacy aperture.
        let lfb_id =
            DevSlot::VGA.mmio_window_token(rusty_box_devices::display::vga::VgaWindow::Lfb.id());
        let registers_id = DevSlot::VGA
            .mmio_window_token(rusty_box_devices::display::vga::VgaWindow::Registers.id());
        let lfb_size = u64::from(self.vga.lfb_size());
        let old_lfb = bar_window(live_vga.lfb_base, lfb_size);
        let new_lfb = bar_window(vga.lfb_base, lfb_size);
        mem.relocate_memory_handlers(lfb_id, old_lfb, new_lfb)
            .map_err(|source| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::Apply(source.into()))
            })?;
        let mmio_size = u64::from(rusty_box_devices::display::vga::PCI_VGA_MMIO_SIZE);
        let old_mmio = bar_window(live_vga.mmio_base, mmio_size);
        let new_mmio = bar_window(vga.mmio_base, mmio_size);
        mem.relocate_memory_handlers(registers_id, old_mmio, new_mmio)
            .map_err(|source| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::Apply(source.into()))
            })?;
        self.vga.commit_snapshot_v3_mapping_target(vga);
        self.pending.remove(PendingPlatformWork::VGA_BARS);

        self.pci_conf_addr = platform.pci_conf_addr;
        Ok(())
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use crate::config::{A20Mask, BxLinAddress};

    /// A tick reading under a stated rate, which is what a device is handed
    /// now instead of a bare instruction count.
    fn clock_at(ticks: u64) -> rusty_box_core::time::VmClock {
        rusty_box_core::time::VmClock::new(
            rusty_box_core::time::VmInstant::from_ticks(ticks),
            rusty_box_core::time::ClockHz::new(1_000_000).unwrap(),
        )
    }
    /// The hit a guest access `offset` bytes into VGA's BAR2 register window
    /// must produce. Asserting the routed window and offset is asserting what
    /// the access does; a bare "some region covers this address" is not.
    fn vga_registers_at(offset: u64) -> crate::memory::mmio_map::MmioHit {
        crate::memory::mmio_map::MmioHit {
            token: DevSlot::VGA
                .mmio_window_token(rusty_box_devices::display::vga::VgaWindow::Registers.id()),
            offset,
        }
    }

    /// Drive the PIT's own IRQ0 drain through the device API, with no
    /// scheduler attached — the behaviour under test is the PIC edge
    /// sequence, not timer arming.
    fn drain_pit_irq0_for_test(pit: &mut BxPitC, irq: &mut IrqFabric) -> u32 {
        let mut timers = crate::iodev::wiring::NullTimerService;
        let mut ctx = rusty_box_devices::api::DeviceCtx {
            clock: clock_at(0),
            irq,
            timers: &mut timers,
        };
        pit.drain_irq0(&mut ctx)
    }

    use super::*;
    use crate::cpu::CpuError;
    use crate::cpu::instrumentation::{CpuSetupMode, X86Reg};
    use crate::emulator::{Emulator, EmulatorConfig};

    #[test]
    fn test_system_control_port() {
        let mut port = SystemControlPort::new();

        // Initially A20 is enabled
        assert!(port.a20_gate);
        assert!(port.reset_request.is_none());

        // Disable A20 (bit 1 = 0)
        port.write(0x00);
        assert!(port.a20_change_pending);
        assert!(!port.a20_gate);

        // Enable A20 again (bit 1 = 1)
        port.write(0x02);
        assert!(port.a20_change_pending);
        assert!(port.a20_gate);

        // Trigger reset (bit 0 = 1)
        port.write(0x01);
        assert_eq!(port.reset_request, Some(ResetReason::Software));
    }

    #[test]
    fn port92_repeated_value_does_not_latch_boundary() {
        // Bochs pc_system.cc set_enable_a20: only an actual gate transition
        // produces machine work; a same-value write is a no-op.
        let mut port = SystemControlPort::new();

        // Gate starts enabled; rewriting the enabled value latches nothing.
        port.write(0x02);
        assert!(!port.a20_change_pending);

        // A genuine transition latches boundary work.
        port.write(0x00);
        assert!(port.a20_change_pending);

        // Simulate the central boundary draining the request.
        port.a20_change_pending = false;

        // Repeating the now-current value latches nothing again.
        port.write(0x00);
        assert!(!port.a20_change_pending);

        // A reset-bearing write latches its reset without a spurious A20 latch.
        port.write(0x01);
        assert!(!port.a20_change_pending);
        assert_eq!(port.reset_request, Some(ResetReason::Software));
    }

    #[test]
    fn pit_irq0_mirrors_counter0_out_level() {
        // IRQ0 must mirror counter 0's OUT LEVEL (Bochs
        // pit.cc irq_handler: raise on 0→1, lower on 1→0) — not a
        // synthesized lower+raise pulse.
        let mut pit = BxPitC::new();
        let mut irq = IrqFabric::new();

        // Program counter 0: mode 2 (rate generator), count 10.
        pit.write(PIT_CONTROL, 0x34, 1, clock_at(0));
        pit.write(PIT_COUNTER0, 10, 1, clock_at(0));
        pit.write(PIT_COUNTER0, 0, 1, clock_at(0));
        assert_eq!(drain_pit_irq0_for_test(&mut pit, &mut irq), 0);

        // Ticks 1..=10 (pit82c54.cc clock_all domain): OUT pulses LOW.
        pit.clock_pit_ticks(10);
        assert_eq!(drain_pit_irq0_for_test(&mut pit, &mut irq), 0);
        assert_eq!(irq.pic().master.irq_in[0], 0);

        // Tick 11: reload → OUT HIGH → IRQ0 raised and latched.
        pit.clock_pit_ticks(1);
        assert_eq!(drain_pit_irq0_for_test(&mut pit, &mut irq), 1);
        assert_eq!(irq.pic().master.irq_in[0], 1);
        assert_ne!(irq.pic().master.irr & 0x01, 0);

        // A full period in one batch: lower then raise (in order), ending
        // with the line high and a fresh edge latched.
        pit.clock_pit_ticks(10);
        assert_eq!(drain_pit_irq0_for_test(&mut pit, &mut irq), 1);
        assert_eq!(irq.pic().master.irq_in[0], 1);
        assert_ne!(irq.pic().master.irr & 0x01, 0);
    }

    #[test]
    fn pit_control_word_write_drives_irq0_edge() {
        // OUT transitions caused by CONTROL-WORD writes must
        // reach the PIC (Bochs pit82c54.cc pit_82C54::write at
        // CONTROL_ADDRESS calls set_OUT, which invokes the out_handler on
        // any transition).
        let mut pit = BxPitC::new();
        let mut irq = IrqFabric::new();

        // Mode 0 control word forces OUT low (power-on OUT is high).
        pit.write(PIT_CONTROL, 0x30, 1, clock_at(0));
        assert_eq!(drain_pit_irq0_for_test(&mut pit, &mut irq), 0);
        assert_eq!(irq.pic().master.irq_in[0], 0);

        // Count 5: terminal count at tick 6 → OUT high → IRQ0 raised.
        pit.write(PIT_COUNTER0, 5, 1, clock_at(0));
        pit.write(PIT_COUNTER0, 0, 1, clock_at(0));
        pit.clock_pit_ticks(6);
        assert_eq!(drain_pit_irq0_for_test(&mut pit, &mut irq), 1);
        assert_eq!(irq.pic().master.irq_in[0], 1);
        assert_ne!(irq.pic().master.irr & 0x01, 0);

        // A new mode 0 control word forces OUT high→low: the PIC must see
        // the lower (line drops, IRR bit cleared) purely from the
        // control-word write.
        pit.write(PIT_CONTROL, 0x30, 1, clock_at(0));
        assert_eq!(drain_pit_irq0_for_test(&mut pit, &mut irq), 0);
        assert_eq!(irq.pic().master.irq_in[0], 0);
        assert_eq!(irq.pic().master.irr & 0x01, 0);
    }

    // DeviceManager is large (VGA text buffers etc.); build it on a big stack,
    // like the cet.rs tests, to avoid overflowing the small default test stack.
    fn on_big_stack(f: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap();
    }
    const GUEST_TEST_CODE: u64 = 0x1000;

    fn guest_emulator(pci_vga: bool) -> Box<Emulator> {
        let mut emu =
            Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatProtected32)
                .unwrap();
        if pci_vga {
            emu.device_manager.vga.enable_pci();
        }
        // `new_with_mode` deliberately skips device registration.
        emu.devices.init(&mut emu.memory).unwrap();
        emu.device_manager
            .init(&mut emu.devices, &mut emu.memory)
            .unwrap();
        emu
    }

    fn guest_pci_bar_write(
        emu: &mut Emulator,
        devfunc: u8,
        register: u8,
        value: u32,
    ) -> crate::cpu::Result<u64> {
        let conf_addr = 0x8000_0000u32 | (u32::from(devfunc) << 8) | u32::from(register & 0xFC);
        let code_address = GUEST_TEST_CODE
            + 0x1000
            + u64::from(register) * 0x100
            + ((u64::from(value) >> 20) & 0x0FFF) * 0x20;
        let mut code = Vec::with_capacity(24);
        // mov edx,0xcf8; mov eax,conf_addr; out dx,eax;
        // mov edx,0xcfc; mov eax,value; out dx,eax.
        code.extend_from_slice(&[0xBA, 0xF8, 0x0C, 0x00, 0x00, 0xB8]);
        code.extend_from_slice(&conf_addr.to_le_bytes());
        code.push(0xEF);
        code.extend_from_slice(&[0xBA, 0xFC, 0x0C, 0x00, 0x00, 0xB8]);
        code.extend_from_slice(&value.to_le_bytes());
        code.push(0xEF);
        emu.virt_write(BxLinAddress::new(code_address), &code)
            .unwrap();
        emu.reg_write(X86Reg::Rip, code_address);
        emu.run_cpu_batch(64).map(|progress| progress.count())
    }

    fn guest_inb(emu: &mut Emulator, port: IoPort) -> crate::cpu::Result<u8> {
        let [port_lo, port_hi] = port.get().to_le_bytes();
        let code = [
            0xBA, // mov edx, imm32
            port_lo, port_hi, 0x00, 0x00, 0xEC, // in al,dx
        ];
        emu.virt_write(BxLinAddress::new(GUEST_TEST_CODE), &code)
            .unwrap();
        emu.reg_write(X86Reg::Rip, GUEST_TEST_CODE);
        emu.run_cpu_batch(2)?;
        assert_eq!(emu.devices.last_io_read_port, port);
        Ok(emu.reg_read(X86Reg::Rax) as u8)
    }

    fn guest_memory_read(emu: &mut Emulator, address: u32) -> crate::cpu::Result<u64> {
        let code_address = GUEST_TEST_CODE + 0x40000 + ((u64::from(address) >> 20) & 0xFF) * 0x10;
        let mut code = Vec::with_capacity(6);
        code.extend_from_slice(&[0x8A, 0x05]); // mov al,byte ptr [disp32]
        code.extend_from_slice(&address.to_le_bytes());
        emu.virt_write(BxLinAddress::new(code_address), &code)
            .unwrap();
        emu.reg_write(X86Reg::Rip, code_address);
        emu.run_cpu_batch(1).map(|progress| progress.count())
    }

    #[test]
    fn vga_bar_moves_are_visible_before_next_access() {
        on_big_stack(|| {
            let mut emu = guest_emulator(true);
            let lfb_size = u64::from(emu.device_manager.vga.lfb_size());
            let initial_lfb = emu
                .device_manager
                .vga
                .pci_read(ConfigAccess::new(ConfigOffset::new(0x10), IoLen::Dword))
                .bus_bits()
                & !(emu.device_manager.vga.lfb_size() - 1);

            // Guest OUTs route through BxDevicesC; run_cpu_batch must consume
            // the requested boundary before this following guest memory access.
            guest_pci_bar_write(&mut emu, 0x10, 0x10, 0xE800_0000).unwrap();
            assert!(emu.device_manager.vga.peek_pending_lfb_relocate().is_none());
            guest_memory_read(&mut emu, 0xE800_0000).unwrap();
            assert!(
                emu.memory
                    .register_memory_handlers(
                        DevSlot::NONE.mmio_token(),
                        BxPhyAddress::new(u64::from(initial_lfb)),
                        BxPhyAddress::new(u64::from(initial_lfb) + lfb_size - 1),
                    )
                    .is_ok(),
                "the old LFB must be free before the following guest access"
            );
            emu.memory
                .unregister_memory_handlers(
                    DevSlot::NONE.mmio_token(),
                    BxPhyAddress::new(u64::from(initial_lfb)),
                    BxPhyAddress::new(u64::from(initial_lfb) + lfb_size - 1),
                )
                .unwrap();

            guest_pci_bar_write(&mut emu, 0x10, 0x18, 0xF000_0000).unwrap();
            guest_memory_read(&mut emu, 0xF000_0500).unwrap();
            assert_eq!(
                emu.memory.mmio.lookup(BxPhyAddress::new(0xF000_0500)),
                Some(vga_registers_at(0x500))
            );

            guest_pci_bar_write(&mut emu, 0x10, 0x18, 0xF100_0000).unwrap();
            guest_memory_read(&mut emu, 0xF100_0500).unwrap();
            assert_eq!(emu.memory.mmio.lookup(BxPhyAddress::new(0xF000_0500)), None);
            assert_eq!(
                emu.memory.mmio.lookup(BxPhyAddress::new(0xF100_0500)),
                Some(vga_registers_at(0x500))
            );
            assert!(
                emu.memory
                    .register_memory_handlers(
                        DevSlot::NONE.mmio_token(),
                        BxPhyAddress::new(0xF000_0000),
                        BxPhyAddress::new(0xF000_0FFF)
                    )
                    .is_ok(),
                "moving BAR2 must unregister the previous MMIO window"
            );

            // A conflicting target must fail atomically: the committed LFB
            // remains live, while both relocation latches remain queued for a
            // later retry.
            let committed_lfb = emu
                .device_manager
                .vga
                .pci_read(ConfigAccess::new(ConfigOffset::new(0x10), IoLen::Dword))
                .bus_bits()
                & !(emu.device_manager.vga.lfb_size() - 1);
            let failed_target = 0xD000_0000u32;
            emu.memory
                .register_memory_handlers(
                    DevSlot::NONE.mmio_token(),
                    BxPhyAddress::new(u64::from(failed_target)),
                    BxPhyAddress::new(u64::from(failed_target) + lfb_size - 1),
                )
                .unwrap();
            let error = guest_pci_bar_write(&mut emu, 0x10, 0x10, failed_target).unwrap_err();
            assert!(matches!(error, CpuError::MachineBoundaryFailed));
            assert_eq!(
                emu.device_manager.vga.peek_pending_lfb_relocate(),
                Some((committed_lfb, failed_target))
            );
            assert!(
                emu.device_manager
                    .pending
                    .contains(PendingPlatformWork::VGA_BARS)
            );
            assert!(
                emu.memory
                    .register_memory_handlers(
                        DevSlot::NONE.mmio_token(),
                        BxPhyAddress::new(u64::from(committed_lfb)),
                        BxPhyAddress::new(u64::from(committed_lfb) + lfb_size - 1),
                    )
                    .is_err(),
                "the old LFB handler must survive a failed relocation"
            );
        });
    }

    #[test]
    fn bmdma_prd_and_payload_work_in_swapped_block() {
        on_big_stack(|| {
            use crate::iodev::harddrv::DeviceType;
            use crate::memory::{BxMemC, BxMemoryStubC};
            use crate::pc_system::{Activation, BxPcSystemC, TimerOwner};

            let mut dm = DeviceManager::new();
            let stub = BxMemoryStubC::create_and_init(4 << 20, 1 << 20, 1 << 20).unwrap();
            let mut mem = BxMemC::new(stub, false);
            mem.set_a20_mask(A20Mask::OPEN);
            let mut pcs = BxPcSystemC::new();

            // Register the channel-0 BM-DMA timer as the emulator would.
            let handle = pcs
                .register_timer(
                    TimerOwner::PciIdeCh0,
                    0,
                    Repeat::Once,
                    Activation::Inactive,
                    "test bmdma",
                )
                .unwrap();
            dm.ide.bus_master.bmdma[0].timer_index = Some(handle);

            // In-memory disk: 2 sectors with a recognizable pattern.
            let disk: &'static [u8] =
                alloc::vec::Vec::leak((0..1024u32).map(|i| (i % 251) as u8).collect());
            {
                let drive = &mut dm.ide.drives.channels[0].drives[0];
                drive.device_type = DeviceType::Disk;
                drive.attach_data_ref(disk);
            }

            // BIOS assigns BAR4 → BM-DMA present.
            assert!(
                dm.ide
                    .bus_master
                    .pci_write(ConfigOffset::new(0x20), ConfigValue::Dword(0x0000_C001))
                    .bmdma_base_changed
            );
            assert!(dm.ide.bus_master.bmdma_present());
            // Guest builds a single-entry PRD table in one swapped block and
            // targets a second swapped block with the disk payload.
            let mut prd = [0u8; 8];
            prd[0..4].copy_from_slice(&0x0030_0000u32.to_le_bytes());
            prd[4..8].copy_from_slice(&(1024u32 | 0x8000_0000).to_le_bytes());
            assert_eq!(
                mem.write_ram(BxPhyAddress::new(0x0020_0000), &prd).unwrap(),
                prd.len()
            );
            mem.smc_mark_icache_mask(BxPhyAddress::new(0x0030_0000), u32::MAX);
            let before_smc = mem.smc_seq_next();

            // Guest issues READ DMA (LBA 0, 2 sectors) via the port interface.
            {
                let DeviceManager {
                    ref mut ide,
                    ref mut irq,
                    ..
                } = dm;
                ide.write(IoPort::new(0x1F2), 2, 1, irq); // sector count
                ide.write(IoPort::new(0x1F3), 0, 1, irq); // LBA 7:0
                ide.write(IoPort::new(0x1F4), 0, 1, irq); // LBA 15:8
                ide.write(IoPort::new(0x1F5), 0, 1, irq); // LBA 23:16
                ide.write(IoPort::new(0x1F6), 0xE0, 1, irq); // LBA mode, drive 0
                ide.write(IoPort::new(0x1F7), 0xC8, 1, irq); // READ DMA
            }
            // Bochs harddrv.cc: READ DMA arms the seek timer; only its
            // deadline (seek_timer) signals bmdma_start_transfer.
            assert!(
                !dm.ide.bus_master.bmdma[0].data_ready,
                "READ DMA must not start BM-DMA before the seek deadline"
            );
            assert!(dm.ide.drives.take_pending_seek_arm(0, 0).is_some());
            {
                let DeviceManager {
                    ref mut ide,
                    ref mut irq,
                    ..
                } = dm;
                ide.seek_timer(0b00, irq);
            }
            assert!(
                dm.ide.bus_master.bmdma[0].data_ready,
                "seek_timer must signal bmdma_start_transfer"
            );

            dm.ide
                .bus_master
                .bmdma_write(IoPort::new(0xC004), 0x0020_0000, 4);
            dm.ide.bus_master.bmdma_write(IoPort::new(0xC000), 0x09, 1);
            let arm = dm.ide.bus_master.take_pending_timer_arm(0);
            assert_eq!(arm, Some(1));
            pcs.activate_timer_usec(handle, 1, Repeat::Once).unwrap();

            // Timer fires: single PRD with EOT completes the transfer.
            dm.pci_ide_timer(0, &mut pcs, &mut mem);

            let mut guest_payload = [0; 1024];
            assert_eq!(
                mem.read_ram(BxPhyAddress::new(0x0030_0000), &mut guest_payload)
                    .unwrap(),
                guest_payload.len()
            );
            assert_eq!(
                guest_payload.as_slice(),
                disk,
                "disk data must land at the swapped PRD target"
            );
            assert!(
                mem.smc_seq_next() > before_smc,
                "BM-DMA guest writes must emit SMC invalidations"
            );
            let status = dm.ide.bus_master.bmdma[0].status;
            assert_eq!(status & 0x01, 0, "engine active bit must clear on EOT");
            assert_ne!(status & 0x04, 0, "IRQ bit must set on EOT");
            assert_eq!(dm.ide.bus_master.bmdma[0].prd_current, 0);
            let drive = &dm.ide.drives.channels[0].drives[0];
            assert!(
                drive.controller.interrupt_pending,
                "bmdma_complete must raise the drive interrupt"
            );
        });
    }

    #[test]
    fn ide_bar4_is_live_on_the_next_instruction() {
        on_big_stack(|| {
            let mut emu = guest_emulator(false);

            guest_pci_bar_write(&mut emu, 0x09, 0x20, 0x0000_C001).unwrap();
            assert_eq!(emu.devices.read_handlers[0xC000].slot, DevSlot::PCI);
            assert_eq!(emu.devices.write_handlers[0xC004].slot, DevSlot::PCI);
            let reads_before = emu.devices.diag_io_reads;
            let _ = guest_inb(&mut emu, IoPort::new(0xC000)).unwrap();
            assert_eq!(emu.devices.diag_io_reads, reads_before + 1);

            guest_pci_bar_write(&mut emu, 0x09, 0x20, 0x0000_D001).unwrap();
            assert_eq!(emu.devices.read_handlers[0xC000].slot, DevSlot::NONE);
            assert_eq!(emu.devices.write_handlers[0xC004].slot, DevSlot::NONE);
            assert_eq!(emu.devices.read_handlers[0xD000].slot, DevSlot::PCI);
            assert_eq!(emu.devices.write_handlers[0xD004].slot, DevSlot::PCI);
            let reads_before = emu.devices.diag_io_reads;
            let _ = guest_inb(&mut emu, IoPort::new(0xD000)).unwrap();
            assert_eq!(emu.devices.diag_io_reads, reads_before + 1);
        });
    }

    #[test]
    fn bmdma_start_queues_timer_request_at_issuing_epoch() {
        on_big_stack(|| {
            let mut dm = DeviceManager::new();
            let mut io = BxDevicesC::new();
            let mut pc_system = crate::pc_system::BxPcSystemC::new();
            let mut mem = crate::memory::test_ram();

            // BAR4 assigned; BM-DMA ports registered on the I/O bus.
            assert!(
                dm.ide
                    .bus_master
                    .pci_write(ConfigOffset::new(0x20), ConfigValue::Dword(0x0000_C001))
                    .bmdma_base_changed
            );
            dm.register_pci_ide_bmdma_ports(&mut io);

            // The engine needs real scheduler slots to arm.
            use crate::pc_system::{Activation, Repeat, TimerOwner};
            let ch0 = pc_system
                .register_timer(
                    TimerOwner::PciIdeCh0,
                    0,
                    Repeat::Once,
                    Activation::Inactive,
                    "PIIX IDE",
                )
                .unwrap();
            let ch1 = pc_system
                .register_timer(
                    TimerOwner::PciIdeCh1,
                    0,
                    Repeat::Once,
                    Activation::Inactive,
                    "PIIX IDE",
                )
                .unwrap();
            dm.ide.bus_master.bmdma[0].timer_index = Some(ch0);
            dm.ide.bus_master.bmdma[1].timer_index = Some(ch1);

            // Guest programs DTPR and starts the engine. Bochs arms the
            // one-tick BM-DMA callback at this issuing instruction's epoch.
            io.outp(
                IoPort::new(0xC004),
                0x8000,
                4,
                41,
                &mut pc_system,
                &mut dm,
                &mut mem,
            );
            io.outp(
                IoPort::new(0xC000),
                0x09,
                1,
                41,
                &mut pc_system,
                &mut dm,
                &mut mem,
            );

            assert_eq!(
                dm.ide.bus_master.take_pending_timer_arm(0),
                None,
                "I/O transport must drain the IDE producer"
            );

            // Anchored to the issuing tick (41), not to the wheel's position
            // (still 0 here): the wheel lags the CPU while a batch is in
            // flight, so anchoring there would fire the callback early.
            assert!(pc_system.timer_is_active(ch0));
            assert_eq!(pc_system.timer_time_to_fire(ch0), 42);
            assert!(
                !pc_system.timer_is_active(ch1),
                "only the programmed channel arms"
            );
        });
    }

    /// A bus-master window at the top of the port space (BAR4 = 0xFFF0)
    /// answers on all sixteen of its ports, as any other window does: a
    /// guest writes channel 1's descriptor table pointer at 0xFFFC and reads
    /// it back.
    #[test]
    fn bmdma_window_at_the_top_of_the_port_space_answers() {
        on_big_stack(|| {
            let mut dm = DeviceManager::new();
            let mut io = BxDevicesC::new();
            let mut pc_system = crate::pc_system::BxPcSystemC::new();
            let mut mem = crate::memory::test_ram();

            assert!(
                dm.ide
                    .bus_master
                    .pci_write(ConfigOffset::new(0x20), ConfigValue::Dword(0x0000_FFF1))
                    .bmdma_base_changed
            );
            dm.register_pci_ide_bmdma_ports(&mut io);

            io.outp(
                IoPort::new(0xFFFC),
                0x0001_2340,
                4,
                0,
                &mut pc_system,
                &mut dm,
                &mut mem,
            );
            assert_eq!(
                io.inp(IoPort::new(0xFFFC), 4, 0, &mut pc_system, &mut dm),
                0x0001_2340
            );
        });
    }

    /// The v3 PLATFORM layout lists every snapshotted item exactly once, and
    /// omits the live-only one. A new `PendingPlatformWork` flag added without
    /// a decision about the wire format would otherwise either go unsaved, or
    /// shift every later bool by one byte and misdecode every saved snapshot.
    #[cfg(feature = "std")]
    #[test]
    fn the_v3_pending_layout_covers_exactly_the_snapshotted_items() {
        let mut seen = PendingPlatformWork::empty();
        for item in SNAPSHOT_PENDING_ORDER {
            assert!(
                !seen.contains(item),
                "{item:?} appears twice in the v3 PLATFORM layout"
            );
            seen.insert(item);
        }
        assert_eq!(
            seen,
            PendingPlatformWork::SNAPSHOTTED,
            "the v3 PLATFORM layout and the snapshotted set disagree"
        );
        assert!(
            !PendingPlatformWork::SNAPSHOTTED.contains(PendingPlatformWork::IOAPIC_ENABLE),
            "the I/O APIC enable request is live-only and must not be saved"
        );
    }

    /// Each device sits at the devfunc the i440FX/PIIX3 platform puts it at,
    /// and answers there. The expected values come from Bochs, not from our
    /// own constants: pci.cc `BX_PCI_DEVICE(0, 0)`, the non-i440BX branches of
    /// pci2isa.cc / pci_ide.cc / acpi.cc, and the slot-1 auto-assign
    /// devices.cc `register_pci_handlers` gives the only slot-taking device.
    /// A guest's chipset drivers and ACPI tables address these by number, so
    /// moving one makes the device vanish for the guest that looks for it.
    #[test]
    fn every_pci_device_answers_at_its_architectural_devfunc() {
        const I440FX_HOST_BRIDGE: u8 = 0x00;
        const PIIX3_ISA_BRIDGE: u8 = 0x08;
        const PIIX3_IDE: u8 = 0x09;
        const PIIX4_ACPI: u8 = 0x0B;
        const PCI_VGA: u8 = 0x10;

        assert_eq!(BxPciBridge::DEVFUNC.encoded(), I440FX_HOST_BRIDGE);
        assert_eq!(BxPiix3::DEVFUNC.encoded(), PIIX3_ISA_BRIDGE);
        assert_eq!(BxPciIde::DEVFUNC.encoded(), PIIX3_IDE);
        assert_eq!(BxAcpiCtrl::DEVFUNC.encoded(), PIIX4_ACPI);
        assert_eq!(VgaCard::<StdVga>::DEVFUNC.encoded(), PCI_VGA);

        on_big_stack(|| {
            let mut dm = DeviceManager::new();
            // PCI VGA is gated off by default and answers all-ones until it is
            // enabled; every other device is on the bus from reset.
            dm.vga.enable_pci();

            for devfunc in [
                I440FX_HOST_BRIDGE,
                PIIX3_ISA_BRIDGE,
                PIIX3_IDE,
                PIIX4_ACPI,
                PCI_VGA,
            ] {
                assert_ne!(
                    dm.pci_device_read(
                        DevFn::from_register(devfunc),
                        ConfigAccess::new(ConfigOffset::new(0), IoLen::Dword)
                    )
                    .bus_bits(),
                    0xFFFF_FFFF,
                    "no device answers enumeration at devfunc {devfunc:#04x}"
                );
            }
        });
    }

    #[test]
    fn vga_pci_bar2_commit_registers_mmio_window() {
        on_big_stack(|| {
            use crate::memory::{BxMemC, BxMemoryStubC};

            let mut dm = DeviceManager::new();
            dm.vga.enable_pci();
            let stub = BxMemoryStubC::create_and_init(1 << 20, 1 << 20, 4096).unwrap();
            let mut mem = BxMemC::new(stub, false);

            let change = dm
                .vga
                .pci_write(ConfigOffset::new(0x18), ConfigValue::Dword(0xF000_0000));
            assert!(change.mmio);
            dm.pending.insert(PendingPlatformWork::VGA_BARS);
            dm.reregister_vga_bars(&mut mem).unwrap();

            assert_eq!(
                mem.mmio.lookup(BxPhyAddress::new(0xF000_0500)),
                Some(vga_registers_at(0x500))
            );
            assert!(
                mem.register_memory_handlers(
                    DevSlot::NONE.mmio_token(),
                    BxPhyAddress::new(0xF000_0000),
                    BxPhyAddress::new(0xF000_0FFF)
                )
                .is_err(),
                "BAR2 MMIO window must be registered"
            );
        });
    }

    // ─── Port 0xCF9 (PIIX3 reset control) registration/dispatch ───
    // Bochs pci2isa.cc bx_piix3_c::init registers 0x0cf9; bx_piix3_c::write
    // case 0x0cf9 latches the reset type and triggers on bit 2.

    #[test]
    fn pci_reset_port_cf9_registers_and_dispatches_through_io_bus() {
        on_big_stack(|| {
            let mut dm = DeviceManager::new();
            let mut io = BxDevicesC::new();
            let mut pc_system = crate::pc_system::BxPcSystemC::new();
            let mut mem = crate::memory::test_ram();
            dm.register_pci_handlers(&mut io);

            assert_eq!(
                io.write_handlers[0x0CF9].slot,
                DevSlot::PCI,
                "port 0xCF9 write must be registered (Bochs pci2isa.cc init)"
            );
            assert_eq!(
                io.read_handlers[0x0CF9].slot,
                DevSlot::PCI,
                "port 0xCF9 read must be registered (Bochs pci2isa.cc init)"
            );

            // Set reset type = hardware (bit1), then trigger (bit1|bit2) —
            // Bochs pci2isa.cc write case 0x0cf9.
            io.outp(
                PCI_RESET_PORT,
                0x02,
                1,
                0,
                &mut pc_system,
                &mut dm,
                &mut mem,
            );
            io.outp(
                PCI_RESET_PORT,
                0x06,
                1,
                0,
                &mut pc_system,
                &mut dm,
                &mut mem,
            );

            assert_eq!(
                dm.pci2isa.reset_request,
                Some(ResetReason::Hardware),
                "OUT 0xCF9,0x06 with reset_type=hardware must request a hardware reset"
            );

            let value = io.inp(PCI_RESET_PORT, 1, 0, &mut pc_system, &mut dm);
            assert_eq!(
                value, 0x02,
                "read of 0xCF9 must return the stored pci_reset value, not the unhandled sentinel"
            );
        });
    }

    // ─── ELCR writes must reach BxPicC::set_mode (Bochs pci2isa.cc
    // bx_piix3_c::write cases 0x04d0/0x04d1 -> DEV_pic_set_mode) ───

    #[test]
    fn elcr_write_drains_into_pic_set_mode() {
        on_big_stack(|| {
            let mut dm = DeviceManager::new();
            let mut io = BxDevicesC::new();
            let mut pc_system = crate::pc_system::BxPcSystemC::new();
            let mut mem = crate::memory::test_ram();
            dm.register_pci_handlers(&mut io);

            // ELCR1 bit5 -> IRQ5 level-triggered (Bochs pci2isa.cc write case
            // 0x04d0: DEV_pic_set_mode(1, elcr1)).
            io.outp(ELCR1_PORT, 0x20, 1, 0, &mut pc_system, &mut dm, &mut mem);

            assert_eq!(dm.pci2isa.elcr1, 0x20);
            assert!(
                !dm.pci2isa.elcr1_changed,
                "elcr1_changed must be drained by the write dispatch"
            );
            assert_eq!(
                dm.irq.pic().master.edge_level,
                0x20,
                "pic.set_mode(true, elcr1) must mirror ELCR1 into master edge_level"
            );

            // ELCR2 bit2 -> IRQ10 level-triggered (Bochs pci2isa.cc write case
            // 0x04d1: DEV_pic_set_mode(0, elcr2)).
            io.outp(ELCR2_PORT, 0x04, 1, 0, &mut pc_system, &mut dm, &mut mem);

            assert_eq!(dm.pci2isa.elcr2, 0x04);
            assert!(
                !dm.pci2isa.elcr2_changed,
                "elcr2_changed must be drained by the write dispatch"
            );
            assert_eq!(
                dm.irq.pic().slave.edge_level,
                0x04,
                "pic.set_mode(false, elcr2) must mirror ELCR2 into slave edge_level"
            );
        });
    }

    #[test]
    fn level_triggered_irq_keeps_irr_set_after_iac_ack() {
        on_big_stack(|| {
            let mut dm = DeviceManager::new();
            let mut io = BxDevicesC::new();
            let mut pc_system = crate::pc_system::BxPcSystemC::new();
            let mut mem = crate::memory::test_ram();
            dm.register_pci_handlers(&mut io);

            // Mark IRQ5 level-triggered via the real ELCR1 port write path.
            io.outp(ELCR1_PORT, 0x20, 1, 0, &mut pc_system, &mut dm, &mut mem);
            assert_eq!(dm.irq.pic().master.edge_level, 0x20);

            // Unmask IRQ5 and assert the line (a level-triggered device holds
            // the line high until it services the condition).
            dm.irq.pic_mut().master.imr &= !(1 << 5);
            dm.irq.raise(rusty_box_devices::api::IrqLine(5));
            assert_ne!(
                dm.irq.pic().master.irr & (1 << 5),
                0,
                "IRR must be set once the line is raised"
            );

            let vector = dm.irq.acknowledge();
            assert_eq!(vector, dm.irq.pic().master.interrupt_offset + 5);

            // Level-triggered: IRR must stay set after ack because the guest
            // hasn't lowered the line yet (Bochs pic.cc IAC edge_level gate).
            assert_ne!(
                dm.irq.pic().master.irr & (1 << 5),
                0,
                "level-triggered IRQ must keep IRR set after ack"
            );
        });
    }

    // ─── Common PCI config-space read-only filter (Bochs devices.cc
    // bx_pci_device_c::pci_write_handler_common) ───

    #[test]
    fn pci_config_write_blocks_common_readonly_bytes_but_allows_bar_and_command() {
        on_big_stack(|| {
            fn conf_addr(devfunc: u8, reg: u8) -> u32 {
                0x8000_0000u32 | ((devfunc as u32) << 8) | (reg as u32 & 0xFC)
            }

            let mut dm = DeviceManager::new();
            const PIIX3: u8 = 0x08;
            const PCI_IDE: u8 = 0x09;

            // Vendor/device ID (0x00-0x03) must stay read-only.
            let vendor_before = dm.pci2isa.pci_conf[0x00];
            dm.pci_conf_addr = PciConfigAddress::from_bus(conf_addr(PIIX3, 0x00));
            dm.pci_write(PCI_CONFIG_DATA, 0xDEAD_BEEF, IoLen::Dword);
            assert_eq!(
                dm.pci2isa.pci_conf[0x00], vendor_before,
                "vendor ID must stay read-only"
            );

            // Revision + class code (0x08-0x0B) must stay read-only.
            let class_before = dm.pci2isa.pci_conf[0x0A];
            dm.pci_conf_addr = PciConfigAddress::from_bus(conf_addr(PIIX3, 0x08));
            dm.pci_write(PCI_CONFIG_DATA, 0xFFFF_FFFF, IoLen::Dword);
            assert_eq!(
                dm.pci2isa.pci_conf[0x0A], class_before,
                "class code must stay read-only"
            );

            // Header type (0x0E) must stay read-only when a write STARTS
            // there (Bochs gates only on the starting offset).
            let htype_before = dm.pci2isa.pci_conf[0x0E];
            dm.pci_conf_addr = PciConfigAddress::from_bus(conf_addr(PIIX3, 0x0C));
            dm.pci_write(IoPort::new(0x0CFE), 0xFF, IoLen::Byte); // offset 2 -> reg_addr 0x0C+2 = 0x0E
            assert_eq!(
                dm.pci2isa.pci_conf[0x0E], htype_before,
                "header type must stay read-only when the write starts there"
            );

            // Bochs parity quirk: a dword write STARTING at 0x0C (cache-line
            // size, writable) is NOT gated at all, so it reaches the device
            // unfiltered even though it spills into the read-only header-type
            // byte at 0x0E -- Bochs checks only the starting offset, there is
            // no per-byte mid-span protection.
            dm.pci_conf_addr = PciConfigAddress::from_bus(conf_addr(PIIX3, 0x0C));
            dm.pci_write(PCI_CONFIG_DATA, 0xFFFF_FFFF, IoLen::Dword);
            assert_eq!(
                dm.pci2isa.pci_conf[0x0C], 0xFF,
                "cache-line size byte must remain writable"
            );
            assert_eq!(
                dm.pci2isa.pci_conf[0x0D], 0xFF,
                "latency timer byte must remain writable"
            );
            assert_eq!(
                dm.pci2isa.pci_conf[0x0E], 0xFF,
                "a write starting at a writable offset reaches the device \
                 unfiltered even if it spills into a read-only byte (Bochs \
                 devices.cc pci_write_handler_common start-offset-only gate)"
            );

            // Interrupt pin (0x3D) must stay read-only when a write STARTS
            // there.
            let intpin_before = dm.pci2isa.pci_conf[0x3D];
            dm.pci_conf_addr = PciConfigAddress::from_bus(conf_addr(PIIX3, 0x3C));
            dm.pci_write(IoPort::new(0x0CFD), 0xFF, IoLen::Byte); // offset 1 -> reg_addr 0x3C+1 = 0x3D
            assert_eq!(
                dm.pci2isa.pci_conf[0x3D], intpin_before,
                "interrupt pin must stay read-only when the write starts there"
            );

            // Bochs special-cases a write STARTING at 0x3C (interrupt line):
            // only that single byte is stored regardless of io_len, so a
            // dword write starting at 0x3C must NOT reach 0x3D/0x3E/0x3F.
            let byte3e_before = dm.pci2isa.pci_conf[0x3E];
            let byte3f_before = dm.pci2isa.pci_conf[0x3F];
            dm.pci_conf_addr = PciConfigAddress::from_bus(conf_addr(PIIX3, 0x3C));
            dm.pci_write(PCI_CONFIG_DATA, 0xFFFF_FFFF, IoLen::Dword);
            assert_eq!(
                dm.pci2isa.pci_conf[0x3C], 0xFF,
                "interrupt line must remain writable"
            );
            assert_eq!(
                dm.pci2isa.pci_conf[0x3D], intpin_before,
                "a write starting at 0x3C must not reach the interrupt pin \
                 byte -- Bochs clamps it to a single-byte store"
            );
            assert_eq!(
                dm.pci2isa.pci_conf[0x3E], byte3e_before,
                "a write starting at 0x3C must not reach byte 0x3E"
            );
            assert_eq!(
                dm.pci2isa.pci_conf[0x3F], byte3f_before,
                "a write starting at 0x3C must not reach byte 0x3F"
            );

            // Command register (0x04) must remain writable through the filter.
            dm.pci_conf_addr = PciConfigAddress::from_bus(conf_addr(PIIX3, 0x04));
            dm.pci_write(PCI_CONFIG_DATA, 0x0F, IoLen::Byte);
            assert_eq!(
                dm.pci2isa.pci_conf[0x04], 0x0F,
                "command register must remain writable through the filter"
            );

            // BAR4 (PCI IDE BM-DMA base, 0x20) must remain writable through
            // the filter — it is nowhere near the read-only byte set.
            dm.pci_conf_addr = PciConfigAddress::from_bus(conf_addr(PCI_IDE, 0x20));
            dm.pci_write(PCI_CONFIG_DATA, 0x0000_C001, IoLen::Dword);
            assert!(
                dm.ide.bus_master.bmdma_present(),
                "BAR4 write must reach the device through the filter"
            );
        });
    }

    // ─── SMRAM control register (0x72) drives memory shadowing (Bochs pci.cc
    // bx_pci_bridge_c::smram_control -> misc_mem.cc BX_MEM_C::enable_smram /
    // BX_MEM_C::disable_smram) ───

    #[test]
    fn smram_register_write_defers_then_applies_to_memory() {
        on_big_stack(|| {
            use crate::memory::{BxMemC, BxMemoryStubC};

            fn conf_addr(devfunc: u8, reg: u8) -> u32 {
                0x8000_0000u32 | ((devfunc as u32) << 8) | (reg as u32 & 0xFC)
            }

            let mut dm = DeviceManager::new();
            let mut io = BxDevicesC::new();
            let stub = BxMemoryStubC::create_and_init(1 << 20, 1 << 20, 4096).unwrap();
            let mut mem = BxMemC::new(stub, false);

            // Host bridge is devfunc 0x00; SMRAM control lives at 0x72
            // (reg 0x70 + offset 2, since 0x72 & 0xFC == 0x70).
            dm.pci_conf_addr = PciConfigAddress::from_bus(conf_addr(0x00, 0x72));

            // SMRAME|DOPEN (0x48): SMRAM open, unrestricted.
            dm.pci_write(IoPort::new(0xCFE), 0x48, IoLen::Byte);
            assert!(
                dm.pending.contains(PendingPlatformWork::SMRAM),
                "writing 0x72 must set the deferred flag"
            );
            dm.apply_pending_machine_boundary(&mut io, &mut mem, &MmioRegistry::new())
                .unwrap();
            assert!(
                !dm.pending.contains(PendingPlatformWork::SMRAM),
                "drain must clear the flag"
            );
            assert_eq!(
                mem.smram_state(),
                crate::memory::SmramState {
                    available: true,
                    enabled: true,
                    restricted: false
                }
            );

            // SMRAME off (0x02): SMRAM fully disabled.
            dm.pci_conf_addr = PciConfigAddress::from_bus(conf_addr(0x00, 0x72));
            dm.pci_write(IoPort::new(0xCFE), 0x02, IoLen::Byte);
            assert!(dm.pending.contains(PendingPlatformWork::SMRAM));
            dm.apply_pending_machine_boundary(&mut io, &mut mem, &MmioRegistry::new())
                .unwrap();
            assert_eq!(
                mem.smram_state(),
                crate::memory::SmramState {
                    available: false,
                    enabled: false,
                    restricted: false
                }
            );

            // Illegal DOPEN&&DCLS combo (SMRAME|DOPEN|DCLS = 0x68): Bochs
            // BX_PANICs; rusty_box must not crash the host on a guest
            // register write and instead treats it as disabled.
            dm.pci_conf_addr = PciConfigAddress::from_bus(conf_addr(0x00, 0x72));
            dm.pci_write(IoPort::new(0xCFE), 0x68, IoLen::Byte);
            assert!(dm.pending.contains(PendingPlatformWork::SMRAM));
            dm.apply_pending_machine_boundary(&mut io, &mut mem, &MmioRegistry::new())
                .unwrap();
            assert_eq!(
                mem.smram_state(),
                crate::memory::SmramState {
                    available: false,
                    enabled: false,
                    restricted: false
                }
            );
        });
    }

    // ─── PAM config re-applied to memory after guest reset ───────────────────
    //
    // Bochs pci.cc bx_pci_bridge_c::reset() zeroes the PAM config bytes AND
    // re-applies memory type for every PAM area directly
    // (DEV_mem_set_memory_type loop), so the shadow-RAM routing tracks the
    // reset PAM config immediately. rusty_box queues `PendingPlatformWork::PAM`
    // for the shared machine-boundary drain.

    #[test]
    fn pam_config_reapplied_to_memory_after_reset() {
        on_big_stack(|| {
            use crate::memory::{BxMemC, BxMemoryStubC};

            fn conf_addr(devfunc: u8, reg: u8) -> u32 {
                0x8000_0000u32 | ((devfunc as u32) << 8) | (reg as u32 & 0xFC)
            }

            let mut dm = DeviceManager::new();
            let mut io = BxDevicesC::new();
            let stub = BxMemoryStubC::create_and_init(1 << 20, 1 << 20, 4096).unwrap();
            let mut mem = BxMemC::new(stub, false);

            // PAM reg 0x59 controls area 12 (F0000): bit4=read, bit5=write.
            // Enable read+write shadow RAM on it. 0x59 & 0xFC == 0x58, so the
            // byte lands at data port 0xCFC + (0x59 - 0x58) == 0xCFD.
            dm.pci_conf_addr = PciConfigAddress::from_bus(conf_addr(0x00, 0x59));
            dm.pci_write(IoPort::new(0xCFD), 0x30, IoLen::Byte); // area12: read=1, write=1
            assert!(dm.pending.contains(PendingPlatformWork::PAM));
            dm.apply_pending_machine_boundary(&mut io, &mut mem, &MmioRegistry::new())
                .unwrap();
            assert_eq!(
                mem.memory_type(12, 1),
                true,
                "area 12 (F0000) write-shadow must be enabled before reset"
            );

            // Guest hardware reset: PAM config bytes go back to 0, and the
            // memory shadow state must track that -- Bochs re-applies it
            // synchronously inside bx_pci_bridge_c::reset(); rusty_box must
            // defer-and-drain the same way pci_write's PAM branch does.
            dm.reset(ResetReason::Hardware).unwrap();
            assert_eq!(
                dm.pci_bridge.pci_conf[0x59], 0x00,
                "reset must zero the PAM config byte"
            );
            assert!(
                dm.pending.contains(PendingPlatformWork::PAM),
                "reset must mark PAM for re-application to memory"
            );
            dm.apply_pending_machine_boundary(&mut io, &mut mem, &MmioRegistry::new())
                .unwrap();
            assert!(
                !dm.pending.contains(PendingPlatformWork::PAM),
                "drain must clear the flag"
            );
            assert_eq!(
                mem.memory_type(12, 1),
                false,
                "area 12 (F0000) write-shadow must be back to the reset default"
            );
        });
    }
    #[test]
    fn pci_out_applies_pam_smram_and_xbcs_before_resume() {
        on_big_stack(|| {
            use crate::memory::{BxMemC, BxMemoryStubC};

            fn conf_addr(devfunc: u8, reg: u8) -> u32 {
                0x8000_0000u32 | ((devfunc as u32) << 8) | (reg as u32 & 0xFC)
            }

            let mut dm = DeviceManager::new();
            let mut io = BxDevicesC::new();
            let mut pc_system = crate::pc_system::BxPcSystemC::new();
            dm.register_pci_handlers(&mut io);
            let stub = BxMemoryStubC::create_and_init(1 << 20, 1 << 20, 4096).unwrap();
            let mut mem = BxMemC::new(stub, false);

            let pci_addr = PCI_CONFIG_ADDR;
            io.outp(
                pci_addr,
                conf_addr(0x00, 0x59),
                4,
                11,
                &mut pc_system,
                &mut dm,
                &mut mem,
            );
            io.outp(
                IoPort::new(0x0CFD),
                0x30,
                1,
                11,
                &mut pc_system,
                &mut dm,
                &mut mem,
            );
            io.outp(
                pci_addr,
                conf_addr(0x00, 0x72),
                4,
                11,
                &mut pc_system,
                &mut dm,
                &mut mem,
            );
            io.outp(
                IoPort::new(0x0CFE),
                0x48,
                1,
                11,
                &mut pc_system,
                &mut dm,
                &mut mem,
            );
            io.outp(
                pci_addr,
                conf_addr(0x08, 0x4E),
                4,
                11,
                &mut pc_system,
                &mut dm,
                &mut mem,
            );
            io.outp(
                IoPort::new(0x0CFE),
                0x04,
                1,
                11,
                &mut pc_system,
                &mut dm,
                &mut mem,
            );

            assert!(io.take_scheduler_boundary_requested());
            assert!(dm.pending.contains(PendingPlatformWork::PAM));
            assert!(dm.pending.contains(PendingPlatformWork::SMRAM));
            assert!(dm.pending.contains(PendingPlatformWork::BIOS_WRITE));
            assert!(!mem.memory_type(12, 1));
            assert_eq!(
                mem.smram_state(),
                crate::memory::SmramState {
                    available: false,
                    enabled: false,
                    restricted: false
                }
            );
            assert!(!mem.bios_write_enabled());

            dm.apply_pending_machine_boundary(&mut io, &mut mem, &MmioRegistry::new())
                .unwrap();
            assert!(mem.memory_type(12, 1));
            assert_eq!(
                mem.smram_state(),
                crate::memory::SmramState {
                    available: true,
                    enabled: true,
                    restricted: false
                }
            );
            assert!(mem.bios_write_enabled());
            assert!(!dm.has_pending_machine_boundary());
        });
    }

    #[test]
    fn acpi_bar_moves_unregister_old_ranges_synchronously() {
        on_big_stack(|| {
            let mut emu = guest_emulator(false);

            guest_pci_bar_write(&mut emu, 0x0B, 0x40, 0x0000_B001).unwrap();
            guest_pci_bar_write(&mut emu, 0x0B, 0x90, 0x0000_B101).unwrap();
            assert_eq!(emu.devices.read_handlers[0xB000].slot, DevSlot::ACPI);
            assert_eq!(emu.devices.write_handlers[0xB100].slot, DevSlot::ACPI);
            let _ = guest_inb(&mut emu, IoPort::new(0xB000)).unwrap();
            let _ = guest_inb(&mut emu, IoPort::new(0xB100)).unwrap();

            guest_pci_bar_write(&mut emu, 0x0B, 0x40, 0x0000_C001).unwrap();
            guest_pci_bar_write(&mut emu, 0x0B, 0x90, 0x0000_C101).unwrap();
            assert_eq!(emu.devices.read_handlers[0xB000].slot, DevSlot::NONE);
            assert_eq!(emu.devices.write_handlers[0xB100].slot, DevSlot::NONE);
            assert_eq!(emu.devices.read_handlers[0xC000].slot, DevSlot::ACPI);
            assert_eq!(emu.devices.write_handlers[0xC100].slot, DevSlot::ACPI);
            let _ = guest_inb(&mut emu, IoPort::new(0xC000)).unwrap();
            let _ = guest_inb(&mut emu, IoPort::new(0xC100)).unwrap();
        });
    }
    #[test]
    fn platform_snapshot_restores_port92_a20_and_pending_reset() {
        on_big_stack(|| {
            use crate::memory::{BxMemC, BxMemoryStubC};
            use crate::snapshot::SnapshotReader;

            let mut source = DeviceManager::new();
            source.port92.write(0x01);
            assert!(source.port92.reset_request.is_some());
            source.pci_conf_addr = PciConfigAddress::from_bus(0x8000_0900);
            source.pending.insert(PendingPlatformWork::PAM);

            let mut saved = Vec::new();
            source.save_snapshot_v3_body(&mut saved).unwrap();

            let mut target = DeviceManager::new();
            let mut io = BxDevicesC::new();
            let mut mem = BxMemC::new(
                BxMemoryStubC::create_and_init(1 << 20, 1 << 20, 4096).unwrap(),
                false,
            );
            io.init(&mut mem).unwrap();
            target.register_pci_handlers(&mut io);
            target.register_fw_cfg_handlers(&mut io);
            target.pci_conf_addr = PciConfigAddress::from_bus(0xA000_0000);

            assert_eq!(
                io.read_handlers[usize::from(PORT_92H.get())].slot,
                DevSlot::PORT92
            );
            assert_eq!(io.write_handlers[0x0CF8].slot, DevSlot::PCI);
            assert_eq!(io.read_handlers[0x0511].slot, DevSlot::FW_CFG);

            let mut reader = SnapshotReader::new(saved.as_slice(), saved.len() as u64).unwrap();
            let restored = target.restore_snapshot_v3_body(&mut reader).unwrap();
            reader.finish_exact().unwrap();

            assert_eq!(target.port92.value, 0x01);
            assert_eq!(
                target.port92.read(),
                0x00,
                "the guest-visible A20 gate is disabled"
            );
            assert_eq!(restored.port92_a20_gate, false);
            assert!(restored.port92_a20_change_pending);
            assert_eq!(restored.port92_reset_request, Some(ResetReason::Software));
            assert!(
                target.has_pending_machine_boundary(),
                "restored A20 and reset effects must remain queued for the machine boundary"
            );
            assert_eq!(restored.pci_conf_addr, source.pci_conf_addr);
            assert!(restored.pending.contains(PendingPlatformWork::PAM));
            assert_eq!(
                target.pci_conf_addr.bus_bits(),
                0xA000_0000,
                "component decode must not overwrite the live latch before the commit"
            );

            assert_eq!(
                io.read_handlers[usize::from(PORT_92H.get())].slot,
                DevSlot::PORT92
            );
            assert_eq!(io.write_handlers[0x0CF8].slot, DevSlot::PCI);
            assert_eq!(io.read_handlers[0x0511].slot, DevSlot::FW_CFG);
        });
    }
}
