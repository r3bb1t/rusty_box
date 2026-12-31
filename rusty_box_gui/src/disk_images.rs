use rusty_box_bximage::CreatedImage;
#[cfg(feature = "gui-egui")]
use rusty_box_bximage::{BYTES_PER_GIB, BYTES_PER_MIB, CreatedImageKind, ImageSize};
#[cfg(not(target_arch = "wasm32"))]
use rusty_box_bximage::{ExistingFilePolicy, SectorSize};

#[cfg(not(target_arch = "wasm32"))]
use crate::config::ResolvedDiskCreation;
#[cfg(not(target_arch = "wasm32"))]
use crate::error::RunError;

/// Result of provisioning a startup disk image.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DiskProvisionOutcome {
    /// A new image was written to disk.
    Created(CreatedImage),
    /// An existing, valid image was kept as-is (no data written).
    Reused {
        path: std::path::PathBuf,
        capacity: rusty_box_bximage::disk::ByteCount,
    },
}

#[cfg(not(target_arch = "wasm32"))]
const SECTOR_BYTES: u64 = 512;

/// Reuse an existing disk without changing its metadata.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn provision_startup_disk(
    creation: &ResolvedDiskCreation,
    selection: rusty_box_bximage::files::ImageSelection,
) -> Result<DiskProvisionOutcome, RunError> {
    use rusty_box_bximage::files::{self, FileImageError};

    if creation.overwrite {
        return create_startup_disk(creation).map(DiskProvisionOutcome::Created);
    }

    match files::inspect_as(&creation.path, selection) {
        Ok(info) => {
            let bytes = info.capacity().bytes();
            if bytes == 0 || bytes % SECTOR_BYTES != 0 {
                Err(RunError::InvalidExistingDiskImage {
                    path: creation.path.clone(),
                    len: bytes,
                })
            } else {
                Ok(DiskProvisionOutcome::Reused {
                    path: creation.path.clone(),
                    capacity: info.capacity(),
                })
            }
        }
        Err(FileImageError::Open { source }) if source.kind() == std::io::ErrorKind::NotFound => {
            create_startup_disk(creation).map(DiskProvisionOutcome::Created)
        }
        Err(source) => Err(RunError::DiskImage {
            path: creation.path.clone(),
            source,
        }),
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn create_startup_disk(
    creation: &ResolvedDiskCreation,
) -> Result<CreatedImage, RunError> {
    let policy = if creation.overwrite {
        ExistingFilePolicy::Truncate
    } else {
        ExistingFilePolicy::CreateNew
    };
    create_hard_disk(&creation.path, creation.size, creation.format, policy)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn create_hard_disk(
    path: &std::path::Path,
    size: rusty_box_bximage::ImageSize,
    format: crate::config::DiskFormatName,
    policy: ExistingFilePolicy,
) -> Result<CreatedImage, RunError> {
    use rusty_box_bximage::disk::GuestCapacity;
    use rusty_box_bximage::files::{self, FileImageError};
    use rusty_box_bximage::qcow2::write::CreateOptions;

    match format {
        crate::config::DiskFormatName::Raw => {
            rusty_box_bximage::create_flat_hard_disk(path, size, SectorSize::Bytes512, policy)
                .map_err(|source| RunError::DiskCreate { source })
        }
        crate::config::DiskFormatName::Qcow2 => {
            let image_error = |source| RunError::DiskImage {
                path: path.to_owned(),
                source,
            };
            let capacity = GuestCapacity::from_bytes(size.bytes())
                .map_err(|source| image_error(FileImageError::Capacity(source)))?;
            let geometry = rusty_box_bximage::qcow2_geometry(capacity)
                .map_err(|source| RunError::DiskCreateSize { source })?;
            files::create_with(path, CreateOptions::new(capacity), policy).map_err(image_error)?;
            Ok(rusty_box_bximage::describe_qcow2(path, geometry))
        }
    }
}

#[cfg(feature = "gui-egui")]
pub(crate) fn format_created_image_message(created: &CreatedImage) -> String {
    match &created.kind {
        CreatedImageKind::HardDisk { geometry } => format!(
            "Created hard disk {} ({}, {} bytes, CHS={}/{}/{})",
            created.path.display(),
            display_hard_disk_size(created.bytes),
            created.bytes,
            geometry.cylinders,
            geometry.heads,
            geometry.sectors_per_track
        ),
        CreatedImageKind::Floppy { format } => format!(
            "Created floppy {} ({}, {} bytes)",
            created.path.display(),
            format.friendly_label(),
            created.bytes
        ),
    }
}

#[cfg(feature = "gui-egui")]
fn display_hard_disk_size(bytes: u64) -> String {
    let mib = bytes.div_ceil(BYTES_PER_MIB);
    if mib != 0 && mib % (BYTES_PER_GIB / BYTES_PER_MIB) == 0 {
        ImageSize::gib(mib / (BYTES_PER_GIB / BYTES_PER_MIB)).display()
    } else {
        ImageSize::mib(mib).display()
    }
}
