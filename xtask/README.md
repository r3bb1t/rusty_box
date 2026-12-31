# xtask

Repository automation for Rusty Box. Run it through the Cargo alias in `.cargo/config.toml` (`xtask = "run --package xtask --"`):

```bash
cargo xtask ci                   # the local gate, run before every commit
cargo xtask ci --skip-boot       # the same, without the DLX boot gate
cargo xtask ci --skip-aarchmrs   # the same, without Arm's AARCHMRS (its conformance tests ignored)
cargo xtask ci --full            # also the full rusty_box test suite and a GUI release build
cargo xtask perf-baseline        # archive the release perfbench binaries for A/B runs
cargo xtask nested-kvm           # a nested KVM guest on the Arm board, in this terminal
cargo xtask android build        # Android APK, see "Android commands"
cargo xtask --help               # usage for every subcommand
```

`cargo xtask` with no arguments, `--help` or `-h` prints the usage for every subcommand and exits with status 1. `cargo xtask ci --help` prints the `ci` options.

## `cargo xtask ci [--full] [--skip-boot] [--skip-aarchmrs]`

This is the local gate suite, defined in `xtask/src/ci.rs`. It runs its steps in the order below and stops at the first failure, naming the failed step and its exit status. A clean run ends with `ci: N steps passed in <seconds>s`, followed by a note when `--skip-aarchmrs` left the AArch64 conformance tests out. `--skip-aarchmrs` changes no step count.

| Invocation | Steps |
| --- | --- |
| `cargo xtask ci` | 37 |
| `cargo xtask ci --skip-boot` | 36 |
| `cargo xtask ci --full` | 39 |
| `cargo xtask ci --full --skip-boot` | 38 |

### Prerequisites

- **Rust targets:** `rustup target add x86_64-unknown-none x86_64-unknown-uefi wasm32-unknown-unknown`.
- **The Bochs BIOS ROMs.** The repository does not include them; `/cpp_orig` is gitignored. Two steps embed them at compile time with `include_bytes!`: the UEFI example build and the GUI wasm check. They need them at exactly these paths:
  - `cpp_orig/bochs/bochs/bios/BIOS-bochs-latest`
  - `cpp_orig/bochs/bochs/bios/VGABIOS-lgpl/VGABIOS-lgpl-latest.bin`

  The boot gate also finds them there. The step "Download Bochs BIOS ROMs for wasm GUI" in `.github/workflows/ci.yml` shows one way to fetch them.
- **The DLX Linux disk image `dlxlinux/hd10meg.img`**, also gitignored. The UEFI example build embeds it, so you need it even with `--skip-boot`. The boot gate boots it.
- **Arm's AARCHMRS** (the A-profile Architecture Machine Readable Specification, release 2026-09, BSD 3-clause; not in the repository). Unpack it and set `RUSTY_BOX_AARCHMRS` to the directory holding its `Features.json`, `Instructions.json` and `Registers.json`. The gate hands every step the directory as an absolute path (a relative one is taken from where you run the gate; give an absolute one, or each switch between the gate and a plain `cargo test` rebuilds `rusty_box_aarch64`, whose build script reruns when the value changes), so the AArch64 test steps (10 and 11) build and run the conformance tests that read it (`rusty_box_aarch64/tests/unit/spec.rs` and `sysreg_spec.rs`). Without the variable the gate stops before its first step, unless `--skip-aarchmrs` is given: that withholds the variable from every step, so those tests are ignored. Withholding it is a change of value too: in a shell that sets the variable, each switch between `--skip-aarchmrs` and a plain `cargo` command or a full gate rebuilds `rusty_box_aarch64` and every crate that depends on it (`rusty_box_gui` among them). Unset the variable in that shell to skip without the rebuilds.

### Step 1: doctrine ratchets

