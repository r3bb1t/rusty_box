use core::fmt;

use rusty_box_bximage::checkpoint::{
    ActivatedCheckpoint, BoundDisk, CheckpointFault, CheckpointSet, ReadCheckpointState,
    StateCarrier, StateOffset, StateReadError,
};
use rusty_box_bximage::disk::Attachment;
use rusty_box_core::snap::qemu::configuration::MachineProfile;
use rusty_box_core::snap::qemu::ram::{RamBlock, RamPageOffset};
use rusty_box_core::snap::qemu::{
    CheckpointLayout, CheckpointSource, DecodeFault, DeviceSection, EncodeFault, EncodeOptions,
    encode_checkpoint,
};
use rusty_box_core::snap::{
    BoundedReader, ByteCount, SnapError, SnapRead, SnapWrite, StreamOffset,
};

use super::platform::{ArmStreamLayout, LoadedArmState, MAIN_RAM_NAME, load_arm_state};
use super::runtime::ArmBoardResumeState;
use super::{
    ArmAuxiliaryRam, ArmCheckpointFault, ArmCheckpointInspection, FirmwareCatalog, IcountState,
    QemuArmBoard, QemuArmMachine, QemuArmMemory, QemuArmResumeProfile, QemuArmRuntimeFault,
};
use crate::disk::Disk;
use crate::machine::PowerState;
use crate::machine::custom::InvalidDeadline;

pub struct ArmResumeInputs<'a, C> {
    pub memory: QemuArmMemory<'a>,
    pub catalog: C,
    pub profile: QemuArmResumeProfile,
}

#[derive(Debug)]
pub enum ArmCheckpointResumeFault<S, C> {
    DiskSet(CheckpointFault),
    Stream(SnapError<DecodeFault<ArmCheckpointFault>, StateReadError<S>>),
    Machine(QemuArmRuntimeFault<C>),
}

impl<S: fmt::Debug, C: fmt::Debug> fmt::Display for ArmCheckpointResumeFault<S, C> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU Arm restore: {self:?}")
    }
}

impl<S: core::error::Error + 'static, C: core::error::Error + 'static> core::error::Error
    for ArmCheckpointResumeFault<S, C>
{
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::DiskSet(source) => Some(source),
            Self::Stream(source) => Some(source),
            Self::Machine(source) => Some(source),
        }
    }
}

#[derive(Debug)]
pub enum ArmCheckpointExportFault<C, W> {
    Clock,
    Inventory,
    PowerState(PowerState),
    Deadline(InvalidDeadline),
    Machine(QemuArmRuntimeFault<C>),
    Stream(SnapError<EncodeFault<ArmCheckpointFault>, W>),
}

impl<C: fmt::Debug, W: fmt::Debug> fmt::Display for ArmCheckpointExportFault<C, W> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU Arm capture: {self:?}")
    }
}

impl<C: core::error::Error + 'static, W: core::error::Error + 'static> core::error::Error
    for ArmCheckpointExportFault<C, W>
{
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Machine(source) => Some(source),
            Self::Stream(source) => Some(source),
            Self::Deadline(source) => Some(source),
            Self::Clock | Self::Inventory | Self::PowerState(_) => None,
        }
    }
}

/// A QEMU Arm checkpoint activated on the native interpreter. The stream
/// layout and CPU metadata are retained for capture at a new boundary.
pub struct ArmResumedCheckpoint<'a, C> {
    machine: QemuArmMachine<'a, C>,
    state: ArmCheckpointInspection,
    layout: ArmStreamLayout,
    initial_icount: IcountState,
    initial_instructions: u64,
}

/// Restore the pinned virt-11.2 Cortex-A57 board with borrowed memory.
///
/// The source must use TCG, one CPU, GICv2, virtualization and secure state
/// disabled, a fixed instruction clock with shift=0,sleep=off, and a VM-clock
/// RTC. Use the original firmware catalog and block configuration. The QEMU
/// stream omits some of these settings, including the fixed clock shift, so
/// the caller checks the source VM configuration before calling.
///
/// The attachment is a verified lease or a pristine fork of the only disk.
/// On failure the borrowed storage may contain partially decoded state.
pub fn resume_arm_checkpoint<'a, D, C>(
    checkpoint: CheckpointSet<'_, D>,
    disk: BoundDisk<Attachment>,
    inputs: ArmResumeInputs<'a, C>,
    scratch: &mut [u8],
) -> Result<ArmResumedCheckpoint<'a, C>, ArmCheckpointResumeFault<D::Error, C::RestoreError>>
where
    D: ReadCheckpointState,
    C: FirmwareCatalog + ArmAuxiliaryRam,
{
    checkpoint
        .require_single_disk(disk.binding())
        .map_err(ArmCheckpointResumeFault::DiskSet)?;
    let prepared = checkpoint.prepare(|carrier| {
        PreparedArmState::decode(carrier, inputs, scratch)?
            .with_disk(disk)
            .map_err(ArmCheckpointResumeFault::Machine)
    })?;
    Ok(prepared.activate(ActivatedCheckpoint::into_machine))
}

