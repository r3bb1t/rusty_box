use rusty_box_bximage::disk::{GuestCapacity, GuestOffset, ReadDisk, WriteDisk};
use rusty_box_bximage::qcow2::write::{self, CreateOptions, WritableImage};
use rusty_box_bximage::qcow2::{ClusterBits, Image, Layout, RefcountWidth};
use rusty_box_bximage::storage::BufferStore;

pub fn exercise_image(buffer: &mut [u8]) {
    let store = BufferStore::empty(buffer);
    let options = CreateOptions::v3(
        GuestCapacity::from_bytes(8192).unwrap(),
        Layout::Standard(ClusterBits::from_encoded(12).unwrap()),
        RefcountWidth::Sixteen,
    );
    let store = write::create(store, options).unwrap();
    let mut image = WritableImage::open(store).unwrap();
    image.write(GuestOffset::ZERO, &[0x51; 512]).unwrap();
    image.flush().unwrap();

    let mut image = Image::open(image.into_store()).unwrap();
    let mut sector = [0; 512];
    image.read(GuestOffset::ZERO, &mut sector).unwrap();
    assert_eq!(sector, [0x51; 512]);
    assert!(image.snapshots().next_entry().unwrap().is_none());
}

pub fn attach_arm(disk: rusty_box_bximage::disk::Attachment, ram: &mut [u8]) {
    use rusty_box_aarch64::{Disk, MachineBuilder, MemoryLoan, RamSize, VirtConfig};

    let mut machine = MachineBuilder::new(VirtConfig::default())
        .ram(RamSize::bytes(ram.len() as u64).unwrap())
        .virtio_disk(Disk::from_attachment(disk))
        .bare()
        .build_in(MemoryLoan { ram, vars: &mut [] })
        .unwrap();
    let _ = core::hint::black_box(machine.step(rusty_box_core::RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(1),
    )));
}

pub fn attach_pc(
    disk: rusty_box_bximage::disk::Attachment,
    storage: &mut core::mem::MaybeUninit<rusty_box::Emulator>,
    cpus: &'static mut [&'static mut rusty_box::cpu::BxCpuC],
    ram: rusty_box::memory::BxMemoryStubC,
) {
    use rusty_box::emulator::{AtaSlot, DiskGeometry, EmulatorConfig, MachineBuilder, RunBudget};

    let machine = MachineBuilder::new(EmulatorConfig::default())
        .disk_image(
            AtaSlot::PRIMARY_MASTER,
            disk,
            DiskGeometry::decode(rusty_box::emulator::EncodedChs {
                cylinders: 16,
                heads: 16,
                sectors_per_track: 63,
            })
            .unwrap(),
        )
        .build_at(storage, cpus, ram)
        .unwrap();
    let _ = core::hint::black_box(machine.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(1),
    )));
}

#[cfg(feature = "qemu-state")]
pub fn exercise_qemu() {
    use core::convert::Infallible;

    use rusty_box_bximage::checkpoint::{ReadCheckpointState, StateLength, StateOffset};
    use rusty_box_bximage::qcow2::write::SnapshotCapture;
    use rusty_box_bximage::qcow2::{
        SnapshotId, SnapshotKey, SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds, ViewSize,
        VmClockNanos, VmStateOffset,
    };
    use rusty_box_core::snap::qemu::configuration::MachineProfile;
    use rusty_box_core::snap::qemu::{
        DecodeOptions, MigrationRecord, MigrationVersion, decode_checkpoint,
    };
    use rusty_box_core::snap::{SnapError, SnapWrite, StreamResult};

    struct Output {
        bytes: [u8; 9],
        len: usize,
    }

    impl SnapWrite for Output {
        type Error = Infallible;

        fn write_bytes(&mut self, data: &[u8]) -> StreamResult<Self::Error> {
            let end = self.len + data.len();
            self.bytes[self.len..end].copy_from_slice(data);
            self.len = end;
            Ok(())
        }
    }

    impl ReadCheckpointState for Output {
        type Error = Infallible;

        fn state_length(&self) -> StateLength {
            StateLength::from_bytes(self.len as u64)
        }

        fn read_checkpoint_state(
            &mut self,
            offset: StateOffset,
            out: &mut [u8],
        ) -> Result<(), Self::Error> {
            let start = offset.bytes() as usize;
            out.copy_from_slice(&self.bytes[start..start + out.len()]);
            Ok(())
        }
    }

    let mut sink = Output {
        bytes: [0; 9],
        len: 0,
    };
    MigrationVersion::V3.write(&mut sink).unwrap();
    MigrationRecord::End.write(&mut sink).unwrap();
    let mut source = core::hint::black_box(&sink.bytes[..sink.len]);
    assert_eq!(
        MigrationVersion::read(&mut source).unwrap(),
        MigrationVersion::V3
    );
    assert_eq!(
        MigrationRecord::read(&mut source).unwrap(),
        MigrationRecord::End
    );

    let input = core::hint::black_box(&sink.bytes[..sink.len]);
    let mut scratch = [0; 4096];
    let mut sections = [None; 8];
    let mut pc = rusty_box::qemu_state::PcCheckpointSections::default();
    assert!(matches!(
        decode_checkpoint(
            input,
            DecodeOptions::new(MachineProfile::PcI440FxV11_2),
            &mut scratch,
            &mut sections,
            &mut pc,
        ),
        Err(SnapError::Rejected(_))
    ));
    assert!(matches!(
        rusty_box_aarch64::qemu_state::inspect_arm_checkpoint(input, &mut scratch),
        Err(SnapError::Rejected(_))
    ));

    let mut storage = [0; 8192];
    let options = CreateOptions::v3(
        GuestCapacity::from_bytes(8192).unwrap(),
        Layout::Standard(ClusterBits::from_encoded(9).unwrap()),
        RefcountWidth::Sixteen,
    );
    let store = write::create(BufferStore::empty(&mut storage), options).unwrap();
    let mut image = WritableImage::open(store).unwrap();
    let key = SnapshotName::new(b"state").unwrap();
    let capture = SnapshotCapture::new(
        SnapshotId::new(b"1").unwrap(),
        key,
        SnapshotTime::new(UnixSeconds::new(0), SubsecondNanos::new(0).unwrap()),
        VmClockNanos::new(0),
    );
    image
        .create_snapshot_with_state(capture, &mut sink, &mut [0; 3])
        .unwrap();
    let mut image = Image::open(image.into_store()).unwrap();
    let mut snapshot = image
        .snapshot_view(SnapshotKey::Name(key), ViewSize::Saved)
        .unwrap();
    let mut copied = [0; 9];
    snapshot
        .read_vm_state(VmStateOffset::ZERO, &mut copied)
        .unwrap();
    assert_eq!(copied, sink.bytes);
}
