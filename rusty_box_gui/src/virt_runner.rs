//! The Arm `virt` machine's runs (`[vm] machine = "arm-virt"`): in the shell,
//! on the VM's window under its run control; and without the shell, on this
//! process's standard output and, for `display = "terminal"`, its terminal.
//!
//! Frontend pacing may delay a slice. Guest clocks and queued-input expiry
//! advance only with emulated ticks.

#[cfg(feature = "gui-egui")]
use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
#[cfg(feature = "gui-egui")]
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(feature = "gui-egui")]
use rusty_box::gui::{host_input::AbsolutePointerEvent, shared_display::SharedDisplay};
use rusty_box_aarch64::boot::LinuxImage;
use rusty_box_aarch64::machine::NoBoot;
use rusty_box_aarch64::{
    BatchOutcome, ClockHz, Disk, KeyboardInput, Levels, MachineBuilder, NoEl2, OwnedStorage,
    RamSize, Resolution, RunBudget, StopReason, VirtConfig, VirtMachine, WithEl2,
};
#[cfg(feature = "gui-egui")]
use rusty_box_aarch64::{Key, KeyAction, PointerInput, Refreshed};

use crate::config::{ArmBoot, ArmVirtConfig, DiskAccess, VirtDisk, Virtualization};
#[cfg(feature = "gui-egui")]
use crate::debugger::{
    control::{AfterRun, BetweenRuns, DebugNote, RunControl, Task},
    dump::dump_ram,
    search::FindOutcome,
    serve::{MachineAfter, Next, StepUnderWay},
    stepping::{StepKind, StepRequest, StepUnit},
};
use crate::error::{MediaKind, RunError};
use crate::runner::{Console, RunSummary, read_required_file};

/// The machine a run here builds, with the exception levels `L` names: every
/// run's code is generic over them, so each feature works the same on both.
type Virt<L> = VirtMachine<OwnedStorage, L>;

/// The machine a VM's settings build, as its `virt.virtualization` names it.
///
/// Closed (R5): one machine type for each [`Virtualization`]; a run matches
/// on it once and runs the same generic code on either. Each is boxed: a
/// machine is a quarter of a megabyte, kept on the heap rather than on the
/// run's thread stack.
enum Board {
    /// Without EL2, as QEMU's `virt` is without `virtualization=on`.
    NoEl2(Box<Virt<NoEl2>>),
    /// With EL2, as QEMU's `-M virt,virtualization=on`.
    WithEl2(Box<Virt<WithEl2>>),
}

/// How much guest time one slice covers.
///
/// The slice is the latency ceiling for every host action — "Power Off",
/// "Pause" and a keystroke are all seen between slices — and the grain the
/// pacing sleeps in. Ten milliseconds is under what a person notices on a
/// key; a run in a window steps by less when its pictures come faster
/// ([`window_slice`]).
const SLICE: Duration = Duration::from_millis(10);

/// How far guest time may fall behind the host's before the pacing stops
/// owing it: past this the guest is measured from now, so a guest that was
/// slower than real time for a while does not then race its timers to catch
/// up.
const MAX_LAG: Duration = Duration::from_millis(100);

/// How often the status bar's instruction rate is brought up to date.
#[cfg(feature = "gui-egui")]
const IPS_INTERVAL: Duration = Duration::from_secs(1);

/// How much guest time host input waits for a guest that takes none of it before it is
/// dropped: a guest that reads no input for that long (its driver not loaded
/// yet) is not then sent a burst of stale keystrokes. A burst the guest is
/// taking — a paste, or the keys one frame of the window delivers at once —
/// waits however long it is.
#[cfg(feature = "gui-egui")]
const STALE_INPUT: Duration = Duration::from_secs(2);

/// The most host input events of each kind that wait at once, which bounds
/// the memory a window can queue in under [`STALE_INPUT`]; past it the
/// oldest is dropped.
#[cfg(feature = "gui-egui")]
const INPUT_BACKLOG: usize = 1 << 16;

/// What a run boots, read from its files.
struct BootFiles {
    boot: BootImage,
}

/// EDK2 for QEMU's `virt` board (retrage/edk2-nightly RELEASEAARCH64_QEMU_EFI.fd),
/// shipped in the binary for [`ArmBoot::BuiltinFirmware`]; its licence is in
/// `THIRD-PARTY-LICENSES`.
const BUNDLED_EDK2: &[u8] = include_bytes!("../firmware/QEMU_EFI.fd");

enum BootImage {
    Firmware {
        code: Vec<u8>,
        vars: Option<VariableStore>,
    },
    Linux {
        kernel: Vec<u8>,
        kernel_path: PathBuf,
        initrd: Option<Vec<u8>>,
        command_line: String,
        device_tree: Option<Vec<u8>>,
    },
}

/// The UEFI variable store a firmware boot reads, and the file it is written
/// back to: QEMU's second flash bank, which keeps what the firmware programs
/// into it.
struct VariableStore {
    path: PathBuf,
    image: Vec<u8>,
}

impl VariableStore {
    /// The store at `path`, when a firmware boot names one.
    fn read(path: Option<&Path>) -> Result<Option<Self>, RunError> {
        match path {
            Some(path) => Ok(Some(Self {
                path: path.to_path_buf(),
                image: read_required_file(MediaKind::Variables, path)?,
            })),
            None => Ok(None),
        }
    }
}

impl BootFiles {
    fn read(config: &ArmVirtConfig) -> Result<Self, RunError> {
        let boot = match &config.boot {
            ArmBoot::Unset => return Err(RunError::MissingVirtBoot),
            ArmBoot::Firmware { code, vars } => BootImage::Firmware {
                code: read_required_file(MediaKind::Firmware, code)?,
                vars: VariableStore::read(vars.as_deref())?,
            },
            ArmBoot::BuiltinFirmware { vars } => BootImage::Firmware {
                code: BUNDLED_EDK2.to_vec(),
                vars: VariableStore::read(vars.as_deref())?,
            },
            ArmBoot::Linux {
                kernel,
                initrd,
                command_line,
                device_tree,
            } => BootImage::Linux {
                kernel: read_required_file(MediaKind::Kernel, kernel)?,
                kernel_path: kernel.clone(),
                initrd: match initrd {
                    Some(path) => Some(read_required_file(MediaKind::Initrd, path)?),
                    None => None,
                },
                command_line: command_line.clone(),
                device_tree: match device_tree {
                    Some(path) => Some(read_required_file(MediaKind::DeviceTree, path)?),
                    None => None,
                },
            },
        };
        Ok(Self { boot })
    }

    /// Writes the variable store back to its file when the firmware changed
    /// it, as QEMU's flash keeps what is programmed into it.
    fn persist<L: Levels>(&self, machine: &Virt<L>) -> Result<(), RunError> {
        let BootImage::Firmware {
            vars: Some(store), ..
        } = &self.boot
        else {
            return Ok(());
        };
        let now = machine.variable_store();
        let unchanged = now
            .split_at_checked(store.image.len())
            .is_some_and(|(image, rest)| {
                image == store.image.as_slice() && rest.iter().all(|&byte| byte == ERASED_FLASH)
            });
        if unchanged {
            return Ok(());
        }
        std::fs::write(&store.path, now).map_err(|source| RunError::VariableStoreWrite {
            path: store.path.clone(),
            source,
        })
    }
}

/// What erased flash reads as: the padding past a variable-store image
/// shorter than its bank.
const ERASED_FLASH: u8 = 0xFF;

/// The machine `config` describes, booting `files`: with EL2 when its
/// `virtualization` is on, the one place the setting picks a machine type.
fn build(config: &ArmVirtConfig, files: &BootFiles) -> Result<Board, RunError> {
    let board = board(config)?;
    match config.virtualization {
        Virtualization::Off => boot(board, files).map(|machine| Board::NoEl2(Box::new(machine))),
        Virtualization::On => {
            boot(board.with_el2(), files).map(|machine| Board::WithEl2(Box::new(machine)))
        }
    }
}

/// The board `config` describes, its devices plugged in, before it is told
/// what to boot.
fn board<'i>(config: &ArmVirtConfig) -> Result<MachineBuilder<'i, NoBoot>, RunError> {
    let virt_config = VirtConfig {
        ips: ClockHz::new(u64::from(config.ips))
            .ok_or(RunError::ZeroValue { field: "virt.ips" })?,
        cpu: config.cpu,
        spectre: config.spectre,
        counter: config.counter,
        gic: config.gic,
        gic_version: config.gic_version,
        interrupts: config.interrupts,
        transport_order: config.transport_order,
        layout: config.layout,
        ..VirtConfig::DEFAULT
    };
    let ram = RamSize::mib(u64::from(config.memory_mib)).ok_or(RunError::InvalidVirtMemory {
        memory_mib: config.memory_mib,
    })?;
    let mut builder = MachineBuilder::new(virt_config).ram(ram);
    if let Some(size) = config.display {
        builder = builder.virtio_display(Resolution::new(size.width, size.height));
    }
    if config.keyboard {
        builder = builder.virtio_keyboard();
    }
    if config.tablet {
        builder = builder.virtio_tablet();
    }
    if let Some(disk) = &config.disk {
        builder = builder.virtio_disk(open_disk(disk)?);
    }
    Ok(builder)
}

