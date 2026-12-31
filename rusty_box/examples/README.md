# PC boot and benchmark reference

[x86 API](../README.md) · [Examples without guest images](../../examples/README.md#x86) · [Automate a PC](../../docs/automation.md)

This page covers x86 boot media, runner flags and benchmarks. For Arm,
use the [AArch64 boot guide](../../rusty_box_aarch64/README.md#boot-uefi-or-linux).

[Files](#required-files) · [Commands](#running) · [Environment variables](#environment-variables) · [Windows hypervisor](#windows-hypervisor-platform-harnesses) · [Linux GUI dependencies](#linux-gui-dependencies)

## Required files

None of these are in the repository (`/cpp_orig`, `/binaries`, `/dlxlinux` and
`/*.iso` are gitignored).

| File | Needed by | Where to get it |
|------|-----------|-----------------|
| `BIOS-bochs-latest` — system BIOS, 128 KB | every example that boots firmware | a [Bochs](https://bochs.sourceforge.io/) source checkout, `bios/BIOS-bochs-latest` |
| `VGABIOS-lgpl-latest.bin` — VGA BIOS, 32 KB | optional, except for `snapshot_resume` | a Bochs source checkout, `bios/VGABIOS-lgpl/VGABIOS-lgpl-latest.bin` |
| `hd10meg.img` — DLX Linux disk, 10.2 MiB | `dlxlinux`, `dlxlinux_egui`, `rusty_box_egui` (DLX) | [Bochs DLX Linux](https://bochs.sourceforge.io/diskimages.html) |
| `alpine-virt-*-x86_64.iso` | the Alpine examples, `rusty_box_egui` (Alpine) | [alpinelinux.org/downloads](https://alpinelinux.org/downloads/), the **Virtual** x86_64 image |

`perfbench` needs no guest files.

Where the examples look:

- **System BIOS:** every example that boots firmware reads
  `cpp_orig/bochs/bochs/bios/BIOS-bochs-latest`. `dlxlinux`, `dlxlinux_egui`,
  `rusty_box_egui` and `alpine` also accept `BIOS-bochs-latest` in the workspace
  root.
- **VGA BIOS:** a Bochs checkout is enough. `dlxlinux`, `dlxlinux_egui`,
  `rusty_box_egui` and `alpine`, and `alpine_direct` and `alpine_strace` in
  their BIOS boot, try `binaries/bios/VGABIOS-lgpl-latest.bin` first and then
  the Bochs tree's
  `cpp_orig/bochs/bochs/bios/VGABIOS-lgpl/VGABIOS-lgpl-latest.bin`; a copy in
  `binaries/bios/` therefore overrides the checkout's. The direct kernel boot
  of `alpine_direct` and `alpine_strace` loads no VGA BIOS. `snapshot_resume`
  reads only the Bochs path, and panics when the file is missing.
- **DLX disk:** `dlxlinux/hd10meg.img`.
- **Alpine image:** each example has its own rule; see `ALPINE_ISO` and
  `ALPINE_DISK` below.

## Examples

Cargo discovers the examples here. The features column lists the features required by each target. `rusty_box`'s default features are `std` and `gui-egui`,
so passing `--features` only restates what is already on.

| Example | Features | What it does |
|---------|----------|--------------|
| `dlxlinux` | `std` | Boots DLX Linux on the terminal display. With `RUSTY_BOX_HEADLESS` set it runs with no display, presses Enter at `LILO boot:`, types `root` at `login:` and prints `*** LOGIN DETECTED ***`. |
| `dlxlinux_egui` | `std,gui-egui` | Boots DLX Linux in an egui window, with the emulator on a background thread. |
| `rusty_box_egui` | `std,gui-egui` | Boots DLX Linux or Alpine in an egui window, chosen by `RUSTY_BOX_BOOT`. |
| `alpine` | `std` | Boots Alpine on the terminal display, from a raw disk image or an ISO. |
| `alpine_direct` | `std` | Boots Alpine from an ISO, either through BIOS and ISOLINUX (the default) or by loading the kernel and initramfs straight out of the ISO. |
| `alpine_strace` | `std,gui-egui` | Boots Alpine in an egui window and decodes every SYSCALL through the `pre_syscall` instrumentation hook, logging each one to `strace.log`. |
| `perfbench` | `std` | A CPU hot-loop microbenchmark in paging-on long mode, for profiling. `cargo xtask perf-baseline` builds it and archives the binary under `target/perf-baselines/<rev>/`. |
| `snapshot_resume` | `std` | Boots a guest from CD, saves a snapshot, restores it in a new process and keeps running. |
| `boot_probe` | `std` | Boots a CD image (or a hard-disk image, `--disk <image> --chs C,H,S`) headless and reports, against emulated time, every write that decides whether the screen shows anything (sequencer screen-off, attribute palette source, CRTC timing, DISPI) and each change of screen mode or content. With `--login user:password` it logs in on the serial console and runs each `--cmd` there, printing the answers; `--pci-vga` puts the VGA on the PCI bus. For a guest whose screen goes wrong. |

To watch instructions, implement `rusty_box::cpu::Instrumentation`. The
`alpine_strace` example installs a tracer with `MachineBuilder::tracer`.
For a first hook without guest files, run [observe_execution](../../examples/README.md#x86).

## Running

Run from the repository root. Choose one command after preparing the files above.
For Alpine, set `ALPINE_ISO` to your image's actual path.

```sh
export ALPINE_ISO="$PWD/alpine-virt-3.24.1-x86_64.iso"
```

### Headless

```sh
# DLX login, as in the boot check
RUSTY_BOX_HEADLESS=1 MAX_INSTRUCTIONS=450000000 \
  cargo run --locked --release -p rusty_box --no-default-features --features std --example dlxlinux

# Alpine through the BIOS
RUSTY_BOX_HEADLESS=1 MAX_INSTRUCTIONS=3500000000 \
  cargo run --locked --release -p rusty_box --no-default-features --features std --example alpine_direct

# Alpine through direct kernel boot
RUSTY_BOX_HEADLESS=1 RUSTY_BOX_BOOT=direct \
  cargo run --locked --release -p rusty_box --no-default-features --features std --example alpine_direct
```

### Desktop

```sh
cargo run --locked --release -p rusty_box --features std,gui-egui --example dlxlinux_egui
RUSTY_BOX_BOOT=dlx cargo run --locked --release -p rusty_box --features std,gui-egui --example rusty_box_egui
RUSTY_BOX_BOOT=alpine cargo run --locked --release -p rusty_box --features std,gui-egui --example rusty_box_egui
cargo run --locked --release -p rusty_box --features std,gui-egui --example alpine_strace
```

<details>
<summary>Benchmark, display diagnostics and snapshot commands</summary>

```sh
PERFBENCH_INSN=500000000 cargo run --locked --release -p rusty_box --no-default-features --features std --example perfbench
cargo run --locked --release -p rusty_box --no-default-features --features std --example boot_probe -- "$ALPINE_ISO" --pci-vga --seconds 240
RB_ISO="$ALPINE_ISO" cargo run --locked --release -p rusty_box --no-default-features --features std --example snapshot_resume
```

The snapshot example runs `boot-save` and `restore-run` in separate processes.
Append `-- boot-save` to run the first phase alone.

</details>

`rusty_box_egui` runs until its window closes. Without `RUSTY_BOX_BOOT` it boots
Alpine if it finds an Alpine ISO and DLX otherwise, so name the guest when both
are present.

### Environment variables

| Variable | Read by | Effect |
|----------|---------|--------|
| `MAX_INSTRUCTIONS` | `dlxlinux`, `dlxlinux_egui`, `rusty_box_egui`, `alpine`, `alpine_direct`, `alpine_strace` | Instruction budget. Defaults when unset: `dlxlinux` 450,000,000, the budget of the CI boot gate; `alpine` 1,000,000,000; `alpine_direct` 4,000,000,000; `dlxlinux_egui`, `rusty_box_egui` and `alpine_strace` unlimited, running until the window closes. `cargo run` always sets it: the repository's `.cargo/config.toml` supplies `20000000000` unless your environment already sets a value, so these defaults apply only to an example binary run outside cargo. |
| `RUSTY_BOX_HEADLESS` | `dlxlinux`, `alpine`, `alpine_direct` | Any value replaces the terminal display with no display. In `dlxlinux` it also turns on the scripted boot described above. In `alpine` it switches to a scripted loop of 100,000-instruction phases: it prints RIP after every phase and flags a RIP unchanged over four consecutive phases, presses Enter at the ISOLINUX prompt once 18M instructions have run, and from 100M on prints the VGA text every phase, adding `*** LOGIN DETECTED ***` when it shows `login:`. It types `root` the first time `login:` appears, and in each of the other phases from 100M on it presses Left Shift as a keep-alive. The egui examples ignore it. |
| `RUSTY_BOX_BOOT` | `rusty_box_egui` | `dlx`, `alpine` or `alpine-direct` (case-insensitive; any other value boots DLX). When unset: `alpine` if an Alpine ISO is found, otherwise `dlx`. |
| | `alpine_direct` | `direct` loads the kernel and initramfs from the ISO. Anything else, or unset, is BIOS boot. |
| | `alpine_strace` | `bios` is BIOS/ISOLINUX boot. The ISO's default console is serial, so the window's VGA console stays empty and output appears only in the serial panel. Anything else, or unset, is direct kernel boot with `console=tty0`. |
| `ALPINE_ISO` | `rusty_box_egui`, `alpine_direct`, `alpine_strace` | Path to the Alpine ISO. `alpine_direct` defaults to `alpine-virt-3.23.3-x86_64.iso` and `alpine_strace` to `alpine-virt-3.24.1-x86_64.iso`, both in the current directory. `rusty_box_egui` falls back to `ALPINE_DISK`, then to the first `.iso` whose name contains `alpine` (in any case) in the workspace root, its parent, or the current directory. `alpine` does not read it. |
| `ALPINE_DISK` | `alpine`, `rusty_box_egui` | `alpine`: a raw disk image or an ISO; a `.iso` extension attaches it as a CD-ROM. When unset, `alpine` tries `alpine/alpine.img`, `alpine/alpine-virt.img` and `alpine.img`, then the first `*alpine*.iso` in the workspace root. `rusty_box_egui` treats it as a second ISO path, checked after `ALPINE_ISO`. |
| `ALPINE_CHS` | `alpine` | Geometry `C,H,S` (e.g. `1024,16,63`) for a raw disk image. Detected from the image size when unset. |
| `ALPINE_RAM_MB` | `alpine`, `alpine_direct`, `alpine_strace`, `rusty_box_egui` (Alpine) | Guest RAM in MB (default 256). |
| `CMDLINE` | `alpine_direct`, `alpine_strace`, `rusty_box_egui` (`alpine-direct`) | The kernel command line for direct kernel boot, replacing the built-in one. |
| `RUSTY_BOX_NOSYNC` | `rusty_box_egui`, `alpine_strace` | `1` turns off the wall-clock slowdown (`sync_slowdown`), which is on by default. |
| `BIOS_OUTPUT_FILE` | `dlxlinux`, `alpine` | Write the port-0xE9 debug console's output to this file. The console is Bochs's `port_e9_hack`, off by default: `dlxlinux` turns it on only when this is set, so the CI boot gate runs the default machine; `alpine`, `alpine_direct` and the UEFI application always turn it on, because they print what the console says. |
| `BIOS_QUIET_MODE` | `dlxlinux` | Only prints a heading above the BIOS output section; changes nothing else. |
| `RUSTY_BOX_DEBUG` | `alpine` | Headless only, and non-release builds only (`cfg(debug_assertions)`): prints boot diagnostics in each phase between 2.8M and 3.1M instructions. |
| `STRACE_LOG` | `alpine_strace` | The syscall log file (default `strace.log`, in the current directory). |
| `PERFBENCH_MODE` | `perfbench` | Loop shape: `mixed` (default), `alu`, `branch`, `straight` or `string`. |
| `PERFBENCH_INSN` | `perfbench` | Instruction budget (default 500,000,000). |
| `PERFBENCH_CPUS` | `perfbench` | Logical CPUs (default 1). The loop runs on the BSP; the other CPUs wait for a SIPI. |
| `PERFBENCH_QUANTUM` | `perfbench` | SMP scheduling quantum (default 16, range 1–32). |
| `RB_ISO` | `snapshot_resume` | The ISO to boot. Required, with no default: when it is unset, or not valid Unicode, the harness exits with status 2 and an error naming it. |
| `RB_MEM_MIB` | `snapshot_resume` | Guest and host RAM in MiB (default 2048). |
| `RB_BOOT_INSNS` | `snapshot_resume` | Instructions before the snapshot (default 1,000,000,000). |
| `RB_RESUME_INSNS` | `snapshot_resume` | Instructions after the restore (default 200,000,000). |
| `RB_SNAPSHOT` | `snapshot_resume` | Snapshot file (default `target/snapshot_resume.rbx`). |
| `RUST_LOG` | see below | Log level. |

**Logging.** The workspace builds `tracing` with `release_max_level_info`, so
`debug!` and `trace!` are compiled out of every `--release` build. `RUST_LOG`
chooses among `error`, `warn` (the default) and `info`. `dlxlinux` parses it as
a `tracing_subscriber` filter, so targets work (`RUST_LOG=rusty_box::iodev=info`).
`dlxlinux_egui`, `rusty_box_egui`, `alpine` and `alpine_direct` accept only a
bare level. `alpine_strace` logs at `info` to its `STRACE_LOG` file. `perfbench` and `snapshot_resume`
install no logger.

## Windows Hypervisor Platform harnesses

Start with `compute_bench` or choose another name from the table.

```bash
cargo run --locked --release -p rusty_box_whp_engine --example compute_bench
```

They compile on any host. Their hypervisor arm needs Windows with the Windows
Hypervisor Platform feature enabled; without it, each prints `skipped`. The ones
that boot firmware read `cpp_orig/bochs/bochs/bios/BIOS-bochs-latest` and
`cpp_orig/bochs/bochs/bios/VGABIOS-lgpl/VGABIOS-lgpl-latest.bin`, relative to
the workspace root. `dlx_whp`, `alpine_bench` and `alpine_probe` read
`RUST_LOG` as filter directives. `compute_bench` and `step_bench` install no
logger.

| Example | What it does | Environment |
|---------|--------------|-------------|
| `dlx_whp` | Boots DLX Linux (`dlxlinux/hd10meg.img`) with the guest on the hypervisor and reports which screen milestones it reached: `BIOS`, `LILO`, `login:`. Exits 77, read as "skipped", when there is no hypervisor. | `DLX_WHP_PATIENCE_SECS`: host-time limit (default 360). `RUST_LOG=rusty_box_whp_engine=trace` shows the engine's memory-exit, park and local-APIC-mode lines, and adding `irq=debug` shows its ExtINT line, only in a debug build: `--release` compiles out `trace!` and `debug!`, which leaves the engine's `warn` and `error` lines. |
| `alpine_bench` | Boots the same Alpine ISO on the interpreter and on the hypervisor and reports the host time each took to reach each milestone. Runs the interpreter arm, then exits 77 if there is no hypervisor. | `ALPINE_ISO` (default `alpine-virt-3.24.1-x86_64.iso` in the workspace root); `ALPINE_PATIENCE_SECS` (default 300); `ALPINE_ENGINE=interpreter` or `whp` runs only that arm. |
| `alpine_probe` | Boots Alpine on one engine a slice at a time and prints `RESULT` lines: progress, the engine's exit census, the share of wall time spent inside the hypervisor run call, milestone times and fatal screen signatures. | `ALPINE_ISO` (required); `ALPINE_ENGINE=interpreter` selects the interpreter, and any other value, or none, the hypervisor; `ALPINE_PROBE_PATIENCE_SECS` (default 300). The hypervisor arm exits 77 when there is no hypervisor. |
| `compute_bench` | Times the same device-free counted loop on both engines. | None. Without a hypervisor it reports the interpreter only and exits 0. |
| `step_bench` | Times per-instruction observation: the interpreter running free, with a hook per instruction, and driven one instruction per call, then the hypervisor single-stepping. | None. Without a hypervisor it reports the interpreter only and exits 0. |

## Continuous integration

`cargo xtask ci` runs `dlxlinux` as its DLX boot gate, with
`RUSTY_BOX_HEADLESS=1` and `MAX_INSTRUCTIONS=450000000`. The gate passes only if
the output contains `*** LOGIN DETECTED ***`. `cargo xtask ci --skip-boot`
leaves it out.

## Linux GUI dependencies

On Ubuntu/Debian, install the display server libraries before building with
`gui-egui`. This is the list the GitHub CI installs:

```bash
sudo apt-get install -y --no-install-recommends pkg-config libgl1-mesa-dev libx11-dev libxi-dev libxcursor-dev libxrandr-dev libxinerama-dev libxkbcommon-dev libwayland-dev
```
