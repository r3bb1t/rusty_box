//! Run-state record from QEMU 11.2 `migration/global_state.c`.

use core::fmt;

use super::{DeviceSection, MigrationInstanceId, MigrationSectionVersion, be32};
use crate::snap::{ByteCount, SnapError, SnapRead, SnapWrite, StreamResult};

const NAME: &[u8] = b"globalstate";
const INSTANCE: MigrationInstanceId = MigrationInstanceId::from_wire(0);
const VERSION: MigrationSectionVersion = MigrationSectionVersion::from_wire(1);
const RUN_STATE_BYTES: usize = 32;
const UNUSED_BYTES: usize = 66;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunState {
    Debug,
    IncomingMigration,
    InternalError,
    IoError,
    Paused,
    PostMigration,
    Prelaunch,
    FinishMigration,
    RestoreVm,
    Running,
    SaveVm,
    Shutdown,
    Suspended,
    Watchdog,
    GuestPanicked,
    Colo,
}

impl RunState {
    const ALL: [Self; 16] = [
        Self::Debug,
        Self::IncomingMigration,
        Self::InternalError,
        Self::IoError,
        Self::Paused,
        Self::PostMigration,
        Self::Prelaunch,
        Self::FinishMigration,
        Self::RestoreVm,
        Self::Running,
        Self::SaveVm,
        Self::Shutdown,
        Self::Suspended,
        Self::Watchdog,
        Self::GuestPanicked,
        Self::Colo,
    ];

    const fn wire_name(self) -> &'static [u8] {
        match self {
            Self::Debug => b"debug",
            Self::IncomingMigration => b"inmigrate",
            Self::InternalError => b"internal-error",
            Self::IoError => b"io-error",
            Self::Paused => b"paused",
            Self::PostMigration => b"postmigrate",
            Self::Prelaunch => b"prelaunch",
            Self::FinishMigration => b"finish-migrate",
            Self::RestoreVm => b"restore-vm",
            Self::Running => b"running",
            Self::SaveVm => b"save-vm",
            Self::Shutdown => b"shutdown",
            Self::Suspended => b"suspended",
            Self::Watchdog => b"watchdog",
            Self::GuestPanicked => b"guest-panicked",
            Self::Colo => b"colo",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suspension {
    NotRecorded,
    Awake,
    Suspended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlobalState {
    pub run_state: RunState,
    pub suspension: Suspension,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodedRunState([u8; RUN_STATE_BYTES]);

impl EncodedRunState {
    pub const fn bytes(&self) -> &[u8; RUN_STATE_BYTES] {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodedSuspension([u8; 2]);

impl EncodedSuspension {
    pub const fn bytes(self) -> [u8; 2] {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobalStateFault {
    Section { found: DeviceSection },
    NameLength { declared: ByteCount },
    UnknownRunState { found: EncodedRunState },
    Suspension { found: EncodedSuspension },
}

impl fmt::Display for GlobalStateFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU global state: {self:?}")
    }
}

impl core::error::Error for GlobalStateFault {}

impl GlobalState {
    pub fn read<R: SnapRead>(
        section: &DeviceSection,
        source: &mut R,
    ) -> Result<Self, SnapError<GlobalStateFault, R::Error>> {
        if section.name().as_bytes() != NAME
            || section.instance() != INSTANCE
            || section.version() != VERSION
        {
            return Err(SnapError::Rejected(GlobalStateFault::Section {
                found: *section,
            }));
        }
        let declared = be32(source)? as usize;
        let mut name = [0; RUN_STATE_BYTES];
        source.read_bytes(&mut name)?;
        let end = name.iter().position(|byte| *byte == 0);
        let Some(end) = end.filter(|end| *end + 1 == declared) else {
            return Err(SnapError::Rejected(GlobalStateFault::NameLength {
                declared: ByteCount::new(declared as u64),
            }));
        };
        let run_state = RunState::ALL
            .into_iter()
            .find(|state| state.wire_name() == &name[..end])
            .ok_or(SnapError::Rejected(GlobalStateFault::UnknownRunState {
                found: EncodedRunState(name),
            }))?;
        let mut suspension = [0; 2];
        source.read_bytes(&mut suspension)?;
        let suspension = match suspension {
            [0, 0] => Suspension::NotRecorded,
            [1, 0] => Suspension::Awake,
            [1, 1] => Suspension::Suspended,
            wire => {
                return Err(SnapError::Rejected(GlobalStateFault::Suspension {
                    found: EncodedSuspension(wire),
                }));
            }
        };
        source.read_bytes(&mut [0; UNUSED_BYTES])?;
        Ok(Self {
            run_state,
            suspension,
        })
    }

    /// Emit the run state with the zero padding used by QEMU 11.2.
    pub fn write<W: SnapWrite>(self, target: &mut W) -> StreamResult<W::Error> {
        let mut name = [0; RUN_STATE_BYTES];
        let wire_name = self.run_state.wire_name();
        name[..wire_name.len()].copy_from_slice(wire_name);
        target.write_bytes(&((wire_name.len() + 1) as u32).to_be_bytes())?;
        target.write_bytes(&name)?;
        let flags = match self.suspension {
            Suspension::NotRecorded => [0, 0],
            Suspension::Awake => [1, 0],
            Suspension::Suspended => [1, 1],
        };
        target.write_bytes(&flags)?;
        target.write_bytes(&[0; UNUSED_BYTES])
    }

    /// QEMU also treats a saved `suspended` run state as suspended when the
    /// sender recorded it before stopping the VM for capture.
    pub const fn restore_suspended(self) -> bool {
        matches!(self.suspension, Suspension::Suspended)
            || matches!(self.run_state, RunState::Suspended)
    }
}
