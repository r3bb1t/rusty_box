//! The host-facing API exercised the way a caller writes it, each test
//! asserting what the guest can observe (R9). Guest code is hand-assembled
//! (GNU as for aarch64); each snippet's source is beside its words.

use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "alloc")]
#[path = "support/qemu_virt.rs"]
mod qemu_virt;
#[cfg(feature = "alloc")]
use qemu_virt::qemu_virt_interrupts;
#[cfg(feature = "alloc")]
use rusty_box_aarch64::board::GPIO_BASE;
use rusty_box_aarch64::board::{RAM_BASE, RTC_BASE, UART0_BASE};
use rusty_box_aarch64::boot::{LinuxImage, PlacementError, fdt};
use rusty_box_aarch64::cpu::{
    ExceptionClass, Level, NoTranslation, TranslationFault, TranslationStage,
};
use rusty_box_aarch64::instrumentation::{Direction, ExceptionKind, ExceptionTaken, MemoryAccess};
use rusty_box_aarch64::machine::{BuildError, MemoryError, OnResetRequest};
use rusty_box_aarch64::{
    El, Instrumentation, Key, KeyAction, KeyboardInput, LentStorage, Machine, MachineBuilder,
    MemoryLoan, NoEl2, PowerState, Progress, Pstate, RamSize, Reg, RunBudget, RunOutcome,
    SerialPort, StopReason, SysReg, SysRegRefusal, Typed, VReg, VirtConfig, VirtMachine, WithEl2,
};

const RAM_LEN: usize = 4 << 20;
/// `b .`
const SPIN: u32 = 0x1400_0000;

fn ram_size() -> RamSize {
    RamSize::bytes(RAM_LEN as u64).expect("a valid size")
}

fn bare<'m, I: Instrumentation>(
    ram: &'m mut [u8],
    observer: I,
) -> VirtMachine<LentStorage<'m>, NoEl2, I> {
    MachineBuilder::new(VirtConfig::DEFAULT)
        .ram(ram_size())
        .bare()
        .instrumentation(observer)
        .build_in(MemoryLoan { ram, vars: &mut [] })
        .expect("a bare machine builds")
}

fn load<I: Instrumentation>(
    machine: &mut VirtMachine<LentStorage<'_>, NoEl2, I>,
    at: u64,
    words: &[u32],
) {
    for (i, word) in words.iter().enumerate() {
        machine
            .mem_write(at + 4 * i as u64, &word.to_le_bytes())
            .expect("code is in RAM");
    }
}

/// `mov x0, #42; add x0, x0, #1; b .`
const ADD: [u32; 3] = [0xD280_0540, 0x9100_0400, SPIN];

#[test]
fn emu_start_runs_to_until_or_for_count_instructions() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    load(&mut m, RAM_BASE, &ADD);

    let out = m.emu_start(RAM_BASE, Some(RAM_BASE + 8), None);
    assert_eq!(out.stop, StopReason::ExitReached);
    assert_eq!(
        out.progress,
        Progress::Instructions(rusty_box_core::InstructionCount::new(2))
    );
    assert_eq!(m.reg_read(Reg::X0), 43);
    assert_eq!(
        m.reg_read(Reg::Pc),
        RAM_BASE + 8,
        "nothing at the exit executed"
    );

    let out = m.emu_start(RAM_BASE, None, Some(1));
    assert_eq!(out.stop, StopReason::BudgetExhausted);
    assert_eq!(m.reg_read(Reg::X0), 42);
    assert!(!out.is_terminal());

    // A configured exit ends ordinary steps too, and emu_start's `until`
    // does not outlive its call.
    m.set_exits(&[RAM_BASE + 4]).expect("one exit");
    m.reg_write(Reg::Pc, RAM_BASE);
    let out = m.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(100),
    ));
    assert_eq!(
        (out.stop, m.reg_read(Reg::Pc)),
        (StopReason::ExitReached, RAM_BASE + 4)
    );
    assert!(out.is_terminal());
    m.set_exits(&[]).expect("no exits");
    let out = m.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(100),
    ));
    assert_eq!(out.stop, StopReason::BudgetExhausted);
    assert_eq!(
        out.progress,
        Progress::Instructions(rusty_box_core::InstructionCount::new(100))
    );
    assert_eq!(m.set_exits(&[0; 17]).err().map(|e| e.requested), Some(17));
}

#[test]
fn registers_and_system_registers_by_name() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    m.reg_write(Reg::X5, 0x1234);
    m.reg_write(Reg::Fpcr, u64::MAX);
    let v7 = VReg::new(7).expect("V7 exists");
    m.vreg_write(v7, u128::MAX - 1);
    assert_eq!(m.reg_read(Reg::X5), 0x1234);
    assert_eq!(
        m.reg_read(Reg::Fpcr),
        0x07C0_0000,
        "only AHP, DN, FZ and RMode exist"
    );
    assert_eq!(m.vreg_read(v7), u128::MAX - 1);
    assert_eq!(VReg::new(32), None);

    assert_eq!(
        m.sysreg_read(SysReg::MIDR_EL1),
        Ok(0x411F_D073),
        "a Cortex-A57 r1p3"
    );
    assert_eq!(
        m.sysreg_write(SysReg::MIDR_EL1, 0),
        Err(SysRegRefusal::ReadOnly)
    );
    assert_eq!(
        m.sysreg_read(SysReg::OSLAR_EL1),
        Err(SysRegRefusal::WriteOnly)
    );
    let unallocated = SysReg::new(3, 0, 15, 15, 7).expect("in the system register space");
    assert_eq!(m.sysreg_read(unallocated), Err(SysRegRefusal::Absent));
    assert_eq!(
        SysReg::new(1, 0, 0, 0, 0),
        None,
        "op0 1 is the SYS instruction space"
    );
    m.sysreg_write(SysReg::TPIDR_EL0, 0xABCD)
        .expect("TPIDR_EL0 is writable");
    assert_eq!(m.sysreg_read(SysReg::TPIDR_EL0), Ok(0xABCD));
    // A host reads FPCR whatever CPACR_EL1 says, where a guest would trap.
    assert_eq!(m.sysreg_read(SysReg::CPACR_EL1), Ok(0));
    assert_eq!(m.sysreg_read(SysReg::FPCR), Ok(0x07C0_0000));

    let mut p = m.pstate();
    p.el = rusty_box_aarch64::El::El0;
    p.sp_sel = true;
    assert_eq!(m.set_pstate(p), Ok(()));
    assert!(!m.pstate().sp_sel, "EL0 has only SP_EL0");
    assert_eq!(m.cpu_snapshot().x[5], 0x1234);
}

/// Page tables a host writes: VA 0x4000_0000 maps 1 GiB of RAM identically
/// (code, tables and vectors live there); VA 0x8000_0000 maps one page to
/// RAM + 0x20000 and the page after it is unmapped.
fn map_test_pages<I: Instrumentation>(m: &mut VirtMachine<LentStorage<'_>, NoEl2, I>) {
    const AF: u64 = 1 << 10;
    const INNER_SHAREABLE: u64 = 3 << 8;
    let l1 = RAM_BASE + 0x1_0000;
    let l2 = RAM_BASE + 0x1_1000;
    let l3 = RAM_BASE + 0x1_2000;
    let entry =
        |m: &mut VirtMachine<LentStorage<'_>, NoEl2, I>, table: u64, index: u64, desc: u64| {
            m.mem_write(table + 8 * index, &desc.to_le_bytes())
                .expect("tables are in RAM");
        };
    entry(m, l1, 1, RAM_BASE | AF | INNER_SHAREABLE | 0b01);
    entry(m, l1, 2, l2 | 0b11);
    entry(m, l2, 0, l3 | 0b11);
    entry(
        m,
        l3,
        0,
        (RAM_BASE + 0x2_0000) | AF | INNER_SHAREABLE | 0b11,
    );
    m.sysreg_write(SysReg::MAIR_EL1, 0xFF).expect("MAIR");
    // T0SZ 25 (a 39-bit space, walks start at level 1), TTBR1 walks off.
    m.sysreg_write(SysReg::TCR_EL1, 25 | (1 << 23))
        .expect("TCR");
    m.sysreg_write(SysReg::TTBR0_EL1, l1).expect("TTBR0");
    m.sysreg_write(SysReg::VBAR_EL1, RAM_BASE + 0x3000)
        .expect("VBAR");
    let sctlr = m.sysreg_read(SysReg::SCTLR_EL1).expect("SCTLR");
    m.sysreg_write(SysReg::SCTLR_EL1, sctlr | 1).expect("SCTLR");
}

/// `str x1, [x0]`
const STORE: [u32; 2] = [0xF900_0001, SPIN];

#[test]
fn a_store_across_a_page_reports_the_page_that_faulted() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    map_test_pages(&mut m);
    let vector = RAM_BASE + 0x3000 + 0x200;
    load(&mut m, vector, &[SPIN]);
    load(&mut m, RAM_BASE + 0x100, &STORE);
    m.set_exits(&[vector]).expect("one exit");

    assert_eq!(m.virt_to_phys(0x8000_0FF9), Ok(RAM_BASE + 0x2_0FF9));
    let level3 = NoTranslation {
        stage: TranslationStage::One,
        fault: TranslationFault::Translation {
            level: Level::Three,
        },
    };
    assert_eq!(m.virt_to_phys(0x8000_1000), Err(level3));

    m.reg_write(Reg::X0, 0x8000_0FF9);
    m.reg_write(Reg::X1, 0x1122_3344_5566_7788);
    let out = m.emu_start(RAM_BASE + 0x100, None, Some(10));
    assert_eq!(
        out.stop,
        StopReason::ExitReached,
        "the store took a data abort"
    );
    // EC 0x25 (data abort, same EL), IL, WnR, translation fault at level 3.
    assert_eq!(m.sysreg_read(SysReg::ESR_EL1), Ok(0x9600_0047));
    assert_eq!(
        m.sysreg_read(SysReg::FAR_EL1),
        Ok(0x8000_1000),
        "the first byte that faulted, in the page an OS must map"
    );
    let mut first = [0u8; 7];
    m.mem_read(RAM_BASE + 0x2_0FF9, &mut first).expect("RAM");
    assert_eq!(first, [0; 7], "nothing was written");

    // Map the second page: the retried store completes across both.
    let l3 = RAM_BASE + 0x1_2000;
    let desc = (RAM_BASE + 0x2_1000) | (1 << 10) | (3 << 8) | 0b11;
    m.mem_write(l3 + 8, &desc.to_le_bytes()).expect("RAM");
    let out = m.emu_start(RAM_BASE + 0x100, Some(RAM_BASE + 0x104), None);
    assert_eq!(out.stop, StopReason::ExitReached);
    let mut stored = [0u8; 8];
    m.virt_read(0x8000_0FF9, &mut stored).expect("mapped now");
    assert_eq!(u64::from_le_bytes(stored), 0x1122_3344_5566_7788);
    m.virt_write(0x8000_0FFC, &[0xAA; 8]).expect("mapped now");
    m.mem_read(RAM_BASE + 0x2_1000, &mut stored[..4])
        .expect("RAM");
    assert_eq!(stored[..4], [0xAA; 4], "a host write crosses the page too");
    assert_eq!(
        m.virt_read(0x8000_2000, &mut stored),
        Err(MemoryError::Translation {
            va: 0x8000_2000,
            fault: level3
        })
    );
    assert_eq!(
        m.mem_read(0x10, &mut stored),
        Err(MemoryError::NotRam { addr: 0x10 })
    );
}

/// Switch the UART on (`UARTCR` = UARTEN | TXE | RXE), then poll it and
/// copy every byte received to the buffer at x3:
/// `mov w1, #0x301; str w1, [x0, #0x30];`
/// `f: ldr w1, [x0, #0x18]; tbnz w1, #4, f; ldr w2, [x0]; strb w2, [x3], #1; b f`
const ECHO: [u32; 7] = [
    0x5280_6021,
    0xB900_3001,
    0xB940_1801,
    0x3727_FFE1,
    0xB940_0002,
    0x3800_1462,
    0x17FF_FFFC,
];
/// Where [`ECHO`]'s polling loop starts, past the write that switches the
/// UART on.
const ECHO_POLL: u64 = 8;

