use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use std::{env, thread};

use adb_client::ADBDeviceExt;
use adb_client::server::ADBServer;
use adb_client::server_device::ADBServerDevice;

pub mod ci;
pub mod hot_loop;
pub mod nested_kvm;
pub mod shape;
pub mod shell_writes;
pub mod tier_p;

const CMDLINE_TOOLS_VERSION: &str = "14742923";
const ANDROID_PLATFORM: &str = "android-34";
const BUILD_TOOLS_VERSION: &str = "35.0.0";
const NDK_VERSION: &str = "29.0.14206865";
const RUST_TARGET: &str = "aarch64-linux-android";
const ANDROID_PACKAGE: &str = "com.rustybox.android";
const LOCAL_SIGNING_PASSWORD: &str = "android";
const ANDROID_COMPONENT: &str = "com.rustybox.android/android.app.NativeActivity";
const APK_NAME: &str = "RustyBoxAndroid.apk";

/// The cargo profile the APK builds with, `[profile.android]` in the
/// workspace manifest; cargo-apk writes its APK under `target/<profile>/apk`,
/// and [`package_apk`] replaces it there with the one the phone installs.
const ANDROID_PROFILE: &str = "android";
/// The manifest the APK ships and the Java it carries, relative to the
/// repository: cargo-apk can neither declare a service nor compile Java.
const ANDROID_SOURCES: &str = "rusty_box_gui/android";
/// The lowest API level the APK runs on, as its manifest names it.
const ANDROID_MIN_SDK: &str = "23";
/// The signing variables cargo-apk reads for [`ANDROID_PROFILE`]: it names
/// them `CARGO_APK_<PROFILE>_KEYSTORE` and `…_KEYSTORE_PASSWORD`.
const SIGNING_KEYSTORE_ENV: &str = "CARGO_APK_ANDROID_KEYSTORE";
const SIGNING_PASSWORD_ENV: &str = "CARGO_APK_ANDROID_KEYSTORE_PASSWORD";

/// Code generation for the phone's Snapdragon 8 Gen 2, tuned for its
/// Cortex-X3 prime core. Its Cortex-A715, A710 and A510 cores share the X3's
/// feature set apart from SPE, a profiler extension codegen never emits, so
/// the binary may run on any of them. SVE and SVE2 stay off: they execute only
/// where the kernel enables them, and at this chip's 128-bit vector length
/// they are no wider than NEON. The APK therefore needs an ARMv9.0-A CPU with
/// the X3's extensions; a caller's own rustflags follow these, so
/// `RUSTFLAGS=-Ctarget-cpu=generic` builds one for any 64-bit ARM phone.
const ANDROID_CODEGEN_FLAGS: [&str; 2] = ["-Ctarget-cpu=cortex-x3", "-Ctarget-feature=-sve"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOs {
    Windows,
    Macos,
    Linux,
}

impl HostOs {
    fn current() -> Result<Self, String> {
        match env::consts::OS {
            "windows" => Ok(Self::Windows),
            "macos" => Ok(Self::Macos),
            "linux" => Ok(Self::Linux),
            other => Err(format!(
                "unsupported host OS {other:?}; Android xtask supports Windows, macOS, and Linux"
            )),
        }
    }

    fn exe_suffix(self) -> &'static str {
        match self {
            Self::Windows => ".exe",
            Self::Macos | Self::Linux => "",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AndroidAction {
    Build,
    Run,
    Screenshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AndroidCommand {
    pub action: AndroidAction,
    pub sdk: Option<PathBuf>,
    pub screenshot: Option<PathBuf>,
    pub skip_sdk: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XtaskCommand {
    Android(AndroidCommand),
    Ci(ci::CiCommand),
    PerfBaseline(ci::PerfBaselineCommand),
    /// Count the AArch64 trace loop's host instructions and write them as
    /// the baseline the ci step holds them to.
    HotLoopBaseline,
    CheckShellCommand,
    DomainTypeInventory,
    /// Boot a nested KVM guest on the Arm board, in this terminal.
    NestedKvm(nested_kvm::NestedKvmCommand),
}

struct AndroidContext {
    host: HostOs,
    repo: PathBuf,
    home: PathBuf,
    sdk: PathBuf,
    ndk: PathBuf,
    path: std::ffi::OsString,
}

impl AndroidContext {
    fn new(command: &AndroidCommand) -> Result<Self, String> {
        let host = HostOs::current()?;
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .ok_or_else(|| "xtask manifest directory has no parent".to_string())?
            .to_path_buf();
        let home = home_dir()?;
        let sdk = command
            .sdk
            .clone()
            .or_else(|| env::var_os("ANDROID_HOME").map(PathBuf::from))
            .or_else(|| env::var_os("ANDROID_SDK_ROOT").map(PathBuf::from))
            .unwrap_or_else(|| home.join("Android").join("Sdk"));
        let ndk = sdk.join("ndk").join(NDK_VERSION);
        let path = android_path(&sdk)?;
        Ok(Self {
            host,
            repo,
            home,
            sdk,
            ndk,
            path,
        })
    }

    fn sdkmanager(&self) -> PathBuf {
        sdkmanager_path(&self.sdk, self.host)
    }

    fn adb_path(&self) -> Option<String> {
        let path = self
            .sdk
            .join("platform-tools")
            .join(format!("adb{}", self.host.exe_suffix()));
        path.exists().then(|| path_for_env(&path))
    }

    fn apk_path(&self) -> PathBuf {
        self.repo
            .join("target")
            .join(ANDROID_PROFILE)
            .join("apk")
            .join("examples")
            .join(APK_NAME)
    }

    fn signing_keystore(&self) -> PathBuf {
        self.home
            .join(".android")
            .join("rusty_box_android_xtask_debug.keystore")
    }

    fn build_tool(&self, tool: BuildTool) -> PathBuf {
        self.sdk
            .join("build-tools")
            .join(BUILD_TOOLS_VERSION)
            .join(tool.file_name(self.host))
    }

    /// The Android API the Java is compiled and dexed against.
    fn android_jar(&self) -> PathBuf {
        self.sdk
            .join("platforms")
            .join(ANDROID_PLATFORM)
            .join("android.jar")
    }

    /// Where [`package_apk`] works; emptied at the start of each build.
    fn package_dir(&self) -> PathBuf {
        self.repo
            .join("target")
            .join(ANDROID_PROFILE)
            .join("apk")
            .join("package")
    }
}

/// An SDK build tool the APK is packed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildTool {
    Aapt2,
    D8,
    Zipalign,
    Apksigner,
}

impl BuildTool {
    /// The tool's file in `build-tools/<version>`: d8 and apksigner are
    /// batch files on Windows.
    pub fn file_name(self, host: HostOs) -> &'static str {
        match (self, host) {
            (Self::Aapt2, HostOs::Windows) => "aapt2.exe",
            (Self::Aapt2, HostOs::Macos | HostOs::Linux) => "aapt2",
            (Self::D8, HostOs::Windows) => "d8.bat",
            (Self::D8, HostOs::Macos | HostOs::Linux) => "d8",
            (Self::Zipalign, HostOs::Windows) => "zipalign.exe",
            (Self::Zipalign, HostOs::Macos | HostOs::Linux) => "zipalign",
            (Self::Apksigner, HostOs::Windows) => "apksigner.bat",
            (Self::Apksigner, HostOs::Macos | HostOs::Linux) => "apksigner",
        }
    }
}

/// The keystore the APK is signed with, and its password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApkSigning {
    pub keystore: PathBuf,
    pub password: String,
}

/// The version an APK declares, as `aapt2 dump badging` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApkVersion {
    pub code: String,
    pub name: String,
}

pub fn main_entry() -> Result<(), String> {
    let command = parse_args(env::args().skip(1))?;
    execute(command)
}

pub fn parse_args<I, S>(args: I) -> Result<XtaskCommand, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        return Err(usage());
    }
    match args[0].as_str() {
        "android" => parse_android_args(&args[1..]).map(XtaskCommand::Android),
        "ci" => ci::parse_ci_args(&args[1..]).map(XtaskCommand::Ci),
        "perf-baseline" => Ok(XtaskCommand::PerfBaseline(
            ci::PerfBaselineCommand::default(),
        )),
        "hot-loop-baseline" => Ok(XtaskCommand::HotLoopBaseline),
        "check-shell-command" => Ok(XtaskCommand::CheckShellCommand),
        "domain-type-inventory" => Ok(XtaskCommand::DomainTypeInventory),
        "nested-kvm" => nested_kvm::parse_nested_kvm_args(&args[1..]).map(XtaskCommand::NestedKvm),
        _ => Err(format!("unknown xtask command {:?}\n{}", args[0], usage())),
    }
}

