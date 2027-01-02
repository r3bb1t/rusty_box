#![cfg(feature = "qemu-interop")]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::Command;

use rusty_box_bximage::disk::{GuestCapacity, GuestOffset, ReadDisk, WriteDisk};
use rusty_box_bximage::qcow2::write::{CreateOptions, WritableImage, create};
use rusty_box_bximage::qcow2::{ClusterBits, Layout, RefcountWidth};
use rusty_box_bximage::storage::{FileLength, FileOffset, ReadStore, WriteStore};

struct FileStore(File);

impl ReadStore for FileStore {
    type Error = io::Error;

    fn length(&self) -> io::Result<FileLength> {
        self.0
            .metadata()
            .map(|meta| FileLength::from_bytes(meta.len()))
    }

    fn read_exact_at(&mut self, at: FileOffset, out: &mut [u8]) -> io::Result<()> {
        self.0.seek(SeekFrom::Start(at.bytes()))?;
        self.0.read_exact(out)
    }
}

impl WriteStore for FileStore {
    fn write_all_at(&mut self, at: FileOffset, data: &[u8]) -> io::Result<()> {
        self.0.seek(SeekFrom::Start(at.bytes()))?;
        self.0.write_all(data)
    }

    fn resize(&mut self, length: FileLength) -> io::Result<()> {
        self.0.set_len(length.bytes())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.sync_all()
    }
}

struct TempImage(PathBuf);

impl TempImage {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusty-box-qcow2-write-{}-{}.qcow2",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        Self(path)
    }

    fn create(&self) -> FileStore {
        FileStore(
            OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&self.0)
                .unwrap(),
        )
    }

    fn open(&self) -> FileStore {
        FileStore(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.0)
                .unwrap(),
        )
    }

    fn qemu(&self, variable: &str, name: &str, arguments: &[&str]) {
        let executable = std::env::var_os(variable).unwrap_or_else(|| name.into());
        let output = Command::new(executable)
            .args(arguments)
            .arg(&self.0)
            .output()
            .unwrap_or_else(|error| panic!("run {name}: {error}"));
        assert!(
            output.status.success(),
            "{name} {arguments:?} failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    fn check(&self) {
        self.qemu("QEMU_IMG", "qemu-img", &["check", "-f", "qcow2"]);
    }
}

impl Drop for TempImage {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn failed_vmstate_copy_releases_unpublished_snapshot_storage() {
    use rusty_box_bximage::checkpoint::{ReadCheckpointState, StateLength, StateOffset};
    use rusty_box_bximage::qcow2::write::{SnapshotCapture, SnapshotStateWriteError};
    use rusty_box_bximage::qcow2::{
        SnapshotId, SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds, VmClockNanos,
    };

    struct InterruptedState;
    impl ReadCheckpointState for InterruptedState {
        type Error = io::ErrorKind;

        fn state_length(&self) -> StateLength {
            StateLength::from_bytes(40 * 1024)
        }

        fn read_checkpoint_state(
            &mut self,
            offset: StateOffset,
            out: &mut [u8],
        ) -> Result<(), Self::Error> {
            if offset.bytes() >= 32 * 1024 {
                return Err(io::ErrorKind::UnexpectedEof);
            }
            out.fill(0x37);
            Ok(())
        }
    }

    let image = TempImage::new();
    let options = CreateOptions::v3(
        GuestCapacity::from_bytes(8192).unwrap(),
        Layout::Standard(ClusterBits::from_encoded(9).unwrap()),
        RefcountWidth::Sixteen,
    );
    let mut disk = WritableImage::open(create(image.create(), options).unwrap()).unwrap();
    let before = fs::metadata(&image.0).unwrap().len();
    let capture = SnapshotCapture::new(
        SnapshotId::new(b"1").unwrap(),
        SnapshotName::new(b"broken").unwrap(),
        SnapshotTime::new(UnixSeconds::new(0), SubsecondNanos::new(0).unwrap()),
        VmClockNanos::new(0),
    );
    assert!(matches!(
        disk.create_snapshot_with_state(capture, &mut InterruptedState, &mut [0; 512]),
        Err(SnapshotStateWriteError::Source { source: io::ErrorKind::UnexpectedEof, offset })
            if offset.bytes() == 32 * 1024
    ));
    assert_eq!(fs::metadata(&image.0).unwrap().len(), before);
    disk.write(GuestOffset::ZERO, &[0x84; 512]).unwrap();
    drop(disk);
    assert!(
        rusty_box_bximage::files::list_snapshots(&image.0)
            .unwrap()
            .is_empty()
    );
    image.check();
}

#[test]
fn unknown_vmstate_round_trips_with_extended_l2() {
    use rusty_box_bximage::checkpoint::{ReadCheckpointState, StateLength, StateOffset};
    use rusty_box_bximage::qcow2::write::SnapshotCapture;
    use rusty_box_bximage::qcow2::{
        ExtendedClusterBits, SnapshotId, SnapshotKey, SnapshotName, SnapshotTime, SubsecondNanos,
        UnixSeconds, ViewSize, VmClockNanos, VmStateOffset,
    };

    struct OpaqueState(Vec<u8>);
    impl ReadCheckpointState for OpaqueState {
        type Error = std::convert::Infallible;

        fn state_length(&self) -> StateLength {
            StateLength::from_bytes(self.0.len() as u64)
        }

        fn read_checkpoint_state(
            &mut self,
            offset: StateOffset,
            out: &mut [u8],
        ) -> Result<(), Self::Error> {
            let start = offset.bytes() as usize;
            out.copy_from_slice(&self.0[start..start + out.len()]);
            Ok(())
        }
    }

    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let bits = ExtendedClusterBits::new(ClusterBits::from_encoded(14).unwrap()).unwrap();
    let options = CreateOptions::v3(capacity, Layout::Extended(bits), RefcountWidth::Sixteen);
    let mut disk = WritableImage::open(create(image.create(), options).unwrap()).unwrap();
    let id = SnapshotId::new(b"1").unwrap();
    let capture = SnapshotCapture::new(
        id,
        SnapshotName::new(b"unknown").unwrap(),
        SnapshotTime::new(UnixSeconds::new(0), SubsecondNanos::new(0).unwrap()),
        VmClockNanos::new(0),
    );
    let mut state = OpaqueState((0..130_017).map(|offset| (offset % 251) as u8).collect());
    disk.create_snapshot_with_state(capture, &mut state, &mut [0; 257])
        .unwrap();
    drop(disk);

    image.check();
    let mut saved = rusty_box_bximage::files::open_snapshot_reader(
        &image.0,
        SnapshotKey::Id(id),
        ViewSize::Saved,
    )
    .unwrap();
    assert_eq!(saved.capacity(), capacity);
    let mut contents = vec![0; state.0.len()];
    saved
        .read_vm_state(VmStateOffset::ZERO, &mut contents)
        .unwrap();
    assert_eq!(contents, state.0);
    drop(saved);
    image.qemu("QEMU_IMG", "qemu-img", &["snapshot", "-d", "unknown"]);
    image.check();
}

#[test]
fn make_empty_preserves_internal_snapshots() {
    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let store = create(image.create(), CreateOptions::new(capacity)).unwrap();
    drop(store);
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "write -P 90 512 512"],
    );
    image.qemu("QEMU_IMG", "qemu-img", &["snapshot", "-c", "saved"]);

    let mut disk = WritableImage::open(image.open()).unwrap();
    disk.make_empty().unwrap();
    assert_eq!(disk.capacity(), capacity);
    drop(disk);

    image.check();
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 0 512 512"],
    );
    image.qemu("QEMU_IMG", "qemu-img", &["snapshot", "-a", "saved"]);
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 90 512 512"],
    );
    image.check();
}

#[test]
fn create_and_exchange_sparse_image() {
    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let store = create(image.create(), CreateOptions::new(capacity)).unwrap();
    drop(store);
    image.check();

    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &[
            "-f",
            "qcow2",
            "-c",
            "read -P 0 0 512",
            "-c",
            "write -P 34 65536 512",
        ],
    );

    let mut disk = WritableImage::open(image.open()).unwrap();
    assert_eq!(disk.capacity(), capacity);
    let at = GuestOffset::from_bytes(65_532);
    disk.write(at, &[0x11; 8]).unwrap();
    disk.flush().unwrap();

    let mut bytes = [0; 16];
    disk.read(at, &mut bytes).unwrap();
    assert_eq!(bytes[..8], [0x11; 8]);
    assert_eq!(bytes[8..], [0x22; 8]);
    drop(disk);
    image.check();

    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &[
            "-f",
            "qcow2",
            "-c",
            "read -P 0 65024 508",
            "-c",
            "read -P 17 65532 8",
            "-c",
            "read -P 34 65540 508",
        ],
    );
}