#[test]
fn a_guest_receives_nothing_until_it_switches_the_receiver_on() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    load(&mut m, RAM_BASE, &ECHO);
    let buffer = RAM_BASE + 0x1000;
    m.reg_write(Reg::X0, UART0_BASE);
    m.reg_write(Reg::X3, buffer);
    let capacity = rusty_box_aarch64::board::SERIAL_INPUT_CAPACITY;
    // At reset UARTCR.UARTEN is clear (DDI 0183F Table 3-1): the bytes wait.
    assert_eq!(m.serial(0).expect("UART0").input_room(), capacity);
    assert_eq!(m.serial(0).expect("UART0").send(b"ok"), 2);
    assert_eq!(m.serial(0).expect("UART0").input_room(), capacity - 2);
    m.reg_write(Reg::Pc, RAM_BASE + ECHO_POLL);
    let out = m.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(200),
    ));
    assert_eq!(out.stop, StopReason::BudgetExhausted);
    let mut got = [0u8; 2];
    m.mem_read(buffer, &mut got).expect("RAM");
    assert_eq!(got, [0, 0], "the polling loop saw RXFE throughout");
    // Switched on, the receiver takes them.
    m.reg_write(Reg::Pc, RAM_BASE);
    let out = m.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(200),
    ));
    assert_eq!(out.stop, StopReason::BudgetExhausted);
    m.mem_read(buffer, &mut got).expect("RAM");
    assert_eq!(&got, b"ok");
    // The buffer, and the holding register (UARTLCR_H.FEN is clear).
    assert_eq!(m.serial(0).expect("UART0").input_room(), capacity + 1);
}

#[test]
fn replay_preserves_uart_order_and_partial_acceptance_at_real_boundaries() {
    use rusty_box_aarch64::replay::{Action, Effect, ReplayError, replay};

    let buffer = RAM_BASE + 0x1000;
    let boot = |ram| {
        let mut m = bare(ram, rusty_box_aarch64::NoInstrumentation);
        load(&mut m, RAM_BASE, &ECHO);
        m.reg_write(Reg::X0, UART0_BASE);
        m.reg_write(Reg::X3, buffer);
        m
    };
    let mut first_ram = vec![0; RAM_LEN];
    let mut second_ram = vec![0; RAM_LEN];
    let mut first = boot(&mut first_ram);
    let filler = [b'x'; rusty_box_aarch64::board::SERIAL_INPUT_CAPACITY + 8];
    let log = [
        Action::Serial {
            port: 0,
            bytes: b"A",
        }
        .record(&mut first)
        .unwrap(),
        Action::Text("B").record(&mut first).unwrap(),
        Action::Tap(Key::C).record(&mut first).unwrap(),
        Action::Step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(500),
        ))
        .record(&mut first)
        .unwrap(),
        Action::Serial {
            port: 0,
            bytes: &filler,
        }
        .record(&mut first)
        .unwrap(),
        Action::Text("!").record(&mut first).unwrap(),
    ];
    assert_eq!(log[0].before, log[2].before);
    assert!(matches!(log[4].effect, Effect::Serial(Some(n)) if n > 0 && n < filler.len()));
    assert_eq!(log[5].effect, Effect::Text(Typed::Refused { delivered: 0 }));

    let mut second = boot(&mut second_ram);
    replay(&mut second, &log).unwrap();
    for machine in [&mut first, &mut second] {
        let mut bytes = [0; 4];
        machine.mem_read(buffer, &mut bytes).unwrap();
        assert_eq!(&bytes, b"ABc\0");
    }

    // An incorrect start is refused before input or execution. A different
    // accepted count aborts the remaining actions without retrying a byte.
    assert!(matches!(
        replay(&mut second, &log),
        Err(ReplayError::WrongStart { index: 0, .. })
    ));
    let mut other_ram = vec![0; RAM_LEN];
    let mut other = boot(&mut other_ram);
    let mut wrong = log;
    wrong[0].effect = Effect::Serial(Some(0));
    assert!(matches!(
        replay(&mut other, &wrong),
        Err(ReplayError::Diverged { index: 0, .. })
    ));
    assert_eq!(other.ticks(), 0);
    assert_eq!(
        other.serial(0).unwrap().input_room(),
        rusty_box_aarch64::board::SERIAL_INPUT_CAPACITY - 1
    );
}

#[test]
fn the_terminal_keyboard_types_what_an_xterm_sends() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    load(&mut m, RAM_BASE, &ECHO);
    let buffer = RAM_BASE + 0x1000;
    m.reg_write(Reg::X0, UART0_BASE);
    m.reg_write(Reg::X3, buffer);

    let mut keyboard = m.keyboard();
    assert_eq!(keyboard.type_text("Hi!\n"), Typed::All { delivered: 4 });
    assert!(keyboard.tap(Key::Up));
    assert!(keyboard.key(Key::CtrlL, KeyAction::Press));
    assert!(keyboard.tap(Key::C));
    assert!(keyboard.key(Key::CtrlL, KeyAction::Release));
    assert!(keyboard.tap(Key::F1));
    assert_eq!(
        keyboard.type_text("\u{20AC}"),
        Typed::Unmappable {
            delivered: 0,
            ch: '\u{20AC}'
        }
    );
    let out = m.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(500),
    ));
    assert_eq!(out.stop, StopReason::BudgetExhausted);
    let expected = b"Hi!\r\x1b[A\x03\x1bOP";
    let mut got = [0u8; 12];
    m.mem_read(buffer, &mut got).expect("RAM");
    assert_eq!(&got[..expected.len()], expected);
    assert_eq!(got[expected.len()], 0, "nothing more arrived");

    // A full input buffer refuses a whole character rather than half of one.
    let filler = vec![b'x'; 2 * rusty_box_aarch64::board::SERIAL_INPUT_CAPACITY];
    let sent = m.serial(0).expect("UART0").send(&filler);
    assert!(sent < filler.len(), "the buffer is bounded");
    assert_eq!(m.serial(0).expect("UART0").input_room(), 0);
    assert_eq!(m.keyboard().type_text("c"), Typed::Refused { delivered: 0 });
    // Let the guest read until exactly two bytes are free.
    for _ in 0..100 {
        if m.serial(0).expect("UART0").input_room() == 2 {
            break;
        }
        let out = m.step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(1),
        ));
        assert_eq!(
            out.progress,
            Progress::Instructions(rusty_box_core::InstructionCount::new(1)),
            "the echo loop keeps running"
        );
    }
    assert_eq!(m.serial(0).expect("UART0").input_room(), 2);
    let mut keyboard = m.keyboard();
    assert!(
        !keyboard.tap(Key::Up),
        "ESC [ A needs three bytes, two are free"
    );
    assert_eq!(keyboard.type_text("ab"), Typed::All { delivered: 2 });
    assert_eq!(keyboard.type_text("c"), Typed::Refused { delivered: 0 });
    assert!(m.serial(1).is_none(), "virt has one UART");
}

/// Code written against the shared `Machine` trait — the same function an
/// x86 machine runs — types a line and reads back what the guest echoed.
fn echo_through_any_machine<M: Machine>(machine: &mut M, text: &str) -> Result<usize, M::Error> {
    let typed = machine.keyboard().type_text(text);
    assert_eq!(
        typed,
        Typed::All {
            delivered: text.chars().count()
        }
    );
    let sent = machine.serial(0).map_or(0, |mut port| port.send(b"!"));
    let outcome = machine.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(1000),
    ))?;
    assert!(!outcome.is_terminal());
    assert_eq!(
        outcome.progress(),
        Progress::Instructions(rusty_box_core::InstructionCount::new(1000))
    );
    Ok(sent)
}

#[test]
fn the_shared_machine_verbs_drive_this_machine_too() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    load(&mut m, RAM_BASE, &ECHO);
    let buffer = RAM_BASE + 0x1000;
    m.reg_write(Reg::X0, UART0_BASE);
    m.reg_write(Reg::X3, buffer);
    let Ok(sent) = echo_through_any_machine(&mut m, "ls\n");
    assert_eq!(sent, 1);
    let mut got = [0u8; 4];
    m.mem_read(buffer, &mut got).expect("RAM");
    assert_eq!(&got, b"ls\r!");
}

#[derive(Default)]
struct Watcher {
    executed: u64,
    retired: u64,
    branches: u64,
    exceptions: Vec<ExceptionTaken>,
    stores: Vec<MemoryAccess>,
}

impl Instrumentation for Watcher {
    fn before_execution(&mut self, _pc: u64, _insn: u32) {
        self.executed += 1;
    }

    fn after_execution(&mut self, _pc: u64, _insn: u32) {
        self.retired += 1;
    }

    fn branch(&mut self, _from: u64, _to: u64) {
        self.branches += 1;
    }

    fn exception(&mut self, taken: ExceptionTaken) {
        self.exceptions.push(taken);
    }

    fn memory_access(&mut self, access: MemoryAccess) {
        if access.direction == Direction::Write {
            self.stores.push(access);
        }
    }
}

/// `str x1, [x0]; svc #7; b .`
const STORE_THEN_SVC: [u32; 3] = [0xF900_0001, 0xD400_00E1, SPIN];

#[test]
fn an_observer_sees_instructions_stores_and_exceptions() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, Watcher::default());
    load(&mut m, RAM_BASE, &STORE_THEN_SVC);
    let vector = RAM_BASE + 0x3000;
    m.sysreg_write(SysReg::VBAR_EL1, vector).expect("VBAR");
    load(&mut m, vector + 0x200, &[SPIN]);
    m.reg_write(Reg::X0, RAM_BASE + 0x800);
    m.reg_write(Reg::X1, 0xFEED);
    let out = m.emu_start(RAM_BASE, Some(vector + 0x200), None);
    assert_eq!(out.stop, StopReason::ExitReached);
    let w = m.instrumentation();
    assert_eq!(w.executed, 2);
    assert_eq!(
        w.retired, 1,
        "the SVC raised an exception instead of retiring"
    );
    assert_eq!(w.branches, 0);
    assert_eq!(w.stores.len(), 1);
    assert_eq!(w.stores[0].address.get(), RAM_BASE + 0x800);
    assert_eq!(w.stores[0].value, 0xFEED);
    assert_eq!(w.exceptions.len(), 1);
    let svc = w.exceptions[0];
    assert_eq!(svc.kind, ExceptionKind::Synchronous(ExceptionClass::Svc));
    assert_eq!(svc.return_address, RAM_BASE + 8, "SVC returns past itself");
    assert_eq!(svc.vector, vector + 0x200);
    assert_eq!(svc.syndrome, (0x15 << 26) | (1 << 25) | 7);
    assert_eq!(svc.fault_address, None);
}

static STOP: AtomicBool = AtomicBool::new(false);

#[test]
fn a_raised_stop_flag_ends_every_run_until_lowered() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    load(&mut m, RAM_BASE, &[SPIN]);
    m.set_stop_flag(&STOP);
    STOP.store(true, Ordering::Relaxed);
    let out = m.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(1000),
    ));
    assert_eq!(
        (out.stop, out.progress),
        (
            StopReason::StopRequested,
            Progress::Instructions(rusty_box_core::InstructionCount::new(0))
        )
    );
    assert!(out.is_terminal());
    assert_eq!(
        m.step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(10)))
            .stop,
        StopReason::StopRequested
    );
    STOP.store(false, Ordering::Relaxed);
    assert_eq!(
        m.step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(1000)
        ))
        .progress,
        Progress::Instructions(rusty_box_core::InstructionCount::new(1000))
    );
}

/// `hvc #0; b .` with x0 the PSCI function.
const HVC: [u32; 2] = [0xD400_0002, SPIN];
const PSCI_SYSTEM_OFF: u64 = 0x8400_0008;
const PSCI_SYSTEM_RESET: u64 = 0x8400_0009;

#[test]
fn psci_power_off_sticks_until_the_host_resets() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    load(&mut m, RAM_BASE, &HVC);
    let reset_x0 = m.reg_read(Reg::X0);
    m.reg_write(Reg::X0, PSCI_SYSTEM_OFF);
    assert_eq!(
        m.step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(10)
        ))
        .stop,
        StopReason::PoweredOff
    );
    assert_eq!(m.power().state(), PowerState::PoweredOff);
    let again = m.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(10),
    ));
    assert_eq!(
        (again.stop, again.progress),
        (
            StopReason::PoweredOff,
            Progress::Instructions(rusty_box_core::InstructionCount::new(0))
        )
    );
    let ticks = m.ticks();
    m.power().reset();
    assert_eq!(m.power().state(), PowerState::Running);
    assert_eq!(
        m.reg_read(Reg::Pc),
        RAM_BASE,
        "a bare machine starts at the base of RAM"
    );
    assert_eq!(
        m.reg_read(Reg::X0),
        reset_x0,
        "registers are back at their reset values"
    );
    assert_eq!(m.ticks(), ticks, "guest time carries on across a reset");
    let mut code = [0u8; 4];
    m.mem_read(RAM_BASE, &mut code).expect("RAM");
    assert_eq!(
        u32::from_le_bytes(code),
        HVC[0],
        "RAM a boot does not load is kept"
    );
}