pub fn command_line_tools_url(os: HostOs) -> &'static str {
    match os {
        HostOs::Windows => {
            "https://dl.google.com/android/repository/commandlinetools-win-14742923_latest.zip"
        }
        HostOs::Macos => {
            "https://dl.google.com/android/repository/commandlinetools-mac-14742923_latest.zip"
        }
        HostOs::Linux => {
            "https://dl.google.com/android/repository/commandlinetools-linux-14742923_latest.zip"
        }
    }
}

pub fn sdkmanager_path(sdk: &Path, os: HostOs) -> PathBuf {
    let binary = match os {
        HostOs::Windows => "sdkmanager.bat",
        HostOs::Macos | HostOs::Linux => "sdkmanager",
    };
    sdk.join("cmdline-tools")
        .join("latest")
        .join("bin")
        .join(binary)
}

pub fn cargo_apk_signing_env(keystore: &Path, password: &str) -> Vec<(String, String)> {
    vec![
        (SIGNING_KEYSTORE_ENV.to_string(), path_for_env(keystore)),
        (SIGNING_PASSWORD_ENV.to_string(), password.to_string()),
    ]
}

pub fn cargo_apk_build_args() -> Vec<&'static str> {
    vec![
        "apk",
        "build",
        "-p",
        "rusty_box_gui",
        "--example",
        "rusty_box_gui_android",
        "--profile",
        ANDROID_PROFILE,
    ]
}

/// The rustflags variable to hand cargo-apk: [`ANDROID_CODEGEN_FLAGS`]
/// followed by the caller's own flags, in whichever of the two variables the
/// caller set. cargo-apk (ndk-build `cargo_ndk`) rebuilds
/// `CARGO_ENCODED_RUSTFLAGS` from that one variable and rejects both at once,
/// and `CARGO_ENCODED_RUSTFLAGS` outranks every `rustflags` entry in
/// `.cargo/config.toml`, so the environment is the only route to the build.
fn android_rustflags_env(
    caller_encoded: Option<&str>,
    caller_plain: Option<&str>,
) -> Result<(String, String), String> {
    match (caller_encoded, caller_plain) {
        (Some(_), Some(_)) => Err(
            "both CARGO_ENCODED_RUSTFLAGS and RUSTFLAGS are set; cargo-apk accepts only one"
                .to_string(),
        ),
        (Some(encoded), None) => {
            let mut flags = ANDROID_CODEGEN_FLAGS.to_vec();
            flags.extend(encoded.split('\x1f').filter(|flag| !flag.is_empty()));
            Ok(("CARGO_ENCODED_RUSTFLAGS".to_string(), flags.join("\x1f")))
        }
        (None, plain) => {
            let mut flags = ANDROID_CODEGEN_FLAGS.to_vec();
            flags.extend(plain.unwrap_or_default().split_whitespace());
            Ok(("RUSTFLAGS".to_string(), flags.join(" ")))
        }
    }
}

/// The caller's value of the environment variable `name`, `None` when unset.
fn caller_env(name: &str) -> Result<Option<String>, String> {
    match env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(format!("{name} is not valid Unicode")),
    }
}

pub fn adb_start_args() -> Vec<&'static str> {
    vec!["shell", "am", "start", "-n", ANDROID_COMPONENT]
}

