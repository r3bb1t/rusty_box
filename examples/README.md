# Run the examples

Run these commands from the repository root with stable Rust. The Arm and x86
examples below include their guest instructions. You can run them in any order.

For a step-by-step explanation start with [your first program](../docs/README.md) or
[handling device writes](../docs/events.md).

## One device on x86 and Arm

The [printer](portable_printer/src/main.rs) has two registers. Each guest copies
`Hello\n` from its RAM to the printer, then reads the count back. The same Rust
handler prints each line during execution. Both guests should report six bytes.

```sh
cargo run --locked -p rusty_box_portable_printer
```

## Arm

**Lend a page of RAM.** Both the guest's register and the host's byte array contain 42.

```sh
cargo run --locked -p rusty_box_aarch64 --features custom-board --example aarch64_borrowed_memory
```

**Observe an LED.** Two stores update the brightness to 25 and 80. The guest reads back 80.

```sh
cargo run --locked -p rusty_box_aarch64 --features custom-board --example aarch64_observe_device
```

**Connect two controllers.** A timed interrupt wakes the first guest. The second
guest writes 95 to its output after receiving one frame. [How the link works](../docs/aarch64-composable-machines.md)

```sh
cargo run --locked -p rusty_box_embedded_controller
```

## x86

**Lend a slice of RAM.** After `hlt`, read 42 from the original slice at `0x2000`.

```sh
cargo run --locked -p rusty_box --no-default-features --features std --example borrowed_memory
```

**Observe an LED.** Watch the same writes and final read as on Arm.

```sh
cargo run --locked -p rusty_box --no-default-features --features std --example observe_device
```

**Step through a function.** Change a register between calls and service a port write of 23.

```sh
cargo run --locked -p rusty_box --no-default-features --features std --example owned_memory
```

**Trace control flow.** A branch hook reports two repeats and one exit before the run returns.

```sh
cargo run --locked -p rusty_box --no-default-features --features std --example observe_execution
```

**Transfer data into RAM.** A peripheral writes four bytes using DMA. The app observes
the transfer, a local handler clears the interrupt and the guest reads `0x04030201`.

```sh
cargo run --locked -p rusty_box --no-default-features --features std --example observe_dma
```

**Map two dials.** Stop on the second store, resume and read the values 42 and 17.

```sh
cargo run --locked -p rusty_box --no-default-features --features std --example hardware_topology
```

**Recover from a wiring conflict.** The host moves the second doorbell from interrupt
line 5 to 10. Both doorbells still ring.

```sh
cargo run --locked -p rusty_box --no-default-features --features std --example recover_topology
```

## Find the source

Each `--example` name is the filename without `.rs` in [the x86 directory](../rusty_box/examples/)
or [the Arm directory](../rusty_box_aarch64/examples/). [The connected controllers](embedded_controller/)
form one Cargo package containing the board and its firmware.

## Other ways to run a guest

| Goal | Guide |
| --- | --- |
| Boot firmware or an operating system | [Arm virt](../rusty_box_aarch64/README.md#boot-uefi-or-linux) · [x86 PC](../rusty_box/examples/README.md) |
| Run a standalone Rust integration | [Custom x86 RAM](execution_workflows/README.md#lend-custom-ram-to-the-x86-interpreter) · [Linux observation](execution_workflows/README.md#linux-observation) |
| Use a different host | [WebAssembly](rusty_box_web/README.md) · [UEFI without an allocator](rusty_box_uefi/README.md) |
| Load a static Linux program | [i386 user mode](../rusty_box_linux_user/README.md) |
