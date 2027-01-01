#![cfg(all(feature = "qemu-interop", feature = "qemu-state"))]

#[path = "support/qmp.rs"]
#[allow(dead_code, reason = "the other suites use single-device snapshots")]
mod qmp;

use std::path::Path;
use std::{fs, thread};

use qmp::{CHECKPOINT, Qmp, SnapshotOperation, debug_marker};
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::{CodeBreakpoint, X86Reg};
use rusty_box::emulator::{
    AtaSlot, DiskGeometry, EncodedChs, InstructionCount, MemorySize, RunBudget, StopReason,
};
use rusty_box::iodev::floppy::FloppyDrive;
use rusty_box::qemu_state::{
    FdcPhase, PcCaptureFault, PcCheckpointExportFault, PcResumeInputs,
    resume_hosted_pc_checkpoint_for_export,
};
use rusty_box_bximage::checkpoint::MediaIdentity;
use rusty_box_bximage::disk::{DiskAccess, GuestCapacity, GuestOffset, ReadDisk};
use rusty_box_bximage::files;
use rusty_box_bximage::files::checkpoint::{
    CheckpointId, CheckpointSource, CheckpointStore, CheckpointView, RuntimeCheckpointRequest,
};
use rusty_box_bximage::qcow2::write::{CreateOptions, SnapshotCapture};
use rusty_box_bximage::qcow2::{SnapshotId, SnapshotKey, SnapshotName, ViewSize};

const NODES: &[&str] = &["carrier", "floppy"];

fn launch(directory: &Path) -> Qmp {
    Qmp::launch(
        directory,
        "pc.qcow2",
        32,
        &[
            "-drive",
            "if=floppy,unit=0,file=floppy.qcow2,format=qcow2,node-name=floppy",
            "-rtc",
            "base=2024-01-02T03:04:05,clock=vm",
        ],
    )
}

fn floppy_dma(guest: &mut Vec<u8>, buffer: u16, mode: u8, command: u8) {
    let [low, high] = buffer.to_le_bytes();
    guest.extend([
        0x30, 0xC0, 0xE6, 0x0C, 0xE6, 0x81, // clear DMA flip-flop, page zero
        0xB0, low, 0xE6, 0x04, 0xB0, high, 0xE6, 0x04, // channel 2 address
        0xB0, 0xFF, 0xE6, 0x05, 0xB0, 1, 0xE6, 0x05, // 512 bytes
        0xB0, mode, 0xE6, 0x0B, 0xB0, 2, 0xE6, 0x0A, // single mode, unmask channel 2
        0xBA, 0xF5, 0x03, 0xB0, command, 0xEE, // FDC FIFO and command
        0x30, 0xC0, 0xEE, 0xEE, 0xEE, // drive, cylinder and head zero
        0xB0, 1, 0xEE, 0xB0, 2, 0xEE, 0xB0, 1, 0xEE, // sector 1, size, EOT
        0xB0, 0x1B, 0xEE, 0xB0, 0xFF, 0xEE, // gap, data length
        0x4A, 0xEC, 0x24, 0xC0, 0x3C, 0xC0, 0x75, 0xF9, // wait for result
        0x42,
    ]);
}

#[test]
fn resumes_and_exports_a_writable_floppy_checkpoint_peer() {
    thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(round_trip)
        .unwrap()
        .join()
        .unwrap();
}

