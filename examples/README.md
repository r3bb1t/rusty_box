# Rust examples

Start with [one event handler](../rusty_box/examples/typed_events.rs) or
[an x86 CPU with caller-owned RAM](../rusty_box/examples/cpu_only.rs).
Run these commands from the repository root. Both work without guest images.

```sh
cargo run --locked -p rusty_box --no-default-features --example typed_events
cargo run --locked -p rusty_box --no-default-features --features alloc --example cpu_only
```

## Learn one API

Each link opens the entry point. For the x86 examples below, replace
`register_window` in this command with the name in the first column.

```sh
cargo run --locked -p rusty_box --no-default-features --features std --example register_window
```

| Example | What to look for |
| --- | --- |
| [typed_events](../rusty_box/examples/typed_events.rs) | A handler stores the selected PID in application state. |
| [cpu_only](../rusty_box/examples/cpu_only.rs) | Three instructions write 42 into a borrowed slice. |
| [cpu_facade](../rusty_box/examples/cpu_facade.rs) | Step a guest function, edit a register and service port output. |
| [register_window](../rusty_box/examples/register_window.rs) | A guest changes one device register from 7 to 12. |
| [hardware_topology](../rusty_box/examples/hardware_topology.rs) | Two GPUs write adjacent pixels and the second requests a stop. |
| [recover_topology](../rusty_box/examples/recover_topology.rs) | Recover both mailboxes after an interrupt conflict. |
| [composed_hardware](../rusty_box/examples/composed_hardware.rs) | Deliver a DMA notification to an application and acknowledge an IRQ. |

## Build a board

[Run two connected AArch64 controllers](embedded_controller/src/main.rs).
The firmware and board live in [the controller library](embedded_controller/src/lib.rs).
The guest on each board writes 95 to its GPIO output.

```sh
cargo run --locked --release -p rusty_box_embedded_controller
```

To see how one device works on both architectures, compare
[x86 register_window](../rusty_box/examples/register_window.rs) with
[AArch64 register_device](../rusty_box_aarch64/examples/register_device.rs).
Both import the same [register bank](device_models/src/register_bank.rs).
The [GPU](device_models/src/gpu.rs) and [mailbox](device_models/src/mailbox.rs)
are in that same device library.

## Larger applications and setup

| Task | Start here |
| --- | --- |
| Supply separate code, data and stack allocations | [External RAM](execution_workflows/README.md#lend-custom-ram-to-the-x86-interpreter) |
| Extract process information while Linux runs | [Guest files and run command](../rusty_box/examples/README.md#extract-process-metadata-while-linux-runs) |
| Boot a PC or trace a guest | [x86 guest requirements](../rusty_box/examples/README.md#required-files) |
| Boot an AArch64 guest | [Virt machine setup](../docs/aarch64-automation.md) |
| Run a static Linux/i386 executable | [Build the two test programs](../rusty_box_linux_user/README.md) |
| Embed on another target | [Bare metal](no_alloc_smoke/src/main.rs) · [UEFI](rusty_box_uefi/src/main.rs) · [Browser](rusty_box_web/src/main.rs) |

## Where to add an example

Use `<crate>/examples/<name>.rs` for one file. If it needs private modules,
use `<crate>/examples/<name>/main.rs` with its helpers beside it. Cargo builds
each example as a separate crate. Declare required features in the owning
manifest. Keep assertions in tests.

Use a package under this directory for an application with its own dependencies
or build targets, or for a library shared by examples. The execution workflows
have an independent workspace and use `--manifest-path`.

[API guide](../docs/README.md) · [Benchmark instructions](../docs/performance.md)
