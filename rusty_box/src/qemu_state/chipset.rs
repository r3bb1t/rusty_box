use rusty_box_core::snap::qemu::{MigrationSectionVersion, SectionReader};
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};

use super::wire::Wire;
use super::{PcStateFault, PcStateResult, check_subsection, read_subsection, write_subsection};
use crate::cpu::Instrumentation;
use crate::emulator::{Emulator, SliceEngine};
use crate::iodev::devices::PciConfigAddress;
#[cfg(feature = "alloc")]
pub use crate::iodev::fw_cfg::{
    FwCfgRestoreFault, PcFirmwareCatalog, PcFirmwareFileName, PcFirmwareMemory, PcFirmwareRegion,
    PcFwCfgSelector,
};

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct VapicHandlers {
        pub set_tpr: u32,
        pub set_tpr_eax: u32,
        pub get_tpr: [u32; 8],
        pub get_tpr_stack: u32,
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct VapicRomState {
        unused_signature: [u8; 8],
        pub virtual_address: u32,
        pub fixup_start: u32,
        pub fixup_end: u32,
        pub vapic_virtual_address: u32,
        pub vapic_size: u32,
        pub vcpu_shift: u32,
        pub real_tpr_address: u32,
        pub uniprocessor: VapicHandlers,
        pub multiprocessor: VapicHandlers,
    }
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VapicMode {
    Inactive = 0,
    Active = 1,
    Standby = 2,
}

/// Software vAPIC option ROM state (`hw/i386/vapic.c`, `kvm-tpr-opt` v1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VapicState {
    pub rom: VapicRomState,
    pub mode: VapicMode,
    pub real_tpr_address: u32,
    pub rom_state_virtual_address: u32,
    pub vapic_physical_address: u32,
    pub rom_state_physical_address: u32,
}

impl VapicState {
    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let rom = VapicRomState::read(source)?;
        let mode = match source.read_be_u32()? {
            0 => VapicMode::Inactive,
            1 => VapicMode::Active,
            2 => VapicMode::Standby,
            found => return Err(SnapError::Rejected(PcStateFault::VapicMode { found })),
        };
        Ok(Self {
            rom,
            mode,
            real_tpr_address: source.read_be_u32()?,
            rom_state_virtual_address: source.read_be_u32()?,
            vapic_physical_address: source.read_be_u32()?,
            rom_state_physical_address: source.read_be_u32()?,
        })
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.rom.write(target)?;
        (self.mode as u32).write(target)?;
        self.real_tpr_address.write(target)?;
        self.rom_state_virtual_address.write(target)?;
        self.vapic_physical_address.write(target)?;
        self.rom_state_physical_address.write(target)
    }
}

/// Conventional PCI config space and interrupt pins of the Intel 82441FX.
/// The v3 I440FX body embeds a v2 PCIDevice (`hw/pci-host/i440fx.c`).
#[derive(Debug, PartialEq, Eq)]
pub struct I440FxState {
    config: [u8; 256],
    pub interrupts: [bool; 4],
    unused_smm: u8,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ConventionalPciState {
    pub(super) config: [u8; 256],
    pub(super) interrupts: [bool; 4],
}

pub(super) struct PciIdentity {
    pub(super) vendor: u16,
    pub(super) device: u16,
}

impl I440FxState {
    pub const fn config(&self) -> &[u8; 256] {
        &self.config
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let ConventionalPciState { config, interrupts } = ConventionalPciState::read(
            source,
            PciIdentity {
                vendor: 0x8086,
                device: 0x1237,
            },
        )?;
        Ok(Self {
            config,
            interrupts,
            unused_smm: source.read_u8()?,
        })
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        write_conventional_pci(target, &self.config, self.interrupts)?;
        target.write_u8(self.unused_smm)
    }
}

impl ConventionalPciState {
    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
        expected: PciIdentity,
    ) -> PcStateResult<Self, R::Error> {
        let found = MigrationSectionVersion::from_wire(source.read_be_u32()?);
        if found.wire() != 2 {
            return Err(SnapError::Rejected(PcStateFault::PciDeviceVersion {
                found,
            }));
        }
        let mut config = [0; 256];
        source.read_bytes(&mut config)?;
        let vendor = u16::from_le_bytes([config[0], config[1]]);
        let device = u16::from_le_bytes([config[2], config[3]]);
        if vendor != expected.vendor || device != expected.device {
            return Err(SnapError::Rejected(PcStateFault::PciDeviceIdentity {
                vendor,
                device,
            }));
        }
        let interrupts = read_interrupt_levels(source)?;
        Ok(Self { config, interrupts })
    }
}

