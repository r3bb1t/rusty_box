# rusty_box_bximage

`rusty_box_bximage` reads and writes raw and QCOW2 disk images. It also provides Bochs-compatible hard-disk geometry, floppy formats, and size parsing.

## QCOW2

The default build uses `no_std` with caller-owned storage and scratch. `ReadStore` and `WriteStore` address the image file. `ReadDisk` and `WriteDisk` address the virtual disk and can also represent other image formats. Use `BufferStore` for caller-owned mutable memory or enable `std` for the file adapters in `files`.

`files::open` detects raw and QCOW2 images. The QCOW2 reader supports v2 and v3, internal snapshots, compressed clusters, backing chains and external data files. `files::open_snapshot` opens a saved disk view. The writable interface supports standalone images, including copy-on-write updates with internal snapshots, persistent bitmaps, resizing, and reference count checks. `conversion` can flatten a readable disk view into a standalone image. `CreateOptions::new` uses sparse QCOW2 v3 with 64 KiB clusters and 16-bit refcounts.

Use the optional `luks` feature for read-only access to supported QEMU LUKS images with a supplied passphrase. The optional `zstd-encoder` feature provides a hosted Zstandard encoder. A freestanding caller can supply a codec through the typed compression interface.

The pinned interoperability workflow exercises these interfaces against QEMU 11.2.0. Saved QEMU VM state can be preserved and inspected separately from the disk view. Native continuation is available for the i440FX and Arm `virt` profiles described below. [QEMU interoperability workflow](../.github/workflows/qemu-interop.yml)

## Flat images, and when they are sparse

An image is written by seeking to its last 512 bytes and writing them as zeros. The crate sets no sparse flag, so whether the region before those bytes takes disk space is up to the host filesystem. Filesystems that leave a seeked-over region unallocated, such as ext4 and APFS, produce a sparse file. NTFS allocates the whole image, so a `20G` disk created on Windows takes 20 GiB of disk space immediately.

## Sizes

`ImageSize::parse` accepts a whole number followed by an optional unit, with no space between them. Leading and trailing whitespace is trimmed.

| Input | Unit |
| --- | --- |
| `512` (no unit) | MiB |
| `512M`, `512MB`, `512MiB` (any case) | MiB (1024 × 1024 bytes) |
| `20G`, `20GB`, `20GiB` (any case) | GiB (1024³ bytes) |

`MB` and `GB` are binary units here, the same as `MiB` and `GiB`. An empty string is `BxImageError::MissingSize`. A decimal (`1.5G`), zero, a sign, an inner space (`20 G`) or any other unit is `InvalidSize`. A number too large for a `u64` byte count is `SizeOverflow`.

Sizes can also be built directly with `ImageSize::mib`, `ImageSize::gib` and `ImageSize::from_bytes`. `DEFAULT_HARD_DISK_SIZE` is 20 GiB, which `rusty_box_gui` uses when `--create-disk` or a VM file's `[disk.create]` names no size. The shell's New Hard Disk sheet has its own default, 32 GB.

## Hard-disk geometry

`calculate_hard_disk_geometry(size, sector_size)` follows these rules:

- Every disk has 16 heads and 63 sectors per track (`HARD_DISK_HEADS`, `HARD_DISK_SECTORS_PER_TRACK`).
- The cylinder count is the requested size divided by 16 × 63 × the sector size, rounded down. The image is therefore truncated to whole cylinders and usually comes out slightly smaller than requested. A `20G` request gives 41,610 cylinders and 21,474,754,560 bytes, not 21,474,836,480.
- Requests under 10 MiB (`MIN_HARD_DISK_SIZE`) fail with `HardDiskTooSmall`.
- The cylinder count must stay below 2^24 (`BOCHS_MAX_CYLINDERS`), or the call fails with `CylinderOverflow`. With 512-byte sectors, a request of 8064 GiB or more fails.
- The sector size is `SectorSize::Bytes512`, `Bytes1024` or `Bytes4096`. `SectorSize::from_bytes` rejects any other value with `UnsupportedSectorSize`.

## Floppies

