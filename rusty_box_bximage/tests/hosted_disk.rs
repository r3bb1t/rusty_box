#![cfg(all(feature = "std", target_os = "linux"))]

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};

use rusty_box_bximage::disk::{DiskAccess, GuestCapacity, GuestOffset, ReadDisk};
use rusty_box_bximage::files::{self, DiskFormat, FileImage, FileImageError};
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
        files::open(&base, DiskAccess::ReadWrite),
        Err(FileImageError::Lock { .. })
    ));
    drop(disk);
    assert!(matches!(
        files::open(&base, DiskAccess::ReadWrite),
        Ok(FileImage::Raw(_))
    ));

    let mid = dir.0.join("mid.qcow2");
    std::fs::remove_file(&mid).unwrap();
    std::fs::hard_link(&top, &mid).unwrap();
    assert!(matches!(
        files::open(&top, DiskAccess::ReadOnly),
        Err(FileImageError::Graph(GraphFault::Alias { path })) if path == mid
    ));
}