fn read_interrupt_levels<R: SnapRead>(
    source: &mut SectionReader<R>,
) -> PcStateResult<[bool; 4], R::Error> {
    let mut interrupts = [false; 4];
    for (pin, level) in interrupts.iter_mut().enumerate() {
        *level = match source.read_be_u32()? {
            0 => false,
            1 => true,
            found => {
                return Err(SnapError::Rejected(PcStateFault::PciInterruptLevel {
                    pin: pin as u8,
                    found,
                }));
            }
        };
    }
    Ok(interrupts)
}

pub(super) fn write_conventional_pci<W: SnapWrite>(
    target: &mut W,
    config: &[u8; 256],
    interrupts: [bool; 4],
) -> StreamResult<W::Error> {
    2_u32.write(target)?;
    target.write_bytes(config)?;
    for level in interrupts {
        u32::from(level).write(target)?;
    }
    Ok(())
}

const PIIX3: &[u8] = b"PIIX3";
const PIIX3_RESET_CONTROL: &[u8] = b"PIIX3/rcr";

/// QEMU 11.2 `hw/isa/piix.c` PIIX3 PCI-ISA bridge. The legacy PIRQ
/// levels are a wire copy. QEMU rebuilds routing from the PCI bus state.
#[derive(Debug, PartialEq, Eq)]
pub struct Piix3State {
    pci: ConventionalPciState,
    pub legacy_pirq_levels: [bool; 4],
    reset_control: Option<u8>,
}

impl Piix3State {
    pub const fn config(&self) -> &[u8; 256] {
        &self.pci.config
    }

    pub const fn interrupts(&self) -> [bool; 4] {
        self.pci.interrupts
    }

    pub fn reset_type_selected(&self) -> bool {
        self.reset_control.is_some_and(|control| control & 2 != 0)
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let pci = ConventionalPciState::read(
            source,
            PciIdentity {
                vendor: 0x8086,
                device: 0x7000,
            },
        )?;
        let legacy_pirq_levels = read_interrupt_levels(source)?;
        let mut reset_control = None;
        while let Some(subsection) = read_subsection(source, PIIX3)? {
            if subsection.name().as_bytes() != PIIX3_RESET_CONTROL {
                return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                    subsection,
                }));
            }
            check_subsection(subsection, 1)?;
            if reset_control.is_some() {
                return Err(SnapError::Rejected(PcStateFault::DuplicateSubsection {
                    subsection,
                }));
            }
            reset_control = Some(u8::read(source)?);
        }
        Ok(Self {
            pci,
            legacy_pirq_levels,
            reset_control,
        })
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        write_conventional_pci(target, self.config(), self.interrupts())?;
        for level in self.legacy_pirq_levels {
            u32::from(level).write(target)?;
        }
        if let Some(control) = &self.reset_control {
            write_subsection(target, PIIX3_RESET_CONTROL, 1, control)?;
        }
        Ok(())
    }
}

wire_state! {
    /// PCI configuration mechanism 1 address latch (`PCIHost` v1).
    #[derive(Debug, PartialEq, Eq)]
    pub struct PciHostState {
        pub config_address: u32,
    }
}

impl PciHostState {
    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.write(target)
    }
}

/// Four routed PCI IRQ counts on the i440FX root bus (`PCIBUS` v1).
#[derive(Debug, PartialEq, Eq)]
pub struct PciBusState {
    pub interrupt_counts: [i32; 4],
}

