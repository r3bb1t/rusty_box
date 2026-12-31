#![cfg(feature = "std")]

use std::num::NonZeroU16;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::instrumentation::{EmuStopReason, MemPerms};
use rusty_box::cpu::registers::{EAX, ECX, EDI, RAX, RIP};
use rusty_box::cpu::{CpuError, CpuSetupMode};
use rusty_box::emulator::MachineBuilder;
use rusty_box::emulator::hardware::{
    ExecutionRequest, InterruptOutput, IrqMmioModel, IsaIrq, MmioBusAttachRefusal,
    MmioSubscriberError, MmioTopologyError, MmioWindow, MmioWrite, PcDeviceAttachRefusal,
    PcMmioDevice, SubscriberError, WindowOffset,
};
use rusty_box::memory::mmio::MmioAttachRefusal;
use rusty_box::{Emulator, EmulatorConfig, Error};
use rusty_box_test_devices::gpu::{Gpu, GpuEvent};
use rusty_box_test_devices::register_bank::{RegisterBank, RegisterChanged};

const BASE: u32 = 0x90000;
const FIRST: u32 = BASE + 0x2000;
const SECOND: u32 = BASE + 0x3000;
const CODE: u32 = 0x10000;
const DMA_CODE: u32 = 0x18000;
const DMA_DATA: u32 = 0x19000;

fn phy(address: u32) -> BxPhyAddress {
    BxPhyAddress::new(address.into())
}

fn pc() -> Box<Emulator> {
    Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatProtected32).unwrap()
}

fn board() -> Box<Emulator> {
    let mut pc = MachineBuilder::new(EmulatorConfig::default())
        .build()
        .unwrap();
    pc.setup_cpu_mode(CpuSetupMode::FlatProtected32).unwrap();
    pc
}

fn store(code: &mut Vec<u8>, address: u32, value: u32) {
    code.extend_from_slice(&[0xC7, 0x05]);
    code.extend_from_slice(&address.to_le_bytes());
    code.extend_from_slice(&value.to_le_bytes());
}

fn start(pc: &mut Emulator, code: &[u8], count: u64) -> EmuStopReason {
    pc.mem_write(phy(CODE), code).unwrap();
    pc.emu_start(u64::from(CODE), None, None, Some(count))
        .unwrap()
}

#[test]
fn duration_budget_measures_guest_ticks() {
    use std::time::Duration;

    let mut machine = pc();
    machine.mem_write(phy(CODE), &[0x40, 0xEB, 0xFD]).unwrap(); // inc eax / jmp back
    for _ in 0..2 {
        machine.regs().write(EAX, 0);
        let before = machine.ticks();
        let stop = machine
            .emu_start(CODE.into(), None, Some(Duration::from_nanos(99)), Some(32))
            .unwrap();
        assert_eq!(stop, EmuStopReason::TimedOut);
        assert_eq!(machine.ticks() - before, 5);
        assert_eq!(machine.regs().read(EAX), 3);
    }
}

#[test]
fn guest_reads_the_supplied_cmos_epoch() {
    use std::time::Duration;

    use rusty_box::RtcEpoch;

    let supplied = RtcEpoch::from_duration(Duration::new(42, 900_000_000)).unwrap();
    for (epoch, bcd) in [(RtcEpoch::DEFAULT, 0), (supplied, 0x42), (supplied, 0x42)] {
        let config = EmulatorConfig::default().with_rtc_epoch(epoch);
        let mut pc = MachineBuilder::new(config).build().unwrap();
        pc.setup_cpu_mode(CpuSetupMode::FlatProtected32).unwrap();
        // mov al,0 / out 70h,al / in al,71h (CMOS seconds, BCD)
        start(&mut pc, &[0xB0, 0, 0xE6, 0x70, 0xE4, 0x71], 3);
        assert_eq!(pc.regs().read(EAX) & 255, bcd);
    }
}

#[test]
fn replay_reproduces_guest_timestamp_random_value_and_calendar() {
    use rusty_box::emulator::RunBudget;
    use rusty_box::replay::{Action, replay};

    fn boot() -> Box<Emulator> {
        let mut machine = board();
        let program = [
            0x0F, 0x31, // rdtsc
            0x89, 0xC1, // mov ecx, eax
            0x0F, 0xC7, 0xF0, // rdrand eax
            0x89, 0xC7, // mov edi, eax
            0xB0, 0x09, // select CMOS year
            0xE6, 0x70, // out 70h, al
            0xE4, 0x71, // in al, 71h
        ];
        machine.mem_write(phy(CODE), &program).unwrap();
        machine.regs().write(RIP, CODE.into());
        machine
    }

    let mut first = boot();
    let log = [
        Action::Step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(2),
        ))
        .record(&mut *first)
        .unwrap(),
        Action::Serial {
            port: 0,
            bytes: b"abc",
        }
        .record(&mut *first)
        .unwrap(),
        Action::Step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(5),
        ))
        .record(&mut *first)
        .unwrap(),
    ];
    let mut next = boot();
    replay(&mut *next, &log).unwrap();
    for machine in [&mut first, &mut next] {
        assert_eq!(machine.regs().read(RIP), u64::from(CODE) + 15);
        assert_eq!(machine.regs().read(EAX) & 255, 0x26);
        assert_ne!(machine.regs().read(EDI), 0);
    }
    for register in [ECX, EDI, EAX] {
        assert_eq!(first.regs().read(register), next.regs().read(register));
    }
}

