#![cfg(all(feature = "qemu-interop", feature = "qemu-state"))]

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use std::{fs, thread};

use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::{CpuSetupMode, X86Reg};
use rusty_box::emulator::{EmulatorConfig, InstructionCount, MachineBuilder, RunBudget};
use rusty_box::qemu_state::{
    LocalApicRestoreFault, LocalApicState, PcCheckpointSections, PcStateFault, qemu64_cpu_model,
};
use rusty_box::snapshot::{LapicSnapshotFault, PcSnapshotFault};
use rusty_box_bximage::disk::GuestCapacity;
use rusty_box_bximage::files;
use rusty_box_bximage::qcow2::write::CreateOptions;
use rusty_box_bximage::qcow2::{SnapshotKey, SnapshotName, ViewSize, VmStateOffset};
use rusty_box_core::snap::qemu::configuration::MachineProfile;
use rusty_box_core::snap::qemu::ram::{RamBlock, RamPage};
use rusty_box_core::snap::qemu::{
    CheckpointInventory, CheckpointSink, DecodeFault, DecodeOptions, DeviceSection, SectionReader,
    decode_checkpoint,
};
use rusty_box_core::snap::{BoundedReader, ByteCount, SnapError, SnapRead, StreamOffset};

const TIMEOUT: Duration = Duration::from_secs(10);

#[test]
fn pinned_qemu_local_apic_interrupts_resume_in_native_processor() {
    let directory = tempfile::tempdir().unwrap();
    let saved = qemu_checkpoint(directory.path());
    assert_eq!(saved.body.in_service[2], 1 << 16); // vector 0x50
    assert_eq!(saved.body.interrupt_request[1], 1 << 21); // vector 0x35
    assert_eq!(saved.body.interrupt_request[2], 1 << 31); // vector 0x5F
    assert_eq!(saved.body.interrupt_request[3], 1 << 16); // vector 0x70
    assert_eq!(saved.body.trigger_mode[3], 1 << 16);
    assert_eq!(saved.body.task_priority, 0x35);

    thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || native_resume(saved))
        .unwrap()
        .join()
        .unwrap();
}

