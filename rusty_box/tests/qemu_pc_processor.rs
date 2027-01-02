#![cfg(all(feature = "qemu-interop", feature = "qemu-state"))]

use std::convert::Infallible;
use std::fs::{File, OpenOptions};
use std::ops::Range;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

#[path = "support/qmp.rs"]
mod qmp;

use qmp::{Qmp, SnapshotOperation, TcgThreading, debug_marker};
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::builder::BxCpuBuilder;
use rusty_box::cpu::instrumentation::CpuSetupMode;
use rusty_box::cpu::memory_session::{MemorySession, SessionStop};
use rusty_box::cpu::{CpuError, MsrRefusal, ResetReason, X86Reg};
use rusty_box::emulator::{
    AtaSlot, DiskGeometry, Emulator, EmulatorConfig, EncodedChs, InstructionCount, Ips,
    MachineBuilder, MemorySize, RunBudget,
};
use rusty_box::iodev::IoPort;
use rusty_box::iodev::acpi::{PmControl, PmEnable};
use rusty_box::iodev::floppy::{FloppyClockInstant, FloppyDrive};
use rusty_box::memory::flat::FlatMemory;
use rusty_box::qemu_state::{
    AcpiOstEvent, DmaController, FdcPhase, FdcResultTimer, FdcState, HpetState, I2cSelection,
    IdeBusError, IdeChannel, IdeFault, IdeRecovery, IdeUnit, IoApicState,
    PcCheckpointInspectionStatus, PcCheckpointSections, PcCpuTopology, PcProcessor, PcResumeInputs,
    PcResumedCheckpoint, PcSpeakerState, PcStateFault, PcStateResult, PicController, PicState,
    PiixIdeState, PitInstant, PitState, PmSubsection, RegisterImageFault, RtcClockInstant,
    VapicMode, inspect_pc_checkpoint, inspect_pc_checkpoint_with_cpu_topology,
    pc_checkpoint_decode_options, qemu64_cpu_model, resume_hosted_pc_checkpoint_for_export,
};
use rusty_box::snapshot::{
    AtaSnapshotFault, IoApicSnapshotFault, PcSnapshotFault, PitSnapshotFault,
};
use rusty_box_bximage::checkpoint::{MediaIdentity, ReadCheckpointState, StateLength, StateOffset};
use rusty_box_bximage::disk::{AttachableDisk, Attachment, DiskAccess, GuestCapacity, GuestOffset};
use rusty_box_bximage::files::checkpoint::{
    CheckpointId, CheckpointSource, CheckpointStore, CheckpointView, RuntimeCheckpointRequest,
};
use rusty_box_bximage::files::{self, FileImage};
use rusty_box_bximage::qcow2::write::{CreateOptions, SnapshotCapture, WritableImage};
use rusty_box_bximage::qcow2::{SnapshotId, SnapshotKey, SnapshotName, ViewSize, VmStateOffset};
use rusty_box_bximage::raw::RawDisk;
use rusty_box_bximage::storage::FileStore;
use rusty_box_core::snap::qemu::ram::{RamBlock, RamPage};
use rusty_box_core::snap::qemu::{
    CheckpointInventory, CheckpointSink, DecodeFault, DeviceSection, DeviceSubsection,
    MigrationSectionVersion, SectionReader, decode_checkpoint,
};
use rusty_box_core::snap::{SnapError, SnapRead, StreamError, StreamOffset, StreamResult};
use rusty_box_devices::api::IrqLine;
use rusty_box_devices::pci::PciDeviceNumber;

const SNAPSHOT: &[u8] = b"checkpoint";
const CPU_VALUE: u64 = 0x0BAD_CAEE;
const REPLACEMENT: u64 = 0xDEAD_BEEF;
const CONFIG_ADDRESS: u32 = 0x8000_0058;
const REPLACEMENT_CONFIG_ADDRESS: u32 = 0x8000_0060;
const NONCE: u32 = 0x5C27_9E91;
const RTC_INITIAL_SECONDS: i64 = 1_704_164_645;
const ATA_FIRST: u16 = 0x129E;
const ATA_SECOND: u16 = 0xB4C7;
const ATA_THIRD: u16 = 0xC75B;
const ATA_REPLACEMENT: u16 = 0x5936;
const ATA_HOB: [u8; 5] = [0xB6, 0xA4, 0xC2, 0x37, 0x6E];
const ATA_NEXT_SECTOR: u16 = 0xA682;
const ATA_RESULT_ADDRESS: u64 = 0x4100;

const ATA_START: &[u8] = &[
    0xFA, // cli
    0xBA, 0xF8, 0x0C, 0x66, 0xB8, 0x20, 0x09, 0x00, 0x80, 0x66, 0xEF, // select IDE BAR4
    0xBA, 0xFC, 0x0C, 0x66, 0xB8, 0x01, 0xC0, 0x00, 0x00, 0x66, 0xEF, // map BAR4 at 0xc000
    0xBA, 0xF8, 0x0C, 0x66, 0xB8, 0x04, 0x09, 0x00, 0x80, 0x66, 0xEF, // select IO command
    0xBA, 0xFC, 0x0C, 0xB8, 0x01, 0x00, 0xEF, // enable PCI I/O decoding
    0xBA, 0x02, 0xC0, 0xB0, 0x60, 0xEE, // set primary drive DMA capability bits
    0xEC, 0xA2, 0x04, 0x41, // capture capability bits at RAM address 0x4104
    0xBA, 0x04, 0xC0, 0x66, 0xB8, 0x00, 0x34, 0x00, 0x00, 0x66, 0xEF, // PRD base 0x3400
    0x66, 0xED, 0x66, 0xA3, 0x08, 0x41, // capture PRD base at 0x4108
    0xBA, 0xF6, 0x01, 0xB0, 0xE0, 0xEE, // primary master, LBA mode
    0x42, 0xB0, 0xEC, 0xEE, // IDENTIFY DEVICE
    0xEC, 0x24, 0x88, 0x3C, 0x08, 0x75, 0xF9, // wait for DRQ with BSY clear
    0xBA, 0xF0, 0x01, 0xBF, 0x00, 0x50, 0xB9, 0x00, 0x01, 0xF3, 0x6D, // drain IDENTIFY data
    0xBA, 0xF1, 0x01, 0xB0, 0xB6, 0xEE, 0x30, 0xC0, 0xEE, // HOB feature 0xb6, low 0
    0x42, 0xB0, 0xA4, 0xEE, 0xB0, 0x02, 0xEE, // HOB count 0xa4, low 2 sectors
    0x42, 0xB0, 0xC2, 0xEE, 0xB0, 0x01, 0xEE, // HOB sector 0xc2, low LBA byte 1
    0x42, 0xB0, 0x37, 0xEE, 0x30, 0xC0, 0xEE, // HOB cylinder low 0x37, low 0
    0x42, 0xB0, 0x6E, 0xEE, 0x30, 0xC0, 0xEE, // HOB cylinder high 0x6e, low 0
    0xBA, 0xF7, 0x01, 0xB0, 0x20, 0xEE, // READ SECTORS
    0xEC, 0x24, 0x88, 0x3C, 0x08, 0x75, 0xF9, // wait for DRQ with BSY clear
    0xBA, 0xF0, 0x01, 0xED, 0xA3, 0x00, 0x41, // consume the first word only
    0xBA, 0xF6, 0x03, 0xEC, 0xA2, 0x05, 0x41, // alternate status at 0x4105
    0xBA, 0xF7, 0x01, 0xEC, // clear INTRQ through the regular status port
];

const ATA_HOB_READBACK: &[u8] = &[
    0xFC, 0xBA, 0xF6, 0x03, 0xB0, 0x80, 0xEE, // set HOB
    0xBA, 0xF1, 0x01, 0xBF, 0x30, 0x41, // read task bytes to ES:0x4130
    0xEC, 0xAA, 0x42, 0xEC, 0xAA, 0x42, 0xEC, 0xAA, 0x42, 0xEC, 0xAA, 0x42, 0xEC, 0xAA, 0xBA, 0xF6,
    0x03, 0x30, 0xC0, 0xEE, // clear HOB
];

const ATA_READ_NEXT: &[u8] = &[
    0xBA, 0xF0, 0x01, 0xEC, 0x26, 0xA2, 0x02, 0x41, // INB consumes a full word
    0xED, 0x26, 0xA3, 0x06, 0x41, // INW reads the following word
];

const RESUME_READBACK_EXTRA: u8 =
    (ATA_HOB_READBACK.len() + ATA_READ_NEXT.len() + PM_READBACK.len() + PIT_READBACK.len() - 8)
        as u8;

const NATIVE_ATA_READ: &[u8] = &[
    0xFA, // cli
    0xBA, 0x02, 0xC0, 0xEC, 0xA2, 0x04, 0x41, // restored bus-master status
    0xBA, 0x04, 0xC0, 0x66, 0xED, 0x66, 0xA3, 0x08, 0x41, // restored PRD base
    0xBA, 0xF6, 0x03, 0xEC, 0xA2, 0x05, 0x41, // restored ATA alternate status
    0xBA, 0xF0, 0x01, 0xEC, 0xA2, 0x02, 0x41, // INB from the saved PIO buffer
    0xED, 0xA3, 0x06, 0x41, // INW from the following word
    0xBF, 0x00, 0x50, 0xB9, 0xFD, 0x00, 0xF3, 0x6D, // drain rest of buffered sector
    0xED, 0xA3, 0x0C, 0x41, // first word from the next on-disk sector
    0xBF, 0x00, 0x52, 0xB9, 0xFF, 0x00, 0xF3, 0x6D, // complete the resumed request
    0xBA, 0xF7, 0x01, 0xEC, 0xA2, 0x0E, 0x41, // final ATA status (clears IRQ)
    0xBA, 0xF2, 0x01, 0xEC, 0xA2, 0x0F, 0x41, // final task-file sector count
    0x42, 0xEC, 0xA2, 0x10, 0x41, // final LBA low byte
];

const IDE_BAR_READBACK: &[u8] = &[
    0xBA, 0xF8, 0x0C, 0x66, 0xB8, 0x04, 0x09, 0x00, 0x80, 0x66, 0xEF, // select PCI command
    0xBA, 0xFC, 0x0C, 0x30, 0xC0, 0xEE, // disable PCI I/O decode
    0xBA, 0x04, 0xC0, 0x66, 0xED, 0x66, 0xA3, 0x40, 0x41, // current BAR is unclaimed
    0xBA, 0xF8, 0x0C, 0x66, 0xB8, 0x20, 0x09, 0x00, 0x80, 0x66, 0xEF, // select BAR4
    0xBA, 0xFC, 0x0C, 0x66, 0xB8, 0x01, 0xC1, 0x00, 0x00, 0x66,
    0xEF, // move BAR4 while disabled
    0xBA, 0x04, 0xC1, 0x66, 0xED, 0x66, 0xA3, 0x44, 0x41, // new BAR still unclaimed
    0xBA, 0xF8, 0x0C, 0x66, 0xB8, 0x04, 0x09, 0x00, 0x80, 0x66, 0xEF, // select PCI command
    0xBA, 0xFC, 0x0C, 0xB0, 0x01, 0xEE, // enable PCI I/O decode
    0xBA, 0x04, 0xC1, 0x66, 0xED, 0x66, 0xA3, 0x48, 0x41, // relocated PRD base
    0xBA, 0x04, 0xC0, 0x66, 0xED, 0x66, 0xA3, 0x4C, 0x41, // old BAR stays unclaimed
    0xF4, 0xEB, 0xFD, // halt
];

const PIIX3_START: &[u8] = &[0xBA, 0xF9, 0x0C, 0xB0, 0x02, 0xEE]; // select reset type without resetting

const FDC_START: &[u8] = &[
    0xBA, 0xF5, 0x03, 0xB0, 0x4A, 0xEE, // READ ID, MFM
    0x30, 0xC0, 0xEE, // drive 0, head 0
    0x4A, 0xEC, 0x24, 0xC0, 0x3C, 0xC0, 0x75, 0xF9, // wait for result
];

fn native_floppy_result(source: &PcCheckpointSections) -> [u8; 10] {
    thread::scope(|scope| {
        thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn_scoped(scope, || {
                const GUEST: &[u8] = &[
                    0xFA, 0xFC, 0xBF, 0x00, 0x41, // cli; cld; mov di, 0x4100
                    0xBA, 0xF4, 0x03, 0xEC, 0xAA, // save MSR before result
                    0x42, 0xB9, 0x07, 0x00, 0xEC, 0xAA, 0xE2, 0xFC, // read seven bytes
                    0x4A, 0xEC, 0xAA, // save MSR after result
                    0xE4, 0x71, 0xAA, // read the saved RTC selection
                    0xF4, 0xEB, 0xFD, // halt
                ];
                let mut firmware = vec![0; 65536];
                firmware[..GUEST.len()].copy_from_slice(GUEST);
                firmware[0xFFF0..0xFFF5].copy_from_slice(&[0xEA, 0, 0, 0, 0xF0]);
                let mut machine = MachineBuilder::new(EmulatorConfig::default())
                    .cpu_model(qemu64_cpu_model)
                    .bios(&firmware)
                    .build()
                    .unwrap();
                machine.service_scheduler_boundary(0).unwrap();
                let i440fx = source.i440fx.as_ref().unwrap();
                let host = source.pci_host.as_ref().unwrap();
                let bus = source.pci_bus.as_ref().unwrap();
                let piix3 = source.piix3.as_ref().unwrap();
                machine
                    .restore_qemu_chipset(i440fx, host, bus, piix3)
                    .unwrap();
                machine.service_scheduler_boundary(0).unwrap();
                let chipset = machine.capture_qemu_chipset().unwrap();
                assert_eq!(&chipset.i440fx, i440fx);
                assert_eq!(&chipset.pci_host, host);
                assert_eq!(&chipset.pci_bus, bus);
                assert_eq!(&chipset.piix3, piix3);

                let now =
                    u64::try_from(source.timers.as_ref().unwrap().virtual_clock_offset).unwrap();
                machine
                    .restore_qemu_rtc(
                        source.rtc.as_ref().unwrap(),
                        RtcClockInstant::from_nanoseconds(now),
                    )
                    .unwrap();
                let [master, slave] = source.pic.each_ref().map(|state| state.as_ref().unwrap());
                machine.restore_qemu_pic(master, slave).unwrap();
                assert_eq!(
                    machine.capture_qemu_pic().unwrap().each_ref(),
                    [master, slave]
                );

                let keyboard = source.ps2_keyboard.as_ref().unwrap();
                let mouse = source.ps2_mouse.as_ref().unwrap();
                let controller = source.pckbd.as_ref().unwrap();
                let port92 = source.port92.as_ref().unwrap();
                machine
                    .restore_qemu_pc_input(keyboard, mouse, controller, port92)
                    .unwrap();
                let input = machine.capture_qemu_pc_input().unwrap();
                assert_eq!(&input.keyboard, keyboard);
                assert_eq!(&input.mouse, mouse);
                assert_eq!(&input.controller, controller);
                assert_eq!(&input.port92, port92);

                let state = source.fdc.as_ref().unwrap();
                machine
                    .restore_qemu_fdc(state, FloppyClockInstant::from_nanoseconds(now))
                    .unwrap();
                assert_eq!(machine.capture_qemu_fdc(), Some(state));
                machine
                    .step(RunBudget::Instructions(InstructionCount::new(2_000)))
                    .unwrap();
                let mut result = [0; 10];
                machine
                    .mem_read(BxPhyAddress::new(0x4100), &mut result)
                    .unwrap();
                assert_eq!(
                    machine.capture_qemu_fdc().unwrap().phase(),
                    FdcPhase::Command
                );

                let pending = FdcState {
                    msr: 0x10,
                    data_pos: 2,
                    data_len: 2,
                    result_timer: FdcResultTimer::from_nanoseconds(now + 1),
                    ..FdcState::default()
                };
                machine
                    .restore_qemu_fdc(&pending, FloppyClockInstant::from_nanoseconds(now))
                    .unwrap();
                machine.service_scheduler_boundary(0).unwrap();
                assert_eq!(
                    machine.capture_qemu_fdc().unwrap().phase(),
                    FdcPhase::Execution
                );
                machine.service_scheduler_boundary(1).unwrap();
                let fired = machine.capture_qemu_fdc().unwrap();
                assert_eq!(fired.phase(), FdcPhase::Result);
                assert_eq!(&fired.fifo[..3], &[0x40, 0x01, 0x00]);
                result
            })
            .unwrap()
            .join()
            .unwrap()
    })
}

#[test]
fn qemu_floppy_dma_bypasses_cpu_a20() {
    #[rustfmt::skip]
    const GUEST: &[u8] = &[
        0xFA, 0xFC, // cli; cld
        0x30, 0xC0, 0xE6, 0x0C, // clear DMA flip-flop
        0xE6, 0x92, // close CPU A20 before DMA
        0xE6, 0x04, 0xB0, 0x44, 0xE6, 0x04, // channel 2 address 0x4400
        0xB0, 0xFF, 0xE6, 0x05, 0xB0, 0x01, 0xE6, 0x05, // 512 bytes
        0xB0, 0x10, 0xE6, 0x81, // channel 2 page 0x10, destination 0x104400
        0xB0, 0x46, 0xE6, 0x0B, // single, I/O to memory, channel 2
        0xB0, 0x02, 0xE6, 0x0A, // unmask channel 2 only
        0xBA, 0xF5, 0x03, // FDC FIFO
        0xB0, 0x46, 0xEE, 0x30, 0xC0, 0xEE, 0xEE, 0xEE, // READ DATA, drive/head/cylinder 0
        0xB0, 0x01, 0xEE, 0xB0, 0x02, 0xEE, 0xB0, 0x01, 0xEE, // sector 1, 512-byte sectors, EOT 1
        0xB0, 0x1B, 0xEE, 0xB0, 0xFF, 0xEE, // GAP, data length
        0x4A, 0xEC, 0x24, 0xC0, 0x3C, 0xC0, 0x75, 0xF9, // wait for result
        0x42, 0xBF, 0x00, 0x46, 0xB9, 0x07, 0x00, 0xEC, 0xAA, 0xE2, 0xFC, // save status bytes
        0xE4, 0x08, 0xAA, // acknowledge DMA terminal count
        0xB0, 0x02, 0xE6, 0x92, // reopen CPU A20
        0xB0, 0x38, 0xE6, 0x70, 0xB0, 0x5A, 0xE6, 0x71, // known RTC latch and data
    ];
    let original = tempfile::tempdir().unwrap();
    let mut firmware = vec![0; 65536];
    let guest = [
        GUEST,
        FDC_START,
        &[0xB0, b'D', 0xE6, 0xE9, 0xF4, 0xEB, 0xFD],
    ]
    .concat();
    firmware[..guest.len()].copy_from_slice(&guest);
    firmware[0xFFF0..0xFFF5].copy_from_slice(&[0xEA, 0, 0, 0, 0xF0]);
    std::fs::write(original.path().join("bios.bin"), &firmware).unwrap();
    let disk = original.path().join("pc.qcow2");
    files::create(
        &disk,
        CreateOptions::new(GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap()),
    )
    .unwrap();
    let floppy_path = original.path().join("diskette.img");
    let mut floppy = vec![0; 1440 * 1024];
    for (index, byte) in floppy[..512].iter_mut().enumerate() {
        *byte = ((index * 17) ^ (index >> 3)) as u8;
    }
    std::fs::write(&floppy_path, &floppy).unwrap();

    let mut qmp = Qmp::launch(
        original.path(),
        "pc.qcow2",
        32,
        &[
            "-drive",
            "if=floppy,unit=0,file=diskette.img,format=raw,readonly=on",
            "-rtc",
            "base=2024-01-02T03:04:05,clock=vm",
        ],
    );
    qmp.command(r#"{"execute":"cont"}"#);
    debug_marker(original.path(), b"D");
    qmp.command(r#"{"execute":"stop"}"#);
    qmp.snapshot(SnapshotOperation::Save);
    qmp.quit();

    let name = SnapshotName::new(SNAPSHOT).unwrap();
    let mut saved =
        files::open_snapshot_reader(&disk, SnapshotKey::Name(name), ViewSize::Saved).unwrap();
    let mut state = vec![0; saved.metadata().vm_state_length().bytes() as usize];
    saved
        .read_vm_state(VmStateOffset::ZERO, &mut state)
        .unwrap();
    let mut probe = Probe::default();
    decode(&state, &mut probe).unwrap();
    let payload = &probe.floppy_dma_page.as_ref().unwrap()[0x400..0x600];
    let results = &probe.marker_page.as_ref().unwrap()[0x600..0x608];
    assert_eq!(payload, &floppy[..512]);
    assert_eq!(results[7] & 0x04, 0x04);
    assert_eq!(
        &probe.marker_page.as_ref().unwrap()[0x400..0x600],
        &[0; 512]
    );
    let fdc = probe.decoded.fdc.as_ref().unwrap();
    assert_eq!(fdc.phase(), FdcPhase::Result);
    assert_eq!(fdc.data_len, 7);
    assert_eq!(fdc.data_pos, 0);
    let mut expected = [0xD0, 0, 0, 0, 0, 0, 0, 0, 0x80, 0x5A];
    expected[1..8].copy_from_slice(&fdc.fifo[..7]);
    assert_eq!(native_floppy_result(&probe.decoded), expected);

    thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let config = EmulatorConfig {
                memory: MemorySize::mib(32),
                ..EmulatorConfig::default()
            };
            let mut machine = MachineBuilder::new(config)
                .cpu_model(qemu64_cpu_model)
                .bios(&firmware)
                .build()
                .unwrap();
            let [primary, secondary] = probe.decoded.dma.map(Option::unwrap);
            machine.restore_qemu_dma(&primary, &secondary).unwrap();
            let raw = RawDisk::open(FileStore::new(File::open(floppy_path).unwrap())).unwrap();
            machine
                .mount_qemu_floppy(
                    FloppyDrive::A,
                    Attachment::own_read_only(AttachableDisk::new(raw)),
                )
                .unwrap();
            machine
                .step(RunBudget::Instructions(InstructionCount::new(50_000)))
                .unwrap();
            let mut actual = [0; 512];
            machine
                .mem_read(BxPhyAddress::new(0x104400), &mut actual)
                .unwrap();
            assert_eq!(&actual[..], &probe.floppy_dma_page.unwrap()[0x400..0x600]);
            machine
                .mem_read(BxPhyAddress::new(0x4400), &mut actual)
                .unwrap();
            assert_eq!(actual, [0; 512]);
            let mut status = [0; 8];
            machine
                .mem_read(BxPhyAddress::new(0x4600), &mut status)
                .unwrap();
            assert_eq!(&status[..], &probe.marker_page.unwrap()[0x600..0x608]);
        })
        .unwrap()
        .join()
        .unwrap();
}

const SCI_PIN: IrqLine = IrqLine(9);
const SCI_VECTOR: usize = 0x51;
const SCI_ROUTE: u32 = 0x0001_8051;
const HPET_COUNTER: u32 = 0x0045_6789;
const HPET_COMPARATOR: u32 = 0x0053_0000;
const PIT_VECTOR: usize = 0x52;

const PIT_START: &[u8] = &[
    0xB0, 0xB0, 0xE6, 0x43, // channel 2, mode 0, low then high
    0xB0, 0x34, 0xE6, 0x42, 0xB0, 0x6B, 0xE6, 0x42, // load 0x6b34
    0xB0, 0x80, 0xE6, 0x43, // latch channel 2 count without reading it
    0xB0, 0x02, 0xE6, 0x61, 0xE4, 0x61, // speaker data on, gate low, advance refresh bit
];

const PIT_READBACK: &[u8] = &[
    0xBF, 0x60, 0x41, // ES:DI = results
    0xE5, 0x42, 0xAA, 0xE4, 0x42, 0xAA, 0xE4, 0x61,
    0xAA, // INW reads channel 2 and its control port
];

const NATIVE_PIT_READ: &[u8] = &[
    0xFA, 0x0F, 0x01, 0x1D, 0x00, 0x41, 0x00, 0x00, // cli; lidt [0x4100]
    0xBC, 0x00, 0x90, 0x00, 0x00, // mov esp, 0x9000
    0xC7, 0x05, 0xF0, 0x00, 0xE0, 0xFE, 0xFF, 0x01, 0x00, 0x00, // LAPIC SVR = 0x1ff
    0xC7, 0x05, 0x50, 0x03, 0xE0, 0xFE, 0x00, 0x00, 0x01, 0x00, // mask LINT0
    0xC7, 0x05, 0x00, 0x00, 0xC0, 0xFE, 0x14, 0x00, 0x00, 0x00, // IOREGSEL = pin 2 low
    0xC7, 0x05, 0x10, 0x00, 0xC0, 0xFE, 0x52, 0x00, 0x00, 0x00, // unmask IRQ0 as vector 0x52
    0xBF, 0x60, 0x41, 0x00, 0x00, // ES:EDI = results
    0x66, 0xE5, 0x42, 0xAA, 0xE4, 0x42, 0xAA, 0xE4, 0x61,
    0xAA, // read saved latch and speaker
    0xFB, // sti
    0x80, 0x3D, 0x00, 0x43, 0x00, 0x00, 0x00, 0x74, 0xF7, // wait for IRQ0 handler
    0xFA, 0xEB, 0xFE, // cli; spin so halted fast-forward cannot move the clock
];

const NATIVE_PIT_LEGACY_INPUTS: &[u8] = &[
    0xBB, 0x00, 0x00, 0xC0, 0xFE, // mov ebx, 0xfec00000
    0xC7, 0x03, 0x14, 0x00, 0x00, 0x00, // select IOAPIC pin 2
    0xC7, 0x43, 0x10, 0x52, 0x80, 0x01, 0x00, // mask IRQ0, level-sensitive
    0xC7, 0x03, 0x20, 0x00, 0x00, 0x00, // select IOAPIC pin 8
    0xC7, 0x43, 0x10, 0x58, 0x80, 0x01, 0x00, // mask IRQ8, level-sensitive
    0xB0, 0x30, 0xE6, 0x43, // PIT channel 0, mode 0, low then high
    0xB0, 0x40, 0xE6, 0x40, 0x30, 0xC0, 0xE6, 0x40, // raise IRQ0 after 64 PIT clocks
    0xB0, 0x0B, 0xE6, 0x70, 0xE4, 0x71, 0x0C, 0x40, 0xE6, 0x71, // RTC periodic IRQs
    0xEB, 0xFE, // spin
];

const NATIVE_PIT_RESET_READ: &[u8] = &[
    0xB0, 0xE8, 0xE6, 0x43, 0xE4, 0x42, 0xA2, 0x60, 0x41, 0x00, 0x00, // channel 2 status
    0xB0, 0x80, 0xE6, 0x43, 0xE4, 0x42, 0xA2, 0x61, 0x41, 0x00, 0x00, // latch counter, low
    0xE4, 0x42, 0xA2, 0x62, 0x41, 0x00, 0x00, // high byte
    0xE4, 0x61, 0xA2, 0x63, 0x41, 0x00, 0x00, // channel 2 gate
    0xEB, 0xFE, // spin
];

// Set up an FS cache that can reach the I/O APIC, then return to real mode.
// Leave IOREGSEL on the SCI route, masked and level-triggered.
const IOAPIC_START: &[u8] = &[
    0xFA, 0x2E, 0x0F, 0x01, 0x16, 0xC0, 0xFF, // cli; lgdt cs:[0xffc0]
    0x0F, 0x20, 0xC0, 0x0C, 0x01, 0x0F, 0x22, 0xC0, // set CR0.PE
    0xEA, 0x14, 0x00, 0x08, 0x00, // enter the 16-bit code descriptor
    0xB8, 0x10, 0x00, 0x8E, 0xE0, // load flat FS
    0x0F, 0x20, 0xC0, 0x24, 0xFE, 0x0F, 0x22, 0xC0, // clear CR0.PE
    0xEA, 0x26, 0x00, 0x00, 0xF0, // return to real-mode CS
    0x66, 0xBB, 0x00, 0x00, 0xC0, 0xFE, // mov ebx, 0xfec00000
    0x64, 0x67, 0x66, 0xC7, 0x03, 0x00, 0x00, 0x00, 0x00, // IOREGSEL = ID
    0x64, 0x67, 0x66, 0xC7, 0x43, 0x10, 0x00, 0x00, 0x00, 0x03, // ID = 3
    0x64, 0x67, 0x66, 0xC7, 0x03, 0x22, 0x00, 0x00, 0x00, // IOREGSEL = pin 9 low
    0x64, 0x67, 0x66, 0xC7, 0x43, 0x10, 0x51, 0x80, 0x01, 0x00, // masked, level, vector 0x51
    0x31, 0xC0, 0x8E, 0xE0, // restore FS
];

const NATIVE_IOAPIC_READ: &[u8] = &[
    0xFA, 0x0F, 0x01, 0x1D, 0x00, 0x41, 0x00, 0x00, // cli; lidt [0x4100]
    0xBC, 0x00, 0x90, 0x00, 0x00, // mov esp, 0x9000
    0xC7, 0x05, 0xF0, 0x00, 0xE0, 0xFE, 0xFF, 0x01, 0x00, 0x00, // LAPIC SVR = 0x1ff
    0xBB, 0x00, 0x00, 0xC0, 0xFE, // mov ebx, 0xfec00000
    0x8B, 0x03, 0xA3, 0x00, 0x42, 0x00, 0x00, // read saved IOREGSEL
    0x8B, 0x43, 0x10, 0xA3, 0x04, 0x42, 0x00, 0x00, // read saved route
    0x25, 0xFF, 0xFF, 0xFE, 0xFF, 0x89, 0x43, 0x10, // unmask saved route
    0xFB, 0xF4, 0xFA, // allow the first interrupt, then mask CPU interrupts
    0x8B, 0x43, 0x10, 0xA3, 0x08, 0x42, 0x00, 0x00, // capture remote IRR
    0xC7, 0x05, 0xB0, 0x00, 0xE0, 0xFE, 0x00, 0x00, 0x00, 0x00, // LAPIC EOI
    0xFB, 0xF4, 0xFA, // allow the still-high SCI to be delivered again
    0x8B, 0x43, 0x10, 0xA3, 0x0C, 0x42, 0x00, 0x00, // capture the renewed remote IRR
    0x0D, 0x00, 0x00, 0x01, 0x00, 0x89, 0x43, 0x10, // mask route
    0xC7, 0x05, 0xB0, 0x00, 0xE0, 0xFE, 0x00, 0x00, 0x00, 0x00, // LAPIC EOI
    0x8B, 0x43, 0x10, 0xA3, 0x10, 0x42, 0x00, 0x00, // capture cleared remote IRR
    0xC7, 0x03, 0x01, 0x00, 0x00, 0x00, // IOREGSEL = VERSION
    0x8B, 0x43, 0x10, 0xA3, 0x14, 0x42, 0x00, 0x00, // capture version
    0xA1, 0xF0, 0x00, 0xD0, 0xFE, 0xA3, 0x18, 0x42, 0, 0, // read restored HPET counter
    0xA1, 0x08, 0x01, 0xD0, 0xFE, 0xA3, 0x1C, 0x42, 0, 0, // read restored comparator
    0xF4, 0xEB, 0xFD, // halt
];

const QEMU_INITIAL_CODE_SIZE: u64 = (IOAPIC_START.len()
    + ATA_START.len()
    + PM_MAP.len()
    + PM_START.len()
    + PIIX3_START.len()
    + PIT_START.len()) as u64;

const PM_MAP: &[u8] = &[
    0xBA, 0xF8, 0x0C, 0x66, 0xB8, 0x40, 0x0B, 0x00, 0x80, 0x66, 0xEF, // select PMBA
    0xBA, 0xFC, 0x0C, 0x66, 0xB8, 0x01, 0xB4, 0x00, 0x00, 0x66, 0xEF, // map PM at 0xb400
    0xBA, 0xF8, 0x0C, 0x66, 0xB8, 0x80, 0x0B, 0x00, 0x80, 0x66, 0xEF, // select PM enable
    0xBA, 0xFC, 0x0C, 0xB0, 0x01, 0xEE, // enable PM ports
    0xBA, 0xF8, 0x0C, 0x66, 0xB8, 0x90, 0x0B, 0x00, 0x80, 0x66, 0xEF, // select SMBBA
    0xBA, 0xFC, 0x0C, 0x66, 0xB8, 0x41, 0xB5, 0x00, 0x00, 0x66, 0xEF, // map SMBus at 0xb540
    0xBA, 0xF8, 0x0C, 0x66, 0xB8, 0xD0, 0x0B, 0x00, 0x80, 0x66, 0xEF, // select SMB enable
    0xBA, 0xFE, 0x0C, 0xB0, 0x09, 0xEE, // enable SMB ports
];

