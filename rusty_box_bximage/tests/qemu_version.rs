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
    Auxiliary, ClusterBits, CompressionKind, ExtendedClusterBits, Header, Image, Layout,
    NoCompression, QcowVersion, RefcountWidth, SnapshotId, SnapshotKey, SnapshotName, SnapshotTime,
    SubsecondNanos, UnixSeconds, ViewSize, VmClockNanos, VmStateOffset,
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
    let mut disk = WritableImage::open_with_auxiliary(
        self::store(&path),
        RawBacking(FileStore::new(File::open(&backing_path).unwrap())),
        NoCompression,
    )
    .unwrap();
    disk.downgrade_to_v2(&mut cluster).unwrap();
    disk.write(GuestOffset::from_bytes(1024), &[0x71; 512])
        .unwrap();
    disk.flush().unwrap();
    let mut store = disk.into_store();
    assert_eq!(Header::read(&mut store).unwrap().version(), QcowVersion::V2);
    store.read_exact_at(FileOffset::ZERO, &mut cluster).unwrap();
    assert!(cluster.windows(16).any(|window| window == OPAQUE_EXTENSION));
    drop(store);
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
            "read -P 0x71 1024 512",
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
    let before_downgrade = fs::read(&path).unwrap();
    assert!(matches!(
        disk.downgrade_to_v2(&mut [0; CLUSTER]),
        Err(WriteError::Amend(AmendFault::DowngradeSnapshot { .. })),
    ));
    assert!(fs::read(&path).unwrap() == before_downgrade);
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

const QCOW_OFFSET: u64 = 0x00FF_FFFF_FFFF_FE00;

fn read_word(store: &mut FileStore, at: u64) -> u64 {
    let mut word = [0; 8];
    store
        .read_exact_at(FileOffset::from_bytes(at), &mut word)
        .unwrap();
    u64::from_be_bytes(word)
}

fn downgrade_backed(path: &Path, backing_path: &Path) {
    let mut disk = WritableImage::open_with_auxiliary(
        store(path),
        RawBacking(FileStore::new(File::open(backing_path).unwrap())),
        NoCompression,
    )
    .unwrap();
    disk.downgrade_to_v2(&mut [0; CLUSTER]).unwrap();
    disk.downgrade_to_v2(&mut []).unwrap();
}

#[test]
fn downgrades_backed_and_unbacked_shared_zero_mappings_like_qemu() {
    for backed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path();
        let backing = folder.join("base.raw");
        fs::write(&backing, vec![0x46; CAPACITY as usize]).unwrap();
        let options = if backed {
            "cluster_size=512,lazy_refcounts=on,backing_file=base.raw,backing_fmt=raw"
        } else {
            "cluster_size=512,lazy_refcounts=on"
        };
        qemu(
            folder,
            "qemu-img",
            &["create", "-f", "qcow2", "-o", options, "rust.qcow2", "8192"],
        );
        qemu(
            folder,
            "qemu-io",
            &[
                "-f",
                "qcow2",
                "-c",
                "write -z 0 512",
                "-c",
                "write -P 0x75 512 512",
                "rust.qcow2",
            ],
        );
        qemu(
            folder,
            "qemu-img",
            &["snapshot", "-c", "saved", "rust.qcow2"],
        );
        let path = folder.join("rust.qcow2");
        let before = header(&path);
        let mut original = store(&path);
        let l2 = read_word(&mut original, before.active_l1().offset().bytes()) & QCOW_OFFSET;
        assert_eq!(read_word(&mut original, l2), 1);
        // Give the shared L2 both an unallocated zero and an allocated zero.
        // The latter still contains nonzero physical bytes before downgrade.
        let word = read_word(&mut original, l2 + 8);
        assert_ne!(word & QCOW_OFFSET, 0);
        original
            .write_all_at(FileOffset::from_bytes(l2 + 8), &(word | 1).to_be_bytes())
            .unwrap();
        original.flush().unwrap();
        drop(original);
        fs::copy(&path, folder.join("reference.qcow2")).unwrap();
        qemu(
            folder,
            "qemu-img",
            &[
                "amend",
                "-f",
                "qcow2",
                "-o",
                "compat=0.10",
                "reference.qcow2",
            ],
        );
        if backed {
            downgrade_backed(&path, &backing);
        } else {
            WritableImage::open(store(&path))
                .unwrap()
                .downgrade_to_v2(&mut [0; CLUSTER])
                .unwrap();
        }
        let after = header(&path);
        assert_eq!(after.version(), QcowVersion::V2);
        assert!(!after.features().compatible().lazy_refcounts());
        assert_eq!(after.backing_name().is_some(), backed);
        let mut output = store(&path);
        let converted_zero = read_word(&mut output, l2);
        assert_eq!(converted_zero & 1, 0);
        assert_eq!(converted_zero != 0, backed);
        assert_eq!(
            read_word(&mut output, l2 + 8) & QCOW_OFFSET,
            word & QCOW_OFFSET
        );
        drop(output);

        for image in ["rust.qcow2", "reference.qcow2"] {
            qemu(folder, "qemu-img", &["check", "-f", "qcow2", image]);
        }
        qemu(
            folder,
            "qemu-img",
            &["compare", "rust.qcow2", "reference.qcow2"],
        );
        for image in ["rust.qcow2", "reference.qcow2"] {
            qemu(folder, "qemu-img", &["snapshot", "-a", "saved", image]);
            qemu(folder, "qemu-img", &["check", "-f", "qcow2", image]);
        }
        qemu(
            folder,
            "qemu-img",
            &["compare", "rust.qcow2", "reference.qcow2"],
        );
    }
}

