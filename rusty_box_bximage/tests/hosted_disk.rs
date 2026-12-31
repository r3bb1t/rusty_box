#![cfg(all(feature = "std", target_os = "linux"))]

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};

use rusty_box_bximage::disk::{DiskAccess, GuestCapacity, GuestOffset, ReadDisk};
use rusty_box_bximage::files::{self, DiskFormat, FileImage, FileImageError, ImageSelection};
use rusty_box_bximage::qcow2::write::{self, CreateOptions};
use rusty_box_bximage::storage::{FileLength, FileOffset, FileStore, WriteStore};

struct Temp(std::path::PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!("rb-hosted-qcow-{}-{id}", std::process::id())))
    }

    fn create(&self) -> File {
        OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&self.0)
            .unwrap()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn lists_disk_snapshots_created_under_the_hosted_writer_lock() {
    use rusty_box_bximage::qcow2::write::SnapshotCapture;
    use rusty_box_bximage::qcow2::{
        SnapshotId, SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds, VmClockNanos,
    };

    let path = Temp::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    write::create(FileStore::new(path.create()), CreateOptions::new(capacity)).unwrap();
    let mut image = files::open_writable_qcow2(&path.0).unwrap();
    image
        .create_snapshot(SnapshotCapture::new(
            SnapshotId::new(b"1").unwrap(),
            SnapshotName::new(b"saved").unwrap(),
            SnapshotTime::new(UnixSeconds::new(17), SubsecondNanos::new(42).unwrap()),
            VmClockNanos::new(0),
        ))
        .unwrap();
    assert!(matches!(
        files::list_snapshots(&path.0),
        Err(FileImageError::Lock { .. })
    ));
    drop(image);
    let catalog = files::list_snapshots(&path.0).unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].id().bytes(), b"1");
    assert_eq!(catalog[0].name().bytes(), b"saved");
    assert_eq!(catalog[0].metadata().capacity(), capacity);
    assert_eq!(catalog[0].metadata().vm_state_length().bytes(), 0);

    let inspected = files::inspect_snapshots(&path.0).unwrap();
    drop(inspected.open_writer(&path.0).unwrap());
    let replacement = Temp::new();
    std::fs::copy(&path.0, &replacement.0).unwrap();
    std::fs::rename(&replacement.0, &path.0).unwrap();
    assert!(matches!(
        inspected.open_writer(&path.0),
        Err(FileImageError::SnapshotImageChanged)
    ));
    assert!(matches!(
        inspected.open_view(&path.0, &inspected.snapshots[0]),
        Err(FileImageError::SnapshotImageChanged)
    ));
}

#[test]
fn staged_move_requires_exclusive_access_and_can_be_cancelled() {
    use rusty_box_bximage::files::DiskMoveError;

    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.raw");
    let destination = directory.path().join("destination.raw");
    let selection = ImageSelection::Explicit(DiskFormat::Raw);
    std::fs::write(&source, [0x32; 512]).unwrap();
    std::fs::write(&destination, [0x45; 512]).unwrap();
    assert!(matches!(
        files::stage_disk_move(&source, &destination, selection),
        Err(DiskMoveError::DestinationExists { .. })
    ));
    assert_eq!(std::fs::read(&destination).unwrap(), [0x45; 512]);
    std::fs::remove_file(&destination).unwrap();

    let attached = files::open_as(&source, DiskAccess::ReadOnly, selection).unwrap();
    assert!(matches!(
        files::stage_disk_move(&source, &destination, selection),
        Err(DiskMoveError::Image(FileImageError::Lock { .. }))
    ));
    assert!(!destination.exists());
    drop(attached);

    let staged = files::stage_disk_move(&source, &destination, selection).unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), [0x32; 512]);
    assert!(matches!(
        files::open_as(&destination, DiskAccess::ReadOnly, selection),
        Err(FileImageError::Lock { .. })
    ));
    staged.cancel().unwrap();
    assert!(!destination.exists());
    assert_eq!(std::fs::read(&source).unwrap(), [0x32; 512]);
}

