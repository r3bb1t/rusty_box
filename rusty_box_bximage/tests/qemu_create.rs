#![cfg(feature = "qemu-interop")]

use std::fs;
use std::path::Path;
use std::process::Command;

use rusty_box_bximage::disk::{DiskAccess, GuestCapacity, GuestOffset, ReadDisk};
use rusty_box_bximage::files::{self, FileImage};
use rusty_box_bximage::qcow2::write::{
    BackingFile, BackingFormat, CreateOptions, CreationFault, ExternalDataMode,
    ExternalDataOptions, ExternalDataPolicy, ExternalStores, Preallocation, RefcountMode,
    create_backed, create_backed_preallocated, create_external, measure_backed, measure_external,
};
use rusty_box_bximage::qcow2::{ClusterBits, ExtendedClusterBits, Header, Layout, RefcountWidth};
use rusty_box_bximage::storage::{FileStore, ReadStore};

const CAPACITY: u64 = 33_280;

fn options(extended: bool) -> CreateOptions {
    options_with_cluster(14, extended)
}

fn options_with_cluster(cluster_bits: u32, extended: bool) -> CreateOptions {
    let bits = ClusterBits::from_encoded(cluster_bits).unwrap();
    let layout = if extended {
        Layout::Extended(ExtendedClusterBits::new(bits).unwrap())
    } else {
        Layout::Standard(bits)
    };
    CreateOptions::v3(
        GuestCapacity::from_bytes(CAPACITY).unwrap(),
        layout,
        RefcountWidth::Sixteen,
    )
}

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

fn pattern_read(folder: &Path, format: &str, image: &str, command: &str) {
    let output = qemu(folder, "qemu-io", &["-f", format, "-c", command, image]);
    assert!(output.contains("read 512/512 bytes"), "{output}");
    assert!(!output.contains("verification failed"), "{output}");
}

#[test]
fn external_preallocation_and_payload_exchange() {
    let modes = [
        (ExternalDataMode::Ordinary, "off"),
        (ExternalDataMode::Raw, "on"),
    ];
    let preallocations = [
        (Preallocation::Sparse, "off"),
        (Preallocation::Metadata, "metadata"),
        #[cfg(any(target_os = "linux", target_os = "android"))]
        (Preallocation::Fallocate, "falloc"),
        (Preallocation::Full, "full"),
    ];
    for (mode, raw_opt) in modes {
        for (allocation, allocation_opt) in preallocations {
            for extended in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let folder = directory.path();
                let options = options(extended);
                let external =
                    ExternalDataOptions::new(b"rust.raw", mode, ExternalDataPolicy::CreateNew)
                        .unwrap();
                let measure = measure_external(options, external, allocation).unwrap();
                let image = folder.join("rust.qcow2");
                files::create_external(&image, options, external, allocation).unwrap();
                assert_eq!(
                    fs::metadata(&image).unwrap().len(),
                    measure.metadata().file_length().bytes(),
                );
                let extended_opt = if extended { "on" } else { "off" };
                let qemu_options = format!(
                    "cluster_size=16384,extended_l2={extended_opt},data_file=qemu.raw,data_file_raw={raw_opt},preallocation={allocation_opt}"
                );
                qemu(
                    folder,
                    "qemu-img",
                    &[
                        "create",
                        "-f",
                        "qcow2",
                        "-o",
                        &qemu_options,
                        "qemu.qcow2",
                        &CAPACITY.to_string(),
                    ],
                );
                let data_length = measure.data().file_length().bytes();
                assert_eq!(
                    fs::metadata(folder.join("qemu.raw")).unwrap().len(),
                    data_length
                );
                assert_eq!(
                    fs::metadata(folder.join("rust.raw")).unwrap().len(),
                    data_length
                );
                assert_eq!(
                    measure.data().initialized().bytes(),
                    if allocation == Preallocation::Full {
                        data_length
                    } else {
                        0
                    },
                );

                let info = qemu(folder, "qemu-img", &["info", "--output=json", "rust.qcow2"]);
                assert!(
                    info.contains("\"data-file\": ") && info.contains("rust.raw"),
                    "{info}"
                );
                let raw_json = if mode == ExternalDataMode::Raw {
                    "true"
                } else {
                    "false"
                };
                assert!(
                    info.contains(&format!("\"data-file-raw\": {raw_json}")),
                    "{info}"
                );
                qemu(folder, "qemu-img", &["check", "-f", "qcow2", "rust.qcow2"]);
                pattern_read(folder, "qcow2", "rust.qcow2", "read -P 0 0 512");

                for (image, name) in [
                    (image, "rust.qcow2"),
                    (folder.join("qemu.qcow2"), "qemu.qcow2"),
                ] {
                    qemu(
                        folder,
                        "qemu-io",
                        &["-f", "qcow2", "-c", "write -P 0x4f 0 512", name],
                    );
                    let FileImage::Qcow2(mut disk) =
                        files::open(&image, DiskAccess::ReadWrite).unwrap()
                    else {
                        panic!("expected a QCOW2 image");
                    };
                    let mut readback = [0; 512];
                    disk.read(GuestOffset::ZERO, &mut readback).unwrap();
                    assert_eq!(readback, [0x4F; 512]);
                    disk.write(GuestOffset::from_bytes(CAPACITY - 512), &[0xC9; 512])
                        .unwrap();
                    disk.flush().unwrap();
                    drop(disk);
                    pattern_read(folder, "qcow2", name, "read -P 0xc9 32768 512");
                    qemu(folder, "qemu-img", &["check", "-f", "qcow2", name]);
                }
                if mode == ExternalDataMode::Raw {
                    pattern_read(folder, "raw", "rust.raw", "read -P 0xc9 32768 512");
                }
            }
        }
    }
}