pub(super) fn arm_state_reader<'a, 'set, D: ReadCheckpointState>(
    carrier: &'a mut StateCarrier<'set, D>,
) -> impl SnapRead<Error = StateReadError<D::Error>> + use<'a, 'set, D> {
    let length = ByteCount::new(carrier.length().bytes());
    BoundedReader::new(length, move |offset: StreamOffset, out: &mut [u8]| {
        carrier.read(StateOffset::from_bytes(offset.bytes()), out)
    })
}

pub(super) struct PreparedArmState<'a, C> {
    loaded: LoadedArmState,
    board: ArmBoardResumeState<C>,
    memory: QemuArmMemory<'a>,
    profile: QemuArmResumeProfile,
}

impl<'a, C: FirmwareCatalog + ArmAuxiliaryRam> PreparedArmState<'a, C> {
    pub(super) fn decode<D: ReadCheckpointState>(
        carrier: &mut StateCarrier<'_, D>,
        inputs: ArmResumeInputs<'a, C>,
        scratch: &mut [u8],
    ) -> Result<Self, ArmCheckpointResumeFault<D::Error, C::RestoreError>> {
        let ArmResumeInputs {
            memory,
            mut catalog,
            profile,
        } = inputs;
        let source = arm_state_reader(carrier);
        let loaded = load_arm_state(
            source,
            scratch,
            &mut *memory.ram,
            [&mut *memory.flash0, &mut *memory.flash1],
            &mut catalog,
        )
        .map_err(ArmCheckpointResumeFault::Stream)?;
        let board = ArmBoardResumeState::prepare(&loaded.state, &memory, catalog, profile)
            .map_err(ArmCheckpointResumeFault::Machine)?;
        Ok(Self {
            loaded,
            board,
            memory,
            profile,
        })
    }

    #[cfg(feature = "std")]
    pub(super) fn activate<D: ReadCheckpointState>(
        self,
        checkpoint: CheckpointSet<'_, D>,
        disk: BoundDisk<Attachment>,
    ) -> Result<ArmResumedCheckpoint<'a, C>, ArmCheckpointResumeFault<D::Error, C::RestoreError>>
    {
        checkpoint
            .require_single_disk(disk.binding())
            .map_err(ArmCheckpointResumeFault::DiskSet)?;
        let prepared = checkpoint.prepare(|_| {
            self.with_disk(disk)
                .map_err(ArmCheckpointResumeFault::Machine)
        })?;
        Ok(prepared.activate(ActivatedCheckpoint::into_machine))
    }

    fn with_disk(
        self,
        disk: BoundDisk<Attachment>,
    ) -> Result<ArmResumedCheckpoint<'a, C>, QemuArmRuntimeFault<C::RestoreError>> {
        let LoadedArmState { state, layout } = self.loaded;
        let initial_icount = self.board.icount;
        let machine = QemuArmBoard::resume(
            &state,
            self.board,
            self.memory,
            Disk::from_attachment(disk.into_attachment()),
            self.profile,
        )?;
        let initial_instructions = machine.instructions();
        Ok(ArmResumedCheckpoint {
            machine,
            state,
            layout,
            initial_icount,
            initial_instructions,
        })
    }
}

