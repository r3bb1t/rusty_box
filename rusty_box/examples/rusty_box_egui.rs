//! Unified Rusty Box GUI — boots DLX Linux or Alpine Linux via egui
//!
//! Selects boot profile based on `RUSTY_BOX_BOOT` env var:
//! - `dlx` (default): DLX Linux, 32MB RAM, hard disk
//! - `alpine`: Alpine Linux, 256MB RAM, ISO CD-ROM
//!
//! ## Usage
//! ```bash
//! # DLX Linux (default)
//! cargo run --release --example rusty_box_egui --features "std,gui-egui"
//!
//! # Alpine Linux
//! RUSTY_BOX_BOOT=alpine cargo run --release --example rusty_box_egui --features "std,gui-egui"
//!
//! # Alpine with custom RAM
//! RUSTY_BOX_BOOT=alpine ALPINE_RAM_MB=512 cargo run --release --example rusty_box_egui --features "std,gui-egui"
//! ```

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rusty_box::Result;
use rusty_box::emulator::{
    AtaSlot, BootDevice, BootOrder, DiskGeometry, EmulatorConfig, Ips, MachineBuilder, MemorySize,
};
use rusty_box::gui::shared_display::SharedDisplay;
use rusty_box::gui::{BridgeGui, RustyBoxApp};

// =========================================================================
// Boot profile
// =========================================================================

enum BootProfile {
    Dlx {
        disk_path: std::path::PathBuf,
    },
    Alpine {
        iso_path: std::path::PathBuf,
        ram_mb: usize,
    },
    AlpineDirect {
        iso_path: std::path::PathBuf,
        ram_mb: usize,
    },
}

/// DLX Linux disk geometry (from bochsrc.bxrc)
const DLX_CYLINDERS: u16 = 306;
const DLX_HEADS: u8 = 4;
const DLX_SPT: u8 = 17;

fn main() {
    let log_level = std::env::var("RUST_LOG")
        .ok()
        .and_then(|s| s.parse::<tracing::Level>().ok())
        .unwrap_or(tracing::Level::WARN);

    tracing_subscriber::fmt()
        .without_time()
        .with_target(false)
        .with_max_level(log_level)
        .init();

    // =========================================================================
    // Detect boot profile
    // =========================================================================
    let workspace_root = find_workspace_root();
    let profile = detect_boot_profile(&workspace_root);

    let window_title = match &profile {
        BootProfile::Dlx { .. } => "Rusty Box - DLX Linux",
        BootProfile::Alpine { .. } => "Rusty Box - Alpine Linux (BIOS)",
        BootProfile::AlpineDirect { .. } => "Rusty Box - Alpine Linux (Direct Boot)",
    };

    // =========================================================================
    // Find BIOS files (shared by both profiles)
    // =========================================================================
    let bios_data = find_file(
        &workspace_root,
        &[
            "cpp_orig/bochs/bochs/bios/BIOS-bochs-latest",
            "cpp_orig/bochs/bochs/bios/BIOS-bochs-legacy",
            "BIOS-bochs-latest",
            "../cpp_orig/bochs/bochs/bios/BIOS-bochs-latest",
        ],
    )
    .expect("Could not find BIOS file");
    println!("BIOS loaded: {} bytes", bios_data.len());

    let vga_bios = find_file_with_validation(
        &workspace_root,
        &[
            "binaries/bios/VGABIOS-lgpl-latest.bin",
            "cpp_orig/bochs/bochs/bios/VGABIOS-lgpl/VGABIOS-lgpl-latest.bin",
            "cpp_orig/bochs/bochs/bios/VGABIOS-lgpl-latest.bin",
            "VGABIOS-lgpl-latest.bin",
            "../cpp_orig/bochs/bochs/bios/VGABIOS-lgpl/VGABIOS-lgpl-latest.bin",
            "../cpp_orig/bochs/bochs/bios/VGABIOS-lgpl-latest.bin",
        ],
        |data| data.len() % 512 == 0,
    );
    if let Some(ref vga) = vga_bios {
        println!("VGA BIOS loaded: {} bytes", vga.len());
    }

    // =========================================================================
    // Create shared display
    // =========================================================================
    let shared = Arc::new(Mutex::new(SharedDisplay::new()));
    let shared_for_emu = Arc::clone(&shared);

    let max_instructions: u64 = std::env::var("MAX_INSTRUCTIONS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(u64::MAX);

    // =========================================================================
    // Spawn emulator on background thread
    // =========================================================================
    let emu_thread = std::thread::Builder::new()
        .stack_size(1500 * 1024 * 1024)
        .name("Emulator".to_string())
        .spawn(move || {
            loop {
                {
                    let mut d = shared_for_emu.lock().unwrap();
                    d.stop_flag.store(false, Ordering::Relaxed);
                    d.emu_running = true;
                    d.reset_requested = false;
                }

                if let Err(e) = run_emulator(
                    &profile,
                    &bios_data,
                    vga_bios.as_deref(),
                    Arc::clone(&shared_for_emu),
                    max_instructions,
                ) {
                    eprintln!("Emulator error: {:?}", e);
                }

                let restart = {
                    let d = shared_for_emu.lock().unwrap();
                    d.reset_requested
                };
                if !restart {
                    break;
                }
                println!("Restarting emulator (Reset requested)...");
            }
        })
        .expect("Failed to spawn emulator thread");

    // =========================================================================
    // Run eframe on main thread
    // =========================================================================
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([760.0, 450.0])
            .with_min_inner_size([720.0, 426.0])
            .with_title(window_title),
        ..Default::default()
    };

    let shared_for_gui = Arc::clone(&shared);
    let _ = eframe::run_native(
        "Rusty Box",
        native_options,
        Box::new(move |cc| Ok(Box::new(RustyBoxApp::new(cc, shared_for_gui)))),
    );

    if let Ok(mut display) = shared.lock() {
        display.emu_running = false;
    }

    let _ = emu_thread.join();
}