fn execute(command: XtaskCommand) -> Result<(), String> {
    match command {
        XtaskCommand::Android(command) => execute_android(command),
        XtaskCommand::Ci(command) => ci::execute_ci(command),
        XtaskCommand::PerfBaseline(command) => ci::execute_perf_baseline(command),
        XtaskCommand::HotLoopBaseline => ci::execute_hot_loop_baseline(),
        XtaskCommand::CheckShellCommand => shell_writes::execute_check_shell_command(),
        XtaskCommand::DomainTypeInventory => shape::workspace_inventory(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .canonicalize()
                .map_err(|error| error.to_string())?
                .as_path(),
        )
        .map_err(|error| error.to_string()),
        XtaskCommand::NestedKvm(command) => nested_kvm::execute_nested_kvm(command),
    }
}

fn parse_android_args(args: &[String]) -> Result<AndroidCommand, String> {
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        return Err(android_usage());
    }

    let action = match args[0].as_str() {
        "build" => AndroidAction::Build,
        "run" => AndroidAction::Run,
        "screenshot" => AndroidAction::Screenshot,
        other => {
            return Err(format!(
                "unknown android action {other:?}\n{}",
                android_usage()
            ));
        }
    };

    let mut sdk = None;
    let mut screenshot = None;
    let mut skip_sdk = false;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--sdk" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--sdk requires a path".to_string())?;
                sdk = Some(PathBuf::from(value));
            }
            "--screenshot" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--screenshot requires a path".to_string())?;
                screenshot = Some(PathBuf::from(value));
            }
            "--skip-sdk" => skip_sdk = true,
            positional if action == AndroidAction::Screenshot && screenshot.is_none() => {
                screenshot = Some(PathBuf::from(positional));
            }
            other => {
                return Err(format!(
                    "unexpected android argument {other:?}\n{}",
                    android_usage()
                ));
            }
        }
        index += 1;
    }

    if action == AndroidAction::Screenshot && screenshot.is_none() {
        screenshot = Some(PathBuf::from("rustybox_android.png"));
    }

    Ok(AndroidCommand {
        action,
        sdk,
        screenshot,
        skip_sdk,
    })
}

fn execute_android(command: AndroidCommand) -> Result<(), String> {
    let context = AndroidContext::new(&command)?;

    match command.action {
        AndroidAction::Build => {
            let signing = prepare_android_build(&context, &command)?;
            build_apk(&context, &signing)?;
            package_apk(&context, &signing)?;
        }
        AndroidAction::Run => {
            let signing = prepare_android_build(&context, &command)?;
            build_apk(&context, &signing)?;
            package_apk(&context, &signing)?;
            install_and_launch(&context)?;
            if let Some(path) = command.screenshot.as_deref() {
                thread::sleep(Duration::from_secs(10));
                capture_screenshot(&context, path)?;
            }
        }
        AndroidAction::Screenshot => {
            if !command.skip_sdk {
                ensure_android_sdk(&context)?;
            }
            let path = command
                .screenshot
                .as_deref()
                .expect("defaulted screenshot path");
            capture_screenshot(&context, path)?;
        }
    }

    Ok(())
}

/// Readies the SDK, the Rust tools and the signing keystore, and returns the
/// keystore the APK is signed with.
fn prepare_android_build(
    context: &AndroidContext,
    command: &AndroidCommand,
) -> Result<ApkSigning, String> {
    if !command.skip_sdk {
        ensure_android_sdk(context)?;
    }
    ensure_rust_tools(context)?;
    ensure_signing_keystore(context)
}

fn ensure_android_sdk(context: &AndroidContext) -> Result<(), String> {
    ensure_cmdline_tools(context)?;
    accept_licenses(context)?;
    install_sdk_package(context, "platform-tools")?;
    install_sdk_package(context, &format!("platforms;{ANDROID_PLATFORM}"))?;
    install_sdk_package(context, &format!("build-tools;{BUILD_TOOLS_VERSION}"))?;
    install_sdk_package(context, &format!("ndk;{NDK_VERSION}"))?;
    Ok(())
}

fn ensure_cmdline_tools(context: &AndroidContext) -> Result<(), String> {
    let sdkmanager = context.sdkmanager();
    if sdkmanager.exists() {
        step(&format!(
            "Android command-line tools found: {}",
            sdkmanager.display()
        ));
        return Ok(());
    }

    let zip_path = context.home.join("Downloads").join(format!(
        "commandlinetools-{}-{CMDLINE_TOOLS_VERSION}_latest.zip",
        match context.host {
            HostOs::Windows => "win",
            HostOs::Macos => "mac",
            HostOs::Linux => "linux",
        }
    ));
    let url = command_line_tools_url(context.host);

    step("Downloading Android command-line tools");
    if let Some(parent) = zip_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
    }
    if !zip_path.exists() {
        download_file(url, &zip_path)?;
    }

    step("Extracting Android command-line tools");
    let cmdline_dir = context.sdk.join("cmdline-tools");
    let tmp = cmdline_dir.join("_extract");
    let latest = cmdline_dir.join("latest");
    remove_dir_if_exists(&tmp)?;
    remove_dir_if_exists(&latest)?;
    fs::create_dir_all(&tmp).map_err(|error| format!("create {}: {error}", tmp.display()))?;
    extract_zip(&zip_path, &tmp)?;
    fs::create_dir_all(&cmdline_dir)
        .map_err(|error| format!("create {}: {error}", cmdline_dir.display()))?;
    fs::rename(tmp.join("cmdline-tools"), &latest)
        .map_err(|error| format!("move cmdline-tools to {}: {error}", latest.display()))?;
    make_executable(&sdkmanager)?;
    remove_dir_if_exists(&tmp)?;
    Ok(())
}

fn accept_licenses(context: &AndroidContext) -> Result<(), String> {
    step("Accepting Android SDK licenses");
    let sdk_root = format!("--sdk_root={}", context.sdk.display());
    let mut command = Command::new(context.sdkmanager());
    apply_android_env(&mut command, context, &[]);
    command
        .arg(sdk_root)
        .arg("--licenses")
        .stdin(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("spawn sdkmanager --licenses: {error}"))?;
    {
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| "sdkmanager stdin was unavailable".to_string())?;
        for _ in 0..100 {
            stdin
                .write_all(b"y\n")
                .map_err(|error| format!("write license acceptance: {error}"))?;
        }
    }
    let status = child
        .wait()
        .map_err(|error| format!("wait for sdkmanager --licenses: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("sdkmanager --licenses failed with status {status}"))
    }
}