#[test]
fn detects_qcow_and_excludes_another_writer() {
    let path = Temp::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let store = FileStore::new(path.create());
    write::create(store, CreateOptions::new(capacity)).unwrap();
    let metadata = files::inspect(&path.0).unwrap();
    assert_eq!(metadata.format(), DiskFormat::Qcow2);
    assert_eq!(metadata.capacity().bytes(), capacity.bytes());
    let opened = files::open(&path.0, DiskAccess::ReadWrite).unwrap();
    let FileImage::Qcow2(mut disk) = opened else {
        panic!("expected QCOW2 format");
    };
    assert!(matches!(
        files::open(&path.0, DiskAccess::ReadWrite),
        Err(FileImageError::Lock { .. })
    ));
    disk.write(GuestOffset::ZERO, &[0x71; 512]).unwrap();
    disk.flush().unwrap();
    drop(disk);
    let FileImage::Qcow2(mut disk) = files::open(&path.0, DiskAccess::ReadOnly).unwrap() else {
        panic!("expected QCOW2 format");
    };
    let mut buffer = [0; 512];
    disk.read(GuestOffset::ZERO, &mut buffer).unwrap();
    assert_eq!(buffer, [0x71; 512]);
}

#[test]
fn raw_attachment_keeps_the_acquired_file_access_and_checkpoint_identity() {
    use rusty_box_bximage::checkpoint::{CheckpointDiskIdentity, DiskSlot, MediaIdentity};
    use rusty_box_bximage::disk::{AttachmentError, WriteDisk};
    use rusty_box_bximage::files::AttachmentOptions;

    let path = Temp::new();
    let original = path.create();
    original.set_len(512).unwrap();
    let held = Temp::new();
    std::fs::rename(&path.0, &held.0).unwrap();
    std::fs::write(&path.0, [0x31; 512]).unwrap();
    let selection = ImageSelection::Explicit(DiskFormat::Raw);
    let identity =
        CheckpointDiskIdentity::new(DiskSlot::new(1), MediaIdentity::from_bytes([7; 32]));
    let options = AttachmentOptions::active_as(DiskAccess::ReadWrite, selection)
        .with_checkpoint_identity(identity);
    let mut attached = files::attachment_from_file(&path.0, original, options).unwrap();
    assert_eq!(attached.access(), DiskAccess::ReadWrite);
    assert_eq!(attached.checkpoint_identity(), Some(identity));
    attached.write(GuestOffset::ZERO, &[0x25; 512]).unwrap();
    attached.flush().unwrap();
    drop(attached);
    assert_eq!(std::fs::read(&path.0).unwrap(), [0x31; 512]);
    assert_eq!(std::fs::read(&held.0).unwrap(), [0x25; 512]);

    let mut read_only =
        files::open_attachment(&held.0, AttachmentOptions::active(DiskAccess::ReadOnly)).unwrap();
    assert!(matches!(
        read_only.write(GuestOffset::ZERO, &[0x21; 512]),
        Err(AttachmentError::ReadOnly { .. })
    ));
    assert!(matches!(
        files::open_attachment(&held.0, AttachmentOptions::active(DiskAccess::ReadWrite)),
        Err(FileImageError::Lock { .. })
    ));
    drop(read_only);
    assert!(matches!(
        files::open_attachment(&held.0, AttachmentOptions::active(DiskAccess::ReadWrite)),
        Err(FileImageError::RawFormatRequired)
    ));
}

#[test]
fn append_handles_are_refused_before_positional_mutation() {
    let path = Temp::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    write::create(FileStore::new(path.create()), CreateOptions::new(capacity)).unwrap();
    let before = std::fs::read(&path.0).unwrap();
    let append = || {
        OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path.0)
            .unwrap()
    };

    assert!(matches!(
        files::from_file(&path.0, append(), DiskAccess::ReadWrite),
        Err(FileImageError::WritableHandle { source })
            if source.kind() == std::io::ErrorKind::InvalidInput
    ));
    let mut store = FileStore::new(append());
    assert!(store.resize(FileLength::from_bytes(512)).is_err());
    assert!(store.write_all_at(FileOffset::ZERO, &[0; 512]).is_err());
    assert_eq!(std::fs::read(&path.0).unwrap(), before);
}

