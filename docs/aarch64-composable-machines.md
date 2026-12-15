# Build and connect Arm boards

Start with [a CPU and RAM](../rusty_box_aarch64/examples/aarch64_borrowed_memory.rs).
Add [one LED](../rusty_box_aarch64/examples/aarch64_observe_device.rs) to see a guest store reach a Rust method.
Both files use `rusty_box_aarch64` with `custom-board`. The board API works without `std` or `alloc`.

## Build one board

| Step | What your code supplies |
| --- | --- |
| Map memory | `Ram` borrows a mutable slice. Optional `Rom` borrows firmware bytes. |
| Add a peripheral | Implement `IrqMmioModel` for register access and `ClockedDevice` for reset and optional deadlines. [LED walkthrough](events.md) |
| Place the peripheral | `MappedDevice::new` takes an address range, an access width and the device. Offsets start at zero. Use `.with_events(app)` to observe committed writes. |
| Assemble | `AddressSpace::new` takes RAM, optional ROM and either `()`, one device or a `DevicePair`. Overlapping ranges fail before execution. A refused join returns the resources. |
| Run | `Aarch64Machine::new(cpu, board)` owns the pair. Call `step` with a `RunBudget` and inspect `run.stop`. |

Use `RunBudget::Instructions` to bound retired instructions. Use `RunBudget::Ticks` to bound
elapsed virtual time, including time spent waiting for interrupts in `WFI`.

## Connect two boards

```sh
cargo run --locked -p rusty_box_embedded_controller
```

```text
B wrote GPIO 95
Delivered 1 frame
```

[main.rs](../examples/embedded_controller/src/main.rs) owns both machines and their link.
[lib.rs](../examples/embedded_controller/src/lib.rs) contains this package's firmware, board and devices.

1. Both guests set an alarm threshold of 85 and wait for an interrupt.
2. The host sets A's temperature to 90 and its digital input to 5. Four virtual ticks later the sensor raises an interrupt.
3. A's guest adds the inputs and sends 95. At the end of the round the link transfers the value.
4. B's guest wakes, reads the frame and writes 95 to its output register. That write calls the handler in `main.rs`.

Change `set_inputs(pair.first_mut(), 90, 5)` to use `7` for the last argument. B should print `97`.

## Control devices between runs

`with_devices_mut` lends just the mounted models. The controller names positions in its fixed device tree
with `TemperatureSlot`, `GpioSlot` and `WireSlot`. The position selects a model in the machine you borrow.

```rust
let clock = machine.clock();
machine.with_devices_mut(|mut devices| {
    devices.get::<TemperatureSlot>().set(degrees, clock);
    devices.get::<GpioSlot>().set_input(input);
});
```

The next run synchronizes interrupts and deadlines before executing guest code.
`ClockedDevice::advance` handles due work once and returns the next future deadline or `None`.
A deadline still due after synchronization produces `InvalidDeadline`.
Reset clears mounted interrupt lines and calls each device's `reset` at the current virtual time. The controller keeps its RAM.

## Delivery order and replay

`Link::new` pairs a transmit port and a receive port of the same protocol.
`ConnectedPair::run` advances A, then B, to a common tick boundary. A terminal stop prevents transfer.
At the boundary it moves up to one frame from A to B, then one in the optional reverse direction.
A full receiver leaves the frame queued. The guest sees incoming data on the next round.

Replay requires identical initial state, tick rates, quantum and inputs applied in the same order at the same virtual ticks.
The pair rejects incompatible rates and clock skew. It supports two EL1 AArch64 `AddressSpace` machines.
There is no delivery within a quantum, hot-plug or mixed-architecture scheduler.

## When to write a custom bus

The supplied map has one RAM bank, optional ROM, fixed scalar device registers and a shared level-triggered interrupt.
It rejects instruction fetch and translation descriptors in MMIO. Descriptor swaps hold an exclusive bus loan.
Host memory edits through `with_board_mut` invalidate cached code, translations and exclusive reservations.

For other address maps or interrupt routing implement `MachineBoard` and `PhysBus`. The runtime supplies timer,
PMU and debug outputs. Report device memory writes through `BoardInputs::memory_changed` and keep
`devices_touched()` set for guest-triggered changes so the runtime invalidates caches before the next instruction.

[Guest tests](../examples/embedded_controller/tests/controller.rs) · [Mapping tests](../examples/embedded_controller/tests/mapping.rs) · [Larger board](../examples/embedded_controller/tests/large_board.rs) · [Performance](performance.md#aarch64)
