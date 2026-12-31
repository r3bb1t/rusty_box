use crate::args::{Args, BootDevice, DisplayBackend, LogLevel};
use crate::config::{DiskMode, Engine, MachineConfig, PcConfig, ResolvedConfig};
#[cfg(all(
    not(feature = "guest-trace"),
    feature = "hv-whp",
    windows,
    feature = "gui-egui"
))]
use crate::debugger::{
    control::BetweenRuns,
    serve::{MachineAfter, perform},
};
#[cfg(feature = "gui-egui")]
use crate::debugger::{
    control::{AfterRun, Passing, RunControl, RunStart},
    serve::{Next, Stepping, apply_breakpoints, owners_stop, serve},
};
use crate::error::{MediaKind, RunError};

/// What pauses, steps and ends a run from outside it: the shell's run
/// control. A build without the shell has none, and there this type has no
/// values, so every run is one nobody can pause.
#[cfg(feature = "gui-egui")]
type RunLink = Arc<RunControl>;
#[cfg(not(feature = "gui-egui"))]
type RunLink = core::convert::Infallible;

/// The stop flag `link` raises.
fn stop_flag_of(link: &RunLink) -> Arc<AtomicBool> {
    #[cfg(feature = "gui-egui")]
    {
        Arc::clone(link.stop_flag())
    }
    #[cfg(not(feature = "gui-egui"))]
    {
        match *link {}
    }
}
// Named only where the hypervisor engine forces it; the interpreter path
// reaches the same narrowing through a method call and needs no name.
#[cfg(feature = "gui-egui")]
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(feature = "gui-egui")]
use std::sync::{Mutex, mpsc};

use rusty_box::cpu::Instrumentation;
#[cfg(all(not(feature = "guest-trace"), feature = "hv-whp", windows))]
use rusty_box::emulator::RunBudget;
use rusty_box::emulator::{
    AtaSlot, BootDevice as GuestBootDevice, BootOrder, DeviceClock,
    DiskGeometry as GuestDiskGeometry, Emulator, EmulatorConfig, Ips, Journal, MachineBuilder,
    MemorySize, SliceEngine, VolatileDisk,
};
#[cfg(feature = "gui-egui")]
use rusty_box::gui::{BridgeGui, shared_display::SharedDisplay};
use rusty_box::gui::{BxGui, NoGui, TermGui};
use rusty_box::params::BxParams;
#[cfg(all(not(feature = "guest-trace"), feature = "hv-whp", windows))]
use rusty_box_whp_engine::{FastMachine, FastMachineFault, StepStop, WhpEngine};

#[cfg(all(not(feature = "guest-trace"), feature = "hv-whp", windows))]
use crate::config::CpuCapabilities;

/// What a run amounted to, once it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunSummary {
    /// Guest instructions the boot processor retired, when the engine that ran
    /// the guest counts them.
    ///
    /// `None` for a machine on the hypervisor: a processor there retires
    /// instructions the host never tallies, and an approximate count would be
    /// indistinguishable from a real one.
    pub instructions_executed: Option<u64>,
}

/// What one run leaves when its machine is done: its summary, and the
/// volatile disk the machine ran on, journal and all, for the machine a
/// restart builds next. `None` when the disk is not volatile.
#[derive(Debug)]
struct RunEnd {
    summary: RunSummary,
    volatile_disk: Option<VolatileDisk>,
}

/// The volatile disk in `slot`, taken back from a machine whose run is over.
fn take_back<T, E>(emu: &mut Emulator<T, E>, slot: Option<AtaSlot>) -> Option<VolatileDisk>
where
    T: Instrumentation,
    E: SliceEngine<T>,
{
    slot.and_then(|slot| emu.take_volatile_disk(slot))
}

/// The stack a thread that runs a machine is given: each VM's thread the
/// shell's launcher spawns, and the thread `main` runs a machine on without
/// the shell.
pub const EMULATOR_STACK_BYTES: usize = 1500 * 1024 * 1024;

pub fn run(args: Args) -> Result<RunSummary, RunError> {
    let config = crate::config::load_config(&args)?;
    #[cfg(all(feature = "gui-egui", not(target_os = "android")))]
    if config.display == DisplayBackend::Egui {
        return run_shell(Some(LaunchVm::from_args(&args, config)));
    }
    run_resolved(config)
}

pub fn run_resolved(config: ResolvedConfig) -> Result<RunSummary, RunError> {
    let console = match config.display {
        DisplayBackend::Headless => Console::Headless,
        DisplayBackend::Terminal => Console::Terminal,
        #[cfg(all(feature = "gui-egui", not(target_os = "android")))]
        DisplayBackend::Egui => {
            return run_shell(Some(LaunchVm {
                name: "Command line".to_owned(),
                config,
                source: LaunchSource::Flags,
            }));
        }
        #[cfg(all(feature = "gui-egui", target_os = "android"))]
        DisplayBackend::Egui => return run_egui(config),
    };
    init_tracing(config.log_level);
    match config.machine {
        MachineConfig::Pc(pc) => match console {
            Console::Headless => run_with_gui(pc, NoGui::new(), None, true),
            Console::Terminal => run_with_gui(pc, TermGui::new(), None, true),
        },
        MachineConfig::ArmVirt(virt) => crate::virt_runner::run_on_console(virt, console),
    }
}

/// Where a run without the shell shows its guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Console {
    /// Nowhere but the guest's serial output on stdout.
    Headless,
    /// This terminal, which takes the guest's console and sends it keys.
    Terminal,
}

pub(crate) fn create_configured_disk_images(
    config: &PcConfig,
) -> Result<Option<crate::args::DiskGeometry>, RunError> {
    if let Some(disk) = &config.disk {
        if let Some(creation) = &disk.creation {
            match crate::disk_images::provision_startup_disk(creation, disk.source.selection())? {
                crate::disk_images::DiskProvisionOutcome::Created(created) => {
                    tracing::info!(
                        "startup disk: created {} ({} bytes)",
                        created.path.display(),
                        created.bytes
                    );
                }
                crate::disk_images::DiskProvisionOutcome::Reused { path, capacity } => {
                    tracing::info!(
                        "startup disk: reusing existing image {} ({} bytes)",
                        path.display(),
                        capacity.bytes(),
                    );
                    if disk.geometry_override().is_none() {
                        return crate::config::geometry_for_disk_capacity(&path, capacity)
                            .map(Some);
                    }
                }
            }
        }
    }
    Ok(None)
}

/// Human-readable summary of what launching this config will do to the startup
/// disk, or `None` when there is no startup image to provision. Used to warn the
/// user before a potentially slow flat-file allocation.
#[cfg(feature = "gui-egui")]
pub(crate) fn startup_disk_action(config: &PcConfig) -> Option<String> {
    let creation = config.disk.as_ref()?.creation.as_ref()?;
    let allocation = match creation.format {
        crate::config::DiskFormatName::Raw => " Allocating the flat file can take a while.",
        crate::config::DiskFormatName::Qcow2 => "",
    };
    if creation.overwrite {
        Some(format!(
            "Recreating disk image {} ({}) — overwrite is on, so any existing data is discarded.{allocation}",
            creation.path.display(),
            creation.size.display()
        ))
    } else if creation.path.exists() {
        None // reusing an existing image is instant; no warning needed
    } else {
        Some(format!(
            "Creating disk image {} ({}).{allocation}",
            creation.path.display(),
            creation.size.display()
        ))
    }
}

/// Checks the media files `config` names and, when `create_startup_disks`,
/// provisions its startup disk. Every file this call does not create — the
/// CD-ROM, and a disk that is not created here — is checked first, so a
/// power-on refused for a missing one leaves an `overwrite` disk as it was.
fn prepare_configured_media_files(
    config: &PcConfig,
    create_startup_disks: bool,
) -> Result<Option<crate::args::DiskGeometry>, RunError> {
    let creates_disk = create_startup_disks
        && config
            .disk
            .as_ref()
            .is_some_and(|disk| disk.creation.is_some());
    if let Some(cdrom) = &config.cdrom {
        verify_media_file(MediaKind::Cdrom, &cdrom.path)?;
    }
    if let (Some(disk), false) = (&config.disk, creates_disk) {
        verify_media_file(MediaKind::Disk, &disk.path)?;
    }
    let reused_geometry = if create_startup_disks {
        create_configured_disk_images(config)?
    } else {
        None
    };
    if let (Some(disk), true) = (&config.disk, creates_disk) {
        verify_media_file(MediaKind::Disk, &disk.path)?;
    }
    Ok(reused_geometry)
}

/// Prepares `config` and runs it on `gui` in one step, provisioning its
/// startup disk when `create_startup_disks`: the headless and terminal runs,
/// which provision the disk at every run.
fn run_with_gui<G>(
    config: PcConfig,
    gui: G,
    control: Option<RunLink>,
    create_startup_disks: bool,
) -> Result<RunSummary, RunError>
where
    G: BxGui + 'static,
{
    let epoch = power_on_epoch(&config)?;
    let prepared = prepare_run(config, create_startup_disks, epoch)?;
    // One run is the whole power-on here, so its volatile disk, and the
    // guest's writes with it, end with it.
    run_prepared(prepared, gui, control, None).map(|end| end.summary)
}

fn power_on_epoch(config: &PcConfig) -> Result<rusty_box::RtcEpoch, RunError> {
    if config.rtc_from_host {
        Ok(rusty_box::RtcEpoch::from_host()?)
    } else {
        Ok(rusty_box::RtcEpoch::DEFAULT)
    }
}

/// A run's inputs, read and checked, with its startup disk provisioned.
/// Everything a configuration is refused for before its disk is touched is
/// refused before one of these exists.
struct PreparedRun {
    config: PcConfig,
    epoch: rusty_box::RtcEpoch,
    bios_data: Vec<u8>,
    vga_data: Option<Vec<u8>>,
    slots: MediaSlots,
}

/// Reads and checks `config`'s files and, when `create_startup_disks`,
/// provisions its startup disk — last, so a configuration refused here for
/// an engine this build lacks, a blank or unreadable BIOS or a media slot
/// that does not resolve has erased nothing.
fn prepare_run(
    mut config: PcConfig,
    create_startup_disks: bool,
    epoch: rusty_box::RtcEpoch,
) -> Result<PreparedRun, RunError> {
    // A build without the hypervisor path cannot honour the `whp` engine,
    // wherever it was chosen — `--engine`, a VM file's `emulator.engine`, or
    // the shell's Engine setting. It refuses before reading or creating
    // anything, for the reason a host without the platform is refused in
    // `run_prepared`: a run that silently went to the interpreter under the
    // hypervisor's name is a measurement nobody can trust.
    #[cfg(not(all(not(feature = "guest-trace"), feature = "hv-whp", windows)))]
    if config.engine == Engine::Whp {
        return Err(RunError::NoHypervisorEngine);
    }

    // A blank BIOS path names no file: the blank "New VM" powered on as it
    // is. It is refused as the missing setting it is, before a read that
    // could only report an empty path.
    if config.bios.as_os_str().is_empty() {
        return Err(RunError::MissingBios);
    }
    let bios_data = read_required_file(MediaKind::Bios, &config.bios)?;
    let vga_data = match &config.vga_bios {
        Some(path) => Some(read_vga_bios_file(path)?),
        None => None,
    };
    let slots = resolve_media_slots(&config)?;
    let reused_geometry = prepare_configured_media_files(&config, create_startup_disks)?;
    if let (Some(disk), Some(geometry)) = (&mut config.disk, reused_geometry) {
        disk.geometry = geometry;
    }

    Ok(PreparedRun {
        config,
        epoch,
        bios_data,
        vga_data,
        slots,
    })
}

/// Builds the machine `prepared` describes and runs it on `gui` until it
/// stops, or until `control` ends the run; `control` also pauses it. A
/// volatile disk is the one `carried` holds when a run before this one handed
/// it on, else a new one; either way it is handed back at the end.
fn run_prepared<G>(
    prepared: PreparedRun,
    gui: G,
    control: Option<RunLink>,
    carried: Option<VolatileDisk>,
) -> Result<RunEnd, RunError>
where
    G: BxGui + 'static,
{
    let PreparedRun {
        config,
        epoch,
        bios_data,
        vga_data,
        slots,
    } = prepared;

    let emulator_config = EmulatorConfig {
        // The GUI exposes both sizes, so a configuration that asks for a
        // guest larger than its host backing gets the overflow file it asked
        // for rather than one it forgot to decline.
        memory: MemorySize::partially_resident(
            mib_to_bytes("memory_mib", config.memory_mib)?,
            mib_to_bytes("host_memory_mib", config.host_memory_mib)?,
        ),
        memory_block_size: kib_to_bytes("memory_block_kib", config.memory_block_kib)?,
        ips: Ips::new(config.ips),
        pci_enabled: config.pci,
        pci_vga: config.pci_vga,
        sync_slowdown: config.sync_slowdown,
        smp_quantum: config.smp_quantum,
        cpuid_freq: config.cpuid_freq,
        port_e9_hack: config.port_e9_hack,
        cpu_params: cpu_params_for_engine(&config),
        // The engine decides who turns the device wheel, so it decides which
        // clock the wheel runs on.
        device_clock: device_clock_for(config.engine),
        ..EmulatorConfig::default()
    }
    .with_rtc_epoch(epoch);

    let mut builder = MachineBuilder::new(emulator_config)
        .gui(gui)
        .bios(&bios_data)
        .boot_order(boot_sequence(&config.boot_order));
    if let Some(data) = &vga_data {
        builder = builder.vga_bios(data);
    }
    // The slot whose volatile disk is handed back when the run is over.
    let volatile_slot = config
        .disk
        .as_ref()
        .filter(|disk| matches!(disk.mode, DiskMode::Volatile { .. }))
        .and(slots.disk);
    if let (Some(disk), Some(slot)) = (&config.disk, slots.disk) {
        let geometry = GuestDiskGeometry::decode(rusty_box::emulator::EncodedChs {
            cylinders: disk.geometry.cylinders,
            heads: disk.geometry.heads,
            sectors_per_track: disk.geometry.sectors_per_track,
        })
        .map_err(RunError::GuestDiskGeometry)?;
        let path = path_to_str(&disk.path)?;
        use rusty_box_bximage::disk::DiskAccess as ImageAccess;
        use rusty_box_bximage::files::{self, FileImage};
        let image_error = |source| RunError::DiskImage {
            path: disk.path.clone(),
            source,
        };
        builder = match &disk.mode {
            DiskMode::Flat => match &disk.source.snapshot {
                Some(snapshot) => {
                    let image = rusty_box_bximage::disk::Attachment::own_read_only(
                        snapshot.open_reader(&disk.path)?,
                    );
                    builder.disk_image(slot, image, geometry)
                }
                None => match files::open_as(
                    &disk.path,
                    ImageAccess::ReadWrite,
                    disk.attachment_selection(),
                )
                .map_err(image_error)?
                {
                    FileImage::Raw(file) => builder.raw_disk_file(slot, file, path, geometry),
                    FileImage::Qcow2(image) => builder.disk_image(slot, image, geometry),
                },
            },
            DiskMode::Volatile { journal } => {
                let volatile = match carried {
                    Some(volatile) => volatile,
                    None => {
                        let journal = journal_for(journal.as_deref());
                        match &disk.source.snapshot {
                            Some(snapshot) => {
                                let key = snapshot.key().map_err(RunError::SnapshotSelector)?;
                                VolatileDisk::open_snapshot_generation(
                                    path,
                                    &journal,
                                    key,
                                    snapshot.generation()?,
                                )
                            }
                            None => VolatileDisk::open_as(path, &journal, disk.source.selection()),
                        }?
                    }
                };
                builder.volatile_disk(slot, volatile, geometry)
            }
        };
    }
    if let (Some(cdrom), Some(slot)) = (&config.cdrom, slots.cdrom) {
        builder = builder.cdrom_file(slot, path_to_str(&cdrom.path)?);
    }

    // The hypervisor engine, when this build has it and the caller asked.
    //
    // Returns from here rather than falling through, because the two paths
    // differ in how the guest is advanced, not only in the machine's type: a
    // machine on the hypervisor is stepped by `FastMachine` from this thread,
    // while an interpreter machine runs `run_interactive`'s own loop. What
    // they share is the arranging done before either, in `arrange_for_boot`.
    #[cfg(all(not(feature = "guest-trace"), feature = "hv-whp", windows))]
    if config.engine == Engine::Whp {
        // Asked for and absent is a refusal, not a silent fall back to the
        // interpreter: a caller who chose an engine wants to know it did not
        // get it, and a boot that quietly ran somewhere else is a measurement
        // nobody can trust.
        if !rusty_box_whp_engine::hypervisor_present().unwrap_or(false) {
            return Err(RunError::NoHypervisor);
        }
        let emu = builder.build_on::<WhpEngine>()?;
        return drive_on_the_hypervisor(emu, &config, control, volatile_slot);
    }

    #[cfg(not(feature = "guest-trace"))]
    let emu = builder.build()?;
    // Diagnostic build: run the CPU with the guest-death tracer installed.
    // Single-CPU only — one tracer instance cannot be shared between processors.
    #[cfg(feature = "guest-trace")]
    let emu = {
        let trace_log = crate::guest_trace::GuestTracer::default_log_path();
        let tracer = crate::guest_trace::GuestTracer::create(&trace_log).map_err(|source| {
            RunError::FileRead {
                kind: MediaKind::TraceLog,
                path: PathBuf::from(&trace_log),
                source,
            }
        })?;
        tracing::info!("guest-trace: recording guest evidence to {trace_log}");
        builder.tracer(tracer).build()?
    };

    drive(emu, &config, control, volatile_slot)
}

