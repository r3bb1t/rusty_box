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
use rusty_box::iodev::floppy::{FloppyDrive, FloppyFault};
use rusty_box::qemu_state::{
    FdcPhase, HostedPcCaptureFault, PcCaptureFault, PcCheckpointExportFault, PcResumeInputs,
    PcResumedCheckpoint, resume_hosted_pc_checkpoint_for_export,
};
use rusty_box_bximage::checkpoint::MediaIdentity;
use rusty_box_bximage::disk::{DiskAccess, GuestCapacity, GuestOffset, ReadDisk};
use rusty_box_bximage::files::checkpoint::{
    CheckpointId, CheckpointSource, CheckpointStore, CheckpointView, RuntimeCheckpointError,
    RuntimeCheckpointRequest,
};
use rusty_box_bximage::files::{self, FileImage};
use rusty_box_bximage::qcow2::write::{CreateOptions, SnapshotCapture};
use rusty_box_bximage::qcow2::{SnapshotId, SnapshotKey, SnapshotName, ViewSize};

const NODES: &[&str] = &["carrier", "floppy"];

#[derive(Clone, Copy)]
struct FloppyFixture {
    drive: FloppyDrive,
    size_kib: u64,
    rate: u8,
    sectors_per_track: usize,
}

impl FloppyFixture {
    const DOUBLE_DENSITY: Self = Self {
        drive: FloppyDrive::B,
        size_kib: 720,
        rate: 2,
        sectors_per_track: 9,
    };
    const EXTRA_DENSITY: Self = Self {
        drive: FloppyDrive::A,
        size_kib: 2880,
        rate: 3,
        sectors_per_track: 36,
    };
    const HIGH_DENSITY: Self = Self {
        drive: FloppyDrive::A,
        size_kib: 1440,
        rate: 0,
        sectors_per_track: 18,
    };

    fn unit(self) -> u8 {
        match self.drive {
            FloppyDrive::A => 0,
            FloppyDrive::B => 1,
        }
    }
}

enum FloppyIo {
    Pio,
    Dma,
}

fn floppy_guest(floppy: FloppyFixture, io: FloppyIo) -> Vec<u8> {
    let unit = floppy.unit();
    let dma = match io {
        FloppyIo::Pio => 0,
        FloppyIo::Dma => 0x08,
    };
    let dor = 0x04 | dma | (0x10 << unit) | unit;
    let mut guest = vec![
        0xFA, 0xFC, // cli, cld
        0x31, 0xC0, 0x8E, 0xD8, 0x8E, 0xC0, // clear DS and ES
    ];
    guest.extend([0xBA, 0xF2, 0x03, 0xB0, dor, 0xEE]); // enable controller and motor
    guest.extend([0xBA, 0xF7, 0x03, 0xB0, floppy.rate, 0xEE]); // program data rate
    guest
}

fn wait_for_native_resume(guest: &mut Vec<u8>) {
    guest.extend([
        0xB0, b'K', 0xE6, 0xE9, // notify host
        0x80, 0xFB, 0xA7, 0x75, 0xFB, // wait for host to change BL
    ]);
}

fn guest_done(guest: &mut Vec<u8>) {
    guest.extend([0xB0, b'R', 0xE6, 0xE9, 0xF4, 0xEB, 0xFD]);
}

fn launch(directory: &Path, floppy: FloppyFixture) -> Qmp {
    Qmp::launch(
        directory,
        "pc.qcow2",
        32,
        &[
            "-drive",
            &format!(
                "if=floppy,unit={},file=floppy.qcow2,format=qcow2,node-name=floppy",
                floppy.unit()
            ),
            "-rtc",
            "base=2024-01-02T03:04:05,clock=vm",
        ],
    )
}

fn floppy_dma(guest: &mut Vec<u8>, buffer: u16, mode: u8, command: u8) {
    program_floppy_dma(guest, buffer, mode);
    guest.extend([0xB0, 2, 0xE6, 0x0A]); // unmask channel 2
    floppy_command(guest, command, 0, 1);
    wait_for_floppy_result(guest);
}

fn program_floppy_dma(guest: &mut Vec<u8>, buffer: u16, mode: u8) {
    let [low, high] = buffer.to_le_bytes();
    guest.extend([
        0x30, 0xC0, 0xE6, 0x0C, 0xE6, 0x81, // clear DMA flip-flop, page zero
        0xB0, low, 0xE6, 0x04, 0xB0, high, 0xE6, 0x04, // channel 2 address
        0xB0, 0xFF, 0xE6, 0x05, 0xB0, 1, 0xE6, 0x05, // 512 bytes
        0xB0, mode, 0xE6, 0x0B, // single mode
    ]);
}

