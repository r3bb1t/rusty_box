//! Local CI gate suite.
//!
//! `cargo xtask ci` runs the doctrine ratchets, then a fixed matrix of `cargo`
//! steps, every one but the last a release build: the xtask crate's own
//! tests; tests for rusty_box_core and
//! rusty_box_devices (their no_std + no_alloc builds included) and bare-metal
//! (`x86_64-unknown-none`) checks of both, devices with alloc; tests for
//! rusty_box_aarch64 without features and with std, and its bare-metal check
//! with alloc; the AArch64 trace loop's host instructions against a
//! committed baseline (`hot_loop`, skipped where valgrind does not run);
//! tests for the three WHP crates, the engine's with every target, and a check of
//! rusty_box_whp's examples; tests for the decoder; tests and clippy for the
//! symbol engine; the debugger's panic lints; tests for the rusty_box library;
//! checks of rusty_box as no_std with and without alloc, for
//! `x86_64-unknown-none`, and for `wasm32-unknown-unknown` with alloc; the UEFI
//! application build; the public-API, doc-example and doctrine compile-fail
//! tests; checks of the GUI for wasm and for the host (its tests compiled, not
//! run), and with its `guest-trace` feature, whose tracer tests run; an
//! all-features check; and a debug-assertions check. `--full` then
//! adds the whole rusty_box test suite and the GUI release build, and the DLX
//! Linux headless boot gate runs last unless `--skip-boot` is given.
//!
//! The aarch64 test steps also check its decoder and system registers
//! against Arm's machine-readable specification (AARCHMRS), which is not in
//! this repository: `RUSTY_BOX_AARCHMRS` must name the unpacked package,
//! which every cargo the gate runs inherits, unless `--skip-aarchmrs` is
//! given, which withholds the variable from every one so those tests are
//! ignored.
//!
//! It is not a copy of `.github/workflows/ci.yml`. That workflow runs debug
//! builds, and among its steps are several no step here runs: the tests of
//! rusty_box_bximage and rusty_box_gui, the egui serial-path tests, and checks
//! of rusty_box_no_alloc_smoke, of the decoder for `x86_64-unknown-none`, of
//! rusty_box for `x86_64-unknown-uefi`, and of the GUI without its default
//! features.
//!
//! `cargo xtask perf-baseline` builds the release perfbench binaries — the x86
//! machine's `perfbench` and the AArch64 interpreter's `aarch64_perfbench` — and
//! archives them (with the git revision) under `target/perf-baselines/<rev>/` for
//! interleaved A/B comparison against later phases. `cargo xtask
//! hot-loop-baseline` counts the AArch64 trace loop's host instructions and
//! rewrites the baseline the ci step holds them to.

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CiCommand {
    /// Also run the slow steps: the hosted `rusty_box` test suite (integration
    /// tests included) and the release GUI build.
    pub full: bool,
    /// Skip the DLX boot gate (needs the DLX disk image and several minutes).
    pub skip_boot: bool,
    /// Run without Arm's AARCHMRS: the aarch64 tests that check the decoder
    /// and the system registers against it are then ignored. Without this,
    /// `RUSTY_BOX_AARCHMRS` must name the unpacked AARCHMRS directory.
    pub skip_aarchmrs: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PerfBaselineCommand {}

/// The stdout marker the DLX headless boot prints when the guest reaches the
/// login prompt (see `rusty_box/examples/dlxlinux.rs`).
const DLX_LOGIN_MARKER: &str = "*** LOGIN DETECTED ***";
/// Instruction budget that reliably reaches the DLX login prompt headlessly
/// (LILO Enter injected ~130M, `dlx login:` appears ~364M, margin on top).
const DLX_BOOT_BUDGET: &str = "450000000";

/// The environment variable naming the unpacked AARCHMRS directory (Arm's
/// A-profile machine-readable specification, which is not in this
/// repository). `rusty_box_aarch64`'s build script turns it into
/// `cfg(aarchmrs)`, without which its conformance tests are ignored.
const AARCHMRS_VAR: &str = "RUSTY_BOX_AARCHMRS";
/// The AARCHMRS files the aarch64 conformance tests read
/// (`tests/unit/spec.rs`, `tests/unit/sysreg_spec.rs`).
const AARCHMRS_FILES: [&str; 3] = ["Features.json", "Instructions.json", "Registers.json"];

/// Doctrine R1/R6 ratchet baselines (docs/maintainers/safety-doctrine.md). Counts may only
/// DECREASE; a commit that removes unsafe tightens the matching constant in the
/// same commit. An increase fails ci.
const UNSAFE_TOKEN_BASELINES: &[(&str, usize)] = &[
    // 254 -> 249: the memory stub's swap-file `UnsafeCell` is gone, and with it
    // the four `&self`-to-`&mut File` launderings plus the three test pokes.
    // 249 -> 222: the `CpuTlbPin` sidecar is gone — its `UnsafeCell` state, the
    // publication paths that wrote through it, and the `from_raw_parts`
    // reconstructions that rebuilt the pin slice at every scheduler slice.
    // 222 -> 212: the fetch and async-event entry points hold memory as a
    // borrow, so the raw `*mut BxMemC` re-borrows that fed `prefetch`,
    // `serve_icache_miss` and the icache tests are gone.
    // 212 -> 176: `BxCpuC` no longer stores its bus at all. The `mem_bus`,
    // `io_bus` and `pc_system_ptr` pointers, the accessors that laundered
    // each deref, and the wiring that installed and cleared them are gone;
    // an `ExecCtx` holds the machine as borrows instead.
    // 176 -> 116: `run_cpu_batch` and `inject_interrupt` are safe fns. Their
    // bodies' remaining raw wiring is device-side and named by SAFETY blocks
    // that own it; the ~58 `unsafe { … }` wrappers at their call sites, and
    // two `'a: 'static` bounds justified by a deleted helper, are gone.
    // 116 -> 115: the device manager reaches port and MMIO dispatch as a
    // borrow on `ExecCtx`, so `BxDevicesC`'s stored pointer, its set/clear
    // pair and the accessor that laundered each deref are gone.
    // 115 -> 103: the machine holds no pointer to any of its own parts. A port
    // write carries the memory borrow fw_cfg's DMA descriptor needs, the PIC
    // and DMA controllers come off `ExecCtx` instead of aliasing the device
    // manager the slice already borrows, and the SMC drain reads memory
    // through a context. `Emulator` derives `Send`.
    // 103 -> 97: the machine's CPUs live in one store, boot processor at index
    // 0. `BspCpu`'s pointer newtype and its two `Deref` launderings are gone,
    // as is the no-alloc `[*mut BxCpuC; 253]` and the three dereferences that
    // read it. Every build's machine now derives `Send`.
    // 97 -> 95: FXRSTOR and the XSAVE SSE restore write the XMM file through
    // the safe register accessors, so their two `unsafe` wrappers, which
    // guarded nothing, are gone.
    ("rusty_box/src", 95),
    ("rusty_box_decoder/src", 0),
    // Zero, and structurally so: the crate carries `#![forbid(unsafe_code)]`,
    // which the workspace lint table backs with a `deny` any new crate inherits.
    ("rusty_box_core/src", 0),
    // Zero, and structurally so, for the same reason as core: the crate carries
    // `#![forbid(unsafe_code)]`. A device model has no business with raw memory
    // — it is handed what it may touch.
    ("rusty_box_devices/src", 0),
    // Zero, structurally, for the same reason again: the AArch64 interpreter
    // carries `#![forbid(unsafe_code)]`. Naming it here is also what puts it
    // under the production-panic and blanket-`dead_code` scans.
    ("rusty_box_aarch64/src", 0),
    // The host-FFI leaf, and the one crate whose baseline is not zero and is
    // not aiming there: calling the WinHvPlatform C API is its whole purpose.
    // What the ratchet enforces here is CONFINEMENT — every host call lives in
    // `windows.rs`, the only file that lifts the workspace's
    // `deny(unsafe_code)` wholesale, and each block names the invariant it
    // rests on. The remaining tokens are signature markers, and every one of
    // them lifts the `deny` for a single item so the ratchet's own directory
    // total cannot hide unsafe migrating between files. A rise means either a
    // new platform call, a new obligation stated in a signature, or unsafe that
    // escaped the seam.
    //
    // 31 -> 34: reading a segment or a descriptor-table register back out of
    // the platform's value union. The union is how `WHV_REGISTER_VALUE` is
    // defined, so a read of any member is unsafe by construction — `as_word`
    // was already one — and these three are the export half of a state
    // exchange that previously only wrote. Still confined to `windows.rs`.
    //
    // 34 -> 35: `Partition::map_borrowed` is `unsafe fn`, and it is the ONE
    // token outside the platform seam. It performs no unsafe operation of its
    // own — the `unsafe` is the signature, carrying a contract no lifetime can
    // express: the host bytes must outlive the mapping, and a partition stored
    // beside the memory it maps cannot borrow its sibling. Stating it here is
    // what lets the crate that discharges it hold exactly one `unsafe` call.
    //
    // 35 -> 36: `WHvGetVirtualProcessorCounters`, the platform's own per-class
    // intercept and runtime accounting. A new platform call is the one reason
    // this crate's count rises, and this one is confined the same way as the
    // rest: the block is in `windows.rs`, the buffer it hands over is a
    // borrowed `u64` slice whose length is what bounds the write, and the
    // structure is parsed in safe code above the seam.
    //
    // 36 -> 38: `WHvGetVirtualProcessorXsaveState` and its `Set` counterpart —
    // the platform's only window onto the x87 and vector file, which its
    // register names cannot address past the XMM halves. Confined as ever:
    // both blocks in `windows.rs`, each handing over a borrowed byte
    // slice whose length bounds the transfer, with the area parsed in safe
    // code above the seam (R1).
    //
    // 38 -> 37 + 1: the seam is its own crate. The sum is unchanged, and so is
    // every block; what changed is that the 37 platform calls are now confined
    // by a crate boundary as well as by a file, which is what lets the wrapper
    // bind new entry points without either crate's count moving.
    //
    // 37 -> 43: three verbs became `unsafe fn`, and a signature costs a token
    // wherever it is written. The count of unsafe OPERATIONS is unchanged — the
    // same 37 platform calls, still all in `windows.rs`, and `windows.rs` is
    // still 37, because each of the three lost the block it used to wrap (the
    // body of an `unsafe fn` needs none) exactly as it gained the marker. The 6
    // new tokens are 3 signatures in `unsupported.rs`, which performs no unsafe
    // operation at all and carries a targeted `#[expect]` on each, and the 3
    // `unsafe fn` field types in `_IMP_IS_COMPLETE` that pin them for both
    // targets. The obligations are `map_gpa`, which leaves the hypervisor
    // holding a host address past the borrow, and `delete_partition` /
    // `delete_vp`, which release a resource a `Copy` handle cannot stop anyone
    // releasing twice. A `pub` seam cannot name a particular caller, so each
    // states the obligation as the caller's.
    //
    // NINE more for the platform facilities the VMM shape needs, every one a
    // block in `windows.rs` around a single C call whose buffer the line above
    // it sizes: the two partition-property verbs (`WHvGetPartitionProperty` and
    // the byte-buffer `WHvSetPartitionProperty`), the two that stop and start
    // partition time, the two that move a processor's interrupt-controller
    // state page, the banked capability read, and the two places the 128-bit
    // member of the register union is touched — reading it back out of a
    // `RegVal`, and reading the APIC-write context off an exit. `unsupported.rs`
    // and `lib.rs` do not move: the new verbs carry no obligation a caller must
    // discharge, so their signatures are safe `fn`s on both targets.
    //
    // 52 -> 62: the high-resolution waitable timer a device deadline is waited
    // on. Not partition calls — host WAIT objects, and the ones a machine's
    // device deadlines cannot do without: measured on this host, the condition
    // variable behind `Condvar::wait_timeout` returns after the system's
    // ~15.6 ms tick whatever it asks for, and every device deadline on a PC is
    // nearer than that (a PIT at 1 kHz is 1 ms away, the 8042's serial delay
    // 150 µs). A timer created with `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`
    // answers a 500 µs request in 0.752 ms.
    //
    // Deliberately NOT `timeBeginPeriod`, which was tried here and measured to
    // work: it raises a setting for the whole process, which QEMU may do
    // (`os-win32.c os_setup_early_signal_handling`) because QEMU is the
    // application and this is a library; it floors at 1 ms so the 8042's
    // deadline is inexpressible through it; and Windows 11 revokes the grant
    // for an occluded process. QEMU has no high-resolution waitable timer path
    // at all, so this is ahead of it rather than level with it.
    //
    // Ten tokens: five blocks in `windows.rs` (create the timer, create the
    // event, arm, ring, wait) plus the close, which is TWO handles in one
    // block and an `unsafe fn` marker — `RawDeadline` is `Copy`, so the type
    // cannot stop a caller closing twice and the obligation is stated in the
    // signature. The remaining three are that signature written again in
    // `unsupported.rs` (which performs no unsafe operation and carries a
    // targeted `#[expect]`), the `unsafe fn` field type in `_IMP_IS_COMPLETE`
    // that pins it for both targets, and its `#[expect]`. The obligation is
    // discharged once, by `rusty_box_whp::DeadlineTimer`, which owns the
    // handles and closes them in `Drop` (R1).
    ("rusty_box_whp_sys/src", 62),
    // The safe wrapper over that leaf. FOUR: one signature and three blocks,
    // and the split is the point.
    //
    // The signature is `Partition::map_borrowed`, which performs no unsafe
    // operation of its own — it states a contract no lifetime can express, that
    // the host bytes outlive the mapping, and deleting it would delete the
    // obligation while the hazard remained.
    //
    // The three blocks are where this crate DISCHARGES what the seam asks of a
    // caller, and each is somewhere a signature cannot go. Two are destructors:
    // `Drop::drop` is not an `unsafe fn` and cannot be made one, so
    // `OwnedPartition` and `Partition` state their one-delete guarantee in a
    // block instead. The third is `map_range`, the crate's single door onto the
    // platform's one retaining verb (R5) — `map` and `remap` discharge it by
    // owning the pages, `map_borrowed` forwards it to its own caller.
    //
    // A rise means a fourth place reaching an unsafe operation DIRECTLY, or
    // unsafe that escaped the seam crate for some other reason. It is not a
    // count of who discharges the mapping obligation: `map_range` is a safe
    // `fn`, so a fourth caller of it needs no marker and moves this number not
    // at all — R5's single door, not this baseline, is what holds that
    // obligation in one place.
    //
    // 4 -> 5: a THIRD destructor, and it is the same shape as the other two.
    // `DeadlineTimer` owns the pair of host wait objects a device deadline is
    // waited on, and the seam's `close_deadline` is an `unsafe fn` because
    // `RawDeadline` is `Copy` and nothing in the type system stops a caller
    // closing one twice. `Drop::drop` cannot be an `unsafe fn`, so the
    // guarantee — the pair is taken out of the value before it is closed, and
    // a `&mut self` drop means no waiter can be inside a call on it — is
    // stated in a block. That is exactly the split this baseline exists to
    // describe: the seam states the obligation, this crate discharges it once,
    // and every caller of `DeadlineTimer` needs no marker at all.
    ("rusty_box_whp/src", 5),
    // The adapter between the machine and the leaf. ONE: installing the
    // machine's memory into a partition hands the hypervisor host addresses
    // that outlive the borrow they came from, and no lifetime can say
    // otherwise. The leaf puts that contract in a signature; this crate is
    // where it is discharged, because this is the crate that knows the machine
    // owns both the allocation and the engine. A rise means a second place
    // making that claim, which is exactly what must not happen.
    ("rusty_box_whp_engine/src", 1),
    // The GUI's Android front end reaches the platform through JNI. TWO
    // blocks, both in `with_activity` in `android.rs`, the one helper every
    // Java call goes through: attaching this thread to the Java VM
    // android-activity hands the process, and borrowing the NativeActivity's
    // Java object it holds. `android.rs` is the only file that lifts the
    // workspace's `deny(unsafe_code)`, with an `#![expect]` naming who owns
    // those invariants. The scan covers `src` only, so the APK example's
    // `#[unsafe(no_mangle)]` on `android_main` (`examples/android.rs`), which
    // carries a targeted `#[expect]` of its own, is outside this count. A rise
    // means a Java call that went around the helper, or unsafe that escaped
    // `android.rs`. The crate is host FFI outside a named leaf; see the R1
    // registry in docs/maintainers/safety-doctrine.md.
    ("rusty_box_gui/src", 2),
    // The symbol engine reads untrusted files (PDBs, ELF, cabinets) and the
    // network, so it is `#![forbid(unsafe_code)]` from its first line.
    ("rusty_box_symbols/src", 0),
];
/// `unsafe impl … Send/Sync` lines in rusty_box/src. Zero, permanently: thread
/// safety is derived from ownership, and `Emulator`'s `const` assertion in
/// emulator/mod.rs fails the build if a field ever takes that away (R6).
const UNSAFE_IMPL_SEND_BASELINE: usize = 0;

/// Source roots the shape check parses (`xtask::shape`): tuples, `dyn` and
/// `impl Trait` are refused there. Each crate that follows the rules joins
/// in the task that creates it.
const SHAPE_CHECKED: &[&str] = &[
    "rusty_box_symbols/src",
    "rusty_box_gui/src/debugger/guest.rs",
    "rusty_box_gui/src/debugger/fake_windows.rs",
    "rusty_box_gui/src/debugger/module_identity.rs",
    "rusty_box_gui/src/debugger/kernel_layout.rs",
    "rusty_box_gui/src/debugger/xref",
    "rusty_box_gui/src/debugger/frames.rs",
    "rusty_box_gui/src/debugger/variables.rs",
    "rusty_box_gui/src/debugger/watch.rs",
    "rusty_box_gui/src/debugger/test_frame.rs",
    "rusty_box_gui/src/shell/debugger_page/frames_view.rs",
    "rusty_box_gui/src/symbols",
    "rusty_box_gui/src/symbol_settings.rs",
    "rusty_box_gui/src/shell/debugger_page/symbols_tab.rs",
    "rusty_box_gui/src/shell/symbols_page.rs",
];

/// The `#[no_panic]` canary must fail to link naming this function.
const CANARY_FUNCTION: &str = "index_past_the_end";

/// The crate whose `#[no_panic]` functions must each be reached from its
/// tests (`xtask::tier_p`).
const TIER_P_CRATE: &str = "rusty_box_symbols";

/// Files, per crate, carrying a crate-inner `allow` or `expect` that switches
/// `dead_code` off for the whole file — and, in a `mod.rs`, for every module
/// beneath it. The lint counts when it is named directly or through a group
/// that holds it (`unused`, `warnings`), however many lines the attribute
/// spans. Ratcheted for the same reason as unsafe: not because the items it
/// hides are wrong, but because while it is on, nothing tells you a NEW one
/// appeared. A scanned crate with no entry is held at zero.
///
/// Measured with `RUSTFLAGS="--force-warn dead_code"`, these hide ~2450 items.
/// Most are Bochs-parity constants and helpers ported ahead of their callers —
/// `tables.rs` alone accounts for ~141 — so the backlog needs per-item
/// judgement and cannot be swept. The count going down is what makes that judgement happen file by
/// file; replace a blanket allow with targeted ones that name their provenance.
// 73 -> 70: `memory/mod.rs` (whose inner attribute covered the whole memory
// subtree, `residency.rs` included), `memory/memory_stub.rs`, and `cpu/tlb.rs`.
// Between them they hid a callerless `Tlb::pinned_alloc_offset` left over from
// the deleted pin sidecar, a 4 KiB never-read `apic_scratch` buffer, and a
// forwarder with no callers.
const BLANKET_DEAD_CODE_BASELINES: &[(&str, usize)] = &[
    // 68 -> 67: `cpu/msr.rs` no longer hides its own dead code. The MSR
    // descriptor table names every constant the dispatch answers, and the
    // three with no remaining caller are gone.
    // 67 -> 66: `cpu/opcodes_table.rs` is gone. Its handler table and wrappers
    // were reached only from an `assign_handler` nothing called; the fetch-mode
    // bits it also held live in `cpu/fetch_mode.rs`, which hides nothing.
    ("rusty_box/src", 66),
    // `decoder/tables.rs` names `dead_code`; the three opcode maps (`opmap.rs`,
    // `opmap_0f38.rs`, `opmap_0f3a.rs`) switch it off through `unused`.
    ("rusty_box_decoder/src", 4),
];

/// `.unwrap()` / `.expect(…)` outside test code, in each crate
/// `UNSAFE_TOKEN_BASELINES` names: rusty_box, the decoder, core, devices, the
/// AArch64 interpreter, the three WHP crates, the GUI and the symbol engine.
/// Zero, and it is to stay zero: a library that panics on a condition it could
/// have returned is a library its caller cannot contain.
///
/// The rule is about WHERE, not about the call. Inside `#[cfg(test)]`, a
/// fixture that cannot be built should fail loudly and immediately — so the
/// scan skips `#[cfg(test)]` items, whole test files (by name, or by a
/// `#[cfg(test)]` on their `mod` declaration), and doc comments, whose
/// examples are tests too.
///
/// 52 -> 0. Every one of the 52 was a claim about a value, and none of them
/// paid for itself: the largest group, 37 in `cpu/string.rs`, asserted at run
/// time that a page-bounded count fits a `u32` — which the byte-length check
/// beside it had already established. Four in `iodev/{hpet,ioapic}.rs` said
/// "len checked" about a length nobody had checked, one line below the slice
/// index that would have panicked first. Five in `cpu/svm.rs` stood in for a
/// CPU model's SVM capability, which CPUID already answers.
const PRODUCTION_PANIC_BASELINE: usize = 0;

/// Whether `line` is a `#[cfg(test)]` / `#[cfg(all(test, …))]` attribute.
fn is_cfg_test_attr(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("#[cfg(test)") || trimmed.starts_with("#[cfg(all(test")
}

/// A line with its string and character literals blanked out, so brace
/// counting is not thrown off by a `{` inside either, and a `'"'` does not
/// open a string. Handles `\"` escapes in a string and escaped character
/// literals (`'\''`, `'\\'`, `'\u{7D}'`). A `'` that opens no character
/// literal opens a lifetime or a label (`'a`, `'static`) and is kept. A raw
/// string carrying an unbalanced brace would still fool it, and there are
/// none.
fn without_literals(code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    let mut out = String::with_capacity(code.len());
    let mut in_string = false;
    let mut at = 0;
    while at < chars.len() {
        let ch = chars[at];
        // How many characters from `at` belong to a literal.
        let blanked = match (in_string, ch) {
            (true, '\\') => 2,
            (true, '"') => {
                in_string = false;
                1
            }
            (true, _) => 1,
            (false, '"') => {
                in_string = true;
                1
            }
            (false, '\'') => char_literal_len(&chars[at..]).unwrap_or(0),
            (false, _) => 0,
        };
        if blanked == 0 {
            out.push(ch);
            at += 1;
        } else {
            let end = (at + blanked).min(chars.len());
            for _ in at..end {
                out.push(' ');
            }
            at = end;
        }
    }
    out
}

/// The length in characters of the character literal `rest` opens with, or
/// `None` when its leading `'` opens a lifetime or a label instead. An
/// escaped literal runs past its backslash and the escaped character to the
/// next `'`, which covers `'\''`, `'\\'`, `'\n'`, `'\x7F'` and `'\u{7D}'`.
fn char_literal_len(rest: &[char]) -> Option<usize> {
    match rest {
        ['\'', '\\', _, tail @ ..] => tail
            .iter()
            .position(|c| *c == '\'')
            .map(|close| 3 + close + 1),
        ['\'', _, '\'', ..] => Some(3),
        _ => None,
    }
}

/// `.unwrap()` / `.expect(` in the production part of one file.
///
/// Test code is skipped wherever it is, not merely from a file's first
/// `#[cfg(test)]` onwards. That distinction is the whole difficulty: the
/// gate sits on an inline `mod tests {` in most files, but on a plain
/// `mod tests;` DECLARATION in `memory/mod.rs`, and on a bare struct
/// forty lines further down the same file. Stopping at the first one seen
/// skips the rest of the file and reports a tree that is clean because it
/// was not looked at.
///
/// So a `#[cfg(test)]` starts a skipped region only when the item it gates
/// opens a block, and that region ends when the braces close it. A gated
/// declaration or statement — anything ending in `;` — skips nothing.
///
/// Doc comments are skipped throughout: `///` examples are compiled and
/// run as tests, and `unwrap` is how an example says "assume this worked".
fn production_panics(text: &str) -> usize {
    let mut n = 0;
    let mut depth: i32 = 0;
    // Depth the innermost `#[cfg(test)]` item was opened at, if any.
    let mut test_region: Option<i32> = None;
    // A `#[cfg(test)]` has been seen and its item not yet identified.
    let mut pending_gate = false;

    for line in text.lines() {
        let trimmed = line.trim_start();
        let is_doc_or_comment = trimmed.starts_with("//");
        // Literals blanked first, so a `//` inside a string ("a//b",
        // "http://…") does not cut the line's code short.
        let code = if is_doc_or_comment {
            String::new()
        } else {
            without_literals(line)
                .split("//")
                .next()
                .unwrap_or("")
                .to_owned()
        };
        let opens = code.matches('{').count() as i32;
        let closes = code.matches('}').count() as i32;

        if !is_doc_or_comment && is_cfg_test_attr(line) {
            pending_gate = true;
        } else if pending_gate && !code.trim().is_empty() && !trimmed.starts_with("#[") {
            if opens > closes {
                // The gated item opens a block: skip until it closes.
                test_region = test_region.or(Some(depth));
                pending_gate = false;
            } else if code.trim_end().ends_with(';') {
                // A declaration or statement — `mod tests;`, a `use`. It
                // gates one line and nothing follows it into a block.
                pending_gate = false;
            }
            // Otherwise the item's signature is still open across lines
            // (a multi-line `fn` header); keep looking for its brace.
        }

        if test_region.is_none() && !is_doc_or_comment {
            n += code.matches(".unwrap()").count() + code.matches(".expect(").count();
        }

        depth += opens - closes;
        if let Some(started_at) = test_region {
            if depth <= started_at {
                test_region = None;
            }
        }
    }
    n
}

/// A module a file declares as a file of its own (`mod name;`).
#[derive(Debug, PartialEq, Eq)]
struct DeclaredModule {
    name: String,
    /// Its `#[path = "…"]`, when it carries one.
    path: Option<String>,
}

/// The modules `text` declares as files (`mod name;`, any visibility) under a
/// `#[cfg(test)]` gate: whole files of test code, which is what the gate on
/// their declaration makes them. Other attributes may stand between the gate
/// and the declaration; any other line drops the gate.
fn test_gated_module_files(text: &str) -> Vec<DeclaredModule> {
    let mut modules = Vec::new();
    let mut gated = false;
    let mut path = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if is_cfg_test_attr(trimmed) {
            gated = true;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("#[path") {
            path = rest.split('"').nth(1).map(str::to_owned);
            continue;
        }
        if trimmed.starts_with("#[") {
            continue;
        }
        if gated {
            let declaration = trimmed
                .strip_prefix("pub(crate) ")
                .or_else(|| trimmed.strip_prefix("pub(super) "))
                .or_else(|| trimmed.strip_prefix("pub "))
                .unwrap_or(trimmed);
            if let Some(name) = declaration
                .strip_prefix("mod ")
                .and_then(|rest| rest.trim_end().strip_suffix(';'))
            {
                modules.push(DeclaredModule {
                    name: name.trim().to_owned(),
                    path: path.take(),
                });
            }
        }
        gated = false;
        path = None;
    }
    modules
}

/// The files a `mod name;` in `parent` can live in: beside it for a `mod.rs`,
/// `lib.rs` or `main.rs`, else in the folder named after it.
fn declared_module_files(parent: &std::path::Path, name: &str) -> [PathBuf; 2] {
    let dir = parent.parent().unwrap_or(parent);
    let stem = parent
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let home = if matches!(stem, "mod" | "lib" | "main") {
        dir.to_path_buf()
    } else {
        dir.join(stem)
    };
    [
        home.join(format!("{name}.rs")),
        home.join(name).join("mod.rs"),
    ]
}

/// Every file under `dir` that a `#[cfg(test)]`-gated `mod name;` declares.
fn collect_test_gated_files(
    dir: &std::path::Path,
    found: &mut std::collections::HashSet<PathBuf>,
) -> Result<(), String> {
    let entries = std::fs::read_dir(dir)
        .map_err(|err| format!("doctrine ratchets: read_dir {}: {err}", dir.display()))?;
    for entry in entries {
        let path = entry
            .map_err(|err| format!("doctrine ratchets: dir entry: {err}"))?
            .path();
        if path.is_dir() {
            collect_test_gated_files(&path, found)?;
        } else if path.extension().is_some_and(|e| e == "rs") {
            let text = std::fs::read_to_string(&path)
                .map_err(|err| format!("doctrine ratchets: read {}: {err}", path.display()))?;
            for module in test_gated_module_files(&text) {
                match module.path {
                    // A `#[path]` is relative to the declaring file's folder.
                    Some(file) => {
                        found.insert(path.parent().unwrap_or(&path).join(file));
                    }
                    None => found.extend(declared_module_files(&path, &module.name)),
                }
            }
        }
    }
    Ok(())
}

/// Count occurrences of a bare `unsafe` token per crate, comment lines
/// stripped, against the ratchet baselines.
fn doctrine_ratchets(root: &PathBuf) -> Result<(), String> {
    let started = Instant::now();
    println!("==> doctrine ratchets");

    fn is_ident(b: u8) -> bool {
        b == b'_' || b.is_ascii_alphanumeric()
    }
    /// Occurrences of `needle` as a whole word in `line`, ignoring anything
    /// after `//`. Good enough for a monotone ratchet; not a parser.
    fn word_count(line: &str, needle: &str) -> usize {
        let code = line.split("//").next().unwrap_or("");
        let bytes = code.as_bytes();
        let mut n = 0;
        let mut at = 0;
        while let Some(pos) = code[at..].find(needle) {
            let start = at + pos;
            let end = start + needle.len();
            let left_ok = start == 0 || !is_ident(bytes[start - 1]);
            let right_ok = end >= bytes.len() || !is_ident(bytes[end]);
            if left_ok && right_ok {
                n += 1;
            }
            at = end;
        }
        n
    }
    /// Whether a file carries a crate-inner attribute switching `dead_code` off
    /// for all of it: an `allow` or `expect` naming the lint, or a group that
    /// holds it (`unused`, `warnings`). An inner attribute runs to its closing
    /// bracket, however many lines that takes. A targeted `#[allow(dead_code)]`
    /// on one item is the shape this ratchet is pushing the tree towards, so it
    /// is not counted.
    fn hides_dead_code(text: &str) -> bool {
        let mut lines = text.lines();
        while let Some(line) = lines.next() {
            if !line.trim_start().starts_with("#![") {
                continue;
            }
            let mut attr = String::new();
            let mut depth: i32 = 0;
            let mut current = Some(line);
            while let Some(part) = current {
                let code = part.split("//").next().unwrap_or("");
                depth += code.matches('[').count() as i32 - code.matches(']').count() as i32;
                attr.push_str(code);
                attr.push('\n');
                if depth <= 0 {
                    break;
                }
                current = lines.next();
            }
            let switches_lints_off = word_count(&attr, "allow") + word_count(&attr, "expect") > 0;
            let covers_dead_code = ["dead_code", "unused", "warnings"]
                .iter()
                .any(|lint| word_count(&attr, lint) > 0);
            if switches_lints_off && covers_dead_code {
                return true;
            }
        }
        false
    }

    /// Whether a file is entirely test code, by the naming this tree uses for
    /// one: `tests.rs`, or `<subject>_tests.rs`. Such a file carries no
    /// `#[cfg(test)]` of its own — the `mod` that declares it does.
    fn is_test_file(path: &std::path::Path) -> bool {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem == "tests" || stem.ends_with("_tests"))
    }

    /// What one crate's scan adds to: its counts, and the files its
    /// `#[cfg(test)]`-gated declarations make test code.
    struct CrateScan {
        unsafe_tokens: usize,
        unsafe_impl_send: usize,
        blanket_dead_code: usize,
        panics: usize,
        test_files: std::collections::HashSet<PathBuf>,
    }

    fn scan_dir(dir: &std::path::Path, scan: &mut CrateScan) -> Result<(), String> {
        let entries = std::fs::read_dir(dir)
            .map_err(|err| format!("doctrine ratchets: read_dir {}: {err}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("doctrine ratchets: dir entry: {err}"))?;
            let path = entry.path();
            if path.is_dir() {
                scan_dir(&path, scan)?;
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path)
                    .map_err(|err| format!("doctrine ratchets: read {}: {err}", path.display()))?;
                if !is_test_file(&path) && !scan.test_files.contains(&path) {
                    scan.panics += production_panics(&text);
                }
                // One per FILE, not per line: a file may carry several inner
                // attributes, and what is being counted is files whose dead
                // code is invisible.
                if hides_dead_code(&text) {
                    scan.blanket_dead_code += 1;
                }
                for line in text.lines() {
                    let trimmed = line.trim_start();
                    if trimmed.starts_with("//") {
                        continue;
                    }
                    scan.unsafe_tokens += word_count(line, "unsafe");
                    let code = line.split("//").next().unwrap_or("");
                    if code.contains("unsafe impl")
                        && (code.contains("Send") || code.contains("Sync"))
                    {
                        scan.unsafe_impl_send += 1;
                    }
                }
            }
        }
        Ok(())
    }

    let mut total_impl_send = 0usize;
    let mut total_panics = 0usize;
    for (rel, baseline) in UNSAFE_TOKEN_BASELINES {
        let mut test_files = std::collections::HashSet::new();
        collect_test_gated_files(&root.join(rel), &mut test_files)?;
        let mut scan = CrateScan {
            unsafe_tokens: 0,
            unsafe_impl_send: 0,
            blanket_dead_code: 0,
            panics: 0,
            test_files,
        };
        scan_dir(&root.join(rel), &mut scan)?;
        let CrateScan {
            unsafe_tokens: tokens,
            unsafe_impl_send: impl_send,
            blanket_dead_code,
            panics,
            ..
        } = scan;
        if panics > PRODUCTION_PANIC_BASELINE {
            return Err(format!(
                "doctrine ratchets: {rel} has {panics} `.unwrap()`/`.expect(…)` outside test \
                 code, baseline is {PRODUCTION_PANIC_BASELINE}. A library crate returns its \
                 failures; it does not abort its caller's process. If the value truly cannot \
                 be absent, say so in a type — the 52 removed to reach this baseline were all \
                 claims some nearby code had already proved."
            ));
        }
        total_panics += panics;
        if *rel == "rusty_box/src" {
            total_impl_send = impl_send;
        }
        let dead_code_baseline = BLANKET_DEAD_CODE_BASELINES
            .iter()
            .find(|(dir, _)| dir == rel)
            .map_or(0, |(_, baseline)| *baseline);
        if blanket_dead_code > dead_code_baseline {
            return Err(format!(
                "doctrine ratchets: {rel} has {blanket_dead_code} files whose inner \
                 `allow`/`expect` covers `dead_code`, baseline is {dead_code_baseline} — a new \
                 one hides every unused item in its file (and, from a mod.rs, in every module \
                 below it). Put the allow on the item that needs it and say why."
            ));
        }
        if blanket_dead_code < dead_code_baseline {
            println!(
                "    {rel}: {blanket_dead_code} blanket dead_code allows (< baseline \
                 {dead_code_baseline} — tighten BLANKET_DEAD_CODE_BASELINES in this commit)"
            );
        }
        if tokens > *baseline {
            return Err(format!(
                "doctrine ratchets: {rel} has {tokens} `unsafe` tokens, baseline is {baseline} \
                 (R1: unsafe only ratchets down — remove the new unsafe or justify + re-baseline \
                 in this commit)"
            ));
        }
        if tokens < *baseline {
            println!(
                "    {rel}: {tokens} unsafe tokens (< baseline {baseline} — tighten \
                 UNSAFE_TOKEN_BASELINES in this commit)"
            );
        }
    }
    if total_impl_send > UNSAFE_IMPL_SEND_BASELINE {
        return Err(format!(
            "doctrine ratchets: {total_impl_send} `unsafe impl Send/Sync` lines, baseline is \
             {UNSAFE_IMPL_SEND_BASELINE} (R6: Send derives, never promised)"
        ));
    }
    for rel in SHAPE_CHECKED {
        let mut findings = Vec::new();
        shape_scan(&root.join(rel), &mut findings)?;
        if let Some(first) = findings.first() {
            return Err(format!(
                "doctrine ratchets: {} tuple/`dyn`/`impl Trait` constructs under {rel}, the \
                 first: {first}. Name the shape with a struct (R0), a generic (R8), or match \
                 on the values directly.",
                findings.len()
            ));
        }
    }
    no_panic_canary(root)?;
    tier_p_sweep(root)?;
    println!("    production `.unwrap()`/`.expect(…)`: {total_panics}");
    println!(
        "<== doctrine ratchets ok ({:.1}s)",
        started.elapsed().as_secs_f32()
    );
    Ok(())
}

