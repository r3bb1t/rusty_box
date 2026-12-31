//! Alpine Linux booting on both engines, timed the same way.
//!
//! DLX is the workload least suited to a hypervisor: a 1995 guest that reads
//! its disk a sector at a time through a port and clears its screen a byte at a
//! time through the planar VGA aperture, so almost every instruction that
//! matters leaves the hardware. Alpine is the other end of the same axis — it
//! drives the disk with bus-master DMA and spends its time in kernel code
//! rather than in device registers.
//!
//! The point of measuring both is that neither number alone says what this
//! engine costs. This one runs the same ISO on the interpreter and on the
//! hypervisor, from the same BIOS through the same devices, and reports the
//! host time each took to reach each milestone.
//!
//! ```text
//! cargo run --release -p rusty_box_whp_engine --example alpine_bench
//! ALPINE_ISO=/path/to/alpine.iso ALPINE_PATIENCE_SECS=300 …
//! ```

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusty_box::cpu::decoder::features::X86Feature;
use rusty_box::emulator::{
    AtaSlot, BootDevice, BootOrder, DeviceClock, Emulator, EmulatorConfig, Ips, MachineBuilder,
    MemorySize, RunBudget, SliceEngine, StopReason,
};
use rusty_box::params::BxParams;
use rusty_box_whp_engine::{FastMachine, FastMachineFault, StepStop, WhpEngine};

/// The exit code a harness reads as "this host cannot run this".
const SKIPPED: i32 = 77;

/// How much guest time one step is allowed to cover.
const SLICE_TICKS: u64 = 20_000_000;

/// Stack for the thread that builds the machines. An `Emulator` is assembled
/// before it is boxed, and the main thread's stack is not large enough.
const STACK: usize = 64 * 1024 * 1024;

/// What the guest must put on its own screen, in order.
const MILESTONES: &[(&str, &str)] = &[
    ("the BIOS is alive", "BIOS"),
    ("the boot loader has the disk", "ISOLINUX"),
    ("the kernel is up", "login:"),
];

fn patience() -> Duration {
    match std::env::var("ALPINE_PATIENCE_SECS")
        .ok()
        .and_then(|secs| secs.parse().ok())
    {
        Some(secs) => Duration::from_secs(secs),
        None => Duration::from_secs(300),
    }
}

fn workspace_root() -> Option<PathBuf> {
    let mut at: PathBuf = std::env::current_dir().ok()?;
    loop {
        if at.join("Cargo.toml").exists() && at.join("rusty_box").is_dir() {
            return Some(at);
        }
        if !at.pop() {
            return None;
        }
    }
}

/// How far a boot got, and how long each step took.
struct Reached {
    milestones: usize,
    took: Duration,
    at: Vec<Duration>,
    /// How long a processor was waited for before it was given up on. A run
    /// that ends this way produced no measurement at all, so the whole bench
    /// fails on it; an interpreter has no processor to lose and never sets it.
    wedged: Option<Duration>,
}

/// Run one machine to its last milestone, or until patience runs out.
fn boot<E>(machine: &mut Emulator<(), E>, label: &str) -> Reached
where
    E: SliceEngine<()>,
{
    let began = Instant::now();
    let mut reached = 0;
    let mut panicked = false;
    let mut at = Vec::new();
    let limit = patience();
    loop {
        let outcome = match machine.step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(
            SLICE_TICKS,
        ))) {
            Ok(outcome) => outcome,
            Err(error) => {
                eprintln!("  {label}: the run ended with an error: {error}");
                break;
            }
        };
        if let Some(text) = machine.display().text() {
            let screen = text.to_text();
            // Into the same log stream as everything else the machine
            // narrates, so a guest that gave up can be placed in the order of
            // events rather than only at the end of them.
            if !panicked && screen.contains("Kernel panic") {
                panicked = true;
                tracing::info!(target: "vec", "GUEST PANICKED");
            }
            while reached < MILESTONES.len() {
                let (name, needle) = MILESTONES[reached];
                if !screen.contains(needle) {
                    break;
                }
                let elapsed = began.elapsed();
                println!("  {label}: {name} ({:.1}s)", elapsed.as_secs_f64());
                at.push(elapsed);
                reached += 1;
            }
        }
        if reached == MILESTONES.len() {
            break;
        }
        if outcome.is_terminal() {
            eprintln!("  {label}: the guest stopped: {:?}", outcome.stop);
            break;
        }
        if matches!(outcome.stop, StopReason::Halted) && outcome.progress.stalled() {
            eprintln!("  {label}: the guest halted with nothing left to wake it");
            break;
        }
        if began.elapsed() > limit {
            eprintln!("  {label}: gave up after {limit:?}");
            break;
        }
    }
    if reached < MILESTONES.len() {
        // The screen of a boot that did not finish is the whole reason to have
        // run it. Printed on every path that gives up, because the run worth
        // looking at is exactly the one that failed.
        dump(machine, label);
    }
    Reached {
        milestones: reached,
        took: began.elapsed(),
        at,
        wedged: None,
    }
}

