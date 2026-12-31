//! The Android front end.
//!
//! NativeActivity loads the `rusty_box_gui_android` example's library and
//! calls its `android_main`, which passes the activity to [`main`]. From there
//! a phone runs the desktop shell — the same `NativeShellApp`, launcher and
//! machine start — over a VM library in the app's storage, seeded from
//! the files the APK carries. What a desktop gets from its host and a phone
//! lacks is supplied here: a file browser for the shell's Browse buttons, the
//! storage permission that browser needs, a key pad for a device without a
//! keyboard, and the safe area that keeps the shell clear of the system bars.
#![expect(
    unsafe_code,
    reason = "JNI: the Java VM and NativeActivity handles android-activity hands this process"
)]

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::Sender;

use egui::RichText;
use rusty_box::gui::shared_display::SharedDisplay;
use rusty_box::gui::{HostInputEvent, HostInputSink, char_to_bx_key_sequence};
use rusty_box::iodev::scancodes::BxKey;
pub use winit::platform::android::activity::AndroidApp;

use crate::android_support::{
    CarriedMachine, DirectoryEntry, EntryKind, EpochMillis, ExitReason, ExitRecord, ExitStanding,
    FileFilter, Kib, PixelRect, content_rect_in_points, exit_sentence, list_directory,
    needs_first_vm, seed_first_vm, stage_file, untold_exit,
};
use crate::app::{
    BrowseRequest, BrowseTarget, HostWindow, NativeEmulatorCommand, NativeShellApp, THIS_PLATFORM,
};
use crate::error::MediaKind;
use crate::library::VmLibrary;
use crate::sessions::AliveEffect;
use crate::{RunError, RunSummary};

const BIOS_DATA: &[u8] = include_bytes!("../../cpp_orig/bochs/bochs/bios/BIOS-bochs-latest");
const VGA_BIOS_DATA: &[u8] =
    include_bytes!("../../cpp_orig/bochs/bochs/bios/VGABIOS-lgpl/VGABIOS-lgpl-latest.bin");

/// Guest memory of a VM made from the carried ROMs, and of imported settings
/// that name none, MiB. A phone shares its RAM with everything else it runs.
const DEFAULT_MEMORY_MIB: u32 = 256;
/// The instruction rate the timers of such a VM assume.
const DEFAULT_IPS: u32 = 300_000_000;

/// `Build.VERSION_CODES.R`: from Android 11 shared storage is opened by the
/// "All files access" grant rather than READ and WRITE_EXTERNAL_STORAGE.
const ANDROID_11: i32 = 30;
const READ_EXTERNAL_STORAGE: &str = "android.permission.READ_EXTERNAL_STORAGE";
const WRITE_EXTERNAL_STORAGE: &str = "android.permission.WRITE_EXTERNAL_STORAGE";
/// One app's "All files access" page, named by a `package:` URI.
const MANAGE_APP_ALL_FILES_ACCESS: &str = "android.settings.MANAGE_APP_ALL_FILES_ACCESS_PERMISSION";
/// The list of apps that may hold "All files access": where the request
/// lands on a device without the per-app page.
const MANAGE_ALL_FILES_ACCESS: &str = "android.settings.MANAGE_ALL_FILES_ACCESS_PERMISSION";
/// `PackageManager.PERMISSION_GRANTED`.
const PERMISSION_GRANTED: i32 = 0;
/// The code the permission prompt answers with. Nothing listens for it: the
/// browser reads the grant again when the app regains focus.
const STORAGE_REQUEST_CODE: i32 = 1_001;

/// The service `AndroidManifest.xml` declares, which keeps the app running
/// while a VM runs (`android/java/com/rustybox/android/VmService.java`).
const VM_SERVICE: &str = "com.rustybox.android.VmService";
/// `Build.VERSION_CODES.O`: from Android 8 a service that is to run in the
/// foreground is started as one.
const ANDROID_8: i32 = 26;
/// `Build.VERSION_CODES.TIRAMISU`: from Android 13 an app shows notifications
/// only with the user's permission.
const ANDROID_13: i32 = 33;
const POST_NOTIFICATIONS: &str = "android.permission.POST_NOTIFICATIONS";
/// The code the notification prompt answers with. Nothing listens for it:
/// the service runs whatever the answer, its notification shown or not.
const NOTIFICATION_REQUEST_CODE: i32 = 1_002;
/// The file in the app's storage holding when the newest end of the app a
/// launch has seen happened, so each end is told once.
const LAST_EXIT_SEEN: &str = "last_exit_seen";

/// The smallest height a control may have on a phone, points: a thumb's
/// target rather than a pointer's.
const TOUCH_TARGET: f32 = 40.0;
/// The room kept between a focused text field and the soft keyboard, points.
const KEYBOARD_GAP: f32 = 12.0;

/// The keys a soft keyboard does not offer, each sent as a press and release.
const KEYPAD_KEYS: [(&str, BxKey); 8] = [
    ("Esc", BxKey::Esc),
    ("Tab", BxKey::Tab),
    ("Enter", BxKey::Enter),
    ("Backspace", BxKey::Backspace),
    ("Left", BxKey::Left),
    ("Up", BxKey::Up),
    ("Down", BxKey::Down),
    ("Right", BxKey::Right),
];

/// Where the emulator's `tracing` events go on a phone. Android discards a
/// native process's stdout, so the subscriber `runner::init_tracing` installs
/// writes each formatted event here instead, and the event reaches logcat as
/// one record at its own level, tagged with the module that raised it:
/// `android_logger` takes a record's tag from its module path, which for a
/// `tracing` event is the event's target.
pub(crate) struct Logcat;