#[test]
fn a_reset_request_is_the_hosts_when_asked() {
    let mut ram = vec![0u8; RAM_LEN];
    let config = VirtConfig {
        on_reset_request: OnResetRequest::Stop,
        ..VirtConfig::DEFAULT
    };
    let mut m = MachineBuilder::new(config)
        .ram(ram_size())
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })
        .expect("builds");
    load(&mut m, RAM_BASE, &HVC);
    m.reg_write(Reg::X0, PSCI_SYSTEM_RESET);
    let out = m.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(10),
    ));
    assert_eq!(out.stop, StopReason::ResetRequested);
    assert!(out.is_terminal());
}

/// `ldr w1, [x0]; b .`
const LOAD: [u32; 2] = [0xB940_0001, SPIN];

/// The power button holds its GPIO line high for 100 ms of guest time: on
/// the board's own layout the first line, 0, alone; on QEMU's, line 3,
/// where QEMU's `virt` wires it, alone. `GPIODATA` at offset 0x3FC reads
/// every line.
#[test]
fn the_power_button_holds_its_gpio_line_for_100_ms() {
    use rusty_box_aarch64::{DeviceLayout, InterruptMap};
    for (layout, line) in [(DeviceLayout::Board, 0x01), (DeviceLayout::QemuVirt, 0x08)] {
        let mut ram = vec![0u8; RAM_LEN];
        let mut m = MachineBuilder::new(VirtConfig {
            layout,
            interrupts: InterruptMap::own(layout),
            ..VirtConfig::DEFAULT
        })
        .ram(ram_size())
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })
        .expect("builds");
        load(&mut m, RAM_BASE, &LOAD);
        let gpio_data = layout.windows().gpio.get() + 0x3FC;
        m.reg_write(Reg::X0, gpio_data);
        let read = m.emu_start(RAM_BASE, Some(RAM_BASE + 4), None);
        assert_eq!(read.stop, StopReason::ExitReached);
        assert_eq!(m.reg_read(Reg::X1), 0, "{layout}: every line low");
        m.power().press_power_button();
        let hold = m
            .ticks_to_next_timer_deadline()
            .expect("the release is scheduled");
        assert_eq!(
            hold,
            VirtConfig::DEFAULT.ips.get() / 10,
            "100 ms of guest time"
        );
        let read = m.emu_start(RAM_BASE, Some(RAM_BASE + 4), None);
        assert_eq!(read.stop, StopReason::ExitReached);
        assert_eq!(
            m.reg_read(Reg::X1),
            line,
            "{layout}: the button's line alone is high while held"
        );
        assert_eq!(
            m.step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(
                hold
            )))
            .stop,
            StopReason::BudgetExhausted
        );
        let read = m.emu_start(RAM_BASE, Some(RAM_BASE + 4), None);
        assert_eq!(read.stop, StopReason::ExitReached);
        assert_eq!(m.reg_read(Reg::X1), 0, "{layout}: and low once released");
        assert_eq!(m.ticks_to_next_timer_deadline(), None);
    }
}

#[test]
fn guest_reads_the_supplied_pl031_epoch() {
    use core::time::Duration;

    use rusty_box_aarch64::RtcEpoch;

    for (epoch, expected) in [
        (
            RtcEpoch::from_duration(Duration::new(42, 900_000_000)).unwrap(),
            42,
        ),
        (RtcEpoch::from_unix_seconds(-1), u64::from(u32::MAX)),
        (RtcEpoch::from_unix_seconds((1_i64 << 32) + 77), 77),
    ] {
        let mut ram = vec![0u8; RAM_LEN];
        let mut machine = MachineBuilder::new(VirtConfig::DEFAULT.with_rtc_epoch(epoch))
            .ram(ram_size())
            .bare()
            .build_in(MemoryLoan {
                ram: &mut ram,
                vars: &mut [],
            })
            .unwrap();
        load(&mut machine, RAM_BASE, &[0xB940_0022, SPIN]); // ldr w2,[x1]
        machine.reg_write(Reg::X1, RTC_BASE);
        let out = machine.emu_start(RAM_BASE, Some(RAM_BASE + 4), Some(2));
        assert_eq!(out.stop, StopReason::ExitReached);
        assert_eq!(machine.reg_read(Reg::X2), expected);
    }
}

/// `str w3, [x0, #0xc]` (RTCCR) to start the RTC, `str w1, [x0, #4]`
/// (RTCMR), then poll RTCRIS until it is set:
/// `ldr w2, [x0, #0x14]; cbz w2, .-4; b .`
const RTC_MATCH_POLL: [u32; 5] = [0xB900_0C03, 0xB900_0401, 0xB940_1402, 0x34FF_FFE2, SPIN];

/// A guest that starts the RTC and sets its match register one second
/// ahead sees the raw status rise as the RTC reaches it, masked or not: the
/// write arms the alarm, and the run loop takes the new deadline at once.
#[test]
fn the_rtc_alarm_a_guest_arms_fires_on_time() {
    let ips = 1_000_000;
    let config = VirtConfig {
        ips: rusty_box_core::ClockHz::new(ips).expect("a non-zero rate"),
        ..VirtConfig::DEFAULT
    };
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = MachineBuilder::new(config)
        .ram(ram_size())
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })
        .expect("builds");
    load(&mut m, RAM_BASE, &RTC_MATCH_POLL);
    m.reg_write(Reg::X0, RTC_BASE);
    m.reg_write(Reg::X1, (VirtConfig::DEFAULT_RTC_EPOCH + 1) & 0xFFFF_FFFF);
    m.reg_write(Reg::X3, 1);
    let out = m.emu_start(RAM_BASE, Some(RAM_BASE + 16), Some(4 * ips));
    assert_eq!(out.stop, StopReason::ExitReached);
    assert!(
        m.ticks() > ips,
        "not before a second has passed: {}",
        m.ticks()
    );
    assert!(m.ticks() < ips + 16, "and as soon as it has: {}", m.ticks());
}

/// `at s1e1r, x0; b .`
const AT_S1E1R: [u32; 2] = [0xD508_7800, SPIN];

/// A successful `AT` reports in QEMU's 64-bit `PAR_EL1` format: the page,
/// RES1 bit 11, NS, and Outer Shareable for Device memory, which is what
/// every data access is with the MMU off.
#[test]
fn address_translation_reports_par_el1_as_qemu_does() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    load(&mut m, RAM_BASE, &AT_S1E1R);
    m.reg_write(Reg::X0, RAM_BASE + 0x1234);
    let out = m.emu_start(RAM_BASE, Some(RAM_BASE + 4), None);
    assert_eq!(out.stop, StopReason::ExitReached);
    let (res1, ns, outer_shareable) = (1 << 11, 1 << 9, 2 << 7);
    assert_eq!(
        m.sysreg_read(SysReg::PAR_EL1),
        Ok((RAM_BASE + 0x1000) | res1 | ns | outer_shareable)
    );
}

/// `br x1; nop; b .`
const BRANCH_THROUGH_X1: [u32; 3] = [0xD61F_0020, 0xD503_201F, SPIN];

/// Under TCR_EL1.TBI0 a branch to a tagged address drops the tag (Arm ARM
/// `AArch64.BranchAddr`; ARMv8.0 has no TBID to exempt instructions), so the
/// guest runs at the untagged address.
#[test]
fn a_branch_drops_the_tag_under_top_byte_ignore() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    load(&mut m, RAM_BASE, &BRANCH_THROUGH_X1);
    m.sysreg_write(SysReg::TCR_EL1, 1 << 37).expect("TCR_EL1");
    let target = RAM_BASE + 8;
    m.reg_write(Reg::X1, (0x5A << 56) | target);
    let out = m.emu_start(RAM_BASE, Some(target), Some(10));
    assert_eq!(out.stop, StopReason::ExitReached);
    assert_eq!(m.reg_read(Reg::Pc), target);
}

#[test]
fn native_checkpoint_resumes_with_the_matching_image_generation() {
    use rusty_box_aarch64::disk::Disk;
    use rusty_box_aarch64::snapshot::{ArmSnapshotFault, MachineSnapshotFault};
    use rusty_box_bximage::checkpoint::{
        BoundDisk, CheckpointFault, DiskBinding, DiskGeneration, DiskSlot, MediaIdentity,
    };
    use rusty_box_bximage::disk::{AttachableDisk, Attachment};
    use rusty_box_bximage::raw::RawDisk;
    use rusty_box_bximage::storage::SliceStoreMut;

    fn construct(
        ram: &mut [u8],
        generation: u8,
        access: rusty_box_aarch64::disk::Access,
    ) -> VirtMachine<LentStorage<'_>, NoEl2> {
        let contents = Box::leak(Box::new([0x42; 512]));
        let disk = RawDisk::open(SliceStoreMut::new(contents)).unwrap();
        let disk = Attachment::borrow_writable(Box::leak(Box::new(AttachableDisk::new(disk))));
        let binding = DiskBinding::new(
            DiskSlot::new(0),
            MediaIdentity::from_bytes([7; 32]),
            DiskGeneration::from_bytes([generation; 32]),
        );
        let disk = Disk::from_attachment(BoundDisk::new(binding, disk).into_attachment());
        let disk = match access {
            rusty_box_aarch64::disk::Access::ReadOnly => disk.read_only(),
            rusty_box_aarch64::disk::Access::ReadWrite => disk,
        };
        MachineBuilder::new(VirtConfig::DEFAULT)
            .ram(ram_size())
            .bare()
            .virtio_disk(disk)
            .build_in(MemoryLoan { ram, vars: &mut [] })
            .unwrap()
    }

    let mut ram = vec![0; RAM_LEN];
    use rusty_box_aarch64::disk::Access;
    let mut source = construct(&mut ram, 1, Access::ReadWrite);
    load(&mut source, RAM_BASE, &ADD);
    let slice = source.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(1),
    ));
    assert_eq!(slice.stop, StopReason::BudgetExhausted);
    assert_eq!(source.reg_read(Reg::X0), 42);
    let mut checkpoint = Vec::new();
    assert!(matches!(
        source.save_snapshot(&mut checkpoint),
        Err(rusty_box_core::SnapError::Rejected(
            ArmSnapshotFault::Machine(MachineSnapshotFault::UnboundDisk)
        ))
    ));
    source.save_bound_snapshot(&mut checkpoint).unwrap();

    let mut incorrect_ram = vec![0; RAM_LEN];
    let mut incorrect = construct(&mut incorrect_ram, 2, Access::ReadWrite);
    incorrect.reg_write(Reg::X0, 900);
    assert!(matches!(
        incorrect.restore_bound_snapshot(&mut checkpoint.as_slice()),
        Err(rusty_box_core::SnapError::Rejected(
            ArmSnapshotFault::Machine(MachineSnapshotFault::DiskBinding(
                CheckpointFault::GenerationMismatch { .. }
            ))
        ))
    ));
    assert_eq!(incorrect.reg_read(Reg::X0), 900);

    let mut read_only_ram = vec![0; RAM_LEN];
    let mut read_only = construct(&mut read_only_ram, 1, Access::ReadOnly);
    assert!(matches!(
        read_only.restore_bound_snapshot(&mut checkpoint.as_slice()),
        Err(rusty_box_core::SnapError::Rejected(
            ArmSnapshotFault::Machine(MachineSnapshotFault::DiskAccessMismatch)
        ))
    ));

    let mut restored_ram = vec![0; RAM_LEN];
    let mut restored = construct(&mut restored_ram, 1, Access::ReadWrite);
    restored
        .restore_bound_snapshot(&mut checkpoint.as_slice())
        .unwrap();
    assert_eq!(restored.reg_read(Reg::Pc), RAM_BASE + 4);
    let slice = restored.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(1),
    ));
    assert_eq!(slice.stop, StopReason::BudgetExhausted);
    assert_eq!(restored.reg_read(Reg::X0), 43);
}

/// A host write of SPSel while the processor is at EL0 leaves SP_EL0
/// selected — EL0 has no other stack pointer — so the state is still one a
/// snapshot can record and restore.
#[test]
fn spsel_written_at_el0_keeps_sp_el0() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    let at_el0 = Pstate {
        el: El::El0,
        sp_sel: false,
        ..m.pstate()
    };
    assert_eq!(m.set_pstate(at_el0), Ok(()));
    assert_eq!(m.sysreg_write(SysReg::SPSEL, 1), Ok(()));
    assert!(!m.pstate().sp_sel);
    let mut image = Vec::new();
    m.save_snapshot(&mut image).expect("a snapshot saves");
    assert_eq!(m.restore_snapshot(&mut image.as_slice()), Ok(()));
    assert_eq!(
        (m.pstate().el, m.power().state()),
        (El::El0, PowerState::Running)
    );
}

