#![cfg(all(feature = "std", any(unix, windows)))]

use std::io::{self, Read};

use rusty_box::Emulator;
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::X86Reg;
use rusty_box::cpu::instrumentation::CpuSetupMode;
use rusty_box::emulator::{
    AtaSlot, DiskGeometry, EmulatorConfig, EncodedChs, InstructionCount, MachineBuilder,
    MemorySize, RunBudget,
};
use rusty_box_bximage::checkpoint::{
    DiskSlot, MediaIdentity, ReadCheckpointState, StateLength, StateOffset,
};
use rusty_box_bximage::disk::Attachment;
use rusty_box_bximage::files::checkpoint::{
    CheckpointId, CheckpointSource, CheckpointState, CheckpointStore, CheckpointView,
    checkpoint_source_bindings,
};
use rusty_box_bximage::files::{DiskFormat, ImageSelection};
use rusty_box_bximage::qcow2::write::SnapshotCapture;
use rusty_box_bximage::qcow2::{
    SnapshotId, SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds, VmClockNanos,
};

struct NativeState<'a>(&'a [u8]);

impl ReadCheckpointState for NativeState<'_> {
    type Error = io::Error;

    fn state_length(&self) -> StateLength {
        StateLength::from_bytes(self.0.len() as u64)
    }

    fn read_checkpoint_state(&mut self, offset: StateOffset, out: &mut [u8]) -> io::Result<()> {
        let offset = usize::try_from(offset.bytes()).map_err(io::Error::other)?;
        let mut reader = self.0.get(offset..).ok_or(io::ErrorKind::UnexpectedEof)?;
        reader.read_exact(out)
    }
}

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
fn published_native_checkpoint_resumes_on_an_isolated_qcow2_fork() {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(|| {
            const CODE: u64 = 0x1000;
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
                .mem_write(BxPhyAddress::new(CODE), &[0x40, 0x40, 0xF4])
                .unwrap();
            running.reg_write(X86Reg::Rip, CODE);
            running.reg_write(X86Reg::Rax, 41);
            running
                .step(RunBudget::Instructions(InstructionCount::new(1)))
                .unwrap();
            assert_eq!(running.reg_read(X86Reg::Rax), 42);
            let mut native = Vec::new();
            running.save_bound_snapshot(&mut native).unwrap();
            drop(running);

            let checkpoint_id = CheckpointId::new(2);
            store
                .publish(
                    checkpoint_id,
                    &expected,
                    &sources,
                    capture,
                    CheckpointState::Separate {
                        carrier: BOOT,
                        stream: &mut NativeState(&native),
                    },
                    &mut workspace,
                )
                .unwrap();
            drop(store);
            let store = CheckpointStore::open(&directory).unwrap();
            let mut checkpoint = store
                .open_checkpoint(checkpoint_id, &expected, &mut workspace)
                .unwrap();
            let disk = checkpoint
                .fork_for_runtime(temp.path(), &mut workspace)
                .unwrap()
                .pop()
                .unwrap();
            let mut state = vec![0; native.len()];
            checkpoint
                .validate()
                .unwrap()
                .unwrap()
                .inspect(|carrier| carrier.read(StateOffset::ZERO, &mut state))
                .unwrap();
            let mut restored = machine(disk.into_attachment());
            restored
                .restore_bound_snapshot(&mut state.as_slice())
                .unwrap();
            assert_eq!(restored.reg_read(X86Reg::Rip), CODE + 1);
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