`FloppyFormat::ALL` lists the ten bximage floppy sizes. `FloppyFormat::parse_label` matches the labels below, ignoring case. `friendly_label` returns a description such as `1.44 MB (3.5" HD)`.

| Label | Sectors | Bytes |
| --- | --- | --- |
| `160k` | 320 | 163,840 |
| `180k` | 360 | 184,320 |
| `320k` | 640 | 327,680 |
| `360k` | 720 | 368,640 |
| `720k` | 1,440 | 737,280 |
| `1.2M` | 2,400 | 1,228,800 |
| `1.44M` | 2,880 | 1,474,560 |
| `1.68M` | 3,360 | 1,720,320 |
| `1.72M` | 3,444 | 1,763,328 |
| `2.88M` | 5,760 | 2,949,120 |

## Writing an image

There are two ways to write an image:

- **To a file.** `create_flat_hard_disk(path, size, sector_size, policy)` and `create_floppy(path, format, policy)`. With `ExistingFilePolicy::CreateNew`, an existing path is refused with `AlreadyExists`. With `ExistingFilePolicy::Truncate`, it is replaced.
- **To any `Write + Seek`.** `create_flat_hard_disk_to_writer(display_path, &mut writer, size, sector_size)` and `create_floppy_to_writer(display_path, &mut writer, format)`. An in-memory `Cursor<Vec<u8>>` works, and it is how the browser build of `rusty_box_gui` produces its downloads. `display_path` only names the image in the returned `CreatedImage` and in error messages.

Every call returns a `CreatedImage` with these fields:

- `path`
- `bytes`: the final size.
- `kind`: `HardDisk { geometry }` or `Floppy { format }`.
- `bochsrc_line`: the matching Bochs configuration line, either `ata0-master: type=disk, path="…", mode=flat` (with `, sect_size=N` added for sectors other than 512 bytes) or `floppya: image="…", status=inserted`.

## Examples

Sizes and geometry, which touch no file:

```rust
use rusty_box_bximage::{calculate_hard_disk_geometry, BxImageError, ImageSize, SectorSize};

fn main() -> Result<(), BxImageError> {
    assert_eq!(ImageSize::parse("20G")?, ImageSize::gib(20));
    assert_eq!(ImageSize::parse("512")?, ImageSize::mib(512));
    for rejected in ["1.5G", "0", "20 G", "20T"] {
        assert!(matches!(
            ImageSize::parse(rejected),
            Err(BxImageError::InvalidSize { .. })
        ));
    }

    let geometry = calculate_hard_disk_geometry(ImageSize::gib(20), SectorSize::Bytes512)?;
    assert_eq!(geometry.cylinders, 41_610);
    assert_eq!((geometry.heads, geometry.sectors_per_track), (16, 63));
    assert_eq!(geometry.final_bytes, 21_474_754_560);

    assert!(matches!(
        calculate_hard_disk_geometry(ImageSize::mib(9), SectorSize::Bytes512),
        Err(BxImageError::HardDiskTooSmall { .. })
    ));
    assert!(calculate_hard_disk_geometry(ImageSize::gib(8063), SectorSize::Bytes512).is_ok());
    assert!(matches!(
        calculate_hard_disk_geometry(ImageSize::gib(8064), SectorSize::Bytes512),
        Err(BxImageError::CylinderOverflow { .. })
    ));
    Ok(())
}
```

Images written to memory:

```rust
use rusty_box_bximage::{
    create_flat_hard_disk_to_writer, create_floppy_to_writer, BxImageError, CreatedImageKind,
    FloppyFormat, ImageSize, SectorSize,
};
use std::io::Cursor;

fn main() -> Result<(), BxImageError> {
    let mut disk = Cursor::new(Vec::new());
    let created =
        create_flat_hard_disk_to_writer("c.img", &mut disk, ImageSize::mib(10), SectorSize::Bytes512)?;
    // 20 cylinders x 16 heads x 63 sectors x 512 bytes.
    assert_eq!(created.bytes, 10_321_920);
    assert_eq!(disk.get_ref().len() as u64, created.bytes);
    assert!(matches!(
        &created.kind,
        CreatedImageKind::HardDisk { geometry } if geometry.cylinders == 20
    ));
    assert_eq!(
        created.bochsrc_line,
        r#"ata0-master: type=disk, path="c.img", mode=flat"#
    );

    let mut floppy = Cursor::new(Vec::new());
    let created = create_floppy_to_writer("boot.img", &mut floppy, FloppyFormat::M1_44)?;
    assert_eq!(floppy.get_ref().len(), 1_474_560);
    assert_eq!(created.bochsrc_line, r#"floppya: image="boot.img", status=inserted"#);
    Ok(())
}
```