This step is an in-process text scan, not a cargo command. It enforces the Safety Doctrine counts (`docs/maintainers/safety-doctrine.md`) over ten source trees: `rusty_box`, `rusty_box_decoder`, `rusty_box_core`, `rusty_box_devices`, `rusty_box_aarch64`, `rusty_box_whp_sys`, `rusty_box_whp`, `rusty_box_whp_engine`, `rusty_box_gui` and `rusty_box_symbols`. It checks four counts:

- **`unsafe` tokens per crate (R1)**, with comment lines stripped, against `UNSAFE_TOKEN_BASELINES`. A count above its baseline fails the step. A count below it passes, but prints a reminder to lower the baseline in the same commit.
- **`unsafe impl … Send` / `Sync` lines in `rusty_box/src` (R6).** Baseline zero.
- **Files with a blanket `dead_code` allow, per crate**, against `BLANKET_DEAD_CODE_BASELINES`. A file counts if it carries a crate-inner `#![allow(…)]` or `#![expect(…)]` that covers `dead_code`, whether it names the lint directly or through `unused` or `warnings`. A scanned crate with no entry in the table is held at zero. Above the baseline fails; below prints a reminder to tighten it. A targeted `#[allow(dead_code)]` on a single item is not counted.
- **`.unwrap()` / `.expect(` outside test code.** Baseline zero in every scanned crate. The scan skips `#[cfg(test)]` blocks, files named `tests.rs` or `*_tests.rs`, files whose `mod` declaration is `#[cfg(test)]`-gated (by their `#[path]` when they carry one), comment lines, and doc comments.

It is a line scan, not a parser. The baseline constants and the reason each one moved are in `xtask/src/ci.rs`.

The same step parses each root in `SHAPE_CHECKED` with `syn` and refuses tuple
types and values (a tuple used only as a `match` scrutinee aside), `dyn` trait
objects and `impl Trait` types. Its roots are folders or single files. It then builds `xtask/no_panic_canary`, whose
`#[no_panic]` function indexes past the end of a slice, and passes only if that
link fails: the proof that `#[no_panic]` still proves something on this
toolchain. Last, it sweeps `rusty_box_symbols` for `#[no_panic]` functions
its tests do not reach (`xtask/src/tier_p.rs`, through the call graph): the
proof is made when the crate's own release test binary links, so a function
its tests do not reach is proven by nothing, and a name in an integration
test does not count. A function is known by its module path, its `impl`
type and its name, so a tested function does not cover an untested namesake;
only a reference it cannot resolve, such as `receiver.method()`, counts every
function of that name.

### Steps 2 to 36: the build and test matrix

Every step is `--release` except the debug-assertions check, which exists to compile the `#[cfg(debug_assertions)]` code that release builds leave out. Every cargo command the gate runs, step 13's build included, inherits the environment `cargo xtask ci` runs in but for `RUSTY_BOX_AARCHMRS`, which the gate sets to the absolute directory or withholds (see the prerequisites).