// =========================================================================
// Emulator runner
// =========================================================================

fn run_emulator(
    profile: &BootProfile,
    bios_data: &[u8],
    vga_bios: Option<&[u8]>,
    shared: Arc<Mutex<SharedDisplay>>,
    max_instructions: u64,
) -> Result<()> {
    let ram_bytes = match profile {
        BootProfile::Dlx { .. } => 32 * 1024 * 1024,
        BootProfile::Alpine { ram_mb, .. } | BootProfile::AlpineDirect { ram_mb, .. } => {
            ram_mb * 1024 * 1024
        }
    };

    // sync=slowdown enabled by default — throttles active execution to match
    // wall-clock time. HLT idle sync handles idle separately. Override RUSTY_BOX_NOSYNC=1.
    let sync = std::env::var("RUSTY_BOX_NOSYNC").map_or(true, |v| v != "1");
    let config = EmulatorConfig {
        memory: MemorySize::bytes(ram_bytes),
        memory_block_size: 128 * 1024,
        ips: Ips::new(300_000_000),
        pci_enabled: true,
        sync_slowdown: sync,
        ..Default::default()
    };

    let mut builder = MachineBuilder::new(config)
        .gui(BridgeGui::new(Arc::clone(&shared)))
        .bios(bios_data);

    if let Some(vga_data) = vga_bios {
        builder = builder.vga_bios(vga_data);
    }

    // Profile-specific media, plus the direct-boot payload the machine needs
    // once it exists.
    let mut direct_boot = None;
    let disk_path_str;
    let iso_path_str;
    match profile {
        BootProfile::Dlx { disk_path } => {
            disk_path_str = disk_path.to_string_lossy().to_string();
            builder = builder
                .boot_order(BootOrder::just(BootDevice::Disk))
                .disk_file(
                    AtaSlot::PRIMARY_MASTER,
                    &disk_path_str,
                    DiskGeometry::decode(rusty_box::emulator::EncodedChs {
                        cylinders: DLX_CYLINDERS.into(),
                        heads: DLX_HEADS,
                        sectors_per_track: DLX_SPT,
                    })
                    .unwrap(),
                );
            println!("DLX disk attached: {}", disk_path.display());
        }
        BootProfile::Alpine { iso_path, .. } => {
            iso_path_str = iso_path.to_string_lossy().to_string();
            builder = builder
                .boot_order(BootOrder::just(BootDevice::Cdrom))
                .cdrom_file(AtaSlot::SECONDARY_MASTER, &iso_path_str);
            println!("Alpine CD-ROM attached: {}", iso_path.display());
        }
        BootProfile::AlpineDirect { iso_path, .. } => {
            // Direct kernel boot — the ISO still rides along so Alpine's init
            // can mount the squashfs root filesystem.
            iso_path_str = iso_path.to_string_lossy().to_string();
            builder = builder.cdrom_file(AtaSlot::SECONDARY_MASTER, &iso_path_str);
            println!("CD-ROM attached: {}", iso_path.display());
            let iso_data = std::fs::read(iso_path).expect("Failed to read ISO");
            let (kernel, initramfs) =
                extract_kernel_from_iso(&iso_data).expect("Failed to extract kernel from ISO");
            let cmdline = std::env::var("CMDLINE").unwrap_or_else(|_| {
                "console=tty0 console=ttyS0,115200 earlycon=uart8250,io,0x3f8,115200n8 nomodeset nokaslr kfence.sample_interval=0 modules=loop,squashfs,cdrom,sr_mod,isofs modloop=/boot/modloop-virt".to_string()
            });
            println!(
                "Direct boot: kernel={} bytes, initramfs={} bytes",
                kernel.len(),
                initramfs.len()
            );
            direct_boot = Some((kernel, initramfs, cmdline));
        }
    }

    let mut emu = builder.build()?;
    emu.mirror_console_to_stdout();

    emu.set_stop_flag({
        let d = shared.lock().unwrap();
        Arc::clone(&d.stop_flag)
    });

    if let Some((kernel, initramfs, cmdline)) = direct_boot {
        // No BIOS runs — initialize VGA for the kernel's vgacon.
        emu.display().init_text_mode3();
        emu.setup_direct_linux_boot(&kernel, Some(&initramfs), &cmdline)?;
    }

    // For Alpine BIOS boot: pre-queue Enter at the ISOLINUX boot prompt.
    // The SYSLINUX config already specifies the right kernel, initrd, and modules.
    // We just add console=ttyS0 for serial output visibility.
    // No PCI means no ata_piix/DMA — kernel uses legacy ISA IDE, matching Bochs.
    if matches!(profile, BootProfile::Alpine { .. }) {
        println!("Pre-queuing ISOLINUX boot: Enter (use ISO default config)");
        if !emu.keyboard().type_text("\n").is_complete() {
            println!("  (the keystroke was refused; the prompt may still be waiting)");
        }
    }

    println!("Emulator started (max {} instructions)", max_instructions);
    let start_time = Instant::now();

    let result = emu.run_interactive(max_instructions);
    let elapsed = start_time.elapsed();

    match result {
        Ok(executed) => {
            let mips = if elapsed.as_secs_f64() > 0.001 {
                executed as f64 / elapsed.as_secs_f64() / 1_000_000.0
            } else {
                0.0
            };
            println!(
                "Executed {} instructions in {:.3}s ({:.2} MIPS)",
                executed,
                elapsed.as_secs_f64(),
                mips
            );
        }
        Err(ref e) => {
            eprintln!("Execution error: {:?}", e);
        }
    }

    println!("\n===== VGA TEXT DUMP =====");
    if let Some(text) = emu.display().text() {
        println!("{}", text.to_text());
    }

    if let Ok(mut display) = shared.lock() {
        display.emu_running = false;
    }

    if let Some(ref mut gui) = emu.gui_mut() {
        gui.exit();
    }

    Ok(())
}

