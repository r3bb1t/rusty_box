# Observe a running guest

[Run the example](../examples/README.md) · [Read the source](../rusty_box/examples/observe_device.rs)

A guest store changes a device register. The device returns a `RegisterChanged`
event. The emulator calls the handler before continuing to the next instruction.
Both writes and the final read happen inside one `emu_start` call.

```text
Write 1 = 7
Write 2 = 12
Guest read 12
```

1. Register a function with `App::fallible().route(log_write)`. Its first argument selects the event type. The PC window accepts fallible delivery.
2. Call `.with_state(0)`. Each invocation gets exclusive access to that counter.
3. Pass the app to `register_window` and install the window. Guest writes now drive delivery.

Handlers run synchronously in registration order. A handler takes time on the
emulator thread. Ordinary delivery needs no breakpoint or host resume.

## Choose a source

| Source | Connect the app |
| --- | --- |
| [CPU branches](../rusty_box/examples/observe_execution.rs) | Implement `Instrumentation`, enable `HookMask::BRANCH` and forward the event with `emit`. |
| [Device with an IRQ](../rusty_box/examples/observe_dma.rs) | Use `Subscriptions::forward` for the app and `on_with` for the subscriber that borrows the IRQ line. |
| [AArch64 GPIO](../examples/embedded_controller/src/main.rs) | Attach the app with `MappedDevice::with_events` when assembling the board. |

Use `App::new()` for infallible handlers. Use `.with_state(())` when no state is needed.
If you retain ownership, `state()` borrows the state between calls and `into_state()` recovers it.

## Extract data only when requested

The [serial example](../rusty_box/examples/linux_serial/main.rs) prints paths as
a Linux helper reports them. Only the second handler requests an `ExecHeader`.
[Its extractor](../rusty_box/examples/linux_serial/guest.rs) parses the reported
PID and entry once per report. Run with `--events-only` to skip parsing.

| Handler arguments | Requirement |
| --- | --- |
| `&Event` or `&Event, &mut State` | An ordinary function or closure |
| `&Event, &Value` | Implement `FromEvent<Event, State>` for `Value`. It can borrow either input. |
| `&Event, &Value, &mut State` | Implement `FromEvent<Event>` for `Value`. The extractor borrows the event and receives unit in place of state. |

Each handler can request one extractor. A reference into state cannot coexist
with an exclusive loan of that state. Use separate handlers. The
[Linux debugger example](../examples/execution_workflows/src/bin/linux_host_observe.rs)
shares one mapping walk across two handlers while the machine is paused.

## Stops and errors

A stop request lets later handlers finish. The publisher controls when execution
returns. The branch and serial hooks signal the next machine batch boundary.
The first error skips remaining handlers and overrides a pending stop.
Earlier effects remain committed. There is no replay.

[Event API](../rusty_box_core/src/events/app.rs) · [Linux setup and observation limits](../examples/execution_workflows/README.md#linux-observation)
