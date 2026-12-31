use core::convert::Infallible;

use rusty_box_aarch64::bus::{AccessWidth, BusFault, PhysAddr, RegOffset};
use rusty_box_aarch64::qemu_state::{
    ArmAcpiBuildState, FirmwareAcpiState, FirmwareCatalog, FirmwareDmaMemory,
    FirmwareRegisterWrite, FirmwareRestoreFault, QemuVirtFirmware,
};
use rusty_box_core::snap::ByteCount;
use rusty_box_core::snap::qemu::firmware::{
    FirmwareAcpiRegions, FirmwareConfiguration, FirmwareCursor, FirmwareDmaAddress,
    FirmwareSelector, FirmwareStateVersion,
};

const DMA_ERROR: u32 = 1;
const DMA_READ: u32 = 2;
const DMA_SELECT: u32 = 8;
const DMA_WRITE: u32 = 16;

#[derive(Default)]
struct Catalog {
    writable: [u8; 4],
    last_selected: Option<FirmwareSelector>,
    updated: bool,
    acpi: Option<FirmwareAcpiState>,
}

impl FirmwareCatalog for Catalog {
    type RestoreError = Infallible;

    fn restore_acpi(&mut self, acpi: FirmwareAcpiState) -> Result<(), Self::RestoreError> {
        self.acpi = Some(acpi);
        Ok(())
    }

    fn select(&mut self, selector: FirmwareSelector) {
        self.last_selected = Some(selector);
    }

    fn entry(&self, selector: FirmwareSelector) -> Option<&[u8]> {
        match selector.wire() {
            0 => Some(b"QEMU"),
            5 => Some(&[1, 0]),
            0x20 => Some(&self.writable),
            _ => None,
        }
    }

    fn writable_entry(&mut self, selector: FirmwareSelector) -> Option<&mut [u8]> {
        (selector.wire() == 0x20).then_some(&mut self.writable)
    }

    fn written(&mut self, _: FirmwareSelector, _: FirmwareCursor, _: ByteCount) {
        self.updated = true;
    }
}

struct Memory([u8; 64]);

impl Memory {
    fn request(&mut self, control: u32, length: u32, address: u64) {
        self.0[..4].copy_from_slice(&control.to_be_bytes());
        self.0[4..8].copy_from_slice(&length.to_be_bytes());
        self.0[8..16].copy_from_slice(&address.to_be_bytes());
    }

    fn range(&self, at: PhysAddr, length: usize) -> Result<core::ops::Range<usize>, BusFault> {
        let start = usize::try_from(at.get()).map_err(|_| BusFault::Unmapped)?;
        let end = start.checked_add(length).ok_or(BusFault::Unmapped)?;
        if end > self.0.len() {
            return Err(BusFault::Unmapped);
        }
        Ok(start..end)
    }
}

impl FirmwareDmaMemory for Memory {
    fn read(&mut self, at: PhysAddr, out: &mut [u8]) -> Result<(), BusFault> {
        out.copy_from_slice(&self.0[self.range(at, out.len())?]);
        Ok(())
    }

    fn write(&mut self, at: PhysAddr, data: &[u8]) -> Result<(), BusFault> {
        let range = self.range(at, data.len())?;
        self.0[range].copy_from_slice(data);
        Ok(())
    }

    fn zero(&mut self, at: PhysAddr, length: ByteCount) -> Result<(), BusFault> {
        let length = usize::try_from(length.bytes()).map_err(|_| BusFault::Unmapped)?;
        let range = self.range(at, length)?;
        self.0[range].fill(0);
        Ok(())
    }
}

fn saved_state() -> FirmwareConfiguration {
    FirmwareConfiguration {
        version: FirmwareStateVersion::V2,
        selector: FirmwareSelector::from_wire(0),
        cursor: FirmwareCursor::from_wire(2),
        dma: None,
        acpi: None,
    }
}

#[test]
fn firmware_restore_validates_acpi_state_before_resuming() {
    let regions = FirmwareAcpiRegions {
        tables: ByteCount::new(0x20_000),
        linker: ByteCount::new(0x1000),
        rsdp: ByteCount::new(36),
    };
    let state = FirmwareConfiguration {
        acpi: Some(regions),
        ..saved_state()
    };
    assert!(matches!(
        QemuVirtFirmware::restore(state, None, Catalog::default()),
        Err(FirmwareRestoreFault::MissingAcpiBuilder)
    ));
    let builder = ArmAcpiBuildState::Patched;
    let firmware = QemuVirtFirmware::restore(state, Some(builder), Catalog::default()).unwrap();
    assert_eq!(
        firmware.catalog().acpi,
        Some(FirmwareAcpiState::Configured {
            regions: Some(regions),
            builder,
        })
    );
}