#[test]
fn downgrading_allocated_zeros_preserves_shared_payload_in_another_root() {
    let directory = tempfile::tempdir().unwrap();
    let folder = directory.path();
    let backing = folder.join("base.raw");
    fs::write(&backing, vec![0x45; CAPACITY as usize]).unwrap();
    qemu(
        folder,
        "qemu-img",
        &[
            "create",
            "-f",
            "qcow2",
            "-o",
            "cluster_size=512,backing_file=base.raw,backing_fmt=raw",
            "disk.qcow2",
            "8192",
        ],
    );
    qemu(
        folder,
        "qemu-io",
        &["-f", "qcow2", "-c", "write -P 0x72 512 512", "disk.qcow2"],
    );
    qemu(
        folder,
        "qemu-img",
        &["snapshot", "-c", "ordinary", "disk.qcow2"],
    );
    qemu(
        folder,
        "qemu-io",
        &["-f", "qcow2", "-c", "write -P 0x23 1024 512", "disk.qcow2"],
    );
    let path = folder.join("disk.qcow2");
    let saved = files::list_snapshots(&path).unwrap()[0].metadata();
    let active = header(&path).active_l1().offset().bytes();
    let mut original = store(&path);
    let old_l2 = read_word(&mut original, saved.generation().root.bytes()) & QCOW_OFFSET;
    let current_l2 = read_word(&mut original, active) & QCOW_OFFSET;
    assert_ne!(old_l2, current_l2);
    let old = read_word(&mut original, old_l2 + 8);
    let current = read_word(&mut original, current_l2 + 8);
    assert_eq!(old & QCOW_OFFSET, current & QCOW_OFFSET);
    original
        .write_all_at(
            FileOffset::from_bytes(current_l2 + 8),
            &(current | 1).to_be_bytes(),
        )
        .unwrap();
    original.flush().unwrap();
    drop(original);
    qemu(
        folder,
        "qemu-img",
        &["snapshot", "-c", "zero", "disk.qcow2"],
    );
    qemu(folder, "qemu-img", &["check", "-f", "qcow2", "disk.qcow2"]);

    downgrade_backed(&path, &backing);
    qemu(folder, "qemu-img", &["check", "-f", "qcow2", "disk.qcow2"]);
    for (name, expected) in [("ordinary", 0x72), ("zero", 0)] {
        let key = SnapshotKey::Name(SnapshotName::new(name.as_bytes()).unwrap());
        let mut snapshot = files::open_snapshot_reader(&path, key, ViewSize::Saved).unwrap();
        let mut bytes = [0; CLUSTER];
        snapshot
            .read(GuestOffset::from_bytes(512), &mut bytes)
            .unwrap();
        assert_eq!(bytes, [expected; CLUSTER]);
    }
}