#[test]
fn create_and_write_with_every_refcount_width() {
    let capacity = GuestCapacity::from_bytes(512 * 1024).unwrap();
    let layout = Layout::Standard(ClusterBits::from_encoded(9).unwrap());
    for width in [
        RefcountWidth::One,
        RefcountWidth::Two,
        RefcountWidth::Four,
        RefcountWidth::Eight,
        RefcountWidth::Sixteen,
        RefcountWidth::ThirtyTwo,
        RefcountWidth::SixtyFour,
    ] {
        let image = TempImage::new();
        let store = create(image.create(), CreateOptions::v3(capacity, layout, width)).unwrap();
        drop(store);
        image.check();
        let mut disk = WritableImage::open(image.open()).unwrap();
        // Force refcount block growth, including the 64-bit block's first boundary.
        for cluster in 0..132 {
            let at = GuestOffset::from_bytes(cluster * 512);
            disk.write(at, &[0x5A]).unwrap();
        }
        let mut byte = [0];
        disk.read(GuestOffset::from_bytes(131 * 512), &mut byte)
            .unwrap();
        assert_eq!(byte, [0x5A]);
        drop(disk);
        image.check();
    }
}

#[test]
fn create_and_write_v2() {
    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(1 << 20).unwrap();
    let bits = ClusterBits::from_encoded(9).unwrap();
    let store = create(image.create(), CreateOptions::v2(capacity, bits)).unwrap();
    drop(store);
    image.check();

    let mut disk = WritableImage::open(image.open()).unwrap();
    disk.write(GuestOffset::from_bytes(0), &[0xC8; 512])
        .unwrap();
    drop(disk);
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 200 0 512"],
    );
    image.check();
}

struct FailingFlush {
    store: FileStore,
    synced: usize,
}

impl ReadStore for FailingFlush {
    type Error = io::Error;

    fn length(&self) -> io::Result<FileLength> {
        self.store.length()
    }

    fn read_exact_at(&mut self, offset: FileOffset, out: &mut [u8]) -> io::Result<()> {
        self.store.read_exact_at(offset, out)
    }
}

impl WriteStore for FailingFlush {
    fn write_all_at(&mut self, offset: FileOffset, data: &[u8]) -> io::Result<()> {
        self.store.write_all_at(offset, data)
    }

    fn resize(&mut self, length: FileLength) -> io::Result<()> {
        self.store.resize(length)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.synced = self
            .synced
            .checked_sub(1)
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        self.store.flush()
    }
}

#[test]
fn failed_barrier_refuses_further_mutation_and_keeps_old_mapping() {
    use rusty_box_bximage::qcow2::write::WriteError;

    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let store = create(image.create(), CreateOptions::new(capacity)).unwrap();
    drop(store);
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "write -P 90 0 512"],
    );

    let mut disk = WritableImage::open(FailingFlush {
        store: image.open(),
        synced: 1,
    })
    .unwrap();
    let at = GuestOffset::ZERO;
    let fault = disk.write(at, &[0x11; 512]).unwrap_err();
    assert!(matches!(fault, WriteError::StoreFlush(source)
        if source.kind() == io::ErrorKind::BrokenPipe));
    assert!(matches!(
        disk.write(at, &[0x33]),
        Err(WriteError::WriterNeedsRecovery)
    ));
    let mut original = [0; 512];
    assert!(matches!(
        disk.read(at, &mut original),
        Err(WriteError::WriterNeedsRecovery)
    ));
    let store = disk.into_store();
    let mut reopened = rusty_box_bximage::qcow2::Image::open(store).unwrap();
    assert!(reopened.header().features().incompatible().dirty());
    reopened.read(at, &mut original).unwrap();
    assert_eq!(original, [0x5A; 512]);
}

#[test]
fn grows_refcount_table_and_retires_old_table() {
    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(1 << 20).unwrap();
    let options = CreateOptions::v3(
        capacity,
        Layout::Standard(ClusterBits::from_encoded(9).unwrap()),
        RefcountWidth::SixtyFour,
    );
    let mut store = create(image.create(), options).unwrap();
    // A one-cluster table has 64 entries. Each 512-byte refcount block can
    // describe another 64 clusters. Leave a sparse unallocated gap to the
    // end of that initial coverage, then force the writer to extend it.
    store.resize(FileLength::from_bytes(64 * 64 * 512)).unwrap();
    drop(store);
    image.check();

    let mut disk = WritableImage::open(image.open()).unwrap();
    disk.write(GuestOffset::ZERO, &[0x25; 512]).unwrap();
    drop(disk);
    image.check();
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 37 0 512"],
    );
}

#[test]
fn writes_copy_on_write_with_qemu_snapshot_present() {
    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    drop(create(image.create(), CreateOptions::new(capacity)).unwrap());
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &[
            "-f",
            "qcow2",
            "-c",
            "write -P 90 0 65536",
            "-c",
            "write -P 42 65536 512",
        ],
    );
    image.qemu("QEMU_IMG", "qemu-img", &["snapshot", "-c", "before"]);
    image.check();

    let mut disk = WritableImage::open(image.open()).unwrap();
    disk.write(GuestOffset::from_bytes(65_532), &[0xC8; 8])
        .unwrap();

    let mut bytes = [0; 16];
    disk.read(GuestOffset::from_bytes(65_528), &mut bytes)
        .unwrap();
    assert_eq!(
        bytes,
        [
            90, 90, 90, 90, 200, 200, 200, 200, 200, 200, 200, 200, 42, 42, 42, 42
        ]
    );
    drop(disk);
    image.check();

    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 200 65532 8"],
    );
    image.qemu("QEMU_IMG", "qemu-img", &["snapshot", "-a", "before"]);
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &[
            "-f",
            "qcow2",
            "-c",
            "read -P 90 0 65536",
            "-c",
            "read -P 42 65536 512",
        ],
    );
    image.check();
}

#[test]
fn creates_applies_and_deletes_disk_snapshots() {
    use rusty_box_bximage::qcow2::write::SnapshotCapture;
    use rusty_box_bximage::qcow2::{
        SnapshotId, SnapshotKey, SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds,
        VmClockNanos,
    };

    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    drop(create(image.create(), CreateOptions::new(capacity)).unwrap());
    let mut disk = WritableImage::open(image.open()).unwrap();
    let name = SnapshotName::new(b"first").unwrap();
    let id = SnapshotId::new(b"1").unwrap();
    let time = SnapshotTime::new(UnixSeconds::new(42), SubsecondNanos::new(17).unwrap());
    disk.write(GuestOffset::ZERO, &[0x63; 512]).unwrap();
    disk.create_snapshot(SnapshotCapture::new(id, name, time, VmClockNanos::new(100)))
        .unwrap();
    disk.write(GuestOffset::ZERO, &[0x24; 512]).unwrap();
    drop(disk);
    image.check();
    image.qemu("QEMU_IMG", "qemu-img", &["snapshot", "-c", "second"]);

    let mut disk = WritableImage::open(image.open()).unwrap();
    disk.apply_snapshot(SnapshotKey::Name(name)).unwrap();
    let mut bytes = [0; 512];
    disk.read(GuestOffset::ZERO, &mut bytes).unwrap();
    assert_eq!(bytes, [0x63; 512]);
    disk.delete_snapshot(SnapshotKey::Id(id)).unwrap();
    drop(disk);

    image.check();
    image.qemu("QEMU_IMG", "qemu-img", &["snapshot", "-a", "second"]);
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 36 0 512"],
    );
    image.check();
}

#[test]
fn one_bit_snapshot_refusal_leaves_source_clean() {
    use rusty_box_bximage::qcow2::write::{SnapshotCapture, SnapshotMutationFault, WriteError};
    use rusty_box_bximage::qcow2::{
        SnapshotId, SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds, VmClockNanos,
    };

    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let options = CreateOptions::v3(
        capacity,
        Layout::Standard(ClusterBits::DEFAULT),
        RefcountWidth::One,
    );
    let store = create(image.create(), options).unwrap();
    let mut disk = WritableImage::open(store).unwrap();
    disk.write(GuestOffset::ZERO, &[0x63; 512]).unwrap();

    let name = SnapshotName::new(b"refused").unwrap();
    let id = SnapshotId::new(b"1").unwrap();
    let time = SnapshotTime::new(UnixSeconds::new(42), SubsecondNanos::new(17).unwrap());
    let capture = SnapshotCapture::new(id, name, time, VmClockNanos::new(100));

    assert!(matches!(
        disk.create_snapshot(capture),
        Err(WriteError::Snapshot(
            SnapshotMutationFault::RefcountOverflow {
                width: RefcountWidth::One,
                ..
            }
        ))
    ));
    disk.flush().unwrap();
    drop(disk);
    image.check();
}

