mod merge;
mod resize;

use core::convert::Infallible;

use super::super::header::ExtensionCursor;
use super::super::{CompressionDecoder, ExtensionKind, FileSpan, Header, QcowVersion};
use super::{OFFSET_MASK, WritableImage, WriteError, read_at, read_word, write_at, zero_at};
use crate::disk::{ByteCount, GuestCapacity, GuestOffset, GuestRange};
use crate::storage::{FileLength, FileOffset, ReadStore, WriteStore};

const IN_USE: u32 = 1;
const AUTO: u32 = 2;
const BITMAPS_CONSISTENT: u64 = 1;
const MAX_BITMAPS: u32 = 65_535;
const MAX_PHYSICAL_SIZE: u64 = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitmapName<'a>(&'a [u8]);

impl<'a> BitmapName<'a> {
    pub fn new(name: &'a [u8]) -> Result<Self, BitmapFault> {
        if name.is_empty() || name.len() > 1023 || name.contains(&0) {
            return Err(BitmapFault::InvalidName {
                length: ByteCount::of(name),
            });
        }
        Ok(Self(name))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitmapGranularity(u8);

impl BitmapGranularity {
    pub fn from_bits(bits: u8) -> Result<Self, BitmapFault> {
        if (9..=31).contains(&bits) {
            Ok(Self(bits))
        } else {
            Err(BitmapFault::Granularity {
                bits: EncodedGranularity(bits),
            })
        }
    }

    pub const fn bytes(self) -> ByteCount {
        ByteCount::from_bytes(1 << self.0)
    }

    fn bit_count(self, capacity: GuestCapacity) -> u64 {
        capacity.bytes().div_ceil(self.bytes().bytes())
    }

    fn table_length(self, capacity: GuestCapacity, cluster: u64) -> Result<ByteCount, BitmapFault> {
        let bitmap_bytes = self.bit_count(capacity).div_ceil(8);
        if bitmap_bytes == 0 {
            return Err(BitmapFault::EmptyDisk);
        }
        if bitmap_bytes > MAX_PHYSICAL_SIZE {
            return Err(BitmapFault::BitmapSize {
                required: ByteCount::from_bytes(bitmap_bytes),
            });
        }
        Ok(ByteCount::from_bytes(bitmap_bytes.div_ceil(cluster) * 8))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodedGranularity(u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitmapTracking {
    Enabled,
    Disabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitmapBit {
    Clean,
    Dirty,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BitmapFault {
    #[error("bitmap name must be 1–1023 non-NUL bytes")]
    InvalidName { length: ByteCount },
    #[error("invalid bitmap granularity {bits:?}")]
    Granularity { bits: EncodedGranularity },
    #[error("bitmap operations require QCOW2 v3")]
    Version2,
    #[error("a bitmap already has that name")]
    DuplicateName,
    #[error("no room for an additional bitmap directory entry")]
    DirectoryFull,
    #[error("the header does not have room for a bitmap extension")]
    HeaderFull,
    #[error("bitmap data needs {required:?}")]
    BitmapSize { required: ByteCount },
    #[error("a disk with persistent bitmaps must have nonzero capacity")]
    EmptyDisk,
    #[error("bitmap directory is not marked consistent")]
    DirectoryInconsistent,
    #[error("bitmap directory payload is invalid at {offset:?}")]
    Directory { offset: FileOffset },
    #[error("bitmap directory entry is invalid at {offset:?}")]
    Entry { offset: FileOffset },
    #[error("bitmap table entry is invalid at {offset:?}")]
    TableEntry { offset: FileOffset },
    #[error("bitmap at {offset:?} was left in use by an interrupted writer")]
    InUse { offset: FileOffset },
    #[error("bitmap name is not present")]
    NotFound,
    #[error("bitmap name identifies more than one entry")]
    Ambiguous,
    #[error(
        "cannot merge bitmaps from images with capacities {source_capacity:?} and {destination_capacity:?}"
    )]
    CapacityMismatch {
        source_capacity: GuestCapacity,
        destination_capacity: GuestCapacity,
    },
}

#[derive(Clone, Copy)]
pub(super) struct BitmapDirectory {
    pub(super) span: FileSpan,
    count: u32,
    extension: FileOffset,
}

impl BitmapDirectory {
    pub(super) fn load<S: ReadStore>(
        store: &mut S,
        header: Header,
        length: FileLength,
    ) -> Result<Option<Self>, WriteError<S::Error>> {
        let Some(span) = header.bitmap_directory() else {
            return Ok(None);
        };
        if !header.features().autoclear().bitmaps_consistent() {
            return Err(BitmapFault::DirectoryInconsistent.into());
        }

        let mut extensions = ExtensionCursor::new(header.extension_area());
        while let Some(extension) = extensions
            .next::<S, Infallible>(store, length)
            .map_err(WriteError::ImageRead)?
        {
            if extension.kind() != ExtensionKind::Bitmaps {
                continue;
            }
            let at = extension.payload().offset();
            let prefix = read_word(store, at.bytes())?;
            let count = (prefix >> 32) as u32;
            if count == 0 || count > MAX_BITMAPS || prefix as u32 != 0 || !span.fits(length) {
                return Err(BitmapFault::Directory { offset: at }.into());
            }
            return Ok(Some(Self {
                span,
                count,
                extension: at,
            }));
        }
        Err(BitmapFault::Directory {
            offset: span.offset(),
        }
        .into())
    }

    pub(super) fn entries(self, header: Header) -> BitmapCursor {
        BitmapCursor {
            header,
            next: self.span.offset().bytes(),
            end: self.span.offset().bytes() + self.span.length().bytes(),
            remaining: self.count,
        }
    }

    pub(super) fn find<S: ReadStore>(
        self,
        store: &mut S,
        header: Header,
        length: FileLength,
        name: BitmapName<'_>,
    ) -> Result<BitmapEntry, WriteError<S::Error>> {
        let mut cursor = self.entries(header);
        let mut found = None;
        while let Some(entry) = cursor.next(store, length)? {
            if entry.name.length() != ByteCount::of(name.0) {
                continue;
            }
            let mut equal = true;
            let mut buffer = [0; 128];
            let mut at = entry.name.offset().bytes();
            for chunk in name.0.chunks(buffer.len()) {
                let piece = &mut buffer[..chunk.len()];
                read_at(store, at, piece)?;
                if piece != chunk {
                    equal = false;
                    break;
                }
                at += chunk.len() as u64;
            }
            if equal && found.replace(entry).is_some() {
                return Err(BitmapFault::Ambiguous.into());
            }
        }
        found.ok_or_else(|| BitmapFault::NotFound.into())
    }
}

pub(super) struct BitmapCursor {
    header: Header,
    next: u64,
    end: u64,
    remaining: u32,
}

impl BitmapCursor {
    pub(super) fn next<S: ReadStore>(
        &mut self,
        store: &mut S,
        length: FileLength,
    ) -> Result<Option<BitmapEntry>, WriteError<S::Error>> {
        if self.remaining == 0 {
            if self.next != self.end {
                return Err(BitmapFault::Directory {
                    offset: FileOffset::from_bytes(self.next),
                }
                .into());
            }
            return Ok(None);
        }
        let offset = FileOffset::from_bytes(self.next);
        let invalid = BitmapFault::Entry { offset };
        let mut data = [0; 24];
        if self.end - self.next < data.len() as u64 {
            return Err(invalid.into());
        }
        read_at(store, self.next, &mut data)?;
        let table_at = super::super::wire::be_u64(&data, 0);
        let entries = u64::from(super::super::wire::be_u32(&data, 8));
        let flags = super::super::wire::be_u32(&data, 12);
        let granularity = BitmapGranularity::from_bits(data[17])?;
        let name_size = u64::from(super::super::wire::be_u16(&data, 18));
        let extra_size = super::super::wire::be_u32(&data, 20);
        let cluster = self.header.layout().cluster_size().bytes();
        let data_bytes = entries * cluster;
        let table = FileSpan::new(
            FileOffset::from_bytes(table_at),
            ByteCount::from_bytes(entries * 8),
        );
        let minimum = granularity.bit_count(self.header.capacity()).div_ceil(8);
        let entry_length = (24 + name_size).next_multiple_of(8);

        if data[16] != 1
            || extra_size != 0
            || flags & !(AUTO | IN_USE) != 0
            || name_size == 0
            || name_size > 1023
            || entries == 0
            || table_at == 0
            || table_at % cluster != 0
            || !table.fits(length)
            || data_bytes > MAX_PHYSICAL_SIZE
            || (flags & IN_USE == 0 && data_bytes < minimum)
            || entry_length > self.end - self.next
        {
            return Err(invalid.into());
        }

        let name = FileSpan::new(
            FileOffset::from_bytes(self.next + 24),
            ByteCount::from_bytes(name_size),
        );
        self.next += entry_length;
        self.remaining -= 1;
        Ok(Some(BitmapEntry {
            offset,
            table,
            granularity,
            flags,
            name,
        }))
    }
}

#[derive(Clone, Copy)]
pub(super) struct BitmapEntry {
    offset: FileOffset,
    pub(super) table: FileSpan,
    granularity: BitmapGranularity,
    flags: u32,
    name: FileSpan,
}

impl BitmapEntry {
    fn flags_at(self) -> u64 {
        self.offset.bytes() + 12
    }

    pub(super) fn ensure_consistent(self) -> Result<(), BitmapFault> {
        if self.flags & IN_USE != 0 {
            return Err(BitmapFault::InUse {
                offset: self.offset,
            });
        }
        Ok(())
    }

    const fn tracking(self) -> BitmapTracking {
        if self.flags & AUTO != 0 {
            BitmapTracking::Enabled
        } else {
            BitmapTracking::Disabled
        }
    }

    fn set_flags<S: WriteStore>(
        self,
        store: &mut S,
        flags: u32,
    ) -> Result<(), WriteError<S::Error>> {
        write_at(store, self.flags_at(), &flags.to_be_bytes())
    }
}

#[derive(Clone, Copy)]
pub(super) enum BitmapPage {
    Zeroes,
    Ones,
    Data(FileOffset),
}

impl BitmapPage {
    pub(super) fn decode(
        word: u64,
        entry: FileOffset,
        cluster: u64,
        length: FileLength,
    ) -> Result<Self, BitmapFault> {
        match word {
            0 => Ok(Self::Zeroes),
            1 => Ok(Self::Ones),
            offset
                if offset & !OFFSET_MASK == 0
                    && offset % cluster == 0
                    && offset + cluster <= length.bytes() =>
            {
                Ok(Self::Data(FileOffset::from_bytes(offset)))
            }
            _ => Err(BitmapFault::TableEntry { offset: entry }),
        }
    }
}

/// Read the persisted dirty bit covering the given guest byte.
pub fn bitmap_bit<S: ReadStore>(
    store: &mut S,
    name: BitmapName<'_>,
    offset: GuestOffset,
) -> Result<BitmapBit, WriteError<S::Error>> {
    let header = Header::read(store).map_err(WriteError::ImageRead)?;
    GuestRange::checked(offset, ByteCount::from_bytes(1), header.capacity())?;
    let length = store.length().map_err(WriteError::StoreLength)?;
    let bitmap = find_bitmap(store, header, length, name)?;
    let index = offset.bytes() / bitmap.granularity.bytes().bytes();
    let cluster = header.layout().cluster_size().bytes();
    let entry = bitmap.table.offset().bytes() + (index / 8 / cluster) * 8;
    let word = read_word(store, entry)?;
    match BitmapPage::decode(word, FileOffset::from_bytes(entry), cluster, length)? {
        BitmapPage::Zeroes => Ok(BitmapBit::Clean),
        BitmapPage::Ones => Ok(BitmapBit::Dirty),
        BitmapPage::Data(at) => {
            let mut byte = [0];
            read_at(store, at.bytes() + index / 8 % cluster, &mut byte)?;
            if byte[0] & (1 << (index % 8)) == 0 {
                Ok(BitmapBit::Clean)
            } else {
                Ok(BitmapBit::Dirty)
            }
        }
    }
}

impl<S: WriteStore, C: CompressionDecoder, A: super::WritableAuxiliary<S::Error>>
    WritableImage<S, C, A>
{
    /// Enable or disable tracking without altering existing dirty bits.
    pub fn set_bitmap_tracking(
        &mut self,
        name: BitmapName<'_>,
        tracking: BitmapTracking,
    ) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let bitmap = self.find_bitmap(name)?;
        if bitmap.tracking() == tracking {
            return Ok(());
        }
        let flags = match tracking {
            BitmapTracking::Enabled => bitmap.flags | AUTO | IN_USE,
            BitmapTracking::Disabled => (bitmap.flags & !AUTO) | IN_USE,
        };
        self.begin_mutation()?;
        bitmap.set_flags(&mut self.image.store, flags)?;
        self.finish_mutation()
    }

    /// Clear a persistent bitmap while retaining its configured tracking state.
    pub fn clear_bitmap(&mut self, name: BitmapName<'_>) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let bitmap = self.find_bitmap(name)?;
        self.begin_mutation()?;
        bitmap.set_flags(&mut self.image.store, bitmap.flags | IN_USE)?;
        self.image.store.flush().map_err(WriteError::StoreFlush)?;
        let length = self.image.store.length().map_err(WriteError::StoreLength)?;
        let cluster = self.geometry.cluster;
        let table = bitmap.table.offset().bytes();
        for index in 0..bitmap.table.length().bytes() / 8 {
            let at = table + index * 8;
            let word = read_word(&mut self.image.store, at)?;
            let page = BitmapPage::decode(word, FileOffset::from_bytes(at), cluster, length)?;
            match page {
                BitmapPage::Zeroes => {}
                BitmapPage::Ones => write_at(&mut self.image.store, at, &0u64.to_be_bytes())?,
                BitmapPage::Data(offset) => {
                    write_at(&mut self.image.store, at, &0u64.to_be_bytes())?;
                    self.image.store.flush().map_err(WriteError::StoreFlush)?;
                    self.geometry.release(&mut self.image.store, offset)?;
                }
            }
        }
        self.finish_mutation()
    }

    fn find_bitmap(&mut self, name: BitmapName<'_>) -> Result<BitmapEntry, WriteError<S::Error>> {
        let header = self.image.header();
        let length = self.image.store.length().map_err(WriteError::StoreLength)?;
        find_bitmap(&mut self.image.store, header, length, name)
    }

    pub(super) fn check_bitmap_resize(
        &mut self,
        requested: GuestCapacity,
    ) -> Result<(), WriteError<S::Error>> {
        let header = self.image.header();
        if header.bitmap_directory().is_none() {
            return Ok(());
        }
        let store = &mut self.image.store;
        let length = store.length().map_err(WriteError::StoreLength)?;
        if let Some(directory) = BitmapDirectory::load(store, header, length)? {
            let mut cursor = directory.entries(header);
            while let Some(entry) = cursor.next(store, length)? {
                entry.ensure_consistent()?;
                entry
                    .granularity
                    .table_length(requested, self.geometry.cluster)?;
            }
        }
        Ok(())
    }

    pub(super) fn set_bitmap_update(
        &mut self,
        update: BitmapUpdate,
    ) -> Result<(), WriteError<S::Error>> {
        let header = self.image.header();
        let store = &mut self.image.store;
        let length = store.length().map_err(WriteError::StoreLength)?;
        let Some(directory) = BitmapDirectory::load(store, header, length)? else {
            return Ok(());
        };
        let mut cursor = directory.entries(header);
        while let Some(entry) = cursor.next(store, length)? {
            let flags = match update {
                BitmapUpdate::BeginResize => entry.flags | IN_USE,
                BitmapUpdate::Begin if entry.tracking() == BitmapTracking::Enabled => {
                    entry.flags | IN_USE
                }
                BitmapUpdate::Begin => entry.flags,
                BitmapUpdate::Finish => entry.flags & !IN_USE,
            };
            if flags != entry.flags {
                entry.set_flags(store, flags)?;
            }
        }
        store.flush().map_err(WriteError::StoreFlush)?;
        Ok(())
    }

    pub(super) fn track_guest_range(
        &mut self,
        range: GuestRange,
    ) -> Result<(), WriteError<S::Error>> {
        if range.is_empty() {
            return Ok(());
        }
        let header = self.image.header();
        let length = self.image.store.length().map_err(WriteError::StoreLength)?;
        let Some(directory) = BitmapDirectory::load(&mut self.image.store, header, length)? else {
            return Ok(());
        };
        let mut cursor = directory.entries(header);
        while let Some(bitmap) = cursor.next(&mut self.image.store, length)? {
            if bitmap.tracking() == BitmapTracking::Enabled {
                self.mark_bitmap(bitmap, range)?;
            }
        }
        Ok(())
    }

    fn mark_bitmap(
        &mut self,
        bitmap: BitmapEntry,
        range: GuestRange,
    ) -> Result<(), WriteError<S::Error>> {
        let granularity = bitmap.granularity.bytes().bytes();
        let mut first = range.start().bytes() / granularity;
        let end = range
            .start()
            .checked_add(range.len())?
            .bytes()
            .div_ceil(granularity);
        let cluster = self.geometry.cluster;
        let per_page = cluster * 8;
        if end.div_ceil(per_page) > bitmap.table.length().bytes() / 8 {
            return Err(BitmapFault::Entry {
                offset: bitmap.offset,
            }
            .into());
        }
        while first < end {
            let index = first / per_page;
            let within = first % per_page;
            let limit = end.min((index + 1) * per_page);
            let last = within + limit - first;
            let slot = bitmap.table.offset().bytes() + index * 8;
            let word = read_word(&mut self.image.store, slot)?;
            let length = self.image.store.length().map_err(WriteError::StoreLength)?;
            let page = BitmapPage::decode(word, FileOffset::from_bytes(slot), cluster, length)?;
            match page {
                BitmapPage::Ones => {}
                BitmapPage::Data(at) => dirty_page(&mut self.image.store, at, within, last)?,
                BitmapPage::Zeroes if within == 0 && last == per_page => {
                    write_at(&mut self.image.store, slot, &1u64.to_be_bytes())?;
                }
                BitmapPage::Zeroes => {
                    let allocated = self.claim()?;
                    zero_at(&mut self.image.store, allocated.bytes(), cluster)?;
                    dirty_page(&mut self.image.store, allocated, within, last)?;
                    self.image.store.flush().map_err(WriteError::StoreFlush)?;
                    write_at(
                        &mut self.image.store,
                        slot,
                        &allocated.bytes().to_be_bytes(),
                    )?;
                }
            }
            first = limit;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum BitmapUpdate {
    Begin,
    BeginResize,
    Finish,
}

fn dirty_page<S: WriteStore>(
    store: &mut S,
    offset: FileOffset,
    begin: u64,
    end: u64,
) -> Result<(), WriteError<S::Error>> {
    let mut at = begin / 8;
    let limit = end.div_ceil(8);
    let mut buffer = [0; 128];
    while at < limit {
        let len = (limit - at).min(buffer.len() as u64) as usize;
        let bytes = &mut buffer[..len];
        read_at(store, offset.bytes() + at, bytes)?;
        for (index, byte) in bytes.iter_mut().enumerate() {
            let base = (at + index as u64) * 8;
            let low = begin.saturating_sub(base);
            let high = (end - base).min(8);
            let mask = ((1u16 << high) - 1) & !((1u16 << low) - 1);
            *byte |= mask as u8;
        }
        write_at(store, offset.bytes() + at, bytes)?;
        at += len as u64;
    }
    Ok(())
}

impl<S: WriteStore, C: CompressionDecoder, A: super::WritableAuxiliary<S::Error>>
    WritableImage<S, C, A>
{
    /// Add a zero-filled persistent dirty bitmap.
    pub fn add_bitmap(
        &mut self,
        name: BitmapName<'_>,
        granularity: BitmapGranularity,
        tracking: BitmapTracking,
    ) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let header = self.image.header();
        if header.version() == QcowVersion::V2 {
            return Err(BitmapFault::Version2.into());
        }
        let length = self.image.store.length().map_err(WriteError::StoreLength)?;
        let previous = BitmapDirectory::load(&mut self.image.store, header, length)?;
        let extension = match previous {
            Some(directory) => {
                match directory.find(&mut self.image.store, header, length, name) {
                    Ok(_) | Err(WriteError::Bitmap(BitmapFault::Ambiguous)) => {
                        return Err(BitmapFault::DuplicateName.into());
                    }
                    Err(WriteError::Bitmap(BitmapFault::NotFound)) => {}
                    Err(error) => return Err(error),
                }
                BitmapExtensionUpdate::Replace(directory.extension)
            }
            None => {
                let end = extension_end(&mut self.image.store, header, length)?;
                let area = header.extension_area();
                if end + 40 > area.offset().bytes() + area.length().bytes() {
                    return Err(BitmapFault::HeaderFull.into());
                }
                BitmapExtensionUpdate::Append(FileOffset::from_bytes(end))
            }
        };
        let old_count = previous.map_or(0, |directory| directory.count);
        let old_span = previous.map_or(
            FileSpan::new(FileOffset::ZERO, ByteCount::from_bytes(0)),
            |directory| directory.span,
        );
        let entry_length = (24 + name.0.len() as u64).next_multiple_of(8);
        let new_size = old_span.length().bytes() + entry_length;
        if old_count == MAX_BITMAPS || new_size > u64::from(MAX_BITMAPS) * 1024 {
            return Err(BitmapFault::DirectoryFull.into());
        }

        let table_length = granularity.table_length(header.capacity(), self.geometry.cluster)?;
        let entries = (table_length.bytes() / 8) as u32;

        self.begin_mutation()?;
        let table = self.claim_extent(table_length)?;
        let directory = self.claim_extent(ByteCount::from_bytes(new_size))?;
        self.copy_store(
            old_span.offset().bytes(),
            directory.bytes(),
            old_span.length().bytes(),
        )?;

        let at = directory.bytes() + old_span.length().bytes();
        let mut entry = [0; 24];
        let flags = match tracking {
            BitmapTracking::Enabled => AUTO,
            BitmapTracking::Disabled => 0,
        };
        entry[..8].copy_from_slice(&table.bytes().to_be_bytes());
        entry[8..12].copy_from_slice(&entries.to_be_bytes());
        entry[12..16].copy_from_slice(&flags.to_be_bytes());
        entry[16] = 1;
        entry[17] = granularity.0;
        entry[18..20].copy_from_slice(&(name.0.len() as u16).to_be_bytes());
        write_at(&mut self.image.store, at, &entry)?;
        write_at(&mut self.image.store, at + 24, name.0)?;

        let new_span = FileSpan::new(directory, ByteCount::from_bytes(new_size));
        self.publish_bitmap_directory(extension, old_count + 1, new_span)?;
        self.retire_span(old_span)?;
        self.refresh_header()?;
        self.finish_mutation()
    }

    /// Mark every destination bit that overlaps a dirty region of the source
    /// bitmap. Both bitmaps must belong to the same image.
    pub fn merge_bitmaps(
        &mut self,
        source: BitmapName<'_>,
        destination: BitmapName<'_>,
    ) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let from = self.find_bitmap(source)?;
        let to = self.find_bitmap(destination)?;
        if from.offset == to.offset {
            return Ok(());
        }
        let same_granularity = from.granularity == to.granularity;
        if same_granularity && from.table.length() != to.table.length() {
            return Err(BitmapFault::Entry { offset: to.offset }.into());
        }

        self.begin_bitmap_merge(to)?;
        if !same_granularity {
            self.merge_mixed_granularities(from, to)?;
            return self.finish_mutation();
        }
        let cluster = self.geometry.cluster;
        for index in 0..from.table.length().bytes() / 8 {
            let from_at = from.table.offset().bytes() + index * 8;
            let to_at = to.table.offset().bytes() + index * 8;
            let length = self.image.store.length().map_err(WriteError::StoreLength)?;
            let word = read_word(&mut self.image.store, from_at)?;
            let source =
                BitmapPage::decode(word, FileOffset::from_bytes(from_at), cluster, length)?;
            let word = read_word(&mut self.image.store, to_at)?;
            let destination =
                BitmapPage::decode(word, FileOffset::from_bytes(to_at), cluster, length)?;
            self.merge_page(source, destination, FileOffset::from_bytes(to_at))?;
        }
        self.finish_mutation()
    }

    /// Merge dirty regions from a bitmap in a separate image opened for reading.
    ///
    /// Both images must have the same guest capacity. Dirty regions expand
    /// to the destination bitmap's granularity, and its tracking mode is preserved.
    /// Keep the source independent of the destination and stable for the whole
    /// operation. I/O failure during mutation leaves the destination marked
    /// dirty for recovery, as with other writable image operations.
    pub fn merge_bitmap_from<R: ReadStore<Error = S::Error>>(
        &mut self,
        source_image: &mut R,
        source: BitmapName<'_>,
        destination: BitmapName<'_>,
    ) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let header = Header::read(source_image).map_err(WriteError::ImageRead)?;
        let source_capacity = header.capacity();
        let destination_capacity = self.image.header().capacity();
        if source_capacity != destination_capacity {
            return Err(BitmapFault::CapacityMismatch {
                source_capacity,
                destination_capacity,
            }
            .into());
        }
        let length = source_image.length().map_err(WriteError::StoreLength)?;
        let from = find_bitmap(source_image, header, length, source)?;
        let to = self.find_bitmap(destination)?;

        let cluster = header.layout().cluster_size().bytes();
        for offset in (0..from.table.length().bytes()).step_by(8) {
            let slot = FileOffset::from_bytes(from.table.offset().bytes() + offset);
            let word = read_word(source_image, slot.bytes())?;
            BitmapPage::decode(word, slot, cluster, length)?;
        }

        let mut started = false;
        merge::visit_dirty_ranges(
            from,
            header,
            length,
            &mut (&mut *self, source_image),
            |(_, store), offset, bytes| read_at(*store, offset.bytes(), bytes),
            |(image, _), range| {
                if !started {
                    image.begin_bitmap_merge(to)?;
                    started = true;
                }
                image.mark_bitmap(to, range)
            },
        )?;
        if started {
            self.finish_mutation()?;
        }
        Ok(())
    }

    fn begin_bitmap_merge(&mut self, destination: BitmapEntry) -> Result<(), WriteError<S::Error>> {
        self.begin_mutation()?;
        destination.set_flags(&mut self.image.store, destination.flags | IN_USE)?;
        self.image.store.flush().map_err(WriteError::StoreFlush)
    }

    fn merge_page(
        &mut self,
        source: BitmapPage,
        destination: BitmapPage,
        entry: FileOffset,
    ) -> Result<(), WriteError<S::Error>> {
        let cluster = self.geometry.cluster;
        match (source, destination) {
            (BitmapPage::Zeroes, _) | (_, BitmapPage::Ones) => {}
            (BitmapPage::Ones, other) => {
                write_at(&mut self.image.store, entry.bytes(), &1u64.to_be_bytes())?;
                if let BitmapPage::Data(offset) = other {
                    self.image.store.flush().map_err(WriteError::StoreFlush)?;
                    self.geometry.release(&mut self.image.store, offset)?;
                }
            }
            (BitmapPage::Data(source), BitmapPage::Zeroes) => {
                let destination = self.claim()?;
                self.copy_store(source.bytes(), destination.bytes(), cluster)?;
                self.image.store.flush().map_err(WriteError::StoreFlush)?;
                write_at(
                    &mut self.image.store,
                    entry.bytes(),
                    &destination.bytes().to_be_bytes(),
                )?;
            }
            (BitmapPage::Data(source), BitmapPage::Data(destination)) => {
                let mut from = [0; 256];
                let mut to = [0; 256];
                let mut cursor = 0;
                while cursor < cluster {
                    let count = (cluster - cursor).min(from.len() as u64) as usize;
                    read_at(
                        &mut self.image.store,
                        source.bytes() + cursor,
                        &mut from[..count],
                    )?;
                    read_at(
                        &mut self.image.store,
                        destination.bytes() + cursor,
                        &mut to[..count],
                    )?;
                    for (left, right) in from[..count].iter().zip(&mut to[..count]) {
                        *right |= *left;
                    }
                    write_at(
                        &mut self.image.store,
                        destination.bytes() + cursor,
                        &to[..count],
                    )?;
                    cursor += count as u64;
                }
            }
        }
        Ok(())
    }

    /// Remove one bitmap, releasing its table and data clusters.
    pub fn remove_bitmap(&mut self, name: BitmapName<'_>) -> Result<(), WriteError<S::Error>> {
        self.require_ready()?;
        let header = self.image.header();
        let length = self.image.store.length().map_err(WriteError::StoreLength)?;
        let previous = BitmapDirectory::load(&mut self.image.store, header, length)?
            .ok_or(BitmapFault::NotFound)?;
        let removed = previous.find(&mut self.image.store, header, length, name)?;
        removed.ensure_consistent()?;
        let start = removed.offset.bytes() - previous.span.offset().bytes();
        let removed_bytes = (24 + removed.name.length().bytes()).next_multiple_of(8);
        let after = start + removed_bytes;
        let suffix = previous.span.length().bytes() - after;

        self.begin_mutation()?;
        if previous.count == 1 {
            let removed_at = previous.extension.bytes() - 8;
            let source = removed_at + 32;
            let end = extension_end(&mut self.image.store, header, length)?;
            self.set_bitmap_directory_consistency(DirectoryConsistency::Updating)?;
            self.copy_store(source, removed_at, end - source)?;
            zero_at(&mut self.image.store, end - 32, 32)?;
            self.image.store.flush().map_err(WriteError::StoreFlush)?;
        } else {
            let size = ByteCount::from_bytes(start + suffix);
            let replacement = self.claim_extent(size)?;
            let previous_at = previous.span.offset().bytes();
            self.copy_store(previous_at, replacement.bytes(), start)?;
            self.copy_store(previous_at + after, replacement.bytes() + start, suffix)?;
            self.publish_bitmap_directory(
                BitmapExtensionUpdate::Replace(previous.extension),
                previous.count - 1,
                FileSpan::new(replacement, size),
            )?;
        }

        self.retire_bitmap_pages(removed.table, 0, length)?;
        self.retire_span(removed.table)?;
        self.retire_span(previous.span)?;
        self.refresh_header()?;
        self.finish_mutation()
    }

    fn set_bitmap_directory_consistency(
        &mut self,
        consistency: DirectoryConsistency,
    ) -> Result<(), WriteError<S::Error>> {
        let flags = read_word(&mut self.image.store, 88)?;
        let flags = match consistency {
            DirectoryConsistency::Updating => flags & !BITMAPS_CONSISTENT,
            DirectoryConsistency::Published => flags | BITMAPS_CONSISTENT,
        };
        write_at(&mut self.image.store, 88, &flags.to_be_bytes())?;
        self.image.store.flush().map_err(WriteError::StoreFlush)
    }

    fn publish_bitmap_directory(
        &mut self,
        update: BitmapExtensionUpdate,
        count: u32,
        span: FileSpan,
    ) -> Result<(), WriteError<S::Error>> {
        self.image.store.flush().map_err(WriteError::StoreFlush)?;
        self.set_bitmap_directory_consistency(DirectoryConsistency::Updating)?;
        let mut payload = [0; 24];
        payload[..4].copy_from_slice(&count.to_be_bytes());
        payload[8..16].copy_from_slice(&span.length().bytes().to_be_bytes());
        payload[16..24].copy_from_slice(&span.offset().bytes().to_be_bytes());
        match update {
            BitmapExtensionUpdate::Replace(at) => {
                write_at(&mut self.image.store, at.bytes(), &payload)?;
            }
            BitmapExtensionUpdate::Append(at) => {
                let mut extension_and_end = [0; 40];
                extension_and_end[..4].copy_from_slice(&0x2385_2875u32.to_be_bytes());
                extension_and_end[4..8].copy_from_slice(&24u32.to_be_bytes());
                extension_and_end[8..32].copy_from_slice(&payload);
                write_at(&mut self.image.store, at.bytes(), &extension_and_end)?;
            }
        }
        self.image.store.flush().map_err(WriteError::StoreFlush)?;
        self.set_bitmap_directory_consistency(DirectoryConsistency::Published)
    }
}

enum DirectoryConsistency {
    Updating,
    Published,
}

enum BitmapExtensionUpdate {
    Append(FileOffset),
    Replace(FileOffset),
}

fn extension_end<S: ReadStore>(
    store: &mut S,
    header: Header,
    length: FileLength,
) -> Result<u64, WriteError<S::Error>> {
    let area = header.extension_area();
    let mut end = area.offset().bytes();
    let mut cursor = ExtensionCursor::new(area);
    while let Some(extension) = cursor
        .next::<S, Infallible>(store, length)
        .map_err(WriteError::ImageRead)?
    {
        let payload = extension.payload();
        end = payload.offset().bytes() + payload.length().bytes().next_multiple_of(8);
    }
    Ok(end)
}

fn find_bitmap<S: ReadStore>(
    store: &mut S,
    header: Header,
    length: FileLength,
    name: BitmapName<'_>,
) -> Result<BitmapEntry, WriteError<S::Error>> {
    let directory = BitmapDirectory::load(store, header, length)?.ok_or(BitmapFault::NotFound)?;
    let entry = directory.find(store, header, length, name)?;
    entry.ensure_consistent()?;
    Ok(entry)
}