fn wait_for_floppy_result(guest: &mut Vec<u8>) {
    guest.extend([
        0x4A, 0xEC, 0x24, 0xC0, 0x3C, 0xC0, 0x75, 0xF9, // wait for result
        0x42,
    ]);
}

fn floppy_command(guest: &mut Vec<u8>, command: u8, unit: u8, last_sector: u8) {
    emit_floppy_command(guest, [command, unit, 0, 0, 1, 2, last_sector, 0x1B, 0xFF]);
}

fn emit_floppy_command(guest: &mut Vec<u8>, bytes: [u8; 9]) {
    guest.extend([0xBA, 0xF5, 0x03]); // mov dx, FDC FIFO
    for byte in bytes {
        guest.extend([0xB0, byte, 0xEE]); // mov al, byte; out dx, al
    }
}

#[test]
fn resumes_and_exports_a_writable_floppy_checkpoint_peer() {
    run_guest_test(round_trip);
}

fn run_guest_test(test: impl FnOnce() + Send + 'static) {
    thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(test)
        .unwrap()
        .join()
        .unwrap();
}

fn round_trip() {
    let floppy = FloppyFixture::HIGH_DENSITY;
    let source = tempfile::tempdir().unwrap();
    let export = tempfile::tempdir().unwrap();
    let store_path = tempfile::tempdir().unwrap();
    let mut guest = floppy_guest(floppy, FloppyIo::Dma);
    wait_for_native_resume(&mut guest);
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
    guest_done(&mut guest);
    let bios = create_images(source.path(), export.path(), &guest, floppy);
    let store = CheckpointStore::open(store_path.path()).unwrap();
    let mut scratch = [0; 64 * 1024];
    let (mut native, capture) =
        import_floppy_checkpoint(source.path(), &store, &bios, floppy, &mut scratch);

    let mut stream = Vec::new();
    assert!(matches!(
        native.write_qemu_checkpoint(&mut stream, &mut scratch),
        Err(PcCheckpointExportFault::State(PcCaptureFault::FloppyMedia))
    ));
    assert!(stream.is_empty());

    let payload: [u8; 512] = std::array::from_fn(|index| (index ^ (index >> 3) ^ 0x5C) as u8);
    native
        .machine_mut()
        .mem_write(BxPhyAddress::new(0x4400), &payload)
        .unwrap();
    advance_floppy_guest(&mut native, continuation);
    let fdc = native.machine().capture_qemu_fdc().unwrap();
    assert_eq!(fdc.phase(), FdcPhase::Result);
    assert_eq!(fdc.data_pos, 1);
    let result_bytes = <[u8; 7]>::try_from(&fdc.fifo[..7]).unwrap();
    assert_eq!(result_bytes[0] & 0xC0, 0);

    export_floppy_checkpoint(
        &store,
        &mut native,
        capture,
        export.path(),
        floppy,
        &mut scratch,
    );

    let mut sector = [0; 512];
    let mut original_floppy = files::open_snapshot_reader(
        &source.path().join("floppy.qcow2"),
        SnapshotKey::Name(capture.name()),
        ViewSize::Saved,
    )
    .unwrap();
    original_floppy
        .read(GuestOffset::ZERO, &mut sector)
        .unwrap();
    assert_eq!(sector, [0; 512]);

    let mut qmp = resume_in_qemu(export.path(), floppy);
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

#[test]
fn resumes_a_floppy_pio_read_in_the_middle_of_the_second_sector() {
    check_floppy_pio(PioTransfer::Read, FloppyFixture::HIGH_DENSITY);
}

#[test]
fn resumes_a_floppy_pio_write_in_the_middle_of_the_second_sector() {
    check_floppy_pio(PioTransfer::Write, FloppyFixture::HIGH_DENSITY);
}

#[test]
fn resumes_a_720_kib_qemu_floppy_checkpoint_on_drive_b() {
    check_floppy_pio(PioTransfer::Read, FloppyFixture::DOUBLE_DENSITY);
}

#[test]
fn resumes_a_2880_kib_qemu_floppy_checkpoint() {
    check_floppy_pio(PioTransfer::Read, FloppyFixture::EXTRA_DENSITY);
}

#[test]
fn non_multitrack_pio_write_preserves_the_qemu_end_of_track_status() {
    run_guest_test(|| pio_boundary_round_trip(PioTransfer::Write));
}

#[test]
fn short_pio_read_preserves_the_qemu_last_byte() {
    run_guest_test(|| pio_boundary_round_trip(PioTransfer::Read));
}

#[test]
fn exports_a_mounted_floppy_read_id_timer() {
    run_guest_test(read_id_round_trip);
}

fn read_id_round_trip() {
    let floppy = FloppyFixture::HIGH_DENSITY;
    let source = tempfile::tempdir().unwrap();
    let export = tempfile::tempdir().unwrap();
    let store_path = tempfile::tempdir().unwrap();
    let mut guest = floppy_guest(floppy, FloppyIo::Dma);
    wait_for_native_resume(&mut guest);
    guest.extend([0xBA, 0xF5, 0x03, 0xB0, 0x4A, 0xEE, 0x30, 0xC0, 0xEE]); // READ ID on drive A
    let exported_pc = 0xF0000 + guest.len() as u64;
    wait_for_floppy_result(&mut guest);
    guest.extend([0xBF, 0, 0x48]); // DI = 4800h
    transfer_floppy_bytes(&mut guest, PioTransfer::Read, 7);
    guest_done(&mut guest);
    let bios = create_images(source.path(), export.path(), &guest, floppy);
    let store = CheckpointStore::open(store_path.path()).unwrap();
    let mut scratch = [0; 64 * 1024];
    let (mut native, capture) =
        import_floppy_checkpoint(source.path(), &store, &bios, floppy, &mut scratch);
    advance_floppy_guest(&mut native, exported_pc);
    let fdc = native.machine().capture_qemu_fdc().unwrap();
    assert_eq!(fdc.phase(), FdcPhase::Execution);
    assert!(fdc.result_timer.unwrap().deadline().is_some());
    export_floppy_checkpoint(
        &store,
        &mut native,
        capture,
        export.path(),
        floppy,
        &mut scratch,
    );

    let mut qmp = resume_in_qemu(export.path(), floppy);
    qmp.command(r#"{"execute":"pmemsave","arguments":{"val":18432,"size":7,"filename":"result"}}"#);
    qmp.quit();
    assert_eq!(
        fs::read(export.path().join("result")).unwrap(),
        [0, 0, 0, 0, 0, 2, 2]
    );
}

fn pio_boundary_round_trip(transfer: PioTransfer) {
    let floppy = FloppyFixture::HIGH_DENSITY;
    let source = tempfile::tempdir().unwrap();
    let export = tempfile::tempdir().unwrap();
    let store_path = tempfile::tempdir().unwrap();
    let mut guest = floppy_guest(floppy, FloppyIo::Pio);
    guest.extend([0xBF, 0, 0x48]); // DI = 4800h
    match transfer {
        PioTransfer::Read => {
            emit_floppy_command(&mut guest, [0x46, 0, 0, 0, 1, 0, 1, 0x1B, 7]);
            transfer_floppy_bytes(&mut guest, transfer, 3);
        }
        PioTransfer::Write => {
            floppy_command(&mut guest, 0x45, 0, 1);
            write_floppy_fill(&mut guest, 64);
        }
    }
    wait_for_native_resume(&mut guest);
    let exported_pc = 0xF0000 + guest.len() as u64;
    match transfer {
        PioTransfer::Read => transfer_floppy_bytes(&mut guest, transfer, 4),
        PioTransfer::Write => write_floppy_fill(&mut guest, 448),
    }
    guest.extend([0x4A, 0xEC, 0xA2, 7, 0x48]); // read the main status register into 4807h
    let completed_pc = 0xF0000 + guest.len() as u64;
    guest_done(&mut guest);
    let bios = create_images(source.path(), export.path(), &guest, floppy);
    if matches!(transfer, PioTransfer::Read) {
        seed_floppy(source.path(), &[0xD6; 512]);
    }
    let store = CheckpointStore::open(store_path.path()).unwrap();
    let mut scratch = [0; 64 * 1024];
    let (mut native, capture) =
        import_floppy_checkpoint(source.path(), &store, &bios, floppy, &mut scratch);
    advance_floppy_guest(&mut native, exported_pc);
    export_floppy_checkpoint(
        &store,
        &mut native,
        capture,
        export.path(),
        floppy,
        &mut scratch,
    );
    advance_floppy_guest(&mut native, completed_pc);
    let mut native_bytes = [0; 8];
    native
        .machine_mut()
        .mem_read(BxPhyAddress::new(0x4800), &mut native_bytes)
        .unwrap();

    let mut qmp = resume_in_qemu(export.path(), floppy);
    qmp.command(r#"{"execute":"pmemsave","arguments":{"val":18432,"size":8,"filename":"result"}}"#);
    qmp.quit();
    let qemu_bytes = fs::read(export.path().join("result")).unwrap();
    let expected = match transfer {
        PioTransfer::Read => [0xD6, 0xD6, 0xD6, 0xD6, 0xD6, 0xD6, 2, 0xD0],
        PioTransfer::Write => [0, 0, 0, 0, 0, 0, 0, 0x30],
    };
    assert_eq!(qemu_bytes, expected);
    assert_eq!(native_bytes, expected);
}

fn write_floppy_fill(guest: &mut Vec<u8>, count: u16) {
    let [low, high] = count.to_le_bytes();
    guest.extend([0xB9, low, high, 0xB0, 0xD6, 0xEE, 0xE2, 0xFD]); // mov cx; mov al; out; loop
}

#[test]
fn resumes_queued_floppy_dma_natively_and_rejects_a_lossy_export() {
    run_guest_test(queued_floppy_dma);
}

fn queued_floppy_dma() {
    let floppy = FloppyFixture::HIGH_DENSITY;
    let source = tempfile::tempdir().unwrap();
    let export = tempfile::tempdir().unwrap();
    let store_path = tempfile::tempdir().unwrap();
    let mut guest = floppy_guest(floppy, FloppyIo::Dma);
    guest.extend([0xB0, 6, 0xE6, 0x0A]); // mask channel 2
    program_floppy_dma(&mut guest, 0x4800, 0x46);
    floppy_command(&mut guest, 0x46, floppy.unit(), 1);
    wait_for_native_resume(&mut guest);
    guest.extend([0xB0, 2, 0xE6, 0x0A]); // unmask channel 2
    wait_for_floppy_result(&mut guest);
    let continuation = 0xF0000 + guest.len() as u64;
    guest.extend([0xF4, 0xEB, 0xFD]);
    let bios = create_images(source.path(), export.path(), &guest, floppy);
    let payload: [u8; 512] = std::array::from_fn(|index| (index ^ (index >> 3) ^ 0xC4) as u8);
    seed_floppy(source.path(), &payload);
    let store = CheckpointStore::open(store_path.path()).unwrap();
    let mut scratch = [0; 64 * 1024];
    let (mut native, capture) =
        import_floppy_checkpoint(source.path(), &store, &bios, floppy, &mut scratch);
    assert_eq!(
        native.machine().capture_qemu_fdc().unwrap().phase(),
        FdcPhase::Execution
    );
    let failed = store.publish_runtime(
        RuntimeCheckpointRequest {
            id: CheckpointId::new(2),
            carrier: floppy.drive.checkpoint_slot(),
            snapshot: capture,
        },
        &mut native,
        &mut scratch,
    );
    assert!(matches!(
        failed,
        Err(RuntimeCheckpointError::Machine(
            HostedPcCaptureFault::Floppy(FloppyFault::CheckpointDmaExecution)
        ))
    ));
    advance_floppy_guest(&mut native, continuation);
    let mut sector = [0; 512];
    native
        .machine_mut()
        .mem_read(BxPhyAddress::new(0x4800), &mut sector)
        .unwrap();
    assert_eq!(sector, payload);
}

#[derive(Clone, Copy)]
enum PioTransfer {
    Read,
    Write,
}

fn check_floppy_pio(transfer: PioTransfer, floppy: FloppyFixture) {
    run_guest_test(move || pio_round_trip(transfer, floppy));
}

fn pio_round_trip(transfer: PioTransfer, floppy: FloppyFixture) {
    let source = tempfile::tempdir().unwrap();
    let export = tempfile::tempdir().unwrap();
    let store_path = tempfile::tempdir().unwrap();
    let mut guest = floppy_guest(floppy, FloppyIo::Pio);
    let unit = floppy.unit();
    guest.extend([0xBF, 0, 0x48]); // DI = 4800h
    match transfer {
        PioTransfer::Read => floppy_command(&mut guest, 0xC6, unit, 1),
        PioTransfer::Write => {
            guest.extend([
                0x0E, 0x1F, 0xBE, 0, 0x08, // copy the ROM payload from CS:0800h
                0xB9, 0, 4, 0xF3, 0xA4, // 1024 bytes to ES:4800h
                0x31, 0xC0, 0x8E, 0xD8, 0xBE, 0, 0x48, // DS = 0, SI = 4800h
            ]);
            floppy_command(&mut guest, 0xC5, unit, 1); // multitrack write, one sector on each head
        }
    }
    transfer_floppy_bytes(&mut guest, transfer, 64);
    wait_for_native_resume(&mut guest);
    transfer_floppy_bytes(&mut guest, transfer, 471);
    let continuation = 0xF0000 + guest.len() as u64;
    transfer_floppy_bytes(&mut guest, transfer, 489);
    transfer_floppy_bytes(&mut guest, PioTransfer::Read, 7);
    guest_done(&mut guest);
    let payload: [u8; 1024] =
        std::array::from_fn(|index| (index ^ (index >> 3) ^ (index >> 9) ^ 0x5C) as u8);
    if matches!(transfer, PioTransfer::Write) {
        guest.resize(0x0800, 0);
        guest.extend(payload);
    }
    let bios = create_images(source.path(), export.path(), &guest, floppy);
    let second_head_offset = floppy.sectors_per_track * 512;
    if matches!(transfer, PioTransfer::Read) {
        let mut disk = vec![0; second_head_offset + 512];
        disk[..512].copy_from_slice(&payload[..512]);
        disk[second_head_offset..].copy_from_slice(&payload[512..]);
        seed_floppy(source.path(), &disk);
    }

    let store = CheckpointStore::open(store_path.path()).unwrap();
    let mut scratch = [0; 64 * 1024];
    let (mut native, capture) =
        import_floppy_checkpoint(source.path(), &store, &bios, floppy, &mut scratch);
    assert_eq!(native.machine().capture_qemu_fdc().unwrap().data_pos, 64);
    advance_floppy_guest(&mut native, continuation);
    let fdc = native.machine().capture_qemu_fdc().unwrap();
    assert_eq!(fdc.phase(), FdcPhase::Execution);
    assert_eq!(fdc.data_pos, 535);
    export_floppy_checkpoint(
        &store,
        &mut native,
        capture,
        export.path(),
        floppy,
        &mut scratch,
    );

    let mut qmp = resume_in_qemu(export.path(), floppy);
    qmp.command(
        r#"{"execute":"pmemsave","arguments":{"val":18432,"size":1031,"filename":"sectors"}}"#,
    );
    qmp.quit();
    let data = fs::read(export.path().join("sectors")).unwrap();
    assert_eq!(&data[..1024], &payload);
    match transfer {
        PioTransfer::Read => assert_eq!(&data[1024..], &[unit | 4, 0, 0, 0, 1, 1, 2]),
        PioTransfer::Write => {
            assert_eq!(&data[1024..], &[0x20, 0, 0, 1, 0, 1, 2]);
            let FileImage::Qcow2(mut disk) =
                files::open(&export.path().join("floppy.qcow2"), DiskAccess::ReadOnly).unwrap()
            else {
                panic!("expected the exported QCOW2 disk");
            };
            let mut first_head = [0; 512];
            let mut second_head = [0; 512];
            disk.read(GuestOffset::ZERO, &mut first_head).unwrap();
            disk.read(
                GuestOffset::from_bytes(second_head_offset as u64),
                &mut second_head,
            )
            .unwrap();
            assert_eq!(&first_head, &payload[..512]);
            assert_eq!(&second_head, &payload[512..]);
        }
    }
}

fn seed_floppy(source: &Path, payload: &[u8]) {
    let FileImage::Qcow2(mut disk) =
        files::open(&source.join("floppy.qcow2"), DiskAccess::ReadWrite).unwrap()
    else {
        panic!("expected a writable QCOW2 fixture");
    };
    disk.write(GuestOffset::ZERO, payload).unwrap();
    disk.flush().unwrap();
}

fn transfer_floppy_bytes(guest: &mut Vec<u8>, transfer: PioTransfer, count: u16) {
    let [low, high] = count.to_le_bytes();
    let [first, second] = match transfer {
        PioTransfer::Read => [0xEC, 0xAA],  // in al, dx; stosb
        PioTransfer::Write => [0xAC, 0xEE], // lodsb; out dx, al
    };
    guest.extend([0xB9, low, high, first, second, 0xE2, 0xFC]); // mov cx, count; transfer; loop
}

fn create_images(source: &Path, export: &Path, guest: &[u8], floppy: FloppyFixture) -> Vec<u8> {
    let mut bios = vec![0; 65536];
    bios[..guest.len()].copy_from_slice(guest);
    bios[0xFFF0..0xFFF5].copy_from_slice(&[0xEA, 0, 0, 0, 0xF0]);
    fs::write(source.join("bios.bin"), &bios).unwrap();
    fs::write(export.join("bios.bin"), &bios).unwrap();
    for (path, capacity) in [
        (source.join("pc.qcow2"), 8 * 1024 * 1024),
        (source.join("floppy.qcow2"), floppy.size_kib * 1024),
    ] {
        files::create(
            &path,
            CreateOptions::new(GuestCapacity::from_bytes(capacity).unwrap()),
        )
        .unwrap();
    }
    bios
}

fn import_floppy_checkpoint(
    source: &Path,
    store: &CheckpointStore,
    bios: &[u8],
    floppy: FloppyFixture,
    scratch: &mut [u8],
) -> (PcResumedCheckpoint, SnapshotCapture<'static>) {
    let mut qmp = launch(source, floppy);
    qmp.command(r#"{"execute":"cont"}"#);
    debug_marker(source, b"K");
    qmp.command(r#"{"execute":"stop"}"#);
    qmp.snapshot_with_devices(SnapshotOperation::Save, "carrier", NODES);
    qmp.quit();

    let carrier_path = source.join("pc.qcow2");
    let floppy_path = source.join("floppy.qcow2");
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
    let floppy = floppy.drive.checkpoint_slot();
    let sources =
        [(carrier, &carrier_path), (floppy, &floppy_path)].map(|(slot, path)| CheckpointSource {
            slot,
            medium: MediaIdentity::from_bytes([slot.index() as u8; 32]),
            path,
            view: CheckpointView::Snapshot(key),
            access: DiskAccess::ReadWrite,
        });
    let imported = store
        .import_snapshot(CheckpointId::new(1), &sources, carrier, capture, scratch)
        .unwrap();
    let mut checkpoint = imported.open(store, scratch).unwrap();
    let geometry = DiskGeometry::decode(EncodedChs {
        cylinders: 16,
        heads: 16,
        sectors_per_track: 63,
    })
    .unwrap();
    let native = resume_hosted_pc_checkpoint_for_export(
        &mut checkpoint,
        source,
        PcResumeInputs::new(bios, MemorySize::mib(32), geometry),
        scratch,
    )
    .unwrap();
    (native, capture)
}

fn advance_floppy_guest(native: &mut PcResumedCheckpoint, continuation: u64) {
    let machine = native.machine_mut();
    machine.reg_write(X86Reg::Rbx, 0xA7);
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
}

fn export_floppy_checkpoint(
    store: &CheckpointStore,
    native: &mut PcResumedCheckpoint,
    capture: SnapshotCapture,
    export: &Path,
    floppy: FloppyFixture,
    scratch: &mut [u8],
) {
    let carrier = AtaSlot::PRIMARY_MASTER.checkpoint_slot();
    let floppy = floppy.drive.checkpoint_slot();
    let published = store
        .publish_runtime(
            RuntimeCheckpointRequest {
                id: CheckpointId::new(2),
                carrier: floppy,
                snapshot: capture,
            },
            native,
            scratch,
        )
        .unwrap();
    assert_eq!(published.bindings().len(), 2);
    let identities: Vec<_> = published
        .bindings()
        .iter()
        .map(|binding| binding.identity())
        .collect();
    let mut checkpoint = store
        .open_runtime_checkpoint(published.id(), &identities, scratch)
        .unwrap();
    for (slot, name) in [(carrier, "pc.qcow2"), (floppy, "floppy.qcow2")] {
        checkpoint
            .export_qcow2_member(slot, &export.join(name), scratch)
            .unwrap();
    }
}

fn resume_in_qemu(export: &Path, floppy: FloppyFixture) -> Qmp {
    let mut qmp = launch(export, floppy);
    qmp.snapshot_with_devices(SnapshotOperation::Load, "floppy", NODES);
    qmp.command(r#"{"execute":"cont"}"#);
    debug_marker(export, b"R");
    qmp.command(r#"{"execute":"stop"}"#);
    qmp
}