/// The machine `builder` makes, booting `files`.
fn boot<'i, L: Levels>(
    mut builder: MachineBuilder<'i, NoBoot, L>,
    files: &'i BootFiles,
) -> Result<Virt<L>, RunError> {
    let built = match &files.boot {
        BootImage::Firmware { code, vars } => {
            let mut builder = builder.firmware(code);
            if let Some(store) = vars {
                builder = builder.variables(&store.image);
            }
            builder.build()
        }
        BootImage::Linux {
            kernel,
            kernel_path,
            initrd,
            command_line,
            device_tree,
        } => {
            if let Some(tree) = device_tree {
                builder = builder.device_tree(tree);
            }
            let image = LinuxImage::parse(kernel).map_err(|source| RunError::VirtKernel {
                path: kernel_path.clone(),
                source,
            })?;
            let mut builder = builder.linux(image).command_line(command_line);
            if let Some(initrd) = initrd {
                builder = builder.initrd(initrd);
            }
            builder.build()
        }
    };
    built.map_err(|source| RunError::VirtBuild { source })
}

/// The disk `disk` names, opened as QEMU opens a raw image (block/file-posix.c
/// `raw_open_common`): for reading and writing, or, when the guest may not
/// write it (`readonly=on`), for reading alone, so a file the host lets this
/// process only read can still be one.
fn open_disk(disk: &VirtDisk) -> Result<Disk, RunError> {
    use rusty_box_bximage::disk::DiskAccess as ImageAccess;
    use rusty_box_bximage::files::{self, FileImage};
    let image_error = |source| RunError::DiskImage {
        path: disk.path.clone(),
        source,
    };
    if let Some(snapshot) = &disk.source.snapshot {
        let key = snapshot.key().map_err(RunError::SnapshotSelector)?;
        let image = files::open_snapshot(&disk.path, key).map_err(image_error)?;
        return Ok(Disk::from_attachment(image));
    }
    let access = match disk.access {
        DiskAccess::ReadWrite => ImageAccess::ReadWrite,
        DiskAccess::ReadOnly => ImageAccess::ReadOnly,
    };
    let opened = files::open_as(
        &disk.path,
        access,
        disk.source.attachment_selection(&disk.path),
    )
    .map_err(image_error)?;
    let opened = match opened {
        FileImage::Raw(file) => Disk::file(file).map_err(|source| RunError::MediaAttach {
            kind: MediaKind::Disk,
            path: disk.path.clone(),
            source,
        })?,
        FileImage::Qcow2(disk) => Disk::from_attachment(disk),
    };
    Ok(match disk.access {
        DiskAccess::ReadWrite => opened,
        DiskAccess::ReadOnly => opened.read_only(),
    })
}

/// Logs the host error the guest's disk last met, which the guest was told
/// of as an I/O error (QEMU's `BLOCK_IO_ERROR` event, `rerror=report`).
fn report_disk_error<L: Levels>(machine: &mut Virt<L>, config: &ArmVirtConfig) {
    let (Some(disk), Some(named)) = (machine.disk_mut(), &config.disk) else {
        return;
    };
    if let Some(error) = disk.take_image_error() {
        tracing::warn!(
            "the guest was told of an image error on its disk {}: {error}",
            named.path.display()
        );
    }
    if let Some(error) = disk.take_io_error() {
        tracing::warn!(
            "the guest was told of an I/O error on its disk {}: {error}",
            named.path.display()
        );
    }
}

/// Makes what the guest wrote to its disk durable, as QEMU does when it
/// closes a drive (block.c `bdrv_close` flushing it).
fn close_disk<L: Levels>(machine: &mut Virt<L>, config: &ArmVirtConfig) -> Result<(), RunError> {
    report_disk_error(machine, config);
    let (Some(disk), Some(named)) = (machine.disk_mut(), &config.disk) else {
        return Ok(());
    };
    disk.flush().map_err(|source| RunError::DiskFlush {
        path: named.path.clone(),
        source,
    })
}

/// `slice` of guest time in ticks at `ips`, never none.
fn slice_ticks(ips: u32, slice: Duration) -> u64 {
    let ticks = u128::from(ips) * slice.as_nanos() / 1_000_000_000;
    u64::try_from(ticks).unwrap_or(u64::MAX).max(1)
}

/// The slice a run in a window steps by: [`SLICE`], or half the time
/// between pictures when that is shorter, so a picture due is shown within
/// half a frame of its time rather than at the next whole slice.
#[cfg(feature = "gui-egui")]
fn window_slice(refresh: crate::config::RefreshHz) -> Duration {
    SLICE.min(refresh.interval() / 2)
}

/// Keeps guest time from running ahead of the host's. A waiting processor
/// skips to its next timer deadline (`Virt::ticks_to_next_timer_deadline`),
/// so without this an idle guest's clock races: a held key auto-repeats at
/// the guest's rate for as long as the host takes to deliver its release.
struct Pacer {
    since: Instant,
    since_ticks: u64,
    ips: u64,
}

impl Pacer {
    fn new<L: Levels>(machine: &Virt<L>, ips: u32) -> Self {
        Self {
            since: Instant::now(),
            since_ticks: machine.ticks(),
            ips: u64::from(ips),
        }
    }

    /// Measures from here: after a pause, the host time the machine stood
    /// still is not owed to it.
    fn restart<L: Levels>(&mut self, machine: &Virt<L>) {
        self.since = Instant::now();
        self.since_ticks = machine.ticks();
    }

    /// Sleeps off guest time that ran ahead of the host's; forgives a lag
    /// past [`MAX_LAG`].
    fn keep_pace<L: Levels>(&mut self, machine: &Virt<L>) {
        let ticks = machine.ticks().saturating_sub(self.since_ticks);
        let nanos = u128::from(ticks) * 1_000_000_000 / u128::from(self.ips);
        let guest = Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX));
        let host = self.since.elapsed();
        match guest.checked_sub(host) {
            Some(ahead) => std::thread::sleep(ahead.min(SLICE)),
            None if host - guest > MAX_LAG => self.restart(machine),
            None => {}
        }
    }
}

/// Whether a slice's end lets the machine run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settled {
    RunOn,
    /// The guest switched itself off, or its only processor.
    Over,
}

/// How `outcome` leaves the machine. Every stop the runs here never ask for
/// is refused rather than run past: there is no exit address, no debugging
/// stop and no stop flag on the machine, and a guest's reset request resets
/// it in place, as QEMU's does.
fn settle(outcome: BatchOutcome) -> Result<Settled, RunError> {
    match outcome.stop {
        StopReason::BudgetExhausted | StopReason::Halted => Ok(Settled::RunOn),
        StopReason::PoweredOff | StopReason::ProcessorOff => Ok(Settled::Over),
        stop @ (StopReason::StopRequested
        | StopReason::ExitReached
        | StopReason::ResetRequested
        | StopReason::Undefined(_)
        | StopReason::BusFault { .. }) => Err(RunError::VirtStopped { stop }),
    }
}

/// The guest's serial output since the last call.
fn take_serial_output<L: Levels>(machine: &mut Virt<L>) -> Vec<u8> {
    match machine.serial(0) {
        Some(mut port) => port.take_output().collect(),
        None => Vec::new(),
    }
}

/// `bytes` on standard output, which every run mirrors the guest's serial
/// console to, as the PC's runs do.
fn mirror_to_stdout(bytes: &[u8]) {
    let mut out = io::stdout();
    if let Err(error) = out.write_all(bytes).and_then(|()| out.flush()) {
        tracing::warn!("serial stdout mirror failed: {error}");
    }
}

// ── without the shell ──

/// Runs the machine `config` describes until the guest switches it off: its
/// serial console on standard output and, for [`Console::Terminal`], this
/// terminal's keys sent to it. The terminal leaves the run as QEMU's
/// `-nographic` console does, on Ctrl-A then X; Ctrl-A twice sends one.
pub(crate) fn run_on_console(
    config: ArmVirtConfig,
    console: Console,
) -> Result<RunSummary, RunError> {
    let files = BootFiles::read(&config)?;
    match build(&config, &files)? {
        Board::NoEl2(mut machine) => console_run(&config, &files, &mut *machine, console),
        Board::WithEl2(mut machine) => console_run(&config, &files, &mut *machine, console),
    }
}

/// [`run_on_console`] on the machine it built.
fn console_run<L: Levels>(
    config: &ArmVirtConfig,
    files: &BootFiles,
    machine: &mut Virt<L>,
    console: Console,
) -> Result<RunSummary, RunError> {
    let mut terminal = match console {
        Console::Headless => None,
        Console::Terminal => Some(RawTerminal::enter()),
    };
    let ran = drive_on_console(machine, config, terminal.as_mut());
    drop(terminal);
    finish(config, files, machine, ran)
}

