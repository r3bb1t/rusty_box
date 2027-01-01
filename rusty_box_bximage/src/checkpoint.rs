//! Coordinate saved machine state and the writable disk generations it needs.
//!
//! The VM configuration supplies the expected slots and generation identities.
//! A storage backend supplies the identities it verified while opening immutable
//! generations. Snapshot labels, file paths and equal sizes are insufficient
//! evidence of a match. Keep the generation leases live until activation.

use crate::attachment::Attachment;
use crate::disk::ByteCount;

macro_rules! value {
    ($name:ident, $raw:ty, $ctor:ident, $get:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr(transparent)]
        pub struct $name($raw);

        impl $name {
            pub const fn $ctor(raw: $raw) -> Self {
                Self(raw)
            }

            pub const fn $get(self) -> $raw {
                self.0
            }
        }
    };
}

value!(DiskSlot, u16, new, index);
value!(MediaIdentity, [u8; 32], from_bytes, bytes);
value!(DiskGeneration, [u8; 32], from_bytes, bytes);
value!(StateLength, u64, from_bytes, bytes);
value!(StateOffset, u64, from_bytes, bytes);

impl StateOffset {
    pub const ZERO: Self = Self(0);
}

/// Identity of a disk across writes and successive immutable generations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointDiskIdentity {
    slot: DiskSlot,
    medium: MediaIdentity,
}

impl CheckpointDiskIdentity {
    pub const fn new(slot: DiskSlot, medium: MediaIdentity) -> Self {
        Self { slot, medium }
    }

    pub const fn slot(self) -> DiskSlot {
        self.slot
    }

    pub const fn medium(self) -> MediaIdentity {
        self.medium
    }

    pub const fn with_generation(self, generation: DiskGeneration) -> DiskBinding {
        DiskBinding::new(self.slot, self.medium, generation)
    }
}

/// An identity for one immutable generation of one disk in a machine slot.
///
/// A storage backend is responsible for deriving these identities from its
/// storage. They carry no format-specific semantics in the coordinator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskBinding {
    slot: DiskSlot,
    medium: MediaIdentity,
    generation: DiskGeneration,
}

impl DiskBinding {
    pub const ENCODED_BYTES: usize = 2 + 32 + 32;

    pub const fn new(slot: DiskSlot, medium: MediaIdentity, generation: DiskGeneration) -> Self {
        Self {
            slot,
            medium,
            generation,
        }
    }

    pub const fn slot(self) -> DiskSlot {
        self.slot
    }

    pub const fn medium(self) -> MediaIdentity {
        self.medium
    }

    pub const fn generation(self) -> DiskGeneration {
        self.generation
    }

    pub const fn identity(self) -> CheckpointDiskIdentity {
        CheckpointDiskIdentity::new(self.slot, self.medium)
    }

    pub fn encode(self) -> [u8; Self::ENCODED_BYTES] {
        let mut bytes = [0; Self::ENCODED_BYTES];
        bytes[..2].copy_from_slice(&self.slot.index().to_le_bytes());
        bytes[2..34].copy_from_slice(&self.medium.bytes());
        bytes[34..].copy_from_slice(&self.generation.bytes());
        bytes
    }

    pub fn decode(bytes: [u8; Self::ENCODED_BYTES]) -> Self {
        let mut medium = [0; 32];
        medium.copy_from_slice(&bytes[2..34]);
        let mut generation = [0; 32];
        generation.copy_from_slice(&bytes[34..]);
        Self::new(
            DiskSlot::new(u16::from_le_bytes([bytes[0], bytes[1]])),
            MediaIdentity::from_bytes(medium),
            DiskGeneration::from_bytes(generation),
        )
    }

    pub fn require_match(self, actual: Self) -> Result<(), CheckpointFault> {
        if actual.slot != self.slot {
            return Err(CheckpointFault::UnexpectedDisk { slot: actual.slot });
        }
        if actual.medium != self.medium {
            return Err(CheckpointFault::MediumMismatch {
                slot: self.slot,
                expected: self.medium,
                found: actual.medium,
            });
        }
        if actual.generation != self.generation {
            return Err(CheckpointFault::GenerationMismatch {
                slot: self.slot,
                expected: self.generation,
                found: actual.generation,
            });
        }
        Ok(())
    }
}