/// An image another version of the machine wrote — here, the version before
/// this one, whose layout differs — is refused before anything changes: the
/// machine keeps its state and keeps running.
#[test]
fn a_snapshot_of_an_earlier_version_is_refused_and_changes_nothing() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    load(&mut m, RAM_BASE, &ADD);
    let mut image = Vec::new();
    m.save_snapshot(&mut image).expect("a snapshot saves");
    // The image starts with its 8-byte magic and then its version.
    let version = u32::from_le_bytes(image[8..12].try_into().expect("four bytes"));
    image[8..12].copy_from_slice(&(version - 1).to_le_bytes());
    assert_eq!(
        m.step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(2)
        ))
        .stop,
        StopReason::BudgetExhausted
    );
    let before = (m.cpu_snapshot(), m.ram().to_vec());
    assert!(m.restore_snapshot(&mut image.as_slice()).is_err());
    assert_eq!(
        (m.cpu_snapshot(), m.ram().to_vec()),
        before,
        "a refused image changes nothing"
    );
    assert_eq!(m.power().state(), PowerState::Running);
    image[8..12].copy_from_slice(&version.to_le_bytes());
    assert_eq!(
        m.restore_snapshot(&mut image.as_slice()),
        Ok(()),
        "the same image at this version restores"
    );
    assert_eq!(m.reg_read(Reg::Pc), RAM_BASE);
}

/// `wfi; b .`
const WFI: [u32; 2] = [0xD503_207F, SPIN];

#[test]
fn a_halted_machine_lets_a_tick_budget_pass() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    load(&mut m, RAM_BASE, &WFI);
    let out = m.step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(
        5000,
    )));
    assert_eq!(out.stop, StopReason::Halted);
    assert_eq!(
        out.progress,
        Progress::Instructions(rusty_box_core::InstructionCount::new(1))
    );
    assert_eq!(m.ticks(), 5000, "time passed while it waited");
    assert!(!out.is_terminal());
    let out = m.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(5),
    ));
    assert_eq!(
        (out.stop, out.progress),
        (
            StopReason::Halted,
            Progress::Instructions(rusty_box_core::InstructionCount::new(0))
        )
    );
    assert_eq!(
        m.ticks(),
        5000,
        "an instruction budget cannot bound an idle wait"
    );
}

/// `mov x9, #300; loop: add x0, x0, x9; str x0, [x10], #8;
/// eor x1, x1, x0, lsl #1; ldur x2, [x10, #-8]; add x3, x3, x2;
/// subs x9, x9, #1; b.ne loop; b .` — 2,102 instructions of loads, stores
/// and arithmetic, then a spin.
const SLICED_LOOP: [u32; 9] = [
    0xD280_2589,
    0x8B09_0000,
    0xF800_8540,
    0xCA00_0421,
    0xF85F_8142,
    0x8B02_0063,
    0xF100_0529,
    0x54FF_FF41,
    SPIN,
];

/// The guest-visible state: the registers and RAM.
fn registers_and_ram<I: Instrumentation>(
    m: &VirtMachine<LentStorage<'_>, NoEl2, I>,
) -> (rusty_box_aarch64::CpuState, Vec<u8>) {
    (m.cpu_snapshot(), m.ram().to_vec())
}

/// However an instruction budget is cut into runs — one instruction at a
/// time, at every count that ends a run inside a block of straight-line
/// code, or all at once — the machine ends in the same state after the
/// same instructions.
#[test]
fn every_slicing_of_a_run_ends_in_the_same_state() {
    const TOTAL: u64 = 2_200;
    let run = |slice: u64| {
        let mut ram = vec![0u8; RAM_LEN];
        let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
        load(&mut m, RAM_BASE, &SLICED_LOOP);
        m.reg_write(Reg::X10, RAM_BASE + 0x8000);
        // The loop's accumulators start at zero.
        for reg in [Reg::X0, Reg::X1, Reg::X3] {
            m.reg_write(reg, 0);
        }
        let mut done = 0;
        while done < TOTAL {
            let out = m.step(RunBudget::Instructions(
                rusty_box_core::InstructionCount::new(slice.min(TOTAL - done)),
            ));
            assert_eq!(out.stop, StopReason::BudgetExhausted);
            done += out
                .progress
                .instructions()
                .map_or(0, rusty_box_core::InstructionCount::get);
        }
        assert_eq!(m.instructions(), TOTAL);
        registers_and_ram(&m)
    };
    let whole = run(TOTAL);
    // x3 sums x0 after each iteration k, which is 300 + 299 + ... (k terms).
    assert_eq!(
        whole.0.x[3],
        (1..=300u64).map(|k| 300 * k - k * (k - 1) / 2).sum::<u64>(),
        "the loop's sum"
    );
    for slice in [1, 2, 3, 5, 7, 11, 13, 31, 32, 33, 64, 100, 1000] {
        assert!(run(slice) == whole, "runs of {slice} instructions");
    }
}

/// Set up the GIC for SPI 40 and unmask IRQs, then `str w2, [x1, #0x204]`
/// (GICD_ISPENDR1: SPI 40 pending) followed by three `add x20, x20, #1`
/// and `b .`; the IRQ vector records x20 and ELR_EL1 (`mov x21, x20;
/// mrs x22, elr_el1; b .`). Source:
///
/// ```text
/// _start: ldr x0, =0x40001000 ; msr vbar_el1, x0
///         ldr x1, =0x08001000 ; mov w2, #1        ; str w2, [x1]          // GICD_CTLR
///         mov w2, #(1 << 8)   ; str w2, [x1, #0x104]                      // ISENABLER1
///         ldr x3, =0x08002000 ; mov w4, #1        ; str w4, [x3]          // GICC_CTLR
///         mov w4, #0xff       ; str w4, [x3, #4]                          // GICC_PMR
///         mov x20, #0         ; msr daifclr, #2
///         str w2, [x1, #0x204]                                            // ISPENDR1
///         add x20, x20, #1    ; add x20, x20, #1  ; add x20, x20, #1 ; b .
///         .org 0x1280         // IRQ, current EL with SP_ELx
///         mov x21, x20        ; mrs x22, elr_el1  ; b .
/// ```
const PEND_THEN_COUNT: &[(u64, u32)] = &[
    (0x00, 0x5800_0280),
    (0x04, 0xD518_C000),
    (0x08, 0x5800_0281),
    (0x0C, 0x5280_0022),
    (0x10, 0xB900_0022),
    (0x14, 0x5280_2002),
    (0x18, 0xB901_0422),
    (0x1C, 0x5800_0223),
    (0x20, 0x5280_0024),
    (0x24, 0xB900_0064),
    (0x28, 0x5280_1FE4),
    (0x2C, 0xB900_0464),
    (0x30, 0xD280_0014),
    (0x34, 0xD503_42FF),
    (0x38, 0xB902_0422),
    (0x3C, 0x9100_0694),
    (0x40, 0x9100_0694),
    (0x44, 0x9100_0694),
    (0x48, SPIN),
    (0x50, 0x4000_1000),
    (0x58, 0x0800_1000),
    (0x60, 0x0800_2000),
    (0x1280, 0xAA14_03F5),
    (0x1284, 0xD538_4036),
    (0x1288, SPIN),
];

/// An interrupt a store raises is taken at the very next instruction
/// boundary, before any instruction after the store runs.
#[test]
fn an_interrupt_a_store_raises_is_taken_before_the_next_instruction() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    for &(offset, word) in PEND_THEN_COUNT {
        m.mem_write(RAM_BASE + offset, &word.to_le_bytes())
            .expect("code is in RAM");
    }
    let out = m.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(100),
    ));
    assert_eq!(out.stop, StopReason::BudgetExhausted);
    assert_eq!(
        m.reg_read(Reg::X22),
        RAM_BASE + 0x3C,
        "the IRQ returns to the first add"
    );
    assert_eq!(m.reg_read(Reg::X21), 0, "no add ran before the IRQ");
}

/// `add x0, x0, #1`, forty times, then `b .`.
fn straight_line() -> Vec<u32> {
    let mut code = vec![0x9100_0400; 40];
    code.push(SPIN);
    code
}

/// An exit at any instruction of straight-line code stops the run before
/// that instruction, with exactly the instructions before it retired.
#[test]
fn an_exit_inside_straight_line_code_stops_right_before_it() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    load(&mut m, RAM_BASE, &straight_line());
    for at in 0..=40u64 {
        m.reg_write(Reg::X0, 0);
        let out = m.emu_start(RAM_BASE, Some(RAM_BASE + 4 * at), None);
        assert_eq!(
            out.stop,
            StopReason::ExitReached,
            "exit at instruction {at}"
        );
        assert_eq!(
            out.progress,
            Progress::Instructions(rusty_box_core::InstructionCount::new(at)),
            "exit at instruction {at}"
        );
        assert_eq!(
            (m.reg_read(Reg::X0), m.reg_read(Reg::Pc)),
            (at, RAM_BASE + 4 * at)
        );
    }
    // An exit nowhere on the path, and one not on an instruction boundary,
    // leave the count bound to decide.
    let out = m.emu_start(RAM_BASE, Some(RAM_BASE + 2), Some(25));
    assert_eq!(
        (out.stop, out.progress),
        (
            StopReason::BudgetExhausted,
            Progress::Instructions(rusty_box_core::InstructionCount::new(25))
        )
    );
}

/// `msr cntkctl_el1, x0; wfe; b .`
const STREAM_WFE: [u32; 3] = [0xD518_E100, 0xD503_205F, SPIN];

/// A guest that turns on the timer's event stream and sleeps in `WFE` is
/// woken by the stream's next event, which the machine schedules: with
/// `CNTKCTL_EL1.EVNTEN` and `EVNTI` = 8, bit 8 of the count first rises at
/// count 256, the first tick at which the 1 GHz count reaches it at 50 M
/// ticks/s (20 counts a tick) being 13. Without the stream nothing can end
/// the wait.
#[test]
fn the_event_stream_ends_a_wfe() {
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    load(&mut m, RAM_BASE, &STREAM_WFE);
    m.reg_write(Reg::X0, (1 << 2) | (8 << 4));
    let out = m.step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(2)));
    assert_eq!(
        (out.stop, out.progress),
        (
            StopReason::BudgetExhausted,
            Progress::Instructions(rusty_box_core::InstructionCount::new(2))
        )
    );
    assert_eq!(
        m.ticks_to_next_timer_deadline(),
        Some(13 - 2),
        "the stream's event at tick 13"
    );
    let out = m.step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(10)));
    assert_eq!(
        (out.stop, out.progress),
        (
            StopReason::BudgetExhausted,
            Progress::Instructions(rusty_box_core::InstructionCount::new(0))
        ),
        "still waiting"
    );
    let out = m.step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(
        1 + 100,
    )));
    assert_eq!(
        out.progress,
        Progress::Instructions(rusty_box_core::InstructionCount::new(100)),
        "woken at tick 13, it spins"
    );

    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    load(&mut m, RAM_BASE, &STREAM_WFE);
    m.reg_write(Reg::X0, 0);
    let out = m.step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(
        5000,
    )));
    assert_eq!(
        (out.stop, out.progress),
        (
            StopReason::Halted,
            Progress::Instructions(rusty_box_core::InstructionCount::new(2))
        )
    );
}

/// A 64-byte arm64 `Image` header (text_offset 0, so it loads at the base
/// of RAM), followed by `b .` as the kernel.
fn fake_kernel(image_size: u64) -> Vec<u8> {
    let mut k = vec![0u8; 68];
    k[16..24].copy_from_slice(&image_size.to_le_bytes());
    k[56..60].copy_from_slice(b"ARM\x64");
    k[0..4].copy_from_slice(&SPIN.to_le_bytes());
    k
}

