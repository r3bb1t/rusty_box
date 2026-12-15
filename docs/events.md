# Handle typed events

[API guide](README.md) · [Runnable example](../rusty_box/examples/typed_events.rs) · [Public API](../rusty_box_core/src/events/app.rs)

An event is a Rust value. A handler is a function. To store the last process ID
your application saw, define the event, register the function and supply state.

```rust
use rusty_box::events::App;

struct SelectProcess(u32);

fn select(&SelectProcess(pid): &SelectProcess, selected: &mut Option<u32>) {
    *selected = Some(pid);
}

fn main() {
    let mut app = App::new().route(select).with_state(None);
    let delivery = app.dispatch(&SelectProcess(12));
    println!("Delivery: {delivery:?}");
    println!("Selected process {:?}", app.state());
}
```

```sh
cargo run --locked -p rusty_box --no-default-features --example typed_events
```

The example prints `Delivery: Ok(None)` and `Selected process Some(12)`.
`None` in the first line means the handler made no request to stop execution.

- **Register** with `.route(handler)`. The first argument selects the event type. Chain more calls for the same or different types. Ordinary handlers require no trait implementation.
- **Supply state** with `.with_state(value)`. The resulting `ReadyApp` owns that value. Use `()` for stateless handlers. Inspect it with `state()` between deliveries or consume the app with `into_state()`.
- **Deliver** with `dispatch(&event)` when your code produces the event. If a device or hook accepts an [`Emit` sink](../rusty_box_core/src/events.rs), pass the ready app to it. The producer decides when an event exists.

## Extract a value on demand

In the [Linux example](../rusty_box/examples/typed_event_workflow.rs), one handler
prints a path straight from the event. Another needs the PID and entry address
encoded in its header. Only the second handler requests an extractor.

```rust,ignore
fn print_exec(report: &ExecReported) {
    println!("{}", report.path);
}

fn print_process(_: &ExecReported, process: &LoadedProcess, state: &mut ProcessCount) {
    state.observed += 1;
    println!("PID {} entered at {:#x}", process.pid, process.entry);
}

let app = App::<ProcessCount, ReportError>::fallible()
    .route(print_exec)
    .route(print_process)
    .with_state(ProcessCount::default());
```

Implement `FromEvent` on the **value the handler requests**. The report owns
a `OnceCell<Result<LoadedProcess, ReportError>>`. Each interested handler calls
the extractor, but only the first call parses the header. Each new report starts
with an empty cell. The application supplies this cache explicitly.

```rust,ignore
impl FromEvent<ExecReported> for LoadedProcess {
    type Error = ReportError;

    fn from_event<'a>(
        report: &'a ExecReported,
        _: &'a mut (),
    ) -> Result<&'a Self, ReportError> {
        report.process
            .get_or_init(|| Self::from_header(&report.header))
            .as_ref()
            .map_err(|error| *error)
    }
}
```

| Handler arguments | What to implement |
| --- | --- |
| `&Event` or `&Event, &mut State` | Just the handler |
| `&Event, &Value` | `FromEvent<Event, State>` for `Value`. It can borrow the event or state. |
| `&Event, &Value, &mut State` | `FromEvent<Event>` for `Value`. The extractor receives unit so the handler can borrow state exclusively. |

A value borrowed from state would alias a simultaneous mutable borrow of that
state. Use a second handler for the mutation. Each handler supports one extractor.
For related fields, return one view containing those fields.

### Where do the Linux events come from?

[Run the Linux workflow](../rusty_box/examples/README.md#extract-process-metadata-while-linux-runs)
twice, adding `--events-only` on the second run. Both runs print paths. Only
the first parses process metadata.

A helper inside the guest watches two programs it launches and sends reports
over the COM1 serial port. A host I/O hook publishes each complete report
while the CPU runs. Removing filters cannot reveal other processes here.
The [host-side sampler](../examples/execution_workflows/README.md#sample-linux-tasks-from-the-emulator-host)
instead reads guest memory at a known kernel boundary. It can miss processes
between samples.

## Delivery rules

Handlers run synchronously in registration order. Each gets a fresh borrow.
A handler can return `()`, `ExecutionRequest` or `Result<ExecutionRequest, E>`.
Use `App::fallible()` for an application with errors.

- A stop request lets later handlers finish. The publisher decides when to stop.
- The first error skips remaining handlers and takes precedence over a stop. Earlier changes remain committed. There is no automatic retry.
- A delivery with no matching handlers succeeds with `ExecutionRequest::None`.

Use [`Subscriptions`](../rusty_box_core/src/events.rs) for a single source with
short-lived payloads or a capability such as an IRQ line. Its `on_with` handler
borrows that capability from the publisher. Use `.forward(app)` to include
application handlers in the same delivery order. [Working device example](../rusty_box/examples/composed_hardware/main.rs)

`App` matches exact event types through `Any`. Event types must be `'static`,
but each value is borrowed only during delivery. Registration stores concrete
handlers without allocating. Delivery can check every registration. Keep
high-frequency instruction tracing on the CPU's instrumentation hooks.