fn round_trip() {
    let source = tempfile::tempdir().unwrap();
    let export = tempfile::tempdir().unwrap();
    let store_path = tempfile::tempdir().unwrap();
    let mut guest = vec![
        0xFA, 0xFC, // cli, cld
        0x31, 0xC0, 0x8E, 0xD8, 0x8E, 0xC0, // clear DS and ES
        0xBA, 0xF2, 0x03, 0xB0, 0x1C, 0xEE, // drive A motor, DMA, controller enabled
        0xB0, b'K', 0xE6, 0xE9, // notify host
        0x80, 0xFB, 0xA7, 0x75, 0xFB, // wait for host to change BL
    ];
    floppy_dma(&mut guest, 0x4400, 0x4A, 0x45); // write data
    guest.extend([
        0xEC, 0xA2, 0x00, 0x46, // consume the first result byte only
        0xE4, 0x08, // acknowledge the DMA terminal count before export
    ]);
    let continuation = 0xF0000 + guest.len() as u64;
    guest.extend([
        0xBF, 0x01, 0x46, 0xB9, 6, 0, // read the six remaining result bytes
        0xEC, 0xAA, 0xE2, 0xFC,
    ]);
    floppy_dma(&mut guest, 0x4800, 0x46, 0x46); // read the changed diskette sector
    guest.extend([0xB0, b'R', 0xE6, 0xE9, 0xF4, 0xEB, 0xFD]);
    let mut bios = vec![0; 65536];
    bios[..guest.len()].copy_from_slice(&guest);
    bios[0xFFF0..0xFFF5].copy_from_slice(&[0xEA, 0, 0, 0, 0xF0]);
    fs::write(source.path().join("bios.bin"), &bios).unwrap();
    fs::write(export.path().join("bios.bin"), &bios).unwrap();

    let carrier_path = source.path().join("pc.qcow2");
    let floppy_path = source.path().join("floppy.qcow2");
    for (path, capacity) in [
        (&carrier_path, 8 * 1024 * 1024),
        (&floppy_path, 1440 * 1024),
    ] {
        files::create(
            path,
            CreateOptions::new(GuestCapacity::from_bytes(capacity).unwrap()),
        )
        .unwrap();
    }

    let mut qmp = launch(source.path());
    qmp.command(r#"{"execute":"cont"}"#);
    debug_marker(source.path(), b"K");
    qmp.command(r#"{"execute":"stop"}"#);
    qmp.snapshot_with_devices(SnapshotOperation::Save, "carrier", NODES);
    qmp.quit();

    let name = SnapshotName::new(CHECKPOINT.as_bytes()).unwrap();
    let key = SnapshotKey::Name(name);
    let saved = files::open_snapshot_reader(&carrier_path, key, ViewSize::Saved)
        .unwrap()
        .metadata();
    let capture = SnapshotCapture::new(
        SnapshotId::new(b"1").unwrap(),
        name,
        saved.created(),
        saved.vm_clock(),
    );
    let carrier = AtaSlot::PRIMARY_MASTER.checkpoint_slot();
    let floppy = FloppyDrive::A.checkpoint_slot();
    let sources =
        [(carrier, &carrier_path), (floppy, &floppy_path)].map(|(slot, path)| CheckpointSource {
            slot,
            medium: MediaIdentity::from_bytes([slot.index() as u8; 32]),
            path,
            view: CheckpointView::Snapshot(key),
            access: DiskAccess::ReadWrite,
        });
    let mut scratch = [0; 64 * 1024];
    let store = CheckpointStore::open(store_path.path()).unwrap();
    let imported = store
        .import_snapshot(
            CheckpointId::new(1),
            &sources,
            carrier,
            capture,
            &mut scratch,
        )
        .unwrap();
    let mut checkpoint = imported.open(&store, &mut scratch).unwrap();
    let geometry = DiskGeometry::decode(EncodedChs {
        cylinders: 16,
        heads: 16,
        sectors_per_track: 63,
    })
    .unwrap();
    let mut native = resume_hosted_pc_checkpoint_for_export(
        &mut checkpoint,
        source.path(),
        PcResumeInputs::new(&bios, MemorySize::mib(32), geometry),
        &mut scratch,
    )
    .unwrap();

    let mut stream = Vec::new();
    assert!(matches!(
        native.write_qemu_checkpoint(&mut stream, &mut scratch),
        Err(PcCheckpointExportFault::State(PcCaptureFault::FloppyMedia))
    ));
    assert!(stream.is_empty());

    let payload: [u8; 512] = std::array::from_fn(|index| (index ^ (index >> 3) ^ 0x5C) as u8);
    let machine = native.machine_mut();
    machine.reg_write(X86Reg::Rbx, 0xA7);
    machine
        .mem_write(BxPhyAddress::new(0x4400), &payload)
        .unwrap();
    machine
        .set_code_breakpoints(&[CodeBreakpoint::Linear(continuation)])
        .unwrap();
    let result = machine
        .step(RunBudget::Instructions(InstructionCount::new(20_000)))
        .unwrap();
    assert!(
        matches!(result.stop, StopReason::Breakpoint(_)),
        "{result:?}"
    );
    machine.set_code_breakpoints(&[]).unwrap();
    let fdc = machine.capture_qemu_fdc().unwrap();
    assert_eq!(fdc.phase(), FdcPhase::Result);
    assert_eq!(fdc.data_pos, 1);
    let result_bytes = <[u8; 7]>::try_from(&fdc.fifo[..7]).unwrap();
    assert_eq!(result_bytes[0] & 0xC0, 0);

    let published = store
        .publish_runtime(
            RuntimeCheckpointRequest {
                id: CheckpointId::new(2),
                carrier: floppy,
                snapshot: capture,
            },
            &mut native,
            &mut scratch,
        )
        .unwrap();
    assert_eq!(published.bindings().len(), 2);
    let identities: Vec<_> = published
        .bindings()
        .iter()
        .map(|binding| binding.identity())
        .collect();
    let mut checkpoint = store
        .open_runtime_checkpoint(published.id(), &identities, &mut scratch)
        .unwrap();
    for (slot, name) in [(carrier, "pc.qcow2"), (floppy, "floppy.qcow2")] {
        checkpoint
            .export_qcow2_member(slot, &export.path().join(name), &mut scratch)
            .unwrap();
    }

    let mut sector = [0; 512];
    let mut original_floppy =
        files::open_snapshot_reader(&floppy_path, key, ViewSize::Saved).unwrap();
    original_floppy
        .read(GuestOffset::ZERO, &mut sector)
        .unwrap();
    assert_eq!(sector, [0; 512]);

    let mut qmp = launch(export.path());
    qmp.snapshot_with_devices(SnapshotOperation::Load, "floppy", NODES);
    qmp.command(r#"{"execute":"cont"}"#);
    debug_marker(export.path(), b"R");
    qmp.command(r#"{"execute":"stop"}"#);
    qmp.command(r#"{"execute":"pmemsave","arguments":{"val":17920,"size":7,"filename":"result"}}"#);
    qmp.command(
        r#"{"execute":"pmemsave","arguments":{"val":18432,"size":512,"filename":"sector"}}"#,
    );
    qmp.quit();
    assert_eq!(
        fs::read(export.path().join("result")).unwrap(),
        result_bytes
    );
    assert_eq!(fs::read(export.path().join("sector")).unwrap(), payload);
}
