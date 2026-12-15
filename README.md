# Rusty Box

Rusty Box emulates **x86** and **Arm (AArch64)** in Rust. Run instructions against your own memory, add devices, or boot a complete machine. Both interpreters run in your application and support `no_std`.

[**Rust API guide**](docs/README.md) · [Runnable examples](examples/README.md) · [Desktop app](docs/getting-started.md) · [Contributing](CONTRIBUTING.md)

## Quick start

Pick either command from the repository root. Both guests add 3 to 39 and write **42** into a Rust byte array. The instructions are in the example file. You only need Rust and Cargo.

```sh
# x86
cargo run --locked -p rusty_box --no-default-features --features std --example borrowed_memory

# Arm
cargo run --locked -p rusty_box_aarch64 --features custom-board --example aarch64_borrowed_memory
```

| What to try | x86 · `rusty_box` | Arm · `rusty_box_aarch64` |
| --- | --- | --- |
| Read the program above | [32-bit x86](rusty_box/examples/borrowed_memory.rs) | [AArch64](rusty_box_aarch64/examples/aarch64_borrowed_memory.rs) |
| Handle guest writes while the CPU runs | [LED on a PC](rusty_box/examples/observe_device.rs) | [LED on a custom board](rusty_box_aarch64/examples/aarch64_observe_device.rs) |
| Add more hardware | [Map adjacent devices](rusty_box/examples/hardware_topology.rs) | [Connect two controllers](docs/aarch64-composable-machines.md) |
| Boot an operating system | [PC automation](docs/automation.md) | [Arm virt automation](docs/aarch64-automation.md) |

## Where the APIs live

- [`rusty_box`](rusty_box/src/lib.rs) has the x86 CPU, memory and PC. The interpreter is a Rust port of [Bochs](https://bochs.sourceforge.io/). The PC can also use [Windows Hypervisor Platform](docs/whp-guest-capabilities.md).
- [`rusty_box_aarch64`](rusty_box_aarch64/README.md) has the AArch64 CPU, a QEMU `virt` compatible board and the `custom-board` feature for building your own.
- [`rusty_box_core`](rusty_box_core/src/lib.rs) supplies virtual time, execution budgets and [typed events](docs/events.md). [`rusty_box_devices`](rusty_box_devices/src/composition.rs) defines device interfaces. Each architecture exposes the pieces you need for its examples.

## Run a full machine

| Machine | How to start |
| --- | --- |
| x86 Workstation | [Get the firmware](docs/getting-started.md#getting-the-firmware), then run `cargo run --release -p rusty_box_gui`. The [launcher guide](rusty_box_gui/README.md) covers desktop, Android and browser builds. |
| x86 PC without a window | [Boot DLX or Alpine Linux](rusty_box/examples/boot.md) or [configure a guest](docs/getting-started.md#running-guests). |
| AArch64 virt | [Boot UEFI or a Linux kernel](rusty_box_aarch64/README.md#boot-uefi-or-linux) with the serial console. |

## Development

A plain `cargo test` selects the x86 crate. To check both interpreters on the host, run the following from the workspace root.

```sh
cargo check --locked -p rusty_box -p rusty_box_aarch64 --no-default-features
cargo test --locked -p rusty_box --no-default-features --features std --test hardware_topology
cargo test --locked -p rusty_box_embedded_controller
```

Build the Rust API reference for both crates with one command.

```sh
cargo doc --locked --no-deps -p rusty_box -p rusty_box_aarch64 --no-default-features \
  --features rusty_box/std,rusty_box_aarch64/custom-board
```

Open `target/doc/rusty_box/index.html` or `target/doc/rusty_box_aarch64/index.html`.

See [build prerequisites](CONTRIBUTING.md), the [full CI gate](xtask/README.md), [safety rules](docs/safety-doctrine.md), [performance checks](docs/performance.md) and [Bochs compatibility notes](docs/bochs-parity-divergences.md).

## License

Each crate carries its own licence, set in its `Cargo.toml`.

Crates written here are licensed under either of, at your option:

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)

These are `rusty_box_core`, `rusty_box_gui`, `rusty_box_linux_user`, `rusty_box_symbols`, `rusty_box_symbols_fixtures`,
`rusty_box_whp`, `rusty_box_whp_sys`, `rusty_box_whp_engine`, `rusty_box_bximage`, `xtask` and the
examples.

Crates that hold code ported from LGPL sources are licensed under the
[GNU Lesser General Public License v2.1](LICENSE-LGPL) or, at your option, any later version
(LGPL-2.1-or-later):

- `rusty_box` and `rusty_box_decoder`: a port of the [Bochs](https://bochs.sourceforge.io/) x86
  emulator.
- `rusty_box_devices`: device models ported from Bochs.
- `rusty_box_aarch64`: its CFI flash device is ported from QEMU's `hw/block/pflash_cfi01.c`.

A program that enables any of these crates takes on the LGPL's terms for them.

Unless you state otherwise, any contribution you submit for inclusion in a crate is licensed as
that crate is, without any additional terms or conditions.

See [THIRD-PARTY-LICENSES](THIRD-PARTY-LICENSES) for bundled third-party code (Berkeley SoftFloat 3e,
Hauser FPU transcendentals, Arm's machine-readable pseudocode, EDK2).
