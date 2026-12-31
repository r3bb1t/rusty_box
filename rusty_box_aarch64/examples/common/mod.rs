//! What the example boot programs share: the options every run takes, a
//! console script (wait for text, type keys), the run loop that streams the
//! guest's UART to stdout while following the script, and the end-of-run
//! report.

use std::collections::VecDeque;
use std::io::{IsTerminal, Read, Write};
use std::process::ExitCode;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::Instant;

use rusty_box_aarch64::cpu::DebugStops;
use rusty_box_aarch64::{
    CpuModel, CursorPos, DeviceLayout, Dimensions, Disk, DisplaySink, GicVersion, GuestStorage,
    InterruptMap, KeyboardInput, Levels, MachineBuilder, MsiCount, MsiExtent, Redraw, Refreshed,
    Reg, Resolution, Rgb, RunBudget, Spi, StopReason, SysReg, TilePos, TransportOrder, Typed,
    VgaTextModeInfo, VirtMachine,
};
use rusty_box_core::ClockHz;

/// Ticks per step: how often the console is drained and typed keys are
/// delivered.
const SLICE_TICKS: u64 = 4_000_000;

/// The stack the thread that builds and runs a machine is given. A
/// `VirtMachine` is about 750 KiB (its trace cache is on the heap), and a
/// build moves it by value a few times, past the 1 MiB a Windows main
/// thread has; tests take the same floor from `RUST_MIN_STACK` in
/// `.cargo/config.toml`.
const MACHINE_STACK_BYTES: usize = 16 * 1024 * 1024;

