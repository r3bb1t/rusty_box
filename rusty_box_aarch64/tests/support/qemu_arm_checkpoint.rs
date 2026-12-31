use std::cell::Cell;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, thread};

use rusty_box_aarch64::bus::RegOffset;
use rusty_box_aarch64::devices::gicv2::GicV2;
use rusty_box_aarch64::qemu_state::{
    ArmGicFault, ArmGicSection, GicCpuField, inspect_arm_checkpoint,
};
use rusty_box_aarch64::{AccessWidth, El, GicShape, PriorityBits, SpiCount, SysReg};
use rusty_box_bximage::disk::GuestCapacity;
use rusty_box_bximage::files;
use rusty_box_bximage::qcow2::write::CreateOptions;
use rusty_box_bximage::qcow2::{SnapshotKey, SnapshotName, ViewSize, VmStateOffset};
use rusty_box_core::snap::qemu::{
    DeviceSection, DeviceSubsection, MigrationInstanceId, MigrationRecord, MigrationSectionId,
    MigrationSectionVersion, SectionFooters, SectionReader,
};
use rusty_box_core::snap::{BoundedReader, ByteCount, SnapError, StreamOffset};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(10);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("rb-arm-state-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Qmp {
    child: Child,
    input: ChildStdin,
    output: Receiver<String>,
}

