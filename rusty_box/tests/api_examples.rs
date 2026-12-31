//! The public API, exercised the way a caller writes it.
//!
//! Every function here is a worked example AND an assertion. The lib tests
//! reach into the crate's own internals; nothing else compiles this surface
//! from outside, which is how three defects reached `HEAD` — a handle method
//! that could not be called as an expression, an error type that would not
//! absorb its own sub-error, and an argument type not re-exported beside the
//! trait that hands it out. None of them was visible from inside.
//!
//! Rules for anything added here: import only through the public paths a
//! consumer would use, keep each example the shape a caller would actually
//! write, and assert a guest-visible outcome rather than "it did not panic".

#![cfg(feature = "std")]

use rusty_box::config::{BxLinAddress, BxPhyAddress};
use rusty_box::cpu::{
    CodeSize, CpuSetupMode, ExecutionMode, Fetched, LinearRange, MappingWalk, PageAccess,
    PageMapping, ResetReason, WalkStep, X86Reg,
};
use rusty_box::emulator::{
    AtaSlot, BootDevice, BootOrder, DiskGeometry, Emulator, EmulatorConfig, Ips, KeyAction,
    KeyboardInput, Machine, MachineBuilder, MemorySize, PowerState, RunBudget, RunOutcome,
    SerialPort, StopReason, Typed,
};
use rusty_box::gui::NoGui;
use rusty_box::iodev::PortE9Hack;
use rusty_box::iodev::scancodes::BxKey;
use rusty_box::{GpaPerms, GpaPlan, HostOffset, MemoryPlanError};

#[test]
fn borrowed_ram_keeps_the_guest_result_after_the_session() -> Result<(), Box<dyn std::error::Error>>
{
    use rusty_box::cpu::ProcessorActivity;
    use rusty_box::cpu::builder::BxCpuBuilder;
    use rusty_box::cpu::memory_session::{EntryMode, MemorySession, SessionStop};
    use rusty_box::cpu::registers::EAX;
    use rusty_box::memory::flat::FlatMemory;

    let mut cpu = BxCpuBuilder::new().build()?;
    let mut bytes = [0; 0x3000];
    let mut stamps = [0; FlatMemory::required_stamps(0x3000)];
    {
        let mut memory = FlatMemory::new(&mut bytes, &mut stamps)?;
        let mut session = MemorySession::new(&mut cpu, memory.loan());
        session.reset_at(EntryMode::Protected32, 0x1000, 0x2FFC)?;
        session.regs().write(EAX, 39);
        session.memory().write_phys(
            BxPhyAddress::new(0x1000),
            &[0x83, 0xC0, 3, 0xA3, 0, 0x20, 0, 0, 0xF4],
        )?;
        assert!(matches!(
            session.run_controlled(8).stop,
            SessionStop::Inactive(ProcessorActivity::Halted)
        ));
        assert_eq!(session.regs().read(EAX), 42);
    }
    assert_eq!(bytes[0x2000..0x2004], 42u32.to_le_bytes());
    Ok(())
}

/// A machine the tests can build without any file on disk: a small guest, and
/// a BIOS image that is nothing but `HLT`, so whatever the reset vector
/// resolves to inside it parks the processor on the first instruction.
const HALT_BIOS_BYTES: usize = 0x10000;

fn small_config() -> EmulatorConfig {
    EmulatorConfig {
        memory: MemorySize::bytes(4 * 1024 * 1024),
        ..EmulatorConfig::default()
    }
}

// ── Assembling a machine ────────────────────────────────────────────────────

#[test]
fn a_machine_is_assembled_by_the_builder_and_starts_at_its_reset_vector() {
    let bios = vec![0xF4u8; HALT_BIOS_BYTES];
    static DISK: &[u8] = &[0u8; 512];

    let mut machine = MachineBuilder::new(small_config())
        .gui(NoGui::new())
        .bios(&bios)
        .boot_order(BootOrder::just(BootDevice::Disk))
        .disk_static(
            AtaSlot::PRIMARY_MASTER,
            DISK,
            DiskGeometry::decode(rusty_box::emulator::EncodedChs {
                cylinders: 306,
                heads: 4,
                sectors_per_track: 17,
            })
            .unwrap(),
        )
        .build()
        .expect("build");

    let outcome = machine
        .step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(16),
        ))
        .expect("step");
    assert_eq!(
        outcome.stop,
        StopReason::Halted,
        "the reset vector must fetch from the BIOS the builder loaded"
    );
}

#[test]
fn a_machine_with_no_firmware_still_builds() {
    let machine = MachineBuilder::new(small_config()).build().expect("build");
    assert_eq!(machine.ticks(), 0);
}

// ── Where the machine's memory is ───────────────────────────────────────────

/// The complement of stepping. An execution engine that runs the guest on real
/// hardware cannot ask "where does THIS address live" per access — it installs
/// the whole map once and re-installs it when the chipset moves something.
///
/// What the map asserts here is guest-visible: low RAM is directly readable and
/// writable at the start of the allocation, the video aperture is NOT (the VGA
/// model answers it), and the firmware is readable but not writable.
#[test]
fn a_machine_states_where_its_guest_memory_lives() {
    let bios = vec![0xF4u8; HALT_BIOS_BYTES];
    let machine = MachineBuilder::new(small_config())
        .gui(NoGui::new())
        .bios(&bios)
        .build()
        .expect("build");

    let derived = machine
        .memory_plan()
        .expect("a fully resident machine has a map");
    let plan = GpaPlan::new(derived.windows()).expect("derive produces a valid plan");

    let low = plan
        .window_at(0x1000)
        .expect("the first megabyte is guest RAM");
    assert_eq!(low.gpa, 0, "low RAM starts at guest-physical zero");
    assert_eq!(
        low.host,
        HostOffset::ZERO,
        "and at the start of the allocation"
    );
    assert_eq!(low.perms, GpaPerms::RWX);

    assert!(
        plan.window_at(0x000A_8000).is_none(),
        "the video aperture is the VGA model's to answer, not the engine's"
    );
    assert!(
        plan.window_at(0xFEE0_0000).is_none(),
        "the local APIC page belongs to a processor, not to memory"
    );

    let firmware = plan
        .window_at(0xFFFF_FFF0)
        .expect("the reset vector must be fetchable");
    assert_eq!(
        firmware.perms,
        GpaPerms::RX,
        "firmware is readable and executable, and a write to it must leave the engine"
    );
}

