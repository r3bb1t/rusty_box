//! Run ignored tests with the pinned QEMU binaries on PATH, or set QEMU_IMG
//! and QEMU_IO to their absolute paths.

#![cfg(feature = "qemu-interop")]

#[path = "support/qemu_savevm.rs"]
mod qemu_savevm;

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{env, fs};

use rusty_box_bximage::disk::{GuestOffset, ReadDisk};
use rusty_box_bximage::qcow2::{
    Auxiliary, CompressionWorkspace, DataFile, DeflateState, Image, Layout, QcowVersion,
    SnapshotKey, SnapshotName, ViewSize,
};
use rusty_box_bximage::storage::{FileLength, FileOffset, ReadStore, SliceError, SliceStore};

struct Qemu(PathBuf);

impl Qemu {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = env::temp_dir().join(format!(
            "rusty-box-qcow2-read-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn image(&self, args: &[&str]) {
        self.run("QEMU_IMG", "qemu-img", args);
    }

    fn io(&self, args: &[&str]) {
        self.run("QEMU_IO", "qemu-io", args);
    }

    fn run(&self, key: &str, fallback: &str, args: &[&str]) {
        let output = Command::new(env::var_os(key).unwrap_or_else(|| fallback.into()))
            .current_dir(&self.0)
            .args(args)
            .output()
            .unwrap_or_else(|err| panic!("run {fallback} {args:?}: {err}"));
        assert!(
            output.status.success(),
            "{fallback} {args:?}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    fn bytes(&self, name: &str) -> Vec<u8> {
        fs::read(self.0.join(name)).unwrap()
    }
}

impl Drop for Qemu {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn relocates_qemu_disk_with_internal_snapshot_and_relative_backing() {
    use rusty_box_bximage::files::{self, DiskMoveError, GraphEdge, ImageSelection};

    let qemu = Qemu::new();
    for folder in ["original", "moved", "other/deep"] {
        fs::create_dir_all(qemu.0.join(folder)).unwrap();
    }
    let backing = qemu.0.join("base.raw");
    fs::write(&backing, [0x33; 4096]).unwrap();
    fs::write(qemu.0.join("other/base.raw"), [0x44; 4096]).unwrap();
    let source = qemu.0.join("original/child.qcow2");
    qemu.image(&[
        "create",
        "-f",
        "qcow2",
        "-F",
        "raw",
        "-b",
        "../base.raw",
        "original/child.qcow2",
    ]);
    qemu.io(&[
        "-f",
        "qcow2",
        "-c",
        "write -P 90 512 512",
        "original/child.qcow2",
    ]);
    qemu.image(&["snapshot", "-c", "saved", "original/child.qcow2"]);
    qemu.io(&[
        "-f",
        "qcow2",
        "-c",
        "write -P 107 512 512",
        "original/child.qcow2",
    ]);
    assert!(files::disk_uses_file(&source, ImageSelection::Detect, &backing).unwrap());
    let report = files::inspect_snapshots(&source).unwrap();
    assert_eq!(report.capacity.bytes(), 4096);
    assert_eq!(report.snapshots[0].name().bytes(), b"saved");
    assert_eq!(report.files.len(), 2);
    assert_eq!(report.files[0].path(), source);
    assert_eq!(report.files[0].edge(), None);
    assert_eq!(report.files[1].edge(), Some(GraphEdge::Backing));
    assert_eq!(
        report.files[1].path().canonicalize().unwrap(),
        backing.canonicalize().unwrap()
    );
    assert_eq!(report.files[1].length().bytes(), 4096);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            report.files[1].allocated().unwrap().bytes(),
            backing.metadata().unwrap().blocks() * 512
        );
    }

    let wrong = qemu.0.join("other/deep/child.qcow2");
    assert!(matches!(
        files::stage_disk_move(&source, &wrong, ImageSelection::Detect),
        Err(DiskMoveError::DependenciesChanged)
    ));
    assert!(source.exists());
    assert!(!wrong.exists());

    let destination = qemu.0.join("moved/child.qcow2");
    let staged = files::stage_disk_move(&source, &destination, ImageSelection::Detect).unwrap();
    assert!(source.exists());
    assert_eq!(fs::read(&source).unwrap(), fs::read(&destination).unwrap());
    staged.finish().unwrap();
    assert!(!source.exists());
    qemu.image(&["check", "moved/child.qcow2"]);
    qemu.io(&[
        "-f",
        "qcow2",
        "-c",
        "read -P 107 512 512",
        "moved/child.qcow2",
    ]);
    let key = SnapshotKey::Name(SnapshotName::new(b"saved").unwrap());
    let mut snapshot = files::open_snapshot(&destination, key).unwrap();
    let mut sector = [0; 512];
    snapshot
        .read(GuestOffset::from_bytes(512), &mut sector)
        .unwrap();
    assert_eq!(sector, [90; 512]);
}

#[test]
fn relocates_qemu_external_data_only_when_it_still_resolves_to_the_same_file() {
    use rusty_box_bximage::files::{self, DiskMoveError, ImageSelection};

    let qemu = Qemu::new();
    qemu.image(&[
        "create",
        "-f",
        "qcow2",
        "-o",
        "data_file=external.raw,data_file_raw=on",
        "external.qcow2",
        "8M",
    ]);
    qemu.io(&["-f", "qcow2", "-c", "write -P 67 0 512", "external.qcow2"]);
    fs::create_dir(qemu.0.join("other")).unwrap();
    fs::copy(
        qemu.0.join("external.raw"),
        qemu.0.join("other/external.raw"),
    )
    .unwrap();

    let source = qemu.0.join("external.qcow2");
    let wrong = qemu.0.join("other/external.qcow2");
    assert!(matches!(
        files::stage_disk_move(&source, &wrong, ImageSelection::Detect),
        Err(DiskMoveError::DependenciesChanged)
    ));
    assert!(!wrong.exists());

    let destination = qemu.0.join("renamed.qcow2");
    files::stage_disk_move(&source, &destination, ImageSelection::Detect)
        .unwrap()
        .finish()
        .unwrap();
    qemu.image(&["check", "renamed.qcow2"]);
    qemu.io(&["-f", "qcow2", "-c", "read -P 67 0 512", "renamed.qcow2"]);
}

#[test]
fn standard_reads_and_snapshot_selection() {
    let qemu = Qemu::new();

    for (compat, version) in [("0.10", QcowVersion::V2), ("1.1", QcowVersion::V3)] {
        let options = format!("compat={compat},cluster_size=512");
        qemu.image(&["create", "-f", "qcow2", "-o", &options, "main.qcow2", "8M"]);
        qemu.io(&["-f", "qcow2", "-c", "write -P 90 32256 1536", "main.qcow2"]);
        qemu.image(&["snapshot", "-c", "before", "main.qcow2"]);
        qemu.io(&["-f", "qcow2", "-c", "write -P 107 32768 512", "main.qcow2"]);
        qemu.image(&["check", "main.qcow2"]);

        let bytes = qemu.bytes("main.qcow2");
        let mut image = Image::open(SliceStore::new(&bytes)).unwrap();
        assert_eq!(image.header().version(), version);
        assert!(matches!(image.header().layout(), Layout::Standard(_)));
        assert_eq!(image.capacity().bytes(), 8 * 1024 * 1024);

        let mut data = [0; 1536];
        image
            .read(GuestOffset::from_bytes(32256), &mut data)
            .unwrap();
        assert_eq!(data[..512], [90; 512]);
        assert_eq!(data[512..1024], [107; 512]);
        assert_eq!(data[1024..], [90; 512]);

        let key = SnapshotKey::Name(SnapshotName::new(b"before").unwrap());
        let mut inactive = image.snapshot_view(key, ViewSize::Saved).unwrap();
        inactive
            .read(GuestOffset::from_bytes(32256), &mut data)
            .unwrap();
        assert_eq!(data, [90; 1536]);

        let mut hosted =
            rusty_box_bximage::files::open_snapshot(&qemu.0.join("main.qcow2"), key).unwrap();
        hosted
            .read(GuestOffset::from_bytes(32256), &mut data)
            .unwrap();
        assert_eq!(data, [90; 1536]);
        drop(hosted);

        fs::remove_file(qemu.0.join("main.qcow2")).unwrap();
    }
}

struct BoundMedia<'a> {
    parent: Option<&'a [u8]>,
    external: Option<&'a [u8]>,
}

