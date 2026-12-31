#![cfg(feature = "qemu-interop")]

use std::fs;
use std::path::Path;
use std::process::Command;

use rusty_box_bximage::conversion::{CopyError, copy_disk};
use rusty_box_bximage::disk::{ByteCount, DiskAccess, GuestCapacity, GuestOffset, ReadDisk};
use rusty_box_bximage::files::{
    DiskFormat, FileConvertError, FileImage, ImageSelection, convert_file, open,
};
use rusty_box_bximage::qcow2::write::{CreateOptions, Preallocation};
use rusty_box_bximage::qcow2::{ClusterBits, Layout, RefcountWidth};
use rusty_box_bximage::raw::RawDisk;
use rusty_box_bximage::storage::{SliceStore, SliceStoreMut};

fn command(tool: &str, variable: &str, command: impl FnOnce(&mut Command)) -> String {
    let executable = std::env::var_os(variable).unwrap_or_else(|| tool.into());
    let mut process = Command::new(executable);
    command(&mut process);
    let output = process.output().unwrap();
    assert!(
        output.status.success(),
        "{process:?}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn qemu_img(command_line: impl FnOnce(&mut Command)) -> String {
    command("qemu-img", "QEMU_IMG", command_line)
}

fn write_pattern(image: &Path) {
    command("qemu-io", "QEMU_IO", |command| {
        command
            .args(["-f", "qcow2", "-c", "write -P 90 512 512"])
            .arg(image);
    });
}

fn compare(source: &Path, destination: &Path, target_format: &str) {
    qemu_img(|command| {
        command
            .args(["compare", "-f", "qcow2", "-F", target_format])
            .arg(source)
            .arg(destination);
    });
}

#[test]
fn copies_zero_bytes_into_an_existing_disk() {
    let source = [0; 512];
    let mut destination = [0x51; 512];
    let mut reader = RawDisk::open(SliceStore::new(&source)).unwrap();
    let mut writer = RawDisk::open(SliceStoreMut::new(&mut destination)).unwrap();
    assert!(matches!(
        copy_disk(&mut reader, &mut writer, &mut [0; 511]),
        Err(CopyError::Workspace { required, supplied })
            if required == ByteCount::from_bytes(512) && supplied == ByteCount::from_bytes(511)
    ));
    let report = copy_disk(&mut reader, &mut writer, &mut [0; 512]).unwrap();
    assert_eq!(report.written(), ByteCount::from_bytes(512));
    assert_eq!(destination, [0; 512]);
}

#[test]
fn copies_unaligned_ranges_and_checks_both_ends() {
    use rusty_box_bximage::conversion::{CopyRange, copy_range};
    use rusty_box_bximage::disk::GuestOffset;

    let mut source = [0; 512];
    source[5..8].copy_from_slice(&[0x54, 0, 0x37]);
    let mut destination = [0x51; 1024];
    let mut reader = RawDisk::open(SliceStore::new(&source)).unwrap();
    let mut writer = RawDisk::open(SliceStoreMut::new(&mut destination)).unwrap();
    let range = |start, end| {
        CopyRange::new(
            GuestOffset::from_bytes(start),
            GuestOffset::from_bytes(end),
            ByteCount::from_bytes(3),
        )
    };
    assert!(matches!(
        copy_range(&mut reader, &mut writer, range(510, 5), &mut [0; 3]),
        Err(CopyError::SourceRange(_))
    ));
    assert!(matches!(
        copy_range(&mut reader, &mut writer, range(5, 1022), &mut [0; 3]),
        Err(CopyError::DestinationRange(_))
    ));
    assert_eq!(
        copy_range(&mut reader, &mut writer, range(5, 513), &mut [0; 3])
            .unwrap()
            .bytes(),
        3
    );
    assert_eq!(destination[..513], [0x51; 513]);
    assert_eq!(destination[513..516], [0x54, 0, 0x37]);
    assert_eq!(destination[516..], [0x51; 508]);
}

#[test]
fn flattens_qemu_raw_backing_without_touching_source_files() {
    let folder = tempfile::tempdir().unwrap();
    let backing = folder.path().join("base.raw");
    let source = folder.path().join("child.qcow2");
    let output = folder.path().join("flat.qcow2");
    let mut backing_content = vec![0; 8 * 1024 * 1024];
    backing_content[..4096].fill(0x33);
    fs::write(&backing, &backing_content).unwrap();

    qemu_img(|command| {
        command
            .args(["create", "-f", "qcow2", "-F", "raw", "-b"])
            .arg(&backing)
            .arg(&source)
            .arg("8M");
    });
    write_pattern(&source);
    let original = fs::read(&source).unwrap();

    let mut scratch = vec![0; 65536];
    let report = convert_file(
        &source,
        ImageSelection::Detect,
        &output,
        DiskFormat::Qcow2,
        &mut scratch,
    )
    .unwrap();
    assert!(report.unmapped().bytes() > 0);
    compare(&source, &output, "qcow2");

    qemu_img(|command| {
        command.args(["check", "-f", "qcow2"]).arg(&output);
    });
    assert_eq!(fs::read(&source).unwrap(), original);
    assert_eq!(fs::read(&backing).unwrap(), backing_content);

    assert!(matches!(
        convert_file(
            &source,
            ImageSelection::Detect,
            &source,
            DiskFormat::Qcow2,
            &mut scratch
        ),
        Err(FileConvertError::DestinationExists { .. }),
    ));
    assert_eq!(fs::read(&source).unwrap(), original);

    // Flat output remains usable after the original backing graph is gone.
    fs::remove_file(backing).unwrap();
    fs::remove_file(source).unwrap();
    let FileImage::Qcow2(mut disk) = open(&output, DiskAccess::ReadOnly).unwrap() else {
        panic!()
    };
    let mut sector = [0; 512];
    disk.read(GuestOffset::from_bytes(512), &mut sector)
        .unwrap();
    assert_eq!(sector, [90; 512]);
    disk.read(GuestOffset::from_bytes(1024), &mut sector)
        .unwrap();
    assert_eq!(sector, [0x33; 512]);
}

#[test]
fn flattens_external_and_compressed_qemu_images_to_raw() {
    let folder = tempfile::tempdir().unwrap();
    let external_source = folder.path().join("external.qcow2");
    let data_file = folder.path().join("external.raw");
    let external_target = folder.path().join("external-flat.raw");
    let compressed_source = folder.path().join("compressed.qcow2");
    let compressed_target = folder.path().join("compressed-flat.raw");

    qemu_img(|command| {
        command
            .args(["create", "-f", "qcow2", "-o"])
            .arg(format!(
                "data_file={},data_file_raw=on",
                data_file.display()
            ))
            .arg(&external_source)
            .arg("2M");
    });
    write_pattern(&external_source);
    let source_bytes = fs::read(&external_source).unwrap();
    let data_bytes = fs::read(&data_file).unwrap();

    qemu_img(|command| {
        command
            .args([
                "convert",
                "-c",
                "-f",
                "qcow2",
                "-O",
                "qcow2",
                "-o",
                "compression_type=zstd",
            ])
            .arg(&external_source)
            .arg(&compressed_source);
    });
    let compressed_bytes = fs::read(&compressed_source).unwrap();

    let mut scratch = [0; 4096];
    for (source, target) in [
        (&external_source, &external_target),
        (&compressed_source, &compressed_target),
    ] {
        convert_file(
            source,
            ImageSelection::Detect,
            target,
            DiskFormat::Raw,
            &mut scratch,
        )
        .unwrap();
        compare(source, target, "raw");
    }

    assert_eq!(fs::read(&external_source).unwrap(), source_bytes);
    assert_eq!(fs::read(&data_file).unwrap(), data_bytes);
    assert_eq!(fs::read(&compressed_source).unwrap(), compressed_bytes);
}

#[test]
fn preallocated_images_map_zero_payloads_and_pass_qemu_check() {
    let folder = tempfile::tempdir().unwrap();
    let capacity = GuestCapacity::from_bytes(8 * 1024 * 1024).unwrap();
    use rusty_box_bximage::ExistingFilePolicy;
    use rusty_box_bximage::files::create_with_preallocation;
    use rusty_box_bximage::qcow2::ExtendedClusterBits;
    use rusty_box_bximage::qcow2::write::measure;

    let standard = Layout::Standard(ClusterBits::from_encoded(12).unwrap());
    let extended =
        Layout::Extended(ExtendedClusterBits::new(ClusterBits::from_encoded(14).unwrap()).unwrap());
    let v2 = CreateOptions::v2(capacity, ClusterBits::from_encoded(12).unwrap());
    let v3 = CreateOptions::v3(capacity, standard, RefcountWidth::SixtyFour);
    let ext = CreateOptions::v3(capacity, extended, RefcountWidth::Eight);

    for (name, mode, options) in [
        ("v2-metadata.qcow2", Preallocation::Metadata, v2),
        ("v3-metadata.qcow2", Preallocation::Metadata, v3),
        #[cfg(target_os = "linux")]
        ("fallocate.qcow2", Preallocation::Fallocate, v3),
        ("full.qcow2", Preallocation::Full, ext),
    ] {
        let path = folder.path().join(name);
        let measured = measure(options, mode).unwrap();
        create_with_preallocation(&path, options, mode, ExistingFilePolicy::CreateNew).unwrap();
        let length = fs::metadata(&path).unwrap().len();
        assert_eq!(length, measured.file_length().bytes());
        assert!(length > capacity.bytes());
        match mode {
            Preallocation::Metadata | Preallocation::Fallocate => {
                assert!(measured.initialized().bytes() < capacity.bytes());
            }
            Preallocation::Full => assert_eq!(measured.initialized().bytes(), length),
            Preallocation::Sparse => panic!("test requires preallocation"),
        }
        #[cfg(target_os = "linux")]
        if mode == Preallocation::Fallocate {
            use std::os::unix::fs::MetadataExt;
            assert!(fs::metadata(&path).unwrap().blocks() * 512 >= length);
        }
        qemu_img(|command| {
            command.args(["check", "-f", "qcow2"]).arg(&path);
        });
        command("qemu-io", "QEMU_IO", |command| {
            command
                .args(["-f", "qcow2", "-c", "read -P 0 0 8M"])
                .arg(&path);
        });
    }
}

#[test]
fn rejects_oversized_preallocation_before_touching_storage() {
    use rusty_box_bximage::qcow2::write::{
        CreationFault, WriteError, create_preallocated, measure,
    };
    use rusty_box_bximage::storage::BufferStore;

    let capacity = GuestCapacity::from_bytes(64 * 1024 * 1024 * 1024).unwrap();
    let layout = Layout::Standard(ClusterBits::from_encoded(9).unwrap());
    let options = CreateOptions::v3(capacity, layout, RefcountWidth::SixtyFour);
    assert!(matches!(
        measure(options, Preallocation::Metadata),
        Err(CreationFault::OversizedRefcountTable { capacity: reported }) if reported == capacity,
    ));

    let mut bytes = [0x33; 4096];
    let store = BufferStore::empty(&mut bytes);
    assert!(matches!(
        create_preallocated(store, options, Preallocation::Metadata),
        Err(WriteError::Create(CreationFault::OversizedRefcountTable { capacity: reported }))
            if reported == capacity,
    ));
    assert_eq!(bytes, [0x33; 4096]);
}

#[test]
fn flattens_selected_snapshot_and_leaves_active_disk_intact() {
    use rusty_box_bximage::files::convert_snapshot;
    use rusty_box_bximage::qcow2::{SnapshotKey, SnapshotName};

    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("snapshots.qcow2");
    let output = folder.path().join("saved.raw");
    let expected = folder.path().join("reference.raw");
    qemu_img(|command| {
        command
            .args(["create", "-f", "qcow2"])
            .arg(&source)
            .arg("1M");
    });
    write_pattern(&source);
    qemu_img(|command| {
        command.args(["snapshot", "-c", "retain"]).arg(&source);
    });
    command("qemu-io", "QEMU_IO", |command| {
        command
            .args(["-f", "qcow2", "-c", "write -P 40 512 512"])
            .arg(&source);
    });
    let original = fs::read(&source).unwrap();

    let key = SnapshotKey::Name(SnapshotName::new(b"retain").unwrap());
    convert_snapshot(&source, key, &output, DiskFormat::Raw, &mut [0; 4096]).unwrap();
    qemu_img(|command| {
        command
            .args(["convert", "-l", "retain", "-f", "qcow2", "-O", "raw"])
            .arg(&source)
            .arg(&expected);
    });

    assert_eq!(fs::read(output).unwrap(), fs::read(expected).unwrap());
    assert_eq!(fs::read(source).unwrap(), original);
}