#[test]
fn portable_blocks_reset_together_and_ignore_padding() {
    use rusty_box::cpu::ResetReason;
    use rusty_box::emulator::hardware::{RegisterBlock, RegisterWidth};

    struct Latch(u64);

    impl RegisterBlock for Latch {
        type Events = Option<u64>;

        const WIDTH: RegisterWidth = RegisterWidth::U32;

        fn read(&mut self, offset: WindowOffset) -> u64 {
            assert_eq!(offset.get(), 0);
            self.0
        }

        fn write(&mut self, access: MmioWrite) -> Self::Events {
            assert_eq!(access.offset.get(), 0);
            assert_eq!(access.len, 4);
            self.0 = access.value;
            Some(access.value)
        }

        fn reset(&mut self) {
            self.0 = 7;
        }
    }

    let mut machine = board();
    let count = Arc::new(AtomicUsize::new(0));
    let received = count.clone();
    let app = rusty_box::events::App::new()
        .route(move |_: &u64| {
            received.fetch_add(1, Ordering::Relaxed);
        })
        .with_state(());
    MmioWindow::from_block(Latch(0))
        .with_events(app)
        .then(MmioWindow::from_block(Latch(0)))
        .unwrap()
        .install(&mut machine, phy(FIRST))
        .unwrap();
    let mut program = Vec::new();
    store(&mut program, FIRST, 21);
    store(&mut program, SECOND, 42);
    store(&mut program, FIRST + 4, 99);
    start(&mut machine, &program, 3);
    let read = |machine: &mut Emulator, base: u32| {
        let mut code = vec![0xA1]; // mov eax,[base]
        code.extend_from_slice(&base.to_le_bytes());
        start(machine, &code, 1);
        machine.regs().read(EAX)
    };
    assert_eq!(read(&mut machine, FIRST + 4), 0);
    for (reason, left, right) in [
        (ResetReason::Software, 21, 42),
        (ResetReason::Hardware, 7, 7),
    ] {
        machine.reset(reason).unwrap();
        machine
            .setup_cpu_mode(CpuSetupMode::FlatProtected32)
            .unwrap();
        assert_eq!(read(&mut machine, FIRST), left);
        assert_eq!(read(&mut machine, SECOND), right);
    }
    start(&mut machine, &program, 3);
    assert_eq!(count.load(Ordering::Relaxed), 2);
}

#[test]
fn handlers_finish_before_the_next_guest_read_in_one_run() {
    let mut pc = pc();
    let calls = Arc::new(AtomicUsize::new(0));
    let writes = calls.clone();
    let app = rusty_box::events::App::new()
        .route(move |event: &RegisterChanged, values: &mut Vec<u32>| {
            values.push(event.value);
            assert_eq!(values.as_slice(), &[7, 12][..values.len()]);
            writes.store(values.len(), Ordering::Relaxed);
        })
        .with_state(Vec::new());
    MmioWindow::registers(
        RegisterBank::new(0),
        move |bank: &mut RegisterBank, offset, len| {
            assert_eq!(calls.load(Ordering::Relaxed), 2);
            bank.read(offset, len)
        },
        RegisterBank::write,
    )
    .with_events(app)
    .install(&mut pc, phy(BASE))
    .unwrap();
    let mut code = Vec::new();
    store(&mut code, BASE, 7);
    store(&mut code, BASE, 12);
    code.push(0xA1);
    code.extend_from_slice(&BASE.to_le_bytes());
    start(&mut pc, &code, 3);
    assert_eq!(pc.regs().read(EAX), 12);
}

fn read(pc: &mut Emulator, address: u32) -> u32 {
    let mut code = [0xA1; 5]; // mov eax,[address]
    code[1..].copy_from_slice(&address.to_le_bytes());
    start(pc, &code, 1);
    pc.regs().read(EAX)
}

fn irr(pc: &mut Emulator, port: u8) -> u8 {
    start(pc, &[0xB0, 0x0A, 0xE6, port, 0xE4, port], 3);
    pc.regs().read(EAX) as u8
}

fn guest_vga_bar(pc: &mut Emulator, register: u8, write: Option<u32>) -> u32 {
    let address = 0x8000_1000u32 | u32::from(register);
    let mut code = vec![0xBA, 0xF8, 0x0C, 0, 0, 0xB8]; // mov edx,0xcf8; mov eax,address
    code.extend_from_slice(&address.to_le_bytes());
    code.extend_from_slice(&[0xEF, 0xBA, 0xFC, 0x0C, 0, 0]); // out dx,eax; mov edx,0xcfc
    let mut count = 5;
    if let Some(write) = write {
        code.push(0xB8); // mov eax,write; out dx,eax
        code.extend_from_slice(&write.to_le_bytes());
        code.push(0xEF);
        count += 2;
    }
    code.push(0xED); // in eax,dx
    start(pc, &code, count);
    pc.regs().read(EAX)
}

