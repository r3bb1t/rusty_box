use std::io;
use std::path::PathBuf;

use crate::args::BootDevice;

/// Every place an engine is chosen, named by each message that refuses one.
/// A shell user cannot pass a flag, so a refusal naming the flag alone would
/// send them nowhere.
const ENGINE_CHOSEN_BY: &str = "chosen by `--engine`, a VM file's `emulator.engine`, or the \
                                shell's Hardware › Processors › Engine";

/// Where the desktop keeps its VM library, and the environment it is found
/// from (`library::default_library_dir`): a variable counts only when it is
/// an absolute path.
#[cfg(windows)]
const LIBRARY_FOLDER_FROM: &str = "it is kept in `%APPDATA%\\rusty_box\\vms`, and the `APPDATA` \
                                   environment variable is unset or not an absolute path";
#[cfg(target_os = "macos")]
const LIBRARY_FOLDER_FROM: &str = "it is kept in `~/Library/Application Support/rusty_box/vms`, \
                                   and the `HOME` environment variable is unset or not an \
                                   absolute path";
#[cfg(all(not(windows), not(target_os = "macos")))]
const LIBRARY_FOLDER_FROM: &str = "it is kept in `$XDG_DATA_HOME/rusty_box/vms`, or in \
                                   `$HOME/.local/share/rusty_box/vms` when `XDG_DATA_HOME` is \
                                   unset or not an absolute path, and `HOME` is unset or not an \
                                   absolute path too";