/// One formatted event on its way to logcat, sent when the subscriber has
/// written it and drops the writer.
pub(crate) struct LogcatRecord {
    level: log::Level,
    target: String,
    text: Vec<u8>,
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logcat {
    type Writer = LogcatRecord;

    fn make_writer(&'a self) -> LogcatRecord {
        LogcatRecord {
            level: log::Level::Info,
            target: String::from("rusty_box"),
            text: Vec::new(),
        }
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> LogcatRecord {
        let level = match *meta.level() {
            tracing::Level::ERROR => log::Level::Error,
            tracing::Level::WARN => log::Level::Warn,
            tracing::Level::INFO => log::Level::Info,
            tracing::Level::DEBUG => log::Level::Debug,
            tracing::Level::TRACE => log::Level::Trace,
        };
        LogcatRecord {
            level,
            target: meta.target().to_owned(),
            text: Vec::new(),
        }
    }
}

impl std::io::Write for LogcatRecord {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.text.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for LogcatRecord {
    fn drop(&mut self) {
        let text = String::from_utf8_lossy(&self.text);
        let line = text.trim_end();
        if line.is_empty() {
            return;
        }
        log::logger().log(
            &log::Record::builder()
                .args(format_args!("{line}"))
                .level(self.level)
                .target(&self.target)
                .module_path(Some(&self.target))
                .build(),
        );
    }
}

/// Runs the shell for `app`, the activity NativeActivity handed this process,
/// and logs how the run finished. The shell never ends its own loop: on a
/// phone, quitting stops every VM and sends the app to the background
/// (`ClosePlatform::Phone`), so the run finishes only when the shell cannot
/// start or eframe fails.
pub fn main(app: AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default().with_max_level(log::LevelFilter::Info),
    );
    match run(app) {
        Ok(summary) => match summary.instructions_executed {
            Some(count) => log::info!("rusty_box_gui: executed {count} instructions"),
            None => log::info!("rusty_box_gui: the run ended without an instruction count"),
        },
        Err(error) => log::error!("rusty_box_gui: {error}"),
    }
}

fn run(app: AndroidApp) -> Result<RunSummary, RunError> {
    let storage = app.internal_data_path().ok_or(RunError::NoAppStorage)?;
    let ended = previous_end_notice(&app, &storage);
    let PhoneLibrary { library, notice } = phone_library(&storage)?;
    let start = crate::runner::ShellStart {
        library,
        opening: crate::runner::ShellOpening::LastShown,
        notice: joined_notice(ended, notice),
        settings_file: storage.join(crate::symbol_settings::SETTINGS_FILE),
    };
    crate::runner::run_android_shell(start, app, &storage)
}

/// Both notices, the first first, as the one the shell opens with.
fn joined_notice(first: Option<String>, second: Option<String>) -> Option<String> {
    match (first, second) {
        (Some(first), Some(second)) => Some(format!("{first}\n\n{second}")),
        (Some(only), None) | (None, Some(only)) => Some(only),
        (None, None) => None,
    }
}

/// What the shell says first about how the app last ended, when Android
/// recorded an end the user did not ask for and no launch has told of yet:
/// on a phone the VMs end with the app, so the user should learn why. Every
/// end Android keeps goes to the log, whichever is told.
fn previous_end_notice(app: &AndroidApp, storage: &Path) -> Option<String> {
    let records = match with_activity(app, previous_ends) {
        Ok(records) => records,
        Err(error) => {
            log::warn!("Android's record of how the app ended before could not be read: {error}");
            return None;
        }
    };
    for record in &records {
        log::info!("an earlier end of the app, as Android recorded it: {record:?}");
    }
    let marker = storage.join(LAST_EXIT_SEEN);
    let untold = untold_exit(&records, last_seen_end(&marker));
    if let Some(newest) = untold.newest {
        if let Err(error) = std::fs::write(&marker, newest.0.to_string()) {
            log::warn!(
                "{} was not written, so the next launch may tell of the same end: {error}",
                marker.display()
            );
        }
    }
    let now = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(since) => EpochMillis(i64::try_from(since.as_millis()).unwrap_or(i64::MAX)),
        Err(_) => EpochMillis(0),
    };
    let sentence = untold.record.map(|record| exit_sentence(record, now));
    if let Some(sentence) = &sentence {
        log::warn!("{sentence}");
    }
    sentence
}

/// When the newest end an earlier launch saw happened; `None` before any
/// launch has recorded one.
fn last_seen_end(marker: &Path) -> Option<EpochMillis> {
    match std::fs::read_to_string(marker) {
        Ok(text) => match text.trim().parse() {
            Ok(millis) => Some(EpochMillis(millis)),
            Err(error) => {
                log::warn!(
                    "{} holds no time ({error}); every end counts",
                    marker.display()
                );
                None
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            log::warn!(
                "{} could not be read ({error}); every end counts",
                marker.display()
            );
            None
        }
    }
}

/// What a phone opens the shell on.
struct PhoneLibrary {
    library: VmLibrary,
    /// What the launch could not do in full, for the shell to show first.
    notice: Option<String>,
}

/// The phone's VM library, in the app's storage. The ROMs the APK carries are
/// placed beside it on every launch, so an updated APK replaces ones a VM file
/// still points at. An empty library — a first launch — is given one VM: the
/// settings a build before the library saved in `rusty_box.toml` there, or,
/// with no such file, a VM made from the carried ROMs with no CD, whose ISO
/// the user picks under Hardware › CD/DVD. Only a library folder that cannot
/// be created and a ROM that cannot be placed refuse the launch: with either
/// there is nothing to show. Whatever else could not be done comes back as
/// the notice, and the shell opens and says so.
fn phone_library(storage: &Path) -> Result<PhoneLibrary, RunError> {
    let library = VmLibrary::open(storage.join("vms"))?;
    let carried = storage.join("carried");
    let bios = stage(MediaKind::Bios, &carried, "BIOS-bochs-latest", BIOS_DATA)?;
    let vga_bios = stage(
        MediaKind::VgaBios,
        &carried,
        "VGABIOS-lgpl-latest.bin",
        VGA_BIOS_DATA,
    )?;
    let notice = if needs_first_vm(&library) {
        let machine = CarriedMachine {
            bios,
            vga_bios,
            memory_mib: DEFAULT_MEMORY_MIB,
            ips: DEFAULT_IPS,
        };
        seed_first_vm(&library, storage, &machine)
    } else {
        None
    };
    Ok(PhoneLibrary { library, notice })
}

fn stage(kind: MediaKind, dir: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf, RunError> {
    stage_file(dir, name, bytes).map_err(|source| RunError::StageFile {
        kind,
        path: dir.join(name),
        source,
    })
}

/// The shell as a phone shows it: [`NativeShellApp`] inside the platform's
/// safe area, with the file browser and key pad a phone needs drawn over it.
pub(crate) struct AndroidShellApp {
    shell: NativeShellApp,
    app: AndroidApp,
    browser: Option<FileBrowser>,
    keypad: Option<Keypad>,
    /// The window's screen hold as last applied; `None` before the first
    /// frame applies it.
    screen_hold: Option<ScreenHold>,
    /// Whether the window had the input focus last frame, so a return to the
    /// app is seen the frame it happens.
    focused: bool,
    /// How far the shell is raised, points, to keep the focused text field
    /// above the soft keyboard; zero while no keyboard is up.
    pan: f32,
}

/// Whether the window holds the screen on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScreenHold {
    /// The phone's sleep timeout applies.
    Released,
    /// The screen stays on while the window is shown.
    Held,
}

impl AndroidShellApp {
    pub(crate) fn new(
        cc: &eframe::CreationContext<'_>,
        command_tx: Sender<NativeEmulatorCommand>,
        start: crate::runner::ShellStart,
        app: AndroidApp,
    ) -> Self {
        let shell = NativeShellApp::keeping_alive_by(
            cc,
            command_tx,
            start,
            AliveEffect::Phone(app.clone()),
        );
        // A finger needs a larger target than a pointer: every control is at
        // least TOUCH_TARGET points tall, with room around its caption.
        // On a touch screen a press on text is a tap on what holds it, and a
        // drag across text scrolls: text is not selectable on a phone.
        cc.egui_ctx.style_mut_of(egui::Theme::Dark, |style| {
            style.spacing.interact_size.y = TOUCH_TARGET;
            style.spacing.button_padding = egui::vec2(14.0, 10.0);
            style.interaction.selectable_labels = false;
        });
        Self {
            shell,
            app,
            browser: None,
            keypad: None,
            screen_hold: None,
            focused: false,
            pan: 0.0,
        }
    }

    /// Puts the window in the state a game's has: no status bar, and the
    /// screen held on while any VM starts or runs. Applied whenever the
    /// hold changes and whenever the window regains the focus, because
    /// Android may rebuild the window when the app comes back.
    ///
    /// The window belongs to Android's UI thread, and this frame runs inside
    /// android-activity's event poll, which holds the lock that
    /// `AndroidApp::set_window_flags` would take for writing. So the change is
    /// posted to the UI thread and made there.
    fn apply_window_flags(&mut self, hold: ScreenHold) {
        let (add, clear) = match hold {
            ScreenHold::Held => (FLAG_FULLSCREEN | FLAG_KEEP_SCREEN_ON, 0),
            ScreenHold::Released => (FLAG_FULLSCREEN, FLAG_KEEP_SCREEN_ON),
        };
        let app = self.app.clone();
        self.app.run_on_java_main_thread(Box::new(move || {
            match apply_game_window(&app, add, clear) {
                Ok(()) => log::info!("game window applied: screen {hold:?}, system bars hidden"),
                Err(error) => log::warn!("the game window could not be applied: {error}"),
            }
        }));
        self.screen_hold = Some(hold);
    }

    /// The host's windows open over the shell, for Back to weigh against the
    /// shell's own.
    fn open_windows(&self) -> Vec<HostWindow> {
        let mut open = Vec::new();
        if self.browser.is_some() {
            open.push(HostWindow::FileBrowser);
        }
        if self.keypad.is_some() {
            open.push(HostWindow::KeyPad);
        }
        open
    }

    /// Carries out what the last close decided, as the shell maps it for a
    /// phone (`NativeShellApp::perform_close_action`): Hide and Quit both
    /// send the app to the background, Quit once its VMs were stopped. That
    /// is a call on the activity, which belongs to Android's UI thread, so it
    /// is posted there, as `apply_window_flags` posts its own.
    fn perform_close_action(&mut self, ctx: &egui::Context) {
        let app = &self.app;
        self.shell.perform_close_action(ctx, THIS_PLATFORM, || {
            let activity = app.clone();
            app.run_on_java_main_thread(Box::new(move || go_to_background(&activity)));
        });
    }

    /// The part of the window the system bars leave uncovered, in points; the
    /// whole content area when the platform reports nothing usable.
    fn safe_rect(&self, ctx: &egui::Context) -> egui::Rect {
        let content = self.app.content_rect();
        content_rect_in_points(
            ctx.viewport_rect(),
            ctx.pixels_per_point(),
            PixelRect {
                left: content.left,
                top: content.top,
                right: content.right,
                bottom: content.bottom,
            },
        )
        .unwrap_or_else(|| ctx.content_rect())
    }

    /// Where the shell is laid out: the whole safe area as if no keyboard
    /// were up, raised just far enough that the focused text field sits
    /// above the keyboard while one is — what Android's `adjustPan` does for
    /// a view-based app. `visible` is the safe area above the keyboard.
    ///
    /// egui asks for the keyboard only while the focused field is on screen
    /// (`TextEdit` requests the IME only when its rect is visible), so a
    /// layout squeezed into the space above the keyboard would push the field
    /// off screen and close the keyboard the field had just opened.
    ///
    /// Only typing does this: with no text field taking keys, the shell is laid
    /// out in `visible` itself, unraised, whatever the platform reports below
    /// it.
    fn shell_rect(&mut self, ctx: &egui::Context, visible: egui::Rect) -> egui::Rect {
        let layout = egui::Rect::from_min_max(
            visible.min,
            egui::pos2(visible.max.x, ctx.viewport_rect().max.y.max(visible.max.y)),
        );
        let keyboard_top = visible.max.y;
        let keyboard_up = keyboard_top < layout.max.y;
        if !(keyboard_up && ctx.egui_wants_keyboard_input()) {
            self.pan = 0.0;
            return visible;
        }
        // A field that takes keys is focused, so its rect is known; for the
        // one frame it might not be, the raise in force holds.
        self.pan = ctx
            .memory(|memory| memory.focused())
            .and_then(|id| ctx.read_response(id))
            .map_or(self.pan, |field| {
                // The field was drawn at the raise in force then; take it off.
                let field_bottom = field.rect.max.y + self.pan;
                (field_bottom + KEYBOARD_GAP - keyboard_top).clamp(0.0, layout.height())
            });
        layout.translate(egui::vec2(0.0, -self.pan))
    }

    /// The key pad, while the full-screen menu has it open. Its window's close
    /// button puts it away.
    fn draw_keypad(&mut self, ctx: &egui::Context, safe_rect: egui::Rect) {
        let Some(keypad) = &mut self.keypad else {
            return;
        };
        // The keys go to the VM shown when they are sent. The pad stays open
        // until its close button puts it away, so after a switch from the
        // full-screen menu it types into the VM switched to.
        let display = self.shell.shown_display();
        let shared: &Mutex<SharedDisplay> = &display;
        let mut open = true;
        egui::Window::new("Keys")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .constrain_to(safe_rect)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut keypad.text)
                            .desired_width(200.0)
                            .hint_text("Text to type"),
                    );
                    let submitted = response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter));
                    let pressed = ui
                        .add_enabled(!keypad.text.is_empty(), egui::Button::new("Send"))
                        .clicked();
                    if (submitted || pressed) && !keypad.text.is_empty() {
                        let keys: Vec<(BxKey, bool)> = keypad
                            .text
                            .chars()
                            .flat_map(char_to_bx_key_sequence)
                            .collect();
                        send_keys(shared, &keys);
                        keypad.text.clear();
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    for (label, key) in KEYPAD_KEYS {
                        if ui.button(label).clicked() {
                            send_keys(shared, &chord(&[], key));
                        }
                    }
                    if ui.button("Ctrl+C").clicked() {
                        send_keys(shared, &chord(&[BxKey::CtrlL], BxKey::C));
                    }
                    if ui.button("Ctrl+Alt+Del").clicked() {
                        send_keys(shared, &chord(&[BxKey::CtrlL, BxKey::AltL], BxKey::Delete));
                    }
                });
            });
        if !open {
            self.keypad = None;
        }
    }
}

