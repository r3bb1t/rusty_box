use std::cell::Cell;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, thread};

use rusty_box_aarch64::board::{FLASH_BANK_SIZE, FLASH1_BASE};
use rusty_box_aarch64::bus::{BusFault, PhysAddr, PhysBus, RegOffset, Writes};
use rusty_box_aarch64::cpu::{Reg, Step};
use rusty_box_aarch64::devices::cfi_flash::{CfiFlash, FlashArray};
use rusty_box_aarch64::devices::gicv2::GicV2;
use rusty_box_aarch64::identity::FlashIdentity;
use rusty_box_aarch64::machine::{PowerState, StopReason};
use rusty_box_aarch64::qemu_state::{
    ArmAuxiliaryRam, ArmCheckpointExportFault, ArmFlashRestoreFault, ArmGedFault, ArmGedSection,
    ArmGicFault, ArmGicSection, ArmPciBusSection, ArmPciFault, ArmPciHostSection,
    ArmPciRootSection, ArmResumeInputs, ArmRtcFault, ArmRtcSection, ArmUartFault, ArmUartSection,
    ArmVirtioBlockFault, BlockFeatures, BlockGeometry, BlockProfile, BlockSerial,
    FirmwareAcpiState, FirmwareCatalog, FlashSection, GedEvent, GicCpuField, GuestRam,
    HostedArmInspectionFault, HostedArmResumeFault, QemuArmFlashBank, QemuArmFlashProfile,
    QemuArmMemory, QemuArmResumeProfile, QemuRtcClocks, QemuRtcInstant, QemuVirtGed, QemuVirtPci,
    QemuVirtRtc, QemuVirtUart, QemuVirtioBlock, SplitQueueRestoreFault,
    inspect_arm_checkpoint_with_ram, inspect_arm_checkpoint_with_ram_records,
    inspect_hosted_arm_checkpoint, resume_hosted_arm_checkpoint,
};
use rusty_box_aarch64::snapshot::QueueCapacity;
use rusty_box_aarch64::{
    AccessWidth, CounterRate, Disk, El, GicShape, NoInstrumentation, PriorityBits, SpiCount, SysReg,
};
use rusty_box_bximage::checkpoint::{DiskSlot, MediaIdentity, StateOffset};
use rusty_box_bximage::disk::{DiskAccess, GuestCapacity, GuestOffset, ReadDisk, WriteDisk};
use rusty_box_bximage::files;
use rusty_box_bximage::files::checkpoint::{
    CheckpointId, CheckpointSource, CheckpointStore, CheckpointView, RuntimeCheckpointRequest,
};
use rusty_box_bximage::qcow2::write::{CreateOptions, SnapshotCapture};
use rusty_box_bximage::qcow2::{
    SnapshotId, SnapshotKey, SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds, ViewSize,
    VmClockNanos, VmStateOffset,
};
use rusty_box_core::snap::qemu::firmware::{FirmwareCursor, FirmwareSelector};
use rusty_box_core::snap::qemu::ram::{RamBlockName, RamRecord};
use rusty_box_core::snap::qemu::{
    DeviceSection, DeviceSubsection, MigrationInstanceId, MigrationRecord, MigrationSectionId,
    MigrationSectionVersion, SectionFooters, SectionReader,
};
use rusty_box_core::snap::{BoundedReader, ByteCount, SnapError, StreamOffset};
use rusty_box_core::{ClockHz, InstructionCount, RunBudget, VmClock, VmInstant};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(10);
const GIC_DIST_BASE: u64 = 0x0800_0000;
const GIC_CPU_BASE: u64 = 0x0801_0000;
const UART_BASE: u64 = 0x0900_0000;
const RTC_BASE: u64 = 0x0901_0000;
const GED_BASE: u64 = 0x0908_0000;
const BLOCK_BASE: u64 = 0x0A00_3E00;
const RAM_BASE: u64 = 0x4000_0000;
const ECAM_BASE: u64 = 0x40_1000_0000;
const ECAM_LENGTH: u64 = 0x1000_0000;
const PAGE_SIZE: usize = 4096;
const GUEST_DONE_PC: u64 = 0x278;
const GUEST_IRQ_PC: u64 = 0x280;
const GUEST_ROUNDTRIP_PC: u64 = 0x59C;
const DISK_BYTES: usize = 16 * 1024 * 1024;
const QUEUE_FEATURES: usize = 0x10500;
const QUEUE_AVAILABLE: usize = 0x11000;
const QUEUE_USED: usize = 0x12000;
const RAM_SAMPLE: usize = QUEUE_USED + PAGE_SIZE;
const SECTOR_SIZE: usize = 512;
const FIRST_DATA: u32 = 0x5413;
const SECOND_DATA: u32 = 0xB426;

