#![cfg(feature = "qemu-interop")]

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;
use std::process::Command;

use rusty_box_bximage::checkpoint::{ReadCheckpointState, StateLength, StateOffset};
use rusty_box_bximage::disk::{GuestCapacity, GuestOffset, ReadDisk, WriteDisk};
use rusty_box_bximage::files;
use rusty_box_bximage::qcow2::write::{
    AmendFault, CreateOptions, SnapshotCapture, WritableAuxiliary, WritableImage, WriteError,
    create,
};
use rusty_box_bximage::qcow2::{
    Auxiliary, ClusterBits, Header, NoCompression, QcowVersion, SnapshotId, SnapshotKey,
    SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds, ViewSize, VmClockNanos, VmStateOffset,
};
use rusty_box_bximage::storage::{FileLength, FileOffset, FileStore, ReadStore, WriteStore};

const CAPACITY: u64 = 8192;
const CLUSTER: usize = 512;
const OPAQUE_EXTENSION: [u8; 16] = *b"RUST\0\0\0\x08opaque!!";
const OPAQUE_SNAPSHOT: [u8; 8] = *b"unknown!";

fn qemu(folder: &Path, binary: &str, args: &[&str]) -> String {
    let variable = match binary {
        "qemu-img" => "QEMU_IMG",
        "qemu-io" => "QEMU_IO",
        _ => unreachable!(),
    };
    let output = Command::new(std::env::var_os(variable).unwrap_or_else(|| binary.into()))
        .current_dir(folder)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{binary} {args:?}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).unwrap()
}

fn store(path: &Path) -> FileStore {
    FileStore::new(
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap(),
    )
}

fn header(path: &Path) -> Header {
    Header::read(&mut FileStore::new(File::open(path).unwrap())).unwrap()
}

fn make_v2(path: &Path) -> FileStore {
    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    create(
        FileStore::new(file),
        CreateOptions::v2(
            GuestCapacity::from_bytes(CAPACITY).unwrap(),
            ClusterBits::from_encoded(9).unwrap(),
        ),
    )
    .unwrap()
}

struct RawBacking(FileStore);

impl Auxiliary for RawBacking {
    type Error = io::Error;

    fn backing_capacity(&self) -> Option<GuestCapacity> {
        Some(GuestCapacity::from_bytes(CAPACITY).unwrap())
    }

    fn external_length(&self) -> Option<FileLength> {
        None
    }

    fn read_backing(&mut self, at: GuestOffset, out: &mut [u8]) -> io::Result<()> {
        self.0
            .read_exact_at(FileOffset::from_bytes(at.bytes()), out)
    }

    fn read_external(&mut self, _at: FileOffset, _out: &mut [u8]) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl WritableAuxiliary<io::Error> for RawBacking {
    fn storage_error(error: io::Error) -> io::Error {
        error
    }
}

#[test]
fn upgrades_qemu_v2_backing_and_unknown_extension() {
    let directory = tempfile::tempdir().unwrap();
    let folder = directory.path();
    let backing_path = folder.join("base.raw");
    fs::write(&backing_path, vec![0x42; CAPACITY as usize]).unwrap();
    qemu(
        folder,
        "qemu-img",
        &[
            "create",
            "-f",
            "qcow2",
            "-o",
            "compat=0.10,cluster_size=512,backing_file=base.raw,backing_fmt=raw",
            "overlay.qcow2",
            "8192",
        ],
    );
    let path = folder.join("overlay.qcow2");
    let backing = header(&path).backing_name().unwrap();
    let backing_at = backing.offset().bytes() as usize;
    let mut cluster = [0; CLUSTER];
    let mut store = store(&path);
    store.read_exact_at(FileOffset::ZERO, &mut cluster).unwrap();
    let insert = backing_at - 8;
    let end = backing_at + backing.length().bytes() as usize;
    cluster.copy_within(insert..end, insert + OPAQUE_EXTENSION.len());
    cluster[insert..insert + OPAQUE_EXTENSION.len()].copy_from_slice(&OPAQUE_EXTENSION);
    cluster[8..16].copy_from_slice(&((backing_at + OPAQUE_EXTENSION.len()) as u64).to_be_bytes());
    store.write_all_at(FileOffset::ZERO, &cluster).unwrap();

    let mut disk = WritableImage::open_with_auxiliary(
        store,
        RawBacking(FileStore::new(File::open(&backing_path).unwrap())),
        NoCompression,
    )
    .unwrap();
    disk.upgrade_to_v3(&mut cluster).unwrap();
    let mut guest = [0; 512];
    disk.read(GuestOffset::ZERO, &mut guest).unwrap();
    assert_eq!(guest, [0x42; 512]);
    disk.write(GuestOffset::ZERO, &[0x35; 512]).unwrap();
    disk.flush().unwrap();
    let mut store = disk.into_store();
    let upgraded = Header::read(&mut store).unwrap();
    assert_eq!(upgraded.version(), QcowVersion::V3);
    assert_eq!(upgraded.refcount_width().bits(), 16);
    assert!(!upgraded.features().incompatible().dirty());
    store.read_exact_at(FileOffset::ZERO, &mut cluster).unwrap();
    assert!(cluster.windows(16).any(|window| window == OPAQUE_EXTENSION));
    drop(store);

    let info = qemu(
        folder,
        "qemu-img",
        &["info", "--output=json", "overlay.qcow2"],
    );
    assert!(info.contains("\"compat\": \"1.1\""), "{info}");
    assert!(
        info.contains("\"backing-filename-format\": \"raw\""),
        "{info}"
    );
    qemu(
        folder,
        "qemu-img",
        &["check", "-f", "qcow2", "overlay.qcow2"],
    );
    qemu(
        folder,
        "qemu-io",
        &[
            "-f",
            "qcow2",
            "-c",
            "read -P 0x35 0 512",
            "-c",
            "read -P 0x42 512 512",
            "overlay.qcow2",
        ],
    );
}

struct State(u8);

impl ReadCheckpointState for State {
    type Error = io::Error;