fn install_sdk_package(context: &AndroidContext, package: &str) -> Result<(), String> {
    if let Some(marker) = sdk_package_marker(context, package) {
        if marker.exists() {
            step(&format!("Android SDK package already installed: {package}"));
            return Ok(());
        }
    }

    step(&format!("Installing Android SDK package: {package}"));
    let sdk_root = format!("--sdk_root={}", context.sdk.display());
    run_program(
        context.sdkmanager().as_os_str(),
        &[sdk_root, package.to_string()],
        context,
        &[],
        &format!("install Android SDK package {package}"),
    )
}

fn sdk_package_marker(context: &AndroidContext, package: &str) -> Option<PathBuf> {
    let exe = context.host.exe_suffix();
    match package {
        "platform-tools" => Some(context.sdk.join("platform-tools").join(format!("adb{exe}"))),
        p if p == format!("platforms;{ANDROID_PLATFORM}") => Some(
            context
                .sdk
                .join("platforms")
                .join(ANDROID_PLATFORM)
                .join("android.jar"),
        ),
        p if p == format!("build-tools;{BUILD_TOOLS_VERSION}") => Some(
            context
                .sdk
                .join("build-tools")
                .join(BUILD_TOOLS_VERSION)
                .join(format!("aapt2{exe}")),
        ),
        p if p == format!("ndk;{NDK_VERSION}") => Some(
            context
                .sdk
                .join("ndk")
                .join(NDK_VERSION)
                .join("source.properties"),
        ),
        _ => None,
    }
}

fn ensure_rust_tools(context: &AndroidContext) -> Result<(), String> {
    step("Installing Rust Android target and cargo-apk");
    run_program(
        OsStr::new("rustup"),
        &[
            "target".to_string(),
            "add".to_string(),
            RUST_TARGET.to_string(),
        ],
        context,
        &[],
        "install Rust Android target",
    )?;

    if command_success(
        OsStr::new("cargo"),
        &["apk".to_string(), "--version".to_string()],
        context,
        &[],
    ) {
        println!("cargo-apk already installed");
        return Ok(());
    }

    run_program(
        OsStr::new("cargo"),
        &["install".to_string(), "cargo-apk".to_string()],
        context,
        &[],
        "install cargo-apk",
    )
}

fn ensure_signing_keystore(context: &AndroidContext) -> Result<ApkSigning, String> {
    if let (Ok(keystore), Ok(password)) = (
        env::var(SIGNING_KEYSTORE_ENV),
        env::var(SIGNING_PASSWORD_ENV),
    ) {
        if !password.is_empty() {
            step(&format!("Using {SIGNING_KEYSTORE_ENV} from environment"));
            return Ok(ApkSigning {
                keystore: PathBuf::from(keystore),
                password,
            });
        }
    }

    let keystore = context.signing_keystore();
    let password = LOCAL_SIGNING_PASSWORD.to_string();
    if keystore.exists() {
        step(&format!(
            "Android local dev keystore found: {}",
            keystore.display()
        ));
        return Ok(ApkSigning { keystore, password });
    }

    step("Generating local Android dev keystore");
    if let Some(parent) = keystore.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
    }
    let keytool = jdk_program(context.host, "keytool");
    run_program(
        keytool.as_os_str(),
        &[
            "-genkeypair".to_string(),
            "-v".to_string(),
            "-keystore".to_string(),
            path_for_env(&keystore),
            "-storepass".to_string(),
            password.clone(),
            "-keypass".to_string(),
            password.clone(),
            "-alias".to_string(),
            "rustyboxandroid".to_string(),
            "-keyalg".to_string(),
            "RSA".to_string(),
            "-keysize".to_string(),
            "2048".to_string(),
            "-validity".to_string(),
            "10000".to_string(),
            "-dname".to_string(),
            "CN=Rusty Box Android, O=Rusty Box, C=US".to_string(),
        ],
        context,
        &[],
        "generate Android dev keystore",
    )?;
    Ok(ApkSigning { keystore, password })
}

fn build_apk(context: &AndroidContext, signing: &ApkSigning) -> Result<(), String> {
    let mut build_env = cargo_apk_signing_env(&signing.keystore, &signing.password);
    build_env.push(android_rustflags_env(
        caller_env("CARGO_ENCODED_RUSTFLAGS")?.as_deref(),
        caller_env("RUSTFLAGS")?.as_deref(),
    )?);
    step("Building Rusty Box Android APK");
    run_program(
        OsStr::new("cargo"),
        &cargo_apk_build_args()
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>(),
        context,
        &build_env,
        "build Rusty Box Android APK",
    )
}