/// The PCI hole is never RAM, whatever the guest was given. A machine with
/// more than 3 GiB gets a SECOND window at 4 GiB pointing a gigabyte lower in
/// the allocation, which cannot be exercised here — reaching that arm means
/// owning three gigabytes — so it is pinned by a unit test on the derivation
/// instead.
#[test]
fn the_pci_hole_is_never_guest_ram() {
    let machine = MachineBuilder::new(small_config()).build().expect("build");
    let derived = machine
        .memory_plan()
        .expect("a fully resident machine has a map");
    let plan = GpaPlan::new(derived.windows()).expect("derive produces a valid plan");
    assert!(plan.window_at(0xC000_0000).is_none());
}

/// `CpuSetupMode::RealMode` gives a machine whose segments are based at zero,
/// so an address a caller loads code at is the address the guest fetches from.
///
/// Reset alone does not: it leaves CS at selector 0xF000, base 0xFFFF0000, and
/// a guest set up that way fetches from the ROM aperture — filled with 0xFF,
/// which is an invalid opcode — and takes #UD before executing anything the
/// caller wrote. Every documented use of this mode loads low, so the setup
/// reloads the segments.
#[test]
fn a_real_mode_machine_fetches_from_where_the_caller_loaded_code() {
    const CODE: u64 = 0x1000;
    const MARK: u64 = 0x0800;

    // The CPU-only facade: a processor in a chosen mode with memory behind it,
    // and no firmware or devices to get in the way.
    let mut machine =
        Emulator::new_with_mode(small_config(), CpuSetupMode::RealMode).expect("build");

    // mov byte [MARK], 0x5A ; jmp $
    machine
        .virt_write(
            BxLinAddress::new(CODE),
            &[0xC6, 0x06, MARK as u8, (MARK >> 8) as u8, 0x5A, 0xEB, 0xFE],
        )
        .expect("load");
    machine.reg_write(X86Reg::Rip, CODE);

    machine
        .step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(32),
        ))
        .expect("step");

    let mut mark = [0u8; 1];
    machine
        .virt_read(BxLinAddress::new(MARK), &mut mark)
        .expect("read back");
    assert_eq!(mark[0], 0x5A, "the guest ran the store it was given");
    assert_eq!(
        machine.reg_read(X86Reg::Rip),
        CODE + 5,
        "and reached its own spin"
    );
}

/// A machine given less host memory than guest memory has no lasting map: the
/// residency map moves guest blocks between host slots as the guest touches
/// them. Saying so is better than handing an engine a map that stops being
/// true.
#[test]
fn a_partially_resident_machine_reports_that_it_has_no_stable_map() {
    let config = EmulatorConfig {
        memory: MemorySize::partially_resident(64 * 1024 * 1024, 8 * 1024 * 1024),
        ..EmulatorConfig::default()
    };
    let machine = MachineBuilder::new(config).build().expect("build");
    let refused = machine
        .memory_plan()
        .err()
        .expect("a swapping machine must not claim to have a stable map");
    assert_eq!(refused, MemoryPlanError::PartiallyResident);
}

/// Guest size and host size are one value, so a machine cannot be given more
/// RAM than its host backing by forgetting the second field. Asking for the
/// overflow file is a different constructor.
#[test]
fn a_bigger_guest_needs_the_swap_regime_asked_for_by_name() {
    let resident = MemorySize::mib(64);
    assert_eq!(resident.guest_bytes(), 64 * 1024 * 1024);
    assert_eq!(resident.host_bytes(), resident.guest_bytes());
    assert!(!resident.swaps());

    let swapping = MemorySize::partially_resident(64 * 1024 * 1024, 16 * 1024 * 1024);
    assert!(swapping.swaps());
    assert_eq!(swapping.guest_bytes(), 64 * 1024 * 1024);
    assert_eq!(swapping.host_bytes(), 16 * 1024 * 1024);

    // Bochs `BX_DEFAULT_MEM_MEGS`.
    assert_eq!(MemorySize::default(), MemorySize::mib(32));
}

/// The instruction rate is a rate, so it is a type. Every guest-visible clock
/// is calibrated from it, which is why it is not an anonymous `u32` sitting
/// next to a byte count and a block size.
#[test]
fn the_instruction_rate_is_a_named_rate() {
    let rate = Ips::new(300_000_000);
    assert_eq!(rate.per_second(), 300_000_000);
    assert_eq!(rate.per_second_u64(), 300_000_000u64);

    // Bochs config.cc `cpu: ips`.
    assert_eq!(Ips::default(), Ips::BOCHS_DEFAULT);
    assert_eq!(Ips::BOCHS_DEFAULT.per_second(), 50_000_000);
    assert_eq!(EmulatorConfig::default().ips, Ips::BOCHS_DEFAULT);
}

/// The configured size is the size the machine has: a guest addressing past
/// it gets nothing back, which is the property the number actually means.
#[test]
fn the_configured_memory_size_is_the_memory_the_machine_has() {
    let config = EmulatorConfig {
        memory: MemorySize::mib(8),
        ..EmulatorConfig::default()
    };
    let mut machine = MachineBuilder::new(config).build().expect("build");

    assert_eq!(machine.mem_size(), 8 * 1024 * 1024);

    // The last byte of guest RAM is writable and reads back.
    let last = 8 * 1024 * 1024 - 1;
    machine
        .mem_write(BxPhyAddress::new(last), &[0x5A])
        .expect("write last byte");
    assert_eq!(
        machine
            .mem_read_u8(BxPhyAddress::new(last))
            .expect("read back"),
        0x5A
    );
}