impl eframe::App for AndroidShellApp {
    /// Before each frame: the shell takes over a close of the window — the
    /// VM bar's Quit — as a phone takes it (`NativeShellApp::logic`): it is
    /// always cancelled, since the app never ends its own loop. What the
    /// close decided is then carried out.
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        eframe::App::logic(&mut self.shell, ctx, frame);
        self.perform_close_action(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let hold = if self.shell.any_vm_keeps_screen_on() {
            ScreenHold::Held
        } else {
            ScreenHold::Released
        };
        let focused = ctx.input(|input| input.focused);
        let regained_focus = focused && !self.focused;
        self.focused = focused;
        if regained_focus || self.screen_hold != Some(hold) {
            self.apply_window_flags(hold);
        }

        // Back puts away the topmost thing open, and with nothing open is a
        // close of the app (`NativeShellApp::back_pressed`).
        if ctx.input(|input| input.key_pressed(egui::Key::BrowserBack)) {
            let open = self.open_windows();
            match self.shell.back_pressed(&ctx, &open) {
                None => {}
                Some(HostWindow::FileBrowser) => self.browser = None,
                Some(HostWindow::KeyPad) => self.keypad = None,
            }
        }

        // The platform's content rect ends at the top of the soft keyboard
        // while one is up; the shell is laid out as if it were not.
        let safe_rect = self.safe_rect(&ctx);
        let shell_rect = self.shell_rect(&ctx, safe_rect);
        let mut safe_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(shell_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        safe_ui.set_clip_rect(safe_rect);
        eframe::App::ui(&mut self.shell, &mut safe_ui, frame);
        if self.shell.take_keypad_request() {
            self.keypad = Some(Keypad {
                text: String::new(),
            });
        }

        // A Browse pressed while a browser is open is dropped: the open
        // browser, and whatever was typed in it, stays.
        if let Some(request) = self.shell.take_browse_request() {
            if self.browser.is_none() {
                self.browser = Some(FileBrowser::open(request, &self.app));
            } else {
                self.shell.dismiss_browse_request(request.target);
            }
        }
        if let Some(browser) = &mut self.browser {
            match browser.show(&ctx, safe_rect, &self.app) {
                BrowserOutcome::Browsing => {}
                BrowserOutcome::Chosen { target, path } => {
                    self.shell.apply_browsed_path(target, path);
                    self.browser = None;
                }
                BrowserOutcome::Dismissed => {
                    self.shell.dismiss_browse_request(browser.target);
                    self.browser = None;
                }
            }
        }
        self.draw_keypad(&ctx, safe_rect);
        self.perform_close_action(&ctx);
    }

    /// The activity's window is being taken away — the app went to the
    /// background, the last call before Android may kill the process — or
    /// eframe is ending its loop after a failure: the shell writes every
    /// edit still in memory.
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::App::save(&mut self.shell, storage);
    }