#[test]
fn cloned_handles_cannot_bypass_an_attachment_lock() {
    let path = Temp::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let file = write::create(FileStore::new(path.create()), CreateOptions::new(capacity))
        .unwrap()
        .into_file();

    let first =
        files::from_file(&path.0, file.try_clone().unwrap(), DiskAccess::ReadWrite).unwrap();
    for access in [DiskAccess::ReadWrite, DiskAccess::ReadOnly] {
        assert!(matches!(
            files::from_file(&path.0, file.try_clone().unwrap(), access),
            Err(FileImageError::Lock { .. })
        ));
    }
    drop(first);

    let reader =
        files::from_file(&path.0, file.try_clone().unwrap(), DiskAccess::ReadOnly).unwrap();
    assert!(matches!(
        files::from_file(&path.0, file.try_clone().unwrap(), DiskAccess::ReadWrite),
        Err(FileImageError::Lock { .. })
    ));
    drop(reader);
    assert!(files::from_file(&path.0, file, DiskAccess::ReadWrite).is_ok());
}

#[test]
fn writing_a_headerless_file_requires_raw_opt_in() {
    let path = Temp::new();
    path.create().set_len(512).unwrap();

    assert_eq!(files::inspect(&path.0).unwrap().format(), DiskFormat::Raw);
    assert!(matches!(
        files::open(&path.0, DiskAccess::ReadOnly),
        Ok(FileImage::Raw(_))
    ));
    assert!(matches!(
        files::open(&path.0, DiskAccess::ReadWrite),
        Err(FileImageError::RawFormatRequired)
    ));
    for selection in [
        ImageSelection::Explicit(DiskFormat::Raw),
        ImageSelection::DetectWithRawFallback,
    ] {
        let FileImage::Raw(mut file) =
            files::open_as(&path.0, DiskAccess::ReadWrite, selection).unwrap()
        else {
            panic!("expected a raw disk");
        };
        file.write_all(&[0x74; 512]).unwrap();
    }
    assert_eq!(std::fs::read(&path.0).unwrap(), [0x74; 512]);
}

#[test]
fn a_locked_raw_handle_can_be_transferred_after_its_last_clone() {
    let path = Temp::new();
    path.create().set_len(512).unwrap();
    let selection = ImageSelection::Explicit(DiskFormat::Raw);
    let FileImage::Raw(file) = files::open_as(&path.0, DiskAccess::ReadWrite, selection).unwrap()
    else {
        panic!("expected a raw disk");
    };
    assert!(matches!(
        files::from_file_as(
            &path.0,
            file.try_clone().unwrap(),
            DiskAccess::ReadWrite,
            selection
        ),
        Err(FileImageError::Lock { .. })
    ));
    assert!(files::from_file_as(&path.0, file, DiskAccess::ReadWrite, selection).is_ok());
}

#[test]
fn hosted_replacement_preserves_live_and_unapproved_destinations() {
    use rusty_box_bximage::ExistingFilePolicy;

    let path = Temp::new();
    let capacity = |bytes| CreateOptions::new(GuestCapacity::from_bytes(bytes).unwrap());

    files::create_with(&path.0, capacity(4096), ExistingFilePolicy::Truncate).unwrap();
    let reader = files::open(&path.0, DiskAccess::ReadOnly).unwrap();
    assert!(matches!(
        files::create_with(&path.0, capacity(8192), ExistingFilePolicy::Truncate),
        Err(FileImageError::Lock { .. })
    ));
    assert!(matches!(
        files::create(&path.0, capacity(8192)),
        Err(FileImageError::Publish { source }) if source.kind() == std::io::ErrorKind::AlreadyExists
    ));
    drop(reader);

    assert_eq!(files::inspect(&path.0).unwrap().capacity().bytes(), 4096);
    files::create_with(&path.0, capacity(8192), ExistingFilePolicy::Truncate).unwrap();
    assert_eq!(files::inspect(&path.0).unwrap().capacity().bytes(), 8192);
}