impl PciBusState {
    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let found = i32::read(source)?;
        if found != 4 {
            return Err(SnapError::Rejected(PcStateFault::PciBusInterruptCount {
                found,
            }));
        }
        Ok(Self {
            interrupt_counts: Wire::read(source)?,
        })
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        4_i32.write(target)?;
        self.interrupt_counts.write(target)
    }
}

/// Companion VMState records for the i440FX root bus and PIIX3 ISA bridge.
#[derive(Debug, PartialEq, Eq)]
pub struct PciChipsetState {
    pub i440fx: I440FxState,
    pub pci_host: PciHostState,
    pub pci_bus: PciBusState,
    pub piix3: Piix3State,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PciChipsetRestoreFault {
    #[error("the QEMU chipset requires an enabled PCI root bus")]
    PciDisabled,
    #[error("the QEMU chipset requires the fixed I/O APIC mapping")]
    IoApicMapping,
    #[error("the QEMU chipset profile is inactive")]
    InactiveProfile,
    #[error("the chipset has pending mapping, reset, or trigger-mode work")]
    PendingBoundary,
    #[error("the destination has tracked PCI interrupt activity")]
    ActiveNativePciIrq,
    #[error("i440FX configuration byte {offset:#x} has unsupported value {found:#x}")]
    I440FxConfig { offset: u8, found: u8 },
    #[error("PIIX3 configuration byte {offset:#x} has unsupported value {found:#x}")]
    Piix3Config { offset: u8, found: u8 },
    #[error("the reserved i440FX SMM wire byte is {0:#x}")]
    ReservedSmm(u8),
    #[error("i440FX INTx pin {0} is asserted")]
    I440FxInterrupt(u8),
    #[error("PIIX3 INTx pin {0} is asserted")]
    Piix3Interrupt(u8),
    #[error("PCI bus PIRQ {pin} has unsupported source count {count}")]
    PciBusInterrupt { pin: u8, count: i32 },
    #[error("PIIX3 PIRQ {0} has a high legacy interrupt copy")]
    LegacyPirqInterrupt(u8),
    #[error("PIIX3 reset-control value {0:#x} is unsupported")]
    ResetControl(u8),
}

fn validate_qemu_chipset(
    i440fx: &I440FxState,
    pci_bus: &PciBusState,
    piix3: &Piix3State,
) -> Result<(), PciChipsetRestoreFault> {
    for (offset, expected) in [(0x08, 2), (0x09, 0), (0x0A, 0), (0x0B, 6), (0x0E, 0)] {
        let found = i440fx.config[usize::from(offset)];
        if found != expected {
            return Err(PciChipsetRestoreFault::I440FxConfig { offset, found });
        }
    }
    for (offset, expected) in [(0x08, 0), (0x09, 0), (0x0A, 1), (0x0B, 6), (0x0E, 0x80)] {
        let found = piix3.config()[usize::from(offset)];
        if found != expected {
            return Err(PciChipsetRestoreFault::Piix3Config { offset, found });
        }
    }
    if i440fx.unused_smm != 0 {
        return Err(PciChipsetRestoreFault::ReservedSmm(i440fx.unused_smm));
    }
    if let Some(pin) = i440fx.interrupts.iter().position(|&level| level) {
        return Err(PciChipsetRestoreFault::I440FxInterrupt(pin as u8));
    }
    if let Some(pin) = piix3.interrupts().iter().position(|&level| level) {
        return Err(PciChipsetRestoreFault::Piix3Interrupt(pin as u8));
    }
    for (pin, &count) in pci_bus.interrupt_counts.iter().enumerate() {
        if count != 0 {
            return Err(PciChipsetRestoreFault::PciBusInterrupt {
                pin: pin as u8,
                count,
            });
        }
    }
    if let Some(pin) = piix3.legacy_pirq_levels.iter().position(|&level| level) {
        return Err(PciChipsetRestoreFault::LegacyPirqInterrupt(pin as u8));
    }
    let reset_control = piix3.reset_control.unwrap_or(0);
    if reset_control & !2 != 0 {
        return Err(PciChipsetRestoreFault::ResetControl(reset_control));
    }
    Ok(())
}

impl<T: Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Validate and install the stock root PCI registers. Call
    /// `service_scheduler_boundary(0)` to commit PAM, SMRAM and ROM mapping
    /// changes before running the guest or capturing the chipset.
    ///
    /// PCI interrupt source counts must be zero on this profile. The PIC
    /// ELCR and its input state are installed separately by the PIC restore.
    pub fn restore_qemu_chipset(
        &mut self,
        i440fx: &I440FxState,
        pci_host: &PciHostState,
        pci_bus: &PciBusState,
        piix3: &Piix3State,
    ) -> Result<(), PciChipsetRestoreFault> {
        validate_qemu_chipset(i440fx, pci_bus, piix3)?;
        self.check_qemu_chipset_boundary()?;
        let manager = &mut self.device_manager;
        manager.pci_bridge.install_qemu_config(i440fx.config());
        manager
            .pci2isa
            .install_qemu_config(piix3.config(), piix3.reset_control.unwrap_or(0));
        manager.pci_conf_addr = PciConfigAddress::from_bus(pci_host.config_address);
        manager.stage_qemu_chipset_mapping();
        Ok(())
    }