/// A directly booted kernel is entered as Linux's arm64 boot protocol asks
/// (booting.rst §4): at its `text_offset` above the base of RAM, with `x0`
/// the device tree's address and `x1` to `x3` zero, and every other
/// general-purpose register zero too. Its device tree takes the 2 MiB block
/// after its footprint, `image_size`, and its initrd the next block.
#[test]
fn a_directly_booted_kernel_is_entered_as_the_boot_protocol_asks() {
    const MIB: u64 = 1 << 20;
    let kernel = fake_kernel(0x18_0000);
    let initrd = vec![0x5Au8; 3000];
    let image = LinuxImage::parse(&kernel).expect("an Image");
    let ram_len = 6 * MIB;
    let mut ram = vec![0u8; ram_len as usize];
    let mut m = MachineBuilder::new(VirtConfig::DEFAULT)
        .ram(RamSize::bytes(ram_len).expect("a valid size"))
        .linux(image)
        .initrd(&initrd)
        .command_line("console=ttyAMA0 quiet")
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })
        .expect("builds");
    // The kernel's 1.5 MiB footprint from the base of RAM, the device
    // tree at the 2 MiB boundary after it, the initrd at the next.
    let entry = RAM_BASE;
    let tree_at = RAM_BASE + 2 * MIB;
    let initrd_start = RAM_BASE + 4 * MIB;
    let entered =
        |m: &VirtMachine<LentStorage<'_>, NoEl2, rusty_box_aarch64::NoInstrumentation>| {
            assert_eq!(m.reg_read(Reg::Pc), entry);
            assert_eq!(m.reg_read(Reg::X0), tree_at, "x0 holds the device tree");
            // x1 to x3 zero as the protocol asks; the rest as reset leaves
            // them, the board's fill naming each.
            for n in 1..=30u8 {
                let x = Reg::x(n).expect("a general-purpose register");
                let want = if n <= 3 {
                    0
                } else {
                    0xA5A5_A5A5_A5A5_0000 | u64::from(n)
                };
                assert_eq!(m.reg_read(x), want, "x{n}");
            }
            assert_eq!(m.pstate().el, rusty_box_aarch64::El::El1);
        };
    entered(&m);

    let tree = m.device_tree().to_vec();
    let mut placed = vec![0u8; tree.len()];
    m.mem_read(tree_at, &mut placed).expect("RAM");
    assert_eq!(placed, tree, "the tree is where x0 points");
    let prop = |name: &str| {
        fdt::property(&tree, "chosen", name)
            .expect("well formed")
            .map(<[u8]>::to_vec)
    };
    assert_eq!(prop("bootargs"), Some(b"console=ttyAMA0 quiet\0".to_vec()));
    assert_eq!(
        prop("linux,initrd-start"),
        Some(initrd_start.to_be_bytes().to_vec())
    );
    assert_eq!(
        prop("linux,initrd-end"),
        Some((initrd_start + 3000).to_be_bytes().to_vec())
    );
    let mut reg = [0u8; 16];
    reg[..8].copy_from_slice(&RAM_BASE.to_be_bytes());
    reg[8..].copy_from_slice(&ram_len.to_be_bytes());
    assert_eq!(
        fdt::property(&tree, "memory@40000000", "reg"),
        Ok(Some(&reg[..]))
    );
    let mut first = [0u8; 4];
    m.mem_read(initrd_start, &mut first).expect("RAM");
    assert_eq!(first, [0x5A; 4]);

    // The kernel scribbles over itself and its registers; a reset loads it
    // afresh and enters it as before.
    m.mem_write(entry, &[0; 4]).expect("RAM");
    m.mem_write(tree_at, &[0; 16]).expect("RAM");
    let ran = m.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(3),
    ));
    assert_eq!(
        ran.progress,
        Progress::Instructions(rusty_box_core::InstructionCount::new(3))
    );
    m.reg_write(Reg::X4, 0x1234);
    m.power().reset();
    m.mem_read(entry, &mut first).expect("RAM");
    assert_eq!(u32::from_le_bytes(first), SPIN);
    m.mem_read(tree_at, &mut placed).expect("RAM");
    assert_eq!(placed, tree, "and the device tree with it");
    entered(&m);

    // In 4 MiB the initrd's block, after the tree's, is the end of RAM;
    // in 2 MiB the tree's is.
    let mut small = vec![0u8; RAM_LEN];
    let refused = MachineBuilder::new(VirtConfig::DEFAULT)
        .ram(ram_size())
        .linux(image)
        .initrd(&initrd)
        .build_in(MemoryLoan {
            ram: &mut small,
            vars: &mut [],
        });
    assert_eq!(
        refused.err(),
        Some(BuildError::Placement(PlacementError::InitrdDoesNotFit))
    );
    let mut smaller = vec![0u8; 2 * MIB as usize];
    let refused = MachineBuilder::new(VirtConfig::DEFAULT)
        .ram(RamSize::bytes(2 * MIB).expect("a valid size"))
        .linux(image)
        .build_in(MemoryLoan {
            ram: &mut smaller,
            vars: &mut [],
        });
    assert_eq!(
        refused.err(),
        Some(BuildError::Placement(PlacementError::DeviceTreeDoesNotFit))
    );
}

/// The PL011 transmits only while `UARTCR.UARTEN` and `TXE` are set (DDI
/// 0183F §3.3.8, Note); reset leaves `UARTEN` clear (Table 3-1). A character
/// written then waits in the transmit holding register with `UARTFR.BUSY`
/// and `TXFF` set, and goes out when the guest enables the UART:
///
/// ```text
/// movz x0, #0x0802, lsl #16 ; mov w5, #0x4b ; str w5, [x0]
/// ldr w6, [x0, #0x18] ; mov w1, #0x301 ; str w1, [x0, #0x30]
/// ldr w7, [x0, #0x18] ; b .
/// ```
#[test]
fn a_bare_guest_transmits_nothing_until_it_enables_the_uart() {
    const PROBE: [u32; 8] = [
        0xD2A1_0040,
        0x5280_0965,
        0xB900_0005,
        0xB940_1806,
        0x5280_6021,
        0xB900_3001,
        0xB940_1807,
        SPIN,
    ];
    let mut ram = vec![0u8; RAM_LEN];
    let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
    load(&mut m, RAM_BASE, &PROBE);
    assert_eq!(
        m.step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(4)
        ))
        .stop,
        StopReason::BudgetExhausted
    );
    let output = |m: &mut VirtMachine<LentStorage<'_>, NoEl2>| {
        m.serial(0)
            .expect("UART0")
            .take_output()
            .collect::<Vec<u8>>()
    };
    assert_eq!(output(&mut m), b"", "UARTEN is clear: nothing leaves");
    // RXFE, TXFF and BUSY: the holding register (FEN is clear) is full.
    assert_eq!(m.reg_read(Reg::X6), 0x10 | 0x20 | 0x08);
    assert_eq!(
        m.step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(4)
        ))
        .stop,
        StopReason::BudgetExhausted
    );
    assert_eq!(output(&mut m), b"K", "enabling the UART sent it");
    assert_eq!(m.reg_read(Reg::X7), 0x10 | 0x80, "RXFE and TXFE");
}

/// A kernel booted directly finds the UART as firmware leaves a console it
/// has set up: 115200 baud from the 24 MHz `UARTCLK` the device tree
/// declares (`UARTIBRD` 13, `UARTFBRD` 1), eight data bits with the FIFOs on
/// (`UARTLCR_H` 0x70), and the UART, transmitter and receiver enabled
/// (`UARTCR` 0x301); a character it writes goes out at once. The kernel
/// branches over its `Image` header to:
///
/// ```text
/// movz x0, #0x0802, lsl #16 ; ldr w1, [x0, #0x30] ; ldr w2, [x0, #0x24]
/// ldr w3, [x0, #0x28] ; ldr w4, [x0, #0x2c] ; mov w5, #0x4b
/// str w5, [x0] ; ldr w6, [x0, #0x18] ; b .
/// ```
#[test]
fn a_directly_booted_kernel_finds_the_console_set_up() {
    const MIB: u64 = 1 << 20;
    const PROBE: [u32; 9] = [
        0xD2A1_0040,
        0xB940_3001,
        0xB940_2402,
        0xB940_2803,
        0xB940_2C04,
        0x5280_0965,
        0xB900_0005,
        0xB940_1806,
        SPIN,
    ];
    let mut kernel = fake_kernel(0x10_0000);
    // `b 0x40`, over the header.
    kernel[0..4].copy_from_slice(&0x1400_0010u32.to_le_bytes());
    kernel.resize(0x40, 0);
    for word in PROBE {
        kernel.extend_from_slice(&word.to_le_bytes());
    }
    let image = LinuxImage::parse(&kernel).expect("an Image");
    let mut ram = vec![0u8; (8 * MIB) as usize];
    let mut m = MachineBuilder::new(VirtConfig::DEFAULT)
        .ram(RamSize::bytes(8 * MIB).expect("a valid size"))
        .linux(image)
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })
        .expect("builds");
    assert_eq!(
        m.step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(10)
        ))
        .stop,
        StopReason::BudgetExhausted
    );
    let regs = [Reg::X1, Reg::X2, Reg::X3, Reg::X4].map(|r| m.reg_read(r));
    assert_eq!(
        regs,
        [0x301, 13, 1, 0x70],
        "UARTCR, UARTIBRD, UARTFBRD, UARTLCR_H"
    );
    assert_eq!(
        m.serial(0)
            .expect("UART0")
            .take_output()
            .collect::<Vec<u8>>(),
        b"K"
    );
    assert_eq!(
        m.reg_read(Reg::X6),
        0x10 | 0x80,
        "RXFE and TXFE: nothing waits"
    );
    // The device tree's UART clock is the one the divisor was worked out for.
    let tree = m.device_tree().to_vec();
    let clock = fdt::property(&tree, "clock", "clock-frequency").expect("well formed");
    let declared = rusty_box_aarch64::board::UART_CLOCK.get() as u32;
    assert_eq!(clock, Some(&declared.to_be_bytes()[..]));
    // A reset sets it up again.
    m.power().reset();
    assert_eq!(
        m.step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(10)
        ))
        .stop,
        StopReason::BudgetExhausted
    );
    assert_eq!(
        m.serial(0)
            .expect("UART0")
            .take_output()
            .collect::<Vec<u8>>(),
        b"K"
    );
}

/// DDI 0183F §3.4.4: the receive timeout interrupt is raised when the
/// receive FIFO holds something and nothing more has arrived for 32 bit
/// periods. At 115200 baud from the 24 MHz `UARTCLK` (`UARTIBRD` 13,
/// `UARTFBRD` 1) that is 512 × (13 + 1/64) = 6664 cycles, 13883.3 ticks of
/// a machine running 50 million a second, so the guest polling `UARTRIS`
/// sees `RTRIS` from the first load at or after tick 13884 past the
/// arrival — however the run is sliced. The guest sets the UART up, enables
/// `RTIM` and polls:
///
/// ```text
/// movz x0, #0x0802, lsl #16 ; mov w1, #13 ; str w1, [x0, #0x24]
/// mov w1, #1 ; str w1, [x0, #0x28] ; mov w1, #0x70 ; str w1, [x0, #0x2c]
/// mov w1, #0x40 ; str w1, [x0, #0x38] ; mov w1, #0x301 ; str w1, [x0, #0x30]
/// 1: ldr w2, [x0, #0x3c] ; tbz w2, #6, 1b ; b .
/// ```
#[test]
fn the_receive_timeout_comes_32_bit_periods_after_the_last_character() {
    const PROBE: [u32; 14] = [
        0xD2A1_0040,
        0x5280_01A1,
        0xB900_2401,
        0x5280_0021,
        0xB900_2801,
        0x5280_0E01,
        0xB900_2C01,
        0x5280_0801,
        0xB900_3801,
        0x5280_6021,
        0xB900_3001,
        0xB940_3C02,
        0x3637_FFE2,
        SPIN,
    ];
    const DONE: u64 = RAM_BASE + 0x34;
    let elapsed = |slice: u64| {
        let mut ram = vec![0u8; RAM_LEN];
        let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
        load(&mut m, RAM_BASE, &PROBE);
        m.set_exits(&[DONE]).expect("one exit");
        assert_eq!(
            m.step(RunBudget::Instructions(
                rusty_box_core::InstructionCount::new(100)
            ))
            .stop,
            StopReason::BudgetExhausted
        );
        assert_eq!(m.serial(0).expect("UART0").send(b"a"), 1);
        let arrived = m.ticks();
        assert_eq!(
            m.step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(
                13_000
            )))
            .stop,
            StopReason::BudgetExhausted,
            "not yet"
        );
        loop {
            match m
                .step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(
                    slice,
                )))
                .stop
            {
                StopReason::ExitReached => break,
                StopReason::BudgetExhausted => {
                    assert!(m.ticks() - arrived < 20_000, "the timeout never came")
                }
                other => panic!("{other:?}"),
            }
        }
        m.ticks() - arrived
    };
    let whole = elapsed(1 << 20);
    // The load that sees RTRIS runs at tick 13884 or 13885 past the
    // arrival, and the branch after it: the exit is two ticks later.
    assert!((13_884 + 2..=13_885 + 2).contains(&whole), "{whole}");
    for slice in [1, 7, 1000] {
        assert_eq!(elapsed(slice), whole, "slices of {slice} ticks");
    }
}