impl Qmp {
    fn launch(directory: &Path) -> Self {
        let binary =
            std::env::var_os("QEMU_SYSTEM_AARCH64").unwrap_or_else(|| "qemu-system-aarch64".into());
        let mut command = Command::new(binary);
        if let Some(data) = std::env::var_os("QEMU_BIOS_DIR") {
            command.arg("-L").arg(data);
        }
        let mut child = command
            .current_dir(directory)
            .args([
                "-machine",
                "virt-11.2,gic-version=2,virtualization=off,secure=off,its=off",
                "-cpu",
                "cortex-a57",
                "-accel",
                "tcg",
                "-smp",
                "1",
                "-m",
                "32M",
                "-bios",
                "bios.bin",
                "-display",
                "none",
                "-serial",
                "file:serial.log",
                "-monitor",
                "none",
                "-net",
                "none",
                "-icount",
                "shift=0,sleep=off",
                "-blockdev",
                "driver=file,node-name=storage,filename=arm.qcow2",
                "-blockdev",
                "driver=qcow2,node-name=carrier,file=storage",
                "-device",
                "virtio-blk-device,drive=carrier",
                "-S",
                "-qmp",
                "stdio",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let pipe = child.stdout.take().unwrap();
        let (sender, output) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut qmp = Self {
            child,
            input,
            output,
        };
        let greeting = qmp.line(Instant::now() + TIMEOUT);
        assert_eq!(
            greeting["QMP"]["version"]["qemu"],
            json!({"major":11, "minor":2, "micro":0})
        );
        qmp.command(json!({"execute":"qmp_capabilities"}));
        qmp
    }

    fn line(&self, deadline: Instant) -> Value {
        serde_json::from_str(
            &self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap(),
        )
        .unwrap()
    }

    fn command(&mut self, command: Value) -> Value {
        writeln!(self.input, "{command}").unwrap();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let reply = self.line(deadline);
            assert!(reply.get("error").is_none(), "{command}: {reply}");
            if let Some(result) = reply.get("return") {
                return result.clone();
            }
        }
    }

    fn checkpoint(&mut self, execute: &str) {
        self.command(json!({
            "execute": execute,
            "arguments": {"job-id":"anchor", "tag":"anchor", "vmstate":"carrier", "devices":["carrier"]},
        }));
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let jobs = self.command(json!({"execute":"query-jobs"}));
            let job = jobs
                .as_array()
                .unwrap()
                .iter()
                .find(|job| job["id"] == "anchor")
                .unwrap();
            if job["status"] == "concluded" {
                assert!(job.get("error").is_none(), "{job}");
                self.command(json!({"execute":"job-dismiss", "arguments":{"id":"anchor"}}));
                return;
            }
            assert!(Instant::now() < deadline, "{execute}: {jobs}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn quit(mut self) {
        self.command(json!({"execute":"quit"}));
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                return;
            }
            assert!(Instant::now() < deadline, "QEMU did not exit after quit");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Qmp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn bios() -> Vec<u8> {
    // qemu_arm_anchor.S with CHECKPOINT_ACTIVE_FLASH and CHECKPOINT_ACTIVE_GIC.
    let words: [u32; 53] = [
        0xD288A540, 0xF2A14AE0, 0xD284C6E1, 0xD2A80002, 0x91100042, 0x9100005F, 0xD5184101,
        0xD2A00603, 0xD5181043, 0xD5033FDF, 0x4E080C04, 0xD2A02005, 0xD51B4405, 0xD2A10005,
        0xD51B4425, 0xD2824685, 0xD518D085, 0xD28007E5, 0xD518E105, 0xD2800025, 0xD3440CA5,
        0xD51BE345, 0xD2800025, 0xD51BE325, 0xB9000040, 0xD2A08008, 0x52801D09, 0xB9000109,
        0x52800029, 0xB9000109, 0x52824689, 0x72B579A9, 0xB9000109, 0xD2A1000C, 0xD2A1002D,
        0x5280002E, 0xB900018E, 0xB90001AE, 0x52801FEE, 0xB90005AE, 0x5282040E, 0xB904258E,
        0x5280060E, 0xB901058E, 0x5280020E, 0xB902058E, 0xB9400DAF, 0x5280040E, 0xB902058E,
        0xD2A12006, 0x52800B07, 0xB90000C7, 0x14000000,
    ];
    words.into_iter().flat_map(u32::to_le_bytes).collect()
}

fn wait_for_anchor(directory: &Path) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let output = fs::read(directory.join("serial.log")).unwrap();
        if !output.is_empty() {
            assert_eq!(output, b"X");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "QEMU guest did not reach the checkpoint"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn arm_checkpoint_from_qmp() {
    let scratch = Scratch::new();
    let directory = &scratch.0;
    let disk = directory.join("arm.qcow2");
    files::create(
        &disk,
        CreateOptions::new(GuestCapacity::from_bytes(16 * 1024 * 1024).unwrap()),
    )
    .unwrap();
    fs::write(directory.join("bios.bin"), bios()).unwrap();
    let mut qmp = Qmp::launch(directory);
    qmp.command(json!({"execute":"cont"}));
    wait_for_anchor(directory);
    qmp.command(json!({"execute":"stop"}));
    qmp.checkpoint("snapshot-save");
    qmp.quit();

    let mut snapshot = files::open_snapshot_reader(
        &disk,
        SnapshotKey::Name(SnapshotName::new(b"anchor").unwrap()),
        ViewSize::Saved,
    )
    .unwrap();
    let length = ByteCount::new(snapshot.metadata().vm_state_length().bytes());
    let end = Cell::new(0);
    let source = BoundedReader::new(length, |offset: StreamOffset, out: &mut [u8]| {
        end.set(offset.bytes() + out.len() as u64);
        snapshot.read_vm_state(VmStateOffset::from_bytes(offset.bytes()), out)
    });
    let inspection = inspect_arm_checkpoint(source, &mut [0; 4096]).unwrap();
    assert_eq!(inspection.first_unsupported.name().as_bytes(), b"pl011");
    assert_eq!(inspection.first_unsupported.version().wire(), 2);
    let icount = inspection.clock.icount.unwrap();
    assert_eq!(icount.bias_ns, 0);
    assert!(icount.instructions > 0);
    assert_eq!(inspection.flash[0].cycle, 0);
    assert!(inspection.flash[0].write_buffer.is_none());
    let flash = &inspection.flash[1];
    assert_eq!(
        (flash.cycle, flash.command, flash.status, flash.counter),
        (2, 0xE8, 0x80, 0)
    );
    let buffer = flash.write_buffer.as_ref().unwrap();
    assert_eq!(buffer.offset, 0);
    assert_eq!(&buffer.bytes[..4], &0xABCD_1234_u32.to_le_bytes());
    assert_eq!(inspection.execution.halted, 0);
    assert_eq!(inspection.execution.interrupt_request, 2);
    let registers = inspection.cpu.registers().unwrap();
    assert_eq!(registers.pc, 0xD0);
    assert_eq!(registers.pstate.el, El::El1);
    assert_eq!(registers.x[0], 0x0A57_452A);
    assert_eq!(registers.x[15], 36);
    assert_eq!(registers.v[4], 0x0A57_452A_0000_0000_0A57_452A);
    assert_eq!(
        inspection.cpu.system_register(SysReg::CNTV_CVAL_EL0),
        Some(1 << 60)
    );
    assert_eq!(inspection.cpu.irq_line_state(), 2);

    let gic = inspection.gic;
    assert_eq!(gic.current_pending(), Some(37));
    assert_eq!(gic.running_priority(), 0x20);
    assert_eq!(gic.interrupt(36).unwrap().active, 1);
    assert_eq!(gic.interrupt(37).unwrap().pending, 1);
    let mut native = GicV2::new();
    assert!(matches!(
        gic.restore_into(&mut native),
        Err(ArmGicFault::NativeShape { .. })
    ));
    native = native.shaped(GicShape {
        spis: SpiCount::new(256).unwrap(),
        priority_bits: PriorityBits::Eight,
    });
    gic.restore_into(&mut native).unwrap();
    assert!(native.irq_out());
    assert_eq!(native.cpu_read(RegOffset::new(0xC), AccessWidth::Word), 37);
    assert!(!native.irq_out());
    native.cpu_write(RegOffset::new(0x10), AccessWidth::Word, 37);
    assert_eq!(
        native.cpu_read(RegOffset::new(0x14), AccessWidth::Word),
        0x20
    );
    native.cpu_write(RegOffset::new(0x10), AccessWidth::Word, 36);
    assert_eq!(
        native.cpu_read(RegOffset::new(0x14), AccessWidth::Word),
        0xFF
    );

    let section = gic_section(0, 12);
    let mut gic_body = Vec::new();
    gic.write_body(&mut gic_body).unwrap();
    assert_eq!(gic_body.len(), 9888);
    let mut next_record = Vec::new();
    SectionFooters::Present
        .write(&mut next_record, section.id())
        .unwrap();
    MigrationRecord::Full(inspection.first_unsupported)
        .write(&mut next_record)
        .unwrap();
    let start = end.get() - (next_record.len() + gic_body.len()) as u64;
    let mut original_body = vec![0; gic_body.len()];
    snapshot
        .read_vm_state(VmStateOffset::from_bytes(start), &mut original_body)
        .unwrap();
    assert_eq!(gic_body, original_body);
    rejects_other_gic_shapes(original_body);
    drop(snapshot);

    let check = Command::new(std::env::var_os("QEMU_IMG").unwrap_or_else(|| "qemu-img".into()))
        .args(["check", "-f", "qcow2"])
        .arg(&disk)
        .output()
        .unwrap();
    assert!(check.status.success(), "{check:?}");
    let mut reload = Qmp::launch(directory);
    reload.checkpoint("snapshot-load");
    reload.quit();
}

fn gic_section(instance: u32, version: u32) -> DeviceSection {
    DeviceSection::new(
        MigrationSectionId::from_wire(7),
        b"arm_gic",
        MigrationInstanceId::from_wire(instance),
        MigrationSectionVersion::from_wire(version),
    )
    .unwrap()
}

fn rejects_other_gic_shapes(mut bytes: Vec<u8>) {
    let section = gic_section(0, 12);
    for wrong in [gic_section(0, 11), gic_section(1, 12)] {
        assert!(matches!(
            ArmGicSection::read(&wrong, &mut SectionReader::new(bytes.as_slice())),
            Err(SnapError::Rejected(ArmGicFault::Section(section))) if section == wrong,
        ));
    }
    // GICC_CTLR for CPU1 follows the distributor and CPU0 control words.
    bytes[11] = 1;
    assert!(matches!(
        ArmGicSection::read(&section, &mut SectionReader::new(bytes.as_slice())),
        Err(SnapError::Rejected(ArmGicFault::CpuField {
            register: GicCpuField::Control,
            cpu: 1,
            value: 1
        })),
    ));
    bytes[11] = 0;
    DeviceSubsection::new(b"arm_gic_virt_state", MigrationSectionVersion::from_wire(1))
        .unwrap()
        .write(&mut bytes)
        .unwrap();
    assert!(matches!(
        ArmGicSection::read(&section, &mut SectionReader::new(bytes.as_slice())),
        Err(SnapError::Rejected(ArmGicFault::Subsection(subsection))) if subsection.name().as_bytes() == b"arm_gic_virt_state",
    ));
}