#[test]
fn hosted_external_path_opens_from_another_working_directory() {
    let directory = tempfile::tempdir().unwrap();
    let metadata_dir = directory.path().join("metadata");
    let other_dir = directory.path().join("other");
    fs::create_dir(&metadata_dir).unwrap();
    fs::create_dir(&other_dir).unwrap();
    let metadata = metadata_dir.join("disk.qcow2");
    let data = metadata_dir.join("payload.raw");
    let decoy = other_dir.join("payload.raw");
    let decoy_contents = vec![0x57; CAPACITY as usize];
    fs::write(&decoy, &decoy_contents).unwrap();
    let external = ExternalDataOptions::new(
        b"payload.raw",
        ExternalDataMode::Raw,
        ExternalDataPolicy::CreateNew,
    )
    .unwrap();
    files::create_external(&metadata, options(false), external, Preallocation::Sparse).unwrap();
    let mut store = FileStore::new(fs::File::open(&metadata).unwrap());
    let name = Header::read(&mut store).unwrap().external_name().unwrap();
    let mut encoded_name = vec![0; name.length().bytes() as usize];
    store
        .read_exact_at(name.offset(), &mut encoded_name)
        .unwrap();
    assert_eq!(encoded_name, data.as_os_str().as_encoded_bytes());

    let image = metadata.to_str().unwrap();
    qemu(&other_dir, "qemu-img", &["check", "-f", "qcow2", image]);
    pattern_read(&other_dir, "qcow2", image, "read -P 0 0 512");
    qemu(
        &other_dir,
        "qemu-io",
        &["-f", "qcow2", "-c", "write -P 0x9a 0 512", image],
    );
    assert_eq!(&fs::read(data).unwrap()[..512], &[0x9A; 512]);
    assert!(fs::read(decoy).unwrap() == decoy_contents);
}

#[test]
fn generic_external_creation_returns_stores_and_keeps_filename_verbatim() {
    let directory = tempfile::tempdir().unwrap();
    let open = |name| {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(directory.path().join(name))
            .map(FileStore::new)
            .unwrap()
    };
    let filename = b"relative/../separate.raw";
    let external = ExternalDataOptions::new(
        filename,
        ExternalDataMode::Ordinary,
        ExternalDataPolicy::CreateNew,
    )
    .unwrap();
    let ExternalStores { mut metadata, data } = create_external(
        open("metadata.qcow2"),
        open("data.raw"),
        options(false),
        external,
        Preallocation::Sparse,
    )
    .unwrap();
    let name = Header::read(&mut metadata)
        .unwrap()
        .external_name()
        .unwrap();
    let mut actual = vec![0; name.length().bytes() as usize];
    metadata.read_exact_at(name.offset(), &mut actual).unwrap();
    assert_eq!(actual, filename);
    assert_eq!(data.length().unwrap().bytes(), CAPACITY);
}