impl Auxiliary for BoundMedia<'_> {
    type Error = SliceError;

    fn backing_capacity(&self) -> Option<rusty_box_bximage::disk::GuestCapacity> {
        self.parent.map(|bytes| {
            rusty_box_bximage::disk::GuestCapacity::from_bytes(bytes.len() as u64).unwrap()
        })
    }

    fn external_length(&self) -> Option<FileLength> {
        self.external
            .map(|bytes| FileLength::from_bytes(bytes.len() as u64))
    }

    fn read_backing(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        SliceStore::new(self.parent.unwrap()).read_exact_at(FileOffset::from_bytes(at.bytes()), out)
    }

    fn read_external(&mut self, at: FileOffset, out: &mut [u8]) -> Result<(), Self::Error> {
        SliceStore::new(self.external.unwrap()).read_exact_at(at, out)
    }
}

#[test]
fn extended_zero_masks_parent_and_preserves_partial_subclusters() {
    let qemu = Qemu::new();
    fs::write(qemu.0.join("parent.raw"), [0x11; 16384]).unwrap();

    qemu.image(&[
        "create",
        "-f",
        "qcow2",
        "-F",
        "raw",
        "-b",
        "parent.raw",
        "-o",
        "extended_l2=on,cluster_size=65536,lazy_refcounts=on",
        "ext.qcow2",
        "8M",
    ]);
    qemu.io(&[
        "-f",
        "qcow2",
        "-c",
        "write -z 2048 2048",
        "-c",
        "write -P 51 4608 512",
        "ext.qcow2",
    ]);
    qemu.image(&["check", "ext.qcow2"]);

    let bytes = qemu.bytes("ext.qcow2");
    let parent = qemu.bytes("parent.raw");
    let mut image = Image::open_with(
        SliceStore::new(&bytes),
        BoundMedia {
            parent: Some(&parent),
            external: None,
        },
    )
    .unwrap();

    let mut actual = [0; 6144];
    image.read(GuestOffset::ZERO, &mut actual).unwrap();
    assert_eq!(actual[..2048], [0x11; 2048]);
    assert_eq!(actual[2048..4096], [0; 2048]);
    assert_eq!(actual[4096..4608], [0x11; 512]);
    assert_eq!(actual[4608..5120], [0x33; 512]);
    assert_eq!(actual[5120..], [0x11; 1024]);
    image
        .read(GuestOffset::from_bytes(16000), &mut actual)
        .unwrap();
    assert_eq!(actual[..384], [0x11; 384]);
    assert_eq!(actual[384..], [0; 5760]);
}

#[test]
fn external_data_physical_offset_zero() {
    let qemu = Qemu::new();
    qemu.image(&[
        "create",
        "-f",
        "qcow2",
        "-o",
        "data_file=external.raw,data_file_raw=on",
        "external.qcow2",
        "8M",
    ]);
    qemu.io(&["-f", "qcow2", "-c", "write -P 67 0 512", "external.qcow2"]);
    qemu.image(&["check", "external.qcow2"]);
    let bytes = qemu.bytes("external.qcow2");
    let external = qemu.bytes("external.raw");

    let mut image = Image::open_with(
        SliceStore::new(&bytes),
        BoundMedia {
            parent: None,
            external: Some(&external),
        },
    )
    .unwrap();
    assert!(matches!(image.header().data_file(), DataFile::Raw));

    let mut actual = [0; 513];
    image.read(GuestOffset::ZERO, &mut actual).unwrap();
    assert_eq!(actual[..512], [67; 512]);
    assert_eq!(actual[512], 0);
}

#[test]
fn stages_a_sparse_rebase_against_a_different_parent() {
    use rusty_box_bximage::files::{
        self, DiskFormat, FileConvertError, FileRebaseError, ImageSelection,
    };

    let qemu = Qemu::new();
    let source = qemu.0.join("source.qcow2");
    let old_parent = qemu.0.join("old.raw");
    let new_parent = qemu.0.join("new.raw");
    let destination = qemu.0.join("rebased.qcow2");
    const CLUSTER: usize = 65536;
    let original = vec![17; 4 * CLUSTER];
    fs::write(&old_parent, &original).unwrap();
    let mut replacement = original.clone();
    replacement[CLUSTER..2 * CLUSTER].fill(99);
    fs::write(&new_parent, &replacement).unwrap();
    qemu.image(&[
        "create",
        "-f",
        "qcow2",
        "-F",
        "raw",
        "-b",
        "old.raw",
        "source.qcow2",
    ]);
    qemu.io(&["-f", "qcow2", "-c", "write -z 0 65536", "source.qcow2"]);
    qemu.image(&["snapshot", "-c", "history", "source.qcow2"]);
    let old_overlay = qemu.bytes("source.qcow2");

    let mut buffer = vec![0; 3 * CLUSTER / 2];
    let written = files::rebase_qcow2_to(
        &source,
        ImageSelection::Detect,
        &destination,
        &new_parent,
        DiskFormat::Raw,
        &mut buffer,
    )
    .unwrap();
    assert_eq!(written.bytes(), 2 * CLUSTER as u64);
    assert!(matches!(
        files::rebase_qcow2_to(
            &source,
            ImageSelection::Detect,
            &destination,
            &new_parent,
            DiskFormat::Raw,
            &mut buffer
        ),
        Err(FileRebaseError::Conversion(
            FileConvertError::DestinationExists { .. }
        ))
    ));
    qemu.image(&["check", "rebased.qcow2"]);
    qemu.image(&["compare", "source.qcow2", "rebased.qcow2"]);
    assert_eq!(qemu.bytes("source.qcow2"), old_overlay);
    assert_eq!(qemu.bytes("old.raw"), original);
    assert_eq!(qemu.bytes("new.raw"), replacement);
    qemu.io(&["-f", "raw", "-c", "write -P 55 131072 512", "new.raw"]);
    qemu.io(&[
        "-f",
        "qcow2",
        "-c",
        "read -P 55 131072 512",
        "rebased.qcow2",
    ]);
}