#[test]
fn restored_firmware_cursor_drives_mmio_reads_and_dma() {
    let legacy = FirmwareConfiguration {
        version: FirmwareStateVersion::V1,
        ..saved_state()
    };
    let mut firmware = QemuVirtFirmware::restore(legacy, None, Catalog::default()).unwrap();
    assert_eq!(firmware.state().version, FirmwareStateVersion::V2);
    let mut ram = Memory([0xA7; 64]);

    let out = firmware.read(RegOffset::new(0), AccessWidth::Word).unwrap();
    assert_eq!(out, u64::from(u32::from_le_bytes(*b"MU\0\0")));
    assert_eq!(firmware.state().cursor.bytes(), 4);
    let dma_register = RegOffset::new(16);
    let signature = firmware.read(dma_register, AccessWidth::Dword).unwrap();
    assert_eq!(signature.to_le_bytes(), *b"QEMU CFG");
    assert_eq!(
        firmware.read(RegOffset::new(17), AccessWidth::Half),
        Err(BusFault::Unmapped)
    );

    ram.request(DMA_SELECT | DMA_READ, 6, 24);
    assert_eq!(
        firmware.write(dma_register, AccessWidth::Dword, 0, &mut ram),
        Ok(FirmwareRegisterWrite::DmaComplete)
    );
    assert_eq!(&ram.0[..4], &[0; 4]);
    assert_eq!(&ram.0[24..30], b"QEMU\0\0");
    assert_eq!(
        firmware.catalog().last_selected,
        Some(FirmwareSelector::from_wire(0))
    );

    ram.request((0x20 << 16) | DMA_SELECT | DMA_WRITE, 4, 24);
    assert_eq!(
        firmware.write(dma_register, AccessWidth::Dword, 0, &mut ram),
        Ok(FirmwareRegisterWrite::DmaComplete)
    );
    assert_eq!(&firmware.catalog().writable, b"QEMU");
    assert!(firmware.catalog().updated);

    ram.request(DMA_SELECT | DMA_WRITE, 4, 24);
    assert_eq!(
        firmware.write(dma_register, AccessWidth::Dword, 0, &mut ram),
        Ok(FirmwareRegisterWrite::DmaError(BusFault::Unmapped))
    );
    assert_eq!(&ram.0[..4], &DMA_ERROR.to_be_bytes());
    assert_eq!(firmware.state().dma, Some(FirmwareDmaAddress::from_wire(0)));
    let request = PhysAddr::new(0x1_0000_0000);
    assert_eq!(
        firmware.write(
            dma_register,
            AccessWidth::Dword,
            request.get().swap_bytes(),
            &mut ram
        ),
        Ok(FirmwareRegisterWrite::DmaStatusUnmapped {
            request,
            fault: BusFault::Unmapped
        })
    );
}

#[cfg(feature = "qemu-interop")]
#[test]
fn firmware_mmio_and_dma_match_qemu_virt() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, Command, Stdio};
    use std::string::String;

    struct QtestProcess(Child);
    impl Drop for QtestProcess {
        fn drop(&mut self) {
            if let Err(error) = self.0.kill() {
                eprintln!("could not stop QEMU test process: {error}");
            }
            if let Err(error) = self.0.wait() {
                eprintln!("could not collect QEMU test process: {error}");
            }
        }
    }

    let binary =
        std::env::var_os("QEMU_SYSTEM_AARCH64").unwrap_or_else(|| "qemu-system-aarch64".into());
    let mut qemu = QtestProcess(
        Command::new(binary)
            .args([
                "-machine",
                "virt-11.2,gic-version=2",
                "-cpu",
                "cortex-a57",
                "-m",
                "64M",
                "-nodefaults",
                "-display",
                "none",
                "-S",
                "-qtest",
                "stdio",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut input = qemu.0.stdin.take().unwrap();
    let mut output = BufReader::new(qemu.0.stdout.take().unwrap());
    let mut query = |command: &str| {
        writeln!(input, "{command}").unwrap();
        let mut answer = String::new();
        output.read_line(&mut answer).unwrap();
        answer.truncate(answer.trim_end().len());
        answer
    };

    let mut firmware = QemuVirtFirmware::restore(saved_state(), None, Catalog::default()).unwrap();
    let mut ram = Memory([0xA7; 64]);

    assert_eq!(query("writew 0x9020008 0"), "OK");
    assert_eq!(query("readw 0x9020000"), "OK 0x0000000000004551");
    let value = firmware.read(RegOffset::new(0), AccessWidth::Word).unwrap();
    assert_eq!(query("readl 0x9020000"), std::format!("OK 0x{value:016x}"));
    let signature = firmware
        .read(RegOffset::new(16), AccessWidth::Dword)
        .unwrap();
    assert_eq!(
        query("readq 0x9020010"),
        std::format!("OK 0x{signature:016x}")
    );

    assert_eq!(query("writew 0x9020008 0x0500"), "OK");
    assert_eq!(
        firmware.write(RegOffset::new(8), AccessWidth::Half, 0x0500, &mut ram),
        Ok(FirmwareRegisterWrite::Register)
    );
    let cpu_count = firmware.read(RegOffset::new(0), AccessWidth::Half).unwrap();
    assert_eq!(
        query("readw 0x9020000"),
        std::format!("OK 0x{cpu_count:016x}")
    );
    assert_eq!(cpu_count, 1);

    assert_eq!(
        query("write 0x40000000 0x10 0x0000000a000000060000000040000020"),
        "OK"
    );
    assert_eq!(query("writel 0x9020010 0"), "OK");
    assert_eq!(query("writel 0x9020014 0x40"), "OK");
    ram.request(DMA_SELECT | DMA_READ, 6, 32);
    assert_eq!(
        firmware.write(RegOffset::new(16), AccessWidth::Word, 0, &mut ram),
        Ok(FirmwareRegisterWrite::Register)
    );
    assert_eq!(
        firmware.write(RegOffset::new(20), AccessWidth::Word, 0, &mut ram),
        Ok(FirmwareRegisterWrite::DmaComplete)
    );
    let mut padded = [0; 8];
    padded[2..].copy_from_slice(&ram.0[32..38]);
    let data = u64::from_be_bytes(padded);
    assert_eq!(query("read 0x40000020 6"), std::format!("OK 0x{data:012x}"));
    let status = u32::from_be_bytes(ram.0[..4].try_into().unwrap());
    assert_eq!(
        query("readl 0x40000000"),
        std::format!("OK 0x{status:016x}")
    );
}