#[test]
fn qcow_magic_never_falls_through_to_raw() {
    let path = Temp::new();
    let mut file = path.create();
    file.write_all(b"QFI\xfb\0\0\0\x81").unwrap();
    file.set_len(512).unwrap();
    drop(file);
    assert!(matches!(
        files::inspect(&path.0),
        Err(FileImageError::Inspect { .. })
    ));
}

#[cfg(feature = "qemu-interop")]
#[test]
fn qemu_relative_backing_and_aliases() {
    use rusty_box_bximage::files::GraphFault;

    let dir = Temp::new();
    std::fs::create_dir(&dir.0).unwrap();
    struct Directory(std::path::PathBuf);
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = Directory(dir.0.clone());
    let qemu_img = std::env::var_os("QEMU_IMG").unwrap_or_else(|| "qemu-img".into());
    let invoke = |args: &[&str]| {
        let output = std::process::Command::new(&qemu_img)
            .current_dir(&dir.0)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };

    let base = dir.0.join("base.raw");
    std::fs::write(&base, [0x74; 512]).unwrap();
    invoke(&[
        "create",
        "-f",
        "qcow2",
        "-F",
        "raw",
        "-b",
        "base.raw",
        "mid.qcow2",
        "8M",
    ]);
    invoke(&[
        "create",
        "-f",
        "qcow2",
        "-F",
        "qcow2",
        "-b",
        "mid.qcow2",
        "top.qcow2",
    ]);
    let top = dir.0.join("top.qcow2");
    let FileImage::Qcow2(mut disk) = files::open(&top, DiskAccess::ReadOnly).unwrap() else {
        panic!("expected QCOW2 format");
    };
    let mut buffer = [0; 1024];
    disk.read(GuestOffset::ZERO, &mut buffer).unwrap();
    assert_eq!(buffer[..512], [0x74; 512]);
    assert_eq!(buffer[512..], [0; 512]);
    assert!(matches!(
        files::open_as(
            &base,
            DiskAccess::ReadWrite,
            ImageSelection::Explicit(DiskFormat::Raw)
        ),
        Err(FileImageError::Lock { .. })
    ));
    drop(disk);
    assert!(matches!(
        files::open_as(
            &base,
            DiskAccess::ReadWrite,
            ImageSelection::Explicit(DiskFormat::Raw)
        ),
        Ok(FileImage::Raw(_))
    ));

    let mid = dir.0.join("mid.qcow2");
    let parent_before = std::fs::read(&mid).unwrap();
    let FileImage::Qcow2(mut disk) = files::open(&top, DiskAccess::ReadWrite).unwrap() else {
        panic!("expected a writable QCOW2 overlay");
    };
    disk.write(GuestOffset::from_bytes(129), &[0xC9; 271])
        .unwrap();
    disk.read(GuestOffset::ZERO, &mut buffer).unwrap();
    assert_eq!(buffer[..129], [0x74; 129]);
    assert_eq!(buffer[129..400], [0xC9; 271]);
    assert_eq!(buffer[400..512], [0x74; 112]);
    assert_eq!(buffer[512..], [0; 512]);
    assert!(matches!(
        files::open(&mid, DiskAccess::ReadWrite),
        Err(FileImageError::Lock { .. })
    ));
    disk.flush().unwrap();
    drop(disk);
    invoke(&["check", "top.qcow2"]);
    invoke(&["convert", "-O", "raw", "top.qcow2", "flattened.raw"]);
    let flattened = std::fs::read(dir.0.join("flattened.raw")).unwrap();
    assert_eq!(&flattened[..buffer.len()], &buffer);
    assert_eq!(std::fs::read(&mid).unwrap(), parent_before);
    assert_eq!(std::fs::read(&base).unwrap(), [0x74; 512]);

    std::fs::remove_file(&mid).unwrap();
    std::fs::hard_link(&top, &mid).unwrap();
    assert!(matches!(
        files::open(&top, DiskAccess::ReadOnly),
        Err(FileImageError::Graph(GraphFault::Alias { path })) if path == mid
    ));
}
