//! The fw_cfg state kept by QEMU checkpoints. The VM stream carries the
//! moving cursor and ACPI ROM bytes. Other entries come from the source
//! machine's firmware configuration.

use alloc::string::String;
use alloc::vec::Vec;

use rusty_box_core::snap::ByteCount;
pub use rusty_box_core::snap::qemu::firmware::FirmwareSelector as PcFwCfgSelector;
use rusty_box_core::snap::qemu::ram::{RamBlock, RamPage, RamPageOffset};

use super::{
    BxFwCfg, FW_CFG_ARCH_LOCAL, FW_CFG_DMA_CTL_ERROR, FW_CFG_DMA_CTL_READ, FW_CFG_DMA_CTL_SELECT,
    FW_CFG_DMA_CTL_SKIP, FW_CFG_DMA_CTL_WRITE, FW_CFG_FILE_DIR, FW_CFG_FILE_FIRST, FW_CFG_INVALID,
    FW_CFG_MAX_FILE_PATH, FW_CFG_WRITE_CHANNEL,
};
use crate::config::BxPhyAddress;
use crate::memory::BxMemC;
use crate::qemu_state::{AcpiBuildState, FwCfgAcpiMemory, FwCfgState};

const QEMU_FILE_SLOTS: usize = 32;
const DIRECTORY_ENTRY_BYTES: usize = 64;
const RSDP_BYTES: usize = 20;

/// A firmware file name that fits QEMU's directory record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcFirmwareFileName<'a>(&'a str);

impl<'a> PcFirmwareFileName<'a> {
    pub fn new(name: &'a str) -> Result<Self, FwCfgRestoreFault> {
        if name.is_empty() || name.len() >= FW_CFG_MAX_FILE_PATH || name.as_bytes().contains(&0) {
            return Err(FwCfgRestoreFault::FileName);
        }
        Ok(Self(name))
    }
}

/// The firmware RAM regions migrated by the PC ACPI builder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcFirmwareRegion {
    AcpiTables,
    AcpiLinker,
    AcpiRootPointer,
}

impl PcFirmwareRegion {
    const ALL: [Self; 3] = [Self::AcpiTables, Self::AcpiLinker, Self::AcpiRootPointer];

    fn from_ram_name(name: &[u8]) -> Option<Self> {
        match name {
            b"/rom@etc/acpi/tables" => Some(Self::AcpiTables),
            b"/rom@etc/table-loader" => Some(Self::AcpiLinker),
            b"/rom@etc/acpi/rsdp" => Some(Self::AcpiRootPointer),
            _ => None,
        }
    }