#[test]
fn backed_zero_and_discard_mask_the_parent() {
    use rusty_box_bximage::disk::{ByteCount, GuestRange};
    use rusty_box_bximage::qcow2::write::{WritableAuxiliary, WriteZeroes};
    use rusty_box_bximage::qcow2::{Auxiliary, NoCompression};

    struct Backing(FileStore);

    impl Auxiliary for Backing {
        type Error = io::Error;

        fn backing_capacity(&self) -> Option<GuestCapacity> {
            GuestCapacity::from_bytes(32 * 1024).ok()
        }

        fn external_length(&self) -> Option<FileLength> {
            None
        }

        fn read_backing(&mut self, at: GuestOffset, out: &mut [u8]) -> io::Result<()> {
            self.0
                .read_exact_at(FileOffset::from_bytes(at.bytes()), out)
        }

        fn read_external(&mut self, _: FileOffset, _: &mut [u8]) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    impl WritableAuxiliary<io::Error> for Backing {
        fn storage_error(error: io::Error) -> io::Error {
            error
        }
    }

    let parent = TempImage::new();
    fs::write(&parent.0, [0x73; 32 * 1024]).unwrap();
    for (options, cluster_bytes) in [
        ("cluster_size=512", 512),
        ("cluster_size=16384,extended_l2=on", 16384),
    ] {
        let overlay = TempImage::new();
        overlay.qemu(
            "QEMU_IMG",
            "qemu-img",
            &[
                "create",
                "-f",
                "qcow2",
                "-o",
                options,
                "-F",
                "raw",
                "-b",
                parent.0.to_str().unwrap(),
            ],
        );
        let read_parent = || Backing(FileStore(File::open(&parent.0).unwrap()));
        let mut disk =
            WritableImage::open_with_auxiliary(overlay.open(), read_parent(), NoCompression)
                .unwrap();
        let whole_cluster = GuestRange::checked(
            GuestOffset::ZERO,
            ByteCount::from_bytes(cluster_bytes),
            disk.capacity(),
        )
        .unwrap();
        disk.write_zeroes(whole_cluster, WriteZeroes::AllowUnmap)
            .unwrap();
        let mut bytes = [0xFF; 512];
        disk.read(GuestOffset::ZERO, &mut bytes).unwrap();
        assert_eq!(bytes, [0; 512]);
        disk.make_empty().unwrap();
        disk.read(GuestOffset::ZERO, &mut bytes).unwrap();
        assert_eq!(bytes, [0x73; 512]);
        disk.discard(whole_cluster).unwrap();
        drop(disk);
        overlay.check();
        overlay.qemu(
            "QEMU_IO",
            "qemu-io",
            &["-f", "qcow2", "-c", "read -P 0 0 512"],
        );
        assert_eq!(fs::read(&parent.0).unwrap(), [0x73; 32 * 1024]);
    }
}

#[test]
fn amends_lazy_refcounts_without_changing_guest_data() {
    use rusty_box_bximage::qcow2::Header;
    use rusty_box_bximage::qcow2::write::{AmendFault, RefcountMode, WriteError};

    let capacity = GuestCapacity::from_bytes(1024 * 1024).unwrap();
    let v2 = TempImage::new();
    let mut image = WritableImage::open(
        create(
            v2.create(),
            CreateOptions::v2(capacity, ClusterBits::DEFAULT),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        image.amend_refcount_mode(RefcountMode::Lazy),
        Err(WriteError::Amend(AmendFault::LazyNeedsVersion3))
    ));
    assert!(matches!(
        image.amend_refcount_width(RefcountWidth::Eight),
        Err(WriteError::Amend(AmendFault::RefcountWidthNeedsVersion3 {
            requested: RefcountWidth::Eight
        }))
    ));
    drop(image);
    v2.check();

    let v3 = TempImage::new();
    let mut image =
        WritableImage::open(create(v3.create(), CreateOptions::new(capacity)).unwrap()).unwrap();
    image.amend_refcount_mode(RefcountMode::Lazy).unwrap();
    image.write(GuestOffset::ZERO, &[0x63; 512]).unwrap();
    drop(image);
    assert!(
        Header::read(&mut v3.open())
            .unwrap()
            .features()
            .compatible()
            .lazy_refcounts()
    );
    v3.qemu(
        "QEMU_IMG",
        "qemu-img",
        &["amend", "-o", "lazy_refcounts=off"],
    );
    assert!(
        !Header::read(&mut v3.open())
            .unwrap()
            .features()
            .compatible()
            .lazy_refcounts()
    );
    v3.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 99 0 512"],
    );
    v3.check();
}

#[test]
fn repacks_refcounts_with_shared_data_and_snapshot_roots() {
    use rusty_box_bximage::qcow2::Header;
    use rusty_box_bximage::qcow2::write::{AmendFault, WriteError};

    let path = TempImage::new();
    drop(
        create(
            path.create(),
            CreateOptions::v3(
                GuestCapacity::from_bytes(2 * 1024 * 1024).unwrap(),
                Layout::Standard(ClusterBits::from_encoded(9).unwrap()),
                RefcountWidth::Sixteen,
            ),
        )
        .unwrap(),
    );
    path.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "write -P 97 0 256k"],
    );
    path.qemu("QEMU_IMG", "qemu-img", &["snapshot", "-c", "before"]);
    path.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "write -P 98 0 512"],
    );

    let original = fs::read(&path.0).unwrap();
    let mut image = WritableImage::open(path.open()).unwrap();
    assert!(matches!(
        image.amend_refcount_width(RefcountWidth::One),
        Err(WriteError::Amend(AmendFault::RefcountWidthTooSmall {
            count,
            requested: RefcountWidth::One,
            ..
        })) if count.count() > 1
    ));
    assert_eq!(fs::read(&path.0).unwrap(), original);
    drop(image);

    for width in [
        RefcountWidth::Two,
        RefcountWidth::SixtyFour,
        RefcountWidth::Four,
        RefcountWidth::Eight,
    ] {
        let mut image = WritableImage::open(path.open()).unwrap();
        image.amend_refcount_width(width).unwrap();
        let mut data = [0; 512];
        image.read(GuestOffset::ZERO, &mut data).unwrap();
        assert_eq!(data, [0x62; 512]);
        image
            .read(GuestOffset::from_bytes(255 * 1024), &mut data)
            .unwrap();
        assert_eq!(data, [0x61; 512]);
        drop(image);
        assert_eq!(
            Header::read(&mut path.open()).unwrap().refcount_width(),
            width
        );
        path.check();
    }

    path.qemu("QEMU_IMG", "qemu-img", &["amend", "-o", "refcount_bits=32"]);
    assert_eq!(
        Header::read(&mut path.open()).unwrap().refcount_width(),
        RefcountWidth::ThirtyTwo
    );
    let mut image = WritableImage::open(path.open()).unwrap();
    image.write(GuestOffset::ZERO, &[0x63; 512]).unwrap();
    drop(image);
    path.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 99 0 512"],
    );
    path.qemu("QEMU_IMG", "qemu-img", &["snapshot", "-a", "before"]);
    path.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 97 0 256k"],
    );
    path.check();
    path.qemu("QEMU_IMG", "qemu-img", &["snapshot", "-d", "before"]);
    let mut image = WritableImage::open(path.open()).unwrap();
    image.amend_refcount_width(RefcountWidth::One).unwrap();
    drop(image);
    assert_eq!(
        Header::read(&mut path.open()).unwrap().refcount_width(),
        RefcountWidth::One
    );
    path.check();
}

#[test]
fn writing_after_refcount_repack_does_not_reuse_an_unmapped_refcount_group() {
    use rusty_box_bximage::disk::{ByteCount, GuestRange};
    use rusty_box_bximage::qcow2::Header;
    use rusty_box_bximage::qcow2::write::{Preallocation, create_preallocated};

    let path = TempImage::new();
    let bits = ClusterBits::from_encoded(9).unwrap();
    let cluster = bits.size().bytes();
    let capacity = GuestCapacity::from_bytes(1 << 20).unwrap();
    let options = CreateOptions::v3(capacity, Layout::Standard(bits), RefcountWidth::Sixteen);
    let mut store = create_preallocated(path.create(), options, Preallocation::Metadata).unwrap();
    let l1 = Header::read(&mut store).unwrap().active_l1().offset();
    let mut encoded = [0; 8];
    store.read_exact_at(l1, &mut encoded).unwrap();
    let l2 = FileOffset::from_bytes(u64::from_be_bytes(encoded) & 0x00FF_FFFF_FFFF_FE00);
    store.read_exact_at(l2, &mut encoded).unwrap();
    let first_payload = (u64::from_be_bytes(encoded) & 0x00FF_FFFF_FFFF_FE00) / cluster;
    let entries_in_new_block = cluster * 8 / u64::from(RefcountWidth::SixtyFour.bits());
    let first_complete_group = first_payload.div_ceil(entries_in_new_block) * entries_in_new_block;
    let first_guest_sector = first_complete_group - first_payload;
    let range = GuestRange::checked(
        GuestOffset::from_bytes(first_guest_sector * cluster),
        ByteCount::from_bytes(entries_in_new_block * cluster),
        capacity,
    )
    .unwrap();

    let mut image = WritableImage::open(store).unwrap();
    image.discard(range).unwrap();
    image
        .amend_refcount_width(RefcountWidth::SixtyFour)
        .unwrap();
    image.write(range.start(), &[0xA7; 512]).unwrap();
    drop(image);
    let command = format!("read -P 167 {} 512", range.start().bytes());
    path.qemu("QEMU_IO", "qemu-io", &["-f", "qcow2", "-c", &command]);
    path.check();
}