#[test]
fn guest_pci_bars_cannot_take_over_a_live_nested_route() {
    const BAR0: u8 = 0x10;
    const BAR2: u8 = 0x18;
    const REQUEST: u32 = 0xD000_0000;
    let mut pc = MachineBuilder::new(EmulatorConfig {
        pci_vga: true,
        ..EmulatorConfig::default()
    })
    .build()
    .unwrap();
    pc.setup_cpu_mode(CpuSetupMode::FlatProtected32).unwrap();

    // Change to known working assignments, then issue an ordinary PCI size probe.
    let old_lfb = guest_vga_bar(&mut pc, BAR0, Some(0xE800_0000));
    let old_regs = guest_vga_bar(&mut pc, BAR2, Some(0xF000_0000));
    assert_eq!(old_lfb & !0xF, 0xE800_0000);
    assert_eq!(old_regs & !0xF, 0xF000_0000);
    let mask = guest_vga_bar(&mut pc, BAR0, Some(u32::MAX)) & !0xF;
    let size = (!mask).wrapping_add(1);
    assert!(size >= 8192 && size.is_power_of_two());

    // The host root claims the last page of the requested BAR, and another
    // page outside it. Neither the BAR's first byte nor its page is mounted.
    let mount = REQUEST + size - 4096;
    let gpu_page = mount + 4096;
    let deliveries = Arc::new(AtomicUsize::new(0));
    let gpu_deliveries = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&deliveries);
    let root = MmioWindow::registers(
        RegisterBank::new(17),
        RegisterBank::read,
        RegisterBank::write,
    )
    .on(move |event| {
        assert_eq!(event.value, 42);
        observed.fetch_add(1, Ordering::Relaxed);
    })
    .then(gpu_window(5, DMA_DATA, false, Arc::clone(&gpu_deliveries)))
    .unwrap();
    root.install(&mut pc, phy(mount)).unwrap();
    assert_eq!(read(&mut pc, mount), 17);
    assert_eq!(guest_vga_bar(&mut pc, BAR0, Some(REQUEST)), old_lfb);
    assert_eq!(guest_vga_bar(&mut pc, BAR2, Some(gpu_page)), old_regs);

    let mut code = Vec::new();
    store(&mut code, mount, 42);
    store(&mut code, gpu_page, DMA_DATA);
    store(&mut code, gpu_page + 4, 0x1122_3344);
    start(&mut pc, &code, 3);
    assert_eq!(read(&mut pc, mount), 42);
    assert_eq!(read(&mut pc, DMA_DATA), 0x1122_3344);
    assert_eq!(deliveries.load(Ordering::Relaxed), 1);
    assert_eq!(gpu_deliveries.load(Ordering::Relaxed), 1);
    assert_ne!(irr(&mut pc, 0x20) & (1 << 5), 0);

    assert_eq!(guest_vga_bar(&mut pc, BAR2, Some(0)) & !0xF, 0);
    assert_eq!(
        guest_vga_bar(&mut pc, BAR2, Some(0xF100_0000)) & !0xF,
        0xF100_0000
    );
    assert!(pc.detach_mmio_bus(phy(mount)).is_some());
    assert_eq!(guest_vga_bar(&mut pc, BAR0, Some(REQUEST)) & !0xF, REQUEST);
}

#[test]
fn guest_lapic_relocation_faults_before_taking_over_the_host_page() {
    const APIC_BASE_MSR: u32 = 0x1B;
    const RESET_PAGE: u32 = 0xFEE0_0000;
    const MMIO: u32 = BASE + 4096;
    const FREE_PAGE: u32 = 0x70000;
    const IDT_PTR: u32 = 0x20000;
    const IDT: u32 = IDT_PTR + 8;
    const HANDLER: u32 = 0x12000;
    let mut pc = board();
    let original = pc.msr_read(APIC_BASE_MSR).unwrap() as u32;
    let flags = original & 0xFFF;
    assert_eq!(original & !0xFFF, RESET_PAGE);
    let version = read(&mut pc, RESET_PAGE + 0x30);

    let observed = Arc::new(AtomicUsize::new(0));
    let deliveries = Arc::clone(&observed);
    let root = MmioWindow::registers(
        RegisterBank::new(7),
        RegisterBank::read,
        RegisterBank::write,
    )
    .with_pages(NonZeroU16::new(2).unwrap())
    .on(move |event| {
        assert_eq!(event.offset.get(), 4096);
        deliveries.fetch_add(1, Ordering::Relaxed);
    });
    root.install(&mut pc, phy(BASE)).unwrap();

    // Protected-mode #GP gate to an actual guest handler. Record the error
    // code in EBX, skip the two-byte faulting instruction, then IRET.
    let mut idtr = [0xFF, 0x03, 0, 0, 0, 0];
    idtr[2..].copy_from_slice(&IDT.to_le_bytes());
    pc.mem_write(phy(IDT_PTR), &idtr).unwrap();
    let [lo, hi, upper_lo, upper_hi] = HANDLER.to_le_bytes();
    pc.mem_write(
        phy(IDT + 13 * 8),
        &[lo, hi, 8, 0, 0, 0x8E, upper_lo, upper_hi],
    )
    .unwrap();
    pc.mem_write(phy(HANDLER), &[0x5B, 0x83, 0x04, 0x24, 2, 0xCF])
        .unwrap();
    pc.regs().write(rusty_box::cpu::registers::ESP, 0x21000);
    pc.regs().write(rusty_box::cpu::registers::EBX, u32::MAX);
    let mut code = vec![0x0F, 0x01, 0x1D]; // lidt [IDT_PTR]
    code.extend_from_slice(&IDT_PTR.to_le_bytes());
    code.extend_from_slice(&[0x31, 0xD2, 0xB9, 0x1B, 0, 0, 0, 0xB8]); // xor edx,edx; mov ecx,0x1b; mov eax
    code.extend_from_slice(&(MMIO | flags).to_le_bytes());
    code.extend_from_slice(&[0x0F, 0x30, 0x0F, 0x32]); // wrmsr (faults); rdmsr (after IRET)
    let end = u64::from(CODE) + code.len() as u64;
    pc.mem_write(phy(CODE), &code).unwrap();
    pc.emu_start(CODE.into(), Some(end), None, Some(20))
        .unwrap();
    assert_eq!(pc.regs().read(RIP), end);
    assert_eq!(pc.regs().read(rusty_box::cpu::registers::EBX), 0);
    assert_eq!(pc.regs().read(EAX), original);
    assert!(
        pc.msr_write(APIC_BASE_MSR, u64::from(MMIO | flags))
            .is_err()
    );
    assert_eq!(read(&mut pc, RESET_PAGE + 0x30), version);
    let mut code = Vec::new();
    store(&mut code, MMIO, 44);
    start(&mut pc, &code, 1);
    assert_eq!(read(&mut pc, MMIO), 44);
    assert_eq!(observed.load(Ordering::Relaxed), 1);

    // A successful guest move invalidates the warm host RAM mapping in
    // both directions. Inspect the new version register in the same run.
    let ram = 0x1234_5678u32;
    pc.mem_write(phy(FREE_PAGE + 0x30), &ram.to_le_bytes())
        .unwrap();
    assert_eq!(read(&mut pc, FREE_PAGE + 0x30), ram);
    let mut code = vec![0x31, 0xD2, 0xB9, 0x1B, 0, 0, 0, 0xB8];
    code.extend_from_slice(&(FREE_PAGE | flags).to_le_bytes());
    code.extend_from_slice(&[0x0F, 0x30, 0xA1]); // wrmsr; mov eax,[FREE_PAGE+0x30]
    code.extend_from_slice(&(FREE_PAGE + 0x30).to_le_bytes());
    start(&mut pc, &code, 5);
    assert_eq!(pc.regs().read(EAX), version);
    assert_eq!(
        pc.msr_read(APIC_BASE_MSR).unwrap(),
        u64::from(FREE_PAGE | flags)
    );
    pc.msr_write(APIC_BASE_MSR, original.into()).unwrap();
    assert_eq!(read(&mut pc, FREE_PAGE + 0x30), ram);
    assert_eq!(read(&mut pc, RESET_PAGE + 0x30), version);
}

