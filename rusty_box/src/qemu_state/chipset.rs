use rusty_box_core::snap::qemu::{MigrationSectionVersion, SectionReader};
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};

use super::wire::Wire;
use super::{PcStateFault, PcStateResult, check_subsection, read_subsection, write_subsection};

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    pub struct VapicHandlers {
        pub set_tpr: u32,
        pub set_tpr_eax: u32,
        pub get_tpr: [u32; 8],
        pub get_tpr_stack: u32,
    }
}

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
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
#[derive(Debug, PartialEq, Eq)]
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

const FW_CFG_DMA: &[u8] = b"fw_cfg/dma";
const FW_CFG_ACPI_MEMORY: &[u8] = b"fw_cfg/acpi_mr";

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    pub struct FwCfgAcpiMemory {
        pub table_size: u64,
        pub linker_size: u64,
        pub rsdp_size: u64,
    }
}

/// Firmware configuration cursor and memory sizes (`hw/nvram/fw_cfg.c`, v2).
#[derive(Debug, PartialEq, Eq)]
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