/// Run `program` on a thread with [`MACHINE_STACK_BYTES`] of stack and
/// return its exit code; a panic or a thread that cannot start is a
/// failure.
pub fn on_machine_thread<F>(program: F) -> ExitCode
where
    F: FnOnce() -> ExitCode + Send + 'static,
{
    let thread = std::thread::Builder::new()
        .name("machine".to_owned())
        .stack_size(MACHINE_STACK_BYTES)
        .spawn(program);
    match thread.map(std::thread::JoinHandle::join) {
        Ok(Ok(code)) => code,
        Ok(Err(_)) => {
            eprintln!("the machine thread panicked");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("cannot start the machine thread: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Which keyboard a script types on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keys {
    /// The machine's keyboard: the virtio keyboard if one is plugged in,
    /// else the terminal's.
    Machine,
    /// The keyboard of the terminal on the UART.
    Terminal,
}

/// One step of the console script.
pub enum Action {
    /// Wait until this text has appeared on the console.
    Until(Vec<u8>),
    /// Type this text on a keyboard.
    Type(Keys, String),
}

/// Whether the processor has EL2, as `--virtualization` asks (QEMU
/// `virtualization=on`): the command line's choice between a machine of
/// [`NoEl2`](rusty_box_aarch64::NoEl2) and one of
/// [`WithEl2`](rusty_box_aarch64::WithEl2), two types a boot program builds
/// apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Virtualization {
    Off,
    On,
}

/// What types on the guest's console besides the script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleInput {
    /// The script alone; the run ends when the script completes.
    Script,
    /// The script, then the host terminal (`--interactive`): what is typed
    /// there goes to the UART's terminal byte for byte, and the run goes on
    /// until the machine stops or [`QUIT_BYTE`] is typed. When stdin is a
    /// terminal it is in raw mode for the run ([`TerminalGuard`]).
    Terminal,
}

/// The byte that ends an interactive run: Ctrl-], which the guest's own
/// escapes (a shell's Ctrl-C, a nested QEMU's Ctrl-A) leave free.
pub const QUIT_BYTE: u8 = 0x1D;

/// Whether [`RunArgs::parse_flag`] consumed a flag.
pub enum Parsed {
    Consumed,
    NotMine,
}

/// The options every boot program takes.
pub struct RunArgs {
    pub ips: u64,
    /// The processor the machine is built with.
    pub cpu: CpuModel,
    pub max_ticks: u64,
    pub slice_ticks: u64,
    pub script: Vec<Action>,
    pub stop_on_undefined: bool,
    pub stop_on_bus_fault: bool,
    /// A virtio-gpu asking the guest for this size.
    pub display: Option<Resolution>,
    pub virtio_keyboard: bool,
    pub virtio_tablet: bool,
    /// A raw image file behind a virtio-blk, read and written in place.
    pub disk: Option<String>,
    /// Where to write the display's last frame, as a binary PPM.
    pub screenshot: Option<String>,
    /// Whether the processor has EL2 (QEMU `virtualization=on`).
    pub virtualization: Virtualization,
    /// `--interrupts`' sources and SPIs, if it was given: the SPIs the
    /// devices drive are the board's own for the layout but these
    /// ([`RunArgs::interrupts`]; a tree given with `--dtb` must name the
    /// same).
    pub interrupt_keys: Option<String>,
    /// Which free virtio transport each device takes, the board's own
    /// unless `--transport-order` names another.
    pub transport_order: TransportOrder,
    /// Where the devices sit, the board's own layout unless `--layout`
    /// names another (a tree given with `--dtb` must name the same).
    pub layout: DeviceLayout,
    /// Which GIC the board has, a GICv2 unless `--gic` names another.
    pub gic: GicVersion,
    /// Whether the host terminal types on the console once the script is
    /// done.
    pub console_input: ConsoleInput,
}

/// How a run ended.
pub struct Outcome {
    pub reason: StopReason,
    pub script_completed: bool,
}

/// The usage text for the shared options.
pub const RUN_USAGE: &str = "[--cpu cortex-a57|armv9.2] [--ips N] [--max-ticks N] [--slice-ticks N]\n\
     \x20      [--until <console text>]... [--type <keys>]... [--type-serial <keys>]...\n\
     \x20      [--stop-on-undefined] [--stop-on-bus-fault]\n\
     \x20      [--display WIDTHxHEIGHT] [--virtio-keyboard] [--virtio-tablet] [--disk <raw image>]\n\
     \x20      [--screenshot <file.ppm>] [--virtualization]\n\
     \x20      [--interrupts uart=N,rtc=N,gpio=N,virtio=N,pcie-intx=N,msi-first=N,msi-count=N]\n\
     \x20      [--transport-order first-free|last-free] [--layout board|qemu-virt] [--gic v2|v3]\n\
     \x20      [--interactive]   (after the script, stdin types on the console; Ctrl-] quits)";

/// The display's frames, kept as the host would show them.
#[derive(Default)]
pub struct Screen {
    pub width: u32,
    pub height: u32,
    /// Four bytes a pixel, red first.
    pub rgba: Vec<u8>,
    pub frames: u64,
}

impl DisplaySink for Screen {
    fn dimension_update(&mut self, dims: Dimensions) {
        self.width = dims.width;
        self.height = dims.height;
        self.rgba = vec![0; dims.width as usize * dims.height as usize * 4];
    }

    fn text_update(
        &mut self,
        _previous: &[u8],
        _current: &[u8],
        _cursor: Option<CursorPos>,
        _info: &VgaTextModeInfo,
    ) {
    }

    fn graphics_tile_update(&mut self, rgba: &[u8], at: TilePos) {
        let stride = self.width as usize * 4;
        let row_bytes = at.width as usize * 4;
        for row in 0..at.height as usize {
            let dst = (at.y as usize + row) * stride + at.x as usize * 4;
            let src = row * row_bytes;
            if let (Some(d), Some(s)) = (
                self.rgba.get_mut(dst..dst + row_bytes),
                rgba.get(src..src + row_bytes),
            ) {
                d.copy_from_slice(s);
            }
        }
    }

    fn palette_change(&mut self, _index: u8, _colour: Rgb) -> Redraw {
        Redraw::NotNeeded
    }

    fn set_text_charmap(&mut self, _map: usize, _glyphs: &[u8]) {}

    fn clear_screen(&mut self) {
        self.rgba.fill(0);
    }

    fn flush(&mut self) {
        self.frames += 1;
    }
}

impl Screen {
    /// The frame as a binary PPM.
    pub fn ppm(&self) -> Vec<u8> {
        let mut out = format!("P6\n{} {}\n255\n", self.width, self.height).into_bytes();
        for p in self.rgba.chunks_exact(4) {
            out.extend_from_slice(&p[..3]);
        }
        out
    }

    /// How many pixels are not black.
    pub fn lit_pixels(&self) -> usize {
        self.rgba
            .chunks_exact(4)
            .filter(|p| p[..3] != [0, 0, 0])
            .count()
    }
}

/// Plug the devices `args` asks for into `builder`.
///
/// # Errors
///
/// The disk image cannot be opened for reading and writing.
pub fn plug_devices<'i, B, L: Levels, I>(
    mut builder: MachineBuilder<'i, B, L, I>,
    args: &RunArgs,
) -> Result<MachineBuilder<'i, B, L, I>, String> {
    if let Some(size) = args.display {
        builder = builder.virtio_display(size);
    }
    if args.virtio_keyboard {
        builder = builder.virtio_keyboard();
    }
    if args.virtio_tablet {
        builder = builder.virtio_tablet();
    }
    if let Some(path) = &args.disk {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("{path}: {e}"))?;
        builder = builder.virtio_disk(Disk::file(file).map_err(|e| format!("{path}: {e}"))?);
    }
    Ok(builder)
}

