use rusty_box_bximage::checkpoint::{
    BoundDisk, CheckpointFault, CheckpointSet, DiskBinding, DiskGeneration, DiskSlot,
    MediaIdentity, ReadCheckpointState, StateLength, StateOffset,
};

const BOOT: DiskSlot = DiskSlot::new(0);
const DATA: DiskSlot = DiskSlot::new(1);

fn binding(slot: DiskSlot, medium: u8, generation: u8) -> DiskBinding {
    DiskBinding::new(
        slot,
        MediaIdentity::from_bytes([medium; 32]),
        DiskGeneration::from_bytes([generation; 32]),
    )
}

struct MemoryState(&'static [u8]);

impl ReadCheckpointState for MemoryState {
    type Error = core::convert::Infallible;

    fn state_length(&self) -> StateLength {
        StateLength::from_bytes(self.0.len() as u64)
    }

    fn read_checkpoint_state(
        &mut self,
        offset: StateOffset,
        out: &mut [u8],
    ) -> Result<(), Self::Error> {
        let start = usize::try_from(offset.bytes()).unwrap();
        out.copy_from_slice(&self.0[start..start + out.len()]);
        Ok(())
    }
}

#[test]
fn writing_a_writable_attachment_invalidates_its_bound_generation() {
    use rusty_box_bximage::disk::{AttachableDisk, Attachment, GuestOffset};
    use rusty_box_bximage::raw::RawDisk;
    use rusty_box_bximage::storage::SliceStoreMut;

    let bytes = Box::leak(Box::new([0; 512]));
    let disk = RawDisk::open(SliceStoreMut::new(bytes)).unwrap();
    let attachment = Attachment::borrow_writable(Box::leak(Box::new(AttachableDisk::new(disk))));
    let boot = binding(BOOT, 1, 4);
    let mut attachment = BoundDisk::new(boot, attachment).into_attachment();
    assert_eq!(attachment.checkpoint_binding(), Some(boot));
    assert!(
        attachment
            .write(GuestOffset::from_bytes(512), &[7])
            .is_err()
    );
    assert_eq!(attachment.checkpoint_binding(), Some(boot));
    attachment.write(GuestOffset::ZERO, &[7]).unwrap();
    assert_eq!(attachment.checkpoint_binding(), None);
    assert_eq!(DiskBinding::decode(boot.encode()), boot);
}

#[test]
fn all_generations_must_match_before_a_machine_can_prepare() {
    let boot = binding(BOOT, 1, 4);
    let data = binding(DATA, 2, 4);
    let expected = [boot, data];

    let stale = binding(DATA, 2, 3);
    let mut disks = [
        BoundDisk::new(stale, MemoryState(b"")),
        BoundDisk::new(boot, MemoryState(b"vm state")),
    ];
    assert!(matches!(
        CheckpointSet::validate(&expected, BOOT, &mut disks),
        Err(CheckpointFault::GenerationMismatch { slot, .. }) if slot == DATA
    ));

    let mut disks = [
        BoundDisk::new(data, MemoryState(b"")),
        BoundDisk::new(boot, MemoryState(b"vm state")),
    ];
    let set = CheckpointSet::validate(&expected, BOOT, &mut disks).unwrap();
    let prepared = set
        .prepare(|state| {
            let mut prefix = [0; 2];
            state.read(StateOffset::ZERO, &mut prefix)?;
            assert_eq!(prefix, *b"vm");
            Ok::<_, rusty_box_bximage::checkpoint::StateReadError<core::convert::Infallible>>(
                prefix,
            )
        })
        .unwrap();
    let active = prepared.activate(|mut ready| {
        assert_eq!(ready.disks().len(), 2);
        *ready.machine_mut()
    });
    assert_eq!(active, *b"vm");
}

#[test]
fn runtime_disks_must_match_each_verified_slot() {
    let boot = binding(BOOT, 1, 4);
    let data = binding(DATA, 2, 4);
    let mut disks = [
        BoundDisk::new(boot, MemoryState(b"")),
        BoundDisk::new(data, MemoryState(b"vm state")),
    ];
    let set = CheckpointSet::validate(&[boot, data], DATA, &mut disks).unwrap();

    assert_eq!(set.require_runtime_disks([data, boot].into_iter()), Ok(()));
    assert_eq!(
        set.require_runtime_disks([data].into_iter()),
        Err(CheckpointFault::MissingDisk { slot: BOOT })
    );
    assert_eq!(
        set.require_runtime_disks([boot, boot].into_iter()),
        Err(CheckpointFault::DuplicateOpenedSlot { slot: BOOT })
    );
    assert!(matches!(
        set.require_runtime_disks([data, binding(BOOT, 1, 3)].into_iter()),
        Err(CheckpointFault::GenerationMismatch { slot: BOOT, .. })
    ));
    assert!(matches!(
        set.require_runtime_disks([binding(BOOT, 2, 4), data].into_iter()),
        Err(CheckpointFault::MediumMismatch { slot: BOOT, .. })
    ));
}

#[test]
fn peers_with_no_state_are_still_required_and_extra_state_is_refused() {
    let boot = binding(BOOT, 1, 4);
    let data = binding(DATA, 2, 4);
    let expected = [boot, data];
    let mut single = [BoundDisk::new(boot, MemoryState(b"vm state"))];
    assert!(matches!(
        CheckpointSet::validate(&expected, BOOT, &mut single),
        Err(CheckpointFault::MissingDisk { slot }) if slot == DATA
    ));
    let mut two_carriers = [
        BoundDisk::new(boot, MemoryState(b"vm state")),
        BoundDisk::new(data, MemoryState(b"other vm state")),
    ];
    assert!(matches!(
        CheckpointSet::validate(&expected, BOOT, &mut two_carriers),
        Err(CheckpointFault::UnexpectedState { slot, .. }) if slot == DATA
    ));
}

#[test]
fn state_bounds_are_checked_before_backend_reads() {
    let boot = binding(BOOT, 1, 4);
    let mut disks = [BoundDisk::new(boot, MemoryState(b"vm state"))];
    let set = CheckpointSet::validate(&[boot], BOOT, &mut disks).unwrap();
    let result = set.prepare(|state| {
        let mut bytes = [0; 2];
        state.read(StateOffset::from_bytes(u64::MAX), &mut bytes)
    });
    assert!(matches!(
        result,
        Err(rusty_box_bximage::checkpoint::StateReadError::OutsideState { offset, length, .. })
            if offset.bytes() == u64::MAX && length.bytes() == 8
    ));
}

#[test]
fn duplicate_ids_and_aliased_writable_media_are_refused() {
    let boot = binding(BOOT, 1, 4);
    let alias = binding(DATA, 1, 3);
    let mut disks = [BoundDisk::new(boot, MemoryState(b"vm state"))];
    assert!(matches!(
        CheckpointSet::validate(&[boot, boot], BOOT, &mut disks),
        Err(CheckpointFault::DuplicateRequiredSlot { slot }) if slot == BOOT
    ));
    assert!(matches!(
        CheckpointSet::validate(&[boot, alias], BOOT, &mut disks),
        Err(CheckpointFault::AliasedMedium { first, second, .. }) if first == BOOT && second == DATA
    ));
}