const PM_START: &[u8] = &[
    0xBA, 0x00, 0xB4, 0xB8, 0x01, 0x00, 0xEF, // clear timer status and set next threshold
    0xBA, 0x02, 0xB4, 0xB8, 0x00, 0x05, 0xEF, // enable power button and RTC events
    0xB0, 0xF1, 0xE6, 0xB2, 0xB0, 0x5C, 0xE6, 0xB3, // ACPI enable and APM status
    0xBA, 0xE2, 0xAF, 0xB0, 0x40, 0xEE, 0x42, 0xB0, 0x80, 0xEE, // enable GPE bits
    0xBA, 0x43, 0xB5, 0xB0, 0x37, 0xEE, // SMB command
    0x42, 0xB0, 0xA1, 0xEE, // SMB target address and read direction
    0x42, 0xB0, 0x39, 0xEE, 0x42, 0xB0, 0x45, 0xEE, // SMB data0 and data1
    0x42, 0xB0, 0x87, 0xEE, 0xB0, 0xBA, 0xEE, // write two block bytes
    0xBA, 0x42, 0xB5, 0xB0, 0x48, 0xEE, // defer SMB byte-data read until status is read
];

const PM_READBACK: &[u8] = &[
    0xBA, 0x02, 0xB4, 0xED, 0x26, 0xA3, 0x20, 0x41, // PM enable
    0xBA, 0x04, 0xB4, 0xED, 0x26, 0xA3, 0x22, 0x41, // PM control
    0xE4, 0xB3, 0x26, 0xA2, 0x24, 0x41, // APM status
    0xBA, 0x43, 0xB5, 0xEC, 0x26, 0xA2, 0x25, 0x41, // SMB command
    0xBA, 0x40, 0xB5, 0xEC, 0x26, 0xA2, 0x26, 0x41, // SMB status before deferred command
    0xEC, 0x26, 0xA2, 0x27, 0x41, // SMB status after deferred command
];

fn ata_sector() -> [u8; 512] {
    let mut sector = [0x37; 512];
    sector[..2].copy_from_slice(&ATA_FIRST.to_le_bytes());
    sector[2..4].copy_from_slice(&ATA_SECOND.to_le_bytes());
    sector[4..6].copy_from_slice(&ATA_THIRD.to_le_bytes());
    sector
}

fn ata_next_sector() -> [u8; 512] {
    let mut sector = [0xE2; 512];
    sector[..2].copy_from_slice(&ATA_NEXT_SECTOR.to_le_bytes());
    sector
}

fn ata_disk_fixture(path: &Path, capacity: GuestCapacity) {
    files::create(path, CreateOptions::new(capacity)).unwrap();
    let FileImage::Qcow2(mut disk) = files::open(path, DiskAccess::ReadWrite).unwrap() else {
        panic!("expected a writable QCOW2 fixture");
    };
    disk.write(GuestOffset::from_bytes(512), &ata_sector())
        .unwrap();
    disk.write(GuestOffset::from_bytes(1024), &ata_next_sector())
        .unwrap();
    disk.flush().unwrap();
}

fn native_ata_readback(
    capacity: GuestCapacity,
    ide: &PiixIdeState,
    pic: &PicState,
    bytes: &[u8],
) -> [u8; 17] {
    thread::scope(|scope| {
        thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn_scoped(scope, move || {
                let mut firmware = vec![0; 65536];
                let guest = [ATA_HOB_READBACK, NATIVE_ATA_READ, IDE_BAR_READBACK].concat();
                firmware[..guest.len()].copy_from_slice(&guest);
                firmware[0xFFF0..0xFFF5].copy_from_slice(&[0xEA, 0, 0, 0, 0xF0]);
                let mut disk = vec![0; capacity.bytes() as usize];
                disk[512..1024].copy_from_slice(&ata_sector());
                disk[1024..1536].copy_from_slice(&ata_next_sector());
                let geometry = DiskGeometry::decode(EncodedChs {
                    cylinders: 16,
                    heads: 16,
                    sectors_per_track: 63,
                })
                .unwrap();
                let mut machine = MachineBuilder::new(EmulatorConfig::default())
                    .cpu_model(qemu64_cpu_model)
                    .bios(&firmware)
                    .disk_bytes(AtaSlot::PRIMARY_MASTER, disk, geometry)
                    .build()
                    .unwrap();
                let interrupted = machine.restore_qemu_ide(ide, pic, |at, buffer| {
                    buffer.fill(0xDC);
                    Err(StreamError::Read {
                        at: Some(at),
                        source: (),
                    })
                });
                assert!(matches!(
                    interrupted,
                    Err(SnapError::Stream(StreamError::Read { .. }))
                ));
                machine
                    .restore_qemu_ide(ide, pic, |at, buffer| -> StreamResult<Infallible> {
                        let start = at.bytes() as usize;
                        buffer.copy_from_slice(&bytes[start..start + buffer.len()]);
                        Ok(())
                    })
                    .unwrap();
                let mut native_checkpoint = Vec::new();
                assert!(matches!(
                    machine.save_snapshot(&mut native_checkpoint),
                    Err(SnapError::Rejected(PcSnapshotFault::Ata(
                        AtaSnapshotFault::QemuProfile
                    )))
                ));
                assert!(native_checkpoint.is_empty());
                let outcome = machine
                    .step(RunBudget::Instructions(InstructionCount::new(500_000)))
                    .unwrap();
                assert!(!outcome.is_terminal(), "{outcome:?}");
                let mut results = [0; 17];
                machine
                    .mem_read(BxPhyAddress::new(ATA_RESULT_ADDRESS), &mut results)
                    .unwrap();
                let mut rest = [0; 506];
                machine
                    .mem_read(BxPhyAddress::new(0x5000), &mut rest)
                    .unwrap();
                assert_eq!(rest, [0x37; 506]);
                let mut hob = [0; 5];
                machine
                    .mem_read(BxPhyAddress::new(0x4130), &mut hob)
                    .unwrap();
                assert_eq!(hob, ATA_HOB);
                let windows: [u32; 4] = std::array::from_fn(|i| {
                    machine
                        .mem_read_u32_le(BxPhyAddress::new(0x4140 + i as u64 * 4))
                        .unwrap()
                });
                assert_eq!(windows, [u32::MAX, u32::MAX, 0x3400, u32::MAX]);
                results
            })
            .unwrap()
            .join()
            .unwrap()
    })
}

fn native_ioapic_resume(saved: &IoApicState, hpet: &HpetState) {
    thread::scope(|scope| {
        thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn_scoped(scope, || {
                let mut machine = MachineBuilder::new(EmulatorConfig::default())
                    .cpu_model(qemu64_cpu_model)
                    .build()
                    .unwrap();
                machine
                    .setup_cpu_mode(CpuSetupMode::FlatProtected32)
                    .unwrap();
                machine.restore_qemu_ioapic(saved).unwrap();
                machine.restore_qemu_hpet_quiescent(hpet).unwrap();
                assert_eq!(&machine.capture_qemu_ioapic().unwrap(), saved);
                let mut native_checkpoint = Vec::new();
                assert!(matches!(
                    machine.save_snapshot(&mut native_checkpoint),
                    Err(SnapError::Rejected(PcSnapshotFault::IoApic(
                        IoApicSnapshotFault::QemuProfile
                    )))
                ));
                assert!(native_checkpoint.is_empty());

                prepare_interrupt_probe(&mut machine, SCI_VECTOR, NATIVE_IOAPIC_READ);
                for _ in 0..8 {
                    let outcome = machine
                        .step(RunBudget::Instructions(InstructionCount::new(20_000)))
                        .unwrap();
                    assert!(!outcome.is_terminal(), "{outcome:?}");
                    if machine.mem_read_u32_le(BxPhyAddress::new(0x421C)).unwrap() != 0 {
                        break;
                    }
                }
                let readback: [u32; 8] = std::array::from_fn(|i| {
                    machine
                        .mem_read_u32_le(BxPhyAddress::new(0x4200 + i as u64 * 4))
                        .unwrap()
                });
                assert_eq!(
                    readback,
                    [
                        0x22,
                        SCI_ROUTE,
                        0xC051,
                        0xC051,
                        SCI_ROUTE,
                        0x0017_0020,
                        HPET_COUNTER,
                        HPET_COMPARATOR
                    ]
                );
                assert_eq!(machine.mem_read_u8(BxPhyAddress::new(0x4300)).unwrap(), 2);
                let after = machine.capture_qemu_ioapic().unwrap();
                assert_eq!(after.pending(SCI_PIN), Some(true));
                assert!(!after.route(SCI_PIN).unwrap().remote_irr());
            })
            .unwrap()
            .join()
            .unwrap();
    });
}

fn prepare_interrupt_probe(machine: &mut Emulator, vector: usize, code: &[u8]) {
    let start = BxPhyAddress::new(0x3000);
    let isr = BxPhyAddress::new(0x3600);
    let idt = BxPhyAddress::new(0x5000);
    let selector = (machine.reg_read(X86Reg::Cs) as u16).to_le_bytes();
    let offset = (isr.get() as u32).to_le_bytes();
    let gate = [
        offset[0],
        offset[1],
        selector[0],
        selector[1],
        0,
        0x8E,
        offset[2],
        offset[3],
    ];
    machine.mem_write(idt + (vector * 8) as u64, &gate).unwrap();
    machine
        .mem_write(BxPhyAddress::new(0x4100), &[0xFF, 0x07, 0x00, 0x50, 0, 0])
        .unwrap();
    machine
        .mem_write(isr, &[0xFE, 0x05, 0x00, 0x43, 0, 0, 0xCF])
        .unwrap(); // inc byte [0x4300]; iretd
    machine.mem_write(start, code).unwrap();
    machine.reg_write(X86Reg::Rflags, 2);
    machine.reg_write(X86Reg::Rip, start.get());
}

fn run_timer_probe(machine: &mut Emulator, code: &[u8], instructions: u64) {
    let start = BxPhyAddress::new(0x3000);
    machine.mem_write(start, code).unwrap();
    machine.reg_write(X86Reg::Rip, start.get());
    let outcome = machine
        .step(RunBudget::Instructions(InstructionCount::new(instructions)))
        .unwrap();
    assert!(!outcome.is_terminal(), "{outcome:?}");
}

fn native_pit_resume(
    pit: &PitState,
    speaker: PcSpeakerState,
    source: PitInstant,
    ioapic: &IoApicState,
) {
    thread::scope(|scope| {
        thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn_scoped(scope, || {
                let config = EmulatorConfig {
                    ips: Ips::new(1_000_000),
                    ..EmulatorConfig::default()
                };
                let rate = config.ips.per_second_u64();
                let mut machine = MachineBuilder::new(config)
                    .cpu_model(qemu64_cpu_model)
                    .build()
                    .unwrap();
                machine
                    .setup_cpu_mode(CpuSetupMode::FlatProtected32)
                    .unwrap();
                let deadline = pit.next_irq_transition().unwrap();
                machine.restore_qemu_pit(pit, speaker, source).unwrap();
                let before = machine.ticks();
                let mut native_checkpoint = Vec::new();
                assert!(matches!(
                    machine.save_snapshot(&mut native_checkpoint),
                    Err(SnapError::Rejected(PcSnapshotFault::Pit(
                        PitSnapshotFault::QemuProfile
                    )))
                ));
                assert!(native_checkpoint.is_empty());
                machine.restore_qemu_ioapic(ioapic).unwrap();
                prepare_interrupt_probe(&mut machine, PIT_VECTOR, NATIVE_PIT_READ);
                let delay = deadline.nanoseconds().saturating_sub(source.nanoseconds());
                let earliest = (delay * rate).div_ceil(1_000_000_000);
                let latest = earliest + rate * 60 / 1000;
                let firings = BxPhyAddress::new(0x4300);
                while machine.ticks() - before < latest
                    && machine.mem_read_u8(firings).unwrap() == 0
                {
                    let now = machine.ticks();
                    let outcome = machine
                        .step(RunBudget::Instructions(InstructionCount::new(10_000)))
                        .unwrap();
                    assert!(!outcome.is_terminal(), "{outcome:?}");
                    assert!(machine.ticks() > now, "{outcome:?}");
                }
                assert_eq!(machine.mem_read_u8(firings).unwrap(), 1);
                let elapsed = machine.ticks() - before;
                assert!(
                    (earliest..=latest).contains(&elapsed),
                    "{elapsed} ticks for IRQ0, expected {earliest}..={latest}"
                );
                let results = BxPhyAddress::new(0x4160);
                assert_eq!(
                    machine.mem_read_u16_le(results).unwrap(),
                    pit.channels[2].latched_count().unwrap()
                );
                assert_eq!(machine.mem_read_u8(results + 2).unwrap() & 0x13, 0x02);

                run_timer_probe(&mut machine, NATIVE_PIT_LEGACY_INPUTS, 4_000);
                let before = machine.capture_qemu_ioapic().unwrap();
                assert_eq!(before.pending(IrqLine(2)), Some(true));
                assert_eq!(before.pending(IrqLine(8)), Some(true));
                run_timer_probe(
                    &mut machine,
                    &[
                        0xC7, 0x05, 0x10, 0x00, 0xD0, 0xFE, 0x02, 0x00, 0x00,
                        0x00, // HPET legacy
                        0xEB, 0xFE,
                    ],
                    32,
                );
                let legacy = machine.capture_qemu_ioapic().unwrap();
                assert_eq!(legacy.pending(IrqLine(2)), Some(false));
                assert_eq!(legacy.pending(IrqLine(8)), Some(false));

                machine.reset(ResetReason::Hardware).unwrap();
                machine
                    .setup_cpu_mode(CpuSetupMode::FlatProtected32)
                    .unwrap();
                run_timer_probe(&mut machine, NATIVE_PIT_RESET_READ, 32);
                assert_eq!(machine.mem_read_u8(results).unwrap(), 0xB6);
                assert!(machine.mem_read_u16_le(results + 1).unwrap() > 0xFF00);
                assert_eq!(machine.mem_read_u8(results + 3).unwrap() & 1, 0);
                verify_overdue_pit(&mut machine, pit, speaker, source, ioapic);
            })
            .unwrap()
            .join()
            .unwrap();
    });
}

fn verify_overdue_pit(
    machine: &mut Emulator,
    pit: &PitState,
    speaker: PcSpeakerState,
    source: PitInstant,
    ioapic: &IoApicState,
) {
    let deadline = pit.next_irq_transition().unwrap();
    let late = PitInstant::from_nanoseconds(source.nanoseconds().max(deadline.nanoseconds() + 1));
    machine.restore_qemu_pit(pit, speaker, late).unwrap();
    assert_eq!(
        machine
            .capture_qemu_pit()
            .unwrap()
            .counters
            .next_irq_transition(),
        Some(deadline),
    );
    machine.service_scheduler_boundary(1).unwrap();
    assert_ne!(
        machine
            .capture_qemu_pit()
            .unwrap()
            .counters
            .next_irq_transition(),
        Some(deadline),
    );

    machine.restore_qemu_ioapic(ioapic).unwrap();
    run_timer_probe(
        machine,
        &[
            0xFA, // keep CPU interrupts masked while replaying the PIT
            0xC7, 0x05, 0xF0, 0, 0xE0, 0xFE, 0xFF, 1, 0, 0, // enable LAPIC
            0xC7, 0x05, 0, 0, 0xC0, 0xFE, 0x14, 0, 0, 0, // select IOAPIC pin 2
            0xC7, 0x05, 0x10, 0, 0xC0, 0xFE, 0x52, 0, 0, 0, // route edge IRQ0
            0xEB, 0xFE,
        ],
        32,
    );
    let much_later = PitInstant::from_nanoseconds(late.nanoseconds() + 60_000_000_000);
    machine.restore_qemu_pit(pit, speaker, much_later).unwrap();
    machine.service_scheduler_boundary(1).unwrap();
    let pending = machine
        .capture_qemu_pit()
        .unwrap()
        .counters
        .next_irq_transition()
        .unwrap();
    assert!(pending > deadline && pending < much_later);
    machine.service_scheduler_boundary(256).unwrap();
    assert_eq!(
        machine.capture_qemu_ioapic().unwrap().pending(IrqLine(2)),
        Some(false),
    );
    run_timer_probe(
        machine,
        &[
            0xA1, 0x20, 0x02, 0xE0, 0xFE, // read LAPIC IRR for vector 0x52
            0xA3, 0x00, 0x44, 0, 0, 0xEB, 0xFE,
        ],
        32,
    );
    assert_ne!(
        machine.mem_read_u32_le(BxPhyAddress::new(0x4400)).unwrap() & (1 << (PIT_VECTOR % 32)),
        0,
    );
}

fn bios() -> Vec<u8> {
    // Load nondefault registers, x87 and chipset state. Print K, then wait
    // for a changed EBX and check the I/O registers before reporting resume.
    #[rustfmt::skip]
    const CODE: &[u8] = &[
        0xFA, // cli
        0x30, 0xC0, 0xE6, 0x0C, // xor al, al; clear primary DMA flip-flop
        0xB0, 0x34, 0xE6, 0x04, 0xB0, 0x12, 0xE6, 0x04, // channel 2 address 0x1234
        0xB0, 0x35, 0xE6, 0x05, 0xB0, 0x00, 0xE6, 0x05, // channel 2 count 0x0035
        0xB0, 0x56, 0xE6, 0x0B, // channel 2 mode
        0xB0, 0x78, 0xE6, 0x81, // channel 2 page 0x78
        0xB0, 0xAF, 0xE6, 0x0F, // primary DMA mask 0xaf
        0xE4, 0x04, // in al, 0x04 (leave primary flip-flop high)
        0x30, 0xC0, 0xE6, 0xD8, // xor al, al; clear secondary DMA flip-flop
        0xB0, 0x45, 0xE6, 0xC4, 0xB0, 0x23, 0xE6, 0xC4, // channel 5 word address 0x2345
        0xB0, 0x43, 0xE6, 0xC6, 0xB0, 0x00, 0xE6, 0xC6, // channel 5 count 0x0043
        0xB0, 0x49, 0xE6, 0xD6, // channel 5 mode
        0xB0, 0x34, 0xE6, 0x8B, // channel 5 page 0x34
        0xB0, 0x5F, 0xE6, 0xDE, // secondary DMA mask 0x5f
        0xBA, 0xF8, 0x0C, // mov dx, 0xcf8
        0x66, 0xB8, 0x58, 0x00, 0x00, 0x80, // mov eax, 0x80000058
        0x66, 0xEF, // out dx, eax (PCI configuration address)
        0xBA, 0x10, 0x05, // mov dx, 0x510
        0x31, 0xC0, 0xEF, // xor ax, ax; out dx, ax (fw_cfg signature)
        0x42, 0xEC, // inc dx; in al, dx (consume Q)
        0x66, 0xB8, 0x44, 0x33, 0x22, 0x11, // mov eax, 0x11223344
        0x66, 0xB9, 0x88, 0x77, 0x66, 0x55, // mov ecx, 0x55667788
        0x66, 0xBB, 0xEE, 0xCA, 0xAD, 0x0B, // mov ebx, 0x0badcaee
        0xB0, 0x00, 0xE6, 0x92, // clear A20 via port 0x92
        0xB8, 0x92, 0x00, 0x8E, 0xD8, // mov ds, 0x92
        0xDB, 0xE3, 0xD9, 0xE8, // fninit; fld1
        0x26, 0x66, 0xC7, 0x06, 0x00, 0x40, 0x91, 0x9E, 0x27, 0x5C, // mov es:[0x4000], nonce
        0xB0, 0x38, 0xE6, 0x70, 0xB0, 0x5A, 0xE6, 0x71, // CMOS register 0x38 = 0x5a
        0xBA, 0xF8, 0x00, // mov dx, 0xf8
        0xB0, b'K', 0xE6, 0xE9, // write marker
        0x66, 0x81, 0xFB, 0xEF, 0xBE, 0xAD, 0xDE, // cmp ebx, 0xdeadbeef
        0x75, 0xF7, // jne cmp
        0x26, 0xDF, 0x1E, 0x04, 0x40, // fistp word es:[0x4004]
        0x26, 0x66, 0x8B, 0x36, 0x00, 0x40, // mov esi, es:[0x4000]
        0x26, 0x66, 0x89, 0x36, 0x08, 0x40, // mov es:[0x4008], esi
        0xBA, 0xF8, 0x0C, // mov dx, 0xcf8
        0x66, 0xED, // in eax, dx
        0x66, 0x3D, 0x60, 0x00, 0x00, 0x80, // cmp eax, 0x80000060
        0x75, 0xD9, // jne cmp ebx
        0xBA, 0x11, 0x05, // mov dx, 0x511
        0xEC, 0x3C, b'M', // in al, dx; cmp al, 'M'
        0x75, 0x1E + RESUME_READBACK_EXTRA, // jne halt
        0xE4, 0x0F, 0x3C, 0xBF, // in al, 0x0f; cmp al, 0xbf
        0x75, 0x18 + RESUME_READBACK_EXTRA, // jne halt
        0xE4, 0xDE, 0x3C, 0x6F, // in al, 0xde; cmp al, 0x6f
        0x75, 0x12 + RESUME_READBACK_EXTRA, // jne halt
        0xE4, 0x71, 0x3C, 0xA5, // in al, 0x71; cmp al, 0xa5
        0x75, 0x0C + RESUME_READBACK_EXTRA, // jne halt
    ];
    let mut guest = Vec::new();
    guest.extend_from_slice(IOAPIC_START);
    guest.extend_from_slice(ATA_START);
    guest.extend_from_slice(PM_MAP);
    guest.extend_from_slice(PM_START);
    guest.extend_from_slice(PIIX3_START);
    guest.extend_from_slice(PIT_START);
    guest.extend_from_slice(CODE);
    guest.extend_from_slice(ATA_HOB_READBACK);
    guest.extend_from_slice(ATA_READ_NEXT);
    guest.extend_from_slice(PM_READBACK);
    guest.extend_from_slice(PIT_READBACK);
    guest.extend_from_slice(&[0xB0, b'R', 0xE6, 0xE9, 0xF4, 0xEB, 0xFD]);
    pc_test_bios(&guest)
}

fn pc_test_bios(guest: &[u8]) -> Vec<u8> {
    let mut bios = vec![0; 65536];
    bios[..guest.len()].copy_from_slice(guest);
    bios[0xFFC0..0xFFC6].copy_from_slice(&[0x17, 0, 0xD0, 0xFF, 0x0F, 0]);
    bios[0xFFD8..0xFFE0].copy_from_slice(&[0xFF, 0xFF, 0, 0, 0x0F, 0x9A, 0, 0]);
    bios[0xFFE0..0xFFE8].copy_from_slice(&[0xFF, 0xFF, 0, 0, 0, 0x92, 0xCF, 0]);
    bios[0xFFF0..0xFFF5].copy_from_slice(&[0xEA, 0, 0, 0, 0xF0]);
    bios
}

fn launch_processor_qemu(directory: &Path) -> Qmp {
    Qmp::launch(
        directory,
        "pc.qcow2",
        64,
        &["-rtc", "base=2024-01-02T03:04:05,clock=vm"],
    )
}

#[test]
fn qemu64_cpuid_matches_guest_execution() {
    compare_qemu64_cpuid(
        Default::default(),
        &["-rtc", "base=2024-01-02T03:04:05,clock=vm"],
    );
}

#[test]
fn qemu64_two_core_cpuid_matches_guest_execution() {
    compare_qemu64_cpuid(
        rusty_box::params::BxParams::default()
            .with_topology(1, 2, 1)
            .unwrap(),
        TWO_CORE_OPTIONS,
    );
}

#[test]
fn qemu64_two_thread_cpuid_matches_guest_execution() {
    compare_qemu64_cpuid(
        rusty_box::params::BxParams::default()
            .with_topology(1, 1, 2)
            .unwrap(),
        TWO_THREAD_OPTIONS,
    );
}

#[test]
fn qemu64_four_core_cpuid_matches_guest_execution() {
    compare_qemu64_cpuid(
        rusty_box::params::BxParams::default()
            .with_topology(1, 4, 1)
            .unwrap(),
        FOUR_CORE_OPTIONS,
    );
}

#[test]
fn qemu64_dual_threaded_cores_cpuid_matches_guest_execution() {
    compare_qemu64_cpuid(
        rusty_box::params::BxParams::default()
            .with_topology(1, 2, 2)
            .unwrap(),
        DUAL_THREADED_CORE_OPTIONS,
    );
}

fn compare_qemu64_cpuid(cpu_params: rusty_box::params::BxParams, qemu_options: &[&str]) {
    const RESULTS: u16 = 0x4000;
    let queries: Vec<_> = (0_u32..=0xE)
        .chain(0x4000_0000..=0x4000_0002)
        .chain(0x8000_0000..=0x8000_000B)
        .chain([0xC000_0000, u32::MAX])
        .flat_map(|leaf| (0_u32..=4).map(move |subleaf| (leaf, subleaf)))
        .chain([(0xB, 0x100), (1, 0)])
        .collect();
    let mut guest = Vec::new();
    for (i, &(leaf, subleaf)) in queries.iter().enumerate() {
        if i + 1 == queries.len() {
            guest.extend_from_slice(&[
                0x66, 0xB9, 0x1B, 0, 0, 0, // mov ecx, IA32_APIC_BASE
                0x0F, 0x32, // rdmsr
                0x66, 0x25, 0xFF, 0xF7, 0xFF, 0xFF, // and eax, ~(1 << 11)
                0x0F, 0x30, // wrmsr
            ]);
        }
        guest.extend_from_slice(&[0x66, 0xB8]); // mov eax, leaf
        guest.extend_from_slice(&leaf.to_le_bytes());
        guest.extend_from_slice(&[0x66, 0xB9]); // mov ecx, subleaf
        guest.extend_from_slice(&subleaf.to_le_bytes());
        guest.extend_from_slice(&[0x0F, 0xA2]); // cpuid
        for (word, register) in [0_u8, 3, 1, 2].into_iter().enumerate() {
            guest.extend_from_slice(&[0x66, 0x89, 0x06 | (register << 3)]);
            guest.extend_from_slice(&(RESULTS + (16 * i + 4 * word) as u16).to_le_bytes());
        }
    }
    guest.extend_from_slice(&[0xB0, b'P', 0xE6, 0xE9, 0xF4, 0xEB, 0xFD]);

    let original = tempfile::tempdir().unwrap();
    let mut firmware = vec![0; 65536];
    firmware[..guest.len()].copy_from_slice(&guest);
    firmware[0xFFF0..0xFFF5].copy_from_slice(&[0xEA, 0, 0, 0, 0xF0]);
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    files::create(
        &original.path().join("pc.qcow2"),
        CreateOptions::new(capacity),
    )
    .unwrap();
    std::fs::write(original.path().join("bios.bin"), &firmware).unwrap();
    let mut qmp = Qmp::launch(original.path(), "pc.qcow2", 64, qemu_options);
    qmp.command(r#"{"execute":"cont"}"#);
    debug_marker(original.path(), b"P");
    qmp.command(r#"{"execute":"stop"}"#);
    let output_size = queries.len() * 16;
    qmp.command(&format!(
        r#"{{"execute":"pmemsave","arguments":{{"val":{RESULTS},"size":{output_size},"filename":"cpuid.bin"}}}}"#
    ));
    qmp.quit();
    let expected = std::fs::read(original.path().join("cpuid.bin")).unwrap();
    assert_eq!(expected.len(), output_size);
    assert_eq!(&expected[..4], &13_u32.to_le_bytes());
    let disabled_edx = u32::from_le_bytes(expected[output_size - 4..].try_into().unwrap());
    assert_eq!(disabled_edx & (1 << 9), 0);

    let actual: Vec<u8> = thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let config = EmulatorConfig {
                memory: MemorySize::mib(64),
                cpu_params,
                ..EmulatorConfig::default()
            };
            let mut machine = MachineBuilder::new(config)
                .cpu_model(qemu64_cpu_model)
                .bios(&firmware)
                .build()
                .unwrap();
            let outcome = machine
                .step(RunBudget::Instructions(InstructionCount::new(5_000)))
                .unwrap();
            assert!(!outcome.is_terminal(), "{outcome:?}");
            (0..output_size)
                .step_by(4)
                .flat_map(|offset| {
                    machine
                        .read_phys_dword(BxPhyAddress::new(u64::from(RESULTS) + offset as u64))
                        .unwrap()
                        .to_le_bytes()
                })
                .collect()
        })
        .unwrap()
        .join()
        .unwrap();
    for (i, &(leaf, subleaf)) in queries.iter().enumerate() {
        let record = 16 * i..16 * (i + 1);
        assert_eq!(
            &actual[record.clone()],
            &expected[record],
            "CPUID {leaf:#010x}:{subleaf}"
        );
    }
}

#[derive(Default)]
struct Probe {
    decoded: PcCheckpointSections,
    sections: Vec<DeviceSection>,
    bodies: Vec<Range<usize>>,
    marker_page: Option<Vec<u8>>,
    floppy_dma_page: Option<Vec<u8>>,
}

impl CheckpointSink for Probe {
    type Fault = PcStateFault;

    fn ram_block(&mut self, block: RamBlock) -> Result<(), Self::Fault> {
        self.decoded.ram_block(block)
    }

    fn ram_page(&mut self, page: RamPage<'_>) -> Result<(), Self::Fault> {
        if page.name().as_bytes() == b"pc.ram" && page.offset().bytes() == 0x4000 {
            self.marker_page = Some(page.data().to_vec());
        }
        if page.name().as_bytes() == b"pc.ram" && page.offset().bytes() == 0x104000 {
            self.floppy_dma_page = Some(page.data().to_vec());
        }
        self.decoded.ram_page(page)
    }

    fn complete_section<R: SnapRead>(
        &mut self,
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> PcStateResult<(), R::Error> {
        let begin = source.position().unwrap().bytes() as usize;
        self.decoded.complete_section(section, source)?;
        self.sections.push(*section);
        self.bodies
            .push(begin..source.position().unwrap().bytes() as usize);
        Ok(())
    }

    fn finish(&mut self, inventory: &CheckpointInventory<'_>) -> Result<(), Self::Fault> {
        self.decoded.finish(inventory)
    }
}

fn decode(bytes: &[u8], probe: &mut Probe) -> Result<(), DecodeFault<PcStateFault>> {
    let mut sections = [None; 64];
    let result = decode_checkpoint(
        bytes,
        pc_checkpoint_decode_options(),
        &mut [0; 4096],
        &mut sections,
        probe,
    );
    match result {
        Ok(_) => Ok(()),
        Err(SnapError::Rejected(fault)) => Err(fault),
        Err(error) => panic!("unexpected stream error: {error:?}"),
    }
}

fn read_pio(source: &[u8], at: StreamOffset, out: &mut [u8]) -> StreamResult<Infallible> {
    let start = at.bytes() as usize;
    out.copy_from_slice(&source[start..start + out.len()]);
    Ok(())
}

fn decode_fault(bytes: &[u8], probe: &mut Probe) -> DecodeFault<PcStateFault> {
    decode(bytes, probe).unwrap_err()
}

struct SavedBytes<'a>(&'a [u8]);

impl ReadCheckpointState for SavedBytes<'_> {
    type Error = Infallible;

    fn state_length(&self) -> StateLength {
        StateLength::from_bytes(self.0.len() as u64)
    }

    fn read_checkpoint_state(
        &mut self,
        offset: StateOffset,
        out: &mut [u8],
    ) -> Result<(), Self::Error> {
        let start = offset.bytes() as usize;
        out.copy_from_slice(&self.0[start..start + out.len()]);
        Ok(())
    }
}