/// Run one machine on hardware to its last milestone, or until patience runs
/// out.
///
/// The same loop as [`boot`], in the verbs a fast machine has: a step is a
/// span of the guest's own time rather than a count of instructions, and the
/// screen is read between steps, while the machine is paused.
fn boot_fast(machine: &mut FastMachine<()>, label: &str) -> Reached {
    let began = Instant::now();
    let mut reached = 0;
    let mut panicked = false;
    let mut at = Vec::new();
    let mut wedged = None;
    let limit = patience();
    loop {
        let outcome = match machine.step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(
            SLICE_TICKS,
        ))) {
            Ok(outcome) => outcome,
            Err(FastMachineFault::Wedged { waited }) => {
                println!("RESULT wedged waited={:.1}", waited.as_secs_f64());
                wedged = Some(waited);
                break;
            }
            Err(error) => {
                eprintln!("  {label}: the run ended with an error: {error}");
                break;
            }
        };
        let seen = match fast_screen(machine) {
            Ok(seen) => seen,
            Err(refused) => {
                eprintln!("  {label}: the paused machine could not be read: {refused}");
                break;
            }
        };
        if let Some(screen) = seen {
            if !panicked && screen.contains("Kernel panic") {
                panicked = true;
                tracing::info!(target: "vec", "GUEST PANICKED");
            }
            while reached < MILESTONES.len() {
                let (name, needle) = MILESTONES[reached];
                if !screen.contains(needle) {
                    break;
                }
                let elapsed = began.elapsed();
                println!("  {label}: {name} ({:.1}s)", elapsed.as_secs_f64());
                at.push(elapsed);
                reached += 1;
            }
        }
        if reached == MILESTONES.len() {
            break;
        }
        match outcome.stop {
            StepStop::BudgetSpent => {}
            StepStop::GuestPowerOff => {
                eprintln!("  {label}: the guest turned the machine off");
                break;
            }
            StepStop::CpuShutdown => {
                eprintln!("  {label}: the processor shut down after a triple fault");
                break;
            }
            StepStop::Faulted(fault) => {
                eprintln!("  {label}: a processor could not carry on: {fault}");
                break;
            }
        }
        if began.elapsed() > limit {
            eprintln!("  {label}: gave up after {limit:?}");
            break;
        }
    }
    if reached < MILESTONES.len() {
        fast_dump(machine, label);
    }
    Reached {
        milestones: reached,
        took: began.elapsed(),
        at,
        wedged,
    }
}

/// The guest's text screen as it stands between two steps, or `None` when the
/// display is not in a text mode.
///
/// # Errors
/// Whatever the machine said about being read — it refuses a machine that is
/// not paused.
fn fast_screen(machine: &mut FastMachine<()>) -> Result<Option<String>, FastMachineFault> {
    machine.with_machine(|m| m.display().text().map(|text| text.to_text()))
}

/// What the guest had reached when it stopped.
fn dump<E>(machine: &mut Emulator<(), E>, label: &str)
where
    E: SliceEngine<()>,
{
    println!("\n  {label}: RIP = {:#x}", machine.rip());
    show(machine.display().text().map(|text| text.to_text()), label);
}

/// The same, for a machine on hardware.
fn fast_dump(machine: &mut FastMachine<()>, label: &str) {
    match machine.with_machine(|m| m.rip()) {
        Ok(rip) => println!("\n  {label}: RIP = {rip:#x}"),
        Err(refused) => println!("\n  {label}: RIP unread: {refused}"),
    }
    match fast_screen(machine) {
        Ok(screen) => show(screen, label),
        Err(refused) => println!("  {label}: the screen is unread: {refused}"),
    }
}