/// Packs the APK the phone installs, in place of the one cargo-apk built:
/// the manifest under [`ANDROID_SOURCES`], linked by aapt2; the dex of the
/// Java beside it, which keeps the app running while a VM runs; and the
/// native library from cargo-apk's APK, with the version cargo-apk derives
/// from the crate's. It is aligned, then signed with `signing`, the key
/// cargo-apk signs with, so it installs over an earlier build and keeps its
/// data.
fn package_apk(context: &AndroidContext, signing: &ApkSigning) -> Result<(), String> {
    step("Packing the APK: manifest, service and native library");
    let built = context.apk_path();
    let work = context.package_dir();
    remove_dir_if_exists(&work)?;
    let classes = work.join("classes");
    let dex = work.join("dex");
    for dir in [&classes, &dex] {
        fs::create_dir_all(dir).map_err(|error| format!("create {}: {error}", dir.display()))?;
    }
    let sources = context.repo.join(ANDROID_SOURCES);
    let android_jar = path_for_env(&context.android_jar());

    let badging = program_stdout(
        context.build_tool(BuildTool::Aapt2).as_os_str(),
        &[
            "dump".to_string(),
            "badging".to_string(),
            path_for_env(&built),
        ],
        context,
        "read the version of cargo-apk's APK",
    )?;
    let version = parse_badging(&badging)?;

    let linked = work.join("linked.apk");
    run_program(
        context.build_tool(BuildTool::Aapt2).as_os_str(),
        &[
            "link".to_string(),
            "-o".to_string(),
            path_for_env(&linked),
            "-I".to_string(),
            android_jar.clone(),
            "--manifest".to_string(),
            path_for_env(&sources.join("AndroidManifest.xml")),
            "--version-code".to_string(),
            version.code,
            "--version-name".to_string(),
            version.name,
        ],
        context,
        &[],
        "link the APK's manifest",
    )?;

    let java = files_with_extension(&sources.join("java"), "java")?;
    let mut javac_args = vec![
        "-source".to_string(),
        "8".to_string(),
        "-target".to_string(),
        "8".to_string(),
        // The JDK warns that release 8 is old; Android's d8 reads it.
        "-Xlint:-options".to_string(),
        "-encoding".to_string(),
        "UTF-8".to_string(),
        "-bootclasspath".to_string(),
        android_jar.clone(),
        "-d".to_string(),
        path_for_env(&classes),
    ];
    javac_args.extend(java.iter().map(|path| path_for_env(path)));
    run_program(
        jdk_program(context.host, "javac").as_os_str(),
        &javac_args,
        context,
        &[],
        "compile the APK's Java",
    )?;

    let mut d8_args = vec![
        "--release".to_string(),
        "--min-api".to_string(),
        ANDROID_MIN_SDK.to_string(),
        "--lib".to_string(),
        android_jar,
        "--output".to_string(),
        path_for_env(&dex),
    ];
    d8_args.extend(
        files_with_extension(&classes, "class")?
            .iter()
            .map(|path| path_for_env(path)),
    );
    run_program(
        context.build_tool(BuildTool::D8).as_os_str(),
        &d8_args,
        context,
        &[],
        "dex the APK's Java",
    )?;

    let unaligned = work.join("unaligned.apk");
    merge_apk(&ApkParts {
        linked: &linked,
        dex: &dex.join("classes.dex"),
        native: &built,
        out: &unaligned,
    })?;

    let aligned = work.join("aligned.apk");
    run_program(
        context.build_tool(BuildTool::Zipalign).as_os_str(),
        &[
            "-f".to_string(),
            "-p".to_string(),
            "4".to_string(),
            path_for_env(&unaligned),
            path_for_env(&aligned),
        ],
        context,
        &[],
        "align the APK",
    )?;

    // The password reaches apksigner through its environment, not its
    // command line.
    let signing_env = [(SIGNING_PASSWORD_ENV.to_string(), signing.password.clone())];
    run_program(
        context.build_tool(BuildTool::Apksigner).as_os_str(),
        &[
            "sign".to_string(),
            "--ks".to_string(),
            path_for_env(&signing.keystore),
            "--ks-pass".to_string(),
            format!("env:{SIGNING_PASSWORD_ENV}"),
            "--out".to_string(),
            path_for_env(&built),
            path_for_env(&aligned),
        ],
        context,
        &signing_env,
        "sign the APK",
    )?;
    run_program(
        context.build_tool(BuildTool::Apksigner).as_os_str(),
        &["verify".to_string(), path_for_env(&built)],
        context,
        &[],
        "verify the APK's signature",
    )
}

/// What [`merge_apk`] puts together, and where.
struct ApkParts<'a> {
    /// The APK aapt2 linked: the binary manifest and any resources.
    linked: &'a Path,
    /// The dex of the APK's Java.
    dex: &'a Path,
    /// cargo-apk's APK, which carries the native libraries.
    native: &'a Path,
    out: &'a Path,
}

/// Writes the APK's entries before alignment: everything aapt2 linked,
/// `classes.dex`, and the native libraries (`lib/…`) of cargo-apk's APK,
/// copied as they are stored. cargo-apk's manifest and signature
/// (`META-INF/…`) stay behind: the APK is signed again once aligned.
fn merge_apk(parts: &ApkParts<'_>) -> Result<(), String> {
    let open = |path: &Path| -> Result<zip::ZipArchive<File>, String> {
        let file = File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?;
        zip::ZipArchive::new(file).map_err(|error| format!("read zip {}: {error}", path.display()))
    };
    let out = File::create(parts.out)
        .map_err(|error| format!("create {}: {error}", parts.out.display()))?;
    let mut writer = zip::ZipWriter::new(out);
    let copy_failed = |path: &Path, error: zip::result::ZipError| {
        format!("copy an entry of {} into the APK: {error}", path.display())
    };

    let mut linked = open(parts.linked)?;
    for index in 0..linked.len() {
        let entry = linked
            .by_index_raw(index)
            .map_err(|error| copy_failed(parts.linked, error))?;
        writer
            .raw_copy_file(entry)
            .map_err(|error| copy_failed(parts.linked, error))?;
    }

    let dex =
        fs::read(parts.dex).map_err(|error| format!("read {}: {error}", parts.dex.display()))?;
    writer
        .start_file(
            "classes.dex",
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Deflated),
        )
        .map_err(|error| format!("add classes.dex to the APK: {error}"))?;
    writer
        .write_all(&dex)
        .map_err(|error| format!("write classes.dex into the APK: {error}"))?;

    let mut native = open(parts.native)?;
    for index in 0..native.len() {
        let entry = native
            .by_index_raw(index)
            .map_err(|error| copy_failed(parts.native, error))?;
        if entry.name().starts_with("lib/") {
            writer
                .raw_copy_file(entry)
                .map_err(|error| copy_failed(parts.native, error))?;
        }
    }

    let finished = writer
        .finish()
        .map_err(|error| format!("finish {}: {error}", parts.out.display()))?;
    finished
        .sync_all()
        .map_err(|error| format!("flush {}: {error}", parts.out.display()))
}