#[test]
fn resumes_a_qemu_pc_snapshot_on_the_native_machine() {
    use rusty_box::cpu::CodeBreakpoint;
    use rusty_box::emulator::StopReason;
    use rusty_box::qemu_state::{
        PcResumeInputs, resume_hosted_pc_checkpoint, resume_hosted_pc_checkpoint_for_export,
    };
    use rusty_box_bximage::checkpoint::{DiskSlot, MediaIdentity};
    use rusty_box_bximage::disk::ReadDisk;
    use rusty_box_bximage::files::checkpoint::{
        CheckpointId, CheckpointSource, CheckpointStore, CheckpointView, RuntimeCheckpointRequest,
    };

    const START_HPET: &[u8] = &[
        0x66, 0xBB, 0, 0, 0xD0, 0xFE, // HPET MMIO base
        0x64, 0x67, 0x66, 0xC7, 0x83, 0, 1, 0, 0, 0x48, 1, 0, 0, // periodic 32-bit timer
        0x64, 0x67, 0x66, 0xC7, 0x83, 8, 1, 0, 0, 0, 0xC2, 0xEB,
        0x0B, // two-second comparator
        0x64, 0x67, 0x66, 0xC7, 0x43, 0x10, 1, 0, 0, 0, // enable HPET
    ];
    const WRITE_SECTOR: &[u8] = &[
        0xFC, // forward string I/O
        0xBA, 0xF6, 1, 0xB0, 0xE0, 0xEE, // master and LBA mode
        0xBA, 0xF2, 1, 0xB0, 1, 0xEE, // sector count
        0x42, 0x31, 0xC0, 0xEE, 0x42, 0xEE, 0x42, 0xEE, // LBA 0
        0xBA, 0xF7, 1, 0xB0, 0x30, 0xEE, // write sectors
        0xEC, 0xA8, 0x80, 0x75, 0xFB, 0xA8, 8, 0x74, 0xF7, // wait for DRQ
        0xBA, 0xF0, 1, 0xBE, 0, 0x60, 0xB9, 0, 1, 0x26, 0xF3, 0x6F, // ES-to-ATA
        0xBA, 0xF7, 1, 0xEC, 0xA8, 0x80, 0x75, 0xFB, // wait for completion
    ];
    const QEMU_RESUME: &[u8] = &[
        0xBA, 0x47, 0xB5, 0xEC, 0xA2, 0x48, 0x41, // byte latched by RustyBox
        0xBA, 0x42, 0xB5, 0xB0, 0x38, 0xEE, // mark next I2C byte as last
        0xBA, 0x40, 0xB5, 0xB0, 0x80, 0xEE, 0xEC, 0xA2, 0x4A,
        0x41, // advance and record status
        0xBA, 0x47, 0xB5, 0xEC, 0xA2, 0x49, 0x41, // last byte from the selected EEPROM
        0xB0, b'V', 0xE6, 0xE9, 0xF4, 0xEB, 0xFD,
    ];
    const BEFORE: &[u8] = &[
        0xBA, 0xFF, 0x03, 0xB0, 0xA7, 0xEE, // write COM1 scratch register
        0xBA, 0x10, 0x05, 0x31, 0xC0, 0xEF, 0x42, 0xEC, // consume Q from fw_cfg
        0xB0, 0x38, 0xE6, 0x70, 0xB0, 0x5A, 0xE6, 0x71, // select and set CMOS byte
        0x66, 0xC7, 0x06, 0x00, 0x40, 0x91, 0x9E, 0x27, 0x5C, // save the nonce to RAM
        0x66, 0xBB, 0xEE, 0xCA, 0xAD, 0x0B, // mov ebx, 0x0badcaee
        0xB0, b'K', 0xE6, 0xE9, // notify the host
        0x66, 0x81, 0xFB, 0xEF, 0xBE, 0xAD, 0xDE, 0x75, 0xF7, // wait for host to change EBX
    ];
    const AFTER: &[u8] = &[
        0x66, 0xB9, 0x7A, 1, 0, 0, 0x66, 0xB8, 7, 0, 0, 0, 0x66, 0x31, 0xD2, 0x0F,
        0x30, // write MCG_STATUS
        0x66, 0xA1, 0x00, 0x40, 0x66, 0xA3, 0x08, 0x40, // copy the retained nonce
        0xBA, 0x11, 0x05, 0xEC, 0xA2, 0x10, 0x40, // next fw_cfg byte
        0xE4, 0x71, 0xA2, 0x11, 0x40, // CMOS data at the restored selector
        0xB0, 0x6B, 0xE6, 0x71, // change this byte for export
        0xBA, 0xFF, 0x03, 0xEC, 0xA2, 0x12, 0x40, // read back the UART scratch register
        0xB0, 0xD7, 0xEE, // update the UART scratch register for export
        0x66, 0xBB, 0, 0, 0xD0, 0xFE, // HPET MMIO base
        0x64, 0x67, 0x66, 0x8B, 0x83, 0xF0, 0, 0, 0, 0x66, 0xA3, 0x14, 0x40, // save counter
    ];
    let temp = tempfile::tempdir().unwrap();
    let original_disk = temp.path().join("pc.qcow2");
    let managed = temp.path().join("checkpoints");
    std::fs::create_dir(&managed).unwrap();
    let program = [
        &IOAPIC_START[..IOAPIC_START.len() - 4], // retain the flat FS cache for MMIO
        START_HPET,
        ATA_START,
        PM_MAP,
        &[
            0xBA, 0x43, 0xB5, 0xB0, 0x37, 0xEE, 0x42, 0xB0, 0xA0,
            0xEE, // EEPROM 0, offset 0x37
            0x42, 0xB0, 0x95, 0xEE, 0x42, 0xB0, 0xA6,
            0xEE, // word to EEPROM offsets 0x37 and 0x38
            0xBA, 0x42, 0xB5, 0xB0, 0x4D, 0xEE, // write the word
            0xBA, 0x40, 0xB5, 0xB0, 2, 0xEE, // acknowledge completion
        ],
        PM_START,
        &[
            0xBA, 0x40, 0xB5, 0xEC, 0xB0, 2,
            0xEE, // finish the deferred read and clear completion
            0xBA, 0x4D, 0xB5, 0x30, 0xC0, 0xEE, // use the byte-by-byte block interface
            0xBA, 0x46, 0xB5, 0xB0, 0x37, 0xEE, // start offset of the I2C block
            0xBA, 0x42, 0xB5, 0xB0, 0x59, 0xEE, // start streaming from EEPROM 0
            0xBA, 0x44, 0xB5, 0xB0, 0xA2,
            0xEE, // redirect the register while EEPROM 0 is selected
        ],
        &[0xBA, 0x02, 0xB4, 0xB8, 1, 5, 0xEF], // arm the PM overflow interrupt
        PIT_START,
        BEFORE,
        AFTER,
        ATA_HOB_READBACK,
        ATA_READ_NEXT,
        PM_READBACK,
        PIT_READBACK,
        &[
            0xBA, 0x47, 0xB5, 0xEC, 0xA2, 0x40, 0x41, // first byte latched by QEMU
            0xBA, 0x40, 0xB5, 0xB0, 0x80, 0xEE, // acknowledge the first byte
            0xBA, 0x47, 0xB5, 0xEC, 0xA2, 0x41, 0x41, // second byte from EEPROM 0
            0xBA, 0x42, 0xB5, 0xB0, 0x38, 0xEE, // mark the next I2C byte as last
            0xBA, 0x40, 0xB5, 0xB0, 0x80, 0xEE, 0xEC, 0xA2, 0x43,
            0x41, // advance and record status
            0xBA, 0x47, 0xB5, 0xEC, 0xA2, 0x42, 0x41, // last byte from EEPROM 0
            0xBA, 0x40, 0xB5, 0xB0, 2, 0xEE, // clear SMBus completion
            0xBA, 0x43, 0xB5, 0xB0, 0x62, 0xEE, // second EEPROM offset
            0x42, 0xB0, 0xA2, 0xEE, // select the previously untouched EEPROM
            0x42, 0xB0, 0x95, 0xEE, 0x42, 0xB0, 0x77,
            0xEE, // word to EEPROM offsets 0x62 and 0x63
            0xBA, 0x42, 0xB5, 0xB0, 0x4D, 0xEE, // write the word
            0xBA, 0x40, 0xB5, 0xB0, 2, 0xEE, // acknowledge completion
            0xBA, 0x46, 0xB5, 0xB0, 0x62, 0xEE, // start offset of the new I2C block
            0xBA, 0x42, 0xB5, 0xB0, 0x59, 0xEE, // start streaming from EEPROM 1
            0xBA, 0x44, 0xB5, 0xB0, 0xA0,
            0xEE, // redirect the register while EEPROM 1 is selected
        ],
        &[0xBA, 0xF0, 1, 0xBF, 0, 0x50, 0xB9, 0xFD, 1, 0xF3, 0x6D], // finish both ATA sectors
        WRITE_SECTOR,
        QEMU_RESUME,
    ]
    .concat();
    let continuation = (program.len() - QEMU_RESUME.len()) as u64;
    let mut firmware = vec![0; 2 * 65536];
    firmware.extend_from_slice(&pc_test_bios(&program));
    std::fs::write(temp.path().join("bios.bin"), &firmware).unwrap();
    ata_disk_fixture(
        &original_disk,
        GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap(),
    );
    let mut qmp = Qmp::launch(
        temp.path(),
        "pc.qcow2",
        64,
        &[
            "-rtc",
            "base=2024-01-02T03:04:05,clock=vm",
            "-serial",
            "null",
        ],
    );
    qmp.command(r#"{"execute":"cont"}"#);
    debug_marker(temp.path(), b"K");
    qmp.powerdown();
    qmp.command(r#"{"execute":"stop"}"#);
    qmp.snapshot(SnapshotOperation::Save);
    qmp.quit();

    thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let name = SnapshotName::new(SNAPSHOT).unwrap();
            let key = SnapshotKey::Name(name);
            let mut saved =
                files::open_snapshot_reader(&original_disk, key, ViewSize::Saved).unwrap();
            let entry = saved.metadata();
            let mut original_state = vec![0; entry.vm_state_length().bytes() as usize];
            saved
                .read_vm_state(VmStateOffset::ZERO, &mut original_state)
                .unwrap();
            let mut probe = Probe::default();
            decode(&original_state, &mut probe).unwrap();
            assert!(matches!(probe.decoded.i2c.unwrap().selection(), I2cSelection::Device(address) if address.get() == 0x50));
            assert!(probe.decoded.pm.as_ref().unwrap().smbus.reading_i2c_block());
            assert!(probe.decoded.smbus_eeprom[1].is_none());
            let source_clock = probe.decoded.timers.unwrap();
            let expiry = probe.decoded.pm.as_ref().unwrap().timer.deadline().unwrap();
            assert!(expiry.nanoseconds() > source_clock.virtual_clock_offset as u64);
            drop(saved);
            let mut scratch = [0; 64 * 1024];
            let store = CheckpointStore::open(&managed).unwrap();
            let slot = DiskSlot::new(0);
            let inputs = [CheckpointSource {
                slot,
                medium: MediaIdentity::from_bytes([9; 32]),
                path: &original_disk,
                view: CheckpointView::Snapshot(key),
                access: DiskAccess::ReadWrite,
            }];
            let capture = SnapshotCapture::new(
                SnapshotId::new(b"1").unwrap(),
                name,
                entry.created(),
                entry.vm_clock(),
            );
            let imported = store
                .import_snapshot(CheckpointId::new(1), &inputs, slot, capture, &mut scratch)
                .unwrap();
            let mut checkpoint = imported.open(&store, &mut scratch).unwrap();
            let geometry = DiskGeometry::decode(EncodedChs {
                cylinders: 16,
                heads: 16,
                sectors_per_track: 63,
            })
            .unwrap();

            let mut wrong_bios = firmware.clone();
            wrong_bios[0xF000] = 0xC3;
            let Err(rejected) = resume_hosted_pc_checkpoint(
                &mut checkpoint,
                &temp.path().join("missing-fork-directory"),
                PcResumeInputs::new(&wrong_bios, MemorySize::mib(64), geometry),
                &mut scratch,
            ) else {
                panic!("the mismatched BIOS was accepted");
            };
            assert!(
                matches!(
                    rejected,
                    rusty_box::qemu_state::HostedPcResumeFault::Machine(
                        rusty_box::qemu_state::PcResumeFault::Stream(SnapError::Rejected(
                            DecodeFault::Destination(
                                rusty_box::qemu_state::PcLoadFault::BiosMismatch { .. }
                            )
                        ))
                    )
                ),
                "{rejected:?}"
            );

            let mut native = resume_hosted_pc_checkpoint_for_export(
                &mut checkpoint,
                temp.path(),
                PcResumeInputs::new(&firmware, MemorySize::mib(64), geometry),
                &mut scratch,
            )
            .unwrap();
            let machine = native.machine_mut();
            assert_eq!(machine.capture_qemu_pm().unwrap().controller.timer.deadline(), Some(expiry));
            assert_eq!(machine.reg_read(X86Reg::Rbx), CPU_VALUE);
            assert_eq!(machine.cpu().read_msr_for_api(0x179).unwrap(), 0x0100_010A);
            assert_eq!(machine.cpu().read_msr_for_api(0x400).unwrap(), u64::MAX);
            assert_eq!(
                machine.mem_read_u32_le(BxPhyAddress::new(0x4000)).unwrap(),
                NONCE
            );
            machine.reg_write(X86Reg::Rbx, REPLACEMENT);
            machine.mem_write(BxPhyAddress::new(0x6000), &[0xA7; 512]).unwrap();
            machine.set_code_breakpoints(&[CodeBreakpoint::Linear(0xF0000 + continuation)]).unwrap();
            let result = machine
                .step(RunBudget::Instructions(InstructionCount::new(150_000)))
                .unwrap();
            assert!(matches!(result.stop, StopReason::Breakpoint(_)), "{result:?}");
            machine.set_code_breakpoints(&[]).unwrap();
            assert_eq!(
                machine.mem_read_u32_le(BxPhyAddress::new(0x4008)).unwrap(),
                NONCE
            );
            assert_eq!(
                machine.mem_read_u16_le(BxPhyAddress::new(0x4010)).unwrap(),
                u16::from_le_bytes([b'E', 0x5A])
            );
            assert_eq!(
                machine.mem_read_u8(BxPhyAddress::new(0x4012)).unwrap(),
                0xA7
            );
            assert_ne!(
                machine.mem_read_u32_le(BxPhyAddress::new(0x4014)).unwrap(),
                0
            );
            let mut ata = [0; 8];
            machine
                .mem_read(BxPhyAddress::new(ATA_RESULT_ADDRESS), &mut ata)
                .unwrap();
            assert_eq!(&ata[..2], &ATA_FIRST.to_le_bytes());
            assert_eq!(ata[2], ATA_SECOND as u8);
            assert_eq!(&ata[6..8], &ATA_THIRD.to_le_bytes());
            let mut hob = [0; 5];
            machine
                .mem_read(BxPhyAddress::new(0x4130), &mut hob)
                .unwrap();
            assert_eq!(hob, ATA_HOB);
            let mut pm = [0; 8];
            machine
                .mem_read(BxPhyAddress::new(0x4120), &mut pm)
                .unwrap();
            assert_eq!(pm, [1, 5, 1, 0, 0x5C, 0x37, 0x81, 0x81]);
            let mut first_stream = [0; 4];
            machine.mem_read(BxPhyAddress::new(0x4140), &mut first_stream).unwrap();
            assert_eq!(first_stream, [0x95, 0xA6, 0, 2]);
            let pm = machine.capture_qemu_pm().unwrap();
            assert!(matches!(pm.bus.selection(), I2cSelection::Device(address) if address.get() == 0x51));
            assert!(pm.controller.smbus.reading_i2c_block());
            assert_eq!(pm.controller.smbus.block_data, 0x95);
            assert_eq!(pm.eeprom[0].as_ref().unwrap().offset(), 0x3A);
            assert_eq!(pm.eeprom[0].as_ref().unwrap().bytes()[0x37], 0x95);
            assert_eq!(
                machine.mem_read_u8(BxPhyAddress::new(0x4162)).unwrap() & 0x13,
                0x02
            );
            let live = machine
                .capture_qemu_processor(probe.decoded.cpu.unwrap())
                .unwrap();
            assert_eq!(live.cpu.body.general[3], machine.reg_read(X86Reg::Rbx));
            assert_eq!(
                live.cpu.body.instruction_pointer,
                machine.reg_read(X86Reg::Rip)
            );
            assert_eq!(live.cpu.body.machine_check.status, 0x7);
            assert!(live.timers.virtual_clock_offset > source_clock.virtual_clock_offset);
            assert_eq!(
                live.timers.cpu_ticks_offset as u64,
                machine.cpu().get_tsc(machine.ticks())
            );
            assert_eq!(live.cpu.body.instruction_pointer, continuation);
            assert_eq!(live.common.halted, 0);
            let rtc = machine.capture_qemu_rtc().unwrap();
            assert_eq!(rtc.selected_register(), 0x38);
            assert_eq!(rtc.registers()[0x38], 0x6B);
            let hpet = machine.capture_qemu_hpet().unwrap();
            let original = probe.decoded.hpet.unwrap();
            assert!(hpet.enabled());
            assert!(hpet.counter.ticks() > original.counter.ticks());
            let deadline = hpet.comparators[0].deadline().unwrap().nanoseconds();
            let original_deadline = original.comparators[0].deadline().unwrap().nanoseconds();
            // Native continuation must keep the original periodic phase.
            assert!(deadline > live.timers.virtual_clock_offset as u64);
            assert_eq!((deadline - original_deadline) % 2_000_000_000, 0);
            let pit = machine.capture_qemu_pit().unwrap();
            assert_eq!(pit.counters.channels[2].reload_count(), 0x6B34);
            assert!(pit.speaker.data_enabled());
            assert!(
                pit.counters.next_irq_transition().unwrap().nanoseconds()
                    > live.timers.virtual_clock_offset as u64
            );
            let captured_ide = machine
                .capture_qemu_idle_ide(probe.decoded.ide.as_ref().unwrap())
                .unwrap();
            assert!(captured_ide.drives[0][0].pio.is_none());
            assert_eq!(captured_ide.drives[0][0].task.sector_count, 0);
            assert_eq!(
                captured_ide.dma[0].descriptor_table_address(),
                BxPhyAddress::new(0x3400)
            );
            let fw_cfg = machine.capture_qemu_fw_cfg(probe.decoded.fw_cfg.take().unwrap()).unwrap();
            assert_eq!((fw_cfg.entry, fw_cfg.offset), (0, 2));
            let serial = machine.capture_qemu_serial().unwrap();

            let ip = live.cpu.body.instruction_pointer;
            let counter = hpet.counter.ticks();
            assert_eq!(serial.scratch(), 0xD7);
            let target = tempfile::tempdir_in(temp.path()).unwrap();
            std::fs::write(target.path().join("bios.bin"), &firmware).unwrap();
            let image_path = target.path().join("pc.qcow2");
            let id = CheckpointId::new(2);
            let published = store.publish_runtime(
                RuntimeCheckpointRequest { id, carrier: slot, snapshot: capture },
                &mut native,
                &mut scratch,
            ).unwrap();
            let mut exported = store.open_runtime_checkpoint(
                id, &[published.bindings()[0].identity()], &mut scratch,
            ).unwrap();
            exported.export_qcow2_member(slot, &image_path, &mut scratch).unwrap();
            let qemu_img = std::env::var_os("QEMU_IMG").unwrap_or_else(|| "qemu-img".into());
            let check = Command::new(qemu_img).args(["check", "-f", "qcow2"])
                .arg(&image_path).output().unwrap();
            assert!(check.status.success(), "{check:?}");
            let mut qmp = Qmp::launch(target.path(), "pc.qcow2", 64, &[
                "-rtc", "base=2024-01-02T03:04:05,clock=vm", "-serial", "null",
            ]);
            qmp.snapshot(SnapshotOperation::Load);
            qmp.command(r#"{"execute":"pmemsave","arguments":{"val":4275044592,"size":8,"filename":"counter.bin"}}"#);
            assert_eq!(std::fs::read(target.path().join("counter.bin")).unwrap(), counter.to_le_bytes());
            qmp.command(r#"{"execute":"pmemsave","arguments":{"val":16392,"size":4,"filename":"ram.bin"}}"#);
            assert_eq!(std::fs::read(target.path().join("ram.bin")).unwrap(), NONCE.to_le_bytes());
            qmp.snapshot_save_as("verified");
            qmp.command(r#"{"execute":"cont"}"#);
            debug_marker(target.path(), b"V");
            qmp.command(r#"{"execute":"pmemsave","arguments":{"val":16712,"size":3,"filename":"smbus.bin"}}"#);
            assert_eq!(std::fs::read(target.path().join("smbus.bin")).unwrap(), [0x95, 0x77, 2]);
            qmp.quit();
            let mut readback = files::open_snapshot_reader(
                &target.path().join("pc.qcow2"),
                SnapshotKey::Name(SnapshotName::new(b"verified").unwrap()),
                ViewSize::Saved,
            ).unwrap();
            let mut state = vec![0; readback.metadata().vm_state_length().bytes() as usize];
            readback.read_vm_state(VmStateOffset::ZERO, &mut state).unwrap();
            let mut sector = [0; 512];
            readback.read(GuestOffset::ZERO, &mut sector).unwrap();
            assert_eq!(sector, [0xA7; 512]);
            let mut accepted = Probe::default();
            decode(&state, &mut accepted).unwrap();
            assert_eq!(accepted.decoded.cpu.unwrap().body.instruction_pointer, ip);
            assert_eq!(accepted.decoded.rtc.unwrap().registers()[0x38], 0x6B);
            assert_eq!(accepted.decoded.fw_cfg.unwrap().offset, 2);
            assert_eq!(accepted.decoded.serial.unwrap().scratch(), 0xD7);
            assert!(matches!(accepted.decoded.i2c.unwrap().selection(), I2cSelection::Device(address) if address.get() == 0x51));
            let smbus = accepted.decoded.pm.unwrap().smbus;
            assert!(smbus.reading_i2c_block());
            assert_eq!(smbus.block_data, 0x95);
            assert_eq!(accepted.decoded.smbus_eeprom[0].as_ref().unwrap().offset(), 0x3A);
            assert_eq!(accepted.decoded.smbus_eeprom[0].as_ref().unwrap().bytes()[0x37], 0x95);
            assert_eq!(accepted.decoded.smbus_eeprom[1].as_ref().unwrap().offset(), 0x63);
            assert_eq!(accepted.decoded.smbus_eeprom[1].as_ref().unwrap().bytes()[0x62], 0x95);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn resumes_qemu_ata_dma_reads_and_writes() {
    use rusty_box::qemu_state::{PcResumeInputs, resume_hosted_pc_checkpoint_for_export};
    use rusty_box_bximage::checkpoint::MediaIdentity;
    use rusty_box_bximage::files::checkpoint::{
        CheckpointId, CheckpointSource, CheckpointStore, CheckpointView, RuntimeCheckpointRequest,
    };

    #[derive(Clone, Copy, Debug)]
    enum SavedDma {
        ReadAwaitingStart,
        StartedAwaitingRead,
        WriteAwaitingStart,
        ReadWithExtraPrdBytes,
        WriteWithShortTable,
        ReadStoppedOnIoError,
        WriteStoppedOnIoError,
    }

    const PROGRAM_PRDS: &[u8] = &[
        0x66, 0xC7, 0x06, 0x00, 0x34, 0x00, 0x42, 0, 0, // descriptor 0 address
        0x66, 0xC7, 0x06, 0x04, 0x34, 0x00, 0x01, 0, 0, // descriptor 0: 256 bytes
        0x66, 0xC7, 0x06, 0x08, 0x34, 0x00, 0x44, 0, 0, // descriptor 1 address
        0x66, 0xC7, 0x06, 0x0C, 0x34, 0x00, 0x01, 0, 0x80, // descriptor 1: 256 bytes, end
        0xBA, 0x04, 0xC0, 0x66, 0xB8, 0, 0x34, 0, 0, 0x66, 0xEF, // set PRD table base
    ];
    const CONFIG: &[u8] = &[
        0xFA, 0xFC, // cli; cld
        0xBA, 0xF8, 0x0C, 0x66, 0xB8, 0x20, 0x09, 0, 0x80, 0x66, 0xEF, 0xBA, 0xFC, 0x0C, 0x66,
        0xB8, 1, 0xC0, 0, 0, 0x66, 0xEF, // BAR4 at 0xC000
        0xBA, 0xF8, 0x0C, 0x66, 0xB8, 4, 0x09, 0, 0x80, 0x66, 0xEF, 0xBA, 0xFC, 0x0C, 0xB8, 5, 0,
        0xEF, // PCI command: I/O and bus master enabled
    ];
    const SELECT_LBA: &[u8] = &[
        0xBA, 0xF6, 1, 0xB0, 0xE0, 0xEE, // select primary master in LBA mode
        0xBA, 0xF2, 1, 0xB0, 1, 0xEE, 0x42, 0xEE, // request one sector at LBA 1
        0x42, 0x30, 0xC0, 0xEE, 0x42, 0xEE,
    ];
    const PAUSE: &[u8] = &[
        0x66, 0xBB, 0xEE, 0xCA, 0xAD, 0x0B, // mov ebx, 0x0badcaee
        0xB0, b'K', 0xE6, 0xE9, // signal QEMU host
        0x66, 0x81, 0xFB, 0xEF, 0xBE, 0xAD, 0xDE, 0x75, 0xF7, // wait for resume signal
        0xBA, 2, 0xC0, 0xEC, 0xA2, 0x10, 0x40, // save pre-transfer BM status
        0xBA, 4, 0xC0, 0xED, 0xA3, 0x20, 0x40, 0xEF, // read and rewrite low PRDT word
        0x42, 0x42, 0xED, 0xA3, 0x22, 0x40, 0xEF, // read and rewrite high PRDT word
    ];
    const WAIT_IRQ: &[u8] = &[
        0xBA, 2, 0xC0, 0xEC, 0xA8, 4, 0x74, 0xFB, // wait for DMA IRQ
    ];
    const WAIT_INACTIVE: &[u8] = &[
        0xBA, 2, 0xC0, 0xEC, 0xA8, 1, 0x75, 0xFB, // wait for the short table to clear Active
    ];
    const WRITE_PAYLOAD: &[u8] = &[
        0xBF, 0, 0x42, 0xB8, 0xA6, 0xA6, 0xB9, 0x80, 0, 0xF3, 0xAB, // first 256 bytes
        0xBF, 0, 0x44, 0xB8, 0x5C, 0x5C, 0xB9, 0x80, 0, 0xF3, 0xAB, // second 256 bytes
    ];
    const READBACK: &[u8] = &[
        0xBA, 0xF7, 1, 0xB0, 0x20, 0xEE, // READ SECTORS
        0xEC, 0x24, 0x88, 0x3C, 8, 0x75, 0xF9, // wait for DRQ and acknowledge IRQ
        0xBA, 0xF0, 1, 0xBF, 0, 0x46, 0xB9, 0, 1, 0xF3, 0x6D, // read 512 bytes
    ];

    for saved in [
        SavedDma::ReadAwaitingStart,
        SavedDma::StartedAwaitingRead,
        SavedDma::WriteAwaitingStart,
        SavedDma::ReadWithExtraPrdBytes,
        SavedDma::WriteWithShortTable,
        SavedDma::ReadStoppedOnIoError,
        SavedDma::WriteStoppedOnIoError,
    ] {
        let io_error = matches!(
            saved,
            SavedDma::ReadStoppedOnIoError | SavedDma::WriteStoppedOnIoError
        );
        let bus_master_started = matches!(saved, SavedDma::StartedAwaitingRead) || io_error;
        let writes_disk = matches!(
            saved,
            SavedDma::WriteAwaitingStart
                | SavedDma::WriteWithShortTable
                | SavedDma::WriteStoppedOnIoError
        );
        let short = matches!(saved, SavedDma::WriteWithShortTable);
        let extra = matches!(saved, SavedDma::ReadWithExtraPrdBytes);
        let opcode = match saved {
            SavedDma::StartedAwaitingRead => 0xC9, // READ DMA without retries
            SavedDma::WriteAwaitingStart => 0xCB,  // WRITE DMA without retries
            SavedDma::WriteWithShortTable | SavedDma::WriteStoppedOnIoError => 0xCA,
            _ => 0xC8,
        };
        let dma = [SELECT_LBA, &[0xBA, 0xF7, 1, 0xB0, opcode, 0xEE]].concat();
        let start = [0xBA, 0, 0xC0, 0xB0, if writes_disk { 1 } else { 9 }, 0xEE];
        let mut guest = [CONFIG, PROGRAM_PRDS].concat();
        if writes_disk {
            guest.extend_from_slice(WRITE_PAYLOAD);
        }
        if short || extra {
            let last_bytes = if short { [0x80, 0] } else { [0, 2] };
            guest.extend([
                0x66,
                0xC7,
                0x06,
                0x0C,
                0x34,
                last_bytes[0],
                last_bytes[1],
                0,
                0x80,
            ]);
        }
        if extra {
            // A DMA read overwrites the next descriptor while writing the
            // first span. The second span must use the original descriptor.
            guest.extend([0x66, 0xC7, 0x06, 0, 0x34, 0x08, 0x34, 0, 0]);
        }
        if io_error {
            guest.extend_from_slice(&start);
            guest.extend([
                0x66, 0xBB, 0xEE, 0xCA, 0xAD, 0x0B, // mov ebx, 0x0badcaee
                0xBA, 2, 0xC0, 0xEC, 0xA2, 0x10, 0x40, // confirm the bus master is armed
            ]);
            guest.extend_from_slice(&dma);
        } else {
            let (before, after) = if bus_master_started {
                (&start[..], &dma[..])
            } else {
                (&dma[..], &start[..])
            };
            guest.extend_from_slice(before);
            guest.extend_from_slice(PAUSE);
            if !bus_master_started {
                guest.extend([0xBA, 0xF7, 1, 0xEC, 0xA8, 0x80, 0x75, 0xFB]); // wait for ATA BSY to clear before BM START
            }
            guest.extend_from_slice(after);
        }
        guest.extend_from_slice(if short { WAIT_INACTIVE } else { WAIT_IRQ });
        guest.extend([0xA2, 0x11, 0x40]); // record final bus-master status
        if writes_disk {
            guest.extend_from_slice(SELECT_LBA);
            guest.extend_from_slice(READBACK);
        }
        guest.extend([
            0xB0, 0x7E, 0xA2, 0x12, 0x40, 0xB0, b'R', 0xE6, 0xE9, 0xF4, 0xEB, 0xFD,
        ]); // mark completion and halt
        let mut firmware = vec![0; 2 * 65536];
        firmware.extend_from_slice(&pc_test_bios(&guest));
        let temp = tempfile::tempdir().unwrap();
        let disk = temp.path().join("pc.qcow2");
        let managed = temp.path().join("checkpoints");
        std::fs::create_dir(&managed).unwrap();
        std::fs::write(temp.path().join("bios.bin"), &firmware).unwrap();
        ata_disk_fixture(&disk, GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap());
        let mut qmp = if io_error {
            let operation = if writes_disk { "write" } else { "read" };
            // Keep the source fault active until capture. A pending IDE
            // startup callback can retry the request before QEMU stops.
            let fault = format!(
                "driver=blkdebug,node-name=fault,image=carrier,\
                inject-error.0.event=none,inject-error.0.iotype={operation},\
                inject-error.0.sector=1,inject-error.0.errno=5"
            );
            Qmp::launch_with_disks(
                temp.path(),
                64,
                &[
                    "-blockdev",
                    "driver=file,node-name=storage,filename=pc.qcow2",
                    "-blockdev",
                    "driver=qcow2,node-name=carrier,file=storage",
                    "-blockdev",
                    &fault,
                    "-device",
                    "ide-hd,drive=fault,bus=ide.0,rerror=stop,werror=stop",
                ],
                &["-rtc", "base=2024-01-02T03:04:05,clock=vm"],
            )
        } else {
            launch_processor_qemu(temp.path())
        };
        qmp.command(r#"{"execute":"cont"}"#);
        if io_error {
            qmp.wait_for_io_error();
        } else {
            debug_marker(temp.path(), b"K");
            qmp.command(r#"{"execute":"stop"}"#);
        }
        qmp.snapshot(SnapshotOperation::Save);
        qmp.quit();

        thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(move || {
                let name = SnapshotName::new(SNAPSHOT).unwrap();
                let key = SnapshotKey::Name(name);
                let mut saved_disk = files::open_snapshot_reader(&disk, key, ViewSize::Saved).unwrap();
                let entry = saved_disk.metadata();
                if io_error {
                    let mut bytes = vec![0; entry.vm_state_length().bytes() as usize];
                    saved_disk.read_vm_state(VmStateOffset::ZERO, &mut bytes).unwrap();
                    let inspection = inspect_pc_checkpoint(bytes.as_slice(), &mut [0; 4096]).unwrap();
                    assert_eq!(inspection.status, PcCheckpointInspectionStatus::Complete);
                    let ide = inspection.sections.ide.unwrap();
                    let flags = if writes_disk { 0x08 } else { 0x28 };
                    assert!(
                        ide.effective_recovery(IdeChannel::Primary).is_some_and(|recovery| {
                            recovery.flags == flags
                                && recovery.sector == 1
                                && recovery.sector_count == 1
                                && recovery.unit == IdeUnit::Master
                        }),
                        "{saved:?}, primary DMA {:?}, bus {:?}, ATA task file {:?}",
                        ide.dma[0], ide.bus[0], ide.drives[0][0].task,
                    );
                }
                drop(saved_disk);
                let slot = AtaSlot::PRIMARY_MASTER.checkpoint_slot();
                let store = CheckpointStore::open(&managed).unwrap();
                let mut scratch = [0; 64 * 1024];
                let capture = SnapshotCapture::new(
                    SnapshotId::new(b"1").unwrap(),
                    name,
                    entry.created(),
                    entry.vm_clock(),
                );
                let imported = store
                    .import_snapshot(
                        CheckpointId::new(1),
                        &[CheckpointSource {
                            slot,
                            medium: MediaIdentity::from_bytes([9; 32]),
                            path: &disk,
                            view: CheckpointView::Snapshot(key),
                            access: DiskAccess::ReadWrite,
                        }],
                        slot,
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
                    temp.path(),
                    PcResumeInputs::new(&firmware, MemorySize::mib(64), geometry),
                    &mut scratch,
                )
                .unwrap_or_else(|fault| panic!("{saved:?}: {fault:?}"));
                let machine = native.machine_mut();
                assert_eq!(machine.reg_read(X86Reg::Rbx), CPU_VALUE);
                if !io_error {
                    machine.reg_write(X86Reg::Rbx, REPLACEMENT);
                }
                if matches!(saved, SavedDma::ReadAwaitingStart | SavedDma::WriteAwaitingStart | SavedDma::StartedAwaitingRead | SavedDma::ReadStoppedOnIoError) {
                    let active = temp.path().join("active-dma");
                    std::fs::create_dir(&active).unwrap();
                    std::fs::write(active.join("bios.bin"), &firmware).unwrap();
                    let published = store.publish_runtime(
                        RuntimeCheckpointRequest { id: CheckpointId::new(2), carrier: slot, snapshot: capture },
                        &mut native,
                        &mut scratch,
                    ).unwrap_or_else(|fault| panic!("{saved:?}: {fault:?}"));
                    let mut exported = store.open_runtime_checkpoint(published.id(), &[published.bindings()[0].identity()], &mut scratch).unwrap();
                    exported.export_qcow2_member(slot, &active.join("pc.qcow2"), &mut scratch).unwrap();
                    let mut qmp = launch_processor_qemu(&active);
                    qmp.snapshot(SnapshotOperation::Load);
                    qmp.command(r#"{"execute":"cont"}"#);
                    debug_marker(&active, b"R");
                    qmp.command(r#"{"execute":"stop"}"#);
                    if writes_disk {
                        qmp.command(r#"{"execute":"pmemsave","arguments":{"val":17920,"size":512,"filename":"sector.bin"}}"#);
                        let mut expected = [0xA6; 512];
                        expected[256..].fill(0x5C);
                        assert_eq!(std::fs::read(active.join("sector.bin")).unwrap(), expected);
                    } else {
                        qmp.command(r#"{"execute":"pmemsave","arguments":{"val":16896,"size":256,"filename":"first.bin"}}"#);
                        qmp.command(r#"{"execute":"pmemsave","arguments":{"val":17408,"size":256,"filename":"second.bin"}}"#);
                        let first = std::fs::read(active.join("first.bin")).unwrap();
                        let second = std::fs::read(active.join("second.bin")).unwrap();
                        assert_eq!([first, second].concat(), ata_sector());
                    }
                    qmp.quit();
                }
                let machine = native.machine_mut();
                machine
                    .step(RunBudget::Instructions(InstructionCount::new(500_000)))
                    .unwrap();
                let mut statuses = [0; 3];
                machine
                    .mem_read(BxPhyAddress::new(0x4010), &mut statuses)
                    .unwrap();
                let final_status = if short { 0 } else { 4 | u8::from(extra) };
                assert_eq!(
                    [statuses[0] & 7, statuses[1] & 7, statuses[2]],
                    [u8::from(bus_master_started), final_status, 0x7E],
                    "{saved:?}"
                );
                if !io_error {
                    assert_eq!(
                        machine.mem_read_u32_le(BxPhyAddress::new(0x4020)).unwrap(),
                        0x3400
                    );
                }
                let mut bytes = [0; 512];
                if writes_disk {
                    machine
                        .mem_read(BxPhyAddress::new(0x4600), &mut bytes)
                        .unwrap();
                    let expected = if short {
                        ata_sector()
                    } else {
                        let mut expected = [0xA6; 512];
                        expected[256..].fill(0x5C);
                        expected
                    };
                    assert_eq!(bytes, expected, "{saved:?}");
                } else {
                    let (first, second) = bytes.split_at_mut(256);
                    let first_address = if extra { 0x3408 } else { 0x4200 };
                    machine
                        .mem_read(BxPhyAddress::new(first_address), first)
                        .unwrap();
                    machine.mem_read(BxPhyAddress::new(0x4400), second).unwrap();
                    assert_eq!(bytes, ata_sector(), "{saved:?}");
                    assert_eq!(machine.mem_read_u8(BxPhyAddress::new(0x4500)).unwrap(), 0);
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

#[test]
fn resumes_qemu_atapi_packet_input_and_final_read_bursts() {
    use rusty_box::cpu::CodeBreakpoint;
    use rusty_box::emulator::StopReason;
    use rusty_box::qemu_state::{
        AtapiRestoreFault, HostedPcResumeFault, IdeChannel, IdeRestoreFault, PcCdrom,
        PcResumeFault, PcResumeInputs, PiixIdeState, resume_hosted_pc_checkpoint_for_export,
    };
    use rusty_box_bximage::checkpoint::MediaIdentity;
    use rusty_box_bximage::files::AttachmentOptions;
    use rusty_box_bximage::files::checkpoint::{
        CheckpointId, CheckpointSource, CheckpointStore, CheckpointView, HostedCheckpoint,
        RuntimeCheckpointRequest,
    };

    #[derive(Clone, Copy, Debug)]
    enum SavedAtapi {
        Packet,
        DmaPacket,
        NativeDmaCapacity,
        NativeDmaMechanism,
        QueuedDmaCapacity,
        QueuedDmaMechanism,
        ResavedDmaCapacity,
        QueuedDmaRead,
        ShortDmaRead,
        QueuedDmaReply,
        EmptyDmaReply,
        OpenTray,
        FinalBurst,
        UnsavedCursor,
    }

    const CDROM: AtaSlot = AtaSlot::SECONDARY_MASTER;
    const SECTOR: usize = 2048;
    const BUFFER: u16 = 0x5000;
    const OPTICAL: &[&str] = &[
        "-rtc",
        "base=2024-01-02T03:04:05,clock=vm",
        "-blockdev",
        "driver=file,node-name=discfile,filename=disc.iso,read-only=on",
        "-blockdev",
        "driver=raw,node-name=disc,file=discfile,read-only=on",
        "-device",
        "ide-cd,id=optical,drive=disc,bus=ide.1,unit=0",
    ];
    const READY: &[u8] = &[
        0xBA, 0x77, 1, 0xEC, 0x24, 0x88, 0x3C, 8, 0x75, 0xF9, // wait for DRQ
        0xBA, 0x70, 1, // data port
    ];
    const GATE: &[u8] = &[
        0x66, 0xBB, 0xEE, 0xCA, 0xAD, 0x0B, // saved EBX
        0xB0, b'K', 0xE6, 0xE9, // notify the host
        0x66, 0x81, 0xFB, 0xEF, 0xBE, 0xAD, 0xDE, 0x75, 0xF7, // wait for host
    ];
    const DMA_SETUP: &[u8] = &[
        0xBA, 0xF8, 0x0C, 0x66, 0xB8, 0x20, 0x09, 0, 0x80, 0x66, 0xEF, 0xBA, 0xFC, 0x0C, 0x66,
        0xB8, 1, 0xC0, 0, 0, 0x66, 0xEF, // BAR4 at 0xc000
        0xBA, 0xF8, 0x0C, 0x66, 0xB8, 4, 0x09, 0, 0x80, 0x66, 0xEF, 0xBA, 0xFC, 0x0C, 0xB8, 5, 0,
        0xEF, // enable I/O and PCI bus master
        0x66, 0xC7, 0x06, 0x00, 0x34, 0x00, 0x50, 0, 0, // first PRD: 512 bytes at 0x5000
        0x66, 0xC7, 0x06, 0x04, 0x34, 0x00, 0x02, 0, 0, 0x66, 0xC7, 0x06, 0x08, 0x34, 0x00, 0x52,
        0, 0, // last PRD: 2048 bytes at 0x5200
        0x66, 0xC7, 0x06, 0x0C, 0x34, 0x00, 0x08, 0, 0x80, 0xBA, 0x0C, 0xC0, 0x66, 0xB8, 0, 0x34,
        0, 0, 0x66, 0xEF, // secondary PRD table
    ];
    const DMA_START: &[u8] = &[
        0xBA, 0x0A, 0xC0, 0xB0, 4, 0xEE, // clear previous bus-master IRQ
        0xBA, 0x08, 0xC0, 0xB0, 9, 0xEE, // start secondary bus-master read
    ];
    const DMA_READ_ATA_STATUS: &[u8] = &[0xBA, 0x76, 3, 0xEC, 0xA2, 5, 0x40];

    fn send_packet(guest: &mut Vec<u8>, packet: &[u8]) {
        guest.extend([0xBA, 0x70, 1]);
        for word in packet.chunks_exact(2) {
            guest.extend([0xB8, word[0], word[1], 0xEF]);
        }
    }

    fn read_words(guest: &mut Vec<u8>, address: u16, bytes: usize) {
        let [di_lo, di_hi] = address.to_le_bytes();
        let [cx_lo, cx_hi] = ((bytes / 2) as u16).to_le_bytes();
        guest.extend([
            0xBA, 0x70, 1, 0xBF, di_lo, di_hi, 0xB9, cx_lo, cx_hi, 0xF3, 0x6D,
        ]);
    }

    fn run_dma(guest: &mut Vec<u8>, short: bool) {
        guest.extend_from_slice(DMA_START);
        let (status_bit, repeat) = if short { (1, 0x75) } else { (4, 0x74) };
        guest.extend([
            0xBA, 0x0A, 0xC0, 0xEC, 0xA8, status_bit, repeat, 0xFB, 0xA2, 2,
            0x40, // record bus-master IRQ and Active bits
        ]);
    }

    fn import_fixture<'a>(
        store: &CheckpointStore,
        disk: &Path,
        id: CheckpointId,
        name: SnapshotName<'a>,
        scratch: &mut [u8],
    ) -> (HostedCheckpoint, SnapshotCapture<'a>) {
        let key = SnapshotKey::Name(name);
        let entry = files::open_snapshot_reader(disk, key, ViewSize::Saved)
            .unwrap()
            .metadata();
        let capture = SnapshotCapture::new(
            SnapshotId::new(b"1").unwrap(),
            name,
            entry.created(),
            entry.vm_clock(),
        );
        let slot = AtaSlot::PRIMARY_MASTER.checkpoint_slot();
        let imported = store
            .import_snapshot(
                id,
                &[CheckpointSource {
                    slot,
                    medium: MediaIdentity::from_bytes([9; 32]),
                    path: disk,
                    view: CheckpointView::Snapshot(key),
                    access: DiskAccess::ReadWrite,
                }],
                slot,
                capture,
                scratch,
            )
            .unwrap();
        (imported.open(store, scratch).unwrap(), capture)
    }

    fn optical_inputs<'a>(
        bios: &'a [u8],
        disc: &Path,
        geometry: DiskGeometry,
    ) -> PcResumeInputs<'a> {
        let disc =
            files::open_attachment(disc, AttachmentOptions::active(DiskAccess::ReadOnly)).unwrap();
        let mut inputs = PcResumeInputs::new(bios, MemorySize::mib(64), geometry)
            .with_cdrom(CDROM, PcCdrom::from_image(disc).unwrap());
        inputs.ips = Ips::new(2_000_000);
        inputs
    }

    fn check_metadata_dma(machine: &mut Emulator, expected: [u8; 8]) {
        machine
            .step(RunBudget::Instructions(InstructionCount::new(400_000)))
            .unwrap();
        let mut reply = [0; 8];
        machine
            .mem_read(BxPhyAddress::new(u64::from(BUFFER)), &mut reply)
            .unwrap();
        assert_eq!(reply, expected);
        assert_eq!(
            machine.mem_read_u8(BxPhyAddress::new(0x4002)).unwrap() & 7,
            4
        );
        assert_eq!(
            machine.mem_read_u8(BxPhyAddress::new(0x4005)).unwrap() & 0x88,
            8
        );
    }

    fn inspect_optical_fixture(
        disk: &Path,
        name: SnapshotName<'_>,
        scratch: &mut [u8],
    ) -> PiixIdeState {
        let mut snapshot =
            files::open_snapshot_reader(disk, SnapshotKey::Name(name), ViewSize::Saved).unwrap();
        let mut bytes = vec![0; snapshot.metadata().vm_state_length().bytes() as usize];
        snapshot
            .read_vm_state(VmStateOffset::ZERO, &mut bytes)
            .unwrap();
        inspect_pc_checkpoint(bytes.as_slice(), scratch)
            .unwrap()
            .sections
            .ide
            .unwrap()
    }

    for saved in [
        SavedAtapi::Packet,
        SavedAtapi::DmaPacket,
        SavedAtapi::NativeDmaCapacity,
        SavedAtapi::NativeDmaMechanism,
        SavedAtapi::QueuedDmaCapacity,
        SavedAtapi::QueuedDmaMechanism,
        SavedAtapi::ResavedDmaCapacity,
        SavedAtapi::QueuedDmaRead,
        SavedAtapi::ShortDmaRead,
        SavedAtapi::QueuedDmaReply,
        SavedAtapi::EmptyDmaReply,
        SavedAtapi::OpenTray,
        SavedAtapi::FinalBurst,
        SavedAtapi::UnsavedCursor,
    ] {
        let queued = matches!(
            saved,
            SavedAtapi::QueuedDmaCapacity
                | SavedAtapi::QueuedDmaMechanism
                | SavedAtapi::ResavedDmaCapacity
                | SavedAtapi::QueuedDmaRead
                | SavedAtapi::ShortDmaRead
                | SavedAtapi::QueuedDmaReply
                | SavedAtapi::EmptyDmaReply
        );
        let short = matches!(saved, SavedAtapi::ShortDmaRead);
        let empty = matches!(saved, SavedAtapi::EmptyDmaReply);
        let inquiry = empty || matches!(saved, SavedAtapi::QueuedDmaReply);
        let tray_open = matches!(saved, SavedAtapi::OpenTray);
        let metadata_reply = match saved {
            SavedAtapi::NativeDmaCapacity
            | SavedAtapi::QueuedDmaCapacity
            | SavedAtapi::ResavedDmaCapacity => Some([0, 0, 0, 7, 0, 0, 8, 0]),
            SavedAtapi::NativeDmaMechanism | SavedAtapi::QueuedDmaMechanism => {
                Some([0, 0, 0, 0, 0, 1, 0, 0])
            }
            _ => None,
        };
        let native_metadata = matches!(
            saved,
            SavedAtapi::NativeDmaCapacity | SavedAtapi::NativeDmaMechanism
        );
        let qemu_resave = matches!(saved, SavedAtapi::ResavedDmaCapacity);
        let dma = queued || matches!(saved, SavedAtapi::DmaPacket) || native_metadata;
        let pending_packet =
            matches!(saved, SavedAtapi::Packet | SavedAtapi::DmaPacket) || native_metadata;
        let missing_cursor = matches!(saved, SavedAtapi::UnsavedCursor);
        let blocks = if pending_packet || queued {
            1
        } else if missing_cursor {
            2
        } else {
            5
        };
        let bytes = if empty {
            0
        } else if inquiry {
            36
        } else if tray_open || metadata_reply.is_some() {
            8
        } else {
            blocks * SECTOR
        };
        let limit = if dma {
            0xFFFE
        } else if missing_cursor {
            SECTOR
        } else {
            bytes
        };
        let [count_lo, count_hi] = (limit as u16).to_le_bytes();
        let packet = if inquiry {
            [0x12, 0, 0, 0, bytes as u8, 0, 0, 0, 0, 0, 0, 0]
        } else if tray_open {
            [0x1B, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0] // START STOP UNIT: eject
        } else if matches!(
            saved,
            SavedAtapi::NativeDmaCapacity
                | SavedAtapi::QueuedDmaCapacity
                | SavedAtapi::ResavedDmaCapacity
        ) {
            [0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0] // READ CAPACITY
        } else if matches!(
            saved,
            SavedAtapi::NativeDmaMechanism | SavedAtapi::QueuedDmaMechanism
        ) {
            [0xBD, 0, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0] // MECHANISM STATUS
        } else {
            [0x28, 0, 0, 0, 0, 1, 0, 0, blocks as u8, 0, 0, 0] // READ(10) at LBA 1
        };
        let mut guest = vec![0xFA, 0xFC]; // CLI; CLD
        if dma {
            guest.extend_from_slice(DMA_SETUP);
            if short {
                guest.extend([0xC6, 0x06, 0x07, 0x34, 0x80]); // end after the first PRD
            } else if empty {
                guest.extend([0xBA, 0x0C, 0xC0, 0x66, 0xB8, 0, 0, 0, 0x10, 0x66, 0xEF]); // PRD outside RAM
            }
        }
        guest.extend([
            0xBA,
            0x76,
            1,
            0xB0,
            0xA0,
            0xEE, // secondary master
            0xBA,
            0x71,
            1,
            0xB0,
            u8::from(dma),
            0xEE, // packet transfer mode
            0xBA,
            0x74,
            1,
            0xB0,
            count_lo,
            0xEE, // byte-count limit low
            0x42,
            0xB0,
            count_hi,
            0xEE, // byte-count limit high
            0xBA,
            0x77,
            1,
            0xB0,
            0xA0,
            0xEE, // PACKET
        ]);
        guest.extend_from_slice(READY);
        let mut active_address = None;
        let mut native_reply = None;
        if pending_packet {
            send_packet(&mut guest, &packet[..4]);
            guest.extend_from_slice(GATE);
            send_packet(&mut guest, &packet[4..6]);
            active_address = Some(0xF0000 + guest.len() as u64);
            send_packet(&mut guest, &packet[6..]);
            if dma {
                if native_metadata {
                    native_reply = Some(0xF0000 + guest.len() as u64);
                    guest.extend_from_slice(DMA_READ_ATA_STATUS);
                }
                run_dma(&mut guest, false);
            } else {
                guest.extend_from_slice(READY);
                read_words(&mut guest, BUFFER, bytes - 2);
                native_reply = Some(0xF0000 + guest.len() as u64);
                guest.extend([0xED, 0xAB]);
            }
        } else if tray_open {
            send_packet(&mut guest, &packet);
            guest.extend_from_slice(GATE);
            guest.extend([
                0xBA, 0x77, 1, 0xB0, 0xA0, 0xEE, // PACKET
            ]);
            guest.extend_from_slice(READY);
            send_packet(&mut guest, &[0x4A, 1, 0, 0, 0x18, 0, 0, 0, 8, 0, 0, 0]);
            guest.extend_from_slice(READY);
            read_words(&mut guest, BUFFER, bytes);
        } else if queued {
            send_packet(&mut guest, &packet);
            guest.extend_from_slice(GATE);
            if matches!(saved, SavedAtapi::QueuedDmaRead) || metadata_reply.is_some() {
                active_address = Some(0xF0000 + guest.len() as u64);
            }
            if metadata_reply.is_some() {
                guest.extend_from_slice(DMA_READ_ATA_STATUS);
            }
            if qemu_resave {
                guest.extend([
                    0xB0, b'W', 0xE6, 0xE9, // stop QEMU after it has replayed the CDB
                    0x83, 0xFE, 1, 0x75, 0xFB, // wait for Rusty Box to set SI before START
                ]);
            }
            run_dma(&mut guest, short);
        } else {
            send_packet(&mut guest, &packet);
            guest.extend_from_slice(READY);
            read_words(&mut guest, BUFFER, 2);
            guest.extend_from_slice(GATE);
            read_words(&mut guest, BUFFER + 2, limit - 4);
            active_address = Some(0xF0000 + guest.len() as u64);
            guest.extend([0xED, 0xAB]); // last word via a scalar INW and STOSW
        }
        guest.extend([
            0xBA, 0x77, 1, 0xEC, 0xA2, 0, 0x40, // completion status
            0xBA, 0x72, 1, 0xEC, 0xA2, 1, 0x40, // interrupt reason
            0xBA, 0x74, 1, 0xEC, 0xA2, 3, 0x40, // byte-count register low
            0x42, 0xEC, 0xA2, 4, 0x40, // byte-count register high
            0xB0, b'R', 0xE6, 0xE9, 0xF4, 0xEB, 0xFD,
        ]);

        let temp = tempfile::tempdir().unwrap();
        let disk = temp.path().join("pc.qcow2");
        let disc = temp.path().join("disc.iso");
        let managed = temp.path().join("checkpoints");
        let media = (0..(SECTOR * 8))
            .map(|offset| (offset / SECTOR * 43 + offset % 251) as u8)
            .collect::<Vec<_>>();
        let mut firmware = vec![0; 2 * 65536];
        firmware.extend_from_slice(&pc_test_bios(&guest));
        std::fs::create_dir(&managed).unwrap();
        std::fs::write(temp.path().join("bios.bin"), &firmware).unwrap();
        std::fs::write(&disc, &media).unwrap();
        ata_disk_fixture(&disk, GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap());
        let mut qmp = Qmp::launch(temp.path(), "pc.qcow2", 64, OPTICAL);
        qmp.command(r#"{"execute":"cont"}"#);
        debug_marker(temp.path(), b"K");
        qmp.command(r#"{"execute":"stop"}"#);
        if matches!(saved, SavedAtapi::QueuedDmaMechanism) {
            qmp.command(r#"{"execute":"blockdev-open-tray","arguments":{"id":"optical"}}"#);
        }
        qmp.snapshot(SnapshotOperation::Save);
        qmp.quit();

        thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(move || {
                let name = SnapshotName::new(SNAPSHOT).unwrap();
                let slot = AtaSlot::PRIMARY_MASTER.checkpoint_slot();
                let store = CheckpointStore::open(&managed).unwrap();
                let mut scratch = [0; 64 * 1024];
                if matches!(saved, SavedAtapi::QueuedDmaMechanism) {
                    let state = inspect_optical_fixture(&disk, name, &mut scratch);
                    let drive = &state.drives[CDROM.channel()][CDROM.drive()];
                    assert!(drive.tray.as_ref().is_some_and(|tray| tray.open));
                    assert_eq!(drive.task.media_changed, 1);
                }
                let (mut checkpoint, capture) = import_fixture(&store, &disk, CheckpointId::new(1), name, &mut scratch);
                let geometry = DiskGeometry::decode(EncodedChs {
                    cylinders: 16,
                    heads: 16,
                    sectors_per_track: 63,
                })
                .unwrap();
                let inputs = optical_inputs(&firmware, &disc, geometry);
                let resumed = resume_hosted_pc_checkpoint_for_export(&mut checkpoint, temp.path(), inputs, &mut scratch);
                if missing_cursor {
                    let Err(fault) = resumed else {
                        panic!("the source omitted its optical read cursor")
                    };
                    assert!(
                        matches!(
                            fault,
                            HostedPcResumeFault::Machine(PcResumeFault::Ide(SnapError::Rejected(
                                IdeRestoreFault::Atapi {
                                    fault: AtapiRestoreFault::MissingReadCursor { .. },
                                    ..
                                }
                            )))
                        ),
                        "{fault:?}"
                    );
                    return;
                }
                let mut native = resumed.unwrap_or_else(|fault| panic!("{saved:?}: {fault:?}"));
                let machine = native.machine_mut();
                assert_eq!(machine.reg_read(X86Reg::Rbx), CPU_VALUE);
                machine.reg_write(X86Reg::Rbx, REPLACEMENT);
                for (index, address) in [active_address, native_reply].into_iter().flatten().enumerate() {
                    let machine = native.machine_mut();
                    machine.set_code_breakpoints(&[CodeBreakpoint::Linear(address)]).unwrap();
                    let result = machine.step(RunBudget::Instructions(InstructionCount::new(400_000))).unwrap();
                    assert!(matches!(result.stop, StopReason::Breakpoint(_)), "{saved:?}: {result:?}");
                    let active = temp.path().join(format!("active-atapi-{index}"));
                    std::fs::create_dir(&active).unwrap();
                    std::fs::write(active.join("bios.bin"), &firmware).unwrap();
                    std::fs::write(active.join("disc.iso"), &media).unwrap();
                    let published = store.publish_runtime(
                        RuntimeCheckpointRequest { id: CheckpointId::new(2 + index as u64), carrier: slot, snapshot: capture },
                        &mut native,
                        &mut scratch,
                    ).unwrap_or_else(|fault| panic!("{saved:?}: {fault:?}"));
                    let mut exported = store.open_runtime_checkpoint(published.id(), &[published.bindings()[0].identity()], &mut scratch).unwrap();
                    exported.export_qcow2_member(slot, &active.join("pc.qcow2"), &mut scratch).unwrap();
                    let mut qmp = Qmp::launch(&active, "pc.qcow2", 64, OPTICAL);
                    qmp.snapshot(SnapshotOperation::Load);
                    qmp.command(r#"{"execute":"cont"}"#);
                    if qemu_resave {
                        debug_marker(&active, b"W");
                        qmp.command(r#"{"execute":"stop"}"#);
                        qmp.snapshot_save_as("replayed");
                        qmp.quit();
                        let name = SnapshotName::new(b"replayed").unwrap();
                        let disk = active.join("pc.qcow2");
                        let state = inspect_optical_fixture(&disk, name, &mut scratch);
                        assert_eq!(state.effective_recovery(IdeChannel::Secondary).unwrap().flags, 0x28);
                        let (mut checkpoint, _) = import_fixture(
                            &store,
                            &disk,
                            CheckpointId::new(4),
                            name,
                            &mut scratch,
                        );
                        let inputs = optical_inputs(&firmware, &active.join("disc.iso"), geometry);
                        let mut replayed = resume_hosted_pc_checkpoint_for_export(
                            &mut checkpoint, &active, inputs, &mut scratch,
                        ).unwrap_or_else(|fault| panic!("QEMU re-save: {fault:?}"));
                        let machine = replayed.machine_mut();
                        machine.reg_write(X86Reg::Rsi, 1);
                        check_metadata_dma(machine, metadata_reply.unwrap());
                        let machine = native.machine_mut();
                        machine.set_code_breakpoints(&[]).unwrap();
                        machine.stop_flag().store(false, std::sync::atomic::Ordering::Relaxed);
                        machine.reg_write(X86Reg::Rsi, 1);
                        continue;
                    }
                    debug_marker(&active, b"R");
                    qmp.command(r#"{"execute":"stop"}"#);
                    qmp.command(&format!(r#"{{"execute":"pmemsave","arguments":{{"val":{BUFFER},"size":{bytes},"filename":"optical.bin"}}}}"#));
                    let expected = metadata_reply.as_ref().map_or_else(
                        || &media[SECTOR..SECTOR + bytes],
                        |reply| reply.as_slice(),
                    );
                    assert_eq!(std::fs::read(active.join("optical.bin")).unwrap(), expected);
                    let reply_queued = metadata_reply.is_some() && (!pending_packet || index == 1);
                    if metadata_reply.is_some() {
                        qmp.command(r#"{"execute":"pmemsave","arguments":{"val":16384,"size":6,"filename":"status.bin"}}"#);
                        let status = std::fs::read(active.join("status.bin")).unwrap();
                        assert_eq!(status[0], 0x50, "{saved:?}");
                        assert_eq!(status[1] & 7, 3, "{saved:?}");
                        assert_eq!(status[2] & 7, 4, "{saved:?}");
                        if reply_queued {
                            assert_eq!(status[5] & 0x88, 8, "{saved:?}");
                        }
                    }
                    qmp.quit();
                    if let Some(expected) = metadata_reply.filter(|_| reply_queued) {
                        let inputs = optical_inputs(&firmware, &active.join("disc.iso"), geometry);
                        let mut resumed = resume_hosted_pc_checkpoint_for_export(
                            &mut exported, &active, inputs, &mut scratch,
                        ).unwrap();
                        check_metadata_dma(resumed.machine_mut(), expected);
                    }
                    let machine = native.machine_mut();
                    machine.set_code_breakpoints(&[]).unwrap();
                    machine.stop_flag().store(false, std::sync::atomic::Ordering::Relaxed);
                }
                let machine = native.machine_mut();
                machine
                    .step(RunBudget::Instructions(InstructionCount::new(400_000)))
                    .unwrap();
                if dma {
                    let saved_bus_status = machine.mem_read_u8(BxPhyAddress::new(0x4002)).unwrap();
                    assert_eq!(
                        saved_bus_status & 7,
                        if short { 0 } else { 4 },
                        "{saved:?}, IP={:#x}",
                        machine.reg_read(X86Reg::Rip)
                    );
                    assert_eq!(
                        machine.mem_read_u8(BxPhyAddress::new(0x4003)).unwrap(),
                        0xFE,
                        "{saved:?}"
                    );
                    assert_eq!(
                        machine.mem_read_u8(BxPhyAddress::new(0x4004)).unwrap(),
                        0xFF,
                        "{saved:?}"
                    );
                }
                let mut output = vec![0; bytes.max(1)];
                machine
                    .mem_read(BxPhyAddress::new(u64::from(BUFFER)), &mut output)
                    .unwrap();
                if empty {
                    assert_eq!(output, [0], "{saved:?}");
                } else if let Some(expected) = metadata_reply {
                    assert_eq!(output, expected, "{saved:?}");
                } else if inquiry {
                    assert_eq!(&output[..2], &[5, 0x80], "{saved:?}");
                    assert_eq!(&output[8..12], b"QEMU", "{saved:?}");
                } else if tray_open {
                    assert_eq!(output, [0, 4, 4, 0x10, 0, 1, 0, 0], "{saved:?}");
                } else if short {
                    assert_eq!(&output[..512], &media[SECTOR..SECTOR + 512], "{saved:?}");
                    assert!(output[512..].iter().all(|&byte| byte == 0), "{saved:?}");
                } else {
                    assert!(
                        output.as_slice() == &media[SECTOR..SECTOR + bytes],
                        "{saved:?} at {:?}",
                        output
                            .iter()
                            .zip(&media[SECTOR..SECTOR + bytes])
                            .position(|(a, b)| a != b)
                    );
                }
                assert_eq!(
                    machine.mem_read_u8(BxPhyAddress::new(0x4000)).unwrap(),
                    if short { 0xD8 } else { 0x50 },
                    "{saved:?}"
                );
                assert_eq!(
                    machine.mem_read_u8(BxPhyAddress::new(0x4001)).unwrap() & 7,
                    if short { 1 } else { 3 },
                    "{saved:?}"
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

#[test]
fn resumes_all_four_ide_disks_from_a_secondary_slave_qemu_checkpoint() {
    resume_four_disk_qemu_checkpoint(SavedPio::WriteSectors);
}

#[test]
fn resumes_qemu_write_multiple_ext_with_a_short_final_batch() {
    resume_four_disk_qemu_checkpoint(SavedPio::WriteMultipleExt);
}

#[test]
fn resumes_a_partly_read_qemu_identify_reply() {
    resume_four_disk_qemu_checkpoint(SavedPio::Identify);
}

#[derive(Clone, Copy)]
enum SavedPio {
    WriteSectors,
    WriteMultipleExt,
    Identify,
}

fn resume_four_disk_qemu_checkpoint(saved_pio: SavedPio) {
    use rusty_box::cpu::CodeBreakpoint;
    use rusty_box::emulator::StopReason;
    use rusty_box::qemu_state::{
        HostedPcResumeFault, PcIdeGeometry, PcResumeFault, PcResumeInputs,
        resume_hosted_pc_checkpoint, resume_hosted_pc_checkpoint_for_export,
    };
    use rusty_box_bximage::checkpoint::MediaIdentity;
    use rusty_box_bximage::disk::ReadDisk;
    use rusty_box_bximage::files::checkpoint::{
        CheckpointId, CheckpointSource, CheckpointStore, CheckpointView, RuntimeCheckpointRequest,
    };

    const DISKS: [&str; 4] = ["pc.qcow2", "peer1.qcow2", "peer2.qcow2", "peer3.qcow2"];
    const NODES: [&str; 4] = ["carrier", "peer1", "peer2", "peer3"];
    const WRITE_MULTIPLE_EXT: u8 = 0x39;
    const QEMU_IDE: &[&str] = &[
        "-rtc",
        "base=2024-01-02T03:04:05,clock=vm",
        "-blockdev",
        "driver=file,node-name=storage1,filename=peer1.qcow2",
        "-blockdev",
        "driver=qcow2,node-name=peer1,file=storage1",
        "-device",
        "ide-hd,drive=peer1,bus=ide.0,unit=1",
        "-blockdev",
        "driver=file,node-name=storage2,filename=peer2.qcow2",
        "-blockdev",
        "driver=qcow2,node-name=peer2,file=storage2",
        "-device",
        "ide-hd,drive=peer2,bus=ide.1,unit=0",
        "-blockdev",
        "driver=file,node-name=storage3,filename=peer3.qcow2",
        "-blockdev",
        "driver=qcow2,node-name=peer3,file=storage3",
        "-device",
        "ide-hd,drive=peer3,bus=ide.1,unit=1",
    ];

    fn port(slot: AtaSlot, register: u8) -> [u8; 2] {
        [if slot.channel() == 0 { 0xF0 } else { 0x70 } + register, 1]
    }

    fn issue_sectors(guest: &mut Vec<u8>, slot: AtaSlot, command: u8, lba: u8, sectors: u8) {
        let [select, high] = port(slot, 6);
        let [count, _] = port(slot, 2);
        let [status, _] = port(slot, 7);
        let [data, _] = port(slot, 0);
        let drive_head = 0xE0 | (slot.drive() as u8) << 4;
        guest.extend([0xBA, select, high, 0xB0, drive_head, 0xEE]);
        if command == WRITE_MULTIPLE_EXT {
            guest.extend([
                0xBA, count, high, 0x30, 0xC0, 0xEE, // high sector count
                0x42, 0xEE, 0x42, 0xEE, 0x42, 0xEE, // high LBA bytes
            ]);
        }
        guest.extend([
            0xBA, count, high, 0xB0, sectors, 0xEE, // sector count
            0x42, 0xB0, lba, 0xEE, 0x42, 0x30, 0xC0, 0xEE, 0x42, 0xEE, // LBA
            0xBA, status, high, 0xB0, command, 0xEE,
        ]);
        wait_for_pio(guest);
        guest.extend([0xBA, data, high]);
    }

    fn wait_for_pio(guest: &mut Vec<u8>) {
        guest.extend([0xEC, 0x24, 0x88, 0x3C, 8, 0x75, 0xF9]);
    }

    fn drain_sector(guest: &mut Vec<u8>, remaining: u8) {
        guest.extend([0xBF, 0, 0x50, 0xB9, remaining, 0, 0xF3, 0x6D]);
    }

    fn identify_response(guest: &mut Vec<u8>, slot: AtaSlot, address: u16, words: u16) {
        let [select, high] = port(slot, 6);
        let [status, _] = port(slot, 7);
        let [data, _] = port(slot, 0);
        let drive_head = 0xA0 | (slot.drive() as u8) << 4;
        guest.extend([
            0xBA, select, high, 0xB0, drive_head, 0xEE, // select the drive without LBA mode
            0xBA, status, high, 0xB0, 0xEC, 0xEE, // IDENTIFY DEVICE
        ]);
        wait_for_pio(guest);
        let [a0, a1] = address.to_le_bytes();
        let [w0, w1] = words.to_le_bytes();
        guest.extend([0xBA, data, high, 0xBF, a0, a1, 0xB9, w0, w1, 0xF3, 0x6D]);
    }

    let temp = tempfile::tempdir().unwrap();
    let paths = DISKS.map(|file| temp.path().join(file));
    for (index, path) in paths.iter().enumerate() {
        let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
        files::create(path, CreateOptions::new(capacity)).unwrap();
        let FileImage::Qcow2(mut disk) = files::open(path, DiskAccess::ReadWrite).unwrap() else {
            panic!("expected a QCOW2 disk");
        };
        let first = 0xA100 + index as u16;
        let second = 0xB200 + index as u16;
        let mut sector = [0; 512];
        sector[..2].copy_from_slice(&first.to_le_bytes());
        sector[2..4].copy_from_slice(&second.to_le_bytes());
        disk.write(GuestOffset::from_bytes(512), &sector).unwrap();
        disk.flush().unwrap();
    }

    let reader = AtaSlot::PRIMARY_MASTER;
    let writer = AtaSlot::SECONDARY_SLAVE;
    let [_, writer_high] = port(writer, 0);
    let [status, _] = port(writer, 7);
    let mut guest = vec![0xFA, 0xFC]; // CLI; CLD
    issue_sectors(&mut guest, reader, 0x20, 1, 1);
    guest.push(0xED); // consume one word before the snapshot
    let write = match saved_pio {
        SavedPio::WriteSectors => Some((0x30, 2, 254_u16)),
        SavedPio::WriteMultipleExt => {
            let [select, _] = port(writer, 6);
            let [count, _] = port(writer, 2);
            guest.extend([0xBA, select, writer_high, 0xB0, 0xF0, 0xEE]);
            guest.extend([0xBA, count, writer_high, 0xB0, 2, 0xEE]);
            guest.extend([0xBA, status, writer_high, 0xB0, 0xC6, 0xEE]); // SET MULTIPLE MODE
            Some((WRITE_MULTIPLE_EXT, 3, 510))
        }
        SavedPio::Identify => {
            identify_response(&mut guest, writer, 0x4400, 256);
            identify_response(&mut guest, writer, 0x4600, 1);
            None
        }
    };
    if let Some((command, sectors, _)) = write {
        issue_sectors(&mut guest, writer, command, 2, sectors);
        guest.extend([0xB8, 0x03, 0xC0, 0xEF]); // buffer one word before the snapshot
    }
    guest.extend([
        0xC7, 0x06, 0x1A, 0x42, 0xFF, 0xFF, // sentinel for the untouched sector readback
        0x66, 0xBB, 0xEE, 0xCA, 0xAD, 0x0B, // mov ebx, 0x0badcaee
        0xB0, b'K', 0xE6, 0xE9, // signal the host
        0x66, 0x81, 0xFB, 0xEF, 0xBE, 0xAD, 0xDE, 0x75, 0xF7, // wait for host to change EBX
    ]);
    let [data, high] = port(reader, 0);
    guest.extend([
        0xBA, data, high, 0xEF, // a write to the read buffer is ignored
        0xED, 0xA3, 0x10, 0x42,
    ]);
    let active_pio_address = 0xF0000 + guest.len() as u64;
    drain_sector(&mut guest, 254);
    let [data, high] = port(writer, 0);
    if let Some((_, _, first_batch_tail)) = write {
        let [sector, _] = port(writer, 3);
        guest.extend([
            0xBA, sector, high, 0xB0, 7, 0xEE, // cannot redirect the pending write
            0xBA, status, high, 0xB0, 0xEC, 0xEE, // cannot replace the pending command
            0xBA, data, high, 0xED, 0xEE, // a word read and byte write are ignored
        ]);
        drain_sector(&mut guest, 1); // REP INSW cannot consume the write buffer either
        let [words_low, words_high] = first_batch_tail.to_le_bytes();
        guest.extend([
            0xBA, data, high, 0xB8, 0x03, 0xD0, // fill the rest of the buffered sector
            0xB9, words_low, words_high, 0xEF, 0xE2, 0xFD, // out dx, ax; loop
            0x66, 0xEF, // ignore a dword with only one word left in the buffer
            0xEF, 0xBA, status, high,
        ]);
        wait_for_pio(&mut guest);
        guest.extend([
            0xBA, data, high, 0xB8, 0x03, 0xE0, // fill the last sector
            0xB9, 0, 1, 0xEF, 0xE2, 0xFD, 0xB9, 0, 1, 0xEF, 0xE2,
            0xFD, // extra writes after DRQ clears are ignored
        ]);
    } else {
        guest.extend([0xBA, data, high, 0xBF, 2, 0x46, 0xB9, 255, 0, 0xF3, 0x6D]);
        guest.extend([0xBA, status, high, 0xEC, 0xA2, 0x14, 0x42]);
    }
    for (index, slot) in AtaSlot::ALL.into_iter().enumerate() {
        issue_sectors(&mut guest, slot, 0x20, 1, 1);
        guest.extend([0xED, 0xA3, index as u8 * 2, 0x42]);
        drain_sector(&mut guest, 255);
    }
    if let Some((_, sectors, _)) = write {
        issue_sectors(&mut guest, writer, 0x20, 2, 1);
        guest.extend([0xED, 0xA3, 0x14, 0x42, 0xED, 0xA3, 0x16, 0x42]);
        drain_sector(&mut guest, 254);
        issue_sectors(&mut guest, writer, 0x20, 1 + sectors, 1);
        guest.extend([0xED, 0xA3, 0x18, 0x42]);
        drain_sector(&mut guest, 255);
        issue_sectors(&mut guest, writer, 0x20, 2 + sectors, 1);
        guest.extend([0xED, 0xA3, 0x1A, 0x42]);
        drain_sector(&mut guest, 255);
        if matches!(saved_pio, SavedPio::WriteMultipleExt) {
            issue_sectors(&mut guest, writer, 0x20, 3, 1);
            guest.extend([0xED, 0xA3, 0x1C, 0x42]);
            drain_sector(&mut guest, 255);
        }
    }
    guest.extend([0xB0, b'R', 0xE6, 0xE9, 0xF4, 0xEB, 0xFD]);

    let mut firmware = vec![0; 2 * 65536];
    firmware.extend_from_slice(&pc_test_bios(&guest));
    std::fs::write(temp.path().join("bios.bin"), &firmware).unwrap();
    let mut qmp = Qmp::launch(temp.path(), DISKS[0], 64, QEMU_IDE);
    qmp.command(r#"{"execute":"cont"}"#);
    debug_marker(temp.path(), b"K");
    qmp.command(r#"{"execute":"stop"}"#);
    qmp.snapshot_with_devices(SnapshotOperation::Save, NODES[3], &NODES);
    qmp.quit();

    thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let name = SnapshotName::new(SNAPSHOT).unwrap();
            let key = SnapshotKey::Name(name);
            let entry = files::open_snapshot_reader(&paths[3], key, ViewSize::Saved)
                .unwrap()
                .metadata();
            let state_slot = writer.checkpoint_slot();
            let sources = [2, 0, 3, 1].map(|index| CheckpointSource {
                slot: AtaSlot::ALL[index].checkpoint_slot(),
                medium: MediaIdentity::from_bytes([index as u8; 32]),
                path: &paths[index],
                view: CheckpointView::Snapshot(key),
                access: DiskAccess::ReadWrite,
            });
            let capture = SnapshotCapture::new(
                SnapshotId::new(b"1").unwrap(),
                name,
                entry.created(),
                entry.vm_clock(),
            );
            let managed = temp.path().join("checkpoints");
            std::fs::create_dir(&managed).unwrap();
            let store = CheckpointStore::open(&managed).unwrap();
            let mut scratch = [0; 64 * 1024];
            let imported = store
                .import_snapshot(
                    CheckpointId::new(1),
                    &sources,
                    state_slot,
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
            let missing = resume_hosted_pc_checkpoint(
                &mut checkpoint,
                &temp.path().join("missing-fork-directory"),
                PcResumeInputs::new(&firmware, MemorySize::mib(64), geometry),
                &mut scratch,
            );
            assert!(matches!(
                missing,
                Err(HostedPcResumeFault::Machine(
                    PcResumeFault::MissingGeometry { .. }
                ))
            ));

            let geometries = AtaSlot::ALL
                .into_iter()
                .fold(PcIdeGeometry::new(), |layout, slot| {
                    layout.with_disk(slot, geometry)
                });
            let mut native = resume_hosted_pc_checkpoint_for_export(
                &mut checkpoint,
                temp.path(),
                PcResumeInputs::new(&firmware, MemorySize::mib(64), geometries),
                &mut scratch,
            )
            .unwrap();
            let machine = native.machine_mut();
            assert_eq!(machine.reg_read(X86Reg::Rbx), CPU_VALUE);
            machine.reg_write(X86Reg::Rbx, REPLACEMENT);
            machine.set_code_breakpoints(&[CodeBreakpoint::Linear(active_pio_address)]).unwrap();
            let result = machine.step(RunBudget::Instructions(InstructionCount::new(1024))).unwrap();
            assert!(matches!(result.stop, StopReason::Breakpoint(_)), "{result:?}");
            let active = temp.path().join("active-pio");
            std::fs::create_dir(&active).unwrap();
            std::fs::write(active.join("bios.bin"), &firmware).unwrap();
            let published = store.publish_runtime(
                RuntimeCheckpointRequest { id: CheckpointId::new(3), carrier: state_slot, snapshot: capture },
                &mut native,
                &mut scratch,
            ).unwrap();
            let identities: Vec<_> = published.bindings().iter().map(|binding| binding.identity()).collect();
            let mut active_set = store.open_runtime_checkpoint(published.id(), &identities, &mut scratch).unwrap();
            for (file, slot) in DISKS.into_iter().zip(AtaSlot::ALL) {
                active_set.export_qcow2_member(slot.checkpoint_slot(), &active.join(file), &mut scratch).unwrap();
            }
            let mut qmp = Qmp::launch(&active, DISKS[0], 64, QEMU_IDE);
            qmp.snapshot_with_devices(SnapshotOperation::Load, NODES[3], &NODES);
            qmp.command(r#"{"execute":"cont"}"#);
            debug_marker(&active, b"R");
            qmp.command(r#"{"execute":"stop"}"#);
            qmp.command(r#"{"execute":"pmemsave","arguments":{"val":16912,"size":14,"filename":"pio.bin"}}"#);
            let pio = std::fs::read(active.join("pio.bin")).unwrap();
            assert_eq!(&pio[..2], &[0, 0xB2]);
            if write.is_some() {
                assert_eq!(&pio[4..12], &[3, 0xC0, 3, 0xD0, 3, 0xE0, 0, 0]);
            }
            qmp.quit();

            let machine = native.machine_mut();
            machine.set_code_breakpoints(&[]).unwrap();
            machine.stop_flag().store(false, std::sync::atomic::Ordering::Relaxed);
            // Idle drives can each take a full-stroke seek on their first read.
            let result = machine
                .step(RunBudget::Instructions(InstructionCount::new(1_000_000)))
                .unwrap();
            assert!(!result.is_terminal(), "{result:?}");
            assert_eq!(
                machine.mem_read_u16_le(BxPhyAddress::new(0x4210)).unwrap(),
                0xB200
            );
            if write.is_some() {
                for (at, word) in [
                    (0x4214, 0xC003),
                    (0x4216, 0xD003),
                    (0x4218, 0xE003),
                    (0x421A, 0),
                ] {
                    assert_eq!(
                        machine.mem_read_u16_le(BxPhyAddress::new(at)).unwrap(),
                        word
                    );
                }
                if matches!(saved_pio, SavedPio::WriteMultipleExt) {
                    assert_eq!(
                        machine.mem_read_u16_le(BxPhyAddress::new(0x421C)).unwrap(),
                        0xD003
                    );
                }
            } else {
                let mut original = [0; 512];
                let mut resumed = [0; 512];
                machine
                    .mem_read(BxPhyAddress::new(0x4400), &mut original)
                    .unwrap();
                machine
                    .mem_read(BxPhyAddress::new(0x4600), &mut resumed)
                    .unwrap();
                assert_ne!(original, [0; 512]);
                assert_eq!(resumed, original);
                assert_eq!(
                    machine.mem_read_u8(BxPhyAddress::new(0x4214)).unwrap(),
                    0x50
                );
            }
            for (index, slot) in AtaSlot::ALL.into_iter().enumerate() {
                let error = machine.take_disk_error(slot);
                assert_eq!(
                    machine
                        .mem_read_u16_le(BxPhyAddress::new(0x4200 + index as u64 * 2))
                        .unwrap(),
                    0xA100 + index as u16,
                    "disk {slot:?}, CS:IP {:x?}, ATA backend error {error:?}, run {result:?}",
                    machine.get_cs_rip()
                );
            }

            let exported = temp.path().join("exported");
            std::fs::create_dir(&exported).unwrap();
            std::fs::write(exported.join("bios.bin"), &firmware).unwrap();
            for (file, slot) in DISKS.into_iter().zip(AtaSlot::ALL) {
                checkpoint
                    .export_qcow2_member(slot.checkpoint_slot(), &exported.join(file), &mut scratch)
                    .unwrap();
            }
            let mut saved = files::open_snapshot(&exported.join(DISKS[3]), key).unwrap();
            let mut sectors = [0xFF; 2048];
            saved
                .read(GuestOffset::from_bytes(1024), &mut sectors)
                .unwrap();
            assert_eq!(
                sectors, [0; 2048],
                "runtime writes leaked into the saved disk"
            );
            drop(saved);
            let mut qmp = Qmp::launch(&exported, DISKS[0], 64, QEMU_IDE);
            qmp.snapshot_with_devices(SnapshotOperation::Load, NODES[3], &NODES);
            qmp.quit();

            if matches!(saved_pio, SavedPio::WriteSectors) {
                let runtime = temp.path().join("runtime-export");
                std::fs::create_dir(&runtime).unwrap();
                std::fs::write(runtime.join("bios.bin"), &firmware).unwrap();
                let id = CheckpointId::new(2);
                let primary = AtaSlot::PRIMARY_MASTER.checkpoint_slot();
                let published = store.publish_runtime(
                    RuntimeCheckpointRequest { id, carrier: primary, snapshot: capture },
                    &mut native,
                    &mut scratch,
                ).unwrap();
                assert_eq!(published.bindings().len(), DISKS.len());
                let identities: Vec<_> = published.bindings().iter().map(|binding| binding.identity()).collect();
                let mut checkpoint = store.open_runtime_checkpoint(id, &identities, &mut scratch).unwrap();
                for (file, slot) in DISKS.into_iter().zip(AtaSlot::ALL) {
                    checkpoint.export_qcow2_member(slot.checkpoint_slot(), &runtime.join(file), &mut scratch).unwrap();
                }
                let mut qmp = Qmp::launch(&runtime, DISKS[0], 64, QEMU_IDE);
                qmp.snapshot_with_devices(SnapshotOperation::Load, NODES[0], &NODES);
                qmp.command(r#"{"execute":"pmemsave","arguments":{"val":16916,"size":4,"filename":"ram.bin"}}"#);
                assert_eq!(std::fs::read(runtime.join("ram.bin")).unwrap(), [3, 0xC0, 3, 0xD0]);
                qmp.quit();
                let mut saved = files::open_snapshot(&runtime.join(DISKS[3]), key).unwrap();
                let mut bytes = [0; 4];
                saved.read(GuestOffset::from_bytes(1024), &mut bytes).unwrap();
                assert_eq!(bytes, [3, 0xC0, 3, 0xD0]);
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

const TWO_SOCKET_OPTIONS: &[&str] = &[
    "-smp",
    "2,sockets=2,cores=1,threads=1,maxcpus=2",
    "-rtc",
    "base=2024-01-02T03:04:05,clock=vm",
];

const TWO_CORE_OPTIONS: &[&str] = &[
    "-smp",
    "2,sockets=1,cores=2,threads=1,maxcpus=2",
    "-rtc",
    "base=2024-01-02T03:04:05,clock=vm",
];

const TWO_THREAD_OPTIONS: &[&str] = &[
    "-smp",
    "2,sockets=1,cores=1,threads=2,maxcpus=2",
    "-rtc",
    "base=2024-01-02T03:04:05,clock=vm",
];

const FOUR_CORE_OPTIONS: &[&str] = &[
    "-smp",
    "4,sockets=1,cores=4,threads=1,maxcpus=4",
    "-rtc",
    "base=2024-01-02T03:04:05,clock=vm",
];

const THREE_CORE_OPTIONS: &[&str] = &[
    "-smp",
    "3,sockets=1,cores=3,threads=1,maxcpus=3",
    "-rtc",
    "base=2024-01-02T03:04:05,clock=vm",
];

const FOUR_CPU_TWO_SOCKET_OPTIONS: &[&str] = &[
    "-smp",
    "4,sockets=2,cores=2,threads=1,maxcpus=4",
    "-rtc",
    "base=2024-01-02T03:04:05,clock=vm",
];

const DUAL_THREADED_CORE_OPTIONS: &[&str] = &[
    "-smp",
    "4,sockets=1,cores=2,threads=2,maxcpus=4",
    "-rtc",
    "base=2024-01-02T03:04:05,clock=vm",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum TwoProcessorCheckpoint {
    WaitingForSipi,
    Running,
}

fn save_two_processor_fixture(
    directory: &Path,
    boundary: TwoProcessorCheckpoint,
    qemu_options: &[&str],
) -> Vec<u8> {
    let bios = two_processor_bios(boundary);
    save_processor_fixture(
        directory,
        &bios,
        qemu_options,
        match boundary {
            TwoProcessorCheckpoint::WaitingForSipi => b"P",
            TwoProcessorCheckpoint::Running => b"AB",
        },
    );
    bios
}

fn save_processor_fixture(directory: &Path, bios: &[u8], qemu_options: &[&str], marker: &[u8]) {
    save_processor_fixture_with_threading(
        directory,
        bios,
        qemu_options,
        marker,
        TcgThreading::Auto,
    );
}

fn save_processor_fixture_with_threading(
    directory: &Path,
    bios: &[u8],
    qemu_options: &[&str],
    marker: &[u8],
    threading: TcgThreading,
) {
    let disk = directory.join("pc.qcow2");
    ata_disk_fixture(&disk, GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap());
    std::fs::write(directory.join("bios.bin"), bios).unwrap();
    let mut qemu = Qmp::launch_with_threading(directory, "pc.qcow2", 32, qemu_options, threading);
    qemu.command(r#"{"execute":"cont"}"#);
    debug_marker(directory, marker);
    qemu.command(r#"{"execute":"stop"}"#);
    qemu.snapshot(SnapshotOperation::Save);
    qemu.quit();
}

#[test]
fn resumes_and_exports_two_qemu_i440fx_processors() {
    round_trip_two_qemu_processors(
        TwoProcessorCheckpoint::Running,
        PcCpuTopology::TwoSockets,
        TWO_SOCKET_OPTIONS,
        [1, 0, 1],
    );
}

#[test]
fn resumes_and_exports_an_application_processor_waiting_for_sipi() {
    round_trip_two_qemu_processors(
        TwoProcessorCheckpoint::WaitingForSipi,
        PcCpuTopology::TwoSockets,
        TWO_SOCKET_OPTIONS,
        [1, 0, 1],
    );
}

#[test]
fn resumes_and_exports_two_cores_in_one_qemu_socket() {
    round_trip_two_qemu_processors(
        TwoProcessorCheckpoint::Running,
        PcCpuTopology::TwoCores,
        TWO_CORE_OPTIONS,
        [2, 1, 1],
    );
}

#[test]
fn resumes_and_exports_two_threads_on_one_qemu_core() {
    round_trip_two_qemu_processors(
        TwoProcessorCheckpoint::Running,
        PcCpuTopology::TwoThreads,
        TWO_THREAD_OPTIONS,
        [2, 1, 2],
    );
}

fn import_processor_fixture(
    directory: &Path,
    bios: &[u8],
    topology: PcCpuTopology,
    scratch: &mut [u8],
) -> (
    CheckpointStore,
    SnapshotCapture<'static>,
    PcResumedCheckpoint,
) {
    let disk = directory.join("pc.qcow2");
    let name = SnapshotName::new(SNAPSHOT).unwrap();
    let key = SnapshotKey::Name(name);
    let metadata = files::open_snapshot_reader(&disk, key, ViewSize::Saved)
        .unwrap()
        .metadata();
    let store = CheckpointStore::open(directory).unwrap();
    let slot = AtaSlot::PRIMARY_MASTER.checkpoint_slot();
    let capture = SnapshotCapture::new(
        SnapshotId::new(b"1").unwrap(),
        name,
        metadata.created(),
        metadata.vm_clock(),
    );
    let imported = store
        .import_snapshot(
            CheckpointId::new(1),
            &[CheckpointSource {
                slot,
                medium: MediaIdentity::from_bytes([1; 32]),
                path: &disk,
                view: CheckpointView::Snapshot(key),
                access: DiskAccess::ReadWrite,
            }],
            slot,
            capture,
            scratch,
        )
        .unwrap();
    let mut checkpoint = imported.open(&store, scratch).unwrap();
    let geometry = DiskGeometry::decode(EncodedChs {
        cylinders: 16,
        heads: 16,
        sectors_per_track: 63,
    })
    .unwrap();
    let inputs =
        PcResumeInputs::new(bios, MemorySize::mib(32), geometry).with_cpu_topology(topology);
    let resumed =
        resume_hosted_pc_checkpoint_for_export(&mut checkpoint, directory, inputs, scratch)
            .unwrap();
    (store, capture, resumed)
}

fn export_processor_fixture(
    store: &CheckpointStore,
    capture: SnapshotCapture<'_>,
    resumed: &mut PcResumedCheckpoint,
    exported_disk: &Path,
    scratch: &mut [u8],
) {
    export_processor_fixture_as(
        store,
        CheckpointId::new(2),
        capture,
        resumed,
        exported_disk,
        scratch,
    );
}

fn export_processor_fixture_as(
    store: &CheckpointStore,
    id: CheckpointId,
    capture: SnapshotCapture<'_>,
    resumed: &mut PcResumedCheckpoint,
    exported_disk: &Path,
    scratch: &mut [u8],
) {
    let slot = AtaSlot::PRIMARY_MASTER.checkpoint_slot();
    let published = store
        .publish_runtime(
            RuntimeCheckpointRequest {
                id,
                carrier: slot,
                snapshot: capture,
            },
            resumed,
            scratch,
        )
        .unwrap();
    store
        .open_runtime_checkpoint(id, &[published.bindings()[0].identity()], scratch)
        .unwrap()
        .export_qcow2_member(slot, exported_disk, scratch)
        .unwrap();
}

#[test]
fn round_trips_qemu_cpu_insert_notification_and_guest_acknowledgement() {
    round_trip_cpu_notifications(CpuNotifications::Insertion);
}

#[test]
fn round_trips_qemu_cpu_remove_request_before_guest_ejection() {
    round_trip_cpu_notifications(CpuNotifications::InsertionAndRemoval);
}

#[test]
fn round_trips_qemu_cpu_notifications_on_an_already_ejected_slot() {
    round_trip_cpu_notifications(CpuNotifications::AfterEjection);
}

#[test]
fn round_trips_qemu_cpu_notifications_when_a_later_slot_is_occupied() {
    round_trip_cpu_notifications(CpuNotifications::AfterEjectionWithLaterCpu);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CpuNotifications {
    Insertion,
    InsertionAndRemoval,
    AfterEjection,
    AfterEjectionWithLaterCpu,
}

const SPARSE_POPULATION_OPTIONS: &[&str] = &[
    "-smp",
    "3,sockets=2,cores=3,threads=1,maxcpus=6",
    "-rtc",
    "base=2024-01-02T03:04:05,clock=vm",
    "-device",
    "qemu64-x86_64-cpu,id=later-cpu,socket-id=1,core-id=1,thread-id=0",
];

fn round_trip_cpu_notifications(events: CpuNotifications) {
    use core::num::NonZeroU32;

    use rusty_box::params::CpuTopology;

    const SOURCE_OPTIONS: &[&str] = &[
        "-smp",
        "3,sockets=2,cores=3,threads=1,maxcpus=6",
        "-rtc",
        "base=2024-01-02T03:04:05,clock=vm",
    ];
    const DESTINATION_OPTIONS: &[&str] = &[
        "-smp",
        "4,sockets=2,cores=3,threads=1,maxcpus=6",
        "-rtc",
        "base=2024-01-02T03:04:05,clock=vm",
    ];
    const BIOS_REPORT: u64 = 0x4010;
    let directory = tempfile::tempdir().unwrap();
    let ejected = matches!(
        events,
        CpuNotifications::AfterEjection | CpuNotifications::AfterEjectionWithLaterCpu
    );
    let source_options = if events == CpuNotifications::AfterEjectionWithLaterCpu {
        SPARSE_POPULATION_OPTIONS
    } else {
        SOURCE_OPTIONS
    };
    let bios = cpu_notification_bios(ejected);
    ata_disk_fixture(
        &directory.path().join("pc.qcow2"),
        GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap(),
    );
    std::fs::write(directory.path().join("bios.bin"), &bios).unwrap();
    let mut source = Qmp::launch(directory.path(), "pc.qcow2", 32, source_options);
    source.command(r#"{"execute":"cont"}"#);
    debug_marker(directory.path(), b"B");
    source.command(r#"{"execute":"device_add","arguments":{"driver":"qemu64-x86_64-cpu","id":"arriving-cpu","socket-id":1,"core-id":0,"thread-id":0}}"#);
    let (pending_flags, after_insert_ack) = match events {
        CpuNotifications::Insertion => (3, 1),
        CpuNotifications::InsertionAndRemoval
        | CpuNotifications::AfterEjection
        | CpuNotifications::AfterEjectionWithLaterCpu => {
            source.command(r#"{"execute":"device_del","arguments":{"id":"arriving-cpu"}}"#);
            if ejected {
                debug_marker(directory.path(), b"BE");
                (6, 4)
            } else {
                (7, 5)
            }
        }
    };
    source.command(r#"{"execute":"stop"}"#);
    source.snapshot(SnapshotOperation::Save);
    source.quit();

    let count = if events == CpuNotifications::AfterEjection {
        3
    } else {
        4
    };
    let slot_presence = u8::from(!ejected);
    let reload_options = if ejected {
        source_options
    } else {
        DESTINATION_OPTIONS
    };
    let layout = CpuTopology::new_unchecked(2, 3, 1);
    let topology = if events == CpuNotifications::AfterEjectionWithLaterCpu {
        PcCpuTopology::from_occupied_slots(
            layout,
            [
                PcProcessor::Bootstrap,
                PcProcessor::Application,
                PcProcessor::Application2,
                PcProcessor::from_index(4).unwrap(),
            ],
        )
    } else {
        PcCpuTopology::from_layout(layout, NonZeroU32::new(count).unwrap())
    }
    .unwrap();
    let mut scratch = vec![0; 65536];
    let (store, capture, mut resumed) =
        import_processor_fixture(directory.path(), &bios, topology, &mut scratch);
    let machine = resumed.machine_mut();
    assert_eq!(machine.cpu_count(), count as usize);
    machine.mem_write(BxPhyAddress::new(0x4000), &[1]).unwrap();
    machine
        .step(RunBudget::Instructions(InstructionCount::new(4096)))
        .unwrap();
    let mut before_ack = [0; 3];
    machine
        .mem_read(BxPhyAddress::new(BIOS_REPORT), &mut before_ack)
        .unwrap();
    assert_eq!(before_ack, [3, pending_flags, 4]);

    machine.mem_write(BxPhyAddress::new(0x4001), &[1]).unwrap();
    let pending = tempfile::tempdir().unwrap();
    std::fs::write(pending.path().join("bios.bin"), &bios).unwrap();
    export_processor_fixture(
        &store,
        capture,
        &mut resumed,
        &pending.path().join("pc.qcow2"),
        &mut scratch,
    );
    let mut qemu = Qmp::launch(pending.path(), "pc.qcow2", 32, reload_options);
    qemu.snapshot(SnapshotOperation::Load);
    qemu.command(r#"{"execute":"cont"}"#);
    debug_marker(pending.path(), b"C");
    qemu.command(r#"{"execute":"stop"}"#);
    qemu.command(&format!(r#"{{"execute":"pmemsave","arguments":{{"val":{BIOS_REPORT},"size":8,"filename":"events.bin"}}}}"#));
    let acknowledged = [
        3,
        pending_flags,
        4,
        pending_flags,
        after_insert_ack,
        slot_presence,
        5,
        0,
    ];
    assert_eq!(
        std::fs::read(pending.path().join("events.bin")).unwrap(),
        acknowledged
    );
    qemu.quit();

    let machine = resumed.machine_mut();
    machine
        .step(RunBudget::Instructions(InstructionCount::new(4096)))
        .unwrap();
    let mut native = [0; 8];
    machine
        .mem_read(BxPhyAddress::new(BIOS_REPORT), &mut native)
        .unwrap();
    assert_eq!(native, acknowledged);
    machine.mem_write(BxPhyAddress::new(0x4002), &[1]).unwrap();

    let after_ack = tempfile::tempdir().unwrap();
    std::fs::write(after_ack.path().join("bios.bin"), &bios).unwrap();
    export_processor_fixture_as(
        &store,
        CheckpointId::new(3),
        capture,
        &mut resumed,
        &after_ack.path().join("pc.qcow2"),
        &mut scratch,
    );
    let mut qemu = Qmp::launch(after_ack.path(), "pc.qcow2", 32, reload_options);
    qemu.snapshot(SnapshotOperation::Load);
    qemu.command(r#"{"execute":"cont"}"#);
    debug_marker(after_ack.path(), b"D");
    qemu.command(r#"{"execute":"stop"}"#);
    qemu.command(&format!(
        r#"{{"execute":"pmemsave","arguments":{{"val":{},"size":2,"filename":"events.bin"}}}}"#,
        BIOS_REPORT + 8
    ));
    assert_eq!(
        std::fs::read(after_ack.path().join("events.bin")).unwrap(),
        [slot_presence, 0]
    );
    qemu.quit();
}

fn cpu_notification_bios(eject_before_snapshot: bool) -> Vec<u8> {
    #[rustfmt::skip]
    let mut guest = vec![
        0xFA, 0x31, 0xC0, 0x8E, 0xD8, // cli; DS = 0
        0xB0, b'B', 0xE6, 0xE9,
    ];
    if eject_before_snapshot {
        #[rustfmt::skip]
        guest.extend_from_slice(&[
            0xBA, 0x00, 0xAF, 0x66, 0xB8, 3, 0, 0, 0, 0x66, 0xEF, // select slot 3
            0xBA, 4, 0xAF, 0xEC, 0x24, 7, 0x3C, 7, 0x75, 0xF9, // wait for both notifications
            0xB0, 8, 0xEE, // eject in source QEMU before acknowledging the notifications
            0xB0, b'E', 0xE6, 0xE9,
        ]);
    }
    #[rustfmt::skip]
    guest.extend_from_slice(&[
        0x80, 0x3E, 0x00, 0x40, 1, 0x75, 0xF9,
        0xBA, 0x00, 0xAF, 0x66, 0xB8, 5, 0, 0, 0, 0x66, 0xEF, // select empty slot 5
        0xBA, 5, 0xAF, 0x30, 0xC0, 0xEE, // GET_NEXT_EVENT wraps to slot 3
        0xBA, 8, 0xAF, 0xEC, 0xA2, 0x10, 0x40, // command data
        0xBA, 4, 0xAF, 0xEC, 0xA2, 0x11, 0x40, // slot flags before ack
        0xBA, 0xE0, 0xAF, 0xEC, 0xA2, 0x12, 0x40, // GPE status before ack
        0x80, 0x3E, 0x01, 0x40, 1, 0x75, 0xF9,
        0xBA, 4, 0xAF, 0xEC, 0xA2, 0x13, 0x40, // reread flags after reload
        0xB0, 6, 0xEE, // acknowledge both bits; insertion takes precedence
        0xEC, 0xA2, 0x14, 0x40,
        0xB0, 4, 0xEE, // acknowledge the removal notification
        0xEC, 0xA2, 0x15, 0x40,
        0xBA, 0x00, 0xAF, 0x66, 0xB8, 5, 0, 0, 0, 0x66, 0xEF, // select slot 5
        0xBA, 5, 0xAF, 0x30, 0xC0, 0xEE, // no more events; retain slot 5
        0xBA, 8, 0xAF, 0xEC, 0xA2, 0x16, 0x40,
        0xBA, 0xE0, 0xAF, 0xB0, 4, 0xEE, // clear CPU hotplug GPE status
        0xEC, 0xA2, 0x17, 0x40,
        0xB0, b'C', 0xE6, 0xE9,
        0x80, 0x3E, 0x02, 0x40, 1, 0x75, 0xF9,
        0xBA, 0x00, 0xAF, 0x66, 0xB8, 3, 0, 0, 0, 0x66, 0xEF, // select the event's slot again
        0xBA, 4, 0xAF, 0xEC, 0xA2, 0x18, 0x40, // live flags after acknowledged checkpoint
        0xBA, 0xE0, 0xAF, 0xEC, 0xA2, 0x19, 0x40, // live GPE status
        0xB0, b'D', 0xE6, 0xE9, 0xF4, 0xEB, 0xFD,
    ]);
    pc_test_bios(&guest)
}

fn round_trip_two_qemu_processors(
    boundary: TwoProcessorCheckpoint,
    topology: PcCpuTopology,
    qemu_options: &[&str],
    expected_ap_topology: [u8; 3],
) {
    use rusty_box::cpu::arch_state::VcpuArchState;

    let directory = tempfile::tempdir().unwrap();
    let bios = save_two_processor_fixture(directory.path(), boundary, qemu_options);
    let mut scratch = vec![0; 65536];
    let (store, capture, mut resumed) =
        import_processor_fixture(directory.path(), &bios, topology, &mut scratch);
    let machine = resumed.machine_mut();
    assert_eq!(machine.cpu_count(), 2);
    let mut registers = VcpuArchState::default();
    if boundary == TwoProcessorCheckpoint::Running {
        for (index, rbx) in [(0, 0x1BAD_C0DE), (1, 0x0BAD_BEEF)] {
            machine
                .processor(index)
                .cpu()
                .export_arch_state(&mut registers);
            assert_eq!(registers.gprs[3], rbx);
        }
    }

    machine.mem_write(BxPhyAddress::new(0x4103), &[1]).unwrap();
    if boundary == TwoProcessorCheckpoint::Running {
        machine
            .step(RunBudget::Instructions(InstructionCount::new(2048)))
            .unwrap();
        let mut ready = [0; 2];
        machine
            .mem_read(BxPhyAddress::new(0x410A), &mut ready)
            .unwrap();
        assert_eq!(ready, [1, 1]);
        for (index, rbx) in [(0, 0x5566_7788), (1, 0x1122_3344)] {
            machine
                .processor(index)
                .cpu()
                .export_arch_state(&mut registers);
            assert_eq!(registers.gprs[3], rbx);
        }
    }
    machine.mem_write(BxPhyAddress::new(0x4109), &[1]).unwrap();
    let destination = tempfile::tempdir().unwrap();
    std::fs::write(destination.path().join("bios.bin"), &bios).unwrap();
    let exported_disk = destination.path().join("pc.qcow2");
    export_processor_fixture(&store, capture, &mut resumed, &exported_disk, &mut scratch);

    {
        // Inspect both export paths before QEMU can change the LAPIC state.
        let key = SnapshotKey::Name(SnapshotName::new(SNAPSHOT).unwrap());
        let mut exported =
            files::open_snapshot_reader(&exported_disk, key, ViewSize::Saved).unwrap();
        let mut state = vec![0; exported.metadata().vm_state_length().bytes() as usize];
        exported
            .read_vm_state(VmStateOffset::ZERO, &mut state)
            .unwrap();
        let mut probe = Probe {
            decoded: PcCheckpointSections {
                topology: Some(topology),
                ..PcCheckpointSections::default()
            },
            ..Probe::default()
        };
        decode(&state, &mut probe).unwrap();
        let processor = probe.decoded.application_processor.unwrap();
        let lapic = processor.local_apic.unwrap();
        assert_eq!(lapic.body.arbitration_id, 1);
        const VECTOR_41_MASK: u32 = 1 << 1;
        if boundary == TwoProcessorCheckpoint::WaitingForSipi {
            assert_eq!(lapic.sipi.unwrap().waiting, 1);
            assert_ne!(processor.cpu_common.unwrap().interrupt_request & 0x0400, 0); // Pending INIT.
        } else {
            let bsp = probe.decoded.local_apic.unwrap();
            assert_ne!(bsp.body.interrupt_request[2] & VECTOR_41_MASK, 0);
            assert_eq!(lapic.body.interrupt_request[2] & VECTOR_41_MASK, 0);
        }
    }

    let machine = resumed.machine_mut();
    machine
        .step(RunBudget::Instructions(InstructionCount::new(2048)))
        .unwrap();
    let mut markers = [0; 7];
    machine
        .mem_read(BxPhyAddress::new(0x4101), &mut markers)
        .unwrap();
    assert_eq!(markers, [0xA7, 0xA7, 1, 1, 0, 0xC5, 0x5C]);
    let mut ap_topology = [0; 3];
    machine
        .mem_read(BxPhyAddress::new(0x410C), &mut ap_topology)
        .unwrap();
    assert_eq!(ap_topology, expected_ap_topology);

    let mut qemu = Qmp::launch(destination.path(), "pc.qcow2", 32, qemu_options);
    qemu.snapshot(SnapshotOperation::Load);
    qemu.command(r#"{"execute":"cont"}"#);
    debug_marker(
        destination.path(),
        match boundary {
            TwoProcessorCheckpoint::WaitingForSipi => b"ACD",
            TwoProcessorCheckpoint::Running => b"CD",
        },
    );
    qemu.command(r#"{"execute":"stop"}"#);
    qemu.command(
        r#"{"execute":"pmemsave","arguments":{"val":16641,"size":7,"filename":"processors.bin"}}"#,
    );
    assert_eq!(
        std::fs::read(destination.path().join("processors.bin")).unwrap(),
        markers
    );
    qemu.command(r#"{"execute":"pmemsave","arguments":{"val":16650,"size":2,"filename":"phase-counts.bin"}}"#);
    assert_eq!(
        std::fs::read(destination.path().join("phase-counts.bin")).unwrap(),
        [1, 1]
    );
    qemu.command(
        r#"{"execute":"pmemsave","arguments":{"val":16652,"size":3,"filename":"ap-topology.bin"}}"#,
    );
    assert_eq!(
        std::fs::read(destination.path().join("ap-topology.bin")).unwrap(),
        expected_ap_topology
    );
    qemu.quit();
}

#[test]
fn resumes_and_exports_all_four_qemu_processors() {
    let topology = rusty_box::params::CpuTopology::new_unchecked(1, 4, 1);
    round_trip_qemu_multicore(topology, FOUR_CORE_OPTIONS, 4);
}

#[test]
fn resumes_and_exports_all_eight_qemu_processors() {
    let options = [
        "-smp",
        "8,sockets=2,cores=2,threads=2,maxcpus=8",
        "-rtc",
        "base=2024-01-02T03:04:05,clock=vm",
    ];
    let topology = rusty_box::params::CpuTopology::new_unchecked(2, 2, 2);
    round_trip_qemu_multicore(topology, &options, 8);
}

#[test]
fn resumes_and_exports_twelve_qemu_cores_on_one_socket() {
    let options = [
        "-smp",
        "12,sockets=1,cores=12,threads=1,maxcpus=12",
        "-rtc",
        "base=2024-01-02T03:04:05,clock=vm",
    ];
    let topology = rusty_box::params::CpuTopology::new_unchecked(1, 12, 1);
    round_trip_qemu_multicore(topology, &options, 12);
}

#[test]
fn round_trips_qemu_cpu_at_the_highest_configured_slot() {
    round_trip_qemu_largest_layout(LargestQemuPopulation::Sparse);
}

#[test]
#[ignore = "allocates a native processor for every xAPIC unicast ID"]
fn round_trips_all_qemu_xapic_processors() {
    round_trip_qemu_largest_layout(LargestQemuPopulation::Full);
}

enum LargestQemuPopulation {
    Sparse,
    Full,
}

fn round_trip_qemu_largest_layout(population: LargestQemuPopulation) {
    use rusty_box::params::{CpuTopology, XAPIC_MAX_LOGICAL_PROCESSORS};

    const SLOTS: u32 = XAPIC_MAX_LOGICAL_PROCESSORS;
    const LAST: u8 = (SLOTS - 1) as u8;
    const REPORT: u64 = 0x4010;
    let boot_cpus = match population {
        LargestQemuPopulation::Sparse => 1,
        LargestQemuPopulation::Full => SLOTS,
    };
    let smp = format!("{boot_cpus},sockets=1,cores={SLOTS},threads=1,maxcpus={SLOTS}");
    let processor = format!("qemu64-x86_64-cpu,id=last-cpu,socket-id=0,core-id={LAST},thread-id=0");
    let mut options = vec![
        "-smp",
        smp.as_str(),
        "-rtc",
        "base=2024-01-02T03:04:05,clock=vm",
    ];
    if matches!(population, LargestQemuPopulation::Sparse) {
        options.extend(["-device", processor.as_str()]);
    }
    #[rustfmt::skip]
    let bios = pc_test_bios(&[
        0xFA, 0x31, 0xC0, 0x8E, 0xD8, // cli; DS = 0
        0xB0, b'B', 0xE6, 0xE9,
        0x80, 0x3E, 0x00, 0x40, 1, 0x75, 0xF9,
        0xBA, 0, 0xAF, 0x66, 0xB8, LAST, 0, 0, 0, 0x66, 0xEF, // select highest slot
        0xBA, 5, 0xAF, 0xB0, 3, 0xEE, // GET_CPU_ID
        0xBA, 8, 0xAF, 0x66, 0xED, 0x66, 0xA3, 0x10, 0x40,
        0xBA, 4, 0xAF, 0xEC, 0xA2, 0x14, 0x40, // occupied flags
        0x80, 0x3E, 0x01, 0x40, 1, 0x75, 0xF9,
        0xBA, 8, 0xAF, 0x66, 0xED, 0x66, 0xA3, 0x15, 0x40,
        0xBA, 4, 0xAF, 0xEC, 0xA2, 0x19, 0x40, // flags after QEMU reload
        0xB0, b'D', 0xE6, 0xE9, 0xF4, 0xEB, 0xFD,
    ]);
    let directory = tempfile::tempdir().unwrap();
    save_processor_fixture_with_threading(
        directory.path(),
        &bios,
        &options,
        b"B",
        TcgThreading::Single,
    );
    let last = PcProcessor::from_index(usize::from(LAST)).unwrap();
    let layout = CpuTopology::new_unchecked(1, SLOTS, 1);
    let topology = match population {
        LargestQemuPopulation::Sparse => {
            PcCpuTopology::from_occupied_slots(layout, [PcProcessor::Bootstrap, last]).unwrap()
        }
        LargestQemuPopulation::Full => PcCpuTopology::try_from(layout).unwrap(),
    };
    let mut scratch = vec![0; 65536];
    let (store, capture, mut resumed) =
        import_processor_fixture(directory.path(), &bios, topology, &mut scratch);
    let machine = resumed.machine_mut();
    assert_eq!(machine.cpu_count(), topology.processor_count());
    machine.mem_write(BxPhyAddress::new(0x4000), &[1]).unwrap();
    machine
        .step(RunBudget::Instructions(InstructionCount::new(4096)))
        .unwrap();
    let mut report = [0; 5];
    machine
        .mem_read(BxPhyAddress::new(REPORT), &mut report)
        .unwrap();
    assert_eq!(report, [LAST, 0, 0, 0, 1]);
    machine.mem_write(BxPhyAddress::new(0x4001), &[1]).unwrap();

    let destination = tempfile::tempdir().unwrap();
    std::fs::write(destination.path().join("bios.bin"), &bios).unwrap();
    export_processor_fixture(
        &store,
        capture,
        &mut resumed,
        &destination.path().join("pc.qcow2"),
        &mut scratch,
    );
    drop(resumed);
    let mut qemu = Qmp::launch_with_threading(
        destination.path(),
        "pc.qcow2",
        32,
        &options,
        TcgThreading::Single,
    );
    qemu.snapshot(SnapshotOperation::Load);
    qemu.command(r#"{"execute":"cont"}"#);
    debug_marker(destination.path(), b"D");
    qemu.command(r#"{"execute":"stop"}"#);
    qemu.command(&format!(
        r#"{{"execute":"pmemsave","arguments":{{"val":{REPORT},"size":10,"filename":"cpu-slot.bin"}}}}"#
    ));
    assert_eq!(
        std::fs::read(destination.path().join("cpu-slot.bin")).unwrap(),
        [report, report].concat(),
    );
    qemu.quit();
}

#[test]
fn resumes_and_exports_six_qemu_processors_with_eight_slots() {
    let options = [
        "-smp",
        "6,sockets=1,cores=8,threads=1,maxcpus=8",
        "-rtc",
        "base=2024-01-02T03:04:05,clock=vm",
    ];
    let topology = rusty_box::params::CpuTopology::new_unchecked(1, 8, 1);
    round_trip_qemu_multicore(topology, &options, 6);
}

#[test]
fn resumes_and_exports_eight_qemu_threads_on_one_core() {
    let options = [
        "-smp",
        "8,sockets=1,cores=1,threads=8,maxcpus=8",
        "-rtc",
        "base=2024-01-02T03:04:05,clock=vm",
    ];
    let topology = rusty_box::params::CpuTopology::new_unchecked(1, 1, 8);
    round_trip_qemu_multicore(topology, &options, 8);
}

#[test]
fn resumes_qemu_processors_with_sparse_apic_ids() {
    let options = [
        "-smp",
        "6,sockets=2,cores=3,threads=1,maxcpus=6",
        "-rtc",
        "base=2024-01-02T03:04:05,clock=vm",
    ];
    let layout = rusty_box::params::CpuTopology::new_unchecked(2, 3, 1);
    round_trip_qemu_multicore_with_apic_ids(layout, &options, 6, &[0, 1, 2, 4, 5, 6]);
}

#[test]
fn resumes_qemu_processors_with_sparse_apic_ids_and_empty_slots() {
    let options = [
        "-smp",
        "4,sockets=1,cores=2,threads=3,maxcpus=6",
        "-rtc",
        "base=2024-01-02T03:04:05,clock=vm",
    ];
    let layout = rusty_box::params::CpuTopology::new_unchecked(1, 2, 3);
    round_trip_qemu_multicore_with_apic_ids(layout, &options, 4, &[0, 1, 2, 4, 5, 6]);
}

#[test]
fn direct_linux_boot_advertises_the_machines_sparse_apic_ids() {
    let config = EmulatorConfig {
        cpu_params: rusty_box::params::BxParams::default()
            .with_topology(2, 3, 1)
            .unwrap(),
        ..EmulatorConfig::default()
    };
    let bios = pc_test_bios(&[0xF4]);
    let mut machine = MachineBuilder::new(config)
        .cpu_model(qemu64_cpu_model)
        .bios(&bios)
        .build()
        .unwrap();
    let mut kernel = [0; 0xC00];
    kernel[0x1FE..0x200].copy_from_slice(&0xAA55_u16.to_le_bytes());
    kernel[0x202..0x206].copy_from_slice(b"HdrS");
    kernel[0x206..0x208].copy_from_slice(&0x0204_u16.to_le_bytes());
    kernel[0x214..0x218].copy_from_slice(&0x100000_u32.to_le_bytes());
    machine.setup_direct_linux_boot(&kernel, None, "").unwrap();

    let mut madt = [0; 44 + 6 * 8 + 12];
    machine
        .mem_read(BxPhyAddress::new(0x40200), &mut madt)
        .unwrap();
    assert_eq!(&madt[..4], b"APIC");
    let apic_ids = [0, 1, 2, 4, 5, 6];
    for (index, id) in apic_ids.into_iter().enumerate() {
        let entry = 44 + index * 8;
        assert_eq!(&madt[entry..entry + 4], &[0, 8, index as u8, id]);
    }
    assert_eq!(&madt[92..95], &[1, 12, 7]);
}

#[test]
fn sparse_apic_layout_rejects_cpu_models_with_conflicting_ids() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rusty_box::cpu::CpuModel;

    static NEXT_CPU: AtomicUsize = AtomicUsize::new(0);

    fn model_for_slot() -> CpuModel {
        match NEXT_CPU.fetch_add(1, Ordering::Relaxed) {
            4 => CpuModel::default(),
            _ => qemu64_cpu_model(),
        }
    }

    let config = EmulatorConfig {
        cpu_params: rusty_box::params::BxParams::default()
            .with_topology(2, 3, 1)
            .unwrap(),
        ..EmulatorConfig::default()
    };
    let bios = pc_test_bios(&[0xF4]);
    let machine = MachineBuilder::new(config)
        .cpu_model(model_for_slot)
        .bios(&bios)
        .build();
    assert!(matches!(
        machine,
        Err(rusty_box::Error::Build(
            rusty_box::emulator::BuildError::InconsistentApicId {
                index: 4,
                expected: 5,
                actual: 4,
            }
        ))
    ));
}

#[test]
fn qemu_checkpoint_layout_uses_native_cpu_and_xapic_limits() {
    use core::num::NonZeroU32;

    use rusty_box::params::{BxParams, CpuTopology, XAPIC_MAX_LOGICAL_PROCESSORS};
    use rusty_box::qemu_state::{PcCpuPopulationFault, UnsupportedPcCpuTopology};

    let params = BxParams::default().with_topology(9, 1, 1).unwrap();
    let layout = params.cpu_topology();
    let mut cpu = BxCpuBuilder::new_with_model(qemu64_cpu_model())
        .build()
        .unwrap();
    cpu.initialize(params).unwrap();
    assert_eq!(cpu.cpu_topology(), layout);
    assert!(PcCpuTopology::from_layout(layout, NonZeroU32::MIN).is_ok());

    for unsupported in [
        CpuTopology::new_unchecked(1, XAPIC_MAX_LOGICAL_PROCESSORS + 1, 1),
        CpuTopology::new_unchecked(65, 3, 1),
    ] {
        assert_eq!(
            PcCpuTopology::from_layout(unsupported, NonZeroU32::MIN),
            Err(PcCpuPopulationFault::Layout(UnsupportedPcCpuTopology(
                unsupported
            )))
        );
    }
}

#[test]
fn qemu_cpu_population_requires_bootstrap_and_configured_slots() {
    use rusty_box::params::CpuTopology;
    use rusty_box::qemu_state::PcCpuPopulationFault;

    let layout = CpuTopology::new_unchecked(1, 2, 1);
    assert_eq!(
        PcCpuTopology::from_occupied_slots(layout, [PcProcessor::Application]),
        Err(PcCpuPopulationFault::MissingBootstrap)
    );
    assert_eq!(
        PcCpuTopology::from_occupied_slots(
            layout,
            [PcProcessor::Bootstrap, PcProcessor::Application2],
        ),
        Err(PcCpuPopulationFault::OccupiedSlotOutsideLayout {
            processor: PcProcessor::Application2,
        })
    );
}

#[test]
fn resumes_and_exports_qemu_processors_with_empty_slots() {
    let options = [
        "-smp",
        "2,sockets=1,cores=4,threads=1,maxcpus=4",
        "-rtc",
        "base=2024-01-02T03:04:05,clock=vm",
    ];
    let layout = rusty_box::params::CpuTopology::new_unchecked(1, 4, 1);
    round_trip_qemu_multicore(layout, &options, 2);
}

#[test]
fn resumes_and_exports_a_qemu_bsp_with_empty_slots() {
    let options = [
        "-smp",
        "1,sockets=1,cores=3,threads=1,maxcpus=3",
        "-rtc",
        "base=2024-01-02T03:04:05,clock=vm",
    ];
    let layout = rusty_box::params::CpuTopology::new_unchecked(1, 3, 1);
    round_trip_qemu_multicore(layout, &options, 1);
}

#[test]
fn resumes_and_exports_three_qemu_processors() {
    let topology = rusty_box::params::CpuTopology::new_unchecked(1, 3, 1);
    round_trip_qemu_multicore(topology, THREE_CORE_OPTIONS, 3);
}

#[test]
fn resumes_and_exports_four_qemu_processors_across_two_sockets() {
    let topology = rusty_box::params::CpuTopology::new_unchecked(2, 2, 1);
    round_trip_qemu_multicore(topology, FOUR_CPU_TWO_SOCKET_OPTIONS, 4);
}

#[test]
fn resumes_and_exports_four_qemu_threads_across_two_cores() {
    let topology = rusty_box::params::CpuTopology::new_unchecked(1, 2, 2);
    round_trip_qemu_multicore(topology, DUAL_THREADED_CORE_OPTIONS, 4);
}

const CPU_PROBE_BASE: u64 = 0x4190;

fn round_trip_qemu_multicore(
    source_layout: rusty_box::params::CpuTopology,
    qemu_options: &[&str],
    processor_count: u8,
) {
    let apic_ids: Vec<_> = (0..source_layout.cpu_count() as u8).collect();
    round_trip_qemu_multicore_with_apic_ids(
        source_layout,
        qemu_options,
        processor_count,
        &apic_ids,
    );
}

fn round_trip_qemu_multicore_with_apic_ids(
    source_layout: rusty_box::params::CpuTopology,
    qemu_options: &[&str],
    processor_count: u8,
    apic_ids: &[u8],
) {
    let present = core::num::NonZeroU32::new(u32::from(processor_count)).unwrap();
    let topology = PcCpuTopology::from_layout(source_layout, present).unwrap();
    round_trip_qemu_multicore_with_population(topology, qemu_options, apic_ids);
}

#[test]
fn resumes_running_qemu_cpu_after_a_gap_in_the_slot_layout() {
    let layout = rusty_box::params::CpuTopology::new_unchecked(2, 3, 1);
    let topology = PcCpuTopology::from_occupied_slots(
        layout,
        [
            PcProcessor::Bootstrap,
            PcProcessor::Application,
            PcProcessor::Application2,
            PcProcessor::from_index(4).unwrap(),
        ],
    )
    .unwrap();
    round_trip_qemu_multicore_with_population(
        topology,
        SPARSE_POPULATION_OPTIONS,
        &[0, 1, 2, 4, 5, 6],
    );
}

fn round_trip_qemu_multicore_with_population(
    topology: PcCpuTopology,
    qemu_options: &[&str],
    apic_ids: &[u8],
) {
    use rusty_box::cpu::arch_state::VcpuArchState;

    let source_layout = topology.as_native();
    let count = topology.processor_count();
    let processor_count = count as u8;
    let active_ids: Vec<_> = topology
        .occupied_processors()
        .map(|processor| apic_ids[processor.index()])
        .collect();
    let first_empty_slot = (0..topology.slot_count())
        .filter_map(PcProcessor::from_index)
        .find(|&processor| !topology.is_occupied(processor));
    let first_empty_id = first_empty_slot.map(|processor| apic_ids[processor.index()]);
    let last_apic_id = *apic_ids.last().unwrap();
    let last_slot_present = u8::from(active_ids.contains(&last_apic_id));
    let id_limit = usize::from(last_apic_id) + 1;
    let initial = active_ids.iter().map(|&id| 0x5CA1_0000 | u64::from(id));
    let mut updated_registers = vec![[0; 4]; id_limit];
    let mut expected_entries = vec![0; id_limit];
    for &id in &active_ids {
        updated_registers[usize::from(id)] = (0x93A1_0000 | u32::from(id)).to_le_bytes();
        expected_entries[usize::from(id)] = 1;
    }
    let directory = tempfile::tempdir().unwrap();
    let bios = multi_processor_bios(&active_ids, apic_ids, first_empty_slot);
    save_processor_fixture(directory.path(), &bios, qemu_options, b"B");
    let mut scratch = vec![0; 65536];
    let (store, capture, mut resumed) =
        import_processor_fixture(directory.path(), &bios, topology, &mut scratch);
    let machine = resumed.machine_mut();
    assert_eq!(machine.cpu_count(), count);
    assert_eq!(machine.config().cpu_params.cpu_topology(), source_layout);
    let mut registers = VcpuArchState::default();
    for (index, rbp) in initial.enumerate() {
        machine
            .processor(index)
            .cpu()
            .export_arch_state(&mut registers);
        assert_eq!(registers.gprs[5], rbp, "source CPU {index}");
    }

    machine.mem_write(BxPhyAddress::new(0x4110), &[1]).unwrap();
    machine
        .step(RunBudget::Instructions(InstructionCount::new(4096)))
        .unwrap();
    let mut entries = vec![0; id_limit];
    machine
        .mem_read(BxPhyAddress::new(0x4120), &mut entries)
        .unwrap();
    assert_eq!(entries, expected_entries);
    if let Some(first_empty) = first_empty_id {
        let mut slot_probe = [0; 3];
        machine
            .mem_read(BxPhyAddress::new(CPU_PROBE_BASE + 3), &mut slot_probe)
            .unwrap();
        assert_eq!(slot_probe, [first_empty, 0, 1]);
    }
    machine.mem_write(BxPhyAddress::new(0x4111), &[1]).unwrap();

    let destination = tempfile::tempdir().unwrap();
    std::fs::write(destination.path().join("bios.bin"), &bios).unwrap();
    let exported_disk = destination.path().join("pc.qcow2");
    export_processor_fixture(&store, capture, &mut resumed, &exported_disk, &mut scratch);

    let key = SnapshotKey::Name(SnapshotName::new(SNAPSHOT).unwrap());
    let mut exported = files::open_snapshot_reader(&exported_disk, key, ViewSize::Saved).unwrap();
    let mut state = vec![0; exported.metadata().vm_state_length().bytes() as usize];
    exported
        .read_vm_state(VmStateOffset::ZERO, &mut state)
        .unwrap();
    let inspection =
        inspect_pc_checkpoint_with_cpu_topology(state.as_slice(), &mut scratch, topology).unwrap();
    assert_eq!(inspection.status, PcCheckpointInspectionStatus::Complete);
    let mut sections = inspection.sections;
    assert_eq!(sections.cpu_topology(), topology);
    assert_eq!(sections.cpu.as_ref().unwrap().body.general[5], 0x93A1_0000);
    for (processor, &id) in topology.occupied_processors().zip(&active_ids).skip(1) {
        let records = sections.application_records(processor).unwrap();
        assert_eq!(
            records.cpu.as_ref().unwrap().body.general[5],
            0x93A1_0000 | u64::from(id)
        );
        let lapic = &records.local_apic.as_ref().unwrap().body;
        assert_eq!(lapic.id, id);
        if active_ids[count - 1] >= processor_count {
            assert_eq!(
                lapic.interrupt_request[2] & 3,
                u32::from(id == active_ids[count - 1]),
                "IPI to APIC ID {id}"
            );
        }
    }
    if count > 3 {
        let last = topology.occupied_processors().last().unwrap();
        let initial_population = sections.topology.replace(
            PcCpuTopology::from_occupied_slots(source_layout, [PcProcessor::Bootstrap, last])
                .unwrap(),
        );
        let selected = sections.application_records_mut(last).unwrap();
        assert_eq!(
            selected.local_apic.as_ref().unwrap().body.id,
            active_ids[count - 1],
        );
        sections.topology = initial_population;
    }
    let cpu_hotplug = &sections.pm.unwrap().cpu_hotplug;
    if topology.slot_count() > count {
        assert_eq!(
            cpu_hotplug.selector.get() as usize,
            topology.slot_count() - 1
        );
        assert_eq!(
            cpu_hotplug.command,
            rusty_box::qemu_state::AcpiCpuHotplugCommand::GET_CPU_ID
        );
        let last_slot = cpu_hotplug
            .additional_application_processors
            .iter()
            .flatten()
            .last()
            .unwrap();
        assert_eq!(
            (last_slot.ost_event.get(), last_slot.ost_status.get()),
            (0x80, 2)
        );
    }
    assert_eq!(
        cpu_hotplug.application_processor.is_some(),
        topology.slot_count() > 1
    );
    for (index, slot) in cpu_hotplug
        .additional_application_processors
        .iter()
        .enumerate()
    {
        assert_eq!(slot.is_some(), index + 2 < topology.slot_count());
    }

    let machine = resumed.machine_mut();
    machine
        .step(RunBudget::Instructions(InstructionCount::new(4096)))
        .unwrap();
    let mut native = vec![0; 4 * id_limit];
    machine
        .mem_read(BxPhyAddress::new(0x4140), &mut native)
        .unwrap();
    assert_eq!(native, updated_registers.as_flattened());
    let firmware_counts = [
        source_layout.package_logical_count() as u8,
        processor_count,
        id_limit as u8,
    ];
    let mut native_counts = [0; 3];
    machine
        .mem_read(BxPhyAddress::new(CPU_PROBE_BASE), &mut native_counts)
        .unwrap();
    assert_eq!(native_counts, firmware_counts);
    if topology.slot_count() > count {
        let mut slot_id = [0; 2];
        machine
            .mem_read(BxPhyAddress::new(CPU_PROBE_BASE + 6), &mut slot_id)
            .unwrap();
        assert_eq!(slot_id, [last_apic_id, last_slot_present]);
    }

    let mut qemu = Qmp::launch(destination.path(), "pc.qcow2", 32, qemu_options);
    qemu.snapshot(SnapshotOperation::Load);
    if topology.slot_count() > count {
        let slots = qemu.command(r#"{"execute":"query-acpi-ospm-status"}"#);
        let last = format!(r#""slot":"{}""#, topology.slot_count() - 1);
        assert!(
            slots.replace(' ', "").split('{').any(|slot| {
                slot.contains(&last)
                    && slot.contains(r#""slot-type":"CPU""#)
                    && slot.contains(r#""source":128"#)
                    && slot.contains(r#""status":2"#)
            }),
            "QEMU did not restore the last CPU slot's _OST registers: {slots}"
        );
    }
    qemu.command(r#"{"execute":"cont"}"#);
    debug_marker(destination.path(), b"D");
    qemu.command(r#"{"execute":"stop"}"#);
    qemu.command(&format!(
        r#"{{"execute":"pmemsave","arguments":{{"val":16704,"size":{},"filename":"final-registers.bin"}}}}"#,
        native.len()
    ));
    qemu.command(&format!(
        r#"{{"execute":"pmemsave","arguments":{{"val":16672,"size":{id_limit},"filename":"phase-counts.bin"}}}}"#
    ));
    qemu.command(&format!(
        r#"{{"execute":"pmemsave","arguments":{{"val":{CPU_PROBE_BASE},"size":3,"filename":"firmware-counts.bin"}}}}"#
    ));
    assert_eq!(
        std::fs::read(destination.path().join("final-registers.bin")).unwrap(),
        native
    );
    assert_eq!(
        std::fs::read(destination.path().join("phase-counts.bin")).unwrap(),
        entries
    );
    assert_eq!(
        std::fs::read(destination.path().join("firmware-counts.bin")).unwrap(),
        firmware_counts
    );
    if let Some(first_empty) = first_empty_id {
        qemu.command(&format!(
            r#"{{"execute":"pmemsave","arguments":{{"val":{},"size":5,"filename":"acpi-cpu-slots.bin"}}}}"#,
            CPU_PROBE_BASE + 3
        ));
        assert_eq!(
            std::fs::read(destination.path().join("acpi-cpu-slots.bin")).unwrap(),
            [first_empty, 0, 1, last_apic_id, last_slot_present]
        );
    }
    qemu.quit();
}

fn multi_processor_bios(
    active_ids: &[u8],
    apic_ids: &[u8],
    first_empty_slot: Option<PcProcessor>,
) -> Vec<u8> {
    const PROBE: u8 = CPU_PROBE_BASE as u8;
    let processor_count = active_ids.len() as u8;
    let slot_count = apic_ids.len() as u8;
    let last_active = *active_ids.last().unwrap();
    #[rustfmt::skip]
    let enter_protected = [
        0xFA, // cli
        0x2E, 0x66, 0x0F, 0x01, 0x16, 0xC0, 0xFF, // lgdtd cs:0xffc0
        0x0F, 0x20, 0xC0, 0x66, 0x83, 0xC8, 1, 0x0F, 0x22, 0xC0, // PE = 1
        0x66, 0xEA, 0x40, 0, 0x0F, 0, 8, 0, // far jump 8:0xf0040
    ];
    #[rustfmt::skip]
    let ap = [
        0xFA, 0x31, 0xC0, 0x8E, 0xD8, // cli; DS = 0
        0x66, 0xB8, 1, 0, 0, 0, 0x0F, 0xA2, // CPUID(1)
        0x66, 0xC1, 0xEB, 24, 0x66, 0x89, 0xDD, // EBX = APIC ID; EBP = EBX
        0x66, 0x81, 0xCD, 0, 0, 0xA1, 0x5C, // distinct EBP for each processor
        0xC6, 0x87, 0, 0x41, 0xA7, // report AP reached its first gate
        0x80, 0x3E, 0x10, 0x41, 1, 0x75, 0xF9,
        0x66, 0xB8, 1, 0, 0, 0, 0x0F, 0xA2, 0x66, 0xC1, 0xEB, 24, // read APIC ID after native resume
        0x66, 0x81, 0xF5, 0, 0, 0, 0xCF, // update EBP during native execution
        0xFE, 0x87, 0x20, 0x41, // count entries into phase two
        0x80, 0x3E, 0x11, 0x41, 1, 0x75, 0xF9,
        0x66, 0xC1, 0xE3, 2, 0x66, 0x89, 0xAF, 0x40, 0x41, // save EBP at 0x4140 + 4 * APIC ID
        0xF4, 0xEB, 0xFD,
    ];
    #[rustfmt::skip]
    let mut bsp = [
        0xFC, 0x66, 0xB8, 0x10, 0, 0x8E, 0xD8, 0x8E, 0xC0, // DS, ES = 16
        0xBE, 0, 4, 0x0F, 0, 0xBF, 0, 0x80, 0, 0, // copy trampoline to 0x8000
        0xB9, ap.len() as u8, 0, 0, 0, 0xF3, 0xA4,
        0xC7, 0x05, 0xF0, 0, 0xE0, 0xFE, 0xFF, 1, 0, 0, // enable LAPIC
        0xC7, 0x05, 0, 3, 0xE0, 0xFE, 0, 0x45, 0x0C, 0, // INIT to all other CPUs
        0xC7, 0x05, 0, 3, 0xE0, 0xFE, 8, 0x46, 0x0C, 0, // SIPI to all other CPUs
    ].to_vec();
    for &id in &active_ids[1..] {
        bsp.extend_from_slice(&[0x80, 0x3D, id, 0x41, 0, 0, 0xA7, 0x75, 0xF7]);
    }
    #[rustfmt::skip]
    bsp.extend_from_slice(&[
        0xBD, 0, 0, 0xA1, 0x5C, // EBP = 0x5ca10000
    ]);
    if let Some(first_empty) = first_empty_slot {
        #[rustfmt::skip]
        bsp.extend_from_slice(&[
            0xBA, 0, 0xAF, 0, 0, 0xB8, first_empty.index() as u8, 0, 0, 0, 0xEF,
            0x83, 0xC2, 5, 0xB0, 3, 0xEE, // select GET_CPU_ID
        ]);
    }
    #[rustfmt::skip]
    bsp.extend_from_slice(&[
        0xB0, b'B', 0xE6, 0xE9,
        0x80, 0x3D, 0x10, 0x41, 0, 0, 1, 0x75, 0xF7,
        0x81, 0xF5, 0, 0, 0, 0xCF, // update EBP
    ]);
    if last_active >= processor_count {
        let absent_id = (0..last_active)
            .find(|id| !active_ids.contains(id))
            .unwrap();
        #[rustfmt::skip]
        bsp.extend_from_slice(&[
            // Send a fixed IPI to an AP whose ID is outside the ordinal range.
            0xC7, 0x05, 0x10, 0x03, 0xE0, 0xFE, 0, 0, 0, last_active,
            0xC7, 0x05, 0x00, 0x03, 0xE0, 0xFE, 0x40, 0, 0, 0,
            // An unassigned address inside the range must not deliver.
            0xC7, 0x05, 0x10, 0x03, 0xE0, 0xFE, 0, 0, 0, absent_id,
            0xC7, 0x05, 0x00, 0x03, 0xE0, 0xFE, 0x41, 0, 0, 0,
        ]);
    }
    if let Some(first_empty) = first_empty_slot.map(|processor| apic_ids[processor.index()]) {
        #[rustfmt::skip]
        bsp.extend_from_slice(&[
            // Write the ICR high/low pair to send a physical IPI to the first empty slot.
            0xC7, 0x05, 0x10, 0x03, 0xE0, 0xFE, 0, 0, 0, first_empty,
            0xC7, 0x05, 0x00, 0x03, 0xE0, 0xFE, 0x40, 0, 0, 0,
            // Send a logical IPI with no matching logical destinations.
            0xC7, 0x05, 0x10, 0x03, 0xE0, 0xFE, 0, 0, 0, 0x80,
            0xC7, 0x05, 0x00, 0x03, 0xE0, 0xFE, 0x40, 0x08, 0, 0,
            0xBA, 8, 0xAF, 0, 0, 0xED, 0xA2, PROBE + 3, 0x41, 0, 0, // report saved empty slot ID
            0x83, 0xEA, 4, 0xEC, 0xA2, PROBE + 4, 0x41, 0, 0, // report empty slot presence
            0x83, 0xEA, 4, 0x31, 0xC0, 0xEF, // select BSP
            0x83, 0xC2, 4, 0xEC, 0xA2, PROBE + 5, 0x41, 0, 0, // report BSP presence
            0x83, 0xEA, 4, 0xB8, slot_count - 1, 0, 0, 0, 0xEF, // select last slot before export
            0x83, 0xC2, 5, 0xB0, 1, 0xEE, // select REPORT_OST_EVENT
            0x83, 0xC2, 3, 0xB8, 0x80, 0, 0, 0, 0xEF, // report source event
            0x83, 0xEA, 3, 0xB0, 2, 0xEE, // select REPORT_OST_STATUS
            0x83, 0xC2, 3, 0xB8, 2, 0, 0, 0, 0xEF, // report event status
            0x83, 0xEA, 3, 0xB0, 3, 0xEE, // leave GET_CPU_ID selected for export
        ]);
    }
    #[rustfmt::skip]
    bsp.extend_from_slice(&[
        0xFE, 0x05, 0x20, 0x41, 0, 0, // count entries into phase two
        0x80, 0x3D, 0x11, 0x41, 0, 0, 1, 0x75, 0xF7,
        0x89, 0x2D, 0x40, 0x41, 0, 0, // save BSP EBP
    ]);
    for &id in &active_ids[1..] {
        bsp.extend_from_slice(&[0x80, 0x3D, 0x43 + 4 * id, 0x41, 0, 0, 0x93, 0x75, 0xF7]);
    }
    if processor_count < slot_count {
        #[rustfmt::skip]
        bsp.extend_from_slice(&[
            0xBA, 5, 0xAF, 0, 0, 0x66, 0xB8, 1, 0, 0x66, 0xEF, // unaligned command write is ignored
            0x83, 0xC2, 3, 0xED, 0xA2, PROBE + 6, 0x41, 0, 0, // report exported slot ID
            0x83, 0xC2, 3, 0xED, 0xA2, PROBE + 7, 0x41, 0, 0, // access from last register byte
        ]);
    }
    #[rustfmt::skip]
    bsp.extend_from_slice(&[
        0xB8, 0x0B, 0, 0, 0, 0xB9, 1, 0, 0, 0, 0x0F, 0xA2, // CPUID(0xb, 1)
        0x88, 0x1D, PROBE, 0x41, 0, 0, // store package logical count
        0x66, 0xBA, 0x10, 0x05, // DX = fw_cfg selector port
        0x66, 0xB8, 5, 0, 0x66, 0xEF, // select FW_CFG_NB_CPUS
        0x42, 0xEC, 0xA2, PROBE + 1, 0x41, 0, 0, // read present CPUs
        0x4A, 0x66, 0xB8, 0x0F, 0, 0x66, 0xEF, // select FW_CFG_MAX_CPUS
        0x42, 0xEC, 0xA2, PROBE + 2, 0x41, 0, 0, // read configured slots
    ]);
    bsp.extend_from_slice(&[0xB0, b'D', 0xE6, 0xE9, 0xF4, 0xEB, 0xFD]);
    let mut bios = pc_test_bios(&enter_protected);
    bios[0x40..0x40 + bsp.len()].copy_from_slice(&bsp);
    bios[0x400..0x400 + ap.len()].copy_from_slice(&ap);
    bios[0xFFD8..0xFFE0].copy_from_slice(&0x00CF_9A00_0000_FFFF_u64.to_le_bytes());
    bios
}

#[test]
fn decodes_and_reencodes_two_qemu_i440fx_processors() {
    let directory = tempfile::tempdir().unwrap();
    let bios = save_two_processor_fixture(
        directory.path(),
        TwoProcessorCheckpoint::Running,
        TWO_SOCKET_OPTIONS,
    );
    let disk = directory.path().join("pc.qcow2");
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();

    let name = SnapshotName::new(SNAPSHOT).unwrap();
    let mut snapshot =
        files::open_snapshot_reader(&disk, SnapshotKey::Name(name), ViewSize::Saved).unwrap();
    let metadata = snapshot.metadata();
    let mut bytes = vec![0; metadata.vm_state_length().bytes() as usize];
    snapshot
        .read_vm_state(VmStateOffset::ZERO, &mut bytes)
        .unwrap();

    let mut scratch = [0; 4096];
    assert!(matches!(
        inspect_pc_checkpoint(bytes.as_slice(), &mut scratch),
        Err(SnapError::Rejected(DecodeFault::Destination(PcStateFault::SectionInstance { section })))
            if section.name().as_bytes() == b"apic" && section.instance().wire() == 1
    ));
    let topology = PcCpuTopology::TwoSockets;
    let inspection =
        inspect_pc_checkpoint_with_cpu_topology(bytes.as_slice(), &mut scratch, topology).unwrap();
    assert_eq!(inspection.status, PcCheckpointInspectionStatus::Complete);
    assert_eq!(inspection.sections.cpu_topology(), topology);
    let bsp = inspection.sections.cpu.as_ref().unwrap();
    let ap = inspection.sections.application_processor.as_ref().unwrap();
    assert_eq!(bsp.body.general[3], 0x1BAD_C0DE);
    assert_eq!(ap.cpu.as_ref().unwrap().body.general[3], 0x0BAD_BEEF);
    let bsp_apic = &inspection.sections.local_apic.as_ref().unwrap().body;
    let ap_apic = &ap.local_apic.as_ref().unwrap().body;
    assert_eq!((bsp_apic.id, ap_apic.id), (0, 1));
    assert_eq!((bsp_apic.base, ap_apic.base), (0xFEE0_0900, 0xFEE0_0800));
    assert!(
        inspection
            .sections
            .pm
            .as_ref()
            .unwrap()
            .cpu_hotplug
            .application_processor
            .is_some()
    );

    let mut probe = Probe {
        decoded: PcCheckpointSections {
            application_processor: Some(Default::default()),
            ..PcCheckpointSections::default()
        },
        ..Probe::default()
    };
    decode(&bytes, &mut probe).unwrap();
    assert_eq!(probe.decoded.cpu_topology(), topology);
    for (name, version) in [(b"apic".as_slice(), 3), (b"cpu_common", 1), (b"cpu", 12)] {
        let instances: Vec<_> = probe
            .sections
            .iter()
            .filter(|section| {
                section.name().as_bytes() == name && section.version().wire() == version
            })
            .map(|section| section.instance().wire())
            .collect();
        assert_eq!(instances, [0, 1]);
    }
    for (section, body) in probe.sections.iter().zip(&probe.bodies) {
        let mut encoded = Vec::new();
        probe
            .decoded
            .write_section(section, &mut encoded, |at, out| read_pio(&bytes, at, out))
            .unwrap();
        assert_eq!(&encoded, &bytes[body.clone()], "{section:?}");
    }

    // QEMU checks each processor body against its instance and loads ACPI
    // slot data in fixed order independently of the CPU section instances.
    probe.decoded.cpu.as_mut().unwrap().body.general[3] = 0x1234_ABCD;
    probe
        .decoded
        .application_processor
        .as_mut()
        .unwrap()
        .cpu
        .as_mut()
        .unwrap()
        .body
        .general[3] = 0x8765_FEDC;
    let cpu_hotplug = &mut probe.decoded.pm.as_mut().unwrap().cpu_hotplug;
    cpu_hotplug.ost_event = AcpiOstEvent::from_wire(1);
    cpu_hotplug
        .application_processor
        .as_mut()
        .unwrap()
        .ost_event = AcpiOstEvent::from_wire(3);
    for (section, body) in probe.sections.iter().zip(probe.bodies) {
        if matches!(section.name().as_bytes(), b"cpu" | b"0000:00:01.3/piix4_pm") {
            let mut encoded = Vec::new();
            probe
                .decoded
                .write_section(section, &mut encoded, |at, out| read_pio(&bytes, at, out))
                .unwrap();
            bytes[body].copy_from_slice(&encoded);
        }
    }

    let destination = tempfile::tempdir().unwrap();
    let disk = destination.path().join("pc.qcow2");
    ata_disk_fixture(&disk, capacity);
    std::fs::write(destination.path().join("bios.bin"), &bios).unwrap();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&disk)
        .unwrap();
    let mut image = WritableImage::open(FileStore::new(file)).unwrap();
    let capture = SnapshotCapture::new(
        SnapshotId::new(b"1").unwrap(),
        name,
        metadata.created(),
        metadata.vm_clock(),
    );
    image
        .create_snapshot_with_state(capture, &mut SavedBytes(&bytes), &mut [0; 4096])
        .unwrap();
    drop(image);

    let mut qemu = Qmp::launch(destination.path(), "pc.qcow2", 32, TWO_SOCKET_OPTIONS);
    qemu.snapshot(SnapshotOperation::Load);
    qemu.snapshot_save_as("reloaded");
    qemu.command(r#"{"execute":"cont"}"#);
    debug_marker(destination.path(), b"CD");
    qemu.quit();

    let key = SnapshotKey::Name(SnapshotName::new(b"reloaded").unwrap());
    let mut snapshot = files::open_snapshot_reader(&disk, key, ViewSize::Saved).unwrap();
    bytes.resize(snapshot.metadata().vm_state_length().bytes() as usize, 0);
    snapshot
        .read_vm_state(VmStateOffset::ZERO, &mut bytes)
        .unwrap();
    let reloaded =
        inspect_pc_checkpoint_with_cpu_topology(bytes.as_slice(), &mut scratch, topology).unwrap();
    assert_eq!(reloaded.status, PcCheckpointInspectionStatus::Complete);
    assert_eq!(
        reloaded.sections.cpu.as_ref().unwrap().body.general[3],
        0x1234_ABCD
    );
    let ap = reloaded.sections.application_processor.as_ref().unwrap();
    assert_eq!(ap.cpu.as_ref().unwrap().body.general[3], 0x8765_FEDC);
    let cpu_hotplug = &reloaded.sections.pm.as_ref().unwrap().cpu_hotplug;
    assert_eq!(cpu_hotplug.ost_event.get(), 1);
    assert_eq!(
        cpu_hotplug
            .application_processor
            .as_ref()
            .unwrap()
            .ost_event
            .get(),
        3
    );
}

fn two_processor_bios(boundary: TwoProcessorCheckpoint) -> Vec<u8> {
    #[rustfmt::skip]
    let enter_protected = [
        0xFA, // cli
        0x2E, 0x66, 0x0F, 0x01, 0x16, 0xC0, 0xFF, // lgdtd cs:0xffc0
        0x0F, 0x20, 0xC0, 0x66, 0x83, 0xC8, 1, 0x0F, 0x22, 0xC0, // PE = 1
        0x66, 0xEA, 0x40, 0, 0x0F, 0, 8, 0, // far jump 8:0xf0040
    ];
    #[rustfmt::skip]
    let ap = [
        0xFA, 0x31, 0xC0, 0x8E, 0xD8, // cli; DS = 0
        0x66, 0xBB, 0xEF, 0xBE, 0xAD, 0x0B, // EBX = 0x0badbeef
        0xB0, b'A', 0xE6, 0xE9,
        0xC6, 0x06, 0, 0x41, 0xA7, // wake BSP polling the byte at 0x4100
        0x80, 0x3E, 3, 0x41, 1, 0x74, 9, // or a host RAM signal
        0x66, 0x81, 0xFB, 0xDC, 0xFE, 0x65, 0x87, 0x75, 0xF0, // wait for new EBX
        0xB8, 0xFF, 0xFF, 0x8E, 0xE0, // FS = 0xffff
        0x64, 0xA0, 0x18, 0x41, 0xA2, 6, 0x41, // record byte at FS:0x4118 (0x104108)
        0x66, 0xB8, 1, 0, 0, 0, 0x0F, 0xA2, // CPUID(1)
        0x66, 0xC1, 0xEB, 24, 0x88, 0x1E, 4, 0x41, // record initial APIC ID
        0x66, 0xBB, 0x44, 0x33, 0x22, 0x11, // new EBX must survive export
        0x80, 0x3E, 3, 0x41, 1, 0x75, 11, // skip the second host gate in the detached fixture
        0xFE, 0x06, 0x0A, 0x41, // count AP entries into phase two
        0x80, 0x3E, 9, 0x41, 1, 0x75, 0xF9, // wait at the second gate
        0x66, 0x81, 0xFB, 0x44, 0x33, 0x22, 0x11, 0x75, 0xF7, // verify EBX
        0x66, 0xB8, 0x0B, 0, 0, 0, 0x66, 0xB9, 1, 0, 0, 0, 0x0F, 0xA2, // CPUID(0xB, 1)
        0x88, 0x1E, 0x0C, 0x41, 0xA2, 0x0D, 0x41, // record logical count and package shift
        0x66, 0xB8, 0x0B, 0, 0, 0, 0x66, 0x31, 0xC9, 0x0F, 0xA2, // CPUID(0xB, 0)
        0x88, 0x1E, 0x0E, 0x41, // record threads per core
        0xB0, b'C', 0xE6, 0xE9,
        0xC6, 0x06, 1, 0x41, 0xA7, // wake BSP polling the byte at 0x4101
        0xF4, 0xEB, 0xFD, // halt
    ];
    #[rustfmt::skip]
    let mut bsp = [
        0xFC, 0x66, 0xB8, 0x10, 0, 0x8E, 0xD8, 0x8E, 0xC0, // DS, ES = 16
        0xB0, 2, 0xE6, 0x92, // open BSP A20
        0xC6, 0x05, 8, 0x41, 0x10, 0, 0xC5, // high byte
        0xC6, 0x05, 8, 0x41, 0, 0, 0x5C, // low byte
        0xBE, 0, 4, 0x0F, 0, 0xBF, 0, 0x80, 0, 0, // copy trampoline from ROM to 0x8000
        0xB9, ap.len() as u8, 0, 0, 0, 0xF3, 0xA4,
        0xC7, 0x05, 0xF0, 0, 0xE0, 0xFE, 0xFF, 1, 0, 0, // enable LAPIC
        0xC7, 0x05, 0x10, 3, 0xE0, 0xFE, 0, 0, 0, 1, // ICR destination APIC ID 1
        0xC7, 0x05, 0, 3, 0xE0, 0xFE, 0, 0x45, 0, 0, // INIT to AP
    ].to_vec();
    if boundary == TwoProcessorCheckpoint::WaitingForSipi {
        #[rustfmt::skip]
        bsp.extend_from_slice(&[
            0xC7, 0x05, 0, 3, 0xE0, 0xFE, 0, 0x85, 0, 0, // INIT level deassert to AP
            0xB0, b'P', 0xE6, 0xE9,
            0x80, 0x3D, 3, 0x41, 0, 0, 1, 0x75, 0xF7, // wait before sending SIPI
        ]);
    }
    #[rustfmt::skip]
    bsp.extend_from_slice(&[
        0xC7, 0x05, 0, 3, 0xE0, 0xFE, 8, 0x46, 0, 0, // SIPI to vector 8
        0x80, 0x3D, 0, 0x41, 0, 0, 0xA7, 0x75, 0xF7, // wait for AP
        0x30, 0xC0, 0xE6, 0x92, // close BSP A20
        0xBB, 0xDE, 0xC0, 0xAD, 0x1B, // EBX = 0x1badc0de
    ]);
    if boundary == TwoProcessorCheckpoint::Running {
        bsp.extend_from_slice(&[0xB0, b'B', 0xE6, 0xE9]);
    }
    #[rustfmt::skip]
    bsp.extend_from_slice(&[
        0x80, 0x3D, 3, 0x41, 0, 0, 1, 0x74, 8, // or a host RAM signal
        0x81, 0xFB, 0xCD, 0xAB, 0x34, 0x12, 0x75, 0xEF, // wait for new EBX
        0xC7, 0x05, 0, 3, 0xE0, 0xFE, 0, 0x85, 0, 0, // record arbitration ID on AP
        0xC7, 0x05, 0x10, 3, 0xE0, 0xFE, 0, 0, 0, 0xFF, // broadcast destination
        0xC7, 0x05, 0, 3, 0xE0, 0xFE, 0x41, 1, 0, 0, // lowest-priority IPI vector 0x41
        0xB9, 0x10, 0, 0, 0, 0x31, 0xC0, 0x31, 0xD2, 0x0F, 0x30, // WRMSR IA32_TSC
        0xA0, 8, 0x41, 0x10, 0, 0xA2, 7, 0x41, 0, 0, // read 0x104108 through closed A20
        0xB8, 1, 0, 0, 0, 0x0F, 0xA2, // CPUID(1)
        0xC1, 0xEB, 24, 0x88, 0x1D, 5, 0x41, 0, 0, // record initial APIC ID
        0xBB, 0x88, 0x77, 0x66, 0x55, // new EBX must survive export
        0x80, 0x3D, 3, 0x41, 0, 0, 1, 0x75, 15, // skip the second gate in the detached fixture
        0xFE, 0x05, 0x0B, 0x41, 0, 0, // count BSP entries into phase two
        0x80, 0x3D, 9, 0x41, 0, 0, 1, 0x75, 0xF7, // wait at the second gate
        0x81, 0xFB, 0x88, 0x77, 0x66, 0x55, 0x75, 0xF8, // verify EBX
        0x80, 0x3D, 1, 0x41, 0, 0, 0xA7, 0x75, 0xF7, // wait for AP
        0xC6, 0x05, 2, 0x41, 0, 0, 0xA7, // signal BSP completion
        0xB0, b'D', 0xE6, 0xE9,
        0xF4, 0xEB, 0xFD, // halt
    ]);
    let mut bios = pc_test_bios(&enter_protected);
    bios[0x40..0x40 + bsp.len()].copy_from_slice(&bsp);
    bios[0x400..0x400 + ap.len()].copy_from_slice(&ap);
    bios[0xFFD8..0xFFE0].copy_from_slice(&0x00CF_9A00_0000_FFFF_u64.to_le_bytes());
    bios
}

#[test]
fn qemu_pc_processor_round_trip_and_resume() {
    let original = tempfile::tempdir().unwrap();
    let firmware = bios();
    let disk_capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let original_disk = original.path().join("pc.qcow2");
    ata_disk_fixture(&original_disk, disk_capacity);
    std::fs::write(original.path().join("bios.bin"), &firmware).unwrap();

    let mut qmp = launch_processor_qemu(original.path());
    qmp.command(r#"{"execute":"cont"}"#);
    debug_marker(original.path(), b"K");
    qmp.powerdown();
    qmp.command(r#"{"execute":"stop"}"#);
    qmp.snapshot(SnapshotOperation::Save);
    qmp.quit();

    let snapshot_name = SnapshotName::new(SNAPSHOT).unwrap();
    let mut snapshot = files::open_snapshot_reader(
        &original_disk,
        SnapshotKey::Name(snapshot_name),
        ViewSize::Saved,
    )
    .unwrap();
    let metadata = snapshot.metadata();
    let mut bytes = vec![0; metadata.vm_state_length().bytes() as usize];
    snapshot
        .read_vm_state(VmStateOffset::ZERO, &mut bytes)
        .unwrap();

    let mut probe = Probe::default();
    decode(&bytes, &mut probe).unwrap();
    assert_eq!(probe.bodies.len(), 30);
    for (section, body) in probe.sections.iter().zip(&probe.bodies) {
        let mut encoded = Vec::new();
        probe
            .decoded
            .write_section(section, &mut encoded, |at, out| read_pio(&bytes, at, out))
            .unwrap();
        assert_eq!(encoded, bytes[body.clone()], "{:?}", section.name());
    }

    let mut scratch = [0; 4096];
    let inspection = inspect_pc_checkpoint(bytes.as_slice(), &mut scratch).unwrap();
    assert_eq!(inspection.status, PcCheckpointInspectionStatus::Complete);
    assert_eq!(inspection.sections.local_apic, probe.decoded.local_apic);
    assert!(inspection.sections.global_state.is_some());

    let section_name_end = probe.bodies[29].start - 2 * size_of::<u32>();
    let section_name = section_name_end - b"globalstate".len()..section_name_end;
    assert_eq!(&bytes[section_name.clone()], b"globalstate");
    bytes[section_name.clone()].copy_from_slice(b"extra-board");
    let inspection = inspect_pc_checkpoint(bytes.as_slice(), &mut scratch).unwrap();
    assert!(matches!(
        inspection.status,
        PcCheckpointInspectionStatus::StoppedAtUnsupportedSection(section)
            if section.name().as_bytes() == b"extra-board"
    ));
    assert!(inspection.sections.cpu.is_some());
    assert!(inspection.sections.global_state.is_none());
    bytes[section_name].copy_from_slice(b"globalstate");

    assert!(matches!(
        inspect_pc_checkpoint(&bytes[..probe.bodies[0].start + 1], &mut scratch),
        Err(SnapError::Stream(StreamError::Truncated { .. }))
    ));

    let apic = probe.decoded.local_apic.unwrap();
    let timers = probe.decoded.timers.unwrap();
    let common = probe.decoded.cpu_common.unwrap();
    let mut cpu = probe.decoded.cpu.unwrap();
    let vapic = probe.decoded.vapic.unwrap();
    let northbridge = probe.decoded.i440fx.unwrap();
    let mut pci_host = probe.decoded.pci_host.unwrap();
    let pci_bus = probe.decoded.pci_bus.unwrap();
    let mut fw_cfg = probe.decoded.fw_cfg.unwrap();
    let [dma_primary, dma_secondary] = probe.decoded.dma;
    let mut dma_primary = dma_primary.unwrap();
    let mut dma_secondary = dma_secondary.unwrap();
    let mut rtc = probe.decoded.rtc.unwrap();
    let mut ide = probe.decoded.ide.unwrap();
    let i2c = probe.decoded.i2c.unwrap();
    let mut pm = probe.decoded.pm.unwrap();
    let piix3 = probe.decoded.piix3.unwrap();
    let [pic_master, pic_slave] = probe.decoded.pic.map(Option::unwrap);
    let ioapic = probe.decoded.ioapic.unwrap();
    let hpet = probe.decoded.hpet.unwrap();
    let pit = probe.decoded.pit.unwrap();
    let speaker = probe.decoded.pc_speaker.unwrap();
    let fdc = probe.decoded.fdc.unwrap();

    assert_eq!(apic.body.base, 0xFEE0_0900);
    assert_eq!(apic.body.timer_expiry, -1);
    assert!(timers.virtual_clock_offset > 0);
    assert_eq!(common.halted, 0);
    assert!(matches!(
        cpu.body.instruction_pointer - QEMU_INITIAL_CODE_SIZE,
        0x8E | 0x95
    ));
    assert_eq!(cpu.body.general[0], 0x1122_004B);
    assert_eq!(cpu.body.general[1], 0x5566_7788);
    assert_eq!(cpu.body.general[3], CPU_VALUE);
    assert_eq!(cpu.body.segments.cs.base, 0x000F_0000);
    assert_eq!(cpu.body.segments.ds.selector, 0x0092);
    assert_eq!(cpu.body.segments.ds.base, 0x0920);
    assert_eq!(cpu.body.a20_mask, !0x0010_0000);
    assert_eq!(cpu.body.floating_point.status, 0x3800);
    assert_eq!(cpu.body.floating_point.st(0).unwrap().significand, 1 << 63);
    assert_eq!(cpu.body.floating_point.st(0).unwrap().sign_exponent, 0x3FFF);
    assert!(cpu.body.floating_point.st(1).is_none());
    assert_eq!(
        cpu.x87_environment.as_ref().unwrap().instruction_pointer,
        0x73 + QEMU_INITIAL_CODE_SIZE
    );
    assert_eq!(cpu.poll_control, Some(0));
    assert_eq!(vapic.mode, VapicMode::Inactive);
    assert_eq!(vapic.rom_state_physical_address, 0);
    assert_eq!(&northbridge.config()[..4], &[0x86, 0x80, 0x37, 0x12]);
    assert_eq!(northbridge.interrupts, [false; 4]);
    assert_eq!(pci_host.config_address, CONFIG_ADDRESS);
    assert_eq!(pci_bus.interrupt_counts, [0; 4]);
    assert_eq!((fw_cfg.entry, fw_cfg.offset), (0, 1));
    assert_eq!(fw_cfg.dma_address, Some(0));
    assert!(fw_cfg.acpi_memory.as_ref().unwrap().table_size > 0);
    assert_eq!(dma_primary.controller, DmaController::EightBit);
    assert_eq!(dma_primary.mask, 0xAF);
    assert!(dma_primary.next_access_high);
    assert_eq!(dma_primary.channels[2].base_address, 0x1234);
    assert_eq!(dma_primary.channels[2].initial_byte_address, 0x1234);
    assert_eq!(dma_primary.channels[2].base_count, 0x35);
    assert_eq!(dma_primary.channels[2].transferred_bytes, 0);
    assert_eq!(dma_primary.channels[2].mode, 0x56);
    assert_eq!(dma_primary.channels[2].page, 0x78);
    assert_eq!(dma_secondary.controller, DmaController::SixteenBit);
    assert_eq!(dma_secondary.mask, 0x5F);
    assert!(!dma_secondary.next_access_high);
    assert_eq!(dma_secondary.channels[1].base_address, 0x2345);
    assert_eq!(dma_secondary.channels[1].initial_byte_address, 0x468A);
    assert_eq!(dma_secondary.channels[1].base_count, 0x43);
    assert_eq!(dma_secondary.channels[1].transferred_bytes, 0);
    assert_eq!(dma_secondary.channels[1].mode, 0x49);
    assert_eq!(dma_secondary.channels[1].page, 0x34);
    assert_eq!(rtc.selected_register(), 0x38);
    assert_eq!(rtc.registers()[0x38], 0x5A);
    let sampled_ns = u64::try_from(timers.virtual_clock_offset).unwrap();
    let rtc_clock = rtc
        .continuation_at(RtcClockInstant::from_nanoseconds(sampled_ns))
        .unwrap();
    assert_eq!(
        rtc_clock.oscillator_epoch.unix_seconds(),
        RTC_INITIAL_SECONDS + (sampled_ns / 1_000_000_000) as i64
    );
    assert_eq!(
        rtc_clock.subsecond,
        Duration::from_nanos(sampled_ns % 1_000_000_000)
    );
    assert!(rtc_clock.update_delay.is_some());
    assert_eq!(&ide.config()[..4], &[0x86, 0x80, 0x10, 0x70]);
    assert_eq!(
        ide.dma[0].descriptor_table_address(),
        BxPhyAddress::new(0x3400)
    );
    assert_eq!(ide.dma[0].status() & 0x60, 0x60);
    assert_eq!(ide.bus[0].selected_drive, IdeUnit::Master);
    assert_eq!(ide.effective_recovery(IdeChannel::Primary), None);
    let compatibility_retry = ide.dma[0].compatibility_retry;
    let mut conflicting_retry = compatibility_retry;
    conflicting_retry.sector += 100;
    conflicting_retry.sector_count += 5;
    let original_error = ide.bus[0].error.replace(IdeBusError {
        flags: 0x10,
        retry: Some(conflicting_retry),
    });
    assert_eq!(
        ide.effective_recovery(IdeChannel::Primary),
        Some(IdeRecovery {
            flags: 0x10,
            sector: compatibility_retry.sector,
            sector_count: compatibility_retry.sector_count,
            unit: compatibility_retry.unit(),
        }),
    );
    ide.bus[0].error = original_error;
    assert_eq!(ide.bus[1].control, 0);
    assert_eq!(ide.bus[1].selected_drive, IdeUnit::Master);
    assert_eq!(ide.drives[0][0].task.sector_count, 1);
    assert_eq!(ide.drives[0][0].task.sector, 2);
    assert_eq!(ide.drives[0][0].task.lba48, 0);
    assert_eq!(&ide.drives[0][0].identify_data().unwrap()[..2], &[0x40, 0]);
    let pio = ide.drives[0][0].pio.as_ref().unwrap();
    assert_eq!(pio.buffer_offset().bytes(), 2);
    assert_eq!(pio.remaining().bytes(), 510);
    let saved_buffer = pio.buffer_position().bytes() as usize;
    assert_eq!(&bytes[saved_buffer..saved_buffer + 512], &ata_sector());

    assert_eq!(i2c.selection(), I2cSelection::Idle);
    assert_eq!(&pm.config()[..4], &[0x86, 0x80, 0x13, 0x71]);
    assert_eq!(pm.interrupts(), [false; 4]);
    assert_eq!(pm.pm_io_base(), Some(IoPort::new(0xB400)));
    assert_eq!(pm.smbus_io_base(), Some(IoPort::new(0xB540)));
    assert_eq!(pm.registers.enable, PmEnable::PWRBTN_EN | PmEnable::RTC_EN);
    assert_eq!(pm.registers.control, PmControl::SCI_EN);
    assert_eq!((pm.apm.control, pm.apm.status), (0xF1, 0x5C));
    assert_eq!(pm.timer.deadline(), None);
    assert!(pm.timer.overflow_threshold.ticks() > 0);
    assert_eq!((pm.gpe.status, pm.gpe.enable), (0, 0x8040));
    assert_eq!(pm.pci_hotplug.bus_selector.get(), 0);
    assert_eq!(pm.pci_hotplug.events.len(), 256);
    assert_eq!(pm.pci_hotplug.events[0].inserted.bits(), 0);
    assert!(
        !pm.pci_hotplug.events[0]
            .eject_requested
            .contains(PciDeviceNumber::ZERO)
    );
    assert_eq!(pm.pci_hotplug.acpi_index.get(), 0);
    assert_eq!(pm.memory_hotplug_selector.get(), 0);
    assert_eq!(pm.cpu_hotplug.selector.get(), 0);
    assert!(!pm.cpu_hotplug.inserting());
    assert!(!pm.cpu_hotplug.removing());
    assert_eq!(pm.smbus.target_address().get(), 0x50);
    assert!(pm.smbus.is_read());
    assert_eq!(pm.smbus.command, 0x37);
    assert_eq!((pm.smbus.data0, pm.smbus.data1), (0x39, 0x45));
    assert_eq!(pm.smbus.index.get(), 2);
    assert_eq!(&pm.smbus.data[..2], &[0x87, 0xBA]);
    assert_eq!(pm.smbus.status, 1);
    assert!(pm.smbus.start_on_status_read());
    assert!(!pm.smbus.reading_i2c_block());
    assert_eq!(&piix3.config()[..4], &[0x86, 0x80, 0, 0x70]);
    assert_eq!(piix3.legacy_pirq_levels, [false; 4]);
    assert!(piix3.reset_type_selected());
    assert_eq!(pic_master.controller(), PicController::Master);
    assert_eq!(pic_slave.controller(), PicController::Slave);
    assert_eq!(pic_slave.input_level(IrqLine(14)), Some(false));
    assert_eq!(pic_slave.input_level(IrqLine(15)), Some(false));
    assert_eq!(pic_slave.input_level(SCI_PIN), Some(true));
    assert_eq!(ioapic.id(), 3);
    assert_eq!(ioapic.register_selector(), 0x22);
    assert_eq!(ioapic.pending(SCI_PIN), Some(true));
    let route = ioapic.route(SCI_PIN).unwrap();
    assert_eq!(route.get_lo_part(), SCI_ROUTE);
    assert!(!route.remote_irr());
    assert!(!hpet.enabled());
    assert_eq!(hpet.counter.ticks(), 0);
    assert_eq!(hpet.comparators[0].compare.ticks(), u64::MAX);
    assert_eq!(hpet.comparators[0].deadline(), None);
    assert_eq!(pit.channels[0].mode(), 3);
    assert_eq!(pit.channels[0].reload_count(), 65_536);
    assert!(pit.irq_enabled());
    assert_eq!(pit.channels[2].mode(), 0);
    assert_eq!(pit.channels[2].reload_count(), 0x6B34);
    let pit_latched = pit.channels[2].latched_count().unwrap();
    assert!(speaker.data_enabled());
    native_pit_resume(
        &pit,
        speaker,
        PitInstant::from_nanoseconds(sampled_ns),
        &ioapic,
    );

    // Change the stopped counter and timer 0 comparator in the real body.
    // QEMU and the native guest below must read those values after restore.
    let hpet_start = probe.bodies[19].start;
    let counter = hpet_start + 16;
    let comparator = hpet_start + 34;
    let mut with_hpet = bytes.clone();
    with_hpet[counter..counter + 8].copy_from_slice(&u64::from(HPET_COUNTER).to_be_bytes());
    with_hpet[comparator..comparator + 8]
        .copy_from_slice(&u64::from(HPET_COMPARATOR).to_be_bytes());
    let mut edited = Probe::default();
    decode(&with_hpet, &mut edited).unwrap();
    let edited_hpet = edited.decoded.hpet.unwrap();
    native_ioapic_resume(&ioapic, &edited_hpet);

    let restored_page = probe.marker_page.as_ref().unwrap();
    assert_eq!(&restored_page[..4], &NONCE.to_le_bytes());
    assert_eq!(&restored_page[4..12], &[0; 8]);
    assert_eq!(&restored_page[0x100..0x102], &ATA_FIRST.to_le_bytes());
    assert_eq!(restored_page[0x104] & 0x60, 0x60);
    assert_eq!(restored_page[0x105] & 0x88, 8);
    assert_eq!(
        restored_page[0x105] & 0x88,
        ide.drives[0][0].task.status & 0x88
    );
    assert_eq!(&restored_page[0x108..0x10C], &0x3400_u32.to_le_bytes());
    let mut interpreter = BxCpuBuilder::new_with_model(qemu64_cpu_model())
        .build()
        .unwrap();
    let smp = rusty_box::params::BxParams::default()
        .with_topology(65, 3, 1)
        .unwrap();
    let unsupported_topology = smp.cpu_topology();
    assert!(matches!(
        interpreter.initialize(smp),
        Err(CpuError::QemuCpuTopology(topology)) if topology == unsupported_topology
    ));
    interpreter.reset(ResetReason::Hardware);
    let apic_base = interpreter.read_msr_for_api(0x1B).unwrap();
    assert_eq!(apic_base, u64::from(apic.body.base));
    assert!(matches!(
        interpreter.write_msr_for_api(0x1B, apic_base | (1 << 10)),
        Err(CpuError::MsrRefused {
            reason: MsrRefusal::InvalidValue,
            ..
        })
    ));
    assert_eq!(interpreter.read_msr_for_api(0x1B).unwrap(), apic_base);
    let flags = cpu.body.flags;
    cpu.body.flags |= 1 << 63;
    assert_eq!(
        cpu.architectural_registers(&apic),
        Err(RegisterImageFault::Rflags(cpu.body.flags))
    );
    cpu.body.flags = flags;
    let registers = cpu.architectural_registers(&apic).unwrap();
    interpreter.import_arch_state(&registers).unwrap();
    let mut ram = vec![0; 0x0010_0000];
    let mut stamps = vec![0; FlatMemory::required_stamps(ram.len())];
    let mut memory = FlatMemory::new(&mut ram, &mut stamps).unwrap();
    let marker_address = BxPhyAddress::new(0x4000);
    memory.write(BxPhyAddress::new(0xF0000), &firmware).unwrap();
    memory.write(marker_address, restored_page).unwrap();
    let mut session = MemorySession::new(&mut interpreter, memory.loan());
    assert_eq!(session.read_register(X86Reg::Rbx).unwrap(), CPU_VALUE);
    assert!(matches!(
        session.run_controlled(100).stop,
        SessionStop::Budget
    ));
    session.write_register(X86Reg::Rbx, REPLACEMENT).unwrap();
    drop(session);
    let mut live = rusty_box::cpu::arch_state::VcpuArchState::default();
    interpreter.export_arch_state(&mut live);
    live.rflags |= 0x3000; // qualify serialization even when TCG has to clear IOPL later
    let mut session = MemorySession::new(&mut interpreter, memory.loan());
    let stop = session.run_controlled(100).stop;
    assert!(
        matches!(stop, SessionStop::Exit(CpuError::IoUnavailable { .. })),
        "{stop:?}"
    );
    let mut native_marker = [0; 12];
    session
        .read_physical(marker_address, &mut native_marker)
        .unwrap();
    assert_eq!(&native_marker[4..6], &1_u16.to_le_bytes());
    assert_eq!(&native_marker[8..], &NONCE.to_le_bytes());

    let mut reencoded: [Vec<u8>; 30] = core::array::from_fn(|_| Vec::new());
    apic.write_body(&mut reencoded[0]).unwrap();
    timers.write_body(&mut reencoded[1]).unwrap();
    common.write_body(&mut reencoded[2]).unwrap();
    cpu.write_body(&mut reencoded[3]).unwrap();
    vapic.write_body(&mut reencoded[4]).unwrap();
    northbridge.write_body(&mut reencoded[5]).unwrap();
    pci_host.write_body(&mut reencoded[6]).unwrap();
    pci_bus.write_body(&mut reencoded[7]).unwrap();
    fw_cfg.write_body(&mut reencoded[8]).unwrap();
    dma_primary.write_body(&mut reencoded[9]).unwrap();
    dma_secondary.write_body(&mut reencoded[10]).unwrap();
    rtc.write_body(&mut reencoded[11]).unwrap();
    ide.write_body(&mut reencoded[12], |at, out| read_pio(&bytes, at, out))
        .unwrap();
    i2c.write_body(&mut reencoded[13]).unwrap();
    pm.write_body(&mut reencoded[14]).unwrap();
    piix3.write_body(&mut reencoded[15]).unwrap();
    pic_master.write_body(&mut reencoded[16]).unwrap();
    pic_slave.write_body(&mut reencoded[17]).unwrap();
    ioapic.write_body(&mut reencoded[18]).unwrap();
    hpet.write_body(&mut reencoded[19]).unwrap();
    pit.write_body(&mut reencoded[20]).unwrap();
    speaker.write_body(&mut reencoded[21]).unwrap();
    fdc.write_body(&mut reencoded[22]).unwrap();
    probe
        .decoded
        .ps2_keyboard
        .unwrap()
        .write_body(&mut reencoded[23])
        .unwrap();
    probe
        .decoded
        .ps2_mouse
        .unwrap()
        .write_body(&mut reencoded[24])
        .unwrap();
    probe
        .decoded
        .pckbd
        .unwrap()
        .write_body(&mut reencoded[25])
        .unwrap();
    probe
        .decoded
        .vmmouse
        .unwrap()
        .write_body(&mut reencoded[26])
        .unwrap();
    probe
        .decoded
        .port92
        .unwrap()
        .write_body(&mut reencoded[27])
        .unwrap();
    probe
        .decoded
        .acpi_build
        .unwrap()
        .write_body(&mut reencoded[28])
        .unwrap();
    probe
        .decoded
        .global_state
        .unwrap()
        .write_body(&mut reencoded[29])
        .unwrap();
    for (body, span) in reencoded.iter().zip(&probe.bodies) {
        assert_eq!(body, &bytes[span.clone()]);
    }

    let version_byte = probe.bodies[11].start - 1;
    bytes[version_byte] = 4;
    assert!(matches!(
        inspect_pc_checkpoint(bytes.as_slice(), &mut scratch),
        Err(SnapError::Rejected(DecodeFault::Destination(PcStateFault::SectionVersion {
            section,
            expected,
        }))) if section.name().as_bytes() == b"mc146818rtc" && expected.wire() == 3
    ));
    let mut invalid = Probe::default();
    assert!(matches!(
        decode_fault(&bytes, &mut invalid),
        DecodeFault::Destination(PcStateFault::SectionVersion { section, expected })
            if section.name().as_bytes() == b"mc146818rtc" && section.version().wire() == 4
                && expected.wire() == 3
    ));
    assert!(invalid.decoded.rtc.is_none());
    bytes[version_byte] = 3;

    let rtc_subsection = b"mc146818rtc/irq_reinject_on_ack_count";
    let mut additional = Vec::new();
    DeviceSubsection::new(rtc_subsection, MigrationSectionVersion::from_wire(1))
        .unwrap()
        .write(&mut additional)
        .unwrap();
    additional.extend_from_slice(&7_u16.to_be_bytes());
    let rtc_end = probe.bodies[11].end;
    let mut with_reinjection = bytes.clone();
    drop(with_reinjection.splice(rtc_end..rtc_end, additional));
    let mut extra_probe = Probe::default();
    decode(&with_reinjection, &mut extra_probe).unwrap();
    let extra_rtc = extra_probe.decoded.rtc.unwrap();
    assert_eq!(extra_rtc.irq_reinject_on_ack_count(), Some(7));
    let mut extra_body = Vec::new();
    extra_rtc.write_body(&mut extra_body).unwrap();
    assert_eq!(extra_body, with_reinjection[extra_probe.bodies[11].clone()]);

    let version_byte = probe.bodies[12].start - 1;
    bytes[version_byte] = 4;
    let mut invalid = Probe::default();
    assert!(matches!(decode_fault(&bytes, &mut invalid),
        DecodeFault::Destination(PcStateFault::SectionVersion { section, expected })
            if section.name().as_bytes() == b"0000:00:01.1/ide" && section.version().wire() == 4
                && expected.wire() == 3));
    assert!(invalid.decoded.ide.is_none());
    bytes[version_byte] = 3;

    let pm_span = probe.bodies[14].clone();
    let version_byte = pm_span.start - 1;
    bytes[version_byte] = 4;
    let mut invalid = Probe::default();
    assert!(matches!(decode_fault(&bytes, &mut invalid),
        DecodeFault::Destination(PcStateFault::SectionVersion { section, expected })
            if section.name().as_bytes() == b"0000:00:01.3/piix4_pm" && section.version().wire() == 4
                && expected.wire() == 3));
    assert!(invalid.decoded.pm.is_none());
    bytes[version_byte] = 3;

    // The timer follows conventional PCI, PM1/APM, and SMBus. The all-ones
    // word is unarmed, while any other value must be signed nonnegative.
    let timer_start = pm_span.start + 276 + 8 + 48;
    let deadline = timer_start..timer_start + 8;
    assert_eq!(&bytes[deadline.clone()], &(-1_i64).to_be_bytes());
    bytes[deadline.clone()].copy_from_slice(&i64::MIN.to_be_bytes());
    let mut invalid = Probe::default();
    assert!(matches!(
        decode_fault(&bytes, &mut invalid),
        DecodeFault::Destination(PcStateFault::PmTimerDeadline { found: i64::MIN })
    ));
    assert!(invalid.decoded.pm.is_none());

    bytes[deadline.clone()].copy_from_slice(&i64::MAX.to_be_bytes());
    let mut armed = Probe::default();
    decode(&bytes, &mut armed).unwrap();
    let armed_timer = armed.decoded.pm.unwrap().timer;
    assert_eq!(
        armed_timer.deadline().unwrap().nanoseconds(),
        i64::MAX as u64
    );
    bytes[deadline].copy_from_slice(&(-1_i64).to_be_bytes());

    let cpu_hotplug = b"piix4_pm/cpuhp";
    let subsection = pm_span.start
        + bytes[pm_span.clone()]
            .windows(cpu_hotplug.len())
            .position(|window| window == cpu_hotplug)
            .unwrap()
        - 2;
    let mut missing = bytes.clone();
    missing.drain(subsection..pm_span.end);
    let mut invalid = Probe::default();
    assert!(matches!(
        decode_fault(&missing, &mut invalid),
        DecodeFault::Destination(PcStateFault::MissingPmSubsection(PmSubsection::CpuHotplug))
    ));

    // QEMU serializes the whole 256-sector I/O buffer and its four guard
    // bytes before the signed cursor. A negative cursor cannot name data.
    let cursor = saved_buffer + 256 * 512 + 4;
    let range = cursor..cursor + 4;
    let original_cursor = bytes[range.clone()].to_vec();
    bytes[range.clone()].copy_from_slice(&(-1_i32).to_be_bytes());
    let mut invalid = Probe::default();
    assert!(matches!(
        decode_fault(&bytes, &mut invalid),
        DecodeFault::Destination(PcStateFault::Ide(IdeFault::PioWindow {
            offset: -1,
            remaining: 510,
        }))
    ));
    assert!(invalid.decoded.ide.is_none());
    bytes[range].copy_from_slice(&original_cursor);

    let cpu_span = probe.bodies[3].clone();
    let version_byte = cpu_span.start - 1;
    bytes[version_byte] = 13;
    let mut invalid = Probe::default();
    assert!(matches!(
        decode_fault(&bytes, &mut invalid),
        DecodeFault::Destination(PcStateFault::SectionVersion { section, expected })
            if section.name().as_bytes() == b"cpu" && section.version().wire() == 13
                && expected.wire() == 12
    ));
    assert!(invalid.decoded.cpu.is_none());
    bytes[version_byte] = 12;

    let x87_name = b"cpu/fpop_ip_dp";
    let x87_name_end = cpu_span.start
        + bytes[cpu_span.clone()]
            .windows(x87_name.len())
            .position(|window| window == x87_name)
            .unwrap()
        + x87_name.len()
        - 1;
    bytes[x87_name_end] = b'x';
    let mut invalid = Probe::default();
    assert!(matches!(
        decode_fault(&bytes, &mut invalid),
        DecodeFault::Destination(PcStateFault::UnsupportedSubsection { subsection })
            if subsection.name().as_bytes() == b"cpu/fpop_ip_dx"
    ));
    assert!(invalid.decoded.cpu.is_none());
    bytes[x87_name_end] = b'p';

    let vapic_mode_byte = probe.bodies[4].end - 17;
    assert_eq!(bytes[vapic_mode_byte], 0);
    bytes[vapic_mode_byte] = 3;
    let mut invalid = Probe::default();
    assert!(matches!(
        decode_fault(&bytes, &mut invalid),
        DecodeFault::Destination(PcStateFault::VapicMode { found: 3 })
    ));
    assert!(invalid.decoded.vapic.is_none());
    bytes[vapic_mode_byte] = 0;

    let device_version_byte = probe.bodies[5].start + 3;
    assert_eq!(bytes[device_version_byte], 2);
    bytes[device_version_byte] = 1;
    let mut invalid = Probe::default();
    assert!(matches!(
        decode_fault(&bytes, &mut invalid),
        DecodeFault::Destination(PcStateFault::PciDeviceVersion { found }) if found.wire() == 1
    ));
    assert!(invalid.decoded.i440fx.is_none());
    bytes[device_version_byte] = 2;

    for (instance, controller) in [DmaController::EightBit, DmaController::SixteenBit]
        .into_iter()
        .enumerate()
    {
        let body_start = probe.bodies[9 + instance].start;
        let version_byte = body_start - 1;
        bytes[version_byte] = 2;
        let mut invalid = Probe::default();
        assert!(matches!(
            decode_fault(&bytes, &mut invalid),
            DecodeFault::Destination(PcStateFault::SectionVersion { section, expected })
                if section.name().as_bytes() == b"dma" && section.instance().wire() == instance as u32
                    && section.version().wire() == 2 && expected.wire() == 1
        ));
        assert!(invalid.decoded.dma[instance].is_none());
        bytes[version_byte] = 1;

        let shift_byte = body_start + 6;
        let original_shift = bytes[shift_byte];
        bytes[shift_byte] = 2;
        let mut invalid = Probe::default();
        assert!(matches!(
            decode_fault(&bytes, &mut invalid),
            DecodeFault::Destination(PcStateFault::DmaAddressShift { controller: found, found: 2 })
                if found == controller
        ));
        assert!(invalid.decoded.dma[instance].is_none());
        bytes[shift_byte] = original_shift;
    }

    cpu.update_architectural_registers(&live).unwrap();
    let projected = cpu.architectural_registers(&apic).unwrap();
    assert_eq!(projected.gprs, live.gprs);
    assert_eq!(projected.rip, live.rip);
    assert_eq!(projected.rflags, live.rflags);
    assert_eq!(cpu.body.flags & 0x3000, 0x3000);
    assert_eq!(cpu.body.hidden_flags & 0x3000, 0);
    assert_eq!(projected.segments, live.segments);
    assert_eq!(projected.fpu.stack, live.fpu.stack);
    assert_eq!(projected.vector, live.vector);
    pci_host.config_address = REPLACEMENT_CONFIG_ADDRESS;
    fw_cfg.offset = 2;
    dma_primary.mask = 0xBF;
    dma_secondary.mask = 0x6F;
    rtc.registers_mut()[0x38] = 0xA5;
    for changed in [3, 6, 8, 9, 10, 11] {
        reencoded[changed].clear();
    }
    cpu.write_body(&mut reencoded[3]).unwrap();
    pci_host.write_body(&mut reencoded[6]).unwrap();
    fw_cfg.write_body(&mut reencoded[8]).unwrap();
    dma_primary.write_body(&mut reencoded[9]).unwrap();
    dma_secondary.write_body(&mut reencoded[10]).unwrap();
    rtc.write_body(&mut reencoded[11]).unwrap();
    // SRST in the second bus body shares its first byte with QEMU's
    // subsection marker. The following byte is the master selector.
    bytes[saved_buffer + 2..saved_buffer + 4].copy_from_slice(&ATA_REPLACEMENT.to_le_bytes());
    let native_ata = native_ata_readback(disk_capacity, &ide, &pic_slave, &bytes);
    assert_eq!(&native_ata[..2], &[0; 2]);
    assert_eq!(&native_ata[2..4], &[ATA_REPLACEMENT as u8, 0]);
    assert_eq!(&native_ata[6..8], &ATA_THIRD.to_le_bytes());
    assert_eq!(native_ata[4] & 0x60, ide.dma[0].status() & 0x60);
    assert_eq!(native_ata[5] & 0x88, ide.drives[0][0].task.status & 0x88);
    assert_eq!(&native_ata[8..12], &0x3400_u32.to_le_bytes());
    assert_eq!(&native_ata[12..14], &ATA_NEXT_SECTOR.to_le_bytes());
    assert_eq!(native_ata[14] & 0x89, 0);
    assert_eq!(&native_ata[15..], &[0, 3]);
    ide.bus[1].control = 0x05;
    reencoded[12].clear();
    ide.write_body(&mut reencoded[12], |at, out| read_pio(&bytes, at, out))
        .unwrap();
    pm.registers.enable = PmEnable::RTC_EN;
    pm.apm.status = 0x6A;
    pm.smbus.command = 0x2D;
    reencoded[14].clear();
    pm.write_body(&mut reencoded[14]).unwrap();
    reencoded[19].clear();
    edited_hpet.write_body(&mut reencoded[19]).unwrap();
    for (body, span) in reencoded.iter().zip(probe.bodies) {
        bytes[span].copy_from_slice(body);
    }
    let mut held_reset = Probe::default();
    decode(&bytes, &mut held_reset).unwrap();
    let held_ide = held_reset.decoded.ide.unwrap();
    assert_eq!(held_ide.bus[1].control, 0x05);
    assert_eq!(held_ide.bus[1].selected_drive, IdeUnit::Master);

    let resumed = tempfile::tempdir().unwrap();
    std::fs::write(resumed.path().join("bios.bin"), firmware).unwrap();
    let resumed_disk = resumed.path().join("pc.qcow2");
    ata_disk_fixture(&resumed_disk, disk_capacity);
    let file: File = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&resumed_disk)
        .unwrap();
    let mut image = WritableImage::open(FileStore::new(file)).unwrap();
    let capture = SnapshotCapture::new(
        SnapshotId::new(b"1").unwrap(),
        snapshot_name,
        metadata.created(),
        metadata.vm_clock(),
    );
    image
        .create_snapshot_with_state(capture, &mut SavedBytes(&bytes), &mut [0; 4096])
        .unwrap();
    drop(image);

    let qemu_img = std::env::var_os("QEMU_IMG").unwrap_or_else(|| "qemu-img".into());
    let check = Command::new(qemu_img)
        .args(["check", "-f", "qcow2"])
        .arg(&resumed_disk)
        .output()
        .unwrap();
    assert!(check.status.success(), "{check:?}");

    let mut qmp = launch_processor_qemu(resumed.path());
    qmp.snapshot(SnapshotOperation::Load);
    qmp.command(r#"{"execute":"pmemsave","arguments":{"val":4275044592,"size":8,"filename":"hpet-counter.bin"}}"#);
    qmp.command(r#"{"execute":"pmemsave","arguments":{"val":4275044616,"size":8,"filename":"hpet-compare.bin"}}"#);
    assert_eq!(
        std::fs::read(resumed.path().join("hpet-counter.bin")).unwrap(),
        u64::from(HPET_COUNTER).to_le_bytes()
    );
    assert_eq!(
        std::fs::read(resumed.path().join("hpet-compare.bin")).unwrap(),
        u64::from(HPET_COMPARATOR).to_le_bytes()
    );
    qmp.command(r#"{"execute":"cont"}"#);
    debug_marker(resumed.path(), b"R");
    qmp.command(r#"{"execute":"stop"}"#);
    qmp.command(
        r#"{"execute":"pmemsave","arguments":{"val":16384,"size":12,"filename":"continued.bin"}}"#,
    );
    qmp.command(
        r#"{"execute":"pmemsave","arguments":{"val":16640,"size":8,"filename":"ata.bin"}}"#,
    );
    qmp.command(
        r#"{"execute":"pmemsave","arguments":{"val":16688,"size":5,"filename":"ata-hob.bin"}}"#,
    );
    qmp.command(r#"{"execute":"pmemsave","arguments":{"val":16672,"size":8,"filename":"pm.bin"}}"#);
    qmp.command(
        r#"{"execute":"pmemsave","arguments":{"val":16736,"size":3,"filename":"pit.bin"}}"#,
    );
    qmp.quit();
    assert_eq!(
        std::fs::read(resumed.path().join("continued.bin")).unwrap(),
        native_marker
    );
    let ata_result = std::fs::read(resumed.path().join("ata.bin")).unwrap();
    assert_eq!(&ata_result[..2], &ATA_FIRST.to_le_bytes());
    assert_eq!(&ata_result[2..4], &[ATA_REPLACEMENT as u8, 0]);
    assert_eq!(&ata_result[6..8], &ATA_THIRD.to_le_bytes());
    assert_eq!(
        std::fs::read(resumed.path().join("ata-hob.bin")).unwrap(),
        ATA_HOB
    );
    let pm_result = std::fs::read(resumed.path().join("pm.bin")).unwrap();
    assert_eq!(pm_result, [0, 4, 1, 0, 0x6A, 0x2D, 1, 2]);
    let pit_result = std::fs::read(resumed.path().join("pit.bin")).unwrap();
    assert_eq!(&pit_result[..2], &pit_latched.to_le_bytes());
    assert_eq!(pit_result[2] & 0x13, 0x02);
}
