use super::{RefcountWidth, WriteError, read_at, write_at};
use crate::storage::{FileOffset, ReadStore, WriteStore};

pub(super) const fn order(width: RefcountWidth) -> u32 {
    match width {
        RefcountWidth::One => 0,
        RefcountWidth::Two => 1,
        RefcountWidth::Four => 2,
        RefcountWidth::Eight => 3,
        RefcountWidth::Sixteen => 4,
        RefcountWidth::ThirtyTwo => 5,
        RefcountWidth::SixtyFour => 6,
    }
}

#[derive(Clone, Copy)]
pub(super) struct RefcountGeometry {
    width: RefcountWidth,
    entries: u64,
}

impl RefcountGeometry {
    pub(super) fn new(cluster_size: u64, width: RefcountWidth) -> Self {
        let bits = 1 << order(width);
        Self {
            width,
            entries: cluster_size * 8 / bits,
        }
    }

    pub(super) fn entries(self) -> u64 {
        self.entries
    }

    pub(super) fn get<S: ReadStore>(
        self,
        store: &mut S,
        block: FileOffset,
        index: u64,
    ) -> Result<u64, WriteError<S::Error>> {
        let size = 1 << order(self.width);
        let bit = index * size;
        let start = block.bytes() + bit / 8;
        if size < 8 {
            let mut byte = [0];
            read_at(store, start, &mut byte)?;
            let mask = (1 << size) - 1;
            return Ok(u64::from(byte[0] >> (bit % 8) & mask));
        }
        let count = size as usize / 8;
        let mut bytes = [0; 8];
        read_at(store, start, &mut bytes[8 - count..])?;
        Ok(u64::from_be_bytes(bytes))
    }

    pub(super) fn visit<S, F>(
        self,
        store: &mut S,
        block: FileOffset,
        first: u64,
        count: u64,
        visit: &mut F,
    ) -> Result<(), WriteError<S::Error>>
    where
        S: ReadStore,
        F: FnMut(&mut S, u64) -> Result<(), WriteError<S::Error>>,
    {
        let bits = u64::from(self.width.bits());
        let end = first + count;
        let mut index = first;
        let mut buffer = [0; 1024];
        while index < end {
            let byte_start = index * bits / 8;
            let byte_end = (end * bits)
                .div_ceil(8)
                .min(byte_start + buffer.len() as u64);
            let bytes = &mut buffer[..(byte_end - byte_start) as usize];
            read_at(store, block.bytes() + byte_start, bytes)?;
            let chunk_end = end.min(byte_end * 8 / bits);
            if bits < 8 {
                let mask = (1_u8 << bits) - 1;
                while index < chunk_end {
                    let bit = index * bits;
                    let value = bytes[(bit / 8 - byte_start) as usize] >> (bit % 8) & mask;
                    visit(store, u64::from(value))?;
                    index += 1;
                }
            } else {
                for encoded in bytes.chunks_exact((bits / 8) as usize) {
                    let mut value = [0; 8];
                    value[8 - encoded.len()..].copy_from_slice(encoded);
                    visit(store, u64::from_be_bytes(value))?;
                    index += 1;
                }
            }
        }
        Ok(())
    }

    pub(super) fn first_set_after<S: ReadStore>(
        self,
        store: &mut S,
        block: FileOffset,
        first: u64,
    ) -> Result<Option<NonzeroRefcount>, WriteError<S::Error>> {
        let bits = u64::from(self.width.bits());
        let next_bit = first * bits;
        let mut cursor = next_bit / 8;
        let limit = self.entries * bits / 8;
        let mut buffer = [0; 512];
        while cursor < limit {
            let count = (limit - cursor).min(buffer.len() as u64) as usize;
            read_at(store, block.bytes() + cursor, &mut buffer[..count])?;
            if cursor == next_bit / 8 {
                buffer[0] &= u8::MAX << (next_bit % 8);
            }
            for (index, byte) in buffer[..count].iter().enumerate() {
                if *byte != 0 {
                    let bit = (cursor + index as u64) * 8 + u64::from(byte.trailing_zeros());
                    let index = bit / bits;
                    let count = self.get(store, block, index)?;
                    return Ok(Some(NonzeroRefcount { index, count }));
                }
            }
            cursor += count as u64;
        }
        Ok(None)
    }

    pub(super) fn set<S: WriteStore>(
        self,
        store: &mut S,
        block: FileOffset,
        index: u64,
        value: u64,
    ) -> Result<(), WriteError<S::Error>> {
        let size = 1 << order(self.width);
        let bit = index * size;
        let start = block.bytes() + bit / 8;
        if size < 8 {
            let mut byte = [0];
            read_at(store, start, &mut byte)?;
            let mask = ((1 << size) - 1) << (bit % 8);
            byte[0] = (byte[0] & !mask) | ((value as u8) << (bit % 8));
            return write_at(store, start, &byte);
        }
        let count = size as usize / 8;
        write_at(store, start, &value.to_be_bytes()[8 - count..])
    }

    /// Initialize the first `count` entries of a new, zero-filled block to one.
    pub(super) fn initialize<S: WriteStore>(
        self,
        store: &mut S,
        block: FileOffset,
        count: u64,
    ) -> Result<(), WriteError<S::Error>> {
        const WINDOW: usize = 512;
        let size = 1 << order(self.width);
        let mut bytes = [0; WINDOW];
        if size < 8 {
            let mut packed = 0u8;
            for shift in (0..8).step_by(size) {
                packed |= 1 << shift;
            }
            bytes.fill(packed);
        } else {
            for group in bytes.chunks_exact_mut(size / 8) {
                group[size / 8 - 1] = 1;
            }
        }

        let total_bits = count * size as u64;
        let mut remaining = total_bits / 8;
        let mut at = block.bytes();
        while remaining != 0 {
            let amount = remaining.min(WINDOW as u64) as usize;
            write_at(store, at, &bytes[..amount])?;
            at += amount as u64;
            remaining -= amount as u64;
        }
        let tail = total_bits % 8;
        if tail != 0 {
            write_at(store, at, &[bytes[0] & ((1 << tail) - 1)])?;
        }
        Ok(())
    }
}

pub(super) struct NonzeroRefcount {
    pub(super) index: u64,
    pub(super) count: u64,
}
