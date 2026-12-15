# Embedding Rusty Box in Rust

[Browse runnable examples](../examples/README.md)

Choose what your guest needs. Run the commands below from the workspace root.

| I want to… | Start here | Working example |
| --- | --- | --- |
| Execute x86 instructions without booting a PC | [`CpuEmulator`](#run-x86-code) | [Call a guest function](../rusty_box/examples/cpu_facade.rs) |
| Use my own RAM | [`MemorySession`](#choose-memory) | [Borrow a slice](../rusty_box/examples/cpu_only.rs) |
| React to events and keep application state | [`App` and extractors](events.md) | [One handler](../rusty_box/examples/typed_events.rs) |
| Add a peripheral to a PC | [`MmioWindow`](#attach-a-pc-device) | [One register](../rusty_box/examples/register_window.rs) |
| Build a board or connect two controllers | [`Aarch64Machine`](aarch64-composable-machines.md) | [Two controllers](../examples/embedded_controller/src/main.rs) |
| Boot an existing machine | [x86 PC](automation.md) or [AArch64 virt](aarch64-automation.md) | [Linux guest workflows](../examples/execution_workflows/README.md#sample-linux-tasks-from-the-emulator-host) |
| Run a static Linux/i386 ELF without a kernel | [Supported ABI](../rusty_box_linux_user/README.md) | [Build the guest programs](../rusty_box_linux_user/README.md#build-and-run-the-two-guest-executables) |

## Run x86 code

Start with three instructions in 32-bit protected mode. The CPU owns the RAM.
Your program supplies the bytes, a starting register value and a budget.

```rust
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::CpuEmulator;
use rusty_box::cpu::registers::EAX;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut cpu = CpuEmulator::builder()
        .ram(0x3000)
        .entry(0x1000)
        .stack(0x2ffc)
        .build()?;

    let code = [
        0x83, 0xc0, 3, // add eax, 3
        0x40,          // inc eax
        0xf4,          // hlt
    ];
    cpu.memory().write_phys(BxPhyAddress::new(0x1000), &code)?;
    cpu.regs().write(EAX, 38);

    let run = cpu.run(8);
    println!("EAX = {}, stop = {:?}", cpu.regs().read(EAX), run.stop);
    Ok(())
}
```

Expect `EAX = 42, stop = Inactive(Halted)`. To use this in your own Cargo project,
add the local crate with `cargo add --path /path/to/rusty_box/rusty_box --no-default-features --features alloc`.

For a complete example with a tracer, a return address and port output, run

```sh
cargo run --locked -p rusty_box --no-default-features --features alloc --example cpu_facade
```

### Decide when to resume

Check [`SessionStop`](../rusty_box/src/cpu/memory_session/control.rs) after each
`step()` or `run(budget)`. The budget counts engine work. Repeated string
operations and exception restarts can make this differ from retired instructions.

| Stop | What the host should do |
| --- | --- |
| `Budget` | Read results or supply another budget. |
| `Breakpoint` or `Observer` | Inspect registers and adjust the breakpoint or hook before resuming. |
| `Inactive` | Check the activity. A halted CPU needs a wakeup or reset to make progress. |
| `Exit(error)` | Check the specific error before retrying. For supported scalar port I/O, use `service_scalar_io` to complete the operation once. |
| `Yielded` | Check progress before trying again. Avoid an unbounded retry loop. |

Use `build_with_tracer` and implement `Instrumentation` for instruction callbacks.
Select the hooks you need with `active_hooks`. To notify application handlers
when a meaningful operation completes, [publish a typed event](events.md).

## Choose memory

| Storage you have | API |
| --- | --- |
| Let the CPU allocate contiguous RAM | [`CpuEmulator`](../rusty_box/src/cpu/memory_session/owned.rs) with the `alloc` feature |
| One contiguous slice | [`FlatMemory`](../rusty_box/src/memory/flat.rs) |
| One allocation mapped at scattered guest addresses | [`MappedMemory`](../rusty_box/src/memory/mapped.rs) |
| Separate code, data and stack slices | [`DirectMemory`](../rusty_box/src/memory/direct.rs) |
| Data stored behind callbacks | Add [`IndirectRam`](../rusty_box/src/memory/indirect.rs) to a borrowed map |

For borrowed memory, create a CPU with `BxCpuBuilder`, then use
`MemorySession::new(&mut cpu, memory.loan())`. Call `reset_at` to set the entry
mode, instruction pointer and stack, then `run_controlled` with a budget.
The session borrows both CPU and storage exclusively. End its scope to access
the original slices or replace the map. This path works without an allocator.

- **Direct regions** lend 1–16 nonempty regions in ascending physical address order. Use disjoint whole 4 KiB guest pages and supply a separate `u32` code stamp per page. Host slices need no special alignment. Check `DirectMemory::MAX_REGION_LEN`. ROM supports fetch and ignores guest writes.
- **Indirect RAM** adds one disjoint range via `with_indirect_ram`. Its provider must support infallible data access and satisfy `Send + Sync`. Keep executable bytes in direct storage.
- **Host edits** go through `memory().write_phys` so modified code gets refetched. A checked host transfer must fit one backing. After editing page tables call `invalidate_translations()` before resuming. Starting a new session clears cached translations and decoded code.
- **Missing memory** can fail a checked host read even where a guest data read sees open bus. Unavailable instruction fetch can cause a host exit. Guest page faults follow architectural exception delivery.

[Run the independent RAM example](../examples/execution_workflows/README.md#lend-custom-ram-to-the-x86-interpreter)

## Attach a PC device

Start with [a register bank](../examples/device_models/src/register_bank.rs).
Pass its read and write functions to `MmioWindow::registers`. Call `install`
with the PC and a physical base address. The model receives offsets within its
window. The example guest reads 7, adds 5, writes the register and reads back 12.

```sh
cargo run --locked -p rusty_box --no-default-features --features std --example register_window
```

Join windows with `then` before installation. If a join fails, the error owns
both windows so you can correct placement. [Compose several windows](../rusty_box/examples/hardware_topology.rs)

Choose one [device trait](../rusty_box_devices/src/composition.rs) for more complex devices.
Implement `IrqMmioModel` if writes need an interrupt line. Implement `MmioModel`
if they also need DMA. Both work with `MmioWindow::with_model` and require
`Send` for this PC attachment. The [GPU example](../rusty_box/examples/composed_hardware.rs)
shows how to publish a completed DMA write and acknowledge its interrupt.

## Reference

Generate local API docs with `cargo doc --no-deps -p rusty_box -p rusty_box_core -p rusty_box_devices -p rusty_box_aarch64 --features rusty_box_aarch64/custom-board`.
Open `target/doc/rusty_box/index.html` for x86 and `target/doc/rusty_box_aarch64/index.html` for boards.

[Safety rules](safety-doctrine.md) · [Performance checks](performance.md) · [Desktop application](getting-started.md)
