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
    image.amend_refcount_width(RefcountWidth::Eight).unwrap();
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

    use rusty_box_aarch64::qemu_state::{
        ArmAuxiliaryRam, ArmResumeInputs, FirmwareAcpiState, FirmwareCatalog, resume_arm_checkpoint,
    };
    use rusty_box_bximage::checkpoint::{
        BoundDisk, CheckpointSet, ReadCheckpointState, StateLength, StateOffset,
    };
    use rusty_box_bximage::disk::Attachment;
    use rusty_box_bximage::qcow2::write::SnapshotCapture;
    use rusty_box_bximage::qcow2::{
        SnapshotId, SnapshotKey, SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds, ViewSize,
        VmClockNanos, VmStateOffset,
    };
    use rusty_box_core::snap::qemu::configuration::MachineProfile;
    use rusty_box_core::snap::qemu::firmware::{FirmwareCursor, FirmwareSelector};
    use rusty_box_core::snap::qemu::ram::{RamBlock, RamBlockName, RamPageOffset};
    use rusty_box_core::snap::qemu::{
        CheckpointLayout, CheckpointSource, DecodeOptions, DeviceSection, EncodeOptions,
        MigrationRecord, MigrationSectionId, MigrationVersion, decode_checkpoint,
        encode_checkpoint,
    };
    use rusty_box_core::snap::{ByteCount, SnapError, SnapWrite, StreamResult};

    struct Output<const N: usize> {
        bytes: [u8; N],
        len: usize,
    }

    impl<const N: usize> SnapWrite for Output<N> {
        type Error = Infallible;

        fn write_bytes(&mut self, data: &[u8]) -> StreamResult<Self::Error> {
            let end = self.len + data.len();
            self.bytes[self.len..end].copy_from_slice(data);
            self.len = end;
            Ok(())
        }
    }

    impl<const N: usize> ReadCheckpointState for Output<N> {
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

    struct NoFirmware;

    impl FirmwareCatalog for NoFirmware {
        type RestoreError = Infallible;

        fn restore_acpi(&mut self, _: FirmwareAcpiState) -> Result<(), Infallible> {
            Ok(())
        }

        fn select(&mut self, _: FirmwareSelector) {}

        fn entry(&self, _: FirmwareSelector) -> Option<&[u8]> {
            None
        }

        fn writable_entry(&mut self, _: FirmwareSelector) -> Option<&mut [u8]> {
            None
        }

        fn written(&mut self, _: FirmwareSelector, _: FirmwareCursor, _: ByteCount) {}
    }

    impl ArmAuxiliaryRam for NoFirmware {
        fn ram_region(&self, _: &RamBlockName) -> Option<&[u8]> {
            None
        }

        fn ram_region_mut(&mut self, _: &RamBlockName) -> Option<&mut [u8]> {
            None
        }
    }

    fn arm_roundtrip(
        checkpoint: CheckpointSet<'_, Output<9>>,
        disk: BoundDisk<Attachment>,
        inputs: ArmResumeInputs<'_, NoFirmware>,
        scratch: &mut [u8],
        target: &mut Output<128>,
    ) {
        if let Ok(mut machine) = resume_arm_checkpoint(checkpoint, disk, inputs, scratch) {
            let _ = machine.write_qemu_checkpoint(target, scratch);
        }
    }
    core::hint::black_box(arm_roundtrip as fn(_, _, _, _, _));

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

    struct EmptyRam;

    impl CheckpointSource for EmptyRam {
        type Fault = Infallible;

        fn read_ram_page(
            &mut self,
            _: &RamBlock,
            _: RamPageOffset,
            page: &mut [u8; 4096],
        ) -> Result<(), Self::Fault> {
            page.fill(0);
            Ok(())
        }

        fn write_device<W: SnapWrite>(
            &mut self,
            _: &DeviceSection,
            _: &mut W,
        ) -> Result<(), SnapError<Self::Fault, W::Error>> {
            Ok(())
        }
    }

    let mut exported = Output {
        bytes: [0; 128],
        len: 0,
    };
    let blocks = core::hint::black_box([RamBlock::new(
        RamBlockName::new(b"pc.ram").unwrap(),
        ByteCount::new(4096),
    )]);
    encode_checkpoint(
        &mut exported,
        EncodeOptions {
            profile: MachineProfile::PcI440FxV11_2,
            ram_section: MigrationSectionId::from_wire(1),
            description: None,
        },
        CheckpointLayout {
            ram: &blocks,
            devices: &[],
        },
        &mut scratch,
        &mut EmptyRam,
    )
    .unwrap();
    assert_eq!(&exported.bytes[..4], b"QEVM");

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