Images written to files. This example is compiled but not run by the doc tests, because it would write a 20 GiB file into the working directory:

```rust,no_run
use rusty_box_bximage::{
    create_flat_hard_disk, create_floppy, BxImageError, ExistingFilePolicy, FloppyFormat,
    ImageSize, SectorSize,
};

fn main() -> Result<(), BxImageError> {
    let disk = create_flat_hard_disk(
        "c.img",
        ImageSize::parse("20G")?,
        SectorSize::Bytes512,
        ExistingFilePolicy::CreateNew,
    )?;
    println!("{} bytes; bochsrc: {}", disk.bytes, disk.bochsrc_line);

    let floppy = create_floppy("boot.img", FloppyFormat::M1_44, ExistingFilePolicy::Truncate)?;
    println!("bochsrc: {}", floppy.bochsrc_line);
    Ok(())
}
```

## Verification

This README is the crate's documentation (`#![doc = include_str!("../README.md")]` in `src/lib.rs`), so its examples are doc tests:

```powershell
cargo test --release -p rusty_box_bximage          # unit tests and doc tests
cargo test --release -p rusty_box_bximage --doc    # the examples above only
```

## QCOW2 images

The default build uses `no_std` and requires no allocator. Use the
`disk::ReadDisk` and `disk::WriteDisk` capabilities over a `storage`
implementation. `storage::SliceStore` reads borrowed bytes, and
`storage::BufferStore` grows an image inside caller-provided space.
Enable `std` for opening files and for the Bochs raw-image creation helpers.

The QCOW2 driver reads v2 and v3 images, internal snapshots, external data
and backing disks. The hosted reader resolves local backing and data files
and supports DEFLATE and Zstandard reads. Freestanding DEFLATE reads can use
`qcow2::CompressionWorkspace` with caller-provided scratch.

On an existing PC configuration, attach a QCOW2 image using `--disk` or
`disk.path`. Workstation detects the image header. Use `--disk-format qcow2`
to require the format explicitly, and `--disk-snapshot NAME` to open a
read-only view of its saved sectors. The same flags work with an Arm
configuration. On Arm the TOML options are `virt.disk_format` and
`virt.disk_snapshot`.

Create a sparse QCOW2 disk for a PC configuration with
`--create-disk system.qcow2 --disk-format qcow2 --create-disk-size 20G`.
An existing image is retained unless replacement is explicitly requested.
File creation and attachment report errors with structured source chains.

For an external QCOW2 data file, use `qcow2::write::create_external` with
separate writable stores, or `files::create_external` to publish a new image
on the host. Hosted creation records an absolute data path so QEMU can
open the image from any working directory. `ExternalDataOptions` selects
ordinary or raw data and whether to create or keep the data file.
Raw mode promotes sparse creation to
metadata preallocation. `Keep` preserves all existing bytes.
`KeepAndZeroPadding` matches QEMU 11.2.0's behavior of zeroing the padding
between the guest's end and the next cluster or subcluster boundary.
Extended L2 keeps the preallocated external subclusters logically
unallocated, so an existing raw file can contain bytes that are initially
hidden in the QCOW2 view. `measure_external` reports metadata and data sizes
separately.

Use `create_backed_preallocated` to preallocate an embedded overlay with
extended L2 entries. Guest reads still fall through to the backing file.
`CreateOptions::with_refcount_mode` can set the v3 lazy-refcounts feature
at creation. `WritableImage::amend_refcount_width` repacks an existing v3
image without changing its disk or snapshot contents.