// ── Running, and knowing why it stopped ─────────────────────────────────────

#[test]
fn a_batch_reports_both_how_far_it_got_and_why_it_stopped() {
    let bios = vec![0xF4u8; HALT_BIOS_BYTES];
    let mut machine = MachineBuilder::new(small_config())
        .bios(&bios)
        .build()
        .expect("build");

    let mut executed = 0u64;
    let stop = loop {
        let outcome = machine
            .step(RunBudget::Instructions(
                rusty_box_core::InstructionCount::new(1_000),
            ))
            .expect("step");
        // One processor, so the machine answers in instructions. A machine with
        // more would answer in ticks, and `instructions()` would say `None`
        // rather than hand back a duration dressed as a count.
        executed += outcome
            .progress
            .instructions()
            .expect("a uniprocessor machine measures its progress in instructions")
            .get();

        // A caller that only needs "should I keep going" asks this instead of
        // enumerating the reasons.
        if outcome.is_terminal() {
            break outcome.stop;
        }
        match outcome.stop {
            StopReason::Halted => break outcome.stop,
            StopReason::BudgetExhausted => {}
            StopReason::GuestPowerOff
            | StopReason::CpuShutdown
            | StopReason::StopRequested
            | StopReason::EngineFault
            | StopReason::Breakpoint(_) => break outcome.stop,
        }
        assert!(executed < 100_000, "a halting guest must not run forever");
    };

    assert_eq!(stop, StopReason::Halted);
    assert!(executed > 0, "the guest executed its first instruction");
}

#[test]
fn a_halted_machine_says_how_long_until_its_next_timer() {
    let bios = vec![0xF4u8; HALT_BIOS_BYTES];
    let mut machine = MachineBuilder::new(small_config())
        .bios(&bios)
        .build()
        .expect("build");

    assert_eq!(
        machine
            .step(RunBudget::Instructions(
                rusty_box_core::InstructionCount::new(16)
            ))
            .expect("step")
            .stop,
        StopReason::Halted
    );
    // Some timer is always armed on a running machine, so an idle host knows
    // how far it may skip ahead.
    assert!(machine.ticks_to_next_timer_deadline().is_some());
}

// ── Reading the screen ──────────────────────────────────────────────────────

#[test]
fn the_screen_reads_as_a_character_grid_with_a_cursor() {
    let bios = vec![0xF4u8; HALT_BIOS_BYTES];
    let mut machine = MachineBuilder::new(small_config())
        .bios(&bios)
        .build()
        .expect("build");

    let resolution = machine.display().resolution();
    assert!(resolution.width > 0 && resolution.height > 0);

    // One expression, not a binding plus a borrow.
    let has_prompt = machine
        .display()
        .text()
        .is_some_and(|text| text.contains("login:"));
    assert!(!has_prompt, "nothing has been typed at this machine");

    let text = machine
        .display()
        .text()
        .expect("power-on state is text mode");
    // Before the video BIOS programs the CRTC there is a grid but no rows on
    // it: Bochs vgacore.cc derives the row count from the vertical display
    // end, which is still zero. A caller scraping too early sees an empty
    // screen, not a wrong one.
    assert_eq!(text.cols(), 80);
    assert_eq!(text.rows(), 0);
    assert!(text.find("login:").is_none());
    assert_eq!(text.to_text(), "");
    assert_eq!(text.row_chars(0).count(), 0, "there is no row 0 yet");
}

// ── Driving input, and learning what the guest took ─────────────────────────

#[test]
fn input_reports_what_the_guest_actually_received() {
    let bios = vec![0xF4u8; HALT_BIOS_BYTES];
    let mut machine = MachineBuilder::new(small_config())
        .bios(&bios)
        .build()
        .expect("build");

    // Nothing drains the ring on a halted BIOS. Each character is a make and
    // a translated break, two bytes, and one starts only while fewer than
    // eight wait (Bochs `service_paste_buf`'s fill threshold), so typing
    // stops before the newline and the outcome carries the resume point.
    let text = "root\n";
    let typed = machine.keyboard().type_text(text);
    assert_eq!(typed, Typed::Refused { delivered: 4 });
    // Resuming past an untypable character, rather than at it, is the whole
    // reason the outcome names one.
    let remaining: String = match typed {
        Typed::All { .. } => String::new(),
        Typed::Refused { delivered } => text.chars().skip(delivered).collect(),
        Typed::Unmappable { delivered, .. } => text.chars().skip(delivered + 1).collect(),
    };
    assert_eq!(remaining, "\n");

    // A tap follows the same threshold; a lone key and raw bytes need only
    // room in the 16-byte ring.
    assert!(
        !machine.keyboard().tap(BxKey::F1),
        "a tap waits for the ring to drain"
    );
    assert!(
        machine.keyboard().key(BxKey::CtrlL, KeyAction::Press),
        "a lone press fits"
    );
    let accepted = machine.keyboard().scancodes(&[0x3B, 0xBB]);
    assert_eq!(accepted, 2);

    // A PS/2 mouse reports nothing until the guest enables it, and this
    // guest never does.
    let moved = machine.mouse().motion(4, -2, 0, 0x01);
    assert!(!moved, "the guest has not enabled mouse reporting");
}

#[test]
fn a_full_keyboard_ring_reports_the_refusal_rather_than_swallowing_it() {
    let bios = vec![0xF4u8; HALT_BIOS_BYTES];
    let mut machine = MachineBuilder::new(small_config())
        .bios(&bios)
        .build()
        .expect("build");

    // Far more than the 16-byte ring can hold, with nothing draining it.
    let flood = [0x1Eu8; 64];
    let accepted = machine.keyboard().scancodes(&flood);
    assert!(
        accepted < flood.len(),
        "the ring cannot have taken all {} bytes",
        flood.len()
    );
}

// ── Power ───────────────────────────────────────────────────────────────────