/// Print a scraped screen, or say why there is none.
fn show(screen: Option<String>, label: &str) {
    match screen {
        Some(screen) => {
            if screen.trim().is_empty() {
                println!("  {label}: the screen is blank");
            }
            for line in screen.lines() {
                let line = line.trim_end();
                if !line.is_empty() {
                    println!("  | {line}");
                }
            }
        }
        None => println!("  {label}: the display is not in a text mode"),
    }
}

/// `CpuCapabilities::HostShared::narrow` from `rusty_box_gui/src/config.rs`,
/// in effect: drop AVX-512 / AVX when the host cannot carry their XSAVE
/// state, and MONITOR/MWAIT unconditionally.
///
/// Without this the guest enables state the partition cannot hold, and the
/// first write-back of a 64-bit kernel context fails
/// `WHvSetVirtualProcessorRegisters` with `0xC0350005` — measured on an
/// i5-12450H, which has no AVX-512, at `xcr0 = 0xe7`.
fn host_shared(params: BxParams) -> BxParams {
    let reported = core::arch::x86_64::__cpuid_count(0xD, 0);
    let carried = (u64::from(reported.edx) << 32) | u64::from(reported.eax);
    const AVX512_STATE: u64 = (1 << 5) | (1 << 6) | (1 << 7);
    const AVX_STATE: u64 = 1 << 2;
    let mut narrowed = params;
    if carried & AVX512_STATE != AVX512_STATE {
        narrowed = narrowed.excluding(X86Feature::IsaAvx512);
    }
    if carried & AVX_STATE == 0 {
        narrowed = narrowed.excluding(X86Feature::IsaAvx);
    }
    narrowed.excluding(X86Feature::IsaMonitorMwait)
}

/// The machine both arms build, with the device clock said out loud.
///
/// The clock is the only field that differs between them: a machine adopted
/// onto hardware runs its devices on host time, because nothing counts a
/// hardware processor's instructions and a wheel measured in them would never
/// turn. The interpreter keeps its wheel in ticks, which is the unit it
/// retires.
///
/// The processor is the same on both, and it is the caller's to narrow: a
/// benchmark comparing two engines runs one guest, so the interpreter offers
/// exactly the features the hypervisor's partition can carry, or the two arms
/// would be booting different machines.
fn config(clock: DeviceClock, cpu_params: BxParams) -> EmulatorConfig {
    EmulatorConfig {
        memory: MemorySize::bytes(512 * 1024 * 1024),
        memory_block_size: 128 * 1024,
        ips: Ips::new(300_000_000),
        pci_enabled: true,
        cpu_params,
        device_clock: clock,
        ..EmulatorConfig::default()
    }
}

fn builder<'a>(
    clock: DeviceClock,
    cpu_params: BxParams,
    bios: &'a [u8],
    vga: Option<&'a [u8]>,
    iso: &str,
) -> MachineBuilder<'a, ()> {
    let mut builder = MachineBuilder::new(config(clock, cpu_params))
        .bios(bios)
        .boot_order(BootOrder::just(BootDevice::Cdrom))
        .cdrom_file(AtaSlot::SECONDARY_MASTER, iso);
    if let Some(vga) = vga {
        builder = builder.vga_bios(vga);
    }
    builder
}

fn main() -> std::process::ExitCode {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(bench)
        .expect("spawn")
        .join()
        .unwrap_or(std::process::ExitCode::FAILURE)
}