#[test]
fn kept_external_file_cannot_alias_any_backing_graph_member() {
    let directory = tempfile::tempdir().unwrap();
    let folder = directory.path();
    let data = folder.join("kept.raw");
    let original = [0x73; 512];
    fs::write(&data, original).unwrap();
    fs::hard_link(&data, folder.join("alias.raw")).unwrap();
    let raw = BackingFile::new(b"alias.raw", BackingFormat::Raw).unwrap();
    let short = CreateOptions::v3(
        GuestCapacity::from_bytes(512).unwrap(),
        Layout::Standard(ClusterBits::from_encoded(9).unwrap()),
        RefcountWidth::Sixteen,
    );
    create_backed(
        FileStore::new(fs::File::create(folder.join("intermediate.qcow2")).unwrap()),
        short,
        raw,
    )
    .unwrap();
    files::create_external(
        &folder.join("parent-with-data.qcow2"),
        short,
        ExternalDataOptions::new(
            b"alias.raw",
            ExternalDataMode::Ordinary,
            ExternalDataPolicy::Keep,
        )
        .unwrap(),
        Preallocation::Metadata,
    )
    .unwrap();
    let destination = folder.join("destination.qcow2");
    for name in [
        b"intermediate.qcow2".as_slice(),
        b"parent-with-data.qcow2".as_slice(),
    ] {
        let external = ExternalDataOptions::new(
            b"kept.raw",
            ExternalDataMode::Ordinary,
            ExternalDataPolicy::KeepAndZeroPadding,
        )
        .unwrap()
        .with_backing(BackingFile::new(name, BackingFormat::Qcow2).unwrap());
        assert!(matches!(
            files::create_external(
                &destination,
                options(true),
                external,
                Preallocation::Metadata
            ),
            Err(files::ExternalCreateError::AliasedPath),
        ));
        assert!(!destination.exists());
        assert!(fs::read(&data).unwrap() == original);
    }
}

#[test]
fn keeping_external_data_matches_qemu_visibility() {
    use ExternalDataPolicy::{Keep, KeepAndZeroPadding};
    for (extended, raw, backing, policy) in [
        (false, true, false, Keep),
        (false, true, false, KeepAndZeroPadding),
        (true, true, false, KeepAndZeroPadding),
        (true, false, true, KeepAndZeroPadding),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path();
        let options = options_with_cluster(if extended { 15 } else { 14 }, extended);
        let cluster_size = options.layout().cluster_size().bytes();
        let rust_data = folder.join("rust.raw");
        let qemu_data = folder.join("qemu.raw");
        let original = vec![0x84; 65_536];
        fs::write(&rust_data, &original).unwrap();
        fs::write(&qemu_data, &original).unwrap();
        let mode = if raw {
            ExternalDataMode::Raw
        } else {
            ExternalDataMode::Ordinary
        };
        let allocation = if raw {
            Preallocation::Sparse
        } else {
            Preallocation::Metadata
        };
        let mut external = ExternalDataOptions::new(b"rust.raw", mode, policy).unwrap();
        let mut backing_opts = "";
        if backing {
            fs::write(folder.join("base.raw"), vec![0x42; CAPACITY as usize]).unwrap();
            external =
                external.with_backing(BackingFile::new(b"base.raw", BackingFormat::Raw).unwrap());
            backing_opts = ",backing_file=base.raw,backing_fmt=raw";
        }
        let extended_opt = if extended { "on" } else { "off" };
        let raw_opt = if raw { "on" } else { "off" };
        let allocation_opt = if raw { "off" } else { "metadata" };
        let qemu_opts = format!(
            "cluster_size={cluster_size},extended_l2={extended_opt},data_file=qemu.raw,data_file_raw={raw_opt},keep_data_file=on,preallocation={allocation_opt}{backing_opts}",
        );
        files::create_external(&folder.join("rust.qcow2"), options, external, allocation).unwrap();
        qemu(
            folder,
            "qemu-img",
            &[
                "create",
                "-f",
                "qcow2",
                "-o",
                &qemu_opts,
                "qemu.qcow2",
                &CAPACITY.to_string(),
            ],
        );
        let (pattern, byte) = if backing {
            ("read -P 0x42 0 512", 0x42)
        } else if extended {
            ("read -P 0 0 512", 0)
        } else {
            ("read -P 0x84 0 512", 0x84)
        };
        for path in ["rust.qcow2", "qemu.qcow2"] {
            qemu(folder, "qemu-img", &["check", "-f", "qcow2", path]);
            pattern_read(folder, "qcow2", path, pattern);
            let FileImage::Qcow2(mut disk) =
                files::open(&folder.join(path), DiskAccess::ReadOnly).unwrap()
            else {
                panic!("expected a QCOW2 image");
            };
            let mut readback = [0; 512];
            disk.read(GuestOffset::ZERO, &mut readback).unwrap();
            assert_eq!(readback, [byte; 512]);
        }
        let mut qemu_expected = original.clone();
        let alignment = if extended {
            cluster_size / 32
        } else {
            cluster_size
        };
        let padded_end = CAPACITY.next_multiple_of(alignment) as usize;
        qemu_expected[CAPACITY as usize..padded_end].fill(0);
        assert!(fs::read(qemu_data).unwrap() == qemu_expected);
        let rust_expected = if policy == Keep {
            original
        } else {
            qemu_expected
        };
        assert!(fs::read(rust_data).unwrap() == rust_expected);
    }
}