/// Everything a built machine needs arranged before it runs, whichever engine
/// runs it.
///
/// One function for both drive paths (R5): the front end's stop control, its
/// pre-boot video mode and its boot keystroke are wired here or nowhere, so
/// none of them can work on one engine and quietly not on the other.
fn arrange_for_boot<T, E>(
    emu: &mut Emulator<T, E>,
    config: &PcConfig,
    stop_flag: Option<Arc<AtomicBool>>,
) where
    T: Instrumentation,
    E: SliceEngine<T>,
{
    emu.mirror_console_to_stdout();
    if let Some(stop_flag) = stop_flag {
        emu.set_stop_flag(stop_flag);
    }
    // Apply the pre-boot VBE mode: raises the DISPI caps so the guest may
    // select this resolution. A later guest-triggered reset leaves them, as
    // Bochs's VGA reset leaves its VBE registers.
    if let Some(mode) = config.vga_mode {
        emu.display()
            .set_preferred_mode(mode.width, mode.height, mode.bpp);
    }
    if should_prequeue_boot_enter(&config.boot_order) {
        // The keystroke a CD-ROM boot loader's prompt waits for. A refused
        // keystroke is a boot that sits at that prompt, so it is said rather
        // than assumed.
        if !emu.keyboard().type_text("\n").is_complete() {
            tracing::warn!(
                "the boot keystroke was not accepted; the boot prompt may wait for a key"
            );
        }
    }
}

/// Only the frontend owns the live presentation clock and pacing policy.
/// Each resume starts a new sample interval, excluding time spent paused.
fn presentation_clock()
-> impl FnMut(std::time::Duration, std::time::Duration) -> std::time::Duration {
    let start = std::time::Instant::now();
    move |_, delay| {
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        start.elapsed()
    }
}

/// Report the latest ATA disk failure with the guest slot that raised it.
fn report_pc_disk_error<T: Instrumentation, E: SliceEngine<T>>(emu: &mut Emulator<T, E>) {
    for slot in [
        AtaSlot::PRIMARY_MASTER,
        AtaSlot::PRIMARY_SLAVE,
        AtaSlot::SECONDARY_MASTER,
        AtaSlot::SECONDARY_SLAVE,
    ] {
        if let Some(error) = emu.take_disk_error(slot) {
            tracing::warn!(?slot, "guest ATA transfer failed: {error}");
        }
    }
}

/// Bring a built machine up and run it on the interpreter's own loop.
///
/// Generic over the engine because `run_interactive` is: any engine that runs
/// the machine in slices is driven this way. A machine on the hypervisor is
/// not — see [`drive_on_the_hypervisor`]. Generic over the tracer too, so the
/// `guest-trace` build's traced machine runs the same way.
fn drive<T, E>(
    mut emu: Box<Emulator<T, E>>,
    config: &PcConfig,
    control: Option<RunLink>,
    volatile_slot: Option<AtaSlot>,
) -> Result<RunEnd, RunError>
where
    T: Instrumentation,
    E: SliceEngine<T>,
{
    arrange_for_boot(emu.as_mut(), config, control.as_ref().map(stop_flag_of));
    // A run nobody can pause runs to its end in one call.
    let Some(control) = control else {
        let result = emu.run_interactive_with_clock(config.max_instructions, presentation_clock());
        report_pc_disk_error(emu.as_mut());
        let instructions_executed = result?;
        return Ok(RunEnd {
            summary: RunSummary {
                instructions_executed: Some(instructions_executed),
            },
            volatile_disk: take_back(emu.as_mut(), volatile_slot),
        });
    };
    drive_served(emu, config, control, volatile_slot)
}

/// `drive` for a run the shell can pause: `run_interactive` returns whenever
/// the stop flag rises; the machine is still whole then, and runs on from
/// where it stood when called again (emulator/tests.rs: a paused machine is
/// not a switched-off one).
#[cfg(feature = "gui-egui")]
fn drive_served<T, E>(
    mut emu: Box<Emulator<T, E>>,
    config: &PcConfig,
    control: RunLink,
    volatile_slot: Option<AtaSlot>,
) -> Result<RunEnd, RunError>
where
    T: Instrumentation,
    E: SliceEngine<T>,
{
    let mut retired = 0u64;
    // The shell's breakpoints outlive a run; each run's machine is given them.
    apply_breakpoints(emu.as_mut(), &control, &control.breakpoints());
    while retired < config.max_instructions {
        let left = config.max_instructions - retired;
        retired =
            retired.saturating_add(emu.run_interactive_with_clock(left, presentation_clock())?);
        // A processor that stopped at a breakpoint pauses the run on it,
        // unless the breakpoint is a program's line and that program is not
        // loaded where it stopped: the run goes on through it, serving what
        // was asked.
        let after = match emu.stopped_at_breakpoint() {
            Some(hit) if !owners_stop(emu.as_mut(), &control, &hit) => {
                match control.after_passing(emu.power().state().into()) {
                    Passing::RunOn => continue,
                    Passing::Then(after) => after,
                }
            }
            Some(hit) => {
                control.stopped_at_breakpoint(hit);
                control.after_run(emu.power().state().into())
            }
            None => control.after_run(emu.power().state().into()),
        };
        match after {
            AfterRun::End => break,
            AfterRun::Serve => {
                let served = serve(emu.as_mut(), &control, Stepping::Instructions)?;
                retired = retired.saturating_add(served.retired);
                match served.next {
                    Next::Resume => {}
                    Next::End => break,
                }
            }
        }
    }
    report_pc_disk_error(emu.as_mut());
    Ok(RunEnd {
        summary: RunSummary {
            instructions_executed: Some(retired),
        },
        volatile_disk: take_back(emu.as_mut(), volatile_slot),
    })
}

/// Without the shell there is no run control, so no run gets here.
#[cfg(not(feature = "gui-egui"))]
fn drive_served<T, E>(
    _emu: Box<Emulator<T, E>>,
    _config: &PcConfig,
    control: RunLink,
    _volatile_slot: Option<AtaSlot>,
) -> Result<RunEnd, RunError>
where
    T: Instrumentation,
    E: SliceEngine<T>,
{
    match control {}
}

/// How much guest time one hypervisor step covers, in milliseconds at the
/// machine's own instruction rate.
///
/// The step is the latency ceiling for every host action: "Power Off",
/// "Reset" and a keystroke are all seen between steps, because nothing inside
/// one looks at the stop flag or the input queue. Ten milliseconds is under
/// what a person notices on a key and a quarter of the 40 ms VGA refresh
/// period, so a frame is drawn from a machine that paused at most one step
/// ago. Shorter would buy nothing visible and cost a park and a resume per
/// step — measured at 0.06 to 0.24 ms each in `FastMachine::step` — which at
/// a hundred steps a second is one or two percent of the guest's time and at
/// a thousand would be a fifth of it.
#[cfg(all(not(feature = "guest-trace"), feature = "hv-whp", windows))]
const HYPERVISOR_STEP_MILLIS: u64 = 10;

/// How often the front end is redrawn: the 25 frames a second of Bochs's VGA
/// update timer (vga.cc `vga_update_interval`), which `run_interactive` also
/// keeps.
#[cfg(all(not(feature = "guest-trace"), feature = "hv-whp", windows))]
const FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(40);

/// Drive a machine that runs its guest on the hypervisor.
///
/// Separate from [`drive`] rather than a branch inside it: a hypervisor
/// machine is advanced by `FastMachine::step`, which owns the vCPU thread and
/// the device wheel, while an interpreter machine is advanced by
/// `run_interactive`'s own loop. The two share their setup — the stop flag,
/// the pre-boot video mode, the queued boot key, in [`arrange_for_boot`] — and
/// nothing else.
///
/// What `run_interactive` does inside its loop is done here between steps,
/// while the machine is paused: host input is pumped into the devices, the
/// guest's console output is handed on, and the front end is redrawn. The
/// stop flag is read between steps too, which is what makes the step length
/// the front end's latency — see [`HYPERVISOR_STEP_MILLIS`].
#[cfg(all(not(feature = "guest-trace"), feature = "hv-whp", windows))]
fn drive_on_the_hypervisor(
    mut emu: Box<Emulator<(), WhpEngine>>,
    config: &PcConfig,
    control: Option<RunLink>,
    volatile_slot: Option<AtaSlot>,
) -> Result<RunEnd, RunError> {
    // Refused, not approximated: nothing on the hypervisor counts the guest's
    // instructions, so a limit in them would end the run at a guess, and a
    // caller who asked for a limit wants to know it did not get one.
    if config.max_instructions != u64::MAX {
        return Err(RunError::InstructionBudgetOnHypervisor {
            max_instructions: config.max_instructions,
        });
    }
    // This loop is what reads the flag, so a run given none gets one nobody
    // will raise rather than a branch on every step.
    let stop_flag = control
        .as_ref()
        .map_or_else(|| Arc::new(AtomicBool::new(false)), stop_flag_of);
    arrange_for_boot(emu.as_mut(), config, Some(Arc::clone(&stop_flag)));
    let step = RunBudget::Ticks(rusty_box::emulator::VmDuration::from_ticks(
        (emu.config().ips.per_second_u64() * HYPERVISOR_STEP_MILLIS / 1_000).max(1),
    ));

    // Adoption hands the processor to a thread of its own and the devices to a
    // thread that wakes at their deadlines; nothing runs until a step says so.
    let mut machine = FastMachine::adopt(emu).map_err(|source| RunError::Hypervisor { source })?;
    machine
        .with_machine(|m| {
            // The status bar shows an instruction rate, and this machine has
            // none to show: told zero it reads `---`, rather than the last
            // rate of a run on the other engine.
            if let Some(gui) = m.gui_mut() {
                gui.show_ips(0);
            }
            m.display().force_update();
            m.update_gui();
        })
        .map_err(|source| RunError::Hypervisor { source })?;

    let mut last_frame = std::time::Instant::now();
    loop {
        if stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            // A run nobody can pause ends on its stop.
            let Some(control) = control.as_ref() else {
                break;
            };
            match after_stop_on_the_hypervisor(&mut machine, control)? {
                AfterStop::RunOn => continue,
                AfterStop::End => break,
            }
        }
        let outcome = machine
            .step(step)
            .map_err(|source| RunError::Hypervisor { source })?;
        // Between steps the machine is paused, which is the only time its
        // processor and its devices can be read coherently — and the only
        // time the machine lets them be.
        let presented = machine.with_machine(|m| {
            m.pump_gui_input();
            m.present_console_output();
            if last_frame.elapsed() >= FRAME_INTERVAL {
                m.update_gui();
                last_frame = std::time::Instant::now();
            }
        });
        match (outcome.stop, presented) {
            // The step's own fault first: a processor that faulted may also
            // have parked without its registers, and the refusal that follows
            // is that fault's consequence, not its cause.
            (StepStop::Faulted(fault), _) => {
                return Err(RunError::Hypervisor {
                    source: FastMachineFault::Engine(fault),
                });
            }
            (_, Err(source)) => return Err(RunError::Hypervisor { source }),
            // The guest asked to be off, or its processor shut down after a
            // triple fault and only a reset would bring it back — the same
            // end `run_interactive` gives a shut-down processor. Its last
            // frame was drawn above.
            (StepStop::GuestPowerOff | StepStop::CpuShutdown, Ok(())) => break,
            (StepStop::BudgetSpent, Ok(())) => {}
        }
    }

    // Every exit from the loop leaves the processors parked, so the machine
    // can be reached to give its volatile disk back.
    let volatile_disk = match volatile_slot {
        Some(slot) => machine
            .with_machine(|m| m.take_volatile_disk(slot))
            .map_err(|source| RunError::Hypervisor { source })?,
        None => None,
    };
    Ok(RunEnd {
        summary: RunSummary {
            // Nothing here counted, so nothing is claimed — see `RunSummary`.
            instructions_executed: None,
        },
        volatile_disk,
    })
}

/// What a hypervisor run does once it finds its stop flag raised.
#[cfg(all(not(feature = "guest-trace"), feature = "hv-whp", windows))]
enum AfterStop {
    End,
    RunOn,
}

/// A raised stop flag on a run the shell can pause: a guest that switched
/// itself off or a stop the shell asked for ends the run; a pause or a dump
/// is served, and the run goes on once the shell lets it.
#[cfg(all(
    not(feature = "guest-trace"),
    feature = "hv-whp",
    windows,
    feature = "gui-egui"
))]
fn after_stop_on_the_hypervisor(
    machine: &mut FastMachine,
    control: &RunLink,
) -> Result<AfterStop, RunError> {
    let power = machine
        .with_machine(|m| m.power().state())
        .map_err(|source| RunError::Hypervisor { source })?;
    match control.after_run(power.into()) {
        AfterRun::End => Ok(AfterStop::End),
        AfterRun::Serve => match serve_on_the_hypervisor(machine, control)? {
            Next::Resume => Ok(AfterStop::RunOn),
            Next::End => Ok(AfterStop::End),
        },
    }
}

/// Without the shell there is no run control, so no run gets here.
#[cfg(all(
    not(feature = "guest-trace"),
    feature = "hv-whp",
    windows,
    not(feature = "gui-egui")
))]
fn after_stop_on_the_hypervisor(
    _machine: &mut FastMachine,
    control: &RunLink,
) -> Result<AfterStop, RunError> {
    match *control {}
}

/// `serve` for a machine on the hypervisor: between steps every processor is
/// parked and the machine is whole (`FastMachine::with_machine`), so each
/// task runs there. Nothing counts the instructions it retires, so it cannot
/// step one.
#[cfg(all(
    not(feature = "guest-trace"),
    feature = "hv-whp",
    windows,
    feature = "gui-egui"
))]
fn serve_on_the_hypervisor(
    machine: &mut FastMachine,
    control: &RunControl,
) -> Result<Next, RunError> {
    loop {
        match control.next_between_runs() {
            BetweenRuns::Perform(task) => {
                let performed = machine
                    .with_machine(|m| perform(m, control, task, Stepping::Unavailable))
                    .map_err(|source| RunError::Hypervisor { source })??;
                match performed.after {
                    MachineAfter::Live => {}
                    MachineAfter::Over => return Ok(Next::End),
                }
            }
            BetweenRuns::Resume => return Ok(Next::Resume),
            BetweenRuns::End => return Ok(Next::End),
        }
    }
}

/// Which clock the machine's devices run on, decided by the engine (R2).
///
/// An interpreter machine turns its own wheel as it retires instructions. A
/// machine on the hypervisor cannot: its processor runs on the host's silicon
/// and nothing counts what it retires, so a wheel measured in instructions
/// would never turn. `FastMachine` drives that wheel from a host clock on a
/// thread of its own, and refuses a machine configured to keep it in ticks.
#[cfg(all(not(feature = "guest-trace"), feature = "hv-whp", windows))]
fn device_clock_for(engine: Engine) -> DeviceClock {
    match engine {
        Engine::Interpreter => DeviceClock::Ticks,
        Engine::Whp => DeviceClock::HostTime,
    }
}

/// Without the hypervisor engine in this build, every machine is an
/// interpreter machine whatever engine was asked for, and an interpreter
/// machine turns its own wheel in ticks.
#[cfg(not(all(not(feature = "guest-trace"), feature = "hv-whp", windows)))]
fn device_clock_for(_engine: Engine) -> DeviceClock {
    DeviceClock::Ticks
}

/// The processor the machine offers its guest, narrowed for the engine that
/// will run it.
///
/// A machine on the hypervisor must be narrowed to what the host's silicon can
/// hold, whatever profile it was given: `XSETBV` is not a trapped instruction
/// on the partition, so a guest that believes the preset enables a register
/// file the host lacks makes the platform refuse its first 64-bit context
/// write-back — measured as ISOLINUX handing off to the Alpine kernel, then a
/// `Host`-kind engine fault. `HostShared` is therefore forced for that engine
/// rather than left to the `--cpu-capabilities` flag, which defaults to the
/// full `Preset`. The interpreter offers whatever the profile asked for.
#[cfg(all(not(feature = "guest-trace"), feature = "hv-whp", windows))]
fn cpu_params_for_engine(config: &PcConfig) -> BxParams {
    let capabilities = match config.engine {
        Engine::Whp => CpuCapabilities::HostShared,
        Engine::Interpreter => config.cpu_capabilities,
    };
    capabilities.narrow(config.cpu_params.clone())
}