#[test]
fn mounting_preserves_the_lapic_reset_page_and_full_ioapic_range() {
    let mut pc = board();
    pc.msr_write(0x1B, 0).unwrap(); // Disable xAPIC at a different base.
    for address in [0xFEE0_0000, 0xFEC1_0000] {
        let window = MmioWindow::registers(
            RegisterBank::new(0),
            RegisterBank::read,
            RegisterBank::write,
        );
        assert!(matches!(
            window.install(&mut pc, phy(address)).unwrap_err().reason,
            MmioBusAttachRefusal::Placement(PcDeviceAttachRefusal::Address(
                MmioAttachRefusal::Overlap
            ))
        ));
    }
    MmioWindow::registers(
        RegisterBank::new(0),
        RegisterBank::read,
        RegisterBank::write,
    )
    .install(&mut pc, phy(0xFEC1_1000))
    .unwrap();
}

#[test]
fn snapshots_refuse_live_callback_mappings_before_they_touch_the_stream() {
    let mut pc = board();
    pc.mmio_map(phy(BASE), 4096, Box::new(|_, _| 42), Box::new(|_, _, _| {}));
    let mut output = Vec::new();
    assert!(matches!(
        pc.save_snapshot(&mut output).unwrap_err(),
        rusty_box::snapshot::SnapError::Rejected(
            rusty_box::snapshot::PcSnapshotFault::HostMappingsPresent
        )
    ));
    assert!(output.is_empty());
    let mut input = [0u8; 64].as_slice();
    assert!(matches!(
        pc.restore_snapshot(&mut input).unwrap_err(),
        rusty_box::snapshot::SnapError::Rejected(
            rusty_box::snapshot::PcSnapshotFault::HostMappingsPresent
        )
    ));
    assert_eq!(input.len(), 64);
    assert_eq!(read(&mut pc, BASE), 42);
}

fn gpu_window(
    line: u8,
    destination: u32,
    stop: bool,
    deliveries: Arc<AtomicUsize>,
) -> MmioWindow<impl PcMmioDevice> {
    MmioWindow::with_model(IsaIrq::new(line).unwrap(), Gpu::default()).try_on(move |event| {
        if let Some(event) = event.written() {
            assert_eq!(event.destination, phy(destination));
            deliveries.fetch_add(1, Ordering::Relaxed);
            return Ok(if stop {
                ExecutionRequest::Stop
            } else {
                ExecutionRequest::None
            });
        }
        assert_eq!(event.rejected().unwrap().destination, phy(SECOND));
        Ok(ExecutionRequest::None)
    })
}

#[test]
fn an_irq_device_delivers_to_the_app_before_the_local_irq_handler() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let app = rusty_box::events::App::new()
        .route(move |event: &GpuEvent| {
            assert_eq!(event.written().unwrap().pixels, [1, 2, 3, 4]);
            observed.fetch_add(1, Ordering::Relaxed);
            ExecutionRequest::Stop
        })
        .with_state(());
    let mut pc = board();
    let acknowledged = calls.clone();
    MmioWindow::with_model(IsaIrq::new(5).unwrap(), Gpu::default())
        .with_events(app)
        .on_with_irq(move |_, line| {
            assert_eq!(acknowledged.fetch_add(1, Ordering::Relaxed), 1);
            line.set_level(false);
            Ok(ExecutionRequest::None)
        })
        .install(&mut pc, phy(BASE))
        .unwrap();

    let mut code = Vec::new();
    store(&mut code, BASE, DMA_DATA);
    store(&mut code, BASE + 4, 0x0403_0201);
    code.push(0x90);
    assert_eq!(start(&mut pc, &code, 3), EmuStopReason::Stopped);
    assert_eq!(read(&mut pc, DMA_DATA), 0x0403_0201);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(irr(&mut pc, 0x20) & (1 << 5), 0);
}