/// The version on the `package:` line of `aapt2 dump badging` output.
pub fn parse_badging(badging: &str) -> Result<ApkVersion, String> {
    let line = badging
        .lines()
        .find(|line| line.starts_with("package:"))
        .ok_or_else(|| "aapt2 printed no package line for the APK".to_string())?;
    let attribute = |name: &str| -> Result<String, String> {
        let start = format!("{name}='");
        let from = line
            .find(&start)
            .map(|at| at + start.len())
            .ok_or_else(|| format!("the APK's package line names no {name}: {line}"))?;
        line[from..]
            .find('\'')
            .map(|end| line[from..from + end].to_string())
            .ok_or_else(|| format!("the APK's {name} is not closed: {line}"))
    };
    Ok(ApkVersion {
        code: attribute("versionCode")?,
        name: attribute("versionName")?,
    })
}

/// Every file under `dir` whose extension is `extension`, in a fixed order.
fn files_with_extension(dir: &Path, extension: &str) -> Result<Vec<PathBuf>, String> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        let entries =
            fs::read_dir(&next).map_err(|error| format!("list {}: {error}", next.display()))?;
        for entry in entries {
            let path = entry
                .map_err(|error| format!("list {}: {error}", next.display()))?
                .path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension() == Some(OsStr::new(extension)) {
                found.push(path);
            }
        }
    }
    found.sort();
    if found.is_empty() {
        return Err(format!("no .{extension} file under {}", dir.display()));
    }
    Ok(found)
}

fn install_and_launch(context: &AndroidContext) -> Result<(), String> {
    let mut device = connected_adb_device(context)?;

    step("Installing Rusty Box Android APK");
    if let Err(error) = device.install(&context.apk_path(), None) {
        println!("Install failed; uninstalling existing package and retrying: {error}");
        device
            .uninstall(ANDROID_PACKAGE, None)
            .map_err(|uninstall_error| {
                format!(
                    "install failed ({error}); uninstall {ANDROID_PACKAGE} also failed: {uninstall_error}"
                )
            })?;
        device
            .install(&context.apk_path(), None)
            .map_err(|retry_error| {
                format!("install Rusty Box Android APK after uninstall: {retry_error}")
            })?;
    }

    step("Launching Rusty Box Android");
    run_device_shell(
        &mut device,
        &format!("am force-stop {ANDROID_PACKAGE}"),
        "force-stop Rusty Box Android",
    )?;
    run_device_shell(
        &mut device,
        &format!("am start -n {ANDROID_COMPONENT}"),
        "start Rusty Box Android",
    )
}

fn capture_screenshot(context: &AndroidContext, destination: &Path) -> Result<(), String> {
    let mut device = connected_adb_device(context)?;

    step("Capturing Android screenshot");
    let remote = "/sdcard/rustybox_android_xtask.png";
    run_device_shell(
        &mut device,
        &format!("screencap -p {remote}"),
        "capture Android screenshot",
    )?;
    let mut output = File::create(destination)
        .map_err(|error| format!("create screenshot {}: {error}", destination.display()))?;
    device.pull(&remote, &mut output).map_err(|error| {
        format!(
            "pull Android screenshot to {}: {error}",
            destination.display()
        )
    })
}

fn connected_adb_device(context: &AndroidContext) -> Result<ADBServerDevice, String> {
    step("Checking connected Android devices");
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5037);
    let mut server = ADBServer::new_from_path(address, context.adb_path());
    let devices = server
        .devices()
        .map_err(|error| format!("list Android devices through adb_client: {error}"))?;
    if devices.is_empty() {
        return Err(
            "no Android devices attached; enable USB debugging and accept the RSA prompt"
                .to_string(),
        );
    }
    println!("List of devices attached");
    for device in &devices {
        println!("{device}");
    }
    server
        .get_device()
        .map_err(|error| format!("select Android device through adb_client: {error}"))
}

fn run_device_shell(
    device: &mut ADBServerDevice,
    command: &str,
    label: &str,
) -> Result<(), String> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let exit = device
        .shell_command(&command, Some(&mut stdout), Some(&mut stderr))
        .map_err(|error| format!("{label}: {error}"))?;
    if !stdout.is_empty() {
        print!("{}", String::from_utf8_lossy(&stdout));
    }
    if !stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&stderr));
    }
    match exit {
        Some(0) | None => Ok(()),
        Some(code) => Err(format!("{label}: Android shell exited with status {code}")),
    }
}

fn run_program(
    program: &OsStr,
    args: &[String],
    context: &AndroidContext,
    extra_env: &[(String, String)],
    label: &str,
) -> Result<(), String> {
    let mut command = Command::new(program);
    command.args(args).current_dir(&context.repo);
    apply_android_env(&mut command, context, extra_env);
    let status = command
        .status()
        .map_err(|error| format!("{label}: failed to spawn {:?}: {error}", program))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{label}: command exited with status {status}"))
    }
}

/// What `program` prints, when it succeeds.
fn program_stdout(
    program: &OsStr,
    args: &[String],
    context: &AndroidContext,
    label: &str,
) -> Result<String, String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(&context.repo)
        .stderr(Stdio::inherit());
    apply_android_env(&mut command, context, &[]);
    let output = command
        .output()
        .map_err(|error| format!("{label}: failed to spawn {:?}: {error}", program))?;
    if !output.status.success() {
        return Err(format!(
            "{label}: command exited with status {}",
            output.status
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|error| format!("{label}: the output is not UTF-8: {error}"))
}

fn command_success(
    program: &OsStr,
    args: &[String],
    context: &AndroidContext,
    extra_env: &[(String, String)],
) -> bool {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(&context.repo)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    apply_android_env(&mut command, context, extra_env);
    command
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn apply_android_env(
    command: &mut Command,
    context: &AndroidContext,
    extra_env: &[(String, String)],
) {
    command
        .env("ANDROID_HOME", &context.sdk)
        .env("ANDROID_NDK_ROOT", &context.ndk)
        .env("PATH", &context.path);
    for (key, value) in extra_env {
        command.env(key, value);
    }
}

fn android_path(sdk: &Path) -> Result<std::ffi::OsString, String> {
    let mut entries = vec![
        sdk.join("platform-tools"),
        sdk.join("cmdline-tools").join("latest").join("bin"),
        sdk.join("build-tools").join(BUILD_TOOLS_VERSION),
    ];
    if let Some(existing) = env::var_os("PATH") {
        entries.extend(env::split_paths(&existing));
    }
    env::join_paths(entries).map_err(|error| format!("build Android PATH: {error}"))
}

fn home_dir() -> Result<PathBuf, String> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| "HOME or USERPROFILE must be set".to_string())
}

