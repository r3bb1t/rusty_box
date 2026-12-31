use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusty_box_bximage::files::{
    self, DiskFormat, FileConvertError, FileImageError, GraphEdge, HostedSnapshotCatalog,
    HostedSnapshotEntry, QcowFileWriter, QcowSnapshot,
};
use rusty_box_bximage::qcow2::write::{SnapshotCapture, WriteError};
use rusty_box_bximage::qcow2::{
    SnapshotId, SnapshotKey, SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds, VmClockNanos,
};

use super::{
    AttachedDiskSource, BrowseTarget, HeldBy, NativeShellApp, ShellNotice, VmOrigin, disk_in_use,
    field_row, shell_card_frame,
};
use crate::config::{DiskFormatName, MachineKind, SavedDiskName, geometry_for_disk_capacity};

const WORKSTATION_ID_PREFIX: &[u8] = b"rbx-";
// Only these hosts currently use the same byte-range leases as QEMU.
const SNAPSHOT_WRITES_SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "android"));

pub(super) struct SnapshotPanel {
    vm: VmOrigin,
    path: PathBuf,
    catalog: HostedSnapshotCatalog,
    name: String,
    confirm: Option<(SnapshotChange, HostedSnapshotEntry)>,
}

#[derive(Clone, Copy)]
enum SnapshotChange {
    Apply,
    Delete,
}

enum SnapshotAction {
    Create,
    View(Option<SavedDiskName>),
    Export(HostedSnapshotEntry),
    Change(SnapshotChange, HostedSnapshotEntry),
    Close,
}

pub(super) struct SnapshotExport {
    #[cfg(target_os = "android")]
    path: PathBuf,
    name: String,
    source: QcowSnapshot,
}

impl SnapshotExport {
    pub(super) fn suggested_name(&self) -> String {
        crate::hard_disk::default_disk_name(&self.name)
    }

    #[cfg(target_os = "android")]
    pub(super) fn suggested_path(&self) -> PathBuf {
        self.path.with_file_name(self.suggested_name())
    }
}

pub(super) type SnapshotExportJob = Receiver<Result<PathBuf, FileConvertError>>;

#[derive(Debug, thiserror::Error)]
enum DiskSnapshotError {
    #[error(transparent)]
    Open(#[from] FileImageError),
    #[error(transparent)]
    Write(#[from] WriteError<io::Error>),
    #[error(transparent)]
    Identity(#[from] rusty_box_bximage::qcow2::SnapshotFault),
    #[error("the system clock is outside the QCOW2 snapshot timestamp range")]
    Clock,
    #[error("the selected snapshot changed")]
    Changed,
}

fn workstation_snapshot(entry: &HostedSnapshotEntry) -> bool {
    entry.id().bytes().starts_with(WORKSTATION_ID_PREFIX)
        && entry.metadata().vm_state_length().bytes() == 0
}

fn snapshot_capture() -> Result<(String, SnapshotTime), DiskSnapshotError> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| DiskSnapshotError::Clock)?;
    let seconds = u32::try_from(timestamp.as_secs()).map_err(|_| DiskSnapshotError::Clock)?;
    let nanos =
        SubsecondNanos::new(timestamp.subsec_nanos()).map_err(|_| DiskSnapshotError::Clock)?;
    let id = format!("rbx-{}", timestamp.as_nanos());
    Ok((id, SnapshotTime::new(UnixSeconds::new(seconds), nanos)))
}

fn error_message(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut next = error.source();
    while let Some(cause) = next {
        message.push_str(&format!(". {cause}"));
        next = cause.source();
    }
    message
}

impl NativeShellApp {
    pub(super) fn open_disk_snapshots(&mut self, path: &Path) {
        if self.sessions.is_live(&self.shown_vm()) {
            self.notify(ShellNotice::warning(
                "Power off the VM before managing disk snapshots.",
            ));
            return;
        }
        if self.settings.disk_source(path).format == Some(DiskFormatName::Raw) {
            self.notify(ShellNotice::warning("Disk snapshots require QCOW2."));
            return;
        }
        match files::inspect_snapshots(path) {
            Ok(catalog) => {
                self.disk_snapshots = Some(SnapshotPanel {
                    vm: self.shown_vm(),
                    path: path.to_owned(),
                    catalog,
                    name: String::new(),
                    confirm: None,
                });
            }
            Err(error) => self.notify(ShellNotice::error(error_message(&error))),
        }
    }