#[test]
fn a_guest_power_off_is_a_state_the_host_can_see() {
    let bios = vec![0xF4u8; HALT_BIOS_BYTES];
    let mut machine = MachineBuilder::new(small_config())
        .bios(&bios)
        .build()
        .expect("build");

    assert_eq!(machine.power().state(), PowerState::Running);
    machine.power().reset(ResetReason::Hardware).expect("reset");
    assert_eq!(machine.power().state(), PowerState::Running);

    // The button is an ACPI event: a guest with no SCI armed ignores it, so
    // the machine stays running rather than pretending to be off.
    machine.power().press_power_button();
    assert_eq!(machine.power().state(), PowerState::Running);
}

// ── Serial and the debug console ────────────────────────────────────────────

#[test]
fn the_uart_and_the_debug_console_drain_as_bytes() {
    let bios = vec![0xF4u8; HALT_BIOS_BYTES];
    let mut machine = MachineBuilder::new(small_config())
        .bios(&bios)
        .build()
        .expect("build");

    let com1: Vec<u8> = machine
        .serial(0)
        .expect("COM1 is always modelled")
        .take_output()
        .collect();
    assert!(com1.is_empty(), "nothing has run to write to it yet");
    assert!(machine.serial(99).is_none(), "there is no UART 99");

    // The port-0xE9 console is Bochs's `port_e9_hack`, off unless the
    // configuration turns it on.
    assert!(
        machine.debug_port().is_none(),
        "the default machine has no console"
    );
    let mut with_console = MachineBuilder::new(EmulatorConfig {
        port_e9_hack: PortE9Hack::On,
        ..small_config()
    })
    .bios(&bios)
    .build()
    .expect("build");
    let e9: Vec<u8> = with_console
        .debug_port()
        .expect("the console was turned on")
        .take_output()
        .collect();
    assert!(e9.is_empty(), "nothing has run to write to it yet");
}

// ── The verbs every machine shares ──────────────────────────────────────────

/// What [`drive_any_machine`] saw.
struct Driven {
    retired: u64,
    console_bytes: usize,
    sent: usize,
    ticks: u64,
}

/// Code written against the shared `Machine` trait drives this machine as it
/// drives an AArch64 one: step, drain the console, send it a byte, press a
/// key.
fn drive_any_machine<M: Machine>(machine: &mut M) -> Result<Driven, M::Error> {
    let outcome = machine.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(16),
    ))?;
    let console_bytes = machine
        .serial(0)
        .map_or(0, |mut port| port.take_output().count());
    let sent = machine.serial(0).map_or(0, |mut port| port.send(b"x"));
    let tapped = machine.keyboard().tap(BxKey::A);
    assert!(tapped, "the keyboard took the key");
    Ok(Driven {
        retired: outcome
            .progress()
            .instructions()
            .map_or(0, rusty_box_core::InstructionCount::get),
        console_bytes,
        sent,
        ticks: machine.ticks(),
    })
}

#[test]
fn the_shared_machine_verbs_drive_this_machine_too() {
    let bios = vec![0xF4u8; HALT_BIOS_BYTES];
    let mut machine = MachineBuilder::new(small_config())
        .bios(&bios)
        .build()
        .expect("build");
    let driven = drive_any_machine(&mut machine).expect("step");
    assert!(driven.retired > 0, "the HLT at the reset vector retired");
    assert_eq!(driven.console_bytes, 0, "a BIOS of HLTs writes nothing");
    assert_eq!(driven.sent, 1, "COM1 takes host input");
    assert!(driven.ticks > 0);
}

// ── Stopping from another thread ────────────────────────────────────────────

#[test]
fn a_stop_handle_ends_a_run_from_another_thread() {
    let bios = vec![0xF4u8; HALT_BIOS_BYTES];
    let mut machine = MachineBuilder::new(small_config())
        .bios(&bios)
        .build()
        .expect("build");

    let handle = machine.stop_handle();
    assert!(!handle.is_stopping());
    std::thread::spawn(move || handle.stop())
        .join()
        .expect("join");

    let outcome = machine
        .step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(1_000_000),
        ))
        .expect("step");
    assert_eq!(outcome.stop, StopReason::StopRequested);
}

// ── Register-level use, with no firmware ────────────────────────────────────

/// Where guest code goes in a CPU-only machine: past whatever the mode setup
/// built for itself. In `FlatLong64` that is the identity page tables, and
/// code written over the PML4 simply never runs.
const CODE: u64 = CpuSetupMode::FlatLong64.first_free_physical_address();

#[test]
fn a_machine_can_be_driven_at_register_level_with_no_firmware() {
    let mut machine =
        Emulator::new_with_mode(small_config(), CpuSetupMode::FlatLong64).expect("machine");

    // mov rax, 42 ; hlt
    machine
        .mem_write(
            BxPhyAddress::new(CODE),
            &[0x48, 0xC7, 0xC0, 0x2A, 0x00, 0x00, 0x00, 0xF4],
        )
        .expect("write code");
    machine.reg_write(X86Reg::Rsp, 0x0010_0000);

    machine
        .emu_start(CODE, None, None, Some(16))
        .expect("emu_start");
    assert_eq!(machine.reg_read(X86Reg::Rax), 42);

    // The same bytes, read back three ways. Long mode's tables are an
    // identity map, so the linear and physical addresses agree.
    let mut raw = [0u8; 4];
    machine
        .mem_read(BxPhyAddress::new(CODE), &mut raw)
        .expect("mem_read");
    assert_eq!(raw[0], 0x48);
    assert_eq!(
        machine.mem_read_u8(BxPhyAddress::new(CODE)).expect("u8"),
        0x48
    );
    machine
        .virt_read(BxLinAddress::new(CODE), &mut raw)
        .expect("virt_read");
    assert_eq!(raw[0], 0x48);
    assert_eq!(
        machine.virt_to_phys(BxLinAddress::new(CODE)).expect("walk"),
        BxPhyAddress::new(CODE)
    );
}

