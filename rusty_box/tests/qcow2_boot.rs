#![cfg(feature = "qemu-interop")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rusty_box::config::BxPhyAddress;
use rusty_box::emulator::{
    AtaSlot, BootDevice, BootOrder, DiskGeometry, EmulatorConfig, EncodedChs, InstructionCount,
    Journal, MachineBuilder, RunBudget, VolatileDisk,
};
use rusty_box_bximage::disk::{DiskAccess, GuestCapacity, GuestOffset};
use rusty_box_bximage::files::{self, FileImage};
use rusty_box_bximage::qcow2::write::CreateOptions;
use rusty_box_bximage::qcow2::{SnapshotKey, SnapshotName};

const MARKER: u32 = 0x5842_4F4F;

fn boot_rom() -> Vec<u8> {
    // At F000:0000, the firmware programs the primary ATA device for one
    // LBA sector, waits for DRQ, reads it with REP INSW and jumps to 0000:7C00.
    const FIRMWARE: &[u8] = &FIRMWARE_BYTES;
    let mut bios = vec![0; 65536];
    bios[..FIRMWARE.len()].copy_from_slice(FIRMWARE);
    bios[0xFFF0..0xFFF5].copy_from_slice(&[0xEA, 0x00, 0x00, 0x00, 0xF0]);
    bios
}

fn boot_sector() -> [u8; 512] {
    let mut bytes = [0; 512];
    bytes[..GUEST_BYTES.len()].copy_from_slice(&GUEST_BYTES);
    bytes[510..].copy_from_slice(&[0x55, 0xAA]);
    bytes
}

fn qemu_tool(directory: &Path, variable: &str, program: &str, args: &[&str]) {
    let executable = std::env::var_os(variable).unwrap_or_else(|| program.into());
    let output = Command::new(executable)
        .current_dir(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{program} {args:?}: {output:?}");
}

#[test]
fn rust_and_qemu_boot_the_same_qcow2_guest() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("boot.qcow2");
    let bios = boot_rom();
    std::fs::write(dir.path().join("bios.bin"), &bios).unwrap();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    files::create(&path, CreateOptions::new(capacity)).unwrap();
    let FileImage::Qcow2(mut disk) = files::open(&path, DiskAccess::ReadWrite).unwrap() else {
        panic!("expected QCOW2 format");
    };
    disk.write(GuestOffset::ZERO, &boot_sector()).unwrap();
    disk.flush().unwrap();
    drop(disk);

    let executable =
        std::env::var_os("QEMU_SYSTEM_X86_64").unwrap_or_else(|| "qemu-system-x86_64".into());
    let mut qemu = Command::new(executable);
    qemu.current_dir(dir.path());
    if let Some(data) = std::env::var_os("QEMU_BIOS_DIR") {
        qemu.arg("-L").arg(data);
    }
    let mut guest = qemu
        .args([
            "-machine",
            "pc-i440fx-11.2",
            "-cpu",
            "qemu64",
            "-accel",
            "tcg",
            "-nodefaults",
            "-display",
            "none",
            "-m",
            "64M",
            "-bios",
            "bios.bin",
            "-drive",
            "file=boot.qcow2,format=qcow2,if=ide",
            "-device",
            "isa-debug-exit,iobase=0xf4,iosize=0x04",
        ])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = guest.try_wait().unwrap() {
            assert_eq!(status.code(), Some(0xE3));
            break;
        }
        if Instant::now() >= deadline {
            let _ = guest.kill();
            let _ = guest.wait();
            panic!("QEMU did not boot the QCOW2 guest");
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    qemu_tool(
        dir.path(),
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 167 512 512", "boot.qcow2"],
    );
    qemu_tool(
        dir.path(),
        "QEMU_IMG",
        "qemu-img",
        &[
            "convert",
            "-f",
            "qcow2",
            "-O",
            "qcow2",
            "boot.qcow2",
            "reverse.qcow2",
        ],
    );
    qemu_tool(
        dir.path(),
        "QEMU_IMG",
        "qemu-img",
        &["snapshot", "-c", "ready", "reverse.qcow2"],
    );
    qemu_tool(
        dir.path(),
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "write -P 0 512 512", "reverse.qcow2"],
    );
    let path = dir.path().join("reverse.qcow2");
    boot_in_rust(path.clone(), bios.clone(), GuestDisk::Active);
    qemu_tool(
        dir.path(),
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 167 512 512", "reverse.qcow2"],
    );

    let source = std::fs::read(&path).unwrap();
    boot_in_rust(path.clone(), bios, GuestDisk::SnapshotOverlay);
    assert_eq!(std::fs::read(&path).unwrap(), source);
    qemu_tool(
        dir.path(),
        "QEMU_IMG",
        "qemu-img",
        &["check", "reverse.qcow2"],
    );
}

