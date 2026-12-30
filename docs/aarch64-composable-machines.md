# Connect two Arm boards

[1. Run code](README.md) → [2. Handle device writes](events.md) → **3. Connect Arm boards**

Two AArch64 processors run the same firmware in separate machines. Change the
temperature on A and observe B's guest write to its digital output.

```sh
cargo run --locked -p rusty_box_embedded_controller
```

```text
B wrote GPIO 95
Delivered 1 frame
```

**Why 95?** A's guest adds a sensor reading of 90 to a digital input of 5.
It sends the sum over a one-way link. B's guest receives the value and writes
it to GPIO (general-purpose input/output). A Rust handler on B prints that write
during execution. The second line comes from the host after the run returns.

```text
Host sets 90 and 5
       ↓
 A   sensor → interrupt → guest adds 90 + 5 → transmitter
                                                    │
                             one 32-bit frame at the end of a round
                                                    ↓
 B   Rust handler ← GPIO write ← guest reads ← receiver
```

## What each board owns

Each machine owns a CPU and its devices. Each borrows a different writable RAM
slice. Both can borrow the same read-only firmware. The checked map uses these
guest physical addresses on each board.

| Start | Region | What the guest does |
| --- | --- | --- |
| `0x0000` | 4 KiB RAM | Reads and writes its private memory. |
| `0x1000` | 8 KiB ROM | Fetches the boot code and interrupt handler. |
| `0x4000` | Temperature | Reads degrees at offset 0, sets the threshold at 4 and clears the alarm at 8. |
| `0x5000` | GPIO | Reads input at 0 and writes output at 4. |
| `0x6000` | Digital link | Writes a frame at 0, reads it at 4 and checks for incoming data at 8. |

Each device accepts 32-bit words. Its `IrqMmioModel` methods see **byte offsets**.
A store to `0x5004` reaches the GPIO device at offset 4 and produces `OutputChanged`.

## Assemble the machines

The [controller package](../examples/embedded_controller/) contains a reusable board
definition and its firmware. The host chooses the inputs, the link and the handler.
One package supplies the entire demonstration.

<details>
<summary>Host program, including imports and error handling</summary>

This is the binary in the `rusty_box_embedded_controller` package. The functions
`controller`, `firmware`, `digital_link` and `set_inputs` come from that package's
own library. `ConnectedPair` and `App` are public framework APIs.

To run this host outside the workspace, create a sibling project named
`linked-boards` next to the repository with `cargo new --bin linked-boards`.
Put the Rust program below in `src/main.rs`. Replace the empty `[dependencies]`
section of `Cargo.toml` with the following block and run `cargo run` inside
`linked-boards`. The two boards are large values. Unoptimized debug builds
can exhaust the main thread's stack while moving them. The repository already
sets the controller package's optimization level.

```toml
[dependencies]
rusty_box_aarch64 = { path = "../rusty_box/rusty_box_aarch64", features = ["custom-board"] }
rusty_box_embedded_controller = { path = "../rusty_box/examples/embedded_controller" }

[profile.dev.package.linked-boards]
opt-level = 1

[profile.dev.package.rusty_box_embedded_controller]
opt-level = 1
```

```rust
use rusty_box_aarch64::events::App;
use rusty_box_aarch64::machine::link::{ConnectedPair, PairStop};
use rusty_box_aarch64::{ClockHz, VmDuration};
use rusty_box_embedded_controller::{
    OutputChanged, RAM_LEN, controller, controller_with_events, digital_link, firmware, set_inputs,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rom = firmware();
    let mut ram_a = [0; RAM_LEN];
    let mut ram_b = [0; RAM_LEN];
    let rate = ClockHz::new(1_000_000).ok_or("invalid tick rate")?;
    let controller_a = controller(&mut ram_a, &rom, rate)?;
    let events = App::new()
        .route(|&OutputChanged(value): &OutputChanged| println!("B wrote GPIO {value}"))
        .with_state(());
    let controller_b = controller_with_events(&mut ram_b, &rom, rate, events)?;
    let mut pair = ConnectedPair::new(controller_a, controller_b, digital_link())?;
    let quantum = VmDuration::from_ticks(32);
    if pair.run(1, quantum)?.stop != PairStop::Completed {
        return Err("a controller stopped during boot".into());
    }
    set_inputs(pair.first_mut(), 90, 5);
    let delivery = pair.run(2, quantum)?;
    if delivery.stop != PairStop::Completed || delivery.frames != 1 {
        return Err("expected one delivered frame".into());
    }
    println!("Delivered {} frame", delivery.frames);
    Ok(())
}
```

</details>

