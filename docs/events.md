# Handle device writes while the guest runs

[Complete x86 example](../rusty_box/examples/observe_device.rs) · [Complete AArch64 example](../rusty_box_aarch64/examples/aarch64_observe_device.rs)

A guest store calls `Led::write`. Its return value tells the emulator what to publish.
`Some(BrightnessSet(level))` sends one event. `None` sends nothing.
The handler finishes before the next guest instruction. Both examples run the whole sequence in one call.

## What do I implement?

**x86 PC.** Write two ordinary methods on `Led`. No trait is required for a simple register.

```rust
let app = App::fallible().route(show).with_state(0);
MmioWindow::registers(Led(0), Led::read, Led::write)
    .with_events(app)
    .install(&mut pc, BxPhyAddress::new(LED.into()))?;
```

`install` assigns the device one 4 KiB page starting at `LED`. The device sees offsets from that address.
Here only a one-byte access at offset zero controls brightness. `App::fallible` matches the PC's
`SubscriberError` type even when `show` cannot fail. Install the app before any local handlers.
The PC owns the installed device and app, so they must be `Send + 'static`.

**Arm custom board.** Implement `IrqMmioModel` for `read` and `write`, plus `ClockedDevice` for `reset`.
The LED ignores the interrupt output and uses the default timer behavior.

```rust
let app = App::new().route(show).with_state(0);
let address = AddressRange::new(PhysAddr::new(LED), 1)?;
let led = MappedDevice::new(address, AccessWidth::Byte, Led(0))?.with_events(app);
```

Pass `led` to `AddressSpace::new` alongside RAM. The board checks the byte width before calling the device.
This board accepts infallible event handlers.

## What does the handler own?

`.route(show)` uses the first argument of `show` to select the event type.
`.with_state(0)` moves the counter into the app. `.with_events(app)` moves that app into the device mapping.

```rust
fn show(&BrightnessSet(level): &BrightnessSet, writes: &mut u32) {
    *writes += 1;
    println!("Write {writes} set brightness to {level}");
}
```

Matching handlers run in registration order. Each gets a fresh borrow of the same state.
Use `.with_state(())` if no state is needed. A stop request lets later handlers finish.
The first error skips remaining handlers and overrides a pending stop. Earlier effects stay committed.
The event source decides when to return control to the host.

## When to add an extractor

If some handlers need expensive data, implement [`FromEvent`](../rusty_box_core/src/events/app.rs)
for the extra value. Only a matching handler that asks for it runs the extractor.

| Handler arguments | What the extractor can borrow |
| --- | --- |
| `&Event` or `&Event, &mut State` | No extractor runs |
| `&Event, &Value` | `FromEvent<Event, State>` can borrow the event or state |
| `&Event, &Value, &mut State` | `FromEvent<Event>` can borrow the event. The handler holds the exclusive state loan. |

One handler can request one extractor. To share work, cache the result on the event.
The [Linux serial example](../rusty_box/examples/linux_serial/main.rs) reads the path directly and
[parses the PID and entry](../rusty_box/examples/linux_serial/guest.rs) on demand.
[Run it with `--events-only`](../examples/execution_workflows/README.md#linux-observation) to skip parsing.

## Other sources

- [x86 branches](../rusty_box/examples/observe_execution.rs) use an `Instrumentation` hook to forward selected events with `emit`.
- [x86 DMA](../rusty_box/examples/observe_dma.rs) uses `MmioModel` for access to guest RAM and `on_with_irq` to acknowledge the interrupt after delivery.
- [Arm GPIO](../examples/embedded_controller/src/main.rs) reports what a second guest wrote after receiving a frame.