#[test]
fn a_nested_bus_routes_dma_irqs_stops_and_keeps_instance_state() {
    let observed = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&observed);
    let registers = MmioWindow::registers(
        RegisterBank::new(7),
        RegisterBank::read,
        RegisterBank::write,
    )
    .with_pages(NonZeroU16::new(2).unwrap())
    .on(move |event| {
        assert_eq!(event.offset.get(), 4096);
        assert_eq!(event.value, 42);
        count.fetch_add(1, Ordering::Relaxed);
    });
    let first = Arc::new(AtomicUsize::new(0));
    let second = Arc::new(AtomicUsize::new(0));
    let branch = gpu_window(5, DMA_CODE + 1, false, Arc::clone(&first))
        .then(gpu_window(10, DMA_DATA, true, Arc::clone(&second)))
        .unwrap();
    let root = registers.then(branch).unwrap();
    let mut pc = board();
    assert_eq!(irr(&mut pc, 0x20) & (1 << 5), 0);
    assert_eq!(irr(&mut pc, 0xA0) & (1 << 2), 0);
    let original = 0x7654_3210u32;
    pc.mem_write(phy(BASE + 4096), &original.to_le_bytes())
        .unwrap();
    assert_eq!(read(&mut pc, BASE + 4096), original);
    pc.mem_write(phy(DMA_CODE), &[0xB8, 1, 0, 0, 0]).unwrap();
    pc.emu_start(DMA_CODE.into(), None, None, Some(1)).unwrap();
    assert_eq!(pc.regs().read(EAX), 1);

    root.install(&mut pc, phy(BASE)).unwrap();
    assert_eq!(read(&mut pc, BASE + 4096), 7);
    let mut code = Vec::new();
    store(&mut code, BASE + 4096, 42);
    store(&mut code, FIRST, DMA_CODE + 1);
    store(&mut code, FIRST + 4, 0x4433_2211);
    store(&mut code, SECOND, DMA_DATA);
    store(&mut code, SECOND + 4, 0x8877_6655);
    code.push(0x40); // inc eax
    assert!(matches!(start(&mut pc, &code, 6), EmuStopReason::Stopped));
    let resume = u64::from(CODE) + 50;
    assert_eq!(pc.regs().read(RIP), resume);
    assert_eq!(observed.load(Ordering::Relaxed), 1);
    assert_eq!(first.load(Ordering::Relaxed), 1);
    assert_eq!(second.load(Ordering::Relaxed), 1);
    pc.regs().write(EAX, 11);
    pc.emu_start(resume, None, None, Some(1)).unwrap();
    assert_eq!(pc.regs().read(EAX), 12);
    assert_eq!(second.load(Ordering::Relaxed), 1);
    pc.emu_start(DMA_CODE.into(), None, None, Some(1)).unwrap();
    assert_eq!(pc.regs().read(EAX), 0x4433_2211);
    assert_eq!(read(&mut pc, DMA_DATA), 0x8877_6655);

    assert_ne!(irr(&mut pc, 0x20) & (1 << 5), 0);
    assert_ne!(irr(&mut pc, 0xA0) & (1 << 2), 0);
    code.clear();
    store(&mut code, FIRST + 12, 0);
    start(&mut pc, &code, 1);
    assert_eq!(irr(&mut pc, 0x20) & (1 << 5), 0);
    assert_ne!(irr(&mut pc, 0xA0) & (1 << 2), 0);

    code.clear();
    store(&mut code, FIRST, SECOND);
    store(&mut code, FIRST + 4, 0xDEAD_BEEF);
    start(&mut pc, &code, 2);
    assert_eq!(read(&mut pc, FIRST + 8), 2);
    assert_eq!(read(&mut pc, SECOND), DMA_DATA);
    assert_eq!(second.load(Ordering::Relaxed), 1);

    let tree = pc.detach_mmio_bus(phy(BASE)).unwrap();
    assert_eq!(irr(&mut pc, 0xA0) & (1 << 2), 0);
    assert_eq!(read(&mut pc, BASE + 4096), original);
    let moved = BASE + 0x4000;
    tree.install(&mut pc, phy(moved)).unwrap();
    assert_eq!(read(&mut pc, moved + 4096), 42);
    assert_eq!(read(&mut pc, moved + 0x2000 + 8), 2);
    assert_eq!(read(&mut pc, moved + 0x3000), DMA_DATA);
}

fn plain(initial: u32) -> MmioWindow<impl PcMmioDevice> {
    MmioWindow::registers(
        RegisterBank::new(initial),
        RegisterBank::read,
        RegisterBank::write,
    )
}

#[test]
fn cross_window_guest_accesses_route_both_bytes_in_order() {
    let mut pc = pc();
    let deliveries = Arc::new(AtomicUsize::new(0));
    let bank = |left| {
        let deliveries = Arc::clone(&deliveries);
        MmioWindow::registers(
            RegisterBank::new(0),
            RegisterBank::read,
            RegisterBank::write,
        )
        .try_on(move |event| {
            let previous = deliveries.fetch_add(1, Ordering::Relaxed);
            if left {
                assert_eq!((previous, event.offset.get(), event.value), (0, 4095, 0x34));
                return Ok(ExecutionRequest::Stop);
            }
            assert_eq!((previous, event.offset.get(), event.value), (1, 0, 0x12));
            Ok(ExecutionRequest::None)
        })
    };
    bank(true)
        .then(bank(false))
        .unwrap()
        .install(&mut pc, phy(BASE))
        .unwrap();
    let mut code = vec![0x66, 0xC7, 0x05]; // mov word [end of left window],0x1234
    code.extend_from_slice(&(BASE + 4095).to_le_bytes());
    code.extend_from_slice(&[0x34, 0x12, 0x90]);
    assert!(matches!(start(&mut pc, &code, 2), EmuStopReason::Stopped));
    assert_eq!(pc.regs().read(RIP), u64::from(CODE) + 9);
    assert_eq!(deliveries.load(Ordering::Relaxed), 2);
    assert_eq!(read(&mut pc, BASE), 0x34);
    assert_eq!(read(&mut pc, BASE + 4096), 0x12);
    let mut load = vec![0x0F, 0xB7, 0x05]; // movzx eax, word [end of left window]
    load.extend_from_slice(&(BASE + 4095).to_le_bytes());
    start(&mut pc, &load, 1);
    assert_eq!(pc.regs().read(EAX), 0x1234);
    let mut snapshot = Vec::new();
    assert!(matches!(
        pc.save_snapshot(&mut snapshot).unwrap_err(),
        rusty_box::snapshot::SnapError::Rejected(
            rusty_box::snapshot::PcSnapshotFault::HostMappingsPresent
        )
    ));
    assert!(
        snapshot.is_empty(),
        "register-only routes also own device state"
    );
}