/// [`run_on_console`]'s loop, until the guest switches the board off, the
/// terminal leaves, or the board stops where no run asked it to.
fn drive_on_console<L: Levels>(
    machine: &mut Virt<L>,
    config: &ArmVirtConfig,
    mut terminal: Option<&mut RawTerminal>,
) -> Result<(), RunError> {
    let slice = slice_ticks(config.ips, SLICE);
    let mut pacer = Pacer::new(machine, config.ips);
    loop {
        let outcome = machine.step(RunBudget::Ticks(rusty_box_aarch64::VmDuration::from_ticks(
            slice,
        )));
        report_disk_error(machine, config);
        let output = take_serial_output(machine);
        if !output.is_empty() {
            mirror_to_stdout(&output);
        }
        if let Some(terminal) = terminal.as_deref_mut() {
            match terminal.pump(machine) {
                Pumped::RunOn => {}
                Pumped::Quit => return Ok(()),
            }
        }
        match settle(outcome)? {
            Settled::RunOn => pacer.keep_pace(machine),
            Settled::Over => return Ok(()),
        }
    }
}

/// A run's end, however it came: the variable store is written back and
/// the disk made durable whether or not the run failed — QEMU's flash keeps
/// what the firmware programmed, and its drives are flushed as they close,
/// whatever ends the VM. Of the failures, the run's own is the one
/// reported, then the variable store's, then the disk's; the others are
/// logged.
fn finish<L: Levels>(
    config: &ArmVirtConfig,
    files: &BootFiles,
    machine: &mut Virt<L>,
    ran: Result<(), RunError>,
) -> Result<RunSummary, RunError> {
    let persisted = files.persist(machine);
    let closed = close_disk(machine, config);
    let mut failures = [ran.err(), persisted.err(), closed.err()]
        .into_iter()
        .flatten();
    match failures.next() {
        None => Ok(RunSummary {
            instructions_executed: Some(machine.instructions()),
        }),
        Some(reported) => {
            for logged in failures {
                tracing::warn!("{logged}");
            }
            Err(reported)
        }
    }
}

/// What the terminal asked of the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pumped {
    RunOn,
    Quit,
}

/// The most bytes one key sends: an xterm function key's escape sequence,
/// or a character's UTF-8 with an Alt prefix.
const LONGEST_KEY_BYTES: usize = 8;

/// The process's terminal in raw mode for as long as this lives, so every
/// key reaches the guest rather than the line discipline.
struct RawTerminal {
    raw: bool,
    /// Ctrl-A was pressed and the next key is the escape's.
    escaped: bool,
    /// Whether the terminal is still read for keys.
    input: TerminalInput,
}

/// Whether the console run still reads keys from the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalInput {
    /// Keys are read and sent to the guest.
    Open,
    /// Reading failed (stdin is no terminal, or it went away): the run goes
    /// on with no keys, the failure reported once.
    Closed,
}

impl RawTerminal {
    fn enter() -> Self {
        let raw = match crossterm::terminal::enable_raw_mode() {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    "the terminal could not be put in raw mode ({error}); keys reach the guest a line at a time"
                );
                false
            }
        };
        Self {
            raw,
            escaped: false,
            input: TerminalInput::Open,
        }
    }

    /// Stop reading the terminal after `error`, reporting it once.
    fn close_input(&mut self, error: &std::io::Error) {
        tracing::warn!(
            "the terminal could not be read ({error}); the guest gets no keys from it for the rest of the run"
        );
        self.input = TerminalInput::Closed;
    }

    /// Sends the keys pressed since the last call to `machine`'s serial
    /// console. Keys wait in the terminal while the console's input is too
    /// full for the longest one, so none is cut.
    fn pump<L: Levels>(&mut self, machine: &mut Virt<L>) -> Pumped {
        use crossterm::event::{self, Event, KeyEventKind};
        loop {
            match self.input {
                TerminalInput::Open => {}
                TerminalInput::Closed => return Pumped::RunOn,
            }
            let room = machine.serial(0).map_or(0, |port| port.input_room());
            if room < LONGEST_KEY_BYTES {
                return Pumped::RunOn;
            }
            match event::poll(Duration::ZERO) {
                Ok(true) => {}
                Ok(false) => return Pumped::RunOn,
                Err(error) => {
                    self.close_input(&error);
                    return Pumped::RunOn;
                }
            }
            let key = match event::read() {
                Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => key,
                Ok(_) => continue,
                Err(error) => {
                    self.close_input(&error);
                    return Pumped::RunOn;
                }
            };
            match self.key(machine, key) {
                Pumped::RunOn => {}
                Pumped::Quit => return Pumped::Quit,
            }
        }
    }

    fn key<L: Levels>(&mut self, machine: &mut Virt<L>, key: crossterm::event::KeyEvent) -> Pumped {
        use crossterm::event::{KeyCode, KeyModifiers};
        const CTRL_A: u8 = 0x01;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let control_byte = match key.code {
            KeyCode::Char(c) if control && (c.is_ascii_alphabetic() || "@[\\]^_".contains(c)) => {
                Some((c.to_ascii_uppercase() as u8) & 0x1F)
            }
            _ => None,
        };
        if self.escaped {
            self.escaped = false;
            return match (key.code, control_byte) {
                (_, Some(CTRL_A)) => {
                    send_bytes(machine, &[CTRL_A]);
                    Pumped::RunOn
                }
                (KeyCode::Char('x' | 'X'), None) => Pumped::Quit,
                // QEMU's other escapes drive its monitor, which this has none of.
                _ => Pumped::RunOn,
            };
        }
        if control_byte == Some(CTRL_A) {
            self.escaped = true;
            return Pumped::RunOn;
        }
        let mut bytes = Vec::with_capacity(LONGEST_KEY_BYTES);
        if alt {
            bytes.push(0x1B);
        }
        if let Some(byte) = control_byte {
            bytes.push(byte);
            send_bytes(machine, &bytes);
            return Pumped::RunOn;
        }
        let named = match key.code {
            KeyCode::Char(c) => {
                let mut utf8 = [0u8; 4];
                bytes.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
                send_bytes(machine, &bytes);
                return Pumped::RunOn;
            }
            KeyCode::Enter => rusty_box_aarch64::Key::Enter,
            KeyCode::Backspace => rusty_box_aarch64::Key::Backspace,
            KeyCode::Tab => rusty_box_aarch64::Key::Tab,
            KeyCode::Esc => rusty_box_aarch64::Key::Esc,
            KeyCode::Up => rusty_box_aarch64::Key::Up,
            KeyCode::Down => rusty_box_aarch64::Key::Down,
            KeyCode::Left => rusty_box_aarch64::Key::Left,
            KeyCode::Right => rusty_box_aarch64::Key::Right,
            KeyCode::Home => rusty_box_aarch64::Key::Home,
            KeyCode::End => rusty_box_aarch64::Key::End,
            KeyCode::PageUp => rusty_box_aarch64::Key::PageUp,
            KeyCode::PageDown => rusty_box_aarch64::Key::PageDown,
            KeyCode::Insert => rusty_box_aarch64::Key::Insert,
            KeyCode::Delete => rusty_box_aarch64::Key::Delete,
            KeyCode::F(number) => match function_key(number) {
                Some(key) => key,
                None => return Pumped::RunOn,
            },
            // Keys a terminal reports that send nothing on an xterm.
            _ => return Pumped::RunOn,
        };
        if !bytes.is_empty() {
            send_bytes(machine, &bytes);
        }
        if !machine.terminal_keyboard().tap(named) {
            tracing::warn!("the serial console refused {named:?}");
        }
        Pumped::RunOn
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        if self.raw {
            // The teardown path has no one to hand an error to, and a
            // terminal left raw is worth saying out loud.
            if let Err(error) = crossterm::terminal::disable_raw_mode() {
                tracing::warn!("terminal left in raw mode: {error}");
            }
        }
    }
}

/// F1 to F12.
fn function_key(number: u8) -> Option<rusty_box_aarch64::Key> {
    use rusty_box_aarch64::Key;
    const KEYS: [Key; 12] = [
        Key::F1,
        Key::F2,
        Key::F3,
        Key::F4,
        Key::F5,
        Key::F6,
        Key::F7,
        Key::F8,
        Key::F9,
        Key::F10,
        Key::F11,
        Key::F12,
    ];
    KEYS.get(usize::from(number).checked_sub(1)?).copied()
}

/// Sends `bytes` to the serial console, which [`RawTerminal::pump`] made
/// room for.
fn send_bytes<L: Levels>(machine: &mut Virt<L>, bytes: &[u8]) {
    let taken = machine.keyboard().bytes(bytes);
    if taken < bytes.len() {
        tracing::warn!(
            "the serial console took {taken} of a key's {} bytes",
            bytes.len()
        );
    }
}

// ── in the shell ──