#[test]
fn zero_discard_and_overlap_copy_preserve_boundaries() {
    use rusty_box_bximage::disk::{ByteCount, GuestRange};
    use rusty_box_bximage::qcow2::write::WriteZeroes;

    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(1 << 20).unwrap();
    let options = CreateOptions::v3(
        capacity,
        Layout::Standard(ClusterBits::from_encoded(9).unwrap()),
        RefcountWidth::Sixteen,
    );
    let store = create(image.create(), options).unwrap();
    let mut disk = WritableImage::open(store).unwrap();
    let payload: Vec<u8> = (0..4096)
        .map(|offset| ((offset >> 3) & 255) as u8)
        .collect();
    disk.write(GuestOffset::ZERO, &payload).unwrap();

    let source =
        GuestRange::checked(GuestOffset::ZERO, ByteCount::from_bytes(3072), capacity).unwrap();
    disk.copy_within(source, GuestOffset::from_bytes(512))
        .unwrap();
    let mut actual = vec![0; 3072];
    disk.read(GuestOffset::from_bytes(512), &mut actual)
        .unwrap();
    assert_eq!(actual[..], payload[..3072]);

    let zero = GuestRange::checked(
        GuestOffset::from_bytes(511),
        ByteCount::from_bytes(514),
        capacity,
    )
    .unwrap();
    disk.write_zeroes(zero, WriteZeroes::AllowUnmap).unwrap();
    let trim = GuestRange::checked(
        GuestOffset::from_bytes(1024),
        ByteCount::from_bytes(512),
        capacity,
    )
    .unwrap();
    disk.discard(trim).unwrap();
    drop(disk);
    image.check();
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 0 511 1025"],
    );
}

#[test]
fn resize_trims_active_mappings_and_leaves_snapshot_geometry_intact() {
    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let options = CreateOptions::v3(
        capacity,
        Layout::Standard(ClusterBits::from_encoded(9).unwrap()),
        RefcountWidth::Sixteen,
    );
    drop(create(image.create(), options).unwrap());
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &[
            "-f",
            "qcow2",
            "-c",
            "write -P 90 32768 512",
            "-c",
            "write -P 34 4194304 512",
        ],
    );
    image.qemu("QEMU_IMG", "qemu-img", &["snapshot", "-c", "original"]);

    let mut disk = WritableImage::open(image.open()).unwrap();
    let shrink = GuestCapacity::from_bytes(32768 + 512).unwrap();
    disk.resize(shrink).unwrap();
    assert_eq!(disk.capacity(), shrink);
    disk.resize(capacity).unwrap();
    let mut bytes = [0; 512];
    disk.read(GuestOffset::from_bytes(32768), &mut bytes)
        .unwrap();
    assert_eq!(bytes, [90; 512]);
    disk.read(GuestOffset::from_bytes(4 * 1024 * 1024), &mut bytes)
        .unwrap();
    assert_eq!(bytes, [0; 512]);
    drop(disk);

    image.check();
    image.qemu("QEMU_IMG", "qemu-img", &["snapshot", "-a", "original"]);
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 34 4194304 512"],
    );
    image.check();
}

#[test]
fn hosted_writer_verifies_a_large_image_with_shared_snapshot_clusters() {
    use rusty_box_bximage::disk::DiskAccess;
    use rusty_box_bximage::files::{self, FileImage};

    let image = TempImage::new();
    // 512-byte clusters put this image beyond the hosted in-memory index.
    image.qemu(
        "QEMU_IMG",
        "qemu-img",
        &[
            "create",
            "-f",
            "qcow2",
            "-o",
            "cluster_size=512,preallocation=full,size=24M",
        ],
    );
    image.qemu("QEMU_IMG", "qemu-img", &["snapshot", "-c", "original"]);
    let FileImage::Qcow2(mut disk) = files::open(&image.0, DiskAccess::ReadWrite).unwrap() else {
        panic!("expected QCOW2");
    };
    let sector = GuestOffset::from_bytes(20 * 1024 * 1024);
    disk.write(sector, &[0x96; 512]).unwrap();
    disk.flush().unwrap();
    drop(disk);

    image.check();
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 150 20M 512"],
    );
    image.qemu("QEMU_IMG", "qemu-img", &["snapshot", "-a", "original"]);
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 0 20M 512"],
    );
}

#[test]
#[cfg(target_os = "linux")]
fn hosted_writer_excludes_qemu_until_released() {
    use rusty_box_bximage::disk::DiskAccess;
    use rusty_box_bximage::files;

    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    files::create(&image.0, CreateOptions::new(capacity)).unwrap();
    let attached = files::open(&image.0, DiskAccess::ReadWrite).unwrap();
    let executable = std::env::var_os("QEMU_IO").unwrap_or_else(|| "qemu-io".into());
    use std::process::Stdio;
    use std::thread;
    use std::time::{Duration, Instant};
    let mut process = Command::new(executable)
        .args(["-f", "qcow2", "-c", "write -P 90 0 512"])
        .arg(&image.0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = process.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            process.kill().unwrap();
            process.wait().unwrap();
            panic!("QEMU did not promptly refuse a held writable image lock");
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert!(!status.success());
    drop(attached);
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "write -P 90 0 512"],
    );
}

#[test]
fn writes_extended_l2_records_qemu_reads() {
    use rusty_box_bximage::qcow2::ExtendedClusterBits;

    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let bits = ExtendedClusterBits::new(ClusterBits::from_encoded(14).unwrap()).unwrap();
    let options = CreateOptions::v3(capacity, Layout::Extended(bits), RefcountWidth::Sixteen);
    let store = create(image.create(), options).unwrap();
    let mut disk = WritableImage::open(store).unwrap();
    disk.write(GuestOffset::from_bytes(16_384 - 256), &[0xC8; 512])
        .unwrap();
    drop(disk);

    image.check();
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &[
            "-f",
            "qcow2",
            "-c",
            "read -P 0 0 16128",
            "-c",
            "read -P 200 16128 512",
            "-c",
            "read -P 0 16640 512",
        ],
    );
}

#[test]
fn rejects_stale_refcounts_beyond_the_end_of_the_store() {
    use rusty_box_bximage::qcow2::write::{WriteError, WriteMappingFault};

    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let mut store = create(image.create(), CreateOptions::new(capacity)).unwrap();
    // The creation layout puts its only refcount block at cluster 2. A
    // nonzero entry for cluster 80 claims storage beyond the file length.
    let leaked = FileOffset::from_bytes(2 * 65_536 + 80 * 2);
    store.write_all_at(leaked, &1u16.to_be_bytes()).unwrap();
    assert!(matches!(
        WritableImage::open(store),
        Err(WriteError::Mapping(WriteMappingFault::RefcountMismatch { offset, expected, actual }))
            if offset.bytes() == 80 * 65_536 && expected.count() == 0 && actual.count() == 1
    ));
}

#[test]
fn explicit_refcount_repair_leaves_the_active_disk_and_clears_dirty() {
    use rusty_box_bximage::qcow2::write::{RepairMode, check, repair};
    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let store = create(image.create(), CreateOptions::new(capacity)).unwrap();
    let mut disk = WritableImage::open(store).unwrap();
    disk.write(GuestOffset::ZERO, &[0x5A; 512]).unwrap();
    let mut store = disk.into_store();

    // Inject an overcount in the initial header reference and an undercount
    // for the active L1 cluster. Neither should change the mapped data.
    store
        .write_all_at(FileOffset::from_bytes(2 * 65_536), &2u16.to_be_bytes())
        .unwrap();
    store
        .write_all_at(
            FileOffset::from_bytes(2 * 65_536 + 3 * 2),
            &0u16.to_be_bytes(),
        )
        .unwrap();
    store
        .write_all_at(FileOffset::from_bytes(72), &1u64.to_be_bytes())
        .unwrap();
    let report = check(&mut store).unwrap();
    assert_eq!(report.overcounted().count(), 1);
    assert_eq!(report.undercounted().count(), 1);
    assert!(repair(&mut store, RepairMode::Leaks).is_err());
    let after_refusal = check(&mut store).unwrap();
    assert_eq!(after_refusal, report);
    assert_eq!(repair(&mut store, RepairMode::Refcounts).unwrap(), report);

    let mut disk = WritableImage::open(store).unwrap();
    let mut data = [0; 512];
    disk.read(GuestOffset::ZERO, &mut data).unwrap();
    assert_eq!(data, [0x5A; 512]);
    drop(disk);
    image.check();
}