    const fn file_name(self) -> &'static str {
        match self {
            Self::AcpiTables => "etc/acpi/tables",
            Self::AcpiLinker => "etc/table-loader",
            Self::AcpiRootPointer => "etc/acpi/rsdp",
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::AcpiTables => 0,
            Self::AcpiLinker => 1,
            Self::AcpiRootPointer => 2,
        }
    }

    const fn limit(self) -> usize {
        match self {
            Self::AcpiTables => 0x20_0000,
            Self::AcpiLinker => 0x1_0000,
            Self::AcpiRootPointer => 0x1000,
        }
    }

    const fn stock_headless_selector(self) -> PcFwCfgSelector {
        match self {
            Self::AcpiTables => PcFwCfgSelector::from_wire(0x23),
            Self::AcpiLinker => PcFwCfgSelector::from_wire(0x29),
            Self::AcpiRootPointer => PcFwCfgSelector::from_wire(0x22),
        }
    }

    fn logical_length(self, sizes: Option<&FwCfgAcpiMemory>, allocated: usize) -> ByteCount {
        let length = match (self, sizes) {
            (Self::AcpiTables, Some(sizes)) => sizes.table_size,
            (Self::AcpiLinker, Some(sizes)) => sizes.linker_size,
            (Self::AcpiRootPointer, Some(sizes)) => sizes.rsdp_size,
            (Self::AcpiRootPointer, None) => RSDP_BYTES as u64,
            (_, None) => allocated as u64,
        };
        ByteCount::new(length)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FwCfgRestoreFault {
    #[error("firmware RAM region {0:?} is missing")]
    MissingRegion(PcFirmwareRegion),
    #[error("firmware RAM region {0:?} was declared twice")]
    DuplicateRegion(PcFirmwareRegion),
    #[error("firmware RAM region {region:?} reports invalid size {length:?}")]
    RegionLength {
        region: PcFirmwareRegion,
        length: ByteCount,
    },
    #[error("could not allocate {length:?} for firmware RAM region {region:?}")]
    ReserveRegion {
        region: PcFirmwareRegion,
        length: ByteCount,
    },
    #[error("firmware RAM page at {offset:?} exceeds region {region:?}")]
    OutsideRegion {
        region: PcFirmwareRegion,
        offset: RamPageOffset,
    },
    #[error("saved firmware ACPI memory has no ACPI builder record")]
    MissingAcpiBuilder,
    #[error("the saved fw_cfg selector {0:?} needs the source firmware catalog")]
    MissingEntry(PcFwCfgSelector),
    #[error("the saved fw_cfg offset {offset:?} exceeds entry {selector:?} of length {length:?}")]
    EntryOffset {
        selector: PcFwCfgSelector,
        offset: ByteCount,
        length: ByteCount,
    },
    #[error("fw_cfg directory name must contain 1–55 non-NUL bytes")]
    FileName,
    #[error("fw_cfg file is duplicated")]
    DuplicateFile,
    #[error("fw_cfg reserved its ACPI file for migrated RAM data")]
    MigratedFile,
    #[error("fw_cfg has too many files for the stock QEMU directory")]
    TooManyFiles,
    #[error("firmware entry length {0:?} is wider than the QEMU directory field")]
    FileLength(ByteCount),
    #[error("fw_cfg selector {0:?} is reserved or already supplied")]
    CatalogSelector(PcFwCfgSelector),
}

struct FirmwareFile {
    name: String,
    bytes: Vec<u8>,
}

struct FirmwareEntry {
    selector: PcFwCfgSelector,
    bytes: Vec<u8>,
}

/// Firmware entries produced by the source machine configuration outside
/// VMState. ACPI files use the migrated data and are inserted automatically.
#[derive(Default)]
pub struct PcFirmwareCatalog {
    files: Vec<FirmwareFile>,
    entries: Vec<FirmwareEntry>,
}

impl PcFirmwareCatalog {
    pub fn add_file(
        &mut self,
        name: PcFirmwareFileName<'_>,
        bytes: Vec<u8>,
    ) -> Result<(), FwCfgRestoreFault> {
        if PcFirmwareRegion::ALL
            .iter()
            .any(|region| region.file_name() == name.0)
        {
            return Err(FwCfgRestoreFault::MigratedFile);
        }
        self.insert_file(name.0, bytes)
    }

    /// Override a standard or architecture-local numbered entry. Use
    /// `add_file` for entries that belong to the named file directory.
    pub fn add_entry(
        &mut self,
        selector: PcFwCfgSelector,
        bytes: Vec<u8>,
    ) -> Result<(), FwCfgRestoreFault> {
        if selector.wire() & FW_CFG_WRITE_CHANNEL != 0
            || selector.wire() == FW_CFG_FILE_DIR
            || selector.wire() & !FW_CFG_ARCH_LOCAL >= FW_CFG_FILE_FIRST
            || self.entries.iter().any(|entry| entry.selector == selector)
        {
            return Err(FwCfgRestoreFault::CatalogSelector(selector));
        }
        check_file_length(&bytes)?;
        self.entries.push(FirmwareEntry { selector, bytes });
        Ok(())
    }

    fn insert_file(&mut self, name: &str, bytes: Vec<u8>) -> Result<(), FwCfgRestoreFault> {
        if self.files.len() == QEMU_FILE_SLOTS {
            return Err(FwCfgRestoreFault::TooManyFiles);
        }
        if self.files.iter().any(|file| file.name == name) {
            return Err(FwCfgRestoreFault::DuplicateFile);
        }
        check_file_length(&bytes)?;
        self.files.push(FirmwareFile {
            name: name.into(),
            bytes,
        });
        Ok(())
    }

    fn finish(mut self) -> Vec<FirmwareEntry> {
        self.files
            .sort_unstable_by(|left, right| left.name.cmp(&right.name));
        let mut directory = alloc::vec![0; 4 + QEMU_FILE_SLOTS * DIRECTORY_ENTRY_BYTES];
        directory[..4].copy_from_slice(&(self.files.len() as u32).to_be_bytes());
        for (index, file) in self.files.into_iter().enumerate() {
            let at = 4 + index * DIRECTORY_ENTRY_BYTES;
            let selector = PcFwCfgSelector::from_wire(FW_CFG_FILE_FIRST + index as u16);
            directory[at..at + 4].copy_from_slice(&(file.bytes.len() as u32).to_be_bytes());
            directory[at + 4..at + 6].copy_from_slice(&selector.wire().to_be_bytes());
            let name = file.name.as_bytes();
            directory[at + 8..at + 8 + name.len()].copy_from_slice(name);
            self.entries.push(FirmwareEntry {
                selector,
                bytes: file.bytes,
            });
        }
        self.entries.push(FirmwareEntry {
            selector: PcFwCfgSelector::from_wire(FW_CFG_FILE_DIR),
            bytes: directory,
        });
        self.entries
    }
}

fn check_file_length(data: &[u8]) -> Result<(), FwCfgRestoreFault> {
    u32::try_from(data.len())
        .map(|_| ())
        .map_err(|_| FwCfgRestoreFault::FileLength(ByteCount::new(data.len() as u64)))
}

/// Owned staging for the ACPI ROMs copied from a QEMU checkpoint. Passing a
/// source catalog also installs its configuration-derived entries and the
/// correctly sorted directory. The default covers the migrated ROMs at the
/// stock headless PC selectors, plus standard built-in numbered entries.
#[derive(Default)]
pub struct PcFirmwareMemory {
    regions: [Option<Vec<u8>>; 3],
    catalog: Option<PcFirmwareCatalog>,
}

pub(crate) struct PcFirmwarePages([Option<Vec<u8>>; 3]);

impl PcFirmwarePages {
    pub(crate) fn read(&self, block: &RamBlock, offset: RamPageOffset, page: &mut [u8]) -> bool {
        let source = PcFirmwareRegion::from_ram_name(block.name().as_bytes())
            .and_then(|region| self.0[region.index()].as_ref())
            .and_then(|data| data.get(offset.bytes() as usize..))
            .and_then(|tail| tail.get(..page.len()));
        match source {
            Some(bytes) => {
                page.copy_from_slice(bytes);
                true
            }
            None => false,
        }
    }
}

impl PcFirmwareMemory {
    pub(crate) fn capture_pages(&self) -> PcFirmwarePages {
        PcFirmwarePages(self.regions.clone())
    }

    pub fn with_catalog(mut self, catalog: PcFirmwareCatalog) -> Self {
        self.catalog = Some(catalog);
        self
    }

    pub fn register(&mut self, block: RamBlock) -> Result<bool, FwCfgRestoreFault> {
        let Some(region) = PcFirmwareRegion::from_ram_name(block.name().as_bytes()) else {
            return Ok(false);
        };
        let target = &mut self.regions[region.index()];
        if target.is_some() {
            return Err(FwCfgRestoreFault::DuplicateRegion(region));
        }
        let bytes = block.length().bytes();
        if bytes == 0 || bytes > region.limit() as u64 {
            return Err(FwCfgRestoreFault::RegionLength {
                region,
                length: block.length(),
            });
        }
        let mut data = Vec::new();
        data.try_reserve_exact(bytes as usize)
            .map_err(|_| FwCfgRestoreFault::ReserveRegion {
                region,
                length: block.length(),
            })?;
        data.resize(bytes as usize, 0);
        *target = Some(data);
        Ok(true)
    }

    pub fn load(&mut self, page: RamPage<'_>) -> Result<bool, FwCfgRestoreFault> {
        let Some(region) = PcFirmwareRegion::from_ram_name(page.name().as_bytes()) else {
            return Ok(false);
        };
        let data = self.regions[region.index()]
            .as_mut()
            .ok_or(FwCfgRestoreFault::MissingRegion(region))?;
        let fault = || FwCfgRestoreFault::OutsideRegion {
            region,
            offset: page.offset(),
        };
        let start = usize::try_from(page.offset().bytes()).map_err(|_| fault())?;
        let end = start.checked_add(page.data().len()).ok_or_else(fault)?;
        data.get_mut(start..end)
            .ok_or_else(fault)?
            .copy_from_slice(page.data());
        Ok(true)
    }

    fn finish(
        mut self,
        saved: &FwCfgState,
        acpi: Option<&AcpiBuildState>,
    ) -> Result<RestoredCatalog, FwCfgRestoreFault> {
        if acpi.is_none()
            && (saved.acpi_memory.is_some() || self.regions.iter().any(Option::is_some))
        {
            return Err(FwCfgRestoreFault::MissingAcpiBuilder);
        }
        let mut migrated = Vec::new();
        if acpi.is_some() {
            for region in PcFirmwareRegion::ALL {
                let mut bytes = self.regions[region.index()]
                    .take()
                    .ok_or(FwCfgRestoreFault::MissingRegion(region))?;
                let length = region.logical_length(saved.acpi_memory.as_ref(), bytes.len());
                if length.bytes() == 0 || length.bytes() > bytes.len() as u64 {
                    return Err(FwCfgRestoreFault::RegionLength { region, length });
                }
                bytes.truncate(length.bytes() as usize);
                if let Some(catalog) = &mut self.catalog {
                    catalog.insert_file(region.file_name(), bytes)?;
                } else {
                    migrated.push(FirmwareEntry {
                        selector: region.stock_headless_selector(),
                        bytes,
                    });
                }
            }
        }
        let entries = self.catalog.map_or(migrated, PcFirmwareCatalog::finish);
        Ok(RestoredCatalog { entries })
    }
}

pub(super) struct RestoredCatalog {
    entries: Vec<FirmwareEntry>,
}

impl RestoredCatalog {
    pub(super) fn entry<'a>(
        &'a self,
        native: &'a BxFwCfg,
        selector: PcFwCfgSelector,
    ) -> Option<&'a [u8]> {
        if let Some(entry) = self.entries.iter().find(|entry| entry.selector == selector) {
            return Some(&entry.bytes);
        }
        if selector.wire() == FW_CFG_FILE_DIR
            || selector.wire() & !FW_CFG_ARCH_LOCAL >= FW_CFG_FILE_FIRST
        {
            return None;
        }
        native.get_entry_data(selector.wire())
    }
}

