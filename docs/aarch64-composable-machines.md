# Compose an AArch64 machine

The embedded controller is a separate crate that uses only public APIs. Its AArch64 firmware configures a temperature threshold, waits in `WFI`, then reads the alarm and acknowledges the IRQ. The handler reads the GPIO inputs, writes an output, and sends that value over a digital link. The second controller wakes for the incoming frame and writes the value to its own GPIO.

```sh
cargo run --locked --release -p rusty_box_embedded_controller
cargo test --locked --release -p rusty_box_embedded_controller
cargo test --locked --release -p rusty_box_aarch64 --features custom-board --doc
```

B’s GPIO handler prints `B wrote GPIO 95` before the pair returns and the host prints `Delivered 1 frame`. Start with the executable for assembly, host control and the connection. The controller and its digital protocol are purpose-built examples. The guest tests follow the documented register map and AArch64 instruction semantics. [Executable](../examples/embedded_controller/src/main.rs) · [Board and firmware](../examples/embedded_controller/src/lib.rs)

## Assemble a board

Enable the AArch64 crate's `custom-board` feature. It works without `std` and `alloc`. The controller crate enables it on its dependency. A standalone build of the built-in VirtMachine can leave the feature off.

1. Construct `Ram` and optional `Rom` from caller-owned slices. `AddressRange` checks each extent. `MappedDevice` pairs a model with a range and one naturally aligned scalar access width.
2. Join devices with `DevicePair::new` and put the tree into `AddressSpace::new`. Both validate before mounting. If validation fails, `MappingRefused` gives you a `reason` and the original `resources`. `MappedDevice::new` also returns the original model if its range and access width are incompatible.
3. Move the checked board and `Cpu` into `Aarch64Machine::new`. Call `step` with `RunBudget::Ticks` to advance virtual time even during `WFI`. `RunBudget::Instructions` bounds retirement, so a waiting processor with recurring deadlines may keep advancing time with that budget. The runtime settles IRQs, architectural outputs, PMU bounds, and device deadlines, then runs the existing static trace engine. A guest PSCI reset request returns control to the host, which can decide whether to call `reset`.

Use `MachineBoard` to supply another board policy. Its `PhysBus` handles data accesses, instruction fetch and translation descriptors. The runtime passes timer, PMU and DCC outputs to the board at synchronization boundaries. The board chooses which physical and virtual interrupt levels to return. The supplied `AddressSpace` uses a level-OR direct IRQ for its mapped devices. A board that needs an interrupt controller can implement its own routing with `MachineBoard`.

RAM and ROM may supply stable instruction fetches. MMIO fetches and page-table reads fault, and a descriptor compare-and-swap uses the exclusive bus loan for both operations. Guest stores use the CPU's usual cache-coherence path. `with_board_mut` clears cached code, translations and the exclusive reservation before the host edits the board. A custom bus that writes memory on behalf of a device marks that effect in `BoardInputs::memory_changed` and leaves `devices_touched()` set if a guest access triggered it. That causes invalidation before the next guest instruction. A subsequent machine run always settles any host-driven IRQ or deadline changes.

## Implement and control a device

Implement `IrqMmioModel` for scalar registers. `WindowOffset` is relative to the mount, so the model works at any aligned base. `ClockedDevice::advance` receives the machine clock and a single interrupt output. Consume any work due at that time and return the next strictly future deadline. A deadline still due after synchronization produces `InvalidDeadline`. The machine can advance to the earliest scheduled deadline while the processor waits. `reset` runs at the current virtual time and the map clears each mounted IRQ. The example resets its peripheral registers and keeps its RAM.

Name slots once where you define the tree. For a layout of `(sensor, (gpio, wire))`, the host can edit models like this.

```rust
use rusty_box_aarch64::board::address_space::{First, Mounted, Second};

type TemperatureSlot = First<Mounted>;
type GpioSlot = Second<First<Mounted>>;

let clock = controller.clock();
controller.with_devices_mut(|mut devices| {
    devices.get::<TemperatureSlot>().set(90, clock);
    devices.get::<GpioSlot>().set_input(5);
});
```

