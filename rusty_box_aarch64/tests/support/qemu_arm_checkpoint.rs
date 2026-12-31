use std::cell::Cell;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, thread};

use rusty_box_aarch64::bus::{BusFault, PhysAddr, PhysBus, RegOffset};
use rusty_box_aarch64::cpu::Step;
use rusty_box_aarch64::devices::gicv2::GicV2;
use rusty_box_aarch64::qemu_state::{
    ArmGedFault, ArmGedSection, ArmGicFault, ArmGicSection, ArmPciBusSection, ArmPciFault,
    ArmPciHostSection, ArmPciRootSection, ArmRtcFault, ArmRtcSection, ArmUartFault, ArmUartSection,
    GedEvent, GicCpuField, QemuRtcClocks, QemuRtcInstant, QemuVirtGed, QemuVirtPci, QemuVirtRtc,
    QemuVirtUart, inspect_arm_checkpoint_with_ram,
};
use rusty_box_aarch64::{
    AccessWidth, El, GicShape, NoInstrumentation, PriorityBits, SpiCount, SysReg,
};
use rusty_box_bximage::disk::GuestCapacity;
use rusty_box_bximage::files;
use rusty_box_bximage::qcow2::write::CreateOptions;
use rusty_box_bximage::qcow2::{SnapshotKey, SnapshotName, ViewSize, VmStateOffset};
use rusty_box_core::snap::qemu::{
    DeviceSection, DeviceSubsection, MigrationInstanceId, MigrationRecord, MigrationSectionId,
    MigrationSectionVersion, SectionFooters, SectionReader,
};
use rusty_box_core::snap::{BoundedReader, ByteCount, SnapError, StreamOffset};
use rusty_box_core::{ClockHz, VmClock};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(10);
const GIC_DIST_BASE: u64 = 0x0800_0000;
const GIC_CPU_BASE: u64 = 0x0801_0000;
const UART_BASE: u64 = 0x0900_0000;
const RTC_BASE: u64 = 0x0901_0000;
const GED_BASE: u64 = 0x0908_0000;
const RAM_BASE: u64 = 0x4000_0000;
const ECAM_BASE: u64 = 0x40_1000_0000;
const ECAM_LENGTH: u64 = 0x1000_0000;
const PAGE_SIZE: usize = 4096;
const GUEST_DONE_PC: u64 = 0x270;
const GUEST_IRQ_PC: u64 = 0x280;

struct AnchorBus {
    flash: [u8; PAGE_SIZE],
    ram: [u8; PAGE_SIZE],
    uart: QemuVirtUart,
    rtc: QemuVirtRtc,
    rtc_origin: QemuRtcInstant,
    pci: QemuVirtPci,
    gic: GicV2,
    ged: QemuVirtGed,
    transmitted: Vec<u8>,
}

impl AnchorBus {
    fn rtc_now(&self, clock: VmClock) -> QemuRtcInstant {
        QemuRtcInstant::from_nanos(self.rtc_origin.nanos() + clock.nanos()).unwrap()
    }

    fn synchronize(&mut self, clock: VmClock) {
        self.rtc.advance_to(self.rtc_now(clock));
        self.gic.set_line(33, self.uart.irq());
        self.gic.set_line(34, self.rtc.irq());
    }
}

