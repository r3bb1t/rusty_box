//! Optical media and buffered ATAPI replies for the i440FX continuation profile.

use core::num::NonZeroU32;

use rusty_box_bximage::disk::{Attachment, DiskAccess, GuestCapacity, ReadDisk};

use crate::iodev::harddrv::CDROM_SECTOR_SIZE;

/// An ATAPI drive in the source VM's configuration. Pass the original disc
/// separately because a QEMU internal disk snapshot does not contain it.
#[derive(Debug, Default)]
pub struct PcCdrom {
    medium: Option<(Attachment, NonZeroU32)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PcCdromFault {
    #[error("an ATAPI disc requires a read-only attachment")]
    Writable,
    #[error("ATAPI disc capacity {found:?} is outside 1 through 2^32-1 full 2048-byte blocks")]
    Capacity { found: GuestCapacity },
}

impl PcCdrom {
    pub const fn empty() -> Self {
        Self { medium: None }
    }

    pub fn from_image(image: Attachment) -> Result<Self, PcCdromFault> {
        if image.access() != DiskAccess::ReadOnly {
            return Err(PcCdromFault::Writable);
        }
        let found = image.capacity();
        let sector_bytes = CDROM_SECTOR_SIZE as u64;
        let sectors = u32::try_from(found.bytes() / sector_bytes)
            .ok()
            .and_then(NonZeroU32::new)
            .filter(|_| found.bytes().is_multiple_of(sector_bytes))
            .ok_or(PcCdromFault::Capacity { found })?;
        Ok(Self {
            medium: Some((image, sectors)),
        })
    }

    pub(crate) fn into_medium(self) -> Option<(Attachment, NonZeroU32)> {
        self.medium
    }
}