| # | Step | Command |
| --- | --- | --- |
| 2 | xtask tests | `cargo test --release -p xtask` |
| 3 | core tests (no_std + no_alloc) | `cargo test --release -p rusty_box_core` |
| 4 | core tests (alloc) | `cargo test --release -p rusty_box_core --features alloc` |
| 5 | core tests (std) | `cargo test --release -p rusty_box_core --features std` |
| 6 | core bare-metal target check | `cargo check --release -p rusty_box_core --target x86_64-unknown-none` |
| 7 | devices tests (no_std + no_alloc) | `cargo test --release -p rusty_box_devices` |
| 8 | devices tests (std) | `cargo test --release -p rusty_box_devices --features std` |
| 9 | devices bare-metal target check | `cargo check --release -p rusty_box_devices --features alloc --target x86_64-unknown-none` |
| 10 | aarch64 tests (no_std + no_alloc) | `cargo test --release -p rusty_box_aarch64` |
| 11 | aarch64 tests (std, custom-board) | `cargo test --release -p rusty_box_aarch64 --features std,custom-board` |
| 12 | aarch64 bare-metal target check | `cargo check --release -p rusty_box_aarch64 --features alloc --target x86_64-unknown-none` |
| 13 | aarch64 hot-loop host instructions | `cargo build --release -p rusty_box_aarch64 --features std --example aarch64_perfbench`, then callgrind over its ten loop cells (`xtask/src/hot_loop.rs`) |
| 14 | WHP sys tests | `cargo test --release -p rusty_box_whp_sys` |
| 15 | WHP leaf tests | `cargo test --release -p rusty_box_whp` |
| 16 | WHP probe builds | `cargo check --release -p rusty_box_whp --examples` |
| 17 | WHP engine tests | `cargo test --release -p rusty_box_whp_engine --all-targets` |
| 18 | decoder tests | `cargo test --release -p rusty_box_decoder` |
| 19 | symbols tests | `cargo test --release -p rusty_box_symbols` |
| 20 | symbols clippy | `cargo clippy --release -p rusty_box_symbols --all-targets --features fakes --no-deps -- -D warnings` |
| 21 | gui clippy | `cargo clippy --release -p rusty_box_gui --lib --no-deps -- -A clippy::all` |
| 22 | lib tests (std and egui) | `cargo test --release -p rusty_box --features std,gui-egui --lib` |
| 23 | no_std + no_alloc check | `cargo check --release -p rusty_box --no-default-features` |
| 24 | no_std + alloc check | `cargo check --release -p rusty_box --no-default-features --features alloc` |
| 25 | bare-metal target check | `cargo check --release -p rusty_box --no-default-features --target x86_64-unknown-none` |
| 26 | UEFI example build | `cargo build --release -p rusty_box_uefi --target x86_64-unknown-uefi` |
| 27 | wasm target check (lib, alloc) | `cargo check --release -p rusty_box --no-default-features --features alloc --target wasm32-unknown-unknown` |
| 28 | public API examples | `cargo test --release -p rusty_box -p rusty_box_portable_printer --features rusty_box/std --test api_examples --test hardware_topology --test output` |
| 29 | doc examples | `cargo test --release -p rusty_box --features std,gui-egui --doc` |
| 30 | doctrine compile-fail fixtures | `cargo test --release -p rusty_box --features std --test compile_fail` |
| 31 | GUI wasm target check | `cargo check --release -p rusty_box_gui --target wasm32-unknown-unknown` |
| 32 | GUI host check, tests included | `cargo check --release -p rusty_box_gui --all-targets` |
| 33 | GUI guest-trace check, tests included | `cargo check --release -p rusty_box_gui --features guest-trace --all-targets` |
| 34 | GUI guest-trace tests | `cargo test --release -p rusty_box_gui --features guest-trace --lib guest_trace` |
| 35 | all-features check | `cargo check --release -p rusty_box --all-features` |
| 36 | debug-assertions check (all targets, all features) | `cargo check -p rusty_box --all-targets --all-features` |

Notes on specific steps:

- **xtask tests (step 2)** hold the gate's own scanners to their cases, the ratchet's test-code rules among them, and cover the Android APK packing. The `cargo xtask` alias runs a debug build, so this release build never replaces the binary running the gate.
- **AArch64 steps (10 to 12)** run the interpreter's unit tests (the Unicorn vector replay among them), its integration tests, and with `std` the Rust blocks of [`docs/aarch64-automation.md`](../docs/aarch64-automation.md), which `rusty_box_aarch64/src/lib.rs` includes behind `#[cfg(all(doctest, feature = "std"))]`. With `RUSTY_BOX_AARCHMRS` naming an unpacked copy of Arm's machine-readable specification (AARCHMRS), steps 10 and 11 also check the A64 decoder (`rusty_box_aarch64/tests/unit/spec.rs`) and the System register accesses and fieldsets (`sysreg_spec.rs`) against it; with `--skip-aarchmrs` those tests are ignored.
- **The hot-loop step (13)** counts, under callgrind, the host instructions `VirtMachine::run_until` executes on the five `aarch64_perfbench` loops, plain and hooked, and fails when one rises more than 0.5% over `xtask/aarch64_hot_loop_baseline.txt`. The counts belong to one compiler and host, which the baseline names: on another, or without valgrind, the step passes saying why it measured nothing. `cargo xtask hot-loop-baseline` counts this host and rewrites the baseline.
- **WHP steps (14 to 17)** need no hypervisor. The sys and wrapper tests cover layouts and arithmetic. Engine tests that need hardware skip themselves on a host without it. `--all-targets` on step 17 also compiles the engine's example harnesses.
- **Doc examples (step 29)** compile the crate's doc comments and the Rust blocks of [`docs/automation.md`](../docs/automation.md), which `rusty_box/src/lib.rs` includes behind `#[cfg(doctest)]`. An example in that guide that names a signature the crate does not have fails here.
- **Compile-fail fixtures (step 30)** are the doctrine's trybuild tests. Their goldens are rustc's rendered diagnostics, so they change when the quoted code or the toolchain changes. Once you have confirmed the rule still holds, regenerate them with `TRYBUILD=overwrite cargo test --release -p rusty_box --features std --test compile_fail`.
- **Guest-trace steps (33 and 34)** cover `rusty_box_gui/src/guest_trace.rs`, which only the `guest-trace` feature compiles. Step 34 passes only if its stdout shows `test guest_trace::tests::flight_dump_names_the_opcodes_it_recorded ... ok`, so a test filter that matches nothing fails it.

### `--full`: two more steps

These run after the matrix and before the boot gate:

| Step | Command |
| --- | --- |
| full test suite (integration included) | `cargo test --release -p rusty_box --features std,gui-egui` |
| GUI release build | `cargo build -p rusty_box_gui --release` |

### Last step: the DLX Linux headless boot gate

This step is skipped with `--skip-boot`. It runs:

```bash
RUSTY_BOX_HEADLESS=1 MAX_INSTRUCTIONS=450000000 \
  cargo run --release -p rusty_box --example dlxlinux --features std
```

It passes only if the run exits successfully and its stdout contains `*** LOGIN DETECTED ***`, the marker the example prints when the guest reaches the `dlx login:` prompt. On failure it prints the last 20 lines of output.

### What `ci` does not cover

- It compiles the `rusty_box_gui` tests but runs only the guest-trace tracer's. Run the rest with `cargo test --release -p rusty_box_gui`.
- No step runs the tests of `rusty_box_bximage`. It is compiled as a dependency of the GUI steps.
- No step builds `examples/rusty_box_web`, `tests/no_alloc_smoke` or the Android APK. The GUI steps compile the APK's library, the `rusty_box_gui_android` example, only for the host, where it is empty.

## `cargo xtask perf-baseline`

This command takes no options; anything written after it is ignored. For each of two benchmarks, in this order, it does three things:

1. Builds the example with `cargo build --release -p <package> --example <example> --features std`.
2. Copies the binary to `target/perf-baselines/<rev>/`, where `<rev>` is `git rev-parse --short=12 HEAD`. The directory is named after `HEAD`, so a build of an uncommitted tree is filed under the last commit's revision.
3. Prints the archived path.

The two benchmarks:

| Package | Example | Source | What it runs |
|---|---|---|---|
| `rusty_box` | `perfbench` | `rusty_box/examples/perfbench.rs` | A synthetic x86 guest workload; needs no ROMs or disk images. The `PERFBENCH_MODE`, `PERFBENCH_INSN`, `PERFBENCH_CPUS` and `PERFBENCH_QUANTUM` environment variables select what it runs (see the environment-variable table in [`rusty_box/examples/README.md`](../rusty_box/examples/README.md)). |
| `rusty_box_aarch64` | `aarch64_perfbench` | `rusty_box_aarch64/examples/perfbench.rs` | The AArch64 interpreter's embedded loops (ALU, an `ldp`/`stp` copy, an FNV-1a hash, an FP chain), plain and with hooks, and two boots, EDK2 to `Shell>` and Linux to `login:`, from the images its `PERFBENCH_*` environment variables name; the table at the top of the source lists them. |