/// Without the hypervisor engine in this build, every machine runs on the
/// interpreter, which offers exactly the profile's processor.
#[cfg(not(all(not(feature = "guest-trace"), feature = "hv-whp", windows)))]
fn cpu_params_for_engine(config: &PcConfig) -> BxParams {
    config.cpu_capabilities.narrow(config.cpu_params.clone())
}

/// What the egui shell opens on: the VM library, the VM it shows first, and
/// the notice it opens with.
#[cfg(feature = "gui-egui")]
pub struct ShellStart {
    pub library: crate::library::VmLibrary,
    pub opening: ShellOpening,
    /// The message the shell shows when it opens, telling the user what the
    /// start could not do — a bundled VM it could not import, say. `None`
    /// when the start did everything it set out to.
    pub notice: Option<String>,
    /// The symbol settings file, beside the VM library.
    pub settings_file: std::path::PathBuf,
}

/// The VM the shell shows first.
#[cfg(feature = "gui-egui")]
#[derive(Debug)]
pub enum ShellOpening {
    /// The library VM the shell showed last, or a blank temporary "New VM"
    /// when the library holds none.
    LastShown,
    /// This library VM, selected: the one whose file the command line named
    /// on its own.
    LibraryVm(crate::library::VmStem),
    /// The machine the command line described, shown first in the VM list
    /// as a temporary VM, selected, and written to the library only when the
    /// user keeps it.
    Launch(LaunchVm),
}

/// The machine the command line described, as the shell lists it.
#[cfg(feature = "gui-egui")]
#[derive(Debug)]
pub struct LaunchVm {
    pub name: String,
    pub config: ResolvedConfig,
    pub source: LaunchSource,
}

/// Where the command line's machine came from.
#[cfg(feature = "gui-egui")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchSource {
    /// Exactly the file `--config` named: nothing else on the command line
    /// changes the machine it describes ([`Args::names_only_a_config_file`]).
    ConfigFile(PathBuf),
    /// Flags, alone or over a `--config` file.
    Flags,
}

#[cfg(feature = "gui-egui")]
impl LaunchVm {
    /// Named after the `--config` file it came from, or "Command line" when
    /// flags alone described it.
    pub fn from_args(args: &Args, config: ResolvedConfig) -> Self {
        let name = args
            .config
            .as_deref()
            .and_then(|path| path.file_stem())
            .and_then(|stem| stem.to_str())
            .map_or_else(|| "Command line".to_owned(), str::to_owned);
        let source = match &args.config {
            Some(path) if args.names_only_a_config_file() => LaunchSource::ConfigFile(path.clone()),
            Some(_) | None => LaunchSource::Flags,
        };
        Self {
            name,
            config,
            source,
        }
    }
}

/// Opens the desktop shell on the per-user VM library, with `launch` — what
/// the command line described, if anything — as [`shell_start`] places it.
///
/// Only a library folder that cannot be found or created refuses the
/// launch: with no folder there is nothing to show. A library that cannot be
/// read opens as empty, with the error as a notice in the window, and a
/// bundled VM that cannot be imported is left out, with the reason as the
/// shell's opening notice: no subscriber is installed this early, so a log
/// line alone would reach nobody.
#[cfg(all(feature = "gui-egui", not(target_os = "android")))]
pub fn run_shell(launch: Option<LaunchVm>) -> Result<RunSummary, RunError> {
    let dir = crate::library::default_library_dir().ok_or(RunError::NoLibraryFolder)?;
    let library = crate::library::VmLibrary::open(dir)?;
    run_egui(shell_start(library, launch))
}

/// What the shell opens on over `library` for `launch`, and the notice it
/// opens with: for the library VM the command line named, why the next
/// launch will not open on it; for any other opening, what a first run's
/// import could not do.
#[cfg(all(feature = "gui-egui", not(target_os = "android")))]
fn shell_start(library: crate::library::VmLibrary, launch: Option<LaunchVm>) -> ShellStart {
    let opening = shell_opening(&library, launch);
    let notice = match &opening {
        ShellOpening::LibraryVm(stem) => remember_named_vm(&library, stem),
        ShellOpening::LastShown | ShellOpening::Launch(_) => first_run_notice(&library),
    };
    let settings_file = crate::symbol_settings::settings_file_beside(library.dir());
    ShellStart {
        library,
        opening,
        notice,
        settings_file,
    }
}

/// The rule for a `--config` file that is already in the library: when the
/// command line named that file and nothing else that changes the machine
/// (`LaunchSource::ConfigFile`), and the file is one of `library`'s own VM
/// files (`VmLibrary::stem_of_file`), the shell opens on that library VM
/// rather than on a temporary copy of it. Anything else the command line
/// described stays a temporary VM, the only shape that can carry an
/// override such as `--memory-mib 64` without writing it back to the file.
#[cfg(all(feature = "gui-egui", not(target_os = "android")))]
fn shell_opening(library: &crate::library::VmLibrary, launch: Option<LaunchVm>) -> ShellOpening {
    let Some(launch) = launch else {
        return ShellOpening::LastShown;
    };
    let stem = match &launch.source {
        LaunchSource::ConfigFile(path) => library.stem_of_file(path),
        LaunchSource::Flags => None,
    };
    match stem {
        Some(stem) => ShellOpening::LibraryVm(stem),
        None => ShellOpening::Launch(launch),
    }
}

/// Records `stem`, the library VM the command line named, as the VM the
/// next launch shows. The shell selects it either way, so a record that
/// cannot be written costs only the next launch, and the message says so.
#[cfg(all(feature = "gui-egui", not(target_os = "android")))]
fn remember_named_vm(
    library: &crate::library::VmLibrary,
    stem: &crate::library::VmStem,
) -> Option<String> {
    match library.remember_selected(stem) {
        Ok(()) => None,
        Err(error) => {
            let message = format!(
                "{} is shown, but the next launch will not open on it: {error}",
                library.path_of(stem).display()
            );
            tracing::warn!("{message}");
            Some(message)
        }
    }
}

/// A first run's empty library gets the bundled VM ([`import_bundled_vm`]);
/// returns what that could not do. A library that cannot be read is not
/// imported into: the shell reads the library itself and shows that error as
/// its notice, so nothing is said twice.
#[cfg(all(feature = "gui-egui", not(target_os = "android")))]
fn first_run_notice(library: &crate::library::VmLibrary) -> Option<String> {
    match library.is_empty() {
        Ok(true) => import_bundled_vm(library),
        Ok(false) => None,
        Err(error) => {
            tracing::warn!(
                "the VM library could not be read, so no bundled VM is imported: {error}"
            );
            None
        }
    }
}

/// A first run's empty library gets the VM a `rusty_box.toml` beside the
/// executable describes, and the shell opens on it. Returns the message the
/// shell shows when that could not be done in full; an executable whose
/// folder cannot be found has nothing bundled to import.
#[cfg(all(feature = "gui-egui", not(target_os = "android")))]
fn import_bundled_vm(library: &crate::library::VmLibrary) -> Option<String> {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            let message = format!(
                "The executable could not be located, so no bundled VM was imported: {error}"
            );
            tracing::warn!("{message}");
            return Some(message);
        }
    };
    let exe_dir = exe.parent()?;
    import_bundled_vm_from(library, exe_dir)
}

/// Imports the VM `exe_dir`'s `rusty_box.toml` describes and records it as
/// the VM the shell shows next. Nothing here refuses the launch: the message
/// returned says what could not be done — the file did not load or the
/// library could not take it, or it was imported but the record of it could
/// not be written, so the next launch will not open on it — and the shell
/// opens on the library as it stands. `None` when there was nothing to
/// import or everything was done.
#[cfg(all(feature = "gui-egui", not(target_os = "android")))]
fn import_bundled_vm_from(library: &crate::library::VmLibrary, exe_dir: &Path) -> Option<String> {
    let stem = match library.import_bundled_vm(exe_dir) {
        Ok(Some(stem)) => stem,
        Ok(None) => return None,
        Err(error) => {
            let message = format!(
                "The VM bundled in {} was not imported: {error}",
                exe_dir.display()
            );
            tracing::warn!("{message}");
            return Some(message);
        }
    };
    match library.remember_selected(&stem) {
        Ok(()) => None,
        Err(error) => {
            let message = format!(
                "The VM bundled in {} was imported, but the next launch will not open on it: \
                 {error}",
                exe_dir.display()
            );
            tracing::warn!("{message}");
            Some(message)
        }
    }
}

/// The desktop shell: a window of its own over the launcher, which runs each
/// power-on on a thread of its own.
#[cfg(all(feature = "gui-egui", not(target_os = "android")))]
fn run_egui(start: ShellStart) -> Result<RunSummary, RunError> {
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([960.0, 600.0])
            .with_drag_and_drop(true)
            .with_title("Rusty Box Workstation"),
        ..Default::default()
    };
    run_egui_shell(start, native_options, crate::app::NativeShellApp::new)
}

/// On Android the shell needs the activity, which only `android_main` holds,
/// so the egui backend starts from [`crate::android::main`] and never here.
#[cfg(all(feature = "gui-egui", target_os = "android"))]
fn run_egui(_config: ResolvedConfig) -> Result<RunSummary, RunError> {
    Err(RunError::Gui {
        message: "on Android the egui shell starts from the NativeActivity entry point, \
                  rusty_box_gui::android::main"
            .to_owned(),
    })
}

/// The file eframe's storage is opened on, in the app's storage. Nothing is
/// ever put in the storage, so the file is never written: the storage exists
/// so that eframe calls `App::save` when the activity's window is taken away
/// (`Event::Suspended`, from `surfaceDestroyed`), the last call the shell
/// gets before Android may kill the process, and the shell writes the edits
/// still in memory then. Without a storage eframe makes no such call, and
/// without a path of its own it would look for a per-user folder, which
/// Android has none of.
#[cfg(all(feature = "gui-egui", target_os = "android"))]
const EFRAME_STATE_FILE: &str = "eframe.ron";

/// The shell a phone shows for `app`, the activity NativeActivity handed this
/// process; `storage` is the app's private storage.
#[cfg(all(feature = "gui-egui", target_os = "android"))]
pub(crate) fn run_android_shell(
    start: ShellStart,
    app: crate::android::AndroidApp,
    storage: &Path,
) -> Result<RunSummary, RunError> {
    let native_options = eframe::NativeOptions {
        android_app: Some(app.clone()),
        persistence_path: Some(storage.join(EFRAME_STATE_FILE)),
        persist_window: false,
        ..Default::default()
    };
    run_egui_shell(start, native_options, move |cc, command_tx, start| {
        crate::android::AndroidShellApp::new(cc, command_tx, start, app)
    })
}

/// Runs an egui shell over the launcher thread, which runs every power-on
/// the shell asks for on a thread of its own. `make_app` builds the window's
/// app from the channel the shell starts machines through and the VM list
/// the shell opens on.
#[cfg(feature = "gui-egui")]
fn run_egui_shell<A, F>(
    start: ShellStart,
    native_options: eframe::NativeOptions,
    make_app: F,
) -> Result<RunSummary, RunError>
where
    A: eframe::App + 'static,
    F: FnOnce(
            &eframe::CreationContext<'_>,
            mpsc::Sender<crate::app::NativeEmulatorCommand>,
            ShellStart,
        ) -> A
        + 'static,
{
    let (command_tx, command_rx) = mpsc::channel();
    // The launcher runs no machine, so it takes the default stack; each VM's
    // thread it spawns takes `EMULATOR_STACK_BYTES`.
    let launcher = std::thread::Builder::new()
        .name("rusty_box_gui_launcher".to_owned())
        .spawn(move || run_egui_launcher(command_rx))
        .map_err(|source| RunError::ThreadStart { source })?;

    let gui_result = eframe::run_native(
        "Rusty Box Workstation",
        native_options,
        Box::new(move |cc| Ok(Box::new(make_app(cc, command_tx, start)))),
    );

    // The app, and the shell's sender with it, is gone once `run_native`
    // returns: the launcher sees its channel close, stops every run still
    // going and waits for each.
    let launcher_result = launcher.join().map_err(|_| RunError::EmulatorThreadPanic)?;
    gui_result.map_err(|source| RunError::Gui {
        message: source.to_string(),
    })?;
    launcher_result
}

/// `config`'s startup-disk creation, when it has one.
#[cfg(feature = "gui-egui")]
fn startup_disk_creation(config: &PcConfig) -> Option<&crate::config::ResolvedDiskCreation> {
    config.disk.as_ref()?.creation.as_ref()
}

/// A power-on's thread and the display it runs on.
#[cfg(feature = "gui-egui")]
struct VmRunThread {
    display: Arc<Mutex<SharedDisplay>>,
    control: Arc<RunControl>,
    thread: std::thread::JoinHandle<Option<u64>>,
}

/// What the launcher's runs left, summed as each one's thread is joined.
#[cfg(feature = "gui-egui")]
struct RunTally {
    /// The instructions every joined run retired, `None` once a run on the
    /// hypervisor makes the sum a guess.
    instructions_executed: Option<u64>,
    /// Whether a joined run's thread panicked.
    panicked: bool,
}

#[cfg(feature = "gui-egui")]
impl RunTally {
    fn new() -> Self {
        Self {
            instructions_executed: Some(0),
            panicked: false,
        }
    }

    /// Waits for `run`'s thread to end, and counts what it retired or that
    /// it panicked. Its display is let go with it.
    fn join(&mut self, run: VmRunThread) {
        match run.thread.join() {
            Ok(counted) => {
                self.instructions_executed = match (self.instructions_executed, counted) {
                    (Some(total), Some(counted)) => Some(total.saturating_add(counted)),
                    (None, _) | (_, None) => None,
                };
            }
            Err(_) => self.panicked = true,
        }
    }

    /// The launcher's result, once every run it started is joined.
    fn summary(self) -> Result<RunSummary, RunError> {
        if self.panicked {
            return Err(RunError::EmulatorThreadPanic);
        }
        Ok(RunSummary {
            instructions_executed: self.instructions_executed,
        })
    }
}

/// Runs every power-on the shell sends on a thread of its own, until the
/// shell closes the channel; then stops every run still going and waits for
/// each. A run whose thread is over is joined at the next power-on, so the
/// threads of ended runs do not pile up however long the app lives. Returns
/// the instructions every run retired, `None` once a run on the hypervisor
/// makes the sum a guess.
#[cfg(feature = "gui-egui")]
fn run_egui_launcher(
    command_rx: mpsc::Receiver<crate::app::NativeEmulatorCommand>,
) -> Result<RunSummary, RunError> {
    // The overwrite creations provisioned this session, by path. An overwrite
    // creation erases its file at the first power-on of the session that
    // uses the path and at no later one, whichever VM's thread powers it on,
    // so a file the user agreed to have erased is erased once; the shell asks
    // about each such file once per session by the same rule
    // (`NativeShellApp::overwrite_confirmed`). A plain creation is provisioned
    // at every power-on and never recorded here: it only creates a missing
    // file and reuses a valid one (`disk_images::provision_startup_disk`), so
    // it erases nothing.
    let provisioned: Arc<Mutex<HashSet<PathBuf>>> = Arc::default();
    let mut runs: Vec<VmRunThread> = Vec::new();
    let mut tally = RunTally::new();

    while let Ok(command) = command_rx.recv() {
        let crate::app::NativeEmulatorCommand::Start(start) = command;
        // Every run whose thread is over is joined before the next is
        // spawned. A phone's app never ends its own process, and a thread
        // left unjoined keeps its stack mapping (`EMULATOR_STACK_BYTES`;
        // bionic frees a joinable thread's stack only when it is joined)
        // and its VM's display, a deleted VM's included.
        for finished in runs.extract_if(.., |run| run.thread.is_finished()) {
            tally.join(finished);
        }
        let display = Arc::clone(&start.display);
        let control = Arc::clone(&start.control);
        let provisioned = Arc::clone(&provisioned);
        let spawned = std::thread::Builder::new()
            .name("rusty_box_gui_emulator".to_owned())
            .stack_size(EMULATOR_STACK_BYTES)
            .spawn(move || run_one_vm(start, &provisioned));
        match spawned {
            Ok(thread) => runs.push(VmRunThread {
                display,
                control,
                thread,
            }),
            Err(source) => record_egui_error(&display, &RunError::ThreadStart { source }),
        }
    }

    for run in &runs {
        signal_egui_stop(&run.display, &run.control);
    }
    for run in runs {
        tally.join(run);
    }
    tally.summary()
}