    fn auto_save_interval(&self) -> std::time::Duration {
        eframe::App::auto_save_interval(&self.shell)
    }

    fn persist_egui_memory(&self) -> bool {
        eframe::App::persist_egui_memory(&self.shell)
    }

    /// eframe is ending its loop, which on a phone only a failure of
    /// eframe's own does: every VM's run is asked to stop, and the shell
    /// writes every edit still in memory (`NativeShellApp::on_exit`).
    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        eframe::App::on_exit(&mut self.shell, gl);
    }
}

/// Typed text waiting to be sent from the key pad.
struct Keypad {
    text: String,
}

/// `key` pressed while `modifiers` are held: every press in order, then every
/// release in reverse, so the guest never sees a modifier let go early.
fn chord(modifiers: &[BxKey], key: BxKey) -> Vec<(BxKey, bool)> {
    let mut keys: Vec<(BxKey, bool)> = modifiers.iter().map(|&modifier| (modifier, true)).collect();
    keys.push((key, true));
    keys.push((key, false));
    keys.extend(modifiers.iter().rev().map(|&modifier| (modifier, false)));
    keys
}

/// Queues `keys` for the guest in order, through the same queue the console's
/// keyboard feeds. The queue grows on the host side and takes every event; a
/// refusal would stop the sequence where it stands rather than leave the
/// guest a press with no release after it.
fn send_keys(shared: &Mutex<SharedDisplay>, keys: &[(BxKey, bool)]) {
    let Ok(mut display) = shared.lock() else {
        log::error!("the shared display is poisoned; key pad input dropped");
        return;
    };
    for &(key, pressed) in keys {
        if !display.push(HostInputEvent::Key(key, pressed)) {
            log::warn!("the guest key queue refused {key:?}; the rest of the sequence was dropped");
            return;
        }
    }
}

/// Whether the app can read all of shared storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StorageAccess {
    Granted,
    /// Only the app's own files and whatever scoped storage shows are listed.
    Missing,
}

/// What the browser shows for its directory.
enum Listing {
    Entries(Vec<DirectoryEntry>),
    Unreadable(String),
}

impl Listing {
    fn of(dir: &Path, filter: FileFilter) -> Self {
        match list_directory(dir, filter) {
            Ok(entries) => Self::Entries(entries),
            Err(error) => Self::Unreadable(format!("cannot open {}: {error}", dir.display())),
        }
    }
}

enum BrowserOutcome {
    Browsing,
    Chosen { target: BrowseTarget, path: PathBuf },
    Dismissed,
}

/// The file chooser a phone draws over the shell to answer a Browse press.
struct FileBrowser {
    target: BrowseTarget,
    filter: FileFilter,
    /// The name a file still to be created gets; `None` when an existing file
    /// is chosen.
    file_name: Option<String>,
    dir: PathBuf,
    listing: Listing,
    access: StorageAccess,
    typed_path: String,
    /// Whether the app had focus last frame. Regaining it — back from the
    /// settings page the access request opened — reads the grant again.
    focused: bool,
}

