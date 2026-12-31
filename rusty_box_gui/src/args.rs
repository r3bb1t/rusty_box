use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use clap::{ArgAction, Parser, ValueEnum};
use serde::{Deserialize, Serialize};

/// The launcher's command line. `Args::default()` is the command line with no
/// flags: every default below is the one clap gives an absent flag.
#[derive(Debug, Clone, Default, PartialEq, Parser)]
#[command(
    name = "rusty_box_gui",
    version,
    about = "Run Rusty Box with typed CLI flags and TOML config"
)]
pub struct Args {
    #[arg(
        short = 'f',
        long = "config",
        value_name = "TOML",
        conflicts_with = "no_config"
    )]
    pub config: Option<PathBuf>,

    /// Accepted for compatibility and changes nothing: no config file is
    /// read unless `--config` names one.
    #[arg(long = "no-config", action = ArgAction::SetTrue)]
    pub no_config: bool,

    #[arg(long = "bios", value_name = "PATH")]
    pub bios: Option<PathBuf>,

    #[arg(long = "vga-bios", value_name = "PATH")]
    pub vga_bios: Option<PathBuf>,

    #[arg(long = "display", value_enum)]
    pub display: Option<DisplayBackend>,

    /// Which engine retires the guest's instructions. When neither this flag
    /// nor the file's `emulator.engine` names one, the interpreter.
    ///
    /// `whp` needs a Windows build with `hv-whp` and without `guest-trace`, and
    /// a host with the platform enabled; it is refused rather than silently
    /// downgraded when any of these is missing.
    #[arg(long = "engine", value_enum)]
    pub engine: Option<crate::config::Engine>,

    /// Which processor the machine offers its guest. When neither this flag
    /// nor the file's `emulator.cpu_capabilities` names one, `preset`.
    ///
    /// `preset` is this port's own model, the same on every host. `host-shared`
    /// narrows it to what this host can also carry, which a machine that may
    /// run on the hypervisor needs.
    #[arg(long = "cpu-capabilities", value_enum)]
    pub cpu_capabilities: Option<crate::config::CpuCapabilities>,

    #[arg(long = "boot", value_delimiter = ',', num_args = 1..=3, value_enum)]
    pub boot: Vec<BootDevice>,

    #[arg(long = "disk", value_name = "PATH")]
    pub disk: Option<PathBuf>,

    /// Select a disk format explicitly. Existing images are detected by default.
    #[arg(long = "disk-format", value_enum)]
    pub disk_format: Option<crate::config::DiskFormatName>,

    /// Boot from the named internal QCOW2 snapshot using a read-only disk.
    #[arg(
        long = "disk-snapshot",
        value_name = "NAME",
        conflicts_with = "create_disk"
    )]
    pub disk_snapshot: Option<crate::config::SavedDiskName>,

    #[arg(long = "disk-chs", value_name = "CYLINDERS:HEADS:SPT")]
    pub disk_chs: Option<DiskGeometry>,

    /// Where the guest's writes to the disk go — Bochs `mode=`: `flat`
    /// changes the image, `volatile` keeps them in a journal removed at
    /// power-off and never changes the image.
    #[arg(long = "disk-mode", value_enum)]
    pub disk_mode: Option<crate::config::DiskModeName>,

    /// The file a volatile disk's journal is named after, with a random
    /// suffix added (Bochs `journal=`); by default the image itself.
    #[arg(long = "disk-journal", value_name = "PATH")]
    pub disk_journal: Option<PathBuf>,

    #[arg(long = "create-disk", value_name = "PATH", conflicts_with_all = ["disk", "disk_chs"])]
    pub create_disk: Option<PathBuf>,

    #[arg(long = "create-disk-size", value_name = "SIZE", conflicts_with_all = ["disk", "disk_chs"])]
    pub create_disk_size: Option<HumanDiskSize>,

    #[arg(long = "overwrite-created-disk", action = ArgAction::SetTrue, conflicts_with_all = ["disk", "disk_chs"])]
    pub overwrite_created_disk: bool,

    #[arg(long = "cdrom", value_name = "PATH")]
    pub cdrom: Option<PathBuf>,

    #[arg(long = "memory-mib", value_name = "MIB")]
    pub memory_mib: Option<u32>,

    #[arg(long = "host-memory-mib", value_name = "MIB")]
    pub host_memory_mib: Option<u32>,

    #[arg(long = "memory-block-kib", value_name = "KIB")]
    pub memory_block_kib: Option<u32>,

    #[arg(long = "ips", value_name = "N")]
    pub ips: Option<u32>,

    #[arg(long = "max-instructions", value_name = "N")]
    pub max_instructions: Option<u64>,
    #[arg(long = "smp-quantum", value_name = "N")]
    pub smp_quantum: Option<u32>,
    /// How CPUID frequency leaves 0x15/0x16 are reported — Bochs
    /// `cpu: cpuid_freq=` (hardware|none|ips). Default: none.
    #[arg(long = "cpuid-freq", value_name = "MODE")]
    pub cpuid_freq: Option<String>,
    /// Make port 0xE9 a debug console whose output goes to stdout — Bochs
    /// `port_e9_hack:` (off|on|all-rings; all-rings lets unprivileged code
    /// write it too). Default: off.
    #[arg(long = "port-e9-hack", value_name = "MODE")]
    pub port_e9_hack: Option<String>,
    /// Seed the PC calendar from host UTC once before boot. Device clocks
    /// follow virtual time. The default is 2026-01-01 UTC.
    #[arg(long = "rtc-from-host", alias = "sync-realtime", action = ArgAction::SetTrue)]
    pub rtc_from_host: bool,
    #[arg(long = "cpus", value_name = "N")]
    pub cpus: Option<u32>,

    #[arg(long = "cpu-sockets", value_name = "N", conflicts_with = "cpus")]
    pub cpu_sockets: Option<u32>,

    #[arg(long = "cpu-cores", value_name = "N", conflicts_with = "cpus")]
    pub cpu_cores: Option<u32>,

    #[arg(long = "cpu-threads", value_name = "N", conflicts_with = "cpus")]
    pub cpu_threads: Option<u32>,

    #[arg(long = "pci", action = ArgAction::SetTrue, conflicts_with = "no_pci")]
    pub pci: bool,

    #[arg(long = "no-pci", action = ArgAction::SetTrue)]
    pub no_pci: bool,

    #[arg(long = "sync-slowdown", action = ArgAction::SetTrue, conflicts_with = "no_sync_slowdown")]
    pub sync_slowdown: bool,

    #[arg(long = "no-sync-slowdown", action = ArgAction::SetTrue)]
    pub no_sync_slowdown: bool,

    #[arg(long = "log-level", value_enum)]
    pub log_level: Option<LogLevel>,
}

