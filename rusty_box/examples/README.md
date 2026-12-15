# x86 examples

[Start with a running guest](../../examples/README.md) · [Typed events](../../docs/events.md)

| More examples | What to look for |
| --- | --- |
| [Several devices](hardware_topology.rs) | Join windows and stop after the second DMA write. |
| [Recover a failed join](recover_topology.rs) | Correct conflicting IRQ assignments without losing the devices. |
| [Shared register bank](../../examples/device_models/src/register_bank.rs) | Compare [x86](observe_device.rs) and [AArch64](../../rusty_box_aarch64/examples/register_device.rs). |
| [Linux serial reports](linux_serial/main.rs) | [Build the guest](../../examples/execution_workflows/README.md#linux-observation) and extract a PID on demand. |

[PC boot and benchmark reference](boot.md) · [Windows hypervisor examples](boot.md#windows-hypervisor-platform-harnesses)