#[test]
fn the_mode_setup_says_where_its_own_structures_end() {
    // Real mode builds nothing, so the guest owns everything.
    assert_eq!(CpuSetupMode::RealMode.first_free_physical_address(), 0);
    // The protected modes install a flat GDT in the first page.
    assert_eq!(
        CpuSetupMode::FlatProtected32.first_free_physical_address(),
        0x1000
    );
    // Long mode adds the identity page tables above it.
    assert!(
        CpuSetupMode::FlatLong64.first_free_physical_address()
            > CpuSetupMode::FlatProtected32.first_free_physical_address()
    );
}

#[test]
fn an_exit_address_ends_a_run_before_the_instruction_budget_does() {
    let mut machine =
        Emulator::new_with_mode(small_config(), CpuSetupMode::FlatLong64).expect("machine");

    // Four one-byte NOPs, then HLT.
    machine
        .mem_write(BxPhyAddress::new(CODE), &[0x90, 0x90, 0x90, 0x90, 0xF4])
        .expect("write code");
    machine.set_exits(&[CODE + 2]);

    machine
        .emu_start(CODE, None, None, Some(64))
        .expect("emu_start");
    assert_eq!(
        machine.reg_read(X86Reg::Rip),
        CODE + 2,
        "execution stops at the exit address, not at the HLT"
    );
}

/// An instruction count is a count. A caller sizing a run by it — a test, a
/// single step, a debugger stepping over a loop body — gets the number it
/// asked for, and gets it again on a machine that is busy with something else.
#[test]
fn a_run_bounded_by_an_instruction_count_retires_exactly_that_many() {
    let mut machine =
        Emulator::new_with_mode(small_config(), CpuSetupMode::FlatLong64).expect("machine");

    // Sixteen one-byte NOPs. Nothing here ends a run on its own, so whatever
    // stops it is the budget.
    machine
        .mem_write(BxPhyAddress::new(CODE), &[0x90; 16])
        .expect("write code");
    machine.reg_write(X86Reg::Rsp, 0x0010_0000);

    for count in [1u64, 3, 7] {
        machine.reg_write(X86Reg::Rip, CODE);
        machine
            .emu_start(CODE, None, None, Some(count))
            .expect("emu_start");
        assert_eq!(
            machine.reg_read(X86Reg::Rip),
            CODE + count,
            "a run of {count} one-byte instructions must land {count} bytes on"
        );
    }
}

/// An instruction count counts guest instructions, across control transfers
/// that make the decoder start a new trace.
///
/// A `call` and a `ret` each end one and begin another, and the marker this
/// port puts at a trace's end is not something the guest executed — so a run
/// of thirteen instructions through a subroutine must land where thirteen
/// instructions land, not eleven.
#[test]
fn an_instruction_count_is_not_spent_on_trace_boundaries() {
    const SUB: u64 = CODE + 0x20;
    let mut machine =
        Emulator::new_with_mode(small_config(), CpuSetupMode::FlatLong64).expect("machine");
    machine.reg_write(X86Reg::Rsp, 0x0030_0000);
    // mov rcx,2 ; call SUB ; dec rcx ; jnz back-to-the-call
    let mut main = Vec::new();
    main.extend_from_slice(&[0x48, 0xC7, 0xC1, 0x02, 0x00, 0x00, 0x00]);
    main.push(0xE8);
    main.extend_from_slice(&((SUB - (CODE + 0x0C)) as u32).to_le_bytes());
    main.extend_from_slice(&[0x48, 0xFF, 0xC9]);
    main.extend_from_slice(&[0x75, 0xF6]);
    machine
        .mem_write(BxPhyAddress::new(CODE), &main)
        .expect("main");
    // SUB: mov rdx,1 ; ret
    machine
        .mem_write(
            BxPhyAddress::new(SUB),
            &[0x48, 0xC7, 0xC2, 0x01, 0x00, 0x00, 0x00, 0xC3],
        )
        .expect("sub");

    // Two turns of the loop: mov rcx, then twice (call, mov rdx, ret, dec,
    // jnz) — one instruction each, four trace boundaries between them.
    machine
        .emu_start(CODE, None, None, Some(11))
        .expect("emu_start");
    assert_eq!(
        machine.reg_read(X86Reg::Rcx),
        0,
        "the loop ran to completion"
    );
    assert_eq!(machine.reg_read(X86Reg::Rdx), 1, "the subroutine ran");
    assert_eq!(
        machine.cpu_snapshot().icount,
        11,
        "eleven guest instructions, and nothing else, were counted"
    );
}

/// A run can be bounded by guest time instead of by instructions, which is the
/// unit a device deadline is expressed in.
///
/// The pair a caller actually wants: ask how far the next timer is, then run
/// exactly that far. Sizing the same run in instructions means guessing how
/// many of them fit in a tick, and a guest that halts retires none at all while
/// time keeps moving.
#[test]
fn a_run_can_be_bounded_by_guest_time_rather_than_by_instructions() {
    let mut machine =
        Emulator::new_with_mode(small_config(), CpuSetupMode::FlatLong64).expect("machine");
    machine
        .mem_write(BxPhyAddress::new(CODE), &[0x90; 64])
        .expect("write code");
    machine.reg_write(X86Reg::Rip, CODE);
    machine.reg_write(X86Reg::Rsp, 0x0030_0000);

    let before = machine.ticks();
    machine
        .step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(32)))
        .expect("step");
    let advanced = machine.ticks() - before;

    assert_eq!(
        advanced, 32,
        "a tick budget advances the machine's clock exactly"
    );
}

// ── Instrumentation ─────────────────────────────────────────────────────────

/// A tracer type is the monomorphized alternative to closures: no per-hook
/// dispatch, and the machine carries it in its own type.
#[derive(Default)]
struct InstructionCounter {
    executed: u64,
}

impl rusty_box::cpu::Instrumentation for InstructionCounter {
    fn before_execution(&mut self, _rip: u64, _instr: &rusty_box::cpu::Instruction) {
        self.executed += 1;
    }
}

