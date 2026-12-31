//! QEMU firmware configuration device state from `hw/nvram/fw_cfg.c`.

use core::fmt;

use super::{
    DeviceSection, DeviceSubsection, FramingFault, MigrationSectionVersion, SectionReader,
};
use crate::snap::{ByteCount, SnapError, SnapRead, SnapWrite};

const NAME: &[u8] = b"fw_cfg";
const DMA: &[u8] = b"fw_cfg/dma";
const ACPI_REGIONS: &[u8] = b"fw_cfg/acpi_mr";

wire_unit!(FirmwareSelector, u16, wire);
wire_unit!(FirmwareCursor, u32, bytes);
wire_unit!(FirmwareDmaAddress, u64, physical_address);

impl FirmwareSelector {
    pub const INVALID: Self = Self::from_wire(u16::MAX);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirmwareStateVersion {
    V1,
    V2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareAcpiRegions {
    pub tables: ByteCount,
    pub linker: ByteCount,
    pub rsdp: ByteCount,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareConfiguration {
    pub version: FirmwareStateVersion,
    pub selector: FirmwareSelector,
    pub cursor: FirmwareCursor,
    pub dma: Option<FirmwareDmaAddress>,
    pub acpi: Option<FirmwareAcpiRegions>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirmwareStateFault {
    Framing(FramingFault),
    Section { found: DeviceSection },
    Subsection { found: DeviceSubsection },
    DuplicateSubsection { found: DeviceSubsection },
    LegacyCursor { found: FirmwareCursor },
}

impl fmt::Display for FirmwareStateFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU firmware state: {self:?}")
    }
}

impl core::error::Error for FirmwareStateFault {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        if let Self::Framing(source) = self {
            return Some(source);
        }
        None
    }
}

impl FirmwareConfiguration {
    pub fn read<R: SnapRead>(
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> Result<Self, SnapError<FirmwareStateFault, R::Error>> {
        let version = match section.version().wire() {
            1 => Some(FirmwareStateVersion::V1),
            2 => Some(FirmwareStateVersion::V2),
            _ => None,
        }
        .filter(|_| section.name().as_bytes() == NAME && section.instance().wire() == 0)
        .ok_or(SnapError::Rejected(FirmwareStateFault::Section {
            found: *section,
        }))?;
        let selector = FirmwareSelector::from_wire(source.read_be_u16()?);
        let cursor = FirmwareCursor::from_wire(match version {
            FirmwareStateVersion::V1 => u32::from(source.read_be_u16()?),
            FirmwareStateVersion::V2 => source.read_be_u32()?,
        });
        let mut state = Self {
            version,
            selector,
            cursor,
            dma: None,
            acpi: None,
        };
        while let Some(found) = source
            .read_subsection(NAME)
            .map_err(|error| error.map_fault(FirmwareStateFault::Framing))?
        {
            match (found.name().as_bytes(), found.version().wire()) {
                (DMA, 0) if state.dma.is_none() => {
                    state.dma = Some(FirmwareDmaAddress::from_wire(source.read_be_u64()?));
                }
                (ACPI_REGIONS, 1) if state.acpi.is_none() => {
                    state.acpi = Some(FirmwareAcpiRegions {
                        tables: ByteCount::new(source.read_be_u64()?),
                        linker: ByteCount::new(source.read_be_u64()?),
                        rsdp: ByteCount::new(source.read_be_u64()?),
                    });
                }
                (DMA, 0) | (ACPI_REGIONS, 1) => {
                    return Err(SnapError::Rejected(
                        FirmwareStateFault::DuplicateSubsection { found },
                    ));
                }
                _ => {
                    return Err(SnapError::Rejected(FirmwareStateFault::Subsection {
                        found,
                    }));
                }
            }
        }
        Ok(state)
    }

    pub fn write<W: SnapWrite>(
        self,
        target: &mut W,
    ) -> Result<(), SnapError<FirmwareStateFault, W::Error>> {
        let short_cursor = match self.version {
            FirmwareStateVersion::V1 => Some(u16::try_from(self.cursor.bytes()).map_err(|_| {
                SnapError::Rejected(FirmwareStateFault::LegacyCursor { found: self.cursor })
            })?),
            FirmwareStateVersion::V2 => None,
        };
        target.write_bytes(&self.selector.wire().to_be_bytes())?;
        if let Some(cursor) = short_cursor {
            target.write_bytes(&cursor.to_be_bytes())?;
        } else {
            target.write_bytes(&self.cursor.bytes().to_be_bytes())?;
        }
        if let Some(dma) = self.dma {
            write_subsection(target, DMA, MigrationSectionVersion::from_wire(0))?;
            target.write_bytes(&dma.physical_address().to_be_bytes())?;
        }
        if let Some(acpi) = self.acpi {
            write_subsection(target, ACPI_REGIONS, MigrationSectionVersion::from_wire(1))?;
            target.write_bytes(&acpi.tables.bytes().to_be_bytes())?;
            target.write_bytes(&acpi.linker.bytes().to_be_bytes())?;
            target.write_bytes(&acpi.rsdp.bytes().to_be_bytes())?;
        }
        Ok(())
    }
}

fn write_subsection<W: SnapWrite>(
    target: &mut W,
    name: &[u8],
    version: MigrationSectionVersion,
) -> Result<(), SnapError<FirmwareStateFault, W::Error>> {
    DeviceSubsection::new(name, version)
        .map_err(FirmwareStateFault::Framing)
        .map_err(SnapError::Rejected)?
        .write(target)?;
    Ok(())
}
