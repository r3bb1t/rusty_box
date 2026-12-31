# Run guest instructions from Rust

[Home](../README.md) · **1. Run code** → [2. Handle device writes](events.md) → [3. Connect Arm boards](aarch64-composable-machines.md)

Your Rust program is the **host**. The instructions it gives the emulator are the **guest**.
Here the host puts `39` in a register, the guest adds `3`, and the host reads `42`.

Pick [x86](#x86) or [Arm](#arm). Each section contains a complete program.
Both run on your usual development machine with stable Rust.

## Create the project

Start in the directory that contains the `rusty_box` checkout. If you already have this
branch locally, skip the clone. The new project lives alongside the checkout.

```sh
git clone --branch refactor/redesign-apis-v2 https://github.com/r3bb1t/rusty_box.git
cargo new --bin first-guest
cd first-guest
```

## x86

Use `CpuEmulator` when you want a processor with its own RAM. The `std` feature
includes the allocator. Disabling default features leaves the graphical frontend out.

```sh
cargo add --path ../rusty_box/rusty_box --no-default-features --features std
```

Replace `src/main.rs` with the following program and run `cargo run`.

```rust
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::CpuEmulator;
use rusty_box::cpu::registers::EAX;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut cpu = CpuEmulator::builder().ram(0x3000).entry(0x1000).build()?;
    let code = [
        0x83, 0xC0, 3, // add eax, 3
        0xF4,          // hlt
    ];
    cpu.memory().write_phys(BxPhyAddress::new(0x1000), &code)?;
    cpu.regs().write(EAX, 39);

    let run = cpu.run(8);
    println!("EAX = {}, stop = {:?}", cpu.regs().read(EAX), run.stop);
    Ok(())
}
```

```text
EAX = 42, stop = Inactive(Halted)
```

The default entry mode is 32-bit protected mode with a flat address space.
`entry(0x1000)` tells the CPU where to fetch. `write_phys` puts the bytes at that
address. The budget of eight limits work. The guest stops early because it executes `hlt`.

**Try it.** Change `run(8)` to `run(1)`. The result is already 42, but the stop is
`Budget`. A second `run(1)` executes the pending `hlt`. Registers and RAM survive both calls.

[Next, attach a device](events.md) · [Borrow RAM or handle CPU stops](../rusty_box/README.md)

## Arm

Use `Aarch64Machine` with a RAM-only board. The `custom-board` feature provides the
checked address map. This example uses a Cortex-A57 without virtualization (`NoEl2`).

```sh
cargo add --path ../rusty_box/rusty_box_aarch64 --features custom-board
```

Replace `src/main.rs` with the following program and run `cargo run`.

```rust
use rusty_box_aarch64::board::address_space::{AddressSpace, Ram};
use rusty_box_aarch64::{
    Aarch64Machine, ClockHz, Cpu, CpuConfig, CpuModel, NoEl2, PhysAddr, Reg, RunBudget,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut bytes = [0; 4096];
    let add = 0x1100_0C00u32; // add w0, w0, #3
    bytes[..4].copy_from_slice(&add.to_le_bytes());
    let ram = Ram::new(PhysAddr::new(0), &mut bytes)?;
    let board = AddressSpace::new(ram, None, ()).map_err(|error| error.reason)?;

    let config = CpuConfig {
        ips: ClockHz::new(1_000_000).ok_or("invalid clock rate")?,
        reset_pc: 0,
    };
    let cpu = Cpu::<NoEl2>::new(CpuModel::CortexA57, config);
    let mut machine = Aarch64Machine::new(cpu, board);
    machine.reg_write(Reg::X0, 39);

    let run = machine.step(RunBudget::Instructions(rusty_box::emulator::InstructionCount::new(1)))?;
    println!("X0 = {}, stop = {:?}", machine.reg_read(Reg::X0), run.stop);
    Ok(())
}
```

```text
X0 = 42, stop = BudgetExhausted
```

`Ram` borrows the array starting at guest address zero. `None` leaves out ROM and `()`
leaves out peripherals. `reset_pc` points to the first four bytes. The guest writes
`W0`, the low 32 bits of `X0`, clearing the upper bits. The budget ends after that instruction.

**Try it.** Copy the same instruction into `bytes[4..8]` before creating `Ram` and
change the budget to two instructions. The guest adds twice and returns `45`.

[Next, attach a device](events.md) · [Choose an Arm machine](../rusty_box_aarch64/README.md)

## Choose memory

| What you want to supply | x86 | Arm |
| --- | --- | --- |
| One writable slice | `MemorySession` with `FlatMemory` | `AddressSpace` with `Ram` |
| Separate ranges | `MappedMemory` for one allocation or `DirectMemory` for several | `AddressSpace::with_extra_ram`, optional ROM and mapped devices |
| Custom storage | `IndirectRam` for data callbacks | `PhysBus` for a custom physical bus |
| A kernel or firmware | [PC builder](automation.md) | [virt builder](aarch64-automation.md) |

## Set guest time before boot

The PC and Arm virt calendars both start at **2026-01-01 00:00:00 UTC** by
default. Choose a different starting value before building a full machine.
Both crates export the same `RtcEpoch` type.

| Starting value | Rust expression |
| --- | --- |
| Current UTC, sampled once with `std` | `RtcEpoch::from_host()?` |
| An existing `SystemTime` with `std` | `RtcEpoch::from_system_time(time)?` |
| Time since 1970-01-01 UTC | `RtcEpoch::from_duration(duration)?` |
| Signed Unix seconds | `RtcEpoch::from_unix_seconds(seconds)` |

```rust
let epoch = rusty_box::RtcEpoch::from_host()?;
let pc = rusty_box::EmulatorConfig::default().with_rtc_epoch(epoch);
let arm = rusty_box_aarch64::VirtConfig::default().with_rtc_epoch(epoch);
```

Pass the config to `MachineBuilder::new`. Save `epoch.unix_seconds()` to repeat
a boot. Fractions round down to the containing second. The shared value holds
an `i64`. PC CMOS wraps within its calendar range. Arm PL031 takes the low
32 bits and waits for the guest to start the counter.

## Repeat a run

The interpreters advance time in guest ticks. Pausing the host adds no ticks.
Use the same interpreter build, configuration, saved epoch, firmware, RAM
and disk contents. Record actions on the first machine, then replay on the second.

```rust
use rusty_box::emulator::RunBudget;
use rusty_box::replay::{Action, replay};

let log = [
    Action::Step(RunBudget::Ticks(rusty_box::emulator::VmDuration::from_ticks(50_000))).record(&mut first)?,
    Action::Serial { port: 0, bytes: b"hello\n" }.record(&mut first)?,
    Action::Step(RunBudget::Ticks(rusty_box::emulator::VmDuration::from_ticks(50_000))).record(&mut first)?,
];
replay(&mut second, &log)?;
```

Arm virt exports the same `replay` module. Records borrow the input and fit in
a fixed array. They check actual start and end ticks, stops, progress and input
acceptance. Equal-time actions run in array order. A mismatch stops replay
without retrying. Compare guest output or registers separately.

For reproducible runs, use one driver. Supply any device changes, external
timer deltas and hook results at the same boundaries between recorded batches.
Live GUI input, asynchronous stops, mutable disks and custom hardware remain
the driver's responsibility. Windows hypervisor execution uses hardware time
and does not implement this replay interface.

## Local API reference

From the repository root, build both crates' documentation.

```sh
cargo doc --locked --no-deps -p rusty_box -p rusty_box_aarch64 --no-default-features \
  --features rusty_box/std,rusty_box_aarch64/custom-board
```

Open `target/doc/rusty_box/index.html` or `target/doc/rusty_box_aarch64/index.html`.
For an executable you can run directly from the checkout, see the [example catalog](../examples/README.md).

## Run a full machine

For a guest that expects firmware, storage or a console, use the
[x86 PC guide](automation.md) or the [Arm virt guide](aarch64-automation.md).
To open a VM in the desktop app, follow the [Workstation guide](getting-started.md).