/// Setting `RTIM` with a character waiting starts the count at the write
/// (DDI 0183F Table 3-15, note a: the mask acts as an enable), and the
/// guest polling `UARTRIS` sees `RTRIS` 32 bit periods later, at the same
/// tick however the run is sliced. The guest sets the UART up with `RTIM`
/// clear, waits for a character, then sets `RTIM` and polls:
///
/// ```text
/// movz x0, #0x0802, lsl #16 ; mov w1, #13 ; str w1, [x0, #0x24]
/// mov w1, #1 ; str w1, [x0, #0x28] ; mov w1, #0x70 ; str w1, [x0, #0x2c]
/// mov w1, #0x301 ; str w1, [x0, #0x30]
/// 1: ldr w2, [x0, #0x18] ; tbnz w2, #4, 1b
/// mov w1, #0x40 ; str w1, [x0, #0x38]
/// 2: ldr w2, [x0, #0x3c] ; tbz w2, #6, 2b ; b .
/// ```
#[test]
fn the_receive_timeout_counts_from_the_write_that_sets_rtim() {
    const PROBE: [u32; 16] = [
        0xD2A1_0040,
        0x5280_01A1,
        0xB900_2401,
        0x5280_0021,
        0xB900_2801,
        0x5280_0E01,
        0xB900_2C01,
        0x5280_6021,
        0xB900_3001,
        0xB940_1802,
        0x3727_FFE2,
        0x5280_0801,
        0xB900_3801,
        0xB940_3C02,
        0x3637_FFE2,
        SPIN,
    ];
    const POLL: u64 = RAM_BASE + 0x34;
    const DONE: u64 = RAM_BASE + 0x3C;
    let elapsed = |slice: u64| {
        let mut ram = vec![0u8; RAM_LEN];
        let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
        load(&mut m, RAM_BASE, &PROBE);
        assert_eq!(
            m.step(RunBudget::Instructions(
                rusty_box_core::InstructionCount::new(100)
            ))
            .stop,
            StopReason::BudgetExhausted
        );
        assert_eq!(m.serial(0).expect("UART0").send(b"a"), 1);
        m.set_exits(&[POLL]).expect("one exit");
        assert_eq!(
            m.step(RunBudget::Instructions(
                rusty_box_core::InstructionCount::new(100)
            ))
            .stop,
            StopReason::ExitReached,
            "RTIM set"
        );
        let set = m.ticks();
        m.set_exits(&[DONE]).expect("one exit");
        loop {
            match m
                .step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(
                    slice,
                )))
                .stop
            {
                StopReason::ExitReached => break,
                StopReason::BudgetExhausted => {
                    assert!(m.ticks() - set < 20_000, "the timeout never came")
                }
                other => panic!("{other:?}"),
            }
        }
        m.ticks() - set
    };
    let whole = elapsed(1 << 20);
    // The count starts at the store that sets RTIM, the instruction before
    // the poll, so it is due 13884 ticks from that store, 13883 from the
    // poll's first load. The poll's loads run at even ticks from there, so
    // the one at 13884 sees RTRIS, and the exit is two ticks later.
    assert_eq!(whole, 13_884 + 2);
    for slice in [1, 7, 1000] {
        assert_eq!(elapsed(slice), whole, "slices of {slice} ticks");
    }
}

/// A receive timeout counting when the guest latches a divisor without a
/// baud clock (`UARTIBRD` 0, invalid, or 0xFFFF with a fraction, which
/// aborts reception, DDI 0183F §3.3.6) keeps the deadline it started with.
/// A snapshot taken then restores into a fresh machine identical to the
/// one saved, and both run on to the same state, `RTRIS` seen at the same
/// tick. The guest sets the UART up as above, waits for a character, then
/// writes `UARTIBRD` and `UARTFBRD` from w3 and w4, latches them and polls:
///
/// ```text
/// movz x0, #0x0802, lsl #16 ; mov w1, #13 ; str w1, [x0, #0x24]
/// mov w1, #1 ; str w1, [x0, #0x28] ; mov w1, #0x70 ; str w1, [x0, #0x2c]
/// mov w1, #0x40 ; str w1, [x0, #0x38] ; mov w1, #0x301 ; str w1, [x0, #0x30]
/// 1: ldr w2, [x0, #0x18] ; tbnz w2, #4, 1b
/// str w3, [x0, #0x24] ; str w4, [x0, #0x28] ; mov w1, #0x70 ; str w1, [x0, #0x2c]
/// 2: ldr w2, [x0, #0x3c] ; tbz w2, #6, 2b ; b .
/// ```
#[test]
fn a_receive_timeout_left_without_a_baud_clock_survives_a_snapshot() {
    const PROBE: [u32; 20] = [
        0xD2A1_0040,
        0x5280_01A1,
        0xB900_2401,
        0x5280_0021,
        0xB900_2801,
        0x5280_0E01,
        0xB900_2C01,
        0x5280_0801,
        0xB900_3801,
        0x5280_6021,
        0xB900_3001,
        0xB940_1802,
        0x3727_FFE2,
        0xB900_2403,
        0xB900_2804,
        0x5280_0E01,
        0xB900_2C01,
        0xB940_3C02,
        0x3637_FFE2,
        SPIN,
    ];
    const POLL: u64 = RAM_BASE + 0x44;
    const DONE: u64 = RAM_BASE + 0x4C;
    let run_to_done = |m: &mut VirtMachine<LentStorage<'_>, NoEl2>| {
        m.set_exits(&[DONE]).expect("one exit");
        assert_eq!(
            m.step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(
                20_000
            )))
            .stop,
            StopReason::ExitReached,
            "RTRIS came"
        );
        let mut image = Vec::new();
        m.save_snapshot(&mut image).expect("a snapshot saves");
        (m.ticks(), registers_and_ram(m), image)
    };
    for (ibrd, fbrd) in [(0, 0), (0xFFFF, 1)] {
        let mut ram = vec![0u8; RAM_LEN];
        let mut m = bare(&mut ram, rusty_box_aarch64::NoInstrumentation);
        load(&mut m, RAM_BASE, &PROBE);
        m.reg_write(Reg::X3, ibrd);
        m.reg_write(Reg::X4, fbrd);
        assert_eq!(
            m.step(RunBudget::Instructions(
                rusty_box_core::InstructionCount::new(100)
            ))
            .stop,
            StopReason::BudgetExhausted
        );
        assert_eq!(m.serial(0).expect("UART0").send(b"a"), 1);
        let arrived = m.ticks();
        assert_eq!(
            m.step(RunBudget::Instructions(
                rusty_box_core::InstructionCount::new(20)
            ))
            .stop,
            StopReason::BudgetExhausted
        );
        assert!(
            (POLL..DONE).contains(&m.reg_read(Reg::Pc)),
            "UARTIBRD {ibrd:#x}: latched, polling"
        );
        let mut image = Vec::new();
        m.save_snapshot(&mut image).expect("a snapshot saves");

        let mut fresh_ram = vec![0u8; RAM_LEN];
        let mut fresh = bare(&mut fresh_ram, rusty_box_aarch64::NoInstrumentation);
        assert_eq!(
            fresh.restore_snapshot(&mut image.as_slice()),
            Ok(()),
            "UARTIBRD {ibrd:#x}: the image restores"
        );
        let mut again = Vec::new();
        fresh.save_snapshot(&mut again).expect("a snapshot saves");
        assert!(
            again == image,
            "UARTIBRD {ibrd:#x}: the restored machine is the one saved"
        );

        let unsaved = run_to_done(&mut m);
        let restored = run_to_done(&mut fresh);
        let elapsed = unsaved.0 - arrived;
        assert!(
            (13_884 + 2..=13_885 + 2).contains(&elapsed),
            "UARTIBRD {ibrd:#x}: the count kept its deadline: {elapsed}"
        );
        assert!(
            restored == unsaved,
            "UARTIBRD {ibrd:#x}: both ran to the same state"
        );
    }
}

#[test]
fn a_machine_that_cannot_be_built_says_why() {
    let mut ram = vec![0u8; RAM_LEN];
    let wrong = MachineBuilder::new(VirtConfig::DEFAULT)
        .ram(RamSize::mib(8).expect("a valid size"))
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        });
    assert_eq!(
        wrong.err(),
        Some(BuildError::LentRamSize {
            lent: RAM_LEN as u64,
            configured: 8 << 20
        })
    );

    let too_big = fake_kernel(64 << 20);
    let image = LinuxImage::parse(&too_big).expect("an Image");
    let mut ram = vec![0u8; RAM_LEN];
    let placement = MachineBuilder::new(VirtConfig::DEFAULT)
        .ram(ram_size())
        .linux(image)
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        });
    assert_eq!(
        placement.err(),
        Some(BuildError::Placement(PlacementError::KernelDoesNotFit))
    );

    let code = [0u8; 16];
    let variables = [0x11u8; 8];
    let mut ram = vec![0xABu8; RAM_LEN];
    let mut vars = [0x22u8; 32];
    let tree = MachineBuilder::new(VirtConfig::DEFAULT)
        .ram(ram_size())
        .device_tree(b"definitely not a device tree")
        .firmware(&code)
        .variables(&variables)
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut vars,
        });
    assert_eq!(
        tree.err(),
        Some(BuildError::DeviceTree(
            rusty_box_aarch64::boot::DeviceTreeError::NotADeviceTree
        ))
    );
    // Everything that can fail is checked before the loan is written.
    assert!(
        ram.iter().all(|&b| b == 0xAB),
        "a refused build leaves the lent RAM alone"
    );
    assert_eq!(vars, [0x22; 32], "and the lent variable store");

    // Flash bank 1 decodes the lent array on every boot, so every boot holds
    // it to the bank's 64 MiB.
    let mut ram = vec![0u8; RAM_LEN];
    let mut oversized = vec![0u8; (64 << 20) + 1];
    let vars = MachineBuilder::new(VirtConfig::DEFAULT)
        .ram(ram_size())
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut oversized,
        });
    assert_eq!(vars.err(), Some(BuildError::VariablesTooLarge));

    assert_eq!(RamSize::bytes(4097), None, "not a whole number of pages");
    assert_eq!(RamSize::mib(0), None);
}

/// A machine moves to another thread, owned or lent, as the guide says.
#[test]
fn a_machine_can_move_to_another_thread() {
    fn moves<T: Send>() {}
    moves::<VirtMachine<LentStorage<'static>, NoEl2>>();
    moves::<VirtMachine<LentStorage<'static>, WithEl2>>();
    #[cfg(feature = "alloc")]
    moves::<VirtMachine<rusty_box_aarch64::OwnedStorage, NoEl2>>();
    #[cfg(feature = "alloc")]
    moves::<VirtMachine<rusty_box_aarch64::OwnedStorage, WithEl2>>();
}

/// The board has the counter rate and the GIC its configuration names: a
/// guest reads the rate in `CNTFRQ_EL0` and the SPIs in
/// `GICD_TYPER.ITLinesNumber`, and the priority bits as the bits of
/// `GICC_PMR` that exist. A processor whose architecture fixes its rate at
/// 1 GHz refuses another, and a rate out of range is no rate at all.
#[cfg(feature = "alloc")]
#[test]
fn the_board_has_the_counter_and_gic_its_configuration_names() {
    use rusty_box_aarch64::board::{GIC_CPU_BASE, GIC_DIST_BASE};
    use rusty_box_aarch64::{CounterRate, CpuModel, GicShape, PriorityBits, SpiCount};
    // ldr w2, [x1]; str w3, [x4]; ldr w5, [x4]
    const PROGRAM: [u32; 3] = [0xB940_0022, 0xB900_0083, 0xB940_0085];
    let config = VirtConfig {
        counter: CounterRate::new(24_000_000).expect("a rate BSA allows"),
        gic: GicShape {
            spis: SpiCount::new(256).expect("a count the GIC-400 allows"),
            priority_bits: PriorityBits::Seven,
        },
        ..VirtConfig::DEFAULT
    };
    let mut ram = vec![0u8; ram_size().get() as usize];
    let mut m = MachineBuilder::new(config)
        .ram(ram_size())
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })
        .expect("a Cortex-A57 counts at any rate BSA allows");
    assert_eq!(m.sysreg_read(SysReg::CNTFRQ_EL0), Ok(24_000_000));
    for (offset, word) in PROGRAM.iter().enumerate() {
        m.mem_write(RAM_BASE + 4 * offset as u64, &word.to_le_bytes())
            .expect("in RAM");
    }
    m.reg_write(Reg::X1, GIC_DIST_BASE + 4);
    m.reg_write(Reg::X3, 0xFF);
    m.reg_write(Reg::X4, GIC_CPU_BASE + 4);
    assert_eq!(
        m.step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(3)
        ))
        .stop,
        StopReason::BudgetExhausted
    );
    assert_eq!(
        m.reg_read(Reg::X2) & 0x1F,
        256 / 32,
        "GICD_TYPER.ITLinesNumber"
    );
    assert_eq!(m.reg_read(Reg::X5), 0xFE, "GICC_PMR: seven priority bits");

    let armv9 = VirtConfig {
        cpu: CpuModel::Armv9p2,
        ..config
    };
    match MachineBuilder::new(armv9).ram(ram_size()).bare().build() {
        Err(BuildError::FixedCounterRate(refused)) => {
            assert_eq!(
                (refused.model, refused.asked),
                (CpuModel::Armv9p2, config.counter)
            );
        }
        Err(e) => panic!("refused otherwise: {e}"),
        Ok(_) => panic!("an Armv9.2 processor counts at 1 GHz alone"),
    }
    for refused in [0, CounterRate::MIN_HZ - 1, CounterRate::MAX_HZ + 1] {
        assert_eq!(CounterRate::new(refused), None, "{refused} Hz");
    }
    assert_eq!(CounterRate::DEFAULT.hz().get(), 1_000_000_000);
}