#[test]
fn extended_backed_preallocation_and_lazy_refcounts() {
    let standard = options(false);
    let v2 = CreateOptions::v2(standard.capacity(), standard.layout().cluster_bits());
    assert_eq!(
        v2.with_refcount_mode(RefcountMode::Lazy),
        Err(CreationFault::LazyNeedsVersion3),
    );
    let options = options(true)
        .with_refcount_mode(RefcountMode::Lazy)
        .unwrap();
    let backing = BackingFile::new(b"base.raw", BackingFormat::Raw).unwrap();
    assert_eq!(
        measure_backed(standard, backing, Preallocation::Metadata),
        Err(CreationFault::BackingPreallocation),
    );

    for (allocation, allocation_opt) in [
        (Preallocation::Sparse, "off"),
        (Preallocation::Metadata, "metadata"),
        #[cfg(any(target_os = "linux", target_os = "android"))]
        (Preallocation::Fallocate, "falloc"),
        (Preallocation::Full, "full"),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path();
        fs::write(folder.join("base.raw"), vec![0x42; CAPACITY as usize]).unwrap();
        let autodetect = allocation == Preallocation::Sparse;
        let backing = if autodetect {
            BackingFile::new(b"base.raw", BackingFormat::Detect).unwrap()
        } else {
            backing
        };
        let image = folder.join("rust.qcow2");
        create_backed_preallocated(
            FileStore::new(fs::File::create(&image).unwrap()),
            options,
            backing,
            allocation,
        )
        .unwrap();
        assert_eq!(
            fs::metadata(&image).unwrap().len(),
            measure_backed(options, backing, allocation)
                .unwrap()
                .file_length()
                .bytes(),
        );
        let qemu_opts = format!(
            "cluster_size=16384,extended_l2=on,backing_file=base.raw,backing_fmt=raw,lazy_refcounts=on,preallocation={allocation_opt}",
        );
        qemu(
            folder,
            "qemu-img",
            &[
                "create",
                "-f",
                "qcow2",
                "-o",
                &qemu_opts,
                "qemu.qcow2",
                &CAPACITY.to_string(),
            ],
        );
        for path in ["rust.qcow2", "qemu.qcow2"] {
            let info = qemu(folder, "qemu-img", &["info", "--output=json", path]);
            assert!(info.contains("\"lazy-refcounts\": true"), "{info}");
            assert_eq!(
                info.contains("\"backing-filename-format\""),
                !(autodetect && path == "rust.qcow2"),
                "{info}"
            );
            pattern_read(folder, "qcow2", path, "read -P 0x42 0 512");
            let FileImage::Qcow2(mut disk) =
                files::open(&folder.join(path), DiskAccess::ReadWrite).unwrap()
            else {
                panic!("expected a QCOW2 image");
            };
            let mut readback = [0; 512];
            disk.read(GuestOffset::ZERO, &mut readback).unwrap();
            assert_eq!(readback, [0x42; 512]);
            disk.write(GuestOffset::ZERO, &[0x21; 512]).unwrap();
            disk.flush().unwrap();
            drop(disk);
            pattern_read(folder, "qcow2", path, "read -P 0x21 0 512");
            pattern_read(folder, "qcow2", path, "read -P 0x42 512 512");
            qemu(folder, "qemu-img", &["check", "-f", "qcow2", path]);
        }
    }
}