/// Make what the guest wrote to the disk durable, as QEMU does when it
/// closes a drive, and say if a guest request met a host error.
///
/// # Errors
///
/// The host's error syncing the disk.
pub fn close_disk<S: GuestStorage, L: Levels>(
    machine: &mut VirtMachine<S, L>,
) -> Result<(), String> {
    let Some(disk) = machine.disk_mut() else {
        return Ok(());
    };
    if let Some(e) = disk.take_io_error() {
        eprintln!("the guest was told of a disk I/O error: {e}");
    }
    disk.flush().map_err(|e| format!("flushing the disk: {e}"))
}

/// `\r` and `\n` (Enter), `\e` (Escape), `\t` (Tab) and `\\`; everything
/// else as written.
fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('r') | Some('n') => out.push('\n'),
            Some('e') => out.push('\u{1B}'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

impl RunArgs {
    pub fn new() -> Self {
        Self {
            ips: ClockHz::BOCHS_DEFAULT.get(),
            cpu: CpuModel::default(),
            max_ticks: u64::MAX,
            slice_ticks: SLICE_TICKS,
            script: Vec::new(),
            stop_on_undefined: false,
            stop_on_bus_fault: false,
            display: None,
            virtio_keyboard: false,
            virtio_tablet: false,
            disk: None,
            screenshot: None,
            virtualization: Virtualization::Off,
            interrupt_keys: None,
            transport_order: TransportOrder::DEFAULT,
            layout: DeviceLayout::DEFAULT,
            gic: GicVersion::DEFAULT,
            console_input: ConsoleInput::Script,
        }
    }

    /// Take `flag` if it is a shared option, reading its value with `value`.
    pub fn parse_flag<F: FnMut(&str) -> Result<String, String>>(
        &mut self,
        flag: &str,
        mut value: F,
    ) -> Result<Parsed, String> {
        let number =
            |name: &str, text: String| text.parse::<u64>().map_err(|e| format!("{name}: {e}"));
        match flag {
            "--ips" => self.ips = number(flag, value(flag)?)?,
            "--cpu" => {
                let name = value(flag)?;
                self.cpu = name.parse().map_err(|e| format!("--cpu {name}: {e}"))?;
            }
            "--max-ticks" => self.max_ticks = number(flag, value(flag)?)?,
            "--slice-ticks" => {
                self.slice_ticks = number(flag, value(flag)?)?;
                if self.slice_ticks == 0 {
                    return Err(String::from("--slice-ticks must be non-zero"));
                }
            }
            "--until" => self
                .script
                .push(Action::Until(unescape(&value(flag)?).into_bytes())),
            "--type" => self
                .script
                .push(Action::Type(Keys::Machine, unescape(&value(flag)?))),
            "--type-serial" => self
                .script
                .push(Action::Type(Keys::Terminal, unescape(&value(flag)?))),
            "--stop-on-undefined" => self.stop_on_undefined = true,
            "--stop-on-bus-fault" => self.stop_on_bus_fault = true,
            "--display" => {
                let text = value(flag)?;
                let (w, h) = text.split_once('x').ok_or("--display takes WIDTHxHEIGHT")?;
                let width = w
                    .parse::<u32>()
                    .map_err(|e| format!("--display width: {e}"))?;
                let height = h
                    .parse::<u32>()
                    .map_err(|e| format!("--display height: {e}"))?;
                self.display = Some(Resolution::new(width, height));
            }
            "--virtio-keyboard" => self.virtio_keyboard = true,
            "--virtio-tablet" => self.virtio_tablet = true,
            "--disk" => self.disk = Some(value(flag)?),
            "--screenshot" => self.screenshot = Some(value(flag)?),
            "--virtualization" => self.virtualization = Virtualization::On,
            "--interactive" => self.console_input = ConsoleInput::Terminal,
            "--interrupts" => {
                let keys = value(flag)?;
                // Read now, so a malformed key stops the command line here.
                interrupt_map(&keys, InterruptMap::DEFAULT)?;
                self.interrupt_keys = Some(keys);
            }
            "--transport-order" => {
                let name = value(flag)?;
                self.transport_order = name
                    .parse()
                    .map_err(|e| format!("--transport-order {name}: {e}"))?;
            }
            "--layout" => {
                let name = value(flag)?;
                self.layout = name.parse().map_err(|e| format!("--layout {name}: {e}"))?;
            }
            "--gic" => {
                let name = value(flag)?;
                self.gic = name.parse().map_err(|e| format!("--gic {name}: {e}"))?;
            }
            _ => return Ok(Parsed::NotMine),
        }
        Ok(Parsed::Consumed)
    }

    pub fn debug_stops(&self) -> DebugStops {
        DebugStops {
            on_undefined: self.stop_on_undefined,
            on_bus_fault: self.stop_on_bus_fault,
        }
    }

    pub fn ips(&self) -> Result<ClockHz, String> {
        ClockHz::new(self.ips).ok_or_else(|| String::from("--ips must be non-zero"))
    }

    /// The SPIs the devices drive: the board's own for `--layout`'s
    /// transports ([`InterruptMap::own`]), but for what `--interrupts`
    /// names.
    pub fn interrupts(&self) -> Result<InterruptMap, String> {
        let own = InterruptMap::own(self.layout);
        match &self.interrupt_keys {
            Some(keys) => interrupt_map(keys, own),
            None => Ok(own),
        }
    }
}

/// The interrupt map `--interrupts` names: comma-separated `key=N`, each
/// key one of the map's sources by its SPI number, the GICv2m frame's
/// `msi-count` its count (left out, the frame runs to the GIC's last SPI);
/// a key left out keeps `own`'s.
fn interrupt_map(text: &str, own: InterruptMap) -> Result<InterruptMap, String> {
    let mut map = own;
    for pair in text.split(',') {
        let (key, number) = pair
            .split_once('=')
            .ok_or_else(|| format!("--interrupts: {pair} is not key=N"))?;
        let number: u32 = number
            .parse()
            .map_err(|e| format!("--interrupts {key}: {e}"))?;
        let spi =
            || Spi::new(number).ok_or_else(|| format!("--interrupts {key}: {number} is no SPI"));
        match key {
            "uart" => map.uart = spi()?,
            "rtc" => map.rtc = spi()?,
            "gpio" => map.gpio = spi()?,
            "virtio" => map.virtio = spi()?,
            "pcie-intx" => map.pcie_intx = spi()?,
            "msi-first" => map.msi.first = spi()?,
            "msi-count" => {
                map.msi.count =
                    MsiExtent::Count(MsiCount::new(number).ok_or_else(|| {
                        format!("--interrupts msi-count: {number} is not 1 to 1023")
                    })?)
            }
            other => return Err(format!("--interrupts: {other} is no interrupt source")),
        }
    }
    Ok(map)
}

/// Type as much of `pending`, in order, as its keyboards take now, leaving
/// the rest in it.
fn type_pending<S: GuestStorage, L: Levels>(
    machine: &mut VirtMachine<S, L>,
    pending: &mut VecDeque<(Keys, String)>,
) {
    while let Some((keys, text)) = pending.front_mut() {
        type_text(machine, *keys, text);
        if !text.is_empty() {
            return;
        }
        pending.pop_front();
    }
}

/// Type as much of `pending` as `keys` takes now, leaving the rest in it. A
/// character with no key on a US layout goes in as its UTF-8 bytes.
fn type_text<S: GuestStorage, L: Levels>(
    machine: &mut VirtMachine<S, L>,
    keys: Keys,
    pending: &mut String,
) {
    while !pending.is_empty() {
        let mut keyboard = match keys {
            Keys::Machine => machine.keyboard(),
            Keys::Terminal => machine.terminal_keyboard(),
        };
        match keyboard.type_text(pending) {
            Typed::All { .. } => pending.clear(),
            Typed::Refused { delivered } => {
                *pending = pending.chars().skip(delivered).collect();
                return;
            }
            Typed::Unmappable { delivered, ch } => {
                let mut utf8 = [0u8; 4];
                let bytes = ch.encode_utf8(&mut utf8).as_bytes();
                if keyboard.bytes(bytes) < bytes.len() {
                    *pending = pending.chars().skip(delivered).collect();
                    return;
                }
                *pending = pending.chars().skip(delivered + 1).collect();
            }
        }
    }
}

/// Run until the script completes, the tick budget is spent, or the machine
/// stops, streaming the console to stdout, typing the script's keys as the
/// guest takes them, and keeping the display's picture; then write the
/// screenshot, if one was asked for.
pub fn run<S: GuestStorage, L: Levels>(machine: &mut VirtMachine<S, L>, args: &RunArgs) -> Outcome {
    let mut screen = Screen::default();
    let outcome = run_with_screen(machine, args, &mut screen);
    if let Some(mut display) = machine.display() {
        match display.refresh(&mut screen) {
            Refreshed::Frame | Refreshed::Unchanged => {}
        }
        eprintln!(
            "display: {}x{} shown, {} frames, {} lit pixels",
            screen.width,
            screen.height,
            screen.frames,
            screen.lit_pixels()
        );
    }
    if let Some(path) = &args.screenshot {
        if let Err(e) = std::fs::write(path, screen.ppm()) {
            eprintln!("{path}: {e}");
        }
    }
    outcome
}

/// The console output a script's `--until` searches: what the guest has
/// printed since the last match. A match consumes the output through its
/// own end, and what follows it stays for the next step to search, so a
/// prompt printed in the same burst as the matched text is still found.
#[derive(Default)]
struct ConsoleWindow {
    bytes: Vec<u8>,
}

impl ConsoleWindow {
    fn push(&mut self, out: &[u8]) {
        self.bytes.extend_from_slice(out);
    }

    /// Whether `text` has appeared; if it has, the output through its first
    /// appearance is consumed.
    fn take_through(&mut self, text: &[u8]) -> bool {
        if text.is_empty() {
            return true;
        }
        match self.bytes.windows(text.len()).position(|w| w == text) {
            Some(at) => {
                self.bytes.drain(..at + text.len());
                true
            }
            None => false,
        }
    }

    /// Drop what can no longer begin `text`: all but its last
    /// `text.len() - 1` bytes, which a later burst may complete.
    fn keep_tail_for(&mut self, text: &[u8]) {
        let keep = text.len().max(1) - 1;
        if self.bytes.len() > keep {
            self.bytes.drain(..self.bytes.len() - keep);
        }
    }
}

/// Whether this process holds the host terminal in raw mode: set by
/// [`TerminalGuard::raw`], cleared by [`restore_terminal`], whichever of the
/// guard's drop and the panic hook comes first.
static TERMINAL_RAW: AtomicBool = AtomicBool::new(false);

/// The panic hook that restores the terminal is installed once a process.
static RESTORE_ON_PANIC: Once = Once::new();

/// What an interactive run did to the host terminal's mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalMode {
    /// Raw: every byte typed reaches the reader at once, unechoed, Ctrl-C
    /// and Ctrl-Z among them; restored when the run ends.
    Raw,
    /// Left as it was: stdin is a pipe or a file, or no terminal reads it.
    Unchanged,
}