#[test]
fn commits_only_to_the_leased_direct_parent() {
    use rusty_box_bximage::files::{self, FileImageError, GraphFault};
    use rusty_box_bximage::qcow2::write::{CommitFault, WriteError};

    let qemu = Qemu::new();
    let base = qemu.0.join("base.raw");
    let mid = qemu.0.join("mid.qcow2");
    let top = qemu.0.join("top.qcow2");
    fs::write(&base, vec![49; 1024 * 1024]).unwrap();
    qemu.image(&[
        "create",
        "-f",
        "qcow2",
        "-F",
        "raw",
        "-b",
        "base.raw",
        "mid.qcow2",
    ]);
    qemu.image(&["snapshot", "-c", "before", "mid.qcow2"]);
    qemu.image(&[
        "create",
        "-f",
        "qcow2",
        "-F",
        "qcow2",
        "-b",
        "mid.qcow2",
        "top.qcow2",
    ]);
    qemu.io(&[
        "-f",
        "qcow2",
        "-c",
        "write -P 90 512 512",
        "-c",
        "write -z 65536 65536",
        "top.qcow2",
    ]);

    let before = fs::read(&mid).unwrap();
    assert!(matches!(
        files::commit_qcow2(&top, &base, &mut [0; 4096]),
        Err(FileImageError::Graph(
            GraphFault::CommitTargetMismatch { .. }
        ))
    ));
    qemu.image(&["snapshot", "-c", "protect", "top.qcow2"]);
    assert!(matches!(
        files::commit_qcow2(&top, &mid, &mut [0; 4096]),
        Err(FileImageError::Commit {
            source: WriteError::Commit(CommitFault::OverlayHasSnapshots)
        })
    ));
    assert_eq!(fs::read(&mid).unwrap(), before);
    qemu.image(&["snapshot", "-d", "protect", "top.qcow2"]);
    qemu.image(&["convert", "-O", "raw", "top.qcow2", "expected.raw"]);

    files::commit_qcow2(&top, &mid, &mut [0; 4096]).unwrap();
    qemu.image(&["compare", "mid.qcow2", "expected.raw"]);
    qemu.image(&["compare", "top.qcow2", "expected.raw"]);
    qemu.image(&["check", "top.qcow2"]);
    qemu.image(&["check", "mid.qcow2"]);
    qemu.image(&[
        "convert",
        "-l",
        "snapshot.name=before",
        "-O",
        "raw",
        "mid.qcow2",
        "saved.raw",
    ]);
    qemu.image(&["compare", "saved.raw", "base.raw"]);
    qemu.image(&["snapshot", "-d", "before", "mid.qcow2"]);
    files::commit_qcow2(&mid, &base, &mut [0; 4096]).unwrap();
    qemu.image(&["compare", "base.raw", "expected.raw"]);
    qemu.image(&["compare", "top.qcow2", "expected.raw"]);

    qemu.io(&["-f", "raw", "-c", "write -P 105 0 512", "base.raw"]);
    qemu.io(&["-f", "qcow2", "-c", "read -P 105 0 512", "top.qcow2"]);
}

#[test]
fn commit_extends_a_short_parent() {
    use rusty_box_bximage::files;

    let qemu = Qemu::new();
    let base = qemu.0.join("short.raw");
    let top = qemu.0.join("overlay.qcow2");
    fs::write(&base, [49; 512]).unwrap();
    qemu.image(&[
        "create",
        "-f",
        "qcow2",
        "-F",
        "raw",
        "-b",
        "short.raw",
        "overlay.qcow2",
        "1M",
    ]);
    qemu.io(&[
        "-f",
        "qcow2",
        "-c",
        "write -P 90 524288 512",
        "overlay.qcow2",
    ]);
    qemu.image(&["convert", "-O", "raw", "overlay.qcow2", "expected.raw"]);
    files::commit_qcow2(&top, &base, &mut [0; 4096]).unwrap();
    assert_eq!(fs::metadata(&base).unwrap().len(), 1024 * 1024);
    qemu.image(&["compare", "short.raw", "expected.raw"]);
    qemu.image(&["compare", "overlay.qcow2", "expected.raw"]);
    qemu.image(&["check", "overlay.qcow2"]);
}

#[test]
fn catalog_writer_edits_a_qemu_overlay_and_preserves_its_saved_view() {
    use rusty_box_bximage::disk::{DiskAccess, WriteDisk};
    use rusty_box_bximage::files::{self, AttachmentOptions};
    use rusty_box_bximage::qcow2::write::SnapshotCapture;
    use rusty_box_bximage::qcow2::{
        SnapshotId, SnapshotTime, SubsecondNanos, UnixSeconds, VmClockNanos,
    };

    let qemu = Qemu::new();
    fs::write(qemu.0.join("base.raw"), [0x33; 4096]).unwrap();
    qemu.image(&[
        "create",
        "-f",
        "qcow2",
        "-F",
        "raw",
        "-b",
        "base.raw",
        "overlay.qcow2",
    ]);
    let path = qemu.0.join("overlay.qcow2");
    let catalog = files::inspect_snapshots(&path).unwrap();
    assert_eq!(catalog.files.len(), 2);
    let name = SnapshotName::new(b"save").unwrap();
    let key = SnapshotKey::Name(name);
    let mut writer = catalog.open_writer(&path).unwrap();
    writer
        .create_snapshot(SnapshotCapture::new(
            SnapshotId::new(b"1").unwrap(),
            name,
            SnapshotTime::new(UnixSeconds::new(0), SubsecondNanos::new(0).unwrap()),
            VmClockNanos::new(0),
        ))
        .unwrap();
    writer.write(GuestOffset::ZERO, &[0x41; 512]).unwrap();
    writer.flush().unwrap();
    drop(writer);

    let mut saved = files::open_attachment(&path, AttachmentOptions::saved(key)).unwrap();
    assert_eq!(saved.access(), DiskAccess::ReadOnly);
    let mut sector = [0; 512];
    saved.read(GuestOffset::ZERO, &mut sector).unwrap();
    assert_eq!(sector, [0x33; 512]);
    drop(saved);
    qemu.io(&["-f", "qcow2", "-c", "read -P 65 0 512", "overlay.qcow2"]);
    let mut writer = catalog.open_writer(&path).unwrap();
    writer.apply_snapshot(key).unwrap();
    writer.delete_snapshot(key).unwrap();
    drop(writer);
    qemu.io(&["-f", "qcow2", "-c", "read -P 51 0 512", "overlay.qcow2"]);
    qemu.image(&["check", "overlay.qcow2"]);
    assert_eq!(qemu.bytes("base.raw"), [0x33; 4096]);
}

