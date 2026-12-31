use super::{FileSpan, QcowError, StoreFault};
use crate::disk::ByteCount;
use crate::storage::{FileLength, FileOffset, ReadStore};

pub(super) fn be_u16(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

pub(super) fn be_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

pub(super) fn be_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from(be_u32(bytes, at)) << 32 | u64::from(be_u32(bytes, at + 4))
}

pub(super) fn read<S: ReadStore, A>(
    store: &mut S,
    len: FileLength,
    offset: FileOffset,
    out: &mut [u8],
) -> Result<(), QcowError<S::Error, A>> {
    let extent = FileSpan::new(offset, ByteCount::of(out));
    if !extent.fits(len) {
        return Err(QcowError::Storage(StoreFault::OutsideFile {
            extent,
            file_length: len,
        }));
    }
    store
        .read_exact_at(offset, out)
        .map_err(|source| QcowError::Storage(StoreFault::Read { extent, source }))
}
