# Upstream comparisons

These files document differences observed while implementing rusty_box.
The Rust build uses the checked-in implementation and test data. It never
applies these patches or compiles these standalone programs.

| Project | Reports | Inputs | Proposed changes |
| --- | --- | --- | --- |
| Bochs · x86 | [Reference revision](bochs/reference.md) · [Issues](bochs/issues.md) | [Boot sectors](bochs/probes/) | [Patches](bochs/patches/) · [Submission notes](bochs/submissions/) |
| QEMU · AArch64 | [Issues and versions](qemu/issues.md) | [Bare-metal assembly and Linux C](qemu/probes/) | [Patches](qemu/patches/) |

Each probe's header lists its toolchain and expected output. Run its build
commands from the containing `probes/` directory. The reports use paths
relative to the repository root. Check the target revision in the report
before comparing a patch with an upstream checkout.

For the behavior rusty_box implements, see the [Bochs parity registry](../docs/maintainers/bochs-parity.md)
and [Arm implementation reference](../rusty_box_aarch64/REFERENCE.md#where-the-references-differ).
The [Arm replay vectors](../rusty_box_aarch64/tests/vectors/) are test inputs
you can run without installing QEMU. The [vector generators](../rusty_box_aarch64/tests/vectors/generators/)
contain the reference programs used to produce them.