impl FileBrowser {
    /// Opens beside the path the field holds, or in the shared Download folder
    /// when that names no directory. Storage access is asked for once, here,
    /// when the app lacks it and that folder is outside the app's own
    /// storage, which it reads with no grant; later, only the "Grant access"
    /// button asks.
    fn open(request: BrowseRequest, app: &AndroidApp) -> Self {
        let filter = match request.target {
            BrowseTarget::Cdrom => FileFilter::Extension("iso"),
            BrowseTarget::NewFloppy => FileFilter::Extension("img"),
            // An Arm board's disk may be an ISO as well as a raw image.
            BrowseTarget::HardDisk
            | BrowseTarget::MoveDisk
            | BrowseTarget::ExportDiskSnapshot
            | BrowseTarget::NewDisk
            | BrowseTarget::Bios
            | BrowseTarget::VgaBios
            | BrowseTarget::Firmware
            | BrowseTarget::FirmwareVars
            | BrowseTarget::Kernel
            | BrowseTarget::Initrd
            | BrowseTarget::DeviceTree
            | BrowseTarget::SymbolFile
            | BrowseTarget::SourceFile => FileFilter::Any,
            BrowseTarget::RamDump => FileFilter::Extension("bin"),
        };
        let dir = request
            .current
            .parent()
            .filter(|parent| parent.is_dir())
            .map(Path::to_path_buf)
            .unwrap_or_else(downloads_dir);
        let file_name = request.save_name.map(|offered| {
            request
                .current
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
                .unwrap_or(offered)
                .to_owned()
        });
        let own_storage: Vec<PathBuf> = [app.internal_data_path(), app.external_data_path()]
            .into_iter()
            .flatten()
            .collect();
        let access = storage_access(app);
        if access == StorageAccess::Missing
            && crate::android_support::needs_storage_access(&dir, &own_storage)
        {
            request_storage_access(app);
        }
        let listing = Listing::of(&dir, filter);
        Self {
            target: request.target,
            filter,
            file_name,
            dir,
            listing,
            access,
            typed_path: request.current.display().to_string(),
            focused: true,
        }
    }

    fn open_dir(&mut self, dir: PathBuf) {
        self.listing = Listing::of(&dir, self.filter);
        self.dir = dir;
    }

    fn refresh(&mut self, app: &AndroidApp) {
        self.access = storage_access(app);
        self.listing = Listing::of(&self.dir, self.filter);
    }

    fn show(
        &mut self,
        ctx: &egui::Context,
        safe_rect: egui::Rect,
        app: &AndroidApp,
    ) -> BrowserOutcome {
        let focused = ctx.input(|input| input.focused);
        if focused && !self.focused {
            self.refresh(app);
        }
        self.focused = focused;

        let mut outcome = BrowserOutcome::Browsing;
        let mut open = true;
        let title = if self.file_name.is_some() {
            "Save disk image"
        } else {
            "Choose a file"
        };
        egui::Window::new(title)
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .constrain_to(safe_rect)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let parent = self.dir.parent().map(Path::to_path_buf);
                    if ui
                        .add_enabled(parent.is_some(), egui::Button::new("Up"))
                        .clicked()
                    {
                        if let Some(parent) = parent {
                            self.open_dir(parent);
                        }
                    }
                    if ui.button("Downloads").clicked() {
                        self.open_dir(downloads_dir());
                    }
                    if ui.button("Refresh").clicked() {
                        self.refresh(app);
                    }
                });
                ui.label(
                    RichText::new(self.dir.display().to_string())
                        .monospace()
                        .size(11.0),
                );
                if self.access == StorageAccess::Missing {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Without \"All files access\" only some files are listed.");
                        if ui.button("Grant access").clicked() {
                            request_storage_access(app);
                        }
                    });
                }

                let clicked = egui::ScrollArea::vertical()
                    .max_height(220.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| match &self.listing {
                        Listing::Unreadable(message) => {
                            ui.label(message.as_str());
                            None
                        }
                        Listing::Entries(entries) if entries.is_empty() => {
                            ui.label("Nothing to choose here.");
                            None
                        }
                        Listing::Entries(entries) => {
                            let mut clicked = None;
                            for entry in entries {
                                let label = match entry.kind {
                                    EntryKind::Directory => format!("{}/", entry.name),
                                    EntryKind::File => entry.name.clone(),
                                };
                                if ui.button(label).clicked() {
                                    clicked = Some(entry.clone());
                                }
                            }
                            clicked
                        }
                    })
                    .inner;
                if let Some(entry) = clicked {
                    match entry.kind {
                        EntryKind::Directory => self.open_dir(entry.path),
                        EntryKind::File => {
                            outcome = BrowserOutcome::Chosen {
                                target: self.target,
                                path: entry.path,
                            };
                        }
                    }
                }

                ui.separator();
                match &mut self.file_name {
                    Some(file_name) => {
                        // "Save here" means the folder shown: it takes a
                        // name that is one file name and nothing that would
                        // put the file somewhere else.
                        ui.horizontal(|ui| {
                            ui.label("Name");
                            ui.add(egui::TextEdit::singleline(file_name).desired_width(240.0));
                            let name = crate::android_support::own_file_name(file_name);
                            if ui
                                .add_enabled(name.is_some(), egui::Button::new("Save here"))
                                .clicked()
                            {
                                if let Some(name) = name {
                                    outcome = BrowserOutcome::Chosen {
                                        target: self.target,
                                        path: self.dir.join(name),
                                    };
                                }
                            }
                        });
                        let typed_a_path = !file_name.trim().is_empty()
                            && crate::android_support::own_file_name(file_name).is_none();
                        if typed_a_path {
                            ui.label(
                                RichText::new("Enter a file name, not a path")
                                    .color(crate::shell::theme::ACCENT_AMBER),
                            );
                        }
                    }
                    None => {
                        let mut use_typed = false;
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.typed_path)
                                    .desired_width(360.0)
                                    .hint_text("/storage/emulated/0/Download/alpine.iso"),
                            );
                            use_typed = ui
                                .add_enabled(
                                    !self.typed_path.trim().is_empty(),
                                    egui::Button::new("Use this path"),
                                )
                                .clicked();
                        });
                        if use_typed {
                            let path = PathBuf::from(self.typed_path.trim());
                            if path.is_file() {
                                outcome = BrowserOutcome::Chosen {
                                    target: self.target,
                                    path,
                                };
                            } else {
                                self.listing = Listing::Unreadable(format!(
                                    "{} is not a file this app can read",
                                    path.display()
                                ));
                            }
                        }
                    }
                }
            });
        if open {
            outcome
        } else {
            BrowserOutcome::Dismissed
        }
    }
}