#[test]
fn growing_backed_disk_masks_bytes_beyond_its_old_end() {
    use rusty_box_bximage::disk::GuestCapacity;
    use rusty_box_bximage::files;

    let qemu = Qemu::new();
    fs::write(qemu.0.join("long.raw"), vec![0x59; 256 * 1024]).unwrap();
    qemu.image(&[
        "create",
        "-f",
        "qcow2",
        "-F",
        "raw",
        "-b",
        "long.raw",
        "overlay.qcow2",
        "66048",
    ]);
    fs::copy(qemu.0.join("overlay.qcow2"), qemu.0.join("reference.qcow2")).unwrap();
    qemu.image(&["resize", "reference.qcow2", "192K"]);
    let mut overlay = files::open_writable_qcow2(&qemu.0.join("overlay.qcow2")).unwrap();
    overlay
        .resize(GuestCapacity::from_bytes(192 * 1024).unwrap())
        .unwrap();
    drop(overlay);
    qemu.image(&["check", "overlay.qcow2"]);
    qemu.image(&["compare", "overlay.qcow2", "reference.qcow2"]);
    qemu.io(&[
        "-f",
        "qcow2",
        "-c",
        "read -P 89 65536 512",
        "-c",
        "read -P 0 66048 130560",
        "overlay.qcow2",
    ]);
}

#[test]
fn merges_dirty_bitmaps_across_granularities_like_qemu() {
    use rusty_box_bximage::files;
    use rusty_box_bximage::qcow2::write::{BitmapBit, BitmapName, bitmap_bit};
    use rusty_box_bximage::storage::FileStore;

    let qemu = Qemu::new();
    qemu.image(&[
        "create",
        "-f",
        "qcow2",
        "-o",
        "cluster_size=4096",
        "disk.qcow2",
        "41943552",
    ]);
    qemu.image(&["bitmap", "--add", "-g", "512", "disk.qcow2", "fine"]);
    qemu.image(&["bitmap", "--add", "-g", "4096", "disk.qcow2", "coarse"]);
    qemu.image(&["bitmap", "--disable", "disk.qcow2", "coarse"]);
    qemu.io(&[
        "-f",
        "qcow2",
        "-c",
        "write -z 0 16M",
        "-c",
        "write -P 7 20972032 512",
        "-c",
        "write -P 9 40M 512",
        "disk.qcow2",
    ]);
    qemu.image(&["bitmap", "--disable", "disk.qcow2", "fine"]);
    qemu.image(&["bitmap", "--enable", "disk.qcow2", "coarse"]);
    qemu.io(&["-f", "qcow2", "-c", "write -P 8 28M 512", "disk.qcow2"]);
    qemu.image(&["bitmap", "--disable", "disk.qcow2", "coarse"]);

    let path = qemu.0.join("disk.qcow2");
    let reference = qemu.0.join("reference.qcow2");
    fs::copy(&path, &reference).unwrap();
    let fine = BitmapName::new(b"fine").unwrap();
    let coarse = BitmapName::new(b"coarse").unwrap();

    qemu.image(&["bitmap", "--merge", "fine", "reference.qcow2", "coarse"]);
    let mut disk = files::open_writable_qcow2(&path).unwrap();
    disk.merge_bitmaps(fine, coarse).unwrap();
    drop(disk);
    let expect_bits = |name, points: &[(u64, BitmapBit)]| {
        let mut ours = FileStore::new(fs::File::open(&path).unwrap());
        let mut qemu = FileStore::new(fs::File::open(&reference).unwrap());
        for &(at, expected) in points {
            let at = GuestOffset::from_bytes(at);
            assert_eq!(
                bitmap_bit(&mut ours, name, at).unwrap(),
                expected,
                "our bitmap at {at:?}"
            );
            assert_eq!(
                bitmap_bit(&mut qemu, name, at).unwrap(),
                expected,
                "QEMU bitmap at {at:?}"
            );
        }
    };
    expect_bits(
        coarse,
        &[
            (0, BitmapBit::Dirty),
            (16_777_216, BitmapBit::Clean),
            (20_971_520, BitmapBit::Dirty),
            (20_975_616, BitmapBit::Clean),
            (29_360_128, BitmapBit::Dirty),
            (41_943_040, BitmapBit::Dirty),
        ],
    );
    expect_bits(
        fine,
        &[
            (20_971_520, BitmapBit::Clean),
            (29_360_128, BitmapBit::Clean),
        ],
    );

    qemu.image(&["bitmap", "--merge", "coarse", "reference.qcow2", "fine"]);
    let mut disk = files::open_writable_qcow2(&path).unwrap();
    disk.merge_bitmaps(coarse, fine).unwrap();
    drop(disk);
    expect_bits(
        fine,
        &[
            (16_776_704, BitmapBit::Dirty),
            (16_777_216, BitmapBit::Clean),
            (20_971_520, BitmapBit::Dirty),
            (20_975_104, BitmapBit::Dirty),
            (20_975_616, BitmapBit::Clean),
            (29_363_712, BitmapBit::Dirty),
            (29_364_224, BitmapBit::Clean),
            (41_943_040, BitmapBit::Dirty),
        ],
    );
    qemu.image(&["check", "disk.qcow2"]);
    qemu.image(&["bitmap", "--enable", "disk.qcow2", "fine"]);
}

#[test]
fn resizes_a_qemu_raw_external_disk_with_a_persistent_bitmap() {
    use rusty_box_bximage::disk::GuestCapacity;
    use rusty_box_bximage::files;
    use rusty_box_bximage::qcow2::write::{BitmapBit, BitmapName, bitmap_bit};
    use rusty_box_bximage::qcow2::{DataFile, Header};
    use rusty_box_bximage::storage::FileStore;

    let qemu = Qemu::new();
    qemu.image(&[
        "create",
        "-f",
        "qcow2",
        "-o",
        "data_file=payload.raw,data_file_raw=on",
        "disk.qcow2",
        "2M",
    ]);
    qemu.image(&["bitmap", "--add", "-g", "4096", "disk.qcow2", "tracking"]);
    qemu.io(&["-f", "qcow2", "-c", "write -P 69 0 512", "disk.qcow2"]);

    let path = qemu.0.join("disk.qcow2");
    let mut disk = files::open_writable_qcow2(&path).unwrap();
    disk.resize(GuestCapacity::from_bytes(4 * 1024 * 1024).unwrap())
        .unwrap();
    drop(disk);
    qemu.image(&["check", "disk.qcow2"]);

    let mut store = FileStore::new(fs::File::open(path).unwrap());
    assert_eq!(Header::read(&mut store).unwrap().data_file(), DataFile::Raw);
    let name = BitmapName::new(b"tracking").unwrap();
    assert_eq!(
        bitmap_bit(&mut store, name, GuestOffset::ZERO).unwrap(),
        BitmapBit::Dirty
    );
    let grown = GuestOffset::from_bytes(3 * 1024 * 1024);
    assert_eq!(
        bitmap_bit(&mut store, name, grown).unwrap(),
        BitmapBit::Clean
    );
    qemu.io(&[
        "-f",
        "qcow2",
        "-c",
        "read -P 69 0 512",
        "-c",
        "read -P 0 3M 512",
        "disk.qcow2",
    ]);
    assert_eq!(
        fs::metadata(qemu.0.join("payload.raw")).unwrap().len(),
        4 * 1024 * 1024
    );
}

