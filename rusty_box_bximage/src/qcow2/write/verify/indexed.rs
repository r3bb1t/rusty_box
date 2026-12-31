use std::io;
use std::path::Path;
use std::vec::Vec;

use super::{
    ActiveReference, BitmapDirectory, Claim, ClaimIndex, ClusterClaims, FileOffset, FileSpan,
    Header, Owner, ReferenceCount, Root, SnapshotIndex, WINDOW_CLUSTERS, WriteError, WriteGeometry,
    verification_length,
};
use crate::storage::{FileLength, FileStore, ReadStore, WriteStore};

const MEMORY_CLUSTERS: u64 = 32_768;
const RECORD_BYTES: usize = 16;
const PAGE_BYTES: usize = 4096;
const PAGE_CLUSTERS: u64 = (PAGE_BYTES / RECORD_BYTES) as u64;
const CACHE_PAGES: usize = 8;

type VerifyError = WriteError<io::Error>;

impl WriteGeometry {
    pub(in crate::qcow2::write) fn verify_hosted<S: ReadStore<Error = io::Error>>(
        self,
        store: &mut S,
        header: Header,
        snapshots: FileSpan,
        image_directory: &Path,
    ) -> Result<(), VerifyError> {
        match self.verify_indexed(store, header, snapshots, image_directory) {
            Err(
                WriteError::WorkspaceCreate(_)
                | WriteError::WorkspaceResize(_)
                | WriteError::WorkspaceRead { .. }
                | WriteError::WorkspaceWrite { .. },
            ) => self.verify(store, header, snapshots),
            result => result,
        }
    }

    // Traverse the image's metadata once. Keep the index in memory for small
    // stores and spill to an anonymous, paged file for large ones.
    fn verify_indexed<S: ReadStore<Error = io::Error>>(
        self,
        store: &mut S,
        header: Header,
        snapshots: FileSpan,
        image_directory: &Path,
    ) -> Result<(), VerifyError> {
        let length = verification_length(store)?;
        let clusters = length.bytes().div_ceil(self.cluster);
        if clusters <= WINDOW_CLUSTERS as u64 {
            return self.verify(store, header, snapshots);
        }
        let bitmaps = BitmapDirectory::load(store, header, length)?;
        let mut index = Index::new(clusters, image_directory)?;
        self.scan_claims(
            store,
            header,
            snapshots,
            bitmaps,
            length,
            &mut index,
            &mut |_, reference| reference.verify(),
        )?;
        self.compare_refcounts(store, &mut index, &mut |_, reference| reference.verify())
    }
}

enum IndexStorage {
    Memory(Vec<ClusterClaims>),
    Paged(PagedIndex),
}

struct Index {
    clusters: u64,
    storage: IndexStorage,
}

impl Index {
    fn new(clusters: u64, image_directory: &Path) -> Result<Self, VerifyError> {
        let storage = if clusters <= MEMORY_CLUSTERS {
            IndexStorage::Memory(vec![ClusterClaims::EMPTY; clusters as usize])
        } else {
            IndexStorage::Paged(PagedIndex::new(clusters, image_directory)?)
        };
        Ok(Self { clusters, storage })
    }
}

impl ClaimIndex<io::Error> for Index {
    fn range(&self) -> core::ops::Range<u64> {
        0..self.clusters
    }

    fn record(
        &mut self,
        cluster: u64,
        offset: FileOffset,
        claim: Claim,
    ) -> Result<(), VerifyError> {
        match &mut self.storage {
            IndexStorage::Memory(entries) => entries[cluster as usize].record(offset, claim),
            IndexStorage::Paged(index) => {
                let (page, start) = index.page_containing(cluster)?;
                let record = &mut page.data[start..start + RECORD_BYTES];
                let mut claims = decode(record).map_err(|source| WriteError::WorkspaceRead {
                    offset: page.offset,
                    source,
                })?;
                claims.record(offset, claim)?;
                encode(claims, record);
                page.dirty = true;
                Ok(())
            }
        }
    }

