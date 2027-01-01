#![cfg(all(feature = "std", any(unix, windows)))]

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::process::Command;

use rusty_box_bximage::checkpoint::{
    CheckpointDiskIdentity, CheckpointFault, DiskBinding, DiskSlot, MediaIdentity,
    ReadCheckpointState, StateLength, StateOffset,
};
use rusty_box_bximage::disk::{
    AttachableDisk, Attachment, AttachmentError, DiskAccess, GuestCapacity, GuestOffset, ReadDisk,
    StorageStatus, WriteDisk,
};
use rusty_box_bximage::files::checkpoint::{
    CaptureRuntimeCheckpoint, CheckpointId, CheckpointSource, CheckpointState, CheckpointStore,
    CheckpointView, HostedCheckpointError, RuntimeCheckpointError, RuntimeCheckpointRequest,
    RuntimeCheckpointStage, checkpoint_source_bindings,
};
use rusty_box_bximage::files::{self, DiskFormat, ImageSelection};
use rusty_box_bximage::qcow2::write::{
    self, BackingFile, BackingFormat, CreateOptions, SnapshotCapture,
};
use rusty_box_bximage::qcow2::{
    SnapshotId, SnapshotKey, SnapshotName, SnapshotTime, SubsecondNanos, UnixSeconds, VmClockNanos,
};
use rusty_box_bximage::raw::RawDisk;
use rusty_box_bximage::storage::{FileStore, SliceStore, SliceStoreMut};

const BOOT: DiskSlot = DiskSlot::new(0);
const DATA: DiskSlot = DiskSlot::new(1);
const SAVED: CheckpointId = CheckpointId::new(1);
const INTERRUPTED: CheckpointId = CheckpointId::new(2);

fn input(path: &Path, slot: DiskSlot, format: DiskFormat) -> CheckpointSource<'_> {
    CheckpointSource {
        slot,
        medium: MediaIdentity::from_bytes([slot.index() as u8; 32]),
        path,
        view: CheckpointView::Active(ImageSelection::Explicit(format)),
        access: DiskAccess::ReadWrite,
    }
}

fn capture() -> SnapshotCapture<'static> {
    SnapshotCapture::new(
        SnapshotId::new(b"1").unwrap(),
        SnapshotName::new(b"anchor").unwrap(),
        SnapshotTime::new(UnixSeconds::new(17), SubsecondNanos::new(42).unwrap()),
        VmClockNanos::new(123),
    )
}