impl BxFwCfg {
    pub(crate) fn capture_qemu_cursor(&self, mut state: FwCfgState) -> Option<FwCfgState> {
        self.qemu_catalog.as_ref()?;
        state.entry = self.cur_entry;
        state.offset = self.cur_offset;
        if self.dma_addr != 0 || state.dma_address.is_some() {
            state.dma_address = Some(self.dma_addr);
        }
        Some(state)
    }

    pub(crate) fn restore_qemu(
        &mut self,
        saved: &FwCfgState,
        acpi: Option<&AcpiBuildState>,
        memory: PcFirmwareMemory,
    ) -> Result<(), FwCfgRestoreFault> {
        let catalog = memory.finish(saved, acpi)?;
        let selector = if saved.entry == FW_CFG_INVALID {
            PcFwCfgSelector::INVALID
        } else {
            PcFwCfgSelector::from_wire(saved.entry & !FW_CFG_WRITE_CHANNEL)
        };
        let length = if saved.entry == FW_CFG_INVALID {
            ByteCount::new(0)
        } else {
            let bytes = catalog
                .entry(self, selector)
                .ok_or(FwCfgRestoreFault::MissingEntry(selector))?;
            ByteCount::new(bytes.len() as u64)
        };
        let offset = ByteCount::new(u64::from(saved.offset));
        if offset.bytes() > length.bytes() {
            return Err(FwCfgRestoreFault::EntryOffset {
                selector,
                offset,
                length,
            });
        }
        self.qemu_catalog = Some(catalog);
        self.cur_entry = saved.entry;
        self.cur_offset = saved.offset;
        self.dma_addr = saved.dma_address.unwrap_or(0);
        Ok(())
    }