impl Args {
    /// Whether this command line describes a machine to launch: a config file,
    /// or any flag that sets the machine's firmware, media, memory, processors
    /// or timing. Without one, the egui shell opens on its VM library alone.
    /// `--display`, `--log-level`, `--engine`, `--cpu-capabilities` and
    /// `--no-config` say how to run, not what, so they do not count; a command
    /// line that sets one of the three run flags [`Self::run_flags`] lists
    /// without naming a machine is refused, not opened on the library. The
    /// destructuring is exhaustive, so a new flag must be sorted into one
    /// group or the other.
    pub fn names_a_machine(&self) -> bool {
        let Args {
            config,
            no_config: _,
            bios,
            vga_bios,
            display: _,
            engine: _,
            cpu_capabilities: _,
            boot,
            disk,
            disk_format,
            disk_snapshot,
            disk_chs,
            disk_mode,
            disk_journal,
            create_disk,
            create_disk_size,
            overwrite_created_disk,
            cdrom,
            memory_mib,
            host_memory_mib,
            memory_block_kib,
            ips,
            max_instructions,
            smp_quantum,
            cpuid_freq,
            port_e9_hack,
            rtc_from_host,
            cpus,
            cpu_sockets,
            cpu_cores,
            cpu_threads,
            pci,
            no_pci,
            sync_slowdown,
            no_sync_slowdown,
            log_level: _,
        } = self;
        config.is_some()
            || bios.is_some()
            || vga_bios.is_some()
            || !boot.is_empty()
            || disk.is_some()
            || disk_format.is_some()
            || disk_snapshot.is_some()
            || disk_chs.is_some()
            || disk_mode.is_some()
            || disk_journal.is_some()
            || create_disk.is_some()
            || create_disk_size.is_some()
            || *overwrite_created_disk
            || cdrom.is_some()
            || memory_mib.is_some()
            || host_memory_mib.is_some()
            || memory_block_kib.is_some()
            || ips.is_some()
            || max_instructions.is_some()
            || smp_quantum.is_some()
            || cpuid_freq.is_some()
            || port_e9_hack.is_some()
            || *rtc_from_host
            || cpus.is_some()
            || cpu_sockets.is_some()
            || cpu_cores.is_some()
            || cpu_threads.is_some()
            || *pci
            || *no_pci
            || *sync_slowdown
            || *no_sync_slowdown
    }