#[test]
fn topology_preflights_the_whole_aperture_and_irq_set_before_mounting() {
    let mut pc = board();
    let gpu = |line| gpu_window(line, DMA_DATA, false, Arc::new(AtomicUsize::new(0)));
    let tree = plain(1).then(gpu(5).then(gpu(10)).unwrap()).unwrap();
    // The base is clear, but the next page is inside the built-in VGA aperture.
    let error = tree.install(&mut pc, phy(0x9F000)).unwrap_err();
    assert_eq!(
        error.reason,
        MmioBusAttachRefusal::Placement(PcDeviceAttachRefusal::Address(MmioAttachRefusal::Overlap))
    );
    let tree = error.window;
    let error = tree
        .install(&mut pc, BxPhyAddress::new(u64::MAX - 4095))
        .unwrap_err();
    assert_eq!(error.reason, MmioBusAttachRefusal::AddressOverflow);
    let tree = error.window;
    gpu(10).install(&mut pc, phy(SECOND + 4096)).unwrap();
    let error = tree.install(&mut pc, phy(BASE)).unwrap_err();
    assert_eq!(
        error.reason,
        MmioBusAttachRefusal::Placement(PcDeviceAttachRefusal::IrqInUse)
    );
    let tree = error.window;
    // The failed install must not have reserved its first line.
    gpu(5).install(&mut pc, phy(SECOND + 8192)).unwrap();
    assert!(pc.detach_mmio_bus(phy(SECOND + 8192)).is_some());
    assert!(pc.detach_mmio_bus(phy(SECOND + 4096)).is_some());
    tree.install(&mut pc, phy(BASE)).unwrap();
    assert!(pc.detach_composed_mmio(phy(BASE)).is_none());
    assert_eq!(read(&mut pc, BASE), 1);
}

#[test]
fn a_forwarded_app_error_overrides_stop_and_keeps_the_guest_store() {
    struct Offline;

    impl From<Offline> for SubscriberError {
        fn from(_: Offline) -> Self {
            SubscriberError("offline")
        }
    }

    let app = rusty_box::events::App::fallible()
        .route(|_: &RegisterChanged| ExecutionRequest::Stop)
        .route(|_: &RegisterChanged| Err(Offline))
        .with_state(());
    let mut pc = pc();
    MmioWindow::registers(
        RegisterBank::new(0),
        RegisterBank::read,
        RegisterBank::write,
    )
    .with_events(app)
    .on(|_| panic!("delivery continued after the app failed"))
    .install(&mut pc, phy(BASE))
    .unwrap();

    let mut code = Vec::new();
    store(&mut code, BASE, 42);
    code.push(0x90);
    pc.mem_write(phy(CODE), &code).unwrap();
    assert!(matches!(
        pc.emu_start(CODE.into(), None, None, Some(2)),
        Err(Error::Cpu(CpuError::MmioSubscriber(error))) if error == MmioSubscriberError {
            address: phy(BASE), source: SubscriberError("offline"),
        }
    ));
    assert_eq!(pc.regs().read(RIP), u64::from(CODE) + 10);
    assert_eq!(read(&mut pc, BASE), 42);
}

#[test]
fn a_child_subscriber_error_reports_the_physical_address_after_commit() {
    let mut pc = pc();
    let failing = MmioWindow::registers(
        RegisterBank::new(0),
        RegisterBank::read,
        RegisterBank::write,
    )
    .try_on(|_| Err(SubscriberError("register observer failed")));
    plain(0)
        .then(plain(1).then(failing).unwrap())
        .unwrap()
        .install(&mut pc, phy(BASE))
        .unwrap();
    let target = BASE + 8192;
    let mut code = Vec::new();
    store(&mut code, target, 42);
    code.push(0x90);
    pc.mem_write(phy(CODE), &code).unwrap();
    let Err(Error::Cpu(CpuError::MmioSubscriber(error))) =
        pc.emu_start(CODE.into(), None, None, Some(2))
    else {
        panic!("expected a host subscriber error");
    };
    assert_eq!(
        error,
        MmioSubscriberError {
            address: phy(target),
            source: SubscriberError("register observer failed"),
        }
    );
    let resume = u64::from(CODE) + 10;
    assert_eq!(pc.regs().read(RIP), resume);
    pc.emu_start(resume, None, None, Some(1)).unwrap();
    assert_eq!(read(&mut pc, target), 42);
}