/// The host terminal's mode for the length of a run, restored when the guard
/// drops. The release profile aborts on panic, which drops nothing, so a
/// panic hook restores it as well, before the abort.
struct TerminalGuard {
    mode: TerminalMode,
}

impl TerminalGuard {
    /// Raw mode when stdin is a terminal, the mode left alone otherwise.
    fn raw() -> Result<Self, std::io::Error> {
        if !std::io::stdin().is_terminal() {
            return Ok(Self {
                mode: TerminalMode::Unchanged,
            });
        }
        RESTORE_ON_PANIC.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                restore_terminal();
                previous(info);
            }));
        });
        crossterm::terminal::enable_raw_mode()?;
        TERMINAL_RAW.store(true, Ordering::SeqCst);
        Ok(Self {
            mode: TerminalMode::Raw,
        })
    }

    /// The guard of a run that leaves the terminal alone.
    fn unchanged() -> Self {
        Self {
            mode: TerminalMode::Unchanged,
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        match self.mode {
            TerminalMode::Raw => restore_terminal(),
            TerminalMode::Unchanged => {}
        }
    }
}

/// Take the host terminal out of raw mode, if this process put it there and
/// it is not yet restored.
fn restore_terminal() {
    if TERMINAL_RAW.swap(false, Ordering::SeqCst) {
        if let Err(e) = crossterm::terminal::disable_raw_mode() {
            eprintln!("cannot restore the terminal: {e}");
        }
    }
}