    /// The run flags this command line sets, as spelled on it: `--engine`,
    /// `--cpu-capabilities` and `--log-level`, in that order. Each is one VM's
    /// own setting, so a command line that sets one but names no machine is
    /// refused with this list rather than opened on the library with the
    /// flag dropped. `--display` and `--no-config` are not run flags:
    /// `--display egui` alone opens the library. The destructuring is
    /// exhaustive, so a new flag must be sorted here as well as in
    /// [`Self::names_a_machine`].
    pub fn run_flags(&self) -> Vec<&'static str> {
        let Args {
            config: _,
            no_config: _,
            bios: _,
            vga_bios: _,
            display: _,
            engine,
            cpu_capabilities,
            boot: _,
            disk: _,
            disk_format: _,
            disk_snapshot: _,
            disk_chs: _,
            disk_mode: _,
            disk_journal: _,
            create_disk: _,
            create_disk_size: _,
            overwrite_created_disk: _,
            cdrom: _,
            memory_mib: _,
            host_memory_mib: _,
            memory_block_kib: _,
            ips: _,
            max_instructions: _,
            smp_quantum: _,
            cpuid_freq: _,
            port_e9_hack: _,
            rtc_from_host: _,
            cpus: _,
            cpu_sockets: _,
            cpu_cores: _,
            cpu_threads: _,
            pci: _,
            no_pci: _,
            sync_slowdown: _,
            no_sync_slowdown: _,
            log_level,
        } = self;
        let mut flags = Vec::with_capacity(3);
        if engine.is_some() {
            flags.push("--engine");
        }
        if cpu_capabilities.is_some() {
            flags.push("--cpu-capabilities");
        }
        if log_level.is_some() {
            flags.push("--log-level");
        }
        flags
    }

    /// The flags this command line sets that only a PC has, as spelled on it.
    /// An Arm `virt` machine refuses each rather than dropping it. The flags
    /// every machine reads are `--config`, `--no-config`, `--display`,
    /// `--log-level`, `--memory-mib`, `--ips` and `--disk`. The destructuring
    /// is exhaustive, so a new flag must be sorted here too.
    pub fn pc_flags(&self) -> Vec<&'static str> {
        let Args {
            config: _,
            no_config: _,
            bios,
            vga_bios,
            display: _,
            engine,
            cpu_capabilities,
            boot,
            disk: _,
            disk_format: _,
            disk_snapshot: _,
            disk_chs,
            disk_mode,
            disk_journal,
            create_disk,
            create_disk_size,
            overwrite_created_disk,
            cdrom,
            memory_mib: _,
            host_memory_mib,
            memory_block_kib,
            ips: _,
            max_instructions,
            smp_quantum,
            cpuid_freq,
            port_e9_hack,
            rtc_from_host,
            cpus,
            cpu_sockets,
            cpu_cores,
            cpu_threads,
            pci,
            no_pci,
            sync_slowdown,
            no_sync_slowdown,
            log_level: _,
        } = self;
        [
            ("--bios", bios.is_some()),
            ("--vga-bios", vga_bios.is_some()),
            ("--engine", engine.is_some()),
            ("--cpu-capabilities", cpu_capabilities.is_some()),
            ("--boot", !boot.is_empty()),
            ("--disk-chs", disk_chs.is_some()),
            ("--disk-mode", disk_mode.is_some()),
            ("--disk-journal", disk_journal.is_some()),
            ("--create-disk", create_disk.is_some()),
            ("--create-disk-size", create_disk_size.is_some()),
            ("--overwrite-created-disk", *overwrite_created_disk),
            ("--cdrom", cdrom.is_some()),
            ("--host-memory-mib", host_memory_mib.is_some()),
            ("--memory-block-kib", memory_block_kib.is_some()),
            ("--max-instructions", max_instructions.is_some()),
            ("--smp-quantum", smp_quantum.is_some()),
            ("--cpuid-freq", cpuid_freq.is_some()),
            ("--port-e9-hack", port_e9_hack.is_some()),
            ("--rtc-from-host", *rtc_from_host),
            ("--cpus", cpus.is_some()),
            ("--cpu-sockets", cpu_sockets.is_some()),
            ("--cpu-cores", cpu_cores.is_some()),
            ("--cpu-threads", cpu_threads.is_some()),
            ("--pci", *pci),
            ("--no-pci", *no_pci),
            ("--sync-slowdown", *sync_slowdown),
            ("--no-sync-slowdown", *no_sync_slowdown),
        ]
        .into_iter()
        .filter_map(|(flag, set)| set.then_some(flag))
        .collect()
    }

    /// Whether `--config` is all this command line says about the machine:
    /// it names a file, and without it the command line would name no
    /// machine ([`Self::names_a_machine`]) and set no run flag
    /// ([`Self::run_flags`]). Such a command line asks for the file exactly
    /// as it is, so a file already in the VM library opens as that library
    /// VM. With anything else set, the machine is the file changed by the
    /// flags, which only a temporary VM can carry without writing them back.
    pub fn names_only_a_config_file(&self) -> bool {
        let rest = Args {
            config: None,
            ..self.clone()
        };
        self.config.is_some() && !rest.names_a_machine() && rest.run_flags().is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DisplayBackend {
    Terminal,
    Headless,
    #[cfg(feature = "gui-egui")]
    Egui,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BootDevice {
    Disk,
    Cdrom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct DiskGeometry {
    // Physical cylinder count. Bochs stores this as `unsigned` (hdimage.h), so it can
    // exceed 65535 for large disks (addressed via LBA); the 16-bit ATA cylinder register
    // is separate. Kept wide here so 32 GiB+ disks are representable.
    pub cylinders: u32,
    pub heads: u8,
    pub sectors_per_track: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HumanDiskSize(pub rusty_box_bximage::ImageSize);

impl FromStr for HumanDiskSize {
    type Err = rusty_box_bximage::BxImageError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        rusty_box_bximage::ImageSize::parse(value).map(Self)
    }
}

impl fmt::Display for BootDevice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Disk => "disk",
            Self::Cdrom => "cdrom",
        })
    }
}

