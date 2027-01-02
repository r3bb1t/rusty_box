use super::super::WritableAuxiliary;
use super::{
    BitmapEntry, BitmapPage, CompressionDecoder, Header, WritableImage, WriteError, read_at,
};
use crate::disk::{ByteCount, GuestOffset, GuestRange};
use crate::storage::{FileLength, FileOffset, WriteStore};

impl<S: WriteStore, C: CompressionDecoder, A: WritableAuxiliary<S::Error>> WritableImage<S, C, A> {
    pub(super) fn merge_mixed_granularities(
        &mut self,
        source: BitmapEntry,
        destination: BitmapEntry,
    ) -> Result<(), WriteError<S::Error>> {
        let header = self.image.header();
        let length = self.image.store.length().map_err(WriteError::StoreLength)?;
        visit_dirty_ranges(
            source,
            header,
            length,
            self,
            |image, offset, bytes| read_at(&mut image.image.store, offset.bytes(), bytes),
            |image, range| image.mark_bitmap(destination, range),
        )
    }
}

pub(super) fn visit_dirty_ranges<T, E>(
    source: BitmapEntry,
    header: Header,
    length: FileLength,
    context: &mut T,
    mut read: impl FnMut(&mut T, FileOffset, &mut [u8]) -> Result<(), WriteError<E>>,
    mut mark: impl FnMut(&mut T, GuestRange) -> Result<(), WriteError<E>>,
) -> Result<(), WriteError<E>> {
    let capacity = header.capacity();
    let granularity = source.granularity.bytes().bytes();
    let source_bits = source.granularity.bit_count(capacity);
    let cluster = header.layout().cluster_size().bytes();
    let bits_per_page = cluster * 8;

    // Keep dirty runs intact across byte and page boundaries. The destination
    // expands each range to its own granularity.
    let mut run = None;
    let mut visit = |context: &mut T, bit: u64, dirty: bool| -> Result<(), WriteError<E>> {
        if dirty {
            run.get_or_insert(bit);
        } else if let Some(first) = run.take() {
            let start = first * granularity;
            let end = (bit * granularity).min(capacity.bytes());
            let range = GuestRange::checked(
                GuestOffset::from_bytes(start),
                ByteCount::from_bytes(end - start),
                capacity,
            )?;
            mark(context, range)?;
        }
        Ok(())
    };

    for index in 0..source_bits.div_ceil(bits_per_page) {
        let first = index * bits_per_page;
        let end = (first + bits_per_page).min(source_bits);
        let slot = FileOffset::from_bytes(source.table.offset().bytes() + index * 8);
        let mut word = [0; 8];
        read(context, slot, &mut word)?;
        let page = BitmapPage::decode(u64::from_be_bytes(word), slot, cluster, length)?;
        match page {
            BitmapPage::Zeroes => visit(context, first, false)?,
            BitmapPage::Ones => visit(context, first, true)?,
            BitmapPage::Data(data) => {
                let page_bytes = (end - first).div_ceil(8);
                let mut buffer = [0; 256];
                for offset in (0..page_bytes).step_by(buffer.len()) {
                    let count = (page_bytes - offset).min(buffer.len() as u64) as usize;
                    let bytes = &mut buffer[..count];
                    read(
                        context,
                        FileOffset::from_bytes(data.bytes() + offset),
                        bytes,
                    )?;
                    for (index, &byte) in bytes.iter().enumerate() {
                        let at = first + (offset + index as u64) * 8;
                        match byte {
                            0 => visit(context, at, false)?,
                            u8::MAX => visit(context, at, true)?,
                            _ => {
                                for bit in at..(at + 8).min(end) {
                                    visit(context, bit, byte & (1 << (bit - at)) != 0)?;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    visit(context, source_bits, false)
}