#[test]
fn exchanges_compressed_deflate_writes_with_qemu_and_edits_them() {
    use rusty_box_bximage::qcow2::OwnedCompression;
    use rusty_box_bximage::qcow2::write::{CompressedWrite, DeflateEncoder};

    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let store = create(image.create(), CreateOptions::new(capacity)).unwrap();
    let codec = OwnedCompression::new();
    let mut disk = WritableImage::open_with_compression(store, codec).unwrap();
    let mut encoder = DeflateEncoder::new();
    let data = vec![0xC8; 65536];
    let mut scratch = vec![0; 65536];
    let outcome = disk
        .write_compressed(GuestOffset::ZERO, &data, &mut scratch, &mut encoder)
        .unwrap();
    assert!(matches!(outcome, CompressedWrite::Compressed { encoded }
        if encoded.bytes() > 0 && encoded.bytes() < 1024));
    drop(disk);

    image.check();
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 200 0 65536"],
    );

    let codec = OwnedCompression::new();
    let mut disk = WritableImage::open_with_compression(image.open(), codec).unwrap();
    disk.write(GuestOffset::from_bytes(128), &[0x42; 4])
        .unwrap();
    let mut output = [0; 8];
    disk.read(GuestOffset::from_bytes(126), &mut output)
        .unwrap();
    assert_eq!(output, [200, 200, 66, 66, 66, 66, 200, 200]);
    drop(disk);
    image.check();
}

#[test]
fn updates_qemu_persistent_dirty_bitmap() {
    use rusty_box_bximage::qcow2::write::{BitmapBit, BitmapName, BitmapTracking, bitmap_bit};
    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    drop(create(image.create(), CreateOptions::new(capacity)).unwrap());
    let executable = std::env::var_os("QEMU_IMG").unwrap_or_else(|| "qemu-img".into());
    let result = Command::new(executable)
        .args(["bitmap", "--add", "-g", "4096"])
        .arg(&image.0)
        .arg("tracking")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );

    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "write -P 90 8192 512"],
    );
    let name = BitmapName::new(b"tracking").unwrap();
    let mut store = image.open();
    assert_eq!(
        bitmap_bit(&mut store, name, GuestOffset::ZERO).unwrap(),
        BitmapBit::Clean
    );
    assert_eq!(
        bitmap_bit(&mut store, name, GuestOffset::from_bytes(8192)).unwrap(),
        BitmapBit::Dirty
    );

    let mut disk = WritableImage::open(store).unwrap();
    disk.write(GuestOffset::from_bytes(4095), &[0xC8; 2])
        .unwrap();
    disk.set_bitmap_tracking(name, BitmapTracking::Disabled)
        .unwrap();
    disk.write(GuestOffset::from_bytes(12_288), &[0xC8; 2])
        .unwrap();
    let mut store = disk.into_store();
    for at in [0, 4096, 8192] {
        assert_eq!(
            bitmap_bit(&mut store, name, GuestOffset::from_bytes(at)).unwrap(),
            BitmapBit::Dirty
        );
    }
    assert_eq!(
        bitmap_bit(&mut store, name, GuestOffset::from_bytes(12_288)).unwrap(),
        BitmapBit::Clean
    );
    drop(store);
    image.check();

    let mut disk = WritableImage::open(image.open()).unwrap();
    disk.clear_bitmap(name).unwrap();
    let mut store = disk.into_store();
    assert_eq!(
        bitmap_bit(&mut store, name, GuestOffset::ZERO).unwrap(),
        BitmapBit::Clean
    );
    drop(store);
    image.check();
}

#[test]
fn merges_bitmaps_across_qemu_images_with_different_geometries() {
    use rusty_box_bximage::disk::{ByteCount, GuestRange};
    use rusty_box_bximage::files;
    use rusty_box_bximage::qcow2::write::{
        BitmapBit, BitmapFault, BitmapName, WriteError, WriteZeroes, bitmap_bit,
    };

    fn add_bitmap(image: &TempImage, name: &str, granularity: &str) {
        let output =
            Command::new(std::env::var_os("QEMU_IMG").unwrap_or_else(|| "qemu-img".into()))
                .args(["bitmap", "--add", "-g", granularity])
                .arg(&image.0)
                .arg(name)
                .output()
                .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    fn qemu_merge(source: &TempImage, from: &str, destination: &TempImage, to: &str) {
        let output =
            Command::new(std::env::var_os("QEMU_IMG").unwrap_or_else(|| "qemu-img".into()))
                .args(["bitmap", "--merge", from, "-F", "qcow2", "-b"])
                .arg(&source.0)
                .arg(&destination.0)
                .arg(to)
                .output()
                .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    let source = TempImage::new();
    source.qemu(
        "QEMU_IMG",
        "qemu-img",
        &[
            "create",
            "-f",
            "qcow2",
            "-o",
            "cluster_size=512,size=7340544",
        ],
    );
    add_bitmap(&source, "fine", "512");
    source.qemu(
        "QEMU_IO",
        "qemu-io",
        &[
            "-f",
            "qcow2",
            "-c",
            "write -P 1 512 512",
            "-c",
            "write -P 2 2096640 512",
            "-c",
            "write -P 3 7340032 512",
        ],
    );
    // QEMU reads compact all-ones pages and serializes its own dirty pages as data.
    let mut source_writer = WritableImage::open(source.open()).unwrap();
    let full_page = GuestRange::checked(
        GuestOffset::from_bytes(2 << 20),
        ByteCount::from_bytes(2 << 20),
        source_writer.capacity(),
    )
    .unwrap();
    source_writer
        .write_zeroes(full_page, WriteZeroes::AllowUnmap)
        .unwrap();
    drop(source_writer);

    let reference = TempImage::new();
    let destination = TempImage::new();
    let hosted = TempImage::new();
    let readback = TempImage::new();
    for image in [&reference, &destination, &hosted, &readback] {
        image.qemu(
            "QEMU_IMG",
            "qemu-img",
            &[
                "create",
                "-f",
                "qcow2",
                "-o",
                "cluster_size=4096,size=7340544",
            ],
        );
        add_bitmap(image, "coarse", "4096");
    }
    for image in [&reference, &destination, &hosted] {
        image.qemu(
            "QEMU_IO",
            "qemu-io",
            &["-f", "qcow2", "-c", "write -P 4 8192 512"],
        );
    }
    let fine = BitmapName::new(b"fine").unwrap();
    let coarse = BitmapName::new(b"coarse").unwrap();
    let mut disk = WritableImage::open(destination.open()).unwrap();

    let short = TempImage::new();
    short.qemu(
        "QEMU_IMG",
        "qemu-img",
        &["create", "-f", "qcow2", "-o", "size=4M"],
    );
    assert!(matches!(
        disk.merge_bitmap_from(&mut short.open(), fine, coarse),
        Err(WriteError::Bitmap(BitmapFault::CapacityMismatch {
            source_capacity,
            destination_capacity,
        })) if source_capacity.bytes() == 4 << 20 && destination_capacity.bytes() == 7_340_544
    ));

    let malformed = TempImage::new();
    fs::copy(&source.0, &malformed.0).unwrap();
    let mut broken = malformed.open();
    let directory = rusty_box_bximage::qcow2::Header::read(&mut broken)
        .unwrap()
        .bitmap_directory()
        .unwrap();
    let mut table = [0; 8];
    broken
        .read_exact_at(directory.offset(), &mut table)
        .unwrap();
    let table_start = u64::from_be_bytes(table);
    let mut compact_pages = [0; 16];
    broken
        .read_exact_at(FileOffset::from_bytes(table_start + 8), &mut compact_pages)
        .unwrap();
    assert_eq!(compact_pages[..8], 1u64.to_be_bytes());
    assert_eq!(compact_pages[8..], 0u64.to_be_bytes());
    // Earlier runs would be applied before this page if validation were deferred.
    let slot = FileOffset::from_bytes(table_start + 24);
    broken.write_all_at(slot, &2u64.to_be_bytes()).unwrap();

    let original_destination = fs::read(&destination.0).unwrap();
    assert!(matches!(
        disk.merge_bitmap_from(&mut broken, fine, coarse),
        Err(WriteError::Bitmap(BitmapFault::TableEntry { offset })) if offset == slot
    ));
    assert_eq!(fs::read(&destination.0).unwrap(), original_destination);

    let original_source = fs::read(&source.0).unwrap();
    disk.merge_bitmap_from(&mut FileStore(File::open(&source.0).unwrap()), fine, coarse)
        .unwrap();
    drop(disk);
    files::merge_qcow2_bitmap(&source.0, fine, &hosted.0, coarse).unwrap();
    assert!(matches!(
        files::merge_qcow2_bitmap(&source.0, fine, &source.0, fine),
        Err(files::FileImageError::Lock { .. })
    ));
    assert_eq!(fs::read(&source.0).unwrap(), original_source);
    destination.check();

    qemu_merge(&source, "fine", &reference, "coarse");
    qemu_merge(&hosted, "coarse", &readback, "coarse");
    let mut files = [
        destination.open(),
        hosted.open(),
        reference.open(),
        readback.open(),
    ];
    for offset in (0..7_340_544).step_by(4096) {
        let expected =
            if [0, 8192, 7_340_032].contains(&offset) || (2_093_056..4_194_304).contains(&offset) {
                BitmapBit::Dirty
            } else {
                BitmapBit::Clean
            };
        for file in &mut files {
            assert_eq!(
                bitmap_bit(file, coarse, GuestOffset::from_bytes(offset)).unwrap(),
                expected,
                "bitmap bit covering byte {offset}"
            );
        }
    }
}

#[test]
fn resizes_qemu_bitmaps_without_reviving_discarded_bits() {
    use rusty_box_bximage::qcow2::write::{BitmapBit, BitmapName, BitmapTracking, bitmap_bit};

    let image = TempImage::new();
    image.qemu(
        "QEMU_IMG",
        "qemu-img",
        &["create", "-f", "qcow2", "-o", "cluster_size=4096,size=40M"],
    );
    let executable = std::env::var_os("QEMU_IMG").unwrap_or_else(|| "qemu-img".into());
    for (name, granularity) in [("fine", "512"), ("coarse", "4096")] {
        let result = Command::new(&executable)
            .args(["bitmap", "--add", "-g", granularity])
            .arg(&image.0)
            .arg(name)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    }
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &[
            "-f",
            "qcow2",
            "-c",
            "write -z 0 16M",
            "-c",
            "write -P 7 32M 512",
        ],
    );

    let fine = BitmapName::new(b"fine").unwrap();
    let coarse = BitmapName::new(b"coarse").unwrap();
    let mut disk = WritableImage::open(image.open()).unwrap();
    disk.set_bitmap_tracking(coarse, BitmapTracking::Disabled)
        .unwrap();
    disk.resize(GuestCapacity::from_bytes(8 * 1024 * 1024 + 512).unwrap())
        .unwrap();
    drop(disk);
    image.check();

    let mut disk = WritableImage::open(image.open()).unwrap();
    disk.resize(GuestCapacity::from_bytes(72 * 1024 * 1024).unwrap())
        .unwrap();
    drop(disk);
    image.check();

    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "write -P 9 64M 512"],
    );
    let mut store = image.open();
    for (bitmap, at, expected) in [
        (fine, 0, BitmapBit::Dirty),
        (fine, 8_388_608, BitmapBit::Dirty),
        (fine, 8_389_120, BitmapBit::Clean),
        (fine, 33_554_432, BitmapBit::Clean),
        (fine, 67_108_864, BitmapBit::Dirty),
        (coarse, 8_388_608, BitmapBit::Dirty),
        (coarse, 8_392_704, BitmapBit::Clean),
        (coarse, 33_554_432, BitmapBit::Clean),
        (coarse, 67_108_864, BitmapBit::Clean),
    ] {
        assert_eq!(
            bitmap_bit(&mut store, bitmap, GuestOffset::from_bytes(at)).unwrap(),
            expected,
            "{bitmap:?} at {at}"
        );
    }
    drop(store);
    image.check();
}