    pub(super) fn process_qemu_dma(&mut self, descriptor: BxPhyAddress, mem: &mut BxMemC) {
        let mut wire = [0; 16];
        let success = mem.read_qemu_dma_ram(descriptor, &mut wire).is_ok()
            && self.transfer_qemu_dma(wire, mem);
        let status = if success { 0 } else { FW_CFG_DMA_CTL_ERROR };
        let _ = mem.write_qemu_dma_ram(descriptor, &status.to_be_bytes());
    }

    fn transfer_qemu_dma(&mut self, wire: [u8; 16], mem: &mut BxMemC) -> bool {
        let (words, _) = wire.as_chunks::<4>();
        let control = u32::from_be_bytes(words[0]);
        let count = u32::from_be_bytes(words[1]) as usize;
        if control & FW_CFG_DMA_CTL_SELECT != 0 {
            self.cur_entry = (control >> 16) as u16;
            self.cur_offset = 0;
        }
        let offset = self.cur_offset as usize;
        let data = self
            .selected_data()
            .and_then(|bytes| bytes.get(offset..))
            .unwrap_or(&[]);
        let copied = count.min(data.len());
        if control & FW_CFG_DMA_CTL_READ != 0 {
            let (quadwords, _) = wire.as_chunks::<8>();
            let address = BxPhyAddress::new(u64::from_be_bytes(quadwords[1]));
            if mem.check_qemu_dma_ram(address, count).is_err()
                || mem.write_qemu_dma_ram(address, &data[..copied]).is_err()
            {
                return false;
            }
            self.cur_offset += copied as u32;
            let zeros = [0; 4096];
            for at in (copied..count).step_by(zeros.len()) {
                let len = (count - at).min(zeros.len());
                if mem
                    .write_qemu_dma_ram(address.wrapping_add(at as u64), &zeros[..len])
                    .is_err()
                {
                    return false;
                }
            }
        } else if control & FW_CFG_DMA_CTL_WRITE != 0 {
            self.cur_offset += copied as u32;
            return count == 0;
        } else if control & FW_CFG_DMA_CTL_SKIP != 0 {
            self.cur_offset += copied as u32;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use rusty_box_core::snap::qemu::ram::RamBlockName;

    use super::super::FW_CFG_DATA_PORT;
    use super::*;

    #[test]
    fn resumes_fw_cfg_above_native_pool_and_honors_logical_rom_length() {
        let mut staged = PcFirmwareMemory::default();
        for name in [
            b"/rom@etc/acpi/tables".as_slice(),
            b"/rom@etc/table-loader".as_slice(),
            b"/rom@etc/acpi/rsdp".as_slice(),
        ] {
            let length = if name.ends_with(b"tables") {
                0x2_0000
            } else {
                0x1000
            };
            assert!(
                staged
                    .register(RamBlock::new(
                        RamBlockName::new(name).unwrap(),
                        ByteCount::new(length),
                    ))
                    .unwrap()
            );
        }
        staged.regions[PcFirmwareRegion::AcpiTables.index()]
            .as_mut()
            .unwrap()[0x1_0001] = 0x73;
        let mut device = BxFwCfg::new();
        device
            .restore_qemu(
                &FwCfgState {
                    entry: 0x23,
                    offset: 0x1_0001,
                    dma_address: Some(0x8000_0000_0000_0000),
                    acpi_memory: Some(FwCfgAcpiMemory {
                        table_size: 0x1_0002,
                        linker_size: 0x1000,
                        rsdp_size: 20,
                    }),
                },
                Some(&AcpiBuildState { patched: 1 }),
                staged,
            )
            .unwrap();
        assert_eq!(device.read_port_mut(FW_CFG_DATA_PORT, 1), 0x73);
        assert_eq!(device.read_port_mut(FW_CFG_DATA_PORT, 1), 0);
        assert_eq!(device.cur_offset, 0x1_0002);
        assert_eq!(device.dma_addr, 0x8000_0000_0000_0000);
    }

    #[test]
    fn restores_an_exact_catalog_in_qemu_file_name_order() {
        let mut catalog = PcFirmwareCatalog::default();
        catalog
            .add_file(PcFirmwareFileName::new("etc/z").unwrap(), alloc::vec![0x5A])
            .unwrap();
        catalog
            .add_file(PcFirmwareFileName::new("etc/a").unwrap(), alloc::vec![0x41])
            .unwrap();
        let mut device = BxFwCfg::new();
        device
            .restore_qemu(
                &FwCfgState {
                    entry: FW_CFG_FILE_FIRST + 1,
                    offset: 0,
                    dma_address: None,
                    acpi_memory: None,
                },
                None,
                PcFirmwareMemory::default().with_catalog(catalog),
            )
            .unwrap();
        assert_eq!(device.read_port_mut(FW_CFG_DATA_PORT, 1), 0x5A);
        device.cur_entry = FW_CFG_FILE_DIR;
        let directory = device.selected_data().unwrap();
        assert_eq!(&directory[..12], &[0, 0, 0, 2, 0, 0, 0, 1, 0, 0x20, 0, 0]);
        assert_eq!(&directory[12..17], b"etc/a");
        assert_eq!(&directory[76..81], b"etc/z");
    }

    #[test]
    fn resumed_dma_uses_the_saved_cursor_and_pads_reads_past_end() {
        const DESCRIPTOR: BxPhyAddress = BxPhyAddress::new(0x1400);
        const TARGET: BxPhyAddress = BxPhyAddress::new(0x2400);
        let mut memory = crate::memory::test_ram();
        memory.write_qemu_dma_ram(TARGET, &[0xFF; 6]).unwrap();
        let mut wire = [0; 16];
        wire[..4].copy_from_slice(&FW_CFG_DMA_CTL_READ.to_be_bytes());
        wire[4..8].copy_from_slice(&6_u32.to_be_bytes());
        wire[8..].copy_from_slice(&TARGET.get().to_be_bytes());
        memory.write_qemu_dma_ram(DESCRIPTOR, &wire).unwrap();

        let mut device = BxFwCfg::new();
        device.init(4 << 20, 1);
        device
            .restore_qemu(
                &FwCfgState {
                    entry: super::super::FW_CFG_SIGNATURE,
                    offset: 1,
                    dma_address: Some(0),
                    acpi_memory: None,
                },
                None,
                PcFirmwareMemory::default(),
            )
            .unwrap();
        device.write_port(
            super::super::IoPort::new(0x518),
            (DESCRIPTOR.get() as u32).swap_bytes(),
            4,
            &mut memory,
        );

        let mut data = [0xFF; 6];
        memory.read_qemu_dma_ram(TARGET, &mut data).unwrap();
        assert_eq!(&data, b"EMU\0\0\0");
        let mut status = [0xFF; 4];
        memory.read_qemu_dma_ram(DESCRIPTOR, &mut status).unwrap();
        assert_eq!(status, [0; 4]);
        assert_eq!(device.cur_offset, 4);
        assert_eq!(device.dma_addr, 0);
        assert_eq!(
            device.read_port(super::super::FW_CFG_DMA_BASE, 4),
            u32::from_le_bytes(*b"QEMU")
        );
    }
}