    fn claims(&mut self, cluster: u64) -> Result<ClusterClaims, VerifyError> {
        match &mut self.storage {
            IndexStorage::Memory(entries) => Ok(entries[cluster as usize]),
            IndexStorage::Paged(index) => {
                let (page, start) = index.page_containing(cluster)?;
                decode(&page.data[start..start + RECORD_BYTES]).map_err(|source| {
                    WriteError::WorkspaceRead {
                        offset: page.offset,
                        source,
                    }
                })
            }
        }
    }
}

struct PagedIndex {
    file: FileStore,
    pages: Vec<Page>,
}

struct Page {
    offset: FileOffset,
    data: [u8; PAGE_BYTES],
    dirty: bool,
}

impl PagedIndex {
    fn new(clusters: u64, image_directory: &Path) -> Result<Self, VerifyError> {
        let file = tempfile::tempfile()
            .or_else(|_| tempfile::tempfile_in(image_directory))
            .map_err(WriteError::WorkspaceCreate)?;
        let mut file = FileStore::new(file);
        let bytes = clusters.div_ceil(PAGE_CLUSTERS) * PAGE_BYTES as u64;
        file.resize(FileLength::from_bytes(bytes))
            .map_err(WriteError::WorkspaceResize)?;
        // An impossible page offset marks a cache entry that has never been loaded.
        let pages = (0..CACHE_PAGES)
            .map(|_| Page {
                offset: FileOffset::from_bytes(u64::MAX),
                data: [0; PAGE_BYTES],
                dirty: false,
            })
            .collect();
        Ok(Self { file, pages })
    }

    fn page_containing(&mut self, cluster: u64) -> Result<(&mut Page, usize), VerifyError> {
        let number = cluster / PAGE_CLUSTERS;
        let offset = FileOffset::from_bytes(number * PAGE_BYTES as u64);
        let page = &mut self.pages[(number % CACHE_PAGES as u64) as usize];
        if page.offset != offset {
            if page.dirty {
                self.file
                    .write_all_at(page.offset, &page.data)
                    .map_err(|source| WriteError::WorkspaceWrite {
                        offset: page.offset,
                        source,
                    })?;
                page.dirty = false;
            }
            self.file
                .read_exact_at(offset, &mut page.data)
                .map_err(|source| WriteError::WorkspaceRead { offset, source })?;
            page.offset = offset;
        }
        let start = (cluster % PAGE_CLUSTERS) as usize * RECORD_BYTES;
        Ok((page, start))
    }
}

fn encode(claims: ClusterClaims, bytes: &mut [u8]) {
    bytes[..8].copy_from_slice(&claims.count.0.to_le_bytes());
    bytes[12] = match claims.last_root {
        None => 0,
        Some(Root::Active) => 1,
        Some(Root::Snapshot(index)) => {
            bytes[8..12].copy_from_slice(&index.0.to_le_bytes());
            2
        }
    };
    bytes[13] = match claims.owner {
        Owner::Unclaimed => 0,
        Owner::ExclusiveMetadata => 1,
        Owner::L2 => 2,
        Owner::Data => 3,
        Owner::Compressed => 4,
    };
    bytes[14] = match claims.active {
        ActiveReference::None => 0,
        ActiveReference::Copied => 1,
        ActiveReference::Shared => 2,
    };
}

fn decode(bytes: &[u8]) -> io::Result<ClusterClaims> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let count = u64::from_le_bytes(bytes[..8].try_into().expect("fixed record field"));
    let last_root = match bytes[12] {
        0 => None,
        1 => Some(Root::Active),
        2 => {
            let index = u32::from_le_bytes(bytes[8..12].try_into().expect("fixed record field"));
            Some(Root::Snapshot(SnapshotIndex(index)))
        }
        _ => return Err(invalid()),
    };
    let owner = match bytes[13] {
        0 => Owner::Unclaimed,
        1 => Owner::ExclusiveMetadata,
        2 => Owner::L2,
        3 => Owner::Data,
        4 => Owner::Compressed,
        _ => return Err(invalid()),
    };
    let active = match bytes[14] {
        0 => ActiveReference::None,
        1 => ActiveReference::Copied,
        2 => ActiveReference::Shared,
        _ => return Err(invalid()),
    };
    Ok(ClusterClaims {
        count: ReferenceCount(count),
        owner,
        active,
        last_root,
    })
}