`WritableImage::resize` preserves persistent dirty bitmaps on QCOW2 v3.
It keeps dirty bits for the retained disk, including a partially retained
bitmap region, and clears discarded bits before a later grow.
`WritableImage::merge_bitmaps` accepts different granularities and marks
each destination region that overlaps a dirty source region.

Internal snapshot sectors and a checkpoint's saved machine state are
available through separate readers. The optional QEMU migration framing
reads and writes v3 stream records. Native continuation of arbitrary QEMU CPU and
device state requires machine-specific translation.

For native PC and Arm checkpoints, assign each attached disk a
`CheckpointDiskIdentity` that identifies its VM slot and medium across
writes. `files::open_attachment` opens raw or QCOW2 disks as the same
`Attachment` type. `AttachmentOptions::active` selects the guest access,
`active_as` also selects the format, and `saved` selects a read-only
snapshot. `with_checkpoint_identity` records the disk identity when
opening the attachment. `CheckpointStore::publish_runtime` captures the
current disks and machine state through an exclusive machine borrow.
Reopen by checkpoint ID and disk identities with `open_runtime_checkpoint`,
and attach the private disk forks before restoring the saved native state.

For a headless QEMU 11.2.0 `pc-i440fx-11.2` snapshot with one `qemu64` TCG
CPU, a VM-clock RTC, and up to four IDE hard disks, use
`rusty_box::qemu_state::resume_hosted_pc_checkpoint` with an imported
checkpoint. `PcResumeInputs::new` takes the original BIOS, guest memory
size, and disk geometry. A single `DiskGeometry` configures the primary
master. Use `PcIdeGeometry::with_disk` for each populated socket in any
other layout and `AtaSlot::checkpoint_slot` to identify the corresponding
disk in the checkpoint. Any populated socket can carry the saved VM state.
The resume path loads RAM, checks the BIOS against the snapshot, and
attaches private forks of the saved disks. The returned interpreter
machine is ready to step, including buffered LBA PIO, restartable
bus-master DMA reads and writes, and interrupted ATA identification replies.
Supply configuration-specific firmware
files via `PcFirmwareMemory::with_catalog`. The `qemu-state` and `std`
features enable this hosted entry point.

For QEMU 11.2.0 Arm `virt-11.2`, the Arm crate's `qemu-state`
feature supports a native continuation path for the one-CPU Cortex-A57
TCG profile with GICv2 and a single virtio-mmio block device. Import the
source snapshot set with `CheckpointStore::import_snapshot`. Each
`CheckpointSource` specifies the saved view, disk identity and guest
access. The receipt opens the exact imported generation with
`ImportedCheckpoint::open`. `open_imported_checkpoint` reopens it after
restart using the checkpoint ID and disk identities.

Use `inspect_hosted_arm_checkpoint` to size the RAM and flash buffers and
check the saved disk's capacity and access. Supply the original firmware
catalog, flash access modes and block configuration to
`resume_hosted_arm_checkpoint`.
The Arm continuation profile requires a writable virtio disk.
The source must use `-icount shift=0,sleep=off` and `-rtc clock=vm` with
virtualization and secure state disabled.

After running the guest, publish the resumed machine with
`CheckpointStore::publish_runtime`. The new internal snapshot carries the
live QEMU stream. Use `HostedCheckpoint::export_qcow2_member` to make an
independent writable copy, and load its internal snapshot in QEMU using
the same VM configuration. The Workstation `--disk-snapshot` option opens
a saved disk view. The whole-machine path is available through the
checkpoint APIs.

Run the suite against the pinned QEMU 11.2.0 build with
`cargo test --release -p rusty_box_bximage --features qemu-interop`.
Put the image tools and x86_64 and AArch64 system emulators on `PATH`.
For a build from source, set `QEMU_BIOS_DIR` to the upstream `pc-bios`
directory. The tests create and modify disposable disk images.

Enable `luks` to read standalone LUKS1 images using the AES-XTS,
plain64 and PBKDF2-SHA256 profile. Pass a secret explicitly through
`qcow2::Image::open_luks` or `files::open_luks`. Keyslot creation,
key rotation and encrypted writes are separate from this read capability.