    /// Capture the current QEMU PCI registers at a committed boundary.
    pub fn capture_qemu_chipset(&self) -> Result<PciChipsetState, PciChipsetRestoreFault> {
        self.check_qemu_chipset_boundary()?;
        let manager = &self.device_manager;
        if !manager.pci_bridge.uses_qemu_config() || !manager.pci2isa.uses_qemu_config() {
            return Err(PciChipsetRestoreFault::InactiveProfile);
        }
        let state = PciChipsetState {
            i440fx: I440FxState {
                config: manager.pci_bridge.pci_conf,
                interrupts: [false; 4],
                unused_smm: 0,
            },
            pci_host: PciHostState {
                config_address: manager.pci_conf_addr.bus_bits(),
            },
            pci_bus: PciBusState {
                interrupt_counts: [0; 4],
            },
            piix3: Piix3State {
                pci: ConventionalPciState {
                    config: manager.pci2isa.pci_conf,
                    interrupts: [false; 4],
                },
                legacy_pirq_levels: [false; 4],
                reset_control: (manager.pci2isa.pci_reset != 0)
                    .then_some(manager.pci2isa.pci_reset),
            },
        };
        validate_qemu_chipset(&state.i440fx, &state.pci_bus, &state.piix3)?;
        Ok(state)
    }

    fn check_qemu_chipset_boundary(&self) -> Result<(), PciChipsetRestoreFault> {
        if !self.devices.is_pci_enabled() {
            return Err(PciChipsetRestoreFault::PciDisabled);
        }
        let manager = &self.device_manager;
        let ioapic = manager.irq.ioapic();
        if !ioapic.is_enabled() || ioapic.base_address() != 0xFEC0_0000 {
            return Err(PciChipsetRestoreFault::IoApicMapping);
        }
        if manager.qemu_chipset_mapping_pending()
            || manager.pci2isa.elcr1_changed
            || manager.pci2isa.elcr2_changed
            || self.reset_is_pending()
        {
            return Err(PciChipsetRestoreFault::PendingBoundary);
        }
        if manager.pci2isa.has_pci_irq_activity() {
            return Err(PciChipsetRestoreFault::ActiveNativePciIrq);
        }
        Ok(())
    }
}

const FW_CFG_DMA: &[u8] = b"fw_cfg/dma";
const FW_CFG_ACPI_MEMORY: &[u8] = b"fw_cfg/acpi_mr";

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct FwCfgAcpiMemory {
        pub table_size: u64,
        pub linker_size: u64,
        pub rsdp_size: u64,
    }
}

/// Firmware configuration cursor and memory sizes (`hw/nvram/fw_cfg.c`, v2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FwCfgState {
    pub entry: u16,
    pub offset: u32,
    pub dma_address: Option<u64>,
    pub acpi_memory: Option<FwCfgAcpiMemory>,
}

