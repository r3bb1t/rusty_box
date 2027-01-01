use super::super::WritableAuxiliary;
use super::{
    BitmapDirectory, BitmapEntry, BitmapExtensionUpdate, BitmapPage, CompressionDecoder, FileSpan,
    Header, WritableImage, WriteError, dirty_page, read_at, read_word, write_at, zero_at,
};
use crate::disk::{ByteCount, GuestCapacity};
use crate::storage::{FileLength, FileOffset, WriteStore};

impl<S: WriteStore, C: CompressionDecoder, A: WritableAuxiliary<S::Error>> WritableImage<S, C, A> {
    /// Rebuild the bitmap tables for the new capacity before clearing IN_USE.
    pub(in crate::qcow2::write) fn resize_bitmaps(
        &mut self,
        previous_header: Header,
        capacity: GuestCapacity,
    ) -> Result<(), WriteError<S::Error>> {
        if previous_header.bitmap_directory().is_none() {
            return Ok(());
        }
        let length = self.image.store.length().map_err(WriteError::StoreLength)?;
        let Some(previous) = BitmapDirectory::load(&mut self.image.store, previous_header, length)?
        else {
            return Ok(());
        };
        let surviving = previous_header.capacity().min(capacity);
        let bits_per_page = self.geometry.cluster * 8;
        let directory = self.claim_extent(previous.span.length())?;
        self.copy_store(
            previous.span.offset().bytes(),
            directory.bytes(),
            previous.span.length().bytes(),
        )?;

        let mut cursor = previous.entries(previous_header);
        while let Some(bitmap) = cursor.next(&mut self.image.store, length)? {
            let retained_bits = bitmap.granularity.bit_count(surviving);
            let table = self.resize_bitmap_table(bitmap, capacity, retained_bits, length)?;
            let at = directory.bytes() + (bitmap.offset.bytes() - previous.span.offset().bytes());
            let entries = (table.length().bytes() / 8) as u32;
            let mut mapping = [0; 12];
            mapping[..8].copy_from_slice(&table.offset().bytes().to_be_bytes());
            mapping[8..].copy_from_slice(&entries.to_be_bytes());
            write_at(&mut self.image.store, at, &mapping)?;
        }

        self.publish_bitmap_directory(
            BitmapExtensionUpdate::Replace(previous.extension),
            previous.count,
            FileSpan::new(directory, previous.span.length()),
        )?;

        // Retained page references now belong to the replacement tables.
        // Release old metadata only once the replacement directory is durable.
        let mut cursor = previous.entries(previous_header);
        while let Some(bitmap) = cursor.next(&mut self.image.store, length)? {
            let kept = bitmap
                .granularity
                .bit_count(surviving)
                .div_ceil(bits_per_page);
            self.retire_bitmap_pages(bitmap.table, kept, length)?;
            self.retire_span(bitmap.table)?;
        }
        self.retire_span(previous.span)
    }

    fn resize_bitmap_table(
        &mut self,
        bitmap: BitmapEntry,
        capacity: GuestCapacity,
        retained_bits: u64,
        length: FileLength,
    ) -> Result<FileSpan, WriteError<S::Error>> {
        let cluster = self.geometry.cluster;
        let bits_per_page = cluster * 8;
        let table_length = bitmap.granularity.table_length(capacity, cluster)?;
        let table = self.claim_extent(table_length)?;
        self.copy_store(
            bitmap.table.offset().bytes(),
            table.bytes(),
            retained_bits.div_ceil(bits_per_page) * 8,
        )?;
        let tail_bits = retained_bits % bits_per_page;
        if tail_bits != 0 {
            let at = table.bytes() + retained_bits / bits_per_page * 8;
            self.clear_bitmap_page_tail(at, tail_bits, length)?;
        }
        Ok(FileSpan::new(table, table_length))
    }

    fn clear_bitmap_page_tail(
        &mut self,
        slot: u64,
        keep: u64,
        previous_length: FileLength,
    ) -> Result<(), WriteError<S::Error>> {
        let cluster = self.geometry.cluster;
        let word = read_word(&mut self.image.store, slot)?;
        let page =
            BitmapPage::decode(word, FileOffset::from_bytes(slot), cluster, previous_length)?;
        match page {
            BitmapPage::Zeroes => Ok(()),
            BitmapPage::Ones => {
                let data = self.claim_extent(ByteCount::from_bytes(cluster))?;
                dirty_page(&mut self.image.store, data, 0, keep)?;
                write_at(&mut self.image.store, slot, &data.bytes().to_be_bytes())
            }
            BitmapPage::Data(at) => {
                let remaining = keep % 8;
                if remaining != 0 {
                    let byte_at = at.bytes() + keep / 8;
                    let mut byte = [0];
                    read_at(&mut self.image.store, byte_at, &mut byte)?;
                    byte[0] &= (1 << remaining) - 1;
                    write_at(&mut self.image.store, byte_at, &byte)?;
                }
                let end = keep.div_ceil(8);
                zero_at(&mut self.image.store, at.bytes() + end, cluster - end)
            }
        }
    }

    pub(super) fn retire_bitmap_pages(
        &mut self,
        table: FileSpan,
        first: u64,
        length: FileLength,
    ) -> Result<(), WriteError<S::Error>> {
        let cluster = self.geometry.cluster;
        for index in first..table.length().bytes() / 8 {
            let at = table.offset().bytes() + index * 8;
            let word = read_word(&mut self.image.store, at)?;
            let page = BitmapPage::decode(word, FileOffset::from_bytes(at), cluster, length)?;
            if let BitmapPage::Data(offset) = page {
                self.geometry.release(&mut self.image.store, offset)?;
            }
        }
        Ok(())
    }
}