/// The host terminal's bytes as they are read, from a thread of their own
/// so that the machine never waits on them; the channel closes when stdin
/// ends or cannot be read.
fn terminal_bytes() -> Result<Receiver<Vec<u8>>, std::io::Error> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("terminal".to_owned())
        .spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let mut buf = [0u8; 256];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            return;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        eprintln!("stdin: {e}");
                        return;
                    }
                }
            }
        })?;
    Ok(rx)
}

/// What the host terminal has typed since the last look.
enum TerminalTyped {
    /// Bytes for the console, possibly none.
    Keys,
    /// [`QUIT_BYTE`]: what came before it is in `typed`, the rest dropped.
    Quit,
}

/// Move what the terminal has sent into `typed`, up to a [`QUIT_BYTE`].
fn take_terminal(terminal: &Receiver<Vec<u8>>, typed: &mut VecDeque<u8>) -> TerminalTyped {
    while let Ok(chunk) = terminal.try_recv() {
        match chunk.iter().position(|&b| b == QUIT_BYTE) {
            Some(at) => {
                typed.extend(&chunk[..at]);
                return TerminalTyped::Quit;
            }
            None => typed.extend(chunk),
        }
    }
    TerminalTyped::Keys
}

fn run_with_screen<S: GuestStorage, L: Levels>(
    machine: &mut VirtMachine<S, L>,
    args: &RunArgs,
    screen: &mut Screen,
) -> Outcome {
    let mut stdout = std::io::stdout().lock();
    let mut script = args.script.iter();
    let mut current = script.next();
    let mut window = ConsoleWindow::default();
    let mut pending: VecDeque<(Keys, String)> = VecDeque::new();
    // Held to the end of this function, so the terminal is itself again
    // before the caller prints its report.
    let _terminal_mode = match args.console_input {
        ConsoleInput::Script => TerminalGuard::unchanged(),
        ConsoleInput::Terminal => match TerminalGuard::raw() {
            Ok(guard) => guard,
            Err(e) => {
                eprintln!("cannot put the terminal in raw mode: {e}");
                return Outcome {
                    reason: StopReason::StopRequested,
                    script_completed: false,
                };
            }
        },
    };
    let terminal = match args.console_input {
        ConsoleInput::Script => None,
        ConsoleInput::Terminal => match terminal_bytes() {
            Ok(rx) => Some(rx),
            Err(e) => {
                eprintln!("cannot read the terminal: {e}");
                return Outcome {
                    reason: StopReason::StopRequested,
                    script_completed: false,
                };
            }
        },
    };
    // Bytes from the terminal not yet taken by the UART's terminal; they
    // wait while the script still has keys to type.
    let mut typed: VecDeque<u8> = VecDeque::new();
    loop {
        // Run every Type step that is now current; stop at the next Until.
        while let Some(Action::Type(keys, text)) = current {
            pending.push_back((*keys, text.clone()));
            current = script.next();
        }
        type_pending(machine, &mut pending);
        if let Some(rx) = &terminal {
            match take_terminal(rx, &mut typed) {
                TerminalTyped::Keys => {}
                TerminalTyped::Quit => {
                    return Outcome {
                        reason: StopReason::StopRequested,
                        script_completed: current.is_none()
                            && pending.is_empty()
                            && !args.script.is_empty(),
                    };
                }
            }
            if pending.is_empty() && !typed.is_empty() {
                let taken = machine.terminal_keyboard().bytes(typed.make_contiguous());
                typed.drain(..taken);
            }
        }
        let remaining = args.max_ticks.saturating_sub(machine.ticks());
        if remaining == 0 {
            return Outcome {
                reason: StopReason::BudgetExhausted,
                script_completed: current.is_none()
                    && pending.is_empty()
                    && !args.script.is_empty(),
            };
        }
        let outcome = machine.step(RunBudget::Ticks(rusty_box_core::VmDuration::from_ticks(
            remaining.min(args.slice_ticks),
        )));
        if let Some(mut display) = machine.display() {
            // Whether a frame came is the screen's business: it counts them.
            match display.refresh(screen) {
                Refreshed::Frame | Refreshed::Unchanged => {}
            }
        }
        let out: Vec<u8> = machine
            .serial(0)
            .map(|mut uart| uart.take_output().collect())
            .unwrap_or_default();
        if !out.is_empty() {
            if stdout
                .write_all(&out)
                .and_then(|()| stdout.flush())
                .is_err()
            {
                return Outcome {
                    reason: outcome.stop,
                    script_completed: false,
                };
            }
            window.push(&out);
        }
        if let Some(Action::Until(text)) = current {
            if window.take_through(text) {
                current = script.next();
                if current.is_none() && args.console_input == ConsoleInput::Script {
                    return Outcome {
                        reason: outcome.stop,
                        script_completed: true,
                    };
                }
                continue;
            }
            window.keep_tail_for(text);
        }
        if outcome.is_terminal() {
            // A script that ends by typing (`poweroff`, say) is complete once
            // its last keys are in, however the guest then stops.
            return Outcome {
                reason: outcome.stop,
                script_completed: current.is_none()
                    && pending.is_empty()
                    && !args.script.is_empty(),
            };
        }
    }
}