#[test]
fn a_qemu_single_word_flash_command_can_open_its_buffer_after_restore() {
    let mut bank = CfiFlash::new(FLASH_BANK_SIZE, FlashIdentity::NONE);
    let mut backing = [0xFF; PAGE_SIZE];
    let restored = FlashSection {
        cycle: 2,
        command: 0xE8,
        status: 0x80,
        counter: 0,
        write_buffer: None,
    };
    bank.restore_qemu_commands(&restored).unwrap();
    let missing_buffer = FlashSection {
        cycle: 3,
        ..restored
    };
    assert_eq!(
        bank.restore_qemu_commands(&missing_buffer),
        Err(ArmFlashRestoreFault::BufferedCommandState)
    );
    for value in [0x1234_5678, 0xD0, 0xFF] {
        bank.write(
            FlashArray::Writable(&mut backing),
            RegOffset::new(0),
            AccessWidth::Word,
            value,
        );
    }
    assert_eq!(
        bank.read(&backing, RegOffset::new(0), AccessWidth::Word),
        0x1234_5678
    );
}

struct AnchorBus {
    flash: [u8; PAGE_SIZE],
    flash_vars: [u8; PAGE_SIZE],
    flash_commands: CfiFlash,
    ram: Vec<u8>,
    uart: QemuVirtUart,
    rtc: QemuVirtRtc,
    pci: QemuVirtPci,
    gic: GicV2,
    ged: QemuVirtGed,
    block: QemuVirtioBlock,
    dma: Writes,
    transmitted: Vec<u8>,
}

impl AnchorBus {
    fn rtc_now(clock: VmClock) -> QemuRtcInstant {
        QemuRtcInstant::from_nanos(clock.nanos()).unwrap()
    }

