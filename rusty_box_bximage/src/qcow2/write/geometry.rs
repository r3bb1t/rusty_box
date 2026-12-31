use super::super::{DataFile, Encryption, FileSpan, Header, Layout, QcowVersion};
use super::bitmap::BitmapDirectory;
use super::compressed::PayloadClusters;
use super::refcount::RefcountGeometry;
use super::{
    DIRTY, OFFSET_MASK, REFCOUNT_OFFSET_MASK, ReferenceCount, WritableProfileFault, WriteError,
    WriteMappingFault, read_word, write_at, zero_at,
};
use crate::disk::GuestCapacity;
use crate::storage::{FileLength, FileOffset, ReadStore, WriteStore};

#[derive(Clone, Copy)]
pub(super) enum DirtyBit {
    Unavailable,
    Available { incompatible: u64 },
}

#[derive(Clone, Copy)]
pub(super) enum MutationStatus {
    Ready,
    Active,
}

#[derive(Clone, Copy)]
pub(super) enum WriteLayout {
    Standard,
    Extended,
}

impl WriteLayout {
    pub(super) const fn entry_bytes(self) -> u64 {
        match self {
            Self::Standard => 8,
            Self::Extended => 16,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct WriteGeometry {
    pub(super) data_file: DataFile,
    pub(super) external_length: Option<FileLength>,
    pub(super) guest_capacity: GuestCapacity,
    pub(super) dirty_bit: DirtyBit,
    pub(super) layout: WriteLayout,
    pub(super) cluster: u64,
    pub(super) l1: u64,
    pub(super) refs: u64,
    pub(super) ref_entries: u64,
    pub(super) ref_geometry: RefcountGeometry,
}

impl WriteGeometry {
    pub(super) fn inspect<S: WriteStore>(
        store: &mut S,
        header: Header,
        snapshots: FileSpan,
        external_length: Option<FileLength>,
        verify: impl FnOnce(Self, &mut S, Header, FileSpan) -> Result<(), WriteError<S::Error>>,
    ) -> Result<Self, WriteError<S::Error>> {
        let features = header.features();
        let incompatible = features.incompatible();
        if incompatible.dirty() {
            return Err(WritableProfileFault::NeedsRepair.into());
        }
        if incompatible.corrupt() {
            return Err(WritableProfileFault::MarkedCorrupt.into());
        }
        let mut geometry = Self::from_header(header)?;
        geometry.external_length = external_length;
        verify(geometry, store, header, snapshots)?;
        let length = store.length().map_err(WriteError::StoreLength)?;
        if let Some(directory) = BitmapDirectory::load(store, header, length)? {
            let mut cursor = directory.entries(header);
            while let Some(entry) = cursor.next(store, length)? {
                entry.ensure_consistent()?;
            }
        }
        let autoclear = features.autoclear().bits();
        let known_autoclear = if geometry.data_file == DataFile::Raw {
            3
        } else {
            1
        };
        if autoclear & !known_autoclear != 0 {
            // Known autoclear features requiring more capabilities were rejected
            // above. Clear the remaining unknown bits as part of opening.
            write_at(store, 88, &(autoclear & known_autoclear).to_be_bytes())?;
            store.flush().map_err(WriteError::StoreFlush)?;
        }
        Ok(geometry)
    }

    pub(super) fn from_header<E>(header: Header) -> Result<Self, WriteError<E>> {
        let features = header.features();
        let incompatible = features.incompatible();
        if header.encryption() != Encryption::Unencrypted {
            return Err(WritableProfileFault::Encrypted.into());
        }
        let dirty_bit = match header.version() {
            QcowVersion::V2 => DirtyBit::Unavailable,
            QcowVersion::V3 => DirtyBit::Available {
                incompatible: incompatible.bits(),
            },
        };
        let layout = match header.layout() {
            Layout::Standard(_) => WriteLayout::Standard,
            Layout::Extended(_) => WriteLayout::Extended,
        };
        let cluster = header.layout().cluster_size().bytes();
        let refs = header.refcount_table();
        Ok(Self {
            data_file: header.data_file(),
            external_length: None,
            guest_capacity: header.capacity(),
            dirty_bit,
            layout,
            cluster,
            l1: header.active_l1().offset().bytes(),
            refs: refs.offset().bytes(),
            ref_entries: refs.span().length().bytes() / 8,
            ref_geometry: RefcountGeometry::new(cluster, header.refcount_width()),
        })
    }

    pub(super) fn embedded_payload<E>(
        self,
        word: u64,
        entry: FileOffset,
    ) -> Result<PayloadClusters, WriteError<E>> {
        if self.data_file == DataFile::Embedded {
            Ok(PayloadClusters::decode(word, entry, self.cluster)?)
        } else {
            Ok(PayloadClusters::Absent)
        }
    }

    pub(super) fn set_dirty<S: WriteStore>(
        self,
        store: &mut S,
        value: MutationStatus,
    ) -> Result<(), WriteError<S::Error>> {
        if let DirtyBit::Available { incompatible } = self.dirty_bit {
            let flags = match value {
                MutationStatus::Active => incompatible | DIRTY,
                MutationStatus::Ready => incompatible,
            };
            write_at(store, 72, &flags.to_be_bytes())?;
            store.flush().map_err(WriteError::StoreFlush)?;
        }
        Ok(())
    }

    pub(super) fn ref_slot(self, cluster: u64) -> RefcountSlot {
        let index = cluster / self.ref_geometry.entries();
        RefcountSlot {
            entry_at: self.refs + index * 8,
            index: cluster % self.ref_geometry.entries(),
        }
    }

    pub(super) fn find_ref_block<S: ReadStore>(
        self,
        store: &mut S,
        slot: RefcountSlot,
    ) -> Result<Option<FileOffset>, WriteError<S::Error>> {
        if slot.entry_at >= self.refs + self.ref_entries * 8 {
            return Ok(None);
        }
        let block = read_word(store, slot.entry_at)?;
        if block == 0 {
            return Ok(None);
        }
        if block & !REFCOUNT_OFFSET_MASK != 0 || block % self.cluster != 0 {
            return Err(WriteMappingFault::RefcountBlock {
                entry: FileOffset::from_bytes(slot.entry_at),
            }
            .into());
        }
        Ok(Some(FileOffset::from_bytes(block)))
    }

    pub(super) fn claim<S: WriteStore>(
        self,
        store: &mut S,
    ) -> Result<FileOffset, WriteError<S::Error>> {
        let length = store.length().map_err(WriteError::StoreLength)?;
        let mut cluster = length.bytes().div_ceil(self.cluster);
        let mut slot = self.ref_slot(cluster);
        let mut block = self.find_ref_block(store, slot)?;
        if block.is_none() && slot.index + 1 == self.ref_geometry.entries() {
            // Leave this last cluster unreferenced. A new block and payload
            // fit together in the next range.
            cluster += 1;
            slot = self.ref_slot(cluster);
            block = self.find_ref_block(store, slot)?;
        }
        let data_cluster = match block {
            Some(_) => cluster,
            None => cluster + 1,
        };
        let end = (data_cluster + 1)
            .checked_mul(self.cluster)
            .ok_or(WriteMappingFault::StoreTooLarge { length })?;
        let offset = FileOffset::from_bytes(end - self.cluster);
        if end - 1 > OFFSET_MASK | 511 {
            return Err(WriteMappingFault::StoreTooLarge { length }.into());
        }
        self.require_ref_slot(slot, offset)?;

        let new_length = FileLength::from_bytes(end);
        store
            .resize(new_length)
            .map_err(|source| WriteError::StoreResize {
                length: new_length,
                source,
            })?;
        let block = match block {
            Some(block) => block,
            None => {
                let block = FileOffset::from_bytes(cluster * self.cluster);
                zero_at(store, block.bytes(), self.cluster)?;
                self.ref_geometry.set(store, block, slot.index, 1)?;
                store.flush().map_err(WriteError::StoreFlush)?;
                write_at(store, slot.entry_at, &block.bytes().to_be_bytes())?;
                block
            }
        };
        self.ref_geometry
            .set(store, block, self.ref_slot(data_cluster).index, 1)?;
        Ok(offset)
    }

    fn require_ref_slot<E>(
        self,
        slot: RefcountSlot,
        offset: FileOffset,
    ) -> Result<(), WriteError<E>> {
        if slot.entry_at >= self.refs + self.ref_entries * 8 {
            return Err(WriteMappingFault::RefcountTableFull { offset }.into());
        }
        Ok(())
    }

    pub(super) fn read_refcount<S: ReadStore>(
        self,
        store: &mut S,
        host: FileOffset,
    ) -> Result<ReferenceCount, WriteError<S::Error>> {
        let slot = self.ref_slot(host.bytes() / self.cluster);
        let count = match self.find_ref_block(store, slot)? {
            Some(block) => self.ref_geometry.get(store, block, slot.index)?,
            None => 0,
        };
        Ok(ReferenceCount(count))
    }

    pub(super) fn release<S: WriteStore>(
        self,
        store: &mut S,
        host: FileOffset,
    ) -> Result<ReferenceCount, WriteError<S::Error>> {
        let actual = self.read_refcount(store, host)?;
        let remaining = actual
            .0
            .checked_sub(1)
            .ok_or(WriteMappingFault::RefcountMismatch {
                offset: host,
                expected: ReferenceCount(1),
                actual,
            })?;
        let remaining = ReferenceCount(remaining);
        self.set_existing_refcount(store, host, remaining)?;
        Ok(remaining)
    }

    pub(super) fn set_existing_refcount<S: WriteStore>(
        self,
        store: &mut S,
        host: FileOffset,
        value: ReferenceCount,
    ) -> Result<(), WriteError<S::Error>> {
        let slot = self.ref_slot(host.bytes() / self.cluster);
        let block =
            self.find_ref_block(store, slot)?
                .ok_or(WriteMappingFault::RefcountMismatch {
                    offset: host,
                    expected: ReferenceCount(1),
                    actual: ReferenceCount(0),
                })?;
        self.ref_geometry.set(store, block, slot.index, value.0)
    }
}

#[derive(Clone, Copy)]
pub(super) struct RefcountSlot {
    pub(super) entry_at: u64,
    pub(super) index: u64,
}