/// A host's tree is refused where it names an interrupt for one of the
/// board's devices other than the one the interrupt map wires it to: QEMU's
/// own tree, on the board's own map for QEMU's layout, names its first
/// virtio transport's SPI 16 where the map has SPI 3, and on QEMU's map but
/// for the transports', the first transport's 16 again. On the map it was
/// written for it builds, and the guest's tree names the SPIs the devices
/// drive; a map moving only the PCIe host's INTA to INTD, which no device
/// drives, builds too. Each on QEMU's layout, where the tree puts the
/// devices: on the board's own, the tree is refused for its addresses. The
/// board's own map for its own layout wires four transports before the
/// PCIe host's lines, so on QEMU's layout, of 32 transports, it is refused
/// before any tree is read.
#[cfg(feature = "alloc")]
#[test]
fn a_host_tree_must_name_the_interrupts_the_map_wires() {
    use rusty_box_aarch64::board::VIRTIO_MMIO_BASE;
    use rusty_box_aarch64::machine::{HostTreeAddress, HostTreeInterrupt, TreeDevice};
    use rusty_box_aarch64::{
        DeviceLayout, InterruptMap, InterruptMapError, InterruptSource, PhysAddr, Spi,
    };
    const HOST_TREE: &[u8] = include_bytes!("../assets/qemu-virt-a57-256m.dtb");
    let spi = |n| Spi::new(n).expect("an SPI");
    let build_in = |layout, interrupts| {
        MachineBuilder::new(VirtConfig {
            interrupts,
            layout,
            ..VirtConfig::DEFAULT
        })
        .ram(ram_size())
        .device_tree(HOST_TREE)
        .firmware(&SPIN.to_le_bytes())
        .build()
    };
    let build = |interrupts| build_in(DeviceLayout::QemuVirt, interrupts);
    let qemu = qemu_virt_interrupts();
    let other_virtio = InterruptMap {
        virtio: spi(200),
        ..qemu
    };
    for (map, refused) in [
        (
            InterruptMap::own(DeviceLayout::QemuVirt),
            HostTreeInterrupt {
                source: InterruptSource::Virtio,
                named: Some(spi(16)),
                wired: spi(3),
            },
        ),
        (
            other_virtio,
            HostTreeInterrupt {
                source: InterruptSource::Virtio,
                named: Some(spi(16)),
                wired: spi(200),
            },
        ),
    ] {
        match build(map) {
            Err(BuildError::HostTreeInterrupt(e)) => assert_eq!(e, refused, "{map:?}"),
            Err(e) => panic!("refused otherwise: {e}"),
            Ok(_) => panic!("{map:?}: the tree names other interrupts"),
        }
    }
    match build(InterruptMap::DEFAULT) {
        Err(BuildError::InterruptMap(refused)) => assert_eq!(
            refused,
            InterruptMapError::Shared {
                first: InterruptSource::Virtio,
                second: InterruptSource::PcieIntx,
                spi: spi(7),
            }
        ),
        Err(e) => panic!("refused otherwise: {e}"),
        Ok(_) => panic!("the board's own layout's map wires 4 transports, not 32"),
    }
    let m = build(qemu).expect("the map the tree was written for");
    assert_eq!(
        fdt::property(m.device_tree(), "pl011@9000000", "interrupts"),
        Ok(Some(&[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 4][..]))
    );
    // The PCIe host's INTA to INTD no device drives, the bus having none,
    // so its `interrupt-map` is the tree's own.
    let other_pcie = InterruptMap {
        pcie_intx: spi(8),
        ..qemu
    };
    assert!(build(other_pcie).is_ok());

    // On the board's own layout, QEMU's tree puts the devices where the
    // board has none: its first node, a virtio transport, at 0x0A00_0000.
    match build_in(DeviceLayout::Board, qemu) {
        Err(BuildError::HostTreeAddress(refused)) => assert_eq!(
            refused,
            HostTreeAddress {
                device: TreeDevice::Virtio,
                named: PhysAddr::new(0x0A00_0000),
                board: PhysAddr::new(VIRTIO_MMIO_BASE),
            }
        ),
        Err(e) => panic!("refused otherwise: {e}"),
        Ok(_) => panic!("QEMU's tree names QEMU's addresses"),
    }
}

/// The devices drive the SPIs the configuration's interrupt map gives
/// them, and the GICv2m frame reports its own in `MSI_TYPER` (BSA DEN0094C
/// I.9.1). A guest arms the GPIO for a rising edge on the power button's
/// line; the host presses it; the guest then reads the GPIO's SPI pending
/// in `GICD_ISPENDRn` where the map puts it, and not where the board's own
/// map would. A map the GIC cannot hold is refused.
#[cfg(feature = "alloc")]
#[test]
fn the_board_wires_the_interrupt_map_its_configuration_names() {
    use rusty_box_aarch64::board::{GIC_DIST_BASE, GIC_V2M_BASE};
    use rusty_box_aarch64::{
        GicShape, InterruptMap, InterruptMapError, InterruptSource, MsiCount, MsiExtent, MsiSpis,
        Spi, SpiCount,
    };
    // str w3, [x1, #0x40c]   (GPIOIEV: rising)
    // str w3, [x1, #0x410]   (GPIOIE)
    // ldr w5, [x4]           (GICD_ISPENDRn of the map's GPIO SPI)
    // ldr w6, [x7]           (GICD_ISPENDRn of the default's)
    // ldr w8, [x9]           (MSI_TYPER)
    const PROGRAM: [u32; 5] = [
        0xB904_0C23,
        0xB904_1023,
        0xB940_0085,
        0xB940_00E6,
        0xB940_0128,
    ];
    let ispendr = |intid: u32| GIC_DIST_BASE + 0x200 + 4 * u64::from(intid / 32);
    let spi = |n| Spi::new(n).expect("an SPI");
    let map = InterruptMap {
        gpio: spi(300),
        msi: MsiSpis {
            first: spi(400),
            count: MsiExtent::Count(MsiCount::new(48).expect("a count")),
        },
        ..InterruptMap::DEFAULT
    };
    let config = VirtConfig {
        interrupts: map,
        ..VirtConfig::DEFAULT
    };
    let mut ram = vec![0u8; ram_size().get() as usize];
    let mut m = MachineBuilder::new(config)
        .ram(ram_size())
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })
        .expect("the map fits the GIC");
    for (offset, word) in PROGRAM.iter().enumerate() {
        m.mem_write(RAM_BASE + 4 * offset as u64, &word.to_le_bytes())
            .expect("in RAM");
    }
    let default_gpio = InterruptMap::DEFAULT.gpio.intid();
    m.reg_write(Reg::X1, GPIO_BASE);
    // The power button's line on the board's own layout, the first.
    m.reg_write(Reg::X3, 1 << 0);
    m.reg_write(Reg::X4, ispendr(332));
    m.reg_write(Reg::X7, ispendr(default_gpio));
    m.reg_write(Reg::X9, GIC_V2M_BASE + 8);
    assert_eq!(
        m.step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(2)
        ))
        .stop,
        StopReason::BudgetExhausted
    );
    m.power().press_power_button();
    assert_eq!(
        m.step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(3)
        ))
        .stop,
        StopReason::BudgetExhausted
    );
    assert_eq!(m.reg_read(Reg::X5), 1 << (332 % 32), "SPI 300, INTID 332");
    assert_eq!(
        m.reg_read(Reg::X6) & (1 << (default_gpio % 32)),
        0,
        "nothing at the board's own GPIO SPI"
    );
    assert_eq!(m.reg_read(Reg::X8), (432 << 16) | 48, "MSI_TYPER");

    // The board's own map gives the frame every SPI from INTID 64, after
    // the devices' 11 lines, however many the GIC has.
    let fewest_for_the_default = SpiCount::new(64).expect("a count");
    for (spis, count) in [(SpiCount::DEFAULT, 448), (fewest_for_the_default, 32)] {
        let config = VirtConfig {
            gic: GicShape {
                spis,
                ..GicShape::DEFAULT
            },
            ..VirtConfig::DEFAULT
        };
        let mut ram = vec![0u8; ram_size().get() as usize];
        let mut m = MachineBuilder::new(config)
            .ram(ram_size())
            .bare()
            .build_in(MemoryLoan {
                ram: &mut ram,
                vars: &mut [],
            })
            .expect("the default map fits");
        m.mem_write(RAM_BASE, &PROGRAM[4].to_le_bytes())
            .expect("in RAM");
        m.reg_write(Reg::X9, GIC_V2M_BASE + 8);
        assert_eq!(
            m.step(RunBudget::Instructions(
                rusty_box_core::InstructionCount::new(1)
            ))
            .stop,
            StopReason::BudgetExhausted
        );
        assert_eq!(m.reg_read(Reg::X8), (64 << 16) | count, "{spis:?}");
    }

    let small = SpiCount::new(256).expect("a count");
    let past = VirtConfig {
        gic: GicShape {
            spis: small,
            ..GicShape::DEFAULT
        },
        ..config
    };
    match MachineBuilder::new(past).ram(ram_size()).bare().build() {
        Err(BuildError::InterruptMap(refused)) => assert_eq!(
            refused,
            InterruptMapError::OutsideGic {
                source: InterruptSource::Gpio,
                spis: small
            }
        ),
        Err(e) => panic!("refused otherwise: {e}"),
        Ok(_) => panic!("a GIC of 256 SPIs has no SPI 300"),
    }
}