fn path_for_env(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn step(message: &str) {
    println!("\n==> {message}");
}

fn download_file(url: &str, destination: &Path) -> Result<(), String> {
    let response = ureq::get(url)
        .call()
        .map_err(|error| format!("download {url}: {error}"))?;
    let mut reader = response.into_reader();
    let mut file = File::create(destination)
        .map_err(|error| format!("create {}: {error}", destination.display()))?;
    io::copy(&mut reader, &mut file)
        .map_err(|error| format!("write {}: {error}", destination.display()))?;
    Ok(())
}

fn extract_zip(zip_path: &Path, destination: &Path) -> Result<(), String> {
    let file =
        File::open(zip_path).map_err(|error| format!("open {}: {error}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|error| format!("read zip {}: {error}", zip_path.display()))?;
    archive.extract(destination).map_err(|error| {
        format!(
            "extract {} to {}: {error}",
            zip_path.display(),
            destination.display()
        )
    })
}

fn remove_dir_if_exists(path: &Path) -> Result<(), String> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("remove {}: {error}", path.display())),
    }
}

fn make_executable(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata =
            fs::metadata(path).map_err(|error| format!("metadata {}: {error}", path.display()))?;
        let mut permissions = metadata.permissions();
        permissions.set_mode(permissions.mode() | 0o755);
        fs::set_permissions(path, permissions)
            .map_err(|error| format!("chmod {}: {error}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// The JDK's `tool` (keytool, javac): the one in `JAVA_HOME` when it has
/// one, else whichever the PATH finds.
fn jdk_program(host: HostOs, tool: &str) -> PathBuf {
    if let Some(java_home) = env::var_os("JAVA_HOME") {
        let candidate = PathBuf::from(java_home)
            .join("bin")
            .join(format!("{tool}{}", host.exe_suffix()));
        if candidate.exists() {
            return candidate;
        }
    }
    PathBuf::from(format!("{tool}{}", host.exe_suffix()))
}

fn usage() -> String {
    format!(
        "Usage:\n  cargo xtask android build [--sdk PATH] [--skip-sdk]\n  cargo xtask android run [--sdk PATH] [--skip-sdk] [--screenshot PATH]\n  cargo xtask android screenshot [PATH] [--sdk PATH] [--skip-sdk]\n  cargo xtask ci [--full] [--skip-boot]\n  cargo xtask perf-baseline\n  cargo xtask hot-loop-baseline\n  cargo xtask domain-type-inventory\n  cargo xtask check-shell-command   (a Claude Code hook; reads its event on stdin)\n  cargo xtask nested-kvm [--cpu cortex-a57|armv9.2] [--ips N] [--host-only] [--rebuild]\n                         [--no-build] [--dir PATH] [--host-ram-mib N] [--nested-ram-mib N]\n                         (see nested-kvm --help)"
    )
}

fn android_usage() -> String {
    usage()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn command_line_tools_urls_are_platform_specific() {
        assert_eq!(
            command_line_tools_url(HostOs::Windows),
            "https://dl.google.com/android/repository/commandlinetools-win-14742923_latest.zip"
        );
        assert_eq!(
            command_line_tools_url(HostOs::Macos),
            "https://dl.google.com/android/repository/commandlinetools-mac-14742923_latest.zip"
        );
        assert_eq!(
            command_line_tools_url(HostOs::Linux),
            "https://dl.google.com/android/repository/commandlinetools-linux-14742923_latest.zip"
        );
    }

    #[test]
    fn sdkmanager_path_uses_host_script_name() {
        let sdk = PathBuf::from("/tmp/android-sdk");
        assert_eq!(
            sdkmanager_path(&sdk, HostOs::Windows),
            sdk.join("cmdline-tools")
                .join("latest")
                .join("bin")
                .join("sdkmanager.bat")
        );
        assert_eq!(
            sdkmanager_path(&sdk, HostOs::Linux),
            sdk.join("cmdline-tools")
                .join("latest")
                .join("bin")
                .join("sdkmanager")
        );
    }

    #[test]
    fn parse_android_run_screenshot_command() {
        let command = parse_args(["android", "run", "--screenshot", "screen.png"])
            .expect("parse android run");
        assert_eq!(
            command,
            XtaskCommand::Android(AndroidCommand {
                action: AndroidAction::Run,
                sdk: None,
                screenshot: Some(PathBuf::from("screen.png")),
                skip_sdk: false,
            })
        );
    }

    #[test]
    fn android_build_uses_commit_safe_signing_env_names() {
        let env = cargo_apk_signing_env(&PathBuf::from("keystore.jks"), "test-value");
        assert_eq!(
            env,
            vec![
                (
                    "CARGO_APK_ANDROID_KEYSTORE".to_string(),
                    "keystore.jks".to_string(),
                ),
                (
                    "CARGO_APK_ANDROID_KEYSTORE_PASSWORD".to_string(),
                    "test-value".to_string(),
                ),
            ]
        );
    }

    #[test]
    fn signing_env_names_are_the_ones_cargo_apk_reads_for_the_profile() {
        // cargo-apk apk.rs names them after the profile the same way.
        let keystore = format!(
            "CARGO_APK_{}_KEYSTORE",
            ANDROID_PROFILE.to_uppercase().replace('-', "_")
        );
        assert_eq!(SIGNING_KEYSTORE_ENV, keystore);
        assert_eq!(SIGNING_PASSWORD_ENV, format!("{keystore}_PASSWORD"));
    }

    #[test]
    fn android_rustflags_are_the_phone_cpu_alone_when_the_caller_sets_none() {
        assert_eq!(
            android_rustflags_env(None, None),
            Ok((
                "RUSTFLAGS".to_string(),
                "-Ctarget-cpu=cortex-x3 -Ctarget-feature=-sve".to_string(),
            ))
        );
    }

    #[test]
    fn android_rustflags_put_the_callers_plain_flags_last() {
        assert_eq!(
            android_rustflags_env(None, Some("  -Ctarget-cpu=generic   -Cdebuginfo=1 ")),
            Ok((
                "RUSTFLAGS".to_string(),
                "-Ctarget-cpu=cortex-x3 -Ctarget-feature=-sve -Ctarget-cpu=generic -Cdebuginfo=1"
                    .to_string(),
            ))
        );
    }

    #[test]
    fn android_rustflags_keep_the_callers_encoded_variable() {
        assert_eq!(
            android_rustflags_env(Some("-Ctarget-cpu=generic\x1f-Cdebuginfo=1"), None),
            Ok((
                "CARGO_ENCODED_RUSTFLAGS".to_string(),
                "-Ctarget-cpu=cortex-x3\x1f-Ctarget-feature=-sve\x1f-Ctarget-cpu=generic\x1f-Cdebuginfo=1"
                    .to_string(),
            ))
        );
        assert_eq!(
            android_rustflags_env(Some(""), None),
            Ok((
                "CARGO_ENCODED_RUSTFLAGS".to_string(),
                "-Ctarget-cpu=cortex-x3\x1f-Ctarget-feature=-sve".to_string(),
            ))
        );
    }

    #[test]
    fn android_rustflags_reject_both_caller_variables() {
        assert!(android_rustflags_env(Some("-Cdebuginfo=1"), Some("-Cdebuginfo=1")).is_err());
    }

    #[test]
    fn apk_build_args_use_the_android_profile_with_no_feature() {
        assert_eq!(
            cargo_apk_build_args(),
            vec![
                "apk",
                "build",
                "-p",
                "rusty_box_gui",
                "--example",
                "rusty_box_gui_android",
                "--profile",
                "android",
            ]
        );
        assert_eq!(
            adb_start_args(),
            vec![
                "shell",
                "am",
                "start",
                "-n",
                "com.rustybox.android/android.app.NativeActivity",
            ]
        );
    }

    #[test]
    fn the_version_is_read_from_cargo_apks_badging() {
        let badging = "package: name='com.rustybox.android' versionCode='16777219' \
                       versionName='0.0.3' platformBuildVersionName='14'\nsdkVersion:'23'\n";
        assert_eq!(
            parse_badging(badging),
            Ok(ApkVersion {
                code: "16777219".to_string(),
                name: "0.0.3".to_string(),
            })
        );
        assert!(parse_badging("sdkVersion:'23'\n").is_err());
        assert!(parse_badging("package: name='com.rustybox.android'\n").is_err());
    }

    #[test]
    fn d8_and_apksigner_are_batch_files_on_windows() {
        assert_eq!(BuildTool::D8.file_name(HostOs::Windows), "d8.bat");
        assert_eq!(
            BuildTool::Apksigner.file_name(HostOs::Windows),
            "apksigner.bat"
        );
        assert_eq!(BuildTool::Aapt2.file_name(HostOs::Windows), "aapt2.exe");
        assert_eq!(BuildTool::D8.file_name(HostOs::Linux), "d8");
    }

    /// A zip at `path` holding `entries`, each a name and its bytes.
    fn write_zip(path: &Path, entries: &[ZipEntry]) {
        let mut writer = zip::ZipWriter::new(File::create(path).expect("create zip"));
        for entry in entries {
            writer
                .start_file(entry.name, zip::write::FileOptions::default())
                .expect("start entry");
            writer.write_all(entry.bytes).expect("write entry");
        }
        writer.finish().expect("finish zip");
    }

    struct ZipEntry {
        name: &'static str,
        bytes: &'static [u8],
    }

    /// The APK keeps aapt2's manifest, gains the dex, takes cargo-apk's
    /// library as it is, and leaves cargo-apk's manifest and signature behind.
    #[test]
    fn the_packed_apk_holds_the_linked_manifest_the_dex_and_the_library() {
        let dir = env::temp_dir().join(format!("rusty_box_xtask_merge_{}", std::process::id()));
        remove_dir_if_exists(&dir).expect("clean scratch dir");
        fs::create_dir_all(&dir).expect("scratch dir");
        let linked = dir.join("linked.apk");
        let native = dir.join("native.apk");
        let dex = dir.join("classes.dex");
        let out = dir.join("unaligned.apk");
        write_zip(
            &linked,
            &[ZipEntry {
                name: "AndroidManifest.xml",
                bytes: b"linked manifest",
            }],
        );
        write_zip(
            &native,
            &[
                ZipEntry {
                    name: "AndroidManifest.xml",
                    bytes: b"cargo-apk manifest",
                },
                ZipEntry {
                    name: "lib/arm64-v8a/librusty_box_gui_android.so",
                    bytes: b"\x7fELF library",
                },
                ZipEntry {
                    name: "META-INF/RUSTYBOX.SF",
                    bytes: b"cargo-apk signature",
                },
            ],
        );
        fs::write(&dex, b"dex\n035").expect("dex");

        merge_apk(&ApkParts {
            linked: &linked,
            dex: &dex,
            native: &native,
            out: &out,
        })
        .expect("merge");

        let mut packed =
            zip::ZipArchive::new(File::open(&out).expect("open packed")).expect("read packed");
        let names: Vec<String> = packed.file_names().map(str::to_string).collect();
        let mut read = |name: &str| {
            let mut bytes = Vec::new();
            io::Read::read_to_end(&mut packed.by_name(name).expect(name), &mut bytes)
                .expect("read entry");
            bytes
        };
        assert_eq!(read("AndroidManifest.xml"), b"linked manifest");
        assert_eq!(read("classes.dex"), b"dex\n035");
        assert_eq!(
            read("lib/arm64-v8a/librusty_box_gui_android.so"),
            b"\x7fELF library"
        );
        assert!(
            !names.iter().any(|name| name.starts_with("META-INF/")),
            "{names:?}"
        );
        assert_eq!(names.len(), 3, "{names:?}");
        remove_dir_if_exists(&dir).expect("remove scratch dir");
    }
}