/// One run of the machine `config` describes, on the VM window `display`,
/// under the shell's run `control`: paused, stepped, dumped and ended from
/// there. Returns once the guest switches itself off or the shell ends the
/// run.
#[cfg(feature = "gui-egui")]
pub(crate) fn run_in_shell(
    config: &ArmVirtConfig,
    display: &Arc<Mutex<SharedDisplay>>,
    control: &Arc<RunControl>,
) -> Result<RunSummary, RunError> {
    let files = BootFiles::read(config)?;
    match build(config, &files)? {
        Board::NoEl2(mut machine) => shell_run(config, &files, &mut *machine, display, control),
        Board::WithEl2(mut machine) => shell_run(config, &files, &mut *machine, display, control),
    }
}

/// [`run_in_shell`] on the machine it built.
#[cfg(feature = "gui-egui")]
fn shell_run<L: Levels>(
    config: &ArmVirtConfig,
    files: &BootFiles,
    machine: &mut Virt<L>,
    display: &Arc<Mutex<SharedDisplay>>,
    control: &RunControl,
) -> Result<RunSummary, RunError> {
    let mut window = ShellWindow::open(display, machine, config.refresh, config.ips);
    let ran = drive_in_shell(machine, config, &mut window, control);
    finish(config, files, machine, ran)
}

/// [`run_in_shell`]'s loop, until the guest switches the board off, the
/// shell ends the run, or the board stops where no run asked it to.
#[cfg(feature = "gui-egui")]
fn drive_in_shell<L: Levels>(
    machine: &mut Virt<L>,
    config: &ArmVirtConfig,
    window: &mut ShellWindow<'_>,
    control: &RunControl,
) -> Result<(), RunError> {
    let slice = slice_ticks(config.ips, window_slice(config.refresh));
    let mut pacer = Pacer::new(machine, config.ips);
    let stop_flag = Arc::clone(control.stop_flag());
    loop {
        if stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            match control.after_run(machine.power().state().into()) {
                AfterRun::End => return Ok(()),
                AfterRun::Serve => match serve(machine, control, window)? {
                    Next::Resume => {
                        pacer.restart(machine);
                        window.restart_rate(machine);
                        continue;
                    }
                    Next::End => return Ok(()),
                },
            }
        }
        let outcome = machine.step(RunBudget::Ticks(rusty_box_aarch64::VmDuration::from_ticks(
            slice,
        )));
        report_disk_error(machine, config);
        window.pump_input(machine);
        window.present(machine, Presenting::WhenDue);
        match settle(outcome)? {
            Settled::RunOn => pacer.keep_pace(machine),
            Settled::Over => return Ok(()),
        }
    }
}

/// Serves the shell until it lets the machine run on or ends the run.
#[cfg(feature = "gui-egui")]
fn serve<L: Levels>(
    machine: &mut Virt<L>,
    control: &RunControl,
    window: &mut ShellWindow<'_>,
) -> Result<Next, RunError> {
    loop {
        match control.next_between_runs() {
            BetweenRuns::Perform(task) => match perform(machine, control, window, task)? {
                MachineAfter::Live => {}
                MachineAfter::Over => return Ok(Next::End),
            },
            BetweenRuns::Resume => return Ok(Next::Resume),
            BetweenRuns::End => return Ok(Next::End),
        }
    }
}

/// Performs `task` on `machine`, which is between runs. The Debugger page
/// reads a PC; this machine has none of its views, so a pause publishes no
/// snapshot and a search is answered as one with no debugger.
#[cfg(feature = "gui-egui")]
fn perform<L: Levels>(
    machine: &mut Virt<L>,
    control: &RunControl,
    window: &mut ShellWindow<'_>,
    task: Task,
) -> Result<MachineAfter, RunError> {
    match task {
        Task::Refresh => {
            // A paused machine retires nothing, and the status bar says so.
            window.show_ips(0);
            window.present(machine, Presenting::Now);
            Ok(MachineAfter::Live)
        }
        Task::Step(request) => {
            let _finished = StepUnderWay { control };
            match request {
                StepRequest {
                    kind: StepKind::Into,
                    unit: StepUnit::Instruction,
                    cpu: _,
                } => {
                    let outcome = machine.step(RunBudget::Instructions(
                        rusty_box_aarch64::InstructionCount::new(1),
                    ));
                    window.present(machine, Presenting::Now);
                    Ok(match settle(outcome)? {
                        Settled::RunOn => MachineAfter::Live,
                        Settled::Over => MachineAfter::Over,
                    })
                }
                StepRequest { .. } => {
                    control.note_refusal(DebugNote::NeedsPc);
                    Ok(MachineAfter::Live)
                }
            }
        }
        Task::ApplyBreakpoints(set) => {
            if !set.is_empty() {
                control.note_refusal(DebugNote::NeedsPc);
            }
            Ok(MachineAfter::Live)
        }
        Task::CopyImages(request) => {
            for module in request.modules {
                control.xrefs().fail(
                    module.key,
                    "an Arm board has no debugger to copy a module through".to_owned(),
                );
            }
            Ok(MachineAfter::Live)
        }
        Task::DumpRam(path) => {
            control.record_dump(dump_ram(machine, &path, || control.ending()));
            Ok(MachineAfter::Live)
        }
        Task::Find(_) => {
            control.record_find(FindOutcome::NoDebugger);
            Ok(MachineAfter::Live)
        }
    }
}

/// Whether the frame and the instruction rate are presented now or when
/// their interval is up.
#[cfg(feature = "gui-egui")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Presenting {
    WhenDue,
    Now,
}

/// The VM's window as a run of this machine drives it: the host input the
/// shell queued, waiting until the guest takes it; and the frame, the serial
/// console and the instruction rate going the other way.
#[cfg(feature = "gui-egui")]
struct ShellWindow<'d> {
    display: &'d Arc<Mutex<SharedDisplay>>,
    keys: VecDeque<(Key, KeyAction)>,
    pointer: VecDeque<AbsolutePointerEvent>,
    serial: VecDeque<u8>,
    /// The guest's serial output as the log shows it.
    serial_text: Utf8Carry,
    /// When the guest last took input, or had none waiting for it.
    input_taken: u64,
    stale_ticks: u64,
    /// The time between two pictures, as the VM's refresh rate sets it.
    frame_interval: Duration,
    last_frame: Instant,
    last_rate: Instant,
    rate_from: u64,
}

#[cfg(feature = "gui-egui")]
impl<'d> ShellWindow<'d> {
    /// Takes over `display` for a run of `machine`, showing its picture
    /// `refresh` times a second: the picture starts empty until the guest
    /// draws one.
    fn open<L: Levels>(
        display: &'d Arc<Mutex<SharedDisplay>>,
        machine: &Virt<L>,
        refresh: crate::config::RefreshHz,
        ips: u32,
    ) -> Self {
        if let Ok(mut shown) = display.lock() {
            shown.ips = 0;
            shown.framebuffer.fill(0);
            shown.fb_dirty = true;
        }
        Self {
            display,
            keys: VecDeque::new(),
            pointer: VecDeque::new(),
            serial: VecDeque::new(),
            serial_text: Utf8Carry::default(),
            input_taken: machine.ticks(),
            stale_ticks: slice_ticks(ips, STALE_INPUT),
            frame_interval: refresh.interval(),
            last_frame: Instant::now(),
            last_rate: Instant::now(),
            rate_from: machine.instructions(),
        }
    }

    /// Takes the input the shell queued and sends the guest as much as it
    /// will take, in order; the rest waits for the next slice. Input the
    /// guest has taken none of for [`STALE_INPUT`] is dropped.
    fn pump_input<L: Levels>(&mut self, machine: &mut Virt<L>) {
        if let Ok(mut shown) = self.display.lock() {
            for (key, pressed) in shown.pending_keys.drain(..) {
                let action = if pressed {
                    KeyAction::Press
                } else {
                    KeyAction::Release
                };
                push_bounded(&mut self.keys, (key, action));
            }
            for event in shown.pending_pointer.drain(..) {
                push_bounded(&mut self.pointer, event);
            }
            for byte in shown.drain_serial_input() {
                push_bounded(&mut self.serial, byte);
            }
            // The board has no relative mouse; the window queues its moves
            // only when it shows no tablet, and nothing here can take them.
            shown.pending_mouse.clear();
        }
        let waiting = self.keys.len() + self.pointer.len() + self.serial.len();
        while let Some(&(key, action)) = self.keys.front() {
            if !machine.keyboard().key(key, action) {
                break;
            }
            self.keys.pop_front();
        }
        match machine.pointer() {
            Some(mut tablet) => {
                while let Some(&event) = self.pointer.front() {
                    let taken = match event {
                        AbsolutePointerEvent::MoveTo(pos) => tablet.move_to(pos),
                        AbsolutePointerEvent::Button(button, action) => {
                            tablet.button(button, action)
                        }
                        AbsolutePointerEvent::Wheel(steps) => tablet.wheel(steps),
                    };
                    if !taken {
                        break;
                    }
                    self.pointer.pop_front();
                }
            }
            None => self.pointer.clear(),
        }
        if !self.serial.is_empty() {
            if let Some(mut port) = machine.serial(0) {
                let waiting = self.serial.make_contiguous();
                let taken = port.send(waiting);
                self.serial.drain(..taken);
            }
        }
        let left = self.keys.len() + self.pointer.len() + self.serial.len();
        let now = machine.ticks();
        if left == 0 || left < waiting || now < self.input_taken {
            self.input_taken = now;
        } else if now - self.input_taken >= self.stale_ticks {
            tracing::debug!(
                "the guest took no input for {STALE_INPUT:?}; {left} waiting events were dropped"
            );
            self.keys.clear();
            self.pointer.clear();
            self.serial.clear();
            self.input_taken = now;
        }
    }