#[test]
fn disk_only_set_checks_all_generations_and_detaches_backing_chain() {
    let temp = tempfile::tempdir().unwrap();
    let overlay = temp.path().join("overlay.qcow2");
    let backing = temp.path().join("base.raw");
    let peer = temp.path().join("data.raw");
    let store_dir = temp.path().join("checkpoints");
    fs::create_dir(&store_dir).unwrap();
    fs::write(&backing, [0x11; 1024]).unwrap();
    fs::write(&peer, [0x22; 1024]).unwrap();
    write::create_backed(
        FileStore::new(File::create_new(&overlay).unwrap()),
        CreateOptions::new(GuestCapacity::from_bytes(1024).unwrap()),
        BackingFile::new(b"base.raw", BackingFormat::Raw).unwrap(),
    )
    .unwrap();
    let mut disk = files::open_writable_qcow2(&overlay).unwrap();
    disk.create_snapshot(capture()).unwrap();
    disk.write(GuestOffset::ZERO, &[0x33; 512]).unwrap();
    disk.flush().unwrap();
    drop(disk);

    let mut scratch = vec![0; 65536];
    let mut boot = input(&overlay, BOOT, DiskFormat::Qcow2);
    boot.view = CheckpointView::Snapshot(SnapshotKey::Id(capture().id()));
    let inputs = [boot, input(&peer, DATA, DiskFormat::Raw)];
    let aliased = [
        boot,
        CheckpointSource {
            path: &overlay,
            ..inputs[1]
        },
    ];
    assert!(matches!(
        checkpoint_source_bindings(&aliased, &mut scratch),
        Err(HostedCheckpointError::AliasedFiles { first, second }) if first == BOOT && second == DATA
    ));
    let expected = checkpoint_source_bindings(&inputs, &mut scratch).unwrap();
    let original_overlay = fs::read(&overlay).unwrap();
    let original_peer = fs::read(&peer).unwrap();
    let store = CheckpointStore::open(&store_dir).unwrap();

    assert!(matches!(
        store.publish(SAVED, &expected, &inputs[..1], capture(), CheckpointState::DiskOnly, &mut scratch),
        Err(HostedCheckpointError::Binding(CheckpointFault::MissingDisk { slot })) if slot == DATA
    ));
    let replacement = temp.path().join("replacement.raw");
    let previous = temp.path().join("original.raw");
    fs::write(&replacement, [0x44; 1024]).unwrap();
    fs::rename(&backing, &previous).unwrap();
    fs::rename(&replacement, &backing).unwrap();
    assert!(matches!(
        store.publish(SAVED, &expected, &inputs, capture(), CheckpointState::DiskOnly, &mut scratch),
        Err(HostedCheckpointError::Binding(CheckpointFault::GenerationMismatch { slot, .. })) if slot == BOOT
    ));
    assert_eq!(fs::read(&overlay).unwrap(), original_overlay);
    assert_eq!(fs::read(&peer).unwrap(), original_peer);
    fs::remove_file(&backing).unwrap();
    fs::rename(&previous, &backing).unwrap();

    store
        .publish(
            SAVED,
            &expected,
            &inputs,
            capture(),
            CheckpointState::DiskOnly,
            &mut scratch,
        )
        .unwrap();
    drop(store);
    fs::remove_file(backing).unwrap();
    assert_eq!(fs::read(&overlay).unwrap(), original_overlay);
    assert_eq!(fs::read(&peer).unwrap(), original_peer);
    let store = CheckpointStore::open(&store_dir).unwrap();
    let mut checkpoint = store
        .open_checkpoint(SAVED, &expected, &mut scratch)
        .unwrap();
    assert_eq!(checkpoint.state_owner(), None);
    assert!(checkpoint.validate().unwrap().is_none());
    for member in checkpoint.into_disks() {
        let expected = if member.binding().slot() == BOOT {
            0x11
        } else {
            0x22
        };
        let mut disk = member.into_disk();
        let mut data = [0; 1024];
        disk.read(GuestOffset::ZERO, &mut data).unwrap();
        assert_eq!(data, [expected; 1024]);
    }
}