    fn synchronize(&mut self, clock: VmClock) {
        self.rtc.advance_to(Self::rtc_now(clock));
        self.gic.set_line(33, self.uart.irq());
        self.gic.set_line(34, self.rtc.irq());
        self.gic.set_line(79, self.block.irq());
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
                .read(RegOffset::new(offset), width, Self::rtc_now(clock)));
        }
        if let Some(offset) = addr.checked_sub(GED_BASE).filter(|&offset| offset < 4) {
            return self.ged.read(RegOffset::new(offset), width);
        }
        if let Some(offset) = PhysAddr::new(addr).offset_in(FLASH1_BASE, FLASH_BANK_SIZE) {
            return Ok(self.flash_commands.read(&self.flash_vars, offset, width));
        }
        if let Some(offset) = addr
            .checked_sub(BLOCK_BASE)
            .filter(|&offset| offset < 0x200)
        {
            return self.block.read(RegOffset::new(offset), width);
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
            (self.ram.as_slice(), addr - RAM_BASE)
        } else {
            (self.flash.as_slice(), addr)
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
        if let Some(offset) = PhysAddr::new(addr).offset_in(FLASH1_BASE, FLASH_BANK_SIZE) {
            self.flash_commands.write(
                FlashArray::Writable(&mut self.flash_vars),
                offset,
                width,
                value,
            );
            return Ok(());
        }
        if let Some(offset) = addr
            .checked_sub(BLOCK_BASE)
            .filter(|&offset| offset < 0x200)
        {
            let mut ram = GuestRam::new(&mut self.ram);
            self.block
                .write(&mut ram, RegOffset::new(offset), width, value)?;
            self.dma.merge(&ram.written());
            return Ok(());
        }
        if let Some(offset) = addr
            .checked_sub(RAM_BASE)
            .and_then(|offset| usize::try_from(offset).ok())
        {
            let end = offset
                .checked_add(width.bytes() as usize)
                .ok_or(BusFault::Unmapped)?;
            let dst = self.ram.get_mut(offset..end).ok_or(BusFault::Unmapped)?;
            dst.copy_from_slice(&value.to_le_bytes()[..dst.len()]);
            return Ok(());
        }
        let offset = addr
            .checked_sub(RTC_BASE)
            .filter(|&offset| offset < 0x1000)
            .ok_or(BusFault::Unmapped)?;
        let now = Self::rtc_now(clock);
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
                "-global",
                "virtio-mmio.force-legacy=false",
                "-device",
                "virtio-blk-device,drive=carrier,num-queues=1,queue-size=256,fua=off,config-wce=off,discard=off,write-zeroes=off,cyls=32,heads=16,secs=63",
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
    // CHECKPOINT_ACTIVE_UART, CHECKPOINT_ACTIVE_GPEX, CHECKPOINT_ACTIVE_GED
    // and CHECKPOINT_ACTIVE_BLOCK.
    let words: [u32; 333] = [
        0xD288A540, 0xF2A14AE0, 0xD284C6E1, 0xD2A80002, 0x91100042, 0x9100005F, 0xD5184101,
        0xD2A00603, 0xD5181043, 0xD5033FDF, 0x4E080C04, 0xD2A02005, 0xD51B4405, 0xD2A10005,
        0xD51B4425, 0xD2824685, 0xD518D085, 0xD28007E5, 0xD518E105, 0xD2800025, 0xD3440CA5,
        0xD51BE345, 0xD2800025, 0xD51BE325, 0xB9000040, 0xD2A08008, 0x52801D09, 0xB9000109,
        0x52800029, 0xB9000109, 0x52824689, 0x72B579A9, 0xB9000109, 0xD2A1000C, 0xD2A1002D,
        0x5280002E, 0xB900018E, 0xB90001AE, 0x52801FEE, 0xB90005AE, 0x5282040E, 0xB904258E,
        0x5280060E, 0xB901058E, 0x5280020E, 0xB902058E, 0xB9400DAF, 0x5280040E, 0xB902058E,
        0x52A0010E, 0xB90C098E, 0xD2A12006, 0xD2A1202B, 0x52848D10, 0x72A26AF0, 0xB9000970,
        0xB9000570, 0x52800031, 0xB9001171, 0xD2A20013, 0xF2C00813, 0x529FFFF4, 0x79000A74,
        0x528014B4, 0x39003274, 0x52800B54, 0x39010274, 0x94000067, 0x52800E07, 0xB9002CC7,
        0x52800207, 0xB90038C7, 0x52801007, 0xB90030C7, 0x52800927, 0xB90000C7, 0x110004E7,
        0x710164FF, 0x54FFFFA1, 0xB94018C7, 0x3737FFE7, 0xB940004A, 0x6B00015F, 0x54000060,
        0x528007E7, 0xB90000C7, 0x52806027, 0xB90030C7, 0xB94040C7, 0x36200087, 0xB94000C7,
        0xB90000C7, 0x17FFFFFC, 0xB94018C7, 0xB90000C7, 0xB94040C7, 0xB90000C7, 0xB9401972,
        0x340002D2, 0xB9000D7F, 0xB9400172, 0x6B10025F, 0x54000241, 0x52800414, 0xB9028594,
        0x52800494, 0xB90011B4, 0x52800094, 0xB9010594, 0x52800017, 0xD503201F, 0xD50342FF,
        0xD5033FDF, 0x34000017, 0x71008AFF, 0x540000A1, 0xB9401572, 0x35000072, 0x52800A47,
        0x14000002, 0x528007E7, 0xB90000C7, 0x528366D6, 0x72A00116, 0xB9400274, 0x6B16029F,
        0x54000341, 0x79400A74, 0x71141E9F, 0x540002E1, 0x39403274, 0x7102969F, 0x54000281,
        0x39410274, 0x71016A9F, 0x54000221, 0xB9410274, 0x3100069F, 0x540001C1, 0x91402275,
        0xB94002B4, 0x3100069F, 0x54000141, 0xB900027F, 0xB9400274, 0x6B16029F, 0x540000C1,
        0x79000A7F, 0x79400A74, 0x35000074, 0x52800A07, 0x14000002, 0x528007E7, 0xB90000C7,
        0x9400000A, 0x9400004D, 0x52800427, 0xB90000C7, 0x14000000, 0x00000000, 0xB9400DB7,
        0xB9001D71, 0xB90011B7, 0xD69F03E0, 0xD2A12118, 0xB9400307, 0xB90000C7, 0xB9400307,
        0xB90000C7, 0xD65F03C0, 0xD2A14019, 0x91400F39, 0x91380339, 0xD2A8001A, 0x9140435A,
        0x9140075B, 0x9140077C, 0x9104035D, 0xD508781A, 0xD5033FDF, 0xD5387414, 0xF9028B54,
        0xB900733F, 0x52800034, 0xB9007334, 0x52800074, 0xB9007334, 0xB900173F, 0xB9401334,
        0xB9050354, 0x52800034, 0xB9001734, 0xB9401334, 0xB9050754, 0x52800034, 0xB9002734,
        0xB9002334, 0x52800174, 0xB9007334, 0xB900333F, 0xB9403734, 0xB9050B54, 0x52800114,
        0xB9003B34, 0xB900833A, 0xB900933B, 0xB900A33C, 0x52800034, 0xB9004734, 0x91080358,
        0x91100354, 0xF900035D, 0xF9000B58, 0xF9001354, 0x52800214, 0xB9000B54, 0x52800034,
        0x79001B54, 0x79001F54, 0x52804014, 0xB9001B54, 0x52800074, 0x79003B54, 0x52800054,
        0x79003F54, 0x79005B54, 0x52800034, 0xB9002B54, 0x528001F4, 0xB9007334, 0x52800034,
        0x14000040, 0xD5387414, 0xF9428B55, 0xEB15029F, 0x54000BE1, 0xD538C034, 0xB5000BB4,
        0xD538D094, 0xD2824695, 0xEB15029F, 0x54000B21, 0xD53BE014, 0x52959415, 0x72A07735,
        0xEB15029F, 0x54000A81, 0xD53BE334, 0x36000A54, 0x528CF134, 0x72BDE034, 0xB9000514,
        0x52801A14, 0xB9000114, 0x52801FF4, 0xB9000114, 0xB9400114, 0x52824695, 0x72B579B5,
        0x6B15029F, 0x540008C1, 0xB9400514, 0x528CF135, 0x72BDE035, 0x6B15029F, 0x54000821,
        0x528000F4, 0xB9001734, 0xB9401334, 0xB9450755, 0x6B15029F, 0x54000761, 0x52808014,
        0xB9003334, 0xB9403734, 0xB9450B55, 0x6B15029F, 0x540006A1, 0xB9410334, 0x7140229F,
        0x54000641, 0xB9411334, 0x52800415, 0x72A7E215, 0x6B15029F, 0x540005A1, 0xB9411734,
        0x7108029F, 0x54000541, 0xB9406334, 0x36000514, 0x52800034, 0xB9006734, 0x52800054,
        0x14000007, 0x52801FF5, 0x39100355, 0xB9020355, 0xD50332BF, 0x79000774, 0xD50332BF,
        0xB900533F, 0x79400795, 0x6B1402BF, 0x54FFFFC1, 0xD50331BF, 0x39500355, 0x350002F5,
        0xB9420355, 0x7100069F, 0x540000E0, 0x529684D4, 0x6B1402BF, 0x54000221, 0x52800887,
        0xB90000C7, 0xD65F03C0, 0x528A8274, 0x6B1402BF, 0x54000161, 0x52800034, 0xF90007B4,
        0x52801FF5, 0x39100355, 0xB9020355, 0xD50332BF, 0x52800054, 0x79000774, 0xD50332BF,
        0xD65F03C0, 0x528007E7, 0xB90000C7, 0xD65F03C0,
    ];
    words.into_iter().flat_map(u32::to_le_bytes).collect()
}

