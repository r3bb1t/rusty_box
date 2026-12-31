#![cfg(all(feature = "luks", feature = "qemu-interop"))]

use std::fs::{File, write};
use std::process::Command;

use rusty_box_bximage::disk::{GuestOffset, ReadDisk};
use rusty_box_bximage::qcow2::luks::{KdfLimit, LuksFault, Passphrase};
use rusty_box_bximage::qcow2::{Image, QcowError};
use rusty_box_bximage::storage::FileStore;

#[test]
#[ignore = "requires a crypto-enabled QEMU build"]
fn opens_qemu_luks_with_the_supplied_secret() {
    let dir = tempfile::tempdir().unwrap();
    let pass = b"disposable qemu interoperability passphrase";
    write(dir.path().join("key"), pass).unwrap();
    let img = std::env::var_os("QEMU_IMG").unwrap_or_else(|| "qemu-img".into());
    let io = std::env::var_os("QEMU_IO").unwrap_or_else(|| "qemu-io".into());
    let run = |program: &std::ffi::OsStr, args: &[&str]| {
        let out = Command::new(program)
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    run(
        &img,
        &[
            "create",
            "--object",
            "secret,id=key,file=key",
            "-f",
            "qcow2",
            "-o",
            "encrypt.format=luks,encrypt.key-secret=key,encrypt.iter-time=1",
            "test.qcow2",
            "1M",
        ],
    );
    run(
        &io,
        &[
            "--object",
            "secret,id=key,file=key",
            "--image-opts",
            "-c",
            "write -P 97 65536 1024",
            "driver=qcow2,encrypt.key-secret=key,file.driver=file,file.filename=test.qcow2",
        ],
    );

    let open = || FileStore::new(File::open(dir.path().join("test.qcow2")).unwrap());
    assert!(matches!(
        Image::open_luks(open(), Passphrase::new(b"wrong secret"), KdfLimit::DEFAULT),
        Err(QcowError::Luks(LuksFault::IncorrectPassphrase))
    ));
    let mut image = Image::open_luks(open(), Passphrase::new(pass), KdfLimit::DEFAULT).unwrap();
    let mut data = [1; 1024];
    image
        .read(GuestOffset::from_bytes(65_536), &mut data)
        .unwrap();
    assert_eq!(data, [97; 1024]);
    image
        .read(GuestOffset::from_bytes(65_535), &mut data)
        .unwrap();
    assert_eq!(data[0], 0);
    assert_eq!(&data[1..], &[97; 1023]);
}
