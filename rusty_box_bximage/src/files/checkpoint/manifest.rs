use std::io::{self, Read, Write};
use std::vec::Vec;

use super::{CheckpointId, HostedCheckpointError};
use crate::checkpoint::{DiskBinding, DiskGeneration, DiskSlot};
use crate::qcow2::SnapshotId;

const MAGIC: [u8; 8] = *b"RBCKPT\0\0";
const VERSION: u16 = 1;

#[derive(Clone, Copy)]
pub(super) enum StoredState {
    DiskOnly,
    Snapshot(DiskSlot),
    Separate(DiskSlot, DiskGeneration),
}

impl StoredState {
    pub(super) const fn carrier(self) -> Option<DiskSlot> {
        match self {
            Self::DiskOnly => None,
            Self::Snapshot(slot) | Self::Separate(slot, _) => Some(slot),
        }
    }
}

pub(super) struct Member {
    pub(super) source: DiskBinding,
    pub(super) generation: DiskGeneration,
}

pub(super) struct Manifest {
    pub(super) id: CheckpointId,
    pub(super) snapshot_id: Vec<u8>,
    pub(super) state: StoredState,
    pub(super) members: Vec<Member>,
}

impl Manifest {
    pub(super) fn write(&self, out: &mut impl Write) -> io::Result<()> {
        out.write_all(&MAGIC)?;
        out.write_all(&VERSION.to_le_bytes())?;
        out.write_all(&self.id.0.to_le_bytes())?;
        match self.state {
            StoredState::DiskOnly => out.write_all(&[0])?,
            StoredState::Snapshot(slot) => {
                out.write_all(&[1])?;
                out.write_all(&slot.index().to_le_bytes())?;
            }
            StoredState::Separate(slot, generation) => {
                out.write_all(&[2])?;
                out.write_all(&slot.index().to_le_bytes())?;
                out.write_all(&generation.bytes())?;
            }
        }
        let length = u16::try_from(self.snapshot_id.len()).map_err(io::Error::other)?;
        out.write_all(&length.to_le_bytes())?;
        out.write_all(&self.snapshot_id)?;
        let count = u32::try_from(self.members.len()).map_err(io::Error::other)?;
        out.write_all(&count.to_le_bytes())?;
        for member in &self.members {
            out.write_all(&member.source.encode())?;
            out.write_all(&member.generation.bytes())?;
        }
        Ok(())
    }

    pub(super) fn read(
        input: &mut impl Read,
        id: CheckpointId,
    ) -> Result<Self, HostedCheckpointError> {
        if read_array::<8>(input)? != MAGIC {
            return Err(HostedCheckpointError::InvalidManifest);
        }
        let version = u16::from_le_bytes(read_array(input)?);
        if version != VERSION {
            return Err(HostedCheckpointError::ManifestVersion { version });
        }
        if u64::from_le_bytes(read_array(input)?) != id.0 {
            return Err(HostedCheckpointError::InvalidManifest);
        }
        let state = match read_array::<1>(input)?[0] {
            0 => StoredState::DiskOnly,
            1 => StoredState::Snapshot(read_slot(input)?),
            2 => StoredState::Separate(read_slot(input)?, read_generation(input)?),
            _ => return Err(HostedCheckpointError::InvalidManifest),
        };
        let length = u16::from_le_bytes(read_array(input)?);
        let mut snapshot_id = std::vec![0; usize::from(length)];
        input.read_exact(&mut snapshot_id)?;
        if snapshot_id.is_empty() || snapshot_id.contains(&0) {
            return Err(HostedCheckpointError::InvalidManifest);
        }
        let count = u32::from_le_bytes(read_array(input)?);
        if !(1..=u32::from(u16::MAX) + 1).contains(&count) {
            return Err(HostedCheckpointError::InvalidManifest);
        }
        let mut members = Vec::new();
        for _ in 0..count {
            members.push(Member {
                source: DiskBinding::decode(read_array(input)?),
                generation: read_generation(input)?,
            });
        }
        if input.read(&mut [0])? != 0 {
            return Err(HostedCheckpointError::InvalidManifest);
        }
        Ok(Self {
            id,
            snapshot_id,
            state,
            members,
        })
    }

    pub(super) fn snapshot_id(&self) -> SnapshotId<'_> {
        SnapshotId::new(&self.snapshot_id).expect("manifest ID length was checked")
    }
}

fn read_slot(input: &mut impl Read) -> io::Result<DiskSlot> {
    read_array(input).map(u16::from_le_bytes).map(DiskSlot::new)
}

fn read_generation(input: &mut impl Read) -> io::Result<DiskGeneration> {
    read_array(input).map(DiskGeneration::from_bytes)
}

fn read_array<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}
