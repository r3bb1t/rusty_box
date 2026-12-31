//! QEMU `virt` firmware MMIO and ACPI builder state for a configured catalog.

use core::fmt;

use rusty_box_core::snap::qemu::DeviceSection;
use rusty_box_core::snap::qemu::firmware::{
    FirmwareAcpiRegions, FirmwareConfiguration, FirmwareCursor, FirmwareDmaAddress,
    FirmwareSelector, FirmwareStateVersion,
};
use rusty_box_core::snap::{ByteCount, SnapError, SnapRead, SnapWrite, StreamResult};

use crate::bus::{AccessWidth, BusFault, PhysAddr, RegOffset, le_value};

const DMA_SIGNATURE: &[u8; 8] = b"QEMU CFG";
const DMA_ERROR: u32 = 1;
const DMA_READ: u32 = 2;
const DMA_SKIP: u32 = 4;
const DMA_SELECT: u32 = 8;
const DMA_WRITE: u32 = 16;
const SELECTOR_INDEX_MASK: u16 = 0x3FFF;
// virt-11.2 uses 32 file slots following its 32 builtin slots by default.
const DEFAULT_ENTRY_LIMIT: u16 = 0x40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmAcpiBuildState {
    NeedsUpdate,
    Patched,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodedAcpiPatchedFlag(pub u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmAcpiBuildFault {
    Section { found: DeviceSection },
    PatchedFlag { found: EncodedAcpiPatchedFlag },
}

impl fmt::Display for ArmAcpiBuildFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU Arm ACPI builder: {self:?}")
    }
}

impl core::error::Error for ArmAcpiBuildFault {}

impl ArmAcpiBuildState {
    pub fn read<R: SnapRead>(
        section: &DeviceSection,
        source: &mut R,
    ) -> Result<Self, SnapError<ArmAcpiBuildFault, R::Error>> {
        if section.name().as_bytes() != b"virt_acpi_build"
            || section.instance().wire() != 0
            || section.version().wire() != 1
        {
            return Err(SnapError::Rejected(ArmAcpiBuildFault::Section {
                found: *section,
            }));
        }
        match source.read_u8()? {
            0 => Ok(Self::NeedsUpdate),
            1 => Ok(Self::Patched),
            byte => Err(SnapError::Rejected(ArmAcpiBuildFault::PatchedFlag {
                found: EncodedAcpiPatchedFlag(byte),
            })),
        }
    }

    pub fn write<W: SnapWrite>(self, target: &mut W) -> StreamResult<W::Error> {
        target.write_u8(u8::from(self == Self::Patched))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirmwareAcpiState {
    Absent,
    Configured {
        regions: Option<FirmwareAcpiRegions>,
        builder: ArmAcpiBuildState,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum FirmwareRestoreFault<E> {
    MissingAcpiBuilder,
    Selector { found: FirmwareSelector },
    Catalog(E),
}

impl<E: fmt::Debug> fmt::Display for FirmwareRestoreFault<E> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU Arm firmware restore: {self:?}")
    }
}

impl<E: core::error::Error + 'static> core::error::Error for FirmwareRestoreFault<E> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Catalog(source) => Some(source),
            _ => None,
        }
    }
}

/// Entries are supplied by the matching destination board and firmware
/// configuration. An absent entry returns zeros. The selection hook prepares
/// callback-backed entries such as generated ACPI tables before the first read.
pub trait FirmwareCatalog {
    type RestoreError;

    /// Validate the ACPI configuration and apply the saved RAM-backed region
    /// lengths and rebuild flag before any resumed guest access.
    fn restore_acpi(&mut self, acpi: FirmwareAcpiState) -> Result<(), Self::RestoreError>;

    /// A callback-backed catalog may report its current ACPI rebuild flag.
    fn acpi_build_state(&self) -> Option<ArmAcpiBuildState> {
        None
    }

    /// Lengths of callback-backed RAM entries, if the catalog manages them.
    fn acpi_regions(&self) -> Option<FirmwareAcpiRegions> {
        None
    }

    /// Reset callback-backed entries according to this catalog's board policy.
    fn reset(&mut self) {}

    fn select(&mut self, selector: FirmwareSelector);
    fn entry(&self, selector: FirmwareSelector) -> Option<&[u8]>;

    /// Return the writable part of a DMA-writable entry. Implementations with
    /// write callbacks can observe the completed operation in `written`.
    fn writable_entry(&mut self, selector: FirmwareSelector) -> Option<&mut [u8]>;
    fn written(&mut self, selector: FirmwareSelector, at: FirmwareCursor, count: ByteCount);
}