#[test]
fn a_tracer_type_rides_along_with_the_machine() {
    let mut machine = Emulator::<InstructionCounter>::new_with_mode_and_instrumentation(
        small_config(),
        CpuSetupMode::FlatLong64,
        InstructionCounter::default(),
    )
    .expect("machine");

    machine
        .mem_write(BxPhyAddress::new(CODE), &[0x90, 0x90, 0x90, 0xF4])
        .expect("write code");
    machine
        .emu_start(CODE, None, None, Some(8))
        .expect("emu_start");

    assert!(machine.instrumentation().executed >= 3);
}

#[test]
fn one_tracer_instance_cannot_be_shared_by_several_processors() {
    let config = EmulatorConfig {
        cpu_params: rusty_box::params::BxParams::default()
            .with_topology(2, 1, 1)
            .expect("valid topology"),
        ..small_config()
    };

    let refused = MachineBuilder::new(config.clone())
        .tracer(InstructionCounter::default())
        .build();
    assert!(refused.is_err(), "an SMP machine needs one tracer each");

    // A factory mints one per processor, which is the shape that works.
    let fleet = MachineBuilder::new(config)
        .tracer_factory(InstructionCounter::default)
        .build()
        .expect("build");
    assert_eq!(fleet.cpu_count(), 2);
}

// ── Snapshots ───────────────────────────────────────────────────────────────

#[test]
fn a_snapshot_round_trips_architectural_state() {
    // A snapshot covers the whole machine, devices included, so it needs one
    // that went through hardware initialisation — a CPU-only machine has no
    // fw_cfg to serialise and says so rather than writing a partial image.
    const BASE: u64 = 0x0010_0000;
    let bios = vec![0xF4u8; HALT_BIOS_BYTES];
    let mut machine = MachineBuilder::new(small_config())
        .bios(&bios)
        .build()
        .expect("build");
    machine.reg_write(X86Reg::Rax, 0xDEAD_BEEF);
    machine
        .mem_write(BxPhyAddress::new(BASE), &[0xA5; 8])
        .expect("write");

    let mut saved = Vec::new();
    machine.save_snapshot(&mut saved).expect("save");

    machine.reg_write(X86Reg::Rax, 0);
    machine
        .mem_write(BxPhyAddress::new(BASE), &[0x00; 8])
        .expect("clobber");

    machine
        .restore_snapshot(&mut std::io::Cursor::new(&saved))
        .expect("restore");

    assert_eq!(machine.reg_read(X86Reg::Rax), 0xDEAD_BEEF);
    let mut back = [0u8; 8];
    machine
        .mem_read(BxPhyAddress::new(BASE), &mut back)
        .expect("read");
    assert_eq!(back, [0xA5; 8]);
}

// ── Fleets ──────────────────────────────────────────────────────────────────

#[test]
fn machines_are_send_so_a_fleet_is_one_per_worker() {
    let workers: Vec<_> = (0..2)
        .map(|_| {
            std::thread::spawn(|| {
                let bios = vec![0xF4u8; HALT_BIOS_BYTES];
                let mut machine = MachineBuilder::new(small_config())
                    .bios(&bios)
                    .build()
                    .expect("build");
                machine
                    .step(RunBudget::Instructions(
                        rusty_box_core::InstructionCount::new(16),
                    ))
                    .expect("step")
                    .stop
            })
        })
        .collect();

    for worker in workers {
        assert_eq!(worker.join().expect("join"), StopReason::Halted);
    }
}

// ── Reading a processor the way a debugger does ─────────────────────────────

/// A debugger reads the boot processor at its reset vector: real mode, 16-bit
/// code, CS based at 0xFFFF0000 — and the bytes there are the BIOS ROM the
/// processor fetches, through the same read Bochs's debugger makes.
#[test]
fn a_debugger_reads_the_boot_processor_at_its_reset_vector() {
    let bios = vec![0xF4u8; HALT_BIOS_BYTES];
    let mut machine = MachineBuilder::new(small_config())
        .bios(&bios)
        .build()
        .expect("machine");
    let mut cpu = machine.debug_cpu(0).expect("the boot processor");
    let view = cpu.view();
    assert_eq!(view.mode, ExecutionMode::Real);
    assert_eq!(view.code_size, CodeSize::Bits16);
    assert_eq!(view.registers.rip, 0xFFF0);
    assert_eq!(view.segment_bases.cs, BxLinAddress::new(0xFFFF_0000));

    let reset_vector = view.segment_bases.cs + view.registers.rip;
    let physical = cpu
        .dbg_xlate_linear2phy(reset_vector)
        .expect("paging is off, so every linear address maps");
    assert_eq!(
        physical.get(),
        reset_vector.get(),
        "with paging off a linear address is its physical address"
    );
    let mut bytes = [0u8; 4];
    assert_eq!(
        cpu.dbg_fetch_mem(physical, &mut bytes).expect("fetch"),
        Fetched::Valid
    );
    assert_eq!(bytes, [0xF4; 4]);
}

/// Below 1 MiB the BIOS is mapped over RAM. A debugger sees the ROM there, as
/// the processor does; a RAM read sees the RAM underneath.
#[test]
fn a_debugger_sees_the_bios_where_a_ram_read_sees_ram() {
    let bios = vec![0xF4u8; HALT_BIOS_BYTES];
    let mut machine = MachineBuilder::new(small_config())
        .bios(&bios)
        .build()
        .expect("machine");
    let mut ram = [0xAAu8; 4];
    machine
        .mem_read(BxPhyAddress::new(0xF_FFF0), &mut ram)
        .expect("RAM read");
    assert_ne!(ram, [0xF4; 4], "RAM under the BIOS is not the BIOS");
    let mut cpu = machine.debug_cpu(0).expect("the boot processor");
    let mut seen = [0u8; 4];
    assert_eq!(
        cpu.dbg_fetch_mem(BxPhyAddress::new(0xF_FFF0), &mut seen)
            .expect("fetch"),
        Fetched::Valid
    );
    assert_eq!(seen, [0xF4; 4]);
}