/// Read-only machine-state data associated with a leased disk generation.
pub trait ReadCheckpointState {
    type Error;

    fn state_length(&self) -> StateLength;

    /// Read exactly `out.len()` bytes from the machine-state stream.
    fn read_checkpoint_state(
        &mut self,
        offset: StateOffset,
        out: &mut [u8],
    ) -> Result<(), Self::Error>;
}

/// An opened disk generation with its backend-verified identity.
///
/// Provide only the binding verified for this disk. The backing generation
/// must remain immutable for as long as the disk is leased here.
pub struct BoundDisk<D> {
    binding: DiskBinding,
    disk: D,
}

impl<D> BoundDisk<D> {
    pub const fn new(binding: DiskBinding, disk: D) -> Self {
        Self { binding, disk }
    }

    pub const fn binding(&self) -> DiskBinding {
        self.binding
    }

    pub fn into_disk(self) -> D {
        self.disk
    }

    #[cfg(feature = "std")]
    pub(crate) const fn disk(&self) -> &D {
        &self.disk
    }

    pub(crate) fn disk_mut(&mut self) -> &mut D {
        &mut self.disk
    }
}

impl BoundDisk<Attachment> {
    /// Attach the exact leased generation or a byte-identical writable fork.
    /// The attachment stops carrying the proof as soon as the fork is written.
    pub fn into_attachment(self) -> Attachment {
        self.disk.with_checkpoint_binding(self.binding)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CheckpointFault {
    #[error("checkpoint manifest repeats disk slot {slot:?}")]
    DuplicateRequiredSlot { slot: DiskSlot },
    #[error("opened checkpoint repeats disk slot {slot:?}")]
    DuplicateOpenedSlot { slot: DiskSlot },
    #[error("checkpoint slots {first:?} and {second:?} use the same writable medium {medium:?}")]
    AliasedMedium {
        first: DiskSlot,
        second: DiskSlot,
        medium: MediaIdentity,
    },
    #[error("checkpoint disk slot {slot:?} is missing")]
    MissingDisk { slot: DiskSlot },
    #[error("checkpoint disk slot {slot:?} is unexpected")]
    UnexpectedDisk { slot: DiskSlot },
    #[error("checkpoint disk slot {slot:?} expects medium {expected:?}, found {found:?}")]
    MediumMismatch {
        slot: DiskSlot,
        expected: MediaIdentity,
        found: MediaIdentity,
    },
    #[error("checkpoint disk slot {slot:?} expects generation {expected:?}, found {found:?}")]
    GenerationMismatch {
        slot: DiskSlot,
        expected: DiskGeneration,
        found: DiskGeneration,
    },
    #[error("state carrier slot {slot:?} is absent from the checkpoint manifest")]
    CarrierNotRequired { slot: DiskSlot },
    #[error("state carrier slot {slot:?} has no machine state")]
    EmptyStateCarrier { slot: DiskSlot },
    #[error(
        "checkpoint peer slot {slot:?} contains an unexpected state stream of length {found:?}"
    )]
    UnexpectedState { slot: DiskSlot, found: StateLength },
}

#[derive(Debug, thiserror::Error)]
pub enum StateReadError<E> {
    #[error("state range at {offset:?} for {requested:?} extends past {length:?}")]
    OutsideState {
        offset: StateOffset,
        requested: ByteCount,
        length: StateLength,
    },
    #[error("reading machine state at {offset:?}")]
    Backend {
        offset: StateOffset,
        #[source]
        source: E,
    },
}

pub(crate) fn validate_disk_bindings(
    required: &[DiskBinding],
    count: usize,
    binding: impl Fn(usize) -> DiskBinding,
) -> Result<(), CheckpointFault> {
    validate_required_bindings(required)?;
    match_runtime_bindings(required.iter().copied(), (0..count).map(&binding))
}