#[test]
fn downgrade_keeps_vmstate_and_retires_dirty_bitmap_storage() {
    let directory = tempfile::tempdir().unwrap();
    let folder = directory.path();
    let path = folder.join("disk.qcow2");
    qemu(
        folder,
        "qemu-img",
        &[
            "create",
            "-f",
            "qcow2",
            "-o",
            "cluster_size=512",
            "disk.qcow2",
            "8192",
        ],
    );
    qemu(
        folder,
        "qemu-img",
        &["bitmap", "--add", "-g", "512", "disk.qcow2", "track"],
    );
    let mut disk = WritableImage::open(store(&path)).unwrap();
    disk.write(GuestOffset::ZERO, &[0x36; CLUSTER]).unwrap();
    disk.create_snapshot_with_state(
        SnapshotCapture::new(
            SnapshotId::new(b"1").unwrap(),
            SnapshotName::new(b"saved").unwrap(),
            SnapshotTime::new(UnixSeconds::new(19), SubsecondNanos::new(12).unwrap()),
            VmClockNanos::new(123),
        ),
        &mut State(0x43),
        &mut [0; 71],
    )
    .unwrap();
    // V3's 64-bit state length is authoritative even when the legacy field
    // was left at zero. The downgrade must populate the v2 field.
    let mut original = disk.into_store();
    let directory = Header::read(&mut original).unwrap().snapshots_offset();
    original
        .write_all_at(FileOffset::from_bytes(directory.bytes() + 32), &[0; 4])
        .unwrap();
    original.flush().unwrap();
    drop(original);

    WritableImage::open(store(&path))
        .unwrap()
        .downgrade_to_v2(&mut [0; CLUSTER])
        .unwrap();
    let upgraded = header(&path);
    assert_eq!(upgraded.version(), QcowVersion::V2);
    assert!(upgraded.bitmap_directory().is_none());
    let mut output = store(&path);
    let mut legacy_state = [0; 4];
    output
        .read_exact_at(
            FileOffset::from_bytes(directory.bytes() + 32),
            &mut legacy_state,
        )
        .unwrap();
    assert_eq!(u32::from_be_bytes(legacy_state), 703);
    drop(output);
    qemu(folder, "qemu-img", &["check", "-f", "qcow2", "disk.qcow2"]);
    let key = SnapshotKey::Name(SnapshotName::new(b"saved").unwrap());
    let mut snapshot = files::open_snapshot_reader(&path, key, ViewSize::Saved).unwrap();
    let mut current = [0; 703];
    snapshot
        .read_vm_state(VmStateOffset::from_bytes(0), &mut current)
        .unwrap();
    let mut expected = [0; 703];
    State(0x43)
        .read_checkpoint_state(StateOffset::from_bytes(0), &mut expected)
        .unwrap();
    assert!(current == expected);
}

