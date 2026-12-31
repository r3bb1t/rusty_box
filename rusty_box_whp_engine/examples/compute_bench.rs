//! What each engine costs when the guest touches no device at all.
//!
//! The DLX boot measures the opposite case: a guest that spends almost all of
//! its time in video memory and disk ports, where every access leaves the
//! hardware and the interpreter wins because it never leaves anything. That
//! number says nothing about the case this port's precise API is FOR — a
//! snapshot fuzzer, a lifter's oracle, a stretch of shellcode — where the guest
//! runs code and nothing else.
//!
//! So this runs the same guest on both engines: a counted loop with no memory
//! traffic, no port access and no interrupt, ending in one debug-port write and
//! a halt. Identical instruction counts, so wall time is directly comparable
//! and the ratio is the answer.
//!
//! The two arms are driven by the verbs their machines have. The interpreter is
//! stepped, because a step is what advances it. The hardware guest is let go
//! and watched, because its processor stays inside the partition and a step
//! would end by cancelling the run — timing it by stepping would mean
//! interrupting the uninterrupted execution this exists to time.
//!
//! ```text
//! cargo run --release -p rusty_box_whp_engine --example compute_bench
//! ```

use std::time::{Duration, Instant};

use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::instrumentation::{CpuSetupMode, X86Reg};
use rusty_box::emulator::{
    DeviceClock, Emulator, EmulatorConfig, MemorySize, RunBudget, SliceEngine, StopReason,
};
use rusty_box_whp_engine::{FastMachine, FastMachineFault, WhpEngine};

/// Where the guest's code goes.
const CODE: u64 = 0x1000;

/// Iterations of the counted loop.
///
/// Two instructions an iteration, so the guest retires `2 * ITERATIONS + 3`
/// instructions whichever engine runs it. Large enough that neither engine's
/// start-up cost shows in the ratio, small enough that the interpreter finishes
/// in seconds rather than minutes.
const ITERATIONS: u32 = 50_000_000;

/// Instructions the guest retires: the counter load, the loop body, the port
/// write and the halt.
const INSTRUCTIONS: u64 = 2 * ITERATIONS as u64 + 3;

/// Ticks a single `step` may cover. Large, because this guest has nothing to
/// stop for — the engines decide their own slices underneath.
const SLICE_TICKS: u64 = 50_000_000;

/// How long a run may take before it is called a failure rather than a
/// measurement.
const PATIENCE: Duration = Duration::from_secs(300);

/// How long the hardware arm may wait for its guest before the run is called a
/// failure.
///
/// A hundred million instructions on a real processor is tens of milliseconds.
/// A run still going after thirty seconds is not slow — it is stopped, and its
/// processor is parked on a fault nobody is waiting for.
const HARDWARE_PATIENCE: Duration = Duration::from_secs(30);

/// The guest: count down and halt, touching nothing.
///
/// Real mode with 32-bit operands, so one register holds the whole count:
///
/// ```text
///   66 B9 imm32   mov  ecx, ITERATIONS
///   66 49         dec  ecx
///   75 FC         jnz  -4
///   E6 E9         out  0xE9, al
///   F4            hlt
/// ```
///
/// The `out` is the only instruction that leaves the processor, and it runs
/// once — its job is to prove the guest reached the end rather than stopping
/// somewhere quiet.
fn guest() -> Vec<u8> {
    let n = ITERATIONS.to_le_bytes();
    vec![
        0x66, 0xB9, n[0], n[1], n[2], n[3], // mov ecx, ITERATIONS
        0x66, 0x49, // dec ecx
        0x75, 0xFC, // jnz -4
        0xE6, 0xE9, // out 0xE9, al
        0xF4, // hlt
    ]
}

fn config() -> EmulatorConfig {
    EmulatorConfig {
        memory: MemorySize::bytes(8 * 1024 * 1024),
        // The guest reports that it finished through Bochs's port-0xE9
        // console, so the console is on.
        port_e9_hack: rusty_box::iodev::PortE9Hack::On,
        ..EmulatorConfig::default()
    }
}

/// The same machine, with its devices on the host's clock.
///
/// The one setting a fast machine requires: its guest's processor runs
/// unbounded and nothing counts its instructions, so a device wheel measured
/// in retired instructions would never turn.
fn config_on_host_time() -> EmulatorConfig {
    EmulatorConfig {
        device_clock: DeviceClock::HostTime,
        ..config()
    }
}

/// Run until the guest halts, and report how long that took.
///
/// A halt is the end: this guest halts once, at the end, and an engine that
/// fast-forwards past it would be measuring the machine's idle path rather
/// than the guest's work.
fn time_until_halt<E>(machine: &mut Emulator<(), E>) -> Option<Duration>
where
    E: SliceEngine<()>,
{
    let began = Instant::now();
    loop {
        let outcome = match machine.step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(
            SLICE_TICKS,
        ))) {
            Ok(outcome) => outcome,
            Err(error) => {
                eprintln!("the run ended with an error: {error}");
                return None;
            }
        };
        if matches!(outcome.stop, StopReason::Halted) {
            return Some(began.elapsed());
        }
        if outcome.is_terminal() {
            eprintln!("the guest stopped early: {:?}", outcome.stop);
            return None;
        }
        if began.elapsed() > PATIENCE {
            eprintln!("gave up after {PATIENCE:?}");
            return None;
        }
    }
}

/// Whether the guest actually reached its final port write.
///
/// Without this the benchmark would happily time a guest that faulted into a
/// loop and never finished — fast, and meaningless.
fn reached_the_end<E>(machine: &mut Emulator<(), E>) -> bool
where
    E: SliceEngine<()>,
{
    machine
        .debug_port()
        .is_some_and(|mut port| port.take_output().count() > 0)
}