/// The shared Download folder, or the shared storage root when that is not a
/// directory the app can see.
fn downloads_dir() -> PathBuf {
    let shared = std::env::var_os("EXTERNAL_STORAGE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/storage/emulated/0"));
    let downloads = shared.join("Download");
    if downloads.is_dir() {
        downloads
    } else {
        shared
    }
}

/// Whether the app can read and write all of shared storage: on Android 11
/// and later the "All files access" grant, before that both READ and
/// WRITE_EXTERNAL_STORAGE. A failed check counts as missing access.
fn storage_access(app: &AndroidApp) -> StorageAccess {
    match with_activity(app, storage_access_granted) {
        Ok(true) => StorageAccess::Granted,
        Ok(false) => StorageAccess::Missing,
        Err(error) => {
            log::warn!("could not check the storage permission: {error}");
            StorageAccess::Missing
        }
    }
}

/// Runs `body` on this thread attached to the process's Java VM, with the
/// NativeActivity's Java object: the one door every Java call here goes
/// through. A failure leaves no Java exception pending for the next call on
/// the thread; it is cleared before the error is returned.
fn with_activity<T, F>(app: &AndroidApp, body: F) -> jni::errors::Result<T>
where
    F: FnOnce(&mut jni::Env<'_>, &jni::objects::JObject<'_>) -> jni::errors::Result<T>,
{
    // SAFETY: android-activity hands out the process's Java VM, which lives as
    // long as the process does.
    let vm = unsafe { jni::JavaVM::from_raw(app.vm_as_ptr().cast()) };
    vm.attach_current_thread(|env| -> jni::errors::Result<T> {
        let raw_activity = app.activity_as_ptr() as jni::sys::jobject;
        // SAFETY: `activity_as_ptr` is a global reference to the
        // NativeActivity's Java object, which android-activity holds for as
        // long as `app` lives.
        let activity = unsafe {
            env.as_cast_raw::<jni::objects::Global<jni::objects::JObject>>(&raw_activity)
        };
        let result = match activity {
            Ok(activity) => body(env, activity.as_ref()),
            Err(error) => Err(error),
        };
        if result.is_err() {
            env.exception_clear();
        }
        result
    })
}

/// `WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON`.
const FLAG_KEEP_SCREEN_ON: i32 = 0x0000_0080;
/// `WindowManager.LayoutParams.FLAG_FULLSCREEN`.
const FLAG_FULLSCREEN: i32 = 0x0000_0400;
/// `WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE`: a swipe
/// from the edge shows the hidden bars for a moment, then they hide again.
const BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE: i32 = 2;
/// Before Android 11, the same through `View.setSystemUiVisibility`:
/// IMMERSIVE_STICKY | LAYOUT_FULLSCREEN | LAYOUT_HIDE_NAVIGATION |
/// LAYOUT_STABLE | FULLSCREEN | HIDE_NAVIGATION.
const IMMERSIVE_STICKY_UI: i32 = 0x1000 | 0x0400 | 0x0200 | 0x0100 | 0x0004 | 0x0002;

/// Makes the activity's window a game's: adds `add` to its flags, clears
/// `clear`, and hides the status and navigation bars until a swipe from the
/// edge shows them for a moment. Runs on Android's UI thread, which owns the
/// window.
fn apply_game_window(app: &AndroidApp, add: i32, clear: i32) -> jni::errors::Result<()> {
    with_activity(app, |env, activity| {
        let window = env
            .call_method(
                activity,
                jni::jni_str!("getWindow"),
                jni::jni_sig!("()Landroid/view/Window;"),
                &[],
            )?
            .l()?;
        env.call_method(
            &window,
            jni::jni_str!("addFlags"),
            jni::jni_sig!("(I)V"),
            &[jni::objects::JValue::Int(add)],
        )?
        .v()?;
        env.call_method(
            &window,
            jni::jni_str!("clearFlags"),
            jni::jni_sig!("(I)V"),
            &[jni::objects::JValue::Int(clear)],
        )?
        .v()?;
        if sdk_level(env)? >= ANDROID_11 {
            let controller = env
                .call_method(
                    &window,
                    jni::jni_str!("getInsetsController"),
                    jni::jni_sig!("()Landroid/view/WindowInsetsController;"),
                    &[],
                )?
                .l()?;
            env.call_method(
                &controller,
                jni::jni_str!("setSystemBarsBehavior"),
                jni::jni_sig!("(I)V"),
                &[jni::objects::JValue::Int(
                    BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE,
                )],
            )?
            .v()?;
            let types = env.find_class(jni::jni_str!("android/view/WindowInsets$Type"))?;
            let system_bars = env
                .call_static_method(
                    types,
                    jni::jni_str!("systemBars"),
                    jni::jni_sig!("()I"),
                    &[],
                )?
                .i()?;
            env.call_method(
                &controller,
                jni::jni_str!("hide"),
                jni::jni_sig!("(I)V"),
                &[jni::objects::JValue::Int(system_bars)],
            )?
            .v()
        } else {
            let decor = env
                .call_method(
                    &window,
                    jni::jni_str!("getDecorView"),
                    jni::jni_sig!("()Landroid/view/View;"),
                    &[],
                )?
                .l()?;
            env.call_method(
                &decor,
                jni::jni_str!("setSystemUiVisibility"),
                jni::jni_sig!("(I)V"),
                &[jni::objects::JValue::Int(IMMERSIVE_STICKY_UI)],
            )?
            .v()
        }
    })
}

/// Hide or Quit, on Android's UI thread: the app goes to the background,
/// its VMs running after Hide and stopped after Quit, and the log says
/// whether Android let it.
fn go_to_background(app: &AndroidApp) {
    match move_task_to_back(app) {
        Ok(true) => log::info!("the app went to the background"),
        Ok(false) => log::warn!("Android kept the app in front: it did not move to the background"),
        Err(error) => log::warn!("the app could not go to the background: {error}"),
    }
}

/// Sends the app to the background, as Home does; whatever still runs in
/// it runs on for as long as Android lets the process run. Answers whether
/// it moved.
fn move_task_to_back(app: &AndroidApp) -> jni::errors::Result<bool> {
    with_activity(app, |env, activity| {
        env.call_method(
            activity,
            jni::jni_str!("moveTaskToBack"),
            jni::jni_sig!("(Z)Z"),
            &[jni::objects::JValue::Bool(true)],
        )?
        .z()
    })
}