`with_devices_mut` lends only mounted models. It preserves warmed code, translations and the exclusive reservation. The next run settles the resulting IRQs and deadlines before executing a guest instruction. Use `with_board_mut` when the edit needs memory or other board state. `First` and `Second` describe positions in a static tree, so two instances of the same model can have distinct names. Names select a position within the machine you borrow. Placement stays fixed and there are no detachable handles. The [15-peripheral test](../examples/embedded_controller/tests/large_board.rs) assembles three reusable banks alongside the original controller, reads two GPIO instances from guest firmware, and publishes a typed event from its IRQ handler.

The map grants device models IRQ and time capabilities. Use `.with_events(sink)` for an infallible `Emit` sink, including `Subscriptions` or an app with an infallible delivery type. The register write commits before subscribers run. A subscriber can ask the runtime to stop at that boundary.

## Connect two machines

A protocol marker names its frame type. `Protocol`, `Transmit`, `Receive` and the generic `Port` projection live in `rusty_box_core::connection`. Any caller with exclusive loans to matching registers can use `Transmit::deliver_to` at a delivery boundary it controls. The AArch64 link module re-exports the endpoint types and specializes `Port` to the checked board loan.

For checked AArch64 boards, `Link::new` connects two device-tree ports. `Port::new` takes one mutable projection through `DevicesMut`. It runs once for the sender and, when a frame is pending, once for the receiver. The same selected endpoints are used for backpressure and moving the frame. Pumping the link uses only device loans and preserves each processor's cached state. The projection adapter is specific to the checked board loan, while the endpoints and transfer rule are shared.

```rust
let link = Link::new(
    Port::new(|devices| &mut devices.select::<WireSlot>().tx),
    Port::new(|devices| &mut devices.select::<WireSlot>().rx),
);
```

`ConnectedPair::run` advances the first machine, then the second, for one tick quantum at a time. Both must reach the same target time before any frame moves. First-to-second delivery precedes an optional return transfer. Each direction can move one pending frame, and a full receiver leaves it queued at the sender. Guests can consume incoming data on the next round. A terminal stop ends the round without transferring, and clock skew or incompatible rates produce an error. Choose a quantum for the delivery granularity, since this link does not model sub-quantum propagation.

### Control external inputs in virtual time

The custom runner and connection use virtual ticks for every deadline and delivery. To replay a run, start from the same machine and link state, keep the same clock rates and quantum, and apply the same host edits in the same order at the same ticks between runs. A board must consume work due at a tick once, even when it synchronizes more than once there. Devices, event sinks and observers that affect execution must use the supplied virtual time and explicit inputs. If an application uses a live source, it can record the sampled value and the virtual tick where it applies it.

Call `step` with a bounded tick budget or return a synchronous stop request at a committed device effect to regain control. The custom runner has no asynchronous stop flag, so host thread timing cannot select the guest instruction that ends a batch. The connection test applies identical inputs and compares one two-round call with two one-round calls.

`ConnectedPair` supports two checked EL1 AArch64 `AddressSpace` machines with an equal tick rate. Custom `MachineBoard` implementations can use the shared registers under their own board-specific delivery boundary. The board runner itself also accepts AArch64 CPUs with EL2. The checked map covers one RAM bank, one optional ROM bank, fixed scalar MMIO mounts and direct IRQ. Multiple programmable interrupt domains, hot-plug, a device DMA loan on the supplied map, fallible event sinks, and mixed-architecture scheduling are outside this slice. [Safety doctrine](safety-doctrine.md) · [LLVMKit Type-Safety Doctrine](https://github.com/r3bb1t/llvmkit/blob/21b7e165b4b99e87eaa23b78fc68d12ba14957f5/README.md#type-safety-doctrine)

[API guide](README.md) · [Performance and regression checks](performance.md#aarch64)