/// FNV-1a over the machine's guest-visible state: RAM, the variable store,
/// and the processor registers. Equal hashes after equal tick counts are
/// what determinism means here.
pub fn state_hash<S: GuestStorage, L: Levels>(machine: &VirtMachine<S, L>) -> u64 {
    let mut h: u64 = 0xCBF2_9CE4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01B3);
        }
    };
    eat(machine.ram());
    eat(machine.variable_store());
    let cpu = machine.cpu_snapshot();
    for x in cpu.x {
        eat(&x.to_le_bytes());
    }
    for v in cpu.v {
        eat(&v.to_le_bytes());
    }
    eat(&machine.reg_read(Reg::Sp).to_le_bytes());
    eat(&cpu.pc.to_le_bytes());
    eat(&cpu.pstate.to_spsr().to_le_bytes());
    eat(&machine.ticks().to_le_bytes());
    h
}

/// Print how the run ended, its speed and state hash, and — when it did not
/// end as intended — the processor state a debugger would show first.
pub fn report<S: GuestStorage, L: Levels>(
    machine: &VirtMachine<S, L>,
    args: &RunArgs,
    outcome: &Outcome,
    started: Instant,
) {
    let elapsed = started.elapsed().as_secs_f64();
    let ticks = machine.ticks();
    let cpu = machine.cpu_snapshot();
    eprintln!();
    eprintln!("--- rusty_box_aarch64 ---");
    if outcome.script_completed {
        eprintln!("console script completed");
    }
    eprintln!("stop: {:?}", outcome.reason);
    eprintln!(
        "ticks: {ticks} ({:.3} s emulated, {} instructions) in {elapsed:.2} s host, {:.1} M ticks/s",
        ticks as f64 / args.ips as f64,
        machine.instructions(),
        ticks as f64 / elapsed.max(1e-9) / 1e6
    );
    eprintln!(
        "pc: {:#x}  el: {:?}  sp: {:#x}",
        cpu.pc,
        cpu.pstate.el,
        machine.reg_read(Reg::Sp)
    );
    eprintln!("state hash: {:016x}", state_hash(machine));
    let ended_as_intended = outcome.reason == StopReason::BudgetExhausted
        && (outcome.script_completed || args.script.is_empty());
    if !ended_as_intended {
        let recent: Vec<String> = machine.recent_pcs().map(|pc| format!("{pc:#x}")).collect();
        eprintln!("recent pcs: {}", recent.join(" "));
        for (r, x) in cpu.x.iter().enumerate() {
            eprint!("x{r}={x:#x}{}", if r % 4 == 3 { "\n" } else { " " });
        }
        eprintln!();
        let el1 = [
            ("ESR_EL1", SysReg::ESR_EL1),
            ("FAR_EL1", SysReg::FAR_EL1),
            ("ELR_EL1", SysReg::ELR_EL1),
            ("SCTLR_EL1", SysReg::SCTLR_EL1),
            ("VBAR_EL1", SysReg::VBAR_EL1),
        ];
        // With EL2, the hypervisor's own syndrome and controls as well.
        let el2 = [
            ("ESR_EL2", SysReg::ESR_EL2),
            ("FAR_EL2", SysReg::FAR_EL2),
            ("HPFAR_EL2", SysReg::HPFAR_EL2),
            ("ELR_EL2", SysReg::ELR_EL2),
            ("SPSR_EL2", SysReg::SPSR_EL2),
            ("SCTLR_EL2", SysReg::SCTLR_EL2),
            ("VBAR_EL2", SysReg::VBAR_EL2),
            ("HCR_EL2", SysReg::HCR_EL2),
        ];
        let shown = if L::EL2 { &el2[..] } else { &el2[..0] };
        for &(name, reg) in el1.iter().chain(shown) {
            match machine.sysreg_read(reg) {
                Ok(v) => eprintln!("{name}={v:#x}"),
                Err(refusal) => eprintln!("{name}: {refusal}"),
            }
        }
    }
}