To build your own board, start with the [Arm LED program](events.md#arm-custom-board).
Replace the one mapped LED with a tree of mapped devices. For this controller the
tree is `(sensor, (gpio, wire))`. The placement step, once the three devices exist, is

```rust
let io = DevicePair::new(gpio, wire).map_err(|error| error.reason)?;
let devices = DevicePair::new(sensor, io).map_err(|error| error.reason)?;
let board = AddressSpace::new(ram, Some(rom), devices).map_err(|error| error.reason)?;
let machine = Aarch64Machine::new(cpu, board);
```

Both constructors check for overlaps. Keep the full error to recover the original
resources when you want to retry placement. The sample reports only the reason.

## Supply inputs between runs

The host borrows devices from one machine. Slots name positions in that board's
fixed tree. `First<Mounted>` selects the sensor. `Second<First<Mounted>>` selects
the GPIO device inside the second pair.

```rust
let clock = machine.clock();
machine.with_devices_mut(|mut devices| {
    devices.get::<TemperatureSlot>().set(90, clock);
    devices.get::<GpioSlot>().set_input(5);
});
```

The machine settles interrupts and deadlines before the next instruction. A
`ClockedDevice` consumes due work in `advance` and returns its next future deadline
or `None`. A deadline still due after synchronization produces `InvalidDeadline`.
Reset calls each device's `reset` and clears its interrupt line. This board keeps RAM.

## Wire the endpoints

The controller declares a protocol named `Digital` whose `Frame` is `u32`.
Each wire has a `Transmit<Digital>` output and a `Receive<Digital>` input.
The host's `digital_link()` selects the first board's output and the second board's input.

```rust
Link::new(
    Port::new(|devices| &mut devices.select::<WireSlot>().tx),
    Port::new(|devices| &mut devices.select::<WireSlot>().rx),
)
```

The compiler rejects two transmitters or two different protocol types even if
both protocols carry `u32`. The pair owns the link. Identical address maps alone
never transfer data.

## Delivery order and replay

A round is 32 virtual clock ticks in this program. The pair advances A, then B.
Only after both reach the same target tick can a frame move.

| Tick | Observable effect |
| --- | --- |
| 0–32 | Both guests set the alarm threshold to 85 and wait for an interrupt with `WFI`. |
| 32 | The host supplies 90 and 5 to A. The sensor schedules work four ticks later. |
| 36 | The alarm interrupts A. Its guest wakes, adds the values and queues 95. |
| 64 | The link transfers one frame after both machines finish the round. |
| 64–96 | B wakes for the incoming frame and writes 95 to GPIO. |

**Try it.** In the host program change the last argument of `set_inputs` from
`5` to `7`. Rebuild and run. B should print `97`. The transfer count stays at one.

A full receiver leaves the frame queued. A terminal stop ends the round before
transfer. An optional reverse link runs after the forward link. Replaying a run
requires identical starting state, clock rates, quantum and inputs at the same
ticks. Use tick budgets to include time spent waiting for interrupts.

## Add RAM or route a second interrupt

The [printer example](../examples/portable_printer/src/main.rs) keeps code and
input in separate arrays. Build the map once, then add all extra banks together
before handing the board to the CPU.

```rust
let input = Ram::new(PhysAddr::new(0x20000), &mut data)?;
let board = board.with_extra_ram([input]).map_err(|error| error.reason)?;
```

Each bank holds an exclusive loan. A collision with RAM, ROM or a device returns
the original board and banks in `error.resources`. A scalar access or host copy
must fit in one bank. `ram()` returns the primary bank. Use `read_ram` for any
bank and `write_ram` inside `with_board_mut` to invalidate cached instructions,
translations and exclusive reservations.

Devices drive IRQ by default. Call `device.with_interrupt(InterruptRoute::Fiq)`
before placement to drive FIQ instead. Each line stays asserted while any device
routed to it is active. These are two physical CPU inputs. For interrupt IDs,
priority and acknowledgement use a board with an interrupt controller.

## Limits

`ConnectedPair` supports two EL1 AArch64 `AddressSpace` machines. It rejects
incompatible rates, clock skew and a zero quantum. There is no hot-plug,
sub-round delivery or mixed-architecture scheduler.

The checked map accepts one optional ROM and fixed-width device registers.
MMIO rejects instruction fetch and translation descriptor access.
For another bus or interrupt policy implement
`PhysBus` and `MachineBoard`. Signal device memory writes in `BoardInputs::memory_changed`
and keep `devices_touched()` set for guest-triggered changes.

[Arm API](../rusty_box_aarch64/README.md) · [Performance](maintainers/performance.md#aarch64)
