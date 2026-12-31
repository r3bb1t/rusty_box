#![cfg(all(feature = "std", any(unix, windows)))]

use rusty_box::Emulator;
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::X86Reg;
use rusty_box::cpu::instrumentation::{CpuSetupMode, EmuStopReason};
use rusty_box::emulator::{
    AtaSlot, DiskGeometry, EmulatorConfig, EncodedChs, InstructionCount, MachineBuilder,
    MemorySize, RunBudget,
};
use rusty_box_bximage::checkpoint::{DiskSlot, MediaIdentity, StateOffset};
use rusty_box_bximage::disk::{Attachment, GuestOffset, ReadDisk};
use rusty_box_bximage::files::checkpoint::{
    CheckpointId, CheckpointSource, CheckpointState, CheckpointStore, CheckpointView,
    RuntimeCheckpointRequest, checkpoint_source_bindings,
};
use rusty_box_bximage::files::{DiskFormat, ImageSelection};
use rusty_box_bximage::qcow2::write::SnapshotCapture;
use rusty_box_bximage::qcow2::{
    SnapshotId, SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds, VmClockNanos,
};

fn machine(disk: Attachment) -> Box<Emulator> {
    let geometry = DiskGeometry::decode(EncodedChs {
        cylinders: 1,
        heads: 1,
        sectors_per_track: 1,
    })
    .unwrap();
    let mut machine = MachineBuilder::new(EmulatorConfig {
        memory: MemorySize::bytes(4 * 1024 * 1024),
        ..EmulatorConfig::default()
    })
    .disk_image(AtaSlot::PRIMARY_MASTER, disk, geometry)
    .build()
    .unwrap();
    machine
        .setup_cpu_mode(CpuSetupMode::FlatProtected32)
        .unwrap();
    machine
}

#[test]
fn native_checkpoint_captures_guest_writes_and_resumes_from_a_private_fork() {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(|| {
            const CODE: u64 = 0x1000;
            const BUFFER: u64 = 0x2000;
            const BOOT: DiskSlot = DiskSlot::new(0);
            let temp = tempfile::tempdir().unwrap();
            let raw = temp.path().join("boot.raw");
            let directory = temp.path().join("checkpoints");
            std::fs::create_dir(&directory).unwrap();
            std::fs::write(&raw, [0x42; 512]).unwrap();
            let sources = [CheckpointSource {
                slot: BOOT,
                medium: MediaIdentity::from_bytes([7; 32]),
                path: &raw,
                view: CheckpointView::Active(ImageSelection::Explicit(DiskFormat::Raw)),
            }];
            let mut workspace = vec![0; 65536];
            let expected = checkpoint_source_bindings(&sources, &mut workspace).unwrap();
            let store = CheckpointStore::open(&directory).unwrap();
            let capture = SnapshotCapture::new(
                SnapshotId::new(b"1").unwrap(),
                SnapshotName::new(b"pc-state").unwrap(),
                SnapshotTime::new(UnixSeconds::new(0), SubsecondNanos::new(0).unwrap()),
                VmClockNanos::new(0),
            );
            let pristine_id = CheckpointId::new(1);
            store
                .publish(
                    pristine_id,
                    &expected,
                    &sources,
                    capture,
                    CheckpointState::DiskOnly,
                    &mut workspace,
                )
                .unwrap();
            let mut pristine = store
                .open_checkpoint(pristine_id, &expected, &mut workspace)
                .unwrap();
            let disk = pristine
                .fork_for_runtime(temp.path(), &mut workspace)
                .unwrap()
                .pop()
                .unwrap();
            let mut running = machine(disk.into_attachment());
            running
                .mem_write(BxPhyAddress::new(CODE), WRITE_FIRST_SECTOR)
                .unwrap();
            running
                .mem_write(BxPhyAddress::new(BUFFER), &[0xA7; 512])
                .unwrap();
            let continuation = CODE + WRITE_FIRST_SECTOR.len() as u64 - 2;
            assert_eq!(
                running
                    .emu_start(CODE, Some(continuation), None, Some(4096))
                    .unwrap(),
                EmuStopReason::ReachedUntil,
            );
            assert_eq!(running.reg_read(X86Reg::Rip), continuation);
            assert_eq!(running.reg_read(X86Reg::Rax), 42);
            assert!(running.save_bound_snapshot(&mut Vec::new()).is_err());
            let published = store
                .publish_runtime(
                    RuntimeCheckpointRequest {
                        id: CheckpointId::new(2),
                        carrier: BOOT,
                        snapshot: capture,
                    },
                    &mut *running,
                    &mut workspace,
                )
                .unwrap();
            assert_ne!(published.bindings(), &expected);
            assert_eq!(published.bindings()[0].identity(), expected[0].identity());
            drop(running);
            drop(store);
            let store = CheckpointStore::open(&directory).unwrap();
            assert!(
                store
                    .open_checkpoint(published.id(), &expected, &mut workspace)
                    .is_err()
            );
            let mut checkpoint = store
                .open_runtime_checkpoint(published.id(), &[expected[0].identity()], &mut workspace)
                .unwrap();
            let disk = checkpoint
                .fork_for_runtime(temp.path(), &mut workspace)
                .unwrap()
                .pop()
                .unwrap();
            let mut disk = disk.into_attachment();
            let mut saved_sector = [0; 512];
            disk.read(GuestOffset::ZERO, &mut saved_sector).unwrap();
            assert_eq!(saved_sector, [0xA7; 512]);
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
            let mut restored = machine(disk);
            restored
                .restore_bound_snapshot(&mut state.as_slice())
                .unwrap();
            assert_eq!(restored.reg_read(X86Reg::Rip), continuation);
            restored
                .step(RunBudget::Instructions(InstructionCount::new(1)))
                .unwrap();
            assert_eq!(restored.reg_read(X86Reg::Rax), 43);
            assert_eq!(std::fs::read(&raw).unwrap(), [0x42; 512]);
        })
        .unwrap()
        .join()
        .unwrap();
}

// Flat 32-bit guest code. Write the sector at LBA 0 from DS:0x2000,
// wait for the ATA command to finish, then leave two increments to observe.
const WRITE_FIRST_SECTOR: &[u8] = &[
    0xFC, 0xBA, 0xF6, 0x01, 0x00, 0x00, 0xB0, 0xE0, 0xEE, 0xBA, 0xF2, 0x01, 0x00, 0x00, 0xB0, 0x01,
    0xEE, 0x42, 0x31, 0xC0, 0xEE, 0x42, 0xEE, 0x42, 0xEE, 0xBA, 0xF7, 0x01, 0x00, 0x00, 0xB0, 0x30,
    0xEE, 0xEC, 0xA8, 0x80, 0x75, 0xFB, 0xA8, 0x08, 0x74, 0xF7, 0xBA, 0xF0, 0x01, 0x00, 0x00, 0xBE,
    0x00, 0x20, 0x00, 0x00, 0xB9, 0x00, 0x01, 0x00, 0x00, 0x66, 0xF3, 0x6F, 0xBA, 0xF7, 0x01, 0x00,
    0x00, 0xEC, 0xA8, 0x80, 0x75, 0xFB, 0xB8, 0x29, 0x00, 0x00, 0x00, 0x40, 0x40, 0xF4,
];