#[test]
fn writes_raw_and_mapped_external_data_files() {
    use rusty_box_bximage::disk::{ByteCount, DiskAccess, GuestCapacity, GuestRange, WriteDisk};
    use rusty_box_bximage::files::{self, DiskFormat, FileImageError, ImageSelection};
    use rusty_box_bximage::qcow2::write::WriteZeroes;

    for (options, raw) in [
        ("data_file=external.raw,data_file_raw=on", true),
        (
            "data_file=external.raw,data_file_raw=off,extended_l2=on",
            false,
        ),
    ] {
        let qemu = Qemu::new();
        qemu.image(&["create", "-f", "qcow2", "-o", options, "image.qcow2", "2M"]);
        if !raw {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(qemu.0.join("external.raw"))
                .unwrap();
            file.set_len(0).unwrap();
        }
        qemu.io(&["-f", "qcow2", "-c", "write -P 67 0 512", "image.qcow2"]);
        let mut disk = files::open_writable_qcow2(&qemu.0.join("image.qcow2")).unwrap();
        #[cfg(target_os = "linux")]
        assert!(matches!(
            files::open_as(
                &qemu.0.join("external.raw"),
                DiskAccess::ReadOnly,
                ImageSelection::Explicit(DiskFormat::Raw)
            ),
            Err(FileImageError::Lock { .. })
        ));
        disk.write(GuestOffset::from_bytes(128), &[0xC8; 128])
            .unwrap();
        disk.write(GuestOffset::from_bytes(65536), &[0x96; 512])
            .unwrap();
        let range = |at, count, capacity| {
            GuestRange::checked(
                GuestOffset::from_bytes(at),
                ByteCount::from_bytes(count),
                capacity,
            )
            .unwrap()
        };
        disk.write_zeroes(range(384, 128, disk.capacity()), WriteZeroes::AllowUnmap)
            .unwrap();
        disk.discard(range(65536, 65536, disk.capacity())).unwrap();
        let size = 1024 * 1024 + 512;
        disk.resize(GuestCapacity::from_bytes(size).unwrap())
            .unwrap();
        assert_eq!(
            fs::metadata(qemu.0.join("external.raw")).unwrap().len(),
            size
        );
        drop(disk);
        qemu.image(&["check", "image.qcow2"]);
        qemu.io(&[
            "-f",
            "qcow2",
            "-c",
            "read -P 67 0 128",
            "-c",
            "read -P 200 128 128",
            "-c",
            "read -P 67 256 128",
            "-c",
            "read -P 0 384 128",
            "-c",
            "read -P 0 65536 512",
            "image.qcow2",
        ]);
        if raw {
            let contents = qemu.bytes("external.raw");
            assert_eq!(contents[128..256], [0xC8; 128]);
            assert_eq!(contents[65536..66048], [0; 512]);
        }
        let mut disk = files::open_writable_qcow2(&qemu.0.join("image.qcow2")).unwrap();
        disk.make_empty().unwrap();
        disk.resize(GuestCapacity::from_bytes(2 * 1024 * 1024).unwrap())
            .unwrap();
        drop(disk);
        qemu.image(&["check", "image.qcow2"]);
        qemu.io(&["-f", "qcow2", "-c", "read -P 0 0 512", "image.qcow2"]);
        if raw {
            assert!(qemu.bytes("external.raw").iter().all(|&byte| byte == 0));
            qemu.io(&["-f", "raw", "-c", "write -P 70 1572864 512", "external.raw"]);
            qemu.io(&["-f", "qcow2", "-c", "read -P 70 1572864 512", "image.qcow2"]);
        }
    }
}

#[test]
fn compressed_deflate_reads_cross_packed_clusters() {
    compressed_reads_cross_packed_clusters("compression_type=zlib");
}

#[test]
fn compressed_zstd_reads_cross_packed_clusters() {
    compressed_reads_cross_packed_clusters("compression_type=zstd");
}

fn compressed_reads_cross_packed_clusters(options: &str) {
    use rusty_box_bximage::qcow2::ClusterMapping;

    let qemu = Qemu::new();
    let mut raw = vec![0x11; 65536];
    raw.extend_from_slice(&vec![0x33; 65536]);
    fs::write(qemu.0.join("plain.raw"), &raw).unwrap();
    qemu.image(&[
        "convert",
        "-f",
        "raw",
        "-O",
        "qcow2",
        "-o",
        options,
        "-c",
        "plain.raw",
        "packed.qcow2",
    ]);
    qemu.image(&["check", "packed.qcow2"]);
    let bytes = qemu.bytes("packed.qcow2");
    let image = Image::open(SliceStore::new(&bytes)).unwrap();
    let mut scratch =
        vec![0; CompressionWorkspace::required(image.header().layout()).bytes() as usize];
    let mut decoder = DeflateState::new();
    let mut image = image.with_compression(CompressionWorkspace::new(&mut scratch, &mut decoder));
    let offset = GuestOffset::from_bytes(65531);
    assert!(matches!(
        image.mapping(offset).unwrap().mapping(),
        ClusterMapping::Compressed(_)
    ));

    let mut out = [0; 1024];
    image.read(offset, &mut out).unwrap();
    assert_eq!(out, raw[65531..65531 + out.len()]);
}

struct Qmp {
    child: std::process::Child,
    input: std::process::ChildStdin,
    output: std::sync::mpsc::Receiver<String>,
}