/// The processor is the model the configuration names: its ID registers
/// (FEAT_SME2 is `ID_AA64PFR1_EL1.SME` = 2), its `MIDR_EL1`, the system
/// counter's frequency, which `CNTPCT_EL0` counts at, and the device tree's
/// processor node and L2 node, whose caches are the ones that model
/// reports: the Cortex-A57's 48 KiB instruction cache and 512 KiB L2, the
/// Armv9.2 model's 32 KiB and 256 KiB.
#[cfg(feature = "alloc")]
#[test]
fn the_processor_is_the_model_the_configuration_names() {
    use rusty_box_aarch64::CpuModel;
    /// A tree QEMU 11.1.2 generated for its `virt`, as a host may hand one.
    const HOST_TREE: &[u8] = include_bytes!("../assets/qemu-virt-a57-256m.dtb");

    let cases: [(CpuModel, u64, u64, u64, &[u8], [u32; 2]); 2] = [
        (
            CpuModel::CortexA57,
            0x411F_D073,
            1_000_000_000,
            0,
            b"arm,cortex-a57\0",
            [48 * 1024, 512 * 1024],
        ),
        (
            CpuModel::Armv9p2,
            0x000F_0520,
            1_000_000_000,
            2,
            b"arm,armv8\0",
            [32 * 1024, 256 * 1024],
        ),
    ];
    for (model, midr, counter_hz, sme, compatible, [i_cache, l2_cache]) in cases {
        let config = VirtConfig {
            cpu: model,
            ..VirtConfig::DEFAULT
        };
        let mut m = MachineBuilder::new(config)
            .ram(ram_size())
            .firmware(&SPIN.to_le_bytes())
            .build()
            .expect("the machine builds");
        let pfr1 = SysReg::new(3, 0, 0, 4, 1).expect("ID_AA64PFR1_EL1");
        assert_eq!(m.sysreg_read(SysReg::MIDR_EL1), Ok(midr), "{model:?}");
        assert_eq!(
            m.sysreg_read(SysReg::CNTFRQ_EL0),
            Ok(counter_hz),
            "{model:?}"
        );
        assert_eq!(
            m.sysreg_read(pfr1).map(|v| (v >> 24) & 0xF),
            Ok(sme),
            "{model:?}: SME"
        );

        let ticks = 1_000;
        assert_eq!(
            m.step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(
                ticks
            )))
            .stop,
            StopReason::BudgetExhausted
        );
        let ips = VirtConfig::DEFAULT.ips.get();
        assert_eq!(
            m.sysreg_read(SysReg::CNTPCT_EL0),
            Ok(ticks * counter_hz / ips),
            "{model:?}"
        );

        let cpu_node = |tree, property| fdt::property(tree, "cpus/cpu@0", property);
        assert_eq!(
            cpu_node(m.device_tree(), "compatible"),
            Ok(Some(compatible)),
            "{model:?}"
        );
        for (property, value) in [
            ("reg", &[0u8, 0, 0, 0][..]),
            ("device_type", b"cpu\0"),
            ("d-cache-size", &(32u32 * 1024).to_be_bytes()),
            ("i-cache-size", &i_cache.to_be_bytes()),
        ] {
            assert_eq!(
                cpu_node(m.device_tree(), property),
                Ok(Some(value)),
                "{model:?}: {property}"
            );
        }
        assert_eq!(
            fdt::property(m.device_tree(), "cpus/l2-cache", "cache-size"),
            Ok(Some(&l2_cache.to_be_bytes()[..])),
            "{model:?}: the L2"
        );

        // A host's tree describes the processor as the host wrote it, as
        // QEMU takes a `-dtb` tree; QEMU's places and wires the devices as
        // QEMU does.
        let qemu_wired = qemu_virt::qemu_virt(config);
        let hosted = MachineBuilder::new(qemu_wired)
            .ram(ram_size())
            .device_tree(HOST_TREE)
            .firmware(&SPIN.to_le_bytes())
            .build()
            .expect("the machine builds");
        assert_eq!(
            cpu_node(hosted.device_tree(), "compatible"),
            cpu_node(HOST_TREE, "compatible"),
            "{model:?}"
        );
    }
}

/// The guest finds the disk, the device given last, where the board's
/// transport order puts it: by default after the ones before it, so on its
/// own at the first transport and above the keyboard with one; in the
/// order of the last free, at the top transport and under the keyboard. The
/// machine keeps the disk, and a snapshot names its size.
#[cfg(feature = "alloc")]
#[test]
fn a_disk_is_a_virtio_blk_the_guest_finds_and_the_machine_keeps() {
    use rusty_box_aarch64::board::{VIRTIO_MMIO_BASE, VIRTIO_MMIO_COUNT, VIRTIO_MMIO_STRIDE};
    use rusty_box_aarch64::{Disk, OwnedStorage, TransportOrder};

    /// The virtio device ID the guest reads at transport `slot`: `ldr w0,
    /// [x1]; b .` with x1 at its `DeviceID` register.
    fn device_id(m: &mut VirtMachine<OwnedStorage, NoEl2>, slot: u64) -> u64 {
        m.mem_write(RAM_BASE, &0xB940_0020u32.to_le_bytes())
            .expect("code is in RAM");
        m.mem_write(RAM_BASE + 4, &SPIN.to_le_bytes())
            .expect("code is in RAM");
        m.reg_write(Reg::Pc, RAM_BASE);
        m.reg_write(Reg::X1, VIRTIO_MMIO_BASE + VIRTIO_MMIO_STRIDE * slot + 8);
        let out = m.step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(2),
        ));
        assert_eq!(
            out.progress,
            Progress::Instructions(rusty_box_core::InstructionCount::new(2)),
            "the load and the branch ran"
        );
        m.reg_read(Reg::X0)
    }
    let build_in = |transport_order, sectors: usize, keyboard: bool| {
        let config = VirtConfig {
            transport_order,
            ..VirtConfig::DEFAULT
        };
        let builder = MachineBuilder::new(config).ram(ram_size()).bare();
        let builder = if keyboard {
            builder.virtio_keyboard()
        } else {
            builder
        };
        builder
            .virtio_disk(Disk::memory(vec![0x5A; sectors * 512]))
            .build()
            .expect("a machine with a disk builds")
    };
    let build = |sectors, keyboard| build_in(TransportOrder::DEFAULT, sectors, keyboard);

    // The board's four transports, one for each device it can plug in.
    let top = u64::from(VIRTIO_MMIO_COUNT) - 1;
    assert_eq!(top, 3);
    let mut m = build(8, false);
    assert_eq!(device_id(&mut m, 0), 2, "virtio-blk at the first transport");
    assert_eq!(device_id(&mut m, top), 0, "nothing at the last");
    let mut with_keyboard = build(8, true);
    assert_eq!(device_id(&mut with_keyboard, 0), 18, "the keyboard first");
    assert_eq!(device_id(&mut with_keyboard, 1), 2, "then the disk");
    let mut from_the_top = build_in(TransportOrder::LastFree, 8, true);
    assert_eq!(
        device_id(&mut from_the_top, top),
        18,
        "the keyboard at the top"
    );
    assert_eq!(
        device_id(&mut from_the_top, top - 1),
        2,
        "then the disk under it"
    );
    assert_eq!(device_id(&mut from_the_top, 0), 0, "nothing at the first");

    assert_eq!(m.disk().map(Disk::sectors), Some(8));
    assert_eq!(
        m.disk().and_then(Disk::memory_bytes),
        Some(&[0x5A; 8 * 512][..])
    );
    let mut image = Vec::new();
    m.save_snapshot(&mut image).expect("a snapshot saves");
    assert!(
        build(16, false)
            .restore_snapshot(&mut image.as_slice())
            .is_err(),
        "a disk of another size"
    );
    assert!(
        build_in(TransportOrder::LastFree, 8, false)
            .restore_snapshot(&mut image.as_slice())
            .is_err(),
        "the disk behind another transport"
    );
    assert_eq!(
        build(8, false).restore_snapshot(&mut image.as_slice()),
        Ok(())
    );
    // Without devices the order changes nothing, so a machine of the other
    // order takes the image.
    let bare = |transport_order| {
        MachineBuilder::new(VirtConfig {
            transport_order,
            ..VirtConfig::DEFAULT
        })
        .ram(ram_size())
        .bare()
        .build()
        .expect("a bare machine builds")
    };
    let mut bare_image = Vec::new();
    bare(TransportOrder::FirstFree)
        .save_snapshot(&mut bare_image)
        .expect("a snapshot saves");
    assert_eq!(
        bare(TransportOrder::LastFree).restore_snapshot(&mut bare_image.as_slice()),
        Ok(())
    );
}

/// Each device layout puts the devices where the guest's tree names them:
/// the PrimeCells' `PeriphID0` (PL011 0x11, PL031 0x31, PL061 0x61), every
/// virtio transport's `MagicValue`, the distributor's `GICD_TYPER` and the
/// virtual interface's `GICH_VTR` each read at the address the node's unit
/// address and `reg` give, and nothing answers where the other layout has
/// its first transport. A snapshot of one layout is refused by a machine of
/// the other.
/// The guest's loads run from RAM's base, over the tree firmware is given,
/// which the machine keeps its own copy of.
#[cfg(feature = "alloc")]
#[test]
fn each_device_layout_puts_the_devices_where_the_tree_names_them() {
    use rusty_box_aarch64::layout::{DeviceWindows, Window};
    use rusty_box_aarch64::{DeviceLayout, InterruptMap, OwnedStorage, PhysAddr, WithEl2};
    /// `ldr w2, [x1]; b .`
    const LOAD: [u32; 2] = [0xB940_0022, SPIN];
    let build = |layout| {
        MachineBuilder::new(VirtConfig {
            layout,
            interrupts: InterruptMap::own(layout),
            ..VirtConfig::DEFAULT
        })
        .ram(ram_size())
        .firmware(&SPIN.to_le_bytes())
        .with_el2()
        .build()
        .expect("a machine booting firmware builds")
    };
    // What the guest's load at `addr` reads, or `None` for an abort.
    let read = |m: &mut VirtMachine<OwnedStorage, WithEl2>, addr: u64| {
        for (i, word) in LOAD.iter().enumerate() {
            m.mem_write(RAM_BASE + 4 * i as u64, &word.to_le_bytes())
                .expect("code is in RAM");
        }
        m.reg_write(Reg::Pc, RAM_BASE);
        m.reg_write(Reg::X1, addr);
        m.reg_write(Reg::X2, 0x5555);
        assert_eq!(
            m.step(RunBudget::Instructions(
                rusty_box_core::InstructionCount::new(1)
            ))
            .stop,
            StopReason::BudgetExhausted
        );
        (m.reg_read(Reg::Pc) == RAM_BASE + 4).then(|| m.reg_read(Reg::X2))
    };
    // The node's `reg`, as two-cell address and size pairs.
    let reg = |m: &VirtMachine<OwnedStorage, WithEl2>, node: &str| {
        let bytes = fdt::property(m.device_tree(), node, "reg")
            .expect("well formed")
            .unwrap_or_else(|| panic!("{node} has a reg"));
        bytes
            .chunks_exact(16)
            .map(|pair| {
                let cell =
                    |at: usize| u64::from_be_bytes(pair[at..at + 8].try_into().expect("two cells"));
                Window::new(PhysAddr::new(cell(0)), cell(8))
            })
            .collect::<Vec<_>>()
    };
    let mut images = Vec::new();
    for layout in DeviceLayout::ALL {
        let w = layout.windows();
        let mut m = build(layout);
        for (name, window, id) in [
            ("serial", w.uart_window(), 0x11),
            ("rtc", w.rtc_window(), 0x31),
            ("gpio", w.gpio_window(), 0x61),
        ] {
            let node = std::format!("{name}@{:x}", window.base.get());
            assert_eq!(reg(&m, &node), [window], "{layout}: {node}");
            assert_eq!(
                read(&mut m, window.base.get() + 0xFE0),
                Some(id),
                "{layout}: {node}"
            );
        }
        let last = w.virtio.count.get() - 1;
        for slot in [0, last] {
            let transport = w.virtio.transport(slot);
            let node = std::format!("virtio@{:x}", transport.base.get());
            assert_eq!(reg(&m, &node), [transport], "{layout}: {node}");
            assert_eq!(
                read(&mut m, transport.base.get()),
                Some(0x7472_6976),
                "{layout}: {node}"
            );
            // The window's last word answers too: the transport decodes
            // all of its `reg`, its 64 KiB page on the board's own layout.
            assert_eq!(
                read(&mut m, transport.end().get() - 4),
                Some(0),
                "{layout}: {node}'s last word"
            );
        }
        let past = w.virtio.transport(last).end();
        let named = std::format!("virtio@{:x}", past.get());
        assert_eq!(
            fdt::property(m.device_tree(), &named, "reg"),
            Ok(None),
            "{layout}: no transport past the last"
        );
        let gic = std::format!("interrupt-controller@{:x}", w.gic.dist.get());
        assert_eq!(
            reg(&m, &gic),
            [
                w.gic.dist_window(),
                w.gic.cpu_window(),
                w.gic.hyp_window(),
                w.gic.vcpu_window()
            ],
            "{layout}"
        );
        assert_eq!(
            read(&mut m, w.gic.dist.get() + 4).map(|typer| typer & 0x1F),
            Some(15),
            "{layout}: GICD_TYPER"
        );
        assert_eq!(
            read(&mut m, w.gic.hyp.get() + 4),
            Some(0x9000_0003),
            "{layout}: GICH_VTR"
        );
        let pcie = std::format!("pcie@{:x}", w.pcie.ecam.base.get());
        assert_eq!(reg(&m, &pcie), [w.pcie.ecam], "{layout}");
        let mut image = Vec::new();
        m.save_snapshot(&mut image).expect("a snapshot saves");
        images.push((layout, image));
    }
    let [board, qemu] = DeviceLayout::ALL.map(DeviceLayout::windows);
    let first = |w: DeviceWindows| w.virtio.first.get();
    assert_eq!(read(&mut build(DeviceLayout::Board), first(qemu)), None);
    assert_eq!(read(&mut build(DeviceLayout::QemuVirt), first(board)), None);
    for (layout, image) in &images {
        for other in DeviceLayout::ALL {
            let restored = build(other).restore_snapshot(&mut image.as_slice());
            assert_eq!(restored.is_ok(), other == *layout, "{layout} into {other}");
        }
    }
}