    fn state_length(&self) -> StateLength {
        StateLength::from_bytes(703)
    }

    fn read_checkpoint_state(&mut self, at: StateOffset, out: &mut [u8]) -> io::Result<()> {
        for (index, byte) in out.iter_mut().enumerate() {
            *byte = self.0.wrapping_add((at.bytes() + index as u64) as u8);
        }
        Ok(())
    }
}

#[test]
fn upgrades_legacy_snapshot_vmstate_and_capacity_like_qemu() {
    let directory = tempfile::tempdir().unwrap();
    let folder = directory.path();
    let path = folder.join("rust.qcow2");
    let mut disk = WritableImage::open(make_v2(&path)).unwrap();
    for (index, name) in [b"legacy32", b"legacy64", b"complete"]
        .into_iter()
        .enumerate()
    {
        disk.write(GuestOffset::ZERO, &[0x20 + index as u8; 512])
            .unwrap();
        let id = [b'1' + index as u8];
        let capture = SnapshotCapture::new(
            SnapshotId::new(&id).unwrap(),
            SnapshotName::new(name).unwrap(),
            SnapshotTime::new(UnixSeconds::new(19), SubsecondNanos::new(12).unwrap()),
            VmClockNanos::new(123),
        );
        disk.create_snapshot_with_state(capture, &mut State(index as u8), &mut [0; 71])
            .unwrap();
    }
    let mut store = disk.into_store();
    let directory = Header::read(&mut store).unwrap().snapshots_offset();
    let mut original = [0; CLUSTER];
    store.read_exact_at(directory, &mut original).unwrap();
    let mut patched = Vec::new();
    let mut next = 0usize;
    for (index, extra) in [0u32, 8, 32].into_iter().enumerate() {
        next = next.next_multiple_of(8);
        let mut fixed: [u8; 40] = original[next..next + 40].try_into().unwrap();
        let id_bytes = u16::from_be_bytes(fixed[12..14].try_into().unwrap()) as usize;
        let name_bytes = u16::from_be_bytes(fixed[14..16].try_into().unwrap()) as usize;
        let extra_start = next + 40;
        let names_start = extra_start + 24;
        let end = names_start + id_bytes + name_bytes;
        let old_size = patched.len().next_multiple_of(8);
        patched.resize(old_size, 0);
        fixed[36..40].copy_from_slice(&extra.to_be_bytes());
        if index == 1 {
            fixed[32..36].copy_from_slice(&131u32.to_be_bytes());
        }
        patched.extend_from_slice(&fixed);
        patched.extend_from_slice(&original[extra_start..extra_start + (extra as usize).min(24)]);
        if index == 2 {
            patched[old_size + 48..old_size + 56].copy_from_slice(&(CAPACITY * 2).to_be_bytes());
            patched.extend_from_slice(&OPAQUE_SNAPSHOT);
        }
        patched.extend_from_slice(&original[names_start..end]);
        next = end;
    }
    patched.resize(CLUSTER, 0);
    store.write_all_at(directory, &patched).unwrap();
    store.flush().unwrap();
    drop(store);

    let reference = folder.join("reference.qcow2");
    fs::copy(&path, &reference).unwrap();
    qemu(
        folder,
        "qemu-img",
        &[
            "amend",
            "-f",
            "qcow2",
            "-o",
            "compat=1.1",
            "reference.qcow2",
        ],
    );

    let mut disk = WritableImage::open(self::store(&path)).unwrap();
    disk.upgrade_to_v3(&mut [0; CLUSTER]).unwrap();
    disk.upgrade_to_v3(&mut []).unwrap();
    drop(disk);
    assert_ne!(header(&path).snapshots_offset(), directory);
    for image in [&path, &reference] {
        let upgraded = header(image);
        assert_eq!(upgraded.version(), QcowVersion::V3);
        assert!(!upgraded.features().incompatible().dirty());
        let image_name = image.file_name().unwrap().to_str().unwrap();
        qemu(folder, "qemu-img", &["check", "-f", "qcow2", image_name]);
        let listed = qemu(folder, "qemu-img", &["snapshot", "-l", image_name]);
        for (index, name) in ["legacy32", "legacy64", "complete"].into_iter().enumerate() {
            assert!(listed.contains(name), "{listed}");
            let key = SnapshotKey::Name(SnapshotName::new(name.as_bytes()).unwrap());
            let mut view = files::open_snapshot_reader(image, key, ViewSize::Saved).unwrap();
            let expected_capacity = if index == 2 { CAPACITY * 2 } else { CAPACITY };
            assert_eq!(view.capacity().bytes(), expected_capacity);
            assert_eq!(view.metadata().vm_state_length().bytes(), 703);
            assert!(view.metadata().extra_length().bytes() >= 16);
            let mut actual = [0; 703];
            view.read_vm_state(VmStateOffset::from_bytes(0), &mut actual)
                .unwrap();
            let mut expected = [0; 703];
            State(index as u8)
                .read_checkpoint_state(StateOffset::from_bytes(0), &mut expected)
                .unwrap();
            assert!(actual == expected);
            let mut guest = [0; 512];
            view.read(GuestOffset::ZERO, &mut guest).unwrap();
            assert_eq!(guest, [0x20 + index as u8; 512]);
        }
        let contents = fs::read(image).unwrap();
        let start = upgraded.snapshots_offset().bytes() as usize;
        let end = (start + CLUSTER).min(contents.len());
        assert!(
            contents[start..end]
                .windows(8)
                .any(|bytes| bytes == OPAQUE_SNAPSHOT)
        );
    }
    qemu(
        folder,
        "qemu-img",
        &["snapshot", "-a", "legacy32", "rust.qcow2"],
    );
    qemu(
        folder,
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 0x20 0 512", "rust.qcow2"],
    );
    qemu(folder, "qemu-img", &["check", "-f", "qcow2", "rust.qcow2"]);
}

#[test]
fn upgrades_when_only_the_minimum_v3_header_fits() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("compact-header.qcow2");
    let mut store = make_v2(&path);
    let mut extension = [0x6A; 400];
    extension[..4].copy_from_slice(&OPAQUE_EXTENSION[..4]);
    extension[4..8].copy_from_slice(&392u32.to_be_bytes());
    store
        .write_all_at(FileOffset::from_bytes(72), &extension)
        .unwrap();

