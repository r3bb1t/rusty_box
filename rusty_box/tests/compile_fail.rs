//! The doctrine fixture registry (docs/maintainers/safety-doctrine.md, R9's mechanical half).
//!
//! Each fixture pins a TYPE-LEVEL guarantee: the claim is not that the code is
//! wrong, but that it CANNOT COMPILE — and the .stderr golden records the exact
//! diagnostic a user sees. One fixture per claim; a fixture that proves
//! something weaker than it appears is worse than none (llvmkit's rule).
//!
//! Run: `cargo test -p rusty_box --test compile_fail --features std`
//! Regenerate goldens after a toolchain bump: `TRYBUILD=overwrite cargo test …`
#![cfg(feature = "std")]

#[test]
fn doctrine_fixtures() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/compile_fail/typed_*.rs");
    t.compile_fail("tests/compile_fail/events_*.rs");
    // R3: an ExecCtx cannot be assembled outside the crate — machine parts
    // have no loose currency; the module itself is not reachable.
    t.compile_fail("tests/compile_fail/r3_execctx_is_not_assemblable.rs");
    // R1/R3: supplied storage cannot also be written behind memory caches.
    t.compile_fail("tests/compile_fail/r3_borrowed_backing_cannot_be_reused.rs");
    t.compile_fail("tests/compile_fail/r3_flat_backing_cannot_be_reused.rs");
    t.compile_fail("tests/compile_fail/r3_memory_session_prevents_remap.rs");
    // R3: the parts a machine lends run no processor of their own choosing —
    // one machine's parts cannot be handed another machine's processor.
    t.compile_fail("tests/compile_fail/r3_parts_run_no_foreign_processor.rs");
    // R2: a bare CPU cannot execute an instruction — execution requires the
    // machine context, so "CPU wired to nothing" is unrepresentable.
    t.compile_fail("tests/compile_fail/r2_bare_cpu_cannot_execute.rs");
    // R2: only the interpreter's machine has the shared `Machine` verbs — a
    // machine on another engine (the hypervisor's) cannot be stepped through
    // them, instead of being stepped and refused at run time.
    t.compile_fail("tests/compile_fail/r2_only_the_interpreter_is_a_machine.rs");
}