impl PhysBus for AnchorBus {
    fn read(
        &mut self,
        addr: PhysAddr,
        width: AccessWidth,
        clock: VmClock,
    ) -> Result<u64, BusFault> {
        let addr = addr.get();
        if let Some(offset) = addr
            .checked_sub(UART_BASE)
            .filter(|&offset| offset < 0x1000)
        {
            return self.uart.read(RegOffset::new(offset), width);
        }
        if let Some(offset) = addr.checked_sub(RTC_BASE).filter(|&offset| offset < 0x1000) {
            return Ok(self
                .rtc
                .read(RegOffset::new(offset), width, self.rtc_now(clock)));
        }
        if let Some(offset) = addr.checked_sub(GED_BASE).filter(|&offset| offset < 4) {
            return self.ged.read(RegOffset::new(offset), width);
        }
        if let Some(offset) = addr
            .checked_sub(GIC_DIST_BASE)
            .filter(|&offset| offset < 0x1000)
        {
            return Ok(self.gic.dist_read(RegOffset::new(offset), width));
        }
        if let Some(offset) = addr
            .checked_sub(GIC_CPU_BASE)
            .filter(|&offset| offset < 0x1000)
        {
            return Ok(self.gic.cpu_read(RegOffset::new(offset), width));
        }
        if let Some(offset) = addr
            .checked_sub(ECAM_BASE)
            .filter(|&offset| offset < ECAM_LENGTH)
        {
            return Ok(self.pci.read_ecam(RegOffset::new(offset), width));
        }
        let (page, offset) = if addr >= RAM_BASE {
            (&self.ram, addr - RAM_BASE)
        } else {
            (&self.flash, addr)
        };
        let start = usize::try_from(offset).map_err(|_| BusFault::Unmapped)?;
        let output = page
            .get(
                start
                    ..start
                        .checked_add(width.bytes() as usize)
                        .ok_or(BusFault::Unmapped)?,
            )
            .ok_or(BusFault::Unmapped)?;
        let mut bytes = [0; 8];
        bytes[..output.len()].copy_from_slice(output);
        Ok(u64::from_le_bytes(bytes))
    }