fn validate_required_bindings(required: &[DiskBinding]) -> Result<(), CheckpointFault> {
    for (index, entry) in required.iter().enumerate() {
        for earlier in &required[..index] {
            if earlier.slot == entry.slot {
                return Err(CheckpointFault::DuplicateRequiredSlot { slot: entry.slot });
            }
            if earlier.medium == entry.medium {
                return Err(CheckpointFault::AliasedMedium {
                    first: earlier.slot,
                    second: entry.slot,
                    medium: entry.medium,
                });
            }
        }
    }
    Ok(())
}

fn match_runtime_bindings(
    required: impl Iterator<Item = DiskBinding> + Clone,
    actual: impl Iterator<Item = DiskBinding> + Clone,
) -> Result<(), CheckpointFault> {
    for (index, found) in actual.clone().enumerate() {
        let slot = found.slot;
        if actual
            .clone()
            .take(index)
            .any(|earlier| earlier.slot == slot)
        {
            return Err(CheckpointFault::DuplicateOpenedSlot { slot });
        }
        let expected = required
            .clone()
            .find(|entry| entry.slot == slot)
            .ok_or(CheckpointFault::UnexpectedDisk { slot })?;
        expected.require_match(found)?;
    }

    for entry in required {
        if !actual.clone().any(|disk| disk.slot == entry.slot) {
            return Err(CheckpointFault::MissingDisk { slot: entry.slot });
        }
    }
    Ok(())
}

pub(crate) fn validate_state_role(
    carrier: Option<DiskSlot>,
    slot: DiskSlot,
    length: StateLength,
) -> Result<(), CheckpointFault> {
    if carrier == Some(slot) && length.bytes() == 0 {
        return Err(CheckpointFault::EmptyStateCarrier { slot });
    }
    if carrier != Some(slot) && length.bytes() != 0 {
        return Err(CheckpointFault::UnexpectedState {
            slot,
            found: length,
        });
    }
    Ok(())
}

/// All writable disks have been opened at their required generations.
///
/// Activation requires the token returned by [`Self::prepare`].
///
/// ```compile_fail
/// use rusty_box_bximage::checkpoint::CheckpointSet;
///
/// fn resume_unprepared<D>(set: CheckpointSet<'_, D>) {
///     set.activate(|_| ());
/// }
/// ```
pub struct CheckpointSet<'a, D> {
    disks: &'a mut [BoundDisk<D>],
    carrier: usize,
    length: StateLength,
}

impl<'a, D: ReadCheckpointState> CheckpointSet<'a, D> {
    /// Match the exact set of writable disk slots in the checkpoint manifest.
    ///
    /// The caller identifies the state carrier. A zero-length state stream on
    /// another disk makes it a peer, and that generation is still required.
    /// No state is read until all bindings and roles have been verified.
    pub fn validate(
        required: &[DiskBinding],
        carrier: DiskSlot,
        disks: &'a mut [BoundDisk<D>],
    ) -> Result<Self, CheckpointFault> {
        if !required.iter().any(|entry| entry.slot == carrier) {
            return Err(CheckpointFault::CarrierNotRequired { slot: carrier });
        }
        validate_disk_bindings(required, disks.len(), |index| disks[index].binding())?;

        let mut carrier_index = None;
        for (index, disk) in disks.iter().enumerate() {
            let slot = disk.binding().slot;
            let length = disk.disk.state_length();
            validate_state_role(Some(carrier), slot, length)?;
            if slot == carrier {
                carrier_index = Some(Carrier { index, length });
            }
        }

        let carrier = carrier_index.ok_or(CheckpointFault::MissingDisk { slot: carrier })?;
        Ok(Self {
            disks,
            carrier: carrier.index,
            length: carrier.length,
        })
    }

    /// Read the verified carrier without obtaining an activation token.
    pub fn inspect<M, E, F>(&mut self, inspect: F) -> Result<M, E>
    where
        F: FnOnce(&mut StateCarrier<'_, D>) -> Result<M, E>,
    {
        inspect(&mut StateCarrier {
            disk: &mut self.disks[self.carrier].disk,
            length: self.length,
        })
    }

    /// The verified disk generation in each checkpoint slot, including peers.
    pub fn disk_bindings(&self) -> impl ExactSizeIterator<Item = DiskBinding> + Clone + '_ {
        self.disks.iter().map(BoundDisk::binding)
    }