#[test]
fn a_refused_join_returns_live_models_and_handlers_for_rewiring() {
    struct DropCount(Arc<AtomicUsize>);

    impl Drop for DropCount {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct Latch {
        value: u32,
        _owned_state: DropCount,
    }

    impl IrqMmioModel for Latch {
        type Events = Option<u32>;

        fn read(&mut self, _: WindowOffset, _: usize) -> u64 {
            self.value.into()
        }

        fn write(&mut self, access: MmioWrite, irq: &mut impl InterruptOutput) -> Self::Events {
            self.value = access.value as u32;
            irq.set_level(true);
            Some(self.value)
        }
    }

    let models = Arc::new(AtomicUsize::new(0));
    let handlers = Arc::new(AtomicUsize::new(0));
    let deliveries = Arc::new(AtomicUsize::new(0));
    let leaf = |initial, expected| {
        let captured = DropCount(Arc::clone(&handlers));
        let deliveries = Arc::clone(&deliveries);
        MmioWindow::with_model(
            IsaIrq::new(5).unwrap(),
            Latch {
                value: initial,
                _owned_state: DropCount(Arc::clone(&models)),
            },
        )
        .on(move |event| {
            assert_eq!(captured.0.load(Ordering::Relaxed), 0);
            assert_eq!(*event, expected);
            deliveries.fetch_add(1, Ordering::Relaxed);
        })
    };
    let left = leaf(11, 42);
    let right = leaf(17, 53).on_with_irq(|_, irq| {
        irq.set_level(false);
        Ok(ExecutionRequest::None)
    });
    let error = match left.then(right) {
        Err(error) => error,
        Ok(_) => panic!("duplicate outputs were accepted"),
    };
    assert_eq!(error.reason, MmioTopologyError::DuplicateIrq);
    assert_eq!(models.load(Ordering::Relaxed), 0);
    assert_eq!(handlers.load(Ordering::Relaxed), 0);
    let root = error
        .left
        .then(error.right.with_irq_line(IsaIrq::new(10).unwrap()))
        .unwrap();

    let mut pc = board();
    root.install(&mut pc, phy(BASE)).unwrap();
    assert_eq!(read(&mut pc, BASE), 11);
    assert_eq!(read(&mut pc, BASE + 4096), 17);
    let mut guest = Vec::new();
    store(&mut guest, BASE, 42);
    store(&mut guest, BASE + 4096, 53);
    start(&mut pc, &guest, 2);
    assert_eq!(deliveries.load(Ordering::Relaxed), 2);
    assert_ne!(irr(&mut pc, 0x20) & (1 << 5), 0);
    assert_eq!(irr(&mut pc, 0xA0) & (1 << 2), 0);
    drop(pc.detach_mmio_bus(phy(BASE)).unwrap());
    assert_eq!(models.load(Ordering::Relaxed), 2);
    assert_eq!(handlers.load(Ordering::Relaxed), 2);
}

struct RegisterBytes {
    base: u64,
    bytes: [u8; 8],
}

impl RegisterBytes {
    fn read(&mut self, offset: WindowOffset, len: usize) -> u64 {
        let index = (offset.get() - self.base) as usize;
        let mut value = [0; 8];
        value[..len].copy_from_slice(&self.bytes[index..index + len]);
        u64::from_le_bytes(value)
    }

    fn write(&mut self, access: MmioWrite) -> Option<MmioWrite> {
        let index = (access.offset.get() - self.base) as usize;
        self.bytes[index..index + access.len]
            .copy_from_slice(&access.value.to_le_bytes()[..access.len]);
        Some(access)
    }
}

fn qword_instruction(opcode: u8, target: u32) -> [u8; 7] {
    let mut code = [0x48, opcode, 0x05, 0, 0, 0, 0];
    code[3..].copy_from_slice(&(target as i32 - (CODE as i32 + 7)).to_le_bytes());
    code
}

#[test]
fn qword_rmw_reads_and_writes_the_device_instead_of_the_ram_underneath() {
    for split in [false, true] {
        let mut pc =
            Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatLong64).unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(AtomicUsize::new(0));
        let leaf = |base| {
            let reads = Arc::clone(&reads);
            let writes = Arc::clone(&writes);
            MmioWindow::registers(
                RegisterBytes {
                    base,
                    bytes: [0xFF; 8],
                },
                move |register, offset, len| {
                    assert_eq!(len, if split { 1 } else { 8 });
                    reads.fetch_add(1, Ordering::Relaxed);
                    RegisterBytes::read(register, offset, len)
                },
                RegisterBytes::write,
            )
            .on(move |event| {
                assert_eq!(event.value, 0);
                assert_eq!(event.len, if split { 1 } else { 8 });
                writes.fetch_add(1, Ordering::Relaxed);
            })
        };
        let target = if split { BASE + 4095 } else { BASE };
        pc.mem_write_u64_le(phy(target), 17).unwrap();
        if split {
            leaf(4095)
                .then(leaf(0))
                .unwrap()
                .install(&mut pc, phy(BASE))
                .unwrap();
        } else {
            leaf(0).install(&mut pc, phy(BASE)).unwrap();
        }
        // inc qword [rip + displacement]
        assert!(matches!(
            start(&mut pc, &qword_instruction(0xFF, target), 1),
            EmuStopReason::CountExhausted
        ));
        let expected = if split { 8 } else { 1 };
        assert_eq!(reads.load(Ordering::Relaxed), expected);
        assert_eq!(writes.load(Ordering::Relaxed), expected);
        assert_eq!(pc.mem_read_u64_le(phy(target)).unwrap(), 17);
    }
}

#[test]
fn qword_write_permissions_are_checked_before_an_mmio_access() {
    // A MOV writes the first page. A split INC must check its second page
    // before consuming any potentially side-effectful register reads.
    for (opcode, target, denied) in [(0x89, BASE, BASE), (0xFF, BASE + 4095, BASE + 4096)] {
        let mut pc =
            Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatLong64).unwrap();
        let mount = |base| {
            MmioWindow::registers(
                RegisterBytes {
                    base,
                    bytes: [0; 8],
                },
                |_, _, _| panic!("permission refusal must precede the MMIO read"),
                |_, _: MmioWrite| -> Option<MmioWrite> {
                    panic!("permission refusal must precede the MMIO write")
                },
            )
        };
        mount(if target == BASE { 0 } else { 4095 })
            .then(mount(0))
            .unwrap()
            .install(&mut pc, phy(BASE))
            .unwrap();
        pc.mem_protect(phy(denied), 4096, MemPerms::READ);
        pc.regs().write(RAX, 23);
        pc.mem_write_u64_le(phy(target), 17).unwrap();
        pc.mem_write(phy(CODE), &qword_instruction(opcode, target))
            .unwrap();
        pc.emu_start(CODE.into(), None, None, Some(1)).unwrap();
        assert_ne!(pc.regs().read(RIP), u64::from(CODE) + 7);
        assert_eq!(pc.mem_read_u64_le(phy(target)).unwrap(), 17);
    }
}

