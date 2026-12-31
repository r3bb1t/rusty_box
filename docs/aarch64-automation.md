# Automate Arm virt from Rust

[First program](README.md#arm) · [Custom boards](aarch64-composable-machines.md) · [x86 PC](automation.md) · [Workstation](getting-started.md#start-an-arm-vm)

Use `VirtMachine` to run a guest built for a `virt` board. The builder supplies a
processor, interrupt controller, timer and serial console. Choose UEFI, direct Linux
boot or a bare machine before building. Add a display, input devices or a disk if
your guest needs them. [Set the PL031 calendar before building](README.md#set-guest-time-before-boot).
The guest starts the PL031 counter by writing its control register.

| Task | Jump to |
| --- | --- |
| Start the machine | [Build](#1-build-a-machine) · [UEFI](#uefi) · [Linux](#linux) · [Bare RAM](#5-memory-and-registers) |
| Interact | [Serial console](#2-the-serial-console) · [Keys](#3-keys-and-text) · [Display and pointer](#8-a-screen-a-keyboard-and-a-pointer) · [Disk](#9-a-disk) |
| Control execution | [Budgets and stops](#4-run-step-and-stop) · [Instrumentation](#6-watch-what-the-guest-does) · [Save and restore](#7-save-and-restore) |
| Support both architectures | [Shared machine operations](#code-for-any-machine) · [Differences from x86](#how-this-compares-with-the-x86-machine) |

## Setup

In a Cargo project next to this checkout, enable `std` for the full board.

```sh
cargo add --path ../rusty_box/rusty_box_aarch64 --features std
```

Expand a listing to see the Rust code. Programs with `fn main` can replace
`src/main.rs`. Use `cargo run --release` for a boot workload. Several programs
use a 16 MiB stack to accommodate a large machine in debug builds. For an
allocator-free embedded host use `build_in` with your own storage.

## 1. Build a machine

`MachineBuilder` records the boot method in its type. You must select a boot
method before building. Only the Linux builder accepts a kernel command line.

### UEFI

Install `qemu-efi-aarch64` on Debian or Ubuntu for these AAVMF images.
The program prints `Initial ticks: 0`. The firmware starts on the first step.

<details>
<summary>Start at the UEFI reset vector</summary>

```rust,no_run
use rusty_box_aarch64::{MachineBuilder, RamSize, VirtConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let code = std::fs::read("/usr/share/AAVMF/AAVMF_CODE.no-secboot.fd")?;
    let vars = std::fs::read("/usr/share/AAVMF/AAVMF_VARS.fd")?;
    let machine = MachineBuilder::new(VirtConfig::default())
        .ram(RamSize::mib(512).expect("a size the board maps"))
        .firmware(&code)
        .variables(&vars)
        .build()?;
    // Nothing has run: the processor sits at the reset vector.
    println!("Initial ticks: {}", machine.ticks());
    Ok(())
}
```

</details>

### Linux

Put an uncompressed arm64 `Image` and `initramfs.cpio.gz` in the working directory.
The builder parses the kernel, places the initramfs and device tree, and starts the
CPU at the kernel entry with a pointer to the tree in `X0`. Use `step` to start
execution and [read the serial console](#2-the-serial-console) between batches.

<details>
<summary>Kernel placement and serial settings</summary>

For a modern arm64 kernel, the image begins at its `text_offset` above RAM base.
The device tree occupies the first aligned 2 MiB block after `image_size`. The
initramfs follows at the next 2 MiB boundary. A pre-3.17 image without a size
loads at offset `0x80000`, with the tree below the end of RAM or 512 MiB,
whichever is lower, and the initramfs below the tree. `BuildError::Placement`
identifies a range that could not fit.

At entry `X1` through `X3` are zero. Other unspecified registers retain the
board's reset values. The direct boot path enables the PL011 UART at 115200 baud,
eight data bits, no parity and one stop bit, with FIFOs, transmitter and receiver
enabled so Linux's early console can write immediately.

</details>

<details>
<summary>Load Linux and an initramfs</summary>

```rust,no_run
use rusty_box_aarch64::boot::{LinuxImage, SERIAL_CONSOLE_COMMAND_LINE};
use rusty_box_aarch64::{MachineBuilder, VirtConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let kernel = std::fs::read("Image")?;
    let initrd = std::fs::read("initramfs.cpio.gz")?;
    let machine = MachineBuilder::new(VirtConfig::default())
        .linux(LinuxImage::parse(&kernel)?)
        .initrd(&initrd)
        .command_line(SERIAL_CONSOLE_COMMAND_LINE)
        .build()?;
    println!("Initial ticks: {}", machine.ticks());
    Ok(())
}
```

</details>

### Bare machine

Use `.bare()` for [code you load into RAM](#5-memory-and-registers).
The processor starts at the base of RAM.

### Device tree and board identity

The builder generates a device tree describing the CPU, RAM, interrupt controller
and peripherals. Read the exact bytes with `machine.device_tree()`. To inspect a
single property, use `boot::fdt::property`.

Supplying a tree with `.device_tree(..)` keeps your CPU and interrupt controller
nodes. The loader updates RAM, `/chosen`, PSCI and board identity to match the
machine. See the [board reference](../rusty_box_aarch64/REFERENCE.md) for the layout.

Keep `BoardIdentity::RUSTY_BOX` unless the guest needs a different model or vendor.
`BoardIdentity::new` validates the names and numbers you supply. Pass the result
to `.identity(..)` and use the same identity when restoring a snapshot.

<details>
<summary>Set the board identity</summary>

```rust
use rusty_box_aarch64::boot::fdt;
use rusty_box_aarch64::{
    BoardIdentity, EdidDate, EdidWeek, EdidWeekNumber, EdidYear, IdentityNames, MachineBuilder,
    RamSize, VirtConfig,
};

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let made = EdidDate::Manufactured {
        week: EdidWeek::Of(EdidWeekNumber::new(12)?),
        year: EdidYear::new(2026)?,
    };
    let identity = BoardIdentity::new(IdentityNames {
        model: "Acme Board",
        compatible: &["acme,board-1", "acme,board"],
        display_date: made,
        ..IdentityNames::RUSTY_BOX
    })?;
    let machine = MachineBuilder::new(VirtConfig::default())
        .ram(RamSize::mib(16).expect("a size the board maps"))
        .identity(identity)
        .firmware(&[0x00, 0x00, 0x00, 0x14]) // b .
        .build()?;
    let model = fdt::property(machine.device_tree(), "", "model")?;
    assert_eq!(model, Some(&b"Acme Board\0"[..]));
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(run)?
        .join()
        .map_err(|_| "machine thread panicked")?
}
```

</details>

### Processor and board settings

`VirtConfig::cpu` defaults to `CpuModel::CortexA57`. Choose `CpuModel::Armv9p2`
for SME and SME2. The model determines the CPU's ID registers and device tree
entry. Both use a 1 GHz system counter by default.

<details>
<summary>Counter, interrupt controller and board layout options</summary>

`VirtConfig` checks these settings when you build the machine.

- `counter`, a `CounterRate`: 1 GHz, or for the Cortex-A57 any rate from
  BSA's 10 MHz (`CounterRate::MIN_HZ`) to what `CNTFRQ_EL0` holds
  (`CounterRate::MAX_HZ`); the Armv9.2 model counts at 1 GHz alone, and a
  build that asks it for another fails with `BuildError::FixedCounterRate`.
- `gic`, a `GicShape`: its `SpiCount`, a multiple of 32 from 32
  (`SpiCount::MIN`, the fewest any interrupt map fits; the board's own
  needs 64) to the
  GIC-400's 480 (the default), and its `PriorityBits`, `Four` to `Eight`
  (`Five`, the GIC-400's, by default), from which the binary points and
  active priority registers follow.
- `gic_version`, a `GicVersion`: `V2` (the default) or `V3`, a GICv3
  (IHI 0069G) whose CPU interface the processor reaches through its
  `ICC_*_EL1` System registers (`ID_AA64PFR0_EL1.GIC` 1), its
  distributor at 0x0800_0000 and its Redistributor at 0x080A_0000 on
  both layouts, with LPIs and an ITS for MSIs (at 0x080C_0000 on the
  board's own layout, 0x0808_0000 on QEMU's) and no GICv2m frame. A processor
  with EL2 has its CPU interface's virtualization support too
  (`ICH_*_EL2`, the `ICV_*_EL1` registers under `HCR_EL2.IMO`/`FMO`,
  `ICC_SRE_EL2`, the maintenance interrupt on PPI 25), and the
  Cortex-A57's CPU interface has five priority bits, so a GICv3 of other
  `gic.priority_bits` on it fails with `BuildError::GicCpuInterface`.
- `interrupts`, an `InterruptMap`: the `Spi` each device drives (the UART,
  the RTC, the GPIO; the first of the layout's virtio transports' and of
  the PCIe host's INTA to INTD), and the GICv2m frame's `MsiSpis`, its
  first SPI and how far they run (`MsiExtent::ToTheLast` or a `MsiCount`
  of 1 to 1023), which `MSI_TYPER` reports (a GICv3 board, which has an
  ITS instead, leaves them unused). The board's own for a layout,
  `InterruptMap::own(layout)`, gives the devices SPIs from 0 in the order
  of their registers' addresses and the frame every SPI from the first
  after them whose interrupt ID is a multiple of the 32 vectors a PCI
  function may send: by default (`InterruptMap::DEFAULT`, the board's own
  layout) the UART 0, the RTC 1, the GPIO 2, the 4 transports 3 to 6, the
  PCIe host 7 to 10 and the frame from SPI 32, INTID 64; on QEMU's layout
  the 32 transports 3 to 34, the PCIe host 35 to 38 and the frame from SPI
  64, INTID 96. A map whose SPIs run past the GIC's, whose frame has none,
  or that gives one SPI to two sources, the layout's transports taking a
  run of SPIs, fails the build with `BuildError::InterruptMap`, and
  `InterruptMap::check` tells a host so beforehand; a host that chooses
  QEMU's layout gives it a map for it, `InterruptMap::own` or QEMU's own
  wiring. A tree given with
  `device_tree(..)` names the devices' interrupts itself; one that names
  another SPI for the UART, the RTC, the GPIO or a virtio transport than
  the map wires fails the build with `BuildError::HostTreeInterrupt`. The
  PCIe host's INTA to INTD and the frame's SPIs no device drives, the bus
  having none, so a tree's description of them is its own.
- `transport_order`, a `TransportOrder`: which free virtio-mmio transport
  each device plugged in takes, `FirstFree` (the default, the first device
  at the lowest address) or `LastFree`.
- `layout`, a `DeviceLayout`: where the devices sit. `Board`, the default,
  is the board's own: the GIC's frames in one 64 KiB block at the
  GIC-400's offsets from 0x0800_0000 (the distributor at 0x0800_1000, the
  CPU interface at 0x0800_2000, with EL2 the virtual interface's at
  0x0800_4000 and 0x0800_6000), the GICv2m frame at 0x0801_0000, then a
  64 KiB page each for the UART (0x0802_0000), the RTC, the GPIO and the
  4 virtio transports, one for each device the board can plug in (from
  0x0805_0000, each decoding its whole page), and the PCIe host's I/O
  window (0x0809_0000); its 32-bit window at 0x2000_0000 and its ECAM and
  64-bit window above 256 GiB; the power button on the GPIO's line 0.
  `QemuVirt` is QEMU `virt`'s, with its 32 transports 512 bytes apart,
  which a tree QEMU wrote names, its power button on line 3. A
  tree given with `device_tree(..)` that puts the GIC, a PrimeCell, a
  virtio transport or the PCIe host anywhere but where the layout has it
  fails the build with `BuildError::HostTreeAddress`, and one whose
  `gpio-keys` puts a key on another line of the board's GPIO with
  `BuildError::HostTreePowerButton`.
- `spectre`, a `SpectreReport`: what the firmware's `SMCCC_ARCH_FEATURES`
  says of the speculation workarounds, `NotRequired` (the default, true of
  an interpreter), `Mitigated` or `Unreported`.

Restoring a snapshot requires matching settings.

</details>

<details>
<summary>Select an Armv9.2 processor</summary>

```rust
use rusty_box_aarch64::boot::fdt;
use rusty_box_aarch64::{CpuModel, MachineBuilder, RamSize, SysReg, VirtConfig};

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = VirtConfig {
        cpu: CpuModel::Armv9p2,
        ..VirtConfig::default()
    };
    let machine = MachineBuilder::new(config)
        .ram(RamSize::mib(16).expect("a size the board maps"))
        .firmware(&[0; 4])
        .build()?;
    assert_eq!(machine.sysreg_read(SysReg::MIDR_EL1), Ok(0x000F_0520));
    assert_eq!(machine.sysreg_read(SysReg::CNTFRQ_EL0), Ok(1_000_000_000));
    let compatible = fdt::property(machine.device_tree(), "cpus/cpu@0", "compatible")?;
    assert_eq!(compatible, Some(&b"arm,armv8\0"[..]));
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(run)?
        .join()
        .map_err(|_| "machine thread panicked")?
}
```

</details>

### Virtualization

Use `.with_el2()` to boot a hypervisor. The processor resets at EL2 and the
guest uses `SMC` for PSCI. The builder adds the GIC virtualization interfaces
and maintenance interrupt to the device tree. Only `VirtMachine<S, WithEl2>`
exposes `sp_el2()` and `set_sp_el2()`. The default `NoEl2` machine omits that state.

<details>
<summary>Enable exception level 2</summary>

```rust
use rusty_box_aarch64::{
    El, LentStorage, MachineBuilder, MemoryLoan, RamSize, VirtConfig, VirtMachine, WithEl2,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut ram = vec![0u8; 16 << 20];
    let machine: VirtMachine<LentStorage<'_>, WithEl2> = MachineBuilder::new(VirtConfig::DEFAULT)
        .ram(RamSize::mib(16).expect("a valid size"))
        .bare()
        .with_el2()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })?;
    assert_eq!(machine.pstate().el, El::El2);
    Ok(())
}
```

</details>

### Memory ownership

`build()` allocates storage that moves with the machine. `build_in` borrows the
RAM, writable firmware variables and images you provide. Keep those buffers
alive until you drop the machine. In both cases, leave several MiB of stack for
construction, particularly in debug builds and on hosts without `alloc`.

<details>
<summary>Lend RAM to the board</summary>

```rust
use rusty_box_aarch64::{MachineBuilder, MemoryLoan, RamSize, VirtConfig};

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut ram = vec![0u8; 16 << 20];
    let machine = MachineBuilder::new(VirtConfig::default())
        .ram(RamSize::mib(16).expect("a valid size"))
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })?;
    drop(machine);
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(run)?
        .join()
        .map_err(|_| "machine thread panicked")?
}
```

</details>

**Limits.** RAM is a whole number of pages from 64 KiB up to the 255 GiB the
board can map. A flash image may be shorter than its 64 MiB bank: the rest
reads as erased flash. `BuildError` says what did not fit.

---

## 2. The serial console

`virt`'s console is its PL011 UART, and `serial(0)` borrows it — the only
port the board has, so `serial(1)` is `None`. The UART sends what the guest
writes once the guest has enabled its transmitter (`UARTCR.UARTEN` and
`TXE`), and takes input once it has enabled its receiver (`UARTEN` and
`RXE`): firmware and Linux do, a directly booted kernel finds both on, and
code on a bare machine has to switch them on itself.

<details>
<summary>Read and write the serial port</summary>

```rust,no_run
use rusty_box_aarch64::{MachineBuilder, VirtConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut ram = vec![0u8; 16 << 20];
    let mut machine = MachineBuilder::new(VirtConfig::default())
        .ram(rusty_box_aarch64::RamSize::mib(16).unwrap())
        .bare()
        .build_in(rusty_box_aarch64::MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })?;
    if let Some(mut console) = machine.serial(0) {
        let bytes: Vec<u8> = console.take_output().collect();
        print!("{}", String::from_utf8_lossy(&bytes));

        // Input waits where a QEMU character backend's would and reaches the
        // UART's FIFO as the guest reads, so a whole line goes in at once.
        let line = b"uname -a\r";
        let sent = console.send(line);
        if sent < line.len() {
            println!("the guest stopped reading; send {:?} later", &line[sent..]);
        }
    }
    Ok(())
}
```

</details>

Waiting for a prompt is a loop of "step a little, look":

<details>
<summary>Wait for a serial prompt</summary>

```rust,no_run
use rusty_box_aarch64::{GuestStorage, Levels, RunBudget, VirtMachine};

fn wait_for<S: GuestStorage, L: Levels>(
    machine: &mut VirtMachine<S, L>,
    needle: &str,
    rounds: usize,
) -> bool {
    let mut seen = Vec::new();
    for _ in 0..rounds {
        let outcome = machine.step(RunBudget::Ticks(rusty_box_aarch64::VmDuration::from_ticks(5_000_000)));
        if let Some(mut console) = machine.serial(0) {
            seen.extend(console.take_output());
        }
        if String::from_utf8_lossy(&seen).contains(needle) {
            return true;
        }
        if outcome.is_terminal() {
            return false;
        }
    }
    false
}
```

</details>

**Limits.** The output buffer holds 64 KiB; a host that never drains loses
the oldest bytes, never stalls the guest. Input is bounded too but never
lost: `send` says how much it took. `virt` has no display, so there is no
screen to read — the console is the screen.

---

## 3. Keys and text

`keyboard()` is the machine's keyboard. `virt` has no keyboard device of its
own, so on a machine built without a virtio keyboard (section 8) it is the
keyboard of the terminal on the UART, as `terminal_keyboard()` always is: key
events become the bytes an xterm sends for them — letters as characters,
Ctrl as control codes, cursor and function keys as escape sequences. It
implements `KeyboardInput`, the trait the x86 machine's PS/2 keyboard
implements too:

<details>
<summary>Send keys and pasted text</summary>

```rust
use rusty_box_aarch64::{Key, KeyAction, KeyboardInput, Typed};

/// Log in on any machine's keyboard, x86 or AArch64.
fn log_in<K: KeyboardInput>(keyboard: &mut K) -> bool {
    matches!(keyboard.type_text("root\n"), Typed::All { .. })
}

use rusty_box_aarch64::{MachineBuilder, MemoryLoan, RamSize, VirtConfig};

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut ram = vec![0u8; 16 << 20];
    let mut machine = MachineBuilder::new(VirtConfig::default())
        .ram(RamSize::mib(16).unwrap())
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })?;
    assert!(log_in(&mut machine.keyboard()));

    // Each verb says whether the input took it. Nothing runs on this bare
    // machine to read it, but the 4 KiB input buffer has room for all of these.
    let mut keyboard = machine.keyboard();
    assert!(keyboard.tap(Key::Up)); // ESC [ A
    assert!(keyboard.key(Key::CtrlL, KeyAction::Press));
    assert!(keyboard.tap(Key::C)); // 0x03
    assert!(keyboard.key(Key::CtrlL, KeyAction::Release));
    // Bytes no key produces, as a paste would send them.
    let pasted = keyboard.bytes("é".as_bytes());
    assert_eq!(pasted, 2, "both bytes of the character fit");
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(run)?
        .join()
        .map_err(|_| "machine thread panicked")?
}
```

</details>

**Limits.** `type_text` maps a US layout and reports a character with no key
(`Typed::Unmappable`) rather than guessing; send its bytes with `bytes`.
The key verbs are whole or nothing: a key, tap or character whose bytes do
not all fit in the input buffer is refused (`false`, `Typed::Refused`),
never cut in half. `bytes` is a paste: it takes as much as fits and returns
the count, which can end inside a multi-byte character, so resume from that
byte.

---

## 4. Run, step and stop

Use `RunBudget::Instructions` to count retired instructions. Switch to
`RunBudget::Ticks` to advance virtual time when the guest waits for an interrupt
in `WFI`. During the wait, timers advance while the instruction count stays still.

`VirtMachine` spends exactly the requested budget when it returns
`BudgetExhausted`. A stop request, halt or guest shutdown can return control
earlier. Check `outcome.stop` and `outcome.progress` after each call.

<details>
<summary>Handle stop reasons</summary>

```rust
use rusty_box_aarch64::{MachineBuilder, MemoryLoan, RamSize, RunBudget, StopReason, VirtConfig};

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut ram = vec![0u8; 16 << 20];
    let mut machine = MachineBuilder::new(VirtConfig::default())
        .ram(RamSize::mib(16).unwrap())
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })?;
    // Instructions, when counting work; ticks, when waiting for guest time.
    let outcome = machine.step(RunBudget::Instructions(rusty_box_aarch64::InstructionCount::new(1_000)));
    println!("retired {:?}", outcome.progress.instructions());
    if outcome.is_terminal() {
        println!("stopped at {:?}", outcome.stop);
        return Ok(());
    }
    let outcome = machine.step(RunBudget::Ticks(rusty_box_aarch64::VmDuration::from_ticks(1_000)));

    match outcome.stop {
        StopReason::BudgetExhausted => {} // keep going
        StopReason::Halted => {}          // WFI with nothing scheduled
        StopReason::ExitReached => {}     // an exit address (section 5)
        StopReason::StopRequested => {}   // a stop handle fired
        StopReason::PoweredOff => {}      // PSCI SYSTEM_OFF
        StopReason::ResetRequested => {}  // PSCI SYSTEM_RESET, if asked to stop on it
        StopReason::ProcessorOff => {}    // PSCI CPU_OFF
        StopReason::Undefined(_) | StopReason::BusFault { .. } => {} // debug stops
    }
    if outcome.is_terminal() {
        println!("done");
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(run)?
        .join()
        .map_err(|_| "machine thread panicked")?
}
```

</details>

Use the next timer deadline to decide how far a waiting guest can advance.
A stop handle also lets a person cancel the run. Interactive cancellation
depends on when the input arrives. For replay, use virtual time and deliver
recorded inputs at the same guest boundaries.

<details>
<summary>Wait for a timer or request a stop</summary>

```rust,no_run
use rusty_box_aarch64::{MachineBuilder, RunBudget, StopReason, VirtConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut machine = MachineBuilder::new(VirtConfig::default()).bare().build()?;
    if let Some(ticks) = machine.ticks_to_next_timer_deadline() {
        let woken = machine.step(RunBudget::Ticks(rusty_box_aarch64::VmDuration::from_ticks(ticks)));
        println!("after the deadline: {:?}", woken.stop);
    }

    let handle = machine.stop_handle();
    println!("Press Enter to request a stop.");
    std::thread::spawn(move || {
        let mut line = String::new();
        if let Ok(1..) = std::io::stdin().read_line(&mut line) {
            handle.stop();
        }
    });
    let outcome = machine.step(RunBudget::Instructions(rusty_box_aarch64::InstructionCount::new(100_000_000)));
    if outcome.stop == StopReason::StopRequested {
        println!(
            "stopped after {:?} instructions",
            outcome.progress.instructions()
        );
    }
    Ok(())
}
```

</details>

The power controls:

<details>
<summary>Press the power button and reset</summary>

```rust
use rusty_box_aarch64::{MachineBuilder, MemoryLoan, PowerState, RamSize, VirtConfig};

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut ram = vec![0u8; 16 << 20];
    let mut machine = MachineBuilder::new(VirtConfig::default())
        .ram(RamSize::mib(16).unwrap())
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })?;
    assert_eq!(machine.power().state(), PowerState::Running);
    // A gpio-key on the GPIO's first line (line 3, QEMU's, with
    // `DeviceLayout::QemuVirt`), held for 100 ms of guest time. A guest
    // that handles KEY_POWER shuts down; one that does not keeps running.
    machine.power().press_power_button();
    // A system reset: firmware from its reset vector, or a direct kernel loaded
    // afresh with its initrd and device tree.
    machine.power().reset();
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(run)?
        .join()
        .map_err(|_| "machine thread panicked")?
}
```

</details>

---

## 5. Memory and registers

A bare machine is the shortest path to running your own code:

<details>
<summary>Run two instructions and stop before the third</summary>

```rust
use rusty_box_aarch64::board::RAM_BASE;
use rusty_box_aarch64::{MachineBuilder, MemoryLoan, RamSize, Reg, StopReason, VirtConfig};

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut ram = vec![0u8; 16 << 20];
    let mut machine = MachineBuilder::new(VirtConfig::default())
        .ram(RamSize::mib(16).expect("a valid size"))
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })?;

    // mov x0, #42 ; add x0, x0, #1 ; b .
    for (i, word) in [0xD280_0540u32, 0x9100_0400, 0x1400_0000]
        .iter()
        .enumerate()
    {
        machine.mem_write(RAM_BASE + 4 * i as u64, &word.to_le_bytes())?;
    }
    // Unicorn's uc_emu_start: from `begin` until `until`, or `count` instructions.
    let outcome = machine.emu_start(RAM_BASE, Some(RAM_BASE + 8), None);
    assert_eq!(outcome.stop, StopReason::ExitReached);
    assert_eq!(machine.reg_read(Reg::X0), 43);

    // Exit addresses end every run before the instruction there executes.
    machine.set_exits(&[RAM_BASE + 4])?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(run)?
        .join()
        .map_err(|_| "machine thread panicked")?
}
```

</details>

Physical and virtual addresses are different verbs. A virtual access walks
the guest's current page tables as a data access would — stage 2's too
when a hypervisor at EL2 has it on for the EL1&0 regime, with no check of
the access's permissions, and descriptors read from RAM only. It reads the
tables, never the TLB, so a mapping the guest rewrote without a `TLBI`
already shows its new translation here. One that does not translate is
`NoTranslation`: the walk's fault and the stage it arose in.

<details>
<summary>Translate a guest address</summary>

```rust
use rusty_box_aarch64::board::RAM_BASE;
use rusty_box_aarch64::{MachineBuilder, MemoryLoan, RamSize, VirtConfig};

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut ram = vec![0u8; 16 << 20];
    let mut machine = MachineBuilder::new(VirtConfig::default())
        .ram(RamSize::mib(16).unwrap())
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })?;
    let mut buf = [0u8; 4];
    machine.mem_read(RAM_BASE, &mut buf)?; // guest-physical RAM
    machine.virt_read(RAM_BASE, &mut buf)?; // through the page tables
    let phys = machine.virt_to_phys(RAM_BASE)?; // walk without reading
    assert_eq!(phys, RAM_BASE, "the MMU is off out of reset");
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(run)?
        .join()
        .map_err(|_| "machine thread panicked")?
}
```

</details>

Registers are named by `Reg`, SIMD&FP registers by `VReg`, and system
registers by encoding (`SysReg`, with constants for the common ones). A host
reads and writes with the privilege of the highest implemented exception
level (EL2 with `with_el2()`, EL1 without) and none of the controls
that trap a guest; a write has the effect an `MSR` at that level would, and
a write of a translation register empties the TLB, whatever the value, so
writing one makes a changed translation table seen. At EL2 an EL1
identification register
reads the processor's own value (`MIDR_EL1`, `MPIDR_EL1`), not the one
`VPIDR_EL2` or `VMPIDR_EL2` gives EL1:

<details>
<summary>Read registers and handle a refused write</summary>

```rust
use rusty_box_aarch64::{
    MachineBuilder, MemoryLoan, RamSize, Reg, SysReg, SysRegRefusal, VReg, VirtConfig,
};

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut ram = vec![0u8; 16 << 20];
    let mut machine = MachineBuilder::new(VirtConfig::default())
        .ram(RamSize::mib(16).unwrap())
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })?;
    machine.reg_write(Reg::X1, 0x1234);
    machine.vreg_write(VReg::new(0).expect("V0"), 1 << 100);
    assert_eq!(machine.sysreg_read(SysReg::MIDR_EL1), Ok(0x411F_D073));

    match machine.sysreg_write(SysReg::MIDR_EL1, 0) {
        Ok(()) => {}
        Err(SysRegRefusal::Absent) => println!("this processor has no such register"),
        Err(SysRegRefusal::ReadOnly) => println!("read-only"),
        Err(SysRegRefusal::WriteOnly) => println!("write-only"),
    }

    // The whole architectural state at one moment.
    let state = machine.cpu_snapshot();
    println!("pc={:#x} at EL{}", state.pc, state.pstate.el.index());
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(run)?
        .join()
        .map_err(|_| "machine thread panicked")?
}
```

</details>

**Limits.** `mem_read` and `mem_write` reach RAM only; a device window is
the guest's to touch, since a host read of a UART register would consume the
byte it returned.

---

## 6. Watch what the guest does

An observer is a type, not a callback list: it rides in the machine's own
type, so a machine that observes nothing pays nothing.

<details>
<summary>Count instructions, exceptions and accesses</summary>

```rust
use rusty_box_aarch64::instrumentation::{ExceptionTaken, MemoryAccess};
use rusty_box_aarch64::{
    InstructionCount, Instrumentation, MachineBuilder, MemoryLoan, RamSize, RunBudget, VirtConfig,
};

#[derive(Default)]
struct Counter {
    executed: u64,
    exceptions: u64,
    accesses: u64,
}

impl Instrumentation for Counter {
    fn before_execution(&mut self, _pc: u64, _insn: u32) {
        self.executed += 1;
    }

    fn exception(&mut self, _taken: ExceptionTaken) {
        self.exceptions += 1;
    }

    fn memory_access(&mut self, _access: MemoryAccess) {
        self.accesses += 1;
    }
}

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut ram = vec![0u8; 16 << 20];
    let mut machine = MachineBuilder::new(VirtConfig::default())
        .ram(RamSize::mib(16).expect("a valid size"))
        .bare()
        .instrumentation(Counter::default())
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })?;
    let budget = InstructionCount::new(8);
    let outcome = machine.step(RunBudget::Instructions(budget));
    assert_eq!(outcome.progress.instructions(), Some(budget));
    println!("{} instructions", machine.instrumentation().executed);
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(run)?
        .join()
        .map_err(|_| "machine thread panicked")?
}
```

</details>

The hooks: `before_execution`, `after_execution`, `branch` and
`wait_for_interrupt` for execution; `exception` for every synchronous
exception, IRQ and FIQ taken (with the vector, the syndrome and the fault
address); `memory_access` for every data access that completes on the
physical bus. Each defaults to nothing.

An observer also says, by `Instrumentation::EXECUTION`, whether it must hear
of every instruction. `Execution::Skippable` lets the machine fast-forward
instructions whose only effect is the passage of time: the whole iterations of
a loop that waits for the system counter to pass a value, as firmware delays
do, which it jumps over exactly, leaving the state running them would leave.
The observer is then not called for those instructions, and it is called as
usual for every instruction the machine does run. The default is
`Execution::Heard`, which keeps every hook call; `NoInstrumentation` is
`Execution::Skippable`.

---

## 7. Save and restore

A snapshot is the whole machine — processor (TLB included), devices, RAM and
the variable store — written to any `SnapWrite` and read back from any
`SnapRead`. A `Vec<u8>` is one, and so is a byte slice.

<details>
<summary>Restore a saved machine</summary>

```rust
use rusty_box_aarch64::{MachineBuilder, MemoryLoan, RamSize, VirtConfig};

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut ram = vec![0u8; 16 << 20];
    let mut machine = MachineBuilder::new(VirtConfig::default())
        .ram(RamSize::mib(16).unwrap())
        .bare()
        .build_in(MemoryLoan {
            ram: &mut ram,
            vars: &mut [],
        })?;
    let mut image = Vec::new();
    machine.save_snapshot(&mut image)?;
    // ... run on, then go back:
    machine.restore_snapshot(&mut image.as_slice())?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(run)?
        .join()
        .map_err(|_| "machine thread panicked")?
}
```

</details>

**Limits.** Firmware and kernel images are recorded by hash, not copied, so
an image restores only into a machine built the same way — the same RAM,
images, boot method, clock and identity (`MachineBuilder::identity`, every
name and number of it) — and is refused, with nothing changed, by any
other. Host-side state stays with the host: serial input not yet taken is
dropped and the terminal's held modifiers released, so type again after a
restore; the display's next refresh sends the whole picture. A restore that
fails part-way through an image leaves the machine switched off until
`power().reset()`.

---

## 8. A screen, a keyboard and a pointer

QEMU's `virt` takes a display and input devices as `-device` options. The
builder takes the three QEMU's display front ends drive — `virtio-gpu-device`
(2D, with a VESA E-EDID 1.4 EDID of the board's own, its preferred mode
the display's size, naming the display by the board's identity), `virtio-keyboard-device` and `virtio-tablet-device`
— and plugs each into the first free virtio-mmio transport. With
`VirtConfig::transport_order` set to `TransportOrder::LastFree` it plugs
each into the last free one instead, as QEMU does.
A board with them has non-legacy transports (QEMU's
`-global virtio-mmio.force-legacy=false`): these are virtio 1.0 devices,
which Linux's drivers refuse on a legacy transport.

<details>
<summary>Attach a display, keyboard and tablet</summary>

```rust
use rusty_box_aarch64::{
    MachineBuilder, NullDisplay, PointerInput, PointerPos, Refreshed, Resolution, VirtConfig,
};

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut machine = MachineBuilder::new(VirtConfig::default())
        .bare()
        .virtio_display(Resolution::new(1024, 768))
        .virtio_keyboard()
        .virtio_tablet()
        .build()?;

    let mut display = machine.display().expect("built with a display");
    // The size the display asks the guest for, as a QEMU window of that size
    // would: in its display information and its EDID.
    assert_eq!(
        display.preferred_resolution(),
        Some(Resolution::new(1024, 768))
    );
    // No driver has set a scanout yet: the screen is blank at that size.
    assert_eq!(display.resolution(), None);
    assert_eq!(display.refresh(&mut NullDisplay), Refreshed::Frame);
    assert_eq!(display.refresh(&mut NullDisplay), Refreshed::Unchanged);
    // A window resized: a display event the guest's driver answers by
    // changing mode.
    display.request_resolution(Resolution::new(1280, 800));

    // The tablet places the pointer anywhere on the picture, whatever its size.
    let mut pointer = machine.pointer().expect("built with a tablet");
    let middle = PointerPos::from_pixel(512, 384, 1024, 768);
    // Nothing has driven the tablet on this bare machine, so it takes nothing.
    assert!(!pointer.move_to(middle));
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(run)?
        .join()
        .map_err(|_| "machine thread panicked")?
}
```

</details>

`refresh` pushes what changed since the last refresh into any
`DisplaySink` — the trait the x86 machine's VGA pushes into, so a front end
draws either — a new size first, then the changed rectangle as RGBA, with
the guest's hardware cursor drawn over it. `keyboard()` on such a machine is
the virtio keyboard: keys reach the guest as Linux input events, each
followed by a sync, as QEMU's front ends send them; `terminal_keyboard()`
still types on the serial console. `pointer()` is the tablet: positions on
`PointerPos`'s 0 to `0xFFFF` scale (`from_pixel` scales a pixel of the
picture), buttons, and wheel detents, through `PointerInput`.

**Limits.** An input device takes nothing until its driver is ready, and an
event only when the driver has queued a buffer for each of its parts: a key
or a move it cannot take whole is refused (`false`), never cut, so offer it
again after stepping. UEFI firmware built for `virt` (`ArmVirtQemu`) binds the
display but, as on QEMU, draws its console only on PCI displays, so the
screen stays blank until the operating system's driver takes it. The display
needs `alloc`.

---

## 9. A disk

`virtio_disk` plugs in QEMU's `virtio-blk-device` over a raw image, as
`-drive file=disk.img,format=raw,if=none,id=hd0 -device
virtio-blk-device,drive=hd0` does; it takes the next transport after the
display and input devices (up from the first, or down from the last with
`TransportOrder::LastFree`), and Linux sees it as `/dev/vda`. The image is
host memory (`Disk::memory`) or a host file read and written in place
(`Disk::file`, with `std`), and the machine keeps it.

<details>
<summary>Attach a memory disk</summary>

```rust
use rusty_box_aarch64::{Disk, MachineBuilder, VirtConfig};

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut machine = MachineBuilder::new(VirtConfig::default())
        .bare()
        .virtio_disk(Disk::memory(vec![0; 1 << 20]))
        .build()?;

    let disk = machine.disk().expect("built with a disk");
    assert_eq!(disk.sectors(), 2048);
    // What the guest wrote, for a memory disk.
    assert_eq!(disk.memory_bytes().map(<[u8]>::len), Some(1 << 20));
    // A file disk: make what the guest wrote durable before the host lets go of
    // it, and hear of any host error a guest request met.
    let disk = machine.disk_mut().expect("built with a disk");
    assert!(disk.take_io_error().is_none());
    disk.flush()?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(run)?
        .join()
        .map_err(|_| "machine thread panicked")?
}
```

</details>

The device is the one QEMU makes for a drive given every default: one queue
of 256 entries, a write-back cache the driver may turn off, discard requests
ignored, write-zeroes honoured, and no serial number. **Limits.** A request
completes before the driver's notification returns, where QEMU's block layer
completes it later; the guest sees the same results, sooner. A host error is
an I/O error to the guest, which is QEMU's default except for a write that
finds the host's disk full, where QEMU stops the machine until the user
resumes it. A snapshot holds the disk's size but not its contents: it
restores onto the disk as it is, like a QEMU migration over shared storage.
A disk needs `alloc`.

---

## Code for any machine

`Machine` (with `RunOutcome` and `SerialPort`) is the part every interpreted
rusty_box machine shares — step, the serial console, the keyboard — so a
host can write its boot-and-log-in logic once and run it on an x86 or an
AArch64 guest. Each machine still answers in its own outcome type; the trait
asks only how far it got and whether it is finished. An x86 machine on the
hypervisor engine is deliberately not a `Machine`: it has its own driver, and
the type system keeps it out rather than a `step` that refuses at run time.

<details>
<summary>Use a shared keyboard and serial helper</summary>

```rust
use rusty_box_aarch64::{KeyboardInput, Machine, RunBudget, RunOutcome, SerialPort, Typed};

fn type_after_prompt<M: Machine>(
    machine: &mut M,
    prompt: &[u8],
    text: &str,
) -> Result<bool, M::Error> {
    let mut seen = Vec::new();
    for _ in 0..1_000 {
        let outcome = machine.step(RunBudget::Ticks(rusty_box_aarch64::VmDuration::from_ticks(1_000_000)))?;
        if let Some(mut console) = machine.serial(0) {
            seen.extend(console.take_output());
        }
        if seen.windows(prompt.len()).any(|w| w == prompt) {
            return Ok(matches!(
                machine.keyboard().type_text(text),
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

An AArch64 machine's runs always end with an outcome, so its `Error` is
`Infallible`; the x86 machine's is `rusty_box::Error`.

## How this compares with the x86 machine

| | x86 (`rusty_box`) | AArch64 (`rusty_box_aarch64`) |
|---|---|---|
| `RunBudget` and `Progress` | [PC tick limits are checked between batches](automation.md#5-run-step-and-stop) | `virt` stops at the requested tick on budget exhaustion |
| Shared verbs | `Machine`, `RunOutcome`, `SerialPort` | the same traits |
| Keyboard | PS/2 scancodes, `KeyboardInput` | xterm bytes on the UART, or the virtio keyboard; `KeyboardInput` |
| Screen | VGA text and graphics, into a `DisplaySink` | the serial console, or virtio-gpu into a `DisplaySink` |
| Mouse | PS/2 | the virtio tablet, `PointerInput` |
| Disk | ATA and ATAPI on the IDE channels | virtio-blk over a `Disk` |
| Power | ACPI power button, reset | `gpio-key` power button, PSCI, reset |
| Registers | `X86Reg`, MSRs by index | `Reg`, `VReg`, `SysReg` by encoding |
| Observer | `Instrumentation` | `Instrumentation` (its own hooks) |
| Snapshots | `std::io` streams | `SnapWrite` / `SnapRead` (no `std` needed) |

## Keeping the interpreter's speed

`cargo xtask ci` holds the trace loop's speed with its step "aarch64
hot-loop host instructions", which runs after the AArch64 machine's tests.
It builds `aarch64_perfbench` and runs its five loops (`alu`, `memcpy`,
`fnv`, `fp`, and `mmio`, whose every instruction takes the
per-instruction path), plain and hooked, under valgrind's callgrind,
counting the host instructions executed inside `VirtMachine::run_until`.
Each count is compared with the one committed in
`xtask/aarch64_hot_loop_baseline.txt`, and a rise of more than 0.5% fails
the step; a fall of more than 0.5% is reported, so that the baseline can
be refreshed to keep the gain. The ten runs take about four minutes on
four cores.

The count is deterministic, which a timing on a shared host is not, but it
belongs to one compiler and one host: the baseline names the `rustc`
commit, the host target and whether the host has fused multiply-add (the
`fp` loop calls glibc's `fma`, which picks its code by it). The step is
skipped, with the reason printed, where valgrind does not run — it does
not exist on Windows — and where the compiler or host differs from the
baseline's. It counts instructions, not time: a change that keeps the
count but runs slower (a cache miss, a mispredicted branch) passes it.

To refresh the baseline — after a change that is meant to move the counts,
or with a new compiler — run, on a Linux host with valgrind:

```text
cargo xtask hot-loop-baseline
```

It counts the ten runs, prints them against the old baseline when the
toolchain matches, and rewrites the file; commit it with the change that
moved the counts.

## Where to look next

[Boot commands](../rusty_box_aarch64/README.md#boot-uefi-or-linux) · [Connect boards](aarch64-composable-machines.md) · [Hardware and verification](../rusty_box_aarch64/REFERENCE.md)

Run `cargo test --locked -p rusty_box_aarch64 --features std --doc` to check this guide.