    /// Hands the window the guest's serial output, and the frame and the
    /// instruction rate when `when` says so.
    fn present<L: Levels>(&mut self, machine: &mut Virt<L>, when: Presenting) {
        let output = take_serial_output(machine);
        if !output.is_empty() {
            mirror_to_stdout(&output);
            let text = self.serial_text.decode(&output);
            if !text.is_empty() {
                if let Ok(mut shown) = self.display.lock() {
                    shown.append_serial_log(&text);
                }
            }
        }
        if when == Presenting::Now || self.last_frame.elapsed() >= self.frame_interval {
            self.last_frame = Instant::now();
            if let Some(mut screen) = machine.display() {
                if let Ok(mut shown) = self.display.lock() {
                    match screen.refresh(&mut *shown) {
                        Refreshed::Frame => shown.fb_dirty = true,
                        Refreshed::Unchanged => {}
                    }
                }
            }
        }
        if when == Presenting::WhenDue && self.last_rate.elapsed() >= IPS_INTERVAL {
            let instructions = machine.instructions();
            let per_second = instructions.saturating_sub(self.rate_from) as f64
                / self.last_rate.elapsed().as_secs_f64();
            self.show_ips(per_second as u32);
            self.rate_from = instructions;
            self.last_rate = Instant::now();
        }
    }

    /// Measures the instruction rate from here: the time a pause stood still
    /// is not the guest's.
    fn restart_rate<L: Levels>(&mut self, machine: &Virt<L>) {
        self.rate_from = machine.instructions();
        self.last_rate = Instant::now();
    }

    fn show_ips(&mut self, ips: u32) {
        if let Ok(mut shown) = self.display.lock() {
            shown.ips = ips;
        }
    }
}

/// A byte stream decoded as UTF-8 a piece at a time: a character whose bytes
/// a piece ends inside waits for the rest, rather than showing as two
/// replacement characters; a byte that starts no character shows as one.
#[cfg(feature = "gui-egui")]
#[derive(Debug, Default)]
struct Utf8Carry {
    /// The start of a character the last piece ended inside.
    partial: Vec<u8>,
}

#[cfg(feature = "gui-egui")]
impl Utf8Carry {
    /// The text `bytes` completes, after what the last call held back.
    fn decode(&mut self, bytes: &[u8]) -> String {
        self.partial.extend_from_slice(bytes);
        let mut text = String::new();
        let mut rest = self.partial.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    text.push_str(valid);
                    rest = &[];
                    break;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    text.push_str(&String::from_utf8_lossy(valid));
                    match error.error_len() {
                        // The piece ends inside a character.
                        None => {
                            rest = after;
                            break;
                        }
                        Some(len) => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            rest = after.get(len..).unwrap_or_default();
                        }
                    }
                }
            }
        }
        self.partial = rest.to_vec();
        text
    }
}

/// Queues `item`, dropping the oldest past [`INPUT_BACKLOG`].
#[cfg(feature = "gui-egui")]
fn push_bounded<T>(queue: &mut VecDeque<T>, item: T) {
    if queue.len() == INPUT_BACKLOG {
        queue.pop_front();
        tracing::debug!("{INPUT_BACKLOG} input events are waiting; the oldest was dropped");
    }
    queue.push_back(item);
}

/// Guest images the tests boot.
#[cfg(test)]
pub(crate) mod test_images {
    /// An arm64 Linux `Image` whose kernel does one thing: switch the
    /// machine off through PSCI `SYSTEM_OFF` on `virt`'s HVC conduit, which
    /// a board without EL2 has.
    pub(crate) fn power_off_kernel() -> Vec<u8> {
        image_of(&[
            0xD280_0100, // movz x0, #0x0008
            0xF2B0_8000, // movk x0, #0x8400, lsl #16: PSCI SYSTEM_OFF
            0xD400_0002, // hvc #0
            0x1400_0000, // b .
        ])
    }

    /// An arm64 Linux `Image` whose kernel reads `CurrentEL` and switches
    /// the machine off through PSCI `SYSTEM_OFF` on the conduit the level
    /// it entered at has: `SMC` at EL2 (a board with EL2 takes PSCI on
    /// `SMC`, `HVC` being the guest hypervisor's), and `HVC` at EL1 after a
    /// `NOP`, so the instructions it retires say which it entered at.
    pub(crate) fn current_el_power_off_kernel() -> Vec<u8> {
        image_of(&[
            0xD538_4241, // mrs x1, CurrentEL
            0xD280_0100, // movz x0, #0x0008
            0xF2B0_8000, // movk x0, #0x8400, lsl #16: PSCI SYSTEM_OFF
            0xF100_203F, // cmp x1, #8: CurrentEL.EL is 2
            0x5400_0061, // b.ne at_el1
            0xD400_0003, // smc #0
            0x1400_0000, // b .
            0xD503_201F, // at_el1: nop
            0xD400_0002, // hvc #0
            0x1400_0000, // b .
        ])
    }