/// One power-on, restarts included, on its own thread. What the power-on
/// holds — the hypervisor, its hard disk, a volatile disk's journal — is held
/// across every restart and given back once the last run's machine is gone.
/// Returns what it retired, `None` when a run on the hypervisor counted
/// nothing.
#[cfg(feature = "gui-egui")]
fn run_one_vm(start: crate::app::StartRun, provisioned: &Mutex<HashSet<PathBuf>>) -> Option<u64> {
    let crate::app::StartRun {
        display,
        config,
        holds,
        control,
    } = start;
    init_tracing(config.log_level);
    let mut retired = Some(0u64);
    let mut how = RunStart::PowerOn;
    // Restarts rebuild the PC, but belong to this same power-on.
    let epoch = match &config.machine {
        MachineConfig::Pc(pc) => match power_on_epoch(pc) {
            Ok(epoch) => epoch,
            Err(error) => {
                record_egui_error(&display, &error);
                return retired;
            }
        },
        MachineConfig::ArmVirt(_) => rusty_box::RtcEpoch::DEFAULT,
    };
    // The volatile disk each run hands on to the machine the next restart
    // builds, so the guest's writes last until power-off (Bochs hdimage.cc
    // `volatile_image_t::close` runs only when Bochs exits, not at a reset).
    let mut carried: Option<VolatileDisk> = None;
    loop {
        // A restart lowers the stop that ended the run before it, unless a
        // stop was asked for since; a power-on finds the flag the shell
        // lowered. Either way a stop asked for from here on ends this run.
        control.begin_run(how);
        prepare_egui_run(&display, pointer_device_of(&config));
        let run = match &config.machine {
            MachineConfig::Pc(pc) => {
                run_pc_in_shell(pc, epoch, &display, &control, provisioned, carried.take())
            }
            // An Arm board's disk has no volatile mode, so its run hands no
            // disk on to the next.
            MachineConfig::ArmVirt(virt) => {
                if let Some(disk) = &virt.disk {
                    control.record_disk_capacity(&disk.path, &disk.source);
                }
                crate::virt_runner::run_in_shell(virt, &display, &control).map(|summary| RunEnd {
                    summary,
                    volatile_disk: None,
                })
            }
        };
        control.finish_run();
        let summary = match run {
            Ok(end) => {
                carried = end.volatile_disk;
                end.summary
            }
            Err(error) => {
                record_egui_error(&display, &error);
                break;
            }
        };
        // A total is a total only while every run counted. One run on
        // the hypervisor makes the sum a guess, and a guess is not
        // reported as a count.
        retired = match (retired, summary.instructions_executed) {
            (Some(total), Some(counted)) => Some(total.saturating_add(counted)),
            (None, _) | (_, None) => None,
        };

        let restart_requested = finish_egui_run(&display);
        if !restart_requested {
            break;
        }
        how = RunStart::Restart;
    }
    // Power-off: the volatile disk's journal is closed, and with it goes
    // everything the guest wrote to it.
    drop(carried);
    // Every machine this power-on built is gone: the next VM may take the
    // hypervisor, the disk may have its next writer, and with the last VM off
    // a phone no longer keeps the app running.
    let crate::sessions::RunHolds {
        hypervisor,
        disk,
        alive,
    } = holds;
    drop(hypervisor);
    drop(disk);
    drop(alive);
    retired
}

/// One run of the PC `config` describes on `display`, provisioning its
/// startup disk first unless it is an overwrite creation `provisioned`
/// records as done this session, on the volatile disk the run before it
/// handed on (`carried`).
#[cfg(feature = "gui-egui")]
fn run_pc_in_shell(
    config: &PcConfig,
    epoch: rusty_box::RtcEpoch,
    display: &Arc<Mutex<SharedDisplay>>,
    control: &Arc<RunControl>,
    provisioned: &Mutex<HashSet<PathBuf>>,
    carried: Option<VolatileDisk>,
) -> Result<RunEnd, RunError> {
    let creation = startup_disk_creation(config);
    // A record that cannot be read, its lock poisoned, reads as not yet
    // provisioned: the creation runs, as at the path's first power-on.
    let create_startup_disks = creation.is_some_and(|creation| {
        !creation.overwrite
            || provisioned
                .lock()
                .map_or(true, |provisioned| !provisioned.contains(&creation.path))
    });
    // Warn in the window that a (possibly slow) disk allocation is about to
    // happen, before the run blocks on it. Reusing an existing image returns
    // None here (instant, no warning).
    if create_startup_disks {
        if let Some(status) = startup_disk_action(config) {
            if let Ok(mut shown) = display.lock() {
                shown.startup_status = Some(status);
            }
        }
    }
    let bridge = BridgeGui::new(Arc::clone(display));
    let prepared = prepare_run(config.clone(), create_startup_disks, epoch)?;
    if let Some(disk) = &config.disk {
        control.record_disk_capacity(&disk.path, &disk.source);
    }
    // The disk is provisioned once `prepare_run` returns, and the run after
    // it can still fail, so an overwrite path is recorded here and not after
    // the run: a later power-on must not erase the file a second time.
    provisioned
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .extend(
            creation
                .filter(|creation| creation.overwrite)
                .map(|creation| creation.path.clone()),
        );
    run_prepared(prepared, bridge, Some(Arc::clone(control)), carried)
}

/// The pointing device `config`'s machine has: a PC's PS/2 mouse, or an Arm
/// board's virtio tablet when one is plugged in.
#[cfg(feature = "gui-egui")]
fn pointer_device_of(config: &ResolvedConfig) -> rusty_box::gui::host_input::PointerDevice {
    use rusty_box::gui::host_input::PointerDevice;
    match &config.machine {
        MachineConfig::Pc(_) => PointerDevice::RelativeMouse,
        MachineConfig::ArmVirt(virt) if virt.tablet => PointerDevice::AbsoluteTablet,
        MachineConfig::ArmVirt(_) => PointerDevice::Absent,
    }
}

/// Marks `shared`'s VM running for the run about to begin, whose machine
/// points with `pointer`. The stop flag is the run control's to lower
/// (`RunControl::begin_run`), never the display's.
#[cfg(feature = "gui-egui")]
fn prepare_egui_run(
    shared: &Arc<Mutex<SharedDisplay>>,
    pointer: rusty_box::gui::host_input::PointerDevice,
) {
    if let Ok(mut display) = shared.lock() {
        display.runs_started = display.runs_started.wrapping_add(1);
        display.pointer_device = pointer;
        display.emu_running = true;
        display.start_pending = false;
        display.reset_requested = false;
        display.runtime_error = None;
        display.startup_status = None;
        // Input queued while the machine was off belongs to no run: serial
        // text typed, or keys tapped on the phone's key pad, are not replayed
        // into the next boot.
        drop(display.drain_serial_input());
        display.pending_keys.clear();
        display.pending_pointer.clear();
    }
}

#[cfg(feature = "gui-egui")]
fn finish_egui_run(shared: &Arc<Mutex<SharedDisplay>>) -> bool {
    if let Ok(mut display) = shared.lock() {
        let restart_requested = display.reset_requested;
        display.emu_running = false;
        display.start_pending = false;
        display.startup_status = None;
        // A machine that is off retires nothing: the rate it last published
        // is not shown as if it still ran at it.
        display.ips = 0;
        restart_requested
    } else {
        false
    }
}

#[cfg(feature = "gui-egui")]
fn record_egui_error(shared: &Arc<Mutex<SharedDisplay>>, error: &RunError) {
    if let Ok(mut display) = shared.lock() {
        display.emu_running = false;
        display.start_pending = false;
        display.reset_requested = false;
        display.runtime_error = Some(format!("Emulator startup failed: {error}"));
        display.startup_status = None;
        display.ips = 0;
    }
}

/// Stops `shared`'s VM for good: it shows as neither running nor starting, a
/// restart asked for and not yet begun is withdrawn, and the run ends,
/// paused or not (`RunControl::end_run`).
#[cfg(feature = "gui-egui")]
pub(crate) fn signal_egui_stop(shared: &Arc<Mutex<SharedDisplay>>, control: &RunControl) {
    if let Ok(mut display) = shared.lock() {
        display.emu_running = false;
        display.start_pending = false;
        display.reset_requested = false;
        display.ips = 0;
    }
    control.end_run();
}

/// Install the log subscriber.
///
/// `--log-level` sets the global level, and `RUST_LOG` (when set) overrides it
/// with the usual per-module syntax so a noisy subsystem can be silenced
/// without dropping the level everywhere. Several messages are deliberately
/// `info!` because Bochs emits the same text at `BX_INFO` — SMI entry/exit
/// (`cpu/smm.cc`), `cpu N hardware reset` (`cpu/init.cc`) and
/// `allocate APIC id=` (`iodev/apic.cc`) — and release builds compile out
/// `debug!` via `release_max_level_info`, so demoting them would make them
/// unavailable exactly where boot problems get diagnosed. To quiet just those:
///
/// ```text
/// RUST_LOG=info,rusty_box::cpu::smm=warn
/// ```
fn init_tracing(log_level: LogLevel) {
    let level = match log_level {
        LogLevel::Trace => tracing::Level::TRACE,
        LogLevel::Debug => tracing::Level::DEBUG,
        LogLevel::Info => tracing::Level::INFO,
        LogLevel::Warn => tracing::Level::WARN,
        LogLevel::Error => tracing::Level::ERROR,
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level.to_string()));

    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_target(false)
        .with_env_filter(filter);
    // A phone discards the process's stdout; its events go to logcat, which
    // shows the level itself and has no use for terminal colours.
    #[cfg(target_os = "android")]
    let subscriber = subscriber
        .with_ansi(false)
        .with_level(false)
        .with_writer(crate::android::Logcat);
    match subscriber.try_init() {
        Ok(()) => {}
        Err(error) => {
            tracing::debug!(?error, "tracing subscriber already initialized");
        }
    }
}

pub(crate) fn read_required_file(kind: MediaKind, path: &Path) -> Result<Vec<u8>, RunError> {
    let data = fs::read(path).map_err(|source| RunError::FileRead {
        kind,
        path: path.to_owned(),
        source,
    })?;
    if data.is_empty() {
        return Err(RunError::EmptyFile {
            kind,
            path: path.to_owned(),
        });
    }
    Ok(data)
}

fn read_vga_bios_file(path: &Path) -> Result<Vec<u8>, RunError> {
    let data = fs::read(path).map_err(|source| RunError::FileRead {
        kind: MediaKind::VgaBios,
        path: path.to_owned(),
        source,
    })?;
    if data.is_empty() || data.len() % 512 != 0 {
        return Err(RunError::InvalidVgaBiosSize {
            path: path.to_owned(),
            len: data.len(),
        });
    }
    Ok(data)
}

/// Where a volatile disk's journal is made: beside the image, named after it,
/// unless the configuration names the file it is to be named after.
fn journal_for(named: Option<&Path>) -> Journal {
    match named {
        None => Journal::BesideImage,
        Some(template) => Journal::Named(template.to_path_buf()),
    }
}

fn verify_media_file(kind: MediaKind, path: &Path) -> Result<(), RunError> {
    let metadata = fs::metadata(path).map_err(|source| RunError::FileRead {
        kind,
        path: path.to_owned(),
        source,
    })?;
    if metadata.len() == 0 {
        return Err(RunError::EmptyFile {
            kind,
            path: path.to_owned(),
        });
    }
    Ok(())
}

fn mib_to_bytes(field: &'static str, mib: u32) -> Result<usize, RunError> {
    bytes_from_units(field, mib, 1024 * 1024)
}

fn kib_to_bytes(field: &'static str, kib: u32) -> Result<usize, RunError> {
    bytes_from_units(field, kib, 1024)
}

fn bytes_from_units(field: &'static str, value: u32, scale: u64) -> Result<usize, RunError> {
    let bytes = u64::from(value)
        .checked_mul(scale)
        .ok_or(RunError::ValueOverflow { field })?;
    usize::try_from(bytes).map_err(|_| RunError::ValueOverflow { field })
}

fn boot_sequence(boot_order: &[BootDevice]) -> BootOrder {
    let mut positions = [GuestBootDevice::None; 3];
    for (index, device) in boot_order.iter().take(3).enumerate() {
        positions[index] = match device {
            BootDevice::Disk => GuestBootDevice::Disk,
            BootDevice::Cdrom => GuestBootDevice::Cdrom,
        };
    }
    BootOrder::new(positions[0], positions[1], positions[2])
}

/// Where the configured media hang off the ATA controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct MediaSlots {
    disk: Option<AtaSlot>,
    cdrom: Option<AtaSlot>,
}

/// The one place a configured channel/drive pair becomes an [`AtaSlot`], so
/// an out-of-range socket and a double-booked one are both rejected once.
fn resolve_media_slots(config: &PcConfig) -> Result<MediaSlots, RunError> {
    let disk = match &config.disk {
        Some(disk) => Some(ata_slot(
            "disk.channel",
            "disk.drive",
            disk.channel,
            disk.drive,
        )?),
        None => None,
    };
    let cdrom = match &config.cdrom {
        Some(cdrom) => Some(ata_slot(
            "cdrom.channel",
            "cdrom.drive",
            cdrom.channel,
            cdrom.drive,
        )?),
        None => None,
    };
    if let (Some(disk_slot), Some(cdrom_slot), Some(cdrom)) = (disk, cdrom, &config.cdrom) {
        if disk_slot == cdrom_slot {
            return Err(RunError::AtaSlotOccupied {
                slot: disk_slot,
                path: cdrom.path.clone(),
            });
        }
    }
    Ok(MediaSlots { disk, cdrom })
}

fn ata_slot(
    channel_field: &'static str,
    drive_field: &'static str,
    channel: usize,
    drive: usize,
) -> Result<AtaSlot, RunError> {
    if channel > 1 {
        return Err(RunError::ValueOverflow {
            field: channel_field,
        });
    }
    AtaSlot::new(channel, drive).ok_or(RunError::ValueOverflow { field: drive_field })
}

fn should_prequeue_boot_enter(boot_order: &[BootDevice]) -> bool {
    boot_order.first() == Some(&BootDevice::Cdrom)
}