/// `flags`, each in backticks, joined with ", ".
fn quoted_flags(flags: &[&str]) -> String {
    flags
        .iter()
        .map(|flag| format!("`{flag}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A `[virt.display]` dimension as a refusal shows it: the number, or "unset".
fn display_dimension(value: Option<u32>) -> String {
    value.map_or_else(|| "unset".to_owned(), |value| value.to_string())
}

/// How a machine uses an input file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Disk,
    Cdrom,
    Bios,
    VgaBios,
    Variables,
    Firmware,
    Kernel,
    Initrd,
    DeviceTree,
    TraceLog,
}

impl core::fmt::Display for MediaKind {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        out.write_str(match self {
            Self::Disk => "disk",
            Self::Cdrom => "CD-ROM",
            Self::Bios => "BIOS",
            Self::VgaBios => "VGA BIOS",
            Self::Variables => "UEFI variable store",
            Self::Firmware => "firmware",
            Self::Kernel => "kernel",
            Self::Initrd => "initrd",
            Self::DeviceTree => "device tree",
            Self::TraceLog => "guest-trace log",
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("failed to read config {}: {source}", path.display())]
    ConfigRead { path: PathBuf, source: io::Error },

    #[error("failed to parse TOML config {}: {source}", path.display())]
    ConfigParse {
        path: PathBuf,
        source: toml::de::Error,
    },

    #[error(
        "BIOS path is required; pass --bios PATH, set rom.bios in the VM file, or set the BIOS \
         path under Hardware › Display"
    )]
    MissingBios,

    /// A run flag — `--engine`, `--cpu-capabilities` or `--log-level` — on a
    /// command line that names no machine. Each is one VM's own setting, so
    /// the command line is refused with the flags it set rather than opened
    /// on the library with them dropped.
    #[error(
        "{} without a machine: this command line sets how a machine runs but names none. Pass \
         --config FILE or --bios/--cdrom/--disk…, or set it per VM (in the shell: Hardware › \
         Processors › Engine, Hardware › Display › Log level; in the VM file: `emulator.engine`, \
         `emulator.cpu_capabilities`, `logging.level`)",
        quoted_flags(flags)
    )]
    RunFlagsNeedAMachine { flags: Vec<&'static str> },

    /// A setting, in the VM file or on the command line, that the VM's
    /// machine does not have: a PC table on an Arm `virt` VM, or `[virt]` on
    /// a PC. It is refused rather than dropped without a word.
    #[error(
        "{setting} is not a setting of {machine}; set `[vm] machine` to the machine it belongs to, or remove it"
    )]
    NotForMachine {
        setting: &'static str,
        machine: crate::config::MachineKind,
    },

    #[error(
        "virt.memory_mib = {memory_mib} is outside what the Arm virt board maps: {min}-{max} MiB",
        min = rusty_box_aarch64::RamSize::MIN.get().div_ceil(1 << 20),
        max = rusty_box_aarch64::RamSize::MAX.get() >> 20
    )]
    InvalidVirtMemory { memory_mib: u32 },

    /// `virt.counter_hz` with a processor whose architecture fixes its
    /// counter's rate.
    #[error("virt.counter_hz: {0}")]
    FixedCounterRate(rusty_box_aarch64::FixedCounterRate),

    #[error(
        "virt.counter_hz = {hz} is outside the rates a counter runs at: {min} to {max} Hz",
        min = rusty_box_aarch64::CounterRate::MIN_HZ,
        max = rusty_box_aarch64::CounterRate::MAX_HZ
    )]
    InvalidCounterRate { hz: u64 },

    /// `[virt.interrupts]` a GIC of `virt.gic_spis` cannot hold.
    #[error("virt.interrupts: {0}")]
    InterruptMap(rusty_box_aarch64::InterruptMapError),

    #[error("virt.firmware and virt.kernel cannot both be set: the board boots one or the other")]
    ConflictingVirtBoot,

    #[error(
        "virt.builtin_firmware and {setting} cannot both be set: the board boots one firmware or kernel"
    )]
    ConflictingBuiltinFirmware { setting: &'static str },

    #[error("virt.display.refresh_hz = {hz} is outside 1-{max}", max = crate::config::RefreshHz::MAX)]
    InvalidRefreshRate { hz: u32 },

    #[error("{setting} needs virt.kernel: firmware loads its own kernel")]
    VirtSettingNeedsKernel { setting: &'static str },

    #[error("{setting} needs virt.firmware: only firmware keeps a variable store")]
    VirtSettingNeedsFirmware { setting: &'static str },

    #[error("{setting} has nothing to go with: set virt.firmware or virt.kernel")]
    VirtSettingWithoutBoot { setting: &'static str },

    #[error("{setting} has no disk to go with: set virt.disk")]
    VirtSettingWithoutDisk { setting: &'static str },

    #[error(
        "virt.display needs both a width and a height, neither zero; got {} x {}",
        display_dimension(*width),
        display_dimension(*height)
    )]
    InvalidVirtDisplay {
        width: Option<u32>,
        height: Option<u32>,
    },

    #[error(
        "an Arm virt VM needs something to boot: set virt.firmware or virt.kernel in the VM file, \
         or the firmware or kernel under Hardware › Boot"
    )]
    MissingVirtBoot,

    #[error("{} is not a kernel the Arm virt board can boot: {source}", path.display())]
    VirtKernel {
        path: PathBuf,
        source: rusty_box_aarch64::boot::ImageError,
    },

    #[error("the Arm virt machine could not be built: {source}")]
    VirtBuild {
        source: rusty_box_aarch64::BuildError,
    },

    /// A stop the shell's Arm runs never ask for: an exit address, a
    /// debugging stop, a stop flag on the machine itself, or a guest reset
    /// left to the host.
    #[error("the Arm virt machine stopped where no run asked it to: {stop:?}")]
    VirtStopped { stop: rusty_box_aarch64::StopReason },

    #[error("failed to write the UEFI variable store back to {}: {source}", path.display())]
    VariableStoreWrite { path: PathBuf, source: io::Error },

    #[cfg(not(target_arch = "wasm32"))]
    #[error(transparent)]
    GuestDiskGeometry(#[from] rusty_box::emulator::DiskGeometryFault),

    #[error("a disk format or saved snapshot requires a disk path")]
    DiskSourceWithoutPath,

    #[error("an internal snapshot requires a QCOW2 disk")]
    SnapshotRequiresQcow,

    #[error("cannot select an existing snapshot when creating a disk")]
    SnapshotWithCreate,

    #[error("invalid snapshot selector: {0}")]
    SnapshotSelector(#[source] rusty_box_bximage::qcow2::SnapshotFault),
    #[error("the saved disk generation has an invalid timestamp")]
    SnapshotGenerationTimestamp(#[source] rusty_box_bximage::qcow2::TimestampPartFault),
    #[error("set disk.format to raw to create a raw startup disk at {path:?}")]
    RawStartupFilename { path: PathBuf },

    #[error("failed to open disk image {}: {source}", path.display())]
    DiskImage {
        path: PathBuf,
        source: rusty_box_bximage::files::FileImageError,
    },

    #[error("failed to make what the guest wrote to the disk {} durable: {source}", path.display())]
    DiskFlush { path: PathBuf, source: io::Error },

    #[error("{field} must be greater than zero")]
    ZeroValue { field: &'static str },

    #[error("{field} is too large for this platform")]
    ValueOverflow { field: &'static str },

    #[error("invalid CPU topology: {message}")]
    InvalidCpuTopology { message: String },

    #[error("smp_quantum must be 1-32 (Bochs cpu: quantum=N), got {value}")]
    InvalidSmpQuantum { value: u32 },

    #[error("cpuid_freq must be hardware|none|ips (Bochs cpu: cpuid_freq=), got {value}")]
    InvalidCpuidFreq { value: String },

    #[error(
        "port_e9_hack must be off|on|all-rings (Bochs port_e9_hack: enabled=, all_rings=), got {value}"
    )]
    InvalidPortE9Hack { value: String },

    #[error("boot order cannot be empty; set boot.order or pass --boot disk|cdrom")]
    EmptyBootOrder,

    #[error("boot order supports at most 3 devices")]
    TooManyBootDevices,

    #[error("boot order contains duplicate device {device}")]
    DuplicateBootDevice { device: BootDevice },

    #[error("boot device {device} requires {field}")]
    MissingBootMedia {
        device: BootDevice,
        field: &'static str,
    },

    #[error("failed to read {kind} file {}: {source}", path.display())]
    FileRead {
        kind: MediaKind,
        path: PathBuf,
        source: io::Error,
    },

    #[error("{kind} file is empty: {}", path.display())]
    EmptyFile { kind: MediaKind, path: PathBuf },

    #[error("the platform gave the app no storage directory for its ROMs and settings")]
    NoAppStorage,

    /// The desktop shell found no folder for its VM library: the environment
    /// the folder is found from names none (`library::default_library_dir`).
    #[error("found no folder for the VM library: {}", LIBRARY_FOLDER_FROM)]
    NoLibraryFolder,

    #[error("failed to place the carried {kind} at {}: {source}", path.display())]
    StageFile {
        kind: MediaKind,
        path: PathBuf,
        source: io::Error,
    },

    #[error(transparent)]
    Library(#[from] LibraryError),

    #[error("VGA BIOS size must be a non-zero multiple of 512 bytes: {} has {len} bytes", path.display())]
    InvalidVgaBiosSize { path: PathBuf, len: usize },

    #[error("invalid disk image size for CHS auto-detection: {} has {len} bytes", path.display())]
    InvalidDiskSize { path: PathBuf, len: u64 },

    #[error("disk image too large for BIOS CHS auto-detection: {} needs {cylinders} cylinders", path.display())]
    DiskTooLargeForChs { path: PathBuf, cylinders: u64 },

    #[error("disk.create path is required when disk creation is requested")]
    MissingDiskCreatePath,

    #[error("conflicting disk options: {first} cannot be used with {second}")]
    ConflictingDiskOptions {
        first: &'static str,
        second: &'static str,
    },

    /// A journal named for a disk whose writes go to the image: the file or
    /// flag that names one expects the image to stay unchanged.
    #[error(
        "disk.journal names a journal, which only a volatile disk has; set disk.mode = \"volatile\" (or --disk-mode volatile)"
    )]
    JournalWithoutVolatileDisk,

    /// A relative journal path that cannot be made absolute: the folder the
    /// run starts in cannot be read.
    #[error("journal path {}: {source}", path.display())]
    JournalPath { path: PathBuf, source: io::Error },

    #[error("existing disk image {} is not a usable flat image ({len} bytes, not a non-zero multiple of 512); set disk.create.overwrite = true to replace it, or delete it", path.display())]
    InvalidExistingDiskImage { path: PathBuf, len: u64 },

    #[error("invalid disk.create.size: {source}")]
    DiskCreateSize {
        source: rusty_box_bximage::BxImageError,
    },

    #[error("failed to create disk image: {source}")]
    DiskCreate {
        source: rusty_box_bximage::BxImageError,
    },

    #[error("path must be valid UTF-8 for current emulator media API: {path:?}")]
    NonUtf8Path { path: PathBuf },

    #[cfg(not(target_arch = "wasm32"))]
    #[error("the ATA slot {slot:?} for {} already holds the hard disk", path.display())]
    AtaSlotOccupied {
        slot: rusty_box::emulator::AtaSlot,
        path: PathBuf,
    },

    #[error("failed to attach {kind} {}: {source}", path.display())]
    MediaAttach {
        kind: MediaKind,
        path: PathBuf,
        source: io::Error,
    },

    #[cfg(not(target_arch = "wasm32"))]
    #[error(transparent)]
    VolatileDisk(#[from] rusty_box::emulator::VolatileDiskFault),

    #[error("failed to start emulator thread: {source}")]
    ThreadStart { source: io::Error },

    #[error("emulator thread panicked")]
    EmulatorThreadPanic,

    #[cfg(feature = "gui-egui")]
    #[error("egui window failed: {message}")]
    Gui { message: String },

    #[error(
        "this host has no Windows Hypervisor Platform, so the `whp` engine ({}) cannot run. \
         Enable it with: dism /Online /Enable-Feature /FeatureName:HypervisorPlatform",
        ENGINE_CHOSEN_BY
    )]
    NoHypervisor,

    /// The `whp` engine asked of a build that carries no hypervisor path. The
    /// path exists only on Windows, with `hv-whp` and without `guest-trace`;
    /// the gate is the one `runner.rs` compiles the engine under.
    #[cfg(not(all(not(feature = "guest-trace"), feature = "hv-whp", windows)))]
    #[error(
        "this build has no hypervisor engine, so the `whp` engine ({}) cannot run. The engine is \
         built only for Windows, with the `hv-whp` feature and without `guest-trace`. Choose \
         `interpreter` there, or run a build that carries the engine",
        ENGINE_CHOSEN_BY
    )]
    NoHypervisorEngine,

    #[error(
        "max_instructions = {max_instructions} cannot be honoured by the `whp` engine ({}): a \
         processor on the hypervisor retires instructions the host does not count, so the limit \
         would end the run at a guess. Remove the limit or choose `interpreter` there",
        ENGINE_CHOSEN_BY
    )]
    InstructionBudgetOnHypervisor { max_instructions: u64 },

    #[cfg(all(not(feature = "guest-trace"), feature = "hv-whp", windows))]
    #[error("the machine on the hypervisor could not carry on: {source}")]
    Hypervisor {
        #[source]
        source: rusty_box_whp_engine::FastMachineFault,
    },

    #[error(transparent)]
    Clock(#[from] rusty_box::RtcEpochError),

    #[error(transparent)]
    Emulator(#[from] rusty_box::Error),
}

/// What the VM library (`crate::library`) fails at. Defined here, with no
/// `#[cfg]`, so that `RunError::Library` exists in every build: a public
/// error has the same variants in every configuration (safety doctrine R0,
/// shape stability across features), even though the module producing this
/// one is native-only.
#[derive(Debug, thiserror::Error)]
pub enum LibraryError {
    #[error("failed to create the VM library folder {}: {source}", path.display())]
    CreateDir { path: PathBuf, source: io::Error },

    #[error("failed to read the VM library {}: {source}", path.display())]
    Read { path: PathBuf, source: io::Error },

    #[error("failed to write {}: {source}", path.display())]
    Write { path: PathBuf, source: io::Error },

    #[error("failed to delete {}: {source}", path.display())]
    Delete { path: PathBuf, source: io::Error },

    #[error("failed to rename {} to {}: {source}", from.display(), to.display())]
    Rename {
        from: PathBuf,
        to: PathBuf,
        source: io::Error,
    },

    #[error("another VM already uses the file name {stem}.toml")]
    StemTaken { stem: String },

    #[error("{} is not a file of the VM library in {}", path.display(), dir.display())]
    OutsideLibrary { path: PathBuf, dir: PathBuf },

    #[error(
        "{text:?} is not a VM file stem: one file name, no folder, not starting with a dot, no whitespace at either end"
    )]
    InvalidStem { text: String },

    #[error("failed to make {} absolute: {source}", path.display())]
    AbsolutePath { path: PathBuf, source: io::Error },

    #[error("failed to serialize VM {name}: {source}")]
    Serialize {
        name: String,
        source: toml::ser::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The places an engine is chosen, every one of which a refusal names:
    /// a shell user cannot pass a flag, so a message naming the flag alone
    /// would send them nowhere.
    const ENGINE_SOURCES: [&str; 3] = [
        "--engine",
        "emulator.engine",
        "Hardware › Processors › Engine",
    ];

    #[test]
    fn every_engine_refusal_names_each_place_an_engine_is_chosen() {
        #[cfg(not(all(not(feature = "guest-trace"), feature = "hv-whp", windows)))]
        let refusals = [
            RunError::NoHypervisor,
            RunError::InstructionBudgetOnHypervisor {
                max_instructions: 1_000,
            },
            RunError::NoHypervisorEngine,
        ];
        #[cfg(all(not(feature = "guest-trace"), feature = "hv-whp", windows))]
        let refusals = [
            RunError::NoHypervisor,
            RunError::InstructionBudgetOnHypervisor {
                max_instructions: 1_000,
            },
        ];

        for refusal in refusals {
            let text = refusal.to_string();
            for source in ENGINE_SOURCES {
                assert!(text.contains(source), "{text:?} does not name {source}");
            }
            assert!(
                !text.contains("--engine whp"),
                "{text:?} names only the flag"
            );
        }
    }

    #[test]
    fn a_run_flag_refusal_names_every_flag_and_where_a_machine_comes_from() {
        let text = RunError::RunFlagsNeedAMachine {
            flags: vec!["--engine", "--cpu-capabilities", "--log-level"],
        }
        .to_string();

        for flag in ["`--engine`", "`--cpu-capabilities`", "`--log-level`"] {
            assert!(text.contains(flag), "{text:?} does not name {flag}");
        }
        assert!(
            text.contains("--config FILE"),
            "{text:?} does not say how to name a machine"
        );
        assert!(text.contains("Hardware › Processors › Engine"));
        assert!(text.contains("Hardware › Display › Log level"));
        // The shell has no processor-capabilities control; the VM file does.
        assert!(text.contains("emulator.cpu_capabilities"), "{text:?}");
    }

    #[test]
    fn a_missing_bios_is_reported_by_its_first_words_and_points_at_the_shell_setting() {
        let text = RunError::MissingBios.to_string();

        assert!(text.starts_with("BIOS path is required"), "{text:?}");
        assert!(text.contains("Hardware › Display"), "{text:?}");
    }

    /// The desktop's refusal names the environment its library folder is
    /// found from, and is not the phone's message about app storage.
    #[test]
    fn a_missing_library_folder_names_the_environment_it_is_found_from() {
        let text = RunError::NoLibraryFolder.to_string();

        assert!(
            text.starts_with("found no folder for the VM library"),
            "{text:?}"
        );
        let variables: &[&str] = if cfg!(windows) {
            &["`APPDATA`"]
        } else if cfg!(target_os = "macos") {
            &["`HOME`"]
        } else {
            &["`XDG_DATA_HOME`", "`HOME`"]
        };
        for variable in variables {
            assert!(text.contains(variable), "{text:?} does not name {variable}");
        }
        assert!(text.contains("not an absolute path"), "{text:?}");
        assert!(!text.contains("ROMs and settings"), "{text:?}");
    }
}
