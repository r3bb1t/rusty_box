use super::super::WritableAuxiliary;
use super::{
    BitmapEntry, BitmapPage, CompressionDecoder, WritableImage, WriteError, read_at, read_word,
};
use crate::disk::{ByteCount, GuestOffset, GuestRange};
use crate::storage::{FileOffset, WriteStore};

impl<S: WriteStore, C: CompressionDecoder, A: WritableAuxiliary<S::Error>> WritableImage<S, C, A> {
    pub(super) fn merge_mixed_granularities(
        &mut self,
        source: BitmapEntry,
        destination: BitmapEntry,
    ) -> Result<(), WriteError<S::Error>> {
        let capacity = self.image.header().capacity();
        let granularity = source.granularity.bytes().bytes();
        let source_bits = source.granularity.bit_count(capacity);
        let length = self.image.store.length().map_err(WriteError::StoreLength)?;
        let cluster = self.geometry.cluster;
        let bits_per_page = cluster * 8;

        // Emit whole dirty runs, including those that cross byte or page
        // boundaries. mark_bitmap expands them to the destination granularity.
        let mut run = None;
        let mut visit =
            |image: &mut Self, bit: u64, dirty: bool| -> Result<(), WriteError<S::Error>> {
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
                    image.mark_bitmap(destination, range)?;
                }
                Ok(())
            };

        for index in 0..source_bits.div_ceil(bits_per_page) {
            let first = index * bits_per_page;
            let end = (first + bits_per_page).min(source_bits);
            let slot = source.table.offset().bytes() + index * 8;
            let word = read_word(&mut self.image.store, slot)?;
            let page = BitmapPage::decode(word, FileOffset::from_bytes(slot), cluster, length)?;
            match page {
                BitmapPage::Zeroes => visit(self, first, false)?,
                BitmapPage::Ones => visit(self, first, true)?,
                BitmapPage::Data(data) => {
                    let page_bytes = (end - first).div_ceil(8);
                    let mut buffer = [0; 256];
                    for offset in (0..page_bytes).step_by(buffer.len()) {
                        let count = (page_bytes - offset).min(buffer.len() as u64) as usize;
                        let bytes = &mut buffer[..count];
                        read_at(&mut self.image.store, data.bytes() + offset, bytes)?;
                        for (index, &byte) in bytes.iter().enumerate() {
                            let at = first + (offset + index as u64) * 8;
                            match byte {
                                0 => visit(self, at, false)?,
                                u8::MAX => visit(self, at, true)?,
                                _ => {
                                    for bit in at..(at + 8).min(end) {
                                        visit(self, bit, byte & (1 << (bit - at)) != 0)?;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        visit(self, source_bits, false)
    }
}