fn storage_access_granted(
    env: &mut jni::Env<'_>,
    activity: &jni::objects::JObject<'_>,
) -> jni::errors::Result<bool> {
    if sdk_level(env)? >= ANDROID_11 {
        let environment = env.find_class(jni::jni_str!("android/os/Environment"))?;
        return env
            .call_static_method(
                environment,
                jni::jni_str!("isExternalStorageManager"),
                jni::jni_sig!("()Z"),
                &[],
            )?
            .z();
    }
    for name in [READ_EXTERNAL_STORAGE, WRITE_EXTERNAL_STORAGE] {
        if !permission_granted(env, activity, name)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether the user has granted the app the runtime permission `name`.
fn permission_granted(
    env: &mut jni::Env<'_>,
    activity: &jni::objects::JObject<'_>,
    name: &str,
) -> jni::errors::Result<bool> {
    let permission = env.new_string(name)?;
    let state = env
        .call_method(
            activity,
            jni::jni_str!("checkSelfPermission"),
            jni::jni_sig!("(Ljava/lang/String;)I"),
            &[jni::objects::JValue::Object(&permission)],
        )?
        .i()?;
    Ok(state == PERMISSION_GRANTED)
}

/// Shows Android's prompt for the runtime permissions `names`; the answer
/// comes back under `code`, which nothing here listens for.
fn request_permissions(
    env: &mut jni::Env<'_>,
    activity: &jni::objects::JObject<'_>,
    names: &[&str],
    code: i32,
) -> jni::errors::Result<()> {
    let string_class = env.find_class(jni::jni_str!("java/lang/String"))?;
    let length = i32::try_from(names.len())
        .map_err(|_| jni::errors::Error::JniCall(jni::errors::JniError::InvalidArguments))?;
    let permissions = env.new_object_array(length, string_class, jni::objects::JObject::null())?;
    for (index, name) in names.iter().enumerate() {
        let permission = env.new_string(name)?;
        permissions.set_element(env, index, &permission)?;
    }
    env.call_method(
        activity,
        jni::jni_str!("requestPermissions"),
        jni::jni_sig!("([Ljava/lang/String;I)V"),
        &[
            jni::objects::JValue::Object(&permissions),
            jni::objects::JValue::Int(code),
        ],
    )?;
    Ok(())
}

/// Starts `VmService`: a foreground service with a notification, and a wake
/// lock that keeps the processor running with the screen off, so Android
/// neither puts the app to sleep nor closes it while a VM runs. From
/// Android 13 the notification shows only with the user's permission, which
/// is asked for first; the service runs whatever the answer. The calls
/// belong to Android's UI thread, so they are posted there.
pub(crate) fn keep_alive(app: &AndroidApp) {
    let activity = app.clone();
    app.run_on_java_main_thread(Box::new(move || {
        if let Err(error) = with_activity(&activity, ask_to_notify) {
            log::warn!("could not ask to show the running-VM notification: {error}");
        }
        match with_activity(&activity, start_vm_service) {
            Ok(ServiceStart::Started) => {
                log::info!("VmService started: the VMs keep running with the screen off")
            }
            Ok(ServiceStart::NotInApk) => log::warn!(
                "this APK declares no {VM_SERVICE}, so Android may close the app once the \
                 screen is off"
            ),
            Err(error) => log::warn!(
                "VmService did not start, so Android may close the app once the screen is \
                 off: {error}"
            ),
        }
    }));
}

/// Stops `VmService`: the last VM is off, and the app lets the phone sleep.
/// Posted to Android's UI thread, after the start it follows.
pub(crate) fn let_go(app: &AndroidApp) {
    let activity = app.clone();
    app.run_on_java_main_thread(Box::new(move || {
        match with_activity(&activity, stop_vm_service) {
            Ok(true) => log::info!("VmService stopped: no VM runs"),
            Ok(false) => log::info!("VmService was not running"),
            Err(error) => log::warn!("VmService did not stop, so the phone stays awake: {error}"),
        }
    }));
}

/// Whether Android found the service to start.
enum ServiceStart {
    Started,
    /// The APK declares no such service.
    NotInApk,
}

fn ask_to_notify(
    env: &mut jni::Env<'_>,
    activity: &jni::objects::JObject<'_>,
) -> jni::errors::Result<()> {
    if sdk_level(env)? < ANDROID_13 || permission_granted(env, activity, POST_NOTIFICATIONS)? {
        return Ok(());
    }
    request_permissions(
        env,
        activity,
        &[POST_NOTIFICATIONS],
        NOTIFICATION_REQUEST_CODE,
    )
}

fn start_vm_service(
    env: &mut jni::Env<'_>,
    activity: &jni::objects::JObject<'_>,
) -> jni::errors::Result<ServiceStart> {
    let intent = vm_service_intent(env, activity)?;
    let started = if sdk_level(env)? >= ANDROID_8 {
        env.call_method(
            activity,
            jni::jni_str!("startForegroundService"),
            jni::jni_sig!("(Landroid/content/Intent;)Landroid/content/ComponentName;"),
            &[jni::objects::JValue::Object(&intent)],
        )?
    } else {
        env.call_method(
            activity,
            jni::jni_str!("startService"),
            jni::jni_sig!("(Landroid/content/Intent;)Landroid/content/ComponentName;"),
            &[jni::objects::JValue::Object(&intent)],
        )?
    }
    .l()?;
    Ok(if started.is_null() {
        ServiceStart::NotInApk
    } else {
        ServiceStart::Started
    })
}

/// Answers whether a running service was stopped.
fn stop_vm_service(
    env: &mut jni::Env<'_>,
    activity: &jni::objects::JObject<'_>,
) -> jni::errors::Result<bool> {
    let intent = vm_service_intent(env, activity)?;
    env.call_method(
        activity,
        jni::jni_str!("stopService"),
        jni::jni_sig!("(Landroid/content/Intent;)Z"),
        &[jni::objects::JValue::Object(&intent)],
    )?
    .z()
}

/// An intent naming `VmService` by its class name: the class is the app's
/// own, which a thread attached from native code cannot look up by
/// `FindClass`.
fn vm_service_intent<'local>(
    env: &mut jni::Env<'local>,
    activity: &jni::objects::JObject<'_>,
) -> jni::errors::Result<jni::objects::JObject<'local>> {
    let intent_class = env.find_class(jni::jni_str!("android/content/Intent"))?;
    let blank = env.new_object(&intent_class, jni::jni_sig!("()V"), &[])?;
    let name = env.new_string(VM_SERVICE)?;
    env.call_method(
        &blank,
        jni::jni_str!("setClassName"),
        jni::jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Landroid/content/Intent;"),
        &[
            jni::objects::JValue::Object(activity),
            jni::objects::JValue::Object(&name),
        ],
    )?
    .l()
}