#[test]
fn downgrade_allows_unused_zstd_and_rejects_actual_zstd_clusters() {
    let directory = tempfile::tempdir().unwrap();
    let folder = directory.path();
    qemu(
        folder,
        "qemu-img",
        &[
            "create",
            "-f",
            "qcow2",
            "-o",
            "cluster_size=512,compression_type=zstd",
            "unused.qcow2",
            "8192",
        ],
    );
    let unused = folder.join("unused.qcow2");
    WritableImage::open(store(&unused))
        .unwrap()
        .downgrade_to_v2(&mut [0; CLUSTER])
        .unwrap();
    assert_eq!(header(&unused).compression(), CompressionKind::Deflate);
    qemu(
        folder,
        "qemu-img",
        &["check", "-f", "qcow2", "unused.qcow2"],
    );

    fs::write(folder.join("input.raw"), [0x39; CLUSTER]).unwrap();
    qemu(
        folder,
        "qemu-img",
        &[
            "convert",
            "-f",
            "raw",
            "-O",
            "qcow2",
            "-c",
            "-o",
            "cluster_size=512,compression_type=zstd",
            "input.raw",
            "compressed.qcow2",
        ],
    );
    let compressed = folder.join("compressed.qcow2");
    qemu(
        folder,
        "qemu-img",
        &["snapshot", "-c", "compressed", "compressed.qcow2"],
    );
    qemu(
        folder,
        "qemu-io",
        &[
            "-f",
            "qcow2",
            "-c",
            "write -P 0x71 0 512",
            "compressed.qcow2",
        ],
    );
    let active = header(&compressed).active_l1().offset().bytes();
    let mut contents = store(&compressed);
    let l2 = read_word(&mut contents, active) & QCOW_OFFSET;
    assert_eq!(read_word(&mut contents, l2) & (1u64 << 62), 0);
    drop(contents);
    let before = fs::read(&compressed).unwrap();
    let mut disk = WritableImage::open(store(&compressed)).unwrap();
    assert!(matches!(
        disk.downgrade_to_v2(&mut [0; CLUSTER]),
        Err(WriteError::Amend(AmendFault::DowngradeZstandard { .. })),
    ));
    assert!(fs::read(compressed).unwrap() == before);
}

#[test]
fn downgrade_preflight_rejects_extended_l2_and_other_refcount_widths() {
    let directory = tempfile::tempdir().unwrap();
    let folder = directory.path();
    let capacity = GuestCapacity::from_bytes(CAPACITY).unwrap();
    let bits = ClusterBits::from_encoded(14).unwrap();
    for (name, layout, width, fault) in [
        (
            "extended",
            Layout::Extended(ExtendedClusterBits::new(bits).unwrap()),
            RefcountWidth::Sixteen,
            AmendFault::DowngradeExtendedL2,
        ),
        (
            "refcounts",
            Layout::Standard(bits),
            RefcountWidth::ThirtyTwo,
            AmendFault::RefcountWidthNeedsVersion3 {
                requested: RefcountWidth::ThirtyTwo,
            },
        ),
    ] {
        let path = folder.join(name);
        File::create(&path).unwrap();
        let image = create(store(&path), CreateOptions::v3(capacity, layout, width)).unwrap();
        let before = fs::read(&path).unwrap();
        let mut disk = WritableImage::open(image).unwrap();
        let mut scratch = vec![0; bits.size().bytes() as usize];
        assert!(matches!(
            disk.downgrade_to_v2(&mut scratch),
            Err(WriteError::Amend(error)) if error == fault,
        ));
        assert!(fs::read(path).unwrap() == before);
    }
}

struct CutStore {
    pending: Vec<u8>,
    durable: Vec<u8>,
    remaining: usize,
}

impl CutStore {
    fn new(contents: Vec<u8>, remaining: usize) -> Self {
        Self {
            pending: contents.clone(),
            durable: contents,
            remaining,
        }
    }

    fn proceed(&mut self) -> io::Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or(io::ErrorKind::Interrupted)?;
        Ok(())
    }
}

impl ReadStore for CutStore {
    type Error = io::Error;

    fn length(&self) -> io::Result<FileLength> {
        Ok(FileLength::from_bytes(self.pending.len() as u64))
    }

    fn read_exact_at(&mut self, offset: FileOffset, out: &mut [u8]) -> io::Result<()> {
        let at = offset.bytes() as usize;
        out.copy_from_slice(
            self.pending
                .get(at..at + out.len())
                .ok_or(io::ErrorKind::UnexpectedEof)?,
        );
        Ok(())
    }
}

