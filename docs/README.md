# Embed Rusty Box

## Run two guest programs

Choose one column. Each link opens a complete program with its run command on the first line.
The interpreter runs both programs on your host. You don't need a cross-compiler, firmware or disk.

| Start here | x86 | Arm (AArch64) |
| --- | --- | --- |
| 1. Put a result in your own RAM | [borrowed_memory](../rusty_box/examples/borrowed_memory.rs) | [aarch64_borrowed_memory](../rusty_box_aarch64/examples/aarch64_borrowed_memory.rs) |
| 2. React to writes during execution | [observe_device](../rusty_box/examples/observe_device.rs) | [aarch64_observe_device](../rusty_box_aarch64/examples/aarch64_observe_device.rs) |

### 1. Start with RAM

The host lends a byte array to the emulator and puts `39` in a CPU register.
The guest adds `3` and stores the result. After the loan ends, Rust reads `42` from the original array.
Change `39` to `10` and run again. Both the register and the array should contain `13`.

| | x86 | AArch64 |
| --- | --- | --- |
| Code runs in | `MemorySession` with `FlatMemory` | `Aarch64Machine` with only `Ram` |
| Guest writes | `EAX` to address `0x2000` | `W0` to the address in `X1`, here `0x100` |
| Why it returns | The guest executes `hlt` | The two-instruction budget runs out |

### 2. Map an LED register

In the second program, address `0x90000` controls an LED. The CPU still executes ordinary stores and loads.
The board sends accesses at that address to Rust methods on `Led`. This is **memory-mapped I/O** (MMIO).

1. The guest stores `25`. The device saves the brightness and returns `Some(BrightnessSet(25))`.
2. The emulator calls `show` immediately. The app counts writes separately from the brightness stored in the device.
3. The guest stores `80` and then reads the LED. The host prints the register after the run returns.

```text
Write 1 set brightness to 25
Write 2 set brightness to 80
Guest read 80
```

Try returning `None` after saving the brightness in `Led::write`. The first two lines disappear. The guest still reads `80`.

[How to implement a device and attach handlers](events.md) · [Connect two Arm boards](aarch64-composable-machines.md)

## Use your own project

Create a Cargo binary next to this checkout. Copy one linked file into `src/main.rs`.
From that new project, run **one** of these commands to add its dependency, then run `cargo run`.

```sh
# x86
cargo add --path ../rusty_box/rusty_box --no-default-features --features std

# Arm
cargo add --path ../rusty_box/rusty_box_aarch64 --features custom-board
```

## Choose memory

| Guest | What you have | What to use |
| --- | --- | --- |
| AArch64 | Borrowed RAM, optional ROM and devices | [`AddressSpace`](../rusty_box_aarch64/src/board/address_space.rs) with `custom-board` |
| AArch64 | A Linux kernel or UEFI firmware | [`MachineBuilder` for virt](aarch64-automation.md) |
| x86 | Let the CPU allocate contiguous RAM | [`CpuEmulator`](../rusty_box/examples/owned_memory.rs) with `alloc` |
| x86 | One slice, contiguous or scattered | [`FlatMemory`](../rusty_box/src/memory/flat.rs) or [`MappedMemory`](../rusty_box/src/memory/mapped.rs) |
| x86 | Separate slices for code, data and stack | [`DirectMemory`](../rusty_box/src/memory/direct.rs) |
| x86 | Data stored behind callbacks | [`IndirectRam`](../rusty_box/src/memory/indirect.rs) on a borrowed map |
| x86 | A complete PC | [`MachineBuilder` for the PC](automation.md) |

[Examples](../examples/README.md) · [x86 memory and resume rules](../rusty_box/examples/README.md) · [Arm board rules](aarch64-composable-machines.md) · [Safety](safety-doctrine.md)