#[test]
fn warm_scalar_rmw_translations_respect_updated_host_write_permissions() {
    let forms: &[&[u8]] = &[
        &[0xFE, 0x05],
        &[0x66, 0xFF, 0x05],
        &[0xFF, 0x05],
        &[0x48, 0xFF, 0x05],
    ];
    for form in forms {
        let mut pc =
            Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatLong64).unwrap();
        pc.mem_write_u64_le(phy(BASE), 17).unwrap();
        let next_ip = CODE + form.len() as u32 + 4;
        let mut increment = form.to_vec(); // inc [rip + displacement]
        increment.extend_from_slice(&(BASE - next_ip).to_le_bytes());
        start(&mut pc, &increment, 1);
        pc.emu_start(CODE.into(), None, None, Some(1)).unwrap();
        assert_eq!(pc.mem_read_u64_le(phy(BASE)).unwrap(), 19);

        pc.mem_protect(phy(BASE), 4096, MemPerms::READ);
        pc.emu_start(CODE.into(), None, None, Some(1)).unwrap();
        assert_ne!(pc.regs().read(RIP), u64::from(next_ip));
        assert_eq!(pc.mem_read_u64_le(phy(BASE)).unwrap(), 19);
    }
}

#[test]
fn split_store_commits_both_bytes_and_reports_the_first_subscriber_error() {
    let mut pc = pc();
    let writes = Arc::new(AtomicUsize::new(0));
    let bank = |left| {
        let writes = Arc::clone(&writes);
        MmioWindow::registers(
            RegisterBank::new(0),
            RegisterBank::read,
            RegisterBank::write,
        )
        .try_on(move |event| {
            let delivered = writes.fetch_add(1, Ordering::Relaxed);
            if left {
                assert_eq!((delivered, event.value), (0, 0x34));
                Err(SubscriberError("left observer failed"))
            } else {
                assert_eq!((delivered, event.value), (1, 0x12));
                Err(SubscriberError("right observer failed"))
            }
        })
    };
    bank(true)
        .then(bank(false))
        .unwrap()
        .install(&mut pc, phy(BASE))
        .unwrap();

    let target = BASE + 4095;
    let mut code = vec![0x66, 0xC7, 0x05]; // mov word [target],0x1234
    code.extend_from_slice(&target.to_le_bytes());
    code.extend_from_slice(&[0x34, 0x12, 0x40]); // inc eax follows the split store
    pc.mem_write(phy(CODE), &code).unwrap();
    assert!(matches!(
        pc.emu_start(CODE.into(), None, None, Some(2)),
        Err(Error::Cpu(CpuError::MmioSubscriber(error))) if error == MmioSubscriberError {
            address: phy(target), source: SubscriberError("left observer failed"),
        }
    ));
    let next = u64::from(CODE) + 9;
    assert_eq!(pc.regs().read(RIP), next);
    assert_eq!(writes.load(Ordering::Relaxed), 2);
    pc.regs().write(EAX, 0);
    pc.emu_start(next, None, None, Some(1)).unwrap();
    assert_eq!(pc.regs().read(EAX), 1);
    assert_eq!(read(&mut pc, BASE), 0x34);
    assert_eq!(read(&mut pc, BASE + 4096), 0x12);
    assert_eq!(writes.load(Ordering::Relaxed), 2);
}

#[test]
fn rep_resumes_after_the_committed_element_on_subscriber_error_or_stop() {
    let mut pc = pc();
    let writes = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&writes);
    MmioWindow::registers(
        RegisterBytes {
            base: 0,
            bytes: [0; 8],
        },
        RegisterBytes::read,
        RegisterBytes::write,
    )
    .try_on(move |event| {
        let offset = observed.fetch_add(1, Ordering::Relaxed);
        assert_eq!(event.offset.get(), offset as u64);
        assert_eq!((event.len, event.value), (1, 0x5A));
        match offset {
            0 => Err(SubscriberError("first element observed")),
            1 => Ok(ExecutionRequest::Stop),
            _ => Ok(ExecutionRequest::None),
        }
    })
    .install(&mut pc, phy(BASE))
    .unwrap();

    pc.mem_write(phy(CODE), &[0xF3, 0xAA, 0x90]).unwrap(); // rep stosb; nop
    pc.regs().write(EDI, BASE);
    pc.regs().write(ECX, 3);
    pc.regs().write(EAX, 0x5A);
    assert!(matches!(
        pc.emu_start(CODE.into(), None, None, Some(4)),
        Err(Error::Cpu(CpuError::MmioSubscriber(error))) if error.address == phy(BASE)
    ));
    assert_eq!(pc.regs().read(RIP), u64::from(CODE));
    assert_eq!((pc.regs().read(EDI), pc.regs().read(ECX)), (BASE + 1, 2));
    assert!(matches!(
        pc.emu_start(CODE.into(), None, None, Some(3)).unwrap(),
        EmuStopReason::Stopped
    ));
    assert_eq!(pc.regs().read(RIP), u64::from(CODE));
    assert_eq!((pc.regs().read(EDI), pc.regs().read(ECX)), (BASE + 2, 1));
    pc.emu_start(CODE.into(), None, None, Some(1)).unwrap();
    assert_eq!(pc.regs().read(RIP), u64::from(CODE) + 2);
    assert_eq!((pc.regs().read(EDI), pc.regs().read(ECX)), (BASE + 3, 0));
    assert_eq!(writes.load(Ordering::Relaxed), 3);
    assert_eq!(read(&mut pc, BASE), 0x005A_5A5A);
}