fn roundtrip_bios() -> Vec<u8> {
    // CHECKPOINT_NATIVE_ROUNDTRIP writes a sector and programs PPI 20 before
    // export, then checks the controller and disk after QEMU loads the snapshot.
    let mut rom = bios();
    let branch = GUEST_DONE_PC as usize;
    rom[branch..branch + 4].copy_from_slice(&0x1400_00AF_u32.to_le_bytes());
    let words: [u32; 61] = [
        0x52800034, 0xB90003B4, 0x52800054, 0xF90007B4, 0x52800034, 0x79003B54, 0xB9006734,
        0x52801FF4, 0x39100354, 0xD50332BF, 0x52800074, 0x79000774, 0xD50332BF, 0xB900533F,
        0x79400795, 0x6B1402BF, 0x54FFFFC1, 0xD50331BF, 0x39500355, 0x350004B5, 0x52804014,
        0xB90C0594, 0x52A00214, 0xB9010194, 0xD50342DF, 0xB9020194, 0xB94C0595, 0x710802BF,
        0x54000381, 0xB9410195, 0x36A00355, 0xB9420195, 0x36A00315, 0xB90003BF, 0xB902035F,
        0x52800074, 0x79003B54, 0x52801FF4, 0x39100354, 0xD50332BF, 0x52800094, 0x79000774,
        0xD50332BF, 0xB900533F, 0x79400795, 0x6B1402BF, 0x54FFFFC1, 0xD50331BF, 0x39500355,
        0x350000F5, 0xB9420354, 0x529684D5, 0x6B15029F, 0x54000061, 0x52800FC7, 0x14000002,
        0x528007E7, 0xB90000C7, 0x37F80040, 0x14000000, 0xD4000002,
    ];
    rom.extend(words.into_iter().flat_map(u32::to_le_bytes));
    rom
}

#[derive(Default)]
struct RoundtripFirmware {
    regions: Vec<(RamBlockName, Vec<u8>)>,
}

impl FirmwareCatalog for RoundtripFirmware {
    type RestoreError = core::convert::Infallible;

    fn restore_acpi(&mut self, _: FirmwareAcpiState) -> Result<(), Self::RestoreError> {
        Ok(())
    }

    fn select(&mut self, _: FirmwareSelector) {}

    fn entry(&self, selector: FirmwareSelector) -> Option<&[u8]> {
        match selector.wire() {
            0 => Some(b"QEMU"),
            1 => Some(&[3, 0, 0, 0]),
            _ => None,
        }
    }

    fn writable_entry(&mut self, _: FirmwareSelector) -> Option<&mut [u8]> {
        None
    }

    fn written(&mut self, _: FirmwareSelector, _: FirmwareCursor, _: ByteCount) {}
}

impl ArmAuxiliaryRam for RoundtripFirmware {
    fn ram_region(&self, name: &RamBlockName) -> Option<&[u8]> {
        self.regions
            .iter()
            .find(|(region, _)| region == name)
            .map(|(_, bytes)| bytes.as_slice())
    }