    pub(super) fn draw_disk_snapshots(&mut self, ui: &mut egui::Ui) -> bool {
        let Some(mut panel) = self.disk_snapshots.take() else {
            return false;
        };
        if panel.vm != self.shown_vm()
            || self
                .config
                .hard_disk()
                .is_none_or(|disk| disk.path != panel.path)
            || self.sessions.is_live(&panel.vm)
        {
            return false;
        }
        let source = self.settings.disk_source(&panel.path);
        let mut action = None;
        shell_card_frame().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong("Disk snapshots");
                if ui.button("Back").clicked() {
                    action = Some(SnapshotAction::Close);
                }
                if ui.add_enabled(source.snapshot.is_some(), egui::Button::new("Use active disk")).clicked() {
                    action = Some(SnapshotAction::View(None));
                }
            });
            ui.collapsing("Disk image details", |ui| {
                let format_bytes = crate::hard_disk::format_disk_bytes;
                ui.label(format!("{} virtual capacity", format_bytes(panel.catalog.capacity.bytes())));
                for file in &panel.catalog.files {
                    let role = match file.edge() {
                        None => "Image",
                        Some(GraphEdge::Backing) => "Backing file",
                        Some(GraphEdge::ExternalData) => "External data",
                    };
                    ui.label(format!("{role} · {}", file.path().display()));
                    let size = format_bytes(file.length().bytes());
                    if let Some(allocated) = file.allocated() {
                        ui.label(format!("{size} file size · {} allocated", format_bytes(allocated.bytes())));
                    } else {
                        ui.label(format!("{size} file size"));
                    }
                }
            });
            if let Some((change, entry)) = panel.confirm.clone() {
                let name = String::from_utf8_lossy(entry.name().bytes());
                match change {
                    SnapshotChange::Apply => ui.label(format!("Replace the active disk view with {name:?}? Changes to the active disk will be lost.")),
                    SnapshotChange::Delete => ui.label(format!("Delete snapshot {name:?}? Its saved disk view will be removed.")),
                };
                ui.horizontal(|ui| {
                    if ui.button("Confirm").clicked() {
                        action = Some(SnapshotAction::Change(change, entry));
                    }
                    if ui.button("Cancel").clicked() {
                        panel.confirm = None;
                    }
                });
                return;
            }
            let standalone = panel.catalog.files.len() == 1;
            let external_data = panel.catalog.files.iter()
                .take_while(|file| file.edge() != Some(GraphEdge::Backing))
                .any(|file| file.edge() == Some(GraphEdge::ExternalData));
            let can_edit = SNAPSHOT_WRITES_SUPPORTED && !external_data && source.snapshot.is_none();
            if !SNAPSHOT_WRITES_SUPPORTED {
                ui.label("Snapshot editing requires QEMU-compatible disk locking on this host.");
            } else if external_data {
                ui.label("Internal snapshots require embedded data in the top image.");
            }
            field_row(ui, "New snapshot", |ui| {
                ui.text_edit_singleline(&mut panel.name);
                let overwrite = self.config.pc().and_then(|pc| pc.disk.as_ref())
                    .and_then(|disk| disk.creation.as_ref()).is_some_and(|creation| creation.overwrite);
                let can_create = can_edit && !panel.name.trim().is_empty() && !overwrite;
                let response = ui.add_enabled(can_create, egui::Button::new("Save active disk"));
                if overwrite {
                    response.on_disabled_hover_text("Disable startup disk replacement before saving a snapshot.");
                } else if response.clicked() {
                    action = Some(SnapshotAction::Create);
                }
            });
            if panel.catalog.snapshots.is_empty() {
                ui.label("This disk has no saved snapshots.");
            }
            egui::ScrollArea::vertical().id_salt("disk-snapshot-list").max_height(280.0).show(ui, |ui| {
                for entry in &panel.catalog.snapshots {
                    let metadata = entry.metadata();
                    let display_name = String::from_utf8_lossy(entry.name().bytes());
                    let id = String::from_utf8_lossy(entry.id().bytes());
                    let saved_name = SavedDiskName::from_catalog(entry);
                    let selected = source.snapshot.as_ref() == Some(&saved_name);
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(display_name.as_ref());
                        ui.label(format!(
                            "ID {} · {} · created {}",
                            id,
                            crate::hard_disk::format_disk_bytes(metadata.capacity().bytes()),
                            metadata.created().seconds()
                        ));
                        let state = metadata.vm_state_length().bytes();
                        if state != 0 {
                            ui.label(format!("{state} bytes of VM state"));
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        let view = ui.add_enabled(standalone && !selected, egui::Button::new("Use saved view"));
                        if !standalone {
                            view.on_disabled_hover_text("Export this view to a standalone image before attaching it here.");
                        } else if view.clicked() {
                            action = Some(SnapshotAction::View(Some(saved_name)));
                        }
                        if ui.add_enabled(self.disk_snapshot_export.is_none() && self.disk_snapshot_export_job.is_none(), egui::Button::new("Export disk…")).clicked() {
                            action = Some(SnapshotAction::Export(entry.clone()));
                        }
                        if can_edit && workstation_snapshot(entry) {
                            if ui.button("Apply…").clicked() {
                                panel.confirm = Some((SnapshotChange::Apply, entry.clone()));
                            }
                            if ui.button("Delete…").clicked() {
                                panel.confirm = Some((SnapshotChange::Delete, entry.clone()));
                            }
                        }
                    });
                }
            });
        });

        match action {
            Some(SnapshotAction::Close) => return true,
            Some(SnapshotAction::View(snapshot)) => self.use_disk_snapshot(&panel.path, snapshot),
            Some(SnapshotAction::Create) => self.create_disk_snapshot(&mut panel),
            Some(SnapshotAction::Change(change, entry)) => {
                self.change_disk_snapshot(&mut panel, change, &entry)
            }
            Some(SnapshotAction::Export(entry)) => {
                match panel.catalog.open_view(&panel.path, &entry) {
                    Ok(source) => {
                        self.disk_snapshot_export = Some(SnapshotExport {
                            #[cfg(target_os = "android")]
                            path: panel.path.clone(),
                            name: String::from_utf8_lossy(entry.name().bytes()).into_owned(),
                            source,
                        });
                        self.browse(BrowseTarget::ExportDiskSnapshot);
                        ui.ctx().request_repaint();
                    }
                    Err(error) => self.notify(ShellNotice::error(error_message(&error))),
                }
            }
            None => {}
        }
        self.disk_snapshots = Some(panel);
        true
    }

    pub(super) fn use_disk_snapshot(&mut self, path: &Path, snapshot: Option<SavedDiskName>) {
        if snapshot.is_some()
            && self.settings.machine == MachineKind::Pc
            && self.settings.disk_creation.is_some()
        {
            self.notify(ShellNotice::warning(
                "Attach the disk as an existing image before using a saved view.",
            ));
            return;
        }
        let mut settings = self.settings.clone();
        let mut source = settings.disk_source(path);
        source.format = Some(DiskFormatName::Qcow2);
        source.snapshot = snapshot;
        let attachment = Some(AttachedDiskSource {
            path: path.to_owned(),
            source,
        });
        match settings.machine {
            MachineKind::Pc => {
                settings.original_disk = attachment;
            }
            MachineKind::ArmVirt => settings.virt.original_disk = attachment,
        }
        if self.set_disk_settings(settings) {
            match self.apply_pending_settings() {
                Ok(()) => self.flush_unsaved(),
                Err(message) => self.notify(ShellNotice::error(message)),
            }
        }
    }

    fn create_disk_snapshot(&mut self, panel: &mut SnapshotPanel) {
        let name = panel.name.trim().to_owned();
        self.edit_disk_snapshots(
            panel,
            |image| {
                let (id, created) = snapshot_capture()?;
                let key = SnapshotName::new(name.as_bytes())?;
                let capture = SnapshotCapture::new(
                    SnapshotId::new(id.as_bytes())?,
                    key,
                    created,
                    VmClockNanos::new(0),
                );
                image.create_snapshot(capture)?;
                Ok(())
            },
            "Saved disk snapshot.",
        );
    }

    fn change_disk_snapshot(
        &mut self,
        panel: &mut SnapshotPanel,
        change: SnapshotChange,
        entry: &HostedSnapshotEntry,
    ) {
        panel.confirm = None;
        if !workstation_snapshot(entry) {
            return;
        }
        let geometry = if matches!(change, SnapshotChange::Apply)
            && self
                .config
                .pc()
                .and_then(|pc| pc.disk.as_ref())
                .is_some_and(|disk| disk.geometry_override().is_none())
        {
            let capacity =
                rusty_box_bximage::disk::ByteCount::from_bytes(entry.metadata().capacity().bytes());
            match geometry_for_disk_capacity(&panel.path, capacity) {
                Ok(geometry) => Some(geometry),
                Err(error) => {
                    self.notify(ShellNotice::error(error_message(&error)));
                    return;
                }
            }
        } else {
            None
        };
        let notice = match change {
            SnapshotChange::Apply => "Applied disk snapshot.",
            SnapshotChange::Delete => "Deleted disk snapshot.",
        };
        let edited = self.edit_disk_snapshots(
            panel,
            |image| {
                let key = SnapshotKey::Id(entry.id());
                if image.snapshot_metadata(key)? != entry.metadata() {
                    return Err(DiskSnapshotError::Changed);
                }
                match change {
                    SnapshotChange::Apply => image.apply_snapshot(key)?,
                    SnapshotChange::Delete => image.delete_snapshot(key)?,
                }
                Ok(())
            },
            notice,
        );
        if edited {
            if let (Some(geometry), Some(disk)) = (
                geometry,
                self.config.pc_mut().and_then(|pc| pc.disk.as_mut()),
            ) {
                disk.geometry = geometry;
            }
        }
    }

    fn edit_disk_snapshots(
        &mut self,
        panel: &mut SnapshotPanel,
        edit: impl FnOnce(&mut QcowFileWriter) -> Result<(), DiskSnapshotError>,
        success: &'static str,
    ) -> bool {
        if !SNAPSHOT_WRITES_SUPPORTED {
            self.notify(ShellNotice::warning(
                "Snapshot editing is unavailable on this host.",
            ));
            return false;
        }
        let by = HeldBy {
            name: self.vm_name(&panel.vm).to_owned(),
        };
        let _hold = match self.take_disk(&panel.path, by) {
            Ok(hold) => hold,
            Err(holder) => {
                self.notify(ShellNotice::warning(disk_in_use(&panel.path, &holder)));
                return false;
            }
        };
        let result = panel
            .catalog
            .open_writer(&panel.path)
            .map_err(DiskSnapshotError::from)
            .and_then(|mut image| edit(&mut image));
        if let Err(error) = result {
            self.notify(ShellNotice::error(error_message(&error)));
            return false;
        }
        self.disk_capacity = None;
        match files::inspect_snapshots(&panel.path) {
            Ok(catalog) => {
                panel.catalog = catalog;
                panel.name.clear();
                self.notify(ShellNotice::info(success));
            }
            Err(error) => self.notify(ShellNotice::warning(format!(
                "{success} {}",
                error_message(&error)
            ))),
        }
        true
    }

    pub(super) fn start_disk_snapshot_export(&mut self, destination: PathBuf) {
        let Some(export) = self.disk_snapshot_export.take() else {
            return;
        };
        if self.disk_snapshot_export_job.is_some() {
            return;
        }
        let (send, receive) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("export-disk-snapshot".to_owned())
            .spawn(move || {
                let result = files::convert_open_snapshot(
                    export.source,
                    &destination,
                    DiskFormat::Qcow2,
                    &mut vec![0; 65536],
                )
                .map(|_| destination);
                let _ = send.send(result);
            });
        match worker {
            Ok(_) => self.disk_snapshot_export_job = Some(receive),
            Err(error) => self.notify(ShellNotice::error(format!(
                "Could not start the snapshot export. {error}"
            ))),
        }
    }

    pub(super) fn poll_disk_snapshot_export(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.disk_snapshot_export_job else {
            return;
        };
        let notice = match job.try_recv() {
            Ok(Ok(path)) => {
                ShellNotice::info(format!("Exported saved disk to {}.", path.display()))
            }
            Ok(Err(error)) => ShellNotice::error(error_message(&error)),
            Err(mpsc::TryRecvError::Disconnected) => {
                ShellNotice::error("The disk snapshot export stopped.")
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
        };
        self.disk_snapshot_export_job = None;
        self.notify(notice);
    }
}