fn qemu_checkpoint(directory: &Path) -> LocalApicState {
    let disk = directory.join("apic.qcow2");
    files::create(
        &disk,
        CreateOptions::new(GuestCapacity::from_bytes(4 * 1024 * 1024).unwrap()),
    )
    .unwrap();
    fs::write(directory.join("bios.bin"), bios()).unwrap();
    let mut qemu = Qmp::launch(directory);
    qemu.call(r#"{"execute":"cont"}"#);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if fs::read(directory.join("debug")).unwrap() == b"A" {
            break;
        }
        assert!(Instant::now() < deadline, "QEMU did not enter the ISR");
        thread::sleep(Duration::from_millis(10));
    }
    qemu.call(r#"{"execute":"stop"}"#);
    qemu.call(
        r#"{"execute":"snapshot-save","arguments":{"job-id":"anchor","tag":"anchor","vmstate":"carrier","devices":["carrier"]}}"#,
    );
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let jobs = qemu.call(r#"{"execute":"query-jobs"}"#);
        if jobs.contains("\"concluded\"") {
            assert!(jobs.contains("\"anchor\""), "{jobs}");
            break;
        }
        assert!(Instant::now() < deadline, "QEMU checkpoint did not finish");
        thread::sleep(Duration::from_millis(10));
    }
    qemu.call(r#"{"execute":"quit"}"#);
    qemu.child.wait().unwrap();

    let mut snapshot = files::open_snapshot_reader(
        &disk,
        SnapshotKey::Name(SnapshotName::new(b"anchor").unwrap()),
        ViewSize::Saved,
    )
    .unwrap();
    let length = ByteCount::new(snapshot.metadata().vm_state_length().bytes());
    let reader = BoundedReader::new(length, |offset: StreamOffset, out: &mut [u8]| {
        snapshot.read_vm_state(VmStateOffset::from_bytes(offset.bytes()), out)
    });
    let mut probe = LapicProbe(PcCheckpointSections::default());
    let mut device_slots = [None; 32];
    let result = decode_checkpoint(
        reader,
        DecodeOptions::new(MachineProfile::PcI440FxV11_2),
        &mut [0; 4096],
        &mut device_slots,
        &mut probe,
    );
    assert!(
        matches!(
            result,
            Err(SnapError::Rejected(DecodeFault::Destination(
                PcStateFault::UnqualifiedMachine
            )))
        ),
        "{result:?}"
    );
    probe.0.local_apic.unwrap()
}

struct LapicProbe(PcCheckpointSections);

impl CheckpointSink for LapicProbe {
    type Fault = PcStateFault;

    fn ram_block(&mut self, _: RamBlock) -> Result<(), Self::Fault> {
        Ok(())
    }

    fn ram_page(&mut self, _: RamPage<'_>) -> Result<(), Self::Fault> {
        Ok(())
    }

    fn complete_section<R: SnapRead>(
        &mut self,
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> Result<(), SnapError<Self::Fault, R::Error>> {
        // The stream reader verifies the LAPIC footer before requesting the
        // next body. Other devices are independent of this fixture.
        if self.0.local_apic.is_some() {
            return Err(SnapError::Rejected(PcStateFault::UnqualifiedMachine));
        }
        self.0.read_section(section, source)
    }

    fn finish(&mut self, _: &CheckpointInventory<'_>) -> Result<(), Self::Fault> {
        Err(PcStateFault::UnqualifiedMachine)
    }
}

fn bios() -> [u8; 65536] {
    #[rustfmt::skip]
    const ENTER_PROTECTED: &[u8] = &[
        0xFA, // cli
        0x2E, 0x66, 0x0F, 0x01, 0x16, 0xC0, 0xFF, // lgdtd cs:0xffc0
        0x0F, 0x20, 0xC0, 0x66, 0x83, 0xC8, 1, 0x0F, 0x22, 0xC0, // PE = 1
        0x66, 0xEA, 0x40, 0, 0x0F, 0, 8, 0, // far jump 8:0xf0040
    ];
    #[rustfmt::skip]
    const PROGRAM_LAPIC: &[u8] = &[
        0x66, 0xB8, 0x10, 0, 0x8E, 0xD8, 0x8E, 0xC0, 0x8E, 0xD0, // DS, ES, SS = 16
        0xBC, 0, 0x90, 0, 0, // esp = 0x9000
        0xB0, 0xFF, 0xE6, 0x21, 0xE6, 0xA1, // mask both PICs
        0xC7, 0x05, 0x80, 0x22, 0, 0, 0, 2, 8, 0, // IDT vector 0x50 low
        0xC7, 0x05, 0x84, 0x22, 0, 0, 0, 0x8E, 0x0F, 0, // IDT vector 0x50 high
        0x0F, 0x01, 0x1D, 0, 3, 0x0F, 0, // lidt [0xf0300]
        0xC7, 0x05, 0xF0, 0, 0xE0, 0xFE, 0xFF, 1, 0, 0, // SVR = 0x1ff
        0xC7, 0x05, 0x80, 0, 0xE0, 0xFE, 0x35, 0, 0, 0, // TPR = 0x35
        0xC7, 0x05, 0, 3, 0xE0, 0xFE, 0x50, 0, 4, 0, // self IPI to 0x50
        0xFB, 0xF4, 0xEB, 0xFD, // sti; hlt; jmp hlt
    ];
    #[rustfmt::skip]
    const SOURCE_HANDLER: &[u8] = &[
        0xC7, 0x05, 0, 3, 0xE0, 0xFE, 0x35, 0, 4, 0, // queue vector 0x35
        0xC7, 0x05, 0, 3, 0xE0, 0xFE, 0x5F, 0, 4, 0, // queue vector 0x5F
        0xC7, 0x05, 0, 3, 0xE0, 0xFE, 0x70, 0x80, 4, 0, // queue level vector 0x70
        0xB0, b'A', 0xE6, 0xE9, 0xF3, 0x90, 0xEB, 0xFC, // signal and wait in ISR
    ];
    let mut rom = [0; 65536];
    for (offset, bytes) in [
        (0, ENTER_PROTECTED),
        (0x40, PROGRAM_LAPIC),
        (0x200, SOURCE_HANDLER),
        (0x300, &[0xFF, 7, 0, 0x20, 0, 0][..]),
        (0xFFC0, &[0x17, 0, 0xD0, 0xFF, 0x0F, 0][..]),
        (0xFFF0, &[0xEA, 0, 0, 0, 0xF0][..]),
    ] {
        rom[offset..offset + bytes.len()].copy_from_slice(bytes);
    }
    rom[0xFFD8..0xFFE0].copy_from_slice(&0x00CF_9A00_0000_FFFF_u64.to_le_bytes());
    rom[0xFFE0..0xFFE8].copy_from_slice(&0x00CF_9200_0000_FFFF_u64.to_le_bytes());
    rom
}

fn native_resume(mut saved: LocalApicState) {
    #[rustfmt::skip]
    const CONTINUATION: &[u8] = &[
        0x0F, 0x01, 0x1D, 0, 0x41, 0, 0, // lidt [0x4100]
        0xA1, 0xA0, 0, 0xE0, 0xFE, 0xA3, 0, 0x42, 0, 0, // record PPR
        0xFB, 0x90, 0xFA, // sti; nop; cli, allowing 0x70
        0xA0, 0, 0x43, 0, 0, 0xA2, 0x20, 0x43, 0, 0, // record the count
        0xC7, 0x05, 0xB0, 0, 0xE0, 0xFE, 0, 0, 0, 0, // EOI for saved ISR 0x50
        0xFB, 0x90, 0xFA, // sti; nop; cli, allowing 0x5F
        0xA0, 0, 0x43, 0, 0, 0xA2, 0x21, 0x43, 0, 0, // record the count
        0xC7, 0x05, 0x80, 0, 0xE0, 0xFE, 0, 0, 0, 0, // lower TPR
        0xFB, 0x90, 0xFA, // sti; nop; cli, allowing 0x35
        0xC6, 0x05, 0x22, 0x43, 0, 0, 0xA5, 0xEB, 0xFE, // signal completion and loop
    ];
    let mut native = MachineBuilder::new(EmulatorConfig::default())
        .cpu_model(qemu64_cpu_model)
        .build()
        .unwrap();
    native
        .setup_cpu_mode(CpuSetupMode::FlatProtected32)
        .unwrap();
    native.restore_qemu_local_apic(&saved).unwrap();
    assert_eq!(native.capture_qemu_local_apic().unwrap(), saved);
    saved.body.timer_expiry = 123;
    assert_eq!(
        native.restore_qemu_local_apic(&saved),
        Err(LocalApicRestoreFault::TimerState)
    );
    saved.body.timer_expiry = -1;
    assert_eq!(native.capture_qemu_local_apic().unwrap(), saved);

    let mut incompatible_output = Vec::new();
    assert!(matches!(
        native.save_snapshot(&mut incompatible_output),
        Err(SnapError::Rejected(PcSnapshotFault::Lapic(
            LapicSnapshotFault::QemuProfile
        )))
    ));
    assert!(incompatible_output.is_empty());

    let selector = (native.reg_read(X86Reg::Cs) as u16).to_le_bytes();
    for (index, vector) in [0x70_u8, 0x5F, 0x35].into_iter().enumerate() {
        let address = 0x3600 + index * 0x40;
        let ip = (address as u32).to_le_bytes();
        let gate = [
            ip[0],
            ip[1],
            selector[0],
            selector[1],
            0,
            0x8E,
            ip[2],
            ip[3],
        ];
        native
            .mem_write(BxPhyAddress::new(0x5000 + u64::from(vector) * 8), &gate)
            .unwrap();
        #[rustfmt::skip]
        let handler = [
            0x0F, 0xB6, 0x05, 0, 0x43, 0, 0, // movzx eax, byte [0x4300]
            0xC6, 0x80, 0x10, 0x43, 0, 0, vector, // record the dispatched vector
            0xFE, 0x05, 0, 0x43, 0, 0, // increment the count
            0xC7, 0x05, 0xB0, 0, 0xE0, 0xFE, 0, 0, 0, 0, // EOI
            0xCF, // iretd
        ];
        native
            .mem_write(BxPhyAddress::new(address as u64), &handler)
            .unwrap();
    }
    native
        .mem_write(BxPhyAddress::new(0x4100), &[0xFF, 7, 0, 0x50, 0, 0])
        .unwrap();
    native
        .mem_write(BxPhyAddress::new(0x3000), CONTINUATION)
        .unwrap();
    native.reg_write(X86Reg::Rsp, 0x9000);
    native.reg_write(X86Reg::Rflags, 2);
    native.reg_write(X86Reg::Rip, 0x3000);

    let outcome = native
        .step(RunBudget::Instructions(InstructionCount::new(1000)))
        .unwrap();
    assert!(!outcome.is_terminal(), "{outcome:?}");
    let mut marker = [0; 3];
    native
        .mem_read(BxPhyAddress::new(0x4320), &mut marker)
        .unwrap();
    assert_eq!(marker, [1, 2, 0xA5]);
    assert_eq!(
        native.mem_read_u32_le(BxPhyAddress::new(0x4200)).unwrap(),
        0x50
    );
    native
        .mem_read(BxPhyAddress::new(0x4310), &mut marker)
        .unwrap();
    assert_eq!(marker, [0x70, 0x5F, 0x35]);
    let captured = native.capture_qemu_local_apic().unwrap();
    assert_eq!(captured.body.in_service, [0; 8]);
    assert_eq!(captured.body.interrupt_request, [0; 8]);
    assert_eq!(captured.body.trigger_mode, saved.body.trigger_mode);
}

struct Qmp {
    child: Child,
    input: ChildStdin,
    replies: Receiver<String>,
}

impl Qmp {
    fn launch(directory: &Path) -> Self {
        let mut command = Command::new(
            std::env::var_os("QEMU_SYSTEM_X86_64").unwrap_or_else(|| "qemu-system-x86_64".into()),
        );
        if let Some(bios) = std::env::var_os("QEMU_BIOS_DIR") {
            command.arg("-L").arg(bios);
        }
        let mut child = command
            .current_dir(directory)
            .args([
                "-machine",
                "pc-i440fx-11.2",
                "-cpu",
                "qemu64",
                "-accel",
                "tcg",
                "-smp",
                "1",
                "-m",
                "16M",
                "-nodefaults",
                "-display",
                "none",
                "-bios",
                "bios.bin",
                "-debugcon",
                "file:debug",
                "-blockdev",
                "driver=file,node-name=storage,filename=apic.qcow2",
                "-blockdev",
                "driver=qcow2,node-name=carrier,file=storage",
                "-device",
                "ide-hd,drive=carrier,bus=ide.0",
                "-S",
                "-qmp",
                "stdio",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        let (sender, replies) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut connection = Self {
            child,
            input,
            replies,
        };
        let greeting: String = connection.read().split_ascii_whitespace().collect();
        assert!(greeting.contains(r#""QMP""#), "{greeting}");
        for (field, expected) in [("major", "11"), ("minor", "2"), ("micro", "0")] {
            let (_, rest) = greeting.split_once(&format!(r#""{field}":"#)).unwrap();
            let end = rest.find([',', '}']).unwrap();
            assert_eq!(&rest[..end], expected);
        }
        connection.call(r#"{"execute":"qmp_capabilities"}"#);
        connection
    }

    fn call(&mut self, command: &str) -> String {
        writeln!(self.input, "{command}").unwrap();
        self.input.flush().unwrap();
        loop {
            let reply = self.read();
            assert!(!reply.contains("\"error\""), "{command} returned {reply}");
            if reply.contains("\"return\"") {
                return reply;
            }
        }
    }

    fn read(&self) -> String {
        self.replies.recv_timeout(TIMEOUT).unwrap()
    }
}

impl Drop for Qmp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