// =========================================================================
// Boot profile detection
// =========================================================================

fn detect_boot_profile(workspace_root: &std::path::Path) -> BootProfile {
    // Auto-detect: if an Alpine ISO is in the workspace, default to full BIOS boot
    // Use RUSTY_BOX_BOOT=alpine-direct to bypass BIOS/ISOLINUX
    let iso_found = try_find_alpine_iso(workspace_root);
    println!("Workspace root: {}", workspace_root.display());
    println!(
        "Alpine ISO auto-detect: {:?}",
        iso_found.as_ref().map(|p| p.display().to_string())
    );
    let boot_env = std::env::var("RUSTY_BOX_BOOT")
        .unwrap_or_else(|_| {
            if iso_found.is_some() {
                "alpine".to_string()
            } else {
                "dlx".to_string()
            }
        })
        .to_lowercase();
    println!("Selected boot mode: {}", boot_env);

    match boot_env.as_str() {
        "alpine" => {
            let ram_mb: usize = std::env::var("ALPINE_RAM_MB")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(256);

            let iso_path = find_alpine_iso(workspace_root);
            println!("Boot profile: Alpine Linux BIOS ({} MB RAM)", ram_mb);
            println!("ISO: {}", iso_path.display());
            BootProfile::Alpine { iso_path, ram_mb }
        }
        "alpine-direct" => {
            let ram_mb: usize = std::env::var("ALPINE_RAM_MB")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(256);

            let iso_path = find_alpine_iso(workspace_root);
            println!("Boot profile: Alpine Linux Direct Boot ({} MB RAM)", ram_mb);
            println!("ISO: {}", iso_path.display());
            BootProfile::AlpineDirect { iso_path, ram_mb }
        }
        _ => {
            let disk_path = find_path(
                workspace_root,
                &["dlxlinux/hd10meg.img", "../dlxlinux/hd10meg.img"],
            )
            .expect("Could not find DLX Linux disk image (hd10meg.img)");

            println!("Boot profile: DLX Linux (32 MB RAM)");
            println!("Disk: {}", disk_path.display());
            BootProfile::Dlx { disk_path }
        }
    }
}