/// Every refused construct in the file `dir`, or under the folder `dir`, as `path:line:column what`.
fn shape_scan(dir: &std::path::Path, findings: &mut Vec<String>) -> Result<(), String> {
    if dir.is_file() {
        let text =
            std::fs::read_to_string(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        for finding in crate::shape::check_source(&text)
            .map_err(|error| format!("{}: {error}", dir.display()))?
        {
            findings.push(format!(
                "{}:{}:{} {}",
                dir.display(),
                finding.span().line().get(),
                finding.span().column().get(),
                finding.rule()
            ));
        }
        return Ok(());
    }
    let entries = std::fs::read_dir(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    for entry in entries {
        let path = entry
            .map_err(|error| format!("{}: {error}", dir.display()))?
            .path();
        if path.is_dir() {
            shape_scan(&path, findings)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let text = std::fs::read_to_string(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            for finding in crate::shape::check_source(&text)
                .map_err(|error| format!("{}: {error}", path.display()))?
            {
                findings.push(format!(
                    "{}:{}:{} {}",
                    path.display(),
                    finding.span().line().get(),
                    finding.span().column().get(),
                    finding.rule()
                ));
            }
        }
    }
    Ok(())
}

/// Builds the canary and requires its link to fail naming
/// `CANARY_FUNCTION`: proof that `#[no_panic]` still proves something here.
fn no_panic_canary(root: &PathBuf) -> Result<(), String> {
    let output = Command::new("cargo")
        .args([
            "build",
            "--release",
            "--manifest-path",
            "xtask/no_panic_canary/Cargo.toml",
        ])
        .env(
            "CARGO_TARGET_DIR",
            root.join("target").join("no_panic_canary"),
        )
        .current_dir(root)
        .output()
        .map_err(|error| format!("no-panic canary: failed to spawn cargo: {error}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() {
        return Err(
            "doctrine ratchets: the no-panic canary LINKED. `#[no_panic]` proves nothing on \
             this toolchain or with these settings, so no proof in rusty_box_symbols can be \
             trusted until it fails again."
                .to_owned(),
        );
    }
    if !stderr.contains(CANARY_FUNCTION) {
        let tail: Vec<&str> = stderr.lines().rev().take(20).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        return Err(format!(
            "doctrine ratchets: the no-panic canary failed for another reason than its proof \
             (no mention of `{CANARY_FUNCTION}`):\n{}",
            tail.join("\n")
        ));
    }
    println!("    no-panic canary: refused to link, as it must");
    Ok(())
}

/// Every `#[no_panic]` function of `TIER_P_CRATE` must be reached from the
/// crate's own tests: its release test link proves only what they reach.
fn tier_p_sweep(root: &PathBuf) -> Result<(), String> {
    use crate::tier_p::{SourceRole, untested_tier_p};
    let crate_root = root.join(TIER_P_CRATE);
    let mut sources = Vec::new();
    collect_sources(&crate_root.join("src"), SourceRole::Library, &mut sources)?;
    collect_sources(&crate_root.join("tests"), SourceRole::Test, &mut sources)?;
    let untested = untested_tier_p(&sources)?;
    if let Some(first) = untested.first() {
        return Err(format!(
            "doctrine ratchets: {} `#[no_panic]` functions of {TIER_P_CRATE} are reached by no test, \
             the first: `{}` in {}. Its release test link proves only what its own tests reach: \
             call it from its module's tests.",
            untested.len(),
            first.function,
            first.path
        ));
    }
    println!(
        "    tier-P sweep: every `#[no_panic]` function of {TIER_P_CRATE} is reached from its tests"
    );
    Ok(())
}

/// Every `.rs` file under `dir`, read, with the role given.
fn collect_sources(
    dir: &std::path::Path,
    role: crate::tier_p::SourceRole,
    into: &mut Vec<crate::tier_p::Source>,
) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    for entry in entries {
        let path = entry
            .map_err(|error| format!("{}: {error}", dir.display()))?
            .path();
        if path.is_dir() {
            collect_sources(&path, role, into)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let text = std::fs::read_to_string(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            into.push(crate::tier_p::Source {
                path: path.display().to_string(),
                text,
                role,
            });
        }
    }
    Ok(())
}

pub(crate) fn repo_root() -> Result<PathBuf, String> {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| "xtask manifest directory has no parent".to_string())
}

struct Step {
    name: &'static str,
    args: &'static [&'static str],
    /// Extra environment variables for the child process.
    envs: &'static [(&'static str, &'static str)],
    /// Substring that must appear on stdout for the step to pass (in addition
    /// to a zero exit status). Steps with a marker run with captured output.
    stdout_marker: Option<&'static str>,
}

/// The gate's own tests, then the crates the x86 machine does not depend on:
/// rusty_box_core, rusty_box_devices and rusty_box_aarch64.
const FOUNDATION_MATRIX: &[Step] = &[
    // Formatting first, the cheapest step: the workspace is laid out as
    // `rustfmt.toml` says, whose import and doc-comment options need nightly
    // rustfmt (`rustup component add rustfmt --toolchain nightly`).
    Step {
        name: "format (nightly rustfmt)",
        args: &["+nightly", "fmt", "--all", "--check"],
        envs: &[],
        stdout_marker: None,
    },
    // The gate's own scanners: the ratchets above ran on their rules,
    // and these tests are what hold those rules to their cases. The
    // `cargo xtask` alias runs a debug build, so this release build of the
    // crate never replaces the binary running it.
    Step {
        name: "xtask tests",
        args: &["test", "--release", "-p", "xtask"],
        envs: &[],
        stdout_marker: None,
    },
    // The core crate is proven on its own, in every configuration it ships,
    // BEFORE anything that depends on it: a foundation that only compiles as
    // part of its consumer is not a foundation. Its default build is the
    // strictest one (no_std, no alloc), so the additive features are checked
    // for what they add rather than for making it work.
    Step {
        name: "core tests (no_std + no_alloc)",
        args: &["test", "--release", "-p", "rusty_box_core"],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "core tests (alloc)",
        args: &[
            "test",
            "--release",
            "-p",
            "rusty_box_core",
            "--features",
            "alloc",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "core tests (std)",
        args: &[
            "test",
            "--release",
            "-p",
            "rusty_box_core",
            "--features",
            "std",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "core bare-metal target check",
        args: &[
            "check",
            "--release",
            "-p",
            "rusty_box_core",
            "--target",
            "x86_64-unknown-none",
        ],
        envs: &[],
        stdout_marker: None,
    },
    // The device models, under the same rule and for the same reason: their
    // whole claim is that they need no host and no execution engine, and a
    // build that proves it has to happen without one in the room.
    Step {
        name: "devices tests (no_std + no_alloc)",
        args: &["test", "--release", "-p", "rusty_box_devices"],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "devices tests (std)",
        args: &[
            "test",
            "--release",
            "-p",
            "rusty_box_devices",
            "--features",
            "std",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "devices bare-metal target check",
        args: &[
            "check",
            "--release",
            "-p",
            "rusty_box_devices",
            "--features",
            "alloc",
            "--target",
            "x86_64-unknown-none",
        ],
        envs: &[],
        stdout_marker: None,
    },
    // The AArch64 machine, under the same rule: its default build has no
    // allocator, and the guide's examples (`docs/aarch64-automation.md`)
    // compile only with `std`, so both configurations are tested and the bare
    // target proves the core of it needs no host at all.
    Step {
        name: "aarch64 tests (no_std + no_alloc)",
        args: &["test", "--release", "-p", "rusty_box_aarch64"],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "aarch64 tests (std, custom-board)",
        args: &[
            "test",
            "--release",
            "-p",
            "rusty_box_aarch64",
            "--features",
            "std,custom-board",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "aarch64 bare-metal target check",
        args: &[
            "check",
            "--release",
            "-p",
            "rusty_box_aarch64",
            "--features",
            "alloc",
            "--target",
            "x86_64-unknown-none",
        ],
        envs: &[],
        stdout_marker: None,
    },
];

/// The steps after the AArch64 hot-loop count, which runs once the AArch64
/// machine's tests have passed and before the steps that build only on
/// Windows, so that a Linux host reaches it.
const MATRIX: &[Step] = &[
    // The Windows Hypervisor Platform seam. Its tests need no hypervisor —
    // they cover the bitfield layouts transcribed from the SDK, which is
    // exactly the part a reader cannot check by eye — so this step runs
    // everywhere, including on a host where `hypervisor_present()` is false.
    // A separate step from the wrapper's because it is a separate crate, and
    // a crate no step names is a crate whose tests stop running.
    Step {
        name: "WHP sys tests",
        args: &["test", "--release", "-p", "rusty_box_whp_sys"],
        envs: &[],
        stdout_marker: None,
    },
    // The safe wrapper: the two lifecycle types, the counters and the page
    // arithmetic. Building the probe too, because an example outside the gate
    // is an example that rots.
    Step {
        name: "WHP leaf tests",
        args: &["test", "--release", "-p", "rusty_box_whp"],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "WHP probe builds",
        args: &["check", "--release", "-p", "rusty_box_whp", "--examples"],
        envs: &[],
        stdout_marker: None,
    },
    // The adapter between the machine and the leaf, and the only crate that
    // depends on both. Its state-exchange and time-conversion tests need no
    // hypervisor; the ones that start a machine on hardware skip with a reason
    // when there is none, so this runs everywhere and proves the wiring still
    // compiles even where it cannot be exercised.
    //
    // `--all-targets` because this crate's EXAMPLES are its measurement
    // harnesses, and without it nothing in the suite compiles them: the
    // neighbouring `rusty_box_whp` step checks its own examples, this one did
    // not check these, and deleting the slice census broke five of them where
    // no gate could see it.
    Step {
        name: "WHP engine tests",
        args: &[
            "test",
            "--release",
            "-p",
            "rusty_box_whp_engine",
            "--all-targets",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "decoder tests",
        args: &["test", "--release", "-p", "rusty_box_decoder"],
        envs: &[],
        stdout_marker: None,
    },
    // The symbol engine reads hostile files with readers of its own and may
    // not panic. Its tests run in release, whose test binaries link with
    // unwinding: that is what makes its `#[no_panic]` proofs bite (a panic
    // path reachable from a marked function fails the link).
    Step {
        name: "symbols tests",
        args: &["test", "--release", "-p", "rusty_box_symbols"],
        envs: &[],
        stdout_marker: None,
    },
    // The crate's zero-panic lints are clippy lints, and no other step runs
    // clippy: without this one, an index or an `unwrap` would compile clean.
    // `--features fakes` lints the test doubles other crates link against.
    Step {
        name: "symbols clippy",
        args: &[
            "clippy",
            "--release",
            "-p",
            "rusty_box_symbols",
            "--all-targets",
            "--features",
            "fakes",
            "--no-deps",
            "--",
            "-D",
            "warnings",
        ],
        envs: &[],
        stdout_marker: None,
    },
    // The debugger walks memory a guest controls; its modules deny the
    // panic lints, and this step is what runs them. `-A clippy::all` keeps
    // the rest of the crate to rustc's own warnings: only the walls fail it.
    Step {
        name: "gui clippy",
        args: &[
            "clippy",
            "--release",
            "-p",
            "rusty_box_gui",
            "--lib",
            "--no-deps",
            "--",
            "-A",
            "clippy::all",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "lib tests (std and egui)",
        args: &[
            "test",
            "--release",
            "-p",
            "rusty_box",
            "--features",
            "std,gui-egui",
            "--lib",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "no_std + no_alloc check",
        args: &[
            "check",
            "--release",
            "-p",
            "rusty_box",
            "--no-default-features",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "no_std + alloc check",
        args: &[
            "check",
            "--release",
            "-p",
            "rusty_box",
            "--no-default-features",
            "--features",
            "alloc",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "bare-metal target check",
        args: &[
            "check",
            "--release",
            "-p",
            "rusty_box",
            "--no-default-features",
            "--target",
            "x86_64-unknown-none",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "UEFI example build",
        args: &[
            "build",
            "--release",
            "-p",
            "rusty_box_uefi",
            "--target",
            "x86_64-unknown-uefi",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "wasm target check (lib, alloc)",
        args: &[
            "check",
            "--release",
            "-p",
            "rusty_box",
            "--no-default-features",
            "--features",
            "alloc",
            "--target",
            "wasm32-unknown-unknown",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        // The lib tests reach into the crate's own internals; this compiles
        // and runs the public API the way a consumer writes it, which is the
        // only thing that catches a surface that is correct inside and
        // unusable outside.
        name: "public API examples",
        args: &[
            "test",
            "--release",
            "-p",
            "rusty_box",
            "-p",
            "rusty_box_portable_printer",
            "--features",
            "rusty_box/std",
            "--test",
            "api_examples",
            "--test",
            "hardware_topology",
            "--test",
            "output",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        // Every other `rusty_box` test step is `--lib`, which runs no doc
        // example. A `no_run` example still has to compile, and one that
        // names a path the crate no longer exports fails only here.
        name: "doc examples",
        args: &[
            "test",
            "--release",
            "-p",
            "rusty_box",
            "--features",
            "std,gui-egui",
            "--doc",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        // The doctrine's compile-fail fixtures: each proves a rule by the
        // exact diagnostic that enforces it (R2, R3). The goldens are rustc's
        // rendered output, so they move when the code they quote moves —
        // regenerate with `TRYBUILD=overwrite` once the rule is confirmed to
        // still hold. The registry is `#![cfg(feature = "std")]`, so the
        // feature is named here rather than inherited from the defaults: a
        // default set without it would compile the registry to nothing and
        // pass.
        name: "doctrine compile-fail fixtures",
        args: &[
            "test",
            "--release",
            "-p",
            "rusty_box",
            "--features",
            "std",
            "--test",
            "compile_fail",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        // The GUI's browser front end is the only consumer of several
        // `#[cfg(target_arch = "wasm32")]` code paths, so no other step in
        // this suite compiles them. One such path went stale unnoticed.
        name: "GUI wasm target check",
        args: &[
            "check",
            "--release",
            "-p",
            "rusty_box_gui",
            "--target",
            "wasm32-unknown-unknown",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        // The step above compiles the GUI's LIB for wasm, and `--full`'s
        // release build compiles its BINARY for the host. Neither compiles its
        // test targets, so the fixtures in `app.rs` and `runner.rs` that build
        // a `ResolvedConfig` field by field were free to rot — and did, for two
        // fields, across four sites. `--all-targets` is what sees them.
        name: "GUI host check, tests included",
        args: &["check", "--release", "-p", "rusty_box_gui", "--all-targets"],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        // `guest_trace.rs`, and the runner path that installs its tracer, are
        // compiled only with the `guest-trace` feature, which no other step
        // turns on. This compiles the feature's lib, binary and tests.
        name: "GUI guest-trace check, tests included",
        args: &[
            "check",
            "--release",
            "-p",
            "rusty_box_gui",
            "--features",
            "guest-trace",
            "--all-targets",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        // The tracer's own tests: the flight-recorder dump names the opcodes it
        // recorded, and the default tracer records nothing. The marker is one
        // of them passing, so a filter that stops matching fails the step
        // rather than running nothing.
        name: "GUI guest-trace tests",
        args: &[
            "test",
            "--release",
            "-p",
            "rusty_box_gui",
            "--features",
            "guest-trace",
            "--lib",
            "guest_trace",
        ],
        envs: &[],
        stdout_marker: Some(
            "test guest_trace::tests::flight_dump_names_the_opcodes_it_recorded ... ok",
        ),
    },
    Step {
        name: "all-features check",
        args: &["check", "--release", "-p", "rusty_box", "--all-features"],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        // Every other step passes `--release`, so this is the only one that
        // compiles `#[cfg(debug_assertions)]` code: the debug-only diagnostic
        // counters and the tests that assert on them, all in `rusty_box`.
        // GitHub CI's `cargo test` is a debug build and compiles every such
        // block, so one this suite never compiles is one that fails there.
        // `check` gives the compiler's verdict without building debug
        // binaries; `--all-targets --all-features` reaches every test, example
        // and feature-gated block.
        name: "debug-assertions check (all targets, all features)",
        args: &[
            "check",
            "-p",
            "rusty_box",
            "--all-targets",
            "--all-features",
        ],
        envs: &[],
        stdout_marker: None,
    },
];

const FULL_MATRIX: &[Step] = &[
    Step {
        name: "full test suite (integration included)",
        args: &[
            "test",
            "--release",
            "-p",
            "rusty_box",
            "--features",
            "std,gui-egui",
        ],
        envs: &[],
        stdout_marker: None,
    },
    Step {
        name: "GUI release build",
        args: &["build", "-p", "rusty_box_gui", "--release"],
        envs: &[],
        stdout_marker: None,
    },
];

const DLX_BOOT_GATE: Step = Step {
    name: "DLX Linux headless boot gate",
    args: &[
        "run",
        "--release",
        "-p",
        "rusty_box",
        "--example",
        "dlxlinux",
        "--features",
        "std",
    ],
    envs: &[
        ("RUSTY_BOX_HEADLESS", "1"),
        ("MAX_INSTRUCTIONS", DLX_BOOT_BUDGET),
    ],
    stdout_marker: Some(DLX_LOGIN_MARKER),
};

/// What every step's environment holds of Arm's AARCHMRS.
enum Aarchmrs {
    /// `RUSTY_BOX_AARCHMRS` names this directory, absolute
    /// ([`locate_aarchmrs`]), so that each step's tests find it whatever
    /// their working directory.
    At(PathBuf),
    /// `RUSTY_BOX_AARCHMRS` is withheld (`--skip-aarchmrs`).
    Withheld,
}

impl Aarchmrs {
    /// A `cargo` command in `root`, inheriting this process's environment
    /// but for `RUSTY_BOX_AARCHMRS`, which this decides: every cargo the
    /// gate runs is made here, so that each builds `rusty_box_aarch64` with
    /// the value the others do and its build script reruns for none.
    fn cargo(&self, root: &Path) -> Command {
        let mut command = Command::new("cargo");
        command.current_dir(root);
        match self {
            Self::At(dir) => command.env(AARCHMRS_VAR, dir),
            Self::Withheld => command.env_remove(AARCHMRS_VAR),
        };
        command
    }
}

/// Run `step` by a cargo [`Aarchmrs::cargo`] makes.
fn run_step(root: &Path, step: &Step, aarchmrs: &Aarchmrs) -> Result<(), String> {
    let started = Instant::now();
    println!("==> {}", step.name);

    let mut command = aarchmrs.cargo(root);
    command.args(step.args);
    for (key, value) in step.envs {
        command.env(key, value);
    }

    match step.stdout_marker {
        None => {
            let status = command
                .status()
                .map_err(|err| format!("{}: failed to spawn cargo: {err}", step.name))?;
            if !status.success() {
                return Err(format!("{}: cargo exited with {status}", step.name));
            }
        }
        Some(marker) => {
            command.stdout(Stdio::piped()).stderr(Stdio::inherit());
            let output = command
                .output()
                .map_err(|err| format!("{}: failed to spawn cargo: {err}", step.name))?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            if !output.status.success() {
                let tail: Vec<&str> = stdout.lines().rev().take(20).collect();
                let tail: Vec<&str> = tail.into_iter().rev().collect();
                return Err(format!(
                    "{}: cargo exited with {}\nlast output:\n{}",
                    step.name,
                    output.status,
                    tail.join("\n")
                ));
            }
            if !stdout.contains(marker) {
                let tail: Vec<&str> = stdout.lines().rev().take(20).collect();
                let tail: Vec<&str> = tail.into_iter().rev().collect();
                return Err(format!(
                    "{}: expected marker {marker:?} not found in output\nlast output:\n{}",
                    step.name,
                    tail.join("\n")
                ));
            }
        }
    }

    println!(
        "<== {} ok ({:.1}s)",
        step.name,
        started.elapsed().as_secs_f32()
    );
    Ok(())
}

/// The directory `RUSTY_BOX_AARCHMRS` names, once it is seen to hold the
/// AARCHMRS files the aarch64 conformance tests read. An absolute path is
/// kept as written, so that the steps see the value a shell's own cargo
/// runs see and the build script that reads it reruns for neither; a
/// relative one is this process's working directory's. The steps are given
/// it, so the aarch64 test steps build and run those tests.
fn locate_aarchmrs() -> Result<PathBuf, String> {
    let named = env::var_os(AARCHMRS_VAR)
        .map(PathBuf::from)
        .ok_or_else(|| {
            format!(
                "{AARCHMRS_VAR} is not set: set it to the unpacked AARCHMRS directory (Arm's \
             A-profile machine-readable specification, release 2026-09) so the aarch64 \
             conformance tests run, or pass --skip-aarchmrs"
            )
        })?;
    let dir = if named.is_absolute() {
        named
    } else {
        env::current_dir()
            .map_err(|err| format!("{AARCHMRS_VAR} names a relative path, and the working directory is unknown: {err}"))?
            .join(named)
    };
    for file in AARCHMRS_FILES {
        if !dir.join(file).is_file() {
            return Err(format!(
                "{AARCHMRS_VAR} names {}, which holds no {file}",
                dir.display()
            ));
        }
    }
    Ok(dir)
}

pub fn execute_ci(command: CiCommand) -> Result<(), String> {
    let root = repo_root()?;
    let started = Instant::now();
    let mut ran = 0usize;

    let aarchmrs = if command.skip_aarchmrs {
        Aarchmrs::Withheld
    } else {
        Aarchmrs::At(locate_aarchmrs()?)
    };

    doctrine_ratchets(&root)?;
    ran += 1;

    for step in FOUNDATION_MATRIX {
        run_step(&root, step, &aarchmrs)?;
        ran += 1;
    }
    run_hot_loop_step(&root, &aarchmrs)?;
    ran += 1;
    for step in MATRIX {
        run_step(&root, step, &aarchmrs)?;
        ran += 1;
    }
    if command.full {
        for step in FULL_MATRIX {
            run_step(&root, step, &aarchmrs)?;
            ran += 1;
        }
    }
    if !command.skip_boot {
        run_step(&root, &DLX_BOOT_GATE, &aarchmrs)?;
        ran += 1;
    }

    let skipped = match aarchmrs {
        Aarchmrs::At(_) => "",
        Aarchmrs::Withheld => " (the aarch64 AARCHMRS conformance tests skipped)",
    };
    println!(
        "ci: {ran} steps passed in {:.1}s{skipped}",
        started.elapsed().as_secs_f32()
    );
    Ok(())
}

/// The name the AArch64 hot-loop count runs under, between the AArch64
/// machine's steps and the WHP crates'.
const HOT_LOOP_STEP: &str = "aarch64 hot-loop host instructions";

/// The AArch64 trace loop's host instructions against the committed
/// baseline (`hot_loop`): fails on a rise over the limit, passes with the
/// reason printed where it cannot count. Its build is a cargo
/// [`Aarchmrs::cargo`] makes, as every step's is.
fn run_hot_loop_step(root: &Path, aarchmrs: &Aarchmrs) -> Result<(), String> {
    let started = Instant::now();
    println!("==> {HOT_LOOP_STEP}");
    crate::hot_loop::check(root, aarchmrs.cargo(root))
        .map_err(|err| format!("{HOT_LOOP_STEP}: {err}"))?;
    println!(
        "<== {HOT_LOOP_STEP} ok ({:.1}s)",
        started.elapsed().as_secs_f32()
    );
    Ok(())
}

/// `cargo xtask hot-loop-baseline`.
pub fn execute_hot_loop_baseline() -> Result<(), String> {
    crate::hot_loop::refresh(&repo_root()?)
}

pub fn execute_perf_baseline(_command: PerfBaselineCommand) -> Result<(), String> {
    let root = repo_root()?;

    let rev = {
        let output = Command::new("git")
            .args(["rev-parse", "--short=12", "HEAD"])
            .current_dir(&root)
            .output()
            .map_err(|err| format!("failed to run git rev-parse: {err}"))?;
        if !output.status.success() {
            return Err(format!("git rev-parse exited with {}", output.status));
        }
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };

    let dest_dir = root.join("target").join("perf-baselines").join(&rev);
    std::fs::create_dir_all(&dest_dir)
        .map_err(|err| format!("failed to create {}: {err}", dest_dir.display()))?;
    for bench in PERF_BENCHES {
        let status = Command::new("cargo")
            .args([
                "build",
                "--release",
                "-p",
                bench.package,
                "--example",
                bench.example,
                "--features",
                "std",
            ])
            .current_dir(&root)
            .status()
            .map_err(|err| format!("failed to spawn cargo: {err}"))?;
        if !status.success() {
            return Err(format!("{} build exited with {status}", bench.example));
        }

        let exe = if cfg!(windows) {
            format!("{}.exe", bench.example)
        } else {
            bench.example.to_string()
        };
        let built = root
            .join("target")
            .join("release")
            .join("examples")
            .join(&exe);
        if !built.exists() {
            return Err(format!(
                "built {} not found at {}",
                bench.example,
                built.display()
            ));
        }
        let dest = dest_dir.join(&exe);
        std::fs::copy(&built, &dest).map_err(|err| {
            format!(
                "failed to copy {} to {}: {err}",
                bench.example,
                dest.display()
            )
        })?;
        println!("perf baseline archived: {}", dest.display());
    }

    println!("A/B usage: alternate baseline and candidate binaries >= 10 pairs, compare medians.");
    Ok(())
}

/// A benchmark example `perf-baseline` builds and archives.
struct PerfBench {
    package: &'static str,
    example: &'static str,
}

/// The x86 machine's CPU-core benchmark, and the AArch64 interpreter's
/// loops and boots (`rusty_box_aarch64/examples/perfbench.rs`).
const PERF_BENCHES: &[PerfBench] = &[
    PerfBench {
        package: "rusty_box",
        example: "perfbench",
    },
    PerfBench {
        package: "rusty_box_aarch64",
        example: "aarch64_perfbench",
    },
];

pub fn parse_ci_args(args: &[String]) -> Result<CiCommand, String> {
    let mut command = CiCommand::default();
    for arg in args {
        match arg.as_str() {
            "--full" => command.full = true,
            "--skip-boot" => command.skip_boot = true,
            "--skip-aarchmrs" => command.skip_aarchmrs = true,
            "--help" | "-h" => return Err(ci_usage()),
            other => return Err(format!("unknown ci option {other:?}\n{}", ci_usage())),
        }
    }
    Ok(command)
}

pub fn ci_usage() -> String {
    [
        "usage: cargo xtask ci [--full] [--skip-boot] [--skip-aarchmrs]",
        "  --full           also run the full integration test suite and GUI release build",
        "  --skip-boot      skip the DLX Linux headless boot gate",
        "  --skip-aarchmrs  run without Arm's AARCHMRS, so the aarch64 conformance tests",
        "                   are ignored (otherwise RUSTY_BOX_AARCHMRS must name it)",
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ci_defaults() {
        assert_eq!(parse_ci_args(&[]).unwrap(), CiCommand::default());
    }

    #[test]
    fn parse_ci_flags() {
        let parsed = parse_ci_args(&["--full".into(), "--skip-boot".into()]).unwrap();
        assert_eq!(
            parsed,
            CiCommand {
                full: true,
                skip_boot: true,
                skip_aarchmrs: false,
            }
        );
        let parsed = parse_ci_args(&["--skip-aarchmrs".into()]).unwrap();
        assert_eq!(
            parsed,
            CiCommand {
                full: false,
                skip_boot: false,
                skip_aarchmrs: true,
            }
        );
    }

    /// The gate's own scanners (the ratchet's test-module rule, the literal
    /// stripper) are only as good as their tests, and those run nowhere
    /// unless a step runs them.
    #[test]
    fn the_matrix_runs_the_xtask_tests() {
        let wanted: &[&str] = &["test", "--release", "-p", "xtask"];
        assert!(
            FOUNDATION_MATRIX.iter().any(|step| step.args == wanted),
            "no FOUNDATION_MATRIX step runs `cargo test --release -p xtask`"
        );
    }

    #[test]
    fn parse_ci_rejects_unknown() {
        assert!(parse_ci_args(&["--bogus".into()]).is_err());
    }

    #[test]
    fn a_module_file_declared_under_cfg_test_is_test_code() {
        let source = r#"
pub(crate) mod guest;
#[cfg(test)]
pub(crate) mod fake_windows;
#[cfg(all(test, not(debug_assertions)))]
#[path = "elsewhere.rs"]
mod proofs;
#[cfg(test)]
mod tests {
    mod inline_only;
}
#[cfg(any(test, feature = "fakes"))]
pub mod fakes;
#[cfg(test)]
use std::fmt;
mod production;
"#;
        assert_eq!(
            test_gated_module_files(source),
            [
                DeclaredModule {
                    name: "fake_windows".to_owned(),
                    path: None,
                },
                DeclaredModule {
                    name: "proofs".to_owned(),
                    path: Some("elsewhere.rs".to_owned()),
                },
            ]
        );
    }

    #[test]
    fn a_declared_module_lives_beside_a_mod_rs_and_below_any_other_file() {
        let beside = declared_module_files(std::path::Path::new("src/debugger/mod.rs"), "fake");
        assert_eq!(
            beside,
            [
                PathBuf::from("src/debugger/fake.rs"),
                PathBuf::from("src/debugger/fake/mod.rs")
            ]
        );
        let below = declared_module_files(std::path::Path::new("src/debugger.rs"), "fake");
        assert_eq!(
            below,
            [
                PathBuf::from("src/debugger/fake.rs"),
                PathBuf::from("src/debugger/fake/mod.rs")
            ]
        );
    }

    #[test]
    fn a_character_literal_is_neither_a_brace_nor_a_string() {
        let code = without_literals(r#"if c == '{' || c == '}' || c == '"' { found.expect("x") }"#);
        assert_eq!(code.matches('{').count(), 1);
        assert_eq!(code.matches('}').count(), 1);
        assert!(code.contains("found.expect("));
    }

    #[test]
    fn an_escaped_character_literal_runs_to_its_closing_quote() {
        let code = without_literals(
            r#"match c { '\'' => 1, '\\' => 2, '\u{7D}' => 3, b'{' => 4, _ => v.unwrap() }"#,
        );
        assert_eq!(code.matches('{').count(), 1);
        assert_eq!(code.matches('}').count(), 1);
        assert!(code.contains("v.unwrap()"));
    }

    #[test]
    fn a_lifetime_or_a_label_is_kept() {
        let line = "fn first<'a>(s: &'a [u8], l: &'static str) -> &'a u8 { 'outer: loop { break 'outer; } }";
        assert_eq!(without_literals(line), line);
    }

    #[test]
    fn a_test_module_holding_brace_and_quote_literals_stays_test_code() {
        let source = r##"
fn production(value: Option<u8>) -> u8 {
    value.expect("counted")
}

fn first<'a>(bytes: &'a [u8]) -> &'a u8 {
    bytes.first().unwrap()
}

#[cfg(test)]
mod tests {
    fn closes(c: char) -> bool {
        c == '}'
    }

    fn quotes(c: char) -> bool {
        c == '"' || c == '\'' || c == '\\'
    }

    #[test]
    fn a_test() {
        Some(1).expect("not counted");
    }
}
"##;
        assert_eq!(production_panics(source), 2);
    }

    /// A `//` inside a string is not a comment: the code after it on the
    /// line is counted, and the braces on it are too, so a test module
    /// holding one stays test code to its end.
    #[test]
    fn a_double_slash_in_a_string_is_not_a_comment() {
        let production = r##"
fn production(url: Option<&str>) -> usize {
    "http://example".len() + url.unwrap().len()
}
"##;
        assert_eq!(production_panics(production), 1);

        let tests = r##"
#[cfg(test)]
mod tests {
    fn paths() {
        for refused in ["/", "a//b"] {
            assert!(!refused.is_empty());
        }
    }

    fn after() {
        Some(1).expect("not counted");
    }
}
"##;
        assert_eq!(production_panics(tests), 0);
    }
}