impl Qmp {
    fn launch(command: &mut Command) -> Self {
        use std::io::{BufRead, BufReader};
        use std::process::Stdio;
        use std::sync::mpsc;
        use std::thread;

        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let pipe = child.stdout.take().unwrap();
        let (sender, output) = mpsc::channel();

        thread::spawn(move || {
            for line in BufReader::new(pipe).lines() {
                if sender.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });

        let qmp = Self {
            child,
            input,
            output,
        };
        assert!(qmp.line().contains("\"QMP\""));
        qmp
    }

    fn line(&self) -> String {
        self.output
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()
    }

    fn execute(&mut self, command: &str) -> String {
        use std::io::Write;
        writeln!(self.input, "{command}").unwrap();
        loop {
            let line = self.line();
            assert!(!line.contains("\"error\""), "{command}: {line}");
            if line.contains("\"return\"") {
                return line;
            }
        }
    }

    fn finish(mut self) {
        use std::io::Write;
        writeln!(self.input, "{{\"execute\":\"quit\"}}").unwrap();
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for Qmp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Copy)]
enum MachineProfile {
    Pc,
    Arm,
}

impl MachineProfile {
    fn command(self, directory: &std::path::Path) -> Command {
        let binary = match self {
            Self::Pc => {
                env::var_os("QEMU_SYSTEM_X86_64").unwrap_or_else(|| "qemu-system-x86_64".into())
            }
            Self::Arm => {
                env::var_os("QEMU_SYSTEM_AARCH64").unwrap_or_else(|| "qemu-system-aarch64".into())
            }
        };
        let mut command = Command::new(binary);
        command.current_dir(directory).args([
            "-accel",
            "tcg",
            "-m",
            "64M",
            "-smp",
            "1",
            "-nodefaults",
            "-display",
            "none",
            "-S",
            "-qmp",
            "stdio",
            "-blockdev",
            "driver=file,filename=vm.qcow2,node-name=f0",
            "-blockdev",
            "driver=qcow2,file=f0,node-name=d0",
            "-blockdev",
            "driver=file,filename=peer.qcow2,node-name=f1",
            "-blockdev",
            "driver=qcow2,file=f1,node-name=d1",
        ]);
        if let Some(data) = env::var_os("QEMU_BIOS_DIR") {
            command.arg("-L").arg(data);
        }
        match self {
            Self::Pc => command.args([
                "-machine",
                "pc-i440fx-11.2",
                "-cpu",
                "qemu64",
                "-device",
                "ide-hd,bus=ide.0,unit=0,drive=d0",
                "-device",
                "ide-hd,bus=ide.0,unit=1,drive=d1",
            ]),
            Self::Arm => command.args([
                "-machine",
                "virt-11.2,gic-version=2",
                "-cpu",
                "cortex-a57",
                "-device",
                "virtio-blk-device,drive=d0",
                "-device",
                "virtio-blk-device,drive=d1",
            ]),
        };
        command
    }
}

#[test]
fn snapshot_vm_state_is_separate_from_disk_bytes() {
    use rusty_box_bximage::checkpoint::{CheckpointFault, DiskSlot, MediaIdentity, StateOffset};
    use rusty_box_bximage::disk::DiskAccess;
    use rusty_box_bximage::files::checkpoint::{
        CheckpointId, CheckpointSource, CheckpointState, CheckpointStore, CheckpointView,
        HostedCheckpointError, HostedStateError, checkpoint_source_bindings,
    };
    use rusty_box_bximage::qcow2::write::SnapshotCapture;
    use rusty_box_bximage::qcow2::{QcowError, SnapshotFault, SnapshotId, VmStateOffset};

    for profile in [MachineProfile::Pc, MachineProfile::Arm] {
        let qemu = Qemu::new();
        qemu.image(&["create", "-f", "qcow2", "vm.qcow2", "8M"]);
        qemu.image(&["create", "-f", "qcow2", "peer.qcow2", "8M"]);
        let mut qmp = Qmp::launch(&mut profile.command(&qemu.0));
        qmp.execute(r#"{"execute":"qmp_capabilities"}"#);
        qmp.execute(r#"{"execute":"snapshot-save","arguments":{"job-id":"save","tag":"anchor","vmstate":"d0","devices":["d0","d1"]}}"#);
        let mut concluded = false;
        for _ in 0..100 {
            let jobs = qmp.execute(r#"{"execute":"query-jobs"}"#);
            if jobs.contains("\"concluded\"") {
                assert!(jobs.contains("\"save\""));
                concluded = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(concluded, "snapshot-save job did not conclude");
        qmp.execute(r#"{"execute":"job-dismiss","arguments":{"id":"save"}}"#);
        qmp.finish();

        let name = SnapshotKey::Name(SnapshotName::new(b"anchor").unwrap());
        let before = [qemu.bytes("vm.qcow2"), qemu.bytes("peer.qcow2")];
        let mut carrier = Image::open(SliceStore::new(&before[0])).unwrap();
        let mut peer = Image::open(SliceStore::new(&before[1])).unwrap();
        let mut view = carrier.snapshot_view(name, ViewSize::Saved).unwrap();
        let mut other = peer.snapshot_view(name, ViewSize::Saved).unwrap();
        let state_length = view.metadata().vm_state_length().bytes();
        assert!(state_length > 512);
        assert_eq!(other.metadata().vm_state_length().bytes(), 0);

        let mut state = [0; 8];
        view.read_vm_state(VmStateOffset::ZERO, &mut state).unwrap();
        assert_eq!(state, *b"QEVM\0\0\0\x03");
        view.read_vm_state(VmStateOffset::from_bytes(state_length - 8), &mut state)
            .unwrap();
        assert!(matches!(
            view.read_vm_state(VmStateOffset::from_bytes(state_length), &mut state),
            Err(QcowError::Snapshot(SnapshotFault::VmStateOutside { .. }))
        ));
        assert!(matches!(
            other.read_vm_state(VmStateOffset::ZERO, &mut state),
            Err(QcowError::Snapshot(SnapshotFault::VmStateOutside { .. }))
        ));

        let mut saved_state = vec![0; usize::try_from(state_length).unwrap()];
        view.read_vm_state(VmStateOffset::ZERO, &mut saved_state)
            .unwrap();

        let mut disk = [0x55; 512];
        view.read(GuestOffset::ZERO, &mut disk).unwrap();
        assert_eq!(disk, [0; 512]);
        let boot_slot = DiskSlot::new(0);
        let peer_slot = DiskSlot::new(1);
        let boot_path = qemu.0.join("vm.qcow2");
        let peer_path = qemu.0.join("peer.qcow2");
        let inputs = [
            CheckpointSource {
                slot: boot_slot,
                medium: MediaIdentity::from_bytes([1; 32]),
                path: &boot_path,
                access: DiskAccess::ReadWrite,
                view: CheckpointView::Snapshot(name),
            },
            CheckpointSource {
                slot: peer_slot,
                medium: MediaIdentity::from_bytes([2; 32]),
                path: &peer_path,
                access: DiskAccess::ReadOnly,
                view: CheckpointView::Snapshot(name),
            },
        ];
        let mut scratch = vec![0; 65536];
        let expected = checkpoint_source_bindings(&inputs, &mut scratch).unwrap();
        let metadata = view.metadata();
        let capture = SnapshotCapture::new(
            SnapshotId::new(b"1").unwrap(),
            SnapshotName::new(b"anchor").unwrap(),
            metadata.created(),
            metadata.vm_clock(),
        )
        .with_instructions(metadata.instructions());
        let managed = Qemu::new();
        let store = CheckpointStore::open(&managed.0).unwrap();
        let id = CheckpointId::new(1);
        assert!(matches!(
            store.publish(id, &expected, &inputs[..1], capture, CheckpointState::Snapshot(boot_slot), &mut scratch),
            Err(HostedCheckpointError::Binding(CheckpointFault::MissingDisk { slot })) if slot == peer_slot
        ));
        qemu.image(&["create", "-f", "qcow2", "different-peer.qcow2", "8M"]);
        qemu.io(&[
            "-f",
            "qcow2",
            "-c",
            "write -P 90 0 512",
            "different-peer.qcow2",
        ]);
        qemu.image(&["snapshot", "-c", "anchor", "different-peer.qcow2"]);
        let wrong_peer = qemu.0.join("different-peer.qcow2");
        let wrong_inputs = [
            inputs[0],
            CheckpointSource {
                path: &wrong_peer,
                ..inputs[1]
            },
        ];
        assert!(matches!(
            store.publish(id, &expected, &wrong_inputs, capture, CheckpointState::Snapshot(boot_slot), &mut scratch),
            Err(HostedCheckpointError::Binding(CheckpointFault::GenerationMismatch { slot, .. })) if slot == peer_slot
        ));
        let duplicate = qemu.0.join("duplicate-carrier.qcow2");
        fs::copy(&boot_path, &duplicate).unwrap();
        let duplicate_inputs = [
            inputs[0],
            CheckpointSource {
                path: &duplicate,
                ..inputs[1]
            },
        ];
        let duplicate_bindings =
            checkpoint_source_bindings(&duplicate_inputs, &mut scratch).unwrap();
        assert!(matches!(
            store.publish(id, &duplicate_bindings, &duplicate_inputs, capture, CheckpointState::Snapshot(boot_slot), &mut scratch),
            Err(HostedCheckpointError::Binding(CheckpointFault::UnexpectedState { slot, .. })) if slot == peer_slot
        ));
        assert_eq!([qemu.bytes("vm.qcow2"), qemu.bytes("peer.qcow2")], before);
        let imported = store
            .import_snapshot(id, &inputs, boot_slot, capture, &mut scratch)
            .unwrap();
        assert_eq!(imported.bindings(), &expected);
        drop(store);
        let store = CheckpointStore::open(&managed.0).unwrap();
        let mut opened = imported.open(&store, &mut scratch).unwrap();
        assert_eq!(opened.state_owner(), Some(boot_slot));
        assert_eq!(opened.disk_access(peer_slot), Some(DiskAccess::ReadOnly));
        use rusty_box_core::snap::qemu::configuration::{
            CheckpointPrefix, MachineProfile as VmProfile,
        };
        use rusty_box_core::snap::{BoundedReader, ByteCount, SnapRead, StreamOffset};

        let vm_profile = match profile {
            MachineProfile::Pc => VmProfile::PcI440FxV11_2,
            MachineProfile::Arm => VmProfile::ArmVirtV11_2,
        };
        let mut checkpoint = opened.validate().unwrap().unwrap();
        checkpoint
            .inspect(|state| {
                let width = scratch.len();
                for (index, expected) in saved_state.chunks(width).enumerate() {
                    let part = &mut scratch[..expected.len()];
                    state.read(StateOffset::from_bytes((index * width) as u64), part)?;
                    assert_eq!(part, expected);
                }
                Ok::<_, rusty_box_bximage::checkpoint::StateReadError<HostedStateError>>(())
            })
            .unwrap();
        let inspection = checkpoint
            .inspect(|state| {
                let mut source = BoundedReader::new(
                    ByteCount::new(state.length().bytes()),
                    |offset: StreamOffset, out: &mut [u8]| {
                        state.read(StateOffset::from_bytes(offset.bytes()), out)
                    },
                );
                let prefix = CheckpointPrefix::read(&mut source, vm_profile)?;
                let inspection = prefix.inspect(&mut source, &mut [0; 4096]);
                assert!(source.position().unwrap().bytes() < state_length);
                inspection
            })
            .unwrap();
        assert_eq!(inspection.prefix().profile(), vm_profile);
        assert_eq!(inspection.prefix().page_bits().bits(), 12);
        assert_eq!(
            inspection.primary_ram().name().as_bytes(),
            vm_profile.primary_ram_name()
        );
        assert_eq!(inspection.primary_ram().length().bytes(), 64 * 1024 * 1024);
        assert!(
            !inspection
                .first_device_section()
                .name()
                .as_bytes()
                .is_empty()
        );
        let prepared = checkpoint
            .prepare(|state| {
                assert_eq!(state.length().bytes(), state_length);
                let mut prefix = [0; 8];
                state.read(StateOffset::ZERO, &mut prefix)?;
                Ok::<_, rusty_box_bximage::checkpoint::StateReadError<HostedStateError>>(prefix)
            })
            .unwrap();
        prepared.activate(|mut ready| {
            assert_eq!(ready.machine_mut(), b"QEVM\0\0\0\x03");
            assert!(ready.disk_mut(peer_slot).is_some());
        });
        let directory = managed.0.join("set-0000000000000001");
        verify_exported_checkpoint(&directory, profile, None);
        let regenerated = qemu_savevm::reencode_checkpoint_records(vm_profile, &saved_state);
        verify_exported_checkpoint(
            &directory,
            profile,
            Some(RebuiltCheckpoint {
                capture,
                stream: &regenerated,
            }),
        );
        verify_saved_generations_after_writes(&qemu, profile, name, &saved_state);
    }
}

struct RebuiltCheckpoint<'a> {
    capture: rusty_box_bximage::qcow2::write::SnapshotCapture<'a>,
    stream: &'a [u8],
}

fn verify_exported_checkpoint(
    managed: &std::path::Path,
    profile: MachineProfile,
    rebuilt: Option<RebuiltCheckpoint<'_>>,
) {
    use rusty_box_bximage::disk::WriteDisk;
    use rusty_box_bximage::files::open_writable_qcow2;

    let exported = Qemu::new();
    for (path, member) in [
        ("vm.qcow2", "disk-0000.qcow2"),
        ("peer.qcow2", "disk-0001.qcow2"),
    ] {
        let destination = exported.0.join(path);
        fs::copy(managed.join(member), &destination).unwrap();
        let mut disk = open_writable_qcow2(&destination).unwrap();
        if let Some(rebuilt) = &rebuilt {
            let name = SnapshotKey::Name(SnapshotName::new(b"anchor").unwrap());
            disk.delete_snapshot(name).unwrap();
            if path == "vm.qcow2" {
                let mut stream = qemu_savevm::SavedStream(rebuilt.stream);
                disk.create_snapshot_with_state(rebuilt.capture, &mut stream, &mut [0; 4096])
                    .unwrap();
            } else {
                disk.create_snapshot(rebuilt.capture).unwrap();
            }
        }
        disk.write(GuestOffset::ZERO, &[0xA6; 512]).unwrap();
        disk.flush().unwrap();
        drop(disk);

        exported.image(&["check", "-f", "qcow2", path]);
    }

    load_checkpoint_in_qemu(&exported, profile);
    for path in ["vm.qcow2", "peer.qcow2"] {
        exported.image(&["check", "-f", "qcow2", path]);
        exported.io(&["-f", "qcow2", "-c", "read -P 0 0 512", path]);
    }
}

fn load_checkpoint_in_qemu(qemu: &Qemu, profile: MachineProfile) {
    let mut qmp = Qmp::launch(&mut profile.command(&qemu.0));
    qmp.execute(r#"{"execute":"qmp_capabilities"}"#);
    qmp.execute(r#"{"execute":"snapshot-load","arguments":{"job-id":"restore","tag":"anchor","vmstate":"d0","devices":["d0","d1"]}}"#);
    let mut concluded = false;
    for _ in 0..100 {
        let jobs = qmp.execute(r#"{"execute":"query-jobs"}"#);
        if jobs.contains("\"concluded\"") {
            assert!(jobs.contains("\"restore\""));
            concluded = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(concluded, "snapshot-load job did not conclude");
    qmp.execute(r#"{"execute":"job-dismiss","arguments":{"id":"restore"}}"#);
    qmp.finish();
}

fn verify_saved_generations_after_writes(
    qemu: &Qemu,
    profile: MachineProfile,
    snapshot: SnapshotKey<'_>,
    saved_state: &[u8],
) {
    use rusty_box_bximage::disk::WriteDisk;
    use rusty_box_bximage::qcow2::VmStateOffset;
    use rusty_box_bximage::qcow2::write::WritableImage;
    use rusty_box_bximage::storage::FileStore;

    for (path, role) in [
        ("vm.qcow2", SavedDiskRole::Carrier),
        ("peer.qcow2", SavedDiskRole::Participant),
    ] {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(qemu.0.join(path))
            .unwrap();
        let mut image = WritableImage::open(FileStore::new(file)).unwrap();
        image.write(GuestOffset::ZERO, &[0xA6; 512]).unwrap();
        drop(image);
        qemu.image(&["check", "-f", "qcow2", path]);
        qemu.io(&["-f", "qcow2", "-c", "read -P 166 0 512", path]);

        let bytes = qemu.bytes(path);
        let mut image = Image::open(SliceStore::new(&bytes)).unwrap();
        let mut view = image.snapshot_view(snapshot, ViewSize::Saved).unwrap();
        let mut unchanged = [0x55; 512];
        view.read(GuestOffset::ZERO, &mut unchanged).unwrap();
        assert_eq!(unchanged, [0; 512]);
        match role {
            SavedDiskRole::Carrier => {
                let mut state = vec![0; saved_state.len()];
                assert_eq!(
                    view.metadata().vm_state_length().bytes(),
                    state.len() as u64
                );
                view.read_vm_state(VmStateOffset::ZERO, &mut state).unwrap();
                assert_eq!(state, saved_state);
            }
            SavedDiskRole::Participant => {
                assert_eq!(view.metadata().vm_state_length().bytes(), 0);
            }
        }
    }

    load_checkpoint_in_qemu(qemu, profile);
    for path in ["vm.qcow2", "peer.qcow2"] {
        qemu.image(&["check", "-f", "qcow2", path]);
        qemu.io(&["-f", "qcow2", "-c", "read -P 0 0 512", path]);
    }

    // Applying a saved disk view publishes a root sized for guest data.
    // The original checkpoint remains available to QEMU.
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(qemu.0.join("vm.qcow2"))
        .unwrap();
    let mut image = WritableImage::open(FileStore::new(file)).unwrap();
    image.apply_snapshot(snapshot).unwrap();
    drop(image);

    let bytes = qemu.bytes("vm.qcow2");
    let mut image = Image::open(SliceStore::new(&bytes)).unwrap();
    let header = image.header();
    let entries = header
        .capacity()
        .bytes()
        .div_ceil(header.layout().l1_coverage().bytes());
    assert_eq!(u64::from(header.active_l1().entries().get()), entries);
    let mut view = image.snapshot_view(snapshot, ViewSize::Saved).unwrap();
    let mut state = vec![0; saved_state.len()];
    view.read_vm_state(VmStateOffset::ZERO, &mut state).unwrap();
    assert_eq!(state, saved_state);
    qemu.image(&["check", "-f", "qcow2", "vm.qcow2"]);
}

enum SavedDiskRole {
    Carrier,
    Participant,
}

#[test]
fn snapshot_saved_and_active_sizes_after_qemu_resize() {
    let qemu = Qemu::new();
    qemu.image(&["create", "-f", "qcow2", "main.qcow2", "8M"]);
    qemu.image(&["snapshot", "-c", "prior", "main.qcow2"]);
    qemu.image(&["resize", "main.qcow2", "16M"]);
    qemu.image(&["check", "main.qcow2"]);

    let bytes = qemu.bytes("main.qcow2");
    let mut image = Image::open(SliceStore::new(&bytes)).unwrap();
    let key = SnapshotKey::Name(SnapshotName::new(b"prior").unwrap());
    assert_eq!(
        image
            .snapshot_view(key, ViewSize::Saved)
            .unwrap()
            .capacity()
            .bytes(),
        8 * 1024 * 1024
    );
    let mut active_size = image.snapshot_view(key, ViewSize::Active).unwrap();
    assert_eq!(active_size.capacity().bytes(), 16 * 1024 * 1024);
    let mut data = [1; 512];
    active_size
        .read(GuestOffset::from_bytes(12 * 1024 * 1024), &mut data)
        .unwrap();
    assert_eq!(data, [0; 512]);
}

#[test]
fn active_size_snapshot_inherits_backing_after_saved_disk_end() {
    let qemu = Qemu::new();
    qemu.image(&["create", "-f", "raw", "parent.raw", "16M"]);
    qemu.io(&["-f", "raw", "-c", "write -P 90 12M 512", "parent.raw"]);
    qemu.image(&[
        "create",
        "-f",
        "qcow2",
        "-F",
        "raw",
        "-b",
        "parent.raw",
        "main.qcow2",
        "8M",
    ]);
    qemu.image(&["snapshot", "-c", "prior", "main.qcow2"]);
    qemu.image(&["resize", "main.qcow2", "16M"]);

    let key = SnapshotKey::Name(SnapshotName::new(b"prior").unwrap());
    let mut snapshot = rusty_box_bximage::files::open_snapshot_reader(
        &qemu.0.join("main.qcow2"),
        key,
        ViewSize::Active,
    )
    .unwrap();
    let mut sector = [0; 512];
    snapshot
        .read(GuestOffset::from_bytes(12 * 1024 * 1024), &mut sector)
        .unwrap();
    assert_eq!(sector, [90; 512]);
}

#[test]
fn malformed_feature_and_subcluster_fields_have_typed_refusals() {
    use rusty_box_bximage::qcow2::{HeaderFault, MappingFault, QcowError};

    let qemu = Qemu::new();
    qemu.image(&[
        "create",
        "-f",
        "qcow2",
        "-o",
        "extended_l2=on,cluster_size=65536",
        "main.qcow2",
        "8M",
    ]);
    qemu.io(&["-f", "qcow2", "-c", "write -P 90 0 2048", "main.qcow2"]);
    let mut bytes = qemu.bytes("main.qcow2");

    bytes[79] |= 1 << 5;
    assert!(matches!(
        Image::open(SliceStore::new(&bytes)),
        Err(QcowError::Header(HeaderFault::UnknownIncompatibleFeatures { bits }))
            if bits.bits() == 1 << 5
    ));
    bytes[79] &= !(1 << 5);

    let header = rusty_box_bximage::qcow2::Header::read(&mut SliceStore::new(&bytes)).unwrap();
    let entry = header.active_l1().offset().bytes() as usize;
    let l2 =
        u64::from_be_bytes(bytes[entry..entry + 8].try_into().unwrap()) & 0x00FF_FFFF_FFFF_FE00;
    let bitmap = l2 as usize + 8;
    bytes[bitmap + 3] |= 1;

    let mut image = Image::open(SliceStore::new(&bytes)).unwrap();
    let mut out = [0; 1];
    assert!(matches!(
        image.read(GuestOffset::ZERO, &mut out),
        Err(QcowError::Mapping(
            MappingFault::ConflictingSubclusters { .. }
        ))
    ));
}