impl fmt::Display for DiskGeometry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}:{}:{}",
            self.cylinders, self.heads, self.sectors_per_track
        )
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DiskGeometryParseError {
    #[error("disk CHS must use CYLINDERS:HEADS:SPT")]
    FieldCount,
    #[error("invalid disk cylinder count")]
    Cylinders(#[source] std::num::ParseIntError),
    #[error("invalid disk head count")]
    Heads(#[source] std::num::ParseIntError),
    #[error("invalid disk sectors-per-track count")]
    SectorsPerTrack(#[source] std::num::ParseIntError),
    #[error("disk cylinder count must be non-zero")]
    ZeroCylinders,
    #[error("disk head count must be non-zero")]
    ZeroHeads,
    #[error("disk sectors-per-track count must be non-zero")]
    ZeroSectorsPerTrack,
}

impl FromStr for DiskGeometry {
    type Err = DiskGeometryParseError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        use DiskGeometryParseError as Error;

        let mut parts = input.split([':', ',']);
        let cylinders = parts
            .next()
            .ok_or(Error::FieldCount)?
            .parse::<u32>()
            .map_err(Error::Cylinders)?;
        let heads = parts
            .next()
            .ok_or(Error::FieldCount)?
            .parse::<u8>()
            .map_err(Error::Heads)?;
        let sectors_per_track = parts
            .next()
            .ok_or(Error::FieldCount)?
            .parse::<u8>()
            .map_err(Error::SectorsPerTrack)?;

        if parts.next().is_some() {
            return Err(Error::FieldCount);
        }
        if cylinders == 0 {
            return Err(Error::ZeroCylinders);
        }
        if heads == 0 {
            return Err(Error::ZeroHeads);
        }
        if sectors_per_track == 0 {
            return Err(Error::ZeroSectorsPerTrack);
        }

        Ok(Self {
            cylinders,
            heads,
            sectors_per_track,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_disk_geometry_with_colons() {
        let geometry: DiskGeometry = "306:4:17".parse().unwrap();

        assert_eq!(
            geometry,
            DiskGeometry {
                cylinders: 306,
                heads: 4,
                sectors_per_track: 17,
            }
        );
    }

    #[test]
    fn parses_disk_geometry_with_commas() {
        let geometry: DiskGeometry = "306,4,17".parse().unwrap();

        assert_eq!(
            geometry,
            DiskGeometry {
                cylinders: 306,
                heads: 4,
                sectors_per_track: 17,
            }
        );
    }

    #[test]
    fn rejects_zero_disk_geometry() {
        let error = "306:0:17".parse::<DiskGeometry>().unwrap_err();

        assert_eq!(error, DiskGeometryParseError::ZeroHeads);
    }

    /// `Args::default()` stands for the command line with no flags wherever
    /// the shell resolves a file of its own (`config::resolve_config_in`),
    /// so it must be exactly what clap makes of an empty command line; a flag
    /// given a `default_value_t` would part the two.
    #[test]
    fn the_default_args_are_the_empty_command_line() {
        assert_eq!(
            Args::default(),
            Args::try_parse_from(["rusty_box_gui"]).expect("the command line parses")
        );
    }

    #[test]
    fn only_a_config_or_a_machine_flag_names_a_machine() {
        let parse = |line: &[&str]| Args::try_parse_from(line).expect("the command line parses");
        assert!(!parse(&["rusty_box_gui"]).names_a_machine());
        assert!(
            !parse(&[
                "rusty_box_gui",
                "--display",
                "headless",
                "--log-level",
                "info"
            ])
            .names_a_machine()
        );
        assert!(!parse(&["rusty_box_gui", "--no-config", "--engine", "whp"]).names_a_machine());
        assert!(parse(&["rusty_box_gui", "--config", "vm.toml"]).names_a_machine());
        assert!(parse(&["rusty_box_gui", "--cdrom", "a.iso"]).names_a_machine());
        assert!(parse(&["rusty_box_gui", "--memory-mib", "64"]).names_a_machine());
    }

    /// A config file alone asks for that file as it is; any machine flag or
    /// run flag beside it changes the machine the file describes.
    #[test]
    fn only_a_config_file_with_nothing_beside_it_names_only_a_config_file() {
        let parse = |line: &[&str]| Args::try_parse_from(line).expect("the command line parses");
        assert!(parse(&["rusty_box_gui", "--config", "vm.toml"]).names_only_a_config_file());
        assert!(
            parse(&["rusty_box_gui", "-f", "vm.toml", "--display", "headless"])
                .names_only_a_config_file()
        );
        assert!(!parse(&["rusty_box_gui"]).names_only_a_config_file());
        assert!(!parse(&["rusty_box_gui", "--cdrom", "a.iso"]).names_only_a_config_file());
        assert!(
            !parse(&["rusty_box_gui", "--config", "vm.toml", "--memory-mib", "64"])
                .names_only_a_config_file()
        );
        assert!(
            !parse(&["rusty_box_gui", "--config", "vm.toml", "--cdrom", "a.iso"])
                .names_only_a_config_file()
        );
        assert!(
            !parse(&[
                "rusty_box_gui",
                "--config",
                "vm.toml",
                "--engine",
                "interpreter"
            ])
            .names_only_a_config_file()
        );
        assert!(
            !parse(&[
                "rusty_box_gui",
                "--config",
                "vm.toml",
                "--log-level",
                "info"
            ])
            .names_only_a_config_file()
        );
    }

    #[test]
    fn the_run_flags_a_command_line_sets_are_listed_as_spelled() {
        let parse = |line: &[&str]| Args::try_parse_from(line).expect("the command line parses");
        let none: Vec<&'static str> = Vec::new();
        assert_eq!(parse(&["rusty_box_gui"]).run_flags(), none);
        assert_eq!(
            parse(&["rusty_box_gui", "--engine", "interpreter"]).run_flags(),
            ["--engine"]
        );
        assert_eq!(
            parse(&["rusty_box_gui", "--cpu-capabilities", "host-shared"]).run_flags(),
            ["--cpu-capabilities"]
        );
        assert_eq!(
            parse(&["rusty_box_gui", "--log-level", "debug"]).run_flags(),
            ["--log-level"]
        );
        assert_eq!(
            parse(&[
                "rusty_box_gui",
                "--log-level",
                "info",
                "--cpu-capabilities",
                "preset",
                "--engine",
                "whp",
            ])
            .run_flags(),
            ["--engine", "--cpu-capabilities", "--log-level"]
        );
    }

    /// `--display` and `--no-config` say nothing about how a machine runs:
    /// either alone still opens the library.
    #[test]
    fn display_and_no_config_are_not_run_flags() {
        let parse = |line: &[&str]| Args::try_parse_from(line).expect("the command line parses");
        let none: Vec<&'static str> = Vec::new();
        assert_eq!(parse(&["rusty_box_gui", "--no-config"]).run_flags(), none);
        assert_eq!(
            parse(&["rusty_box_gui", "--display", "headless"]).run_flags(),
            none
        );
        #[cfg(feature = "gui-egui")]
        assert_eq!(
            parse(&["rusty_box_gui", "--display", "egui"]).run_flags(),
            none
        );
    }
}
