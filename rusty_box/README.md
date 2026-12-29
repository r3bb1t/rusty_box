# x86 in Rust

[First program](../docs/README.md#x86) · [Device tutorial](../docs/events.md#x86-pc) · [Boot a PC](../docs/automation.md) · [Arm](../rusty_box_aarch64/README.md)

Choose the smallest environment that supplies what the guest needs.

| If you need | Start with | Who owns memory |
| --- | --- | --- |
| A processor and a block of RAM | `CpuEmulator::builder()` | The emulator allocates RAM. |
| Control over the physical map | `MemorySession::new` | Your program lends the CPU and storage. |
| Devices, interrupts or a bootable PC | `Emulator` or `MachineBuilder` | The PC manages its own physical address space. |

The CPU-only paths start in real mode or flat 32-bit protected mode.
For the [first program](../docs/README.md#x86), `CpuEmulator` picks protected mode by default.
Use `std` without default features for a headless host. `alloc` is enough for `CpuEmulator`.
Borrowed sessions work without either feature.

## Run code with your own RAM

The host lends a byte array to `FlatMemory`. The guest stores a result into it.
The braces inside `main` mark the lifetime of the loan. Once it ends, the host
can read those same bytes. There's no copy back.

```sh
cargo run --locked -p rusty_box --no-default-features --features std --example borrowed_memory
```

```text
Stop: Inactive(Halted), EAX = 42
guest wrote 42 to caller-owned RAM at 0x2000
```

<details>
<summary>Complete program for the x86 dependency from the first tutorial</summary>

```rust
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::builder::BxCpuBuilder;
use rusty_box::cpu::memory_session::{EntryMode, MemorySession};
use rusty_box::cpu::registers::EAX;
use rusty_box::memory::flat::FlatMemory;

const ENTRY: u32 = 0x1000;
const RESULT: usize = 0x2000;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut cpu = BxCpuBuilder::new().build()?;
    let mut bytes = [0; 0x3000];
    // The CPU tracks changes to executable pages with one counter per page.
    let mut stamps = [0; FlatMemory::required_stamps(0x3000)];
    {
        let mut memory = FlatMemory::new(&mut bytes, &mut stamps)?;
        let mut session = MemorySession::new(&mut cpu, memory.loan());
        session.reset_at(EntryMode::Protected32, ENTRY, 0x2FFC)?;
        session.memory().write_phys(
            BxPhyAddress::new(u64::from(ENTRY)),
            &[
                0x83, 0xC0, 3, // add eax, 3
                0xA3, 0, 0x20, 0, 0,    // mov [0x2000], eax
                0xF4, // hlt
            ],
        )?;
        session.regs().write(EAX, 39);
        let run = session.run_controlled(8);
        println!("Stop: {:?}, EAX = {}", run.stop, session.regs().read(EAX));
    }

    // Ending the loan gives the caller access to the same backing bytes.
    let value = u32::from_le_bytes(bytes[RESULT..RESULT + 4].try_into()?);
    println!("guest wrote {value} to caller-owned RAM at {RESULT:#x}");
    Ok(())
}
```

</details>

`reset_at(EntryMode::Protected32, entry, stack)` sets the instruction and stack
pointers. It also writes a 24-byte segment descriptor table at physical address
`0x800`. If a custom map leaves that address unmapped, choose writable RAM with
`EntryMode::Protected32WithGdt(address)`.

### Choose a backing

| Layout | Use | Constraint |
| --- | --- | --- |
| One contiguous slice | `FlatMemory` | Supply `FlatMemory::required_stamps(len)` counters. |
| Several guest ranges from one allocation | `MappedMemory` | The map assigns each range an offset in that allocation. |
| Independently allocated code, stack and data | `DirectMemory` | Lend 1–16 nonempty regions in ascending guest address order. |
| Data serviced by a provider | `with_indirect_ram` | Add one disjoint range. `IndirectRam` requires infallible data access and `Send + Sync`. Keep code in direct memory. |

For direct regions, use disjoint whole 4 KiB guest pages and check `DirectMemory::MAX_REGION_LEN`.
The host slices need no special alignment. Each page has a `u32` counter so the CPU can
detect changes to cached code. ROM allows instruction fetch and ignores guest writes.

Use `memory().write_phys` to edit code during a session so the CPU fetches the new bytes.
A checked host transfer must fit in one backing. After a host page-table edit, call
`invalidate_translations()`. To replace a backing, end the session first. A new session
clears translations and cached code. [Run the separate allocation example](../examples/execution_workflows/README.md#lend-custom-ram-to-the-x86-interpreter)

## Resume a CPU session

`CpuEmulator::run` and `MemorySession::run_controlled` both return a `SessionRun`.
Inspect `stop` before resuming. The instruction counter measures engine work. Repeated
string operations and exception restarts can make it differ from retired instructions.

| `SessionStop` | What to do next |
| --- | --- |
| `Budget` | Supply another budget to continue from the current instruction pointer. |
| `Breakpoint` or `Observer` | Inspect the CPU and adjust the breakpoint or hook if necessary. |
| `Inactive` | Check the activity. A halted CPU needs a wakeup or reset. |
| `Exit(error)` | Inspect the error before retrying. An unfinished port operation may need host input. |
| `Yielded` | Check progress before trying again. |

For a scalar `IoUnavailable` exit, call `service_scalar_io` before another run or state edit.
Return `Some(value)` for input or `Some(0)` to acknowledge output. Completion advances
the instruction pointer once. Return `None` only if the device has had no effect.
String I/O has no such continuation.

## Add hardware to a PC

Use a memory-mapped window for a device the guest accesses with loads and stores.
The [LED tutorial](../docs/events.md) covers the simplest case. For interrupts and
direct memory access (DMA), choose the narrowest interface the device needs.

| Device needs | Implement | Attach with |
| --- | --- | --- |
| Registers | Two ordinary methods | `MmioWindow::registers` |
| Registers and an interrupt | `IrqMmioModel` | `MmioWindow::with_model` and an `IsaIrq` |
| Interrupts and writes to guest RAM | `MmioModel` | `MmioWindow::with_model` and an `IsaIrq` |

Both constructors accept `.with_events(app)`. The [printer](../examples/portable_printer/src/main.rs)
uses the same register methods and event handler on the PC and Arm.

Use `App::new()` for handlers that always succeed. Use `App::fallible()` when
a handler returns an error that converts to `SubscriberError`. If an existing
call to `App::fallible()` has no handler that determines the error type, switch
to `App::new()` or specify `App::<_, SubscriberError>::fallible()`. For a local
subscription list you can specify `Subscriptions::<Event, SubscriberError>::new()`.

A window starts at one page. Use `with_pages` to resize it and `then` to place a
second window immediately after it. Each device sees its own offset zero. A failed
join returns both devices and their handlers so you can correct the wiring.

[Run the hardware examples](../examples/README.md#x86) · [Boot media and flags](examples/README.md) · [Bochs compatibility](../docs/maintainers/bochs-parity.md)