    /// Require one runtime attachment per saved disk, with the same slot,
    /// medium and generation. The order of the attachments does not matter.
    pub fn require_runtime_disks(
        &self,
        actual: impl Iterator<Item = DiskBinding> + Clone,
    ) -> Result<(), CheckpointFault> {
        match_runtime_bindings(self.disk_bindings(), actual)
    }

    /// Validate the runtime attachment for a machine with just its carrier disk.
    pub fn require_single_disk(&self, binding: DiskBinding) -> Result<(), CheckpointFault> {
        let carrier = self.disks[self.carrier].binding();
        carrier.require_match(binding)?;
        if let Some(peer) = self
            .disks
            .iter()
            .find(|disk| disk.binding().slot != carrier.slot)
        {
            return Err(CheckpointFault::UnexpectedDisk {
                slot: peer.binding().slot,
            });
        }
        Ok(())
    }

    /// Decode into a fresh, inactive machine. A failed decode creates no
    /// activation token and releases the set's borrow.
    pub fn prepare<M, E, F>(mut self, decode: F) -> Result<PreparedCheckpoint<'a, D, M>, E>
    where
        F: FnOnce(&mut StateCarrier<'_, D>) -> Result<M, E>,
    {
        let machine = self.inspect(decode)?;
        Ok(PreparedCheckpoint {
            disks: self.disks,
            machine,
        })
    }
}

struct Carrier {
    index: usize,
    length: StateLength,
}

/// Read access to the state carried by a validated checkpoint set.
pub struct StateCarrier<'a, D> {
    disk: &'a mut D,
    length: StateLength,
}

impl<D: ReadCheckpointState> StateCarrier<'_, D> {
    pub const fn length(&self) -> StateLength {
        self.length
    }

    pub fn read(
        &mut self,
        offset: StateOffset,
        out: &mut [u8],
    ) -> Result<(), StateReadError<D::Error>> {
        let requested = ByteCount::of(out);
        if offset
            .bytes()
            .checked_add(requested.bytes())
            .is_none_or(|end| end > self.length.bytes())
        {
            return Err(StateReadError::OutsideState {
                offset,
                requested,
                length: self.length,
            });
        }
        self.disk
            .read_checkpoint_state(offset, out)
            .map_err(|source| StateReadError::Backend { offset, source })
    }
}

impl<D: ReadCheckpointState> ReadCheckpointState for StateCarrier<'_, D> {
    type Error = StateReadError<D::Error>;

    fn state_length(&self) -> StateLength {
        self.length()
    }

    fn read_checkpoint_state(
        &mut self,
        offset: StateOffset,
        out: &mut [u8],
    ) -> Result<(), Self::Error> {
        self.read(offset, out)
    }
}

/// A decoded machine with the exact disk generations its state requires.
pub struct PreparedCheckpoint<'a, D, M> {
    disks: &'a mut [BoundDisk<D>],
    machine: M,
}

impl<'a, D, M> PreparedCheckpoint<'a, D, M> {
    /// Pass the machine and its still-leased disks to the host's activation
    /// path. This consumes the preparation token.
    pub fn activate<A, F>(self, activate: F) -> A
    where
        F: FnOnce(ActivatedCheckpoint<'a, D, M>) -> A,
    {
        activate(ActivatedCheckpoint {
            disks: self.disks,
            machine: self.machine,
        })
    }
}

/// Parts available only after set validation and machine-state preparation.
pub struct ActivatedCheckpoint<'a, D, M> {
    disks: &'a mut [BoundDisk<D>],
    machine: M,
}

impl<D, M> ActivatedCheckpoint<'_, D, M> {
    pub fn machine_mut(&mut self) -> &mut M {
        &mut self.machine
    }

    /// Take a machine that already owns its verified runtime attachments.
    pub fn into_machine(self) -> M {
        self.machine
    }

    pub fn disks(&self) -> &[BoundDisk<D>] {
        self.disks
    }

    pub fn disk_mut(&mut self, slot: DiskSlot) -> Option<&mut D> {
        self.disks
            .iter_mut()
            .find(|disk| disk.binding.slot == slot)
            .map(BoundDisk::disk_mut)
    }
}