/// Non-panicking check for Alpine ISO existence (for auto-detection):
/// `ALPINE_ISO` or `ALPINE_DISK` when it names an existing file, otherwise
/// [`search_for_alpine_iso`].
fn try_find_alpine_iso(workspace_root: &std::path::Path) -> Option<std::path::PathBuf> {
    if let Ok(path) = std::env::var("ALPINE_ISO") {
        let p = std::path::PathBuf::from(&path);
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(path) = std::env::var("ALPINE_DISK") {
        let p = std::path::PathBuf::from(&path);
        if p.exists() {
            return Some(p);
        }
    }
    search_for_alpine_iso(workspace_root)
}

/// The first `alpine*.iso` in the workspace root, its parent, or the current
/// directory. Auto-detection and the Alpine boot arms both search through
/// this one function, so an ISO that selects the Alpine profile is an ISO the
/// profile then finds.
fn search_for_alpine_iso(workspace_root: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut search_dirs = vec![workspace_root.to_path_buf()];
    if let Some(parent) = workspace_root.parent() {
        search_dirs.push(parent.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir() {
        if !search_dirs.contains(&cwd) {
            search_dirs.push(cwd);
        }
    }
    search_dirs.iter().find_map(|dir| find_iso_in_dir(dir))
}

fn find_iso_in_dir(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    std::fs::read_dir(dir).ok().and_then(|entries| {
        entries.filter_map(|e| e.ok()).map(|e| e.path()).find(|p| {
            p.extension().map(|ext| ext == "iso").unwrap_or(false)
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_lowercase().contains("alpine"))
                    .unwrap_or(false)
        })
    })
}

fn find_alpine_iso(workspace_root: &std::path::Path) -> std::path::PathBuf {
    if let Ok(path) = std::env::var("ALPINE_ISO") {
        let p = std::path::PathBuf::from(&path);
        if !p.exists() {
            eprintln!("ERROR: ALPINE_ISO={} does not exist", path);
            std::process::exit(1);
        }
        return p;
    }
    if let Ok(path) = std::env::var("ALPINE_DISK") {
        let p = std::path::PathBuf::from(&path);
        if !p.exists() {
            eprintln!("ERROR: ALPINE_DISK={} does not exist", path);
            std::process::exit(1);
        }
        return p;
    }
    match search_for_alpine_iso(workspace_root) {
        Some(p) => p,
        None => {
            eprintln!(
                "ERROR: No alpine*.iso found in {}, its parent, or the current directory. \
                 Set ALPINE_ISO=/path/to/alpine.iso",
                workspace_root.display()
            );
            std::process::exit(1);
        }
    }
}

// =========================================================================
// File finding helpers
// =========================================================================

fn find_workspace_root() -> std::path::PathBuf {
    std::env::current_dir()
        .ok()
        .and_then(|mut dir| {
            loop {
                if dir.join("Cargo.toml").exists() || dir.join("dlxlinux").exists() {
                    return Some(dir);
                }
                if let Some(parent) = dir.parent() {
                    dir = parent.to_path_buf();
                } else {
                    break;
                }
            }
            None
        })
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

fn find_file(root: &std::path::Path, candidates: &[&str]) -> Option<Vec<u8>> {
    for candidate in candidates {
        let path = root.join(candidate);
        if let Ok(data) = std::fs::read(&path) {
            return Some(data);
        }
    }
    None
}

fn find_file_with_validation(
    root: &std::path::Path,
    candidates: &[&str],
    validate: impl Fn(&[u8]) -> bool,
) -> Option<Vec<u8>> {
    for candidate in candidates {
        let path = root.join(candidate);
        if let Ok(data) = std::fs::read(&path) {
            if validate(&data) {
                return Some(data);
            }
        }
    }
    None
}

fn find_path(root: &std::path::Path, candidates: &[&str]) -> Option<std::path::PathBuf> {
    for candidate in candidates {
        let path = root.join(candidate);
        if path.exists() {
            return Some(path);
        }
    }
    None
}

// =========================================================================
// ISO extraction for direct kernel boot
// =========================================================================

fn extract_kernel_from_iso(iso_data: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let kernel = extract_from_iso(iso_data, &["BOOT", "VMLINUZ_VIRT."])?;
    let initramfs = extract_from_iso(iso_data, &["BOOT", "INITRAMFS_VIRT."])?;
    Some((kernel, initramfs))
}

fn extract_from_iso(iso_data: &[u8], target_path: &[&str]) -> Option<Vec<u8>> {
    let pvd_offset = 16 * 2048;
    if pvd_offset + 190 > iso_data.len() {
        return None;
    }
    let root_lba = u32::from_le_bytes([
        iso_data[pvd_offset + 158],
        iso_data[pvd_offset + 159],
        iso_data[pvd_offset + 160],
        iso_data[pvd_offset + 161],
    ]) as usize;
    let root_size = u32::from_le_bytes([
        iso_data[pvd_offset + 166],
        iso_data[pvd_offset + 167],
        iso_data[pvd_offset + 168],
        iso_data[pvd_offset + 169],
    ]) as usize;

    fn find_entry(
        iso: &[u8],
        dir_lba: usize,
        dir_size: usize,
        name: &str,
    ) -> Option<(usize, usize, bool)> {
        let dir_data_start = dir_lba * 2048;
        let dir_data_end = dir_data_start + dir_size;
        if dir_data_end > iso.len() {
            return None;
        }
        let dir_data = &iso[dir_data_start..dir_data_end];
        let mut offset = 0;
        while offset < dir_data.len() {
            let rec_len = dir_data[offset] as usize;
            if rec_len == 0 {
                let next_sect = ((offset / 2048) + 1) * 2048;
                if next_sect >= dir_data.len() {
                    break;
                }
                offset = next_sect;
                continue;
            }
            if offset + 33 > dir_data.len() {
                break;
            }
            let name_len = dir_data[offset + 32] as usize;
            if offset + 33 + name_len > dir_data.len() {
                break;
            }
            let entry_name =
                std::str::from_utf8(&dir_data[offset + 33..offset + 33 + name_len]).unwrap_or("");
            let entry_lba = u32::from_le_bytes([
                dir_data[offset + 2],
                dir_data[offset + 3],
                dir_data[offset + 4],
                dir_data[offset + 5],
            ]) as usize;
            let entry_size = u32::from_le_bytes([
                dir_data[offset + 10],
                dir_data[offset + 11],
                dir_data[offset + 12],
                dir_data[offset + 13],
            ]) as usize;
            let is_dir = (dir_data[offset + 25] & 2) != 0;
            let clean_name = entry_name.split(';').next().unwrap_or(entry_name);
            if clean_name.eq_ignore_ascii_case(name) {
                return Some((entry_lba, entry_size, is_dir));
            }
            offset += rec_len;
        }
        None
    }

    let mut cur_lba = root_lba;
    let mut cur_size = root_size;
    for (i, component) in target_path.iter().enumerate() {
        let is_last = i == target_path.len() - 1;
        match find_entry(iso_data, cur_lba, cur_size, component) {
            Some((lba, size, is_dir)) => {
                if is_last {
                    let start = lba * 2048;
                    let end = start + size;
                    if end <= iso_data.len() {
                        return Some(iso_data[start..end].to_vec());
                    }
                    return None;
                }
                if !is_dir {
                    return None;
                }
                cur_lba = lba;
                cur_size = size;
            }
            None => return None,
        }
    }
    None
}
