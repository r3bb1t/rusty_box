# Arm in Rust

[First program](../docs/README.md#arm) · [Device tutorial](../docs/events.md#arm-custom-board) · [Connect two boards](../docs/aarch64-composable-machines.md) · [x86](../rusty_box/README.md)

`rusty_box_aarch64` runs 64-bit Arm instructions. Choose a machine based on the
hardware your guest expects. Both paths use the same interpreter.

| Guest | Machine | Feature to start with |
| --- | --- | --- |
| Your own code and memory map | `Aarch64Machine` with a CPU and `AddressSpace` | `custom-board` |
| Firmware or a Linux kernel for `virt` | `MachineBuilder` creates a `VirtMachine` with the built-in board | `std` |

The interpreter supports `no_std` and caller-owned storage. The built-in board can
also borrow memory through `build_in`. AArch32 and exception level 3 are unsupported.

## Start with a byte array

From the repository root, run an AArch64 guest with one page of RAM.

```sh
cargo run --locked -p rusty_box_aarch64 --features custom-board --example aarch64_borrowed_memory
```

```text
Stop: BudgetExhausted, X0 = 42
guest wrote 42 to caller-owned RAM at 0x100
```

The guest executes `add w0, w0, #3` followed by `str w0, [x1]`. The host set `X0` to 39
and `X1` to `0x100`. When the machine releases its memory loan, the host reads the
four bytes at that offset as a little-endian integer.

<details>
<summary>Complete program for the Arm dependency from the first tutorial</summary>

```rust
use rusty_box_aarch64::board::address_space::{AddressSpace, Ram};
use rusty_box_aarch64::{
    Aarch64Machine, ClockHz, Cpu, CpuConfig, CpuModel, NoEl2, PhysAddr, Reg, RunBudget, StopReason,
};

const RESULT: usize = 0x100;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut bytes = [0; 4096];
    let code = [
        0x1100_0C00u32, // add w0, w0, #3
        0xB900_0020,    // str w0, [x1]
    ];
    for (slot, word) in bytes.chunks_exact_mut(4).zip(code) {
        slot.copy_from_slice(&word.to_le_bytes());
    }

    {
        let ram = Ram::new(PhysAddr::new(0), &mut bytes)?;
        // Just RAM. No ROM or peripherals.
        let board = AddressSpace::new(ram, None, ()).map_err(|error| error.reason)?;
        let config = CpuConfig {
            ips: ClockHz::new(1_000_000).ok_or("invalid tick rate")?,
            reset_pc: 0, // Start at the first instruction in RAM.
        };
        // This guest needs no hypervisor, so leave exception level 2 disabled.
        let cpu = Cpu::<NoEl2>::new(CpuModel::CortexA57, config);
        let mut machine = Aarch64Machine::new(cpu, board);
        machine.reg_write(Reg::X0, 39);
        machine.reg_write(Reg::X1, RESULT as u64);
        let run = machine.step(RunBudget::Instructions(rusty_box_aarch64::InstructionCount::new(code.len() as u64)))?;
        if run.stop != StopReason::BudgetExhausted {
            return Err(format!("Unexpected stop: {:?}", run.stop).into());
        }
        println!("Stop: {:?}, X0 = {}", run.stop, machine.reg_read(Reg::X0));
    }

    // The machine has returned the loan. Inspect the same bytes the guest wrote.
    let value = u32::from_le_bytes(bytes[RESULT..RESULT + 4].try_into()?);
    println!("guest wrote {value} to caller-owned RAM at {RESULT:#x}");
    Ok(())
}
```

</details>

### Choose a budget

- `RunBudget::Instructions(InstructionCount::new(n))` limits retired instructions. A guest waiting for an interrupt can advance virtual time without retiring instructions.
- `RunBudget::Ticks(VmDuration::from_ticks(n))` bounds virtual time. Use it for timers, sleeping guests or [linked machines](../docs/aarch64-composable-machines.md#delivery-order-and-replay).

Read `run.stop` after each call to `step`. `BudgetExhausted` means the guest reached
the limit. A further step continues from the current program counter.

## Attach a peripheral

Use `MappedDevice::registers` for a device with read, write and reset methods.
The [printer](../examples/portable_printer/src/main.rs) shares its register methods
with the x86 PC. Arm checks the register width before each call. For a board with
just that printer, the host can clear its counter between runs with
`machine.with_devices_mut(|devices| devices.device().model_mut().reset())`.

For interrupts or timers, implement `IrqMmioModel` and `ClockedDevice` and use
`MappedDevice::new`. The [controller guide](../docs/aarch64-composable-machines.md)
shows how the CPU wakes at a device deadline.

## Boot UEFI or Linux

Run these commands from the workspace root with guest files for **AArch64**.
The examples use a Cortex-A57 by default. `--cpu armv9.2` selects the Armv9.2 model with SME2.

### UEFI shell

On Debian or Ubuntu the `qemu-efi-aarch64` package provides the AAVMF images.
The runner waits for `Shell>`, types `memmap` and waits for the prompt again.

```sh
cargo run --locked --release -p rusty_box_aarch64 --features std --example uefi_virt -- \
  --code /usr/share/AAVMF/AAVMF_CODE.no-secboot.fd \
  --vars /usr/share/AAVMF/AAVMF_VARS.fd \
  --until 'Shell>' --type 'memmap\r' --until 'Shell>'
```

### Linux serial console

Supply an uncompressed arm64 kernel `Image` and a matching initramfs.
This script expects a guest that accepts `root` without a password on the serial console.
Adapt the prompts and login to your image.

```sh
cargo run --locked --release -p rusty_box_aarch64 --features std --example linux_virt -- \
  --kernel Image --initrd initramfs.cpio.gz \
  --until 'login: ' --type 'root\r' --until '# ' \
  --type 'uname -a\r' --until '# '
```

Add `--interactive` to use the terminal after the script finishes. Press `Ctrl-]` to exit.
The board generates a device tree. If you supply one with `--dtb`, its interrupt
numbers must match the board. For a tree generated by QEMU, see the
[board configuration](REFERENCE.md#board-identity-and-configuration).

[Automate virt from Rust](../docs/aarch64-automation.md) · [Use Workstation](../docs/getting-started.md#start-an-arm-vm)

## Where the references differ

Arm's specifications determine instruction and register behavior. The built-in
board follows QEMU's `virt` conventions where the hardware specifications leave
room for a board choice. The [compatibility record](REFERENCE.md#where-the-references-differ)
explains individual decisions and test evidence.

[Hardware coverage](REFERENCE.md#what-is-modelled) · [Verification](REFERENCE.md#verification) · [Limitations](REFERENCE.md#not-implemented) · [Performance](REFERENCE.md#speed)

### QEMU fingerprints left

See the [remaining compatibility values](REFERENCE.md#qemu-fingerprints-left)
for guest-visible defaults retained for existing firmware and drivers.