/// Every end of this app's process Android still keeps, newest first
/// (`ActivityManager.getHistoricalProcessExitReasons`, Android 11 and later;
/// none before).
fn previous_ends(
    env: &mut jni::Env<'_>,
    activity: &jni::objects::JObject<'_>,
) -> jni::errors::Result<Vec<ExitRecord>> {
    if sdk_level(env)? < ANDROID_11 {
        return Ok(Vec::new());
    }
    let service = env.new_string("activity")?;
    let manager = env
        .call_method(
            activity,
            jni::jni_str!("getSystemService"),
            jni::jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
            &[jni::objects::JValue::Object(&service)],
        )?
        .l()?;
    // No package name: this app's own; no pid and no limit: every end kept.
    let ends = env
        .call_method(
            &manager,
            jni::jni_str!("getHistoricalProcessExitReasons"),
            jni::jni_sig!("(Ljava/lang/String;II)Ljava/util/List;"),
            &[
                jni::objects::JValue::Object(&jni::objects::JObject::null()),
                jni::objects::JValue::Int(0),
                jni::objects::JValue::Int(0),
            ],
        )?
        .l()?;
    let count = env
        .call_method(&ends, jni::jni_str!("size"), jni::jni_sig!("()I"), &[])?
        .i()?;
    let mut records = Vec::new();
    for index in 0..count {
        let record = env.with_local_frame(8, |env| -> jni::errors::Result<ExitRecord> {
            let end = env
                .call_method(
                    &ends,
                    jni::jni_str!("get"),
                    jni::jni_sig!("(I)Ljava/lang/Object;"),
                    &[jni::objects::JValue::Int(index)],
                )?
                .l()?;
            exit_record(env, &end)
        })?;
        records.push(record);
    }
    Ok(records)
}

/// One `ApplicationExitInfo`, read into a record.
fn exit_record(
    env: &mut jni::Env<'_>,
    end: &jni::objects::JObject<'_>,
) -> jni::errors::Result<ExitRecord> {
    let reason = env
        .call_method(end, jni::jni_str!("getReason"), jni::jni_sig!("()I"), &[])?
        .i()?;
    let status = env
        .call_method(end, jni::jni_str!("getStatus"), jni::jni_sig!("()I"), &[])?
        .i()?;
    let importance = env
        .call_method(
            end,
            jni::jni_str!("getImportance"),
            jni::jni_sig!("()I"),
            &[],
        )?
        .i()?;
    let at = env
        .call_method(
            end,
            jni::jni_str!("getTimestamp"),
            jni::jni_sig!("()J"),
            &[],
        )?
        .j()?;
    let resident = env
        .call_method(end, jni::jni_str!("getRss"), jni::jni_sig!("()J"), &[])?
        .j()?;
    let note = env
        .call_method(
            end,
            jni::jni_str!("getDescription"),
            jni::jni_sig!("()Ljava/lang/String;"),
            &[],
        )?
        .l()?;
    let description = if note.is_null() {
        None
    } else {
        let note = env.cast_local::<jni::objects::JString>(note)?;
        Some(note.try_to_string(env)?)
    };
    Ok(ExitRecord {
        reason: ExitReason::from_code(reason),
        status,
        standing: ExitStanding::of(importance),
        at: EpochMillis(at),
        resident: Kib(resident),
        description,
    })
}

/// Asks for shared-storage access: on Android 11 and later by opening this
/// app's "All files access" page (the list of apps, on a device without that
/// page), before that with the prompt for READ and WRITE_EXTERNAL_STORAGE.
/// The answer arrives after the user returns, and the browser reads it again
/// when the app regains focus.
fn request_storage_access(app: &AndroidApp) {
    if let Err(error) = with_activity(app, ask_for_storage_access) {
        log::warn!("could not ask for storage access: {error}");
    }
}

fn ask_for_storage_access(
    env: &mut jni::Env<'_>,
    activity: &jni::objects::JObject<'_>,
) -> jni::errors::Result<()> {
    if sdk_level(env)? >= ANDROID_11 {
        let intent_class = env.find_class(jni::jni_str!("android/content/Intent"))?;
        let package = env
            .call_method(
                activity.as_ref(),
                jni::jni_str!("getPackageName"),
                jni::jni_sig!("()Ljava/lang/String;"),
                &[],
            )?
            .l()?;
        let scheme = env.new_string("package")?;
        let uri_class = env.find_class(jni::jni_str!("android/net/Uri"))?;
        let uri = env
            .call_static_method(
                uri_class,
                jni::jni_str!("fromParts"),
                jni::jni_sig!(
                    "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Landroid/net/Uri;"
                ),
                &[
                    jni::objects::JValue::Object(&scheme),
                    jni::objects::JValue::Object(&package),
                    jni::objects::JValue::Object(&jni::objects::JObject::null()),
                ],
            )?
            .l()?;
        let action = env.new_string(MANAGE_APP_ALL_FILES_ACCESS)?;
        let app_page = env.new_object(
            &intent_class,
            jni::jni_sig!("(Ljava/lang/String;Landroid/net/Uri;)V"),
            &[
                jni::objects::JValue::Object(&action),
                jni::objects::JValue::Object(&uri),
            ],
        )?;
        match env.call_method(
            activity.as_ref(),
            jni::jni_str!("startActivity"),
            jni::jni_sig!("(Landroid/content/Intent;)V"),
            &[jni::objects::JValue::Object(&app_page)],
        ) {
            Ok(_) => return Ok(()),
            Err(error) => {
                env.exception_clear();
                log::info!(
                    "no per-app \"All files access\" page ({error}); opening the list of apps"
                );
            }
        }
        let action = env.new_string(MANAGE_ALL_FILES_ACCESS)?;
        let app_list = env.new_object(
            &intent_class,
            jni::jni_sig!("(Ljava/lang/String;)V"),
            &[jni::objects::JValue::Object(&action)],
        )?;
        env.call_method(
            activity.as_ref(),
            jni::jni_str!("startActivity"),
            jni::jni_sig!("(Landroid/content/Intent;)V"),
            &[jni::objects::JValue::Object(&app_list)],
        )?;
        return Ok(());
    }
    request_permissions(
        env,
        activity,
        &[READ_EXTERNAL_STORAGE, WRITE_EXTERNAL_STORAGE],
        STORAGE_REQUEST_CODE,
    )
}

/// `Build.VERSION.SDK_INT`, the API level the device runs.
fn sdk_level(env: &mut jni::Env<'_>) -> jni::errors::Result<i32> {
    let version = env.find_class(jni::jni_str!("android/os/Build$VERSION"))?;
    env.get_static_field(&version, jni::jni_str!("SDK_INT"), jni::jni_sig!("I"))?
        .i()
}
