# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Rules

- Do NOT commit unless the user explicitly tells you to.
- Do NOT push unless the user explicitly tells you to.
- Prefer LSP tools (definition, references, hover, diagnostics) over grep for code navigation.
- Use `lsp references` before modifying any function, type, or exported symbol to find all consumers. When no LSP server is exposed to the session — check before assuming one is — the compiler is the stronger oracle for a removal or a signature change: make the change, build, and read the error list, which enumerates every consumer exactly. Grep is the fallback for the read-only survey that precedes it, and it misses line-wrapped and deref spellings (`&mut *self.x`), so never treat a grep count as complete.
- **Never skip an inaccuracy against the original Bochs.** Every divergence from `cpp_orig/bochs/` is a bug, *unless* the divergence is purely an improvement to idiomatic Rust (enum instead of magic-number int, bitflags instead of raw u32, RAII instead of manual lifecycle, etc.) that does not change observable behavior. The deliberate exceptions are registered in `docs/maintainers/bochs-parity.md`, each with the evidence that justifies it — read it before re-litigating one, and add an entry (never just a code comment) when a new one is agreed. If a Bochs feature is too large to fix in the current change, **call it out explicitly** in the end-of-work overview so the user can decide whether to defer it — never silently leave it as a stub or `// not implemented yet` comment.
- **On the Arm board, Arm's documents beat QEMU.** For `rusty_box_aarch64` the source of truth is Arm's own specifications — the Arm ARM (DDI 0487) and its machine-readable data (AARCHMRS), IHI 0048B (GICv2), DDI 0183F (PL011), DDI 0224 (PL031), DDI 0190 (PL061), DEN 0022 (PSCI), DEN 0028 (SMCCC), EBBR — not QEMU. Check the Arm document first; QEMU's `virt` decides only what Arm leaves open (the memory map, the device tree, which virtio devices the board has, IMPLEMENTATION DEFINED choices). A device Arm does not document but whose own specification is published ranks that specification as Arm's: virtio to OASIS virtio 1.2, the display's EDID to VESA E-EDID 1.4 (`cpp_orig/refs/VESA-EEDID-A2.pdf`). The board is guest-neutral: a limit or behaviour comes from a specification, never from one guest's driver; a guest's own limit (Linux keeping 64 bytes of a virtio input name) is documented, not enforced. Where QEMU and one of these documents disagree, follow the document and record the departure in `rusty_box_aarch64/REFERENCE.md` "Where the references differ" (and `upstream/qemu/issues.md` when it is a QEMU bug); being different from QEMU for accuracy is the goal, not a risk. Arm's documents on disk are in `cpp_orig/arm-docs/` (`isa/` A64 ISA XML with the shared pseudocode, `mrs*/` AARCHMRS, `ebbr/`, `gic/` IHI 0048B, `ddi0488/` the Cortex-A57 TRM, `bsa/` BSA DEN0094, SBSA DEN0029 and V-BSA DEN0150). For a missing one, search the web for its `documentation-service.arm.com/static/<id>` link, which serves the PDF to a script where developer.arm.com's pages do not; ask the user for any TRM or spec that cannot be fetched rather than falling back to QEMU. Firmware-interface specs bind too: EBBR requires `/chosen/stdout-path`, so a board mode that removed it was dropped.
- **The Arm board never tells a guest it is QEMU.** Following QEMU's `virt` for behaviour does not mean copying its names: a device tree `/model` or `compatible`, a virtio vendor, an input device's name, vendor, product or version, an EDID maker, model or date, an interrupt controller's implementer or product (the GICv2m `MSI_IIDR`), a firmware-interface signature — anything a guest can read that says who made the machine — comes from `BoardIdentity` (`rusty_box_aarch64/src/identity.rs`, default `BoardIdentity::RUSTY_BOX`, a host's through `MachineBuilder::identity`), never a QEMU string. A QEMU device whose only guest-visible effect would be its name is left out, not renamed (so the board has no `fw_cfg`, which would have no file to give). A new guest-visible name goes into `BoardIdentity` with a test of what a guest reads: in `rusty_box_aarch64/tests/identity.rs` where a guest program can read it, in the device's unit tests where reading it takes a driver (the EDID's). Values count as much as names: nothing a guest can read (a register, the device tree, a configuration space, a rate, a limit, a table) takes QEMU's value where Arm's, virtio's or VESA's documents leave the choice open — it takes the specification's, or one of the board's own. Every such value not yet replaced, and every one stock firmware is built around (which stays only while it must), is listed in `rusty_box_aarch64/REFERENCE.md` "QEMU fingerprints left" until it is gone; a change that adds a guest-readable value adds none of QEMU's.
- **Thread safety trumps Bochs literalness.** If a Bochs construct is non-thread-safe (sequenced read+write that says "should be atomic RMW", shared state accessed without a lock, etc.), fix it with Rust atomics / Mutex / lock-free primitives — even when Bochs itself doesn't. Single-threaded-per-CPU Bochs assumptions silently transfer correctness obligations to the caller; don't inherit them. Scope: cross-thread / shared state only; CPU-local state doesn't need atomics.
- Bochs-source comments must cite the file + symbol (e.g. `// Bochs cet.cc INCSSPD`), never the specific line number — the upstream snapshot rebases.
- **Comments describe the code as it stands, never how it got there.** State the invariant a construct maintains and cite the Bochs symbol it mirrors. Do NOT narrate history: no "this used to…", "previously…", "now lives here", "the old code…", no description of the bug a line fixes, and no before/after comparison. A reader needs the rule that holds today, not a changelog — that belongs in the commit message. The same goes for naming: nothing is `*_fixed`, `*_new`, or `*_v2`.
- **No partial work.** Every change must be a fully working implementation of the feature AND every related piece of code it touches. No `TODO`, `FIXME`, "deferred", "stub", "skeleton", or "follow-up" implementations — if a function is added it does the real work, including any helpers it requires; if a helper does not yet exist (because the existing code couldn't be called by the new caller), refactor the existing code so the helper exists, then call it. If the work is too large to finish in one change, STOP and ask the user — do not ship a half-implementation.
- **Never `let _ = call_returning_result()`.** Discarding a `Result` hides failures. Either propagate with `?`, or handle every variant explicitly with `match`. The same rule applies to discarding a meaningful return value of any kind: if the function returns useful information (a count, an index, a Bochs-style "0 = ok / N = failed at item N" code), the caller MUST react to it, not throw it away.
- **The Safety Doctrine R0–R9 governs every API and safety seam** — full prose in `docs/maintainers/safety-doctrine.md`. Cite rule ids in commit messages and reviews whenever a change turns on one. Short list: R0 named returns/generics (no tuples, no `impl Trait`, no meaningless bools in public APIs) · R1 unsafe only ratchets down, every block names its invariant owner · R2 states are types, not flags · R3 machine parts have no loose currency (`ExecCtx` assembled only by a machine's own `&mut self`) · R4 units are types (offset ≠ address ≠ port) · R5 one choke point per hazard, exhaustive matches on closed sets · R6 `Send` derives, never promised · R7 parity provenance (this file's Bochs rules, the Arm-documents-first rule for the Arm board, plus declared provenance for devices Bochs lacks) · R8 erasure opt-in and named (no `dyn` in signatures; the exemption registry is in the doctrine doc) · R9 tests assert guest-visible properties.
- **Verification cadence:** `cargo check --release -p rusty_box --features std --lib` after each edit batch, **plus `--no-default-features`** whenever the change touches cfg-gated code or `emulator/`/`memory/` (the no_std build is a different compile, not a subset — it has caught breaks the std build cannot see). Full `cargo xtask ci` before every commit, and commit only the tree the gates saw.
- **Edit with the Edit/Write tools, not shell heredocs or Python.** Edit's exact-match requirement is the safety check; a script has none. Scripted edits have silently damaged this tree twice: a block delete by line range swallowed the `#[cfg]` belonging to the *next* item, and a regex over `self.cpu.` missed the `&mut *self.cpu` and line-wrapped spellings it was meant to catch. A throwaway script is justified only for a genuinely repetitive mechanical rewrite across many files — say so, show it, and re-read a sample of what it produced. A PreToolUse hook enforces this: the xtask's `check-shell-command`, wired in the local, gitignored `.claude/settings.json` as `cargo run --release --quiet --package xtask -- check-shell-command` (release, as every build here), refuses Bash and PowerShell commands that write files.
- **"It compiles clean" says nothing about whether code is REACHED.** Four things here are invisible to the compiler, and each has hidden a real defect: (1) a source file with no `mod` declaration is never compiled at all — two such files existed, both holding `unimplemented!()`; when sweeping for them note that `#[path = "…"] mod x;` counts as a declaration; (2) a file-level `#![allow(dead_code)]` — `cpu/vmx.rs` has one — hides every unused item in that file; (3) a feature can be fully implemented yet unreachable because its capability bit is masked off, so no guest can request it; (4) a trybuild golden outside `cargo xtask ci` rots silently. Establish that a guest (or a caller) can actually reach code before calling it either a live bug or dead code.
- **Measure a blast radius before quoting one.** Claiming "this touches N files" from a guess about how a type propagates is how a sound change gets talked out of. Count it — `grep -c` on the impl headers, or a trial edit — and say what you counted. A defaulted type parameter in particular does NOT propagate through `&mut T` positions; it silently binds the default instead.
- **"Zero callers" is a claim, so measure it like one.** Never conclude something is dead from a grep you piped through `head`, or from one alternation whose noisiest term buries the rest — three "unused" accessors deleted that way turned out to have eight callers in tests, and the compiler found them, not the grep. Search one symbol at a time, with no truncation, across `src` AND `tests`. The compiler is the oracle: delete, build, read the errors. And when the answer is "genuinely unused", it is still not automatically deletable — ported-ahead Bochs parity (`geforce.rs`, `tlb.h`'s `memtype`/`isReadOK`) is kept with a TARGETED `#[allow(dead_code)]` naming its upstream symbol, never a file-level one.
- **`replace_all` replaces all of them.** Check every site first, or edit them individually. One blind `replace_all` deleted the used bindings along with the two unused ones and had to be reverted wholesale — the same class of damage as a scripted edit, from a tool that is otherwise exact.
- **A capability constant and the MSR/CPUID leaf advertising it change together.** Widening an allowed-1 mask without updating the MSR that reports it leaves the feature unreachable; the reverse advertises something VMENTRY will reject. The same holds for any spec-defined encoding table: before writing a test over one you did not author, check the table against Bochs or the SDM — a test written on top of a wrong table cements the bug instead of catching it (the VMX capability MSR block was shifted by one encoding, and the first test written over it asserted the shift was correct).
- **Check the emulated clock rate before blaming a device or the emulator for a slow guest.** Time is counted in retired instructions (`ips`), and the Arm board defaults to Bochs's 50M a second, a 50 MHz processor. Any cost fixed in instructions per event scales against that: a nested KVM guest's 1 kHz tick costs about 48,500 instructions of exits, so under the default it takes 97% of every emulated millisecond, and the guest crawled with soft lockups. The first profile blamed QEMU's user-space GIC (most exits) and was wrong as the cause; `--ips 1000000000` took the nested boot from 38 min to under 4 (2026-11-02). Profile through the instrumentation API (exception hook, `pstate`, `sysreg_read`), keep runs short, and stop a run whose profile diverges from the last one rather than letting it finish.
- **A background wait must have a sentinel that can actually occur.** Waiting on a string the producer never writes hangs forever — one such loop span for 2h41m against a workflow journal that emits `"type":"result"`, never `"type":"finished"`. Prefer waiting on the task-completion notification; if polling, first confirm the sentinel appears in real output.

## Project Overview

Rusty Box is a Rust port of the Bochs x86 emulator -- a complete CPU/system emulator targeting 32/64-bit x86 architecture. The original C++ Bochs source is in `cpp_orig/bochs/` for reference.

**Status:** DLX Linux boots to an interactive bash shell; the `cargo xtask ci` boot gate reaches its login prompt on every run. Alpine Linux 3.24.1 boots to a working root shell on the interpreter and on the WHP engine, which reaches `login:` 2.40× sooner (27.1 s vs 65.0 s, i5-12450H, 2026-09-12); DLX does not reach `login:` on WHP today. Ubuntu Server 26.04 live-server boots to its installer. Windows XP installs and runs on the interpreter (a full install took about five hours on a phone); Windows 10 22H2's Setup runs but has not finished (on a phone it stayed at "Please wait" after 15 hours); Windows 7 SP1 reaches Setup. `rusty_box_gui` is the front end: a VMware-style VM-library shell on desktop, Android and in the browser, running several VMs at once; on a phone a foreground service keeps VMs running with the screen off. A desktop VM may instead be an Arm `virt` board (`[vm] machine = "arm-virt"`, `rusty_box_aarch64`): Alpine 3.23 boots in the shell to a login on a virtio-gpu framebuffer console at the configured size (1024×768 verified through egui_mcp, 2026-10-25), typed into through the virtio keyboard, with a virtio tablet as the pointer; with a `[virt] disk`, EDK2 boots it from the disk too (the kernel from its EFI System Partition, the root filesystem from its ext4 partition, in the shell, 2026-10-27). Its processor is a Cortex-A57 or, with `[virt] cpu = "armv9.2"`, an Armv9.2 processor with SME2, on which EDK2 reaches its shell and Alpine 3.23 its root shell with Linux 6.18 finding every feature (2026-10-27). With EL2 on the Cortex-A57 (`linux_virt --virtualization`), Alpine's KVM comes up in nVHE mode and runs QEMU 10.1.5 with KVM, whose nested Alpine boots to its shell (2026-11-02). The UEFI example completes BIOS POST and reaches the boot sector.

## Build Commands

```bash
cargo xtask ci                                # THE gate suite (every step in xtask/src/ci.rs + doctrine ratchets); run before every commit.
                                              # Needs RUSTY_BOX_AARCHMRS = the unpacked Arm AARCHMRS (aarch64 conformance tests), or --skip-aarchmrs
cargo +nightly fmt --all                      # Format: rustfmt.toml's import and doc options need nightly rustfmt
                                              # (rustup component add rustfmt --toolchain nightly); stable `cargo fmt`
                                              # ignores them and leaves a diff the ci format step rejects
cargo build --release --all-features          # Full build
cargo test --release -p rusty_box --lib --features std   # lib tests (fast loop)
cargo run --release --example dlxlinux --features std            # DLX headless
cargo run --release -p rusty_box_gui           # the GUI front end (VM library shell)
cargo run --release --example rusty_box_egui --features "std,gui-egui"  # egui developer harness
cd examples/rusty_box_web && trunk serve      # WASM dev server
cargo check --no-default-features -p rusty_box  # no_std + no_alloc build
cargo build --release -p rusty_box_uefi --target x86_64-unknown-uefi  # UEFI app
cargo test --release -p rusty_box --test compile_fail --features std  # doctrine fixture registry (a ci step; TRYBUILD=overwrite regenerates goldens)
```

## Observing the egui GUI (agents: use this, not desktop screenshots)

To see what the egui GUI is rendering (the VMware-style shell **and** the guest's
VGA console) and to drive it, use egui 0.36's built-in **inspection protocol** via
the `egui_mcp` server — do NOT rely on OS-level desktop screenshots (they capture
the wrong window, need the window foregrounded, and can't synthesize input into egui
reliably). The inspection path attaches straight to the running app, reads its
accessibility tree, and synthesizes real input events.

One-time setup:
```bash
# rusty_box_gui already builds eframe with the `inspection` feature.
cargo install --git https://github.com/rerun-io/kittest_inspector egui_mcp  # installs egui-mcp
claude mcp add egui egui-mcp   # register the stdio MCP server (needs a session reload to expose mcp__egui__* tools)
```

Launch the GUI with inspection enabled. `EGUI_INSPECTION=1` listens on the default
`127.0.0.1:5719`, which another egui app on this machine may already hold — a bare
`attach` then lands on *that* app. Name a port instead and check the window label
before driving anything:
```bash
EGUI_INSPECTION=127.0.0.1:5731 cargo run --release -p rusty_box_gui -- --no-config --display egui \
  --bios cpp_orig/bochs/bochs/bios/BIOS-bochs-latest \
  --vga-bios cpp_orig/bochs/bochs/bios/VGABIOS-lgpl/VGABIOS-lgpl-latest.bin \
  --cdrom <image.iso> --boot cdrom --memory-mib 256 --host-memory-mib 256 --ips 300000000
```

Then work in an **observe → act → verify** loop with the `egui` MCP tools: `attach`
first, then `screenshot` (renders the exact egui frame, VGA texture included) and
`query_tree` (find widget `id`/`role`/text) to orient; `click`/`type_text`/`press_key`
to drive (e.g. click the "Power On VM" button to boot); `wait_for` to poll async UI.
Prefer text/`id` locators over raw `pos`. The GUI starts **Stopped** on the launcher —
it must be powered on (click "Power On VM") before the guest console appears under the
Console tab; the status bar shows `Running · <n> IPS` once booting.

On a headless X server (Xvfb) with no window manager the window never gets OS focus,
and egui gives no widget keyboard focus without it (`Response::has_focus` requires
`InputState::focused`): the serial terminal's "click to type" never takes the keyboard.
Run a plain `Xvfb :99` (not `xvfb-run`, whose X authorisation shuts `xdotool` out), start
the GUI with `DISPLAY=:99`, and focus its window with
`DISPLAY=:99 xdotool windowfocus --sync $(DISPLAY=:99 xdotool search --name "Rusty Box")`
before clicking (2026-11-14). For a guest's own screen and serial console with no GUI at
all, the `boot_probe` example (`rusty_box/examples/README.md`) is faster and needs
neither: it logs display writes and screen changes, logs in over serial, and saves a
`--screenshot`.

If the `mcp__egui__*` tools aren't loaded in the current session, drive `egui-mcp`
directly over stdio (newline-delimited JSON-RPC: `initialize` → `notifications/initialized`
→ `tools/call attach` → `tools/call screenshot {"save_path": "..."}`) and read the saved PNG.

## Architecture

```
Emulator<T: Instrumentation = (), E = SoftwareEngine>   (no lifetime params; E is the execution engine: SoftwareEngine interprets, rusty_box_whp_engine::WhpEngine runs on WHP; CPU model is runtime data: CpuModel enum)
+-- BxCpuC<T>         CPU core state (registers, TLBs as OFFSETS into the allocation, icache)
+-- BxMemC            Memory subsystem (block-based, supports >4GB; owns its RAM as Box<[GuestPage]>)
+-- BxDevicesC        I/O port handler manager (65536 ports, fixed arrays)
+-- DeviceManager     Hardware devices (PIC, IOAPIC, PIT, HPET, CMOS, DMA, VGA, Keyboard, IDE, Serial, PCI, ACPI, fw_cfg)
+-- BxPcSystemC       Timers and A20 line control
+-- GUI               Display (NoGui, TermGui, or EguiGui) [alloc only]
```

**Execution runs on `ExecCtx` (`cpu/exec_ctx.rs`), not on a bare CPU.** The dispatcher and CPU
loop are `impl ExecCtx` methods; an `ExecCtx` holds disjoint `&mut` borrows of cpu/memory/
devices/pc_system plus the shared pin slice, built per scheduler slice by
`Emulator::exec_ctx(index)` (both alloc and no-alloc). It `Deref`s to `BxCpuC`, so CPU-state
code reads `self.…` unchanged. Unit tests that execute instructions use `TestMachine::ctx()` /
`exec_with` in exec_ctx.rs. Deref hazards to know: a `BxCpuC` method named after a universal
trait method (`into`, `from`, `clone`, …) or after an ExecCtx field (`memory`, `devices`,
`pc_system`, `pins`) is silently shadowed at ExecCtx call sites; nested
`self.field[i].set(self.field[i].get())` patterns that were one borrow on the CPU are two
through Deref — bind the inner value first.

### Key Design Principles

- **No global state** -- each `Emulator` is fully self-contained
- **Bochs parity** -- all logic must match Bochs C++ source exactly; deviations are bugs
- **Arm specifications first** (Arm board) -- Arm's documents decide wherever they speak; QEMU's `virt` only fills what they leave open, and a departure from QEMU toward Arm is a correction
- **no_std + no_alloc core** -- CPU, memory, decoder, I/O devices, emulator all compile without alloc. Fixed-size arrays and RingBuffer replace Vec/VecDeque. Alloc-dependent features (GUI, diagnostic String returns, StopHandle, hook closures) are behind `#[cfg(feature = "alloc")]`.
- **Send by derivation** -- no `unsafe impl Send` in the tree. `BxMemoryStubC`, `Emulator` and both CPU stores are pinned `Send` by `const` asserts in their own modules, in every build: the no-alloc machine borrows its CPUs exclusively (`BorrowedCpus<'static, T>`), and an exclusive borrow of a `Send` type is `Send`. The doctrine-ratchets ci step holds `unsafe impl … Send/Sync` lines in `rusty_box/src` at zero.

### no_alloc Construction (UEFI path)

```rust
// Placement construction -- no Box, no allocator (examples/rusty_box_uefi/src/main.rs)
BxCpuBuilder::new().init_cpu_at(cpu_ptr, tracer)              // unsafe: CPU in zeroed caller-owned memory
BxMemoryStubC::create_from_raw(ptr, len, guest, host, block)  // unsafe: memory over a caller-owned buffer
MachineBuilder::new(config).bios(rom).build_at(storage, cpus, mem_stub)  // machine in &'a mut MaybeUninit<Emulator<T>>;
                                                                         // cpus: &'static mut [&'static mut BxCpuC<T>]
```

## Workspace Structure

- **rusty_box/** -- Main emulator library: CPU, memory, the machine and the devices still bound to it
- **rusty_box_core/** -- Architecture-neutral foundations shared by the library, the device models, the engines and both machines (`VmClock`, `RingBuffer`, `RunBudget`/`Progress`, the key vocabulary and `KeyboardInput`, the interpreted machines' `Machine` trait; `forbid(unsafe)`)
- **rusty_box_devices/** -- Device models that depend on no host and no execution engine
- **rusty_box_aarch64/** -- A deterministic ARMv8.0 interpreter on a QEMU-`virt`-compatible board (boots EDK2 and Linux); shares the run budget, key vocabulary and `Machine` trait with the x86 interpreter through `rusty_box_core` (a hypervisor-engine machine is deliberately not a `Machine`). Its provenance is Arm's documents first and QEMU's `virt` for what they leave open, cited per file, since Bochs has no ARM
- **rusty_box_decoder/** -- Separate crate for x86 instruction decoding
- **rusty_box_symbols/** -- Debug information (PDB, DWARF) for a module identified by its exact build, read by its own panic-free readers: symbol stores, Microsoft's symbol server, debuginfod
- **rusty_box_whp_sys/** -- The Windows Hypervisor Platform seam: host FFI and its ABI vocabulary
- **rusty_box_whp/** -- Safe WHP backing over that seam
- **rusty_box_whp_engine/** -- Runs a machine's guest on WHP (`WhpEngine`, the device thread, `FastMachine`)
- **rusty_box_gui/** -- The front end: VM library, typed CLI flags and TOML configuration (desktop, Android, web)
- **rusty_box_bximage/** -- Bochs `bximage`-compatible disk image creation
- **xtask/** -- `cargo xtask ci`, the gate suite, and the Android build/run tasks
- **examples/rusty_box_web/** -- WASM web frontend
- **examples/rusty_box_uefi/** -- UEFI bootable emulator application (no allocator)
- **examples/no_alloc_smoke/** -- The smallest no_std + no_alloc consumer, so that build stays honest
- **cpp_orig/bochs/** -- Original C++ Bochs source for reference

## Key Files for Common Tasks

| Task | Files |
|------|-------|
| Add new instruction | `rusty_box_decoder/src/opcode.rs` and `src/decoder/` (`decode32.rs`, `decode64.rs`, `opmap*.rs`), the handler in `rusty_box/src/cpu/<category>.rs`, its arm in `rusty_box/src/cpu/dispatcher.rs` |
| Add new I/O device | `rusty_box_devices/src/` for a model with no machine dependency, else `rusty_box/src/iodev/` (new file); `iodev/devices.rs` (registration either way) |
| Modify memory mapping | `rusty_box/src/memory/misc_mem.rs`, `memory/mod.rs` |
| Add/modify FPU instruction | `rusty_box/src/cpu/fpu/` (handlers), `cpu/softfloat3e/` (math) |
| Ring buffer (replaces VecDeque) | `rusty_box_core/src/ring_buffer.rs`, re-exported as `rusty_box::ring_buffer` |

## Feature Flags

- `std` -- Standard library support (terminal, file I/O, tempfile). Implies `alloc`.
- `alloc` -- Heap allocation. Enables `Emulator::new()`, GUI, diagnostic methods, StopHandle.
- `gui-egui` -- Graphical UI using egui.
- Instrumentation is not a feature: an observer is the `T: Instrumentation` type parameter of `Emulator`/`BxCpuC` (`()` observes nothing; its empty hook mask makes the CPU skip every dispatch).
- `profiling` -- Profiling support. Implies `std`.