/// Firmware DMA targets guest RAM, with the same write accounting as other
/// bus-master devices. The backend bounds every physical range.
pub trait FirmwareDmaMemory {
    fn read(&mut self, at: PhysAddr, out: &mut [u8]) -> Result<(), BusFault>;
    fn write(&mut self, at: PhysAddr, data: &[u8]) -> Result<(), BusFault>;
    fn zero(&mut self, at: PhysAddr, length: ByteCount) -> Result<(), BusFault>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirmwareRegisterWrite {
    Register,
    DmaComplete,
    DmaError(BusFault),
    DmaStatusUnmapped { request: PhysAddr, fault: BusFault },
}

/// MMIO controller for the pinned Arm `virt` profile with the stock file-slot
/// count and DMA window. The supplied catalog owns the destination entries.
pub struct QemuVirtFirmware<C> {
    state: FirmwareConfiguration,
    catalog: C,
}

impl<C: FirmwareCatalog> QemuVirtFirmware<C> {
    pub const BASE: PhysAddr = PhysAddr::new(0x0902_0000);

    pub fn restore(
        mut state: FirmwareConfiguration,
        builder: Option<ArmAcpiBuildState>,
        mut catalog: C,
    ) -> Result<Self, FirmwareRestoreFault<C::RestoreError>> {
        if state.selector != FirmwareSelector::INVALID
            && (state.selector.wire() & SELECTOR_INDEX_MASK) >= DEFAULT_ENTRY_LIMIT
        {
            return Err(FirmwareRestoreFault::Selector {
                found: state.selector,
            });
        }
        let acpi = match (state.acpi, builder) {
            (None, None) => FirmwareAcpiState::Absent,
            (regions, Some(builder)) => FirmwareAcpiState::Configured { regions, builder },
            (Some(_), None) => return Err(FirmwareRestoreFault::MissingAcpiBuilder),
        };
        catalog
            .restore_acpi(acpi)
            .map_err(FirmwareRestoreFault::Catalog)?;
        state.dma = state.dma.or(Some(FirmwareDmaAddress::from_wire(0)));
        state.version = FirmwareStateVersion::V2;
        Ok(Self { state, catalog })
    }

    pub const fn state(&self) -> FirmwareConfiguration {
        self.state
    }

    pub(super) fn capture(&self) -> FirmwareConfiguration {
        let mut state = self.state;
        if let Some(regions) = self.catalog.acpi_regions() {
            state.acpi = Some(regions);
        }
        state
    }

    pub const fn catalog(&self) -> &C {
        &self.catalog
    }

    pub(super) fn reset(&mut self) {
        self.catalog.reset();
        self.select(0);
    }

    /// Register values use the little-endian Arm bus convention. The firmware
    /// byte stream and its control/DMA registers use QEMU's big-endian MMIO.
    pub fn read(&mut self, offset: RegOffset, width: AccessWidth) -> Result<u64, BusFault> {
        let length = width.bytes() as usize;
        match offset.get() {
            0 => {
                let mut bytes = [0; 8];
                let data = self.data(length);
                bytes[..data.len()].copy_from_slice(data);
                Ok(le_value(&bytes[..length]))
            }
            16..=23 if offset.get() % width.bytes() == 0 => {
                let start = (offset.get() - 16) as usize;
                DMA_SIGNATURE
                    .get(start..start + length)
                    .map(le_value)
                    .ok_or(BusFault::Unmapped)
            }
            _ => Err(BusFault::Unmapped),
        }
    }

    pub fn write(
        &mut self,
        offset: RegOffset,
        width: AccessWidth,
        value: u64,
        memory: &mut impl FirmwareDmaMemory,
    ) -> Result<FirmwareRegisterWrite, BusFault> {
        match (offset.get(), width, self.state.dma) {
            (0, _, _) => {}
            (8, AccessWidth::Half, _) => self.select((value as u16).swap_bytes()),
            (16, AccessWidth::Word, Some(_)) => {
                let high = u64::from((value as u32).swap_bytes()) << 32;
                self.state.dma = Some(FirmwareDmaAddress::from_wire(high));
            }
            (20, AccessWidth::Word, Some(dma)) => {
                let request = dma.physical_address() | u64::from((value as u32).swap_bytes());
                return Ok(self.dma(request, memory));
            }
            (16, AccessWidth::Dword, _) => return Ok(self.dma(value.swap_bytes(), memory)),
            _ => return Err(BusFault::Unmapped),
        }
        Ok(FirmwareRegisterWrite::Register)
    }