#[test]
fn invalid_external_options_leave_destination_and_payload_untouched() {
    let directory = tempfile::tempdir().unwrap();
    let image = directory.path().join("disk.qcow2");
    let data = directory.path().join("disk.raw");
    let original = [0x80; 512];
    fs::write(&data, original).unwrap();
    let ordinary = ExternalDataOptions::new(
        b"disk.raw",
        ExternalDataMode::Ordinary,
        ExternalDataPolicy::Keep,
    )
    .unwrap();
    let raw =
        ExternalDataOptions::new(b"disk.raw", ExternalDataMode::Raw, ExternalDataPolicy::Keep)
            .unwrap()
            .with_backing(BackingFile::new(b"base.raw", BackingFormat::Raw).unwrap());
    let standard = options(false);
    let backed = ordinary.with_backing(BackingFile::new(b"base.raw", BackingFormat::Raw).unwrap());
    let v2 = CreateOptions::v2(standard.capacity(), standard.layout().cluster_bits());
    for (options, external, allocation, fault) in [
        (
            v2,
            ordinary,
            Preallocation::Metadata,
            CreationFault::ExternalDataVersion,
        ),
        (
            standard,
            raw,
            Preallocation::Sparse,
            CreationFault::ExternalRawBacking,
        ),
        (
            standard,
            ordinary,
            Preallocation::Sparse,
            CreationFault::ExternalDataUnmapped,
        ),
        (
            standard,
            ordinary,
            Preallocation::Full,
            CreationFault::ExternalDataOverwrite,
        ),
        (
            standard,
            backed,
            Preallocation::Metadata,
            CreationFault::BackingPreallocation,
        ),
    ] {
        assert_eq!(measure_external(options, external, allocation), Err(fault));
        assert!(files::create_external(&image, options, external, allocation).is_err());
        assert!(!image.exists());
        assert_eq!(fs::read(&data).unwrap(), original);
    }
    let fresh = ExternalDataOptions::new(
        b"disk.raw",
        ExternalDataMode::Ordinary,
        ExternalDataPolicy::CreateNew,
    )
    .unwrap();
    assert!(files::create_external(&image, standard, fresh, Preallocation::Metadata).is_err());
    assert!(!image.exists());
    assert_eq!(fs::read(&data).unwrap(), original);

    let alias = ExternalDataOptions::new(
        b"disk.qcow2",
        ExternalDataMode::Raw,
        ExternalDataPolicy::CreateNew,
    )
    .unwrap();
    assert!(matches!(
        files::create_external(&image, standard, alias, Preallocation::Sparse),
        Err(files::ExternalCreateError::AliasedPath),
    ));
    assert!(!image.exists());

    let small_clusters = options_with_cluster(9, false);
    let long_name = [b'x'; 512];
    let oversized = ExternalDataOptions::new(
        &long_name,
        ExternalDataMode::Raw,
        ExternalDataPolicy::CreateNew,
    )
    .unwrap();
    assert!(matches!(
        measure_external(small_clusters, oversized, Preallocation::Sparse),
        Err(CreationFault::ExternalHeaderSpace { .. }),
    ));
}