    fn ram_region_mut(&mut self, name: &RamBlockName) -> Option<&mut [u8]> {
        self.regions
            .iter_mut()
            .find(|(region, _)| region == name)
            .map(|(_, bytes)| bytes.as_mut_slice())
    }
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
fn qemu_arm_snapshot_runs_natively_and_loads_back_into_qemu() {
    let root = Scratch::new();
    let source_dir = root.0.join("source");
    let target_dir = root.0.join("target");
    let checkpoints = root.0.join("checkpoints");
    for path in [&source_dir, &target_dir, &checkpoints] {
        fs::create_dir(path).unwrap();
    }
    let disk = source_dir.join("arm.qcow2");
    let disk_capacity = GuestCapacity::from_bytes(DISK_BYTES as u64).unwrap();
    files::create(&disk, CreateOptions::new(disk_capacity)).unwrap();
    let mut data = [0xA3; SECTOR_SIZE];
    data[..4].copy_from_slice(&FIRST_DATA.to_le_bytes());
    let mut image = files::open_writable_qcow2(&disk).unwrap();
    image.write(GuestOffset::from_bytes(0), &data).unwrap();
    data[..4].copy_from_slice(&SECOND_DATA.to_le_bytes());
    image
        .write(GuestOffset::from_bytes(SECTOR_SIZE as u64), &data)
        .unwrap();
    image.flush().unwrap();
    drop(image);
    let rom = roundtrip_bios();
    fs::write(source_dir.join("bios.bin"), &rom).unwrap();
    fs::write(target_dir.join("bios.bin"), &rom).unwrap();
    let mut qemu = Qmp::launch(&source_dir);
    qemu.command(json!({"execute":"cont"}));
    wait_for_serial(&source_dir, b"IJKLMNOPQRSTUVWX");
    qemu.command(json!({"execute":"stop"}));
    qemu.command(json!({
        "execute":"pmemsave",
        "arguments":{"val":UART_BASE, "size":4, "filename":"uart-dr.bin"},
    }));
    assert_eq!(
        fs::read(source_dir.join("uart-dr.bin")).unwrap(),
        [b'I', 0, 0, 0]
    );
    qemu.power_button();
    qemu.checkpoint("snapshot-save");
    qemu.quit();

    let slot = DiskSlot::new(0);
    let name = SnapshotName::new(b"anchor").unwrap();
    let sources = [CheckpointSource {
        slot,
        medium: MediaIdentity::from_bytes([0xA5; 32]),
        path: &disk,
        access: DiskAccess::ReadWrite,
        view: CheckpointView::Snapshot(SnapshotKey::Name(name)),
    }];
    let capture = |id, nanos| {
        SnapshotCapture::new(
            SnapshotId::new(id).unwrap(),
            name,
            SnapshotTime::new(UnixSeconds::new(0), SubsecondNanos::new(0).unwrap()),
            VmClockNanos::new(nanos),
        )
    };
    let mut scratch = vec![0; 64 * 1024];
    let store = CheckpointStore::open(&checkpoints).unwrap();
    let imported = store
        .import_snapshot(
            CheckpointId::new(1),
            &sources,
            slot,
            capture(b"1", 0),
            &mut scratch,
        )
        .unwrap();
    let mut checkpoint = imported.open(&store, &mut scratch).unwrap();
    assert!(matches!(
        inspect_hosted_arm_checkpoint(&mut checkpoint, &mut [0; 512]),
        Err(HostedArmInspectionFault::Scratch { .. })
    ));
    let report = inspect_hosted_arm_checkpoint(&mut checkpoint, &mut scratch).unwrap();
    assert_eq!(report.disk.slot, slot);
    assert_eq!(report.disk.capacity, disk_capacity);
    assert_eq!(report.disk.access, DiskAccess::ReadWrite);
    let ram_size = report.ram().unwrap().bytes();
    assert_eq!(ram_size, 32 * 1024 * 1024);
    assert_eq!(
        report.flash(QemuArmFlashBank::Boot).unwrap().bytes(),
        FLASH_BANK_SIZE
    );
    assert_eq!(
        report.flash(QemuArmFlashBank::Variables).unwrap().bytes(),
        FLASH_BANK_SIZE
    );
    assert!(report.first_unsupported.is_none());

    let mut catalog = RoundtripFirmware::default();
    let mut advertised = [0; 8];
    let mut set = checkpoint.validate().unwrap().unwrap();
    set.inspect(|state| {
        let reader = BoundedReader::new(
            ByteCount::new(state.length().bytes()),
            |offset: StreamOffset, out: &mut [u8]| {
                state.read(StateOffset::from_bytes(offset.bytes()), out)
            },
        );
        inspect_arm_checkpoint_with_ram_records(reader, &mut scratch, |record| match record {
            RamRecord::Block(block)
                if !matches!(
                    block.name().as_bytes(),
                    b"virt.flash0" | b"virt.flash1" | b"mach-virt.ram"
                ) =>
            {
                catalog
                    .regions
                    .push((*block.name(), vec![0; block.length().bytes() as usize]));
            }
            RamRecord::Page(page)
                if page.name().as_bytes() == b"mach-virt.ram"
                    && page.offset().bytes() == (QUEUE_FEATURES / PAGE_SIZE * PAGE_SIZE) as u64 =>
            {
                let at = QUEUE_FEATURES % PAGE_SIZE;
                advertised.copy_from_slice(&page.data()[at..at + 8]);
            }
            _ => {}
        })
    })
    .unwrap();
    let mut ram = vec![0xA5; ram_size as usize];
    let mut flash0 = vec![0xA5; FLASH_BANK_SIZE as usize];
    let mut flash1 = vec![0xA5; FLASH_BANK_SIZE as usize];
    let inputs = ArmResumeInputs {
        memory: QemuArmMemory {
            ram: &mut ram,
            flash0: &mut flash0,
            flash1: &mut flash1,
        },
        catalog,
        profile: QemuArmResumeProfile {
            counter: CounterRate::new(62_500_000).unwrap(),
            flash: QemuArmFlashProfile::WRITABLE,
            block: BlockProfile {
                serial: BlockSerial::EMPTY,
                host_features: BlockFeatures::from_bits(u64::from_le_bytes(advertised)),
                queue_capacity: QueueCapacity::Present(256_u16.try_into().unwrap()),
                disk_capacity,
                geometry: BlockGeometry {
                    cylinders: 32,
                    heads: 16,
                    sectors_per_track: 63,
                },
            },
        },
    };
    let mut wrong_profile = inputs.profile;
    wrong_profile.block.disk_capacity = GuestCapacity::ZERO;
    let invalid = ArmResumeInputs {
        memory: QemuArmMemory {
            ram: &mut [],
            flash0: &mut [],
            flash1: &mut [],
        },
        catalog: RoundtripFirmware::default(),
        profile: wrong_profile,
    };
    assert!(matches!(
        resume_hosted_arm_checkpoint(
            &mut checkpoint,
            &root.0.join("no-fork-directory"),
            invalid,
            &mut scratch
        ),
        Err(HostedArmResumeFault::BlockProfile(
            ArmVirtioBlockFault::DiskCapacity { .. }
        ))
    ));
    let mut native =
        resume_hosted_arm_checkpoint(&mut checkpoint, &root.0, inputs, &mut scratch).unwrap();
    for _ in 0..512 {
        if native.machine().cpu().pc() == GUEST_ROUNDTRIP_PC {
            break;
        }
        let outcome = native
            .machine_mut()
            .step(RunBudget::Instructions(InstructionCount::new(1)))
            .unwrap();
        assert_eq!(outcome.stop, StopReason::BudgetExhausted);
    }
    assert_eq!(native.machine().cpu().pc(), GUEST_ROUNDTRIP_PC);
    assert_eq!(native.machine().board().ram()[QUEUE_USED + 2], 3);
    assert_eq!(&native.machine().board().ram()[0x10200..0x10400], &data);
    let mut serial = [0; 256];
    let count = native.machine_mut().read_serial(&mut serial).bytes() as usize;
    assert!(serial[..count].ends_with(b"D!"), "{:?}", &serial[..count]);
    let clock = native.machine().clock().now().ticks();
    let id = CheckpointId::new(2);
    let published = store
        .publish_runtime(
            RuntimeCheckpointRequest {
                id,
                carrier: slot,
                snapshot: capture(b"2", clock),
            },
            &mut native,
            &mut scratch,
        )
        .unwrap();
    let identities = [published.bindings()[0].identity()];
    let mut reopened = store
        .open_runtime_checkpoint(id, &identities, &mut scratch)
        .unwrap();
    assert!(reopened.validate().unwrap().is_some());
    let exported_disk = target_dir.join("arm.qcow2");
    reopened
        .export_qcow2_member(slot, &exported_disk, &mut scratch)
        .unwrap();
    let check = Command::new(std::env::var_os("QEMU_IMG").unwrap_or_else(|| "qemu-img".into()))
        .args(["check", "-f", "qcow2"])
        .arg(&exported_disk)
        .output()
        .unwrap();
    assert!(check.status.success(), "{check:?}");
    let mut qemu = Qmp::launch(&target_dir);
    qemu.checkpoint("snapshot-load");
    qemu.command(json!({"execute":"cont"}));
    let serial = wait_for_serial(&target_dir, b"~");
    assert_eq!(serial, b"~");
    qemu.quit();

    // The test firmware calls PSCI if x0 carries a function ID.
    native.machine_mut().reg_write(Reg::X0, 0x8400_0002);
    let outcome = native
        .machine_mut()
        .step(RunBudget::Instructions(InstructionCount::new(1024)))
        .unwrap();
    assert_eq!(outcome.stop, StopReason::ProcessorOff);
    let mut output = Vec::new();
    assert!(matches!(
        native.write_qemu_checkpoint(&mut output, &mut scratch),
        Err(ArmCheckpointExportFault::PowerState(
            PowerState::ProcessorOff
        ))
    ));
    assert!(output.is_empty());

    // A single instruction can issue four byte stores to UARTDR before
    // the machine can yield to drain the serial output.
    let mut serial = [0; 4099];
    let _ = native.machine_mut().read_serial(&mut serial);
    let clock = native.machine().clock();
    native.machine_mut().with_board_mut(|board| {
        for _ in 0..4095 {
            board
                .write(
                    PhysAddr::new(UART_BASE),
                    AccessWidth::Byte,
                    u64::from(b'A'),
                    clock,
                )
                .unwrap();
        }
        for (byte, offset) in b"TAIL".iter().zip(0_u64..) {
            board
                .write(
                    PhysAddr::new(UART_BASE + offset),
                    AccessWidth::Byte,
                    u64::from(*byte),
                    clock,
                )
                .unwrap();
        }
    });
    assert_eq!(
        native.machine_mut().read_serial(&mut serial),
        ByteCount::new(4099)
    );
    assert!(serial[..4095].iter().all(|&byte| byte == b'A'));
    assert_eq!(&serial[4095..], b"TAIL");
}

#[test]
fn arm_checkpoint_from_qmp() {
    let scratch = Scratch::new();
    let directory = &scratch.0;
    let disk = directory.join("arm.qcow2");
    files::create(
        &disk,
        CreateOptions::new(GuestCapacity::from_bytes(DISK_BYTES as u64).unwrap()),
    )
    .unwrap();
    let mut first_sector = [0xA3; SECTOR_SIZE];
    first_sector[..4].copy_from_slice(&FIRST_DATA.to_le_bytes());
    let mut second_sector = [0xB7; SECTOR_SIZE];
    second_sector[..4].copy_from_slice(&SECOND_DATA.to_le_bytes());
    let mut writer = files::open_writable_qcow2(&disk).unwrap();
    writer
        .write(GuestOffset::from_bytes(0), &first_sector)
        .unwrap();
    writer
        .write(GuestOffset::from_bytes(SECTOR_SIZE as u64), &second_sector)
        .unwrap();
    writer.flush().unwrap();
    drop(writer);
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
    let mut ram = vec![0; RAM_SAMPLE];
    let mut ram_pages = [false; RAM_SAMPLE / PAGE_SIZE];
    let mut firmware = None;
    let mut variables = None;
    let inspection = inspect_arm_checkpoint_with_ram(source, &mut [0; PAGE_SIZE], |page| {
        if page.name().as_bytes() == b"mach-virt.ram" && page.offset().bytes() < RAM_SAMPLE as u64 {
            let start = page.offset().bytes() as usize;
            ram[start..start + PAGE_SIZE].copy_from_slice(page.data());
            ram_pages[start / PAGE_SIZE] = true;
        }
        if page.offset().bytes() == 0 {
            match page.name().as_bytes() {
                b"virt.flash0" => {
                    firmware = Some(<[u8; PAGE_SIZE]>::try_from(page.data()).unwrap())
                }
                b"virt.flash1" => {
                    variables = Some(<[u8; PAGE_SIZE]>::try_from(page.data()).unwrap())
                }
                _ => {}
            }
        }
    })
    .unwrap();
    assert_eq!(inspection.first_unsupported, None);
    assert!(ram_pages[0] && ram_pages[0x10] && ram_pages[0x11] && ram_pages[0x12]);
    assert_eq!(inspection.block.queue().last_available.index(), 1);
    assert_eq!(inspection.block.queue().capacity.entries(), 8);
    assert_eq!(
        inspection.block.queue().used_address,
        PhysAddr::new(RAM_BASE + QUEUE_USED as u64)
    );
    assert_eq!(inspection.block.interrupt_status().bits(), 1);
    assert_eq!(
        &ram[QUEUE_AVAILABLE + 2..QUEUE_AVAILABLE + 4],
        &2_u16.to_le_bytes()
    );
    assert_eq!(&ram[QUEUE_USED + 2..QUEUE_USED + 4], &1_u16.to_le_bytes());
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
        (0x130..=0x140).contains(&registers.pc),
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
    let firmware_section = vm_device_section(14, b"fw_cfg", 2);
    let block_section = vm_device_section(15, b"virtio-mmio@000000000a003e00/virtio-blk", 2);
    let acpi_section = section_v1(16, b"virt_acpi_build");
    let global_section = section_v1(17, b"globalstate");
    let mut firmware_body = Vec::new();
    let mut block_body = Vec::new();
    let mut acpi_body = Vec::new();
    let mut global_body = Vec::new();
    inspection.firmware.write(&mut firmware_body).unwrap();
    inspection.block.write_body(&mut block_body).unwrap();
    assert_eq!(&block_body[24..60], &[0; 36]);
    inspection.acpi_build.write(&mut acpi_body).unwrap();
    inspection.global.write(&mut global_body).unwrap();
    for (section, body) in [
        (firmware_section, &firmware_body),
        (block_section, &block_body),
        (acpi_section, &acpi_body),
        (global_section, &global_body),
    ] {
        MigrationRecord::Full(section)
            .write(&mut next_record)
            .unwrap();
        next_record.extend_from_slice(body);
        SectionFooters::Present
            .write(&mut next_record, section.id())
            .unwrap();
    }
    MigrationRecord::End.write(&mut next_record).unwrap();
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
    let mut saved_disk = files::open_snapshot(
        &disk,
        SnapshotKey::Name(SnapshotName::new(b"anchor").unwrap()),
    )
    .unwrap();
    let mut disk_generation = vec![0; DISK_BYTES];
    saved_disk
        .read(GuestOffset::from_bytes(0), &mut disk_generation)
        .unwrap();
    drop(saved_disk);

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
    let continued = wait_for_serial(directory, b"JKLMNOPQRSTUVWX\x90\x00RP\x02\x00D!");
    reload.quit();

    let rtc_origin =
        QemuRtcInstant::from_nanos(u64::try_from(icount.instructions + icount.bias_ns).unwrap())
            .unwrap();
    let rtc_clocks = QemuRtcClocks {
        rtc: rtc_origin,
        virtual_machine: rtc_origin,
    };
    let host_features = BlockFeatures::from_bits(u64::from_le_bytes(
        ram[QUEUE_FEATURES..QUEUE_FEATURES + 8].try_into().unwrap(),
    ));
    let configured_queue = u32::from_le_bytes(
        ram[QUEUE_FEATURES + 8..QUEUE_FEATURES + 12]
            .try_into()
            .unwrap(),
    );
    let profile = BlockProfile {
        serial: BlockSerial::EMPTY,
        host_features,
        queue_capacity: QueueCapacity::Present(
            u16::try_from(configured_queue).unwrap().try_into().unwrap(),
        ),
        disk_capacity: GuestCapacity::from_bytes(DISK_BYTES as u64).unwrap(),
        geometry: BlockGeometry {
            cylinders: 32,
            heads: 16,
            sectors_per_track: 63,
        },
    };
    let mut in_flight = ram.clone();
    in_flight[QUEUE_USED + 2..QUEUE_USED + 4].copy_from_slice(&0_u16.to_le_bytes());
    assert!(matches!(
        inspection.block.restore(
            Disk::memory(disk_generation.clone()),
            &GuestRam::new(&mut in_flight),
            profile
        ),
        Err(ArmVirtioBlockFault::QueueState(
            SplitQueueRestoreFault::InFlight {
                available: 1,
                used: 0
            }
        ))
    ));
    let smaller_queue = QueueCapacity::Present(128_u16.try_into().unwrap());
    assert!(matches!(
        inspection.block.restore(
            Disk::memory(disk_generation.clone()),
            &GuestRam::new(&mut ram),
            BlockProfile { queue_capacity: smaller_queue, ..profile }
        ),
        Err(ArmVirtioBlockFault::QueueTopology(found)) if found == smaller_queue
    ));
    let mut block = inspection
        .block
        .restore(
            Disk::memory(disk_generation),
            &GuestRam::new(&mut ram),
            profile,
        )
        .unwrap();
    // The restored queue must survive a write to QEMU's reserved reset
    // register, even though this transport advertises VIRTIO_F_RING_RESET.
    const QUEUE_READY: RegOffset = RegOffset::new(0x044);
    const WORD: AccessWidth = AccessWidth::Word;
    assert_eq!(block.read(QUEUE_READY, WORD).unwrap(), 1);
    block
        .write(&mut GuestRam::new(&mut ram), RegOffset::new(0x0C0), WORD, 1)
        .unwrap();
    assert_eq!(block.read(QUEUE_READY, WORD).unwrap(), 1);
    assert_eq!(
        block.read(RegOffset::new(0x0B0), WORD).unwrap(),
        u64::from(u32::MAX),
    );
    assert_eq!(
        block
            .read(RegOffset::new(0x0B8), AccessWidth::Dword)
            .unwrap(),
        0
    );
    let mut flash_commands = CfiFlash::new(FLASH_BANK_SIZE, FlashIdentity::NONE);
    flash_commands.restore_qemu_commands(flash).unwrap();
    let flash_vars = variables.unwrap();
    assert_ne!(&flash_vars[..4], &0xABCD_1234_u32.to_le_bytes());
    let mut bus = AnchorBus {
        flash: firmware.unwrap(),
        flash_vars,
        flash_commands,
        ram,
        uart: inspection.uart.restore(),
        rtc: inspection.rtc.restore(rtc_clocks).unwrap(),
        pci: inspection
            .pci_root
            .restore(inspection.pci_host, inspection.pci_bus),
        gic: native,
        ged: inspection.ged.restore(),
        block,
        dma: Writes::NONE,
        transmitted: Vec::new(),
    };
    let vm_clock = VmClock::new(
        VmInstant::from_ticks(rtc_origin.nanos()),
        ClockHz::new(1_000_000_000).unwrap(),
    );
    let mut cpu = inspection
        .cpu
        .project_cortex_a57_el1(
            inspection.execution,
            vm_clock,
            CounterRate::new(62_500_000).unwrap(),
        )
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
    let mut dma_observed = Writes::NONE;
    for _ in 0..256 {
        bus.synchronize(cpu.clock());
        cpu.set_interrupt_lines(bus.gic.irq_out(), bus.gic.fiq_out());
        if cpu.deliver_interrupt().is_some() {
            interrupts += 1;
            assert_eq!(cpu.pc(), GUEST_IRQ_PC);
        }
        let outcome = cpu.step(&mut bus, &mut NoInstrumentation);
        assert_eq!(outcome, Step::Retired);
        let writes = bus.dma.take();
        dma_observed.merge(&writes);
        cpu.account_for_device_writes(writes);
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
    assert_eq!(
        &bus.ram[QUEUE_USED + 2..QUEUE_USED + 4],
        &2_u16.to_le_bytes()
    );
    assert!(bus.block.irq());
    let data = 0x10200;
    assert_eq!(&bus.ram[data..data + SECTOR_SIZE], &second_sector);
    let covers = |start, len| {
        let start = RAM_BASE + start;
        dma_observed
            .spans()
            .iter()
            .any(|span| span.start().get() <= start && span.end().get() >= start + len)
    };
    assert!(covers(data as u64, SECTOR_SIZE as u64));
    assert!(covers(QUEUE_USED as u64 + 2, 2));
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
    vm_device_section(id, name, 1)
}

fn vm_device_section(id: u32, name: &[u8], version: u32) -> DeviceSection {
    DeviceSection::new(
        MigrationSectionId::from_wire(id),
        name,
        MigrationInstanceId::from_wire(0),
        MigrationSectionVersion::from_wire(version),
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