fn path_to_str(path: &PathBuf) -> Result<&str, RunError> {
    path.to_str()
        .ok_or_else(|| RunError::NonUtf8Path { path: path.clone() })
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "gui-egui")]
    use std::sync::atomic::Ordering;
    use std::time::{SystemTime, UNIX_EPOCH};

    use rusty_box::config::BxLinAddress;
    #[cfg(feature = "gui-egui")]
    use rusty_box::cpu::{CodeBreakpoint, CodeBreakpointHit};
    use rusty_box::params::BxParams;
    use rusty_box_bximage::ImageSize;
    #[cfg(feature = "gui-egui")]
    use rusty_box_symbols::identity::PeImageId;

    use super::*;
    use crate::args::DiskGeometry;
    use crate::config::{
        CpuCapabilities, Engine, ResolvedCdrom, ResolvedDisk, ResolvedDiskCreation,
    };
    #[cfg(feature = "gui-egui")]
    use crate::debugger::source_breakpoints::{AppliedBreakpoints, PlacedImage, ScopedAddress};
    #[cfg(feature = "gui-egui")]
    use crate::sessions::{
        AliveChange, AliveEffect, Exclusive, HeldBy, Holdings, KeepAlive, RunHolds,
    };

    #[test]
    fn empty_vga_bios_returns_vga_size_error() {
        let dir = std::env::temp_dir();
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let bios = dir.join(format!("rusty_box_gui_bios_{suffix}.bin"));
        let vga = dir.join(format!("rusty_box_gui_vga_{suffix}.bin"));
        fs::write(&bios, [0xEA]).unwrap();
        fs::write(&vga, []).unwrap();

        let error = run_resolved(headless(PcConfig {
            engine: Engine::Interpreter,
            cpu_capabilities: CpuCapabilities::Preset,
            memory_mib: 32,
            host_memory_mib: 32,
            memory_block_kib: 128,
            ips: 4_000_000,
            pci: true,
            sync_slowdown: false,
            rtc_from_host: false,
            smp_quantum: 16,
            cpuid_freq: rusty_box::CpuidFreq::None,
            port_e9_hack: rusty_box::iodev::PortE9Hack::Off,
            max_instructions: 0,
            cpu_params: BxParams::default(),
            bios: bios.clone(),
            vga_bios: Some(vga.clone()),
            boot_order: Vec::new(),
            disk: None::<ResolvedDisk>,
            cdrom: None::<ResolvedCdrom>,
            vga_mode: None,
            pci_vga: false,
        }))
        .unwrap_err();

        remove_test_file(&bios);
        remove_test_file(&vga);

        assert!(matches!(
            error,
            RunError::InvalidVgaBiosSize { path, len: 0 } if path == vga
        ));
    }

    fn remove_test_file(path: &Path) {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("failed to remove {}: {error}", path.display()),
        }
    }

    /// A path no other test of this process has: the clock alone is not
    /// enough, since two tests can start within one of its ticks.
    fn unique_temp_path(name: &str) -> PathBuf {
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "{name}-{}-{suffix}-{sequence}.img",
            std::process::id()
        ))
    }

    fn disk_creation_config(path: PathBuf, overwrite: bool) -> ResolvedConfig {
        headless(PcConfig {
            engine: Engine::Interpreter,
            cpu_capabilities: CpuCapabilities::Preset,
            memory_mib: 32,
            host_memory_mib: 32,
            memory_block_kib: 128,
            ips: 4_000_000,
            pci: true,
            sync_slowdown: false,
            rtc_from_host: false,
            smp_quantum: 16,
            cpuid_freq: rusty_box::CpuidFreq::None,
            port_e9_hack: rusty_box::iodev::PortE9Hack::Off,
            max_instructions: 0,
            cpu_params: BxParams::default(),
            bios: unique_temp_path("rusty-box-gui-bios"),
            vga_bios: None,
            boot_order: vec![BootDevice::Disk],
            disk: Some(ResolvedDisk {
                source: crate::config::DiskSource::default(),
                path: path.clone(),
                geometry_source: crate::config::DiskGeometrySource::Automatic,
                geometry: DiskGeometry {
                    cylinders: 20,
                    heads: 16,
                    sectors_per_track: 63,
                },
                channel: 0,
                drive: 0,
                mode: DiskMode::Flat,
                creation: Some(ResolvedDiskCreation {
                    format: crate::config::DiskFormatName::Raw,
                    path,
                    size: ImageSize::mib(10),
                    overwrite,
                }),
            }),
            cdrom: None::<ResolvedCdrom>,
            vga_mode: None,
            pci_vga: false,
        })
    }

    /// `pc` run headless, with the front end's other settings at their
    /// defaults.
    fn headless(pc: PcConfig) -> ResolvedConfig {
        on_display(DisplayBackend::Headless, pc)
    }

    /// `pc` shown on `display`, with the front end's other settings at their
    /// defaults.
    fn on_display(display: DisplayBackend, pc: PcConfig) -> ResolvedConfig {
        ResolvedConfig {
            machine: MachineConfig::Pc(pc),
            display,
            log_level: LogLevel::Warn,
            console_stretch: false,
            pointer_speed: crate::config::PointerSpeed::DEFAULT,
        }
    }

    #[test]
    fn startup_disk_creation_creates_file_before_verification() {
        let disk = unique_temp_path("rusty-box-gui-created-disk");
        let config = disk_creation_config(disk.clone(), false);
        fs::write(&config.pc().expect("a PC").bios, [0xEA]).unwrap();

        create_configured_disk_images(config.pc().expect("a PC")).unwrap();

        assert_eq!(fs::metadata(&disk).unwrap().len(), 10_321_920);
        remove_test_file(&disk);
        remove_test_file(&config.pc().expect("a PC").bios);
    }

    #[test]
    fn startup_disk_reuses_existing_valid_image() {
        let disk = unique_temp_path("rusty-box-gui-existing-disk");
        // A valid (non-empty, sector-aligned) image that differs in size from the
        // config: it must be kept as-is, not rewritten to the config size.
        fs::write(&disk, [0u8; 1024]).unwrap();
        let config = disk_creation_config(disk.clone(), false);
        let pc = config.pc().unwrap();
        fs::write(&pc.bios, [0xEA]).unwrap();

        let prepared = prepare_run(pc.clone(), true, rusty_box::RtcEpoch::DEFAULT).unwrap();
        let geometry = prepared.config.disk.unwrap().geometry;

        assert_eq!(geometry.cylinders, 1);
        assert_eq!(fs::metadata(&disk).unwrap().len(), 1024);
        remove_test_file(&disk);
        remove_test_file(&pc.bios);
    }

    #[test]
    fn startup_disk_rejects_invalid_existing_image() {
        let disk = unique_temp_path("rusty-box-gui-invalid-disk");
        // 1 byte is not a usable flat image (not 512-aligned).
        fs::write(&disk, [0x00]).unwrap();
        let config = disk_creation_config(disk.clone(), false);

        let error = create_configured_disk_images(config.pc().expect("a PC")).unwrap_err();

        assert!(matches!(
            error,
            RunError::InvalidExistingDiskImage { path, len: 1 } if path == disk
        ));
        remove_test_file(&disk);
    }

    #[test]
    fn startup_disk_overwrite_recreates_existing_image() {
        let disk = unique_temp_path("rusty-box-gui-overwrite-disk");
        fs::write(&disk, [0u8; 1024]).unwrap();
        let config = disk_creation_config(disk.clone(), true);

        create_configured_disk_images(config.pc().expect("a PC")).unwrap();

        // overwrite = true still forces a fresh full-size image.
        assert_eq!(fs::metadata(&disk).unwrap().len(), 10_321_920);
        remove_test_file(&disk);
    }

    /// The `whp` engine in a build that carries no hypervisor path is refused,
    /// and refused before the startup disk the configuration names is created.
    #[cfg(not(all(not(feature = "guest-trace"), feature = "hv-whp", windows)))]
    #[test]
    fn a_build_without_the_hypervisor_refuses_the_whp_engine_before_creating_media() {
        let disk = unique_temp_path("rusty-box-gui-no-engine-disk");
        let mut config = disk_creation_config(disk.clone(), false);
        config.pc_mut().expect("a PC").engine = Engine::Whp;
        let bios = config.pc().expect("a PC").bios.clone();
        fs::write(&bios, [0xEA]).unwrap();

        let result = run_resolved(config);
        let disk_exists = fs::metadata(&disk).is_ok();
        if disk_exists {
            remove_test_file(&disk);
        }
        remove_test_file(&bios);

        assert!(
            matches!(result, Err(RunError::NoHypervisorEngine)),
            "expected the WHP engine to be refused, got {result:?}"
        );
        assert!(!disk_exists, "a refused run created its startup disk");
    }

    /// The blank "New VM" powered on as it is: refused as the missing setting
    /// it is, not as a failed read of an empty path.
    #[test]
    fn a_blank_bios_path_is_a_missing_bios_not_a_failed_read() {
        let mut config = crate::config::blank_config();
        config.display = DisplayBackend::Headless;

        let error = run_resolved(config).unwrap_err();

        assert!(
            matches!(error, RunError::MissingBios),
            "expected MissingBios, got {error:?}"
        );
    }

    /// A scratch folder, removed when the test ends.
    #[cfg(all(feature = "gui-egui", not(target_os = "android")))]
    struct ScratchDir {
        path: PathBuf,
    }

    #[cfg(all(feature = "gui-egui", not(target_os = "android")))]
    impl ScratchDir {
        fn new(name: &str) -> Self {
            let path = unique_temp_path(name).with_extension("");
            fs::create_dir_all(&path).expect("create scratch dir");
            Self { path }
        }
    }

    #[cfg(all(feature = "gui-egui", not(target_os = "android")))]
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            if let Err(error) = fs::remove_dir_all(&self.path) {
                eprintln!("could not remove {}: {error}", self.path.display());
            }
        }
    }

    #[cfg(all(feature = "gui-egui", not(target_os = "android")))]
    #[test]
    fn the_bundled_vm_is_imported_and_is_the_vm_shown_next() {
        let library_dir = ScratchDir::new("rusty-box-gui-bundled-library");
        let exe_dir = ScratchDir::new("rusty-box-gui-bundled-exe");
        let library = crate::library::VmLibrary::open(library_dir.path.clone()).expect("open");
        fs::write(
            exe_dir.path.join(crate::config::DEFAULT_CONFIG_FILE),
            "[rom]\nbios = \"bios.bin\"\n\n[cdrom]\npath = \"boot.iso\"\n",
        )
        .expect("write the bundled file");

        let message = import_bundled_vm_from(&library, &exe_dir.path);

        assert_eq!(message, None);
        let contents = library.load().expect("load");
        assert_eq!(contents.vms.len(), 1);
        assert_eq!(contents.vms[0].name, crate::library::DEFAULT_VM_NAME);
        assert_eq!(library.last_selected(), Some(contents.vms[0].stem.clone()));
    }

    /// A VM that was imported while only the record of it could not be
    /// written is in the library, and the message says which half failed.
    #[cfg(all(feature = "gui-egui", not(target_os = "android")))]
    #[test]
    fn a_bundled_vm_whose_record_cannot_be_written_is_imported_and_says_so() {
        let library_dir = ScratchDir::new("rusty-box-gui-unrecorded-library");
        let exe_dir = ScratchDir::new("rusty-box-gui-unrecorded-exe");
        let library = crate::library::VmLibrary::open(library_dir.path.clone()).expect("open");
        fs::write(
            exe_dir.path.join(crate::config::DEFAULT_CONFIG_FILE),
            "[rom]\nbios = \"bios.bin\"\n\n[cdrom]\npath = \"boot.iso\"\n",
        )
        .expect("write the bundled file");
        // A folder where the record file goes: the rename over it fails.
        fs::create_dir(library_dir.path.join(".last")).expect("block the record");

        let message = import_bundled_vm_from(&library, &exe_dir.path).expect("a message");

        assert!(message.contains("was imported, but"), "{message:?}");
        assert!(message.contains("will not open on it"), "{message:?}");
        assert!(
            message.contains(&exe_dir.path.display().to_string()),
            "{message:?}"
        );
        assert_eq!(library.load().expect("load").vms.len(), 1);
        assert_eq!(library.last_selected(), None);
    }

    /// One bad bundled file does not stop the shell from opening: the
    /// library stays empty and the launch goes on.
    #[cfg(all(feature = "gui-egui", not(target_os = "android")))]
    #[test]
    fn a_bundled_file_that_does_not_load_leaves_the_library_empty() {
        let library_dir = ScratchDir::new("rusty-box-gui-bad-bundled-library");
        let exe_dir = ScratchDir::new("rusty-box-gui-bad-bundled-exe");
        let library = crate::library::VmLibrary::open(library_dir.path.clone()).expect("open");
        fs::write(
            exe_dir.path.join(crate::config::DEFAULT_CONFIG_FILE),
            "memory_mib = [",
        )
        .expect("write the bundled file");

        let message = import_bundled_vm_from(&library, &exe_dir.path).expect("a message");

        assert!(message.contains("was not imported"), "{message:?}");
        assert!(
            message.contains(&exe_dir.path.display().to_string()),
            "{message:?}"
        );
        assert!(library.load().expect("load").is_empty());
        assert_eq!(library.last_selected(), None);
    }

    /// The launch VM is listed under its file's name, and under "Command
    /// line" when flags alone described it.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn the_launch_vm_is_named_after_its_config_file() {
        let from_file = Args {
            config: Some(PathBuf::from("machines").join("Alpine edge.toml")),
            ..Args::default()
        };
        let from_flags = Args {
            cdrom: Some(PathBuf::from("boot.iso")),
            ..Args::default()
        };

        let config = disk_creation_config(PathBuf::from("disk.img"), false);
        assert_eq!(
            LaunchVm::from_args(&from_file, config.clone()).name,
            "Alpine edge"
        );
        assert_eq!(
            LaunchVm::from_args(&from_flags, config).name,
            "Command line"
        );
    }

    /// The launch VM the command line `line` describes, resolved the way
    /// `main` resolves it.
    #[cfg(all(feature = "gui-egui", not(target_os = "android")))]
    fn launch_from_command_line(line: &[&str]) -> LaunchVm {
        use clap::Parser;
        let args = Args::try_parse_from(line).expect("the command line parses");
        let config = crate::config::load_config(&args).expect("the command line resolves");
        LaunchVm::from_args(&args, config)
    }

    /// A library in `dir` holding one VM, "Alpine", for a command line to
    /// name by its file.
    #[cfg(all(feature = "gui-egui", not(target_os = "android")))]
    fn alpine_library(dir: &ScratchDir) -> crate::library::VmLibrary {
        let library = crate::library::VmLibrary::open(dir.path.clone()).expect("open");
        let mut config = disk_creation_config(PathBuf::from("disk.img"), false);
        config.display = DisplayBackend::Egui;
        library.create("Alpine", &config).expect("create");
        library
    }

    /// `--config` naming a file of the library, and nothing else: the shell
    /// opens on that library VM, remembered for the next launch, and there
    /// is no temporary VM to open.
    #[cfg(all(feature = "gui-egui", not(target_os = "android")))]
    #[test]
    fn a_library_file_named_alone_opens_as_that_library_vm() {
        let dir = ScratchDir::new("rusty-box-gui-named-library");
        let library = alpine_library(&dir);
        let stem = crate::library::VmStem::parse("alpine").expect("a stem");
        let file = library.path_of(&stem);
        let launch = launch_from_command_line(&[
            "rusty_box_gui",
            "--config",
            file.to_str().expect("a UTF-8 scratch path"),
        ]);
        assert_eq!(launch.source, LaunchSource::ConfigFile(file.clone()));

        let start = shell_start(library.clone(), Some(launch));

        assert!(
            matches!(&start.opening, ShellOpening::LibraryVm(named) if named == &stem),
            "opening: {:?}",
            start.opening
        );
        assert_eq!(start.notice, None);
        assert_eq!(library.last_selected(), Some(stem.clone()));

        // A spelling that differs in case names the same file on Windows.
        if cfg!(windows) {
            let shouted = dir.path.join("ALPINE.TOML");
            let launch = launch_from_command_line(&[
                "rusty_box_gui",
                "--config",
                shouted.to_str().expect("a UTF-8 scratch path"),
            ]);
            let start = shell_start(library.clone(), Some(launch));
            assert!(
                matches!(&start.opening, ShellOpening::LibraryVm(named) if named == &stem),
                "opening: {:?}",
                start.opening
            );
        }
    }

    /// The same library file with an override beside it is a temporary VM:
    /// only a temporary VM carries the override without writing it back.
    #[cfg(all(feature = "gui-egui", not(target_os = "android")))]
    #[test]
    fn a_library_file_with_an_override_opens_as_a_temporary_vm() {
        let dir = ScratchDir::new("rusty-box-gui-overridden-library");
        let library = alpine_library(&dir);
        let file = dir.path.join("alpine.toml");
        let file_arg = file.to_str().expect("a UTF-8 scratch path");
        let before = fs::read_to_string(&file).expect("read");

        let with_memory = launch_from_command_line(&[
            "rusty_box_gui",
            "--config",
            file_arg,
            "--memory-mib",
            "64",
        ]);
        let start = shell_start(library.clone(), Some(with_memory));
        assert!(
            matches!(&start.opening, ShellOpening::Launch(vm)
                if vm.config.memory_mib() == 64 && vm.source == LaunchSource::Flags),
            "opening: {:?}",
            start.opening
        );

        let with_engine = launch_from_command_line(&[
            "rusty_box_gui",
            "--config",
            file_arg,
            "--engine",
            "interpreter",
        ]);
        let start = shell_start(library.clone(), Some(with_engine));
        assert!(
            matches!(&start.opening, ShellOpening::Launch(_)),
            "opening: {:?}",
            start.opening
        );

        assert_eq!(library.last_selected(), None);
        assert_eq!(fs::read_to_string(&file).expect("read"), before);
    }

    /// A file outside the library is a temporary VM, even one that is a copy
    /// of a library file under the same name.
    #[cfg(all(feature = "gui-egui", not(target_os = "android")))]
    #[test]
    fn a_config_file_elsewhere_opens_as_a_temporary_vm() {
        let dir = ScratchDir::new("rusty-box-gui-library-beside-elsewhere");
        let elsewhere = ScratchDir::new("rusty-box-gui-elsewhere");
        let library = alpine_library(&dir);
        let copy = elsewhere.path.join("alpine.toml");
        fs::copy(dir.path.join("alpine.toml"), &copy).expect("copy the file out");

        let launch = launch_from_command_line(&[
            "rusty_box_gui",
            "--config",
            copy.to_str().expect("a UTF-8 scratch path"),
        ]);
        let start = shell_start(library.clone(), Some(launch));

        assert!(
            matches!(&start.opening, ShellOpening::Launch(vm)
                if vm.name == "alpine" && vm.source == LaunchSource::ConfigFile(copy.clone())),
            "opening: {:?}",
            start.opening
        );
        assert_eq!(library.last_selected(), None);
    }

    #[cfg(all(feature = "gui-egui", not(target_os = "android")))]
    #[test]
    fn a_folder_with_nothing_bundled_imports_nothing() {
        let library_dir = ScratchDir::new("rusty-box-gui-unbundled-library");
        let exe_dir = ScratchDir::new("rusty-box-gui-unbundled-exe");
        let library = crate::library::VmLibrary::open(library_dir.path.clone()).expect("open");

        let message = import_bundled_vm_from(&library, &exe_dir.path);

        assert_eq!(message, None);
        assert!(library.load().expect("load").is_empty());
        assert_eq!(library.last_selected(), None);
    }

    #[test]
    fn startup_disk_creation_can_be_skipped_for_egui_restart() {
        let disk = unique_temp_path("rusty-box-gui-restart-disk");
        fs::write(&disk, [0x00]).unwrap();
        let config = disk_creation_config(disk.clone(), false);

        prepare_configured_media_files(config.pc().expect("a PC"), false).unwrap();

        assert_eq!(fs::metadata(&disk).unwrap().len(), 1);
        remove_test_file(&disk);
    }

    #[test]
    fn startup_disk_creation_waits_until_media_slots_are_valid() {
        let disk = unique_temp_path("rusty-box-gui-invalid-slot-disk");
        let cdrom = unique_temp_path("rusty-box-gui-invalid-slot-cdrom");
        let mut config = disk_creation_config(disk.clone(), false);
        fs::write(&config.pc().expect("a PC").bios, [0xEA]).unwrap();
        fs::write(&cdrom, [0x00]).unwrap();
        config.pc_mut().expect("a PC").cdrom = Some(ResolvedCdrom {
            path: cdrom.clone(),
            channel: 0,
            drive: 0,
        });

        let error = run_resolved(config).unwrap_err();
        let disk_exists = fs::metadata(&disk).is_ok();
        if disk_exists {
            remove_test_file(&disk);
        }
        remove_test_file(&cdrom);

        assert!(matches!(
            error,
            RunError::AtaSlotOccupied { path, slot } if path == cdrom && slot == AtaSlot::PRIMARY_MASTER
        ));
        assert!(!disk_exists);
    }

    #[cfg(feature = "gui-egui")]
    #[test]
    fn prepare_egui_run_clears_pending_serial_input() {
        let shared = Arc::new(Mutex::new(SharedDisplay::new()));
        shared.lock().unwrap().queue_serial_input_line("stale");

        prepare_egui_run(
            &shared,
            rusty_box::gui::host_input::PointerDevice::RelativeMouse,
        );

        assert_eq!(
            shared.lock().unwrap().drain_serial_input(),
            Vec::<u8>::new()
        );
    }

    /// Keys tapped on the phone's key pad while the machine is off are not
    /// replayed into the next boot.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn prepare_egui_run_drops_keys_queued_while_stopped() {
        use rusty_box::gui::{HostInputEvent, HostInputSink};
        use rusty_box::iodev::scancodes::BxKey;
        let shared = Arc::new(Mutex::new(SharedDisplay::new()));
        assert!(
            shared
                .lock()
                .unwrap()
                .push(HostInputEvent::Key(BxKey::Enter, true))
        );
        assert_eq!(shared.lock().unwrap().pending_keys.len(), 1);

        prepare_egui_run(
            &shared,
            rusty_box::gui::host_input::PointerDevice::RelativeMouse,
        );

        assert!(shared.lock().unwrap().pending_keys.is_empty());
    }

    /// A run that ends, cleanly or with an error, leaves no rate behind: the
    /// status strip of a VM that is off reads no instruction rate.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_run_that_ends_leaves_no_rate_on_its_display() {
        let shared = Arc::new(Mutex::new(SharedDisplay::new()));
        let published = |shared: &Arc<Mutex<SharedDisplay>>| {
            let mut display = shared.lock().unwrap();
            display.emu_running = true;
            display.ips = 28_000_000;
        };

        published(&shared);
        assert!(!finish_egui_run(&shared), "no restart was asked");
        assert_eq!(shared.lock().unwrap().ips, 0);

        published(&shared);
        record_egui_error(&shared, &RunError::MissingVirtBoot);
        assert_eq!(shared.lock().unwrap().ips, 0);
    }

    /// Each run sets the display's pointer to its machine's and counts
    /// itself, so a PC powered on after an Arm board with a tablet gets its
    /// mouse back, and the window's tablet state is not carried into the
    /// next run.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn each_run_sets_its_machines_pointer_and_counts_itself() {
        use rusty_box::gui::host_input::PointerDevice;
        let shared = Arc::new(Mutex::new(SharedDisplay::new()));
        let mut arm = ResolvedConfig {
            machine: MachineConfig::ArmVirt(crate::config::ArmVirtConfig {
                tablet: true,
                ..crate::config::ArmVirtConfig::blank()
            }),
            ..disk_creation_config(PathBuf::from("disk.img"), false)
        };

        prepare_egui_run(&shared, pointer_device_of(&arm));
        assert_eq!(
            shared.lock().unwrap().pointer_device,
            PointerDevice::AbsoluteTablet
        );
        assert_eq!(shared.lock().unwrap().runs_started, 1);

        arm.arm_virt_mut().expect("an Arm board").tablet = false;
        prepare_egui_run(&shared, pointer_device_of(&arm));
        assert_eq!(shared.lock().unwrap().pointer_device, PointerDevice::Absent);

        let pc = disk_creation_config(PathBuf::from("disk.img"), false);
        prepare_egui_run(&shared, pointer_device_of(&pc));
        assert_eq!(
            shared.lock().unwrap().pointer_device,
            PointerDevice::RelativeMouse
        );
        assert_eq!(shared.lock().unwrap().runs_started, 3);
    }

    /// What the shell's Restart asks of `shared`
    /// (`NativeShellApp::request_reset`): the run stops, to begin again.
    #[cfg(feature = "gui-egui")]
    fn ask_for_a_restart(shared: &Mutex<SharedDisplay>) {
        let mut display = shared.lock().unwrap();
        display.stop_flag.store(true, Ordering::Relaxed);
        display.reset_requested = true;
    }

    /// A control over `display`'s stop flag. A stop raised through any
    /// control that shares the flag ends a run that is not paused; a paused
    /// run sleeps on its own control, so the tests that pause hold that one
    /// (`TestVm`).
    #[cfg(feature = "gui-egui")]
    fn control_for(display: &Mutex<SharedDisplay>) -> Arc<RunControl> {
        Arc::new(RunControl::new(Arc::clone(
            &display.lock().unwrap().stop_flag,
        )))
    }

    /// The shell's power-off of a VM that is not paused.
    #[cfg(feature = "gui-egui")]
    fn stop(display: &Arc<Mutex<SharedDisplay>>) {
        signal_egui_stop(display, &control_for(display));
    }

    /// A power-on refused for a missing CD-ROM leaves an `overwrite` disk as
    /// it was: the CD-ROM is checked before the disk is recreated.
    #[test]
    fn a_missing_cdrom_is_refused_before_an_overwrite_disk_is_recreated() {
        let disk = unique_temp_path("rusty-box-gui-kept-overwrite-disk");
        let missing_cdrom = unique_temp_path("rusty-box-gui-missing-cdrom");
        fs::write(&disk, [0xABu8; 1024]).unwrap();
        let mut config = disk_creation_config(disk.clone(), true);
        config.pc_mut().expect("a PC").cdrom = Some(ResolvedCdrom {
            path: missing_cdrom.clone(),
            channel: 1,
            drive: 0,
        });

        let error = prepare_configured_media_files(config.pc().expect("a PC"), true).unwrap_err();

        let after = fs::read(&disk);
        remove_test_file(&disk);
        assert!(
            matches!(&error, RunError::FileRead { kind: MediaKind::Cdrom, path, .. } if path == &missing_cdrom),
            "{error:?}"
        );
        assert_eq!(after.unwrap(), vec![0xABu8; 1024]);
    }

    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_failed_start_reports_no_startup_step_in_progress() {
        let shared = Arc::new(Mutex::new(SharedDisplay::new()));
        {
            let mut display = shared.lock().unwrap();
            display.startup_status = Some(String::from("Creating disk image…"));
            display.start_pending = true;
            display.emu_running = true;
        }

        record_egui_error(&shared, &RunError::MissingDiskCreatePath);

        let display = shared.lock().unwrap();
        assert!(display.startup_status.is_none());
        assert!(!display.emu_running);
        assert!(!display.start_pending);
        assert!(display.runtime_error.is_some());
    }

    /// The launcher on a thread of its own, as the shell runs it.
    #[cfg(feature = "gui-egui")]
    fn spawn_launcher(
        command_rx: mpsc::Receiver<crate::app::NativeEmulatorCommand>,
    ) -> std::thread::JoinHandle<Result<RunSummary, RunError>> {
        std::thread::Builder::new()
            .name("rusty_box_gui_test_launcher".to_owned())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || run_egui_launcher(command_rx))
            .expect("spawn the launcher")
    }

    /// One power-on run on a thread of its own, as the launcher runs it. The
    /// guest's memory is on the heap, so the stack bounds only the run's own
    /// frames, and 16 MiB holds them.
    #[cfg(feature = "gui-egui")]
    fn spawn_run(start: crate::app::StartRun) -> std::thread::JoinHandle<Option<u64>> {
        std::thread::Builder::new()
            .name("rusty_box_gui_test_run".to_owned())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || run_one_vm(start, &Mutex::new(HashSet::new())))
            .expect("spawn the run")
    }

    /// What the shell's power-on asks of `display` and the launcher
    /// (`NativeShellApp::start_vm`): the VM shows as starting, its stop flag
    /// is lowered, and the launcher is sent the Start, which holds nothing.
    #[cfg(feature = "gui-egui")]
    fn power_on(
        commands: &mpsc::Sender<crate::app::NativeEmulatorCommand>,
        display: &Arc<Mutex<SharedDisplay>>,
        config: ResolvedConfig,
    ) {
        power_on_holding(commands, display, config, holds_of_a_plain_power_on());
    }

    /// What a power-on holds when it takes neither the hypervisor nor a hard
    /// disk: the app kept running, here by a keep-alive that does nothing.
    #[cfg(feature = "gui-egui")]
    fn holds_of_a_plain_power_on() -> RunHolds {
        RunHolds {
            hypervisor: None,
            disk: None,
            alive: KeepAlive::new(AliveEffect::Nothing).take(),
        }
    }

    /// `power_on` for a VM that took `holds` at its power-on, as the shell
    /// takes the hypervisor or a hard disk: the Start carries them to the
    /// run's thread.
    #[cfg(feature = "gui-egui")]
    fn power_on_holding(
        commands: &mpsc::Sender<crate::app::NativeEmulatorCommand>,
        display: &Arc<Mutex<SharedDisplay>>,
        config: ResolvedConfig,
        holds: RunHolds,
    ) {
        power_on_with(commands, display, &control_for(display), config, holds);
    }

    /// `power_on_holding` through `control`, the one the test pauses with.
    #[cfg(feature = "gui-egui")]
    fn power_on_with(
        commands: &mpsc::Sender<crate::app::NativeEmulatorCommand>,
        display: &Arc<Mutex<SharedDisplay>>,
        control: &Arc<RunControl>,
        config: ResolvedConfig,
        holds: RunHolds,
    ) {
        control.arm_for_power_on();
        display.lock().unwrap().start_pending = true;
        commands
            .send(crate::app::NativeEmulatorCommand::Start(
                crate::app::StartRun {
                    display: Arc::clone(display),
                    config,
                    holds,
                    control: Arc::clone(control),
                },
            ))
            .unwrap();
    }

    /// How long a launcher test waits for a run before it fails. The waits
    /// detect a hang, and a pass ends them early, so the bound is set for a
    /// host loaded with other builds, where a machine is slow to build.
    #[cfg(feature = "gui-egui")]
    const RUN_WAIT_BOUND: std::time::Duration = std::time::Duration::from_secs(120);

    /// Polls `holds` every ten milliseconds until it does, or fails the test
    /// once `RUN_WAIT_BOUND` has passed.
    #[cfg(feature = "gui-egui")]
    fn wait_until(mut holds: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + RUN_WAIT_BOUND;
        while !holds() {
            assert!(
                std::time::Instant::now() < deadline,
                "the condition did not hold within {} s",
                RUN_WAIT_BOUND.as_secs()
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Waits until the run a power-on of `display` asked for is over: the
    /// VM shows as neither starting nor running.
    #[cfg(feature = "gui-egui")]
    fn wait_until_the_run_is_over(display: &Mutex<SharedDisplay>) {
        wait_until(|| {
            let shown = display.lock().unwrap();
            !shown.start_pending && !shown.emu_running
        });
    }

    /// Polls `run` every ten milliseconds until its thread is over, or fails
    /// the test, saying that `what` did not end, once `RUN_WAIT_BOUND` has
    /// passed, leaving the thread to the end of the test process.
    #[cfg(feature = "gui-egui")]
    fn wait_for_end<T>(run: &std::thread::JoinHandle<T>, what: &str) {
        let deadline = std::time::Instant::now() + RUN_WAIT_BOUND;
        while !run.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "{what} did not end within {} s",
                RUN_WAIT_BOUND.as_secs()
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// The launcher's result, once its channel is closed and every run it
    /// started is over; a launcher still waiting on a run once
    /// `RUN_WAIT_BOUND` has passed fails the test rather than hanging it.
    #[cfg(feature = "gui-egui")]
    fn join_launcher(
        launcher: std::thread::JoinHandle<Result<RunSummary, RunError>>,
    ) -> Result<RunSummary, RunError> {
        wait_for_end(&launcher, "a run the launcher started");
        launcher.join().expect("the launcher")
    }

    /// A power-on whose BIOS cannot be read ends with its error on the VM's
    /// display, and the VM shows as neither starting nor running.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_missing_bios_ends_the_power_on_with_its_error() {
        let display = Arc::new(Mutex::new(SharedDisplay::new()));
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);
        let missing_bios = unique_temp_path("rusty-box-gui-missing-bios");

        power_on(
            &commands,
            &display,
            on_display(
                DisplayBackend::Egui,
                PcConfig {
                    engine: Engine::Interpreter,
                    cpu_capabilities: CpuCapabilities::Preset,
                    memory_mib: 32,
                    host_memory_mib: 32,
                    memory_block_kib: 128,
                    ips: 4_000_000,
                    pci: true,
                    sync_slowdown: false,
                    rtc_from_host: false,
                    smp_quantum: 16,
                    cpuid_freq: rusty_box::CpuidFreq::None,
                    port_e9_hack: rusty_box::iodev::PortE9Hack::Off,
                    max_instructions: 0,
                    cpu_params: BxParams::default(),
                    bios: missing_bios,
                    vga_bios: None,
                    boot_order: Vec::new(),
                    disk: None::<ResolvedDisk>,
                    cdrom: None::<ResolvedCdrom>,
                    vga_mode: None,
                    pci_vga: false,
                },
            ),
        );
        wait_until(|| display.lock().unwrap().runtime_error.is_some());

        {
            let shown = display.lock().unwrap();
            assert!(!shown.emu_running);
            assert!(!shown.start_pending);
            let message = shown.runtime_error.as_deref().unwrap_or_default();
            assert!(message.contains("Emulator startup failed"), "{message}");
            assert!(
                message.contains("failed to read BIOS file"),
                "the error names the BIOS read: {message}"
            );
        }
        drop(commands);
        assert!(join_launcher(launcher).is_ok());
    }

    /// A BIOS a run's machine builds with: one byte at a fresh path.
    #[cfg(feature = "gui-egui")]
    fn one_byte_bios() -> PathBuf {
        let bios = unique_temp_path("rusty-box-gui-one-byte-bios");
        fs::write(&bios, [0xEA]).unwrap();
        bios
    }

    /// A VM whose run ends on its own: its BIOS is the one byte at `bios`
    /// and, `max_instructions` being 0, its run retires nothing.
    #[cfg(feature = "gui-egui")]
    fn runnable_config(disk: PathBuf, overwrite: bool, bios: &Path) -> ResolvedConfig {
        let mut config = disk_creation_config(disk, overwrite);
        config.display = DisplayBackend::Egui;
        config.pc_mut().expect("a PC").bios = bios.to_path_buf();
        config
    }

    /// What the launcher left once its channel closed and every run it
    /// started was over: its own result, and the error each power-on's
    /// display holds, in the order the power-ons were sent.
    #[cfg(feature = "gui-egui")]
    struct LauncherOutcome {
        result: Result<RunSummary, RunError>,
        runtime_errors: Vec<Option<String>>,
    }

    /// Powers each of `configs` on in turn, each VM on a display of its own
    /// and once the run before it is over, then closes the channel and
    /// returns what the launcher left.
    #[cfg(feature = "gui-egui")]
    fn run_launcher_over(configs: Vec<ResolvedConfig>) -> LauncherOutcome {
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);
        let mut displays = Vec::new();
        for config in configs {
            let display = Arc::new(Mutex::new(SharedDisplay::new()));
            power_on(&commands, &display, config);
            wait_until_the_run_is_over(&display);
            displays.push(display);
        }
        drop(commands);

        LauncherOutcome {
            result: join_launcher(launcher),
            runtime_errors: displays
                .iter()
                .map(|display| display.lock().unwrap().runtime_error.clone())
                .collect(),
        }
    }

    /// Each VM's startup disk is created at its first power-on of the
    /// session, not only the disk of the VM that was powered on first.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn the_launcher_creates_each_vms_startup_disk_at_its_first_start() {
        let bios = one_byte_bios();
        let first = unique_temp_path("rusty-box-gui-launcher-first-disk");
        let second = unique_temp_path("rusty-box-gui-launcher-second-disk");

        let outcome = run_launcher_over(vec![
            runnable_config(first.clone(), false, &bios),
            runnable_config(second.clone(), false, &bios),
        ]);

        let first_len = fs::metadata(&first).map(|metadata| metadata.len());
        let second_len = fs::metadata(&second).map(|metadata| metadata.len());
        remove_test_file(&first);
        remove_test_file(&second);
        remove_test_file(&bios);
        assert!(outcome.result.is_ok());
        assert_eq!(outcome.runtime_errors, vec![None, None]);
        assert_eq!(first_len.unwrap(), 10_321_920);
        assert_eq!(second_len.unwrap(), 10_321_920);
    }

    /// A second VM's `overwrite` disk is recreated at its first power-on:
    /// the erase the shell asked the user about happens.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn the_launcher_recreates_a_second_vms_overwrite_disk_at_its_first_start() {
        let bios = one_byte_bios();
        let first = unique_temp_path("rusty-box-gui-launcher-first-disk");
        let second = unique_temp_path("rusty-box-gui-launcher-second-overwrite-disk");
        fs::write(&second, [0u8; 1024]).unwrap();

        let outcome = run_launcher_over(vec![
            runnable_config(first.clone(), false, &bios),
            runnable_config(second.clone(), true, &bios),
        ]);

        let second_len = fs::metadata(&second).map(|metadata| metadata.len());
        remove_test_file(&first);
        remove_test_file(&second);
        remove_test_file(&bios);
        assert!(outcome.result.is_ok());
        assert_eq!(outcome.runtime_errors, vec![None, None]);
        assert_eq!(second_len.unwrap(), 10_321_920);
    }

    /// The launcher on a thread of its own, as the shell runs it, fed one
    /// Start at a time, every one on the same display: one VM powered on
    /// again and again.
    #[cfg(feature = "gui-egui")]
    struct LauncherThread {
        commands: mpsc::Sender<crate::app::NativeEmulatorCommand>,
        shared: Arc<Mutex<SharedDisplay>>,
        thread: std::thread::JoinHandle<Result<RunSummary, RunError>>,
    }

    #[cfg(feature = "gui-egui")]
    impl LauncherThread {
        fn spawn() -> Self {
            let (commands, command_rx) = mpsc::channel();
            Self {
                commands,
                shared: Arc::new(Mutex::new(SharedDisplay::new())),
                thread: spawn_launcher(command_rx),
            }
        }

        /// Powers `config` on and waits until its run is over; the launcher
        /// then waits for the next command.
        fn start_and_wait(&self, config: ResolvedConfig) {
            power_on(&self.commands, &self.shared, config);
            wait_until_the_run_is_over(&self.shared);
        }

        /// Powers `config` on, closes the channel so the launcher finishes
        /// every run it started, and returns what it left: the VM's one
        /// display holds its one error.
        fn start_and_finish(self, config: ResolvedConfig) -> LauncherOutcome {
            power_on(&self.commands, &self.shared, config);
            let Self {
                commands,
                shared,
                thread,
            } = self;
            drop(commands);
            let result = join_launcher(thread);
            let runtime_error = shared.lock().unwrap().runtime_error.clone();
            LauncherOutcome {
                result,
                runtime_errors: vec![runtime_error],
            }
        }
    }

    /// What a guest would have left on the disk at `path`: its first byte
    /// set to `0xAB`.
    #[cfg(feature = "gui-egui")]
    fn mark_first_byte(path: &Path) {
        let mut contents = fs::read(path).unwrap();
        contents[0] = 0xAB;
        fs::write(path, &contents).unwrap();
    }

    /// An overwrite disk is erased once per session however often its VM is
    /// powered on: a second Start leaves what the first run left on it.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn the_launcher_erases_an_overwrite_disk_once_however_often_its_vm_starts() {
        let bios = one_byte_bios();
        let disk = unique_temp_path("rusty-box-gui-launcher-same-disk");
        let config = runnable_config(disk.clone(), true, &bios);
        let launcher = LauncherThread::spawn();

        launcher.start_and_wait(config.clone());
        mark_first_byte(&disk);
        let outcome = launcher.start_and_finish(config);

        let after = fs::read(&disk);
        remove_test_file(&disk);
        remove_test_file(&bios);
        assert!(outcome.result.is_ok());
        assert_eq!(outcome.runtime_errors, vec![None]);
        let after = after.unwrap();
        assert_eq!(after.len(), 10_321_920);
        assert_eq!(after[0], 0xAB);
    }

    /// A plain creation is provisioned at every Start: a disk removed after
    /// one power-on is there again after the next, and that power-on runs.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn the_launcher_provisions_a_plain_disk_at_every_start() {
        let bios = one_byte_bios();
        let disk = unique_temp_path("rusty-box-gui-launcher-plain-disk");
        let config = runnable_config(disk.clone(), false, &bios);
        let launcher = LauncherThread::spawn();

        launcher.start_and_wait(config.clone());
        fs::remove_file(&disk).unwrap();
        let outcome = launcher.start_and_finish(config);

        let after_len = fs::metadata(&disk).map(|metadata| metadata.len());
        remove_test_file(&disk);
        remove_test_file(&bios);
        assert!(outcome.result.is_ok());
        assert_eq!(outcome.runtime_errors, vec![None]);
        assert_eq!(after_len.unwrap(), 10_321_920);
    }

    /// A plain power-on settles nothing for a later overwrite of the same
    /// file: the overwrite Start that follows erases what the first run
    /// left, as the shell's confirmation said it would.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn an_overwrite_start_after_a_plain_start_of_the_same_disk_erases_it() {
        let bios = one_byte_bios();
        let disk = unique_temp_path("rusty-box-gui-launcher-plain-then-overwrite");
        let launcher = LauncherThread::spawn();

        launcher.start_and_wait(runnable_config(disk.clone(), false, &bios));
        mark_first_byte(&disk);
        let outcome = launcher.start_and_finish(runnable_config(disk.clone(), true, &bios));

        let after = fs::read(&disk);
        remove_test_file(&disk);
        remove_test_file(&bios);
        assert!(outcome.result.is_ok());
        assert_eq!(outcome.runtime_errors, vec![None]);
        let after = after.unwrap();
        assert_eq!(after.len(), 10_321_920);
        assert_eq!(
            after[0], 0x00,
            "the overwrite Start left the first run's data"
        );
    }

    /// A BIOS whose instruction at the reset vector jumps to itself, so the
    /// guest spins there until it is stopped. A 64 KiB image, a real BIOS's
    /// size, ends at the 4 GiB boundary (builder.rs `bios_load_address`), so
    /// its last sixteen bytes lie at the reset vector, 0xFFFF_FFF0. Any image
    /// of at least one page would do: a fetch maps the ROM a page at a time,
    /// and the page holding the reset vector is ROM only when the image
    /// starts at or below it (misc_mem.rs `host_mem_range`).
    #[cfg(feature = "gui-egui")]
    fn spinning_bios() -> PathBuf {
        let bios = unique_temp_path("rusty-box-gui-spinning-bios");
        let mut image = vec![0x90u8; 0x1_0000];
        image[0xFFF0] = 0xEB; // JMP short
        image[0xFFF1] = 0xFE; // -2: itself
        fs::write(&bios, image).unwrap();
        bios
    }

    /// A VM that runs until it is stopped: no disk, no limit.
    #[cfg(feature = "gui-egui")]
    fn spinning_config(bios: &Path) -> ResolvedConfig {
        on_display(DisplayBackend::Egui, spinning_pc(bios))
    }

    /// The PC [`spinning_config`] runs.
    #[cfg(feature = "gui-egui")]
    fn spinning_pc(bios: &Path) -> PcConfig {
        PcConfig {
            engine: Engine::Interpreter,
            cpu_capabilities: CpuCapabilities::Preset,
            memory_mib: 32,
            host_memory_mib: 32,
            memory_block_kib: 128,
            ips: 4_000_000,
            pci: true,
            sync_slowdown: false,
            rtc_from_host: false,
            smp_quantum: 16,
            cpuid_freq: rusty_box::CpuidFreq::None,
            port_e9_hack: rusty_box::iodev::PortE9Hack::Off,
            max_instructions: u64::MAX,
            cpu_params: BxParams::default(),
            bios: bios.to_path_buf(),
            vga_bios: None,
            boot_order: Vec::new(),
            disk: None,
            cdrom: None,
            vga_mode: None,
            pci_vga: false,
        }
    }

    /// `run_prepared` for `config` on a thread with room for a machine,
    /// given the volatile disk a run before it handed back.
    #[cfg(feature = "gui-egui")]
    fn run_to_its_end(config: &PcConfig, carried: Option<VolatileDisk>) -> RunEnd {
        let config = config.clone();
        std::thread::Builder::new()
            .name("rusty_box_gui_test_run_to_its_end".to_owned())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                let prepared =
                    prepare_run(config, false, rusty_box::RtcEpoch::DEFAULT).expect("prepared");
                run_prepared(prepared, NoGui::new(), None, carried).expect("ran")
            })
            .expect("spawn the run")
            .join()
            .expect("the run")
    }

    /// The shell's Restart builds a new machine. The volatile disk the last
    /// one ran on is handed to it, journal and all, so the guest's writes
    /// last until power-off, as Bochs's redolog lasts across a reset
    /// (hdimage.cc `volatile_image_t::close` runs only at exit).
    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_run_hands_its_volatile_disk_on_to_the_next_machine() {
        let bios = spinning_bios();
        let disk = unique_temp_path("rusty-box-gui-volatile-carry");
        fs::write(&disk, vec![0u8; 512 * 16 * 63]).unwrap();
        let mut config = spinning_pc(&bios);
        config.max_instructions = 10_000;
        config.disk = Some(ResolvedDisk {
            source: crate::config::DiskSource::default(),
            path: disk.clone(),
            geometry_source: crate::config::DiskGeometrySource::Override,
            geometry: DiskGeometry {
                cylinders: 1,
                heads: 16,
                sectors_per_track: 63,
            },
            channel: 0,
            drive: 0,
            mode: DiskMode::Volatile { journal: None },
            creation: None,
        });

        let first = run_to_its_end(&config, None);
        let handed = first
            .volatile_disk
            .expect("the run hands its volatile disk back");
        let journal = handed.journal_path().to_path_buf();
        let next = run_to_its_end(&config, Some(handed));
        assert_eq!(
            next.volatile_disk
                .map(|disk| disk.journal_path().to_path_buf()),
            Some(journal),
            "the next machine ran on the same journal"
        );

        if let Some(disk_config) = config.disk.as_mut() {
            disk_config.mode = DiskMode::Flat;
        }
        assert!(
            run_to_its_end(&config, None).volatile_disk.is_none(),
            "a flat disk has none to hand on"
        );
        remove_test_file(&disk);
        remove_test_file(&bios);
    }

    /// An Arm board powered on from the shell runs on a thread of its own
    /// until its guest switches it off; the run ends without an error and
    /// counts what the guest retired.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn the_launcher_runs_an_arm_board_until_its_guest_switches_it_off() {
        let kernel = unique_temp_path("rusty-box-gui-arm-kernel");
        fs::write(&kernel, crate::virt_runner::test_images::power_off_kernel()).unwrap();
        let display = Arc::new(Mutex::new(SharedDisplay::new()));
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);

        power_on(
            &commands,
            &display,
            ResolvedConfig {
                machine: MachineConfig::ArmVirt(crate::config::ArmVirtConfig {
                    boot: crate::config::ArmBoot::Linux {
                        kernel: kernel.clone(),
                        initrd: None,
                        command_line: String::new(),
                        device_tree: None,
                    },
                    ..crate::config::ArmVirtConfig::blank()
                }),
                display: DisplayBackend::Egui,
                log_level: LogLevel::Warn,
                console_stretch: false,
                pointer_speed: crate::config::PointerSpeed::DEFAULT,
            },
        );
        wait_until_the_run_is_over(&display);
        drop(commands);
        let result = join_launcher(launcher);
        remove_test_file(&kernel);

        assert_eq!(display.lock().unwrap().runtime_error, None);
        assert_eq!(
            result.expect("the launcher's result").instructions_executed,
            Some(3)
        );
    }

    /// Two VMs powered on one after the other both run their guests at once,
    /// each on its own display; stopping them ends both runs and the
    /// launcher.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn the_launcher_runs_two_vms_at_once() {
        let bios = spinning_bios();
        let first = Arc::new(Mutex::new(SharedDisplay::new()));
        let second = Arc::new(Mutex::new(SharedDisplay::new()));
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);
        for display in [&first, &second] {
            power_on(&commands, display, spinning_config(&bios));
        }

        // Every real second, a run shows the instructions per second its
        // guest retired, so a display that shows more than none had its
        // guest run. Neither spinning guest ends until it is stopped, so
        // the two ran at once.
        wait_until(|| {
            [&first, &second].iter().all(|display| {
                let shown = display.lock().unwrap();
                shown.emu_running && shown.ips > 0
            })
        });

        stop(&first);
        stop(&second);
        drop(commands);
        let result = join_launcher(launcher);
        remove_test_file(&bios);
        assert!(result.is_ok());
        assert!(!first.lock().unwrap().emu_running);
        assert!(!second.lock().unwrap().emu_running);
        assert_eq!(first.lock().unwrap().runtime_error, None);
        assert_eq!(second.lock().unwrap().runtime_error, None);
    }

    /// A run that is over is let go of at the next power-on, not only when
    /// the app ends: its thread is joined, its VM's display is released, and
    /// what it retired counts in the total the app reports at exit. An app
    /// that outlives any number of runs, as a phone's does, keeps nothing of
    /// the runs that ended.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_run_that_is_over_is_let_go_of_at_the_next_power_on() {
        const FIRST_BUDGET: u64 = 100_000;
        const SECOND_BUDGET: u64 = 1_000;
        let bios = spinning_bios();
        // A spinning VM whose run ends once it has retired `budget`.
        let budgeted = |budget| {
            on_display(
                DisplayBackend::Egui,
                PcConfig {
                    max_instructions: budget,
                    ..spinning_pc(&bios)
                },
            )
        };
        let first = Arc::new(Mutex::new(SharedDisplay::new()));
        let second = Arc::new(Mutex::new(SharedDisplay::new()));
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);

        power_on(&commands, &first, budgeted(FIRST_BUDGET));
        wait_until_the_run_is_over(&first);
        // The run's thread holds the first display until it ends; then only
        // this test and the launcher's record of the run do.
        wait_until(|| Arc::strong_count(&first) == 2);
        power_on(&commands, &second, budgeted(SECOND_BUDGET));
        wait_until_the_run_is_over(&second);
        let holders_of_the_first = Arc::strong_count(&first);

        drop(commands);
        let result = join_launcher(launcher);
        remove_test_file(&bios);
        assert_eq!(
            holders_of_the_first, 1,
            "once the second VM has run, the first run's display is this test's alone"
        );
        assert_eq!(first.lock().unwrap().runtime_error, None);
        assert_eq!(second.lock().unwrap().runtime_error, None);
        let retired = result.expect("the launcher's result").instructions_executed;
        assert!(
            retired.is_some_and(|retired| retired >= FIRST_BUDGET + SECOND_BUDGET),
            "both runs count in the total: {retired:?}"
        );
    }

    /// A stop raised after the shell asked for a power-on and before the
    /// power-on's run began, as closing the shell at once raises one, ends
    /// the run as soon as it starts: the guest runs nothing.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_stop_raised_before_a_run_starts_ends_it_at_once() {
        let bios = spinning_bios();
        let display = Arc::new(Mutex::new(SharedDisplay::new()));
        {
            let mut shown = display.lock().unwrap();
            shown.start_pending = true;
            shown.stop_flag.store(true, Ordering::Relaxed);
        }
        let run = spawn_run(crate::app::StartRun {
            display: Arc::clone(&display),
            config: spinning_config(&bios),
            holds: holds_of_a_plain_power_on(),
            control: control_for(&display),
        });

        wait_for_end(&run, "a run stopped before it started");

        let retired = run.join().expect("the run's thread");
        remove_test_file(&bios);
        assert_eq!(retired, Some(0), "the guest ran nothing");
        assert!(!display.lock().unwrap().emu_running);
    }

    /// A restart ends the run and begins the VM again on its display, with
    /// the stop that ended the run lowered for the run it begins.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_restart_runs_the_vm_again() {
        let bios = spinning_bios();
        let display = Arc::new(Mutex::new(SharedDisplay::new()));
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);
        power_on(&commands, &display, spinning_config(&bios));
        wait_until(|| display.lock().unwrap().emu_running);

        ask_for_a_restart(&display);
        wait_until(|| {
            let shown = display.lock().unwrap();
            !shown.reset_requested && shown.emu_running
        });
        assert!(
            !display.lock().unwrap().stop_flag.load(Ordering::Relaxed),
            "the restart lowered the stop that ended the run before it"
        );

        stop(&display);
        drop(commands);
        let result = join_launcher(launcher);
        remove_test_file(&bios);
        assert!(result.is_ok());
        assert!(!display.lock().unwrap().emu_running);
        assert_eq!(display.lock().unwrap().runtime_error, None);
    }

    /// The shell closing just after Restart was pressed ends the VM: the
    /// stop withdraws the restart, and the VM does not begin again.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn quitting_while_a_restart_is_queued_ends_the_vm() {
        let bios = spinning_bios();
        let display = Arc::new(Mutex::new(SharedDisplay::new()));
        let control = control_for(&display);
        let run = spawn_run(crate::app::StartRun {
            display: Arc::clone(&display),
            config: spinning_config(&bios),
            holds: holds_of_a_plain_power_on(),
            control: Arc::clone(&control),
        });
        wait_until(|| display.lock().unwrap().emu_running);

        // Quitting stops through the VM's own control, as `Sessions::stop_all`
        // does, so a stop that lands after the restart was taken still ends it.
        ask_for_a_restart(&display);
        signal_egui_stop(&display, &control);

        wait_for_end(&run, "a VM stopped with its restart queued");
        let retired = run.join().expect("the run's thread");
        assert!(
            retired.is_some(),
            "a run on the interpreter counts what it retired"
        );
        remove_test_file(&bios);
        let shown = display.lock().unwrap();
        assert!(!shown.emu_running);
        assert!(!shown.reset_requested);
    }

    /// A run keeps what it holds while it runs, through a restart, and gives
    /// it back once its thread is done with the machine: the hypervisor, and
    /// the keep-alive that on a phone runs the foreground service keeping the
    /// app running with the screen off. The spinning VM runs on the
    /// interpreter: only the holds are under test, so no hypervisor is needed.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_run_gives_its_holds_back_once_it_is_over() {
        let bios = spinning_bios();
        let holdings = Holdings::default();
        let alpine = HeldBy {
            name: "Alpine".to_owned(),
        };
        let held = holdings
            .take(Exclusive::Hypervisor, alpine.clone())
            .expect("free");
        let changes = Arc::new(Mutex::new(Vec::new()));
        let keep_alive = KeepAlive::new(AliveEffect::Record(Arc::clone(&changes)));
        let kept_alive = || changes.lock().unwrap().clone();
        let display = Arc::new(Mutex::new(SharedDisplay::new()));
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);
        power_on_holding(
            &commands,
            &display,
            spinning_config(&bios),
            RunHolds {
                hypervisor: Some(held),
                disk: None,
                alive: keep_alive.take(),
            },
        );
        wait_until(|| display.lock().unwrap().emu_running);
        let xp = HeldBy {
            name: "Windows XP".to_owned(),
        };
        assert_eq!(
            holdings.take(Exclusive::Hypervisor, xp.clone()).err(),
            Some(alpine.clone()),
            "held while it runs"
        );
        assert_eq!(
            kept_alive(),
            [AliveChange::Started],
            "kept alive while it runs"
        );

        ask_for_a_restart(&display);
        wait_until(|| {
            let shown = display.lock().unwrap();
            !shown.reset_requested && shown.emu_running
        });
        assert_eq!(
            holdings.take(Exclusive::Hypervisor, xp.clone()).err(),
            Some(alpine),
            "held through the restart"
        );
        assert_eq!(
            kept_alive(),
            [AliveChange::Started],
            "kept alive through the restart"
        );

        stop(&display);
        drop(commands);
        let result = join_launcher(launcher);
        remove_test_file(&bios);
        assert!(result.is_ok());
        assert!(
            holdings.take(Exclusive::Hypervisor, xp).is_ok(),
            "given back once the run is over"
        );
        assert_eq!(
            kept_alive(),
            [AliveChange::Started, AliveChange::Stopped],
            "let go once the run is over"
        );
    }

    /// A VM as the shell holds it: its display, and the run control a test
    /// pauses it with.
    #[cfg(feature = "gui-egui")]
    struct TestVm {
        display: Arc<Mutex<SharedDisplay>>,
        control: Arc<RunControl>,
    }

    #[cfg(feature = "gui-egui")]
    impl TestVm {
        fn new() -> Self {
            let display = Arc::new(Mutex::new(SharedDisplay::new()));
            let control = control_for(&display);
            Self { display, control }
        }

        fn power_on(
            &self,
            commands: &mpsc::Sender<crate::app::NativeEmulatorCommand>,
            config: ResolvedConfig,
        ) {
            power_on_with(
                commands,
                &self.display,
                &self.control,
                config,
                holds_of_a_plain_power_on(),
            );
        }

        /// The shell's Restart (`VmSession::restart`).
        fn restart(&self) {
            self.display.lock().unwrap().reset_requested = true;
            self.control.end_run();
        }

        fn stop(&self) {
            signal_egui_stop(&self.display, &self.control);
        }

        fn ips(&self) -> u32 {
            self.display.lock().unwrap().ips
        }

        fn paused_snapshot(&self) -> Arc<crate::debugger::inspect::DebugSnapshot> {
            use crate::debugger::control::RunPhase;
            wait_until(|| {
                self.control.phase() == RunPhase::Paused && self.control.snapshot().is_some()
            });
            self.control.snapshot().expect("a paused run publishes")
        }

        /// Powered on the spinning BIOS and retiring instructions.
        fn spinning(
            commands: &mpsc::Sender<crate::app::NativeEmulatorCommand>,
            bios: &Path,
        ) -> Self {
            let vm = Self::new();
            vm.power_on(commands, spinning_config(bios));
            wait_until(|| vm.ips() > 0);
            vm
        }
    }

    /// A paused VM shows where its guest spins (the BIOS's `JMP $` at the
    /// reset vector, read from ROM), stops retiring instructions, and runs on
    /// when resumed.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_paused_vm_shows_where_its_guest_stopped_and_runs_on_when_resumed() {
        use crate::debugger::control::RunPhase;
        use crate::debugger::inspect::{MemoryTarget, ViewRequest};
        let bios = spinning_bios();
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);
        let vm = TestVm::spinning(&commands, &bios);

        vm.control.pause();
        let snapshot = vm.paused_snapshot();
        let boot = snapshot.cpus[0];
        assert_eq!(boot.mode, rusty_box::cpu::ExecutionMode::Real);
        assert_eq!(boot.registers.rip, 0xFFF0);
        assert_eq!(boot.segment_bases.cs, BxLinAddress::new(0xFFFF_0000));
        assert_eq!(snapshot.code[0].bytes, [0xEB, 0xFE]);
        assert_eq!(vm.ips(), 0, "a paused VM shows no rate");

        // Read again, elsewhere: the guest has not moved meanwhile.
        vm.control.set_view(ViewRequest {
            memory: MemoryTarget::Rsp,
            ..ViewRequest::default()
        });
        wait_until(|| {
            vm.control
                .snapshot()
                .is_some_and(|again| !Arc::ptr_eq(&again, &snapshot))
        });
        let again = vm.control.snapshot().expect("published");
        assert_eq!(again.cpus[0].registers.icount, boot.registers.icount);

        vm.control.resume();
        wait_until(|| vm.control.phase() == RunPhase::Running && vm.ips() > 0);

        vm.stop();
        drop(commands);
        let result = join_launcher(launcher);
        remove_test_file(&bios);
        assert!(result.is_ok());
        assert_eq!(vm.display.lock().unwrap().runtime_error, None);
    }

    /// A breakpoint set on a running VM pauses it before the instruction
    /// there, showing the processor that reached it; running on pauses it
    /// there again on the guest's next pass.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_breakpoint_set_on_a_running_vm_pauses_it_there() {
        let bios = spinning_bios();
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);
        let vm = TestVm::spinning(&commands, &bios);

        // The BIOS's `JMP $` at the reset vector: CS base FFFF0000 plus FFF0.
        let at = CodeBreakpoint::Linear(0xFFFF_FFF0);
        let hit = CodeBreakpointHit {
            cpu: 0,
            breakpoint: at,
            linear: 0xFFFF_FFF0,
        };
        vm.control.set_breakpoints(AppliedBreakpoints {
            set: vec![at],
            scopes: Vec::new(),
        });
        let snapshot = vm.paused_snapshot();
        assert_eq!(vm.control.stopped_at(), Some(hit));
        assert_eq!(snapshot.cpus[0].registers.rip, 0xFFF0);
        let icount = snapshot.cpus[0].registers.icount;

        vm.control.resume();
        wait_until(|| {
            vm.control.stopped_at() == Some(hit)
                && vm
                    .control
                    .snapshot()
                    .is_some_and(|again| again.cpus[0].registers.icount == icount + 1)
        });

        vm.stop();
        drop(commands);
        let result = join_launcher(launcher);
        remove_test_file(&bios);
        assert!(result.is_ok());
        assert_eq!(vm.display.lock().unwrap().runtime_error, None);
    }

    /// A breakpoint that is the owner's only where a program is loaded (a
    /// program's line) is run through where the bytes at the program's base
    /// are no image's; where its headers do not read, it stops the VM.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_breakpoint_scoped_to_a_program_not_loaded_here_is_run_through() {
        let bios = spinning_bios();
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);
        let vm = TestVm::spinning(&commands, &bios);

        let at = CodeBreakpoint::Linear(0xFFFF_FFF0);
        let scoped = |base: u64| AppliedBreakpoints {
            set: vec![at],
            scopes: vec![ScopedAddress {
                linear: 0xFFFF_FFF0,
                images: vec![PlacedImage {
                    base,
                    image: PeImageId {
                        time_date_stamp: 7,
                        size_of_image: 0x1_0000,
                    },
                }],
            }],
        };
        // The BIOS ROM's first bytes: they read, and are no image's headers.
        vm.control.set_breakpoints(scoped(0xFFFF_0000));
        // The machine takes the set, then runs on: the `JMP $` reaches the
        // breakpoint with every instruction.
        wait_until(|| vm.control.applied_breakpoints() == [at]);
        std::thread::sleep(std::time::Duration::from_millis(50));
        vm.control.pause();
        assert_eq!(
            vm.paused_snapshot().cpus[0].registers.rip,
            0xFFF0,
            "paused in the `JMP $`"
        );
        assert_eq!(
            vm.control.stopped_at(),
            None,
            "the program is not loaded at the ROM"
        );

        // Past the RAM, where nothing reads: nothing rules the program out.
        vm.control.set_breakpoints(scoped(0xD000_0000));
        vm.control.resume();
        let hit = CodeBreakpointHit {
            cpu: 0,
            breakpoint: at,
            linear: 0xFFFF_FFF0,
        };
        wait_until(|| vm.control.stopped_at() == Some(hit));

        vm.stop();
        drop(commands);
        let result = join_launcher(launcher);
        remove_test_file(&bios);
        assert!(result.is_ok());
        assert_eq!(vm.display.lock().unwrap().runtime_error, None);
    }

    #[cfg(feature = "gui-egui")]
    #[test]
    fn powering_off_a_paused_vm_ends_its_run() {
        let bios = spinning_bios();
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);
        let vm = TestVm::spinning(&commands, &bios);
        vm.control.pause();
        drop(vm.paused_snapshot());

        vm.stop();
        wait_until_the_run_is_over(&vm.display);

        drop(commands);
        let result = join_launcher(launcher);
        remove_test_file(&bios);
        assert!(result.is_ok());
    }

    #[cfg(feature = "gui-egui")]
    #[test]
    fn restarting_a_paused_vm_runs_it_again_unpaused() {
        use crate::debugger::control::{RunPhase, Wanted};
        let bios = spinning_bios();
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);
        let vm = TestVm::spinning(&commands, &bios);
        vm.control.pause();
        drop(vm.paused_snapshot());

        vm.restart();
        wait_until(|| {
            let shown = vm.display.lock().unwrap();
            !shown.reset_requested && shown.emu_running && shown.ips > 0
        });
        assert_eq!(vm.control.phase(), RunPhase::Running);
        assert_eq!(vm.control.wanted(), Wanted::Run);

        vm.stop();
        drop(commands);
        let result = join_launcher(launcher);
        remove_test_file(&bios);
        assert!(result.is_ok());
    }

    #[cfg(feature = "gui-egui")]
    #[test]
    fn closing_the_shell_while_a_vm_is_paused_ends_it() {
        let bios = spinning_bios();
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);
        let vm = TestVm::spinning(&commands, &bios);
        vm.control.pause();
        drop(vm.paused_snapshot());

        // The shell's sender goes with its window; the launcher stops every run.
        drop(commands);
        let result = join_launcher(launcher);
        remove_test_file(&bios);
        assert!(result.is_ok());
        assert!(!vm.display.lock().unwrap().emu_running);
    }

    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_step_retires_one_instruction_of_the_paused_guest() {
        let bios = spinning_bios();
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);
        let vm = TestVm::spinning(&commands, &bios);
        vm.control.pause();
        let before = vm.paused_snapshot();

        vm.control
            .step(crate::debugger::stepping::StepRequest::instruction_into(0));
        wait_until(|| {
            vm.control
                .snapshot()
                .is_some_and(|after| !Arc::ptr_eq(&after, &before))
        });
        let after = vm.control.snapshot().expect("published");
        assert_eq!(
            after.cpus[0].registers.icount,
            before.cpus[0].registers.icount + 1
        );
        assert_eq!(after.cpus[0].registers.rip, 0xFFF0, "JMP $ jumps to itself");

        vm.stop();
        drop(commands);
        let result = join_launcher(launcher);
        remove_test_file(&bios);
        assert!(result.is_ok());
    }

    /// RAM saved while the VM runs holds all of its RAM, and the VM runs on.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn ram_saved_while_the_vm_runs_holds_its_ram_and_the_vm_runs_on() {
        use crate::debugger::control::{DumpOutcome, DumpRequest, RunPhase};
        let bios = spinning_bios();
        let (commands, command_rx) = mpsc::channel();
        let launcher = spawn_launcher(command_rx);
        let vm = TestVm::spinning(&commands, &bios);
        let path = unique_temp_path("rusty-box-gui-ram-dump");

        assert_eq!(vm.control.request_dump(path.clone()), DumpRequest::Queued);
        let mut outcomes = Vec::new();
        wait_until(|| {
            outcomes.extend(vm.control.take_dump_outcomes());
            !outcomes.is_empty()
        });
        assert_eq!(
            outcomes,
            [DumpOutcome::Saved {
                path: path.clone(),
                bytes: 32 * 1024 * 1024
            }]
        );
        assert_eq!(
            fs::metadata(&path).expect("the dump").len(),
            32 * 1024 * 1024
        );
        wait_until(|| vm.control.phase() == RunPhase::Running && vm.ips() > 0);

        vm.stop();
        drop(commands);
        let result = join_launcher(launcher);
        remove_test_file(&bios);
        remove_test_file(&path);
        assert!(result.is_ok());
    }

    #[test]
    fn boot_sequence_pads_missing_devices_with_nothing() {
        assert_eq!(
            boot_sequence(&[BootDevice::Disk]),
            BootOrder::just(GuestBootDevice::Disk)
        );
        assert_eq!(
            boot_sequence(&[BootDevice::Cdrom, BootDevice::Disk]),
            BootOrder::new(
                GuestBootDevice::Cdrom,
                GuestBootDevice::Disk,
                GuestBootDevice::None
            )
        );
    }

    #[test]
    fn prequeues_enter_for_cdrom_first_boot() {
        assert!(should_prequeue_boot_enter(&[BootDevice::Cdrom]));
        assert!(should_prequeue_boot_enter(&[
            BootDevice::Cdrom,
            BootDevice::Disk
        ]));
        assert!(!should_prequeue_boot_enter(&[
            BootDevice::Disk,
            BootDevice::Cdrom
        ]));
        assert!(!should_prequeue_boot_enter(&[]));
    }

    fn resolved_disk(channel: usize, drive: usize) -> ResolvedDisk {
        ResolvedDisk {
            source: crate::config::DiskSource::default(),
            path: PathBuf::from("disk.img"),
            geometry_source: crate::config::DiskGeometrySource::Override,
            geometry: DiskGeometry {
                cylinders: 306,
                heads: 4,
                sectors_per_track: 17,
            },
            channel,
            drive,
            mode: DiskMode::Flat,
            creation: None,
        }
    }

    fn media_config(disk: Option<ResolvedDisk>, cdrom: Option<ResolvedCdrom>) -> PcConfig {
        PcConfig {
            disk,
            cdrom,
            ..disk_creation_config(PathBuf::from("disk.img"), false)
                .pc()
                .expect("a PC")
                .clone()
        }
    }

    #[test]
    fn rejects_out_of_range_ata_slots() {
        let config = media_config(Some(resolved_disk(2, 0)), None);
        assert!(matches!(
            resolve_media_slots(&config),
            Err(RunError::ValueOverflow {
                field: "disk.channel"
            })
        ));

        let config = media_config(
            None,
            Some(ResolvedCdrom {
                path: PathBuf::from("cdrom.iso"),
                channel: 0,
                drive: 2,
            }),
        );
        assert!(matches!(
            resolve_media_slots(&config),
            Err(RunError::ValueOverflow {
                field: "cdrom.drive"
            })
        ));
    }

    #[test]
    fn configured_channel_and_drive_name_an_ata_slot() {
        let config = media_config(
            Some(resolved_disk(0, 1)),
            Some(ResolvedCdrom {
                path: PathBuf::from("cdrom.iso"),
                channel: 1,
                drive: 0,
            }),
        );

        let slots = resolve_media_slots(&config).unwrap();

        assert_eq!(slots.disk, Some(AtaSlot::PRIMARY_SLAVE));
        assert_eq!(slots.cdrom, Some(AtaSlot::SECONDARY_MASTER));
    }

    #[test]
    fn rejects_disk_cdrom_same_ata_slot() {
        let config = media_config(
            Some(resolved_disk(0, 0)),
            Some(ResolvedCdrom {
                path: PathBuf::from("cdrom.iso"),
                channel: 0,
                drive: 0,
            }),
        );

        let error = resolve_media_slots(&config).unwrap_err();

        assert!(matches!(
            error,
            RunError::AtaSlotOccupied { path, slot }
                if path == PathBuf::from("cdrom.iso") && slot == AtaSlot::PRIMARY_MASTER
        ));
    }
}
