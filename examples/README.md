# Runnable examples

Start with [observe_device](../rusty_box/examples/observe_device.rs). One x86 run
writes a register twice. The handler prints both changes before the guest reads back 12.
No firmware or guest files are needed.

```sh
cargo run --locked -p rusty_box --no-default-features --features std --example observe_device
```

Change the example name to try another task.

| Example | What happens |
| --- | --- |
| [observe_execution](../rusty_box/examples/observe_execution.rs) | A CPU hook reports each branch of a three-iteration loop. |
| [observe_dma](../rusty_box/examples/observe_dma.rs) | A GPU transfers pixels and a subscriber clears its IRQ. |
| [owned_memory](../rusty_box/examples/owned_memory.rs) | Step a guest function and service port output. |
| [borrowed_memory](../rusty_box/examples/borrowed_memory.rs) | Recover a guest result from your own RAM. |

## Connect two AArch64 boards

[Controller A sends a value to B](embedded_controller/src/main.rs).
B's GPIO handler prints `B wrote GPIO 95` during execution.

```sh
cargo run --locked -p rusty_box_embedded_controller
```

[Linux observation](execution_workflows/README.md#linux-observation) · [More hardware and boot examples](../rusty_box/examples/README.md) · [API guide](../docs/README.md)