impl<'a, C: FirmwareCatalog + ArmAuxiliaryRam> ArmResumedCheckpoint<'a, C> {
    pub const fn machine(&self) -> &QemuArmMachine<'a, C> {
        &self.machine
    }

    pub fn machine_mut(&mut self) -> &mut QemuArmMachine<'a, C> {
        &mut self.machine
    }

    /// Serialize the current execution boundary. For a durable checkpoint the
    /// caller must stage the disk from this same boundary with the state.
    pub fn write_qemu_checkpoint<W: SnapWrite>(
        &mut self,
        target: &mut W,
        scratch: &mut [u8],
    ) -> Result<(), ArmCheckpointExportFault<C::RestoreError, W::Error>> {
        let power = self.machine.power_state();
        if power != PowerState::Running {
            return Err(ArmCheckpointExportFault::PowerState(power));
        }
        let (blocks, block_count) =
            copy_inventory(&self.layout.blocks).ok_or(ArmCheckpointExportFault::Inventory)?;
        let (sections, section_count) =
            copy_inventory(&self.layout.sections).ok_or(ArmCheckpointExportFault::Inventory)?;
        self.machine
            .settle_for_checkpoint()
            .map_err(ArmCheckpointExportFault::Deadline)?;
        let clock = self.machine.clock();
        let elapsed = self
            .machine
            .instructions()
            .checked_sub(self.initial_instructions)
            .and_then(|elapsed| i64::try_from(elapsed).ok());
        let instructions = elapsed
            .and_then(|elapsed| self.initial_icount.instructions.checked_add(elapsed))
            .ok_or(ArmCheckpointExportFault::Clock)?;
        let bias_ns = i64::try_from(clock.now().ticks())
            .ok()
            .and_then(|nanos| nanos.checked_sub(instructions))
            .ok_or(ArmCheckpointExportFault::Clock)?;
        let devices = self
            .machine
            .board()
            .capture_devices(clock)
            .map_err(ArmCheckpointExportFault::Machine)?;
        self.state.execution = self
            .state
            .cpu
            .update_from_cortex_a57_el1(self.machine.cpu())
            .map_err(|error| ArmCheckpointExportFault::Machine(QemuArmRuntimeFault::Cpu(error)))?;
        self.state.clock.icount = Some(IcountState {
            bias_ns,
            instructions,
        });
        self.state.flash = devices.flash;
        self.state.gic = devices.gic;
        self.state.uart = devices.uart;
        self.state.rtc = devices.rtc;
        self.state.pci_root = devices.pci_root;
        self.state.pci_host = devices.pci_host;
        self.state.pci_bus = devices.pci_bus;
        self.state.ged = devices.ged;
        self.state.firmware = rusty_box_core::snap::qemu::firmware::FirmwareConfiguration {
            version: self.state.firmware.version,
            ..devices.firmware
        };
        self.state.block = devices.block;
        self.state.acpi_build = devices.acpi_build;

        encode_checkpoint(
            target,
            EncodeOptions {
                profile: MachineProfile::ArmVirtV11_2,
                ram_section: self.layout.ram_id,
                description: Some(br#"{"page_size":4096,"devices":[]}"#),
            },
            CheckpointLayout {
                ram: &blocks[..block_count],
                devices: &sections[..section_count],
            },
            scratch,
            &mut ArmCheckpointSource {
                board: self.machine.board(),
                state: &self.state,
            },
        )
        .map_err(ArmCheckpointExportFault::Stream)
    }
}

fn copy_inventory<T: Copy, const N: usize>(inventory: &[Option<T>; N]) -> Option<([T; N], usize)> {
    let first = *inventory.iter().flatten().next()?;
    let mut out = [first; N];
    let mut count = 0;
    for (item, target) in inventory.iter().flatten().zip(&mut out) {
        *target = *item;
        count += 1;
    }
    Some((out, count))
}

struct ArmCheckpointSource<'a, 'memory, C> {
    board: &'a QemuArmBoard<'memory, C>,
    state: &'a ArmCheckpointInspection,
}

impl<C: FirmwareCatalog + ArmAuxiliaryRam> CheckpointSource for ArmCheckpointSource<'_, '_, C> {
    type Fault = ArmCheckpointFault;

    fn read_ram_page(
        &mut self,
        block: &RamBlock,
        offset: RamPageOffset,
        page: &mut [u8; 4096],
    ) -> Result<(), Self::Fault> {
        let name = block.name();
        let bytes = match name.as_bytes() {
            MAIN_RAM_NAME => self.board.ram(),
            b"virt.flash0" => self.board.flash0(),
            b"virt.flash1" => self.board.flash1(),
            _ => self
                .board
                .catalog()
                .ram_region(name)
                .ok_or(ArmCheckpointFault::RamStorageMissing { name: *name })?,
        };
        let supplied = ByteCount::new(bytes.len() as u64);
        if supplied != block.length() {
            return Err(ArmCheckpointFault::RamStorageLength {
                name: *name,
                required: block.length(),
                supplied,
            });
        }
        let bytes = usize::try_from(offset.bytes())
            .ok()
            .and_then(|at| bytes.get(at..))
            .and_then(|bytes| bytes.first_chunk::<4096>())
            .ok_or(ArmCheckpointFault::RamStorageRange {
                name: *name,
                offset,
            })?;
        page.copy_from_slice(bytes);
        Ok(())
    }

    fn write_device<W: SnapWrite>(
        &mut self,
        device: &DeviceSection,
        target: &mut W,
    ) -> Result<(), SnapError<Self::Fault, W::Error>> {
        self.state.write_device_body(device, target)
    }
}