/// Memory with nothing behind it reads as 0xFF and says so.
#[test]
fn a_debugger_read_of_the_pci_hole_says_it_found_nothing() {
    let mut machine = MachineBuilder::new(small_config())
        .build()
        .expect("machine");
    let mut cpu = machine.debug_cpu(0).expect("the boot processor");
    let mut bytes = [0u8; 4];
    assert_eq!(
        cpu.dbg_fetch_mem(BxPhyAddress::new(0xD000_0000), &mut bytes)
            .expect("fetch"),
        Fetched::OutsideMemory
    );
    assert_eq!(bytes, [0xFF; 4]);
}

#[test]
fn a_uniprocessor_has_no_second_processor_to_read() {
    let mut machine = MachineBuilder::new(small_config())
        .build()
        .expect("machine");
    assert!(machine.debug_cpu(1).is_none());
}

/// Long mode reads as long mode, and a debugger walks the identity map the
/// mode setup built without faulting on a hole in it.
#[test]
fn a_debugger_walks_a_long_mode_processors_page_tables() {
    let mut machine = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatLong64)
        .expect("machine");
    let mapped = CpuSetupMode::FlatLong64.first_free_physical_address();
    let mut cpu = machine.debug_cpu(0).expect("the boot processor");
    let view = cpu.view();
    assert_eq!(view.mode, ExecutionMode::Long64);
    assert_eq!(view.code_size, CodeSize::Bits64);
    assert_ne!(view.efer & 0x400, 0, "EFER.LMA");
    assert_eq!(
        cpu.dbg_xlate_linear2phy(BxLinAddress::new(mapped)),
        Some(BxPhyAddress::new(mapped))
    );
    // PML4 slot 511: the mode setup maps only the low slots.
    assert_eq!(
        cpu.dbg_xlate_linear2phy(BxLinAddress::new(0xFFFF_FF80_0000_0000)),
        None
    );
}

/// A 4 MiB page reaches above 4 GiB through PSE-36: the PDE's bits 13..20
/// are physical address bits 32..39 (Bochs paging.cc `dbg_xlate_linear2phy`).
#[test]
fn a_debugger_walk_follows_a_pse36_page_above_4_gib() {
    let mut machine =
        Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatProtected32)
            .expect("machine");
    let page_directory = 0x0010_0000u64;
    // PDE 1: present, writable, 4 MiB, physical bit 32 set through PSE-36.
    machine
        .mem_write_u32_le(
            BxPhyAddress::new(page_directory + 4),
            0x0040_0083 | (1 << 13),
        )
        .expect("PDE");
    machine.reg_write(X86Reg::Cr3, page_directory);
    machine.reg_write(X86Reg::Cr4, machine.reg_read(X86Reg::Cr4) | (1 << 4));
    machine.reg_write(X86Reg::Cr0, machine.reg_read(X86Reg::Cr0) | (1 << 31));
    let mut cpu = machine.debug_cpu(0).expect("the boot processor");
    assert_eq!(
        cpu.dbg_xlate_linear2phy(BxLinAddress::new(0x0040_0123)),
        Some(BxPhyAddress::new(0x1_0040_0123))
    );
    assert_eq!(
        cpu.dbg_xlate_linear2phy(BxLinAddress::new(0x0080_0000)),
        None,
        "PDE 2 is not present"
    );
}

/// What a mapping walk reported: how it ended, and what it found.
struct Walked {
    walk: MappingWalk,
    found: Vec<PageMapping>,
}

/// Every mapping a walk of `cr3` reports below `end`, in order.
fn mappings_below(machine: &mut Emulator, cr3: u64, end: u64) -> Walked {
    let mut cpu = machine.debug_cpu(0).expect("the boot processor");
    let mut found = Vec::new();
    let walk = cpu.dbg_page_mappings_in(
        cr3,
        LinearRange {
            start: BxLinAddress::new(0),
            end: BxLinAddress::new(end),
        },
        |mapping| {
            found.push(mapping);
            WalkStep::Continue
        },
    );
    Walked { walk, found }
}

const RW_USER: PageAccess = PageAccess {
    user: true,
    writable: true,
    executable: true,
};

/// Legacy 32-bit paging: a table of 4 KiB pages and a 4 MiB PSE page, each
/// granting what every level it passes through grants — and the walk reads
/// the tables of the CR3 it is given, not the processor's own.
#[test]
fn a_mapping_walk_lists_legacy_pages_with_their_combined_rights() {
    let mut machine =
        Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatProtected32)
            .expect("machine");
    let directory = 0x0010_0000u64;
    let table = 0x0010_1000u64;
    // PDE 0: a page table, present, writable, user.
    machine
        .mem_write_u32_le(BxPhyAddress::new(directory), (table as u32) | 0x7)
        .expect("PDE 0");
    // PTE 5: user, read-only. PTE 6: supervisor, writable.
    machine
        .mem_write_u32_le(BxPhyAddress::new(table + 5 * 4), 0x0000_5005)
        .expect("PTE 5");
    machine
        .mem_write_u32_le(BxPhyAddress::new(table + 6 * 4), 0x0000_6003)
        .expect("PTE 6");
    // PDE 1: a 4 MiB page, present, writable, user.
    machine
        .mem_write_u32_le(BxPhyAddress::new(directory + 4), 0x0040_0087)
        .expect("PDE 1");
    machine.reg_write(X86Reg::Cr4, machine.reg_read(X86Reg::Cr4) | (1 << 4));
    machine.reg_write(X86Reg::Cr0, machine.reg_read(X86Reg::Cr0) | (1 << 31));
    // The processor's own CR3 points elsewhere: the walk follows `directory`.
    machine.reg_write(X86Reg::Cr3, 0x0020_0000);

    let Walked { walk, found } = mappings_below(&mut machine, directory, 0x0080_0000);

    assert_eq!(walk, MappingWalk::Complete);
    assert_eq!(
        found,
        [
            PageMapping {
                linear: BxLinAddress::new(0x5000),
                physical: BxPhyAddress::new(0x5000),
                size: 0x1000,
                access: PageAccess {
                    user: true,
                    writable: false,
                    executable: true
                },
            },
            PageMapping {
                linear: BxLinAddress::new(0x6000),
                physical: BxPhyAddress::new(0x6000),
                size: 0x1000,
                access: PageAccess {
                    user: false,
                    writable: true,
                    executable: true
                },
            },
            PageMapping {
                linear: BxLinAddress::new(0x40_0000),
                physical: BxPhyAddress::new(0x40_0000),
                size: 0x40_0000,
                access: RW_USER
            },
        ]
    );
}