    let mut disk = WritableImage::open(store).unwrap();
    let mut cluster = [0; CLUSTER];
    disk.upgrade_to_v3(&mut cluster).unwrap();
    disk.into_store()
        .read_exact_at(FileOffset::ZERO, &mut cluster)
        .unwrap();
    assert_eq!(&cluster[100..104], &104u32.to_be_bytes());
    assert_eq!(&cluster[104..504], &extension);
    assert_eq!(&cluster[504..], &[0; 8]);
    qemu(
        directory.path(),
        "qemu-img",
        &["check", "-f", "qcow2", "compact-header.qcow2"],
    );
}

#[test]
fn upgrade_preflight_does_not_change_storage() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("full-header.qcow2");
    let mut store = make_v2(&path);
    let mut extension = [0x6A; 424];
    extension[..4].copy_from_slice(&OPAQUE_EXTENSION[..4]);
    extension[4..8].copy_from_slice(&416u32.to_be_bytes());
    store
        .write_all_at(FileOffset::from_bytes(72), &extension)
        .unwrap();
    let before = fs::read(&path).unwrap();
    let mut disk = WritableImage::open(store).unwrap();
    assert!(matches!(
        disk.upgrade_to_v3(&mut [0; CLUSTER - 1]),
        Err(WriteError::Amend(AmendFault::VersionWorkspace { .. })),
    ));
    assert!(matches!(
        disk.upgrade_to_v3(&mut [0; CLUSTER]),
        Err(WriteError::Amend(AmendFault::VersionHeaderSpace { .. })),
    ));
    assert!(fs::read(path).unwrap() == before);
}
