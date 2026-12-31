# Automate an x86 PC from Rust

[First program](README.md#x86) · [CPU sessions](../rusty_box/README.md) · [Arm virt](aarch64-automation.md) · [Workstation](getting-started.md)

Use the PC when your guest expects firmware, a display, disks or a bus.
`MachineBuilder` assembles those resources. The guest runs only when you call
`step` or another execution method. Between calls you can examine the machine
and deliver input. [Set the guest calendar before building](README.md#set-guest-time-before-boot).

| Task | Jump to |
| --- | --- |
| Start the machine | [Boot a disk](#1-boot-a-machine-headless) · [Run instructions without firmware](#6-read-and-write-memory-and-registers) |
| Interact | [Screen](#2-read-the-screen) · [Serial and POST](#3-serial-in-and-out-the-debug-console-and-post-codes) · [Keyboard and mouse](#4-send-keys-text-and-mouse-input) |
| Control execution | [Budgets and breakpoints](#5-run-step-and-stop) · [Instrumentation](#7-watch-what-the-guest-does) · [Save and restore](#8-save-and-restore-a-machine) |
| Choose a runner | [Windows hypervisor](#9-what-differs-on-the-hypervisor-engine) · [Graphical runner](#10-drive-the-graphical-runner) |

## Clock and output choices

Use the default virtual clocks for ordinary execution. The optional duration in
`emu_start` now limits **guest time**, rounded up to a tick and checked between
batches. A host timeout belongs in the driver.

The [calendar seed](README.md#set-guest-time-before-boot) and device clocks
are independent. Both PC and Arm accept `rtc_epoch: RtcEpoch`. For a PC set
to local time, call `rusty_box::host_local_epoch()?` once before construction
and save its value. This replaces `RtcInitTime` and `rtc_time0`.

The PC defaults to `TimerSource::Virtual`. To drive the PIT, ACPI PM timer
and VGA retrace together from a script, set
`config.timer_source = rusty_box::TimerSource::External` before building.
Call `machine.advance_external_timers(delta)?` between runs with a
`core::time::Duration`. This replaces the Rust `sync_realtime` switch.
The API works without `std` or allocation. Virtual mode, fractional microseconds
and deltas above `u32::MAX` microseconds are rejected before any clock moves.
The calendar and CPU keep their own virtual time. Preserve the exact sequence
of deltas when [replaying](README.md#repeat-a-run).

The presentation hook in `run_interactive_with_clock` can pace a window
without changing guest clocks. The desktop `--rtc-from-host` option only
chooses the calendar seed.

The x86 interpreter derives `RDRAND` and `RDSEED` from its instruction
counter. They are predictable and unsuitable as a source of entropy.

Interactive output is opt-in. Call `set_console_writer` or `mirror_console_to_stdout`
before running. Configure boot traces with `set_interactive_trace`, fault reports
with `set_null_write_report` and CPU features with `BxParams::excluding`.
The interpreter no longer reads environment variables to select these behaviors.
Trace counts start at zero per recording on one machine. In the CSV, slots
0–255 count LAPIC vectors and 256–511 count PIC vectors. CMOS polls moved to
512–514 and ATA attempts and deliveries to 515–518 to avoid overlapping PIC
vectors. Presentation timestamps depend on the clock supplied by the caller.

## Setup

In a Cargo project next to this checkout, add the headless PC library.

```sh
cargo add --path ../rusty_box/rusty_box --no-default-features --features std
```

Expand a listing for Rust code. Programs with `fn main` can replace `src/main.rs`.
Run a boot workload with `cargo run --release`. Examples that build an empty machine
show individual API calls. Supply your boot configuration to observe an actual guest.

## 1. Boot a machine headless

The example uses a raw disk named `disk.img` with geometry 1024 cylinders, 16 heads
and 63 sectors per track. Adapt these values to your image. Put a copy of the
disk and the [two Bochs ROMs](getting-started.md#getting-the-firmware) in the working
directory. `build()` leaves the CPU at the reset vector. The first `step` prints
the reason this batch ended. A budget stop alone says nothing about boot completion.

<details>
<summary>Boot the PC from a raw disk</summary>

```rust,no_run
use rusty_box::emulator::{
    AtaSlot, BootDevice, BootOrder, DiskGeometry, EmulatorConfig, Ips, MachineBuilder, MemorySize,
    RunBudget,
};
use rusty_box::gui::NoGui;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = EmulatorConfig {
        memory: MemorySize::bytes(256 * 1024 * 1024),
        ips: Ips::BOCHS_DEFAULT,
        ..EmulatorConfig::default()
    };

    let bios = std::fs::read("BIOS-bochs-latest")?;
    let vga_bios = std::fs::read("VGABIOS-lgpl-latest.bin")?;

    let mut machine = MachineBuilder::new(config)
        .gui(NoGui::new())
        .bios(&bios)
        .vga_bios(&vga_bios)
        .boot_order(BootOrder::just(BootDevice::Disk))
        .disk_file(
            AtaSlot::PRIMARY_MASTER,
            "disk.img",
            DiskGeometry::decode(rusty_box::emulator::EncodedChs {
                cylinders: 1024,
                heads: 16,
                sectors_per_track: 63,
            })?,
        )
        .build()?;

    // Nothing has run yet. Give it a budget and it boots.
    let outcome = machine.step(RunBudget::Instructions(rusty_box::emulator::InstructionCount::new(50_000_000)))?;
    println!("Stopped at {:?}", outcome.stop);
    Ok(())
}
```

</details>

`NoGui` is the display for a machine nobody is watching: the VGA model still
renders, so [reading the screen](#2-read-the-screen) works, but no window
opens and no frame is uploaded anywhere.

A machine needs no firmware at all if the goal is to run your own code. See
[section 6](#6-read-and-write-memory-and-registers).

**Limits.** One machine is one guest; machines are `Send`, so a fleet is one
per worker thread. Building never runs anything — a machine that has not been
stepped has retired no instructions and its clock reads zero.

---

## 2. Read the screen

`display()` borrows the adapter. `text()` gives the character grid when the
guest is in a text mode, and `None` when it is not.

<details>
<summary>Read the text screen</summary>

```rust,no_run
use rusty_box::emulator::{EmulatorConfig, MachineBuilder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = MachineBuilder::new(EmulatorConfig::default()).build()?;
    // One expression: the view borrows the machine, not a binding.
    let at_the_prompt = machine
        .display()
        .text()
        .is_some_and(|screen| screen.contains("login:"));

    if let Some(screen) = machine.display().text() {
        println!("{} rows of {} columns", screen.rows(), screen.cols());
        if let Some(found) = screen.find("Password:") {
            println!("prompt at row {}, column {}", found.row, found.col);
        }
        if let Some(cursor) = screen.cursor() {
            println!("cursor at row {}, column {}", cursor.row, cursor.col);
        }
        // The whole screen, rows separated by newlines and trailing blanks off.
        print!("{}", screen.to_text());
        // Or one row at a time.
        let first: String = screen.row_chars(0).collect();
        println!("{first}");
    }
    Ok(())
}
```

</details>

Waiting for a prompt is a loop of "step a little, look":

<details>
<summary>Wait for a login prompt with a bounded loop</summary>

```rust,no_run
use rusty_box::emulator::{EmulatorConfig, MachineBuilder, RunBudget};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = MachineBuilder::new(EmulatorConfig::default()).build()?;
    fn wait_for(
        machine: &mut rusty_box::emulator::Emulator,
        needle: &str,
        rounds: usize,
    ) -> Result<bool, rusty_box::Error> {
        for _ in 0..rounds {
            let outcome = machine.step(RunBudget::Instructions(rusty_box::emulator::InstructionCount::new(5_000_000)))?;
            if machine.display().text().is_some_and(|s| s.contains(needle)) {
                return Ok(true);
            }
            if outcome.is_terminal() {
                return Ok(false);
            }
        }
        Ok(false)
    }

    let booted = wait_for(&mut machine, "login:", 200)?;
    println!("Login prompt found: {booted}");
    Ok(())
}
```

</details>

**Limits.** A match never spans a row boundary, because on a real screen it
does not either. In a graphics mode `text()` is `None` — there are no
characters to read, only pixels. Before the video BIOS programs the CRTC the
grid has columns but no rows, so a scrape that starts too early sees an empty
screen rather than a wrong one. `resolution()` answers in both modes.

---

## 3. Serial in and out, the debug console and POST codes

Three byte streams come out of a machine, and each is drained the same way.

<details>
<summary>Read COM1 and BIOS POST codes</summary>

```rust,no_run
use rusty_box::emulator::{EmulatorConfig, MachineBuilder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = MachineBuilder::new(EmulatorConfig::default()).build()?;
    // COM1. `serial(n)` answers only for a port this machine built.
    if let Some(mut com1) = machine.serial(0) {
        let bytes: Vec<u8> = com1.take_output().collect();
        print!("{}", String::from_utf8_lossy(&bytes));
    }

    // BIOS POST codes: ports 0x80 and 0x84, in write order.
    let codes: Vec<u8> = machine.post_codes().take_output().collect();
    if let Some(last) = codes.last() {
        println!("firmware reached POST code {last:#04x}");
    }
    Ok(())
}
```

</details>

POST codes are the first thing to look at when a machine stops before any
console exists: the last code is where the firmware got to.

Port 0xE9 is Bochs's debug console, which firmware and kernels write to
directly. Like Bochs's `port_e9_hack`, it is off unless the machine is built
with it on — and while it is off, `debug_port()` is `None`:

<details>
<summary>Enable the debug console</summary>

```rust,no_run
use rusty_box::emulator::{EmulatorConfig, MachineBuilder};
use rusty_box::iodev::PortE9Hack;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = EmulatorConfig {
        // `AllRings` also lets unprivileged code write it, as Bochs's `all_rings`.
        port_e9_hack: PortE9Hack::On,
        ..EmulatorConfig::default()
    };
    let mut machine = MachineBuilder::new(config).build()?;
    if let Some(mut console) = machine.debug_port() {
        let bytes: Vec<u8> = console.take_output().collect();
        print!("{}", String::from_utf8_lossy(&bytes));
    }
    Ok(())
}
```

</details>

With the console on, a guest that reads port 0xE9 gets `0xE9` back, which is
how guest code detects it; with it off, the port reads all ones like any port
nothing claims.

To type a command into a guest serial shell, wait for its prompt first. `send`
queues as many bytes as fit. Run the guest between attempts and retry only the
unsent part. An empty PC can demonstrate queuing, but only a guest shell can
interpret the command.

<details>
<summary>Send a command over COM1</summary>

```rust,no_run
use rusty_box::emulator::{EmulatorConfig, MachineBuilder, RunBudget};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = MachineBuilder::new(EmulatorConfig::default()).build()?;
    let command = b"uname -a\n";
    let mut sent = 0;
    for _ in 0..200 {
        let Some(mut com1) = machine.serial(0) else {
            break;
        };
        sent += com1.send(&command[sent..]);
        let outcome = machine.step(RunBudget::Instructions(rusty_box::emulator::InstructionCount::new(1_000_000)))?;
        if sent == command.len() || outcome.is_terminal() {
            break;
        }
    }
    println!("Queued {sent} of {} bytes", command.len());
    Ok(())
}
```

</details>

**Limits.** Every output stream is a bounded ring. A host that never drains
loses the oldest bytes rather than stalling the guest, so a long-running
scrape drains on a schedule. Draining is destructive; the second read sees
only what arrived since the first. Input is bounded too, but never lost:
`send` returns how many bytes it took, and a short count means the queue filled.
Send the rest later. A standard machine builds COM1 alone,
so `serial(1)` and above are `None`.

---

## 4. Send keys, text and mouse input

`keyboard()` and `mouse()` borrow the input devices. Typing reports what the
guest actually took.

<details>
<summary>Send keys and relative mouse input</summary>

```rust,no_run
use rusty_box::emulator::{EmulatorConfig, KeyAction, MachineBuilder, Typed};
use rusty_box::iodev::scancodes::BxKey;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = MachineBuilder::new(EmulatorConfig::default()).build()?;

    let text = "root\n";
    match machine.keyboard().type_text(text) {
        Typed::All { .. } => {}
        // The guest's ring filled. Resume at the character it stopped on.
        Typed::Refused { delivered } => {
            let rest: String = text.chars().skip(delivered).collect();
            println!("retry with {rest:?}");
        }
        // One character has no scancode on this layout. Resume PAST it.
        Typed::Unmappable { delivered, .. } => {
            let rest: String = text.chars().skip(delivered + 1).collect();
            println!("skipped one, retry with {rest:?}");
        }
    }

    // Individual keys: press and release, or hold.
    let tapped = machine.keyboard().tap(BxKey::F1);
    let held = machine.keyboard().key(BxKey::CtrlL, KeyAction::Press);

    // Raw scancode bytes, for a set this layout does not cover. The count is how
    // many the guest's ring took.
    let accepted = machine.keyboard().scancodes(&[0x3B, 0xBB]);

    // Relative mouse motion, and the button mask.
    let moved = machine.mouse().motion(4, -2, 0, 0x01);
    println!("F1 {tapped}, Ctrl {held}, scancodes {accepted}, mouse {moved}");
    Ok(())
}
```

</details>

Input is paced: the guest's keyboard ring holds sixteen bytes, and a host that
types faster than the guest reads gets a short delivery rather than a silent
loss. Step the machine between bursts.

**Limits.** `type_text` maps a US layout. A character with no scancode is
reported, not guessed at. `tap` and `key` answer whether the byte reached the
ring, so a `false` means "type it again after stepping", not "the key does not
exist".

**The same verbs on every interpreted machine.** The key vocabulary
(`BxKey` is `rusty_box_core::input::Key`), `KeyAction`, `Typed` and the
`KeyboardInput` trait are shared with the AArch64 machine, and so is
`Machine` — step, the serial console, the keyboard — with `RunOutcome` and
`SerialPort`. Logic written against them drives either guest
([aarch64-automation.md](aarch64-automation.md)). A machine built on the
hypervisor engine is not a `Machine`: it runs through `FastMachine`
(section 9), so stepping it through these verbs is a compile error rather
than a refusal at run time.

<details>
<summary>Write a keyboard helper shared by both architectures</summary>

```rust,no_run
use rusty_box::emulator::{KeyboardInput, Machine, RunBudget, RunOutcome, SerialPort, Typed};

fn log_in<M: Machine>(machine: &mut M) -> Result<bool, M::Error> {
    for _ in 0..200 {
        let outcome = machine.step(RunBudget::Ticks(rusty_box::emulator::VmDuration::from_ticks(5_000_000)))?;
        let console: Vec<u8> = machine
            .serial(0)
            .map(|mut p| p.take_output().collect())
            .unwrap_or_default();
        if console.windows(6).any(|w| w == b"login:") {
            return Ok(matches!(
                machine.keyboard().type_text("root\n"),
                Typed::All { .. }
            ));
        }
        if outcome.is_terminal() {
            break;
        }
    }
    Ok(false)
}
```

</details>

---

## 5. Run, step and stop

Call `step` with a work or time budget. Check `outcome.stop` after **every** call.
`is_terminal()` tells a driver when to leave its run loop. A halt can end a batch
while a device timer is still able to wake the guest.

| Budget | How the PC interpreter measures it |
| --- | --- |
| `Instructions(n)` | The boot CPU's instruction counter. A single CPU respects the limit unless a hardware reset clears the counter. With several CPUs the boot CPU can exceed it. |
| `Ticks(n)` | Virtual time, checked between batches. A long string operation or a jump to a timer deadline while halted can take the clock past the target. |

Use the returned progress and `machine.ticks()` when deciding when to send the
next input. On the Windows hypervisor engine use ticks for every step.

<details>
<summary>Check the stop reason after a bounded run</summary>

```rust,no_run
use rusty_box::emulator::{EmulatorConfig, MachineBuilder, RunBudget, StopReason};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = MachineBuilder::new(EmulatorConfig::default()).build()?;
    // Instructions, when the caller is counting work.
    let outcome = machine.step(RunBudget::Instructions(rusty_box::emulator::InstructionCount::new(1_000_000)))?;
    println!("retired {:?}", outcome.progress.instructions());
    if outcome.is_terminal() {
        println!("stopped at {:?}", outcome.stop);
        return Ok(());
    }

    // Guest time, which is the unit a device deadline is in.
    let outcome = machine.step(RunBudget::Ticks(rusty_box::emulator::VmDuration::from_ticks(1_000)))?;

    match outcome.stop {
        StopReason::BudgetExhausted => {} // keep going
        StopReason::Halted => {}          // HLT with nothing pending
        StopReason::GuestPowerOff => {}   // the guest asked to be switched off
        StopReason::CpuShutdown => {}     // a triple fault the machine did not reset on
        StopReason::StopRequested => {}   // a stop handle fired
        StopReason::EngineFault => {}     // the execution engine refused
        StopReason::Breakpoint(_) => {}   // a processor reached a code breakpoint
    }
    // A caller that only needs "should I keep going" asks this instead.
    if outcome.is_terminal() {
        println!("done");
    }
    Ok(())
}
```

</details>

Code breakpoints stop a processor before the instruction at an address, with
nothing written into the guest. A stop raises the machine's stop flag;
lowering it runs on, and the instruction then executes.

<details>
<summary>Set a code breakpoint</summary>

```rust,no_run
use core::sync::atomic::Ordering;

use rusty_box::cpu::CodeBreakpoint;
use rusty_box::emulator::{EmulatorConfig, MachineBuilder, RunBudget, StopReason};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = MachineBuilder::new(EmulatorConfig::default()).build()?;
    machine.set_code_breakpoints(&[CodeBreakpoint::Linear(0xFFFF_FFF0)])?;
    let outcome = machine.step(RunBudget::Instructions(rusty_box::emulator::InstructionCount::new(1_000_000)))?;
    if let StopReason::Breakpoint(hit) = outcome.stop {
        println!("CPU {} stopped at {:#x}", hit.cpu, hit.linear);
        machine.stop_flag().store(false, Ordering::Relaxed);
    }
    Ok(())
}
```

</details>

A halted machine says how far it may skip:

<details>
<summary>Advance to the next timer deadline</summary>

```rust,no_run
use rusty_box::emulator::{EmulatorConfig, MachineBuilder, RunBudget};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = MachineBuilder::new(EmulatorConfig::default()).build()?;
    if let Some(ticks) = machine.ticks_to_next_timer_deadline() {
        machine.step(RunBudget::Ticks(rusty_box::emulator::VmDuration::from_ticks(ticks)))?;
    }
    println!("clock reads {}", machine.ticks());
    Ok(())
}
```

</details>

A stop handle lets a UI or a person cancel a run. The instruction at which the
host request arrives can vary. For replay, supply inputs at recorded guest
boundaries and keep the same sequence of budgets.

<details>
<summary>Request a stop and reset the PC</summary>

```rust,no_run
use rusty_box::cpu::ResetReason;
use rusty_box::emulator::{EmulatorConfig, MachineBuilder, RunBudget};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = MachineBuilder::new(EmulatorConfig::default()).build()?;
    let handle = machine.stop_handle();
    println!("Press Enter to request a stop.");
    std::thread::spawn(move || {
        let mut line = String::new();
        if let Ok(1..) = std::io::stdin().read_line(&mut line) {
            handle.stop();
        }
    });
    machine.step(RunBudget::Instructions(rusty_box::emulator::InstructionCount::new(100_000_000)))?;

    println!("Power state: {:?}", machine.power().state());
    machine.power().reset(ResetReason::Hardware)?;
    // The ACPI power button. A guest with no SCI armed ignores it.
    machine.power().press_power_button();
    Ok(())
}
```

</details>

---

## 6. Read and write memory and registers

A machine with no firmware is the shortest path to running your own code: pick
a CPU mode, write bytes, run.

<details>
<summary>Execute x86 code without firmware</summary>

```rust,no_run
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::{CpuSetupMode, X86Reg};
use rusty_box::emulator::{Emulator, EmulatorConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatLong64)?;

    // Where the mode setup's own structures end — long mode builds identity page
    // tables, and code written over them never runs.
    let code = CpuSetupMode::FlatLong64.first_free_physical_address();

    // The setup maps memory one to one, so the same number is where the code lies
    // and where RIP starts.
    machine.mem_write(
        BxPhyAddress::new(code),
        &[0x48, 0xC7, 0xC0, 0x2A, 0x00, 0x00, 0x00, 0xF4],
    )?; // mov rax,42 ; hlt
    machine.reg_write(X86Reg::Rsp, 0x0010_0000);
    machine.emu_start(code, None, None, Some(16))?;
    println!("RAX = {}", machine.reg_read(X86Reg::Rax)); // 42
    Ok(())
}
```

</details>

Physical and virtual addresses are different verbs, and different types: a
`BxPhyAddress` is guest-physical, a `BxLinAddress` is linear (virtual), and
one never stands in for the other:

<details>
<summary>Read physical and linear memory</summary>

```rust,no_run
use rusty_box::config::{BxLinAddress, BxPhyAddress};
use rusty_box::cpu::CpuSetupMode;
use rusty_box::emulator::{Emulator, EmulatorConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatLong64)?;
    let addr = CpuSetupMode::FlatLong64.first_free_physical_address();
    let physical = BxPhyAddress::new(addr);
    let linear = BxLinAddress::new(addr);
    let mut buf = [0u8; 4];
    machine.mem_read(physical, &mut buf)?; // guest-physical
    machine.virt_read(linear, &mut buf)?; // through the page tables
    let byte = machine.mem_read_u8(physical)?; // one byte, physical
    let phys = machine.virt_to_phys(linear)?; // walk without reading: a BxPhyAddress
    println!("First byte {byte:#04x} at {phys:?}");
    Ok(())
}
```

</details>

Registers are named by one enum, and MSRs by index:

<details>
<summary>Inspect register aliases</summary>

```rust,no_run
use rusty_box::cpu::{CpuSetupMode, X86Reg};
use rusty_box::emulator::{Emulator, EmulatorConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatLong64)?;
    machine.reg_write(X86Reg::Rcx, 0x1234);
    println!("RCX = {:#x}", machine.reg_read(X86Reg::Rcx));

    // Sub-registers address the part they name: Spl, Bpl, Sil and Dil are the low
    // bytes of RSP, RBP, RSI and RDI, not the high bytes of AX..DX.
    machine.reg_write(X86Reg::Sil, 0xAB);
    println!(
        "Low byte of RSI = {:#x}",
        machine.reg_read(X86Reg::Rsi) & 0xFF
    );

    // The whole architectural state in one struct, for a snapshot of a moment.
    let state = machine.cpu_snapshot();
    println!("rip={:#x} after {} instructions", state.rip, state.icount);

    // MSRs by index. Both directions can refuse.
    let efer = machine.msr_read(0xC000_0080)?;
    machine.msr_write(0xC000_0080, efer)?;
    Ok(())
}
```

</details>

A debugger's view of any processor, read the way Bochs's debugger reads:
page walks that set no accessed bit, and memory as the processor sees it —
ROM, shadow RAM and device windows included, which `mem_read` (RAM only)
does not show.

<details>
<summary>Decode the next instruction</summary>

```rust,no_run
use rusty_box::cpu::Fetched;
use rusty_box::emulator::{EmulatorConfig, MachineBuilder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = MachineBuilder::new(EmulatorConfig::default()).build()?;
    let mut cpu = machine.debug_cpu(0).expect("processor 0 always exists");
    let view = cpu.view();
    let code = view.segment_bases.cs + view.registers.rip;
    if let Some(physical) = cpu.dbg_xlate_linear2phy(code) {
        let mut bytes = [0u8; 15];
        if cpu.dbg_fetch_mem(physical, &mut bytes)? == Fetched::Valid {
            println!(
                "{:?}",
                view.code_size.decode(&bytes).map(|i| i.get_ia_opcode())
            );
        }
    }
    Ok(())
}
```

</details>

A read of a device window is that device's read, with whatever it changes in
the device, exactly as in Bochs.

A processor paused in a hypervisor (VMX root operation) shows the
hypervisor. The guest it runs — Windows under Hyper-V or VBS — is the one
its current VMCS holds, readable without resuming: its registers from the
VMCS, and its addresses walked through its own page tables and its EPT, to
the machine's memory (divergence D22; Bochs's debugger has no such view).

<details>
<summary>Read the current virtual guest state</summary>

```rust,no_run
use rusty_box::cpu::Fetched;
use rusty_box::emulator::{EmulatorConfig, MachineBuilder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = MachineBuilder::new(EmulatorConfig::default()).build()?;
    let mut cpu = machine.debug_cpu(0).expect("processor 0 always exists");
    if let Some(guest) = cpu.vmx_guest() {
        println!(
            "VMCS {:#x}: the guest stopped at {:#x}",
            guest.vmcs, guest.rip
        );
        let code = guest.segment_bases.cs + guest.rip;
        if let Some(physical) = cpu.dbg_xlate_vmx_guest_linear2phy(&guest, guest.cr3, code) {
            let mut bytes = [0u8; 15];
            if cpu.dbg_fetch_mem(physical, &mut bytes)? == Fetched::Valid {
                println!(
                    "{:?}",
                    guest.code_size.decode(&bytes).map(|i| i.get_ia_opcode())
                );
            }
        }
    }
    Ok(())
}
```

</details>

**Limits.** An MSR access the processor would not take is refused with
`CpuError::MsrRefused`, whose `MsrRefusal` says why, so a host can tell the
cases apart:

<details>
<summary>Handle a refused register write</summary>

```rust,no_run
use rusty_box::cpu::{CpuError, CpuSetupMode, MsrRefusal};
use rusty_box::emulator::{Emulator, EmulatorConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatLong64)?;
    match machine.msr_write(0xC000_0082, 0x8000_0000_0000_0000) {
        Ok(()) => {}
        Err(rusty_box::Error::Cpu(CpuError::MsrRefused { msr, reason })) => match reason {
            MsrRefusal::Absent => println!("{msr:#x}: this CPU model has no such MSR"),
            MsrRefusal::NotCarried => println!("{msr:#x}: exists, but this API does not write it"),
            MsrRefusal::ReadOnly => println!("{msr:#x}: read-only"),
            MsrRefusal::InvalidValue => println!("{msr:#x}: the guest's WRMSR would #GP"),
            MsrRefusal::WriteIgnored => println!("{msr:#x}: the processor would ignore it"),
        },
        Err(other) => return Err(other.into()),
    }
    Ok(())
}
```

</details>

`Absent` is the answer the guest gets too — a fault rather than a zero.
`InvalidValue` covers a reserved bit and an address that is not canonical.
`WriteIgnored` stands for `IA32_APERF` and `IA32_MPERF` always, and for
`IA32_TSC_DEADLINE` while the local APIC's timer is not in TSC-deadline mode,
because a host cannot see "ignored" any other way.

An exit address ends a run before its budget does:

<details>
<summary>Stop at an exit address</summary>

```rust,no_run
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::{CpuSetupMode, X86Reg};
use rusty_box::emulator::{Emulator, EmulatorConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatLong64)?;
    let code = CpuSetupMode::FlatLong64.first_free_physical_address();
    machine.mem_write(BxPhyAddress::new(code), &[0x90, 0x90, 0x90, 0x90, 0xF4])?;
    machine.set_exits(&[code + 2]);
    machine.emu_start(code, None, None, Some(64))?;
    println!("Stopped at {:#x}", machine.reg_read(X86Reg::Rip)); // code + 2
    Ok(())
}
```

</details>

---

## 7. Watch what the guest does

[Forward branch events to a typed app during execution](../rusty_box/examples/observe_execution.rs).

An observer is a type, not a callback list: it rides along in the machine's own
type, so a machine that observes nothing pays nothing.

<details>
<summary>Count executed instructions</summary>

```rust,no_run
use rusty_box::cpu::{CpuSetupMode, Instruction, Instrumentation};
use rusty_box::emulator::{Emulator, EmulatorConfig};

#[derive(Default)]
struct Counter {
    executed: u64,
}

impl Instrumentation for Counter {
    fn before_execution(&mut self, _rip: u64, _instr: &Instruction) {
        self.executed += 1;
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = Emulator::<Counter>::new_with_mode_and_instrumentation(
        EmulatorConfig::default(),
        CpuSetupMode::FlatLong64,
        Counter::default(),
    )?;
    let code = CpuSetupMode::FlatLong64.first_free_physical_address();
    machine.mem_write(
        rusty_box::config::BxPhyAddress::new(code),
        &[0x90, 0x90, 0x90, 0xF4],
    )?;
    machine.emu_start(code, None, None, Some(8))?;
    println!("{} instructions", machine.instrumentation().executed);
    Ok(())
}
```

</details>

The trait's hooks come in families, and every one has a do-nothing default:

- **execution** — `before_execution`, `after_execution`, `repeat_iteration`,
  `block_start`, `opcode`;
- **control flow** — `branch`, `interrupt`, `exception`, `hwinterrupt`,
  `pre_syscall`, `invalid_instruction`;
- **memory** — `lin_access`, `phy_access`, `mem_unmapped`,
  `mem_perm_violation`, `clflush`, `prefetch_hint`;
- **machine** — `inp`, `outp`, `cpuid`, `wrmsr`, `hlt`, `mwait`, `reset`,
  `tlb_cntrl`, `cache_cntrl`, `vmexit`.

`active_hooks()` declares which families an observer uses, and the processor
skips dispatch for the rest. Leave it at its default to receive everything.

**Limits.** Observation is the interpreter's. A machine running its guest on
the hypervisor engine executes instructions the host never sees, so nothing
here fires for them. One observer instance cannot be shared by several
processors: an SMP machine takes a factory that mints one each
(`MachineBuilder::tracer_factory`).

---

## 8. Save and restore a machine

A snapshot is the whole machine — processors, memory and devices — written to
any `Write` and read back from any `Read`.

<details>
<summary>Save and restore an image</summary>

```rust,no_run
use rusty_box::emulator::{EmulatorConfig, MachineBuilder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let bios = vec![0xF4u8; 0x10000];
    let mut machine = MachineBuilder::new(EmulatorConfig::default())
        .bios(&bios)
        .build()?;
    let mut saved = Vec::new();
    machine.save_snapshot(&mut saved)?;
    std::fs::write("machine.snap", &saved)?;

    // Later, into a machine built from the same configuration.
    let image = std::fs::read("machine.snap")?;
    machine.restore_snapshot(&mut std::io::Cursor::new(&image))?;
    Ok(())
}
```

</details>

**Limits.** A snapshot needs a machine that went through hardware
initialisation: a CPU-only machine has no devices to serialise and says so
rather than writing a partial image. A restore replaces everything, so host
input that was in flight when the image was taken is not carried over — type
again after restoring. The image records the machine's shape; restoring it into
a machine configured differently is refused rather than half-applied.
Snapshots are the interpreter's.

---

## 9. What differs on the hypervisor engine

On Windows, `rusty_box_whp_engine` runs the guest on the host processor.
`FastMachine` owns the threads: one per processor plus a device thread.

<details>
<summary>Use the Windows engine</summary>

```rust,ignore
use rusty_box::cpu::X86Reg;
use rusty_box_whp_engine::{FastMachine, WhpEngine};

// A machine built on the hypervisor engine: MachineBuilder::build_on::<WhpEngine>().
let mut fast = FastMachine::adopt(machine)?;   // adopted PAUSED: nothing runs yet

// Arrange the guest before it starts, then let it go.
fast.with_machine(|machine| {
    machine.reg_write(X86Reg::Rip, 0x7C00);
})?;
fast.resume()?;

// Pause to look. Registers read while paused are the guest's; writes reach it
// on resume.
fast.pause()?;
let rip = fast.with_machine(|machine| machine.reg_read(X86Reg::Rip))?;
```

</details>

`with_machine` refuses rather than lying:

- `NotPaused` — the machine is running, so its registers are the partition's;
- `RegistersNotInTheMachine` — a processor parked without them;
- `Uncarried` / `UncarriedMsr` — the closure wrote a register this engine does
  not carry into the partition. The write is put back and the answer dropped;
- `InterruptAlreadyPlaced` — a write to `IF` under an interrupt already placed
  for delivery;
- `Wedged` — a processor did not come back;
- `NoInstructionCount` — a budget in instructions, which nothing on hardware
  counts. Size runs in time instead;
- `DeviceClockIsTicks` — the machine keeps device time in ticks and has no
  host clock for these threads.

`with_machine_while_running` is the same verb for a machine that must not be
paused; it is the narrower one and refuses more.

**Interpreter only.** Snapshots, the instrumentation hooks, `mmio_map` and
`mem_protect`. What a guest may do on the hypervisor is listed in
[WHP guest capabilities](maintainers/whp/guest-capabilities.md).

---

## 10. Drive the graphical runner

Sometimes the thing to automate is the front end, not the guest. The runner
builds with egui's inspection protocol, which reads its widget tree and
synthesizes real input events.

Launch it with an inspection address:

```bash
EGUI_INSPECTION=127.0.0.1:5731 cargo run --release -p rusty_box_gui -- --no-config --display egui --bios cpp_orig/bochs/bochs/bios/BIOS-bochs-latest --vga-bios cpp_orig/bochs/bochs/bios/VGABIOS-lgpl/VGABIOS-lgpl-latest.bin --cdrom image.iso --boot cdrom --memory-mib 256
```

`EGUI_INSPECTION=1` means `127.0.0.1:5719`; any other value is a `host:port`.
Pick a port of your own if another egui application on the machine already
holds the default.

Then attach with an inspection client and work in a loop: read the tree to find
a widget, click it, screenshot to confirm. The runner starts **Stopped** on its
launcher — power the VM on before a guest console exists.

---

## Where to look next

[PC boot recipes and flags](../rusty_box/examples/README.md) · [Publish device events](events.md) · [Bochs compatibility](maintainers/bochs-parity.md)

To compile the software PC examples in this page, run
`cargo test --locked -p rusty_box --no-default-features --features std --doc`.
The Windows hypervisor excerpt requires its own engine crate and is excluded.