struct Bytes(&'static [u8]);

impl ReadCheckpointState for Bytes {
    type Error = io::Error;

    fn state_length(&self) -> StateLength {
        StateLength::from_bytes(self.0.len() as u64)
    }

    fn read_checkpoint_state(&mut self, offset: StateOffset, out: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(offset.bytes()).unwrap();
        out.copy_from_slice(&self.0[start..start + out.len()]);
        Ok(())
    }
}

#[test]
fn offline_import_reopens_without_sources_and_preserves_guest_access() {
    const STATE: &[u8] = b"imported machine state";

    let temp = tempfile::tempdir().unwrap();
    let boot = temp.path().join("boot.qcow2");
    let data = temp.path().join("data.raw");
    let capacity = GuestCapacity::from_bytes(512).unwrap();
    let mut scratch = vec![0; 65536];
    write::create(
        FileStore::new(File::create_new(&boot).unwrap()),
        CreateOptions::new(capacity),
    )
    .unwrap();
    let mut disk = files::open_writable_qcow2(&boot).unwrap();
    disk.write(GuestOffset::ZERO, &[0x35; 512]).unwrap();
    disk.create_snapshot_with_state(capture(), &mut Bytes(STATE), &mut scratch)
        .unwrap();
    disk.flush().unwrap();
    drop(disk);
    fs::write(&data, [0x57; 512]).unwrap();

    let inputs = [
        CheckpointSource {
            view: CheckpointView::Snapshot(SnapshotKey::Id(capture().id())),
            ..input(&boot, BOOT, DiskFormat::Qcow2)
        },
        CheckpointSource {
            access: DiskAccess::ReadOnly,
            ..input(&data, DATA, DiskFormat::Raw)
        },
    ];
    let identities = inputs.map(|input| CheckpointDiskIdentity::new(input.slot, input.medium));
    let store = CheckpointStore::open(temp.path()).unwrap();
    let imported = store
        .import_snapshot(SAVED, &inputs, BOOT, capture(), &mut scratch)
        .unwrap();
    assert_eq!(imported.id(), SAVED);
    drop(store);
    fs::remove_file(boot).unwrap();
    fs::remove_file(data).unwrap();

    let store = CheckpointStore::open(temp.path()).unwrap();
    let exact = imported.open(&store, &mut scratch).unwrap();
    assert_eq!(exact.disk_access(DATA), Some(DiskAccess::ReadOnly));
    let bindings: Vec<_> = exact
        .into_disks()
        .iter()
        .map(|disk| disk.binding())
        .collect();
    assert_eq!(bindings.as_slice(), imported.bindings());

    let wrong = CheckpointDiskIdentity::new(DATA, MediaIdentity::from_bytes([0x99; 32]));
    assert!(matches!(
        store.open_imported_checkpoint(SAVED, &[identities[0], wrong], &mut scratch),
        Err(HostedCheckpointError::Binding(
            CheckpointFault::MediumMismatch { slot: DATA, .. }
        ))
    ));
    let mut reopened = store
        .open_imported_checkpoint(SAVED, &identities, &mut scratch)
        .unwrap();
    assert_eq!(reopened.state_owner(), Some(BOOT));
    assert_eq!(reopened.disk_count().get(), 2);
    assert_eq!(reopened.disk_capacity(BOOT), Some(capacity));
    assert_eq!(reopened.disk_access(BOOT), Some(DiskAccess::ReadWrite));
    assert_eq!(reopened.disk_access(DATA), Some(DiskAccess::ReadOnly));
    reopened
        .validate()
        .unwrap()
        .unwrap()
        .inspect(|carrier| {
            let mut state = [0; STATE.len()];
            carrier.read(StateOffset::ZERO, &mut state)?;
            assert_eq!(&state, STATE);
            Ok::<_, rusty_box_bximage::checkpoint::StateReadError<_>>(())
        })
        .unwrap();
    let forks = reopened
        .fork_for_runtime(temp.path(), &mut scratch)
        .unwrap();
    let mut data = forks
        .into_iter()
        .find(|disk| disk.binding().slot() == DATA)
        .unwrap()
        .into_attachment();
    assert_eq!(data.access(), DiskAccess::ReadOnly);
    let mut contents = [0; 512];
    data.read(GuestOffset::ZERO, &mut contents).unwrap();
    assert_eq!(contents, [0x57; 512]);
    assert!(data.write(GuestOffset::ZERO, &[0]).is_err());

    drop(reopened);
    let member = temp.path().join("set-0000000000000001/disk-0001.qcow2");
    let mut altered = fs::read(&member).unwrap();
    *altered.last_mut().unwrap() ^= 1;
    fs::write(member, altered).unwrap();
    assert!(matches!(
        store.open_imported_checkpoint(SAVED, &identities, &mut scratch),
        Err(HostedCheckpointError::Binding(
            CheckpointFault::GenerationMismatch { slot: DATA, .. }
        ))
    ));
}

#[test]
fn source_change_during_publication_refuses_the_whole_transaction() {
    struct InPlaceChange<'a>(&'a Path);

    impl ReadCheckpointState for InPlaceChange<'_> {
        type Error = io::Error;

        fn state_length(&self) -> StateLength {
            // This writer ignores QEMU's advisory file lease and preserves the inode.
            fs::write(self.0, [0x99; 512]).unwrap();
            StateLength::from_bytes(1)
        }

        fn read_checkpoint_state(&mut self, _: StateOffset, out: &mut [u8]) -> io::Result<()> {
            out.fill(0x55);
            Ok(())
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let raw = temp.path().join("disk.raw");
    fs::write(&raw, [0x15; 512]).unwrap();
    let source = [input(&raw, BOOT, DiskFormat::Raw)];
    let mut scratch = vec![0; 65536];
    let expected = checkpoint_source_bindings(&source, &mut scratch).unwrap();
    let store = CheckpointStore::open(temp.path()).unwrap();
    let failure = store.publish(
        SAVED,
        &expected,
        &source,
        capture(),
        CheckpointState::Separate {
            carrier: BOOT,
            stream: &mut InPlaceChange(&raw),
        },
        &mut scratch,
    );
    assert!(matches!(
        failure,
        Err(HostedCheckpointError::Binding(
            CheckpointFault::GenerationMismatch { slot: BOOT, .. }
        ))
    ));
    assert!(!temp.path().join("set-0000000000000001").exists());
    assert!(!temp.path().join("stage-0000000000000001").exists());
}

#[test]
fn separate_state_and_disk_content_are_checked_on_open() {
    let temp = tempfile::tempdir().unwrap();
    let raw = temp.path().join("disk.raw");
    fs::write(&raw, [0x15; 512]).unwrap();
    let source = [input(&raw, BOOT, DiskFormat::Raw)];
    let mut scratch = vec![0; 65536];
    let expected = checkpoint_source_bindings(&source, &mut scratch).unwrap();
    let store = CheckpointStore::open(temp.path()).unwrap();
    let mut state = Bytes(b"native state");
    store
        .publish(
            SAVED,
            &expected,
            &source,
            capture(),
            CheckpointState::Separate {
                carrier: BOOT,
                stream: &mut state,
            },
            &mut scratch,
        )
        .unwrap();
    let directory = temp.path().join("set-0000000000000001");
    let disk = directory.join("disk-0000.qcow2");
    assert_eq!(
        files::list_snapshots(&disk).unwrap()[0]
            .metadata()
            .vm_state_length()
            .bytes(),
        0
    );
    let mut checkpoint = store
        .open_checkpoint(SAVED, &expected, &mut scratch)
        .unwrap();
    assert_eq!(checkpoint.state_owner(), Some(BOOT));
    let mut validated = checkpoint.validate().unwrap().unwrap();
    validated
        .inspect(|state| {
            let mut actual = [0; 12];
            state.read(StateOffset::ZERO, &mut actual)?;
            assert_eq!(&actual, b"native state");
            Ok::<_, rusty_box_bximage::checkpoint::StateReadError<_>>(())
        })
        .unwrap();
    drop(checkpoint);

    let moved_disk = directory.join("moved.qcow2");
    fs::rename(&disk, &moved_disk).unwrap();
    assert!(matches!(
        store.open_checkpoint(SAVED, &expected, &mut scratch),
        Err(HostedCheckpointError::Binding(CheckpointFault::MissingDisk { slot })) if slot == BOOT
    ));
    fs::rename(moved_disk, &disk).unwrap();
    fs::write(directory.join("state"), b"altered data").unwrap();
    assert!(matches!(
        store.open_checkpoint(SAVED, &expected, &mut scratch),
        Err(HostedCheckpointError::StateChanged)
    ));
    let mut altered = fs::read(&disk).unwrap();
    *altered.last_mut().unwrap() ^= 1;
    fs::write(&disk, altered).unwrap();
    assert!(matches!(
        store.open_checkpoint(SAVED, &expected, &mut scratch),
        Err(HostedCheckpointError::Binding(CheckpointFault::GenerationMismatch { slot, .. })) if slot == BOOT
    ));
    let path = directory.join("manifest");
    let mut manifest = fs::read(&path).unwrap();
    manifest[8..10].copy_from_slice(&3u16.to_le_bytes());
    fs::write(path, manifest).unwrap();
    assert!(matches!(
        store.open_checkpoint(SAVED, &expected, &mut scratch),
        Err(HostedCheckpointError::ManifestVersion { version: 3 })
    ));
}

#[test]
fn live_capture_retries_after_state_failure_and_keeps_guest_access_modes() {
    struct InterruptedRead {
        capacity: GuestCapacity,
        fail_next: bool,
    }

    impl ReadDisk for InterruptedRead {
        type Error = AttachmentError;

        fn capacity(&self) -> GuestCapacity {
            self.capacity
        }

        fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
            if std::mem::take(&mut self.fail_next) {
                return Err(AttachmentError::DeviceRead {
                    at,
                    status: StorageStatus::from_code(1),
                });
            }
            out.fill(0x22);
            Ok(())
        }
    }

    struct Runtime {
        boot: Attachment,
        data: Attachment,
        state: io::Result<()>,
    }

    impl CaptureRuntimeCheckpoint for Runtime {
        type Error = io::Error;

        fn capture_checkpoint(
            &mut self,
            stage: &mut RuntimeCheckpointStage<'_, '_>,
        ) -> Result<(), RuntimeCheckpointError<Self::Error>> {
            let boot = stage.stage_disk(BOOT, &mut self.boot, DiskAccess::ReadWrite)?;
            let data = match stage.stage_disk(DATA, &mut self.data, DiskAccess::ReadOnly) {
                Err(HostedCheckpointError::RuntimeCopy { slot: DATA, .. }) => {
                    stage.stage_disk(DATA, &mut self.data, DiskAccess::ReadOnly)?
                }
                result => result?,
            };
            if self.state.is_ok() {
                assert!(matches!(
                    stage.write_state(|file| {
                        file.write_all(b"partial")?;
                        Err(io::Error::from(io::ErrorKind::Interrupted))
                    }),
                    Err(RuntimeCheckpointError::Machine(error))
                        if error.kind() == io::ErrorKind::Interrupted
                ));
            }
            stage.write_state(|file| {
                file.write_all(&boot.encode())?;
                file.write_all(&data.encode())?;
                std::mem::replace(&mut self.state, Ok(()))
            })
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(temp.path()).unwrap();
    let bytes = Box::leak(Box::new([0x11; 512]));
    let boot = RawDisk::open(SliceStoreMut::new(bytes)).unwrap();
    let boot = Attachment::own_writable(AttachableDisk::new(boot)).with_checkpoint_identity(
        CheckpointDiskIdentity::new(BOOT, MediaIdentity::from_bytes([1; 32])),
    );
    let data = InterruptedRead {
        capacity: GuestCapacity::from_bytes(512).unwrap(),
        fail_next: true,
    };
    let data = Attachment::own_read_only(data).with_checkpoint_identity(
        CheckpointDiskIdentity::new(DATA, MediaIdentity::from_bytes([2; 32])),
    );
    let mut machine = Runtime {
        boot,
        data,
        state: Err(io::Error::from(io::ErrorKind::WriteZero)),
    };
    machine.boot.write(GuestOffset::ZERO, &[0x33; 512]).unwrap();
    let request = RuntimeCheckpointRequest {
        id: SAVED,
        carrier: BOOT,
        snapshot: capture(),
    };
    let mut scratch = vec![0; 65536];
    assert!(matches!(
        store.publish_runtime(request, &mut machine, &mut scratch),
        Err(RuntimeCheckpointError::Machine(error)) if error.kind() == io::ErrorKind::WriteZero
    ));
    assert!(!temp.path().join("stage-0000000000000001").exists());
    assert!(!temp.path().join("set-0000000000000001").exists());

    let saved = store
        .publish_runtime(request, &mut machine, &mut scratch)
        .unwrap();
    drop(store);
    let store = CheckpointStore::open(temp.path()).unwrap();
    let wrong = CheckpointDiskIdentity::new(BOOT, MediaIdentity::from_bytes([7; 32]));
    assert!(matches!(
        store.open_runtime_checkpoint(
            saved.id(),
            &[wrong, saved.bindings()[1].identity()],
            &mut scratch
        ),
        Err(HostedCheckpointError::Binding(
            CheckpointFault::MediumMismatch { slot: BOOT, .. }
        ))
    ));
    let mut checkpoint = store
        .open_runtime_checkpoint(
            saved.id(),
            &[
                saved.bindings()[0].identity(),
                saved.bindings()[1].identity(),
            ],
            &mut scratch,
        )
        .unwrap();
    let expected_state = [saved.bindings()[0].encode(), saved.bindings()[1].encode()];
    let mut validated = checkpoint.validate().unwrap().unwrap();
    validated
        .inspect(|state| {
            let mut actual = [0; 2 * DiskBinding::ENCODED_BYTES];
            assert_eq!(state.length().bytes(), actual.len() as u64);
            state.read(StateOffset::ZERO, &mut actual)?;
            assert_eq!(actual.as_slice(), expected_state.as_flattened());
            Ok::<_, rusty_box_bximage::checkpoint::StateReadError<_>>(())
        })
        .unwrap();
    assert!(matches!(
        store.open_imported_checkpoint(
            saved.id(),
            &[saved.bindings()[0].identity(), saved.bindings()[1].identity()],
            &mut scratch,
        ),
        Err(HostedCheckpointError::NotImportedCheckpoint { id }) if id == saved.id()
    ));
    let forks = checkpoint
        .fork_for_runtime(temp.path(), &mut scratch)
        .unwrap();
    let mut forks = forks.into_iter().map(|disk| disk.into_attachment());
    let mut boot = forks.next().unwrap();
    let mut data = forks.next().unwrap();
    let mut bytes = [0; 512];
    assert_eq!(boot.access(), DiskAccess::ReadWrite);
    boot.read(GuestOffset::ZERO, &mut bytes).unwrap();
    assert_eq!(bytes, [0x33; 512]);
    assert_eq!(data.access(), DiskAccess::ReadOnly);
    data.read(GuestOffset::ZERO, &mut bytes).unwrap();
    assert_eq!(bytes, [0x22; 512]);
    assert!(data.write(GuestOffset::ZERO, &[0]).is_err());
}

#[test]
fn embedded_runtime_state_survives_retry_and_independent_export() {
    const STATE: &[u8] = b"machine state";

    struct Runtime {
        carrier: Attachment,
        fail: bool,
    }

    impl CaptureRuntimeCheckpoint for Runtime {
        type Error = io::Error;

        fn capture_checkpoint(
            &mut self,
            stage: &mut RuntimeCheckpointStage<'_, '_>,
        ) -> Result<(), RuntimeCheckpointError<Self::Error>> {
            stage.stage_snapshot_carrier(|out| {
                out.write_all(STATE)?;
                if std::mem::take(&mut self.fail) {
                    return Err(io::Error::from(io::ErrorKind::WriteZero));
                }
                Ok(&mut self.carrier)
            })?;
            Ok(())
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(temp.path()).unwrap();
    let identity = CheckpointDiskIdentity::new(BOOT, MediaIdentity::from_bytes([1; 32]));
    let disk = RawDisk::open(SliceStore::new(&[0x38; 512])).unwrap();
    let mut machine = Runtime {
        carrier: Attachment::own_read_only(AttachableDisk::new(disk))
            .with_checkpoint_identity(identity),
        fail: true,
    };
    let request = RuntimeCheckpointRequest {
        id: SAVED,
        carrier: BOOT,
        snapshot: capture(),
    };
    let mut scratch = vec![0; 65536];
    let long_tag = [b'A'; 256];
    let too_long = RuntimeCheckpointRequest {
        snapshot: SnapshotCapture::new(
            capture().id(),
            SnapshotName::new(&long_tag).unwrap(),
            SnapshotTime::new(UnixSeconds::new(17), SubsecondNanos::new(42).unwrap()),
            VmClockNanos::new(123),
        ),
        ..request
    };
    assert!(matches!(
        store.publish_runtime(too_long, &mut machine, &mut scratch),
        Err(RuntimeCheckpointError::Store(
            HostedCheckpointError::RuntimeSnapshotTagTooLong { .. }
        ))
    ));
    assert!(matches!(
        store.publish_runtime(request, &mut machine, &mut scratch),
        Err(RuntimeCheckpointError::Machine(error)) if error.kind() == io::ErrorKind::WriteZero
    ));
    assert!(!temp.path().join("stage-0000000000000001").exists());
    assert!(!temp.path().join("set-0000000000000001").exists());
    let published = store
        .publish_runtime(request, &mut machine, &mut scratch)
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let carrier = temp.path().join("set-0000000000000001/disk-0000.qcow2");
        fs::set_permissions(carrier, fs::Permissions::from_mode(0o444)).unwrap();
    }
    let mut reopened = store
        .open_runtime_checkpoint(published.id(), &[identity], &mut scratch)
        .unwrap();
    let target = temp.path().join("standalone.qcow2");
    File::create_new(&target)
        .unwrap()
        .write_all(b"existing file")
        .unwrap();
    scratch.fill(0xA5);
    assert!(matches!(
        reopened.export_qcow2_member(BOOT, &target, &mut scratch),
        Err(HostedCheckpointError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists
    ));
    assert!(scratch.iter().all(|&byte| byte == 0xA5));
    assert_eq!(fs::read(&target).unwrap(), b"existing file");
    let target = temp.path().join("exported.qcow2");
    reopened
        .export_qcow2_member(BOOT, &target, &mut scratch)
        .unwrap();
    assert!(!fs::metadata(&target).unwrap().permissions().readonly());
    let mut exported = files::open_snapshot_reader(
        &target,
        SnapshotKey::Id(capture().id()),
        rusty_box_bximage::qcow2::ViewSize::Saved,
    )
    .unwrap();
    let mut disk = [0; 512];
    exported.read(GuestOffset::ZERO, &mut disk).unwrap();
    assert_eq!(disk, [0x38; 512]);
    let mut state = [0; STATE.len()];
    exported
        .read_checkpoint_state(StateOffset::ZERO, &mut state)
        .unwrap();
    assert_eq!(&state, STATE);
}

#[test]
fn runtime_forks_keep_pristine_bindings_and_isolate_guest_writes() {
    let temp = tempfile::tempdir().unwrap();
    let boot = temp.path().join("boot.raw");
    let data = temp.path().join("data.raw");
    let directory = temp.path().join("store");
    let runtime = temp.path().join("runtime");
    fs::create_dir(&directory).unwrap();
    fs::create_dir(&runtime).unwrap();
    fs::write(&boot, [0x11; 1024]).unwrap();
    fs::write(&data, [0x22; 1024]).unwrap();
    let inputs = [
        input(&boot, BOOT, DiskFormat::Raw),
        input(&data, DATA, DiskFormat::Raw),
    ];
    let mut scratch = vec![0; 65536];
    let bindings = checkpoint_source_bindings(&inputs, &mut scratch).unwrap();
    let store = CheckpointStore::open(&directory).unwrap();
    let mut state = Bytes(b"native state");
    store
        .publish(
            SAVED,
            &bindings,
            &inputs,
            capture(),
            CheckpointState::Separate {
                carrier: BOOT,
                stream: &mut state,
            },
            &mut scratch,
        )
        .unwrap();
    drop(store);

    let store = CheckpointStore::open(&directory).unwrap();
    let mut checkpoint = store
        .open_checkpoint(SAVED, &bindings, &mut scratch)
        .unwrap();
    let forks = checkpoint.fork_for_runtime(&runtime, &mut scratch).unwrap();
    assert!(matches!(
        store.open_runtime_checkpoint(
            SAVED,
            &[bindings[0].identity(), bindings[1].identity()],
            &mut scratch
        ),
        Err(HostedCheckpointError::NotRuntimeCheckpoint { .. })
    ));
    assert_eq!(forks.len(), 2);
    for (fork, original) in forks.into_iter().zip(&bindings) {
        assert_eq!(fork.binding(), *original);
        let mut disk = fork.into_attachment();
        assert_eq!(disk.access(), DiskAccess::ReadWrite);
        assert_eq!(disk.checkpoint_binding(), Some(*original));
        let old = if original.slot() == BOOT { 0x11 } else { 0x22 };
        let mut contents = [0; 1024];
        disk.read(GuestOffset::ZERO, &mut contents).unwrap();
        assert_eq!(contents, [old; 1024]);
        disk.write(GuestOffset::from_bytes(512), &[0xA6; 512])
            .unwrap();
        disk.flush().unwrap();
        assert!(disk.checkpoint_binding().is_none());
        disk.read(GuestOffset::ZERO, &mut contents).unwrap();
        assert_eq!(&contents[..512], &[old; 512]);
        assert_eq!(&contents[512..], &[0xA6; 512]);
    }
    drop(checkpoint);
    drop(store);

    let store = CheckpointStore::open(&directory).unwrap();
    #[cfg(unix)]
    {
        // Simulate an external writer that bypasses the advisory image lease.
        let mut checkpoint = store
            .open_checkpoint(SAVED, &bindings, &mut scratch)
            .unwrap();
        let peer = directory.join("set-0000000000000001/disk-0001.qcow2");
        let before = fs::read(&peer).unwrap();
        let mut altered = before.clone();
        *altered.last_mut().unwrap() ^= 1;
        fs::write(&peer, altered).unwrap();
        assert!(matches!(
            checkpoint.fork_for_runtime(&runtime, &mut scratch),
            Err(HostedCheckpointError::Binding(CheckpointFault::GenerationMismatch { slot, .. })) if slot == DATA
        ));
        assert_eq!(fs::read_dir(&runtime).unwrap().count(), 0);
        drop(checkpoint);
        fs::write(peer, before).unwrap();
    }

    let checkpoint = store
        .open_checkpoint(SAVED, &bindings, &mut scratch)
        .unwrap();
    for (index, member) in checkpoint.into_disks().into_iter().enumerate() {
        assert_eq!(member.binding(), bindings[index]);
        let mut disk = member.into_disk();
        let mut bytes = [0; 1024];
        disk.read(GuestOffset::ZERO, &mut bytes).unwrap();
        assert_eq!(bytes, [if index == 0 { 0x11 } else { 0x22 }; 1024]);
    }
    assert_eq!(fs::read(boot).unwrap(), [0x11; 1024]);
    assert_eq!(fs::read(data).unwrap(), [0x22; 1024]);
}

struct Interrupt<'a>(&'a Path);

impl ReadCheckpointState for Interrupt<'_> {
    type Error = io::Error;

    fn state_length(&self) -> StateLength {
        StateLength::from_bytes(1)
    }

    fn read_checkpoint_state(&mut self, _: StateOffset, _: &mut [u8]) -> io::Result<()> {
        assert!(self.0.join("disk-0000.qcow2").is_file());
        assert!(!self.0.join("manifest").exists());
        std::process::exit(86);
    }
}

#[test]
fn interrupted_transaction_recovers_on_reopen() {
    const CHILD: &str = "RB_TEST_INTERRUPTED_CHECKPOINT_STORE";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = Path::new(&root);
        let disk = root.join("live.raw");
        let source = [input(&disk, BOOT, DiskFormat::Raw)];
        let mut scratch = vec![0; 65536];
        let bindings = checkpoint_source_bindings(&source, &mut scratch).unwrap();
        let store = CheckpointStore::open(root).unwrap();
        let pending = root.join("stage-0000000000000002");
        let mut interrupt = Interrupt(&pending);
        store
            .publish(
                INTERRUPTED,
                &bindings,
                &source,
                capture(),
                CheckpointState::Separate {
                    carrier: BOOT,
                    stream: &mut interrupt,
                },
                &mut scratch,
            )
            .unwrap();
        panic!("the child did not interrupt publication");
    }

    let temp = tempfile::tempdir().unwrap();
    let disk = temp.path().join("live.raw");
    fs::write(&disk, [0x11; 512]).unwrap();
    let source = [input(&disk, BOOT, DiskFormat::Raw)];
    let mut scratch = vec![0; 65536];
    let bindings = checkpoint_source_bindings(&source, &mut scratch).unwrap();
    let store = CheckpointStore::open(temp.path()).unwrap();
    store
        .publish(
            SAVED,
            &bindings,
            &source,
            capture(),
            CheckpointState::DiskOnly,
            &mut scratch,
        )
        .unwrap();
    assert!(CheckpointStore::open(temp.path()).is_err());
    drop(store);

    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "interrupted_transaction_recovers_on_reopen"])
        .env(CHILD, temp.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(86));
    let pending = temp.path().join("stage-0000000000000002");
    assert!(pending.is_dir());
    let damaged = temp.path().join("set-0000000000000003");
    fs::create_dir(&damaged).unwrap();
    fs::write(damaged.join("disk-0000.qcow2"), b"salvageable").unwrap();
    let store = CheckpointStore::open(temp.path()).unwrap();
    assert!(!pending.exists());
    assert_eq!(
        fs::read(damaged.join("disk-0000.qcow2")).unwrap(),
        b"salvageable"
    );
    assert!(
        store
            .open_checkpoint(SAVED, &bindings, &mut scratch)
            .is_ok()
    );
    assert!(
        store
            .open_checkpoint(INTERRUPTED, &bindings, &mut scratch)
            .is_err()
    );
    assert_eq!(fs::read(disk).unwrap(), [0x11; 512]);
}