/// PAE paging: a 2 MiB page, and a 4 KiB page XD withholds execution from
/// while EFER.NXE is set.
#[test]
fn a_mapping_walk_lists_pae_pages_and_honours_execute_disable() {
    let mut machine =
        Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatProtected32)
            .expect("machine");
    let pdpt = 0x0010_0000u64;
    let directory = 0x0010_1000u64;
    let table = 0x0010_2000u64;
    machine
        .mem_write_u64_le(BxPhyAddress::new(pdpt), directory | 0x1)
        .expect("PDPTE 0");
    // PDE 0: a table. PDE 1: a 2 MiB page.
    machine
        .mem_write_u64_le(BxPhyAddress::new(directory), table | 0x7)
        .expect("PDE 0");
    machine
        .mem_write_u64_le(BxPhyAddress::new(directory + 8), 0x0020_0000 | 0x87)
        .expect("PDE 1");
    // PTE 7: user, writable, execute-disable.
    machine
        .mem_write_u64_le(BxPhyAddress::new(table + 7 * 8), 0x7000 | 0x7 | (1 << 63))
        .expect("PTE 7");
    machine.reg_write(X86Reg::Efer, machine.reg_read(X86Reg::Efer) | (1 << 11));
    machine.reg_write(X86Reg::Cr4, machine.reg_read(X86Reg::Cr4) | (1 << 5));
    machine.reg_write(X86Reg::Cr3, pdpt);
    machine.reg_write(X86Reg::Cr0, machine.reg_read(X86Reg::Cr0) | (1 << 31));

    let Walked { walk, found } = mappings_below(&mut machine, pdpt, 0x0040_0000);

    assert_eq!(walk, MappingWalk::Complete);
    assert_eq!(
        found,
        [
            PageMapping {
                linear: BxLinAddress::new(0x7000),
                physical: BxPhyAddress::new(0x7000),
                size: 0x1000,
                access: PageAccess {
                    user: true,
                    writable: true,
                    executable: false
                },
            },
            PageMapping {
                linear: BxLinAddress::new(0x20_0000),
                physical: BxPhyAddress::new(0x20_0000),
                size: 0x20_0000,
                access: RW_USER
            },
        ]
    );
}

/// Long mode: the mode setup's identity map lists from address zero, the
/// visitor can stop the walk, and with paging off there is nothing to walk.
#[test]
fn a_mapping_walk_lists_a_long_mode_identity_map_and_stops_when_asked() {
    let mut machine = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatLong64)
        .expect("machine");
    let cr3 = machine.reg_read(X86Reg::Cr3);
    let mut cpu = machine.debug_cpu(0).expect("the boot processor");
    let mut first = None;
    let walk = cpu.dbg_page_mappings_in(
        cr3,
        LinearRange {
            start: BxLinAddress::new(0),
            end: BxLinAddress::new(u64::MAX),
        },
        |mapping| {
            first = Some(mapping);
            WalkStep::Stop
        },
    );
    assert_eq!(walk, MappingWalk::Stopped);
    let first = first.expect("the identity map maps address zero");
    assert_eq!(
        (first.linear, first.physical),
        (BxLinAddress::new(0), BxPhyAddress::new(0))
    );
    assert!(first.access.writable);

    let mut real =
        Emulator::new_with_mode(small_config(), CpuSetupMode::RealMode).expect("machine");
    let Walked { walk, found } = mappings_below(&mut real, 0, u64::MAX);
    assert_eq!(walk, MappingWalk::PagingOff);
    assert!(found.is_empty());
}

/// A read that ends at the top of the physical address space wraps, as
/// Bochs's does, rather than overflowing.
#[test]
fn a_debugger_read_at_the_top_of_the_address_space_is_outside_memory() {
    let mut machine = MachineBuilder::new(small_config())
        .build()
        .expect("machine");
    let mut cpu = machine.debug_cpu(0).expect("the boot processor");
    let mut bytes = [0u8; 16];
    assert_eq!(
        cpu.dbg_fetch_mem(BxPhyAddress::new(0xFFFF_FFFF_FFFF_FFF0), &mut bytes)
            .expect("fetch"),
        Fetched::OutsideMemory
    );
}

#[test]
fn a_code_size_decodes_at_its_own_width() {
    // JMP $ — two bytes at any width.
    let jump = CodeSize::Bits16.decode(&[0xEB, 0xFE]).expect("decodes");
    assert_eq!(jump.ilen(), 2);
    // MOV RAX, imm32 is seven bytes only in 64-bit code.
    let mov = CodeSize::Bits64
        .decode(&[0x48, 0xC7, 0xC0, 0x2A, 0x00, 0x00, 0x00])
        .expect("decodes");
    assert_eq!(mov.ilen(), 7);
}

/// A RAM image is RAM in storage order; below the PCI hole an offset is its
/// physical address.
#[test]
fn a_ram_image_below_the_pci_hole_is_ram_at_its_physical_address() {
    let mut machine = MachineBuilder::new(small_config())
        .build()
        .expect("machine");
    machine
        .mem_write(BxPhyAddress::new(0x1234), b"rusty")
        .expect("write");
    let mut image = [0u8; 5];
    machine
        .read_ram_image(rusty_box::emulator::RamOffset(0x1234), &mut image)
        .expect("read");
    assert_eq!(&image, b"rusty");
}