/// Success when the script completed, or with no script when the machine
/// ran out its budget, powered off or halted, or an interactive run was
/// quit from the terminal.
pub fn exit_code(args: &RunArgs, outcome: &Outcome) -> ExitCode {
    if !args.script.is_empty() {
        return if outcome.script_completed {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        };
    }
    match outcome.reason {
        StopReason::PoweredOff | StopReason::BudgetExhausted | StopReason::Halted => {
            ExitCode::SUCCESS
        }
        StopReason::StopRequested => match args.console_input {
            ConsoleInput::Terminal => ExitCode::SUCCESS,
            ConsoleInput::Script => ExitCode::from(1),
        },
        StopReason::ExitReached
        | StopReason::ResetRequested
        | StopReason::ProcessorOff
        | StopReason::Undefined(_)
        | StopReason::BusFault { .. } => ExitCode::from(1),
    }
}

#[cfg(test)]
mod tests {
    use super::ConsoleWindow;

    /// A command's output and the next prompt in one burst: the prompt
    /// after the matched text is still there for the next `--until`.
    #[test]
    fn a_match_leaves_what_follows_it_for_the_next_step() {
        let mut window = ConsoleWindow::default();
        window.push(b"echo A-$((1+1))\r\nA-2\r\nlocalhost:~# ");
        assert!(window.take_through(b"A-2"));
        assert!(window.take_through(b"# "));
        assert!(!window.take_through(b"# "));
    }

    /// The echo of a typed command never satisfies a later step: the
    /// output through a match is consumed.
    #[test]
    fn a_match_consumes_the_output_through_it() {
        let mut window = ConsoleWindow::default();
        window.push(b"login: root\r\n");
        assert!(window.take_through(b"login: "));
        assert!(!window.take_through(b"login: "));
        window.push(b"localhost login: ");
        assert!(window.take_through(b"login: "));
    }

    /// Text split across bursts is found once its last byte arrives.
    #[test]
    fn a_match_split_across_bursts_is_found() {
        let mut window = ConsoleWindow::default();
        window.push(b"...NESTED-SH");
        assert!(!window.take_through(b"NESTED-SHELL"));
        window.keep_tail_for(b"NESTED-SHELL");
        window.push(b"ELL aarch64");
        assert!(window.take_through(b"NESTED-SHELL"));
    }

    #[test]
    fn an_empty_step_matches_at_once() {
        let mut window = ConsoleWindow::default();
        assert!(window.take_through(b""));
    }
}