impl WriteStore for CutStore {
    fn write_all_at(&mut self, offset: FileOffset, data: &[u8]) -> io::Result<()> {
        let at = offset.bytes() as usize;
        match self.proceed() {
            Ok(()) => self.pending[at..at + data.len()].copy_from_slice(data),
            Err(error) => {
                // A failed update can leave the first half of a write on
                // persistent storage, even without the next barrier.
                let half = data.len() / 2;
                let end = at + half;
                self.durable.resize(self.durable.len().max(end), 0);
                self.durable[at..end].copy_from_slice(&data[..half]);
                return Err(error);
            }
        }
        Ok(())
    }

    fn resize(&mut self, length: FileLength) -> io::Result<()> {
        self.proceed()?;
        self.pending.resize(length.bytes() as usize, 0);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.proceed()?;
        self.durable.clone_from(&self.pending);
        Ok(())
    }
}

#[test]
fn interrupted_downgrade_preserves_active_and_saved_bytes() {
    let workspace = tempfile::tempdir().unwrap();
    let folder = workspace.path();
    let backing = folder.join("base.raw");
    fs::write(&backing, vec![0x46; CAPACITY as usize]).unwrap();
    qemu(
        folder,
        "qemu-img",
        &[
            "create",
            "-f",
            "qcow2",
            "-o",
            "cluster_size=512,backing_file=base.raw,backing_fmt=raw",
            "disk.qcow2",
            "8192",
        ],
    );
    qemu(
        folder,
        "qemu-io",
        &["-f", "qcow2", "-c", "write -P 0x85 0 512", "disk.qcow2"],
    );
    qemu(
        folder,
        "qemu-img",
        &["snapshot", "-c", "ordinary", "disk.qcow2"],
    );
    qemu(
        folder,
        "qemu-io",
        &["-f", "qcow2", "-c", "write -z 0 512", "disk.qcow2"],
    );
    qemu(
        folder,
        "qemu-img",
        &["snapshot", "-c", "zeros", "disk.qcow2"],
    );

    let baseline = fs::read(folder.join("disk.qcow2")).unwrap();
    let raw = || RawBacking(FileStore::new(File::open(&backing).unwrap()));
    let mut dirty_v3 = false;
    let mut published_v2 = false;
    for cut in 0..96 {
        let mut disk = WritableImage::open_with_auxiliary(
            CutStore::new(baseline.clone(), cut),
            raw(),
            NoCompression,
        )
        .unwrap();
        let result = disk.downgrade_to_v2(&mut [0; CLUSTER]);
        if result.is_err() {
            assert!(matches!(disk.flush(), Err(WriteError::WriterNeedsRecovery)));
        }
        let bytes = disk.into_store().durable;
        let mut reader = Image::open_with(CutStore::new(bytes.clone(), usize::MAX), raw()).unwrap();
        let mut sector = [0; CLUSTER];
        reader.read(GuestOffset::ZERO, &mut sector).unwrap();
        assert_eq!(sector, [0; CLUSTER], "cut {cut}");
        for (name, pattern) in [("ordinary", 0x85), ("zeros", 0)] {
            let key = SnapshotKey::Name(SnapshotName::new(name.as_bytes()).unwrap());
            let mut view = reader.snapshot_view(key, ViewSize::Saved).unwrap();
            view.read(GuestOffset::ZERO, &mut sector).unwrap();
            assert_eq!(sector, [pattern; CLUSTER], "snapshot {name} at cut {cut}");
        }
        let header = reader.header();
        if result.is_ok() {
            assert_eq!(header.version(), QcowVersion::V2);
            assert!(dirty_v3 && published_v2);
            return;
        }
        if header.features().incompatible().dirty() {
            dirty_v3 = true;
            assert!(matches!(
                WritableImage::open_with_auxiliary(
                    CutStore::new(bytes, usize::MAX),
                    raw(),
                    NoCompression
                ),
                Err(WriteError::Profile(
                    rusty_box_bximage::qcow2::write::WritableProfileFault::NeedsRepair
                )),
            ));
        }
        published_v2 |= header.version() == QcowVersion::V2;
    }
    panic!("downgrade did not complete after crossing the failure cuts");
}