#[test]
fn applying_larger_snapshot_resizes_enabled_and_disabled_bitmaps() {
    use rusty_box_bximage::qcow2::write::{
        BitmapBit, BitmapGranularity, BitmapName, BitmapTracking, SnapshotCapture, bitmap_bit,
    };
    use rusty_box_bximage::qcow2::{
        SnapshotId, SnapshotKey, SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds,
        VmClockNanos,
    };

    let image = TempImage::new();
    let original = GuestCapacity::from_bytes(4 * 1024 * 1024).unwrap();
    let smaller = GuestCapacity::from_bytes(1024 * 1024).unwrap();
    let restored_offset = GuestOffset::from_bytes(3 * 1024 * 1024);
    let options = CreateOptions::v3(
        original,
        Layout::Standard(ClusterBits::from_encoded(9).unwrap()),
        RefcountWidth::Sixteen,
    );
    let store = create(image.create(), options).unwrap();
    let mut disk = WritableImage::open(store).unwrap();
    let enabled = BitmapName::new(b"enabled").unwrap();
    let disabled = BitmapName::new(b"disabled").unwrap();
    let granularity = BitmapGranularity::from_bits(9).unwrap();
    disk.add_bitmap(enabled, granularity, BitmapTracking::Enabled)
        .unwrap();
    disk.add_bitmap(disabled, granularity, BitmapTracking::Enabled)
        .unwrap();
    disk.write(GuestOffset::ZERO, &[0x35; 512]).unwrap();
    disk.set_bitmap_tracking(disabled, BitmapTracking::Disabled)
        .unwrap();
    disk.write(restored_offset, &[0xA7; 512]).unwrap();
    let name = SnapshotName::new(b"large").unwrap();
    let time = SnapshotTime::new(UnixSeconds::new(42), SubsecondNanos::new(0).unwrap());
    disk.create_snapshot(SnapshotCapture::new(
        SnapshotId::new(b"1").unwrap(),
        name,
        time,
        VmClockNanos::new(0),
    ))
    .unwrap();
    disk.resize(smaller).unwrap();
    disk.apply_snapshot(SnapshotKey::Name(name)).unwrap();
    assert_eq!(disk.capacity(), original);

    let mut bytes = [0; 512];
    disk.read(restored_offset, &mut bytes).unwrap();
    assert_eq!(bytes, [0xA7; 512]);
    let mut store = disk.into_store();
    assert_eq!(
        bitmap_bit(&mut store, enabled, restored_offset).unwrap(),
        BitmapBit::Dirty
    );
    assert_eq!(
        bitmap_bit(&mut store, disabled, restored_offset).unwrap(),
        BitmapBit::Clean
    );
    assert_eq!(
        bitmap_bit(&mut store, disabled, GuestOffset::ZERO).unwrap(),
        BitmapBit::Dirty
    );
    drop(store);
    image.check();
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 167 3M 512"],
    );
}

#[test]
fn refuses_an_oversized_bitmap_resize_before_changing_the_image() {
    use rusty_box_bximage::qcow2::write::{
        BitmapFault, BitmapGranularity, BitmapName, BitmapTracking, WriteError,
    };

    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(4 * 1024 * 1024).unwrap();
    let options = CreateOptions::v3(
        capacity,
        Layout::Standard(ClusterBits::from_encoded(12).unwrap()),
        RefcountWidth::Sixteen,
    );
    let store = create(image.create(), options).unwrap();
    let mut disk = WritableImage::open(store).unwrap();
    let name = BitmapName::new(b"fine").unwrap();
    disk.add_bitmap(
        name,
        BitmapGranularity::from_bits(9).unwrap(),
        BitmapTracking::Enabled,
    )
    .unwrap();
    let before = fs::read(&image.0).unwrap();
    let oversized = GuestCapacity::from_bytes((2 << 40) + 512).unwrap();
    assert!(matches!(
        disk.resize(oversized),
        Err(WriteError::Bitmap(BitmapFault::BitmapSize { .. }))
    ));
    assert_eq!(fs::read(&image.0).unwrap(), before);
    disk.resize(GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap())
        .unwrap();
    drop(disk);
    image.check();
}

#[test]
fn preserves_qemu_packed_compressed_clusters_across_snapshot_updates() {
    use rusty_box_bximage::qcow2::write::SnapshotCapture;
    use rusty_box_bximage::qcow2::{
        OwnedCompression, SnapshotId, SnapshotKey, SnapshotName, SnapshotTime, SubsecondNanos,
        UnixSeconds, VmClockNanos,
    };

    let raw = TempImage::new();
    let mut store = raw.create();
    for index in 0..4 {
        let data = vec![40 + index as u8; 65536];
        store
            .write_all_at(FileOffset::from_bytes(index * 65536), &data)
            .unwrap();
    }
    drop(store);
    let image = TempImage::new();
    image.qemu(
        "QEMU_IMG",
        "qemu-img",
        &[
            "convert",
            "-f",
            "raw",
            "-O",
            "qcow2",
            "-o",
            "compression_type=zlib",
            "-c",
            raw.0.to_str().unwrap(),
        ],
    );
    image.check();
    let mut disk =
        WritableImage::open_with_compression(image.open(), OwnedCompression::new()).unwrap();

    let id = SnapshotId::new(b"1").unwrap();
    let name = SnapshotName::new(b"anchor").unwrap();
    let timestamp = SnapshotTime::new(UnixSeconds::new(1), SubsecondNanos::new(0).unwrap());
    disk.create_snapshot(SnapshotCapture::new(
        id,
        name,
        timestamp,
        VmClockNanos::new(7),
    ))
    .unwrap();
    disk.write(GuestOffset::from_bytes(65_532), &[94; 8])
        .unwrap();

    let mut unaffected = [0; 8];
    disk.read(GuestOffset::from_bytes(2 * 65536), &mut unaffected)
        .unwrap();
    assert_eq!(unaffected, [42; 8]);

    disk.apply_snapshot(SnapshotKey::Name(name)).unwrap();
    disk.read(GuestOffset::from_bytes(65_532), &mut unaffected)
        .unwrap();
    assert_eq!(unaffected, [40, 40, 40, 40, 41, 41, 41, 41]);
    disk.delete_snapshot(SnapshotKey::Id(id)).unwrap();
    drop(disk);
    image.check();
}