/// Run the hardware guest until its port write leaves the partition, and
/// report how long that took.
///
/// **Watched rather than stepped, and that is the measurement.** A step ends
/// in a pause, and a pause cancels the run and re-enters it — so timing this
/// guest by stepping would mean cancelling the very stretch of uninterrupted
/// execution the benchmark exists to time, once per step. The guest is let go
/// instead, and its progress is read from the exit census, which is answered
/// from shared counters and disturbs no processor.
///
/// The port exit is the signal because this guest takes exactly one: it runs
/// in a bare machine with no BIOS and no device initialisation, so the `out`
/// that ends it is the only instruction in the whole guest that leaves the
/// hardware. The halt after it produces no exit at all — under the
/// hypervisor's own local APIC the processor parks inside the run — so the
/// port write is also the last thing that will ever be heard from it.
fn time_until_the_port_write(machine: &mut FastMachine<()>) -> Option<Duration> {
    match machine.resume() {
        Ok(()) => {}
        Err(error) => {
            eprintln!("the guest would not start: {error}");
            return None;
        }
    }
    let began = Instant::now();
    let took = loop {
        if machine.engine_census().exits.port > 0 {
            break Some(began.elapsed());
        }
        if began.elapsed() > HARDWARE_PATIENCE {
            eprintln!("gave up after {HARDWARE_PATIENCE:?}");
            break None;
        }
        std::thread::yield_now();
    };
    match machine.pause() {
        Ok(()) => took,
        Err(FastMachineFault::Wedged { waited }) => {
            println!("RESULT wedged waited={:.1}", waited.as_secs_f64());
            None
        }
        Err(error) => {
            eprintln!("the guest would not stop: {error}");
            None
        }
    }
}

fn rate(instructions: u64, took: Duration) -> f64 {
    instructions as f64 / took.as_secs_f64() / 1_000_000.0
}

/// Stack for the thread that builds the machines.
///
/// An `Emulator` is ~1.4 MB and is assembled before it is boxed, so it is built
/// on the stack of whichever thread builds it. The main thread's is not large
/// enough, and the failure is a silent overflow rather than an error.
const STACK: usize = 64 * 1024 * 1024;

fn main() -> std::process::ExitCode {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(bench)
        .expect("spawn")
        .join()
        .unwrap_or(std::process::ExitCode::FAILURE)
}

fn bench() -> std::process::ExitCode {
    let code = guest();
    println!("guest: {ITERATIONS} iterations, {INSTRUCTIONS} instructions, no device access\n");

    let interpreter = {
        let mut machine = match Emulator::<()>::new_with_mode(config(), CpuSetupMode::RealMode) {
            Ok(machine) => machine,
            Err(error) => {
                eprintln!("could not build the interpreter machine: {error}");
                return std::process::ExitCode::FAILURE;
            }
        };
        if machine.mem_write(BxPhyAddress::new(CODE), &code).is_err() {
            eprintln!("could not load the guest");
            return std::process::ExitCode::FAILURE;
        }
        machine.reg_write(X86Reg::Rip, CODE);
        let took = time_until_halt(&mut machine);
        match (took, reached_the_end(&mut machine)) {
            (Some(took), true) => took,
            (_, false) => {
                eprintln!("the interpreter's guest never reached its port write");
                return std::process::ExitCode::FAILURE;
            }
            (None, _) => return std::process::ExitCode::FAILURE,
        }
    };
    println!(
        "interpreter: {:>8.2}s   {:>8.1} M instructions/s",
        interpreter.as_secs_f64(),
        rate(INSTRUCTIONS, interpreter)
    );

    if !rusty_box_whp::hypervisor_present().unwrap_or(false) {
        println!("\nskipped: this host has no Windows Hypervisor Platform");
        return std::process::ExitCode::SUCCESS;
    }

    let hardware = {
        let mut assembled = match Emulator::<(), WhpEngine>::with_engine(
            config_on_host_time(),
            CpuSetupMode::RealMode,
        ) {
            Ok(machine) => machine,
            Err(error) => {
                eprintln!("could not build the hypervisor machine: {error}");
                return std::process::ExitCode::FAILURE;
            }
        };
        if assembled.mem_write(BxPhyAddress::new(CODE), &code).is_err() {
            eprintln!("could not load the guest");
            return std::process::ExitCode::FAILURE;
        }
        assembled.reg_write(X86Reg::Rip, CODE);
        // Loaded and pointed at the code before adoption, which installs the
        // machine's processor in the partition before its first entry — so
        // the guest starts here rather than at the platform's reset vector.
        let mut machine = match FastMachine::adopt(assembled) {
            Ok(machine) => machine,
            Err(error) => {
                eprintln!("could not adopt the machine onto hardware: {error}");
                return std::process::ExitCode::FAILURE;
            }
        };
        let took = time_until_the_port_write(&mut machine);
        let arrived = match machine.with_machine(reached_the_end) {
            Ok(arrived) => arrived,
            Err(refused) => {
                eprintln!("the paused machine could not be read: {refused}");
                return std::process::ExitCode::FAILURE;
            }
        };
        match (took, arrived) {
            (Some(took), true) => took,
            (_, false) => {
                eprintln!("the hypervisor's guest never reached its port write");
                return std::process::ExitCode::FAILURE;
            }
            (None, _) => return std::process::ExitCode::FAILURE,
        }
    };
    println!(
        "hypervisor:  {:>8.2}s   {:>8.1} M instructions/s",
        hardware.as_secs_f64(),
        rate(INSTRUCTIONS, hardware)
    );

    println!(
        "\nthe hypervisor is {:.1}x the interpreter on a guest that touches no device",
        interpreter.as_secs_f64() / hardware.as_secs_f64()
    );
    std::process::ExitCode::SUCCESS
}