    fn write(
        &mut self,
        addr: PhysAddr,
        width: AccessWidth,
        value: u64,
        clock: VmClock,
    ) -> Result<(), BusFault> {
        let addr = addr.get();
        if let Some(offset) = addr
            .checked_sub(UART_BASE)
            .filter(|&offset| offset < 0x1000)
        {
            return self
                .uart
                .write(RegOffset::new(offset), width, value, |byte| {
                    self.transmitted.push(byte)
                });
        }
        if let Some(offset) = addr
            .checked_sub(ECAM_BASE)
            .filter(|&offset| offset < ECAM_LENGTH)
        {
            self.pci.write_ecam(RegOffset::new(offset), width, value);
            return Ok(());
        }
        if let Some(offset) = addr
            .checked_sub(GIC_DIST_BASE)
            .filter(|&offset| offset < 0x1000)
        {
            self.gic.dist_write(RegOffset::new(offset), width, value);
            return Ok(());
        }
        if let Some(offset) = addr
            .checked_sub(GIC_CPU_BASE)
            .filter(|&offset| offset < 0x1000)
        {
            self.gic.cpu_write(RegOffset::new(offset), width, value);
            return Ok(());
        }
        if let Some(offset) = addr.checked_sub(GED_BASE).filter(|&offset| offset < 4) {
            return self.ged.write(RegOffset::new(offset), width, value);
        }
        let offset = addr
            .checked_sub(RTC_BASE)
            .filter(|&offset| offset < 0x1000)
            .ok_or(BusFault::Unmapped)?;
        let now = self.rtc_now(clock);
        self.rtc
            .write(RegOffset::new(offset), width, value, now)
            .unwrap();
        Ok(())
    }
}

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
                "-rtc",
                "clock=vm,base=2000-01-01",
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

    fn power_button(&mut self) {
        writeln!(self.input, "{}", json!({"execute":"system_powerdown"})).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        let mut reply = false;
        let mut event = false;
        while !reply || !event {
            let line = self.line(deadline);
            assert!(line.get("error").is_none(), "{line}");
            reply |= line.get("return").is_some();
            event |= line["event"] == "POWERDOWN";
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
    // qemu_arm_anchor.S with CHECKPOINT_ACTIVE_FLASH, CHECKPOINT_ACTIVE_GIC,
    // CHECKPOINT_ACTIVE_UART, CHECKPOINT_ACTIVE_GPEX and CHECKPOINT_ACTIVE_GED.
    let words: [u32; 170] = [
        0xD288A540, 0xF2A14AE0, 0xD284C6E1, 0xD2A80002, 0x91100042, 0x9100005F, 0xD5184101,
        0xD2A00603, 0xD5181043, 0xD5033FDF, 0x4E080C04, 0xD2A02005, 0xD51B4405, 0xD2A10005,
        0xD51B4425, 0xD2824685, 0xD518D085, 0xD28007E5, 0xD518E105, 0xD2800025, 0xD3440CA5,
        0xD51BE345, 0xD2800025, 0xD51BE325, 0xB9000040, 0xD2A08008, 0x52801D09, 0xB9000109,
        0x52800029, 0xB9000109, 0x52824689, 0x72B579A9, 0xB9000109, 0xD2A1000C, 0xD2A1002D,
        0x5280002E, 0xB900018E, 0xB90001AE, 0x52801FEE, 0xB90005AE, 0x5282040E, 0xB904258E,
        0x5280060E, 0xB901058E, 0x5280020E, 0xB902058E, 0xB9400DAF, 0x5280040E, 0xB902058E,
        0x52A0010E, 0xB90C098E, 0xD2A12006, 0xD2A1202B, 0x52848D10, 0x72A26AF0, 0xB9000970,
        0xB9000570, 0x52800031, 0xB9001171, 0xD2A20013, 0xF2C00813, 0x529FFFF4, 0x79000A74,
        0x528014B4, 0x39003274, 0x52800B54, 0x39010274, 0x52800E07, 0xB9002CC7, 0x52800207,
        0xB90038C7, 0x52801007, 0xB90030C7, 0x52800927, 0xB90000C7, 0x110004E7, 0x710164FF,
        0x54FFFFA1, 0xB94018C7, 0x3737FFE7, 0xB940004A, 0x6B00015F, 0x54000060, 0x528007E7,
        0xB90000C7, 0x52806027, 0xB90030C7, 0xB94040C7, 0x36200087, 0xB94000C7, 0xB90000C7,
        0x17FFFFFC, 0xB94018C7, 0xB90000C7, 0xB94040C7, 0xB90000C7, 0xB9401972, 0x340002D2,
        0xB9000D7F, 0xB9400172, 0x6B10025F, 0x54000241, 0x52800414, 0xB9028594, 0x52800494,
        0xB90011B4, 0x52800094, 0xB9010594, 0x52800017, 0xD518C01F, 0xD50342FF, 0xD5033FDF,
        0x34000017, 0x71008AFF, 0x540000A1, 0xB9401572, 0x35000072, 0x52800A47, 0x14000002,
        0x528007E7, 0xB90000C7, 0x528366D6, 0x72A00116, 0xB9400274, 0x6B16029F, 0x54000341,
        0x79400A74, 0x71141E9F, 0x540002E1, 0x39403274, 0x7102969F, 0x54000281, 0x39410274,
        0x71016A9F, 0x54000221, 0xB9410274, 0x3100069F, 0x540001C1, 0x91402275, 0xB94002B4,
        0x3100069F, 0x54000141, 0xB900027F, 0xB9400274, 0x6B16029F, 0x540000C1, 0x79000A7F,
        0x79400A74, 0x35000074, 0x52800A07, 0x14000002, 0x528007E7, 0xB90000C7, 0x9400000B,
        0x52800427, 0xB90000C7, 0x14000000, 0x00000000, 0x00000000, 0x00000000, 0xB9400DB7,
        0xB9001D71, 0xB90011B7, 0xD69F03E0, 0xD2A12118, 0xB9400307, 0xB90000C7, 0xB9400307,
        0xB90000C7, 0xD65F03C0,
    ];
    words.into_iter().flat_map(u32::to_le_bytes).collect()
}

fn wait_for_serial(directory: &Path, expected: &[u8]) -> Vec<u8> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let output = fs::read(directory.join("serial.log")).unwrap();
        if output.len() >= expected.len() {
            assert_eq!(output, expected);
            return output;
        }
        assert!(
            expected.starts_with(&output),
            "unexpected serial output: {output:?}"
        );
        assert!(
            Instant::now() < deadline,
            "QEMU guest did not reach serial marker {expected:?}; observed {output:?}"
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
    let anchor = wait_for_serial(directory, b"IJKLMNOPQRSTUVWX");
    qmp.command(json!({"execute":"stop"}));
    qmp.power_button();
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
    let mut ram = None;
    let mut firmware = None;
    let inspection = inspect_arm_checkpoint_with_ram(source, &mut [0; PAGE_SIZE], |page| {
        if page.offset().bytes() == 0 {
            match page.name().as_bytes() {
                b"mach-virt.ram" => ram = Some(<[u8; PAGE_SIZE]>::try_from(page.data()).unwrap()),
                b"virt.flash0" => {
                    firmware = Some(<[u8; PAGE_SIZE]>::try_from(page.data()).unwrap())
                }
                _ => {}
            }
        }
    })
    .unwrap();
    assert_eq!(inspection.first_unsupported.name().as_bytes(), b"fw_cfg");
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
    assert!(
        (0x12C..=0x13C).contains(&registers.pc),
        "{:#x}",
        registers.pc
    );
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
    assert_ne!(gic.interrupt(34).unwrap().level, 0);
    assert_eq!(gic.interrupt(41).unwrap().pending, 1);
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
    assert!(!native.fiq_out());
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
    gic.restore_into(&mut native).unwrap();

    let section = gic_section(0, 12);
    let mut gic_body = Vec::new();
    gic.write_body(&mut gic_body).unwrap();
    assert_eq!(gic_body.len(), 9888);
    let mut next_record = Vec::new();
    SectionFooters::Present
        .write(&mut next_record, section.id())
        .unwrap();
    let uart_section = uart_section();
    MigrationRecord::Full(uart_section)
        .write(&mut next_record)
        .unwrap();
    let mut uart_body = Vec::new();
    inspection.uart.write_body(&mut uart_body).unwrap();
    next_record.extend_from_slice(&uart_body);
    SectionFooters::Present
        .write(&mut next_record, uart_section.id())
        .unwrap();
    let rtc_section = rtc_section();
    MigrationRecord::Full(rtc_section)
        .write(&mut next_record)
        .unwrap();
    let mut rtc_body = Vec::new();
    inspection.rtc.write_body(&mut rtc_body).unwrap();
    next_record.extend_from_slice(&rtc_body);
    SectionFooters::Present
        .write(&mut next_record, rtc_section.id())
        .unwrap();
    let root_section = section_v1(10, b"0000:00:00.0/gpex_root");
    let host_section = section_v1(11, b"PCIHost");
    let bus_section = section_v1(12, b"PCIBUS");
    let ged_section = section_v1(13, b"acpi-ged");
    let mut root_body = Vec::new();
    let mut host_body = Vec::new();
    let mut bus_body = Vec::new();
    let mut ged_body = Vec::new();
    inspection.pci_root.write_body(&mut root_body).unwrap();
    inspection.pci_host.write_body(&mut host_body).unwrap();
    inspection.pci_bus.write_body(&mut bus_body).unwrap();
    inspection.ged.write_body(&mut ged_body).unwrap();
    for (section, body) in [
        (root_section, &root_body),
        (host_section, &host_body),
        (bus_section, &bus_body),
        (ged_section, &ged_body),
    ] {
        MigrationRecord::Full(section)
            .write(&mut next_record)
            .unwrap();
        next_record.extend_from_slice(body);
        SectionFooters::Present
            .write(&mut next_record, section.id())
            .unwrap();
    }
    MigrationRecord::Full(inspection.first_unsupported)
        .write(&mut next_record)
        .unwrap();
    let start = end.get() - (next_record.len() + gic_body.len()) as u64;
    let mut original_body = vec![0; gic_body.len() + next_record.len()];
    snapshot
        .read_vm_state(VmStateOffset::from_bytes(start), &mut original_body)
        .unwrap();
    let (original_gic, original_devices_and_boundary) = original_body.split_at(gic_body.len());
    assert_eq!(gic_body, original_gic);
    assert_eq!(next_record, original_devices_and_boundary);
    rejects_other_gic_shapes(original_gic.to_vec());
    rejects_other_uart_shapes(uart_section, uart_body);
    rejects_other_rtc_shapes(rtc_section, rtc_body);
    root_body[4] ^= 0xFF;
    assert!(matches!(
        ArmPciRootSection::read(&root_section, &mut SectionReader::new(root_body.as_slice())),
        Err(SnapError::Rejected(ArmPciFault::RootHeader { register, .. })) if register == RegOffset::new(0)
    ));
    host_body[3] = 1;
    assert!(matches!(
        ArmPciHostSection::read(&host_section, &mut SectionReader::new(host_body.as_slice())),
        Err(SnapError::Rejected(ArmPciFault::HostConfigLatch(1)))
    ));
    bus_body[7] = 1;
    assert!(matches!(
        ArmPciBusSection::read(&bus_section, &mut SectionReader::new(bus_body.as_slice())),
        Err(SnapError::Rejected(ArmPciFault::BusInterruptCount {
            pin: 0,
            count: 1
        }))
    ));
    ged_body[3] = 1;
    assert!(matches!(
        ArmGedSection::read(&ged_section, &mut SectionReader::new(ged_body.as_slice())),
        Err(SnapError::Rejected(ArmGedFault::EventSelector(1)))
    ));
    drop(snapshot);

    let check = Command::new(std::env::var_os("QEMU_IMG").unwrap_or_else(|| "qemu-img".into()))
        .args(["check", "-f", "qcow2"])
        .arg(&disk)
        .output()
        .unwrap();
    assert!(check.status.success(), "{check:?}");
    let mut reload = Qmp::launch(directory);
    reload.checkpoint("snapshot-load");
    reload.command(json!({"execute":"pmemsave", "arguments":{"val":0x900_0000, "size":4, "filename":"uart-dr.bin"}}));
    assert_eq!(
        fs::read(directory.join("uart-dr.bin")).unwrap(),
        [anchor[0], 0, 0, 0]
    );
    reload.command(json!({"execute":"cont"}));
    let continued = wait_for_serial(directory, b"JKLMNOPQRSTUVWX\x90\x00RP\x02\x00!");
    reload.quit();

    let rtc_origin =
        QemuRtcInstant::from_nanos(u64::try_from(icount.instructions + icount.bias_ns).unwrap())
            .unwrap();
    let rtc_clocks = QemuRtcClocks {
        rtc: rtc_origin,
        virtual_machine: rtc_origin,
    };
    let mut bus = AnchorBus {
        flash: firmware.unwrap(),
        ram: ram.unwrap(),
        uart: inspection.uart.restore(),
        rtc: inspection.rtc.restore(rtc_clocks).unwrap(),
        rtc_origin,
        pci: inspection
            .pci_root
            .restore(inspection.pci_host, inspection.pci_bus),
        gic: native,
        ged: inspection.ged.restore(),
        transmitted: Vec::new(),
    };
    let mut cpu = registers
        .cortex_a57_core(ClockHz::new(1_000_000_000).unwrap())
        .unwrap();
    assert!(bus.uart.irq());
    assert!(bus.rtc.irq());
    assert_eq!(bus.rtc.capture(rtc_clocks), inspection.rtc);
    assert_eq!(bus.pci.capture_root(), inspection.pci_root);
    for (offset, width) in [
        (u64::MAX, AccessWidth::Dword),
        (0xFFC, AccessWidth::Dword),
        (1, AccessWidth::Word),
    ] {
        let offset = RegOffset::new(offset);
        assert_eq!(bus.uart.read(offset, width), Err(BusFault::Unmapped));
        assert_eq!(
            bus.uart.write(offset, width, 0, |_| panic!(
                "rejected UART write transmitted a byte"
            )),
            Err(BusFault::Unmapped)
        );
    }
    assert_eq!(
        bus.uart.read(RegOffset::new(0), AccessWidth::Word),
        Ok(u64::from(anchor[0]))
    );
    let mut interrupts = 0;
    for _ in 0..192 {
        bus.synchronize(cpu.clock());
        cpu.set_interrupt_lines(bus.gic.irq_out(), bus.gic.fiq_out());
        if cpu.deliver_interrupt().is_some() {
            interrupts += 1;
            assert_eq!(cpu.pc(), GUEST_IRQ_PC);
        }
        let outcome = cpu.step(&mut bus, &mut NoInstrumentation);
        assert_eq!(outcome, Step::Retired);
        if cpu.pc() == GUEST_DONE_PC {
            break;
        }
    }
    assert_eq!(cpu.pc(), GUEST_DONE_PC);
    assert_eq!(cpu.xreg(10), 0x0A57_452A);
    assert_eq!(cpu.xreg(23), 34);
    assert_eq!(interrupts, 1);
    assert!(!bus.uart.irq());
    assert!(!bus.rtc.irq());
    assert_ne!(bus.pci.capture_root(), inspection.pci_root);
    assert_ne!(bus.ged.capture(), inspection.ged);
    assert_eq!(bus.transmitted, continued);
    rtc_alarm_uses_the_fractional_clock_phase(bus.rtc);
    let mut pulses = 0;
    bus.ged.post(GedEvent::PowerButton, || pulses += 1);
    bus.ged.post(GedEvent::HardwareError, || pulses += 1);
    assert_eq!(
        bus.ged.read(RegOffset::new(0), AccessWidth::Byte),
        Err(BusFault::Unmapped)
    );
    assert_eq!(bus.ged.read(RegOffset::new(0), AccessWidth::Word), Ok(0x22));
    assert_eq!(pulses, 2);
}

fn section_v1(id: u32, name: &[u8]) -> DeviceSection {
    DeviceSection::new(
        MigrationSectionId::from_wire(id),
        name,
        MigrationInstanceId::from_wire(0),
        MigrationSectionVersion::from_wire(1),
    )
    .unwrap()
}

fn rtc_section() -> DeviceSection {
    DeviceSection::new(
        MigrationSectionId::from_wire(9),
        b"pl031",
        MigrationInstanceId::from_wire(0),
        MigrationSectionVersion::from_wire(1),
    )
    .unwrap()
}

fn rejects_other_rtc_shapes(section: DeviceSection, mut bytes: Vec<u8>) {
    bytes[16..20].copy_from_slice(&2_u32.to_be_bytes());
    assert!(matches!(
        ArmRtcSection::read(&section, &mut SectionReader::new(bytes.as_slice())),
        Err(SnapError::Rejected(ArmRtcFault::InvalidInterruptState {
            mask: 2,
            pending: 1
        })),
    ));
}

fn rtc_alarm_uses_the_fractional_clock_phase(mut rtc: QemuVirtRtc) {
    let now = QemuRtcInstant::from_nanos(5_750_000_000).unwrap();
    let deadline = QemuRtcInstant::from_nanos(6_750_000_000).unwrap();
    let current = rtc.read(RegOffset::new(0), AccessWidth::Word, now);
    rtc.write(RegOffset::new(4), AccessWidth::Word, current + 1, now)
        .unwrap();
    assert_eq!(rtc.deadline(), Some(deadline));
    rtc.advance_to(QemuRtcInstant::from_nanos(deadline.nanos() - 1).unwrap());
    assert!(!rtc.irq());
    rtc.advance_to(deadline);
    assert!(rtc.irq());
    rtc.write(RegOffset::new(0x1C), AccessWidth::Word, 1, deadline)
        .unwrap();
    assert!(!rtc.irq());
    assert_eq!(rtc.deadline(), None);
}

fn uart_section() -> DeviceSection {
    DeviceSection::new(
        MigrationSectionId::from_wire(8),
        b"pl011",
        MigrationInstanceId::from_wire(0),
        MigrationSectionVersion::from_wire(2),
    )
    .unwrap()
}

fn rejects_other_uart_shapes(section: DeviceSection, mut bytes: Vec<u8>) {
    let wrong = DeviceSection::new(
        section.id(),
        b"pl011",
        MigrationInstanceId::from_wire(1),
        section.version(),
    )
    .unwrap();
    assert!(matches!(
        ArmUartSection::read(&wrong, &mut SectionReader::new(bytes.as_slice())),
        Err(SnapError::Rejected(ArmUartFault::Section(section))) if section == wrong,
    ));
    // vmstate_pl011's signed read_pos follows the 16-word FIFO and divisors.
    bytes[112..116].copy_from_slice(&(-1_i32).to_be_bytes());
    assert!(matches!(
        ArmUartSection::read(&section, &mut SectionReader::new(bytes.as_slice())),
        Err(SnapError::Rejected(ArmUartFault::FifoPosition(u32::MAX))),
    ));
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
