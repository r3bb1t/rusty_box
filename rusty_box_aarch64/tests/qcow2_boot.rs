#![cfg(feature = "qemu-interop")]

#[path = "support/qemu_virt.rs"]
mod qemu_virt;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use rusty_box_aarch64::boot::LinuxImage;
use rusty_box_aarch64::cpu::DebugStops;
use rusty_box_aarch64::{
    Disk, InstructionCount, MachineBuilder, RamSize, Reg, RunBudget, StopReason, VirtConfig,
};
use rusty_box_bximage::checkpoint::{CheckpointDiskIdentity, DiskSlot, MediaIdentity, StateOffset};
use rusty_box_bximage::disk::{DiskAccess, GuestCapacity, GuestOffset, ReadDisk};
use rusty_box_bximage::files::checkpoint::{
    CheckpointId, CheckpointStore, RuntimeCheckpointRequest,
};
use rusty_box_bximage::files::{self, FileImage};
use rusty_box_bximage::qcow2::write::{CreateOptions, SnapshotCapture};
use rusty_box_bximage::qcow2::{
    SnapshotId, SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds, VmClockNanos,
};

const KERNEL: &[u8] = include_bytes!("qcow2_boot.bin");
const SUCCESS: &[u8] = b"QCOW2 ARM OK\n";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("rb-arm-qcow2-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn qemu_tool(directory: &Path, variable: &str, fallback: &str, args: &[&str]) {
    let output = Command::new(std::env::var_os(variable).unwrap_or_else(|| fallback.into()))
        .current_dir(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{fallback} {args:?}: {output:?}");
}

fn boot_qemu(directory: &Path) {
    let binary =
        std::env::var_os("QEMU_SYSTEM_AARCH64").unwrap_or_else(|| "qemu-system-aarch64".into());
    let mut command = Command::new(binary);
    command.current_dir(directory);
    if let Some(data) = std::env::var_os("QEMU_BIOS_DIR") {
        command.arg("-L").arg(data);
    }
    let mut qemu = command
        .args([
            "-machine",
            "virt-11.2,gic-version=2",
            "-cpu",
            "cortex-a57",
            "-accel",
            "tcg",
            "-m",
            "64M",
            "-nodefaults",
            "-display",
            "none",
            "-serial",
            "file:serial.log",
            "-global",
            "virtio-mmio.force-legacy=false",
            "-kernel",
            "Image",
            "-drive",
            "file=disk.qcow2,format=qcow2,if=none,id=boot",
            "-device",
            "virtio-blk-device,drive=boot",
        ])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = qemu.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = qemu.kill();
            let _ = qemu.wait();
            panic!(
                "QEMU did not power off: {:?}",
                fs::read(directory.join("serial.log"))
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "QEMU terminated with {status}");
    assert_eq!(fs::read(directory.join("serial.log")).unwrap(), SUCCESS);
}

#[test]
fn arm_qemu_and_rusty_box_boot_and_exchange_a_qcow2_disk() {
    let dir = Scratch::new();
    fs::write(dir.0.join("Image"), KERNEL).unwrap();
    let path = dir.0.join("disk.qcow2");
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    files::create(&path, CreateOptions::new(capacity)).unwrap();
    let FileImage::Qcow2(mut disk) = files::open(&path, DiskAccess::ReadWrite).unwrap() else {
        panic!("expected a writable QCOW2 image");
    };
    disk.write(GuestOffset::ZERO, &[0x51; 512]).unwrap();
    disk.flush().unwrap();
    drop(disk);
    boot_qemu(&dir.0);
    qemu_tool(
        &dir.0,
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 82 0 512", "disk.qcow2"],
    );
    qemu_tool(
        &dir.0,
        "QEMU_IMG",
        "qemu-img",
        &[
            "convert",
            "-f",
            "qcow2",
            "-O",
            "qcow2",
            "disk.qcow2",
            "reverse.qcow2",
        ],
    );

    let FileImage::Qcow2(attachment) =
        files::open(&dir.0.join("reverse.qcow2"), DiskAccess::ReadWrite).unwrap()
    else {
        panic!("expected a writable QCOW2 image");
    };
    let config = qemu_virt::qemu_virt(VirtConfig {
        debug_stops: DebugStops {
            on_undefined: true,
            on_bus_fault: true,
        },
        ..VirtConfig::default()
    });
    let build = |disk| {
        MachineBuilder::new(config)
            .ram(RamSize::bytes(64 * 1024 * 1024).unwrap())
            .virtio_disk(Disk::from_attachment(disk))
            .linux(LinuxImage::parse(KERNEL).unwrap())
            .build()
            .unwrap()
    };
    const BOOT: DiskSlot = DiskSlot::new(0);
    let identity = CheckpointDiskIdentity::new(BOOT, MediaIdentity::from_bytes([7; 32]));
    let mut machine = build(attachment.with_checkpoint_identity(identity));
    let psci_off = KERNEL
        .windows(4)
        .position(|instruction| instruction == [2, 0, 0, 0xD4])
        .unwrap();
    let entry = machine.reg_read(Reg::Pc);
    let continuation = entry + psci_off as u64;
    let outcome = machine.emu_start(entry, Some(continuation), Some(1_000_000));
    let serial: Vec<_> = machine.serial(0).unwrap().take_output().collect();
    assert_eq!(
        outcome.stop,
        StopReason::ExitReached,
        "{outcome:?}, UART {serial:?}"
    );
    assert_eq!(serial, SUCCESS);
    let checkpoints = dir.0.join("checkpoints");
    fs::create_dir(&checkpoints).unwrap();
    let store = CheckpointStore::open(&checkpoints).unwrap();
    let mut work = vec![0; 65536];
    let saved = store
        .publish_runtime(
            RuntimeCheckpointRequest {
                id: CheckpointId::new(1),
                carrier: BOOT,
                snapshot: SnapshotCapture::new(
                    SnapshotId::new(b"1").unwrap(),
                    SnapshotName::new(b"arm-state").unwrap(),
                    SnapshotTime::new(UnixSeconds::new(0), SubsecondNanos::new(0).unwrap()),
                    VmClockNanos::new(0),
                ),
            },
            &mut machine,
            &mut work,
        )
        .unwrap();
    drop(machine);
    drop(store);

    let store = CheckpointStore::open(&checkpoints).unwrap();
    let mut checkpoint = store
        .open_runtime_checkpoint(saved.id(), &[identity], &mut work)
        .unwrap();
    let mut disk = checkpoint
        .fork_for_runtime(&dir.0, &mut work)
        .unwrap()
        .pop()
        .unwrap()
        .into_attachment();
    let mut sector = [0; 512];
    disk.read(GuestOffset::ZERO, &mut sector).unwrap();
    assert_eq!(sector, [0x53; 512]);
    let state = checkpoint
        .validate()
        .unwrap()
        .unwrap()
        .inspect(|carrier| {
            let mut state = vec![0; usize::try_from(carrier.length().bytes()).unwrap()];
            carrier.read(StateOffset::ZERO, &mut state)?;
            Ok::<_, rusty_box_bximage::checkpoint::StateReadError<_>>(state)
        })
        .unwrap();
    let mut resumed = build(disk);
    resumed
        .restore_bound_snapshot(&mut state.as_slice())
        .unwrap();
    assert_eq!(resumed.reg_read(Reg::Pc), continuation);
    let outcome = resumed.step(RunBudget::Instructions(InstructionCount::new(1)));
    assert_eq!(outcome.stop, StopReason::PoweredOff);

    qemu_tool(
        &dir.0,
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 83 0 512", "reverse.qcow2"],
    );
    qemu_tool(
        &dir.0,
        "QEMU_IMG",
        "qemu-img",
        &["check", "-f", "qcow2", "reverse.qcow2"],
    );
}
