# Rusty Box

Run **x86** or **64-bit Arm (AArch64)** code inside a Rust program. You can give the CPU a
slice of RAM, attach your own peripherals, or boot an operating system. Both software
interpreters support `no_std` and caller-owned storage.

**[Write your first program](docs/README.md)** · [Run the examples](examples/README.md) · [Open Workstation](docs/getting-started.md)

## Watch a guest control an LED

Run one command from this checkout with stable Rust. The guest instructions and the
LED are part of the example. No disk, firmware or cross-compiler is needed.

**x86**

```sh
cargo run --locked -p rusty_box --no-default-features --features std --example observe_device
```

**Arm**

```sh
cargo run --locked -p rusty_box_aarch64 --features custom-board --example aarch64_observe_device
```

Both print the same three lines.

```text
Write 1 set brightness to 25
Write 2 set brightness to 80
Guest read 80
```

The first two lines come from a Rust event handler **while the guest runs**.
The last comes from the CPU register that the guest loaded from the LED.
[Build the device and handler](docs/events.md) to see how those values travel.

## Choose a guide

| Your goal | x86 · `rusty_box` | Arm · `rusty_box_aarch64` |
| --- | --- | --- |
| Run a few instructions | [Start with EAX](docs/README.md#x86) | [Start with X0](docs/README.md#arm) |
| Use your own memory and devices | [CPU sessions and PC hardware](rusty_box/README.md) | [Custom boards and links](docs/aarch64-composable-machines.md) |
| Boot a guest from Rust | [PC](docs/automation.md) | [Arm virt](docs/aarch64-automation.md) |
| Run a guest in Workstation | [PC setup](docs/getting-started.md#start-an-x86-pc) | [Arm setup](docs/getting-started.md#start-an-arm-vm) |

Both crates expose [typed events](docs/events.md#register-handlers) from `rusty_box_core`.
They share device interfaces from `rusty_box_devices`. Start with one architecture
crate. It exposes everything the first two tutorials use.

## Development

A plain `cargo test` selects the x86 crate. Check both interpreters on the host with

```sh
cargo check --locked -p rusty_box -p rusty_box_aarch64 --no-default-features
cargo test --locked -p rusty_box --no-default-features --features std --test hardware_topology
cargo test --locked -p rusty_box_embedded_controller
```

[API reference](docs/README.md#local-api-reference) · [Contributing](CONTRIBUTING.md) · [Safety](docs/maintainers/safety-doctrine.md) · [Performance](docs/maintainers/performance.md) · [CI](xtask/README.md)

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