#[test]
fn creates_and_removes_bitmap_directory_entries() {
    use rusty_box_bximage::qcow2::write::{
        BitmapBit, BitmapGranularity, BitmapName, BitmapTracking, bitmap_bit,
    };
    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let store = create(image.create(), CreateOptions::new(capacity)).unwrap();
    let mut disk = WritableImage::open(store).unwrap();
    let source = BitmapName::new(b"ours").unwrap();
    let sibling = BitmapName::new(b"sibling").unwrap();
    let granularity = BitmapGranularity::from_bits(12).unwrap();
    disk.add_bitmap(source, granularity, BitmapTracking::Enabled)
        .unwrap();
    disk.add_bitmap(sibling, granularity, BitmapTracking::Disabled)
        .unwrap();
    drop(disk);
    image.check();
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "write -P 90 8192 512"],
    );

    let mut store = image.open();
    let at = GuestOffset::from_bytes(8192);
    assert_eq!(
        bitmap_bit(&mut store, source, at).unwrap(),
        BitmapBit::Dirty
    );
    assert_eq!(
        bitmap_bit(&mut store, sibling, at).unwrap(),
        BitmapBit::Clean
    );
    let mut disk = WritableImage::open(store).unwrap();
    disk.merge_bitmaps(source, sibling).unwrap();
    let mut store = disk.into_store();
    assert_eq!(
        bitmap_bit(&mut store, sibling, at).unwrap(),
        BitmapBit::Dirty
    );
    let mut disk = WritableImage::open(store).unwrap();
    disk.remove_bitmap(sibling).unwrap();
    drop(disk);
    image.check();
    let mut disk = WritableImage::open(image.open()).unwrap();
    disk.remove_bitmap(source).unwrap();
    drop(disk);
    image.check();
}

#[test]
#[cfg(all(feature = "zstd-encoder", not(target_arch = "wasm32")))]
fn writes_qemu_readable_zstandard_clusters() {
    use rusty_box_bximage::qcow2::write::{CompressedWrite, ZstandardEncoder};
    use rusty_box_bximage::qcow2::{CompressionKind, OwnedCompression};

    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let layout = Layout::Standard(ClusterBits::DEFAULT);
    let options = CreateOptions::v3_with_compression(
        capacity,
        layout,
        RefcountWidth::Sixteen,
        CompressionKind::Zstandard,
    );
    let store = create(image.create(), options).unwrap();
    let mut disk = WritableImage::open_with_compression(store, OwnedCompression::new()).unwrap();
    let mut encoder = ZstandardEncoder::new();
    let data = vec![0x73; 65536];
    let mut scratch = vec![0; ZstandardEncoder::required(&data).bytes() as usize];
    let result = disk
        .write_compressed(GuestOffset::ZERO, &data, &mut scratch, &mut encoder)
        .unwrap();
    assert!(matches!(result, CompressedWrite::Compressed { encoded } if encoded.bytes() < 1024));
    let mut bytes = [0; 8];
    disk.read(GuestOffset::from_bytes(512), &mut bytes).unwrap();
    assert_eq!(bytes, [0x73; 8]);
    drop(disk);
    image.check();
    image.qemu(
        "QEMU_IO",
        "qemu-io",
        &["-f", "qcow2", "-c", "read -P 115 0 65536"],
    );
}

#[derive(Clone, Default)]
struct InterruptedStore {
    current: Vec<u8>,
    durable: Vec<u8>,
    before_cut: Option<usize>,
}

impl InterruptedStore {
    fn cut(&mut self) -> bool {
        match &mut self.before_cut {
            Some(left) if *left == 0 => true,
            Some(left) => {
                *left -= 1;
                false
            }
            None => false,
        }
    }

    fn from_durable(bytes: Vec<u8>) -> Self {
        Self {
            current: bytes.clone(),
            durable: bytes,
            before_cut: None,
        }
    }
}

impl ReadStore for InterruptedStore {
    type Error = io::Error;

    fn length(&self) -> io::Result<FileLength> {
        Ok(FileLength::from_bytes(self.current.len() as u64))
    }