enum GuestDisk {
    Active,
    SnapshotOverlay,
}

fn boot_in_rust(path: PathBuf, bios: Vec<u8>, media: GuestDisk) {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let geometry = DiskGeometry::decode(EncodedChs {
                cylinders: 17,
                heads: 16,
                sectors_per_track: 63,
            })
            .unwrap();
            let builder = MachineBuilder::new(EmulatorConfig::default())
                .bios(&bios)
                .boot_order(BootOrder::just(BootDevice::Disk));
            let builder = match media {
                GuestDisk::Active => {
                    let FileImage::Qcow2(disk) = files::open(&path, DiskAccess::ReadWrite).unwrap()
                    else {
                        panic!("expected QCOW2 format");
                    };
                    builder.disk_image(AtaSlot::PRIMARY_MASTER, disk, geometry)
                }
                GuestDisk::SnapshotOverlay => {
                    let key = SnapshotKey::Name(SnapshotName::new(b"ready").unwrap());
                    let disk = VolatileDisk::open_snapshot(
                        path.to_str().unwrap(),
                        &Journal::BesideImage,
                        key,
                    )
                    .unwrap();
                    builder.volatile_disk(AtaSlot::PRIMARY_MASTER, disk, geometry)
                }
            };
            let mut machine = builder.build().unwrap();
            machine
                .step(RunBudget::Instructions(InstructionCount::new(500_000)))
                .unwrap();
            assert_eq!(
                machine.read_phys_dword(BxPhyAddress::new(0x500)),
                Some(MARKER)
            );
        })
        .unwrap()
        .join()
        .unwrap();
}

const FIRMWARE_BYTES: [u8; 53] = [
    0xFA, 0xFC, 0x31, 0xC0, 0x8E, 0xC0, 0xBA, 0xF6, 0x01, 0xB0, 0xE0, 0xEE, 0xBA, 0xF2, 0x01, 0xB0,
    0x01, 0xEE, 0x42, 0x30, 0xC0, 0xEE, 0x42, 0xEE, 0x42, 0xEE, 0xBA, 0xF7, 0x01, 0xB0, 0x20, 0xEE,
    0xEC, 0xA8, 0x08, 0x74, 0xFB, 0xBA, 0xF0, 0x01, 0xBF, 0x00, 0x7C, 0xB9, 0x00, 0x01, 0xF3, 0x6D,
    0xEA, 0x00, 0x7C, 0x00, 0x00,
];

// Set up an A7-filled buffer, program ATA LBA 1 and write it with REP OUTSW.
// Poll BSY and ERR, issue FLUSH CACHE, and write the RAM marker once the
// barrier succeeds. QEMU exits with a separate status on an ATA error.
const GUEST_BYTES: [u8; 105] = [
    0x31, 0xC0, 0x8E, 0xD8, 0x8E, 0xC0, 0xBF, 0x00, 0x06, 0xB8, 0xA7, 0xA7, 0xB9, 0x00, 0x01, 0xF3,
    0xAB, 0xBA, 0xF2, 0x01, 0xB0, 0x01, 0xEE, 0x42, 0xEE, 0x42, 0x30, 0xC0, 0xEE, 0x42, 0xEE, 0xBA,
    0xF7, 0x01, 0xB0, 0x30, 0xEE, 0xEC, 0xA8, 0x80, 0x75, 0xFB, 0xA8, 0x01, 0x75, 0x34, 0xA8, 0x08,
    0x74, 0xF3, 0xBA, 0xF0, 0x01, 0xBE, 0x00, 0x06, 0xB9, 0x00, 0x01, 0xF3, 0x6F, 0xBA, 0xF7, 0x01,
    0xEC, 0xA8, 0x80, 0x75, 0xFB, 0xA8, 0x01, 0x75, 0x19, 0xB0, 0xE7, 0xEE, 0xEC, 0xA8, 0x80, 0x75,
    0xFB, 0xA8, 0x01, 0x75, 0x0D, 0x66, 0xC7, 0x06, 0x00, 0x05, 0x4F, 0x4F, 0x42, 0x58, 0xB0, 0x71,
    0xEB, 0x02, 0xB0, 0x72, 0xE6, 0xF4, 0xF4, 0xEB, 0xFD,
];
