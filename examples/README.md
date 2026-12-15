# Runnable examples

Start from the workspace root. Each file below contains its own guest code, device logic where needed, and run command. [Walk through the first two programs](../docs/README.md).

## Arm (AArch64)

```sh
cargo run --locked -p rusty_box_aarch64 --features custom-board --example aarch64_borrowed_memory
```

| Example | What you will see |
| --- | --- |
| [aarch64_borrowed_memory](../rusty_box_aarch64/examples/aarch64_borrowed_memory.rs) | The CPU writes 42 into your RAM. |
| [aarch64_observe_device](../rusty_box_aarch64/examples/aarch64_observe_device.rs) | Two stores call a brightness handler. A load reads 80 back. |

## x86

```sh
cargo run --locked -p rusty_box --no-default-features --features std --example borrowed_memory
```

| Example | What you will see |
| --- | --- |
| [borrowed_memory](../rusty_box/examples/borrowed_memory.rs) | The CPU writes 42 into your RAM. |
| [observe_device](../rusty_box/examples/observe_device.rs) | Two stores call a brightness handler. A load reads 80 back. |
| [owned_memory](../rusty_box/examples/owned_memory.rs) | Step through a guest function and service port output. |
| [observe_execution](../rusty_box/examples/observe_execution.rs) | A hook reports three branches before the run returns. |
| [observe_dma](../rusty_box/examples/observe_dma.rs) | A device writes four bytes to guest RAM and signals an interrupt. |
| [hardware_topology](../rusty_box/examples/hardware_topology.rs) | Set two dials, stop on the second write and resume to read both. |
| [recover_topology](../rusty_box/examples/recover_topology.rs) | Resolve a conflict between two doorbells sharing an interrupt line. |

## Larger programs

- [Two Arm controllers](../docs/aarch64-composable-machines.md) include their own firmware. Run `cargo run --locked -p rusty_box_embedded_controller`.
- [Boot Arm virt](../rusty_box_aarch64/README.md#boot-uefi-or-linux) or [boot an x86 PC](../rusty_box/examples/boot.md) with your own guest images.
- [Linux observation on x86](execution_workflows/README.md#linux-observation) requires a kernel and test programs. [Linux i386 user mode](../rusty_box_linux_user/README.md) runs a limited set of static binaries without a kernel.