    fn read_exact_at(&mut self, offset: FileOffset, out: &mut [u8]) -> io::Result<()> {
        let start = offset.bytes() as usize;
        let source = self
            .current
            .get(start..start + out.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        out.copy_from_slice(source);
        Ok(())
    }
}

impl WriteStore for InterruptedStore {
    fn write_all_at(&mut self, offset: FileOffset, data: &[u8]) -> io::Result<()> {
        let at = offset.bytes() as usize;
        if self.cut() {
            // A short write may reach storage even without the caller's
            // barrier. Preserve only half the requested bytes in that case.
            let half = data.len() / 2;
            if self.durable.len() < at + half {
                self.durable.resize(at + half, 0);
            }
            self.durable[at..at + half].copy_from_slice(&data[..half]);
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        let target = self
            .current
            .get_mut(at..at + data.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        target.copy_from_slice(data);
        Ok(())
    }

    fn resize(&mut self, length: FileLength) -> io::Result<()> {
        if self.cut() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        self.current.resize(length.bytes() as usize, 0);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.cut() {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        self.durable.clone_from(&self.current);
        Ok(())
    }
}

#[test]
fn every_write_cut_keeps_clean_old_or_new_data_or_requires_recovery() {
    use rusty_box_bximage::qcow2::write::{WritableProfileFault, WriteError};

    let capacity = GuestCapacity::from_bytes(1 << 20).unwrap();
    let options = CreateOptions::v3(
        capacity,
        Layout::Standard(ClusterBits::from_encoded(9).unwrap()),
        RefcountWidth::Sixteen,
    );
    let store = create(InterruptedStore::default(), options).unwrap();
    let mut disk = WritableImage::open(store).unwrap();
    let at = GuestOffset::ZERO;
    disk.write(at, &[0x5A; 512]).unwrap();
    let baseline = disk.into_store();

    let mut crossed_every_cut = false;
    for cut in 0..64 {
        let mut store = baseline.clone();
        store.before_cut = Some(cut);
        let mut disk = WritableImage::open(store).unwrap();
        let write = disk.write(at, &[0xC8; 512]);
        if write.is_err() {
            assert!(matches!(disk.flush(), Err(WriteError::WriterNeedsRecovery)));
        }
        let persisted = InterruptedStore::from_durable(disk.into_store().durable);
        match WritableImage::open(persisted) {
            Ok(mut fresh) => {
                let mut data = [0; 512];
                fresh.read(at, &mut data).unwrap();
                assert!(data == [0x5A; 512] || data == [0xC8; 512]);
            }
            Err(WriteError::Profile(WritableProfileFault::NeedsRepair)) => assert!(write.is_err()),
            Err(error) => panic!("unexpected failure after cut {cut}: {error}"),
        }
        if write.is_ok() {
            crossed_every_cut = true;
            break;
        }
    }
    assert!(crossed_every_cut);
}

#[test]
fn interrupted_refcount_amendment_can_reopen_or_requires_repair() {
    use rusty_box_bximage::qcow2::Image;
    use rusty_box_bximage::qcow2::write::{WritableProfileFault, WriteError};

    let options = CreateOptions::v3(
        GuestCapacity::from_bytes(1 << 20).unwrap(),
        Layout::Standard(ClusterBits::from_encoded(9).unwrap()),
        RefcountWidth::Sixteen,
    );
    let mut image =
        WritableImage::open(create(InterruptedStore::default(), options).unwrap()).unwrap();
    image.write(GuestOffset::ZERO, &[0xA7; 512]).unwrap();
    let baseline = image.into_store();
    let mut completed = false;
    for cut in 0..96 {
        let mut store = baseline.clone();
        store.before_cut = Some(cut);
        let mut image = WritableImage::open(store).unwrap();
        let result = image.amend_refcount_width(RefcountWidth::SixtyFour);
        if result.is_err() {
            assert!(matches!(
                image.flush(),
                Err(WriteError::WriterNeedsRecovery)
            ));
        }
        let durable = image.into_store().durable;
        match WritableImage::open(InterruptedStore::from_durable(durable.clone())) {
            Ok(_) => {}
            Err(WriteError::Profile(WritableProfileFault::NeedsRepair)) => assert!(result.is_err()),
            Err(error) => panic!("unexpected failure after cut {cut}: {error}"),
        }
        let mut image = Image::open(InterruptedStore::from_durable(durable)).unwrap();
        let mut sector = [0; 512];
        image.read(GuestOffset::ZERO, &mut sector).unwrap();
        assert_eq!(sector, [0xA7; 512]);
        if result.is_ok() {
            assert_eq!(image.header().refcount_width(), RefcountWidth::SixtyFour);
            completed = true;
            break;
        }
    }
    assert!(completed);
}

#[test]
fn interrupted_version_upgrade_preserves_guest_and_snapshot_bytes() {
    use rusty_box_bximage::qcow2::write::{SnapshotCapture, WritableProfileFault, WriteError};
    use rusty_box_bximage::qcow2::{
        Header, Image, QcowVersion, SnapshotId, SnapshotKey, SnapshotName, SnapshotTime,
        SubsecondNanos, UnixSeconds, ViewSize, VmClockNanos,
    };

    let options = CreateOptions::v2(
        GuestCapacity::from_bytes(1 << 20).unwrap(),
        ClusterBits::from_encoded(9).unwrap(),
    );
    let store = create(InterruptedStore::default(), options).unwrap();
    let mut image = WritableImage::open(store).unwrap();
    let id = SnapshotId::new(b"1").unwrap();
    let name = SnapshotName::new(b"saved").unwrap();
    let timestamp = SnapshotTime::new(UnixSeconds::new(0), SubsecondNanos::new(0).unwrap());
    image.write(GuestOffset::ZERO, &[0xA7; 512]).unwrap();
    image
        .create_snapshot(SnapshotCapture::new(
            id,
            name,
            timestamp,
            VmClockNanos::new(0),
        ))
        .unwrap();
    image.write(GuestOffset::ZERO, &[0x52; 512]).unwrap();

    let mut baseline = image.into_store();
    let directory = Header::read(&mut baseline).unwrap().snapshots_offset();
    let mut entry = [0; 512];
    baseline.read_exact_at(directory, &mut entry).unwrap();
    let extra = u32::from_be_bytes(entry[36..40].try_into().unwrap()) as usize;
    entry.copy_within(40 + extra..40 + extra + 6, 40);
    entry[36..40].fill(0);
    baseline.write_all_at(directory, &entry).unwrap();
    baseline.flush().unwrap();

    let mut saw_v2_failure = false;
    let mut saw_dirty_v3 = false;
    for cut in 0..96 {
        let mut store = baseline.clone();
        store.before_cut = Some(cut);
        let mut disk = WritableImage::open(store).unwrap();
        let attempt = disk.upgrade_to_v3(&mut [0; 512]);
        if attempt.is_err() {
            assert!(matches!(disk.flush(), Err(WriteError::WriterNeedsRecovery)));
        }
        let durable = disk.into_store().durable;
        let mut image = Image::open(InterruptedStore::from_durable(durable.clone())).unwrap();
        let header = image.header();
        let mut sector = [0; 512];
        image.read(GuestOffset::ZERO, &mut sector).unwrap();
        assert_eq!(sector, [0x52; 512]);
        let mut saved = image
            .snapshot_view(SnapshotKey::Id(id), ViewSize::Saved)
            .unwrap();
        saved.read(GuestOffset::ZERO, &mut sector).unwrap();
        assert_eq!(sector, [0xA7; 512]);

        if attempt.is_ok() {
            assert_eq!(header.version(), QcowVersion::V3);
            assert!(!header.features().incompatible().dirty());
            assert!(saw_v2_failure && saw_dirty_v3);
            return;
        }
        saw_v2_failure |= header.version() == QcowVersion::V2;
        if header.features().incompatible().dirty() {
            saw_dirty_v3 = true;
            assert!(matches!(
                WritableImage::open(InterruptedStore::from_durable(durable)),
                Err(WriteError::Profile(WritableProfileFault::NeedsRepair))
            ));
        }
    }
    panic!("version upgrade never crossed all simulated failures");
}

#[derive(Clone, Copy)]
enum Publishing {
    BeforeRoot,
    AfterRoot,
}

struct FailingRootRefresh {
    store: FileStore,
    publishing: Publishing,
}

impl ReadStore for FailingRootRefresh {
    type Error = io::Error;

    fn length(&self) -> io::Result<FileLength> {
        self.store.length()
    }

    fn read_exact_at(&mut self, offset: FileOffset, out: &mut [u8]) -> io::Result<()> {
        if offset == FileOffset::ZERO && matches!(self.publishing, Publishing::AfterRoot) {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        self.store.read_exact_at(offset, out)
    }
}

impl WriteStore for FailingRootRefresh {
    fn write_all_at(&mut self, offset: FileOffset, data: &[u8]) -> io::Result<()> {
        self.store.write_all_at(offset, data)?;
        // QCOW2 active root publication writes size, L1 entries and L1 offset
        // together from the size field at byte 24.
        if offset.bytes() == 24 && data.len() == 24 {
            self.publishing = Publishing::AfterRoot;
        }
        Ok(())
    }

    fn resize(&mut self, length: FileLength) -> io::Result<()> {
        self.store.resize(length)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.store.flush()
    }
}

#[test]
fn failed_refresh_after_root_publication_poisoned_writer_preserves_snapshot() {
    use rusty_box_bximage::qcow2::write::{RepairMode, SnapshotCapture, WriteError, repair};
    use rusty_box_bximage::qcow2::{
        Image, SnapshotId, SnapshotKey, SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds,
        ViewSize, VmClockNanos,
    };

    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    let store = create(image.create(), CreateOptions::new(capacity)).unwrap();
    let mut disk = WritableImage::open(store).unwrap();
    let at = GuestOffset::from_bytes(4 * 1024 * 1024);
    disk.write(at, &[0x51; 512]).unwrap();
    let id = SnapshotId::new(b"1").unwrap();
    let saved = SnapshotName::new(b"saved").unwrap();
    let time = SnapshotTime::new(UnixSeconds::new(1), SubsecondNanos::new(0).unwrap());
    disk.create_snapshot(SnapshotCapture::new(id, saved, time, VmClockNanos::new(0)))
        .unwrap();

    let mut disk = WritableImage::open(FailingRootRefresh {
        store: disk.into_store(),
        publishing: Publishing::BeforeRoot,
    })
    .unwrap();
    let resized = GuestCapacity::from_bytes(1 << 20).unwrap();
    assert!(matches!(
        disk.resize(resized),
        Err(WriteError::ImageRead(_))
    ));
    assert!(matches!(disk.flush(), Err(WriteError::WriterNeedsRecovery)));
    let mut bytes = [0; 512];
    assert!(matches!(
        disk.read(GuestOffset::ZERO, &mut bytes),
        Err(WriteError::WriterNeedsRecovery)
    ));
    assert!(matches!(
        disk.write(GuestOffset::ZERO, &[0x55]),
        Err(WriteError::WriterNeedsRecovery)
    ));

    let store = disk.into_store().store;
    let mut durable = Image::open(store).unwrap();
    assert_eq!(durable.capacity(), resized);
    assert!(durable.header().features().incompatible().dirty());
    let mut view = durable
        .snapshot_view(SnapshotKey::Name(saved), ViewSize::Saved)
        .unwrap();
    assert_eq!(view.capacity(), capacity);
    view.read(at, &mut bytes).unwrap();
    assert_eq!(bytes, [0x51; 512]);

    let mut store = durable.into_store();
    repair(&mut store, RepairMode::Refcounts).unwrap();
    drop(store);
    image.check();
}

#[test]
fn rejects_partial_overruns_and_short_codec_scratch_before_mutation() {
    use rusty_box_bximage::disk::{AddressFault, ByteCount, GuestRange};
    use rusty_box_bximage::qcow2::write::{DeflateEncoder, EncodeFault, WriteError, WriteZeroes};

    let image = TempImage::new();
    let capacity = GuestCapacity::from_bytes(65_536).unwrap();
    let store = create(image.create(), CreateOptions::new(capacity)).unwrap();
    let pristine = fs::read(&image.0).unwrap();
    let mut disk = WritableImage::open(store).unwrap();
    let boundary = GuestOffset::from_bytes(capacity.bytes() - 4);
    let larger = GuestCapacity::from_bytes(2 * capacity.bytes()).unwrap();
    let crosses_end = GuestRange::checked(boundary, ByteCount::from_bytes(8), larger).unwrap();
    let valid_source =
        GuestRange::checked(GuestOffset::ZERO, ByteCount::from_bytes(8), capacity).unwrap();

    assert!(matches!(disk.write(boundary, &[0x51; 8]),
        Err(WriteError::Address(AddressFault::BeyondCapacity { capacity: actual, .. }))
            if actual == capacity));
    assert!(matches!(
        disk.write_zeroes(crosses_end, WriteZeroes::AllowUnmap),
        Err(WriteError::Address(AddressFault::BeyondCapacity { .. }))
    ));
    assert!(matches!(
        disk.discard(crosses_end),
        Err(WriteError::Address(AddressFault::BeyondCapacity { .. }))
    ));
    assert!(matches!(
        disk.copy_within(valid_source, boundary),
        Err(WriteError::Address(AddressFault::BeyondCapacity { .. }))
    ));
    assert!(matches!(
        disk.write(GuestOffset::from_bytes(u64::MAX), &[0, 0]),
        Err(WriteError::Address(AddressFault::EndOverflow { .. }))
    ));

    let mut encoder = DeflateEncoder::new();
    let input = vec![0x51; capacity.bytes() as usize];
    let mut scratch = vec![0; input.len() - 1];
    assert!(matches!(
        disk.write_compressed(GuestOffset::ZERO, &input, &mut scratch, &mut encoder),
        Err(WriteError::Compression(EncodeFault::Scratch { required, supplied }))
            if required == ByteCount::of(&input) && supplied == ByteCount::of(&scratch),
    ));
    disk.flush().unwrap();
    drop(disk);
    assert_eq!(fs::read(&image.0).unwrap(), pristine);
}