impl FwCfgState {
    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let mut state = Self {
            entry: source.read_be_u16()?,
            offset: source.read_be_u32()?,
            dma_address: None,
            acpi_memory: None,
        };
        while let Some(subsection) = read_subsection(source, b"fw_cfg")? {
            match subsection.name().as_bytes() {
                FW_CFG_DMA if state.dma_address.is_none() => {
                    check_subsection(subsection, 0)?;
                    state.dma_address = Some(source.read_be_u64()?);
                }
                FW_CFG_ACPI_MEMORY if state.acpi_memory.is_none() => {
                    check_subsection(subsection, 1)?;
                    state.acpi_memory = Some(FwCfgAcpiMemory::read(source)?);
                }
                FW_CFG_DMA | FW_CFG_ACPI_MEMORY => {
                    return Err(SnapError::Rejected(PcStateFault::DuplicateSubsection {
                        subsection,
                    }));
                }
                _ => {
                    return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                        subsection,
                    }));
                }
            }
        }
        Ok(state)
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        self.entry.write(target)?;
        self.offset.write(target)?;
        if let Some(address) = self.dma_address.as_ref() {
            write_subsection(target, FW_CFG_DMA, 0, address)?;
        }
        if let Some(memory) = self.acpi_memory.as_ref() {
            write_subsection(target, FW_CFG_ACPI_MEMORY, 1, memory)?;
        }
        Ok(())
    }
}

#[cfg(feature = "alloc")]
impl<T: Instrumentation, E: SliceEngine<T>> Emulator<T, E> {
    /// Capture the live fw_cfg cursor over a restored catalog, using the
    /// original ACPI allocation metadata. Returns `None` for native catalogs.
    pub fn capture_qemu_fw_cfg(&self, source: FwCfgState) -> Option<FwCfgState> {
        self.device_manager.fw_cfg.capture_qemu_cursor(source)
    }

    /// Restore the saved fw_cfg cursor, DMA address and ACPI firmware regions.
    pub fn restore_qemu_fw_cfg(
        &mut self,
        saved: &FwCfgState,
        acpi: Option<&super::AcpiBuildState>,
        memory: PcFirmwareMemory,
    ) -> Result<(), FwCfgRestoreFault> {
        self.device_manager.fw_cfg.restore_qemu(saved, acpi, memory)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_chipset_validation_refuses_unknown_pci_interrupt_sources() {
        let mut i440fx_config = [0; 256];
        i440fx_config[..12].copy_from_slice(&[0x86, 0x80, 0x37, 0x12, 3, 1, 0, 0, 2, 0, 0, 6]);
        let i440fx = I440FxState {
            config: i440fx_config,
            interrupts: [false; 4],
            unused_smm: 0,
        };
        let mut piix3_config = [0; 256];
        piix3_config[..12].copy_from_slice(&[0x86, 0x80, 0, 0x70, 3, 1, 0, 2, 0, 0, 1, 6]);
        piix3_config[0x0E] = 0x80;
        piix3_config[0x60..=0x63].copy_from_slice(&[10, 10, 11, 11]);
        let mut piix3 = Piix3State {
            pci: ConventionalPciState {
                config: piix3_config,
                interrupts: [false; 4],
            },
            legacy_pirq_levels: [false; 4],
            reset_control: Some(2),
        };
        let mut pci_bus = PciBusState {
            interrupt_counts: [0; 4],
        };
        assert_eq!(validate_qemu_chipset(&i440fx, &pci_bus, &piix3), Ok(()));

        pci_bus.interrupt_counts[2] = 1;
        assert_eq!(
            validate_qemu_chipset(&i440fx, &pci_bus, &piix3),
            Err(PciChipsetRestoreFault::PciBusInterrupt { pin: 2, count: 1 })
        );
        pci_bus.interrupt_counts[2] = 0;
        piix3.legacy_pirq_levels[2] = true;
        assert_eq!(
            validate_qemu_chipset(&i440fx, &pci_bus, &piix3),
            Err(PciChipsetRestoreFault::LegacyPirqInterrupt(2))
        );
    }
}