    fn select(&mut self, key: u16) {
        self.state.cursor = FirmwareCursor::from_wire(0);
        if (key & SELECTOR_INDEX_MASK) >= DEFAULT_ENTRY_LIMIT {
            self.state.selector = FirmwareSelector::INVALID;
            return;
        }
        // The write-channel bit does not participate in lookup. Preserve it
        // in the saved selector, as QEMU does.
        self.state.selector = FirmwareSelector::from_wire(key);
        self.catalog.select(catalog_selector(self.state.selector));
    }

    fn data(&mut self, limit: usize) -> &[u8] {
        let Some(entry) = catalog_entry(&self.catalog, self.state.selector) else {
            return &[];
        };
        let start = self.state.cursor.bytes() as usize;
        let bytes = entry.get(start..).unwrap_or_default();
        let limit = limit
            .min(bytes.len())
            .min((u32::MAX - self.state.cursor.bytes()) as usize);
        self.state.cursor = FirmwareCursor::from_wire(self.state.cursor.bytes() + limit as u32);
        &bytes[..limit]
    }

    fn dma(&mut self, address: u64, memory: &mut impl FirmwareDmaMemory) -> FirmwareRegisterWrite {
        self.state.dma = Some(FirmwareDmaAddress::from_wire(0));
        let request = PhysAddr::new(address);
        let mut bytes = [0; 16];
        let outcome = memory.read(request, &mut bytes).and_then(|()| {
            let control =
                u32::from_be_bytes(bytes[..4].try_into().map_err(|_| BusFault::Unmapped)?);
            let length =
                u32::from_be_bytes(bytes[4..8].try_into().map_err(|_| BusFault::Unmapped)?);
            let target = u64::from_be_bytes(bytes[8..].try_into().map_err(|_| BusFault::Unmapped)?);
            self.dma_transfer(control, length, target, memory)
        });
        let status = if outcome.is_ok() { 0 } else { DMA_ERROR };
        // A broken completion address leaves DMA status unreadable. The
        // initiating MMIO store still succeeds, as on QEMU's device.
        match memory.write(request, &status.to_be_bytes()) {
            Err(fault) => FirmwareRegisterWrite::DmaStatusUnmapped { request, fault },
            Ok(()) => match outcome {
                Ok(()) => FirmwareRegisterWrite::DmaComplete,
                Err(fault) => FirmwareRegisterWrite::DmaError(fault),
            },
        }
    }

    fn dma_transfer(
        &mut self,
        control: u32,
        length: u32,
        target: u64,
        memory: &mut impl FirmwareDmaMemory,
    ) -> Result<(), BusFault> {
        if control & DMA_SELECT != 0 {
            self.select((control >> 16) as u16);
        }
        if length == 0 {
            return Ok(());
        }

        if control & DMA_READ != 0 {
            let bytes = self.data(length as usize);
            if !bytes.is_empty() {
                memory.write(PhysAddr::new(target), bytes)?;
            }
            let remaining = u64::from(length) - bytes.len() as u64;
            if remaining != 0 {
                let at = target
                    .checked_add(bytes.len() as u64)
                    .ok_or(BusFault::Unmapped)?;
                memory.zero(PhysAddr::new(at), ByteCount::new(remaining))?;
            }
        } else if control & DMA_WRITE != 0 {
            let selector = self.state.selector;
            let at = self.state.cursor;
            let count = self.data(length as usize).len();
            if count != length as usize {
                return Err(BusFault::Unmapped);
            }
            let selector = catalog_selector(selector);
            let start = at.bytes() as usize;
            let output = self
                .catalog
                .writable_entry(selector)
                .and_then(|entry| entry.get_mut(start..start + count))
                .ok_or(BusFault::Unmapped)?;
            memory.read(PhysAddr::new(target), output)?;
            self.catalog
                .written(selector, at, ByteCount::new(u64::from(length)));
        } else if control & DMA_SKIP != 0 {
            let _skipped_bytes = self.data(length as usize);
        }
        Ok(())
    }
}

fn catalog_selector(selector: FirmwareSelector) -> FirmwareSelector {
    FirmwareSelector::from_wire(selector.wire() & !0x4000)
}

fn catalog_entry(catalog: &impl FirmwareCatalog, selector: FirmwareSelector) -> Option<&[u8]> {
    if selector == FirmwareSelector::INVALID
        || (selector.wire() & SELECTOR_INDEX_MASK) >= DEFAULT_ENTRY_LIMIT
    {
        return None;
    }
    catalog.entry(catalog_selector(selector))
}