    /// The instructions `code`, behind the boot protocol's header
    /// (`image_size` zero: loaded at the legacy offset), whose first word
    /// branches past the header to them.
    fn image_of(code: &[u32]) -> Vec<u8> {
        const HEADER_LEN: usize = 64;
        let mut image = vec![0u8; HEADER_LEN];
        image[0..4].copy_from_slice(&0x1400_0010u32.to_le_bytes()); // b #64
        image[56..60].copy_from_slice(b"ARM\x64");
        for word in code {
            image.extend_from_slice(&word.to_le_bytes());
        }
        image
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VirtioDisplaySize;

    /// A file of `bytes` no other test of this process uses, removed when
    /// dropped.
    struct ScratchFile(PathBuf);

    impl ScratchFile {
        fn new(name: &str, bytes: &[u8]) -> Self {
            static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rusty-box-gui-virt-{}-{sequence}-{name}",
                std::process::id()
            ));
            std::fs::write(&path, bytes).expect("write the scratch file");
            Self(path)
        }
    }

    impl Drop for ScratchFile {
        fn drop(&mut self) {
            match std::fs::remove_file(&self.0) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => panic!("failed to remove {}: {error}", self.0.display()),
            }
        }
    }

    fn kernel_board(kernel: &ScratchFile) -> ArmVirtConfig {
        ArmVirtConfig {
            boot: ArmBoot::Linux {
                kernel: kernel.0.clone(),
                initrd: None,
                command_line: String::new(),
                device_tree: None,
            },
            ..ArmVirtConfig::blank()
        }
    }

    /// The machine `board` holds, which a VM that leaves virtualization off
    /// builds.
    fn no_el2(board: Board) -> Virt<NoEl2> {
        match board {
            Board::NoEl2(machine) => *machine,
            Board::WithEl2(_) => panic!("a VM with virtualization off was built with EL2"),
        }
    }

    /// `CurrentEL` as a guest reads it on `machine`, with the processor at
    /// the level the board started it at.
    fn current_el_a_guest_reads<L: Levels>(machine: &mut Virt<L>) -> u64 {
        const MRS_X1_CURRENTEL: u32 = 0xD538_4241;
        let at = rusty_box_aarch64::board::RAM_BASE;
        machine
            .mem_write(at, &MRS_X1_CURRENTEL.to_le_bytes())
            .expect("in RAM");
        machine.reg_write(rusty_box_aarch64::Reg::Pc, at);
        let stepped = machine.step(RunBudget::Instructions(
            rusty_box_aarch64::InstructionCount::new(1),
        ));
        assert_eq!(stepped.stop, StopReason::BudgetExhausted);
        machine.reg_read(rusty_box_aarch64::Reg::X1)
    }

    /// The VM's virtualization decides the machine the runner builds: with
    /// it on, either processor has EL2 and its guest is entered there,
    /// `CurrentEL` reading EL2 (8); off, the guest is entered at EL1 (4).
    #[test]
    fn the_board_starts_the_guest_at_el2_when_the_vms_virtualization_is_on() {
        const EL1: u64 = 1 << 2;
        const EL2: u64 = 2 << 2;
        let kernel = ScratchFile::new("Image", &test_images::power_off_kernel());
        for cpu in rusty_box_aarch64::CpuModel::ALL {
            for virtualization in Virtualization::ALL {
                let config = ArmVirtConfig {
                    cpu,
                    virtualization,
                    ..kernel_board(&kernel)
                };
                let files = BootFiles::read(&config).expect("the kernel");
                let read = match (build(&config, &files).expect("the machine"), virtualization) {
                    (Board::NoEl2(mut machine), Virtualization::Off) => {
                        current_el_a_guest_reads(&mut *machine)
                    }
                    (Board::WithEl2(mut machine), Virtualization::On) => {
                        current_el_a_guest_reads(&mut *machine)
                    }
                    (Board::NoEl2(_), Virtualization::On)
                    | (Board::WithEl2(_), Virtualization::Off) => {
                        panic!(
                            "{cpu:?}, virtualization {virtualization}: the other machine was built"
                        )
                    }
                };
                let want = match virtualization {
                    Virtualization::Off => EL1,
                    Virtualization::On => EL2,
                };
                assert_eq!(read, want, "{cpu:?}, virtualization {virtualization}");
            }
        }
    }

    /// What a run of [`test_images::current_el_power_off_kernel`] retires
    /// before the board is off: one instruction more when it was entered at
    /// EL1 and called PSCI with `HVC` than at EL2 calling it with `SMC`.
    fn current_el_kernel_instructions(virtualization: Virtualization) -> u64 {
        match virtualization {
            Virtualization::Off => 7,
            Virtualization::On => 6,
        }
    }

    /// A console run of a VM with virtualization on enters its kernel at
    /// EL2, where the board's firmware takes PSCI on `SMC`: the kernel
    /// switches the board off from there.
    #[test]
    fn a_console_run_with_virtualization_enters_the_kernel_at_el2() {
        let kernel = ScratchFile::new("Image", &test_images::current_el_power_off_kernel());
        for virtualization in Virtualization::ALL {
            let config = ArmVirtConfig {
                virtualization,
                ..kernel_board(&kernel)
            };

            let summary = run_on_console(config, Console::Headless).expect("the run");

            assert_eq!(
                summary.instructions_executed,
                Some(current_el_kernel_instructions(virtualization)),
                "virtualization {virtualization}"
            );
        }
    }

    #[test]
    fn a_kernel_that_switches_the_board_off_ends_a_console_run() {
        let kernel = ScratchFile::new("Image", &test_images::power_off_kernel());

        let summary = run_on_console(kernel_board(&kernel), Console::Headless).expect("the run");

        assert_eq!(summary.instructions_executed, Some(3), "movz, movk, hvc");
    }

    #[test]
    fn a_board_with_nothing_to_boot_is_refused() {
        assert!(matches!(
            run_on_console(ArmVirtConfig::blank(), Console::Headless),
            Err(RunError::MissingVirtBoot)
        ));
    }

    #[test]
    fn a_file_that_is_not_an_arm64_image_is_refused_with_its_path() {
        let kernel = ScratchFile::new("bzImage", &[0x4D, 0x5A, 0, 0, 0, 0, 0, 0]);

        match run_on_console(kernel_board(&kernel), Console::Headless) {
            Err(RunError::VirtKernel { path, .. }) => assert_eq!(path, kernel.0),
            other => panic!("not refused as a kernel: {other:?}"),
        }
    }

    /// Firmware that did not program its variable store leaves the store's
    /// file as it was: not rewritten, and not grown to the bank's size.
    #[test]
    fn an_unprogrammed_variable_store_is_not_written_back() {
        // Firmware boots from flash at address 0; the image is the power-off
        // kernel's code, which needs no header there.
        let code = test_images::power_off_kernel().split_off(64);
        let firmware = ScratchFile::new("QEMU_EFI.fd", &code);
        let vars = ScratchFile::new("vars.fd", &[0x5A; 4096]);
        let board = ArmVirtConfig {
            boot: ArmBoot::Firmware {
                code: firmware.0.clone(),
                vars: Some(vars.0.clone()),
            },
            ..ArmVirtConfig::blank()
        };

        run_on_console(board, Console::Headless).expect("the run");

        assert_eq!(std::fs::read(&vars.0).expect("the store"), vec![0x5A; 4096]);
    }

    #[test]
    fn only_a_switched_off_board_ends_a_run_and_a_stop_nobody_asked_for_is_refused() {
        let outcome = |stop| BatchOutcome {
            progress: rusty_box_aarch64::Progress::Instructions(
                rusty_box_aarch64::InstructionCount::new(0),
            ),
            stop,
        };
        for stop in [StopReason::BudgetExhausted, StopReason::Halted] {
            assert_eq!(
                settle(outcome(stop)).expect("runs on"),
                Settled::RunOn,
                "{stop:?}"
            );
        }
        for stop in [StopReason::PoweredOff, StopReason::ProcessorOff] {
            assert_eq!(
                settle(outcome(stop)).expect("ends"),
                Settled::Over,
                "{stop:?}"
            );
        }
        for stop in [
            StopReason::StopRequested,
            StopReason::ExitReached,
            StopReason::ResetRequested,
            StopReason::BusFault { pc: 0, addr: 0 },
        ] {
            assert!(
                matches!(settle(outcome(stop)), Err(RunError::VirtStopped { stop: refused }) if refused == stop),
                "{stop:?}"
            );
        }
    }

    #[test]
    fn a_slice_is_its_guest_time_in_ticks_and_never_none() {
        assert_eq!(slice_ticks(50_000_000, SLICE), 500_000);
        assert_eq!(slice_ticks(1, SLICE), 1);
    }

    /// At 60 pictures a second a window steps by half a frame, so each
    /// picture shows within half a frame of its time; at a slow rate it
    /// steps by the usual slice.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_window_steps_by_half_a_frame_when_that_is_shorter() {
        let at = |hz| window_slice(crate::config::RefreshHz::new(hz).expect("a rate"));
        assert_eq!(at(60), Duration::from_secs(1) / 120);
        assert_eq!(at(25), SLICE);
    }

    /// The board is built with the processor the VM names: its `MIDR_EL1`,
    /// and the counter frequency it reads at reset.
    #[test]
    fn the_board_runs_the_processor_the_vm_names() {
        let kernel = ScratchFile::new("Image", &test_images::power_off_kernel());
        for model in rusty_box_aarch64::CpuModel::ALL {
            let config = ArmVirtConfig {
                cpu: model,
                ..kernel_board(&kernel)
            };
            let files = BootFiles::read(&config).expect("the kernel");
            let machine = no_el2(build(&config, &files).expect("the machine"));
            let midr = machine.sysreg_read(rusty_box_aarch64::SysReg::MIDR_EL1);
            let cntfrq = machine.sysreg_read(rusty_box_aarch64::SysReg::CNTFRQ_EL0);
            let want = match model {
                rusty_box_aarch64::CpuModel::CortexA57 => (0x411F_D073, 1_000_000_000),
                rusty_box_aarch64::CpuModel::Armv9p2 => (0x000F_0520, 1_000_000_000),
            };
            assert_eq!((midr, cntfrq), (Ok(want.0), Ok(want.1)), "{model:?}");
        }
    }

    /// The board's firmware answers the speculation workarounds as the VM
    /// names: a guest's `SMCCC_ARCH_FEATURES` of `SMCCC_ARCH_WORKAROUND_1`
    /// reads 1 (not required), 0 (mitigated) or NOT_SUPPORTED (unreported).
    #[test]
    fn the_board_answers_the_speculation_report_the_vm_names() {
        const HVC: u32 = 0xD400_0002;
        const ARCH_FEATURES: u64 = 0x8000_0001;
        const ARCH_WORKAROUND_1: u64 = 0x8000_8000;
        const NOT_SUPPORTED: u64 = u64::MAX;
        let kernel = ScratchFile::new("Image", &test_images::power_off_kernel());
        for (report, answer) in [
            (rusty_box_aarch64::SpectreReport::NotRequired, 1),
            (rusty_box_aarch64::SpectreReport::Mitigated, 0),
            (rusty_box_aarch64::SpectreReport::Unreported, NOT_SUPPORTED),
        ] {
            let config = ArmVirtConfig {
                spectre: report,
                ..kernel_board(&kernel)
            };
            let files = BootFiles::read(&config).expect("the kernel");
            let mut machine = no_el2(build(&config, &files).expect("the machine"));
            let at = rusty_box_aarch64::board::RAM_BASE;
            machine.mem_write(at, &HVC.to_le_bytes()).expect("in RAM");
            machine.reg_write(rusty_box_aarch64::Reg::Pc, at);
            machine.reg_write(rusty_box_aarch64::Reg::X0, ARCH_FEATURES);
            machine.reg_write(rusty_box_aarch64::Reg::X1, ARCH_WORKAROUND_1);
            let stepped = machine.step(rusty_box_aarch64::RunBudget::Instructions(
                rusty_box_aarch64::InstructionCount::new(1),
            ));
            assert_eq!(
                stepped.stop,
                rusty_box_aarch64::StopReason::BudgetExhausted,
                "{report:?}: the call returns"
            );
            assert_eq!(
                machine.reg_read(rusty_box_aarch64::Reg::X0),
                answer,
                "{report:?}"
            );
        }
    }

    /// The board has the counter rate, the GIC and the interrupt map the VM
    /// names: `CNTFRQ_EL0` reads the rate, a guest's load of `GICD_TYPER`
    /// the SPIs, and one of `MSI_TYPER` the GICv2m frame's.
    #[test]
    fn the_board_has_the_counter_and_gic_the_vm_names() {
        const LDR_W0_X1: u32 = 0xB940_0020;
        let kernel = ScratchFile::new("Image", &test_images::power_off_kernel());
        let spis = rusty_box_aarch64::SpiCount::new(64).expect("a count");
        let config = ArmVirtConfig {
            counter: rusty_box_aarch64::CounterRate::new(24_000_000).expect("a rate"),
            gic: rusty_box_aarch64::GicShape {
                spis,
                priority_bits: rusty_box_aarch64::PriorityBits::Four,
            },
            interrupts: rusty_box_aarch64::InterruptMap {
                msi: rusty_box_aarch64::MsiSpis {
                    first: rusty_box_aarch64::Spi::new(40).expect("an SPI"),
                    count: rusty_box_aarch64::MsiExtent::Count(
                        rusty_box_aarch64::MsiCount::new(20).expect("a count"),
                    ),
                },
                ..rusty_box_aarch64::InterruptMap::DEFAULT
            },
            ..kernel_board(&kernel)
        };
        let files = BootFiles::read(&config).expect("the kernel");
        let mut machine = no_el2(build(&config, &files).expect("the machine"));
        assert_eq!(
            machine.sysreg_read(rusty_box_aarch64::SysReg::CNTFRQ_EL0),
            Ok(24_000_000)
        );
        let at = rusty_box_aarch64::board::RAM_BASE;
        machine
            .mem_write(at, &LDR_W0_X1.to_le_bytes())
            .expect("in RAM");
        machine.reg_write(rusty_box_aarch64::Reg::Pc, at);
        machine.reg_write(
            rusty_box_aarch64::Reg::X1,
            rusty_box_aarch64::board::GIC_DIST_BASE + 4,
        );
        let stepped = machine.step(rusty_box_aarch64::RunBudget::Instructions(
            rusty_box_aarch64::InstructionCount::new(1),
        ));
        assert_eq!(stepped.stop, rusty_box_aarch64::StopReason::BudgetExhausted);
        assert_eq!(
            machine.reg_read(rusty_box_aarch64::Reg::X0) & 0x1F,
            u64::from(spis.get() / 32),
            "GICD_TYPER.ITLinesNumber"
        );
        machine.reg_write(rusty_box_aarch64::Reg::Pc, at);
        machine.reg_write(
            rusty_box_aarch64::Reg::X1,
            rusty_box_aarch64::board::GIC_V2M_BASE + 8,
        );
        let stepped = machine.step(rusty_box_aarch64::RunBudget::Instructions(
            rusty_box_aarch64::InstructionCount::new(1),
        ));
        assert_eq!(stepped.stop, rusty_box_aarch64::StopReason::BudgetExhausted);
        assert_eq!(
            machine.reg_read(rusty_box_aarch64::Reg::X0),
            (72 << 16) | 20,
            "MSI_TYPER: 20 SPIs from INTID 72"
        );
    }

    /// The disk sits behind the transport the VM's transport order gives it,
    /// where the VM's device layout puts that transport: the guest reads its
    /// `DeviceID`, 2, at the first transport by default and at the last in
    /// the order of the last free, on either layout.
    #[test]
    fn the_disk_sits_where_the_vms_transport_order_and_layout_put_it() {
        const LDR_W0_X1: u32 = 0xB940_0020;
        let kernel = ScratchFile::new("Image", &test_images::power_off_kernel());
        let image = ScratchFile::new("order.img", &[0; 512]);
        let device_id =
            |machine: &mut Virt<NoEl2>, layout: rusty_box_aarch64::DeviceLayout, slot: u8| {
                let at = rusty_box_aarch64::board::RAM_BASE;
                machine
                    .mem_write(at, &LDR_W0_X1.to_le_bytes())
                    .expect("in RAM");
                machine.reg_write(rusty_box_aarch64::Reg::Pc, at);
                machine.reg_write(
                    rusty_box_aarch64::Reg::X1,
                    layout.windows().virtio.transport(slot).base.get() + 8,
                );
                let stepped = machine.step(rusty_box_aarch64::RunBudget::Instructions(
                    rusty_box_aarch64::InstructionCount::new(1),
                ));
                assert_eq!(stepped.stop, rusty_box_aarch64::StopReason::BudgetExhausted);
                machine.reg_read(rusty_box_aarch64::Reg::X0)
            };
        for layout in rusty_box_aarch64::DeviceLayout::ALL {
            // The board's own layout's 4 transports, QEMU's 32.
            let last = layout.windows().virtio.count.get() - 1;
            for (order, disk_slot, empty_slot) in [
                (rusty_box_aarch64::TransportOrder::FirstFree, 0, last),
                (rusty_box_aarch64::TransportOrder::LastFree, last, 0),
            ] {
                let config = ArmVirtConfig {
                    transport_order: order,
                    layout,
                    interrupts: rusty_box_aarch64::InterruptMap::own(layout),
                    disk: Some(VirtDisk {
                        source: crate::config::DiskSource::default(),
                        path: image.0.clone(),
                        access: DiskAccess::ReadWrite,
                    }),
                    ..kernel_board(&kernel)
                };
                let files = BootFiles::read(&config).expect("the kernel");
                let mut machine = no_el2(build(&config, &files).expect("the machine"));
                assert_eq!(
                    device_id(&mut machine, layout, disk_slot),
                    2,
                    "{layout}, {order:?}: the disk"
                );
                assert_eq!(
                    device_id(&mut machine, layout, empty_slot),
                    0,
                    "{layout}, {order:?}: nothing"
                );
            }
        }
    }

    /// The board's virtio-blk is over the file the VM names: the guest sees
    /// its length in whole sectors, the last one padded, and may write it
    /// unless the VM makes it read-only.
    #[test]
    fn the_board_runs_on_the_disk_the_vm_names() {
        let kernel = ScratchFile::new("Image", &test_images::power_off_kernel());
        let image = ScratchFile::new("disk.img", &[0xA5; 3 * 512 + 1]);
        for (access, device) in [
            (DiskAccess::ReadWrite, rusty_box_aarch64::Access::ReadWrite),
            (DiskAccess::ReadOnly, rusty_box_aarch64::Access::ReadOnly),
        ] {
            let config = ArmVirtConfig {
                disk: Some(VirtDisk {
                    source: crate::config::DiskSource::default(),
                    path: image.0.clone(),
                    access,
                }),
                ..kernel_board(&kernel)
            };
            let files = BootFiles::read(&config).expect("the kernel");
            let machine = no_el2(build(&config, &files).expect("the machine"));
            let disk = machine.disk().expect("a disk");
            assert_eq!((disk.sectors(), disk.access()), (4, device), "{access:?}");
        }
    }

    /// A file the host lets this process only read can be a read-only disk:
    /// the image is opened for reading alone. (A process that permissions do
    /// not bind, root's, could open it for writing too.)
    #[test]
    fn a_file_this_process_may_only_read_is_a_read_only_disk() {
        let kernel = ScratchFile::new("Image", &test_images::power_off_kernel());
        let image = ScratchFile::new("readable.img", &[0; 512]);
        let writable = std::fs::metadata(&image.0)
            .expect("the image")
            .permissions();
        let mut readable = writable.clone();
        readable.set_readonly(true);
        std::fs::set_permissions(&image.0, readable).expect("make the image read-only");
        let config = ArmVirtConfig {
            disk: Some(VirtDisk {
                source: crate::config::DiskSource::default(),
                path: image.0.clone(),
                access: DiskAccess::ReadOnly,
            }),
            ..kernel_board(&kernel)
        };

        let files = BootFiles::read(&config).expect("the kernel");
        let built = build(&config, &files);
        std::fs::set_permissions(&image.0, writable).expect("give the image back its permissions");
        let machine = no_el2(built.expect("the machine"));
        assert_eq!(
            machine.disk().map(|disk| disk.access()),
            Some(rusty_box_aarch64::Access::ReadOnly)
        );
    }

    #[test]
    fn a_disk_that_cannot_be_opened_is_refused_with_its_path() {
        let kernel = ScratchFile::new("Image", &test_images::power_off_kernel());
        let missing = std::env::temp_dir().join(format!(
            "rusty-box-gui-virt-{}-absent.img",
            std::process::id()
        ));
        let config = ArmVirtConfig {
            disk: Some(VirtDisk {
                source: crate::config::DiskSource::default(),
                path: missing.clone(),
                access: DiskAccess::ReadOnly,
            }),
            ..kernel_board(&kernel)
        };

        match run_on_console(config, Console::Headless) {
            Err(RunError::DiskImage {
                path,
                source: rusty_box_bximage::files::FileImageError::Open { source },
            }) => {
                assert_eq!((path, source.kind()), (missing, io::ErrorKind::NotFound));
            }
            other => panic!("not refused as a disk: {other:?}"),
        }
    }

    /// A built machine whose serial console takes the terminal's keys.
    fn console_machine() -> (Virt<NoEl2>, ScratchFile) {
        let kernel = ScratchFile::new("Image", &test_images::power_off_kernel());
        let config = kernel_board(&kernel);
        let files = BootFiles::read(&config).expect("the kernel");
        (no_el2(build(&config, &files).expect("the machine")), kernel)
    }

    fn key(
        code: crossterm::event::KeyCode,
        modifiers: crossterm::event::KeyModifiers,
    ) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, modifiers)
    }

    fn room(machine: &mut Virt<NoEl2>) -> usize {
        machine.serial(0).expect("the UART").input_room()
    }

    /// Keys reach the serial console as an xterm sends them: an arrow as its
    /// three-byte escape sequence, a control chord as its control byte.
    #[test]
    fn a_terminal_key_reaches_the_console_as_an_xterm_sends_it() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let (mut machine, _kernel) = console_machine();
        let mut terminal = RawTerminal {
            raw: false,
            escaped: false,
            input: TerminalInput::Open,
        };
        let empty = room(&mut machine);

        assert_eq!(
            terminal.key(&mut machine, key(KeyCode::Up, KeyModifiers::NONE)),
            Pumped::RunOn
        );
        assert_eq!(room(&mut machine), empty - 3, "ESC [ A");
        assert_eq!(
            terminal.key(&mut machine, key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Pumped::RunOn
        );
        assert_eq!(room(&mut machine), empty - 4, "Ctrl-C is one byte");
        assert_eq!(
            terminal.key(&mut machine, key(KeyCode::Char('é'), KeyModifiers::NONE)),
            Pumped::RunOn
        );
        assert_eq!(room(&mut machine), empty - 6, "é is two bytes of UTF-8");
    }

    /// A terminal whose reading failed is read no more: the run goes on and
    /// the guest's console gets nothing from it.
    #[test]
    fn a_closed_terminal_sends_the_guest_nothing() {
        let (mut machine, _kernel) = console_machine();
        let mut terminal = RawTerminal {
            raw: false,
            escaped: false,
            input: TerminalInput::Closed,
        };
        let empty = room(&mut machine);

        assert_eq!(terminal.pump(&mut machine), Pumped::RunOn);
        assert_eq!(room(&mut machine), empty);
        assert_eq!(terminal.input, TerminalInput::Closed);
    }

    /// Ctrl-A starts QEMU's console escape: X then leaves the run, a second
    /// Ctrl-A sends one, and nothing of the escape reaches the guest.
    #[test]
    fn ctrl_a_x_leaves_the_run_and_ctrl_a_twice_sends_one() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let (mut machine, _kernel) = console_machine();
        let mut terminal = RawTerminal {
            raw: false,
            escaped: false,
            input: TerminalInput::Open,
        };
        let empty = room(&mut machine);
        let ctrl_a = key(KeyCode::Char('a'), KeyModifiers::CONTROL);

        assert_eq!(terminal.key(&mut machine, ctrl_a), Pumped::RunOn);
        assert_eq!(terminal.key(&mut machine, ctrl_a), Pumped::RunOn);
        assert_eq!(room(&mut machine), empty - 1, "one Ctrl-A");

        assert_eq!(terminal.key(&mut machine, ctrl_a), Pumped::RunOn);
        assert_eq!(
            terminal.key(&mut machine, key(KeyCode::Char('x'), KeyModifiers::NONE)),
            Pumped::Quit
        );
        assert_eq!(room(&mut machine), empty - 1, "the escape sent nothing");
    }

    #[test]
    fn function_keys_are_f1_to_f12_and_nothing_past() {
        assert_eq!(function_key(1), Some(rusty_box_aarch64::Key::F1));
        assert_eq!(function_key(12), Some(rusty_box_aarch64::Key::F12));
        assert_eq!(function_key(0), None);
        assert_eq!(function_key(13), None);
    }

    /// The shell's run drives the window until the guest switches the board
    /// off, with every device plugged in, on the machine the VM's
    /// virtualization names: entered at EL2 with it on, at EL1 off.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_shell_run_drives_the_window_until_the_guest_switches_off() {
        let kernel = ScratchFile::new("Image", &test_images::current_el_power_off_kernel());
        let image = ScratchFile::new("shell.img", &[0; 512]);
        for virtualization in Virtualization::ALL {
            let config = ArmVirtConfig {
                virtualization,
                display: Some(VirtioDisplaySize {
                    width: 640,
                    height: 480,
                }),
                keyboard: true,
                tablet: true,
                disk: Some(VirtDisk {
                    source: crate::config::DiskSource::default(),
                    path: image.0.clone(),
                    access: DiskAccess::ReadWrite,
                }),
                ..kernel_board(&kernel)
            };
            let display = Arc::new(Mutex::new(SharedDisplay::new()));
            let control = Arc::new(RunControl::new(Arc::new(
                std::sync::atomic::AtomicBool::new(false),
            )));
            control.begin_run(crate::debugger::control::RunStart::PowerOn);

            let summary = run_in_shell(&config, &display, &control).expect("the run");

            assert_eq!(
                summary.instructions_executed,
                Some(current_el_kernel_instructions(virtualization)),
                "virtualization {virtualization}"
            );
        }
    }

    /// A character whose bytes two slices split shows once, whole; a byte
    /// that starts no character shows as one replacement character.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn serial_text_split_inside_a_character_shows_it_whole() {
        let mut text = Utf8Carry::default();
        let box_drawing = "─".as_bytes();

        assert_eq!(text.decode(&[b'a', box_drawing[0]]), "a");
        assert_eq!(text.decode(&box_drawing[1..]), "─");
        assert_eq!(text.decode(&[0xFF, b'b']), "\u{FFFD}b");
        assert_eq!(text.decode(b""), "");
    }

    /// A window and a machine built from `config`, booting the power-off
    /// kernel, which never loads an input driver.
    #[cfg(feature = "gui-egui")]
    fn window_over<'d>(
        config: &ArmVirtConfig,
        display: &'d Arc<Mutex<SharedDisplay>>,
    ) -> (Virt<NoEl2>, ShellWindow<'d>) {
        let files = BootFiles::read(config).expect("the kernel");
        let machine = no_el2(build(config, &files).expect("the machine"));
        let window = ShellWindow::open(display, &machine, config.refresh, config.ips);
        (machine, window)
    }

    /// `count` taps of A, as one frame of the window queues a typed burst.
    #[cfg(feature = "gui-egui")]
    fn queue_taps(display: &Mutex<SharedDisplay>, count: usize) {
        let mut shown = display.lock().unwrap();
        for _ in 0..count {
            shown.pending_keys.push((Key::A, true));
            shown.pending_keys.push((Key::A, false));
        }
    }

    /// A burst the guest is taking reaches it whole, however long: here the
    /// serial console's terminal, which takes every key at once.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_burst_of_keys_the_guest_takes_reaches_it_whole() {
        let kernel = ScratchFile::new("Image", &test_images::power_off_kernel());
        let config = kernel_board(&kernel);
        let display = Arc::new(Mutex::new(SharedDisplay::new()));
        let (mut machine, mut window) = window_over(&config, &display);
        let empty = room(&mut machine);

        queue_taps(&display, 200);
        window.pump_input(&mut machine);

        assert!(window.keys.is_empty());
        assert_eq!(
            room(&mut machine),
            empty - 200,
            "every tap typed its letter"
        );
    }

    /// A burst a guest is not taking yet (its virtio keyboard has no driver)
    /// waits whole, and is dropped only once the guest has taken none of it
    /// for `STALE_INPUT`.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn a_burst_of_keys_waits_whole_until_it_goes_stale() {
        let kernel = ScratchFile::new("Image", &test_images::power_off_kernel());
        let config = ArmVirtConfig {
            keyboard: true,
            ..kernel_board(&kernel)
        };
        let display = Arc::new(Mutex::new(SharedDisplay::new()));
        let (mut machine, mut window) = window_over(&config, &display);

        queue_taps(&display, 200);
        window.pump_input(&mut machine);
        assert_eq!(window.keys.len(), 400, "none taken, none dropped");

        assert_eq!(window.stale_ticks, u64::from(config.ips) * 2);
        window.stale_ticks = 1;
        window.pump_input(&mut machine);
        assert_eq!(window.keys.len(), 400, "no guest time passed");
        let _ = machine.step(RunBudget::Instructions(
            rusty_box_aarch64::InstructionCount::new(1),
        ));
        window.pump_input(&mut machine);
        assert!(window.keys.is_empty(), "stale input is dropped");
    }

    /// Input a guest has not taken waits, oldest first, and past the backlog
    /// the oldest goes.
    #[cfg(feature = "gui-egui")]
    #[test]
    fn the_input_backlog_keeps_the_newest_events() {
        let mut queue = VecDeque::new();
        for event in 0..INPUT_BACKLOG + 2 {
            push_bounded(&mut queue, event);
        }
        assert_eq!(queue.len(), INPUT_BACKLOG);
        assert_eq!(queue.front(), Some(&2));
        assert_eq!(queue.back(), Some(&(INPUT_BACKLOG + 1)));
    }
}