fn bench() -> std::process::ExitCode {
    // Without this nothing the machine narrates is printed, and an
    // investigation reads every count as zero — which looks exactly like a
    // finding and is not one. `RUST_LOG` decides what is listened to; note
    // that this workspace compiles `trace!` and `debug!` out of release
    // builds, so a probe meant to be seen here has to be `info!`.
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_target(true)
        .init();

    let Some(root) = workspace_root() else {
        eprintln!("not inside the workspace");
        return std::process::ExitCode::FAILURE;
    };
    let iso = std::env::var("ALPINE_ISO").unwrap_or_else(|_| {
        root.join("alpine-virt-3.24.1-x86_64.iso")
            .to_string_lossy()
            .into()
    });
    if !Path::new(&iso).exists() {
        eprintln!("no Alpine ISO at {iso}; set ALPINE_ISO");
        return std::process::ExitCode::FAILURE;
    }
    let bios = match std::fs::read(root.join("cpp_orig/bochs/bochs/bios/BIOS-bochs-latest")) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("no BIOS image: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let vga =
        std::fs::read(root.join("cpp_orig/bochs/bochs/bios/VGABIOS-lgpl/VGABIOS-lgpl-latest.bin"))
            .ok();

    println!("Alpine: {iso}\n");

    // One processor for both arms, narrowed once to what this host's XSAVE
    // can carry, so the two boots are of the same machine.
    let topology = match BxParams::default().with_topology(1, 1, 1) {
        Ok(params) => params,
        Err(error) => {
            eprintln!("topology: {error:?}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let cpu_params = host_shared(topology);

    // Either engine alone, because a failure on one is investigated by running
    // that one repeatedly and the other's boot is a minute of waiting each time.
    let only = std::env::var("ALPINE_ENGINE").unwrap_or_default();
    let want_software = only != "whp";
    let want_hardware = only != "interpreter";

    println!("interpreter:");
    let software = if !want_software {
        Reached {
            milestones: 0,
            took: Duration::ZERO,
            at: Vec::new(),
            wedged: None,
        }
    } else {
        let mut machine = match builder(
            DeviceClock::Ticks,
            cpu_params.clone(),
            &bios,
            vga.as_deref(),
            &iso,
        )
        .build()
        {
            Ok(machine) => machine,
            Err(error) => {
                eprintln!("could not assemble the interpreter machine: {error}");
                return std::process::ExitCode::FAILURE;
            }
        };
        boot(&mut machine, "interpreter")
    };

    if !rusty_box_whp::hypervisor_present().unwrap_or(false) {
        println!("\nskipped: this host has no Windows Hypervisor Platform");
        return std::process::ExitCode::from(SKIPPED as u8);
    }

    println!("\nhypervisor:");
    let hardware = if !want_hardware {
        Reached {
            milestones: 0,
            took: Duration::ZERO,
            at: Vec::new(),
            wedged: None,
        }
    } else {
        let assembled = match builder(
            DeviceClock::HostTime,
            cpu_params,
            &bios,
            vga.as_deref(),
            &iso,
        )
        .build_on::<WhpEngine>()
        {
            Ok(machine) => machine,
            Err(error) => {
                eprintln!("could not assemble the hypervisor machine: {error}");
                return std::process::ExitCode::FAILURE;
            }
        };
        let mut machine = match FastMachine::adopt(assembled) {
            Ok(machine) => machine,
            Err(error) => {
                eprintln!("could not adopt the machine onto hardware: {error}");
                return std::process::ExitCode::FAILURE;
            }
        };
        boot_fast(&mut machine, "hypervisor")
    };

    println!(
        "\n{:<14} {:>10} {:>12}",
        "milestone", "interpreter", "hypervisor"
    );
    for (index, (name, _)) in MILESTONES.iter().enumerate() {
        let one = software
            .at
            .get(index)
            .map(|at| format!("{:.1}s", at.as_secs_f64()));
        let two = hardware
            .at
            .get(index)
            .map(|at| format!("{:.1}s", at.as_secs_f64()));
        println!(
            "{name:<14} {:>10} {:>12}",
            one.as_deref().unwrap_or("—"),
            two.as_deref().unwrap_or("—")
        );
    }
    println!(
        "\ninterpreter reached {} of {} in {:.1}s; hypervisor {} of {} in {:.1}s",
        software.milestones,
        MILESTONES.len(),
        software.took.as_secs_f64(),
        hardware.milestones,
        MILESTONES.len(),
        hardware.took.as_secs_f64(),
    );
    if software.milestones == MILESTONES.len() && hardware.milestones == MILESTONES.len() {
        println!(
            "the hypervisor is {:.2}x the interpreter on this boot",
            software.took.as_secs_f64() / hardware.took.as_secs_f64()
        );
    }
    // A boot that ended because its processor never came back is not a slow
    // measurement, it is no measurement — so the bench fails rather than
    // printing a comparison against a number nothing produced.
    match hardware.wedged {
        Some(_) => std::process::ExitCode::FAILURE,
        None => std::process::ExitCode::SUCCESS,
    }
}