The AArch64 example is named apart from `perfbench` because both would build to `target/release/examples/perfbench`.

Use them for interleaved A/B runs: alternate the baseline and candidate binaries for at least 10 pairs and compare the medians.

## `cargo xtask nested-kvm`

Boots a nested KVM guest on the Arm board, in your terminal, with nothing installed beyond cargo (`xtask/src/nested_kvm.rs`). Alpine Linux 3.23 runs on the board's processor with EL2, the Cortex-A57 (its KVM in nVHE mode) or with `--cpu armv9.2` the Armv9.2 model (its KVM in VHE mode); its KVM runs QEMU, and QEMU runs a second Alpine under KVM. Once the console script has logged in, installed QEMU and started the nested guest, what you type goes to the guest: Ctrl-A x quits the nested QEMU, back to the host Alpine's shell, and Ctrl-] quits the emulator. The command exits with the runner's status.

Each step is skipped when its result is already in the work directory:

1. Downloads Alpine's `alpine-virt-3.23.7-aarch64.iso` and checks its SHA-512 against the one Alpine publishes.
2. Reads `boot/vmlinuz-virt` and `boot/initramfs-virt` out of the ISO (an ISO 9660 reader of its own, Rock Ridge names), and takes the arm64 `Image` out of the EFI zboot kernel.
3. Downloads `qemu-system-aarch64` and its dependencies from Alpine's `main` and `community` repositories: each index's RSA signature is checked against the apk keys in the ISO's initramfs, and each package's control section against the checksum its signed index gives it.
4. Builds `disk.img`: the ISO, zero-padded to a whole MiB, then an uncompressed tar of the packages under `qemu/`. The host Alpine boots from the ISO part and unpacks the tar from that offset itself; the nested guest boots from the same disk.
5. Builds the runner, `cargo build --release -p rusty_box_aarch64 --features std --example linux_virt`.
6. Boots it. The runner puts the terminal in raw mode when stdin is one.

| Option | Default | |
|---|---|---|
| `--cpu MODEL` | `cortex-a57` | The board's processor: `cortex-a57`, Armv8.0, whose KVM runs in nVHE mode, or `armv9.2`, the Armv9.2 model with FEAT_VHE, whose KVM runs in VHE mode. |
| `--ips N` | 1000000000 | Emulated instructions a second. The board's own 50M makes the nested guest crawl: a nested tick costs tens of thousands of instructions of exits. |
| `--host-only` | | Stop at the host Alpine's shell with QEMU installed. |
| `--rebuild` | | Run every download and build again. |
| `--no-build` | | Use the runner already built. |
| `--dir PATH` | `target/nested-kvm` | Where the downloads and the disk are kept. |
| `--host-ram-mib N` | 1024 | The board's RAM. |
| `--nested-ram-mib N` | 256 | The nested guest's RAM. |

## Android commands

The `android` subcommand builds and deploys the Android APK: the `rusty_box_gui_android` example of `rusty_box_gui`, a NativeActivity library that runs the GUI shell on a phone (`rusty_box_gui/src/android.rs`).

```bash
cargo xtask android build
cargo xtask android run
cargo xtask android screenshot rustybox_android.png
```

### `cargo xtask android build`

This prepares the local Android toolchain and builds `target/android/apk/examples/RustyBoxAndroid.apk`, in this order:

1. **Android SDK**, skipped with `--skip-sdk`. Finds the SDK under `--sdk`, `ANDROID_HOME`, `ANDROID_SDK_ROOT` or `~/Android/Sdk`, in that order. Downloads the command-line tools if they are missing. Accepts the SDK licenses. Installs `platform-tools`, `platforms;android-34`, `build-tools;35.0.0` and `ndk;29.0.14206865` when missing.
2. **Rust tools.** Runs `rustup target add aarch64-linux-android`. Installs `cargo-apk` if `cargo apk --version` fails.
3. **Signing keystore.** If `CARGO_APK_ANDROID_KEYSTORE` and a non-empty `CARGO_APK_ANDROID_KEYSTORE_PASSWORD` are set, they are used. Otherwise it uses `~/.android/rusty_box_android_xtask_debug.keystore`, generating it with `keytool` (from `JAVA_HOME/bin` when present) if it does not exist. That local dev keystore uses the standard non-secret Android password `android`; do not use it for production signing.
4. **Build.** Runs `cargo apk build -p rusty_box_gui --example rusty_box_gui_android --profile android`, which builds the native library and an APK around it. The APK carries the Bochs ROMs only; the ISO a VM boots is chosen on the phone, under Hardware › CD/DVD.
5. **Pack.** cargo-apk can neither declare a service nor compile Java, so the APK the phone installs is packed again, in `target/android/apk/package/`, and written over cargo-apk's:
   - `aapt2 link` links `rusty_box_gui/android/AndroidManifest.xml`, with the version code and name read from cargo-apk's APK (`aapt2 dump badging`), so the version still follows the crate's;
   - `javac` (from `JAVA_HOME/bin` when present) compiles the Java under `rusty_box_gui/android/java` against `platforms;android-34`, and `d8` turns it into `classes.dex`;
   - the APK takes aapt2's manifest, `classes.dex` and cargo-apk's `lib/` entries as they are stored, and leaves cargo-apk's manifest and signature behind;
   - `zipalign -p 4` aligns it, and `apksigner` signs it with the step 3 keystore, its password passed in the environment, then verifies it. The same key as cargo-apk's means a new build installs over an earlier one and keeps the app's data.

### The APK's code generation

The `android` profile in the workspace `Cargo.toml` inherits `release` and adds fat LTO with one codegen unit. The xtask also passes `-Ctarget-cpu=cortex-x3 -Ctarget-feature=-sve`, which targets the Snapdragon 8 Gen 2. All of that chip's cores share the Cortex-X3's features. SVE stays off because it executes only where the kernel enables it. The result needs an ARMv9.0-A CPU of that generation. It goes through the environment because cargo-apk sets `CARGO_ENCODED_RUSTFLAGS` itself, and that overrides any `rustflags` in `.cargo/config.toml`. Your own `RUSTFLAGS` (or `CARGO_ENCODED_RUSTFLAGS`) come after these flags, so they win:

```bash
RUSTFLAGS=-Ctarget-cpu=generic cargo xtask android build
```

This builds an APK for any 64-bit ARM phone.

### `cargo xtask android run`

Runs the build flow above. It then uses `adb_client`, over the local ADB server on port 5037, to install the APK and launch it. If the install fails, it uninstalls the old package and retries. This avoids the long-running `cargo apk run` logcat stream.

To take a screenshot 10 seconds after launch:

```bash
cargo xtask android run --screenshot rustybox_android.png
```

### `cargo xtask android screenshot [PATH]`

Captures the connected device's screen through `adb_client`. If `PATH` is omitted, it writes `rustybox_android.png`. It installs any missing SDK packages first, unless you pass `--skip-sdk`.

### Options

- `--sdk PATH` sets the Android SDK root for this run.
- `--skip-sdk` skips SDK package installation and license acceptance. Use it when the SDK is already prepared.
- `--screenshot PATH` captures the screen 10 seconds after `run` launches the app; for `screenshot` it is the same as the positional `PATH`. `build` accepts it and takes no screenshot.

Options may come in any order after the action.

### Commit-safety rules

The xtask must not write secrets into the repository:

- The generated local dev keystore lives under the user's home directory and uses a non-secret test password.
- Custom production signing uses environment variables, not committed config.
- Device operations use `adb_client`. The Android SDK's `adb` binary is used only to start the ADB server.
