//! QEMU 11.2 VMState inspection and continuation for the i440FX PC.
//!
//! Checkpoint inspection decodes portable records. The restore path stages RAM,
//! checks the source firmware, and installs the corresponding CPU and device
//! state on a native machine with its verified disk generation.

#[macro_use]
mod wire;
mod chipset;
mod cpu;
mod dma;
#[cfg(feature = "alloc")]
mod export;
mod fdc;
mod hpet;
mod ide;
mod ioapic;
mod pc_input;
mod pc_platform;
mod pic;
mod pit;
mod platform;
mod pm;
mod registers;
#[cfg(feature = "alloc")]
mod resume;
mod rtc;
mod serial;

use core::fmt;
use core::num::NonZeroU32;

pub use chipset::{
    FwCfgAcpiMemory, FwCfgState, I440FxState, PciBusState, PciChipsetRestoreFault, PciChipsetState,
    PciHostState, Piix3State, VapicHandlers, VapicMode, VapicRomState, VapicState,
};
#[cfg(feature = "alloc")]
pub use chipset::{
    FwCfgRestoreFault, PcFirmwareCatalog, PcFirmwareFileName, PcFirmwareMemory, PcFirmwareRegion,
    PcFwCfgSelector,
};
pub use cpu::{
    ControlState, ExtendedState, FloatingPointState, InterruptState, MachineCheckState, MtrrPair,
    MtrrState, ParavirtualClock, SegmentCache, SegmentState, SvmState, SystemCallState, X86CpuBody,
    X86CpuState, X87Environment, X87Register,
};
pub use dma::{DmaChannelState, DmaController, DmaRestoreFault, DmaState};
#[cfg(feature = "std")]
pub use export::HostedPcCaptureFault;
#[cfg(feature = "alloc")]
pub use export::{
    PcCaptureFault, PcCaptureSourceFault, PcCheckpointExportFault, PcResumedCheckpoint,
};
pub use fdc::{FdcDirection, FdcDriveState, FdcFault, FdcPhase, FdcResultTimer, FdcState};
pub use hpet::{
    HpetCaptureFault, HpetComparatorIndex, HpetComparatorState, HpetRestoreFault, HpetState,
    HpetTicks,
};
pub use ide::{
    AtapiRestoreFault, IdeBusError, IdeBusState, IdeCaptureFault, IdeChannel, IdeChs,
    IdeDmaProgress, IdeDmaState, IdeDriveState, IdeFault, IdeMediaEvents, IdePioState, IdeRecovery,
    IdeRestoreFault, IdeRetryRange, IdeTaskFile, IdeTransferEnd, IdeTrayState, IdeUnit,
    PiixIdeState,
};
#[cfg(feature = "alloc")]
pub use ide::{PcCdrom, PcCdromFault};
pub use ioapic::{IoApicRestoreFault, IoApicState};
pub use pc_input::{
    PcInputRestoreFault, PcInputState, PckbdExtendedState, PckbdState, Port92State, Ps2CommonState,
    Ps2KeyboardState, Ps2MouseState,
};
pub use pc_platform::{AcpiBuildState, GlobalStateRecord, VmMouseFault, VmMouseState};
pub use pic::{PicController, PicRestoreFault, PicState};
pub(crate) use pit::QemuPitRuntime;
pub use pit::{
    PcPitCapture, PcSpeakerState, PitCaptureFault, PitChannelState, PitFault, PitInstant,
    PitRestoreFault, PitState,
};
pub use platform::{
    ApicSipi, CpuCommonState, LocalApicBody, LocalApicRegister, LocalApicRestoreFault,
    LocalApicState, PcCpuRuntimeFault, TimerState,
};
#[cfg(feature = "alloc")]
pub(crate) use platform::{PcCpuRunState, PcCpuRuntime};
#[cfg(feature = "alloc")]
pub use platform::{PcProcessorCapture, PcProcessorCaptureFault};
pub use pm::{
    AcpiCpuHotplug, AcpiCpuHotplugCommand, AcpiCpuSelector, AcpiCpuSlotState, AcpiGpeState,
    AcpiMemorySlotSelector, AcpiOstEvent, AcpiOstStatus, AcpiPciBusSelector, AcpiPciHotplug,
    AcpiPciIndex, AcpiPciSlotEvents, AcpiPciSlotMask, AcpiPmRegisters, AcpiPmTicks, AcpiPmTimer,
    ApmState, I2cAddress, I2cBusState, I2cSelection, PcPmCapture, PiixPmState, PmCaptureFault,
    PmHotplugController, PmRestoreFault, PmSmbusState, PmSubsection, QemuVirtualClockDeadline,
    SMBUS_EEPROM_SLOTS, SmbusBlockIndex, SmbusEepromState,
};
pub(crate) use pm::{
    PiixPmRegisters, QemuCpuSlotController, SMBUS_EEPROM_BASE, SmbusMigrationLatches,
};
pub use registers::{RegisterImageFault, SegmentName};
#[cfg(feature = "std")]
pub use resume::{
    HostedPcResumeFault, resume_hosted_pc_checkpoint, resume_hosted_pc_checkpoint_for_export,
};
#[cfg(feature = "alloc")]
pub use resume::{
    PcIdeGeometry, PcLoadFault, PcMemoryRegion, PcResumeFault, PcResumeInputs,
    resume_pc_checkpoint, resume_pc_checkpoint_for_export, resume_pc_checkpoint_with_disks,
};
pub(crate) use rtc::{QemuRtcRuntime, RTC_NANOS_PER_SECOND};
pub use rtc::{
    RtcCaptureFault, RtcClockInstant, RtcClockProjection, RtcInterpolationFault, RtcRestoreFault,
    RtcState, RtcTimer,
};
use rusty_box_core::snap::qemu::configuration::MachineProfile;
use rusty_box_core::snap::qemu::global_state::GlobalStateFault;
use rusty_box_core::snap::qemu::ram::{RamBlock, RamPage};
use rusty_box_core::snap::qemu::{
    CheckpointInventory, CheckpointSink, DecodeFault, DecodeOptions, DeviceSection,
    DeviceSubsection, FramingFault, MigrationSectionVersion, SectionReader, decode_checkpoint,
};
use rusty_box_core::snap::{ByteCount, SnapError, SnapRead, SnapWrite};
pub use serial::{
    PcSerialCaptureFault, PcSerialFault, PcSerialField, PcSerialRestoreFault, PcSerialState,
    PcSerialTimer,
};
pub(crate) use serial::{SerialMigrationLatches, SerialRegisters};

const MAX_PC_PROCESSORS: usize = crate::params::XAPIC_MAX_LOGICAL_PROCESSORS as usize;
const EXTRA_APPLICATION_PROCESSORS: usize = MAX_PC_PROCESSORS - 2;

const fn pc_section_capacity(processors: usize) -> usize {
    // Stock headless devices and BSP, optional COM1, three records per AP,
    // and space to report an unknown header.
    32 + 3 * (processors - 1) + SMBUS_EEPROM_SLOTS
}

use crate::cpu::apic::ApicId;
use crate::params::{BxParams, CpuPopulation, CpuSlot, CpuTopology};

/// Topology of the source i440FX machine. QEMU takes the number of ACPI CPU
/// slots from the machine configuration and does not include that count in
/// the slot array's VMState.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PcCpuTopology {
    /// One configured CPU slot and one present processor with APIC ID 0.
    #[default]
    Single,
    /// Two configured slots and two present processors, with APIC IDs 0 and 1.
    /// The reference configuration is `-smp 2,sockets=2,cores=1,threads=1,maxcpus=2`.
    TwoSockets,
    /// Two single-threaded cores in one socket.
    /// The reference configuration is `-smp 2,sockets=1,cores=2,threads=1,maxcpus=2`.
    TwoCores,
    /// Two hardware threads on one core.
    /// The reference configuration is `-smp 2,sockets=1,cores=1,threads=2,maxcpus=2`.
    TwoThreads,
    /// A fixed layout with at least three present processors. QEMU's
    /// `maxcpus` equals the number of present processors in this profile.
    Fixed(PcFixedCpuTopology),
    /// One or more configured slots are empty.
    Reserved(PcReservedCpuTopology),
}

/// CPU topology qualified by the static i440FX checkpoint profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcFixedCpuTopology(CpuTopology);

/// A qualified i440FX layout with reserved CPU slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcReservedCpuTopology {
    layout: CpuTopology,
    present: CpuPopulation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("unsupported QEMU PC CPU topology {0:?}")]
pub struct UnsupportedPcCpuTopology(pub CpuTopology);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PcCpuPopulationFault {
    #[error(transparent)]
    Layout(#[from] UnsupportedPcCpuTopology),
    #[error("{present} present QEMU processors exceed the {} configured slots", configured.slot_count())]
    PresentExceedsSlots {
        present: NonZeroU32,
        configured: PcCpuTopology,
    },
    #[error("the QEMU processor population is missing the bootstrap processor")]
    MissingBootstrap,
    #[error("occupied QEMU processor {processor:?} is outside the configured layout")]
    OccupiedSlotOutsideLayout { processor: PcProcessor },
}

impl TryFrom<CpuTopology> for PcCpuTopology {
    type Error = UnsupportedPcCpuTopology;

    fn try_from(topology: CpuTopology) -> Result<Self, Self::Error> {
        Self::from_native(topology).ok_or(UnsupportedPcCpuTopology(topology))
    }
}

impl PcCpuTopology {
    /// Qualify the source socket, core and thread layout and its present CPU
    /// count. The layout describes `maxcpus` up to the [xAPIC CPU limit](crate::params::XAPIC_MAX_LOGICAL_PROCESSORS).
    /// Configured APIC IDs must fit in the unicast range.
    /// This constructor fills the leading slots in socket, core and thread order.
    /// For `-smp 2,sockets=1,cores=4,threads=1,maxcpus=4`, supply
    /// `CpuTopology::new_unchecked(1, 4, 1)` and a present count of two.
    pub fn from_layout(
        layout: CpuTopology,
        present: NonZeroU32,
    ) -> Result<Self, PcCpuPopulationFault> {
        let full = Self::try_from(layout)?;
        match present.get().cmp(&layout.cpu_count()) {
            core::cmp::Ordering::Less => Ok(Self::Reserved(PcReservedCpuTopology {
                layout,
                present: CpuPopulation::leading(present),
            })),
            core::cmp::Ordering::Equal => Ok(full),
            core::cmp::Ordering::Greater => Err(PcCpuPopulationFault::PresentExceedsSlots {
                present,
                configured: full,
            }),
        }
    }

    /// Qualify a layout whose occupied QEMU slots may have gaps. Supply all
    /// occupied slots at the checkpoint boundary, including the bootstrap processor.
    /// The order of the input slots is independent of CPU order in the layout.
    pub fn from_occupied_slots(
        layout: CpuTopology,
        processors: impl IntoIterator<Item = PcProcessor>,
    ) -> Result<Self, PcCpuPopulationFault> {
        let full = Self::try_from(layout)?;
        let mut present = CpuPopulation::default();
        for processor in processors {
            let slot = CpuSlot::from_index(processor.index())
                .filter(|slot| slot.index() < full.slot_count())
                .ok_or(PcCpuPopulationFault::OccupiedSlotOutsideLayout { processor })?;
            present.occupy(slot);
        }
        if !present.contains(CpuSlot::BOOTSTRAP) {
            return Err(PcCpuPopulationFault::MissingBootstrap);
        }
        if present.count() == full.slot_count() {
            Ok(full)
        } else {
            Ok(Self::Reserved(PcReservedCpuTopology { layout, present }))
        }
    }

    fn from_params(params: &BxParams) -> Option<Self> {
        let layout = params.cpu_topology();
        let full = Self::from_native(layout)?;
        match params.reserved_population() {
            Some(present) => Some(Self::Reserved(PcReservedCpuTopology { layout, present })),
            None => Some(full),
        }
    }

    fn from_native(topology: CpuTopology) -> Option<Self> {
        let model = qemu64_cpu_model();
        let count = topology.checked_cpu_count(model.topology_limits()).ok()?;
        if !model
            .initial_apic_id(topology, count - 1)
            .is_xapic_unicast()
        {
            return None;
        }
        let qualified = match (
            topology.n_processors(),
            topology.n_cores(),
            topology.n_threads(),
        ) {
            (1, 1, 1) => Self::Single,
            (2, 1, 1) => Self::TwoSockets,
            (1, 2, 1) => Self::TwoCores,
            (1, 1, 2) => Self::TwoThreads,
            _ => Self::Fixed(PcFixedCpuTopology(topology)),
        };
        Some(qualified)
    }

    /// The configured socket, core and thread layout, including empty slots.
    pub const fn as_native(self) -> CpuTopology {
        match self {
            Self::Single => CpuTopology::new_unchecked(1, 1, 1),
            Self::TwoSockets => CpuTopology::new_unchecked(2, 1, 1),
            Self::TwoCores => CpuTopology::new_unchecked(1, 2, 1),
            Self::TwoThreads => CpuTopology::new_unchecked(1, 1, 2),
            Self::Fixed(topology) => topology.0,
            Self::Reserved(topology) => topology.layout,
        }
    }

    #[cfg(feature = "alloc")]
    pub(crate) const fn reserved_population(self) -> Option<CpuPopulation> {
        match self {
            Self::Reserved(topology) => Some(topology.present),
            _ => None,
        }
    }

    /// Number of present processors with CPU and local APIC records.
    pub const fn processor_count(self) -> usize {
        match self {
            Self::Reserved(topology) => topology.present.count(),
            _ => self.slot_count(),
        }
    }

    /// Number of configured ACPI CPU slots, including empty ones.
    pub const fn slot_count(self) -> usize {
        self.as_native().cpu_count() as usize
    }

    /// Inventory entries needed to inspect this checkpoint profile in place.
    pub const fn checkpoint_section_capacity(self) -> usize {
        pc_section_capacity(self.processor_count())
    }

    /// Whether this QEMU processor slot is occupied at the checkpoint boundary.
    pub fn is_occupied(self, processor: PcProcessor) -> bool {
        let index = processor.index();
        match self {
            Self::Reserved(topology) => {
                CpuSlot::from_index(index).is_some_and(|slot| topology.present.contains(slot))
            }
            _ => index < self.slot_count(),
        }
    }

    /// Occupied QEMU slots in socket, core and thread order.
    pub fn occupied_processors(self) -> impl Iterator<Item = PcProcessor> {
        (0..self.slot_count())
            .filter_map(PcProcessor::from_index)
            .filter(move |&processor| self.is_occupied(processor))
    }

    fn slot_apic_id(self, slot: u32) -> ApicId {
        qemu64_cpu_model().initial_apic_id(self.as_native(), slot)
    }

    fn application_processors(self) -> impl Iterator<Item = PcProcessor> {
        self.occupied_processors().skip(1)
    }
}

/// A QEMU CPU slot. It identifies CPU and CPU-common records by instance ID.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[repr(transparent)]
pub struct PcProcessor(u8);

#[allow(non_upper_case_globals)]
impl PcProcessor {
    /// Application processor with CPU record instance 1.
    pub const Application: Self = Self(1);
    /// Application processor with CPU record instance 2.
    pub const Application2: Self = Self(2);
    /// Application processor with CPU record instance 3.
    pub const Application3: Self = Self(3);
    /// Bootstrap processor with CPU record instance 0.
    pub const Bootstrap: Self = Self(0);

    pub const fn from_index(index: usize) -> Option<Self> {
        if index < MAX_PC_PROCESSORS {
            Some(Self(index as u8))
        } else {
            None
        }
    }

    pub const fn index(self) -> usize {
        self.0 as usize
    }

    fn missing_section(self, section: PcRequiredSection) -> PcStateFault {
        match self {
            Self::Bootstrap => PcStateFault::MissingRequiredSection(section),
            Self::Application => PcStateFault::MissingApplicationProcessorSection(section),
            processor => PcStateFault::MissingProcessorSection { processor, section },
        }
    }
}

/// Decode a complete stock i440FX checkpoint stream, including its optional
/// QEMU VM description. The input must be bounded to the saved VMState bytes.
pub const fn pc_checkpoint_decode_options() -> DecodeOptions {
    DecodeOptions::new(MachineProfile::PcI440FxV11_2)
        .with_optional_description_limit(ByteCount::new(16 << 20))
        .with_required_end()
}

/// Decoded device state and the point reached by PC checkpoint inspection.
#[derive(Debug)]
pub struct PcCheckpointInspection {
    pub sections: PcCheckpointSections,
    pub status: PcCheckpointInspectionStatus,
}

/// Distinguishes a verified stream from a checkpoint inspected up to an
/// unsupported device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcCheckpointInspectionStatus {
    /// The reader reached the end and verified all required PC sections.
    Complete,
    /// The reader verified the preceding sections and stopped at this header.
    StoppedAtUnsupportedSection(DeviceSection),
}

/// Inspect the saved VMState bytes for a single-CPU `pc-i440fx-11.2` machine.
/// Supply at least one 4 KiB RAM page of scratch space. An unknown device
/// returns the decoded state up to its header. Errors while reading or
/// validating sections that the reader reaches are returned separately.
///
/// Use [`decode_checkpoint`] with [`pc_checkpoint_decode_options`] and a
/// custom sink to receive RAM pages or inspect the section inventory.
pub fn inspect_pc_checkpoint<R: SnapRead>(
    source: R,
    scratch: &mut [u8],
) -> Result<PcCheckpointInspection, SnapError<DecodeFault<PcStateFault>, R::Error>> {
    inspect_pc_checkpoint_with_cpu_topology(source, scratch, PcCpuTopology::Single)
}

/// Inspect the stream using the CPU topology configured on the source machine.
/// Supply at least one 4 KiB RAM page of scratch space. QEMU stores neither
/// the ACPI slot count nor the socket and core layout in this VMState record.
/// Without allocation, this convenience function uses fixed-capacity stack
/// storage. Use [`inspect_pc_checkpoint_into`] on hosts with a constrained stack.
pub fn inspect_pc_checkpoint_with_cpu_topology<R: SnapRead>(
    source: R,
    scratch: &mut [u8],
    topology: PcCpuTopology,
) -> Result<PcCheckpointInspection, SnapError<DecodeFault<PcStateFault>, R::Error>> {
    #[cfg(feature = "alloc")]
    let mut inventory = alloc::vec![None; topology.checkpoint_section_capacity()];
    #[cfg(not(feature = "alloc"))]
    let mut inventory = [None; pc_section_capacity(MAX_PC_PROCESSORS)];
    let mut sections = PcCheckpointSections::with_cpu_topology(topology);
    let status = inspect_pc_checkpoint_into(source, scratch, &mut inventory, &mut sections)?;
    Ok(PcCheckpointInspection { sections, status })
}

/// Inspect into empty, caller-owned records and section inventory. Initialize
/// the records with [`PcCheckpointSections::empty`] and set their source
/// topology before inspection. Pass at least one 4 KiB RAM page of scratch
/// and [`PcCpuTopology::checkpoint_section_capacity`] inventory slots.
/// The decoded records stay in place when inspection stops or returns an error.
pub fn inspect_pc_checkpoint_into<R: SnapRead>(
    source: R,
    scratch: &mut [u8],
    inventory: &mut [Option<DeviceSection>],
    sections: &mut PcCheckpointSections,
) -> Result<PcCheckpointInspectionStatus, SnapError<DecodeFault<PcStateFault>, R::Error>> {
    match decode_checkpoint(
        source,
        pc_checkpoint_decode_options(),
        scratch,
        inventory,
        sections,
    ) {
        Ok(_) => Ok(PcCheckpointInspectionStatus::Complete),
        Err(SnapError::Rejected(DecodeFault::Destination(PcStateFault::UnsupportedSection {
            section,
        }))) => Ok(PcCheckpointInspectionStatus::StoppedAtUnsupportedSection(
            section,
        )),
        Err(error) => Err(error),
    }
}

/// Select the CPUID and ISA reference model for `qemu64` processors
/// exposed by QEMU 11.2 TCG on `pc-i440fx-11.2`. Complete PC
/// checkpoint continuation also requires the machine-check MSRs, firmware,
/// memory map, device state and clock configuration.
pub const fn qemu64_cpu_model() -> crate::cpu::CpuModel {
    crate::cpu::CpuModel::qemu64()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcStateFault {
    Framing(FramingFault),
    UnqualifiedMachine,
    MissingRequiredSection(PcRequiredSection),
    UnsupportedSection {
        section: DeviceSection,
    },
    MissingOutputSection {
        section: DeviceSection,
    },
    OutputControllerMismatch {
        section: DeviceSection,
    },
    SectionInstance {
        section: DeviceSection,
    },
    SectionVersion {
        section: DeviceSection,
        expected: MigrationSectionVersion,
    },
    DuplicateSection {
        section: DeviceSection,
    },
    MissingApplicationProcessorSection(PcRequiredSection),
    MissingProcessorSection {
        processor: PcProcessor,
        section: PcRequiredSection,
    },
    CpuHotplugSlotGap,
    CpuHotplugLayout {
        expected: PcCpuTopology,
    },
    UnsupportedSubsection {
        subsection: DeviceSubsection,
    },
    SubsectionVersion {
        subsection: DeviceSubsection,
    },
    DuplicateSubsection {
        subsection: DeviceSubsection,
    },
    FloatingPointRegisterFormat {
        found: u16,
    },
    VapicMode {
        found: u32,
    },
    PciDeviceVersion {
        found: MigrationSectionVersion,
    },
    PciDeviceIdentity {
        vendor: u16,
        device: u16,
    },
    PciInterruptLevel {
        pin: u8,
        found: u32,
    },
    PciBusInterruptCount {
        found: i32,
    },
    DmaAddressShift {
        controller: DmaController,
        found: i32,
    },
    DmaByteFlipFlop {
        controller: DmaController,
        found: u8,
    },
    Fdc(FdcFault),
    VmMouse(VmMouseFault),
    Serial(PcSerialFault),
    GlobalState(GlobalStateFault),
    RtcIndex {
        found: u8,
    },
    RtcDeadline {
        timer: RtcTimer,
        found: i64,
    },
    Ide(IdeFault),
    Pit(PitFault),
    MissingPmSubsection(PmSubsection),
    PmTimerDeadline {
        found: i64,
    },
    SmbusEepromAddress {
        section: DeviceSection,
        address: I2cAddress,
    },
    HpetComparatorCount {
        found: u8,
    },
    HpetComparatorNumber {
        expected: u8,
        found: u8,
    },
    HpetDeadline {
        comparator: u8,
        found: i64,
    },
}

impl fmt::Display for PcStateFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "PC QEMU VMState: {self:?}")
    }
}

impl core::error::Error for PcStateFault {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Framing(fault) => Some(fault),
            Self::GlobalState(fault) => Some(fault),
            Self::Serial(fault) => Some(fault),
            _ => None,
        }
    }
}

pub type PcStateResult<T, E = core::convert::Infallible> = Result<T, SnapError<PcStateFault, E>>;

/// Mandatory records for an inspected QEMU PC stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcRequiredSection {
    Cpu,
    CpuCommon,
    LocalApic,
    Timer,
    I440Fx,
    PciHost,
    PciBus,
    Piix3,
    FwCfg,
    Dma(DmaController),
    Fdc,
    Rtc,
    Ide,
    I2c,
    PiixPm,
    Pic(PicController),
    IoApic,
    Hpet,
    Pit,
    PcSpeaker,
    Ps2Keyboard,
    Ps2Mouse,
    Pckbd,
    Port92,
}

/// Decoded records for inspecting a QEMU PC checkpoint. Inspection leaves
/// RAM staging and device installation to the caller.
#[derive(Debug)]
pub struct PcCheckpointSections {
    /// The configured layout. With no explicit layout, an application record implies two sockets.
    pub topology: Option<PcCpuTopology>,
    pub local_apic: Option<LocalApicState>,
    pub timers: Option<TimerState>,
    pub cpu_common: Option<CpuCommonState>,
    pub cpu: Option<X86CpuState>,
    /// Processor instance 1.
    pub application_processor: Option<PcProcessorSections>,
    /// Records for occupied processor slots starting at slot 2.
    /// Use [`Self::application_records`] to look up a slot.
    pub additional_application_processors: PcAdditionalProcessorRecords,
    pub vapic: Option<VapicState>,
    pub i440fx: Option<I440FxState>,
    pub pci_host: Option<PciHostState>,
    pub pci_bus: Option<PciBusState>,
    pub fw_cfg: Option<FwCfgState>,
    /// Eight-bit and sixteen-bit ISA controllers, in stream instance order.
    pub dma: [Option<DmaState>; 2],
    pub fdc: Option<FdcState>,
    pub rtc: Option<RtcState>,
    pub ide: Option<PiixIdeState>,
    pub i2c: Option<I2cBusState>,
    pub pm: Option<PiixPmState>,
    pub smbus_eeprom: [Option<SmbusEepromState>; SMBUS_EEPROM_SLOTS],
    pub piix3: Option<Piix3State>,
    pub pic: [Option<PicState>; 2],
    pub ioapic: Option<IoApicState>,
    pub hpet: Option<HpetState>,
    pub pit: Option<PitState>,
    pub pc_speaker: Option<PcSpeakerState>,
    pub ps2_keyboard: Option<Ps2KeyboardState>,
    pub ps2_mouse: Option<Ps2MouseState>,
    pub pckbd: Option<PckbdState>,
    pub port92: Option<Port92State>,
    pub serial: Option<PcSerialState>,
    pub vmmouse: Option<VmMouseState>,
    pub acpi_build: Option<AcpiBuildState>,
    pub global_state: Option<GlobalStateRecord>,
}

/// The three VMState records for an additional processor.
#[derive(Debug, Default)]
pub struct PcProcessorSections {
    pub local_apic: Option<LocalApicState>,
    pub cpu_common: Option<CpuCommonState>,
    pub cpu: Option<X86CpuState>,
}

/// Storage for the application processor records after slot 1.
#[derive(Debug)]
pub struct PcAdditionalProcessorRecords(
    #[cfg(feature = "alloc")] alloc::collections::BTreeMap<PcProcessor, PcProcessorSections>,
    #[cfg(not(feature = "alloc"))] [Option<PcProcessorSections>; EXTRA_APPLICATION_PROCESSORS],
);

impl Default for PcAdditionalProcessorRecords {
    fn default() -> Self {
        Self::empty()
    }
}

impl PcAdditionalProcessorRecords {
    const fn empty() -> Self {
        #[cfg(feature = "alloc")]
        {
            Self(alloc::collections::BTreeMap::new())
        }
        #[cfg(not(feature = "alloc"))]
        {
            Self([const { None }; EXTRA_APPLICATION_PROCESSORS])
        }
    }

    fn get(&self, processor: PcProcessor) -> Option<&PcProcessorSections> {
        #[cfg(feature = "alloc")]
        {
            self.0.get(&processor)
        }
        #[cfg(not(feature = "alloc"))]
        self.0.get(processor.index().checked_sub(2)?)?.as_ref()
    }

    fn get_mut(&mut self, processor: PcProcessor) -> Option<&mut PcProcessorSections> {
        #[cfg(feature = "alloc")]
        {
            self.0.get_mut(&processor)
        }
        #[cfg(not(feature = "alloc"))]
        self.0.get_mut(processor.index().checked_sub(2)?)?.as_mut()
    }

    fn or_default(&mut self, processor: PcProcessor) -> Option<&mut PcProcessorSections> {
        #[cfg(feature = "alloc")]
        {
            Some(self.0.entry(processor).or_default())
        }
        #[cfg(not(feature = "alloc"))]
        Some(
            self.0
                .get_mut(processor.index().checked_sub(2)?)?
                .get_or_insert_with(PcProcessorSections::default),
        )
    }
}

impl Default for PcCheckpointSections {
    fn default() -> Self {
        Self::empty()
    }
}

impl PcCheckpointSections {
    /// Empty records suitable for static or caller-managed storage.
    pub const fn empty() -> Self {
        Self {
            topology: None,
            local_apic: None,
            timers: None,
            cpu_common: None,
            cpu: None,
            application_processor: None,
            additional_application_processors: PcAdditionalProcessorRecords::empty(),
            vapic: None,
            i440fx: None,
            pci_host: None,
            pci_bus: None,
            fw_cfg: None,
            dma: [None, None],
            fdc: None,
            rtc: None,
            ide: None,
            i2c: None,
            pm: None,
            smbus_eeprom: [const { None }; SMBUS_EEPROM_SLOTS],
            piix3: None,
            pic: [None, None],
            ioapic: None,
            hpet: None,
            pit: None,
            pc_speaker: None,
            ps2_keyboard: None,
            ps2_mouse: None,
            pckbd: None,
            port92: None,
            serial: None,
            vmmouse: None,
            acpi_build: None,
            global_state: None,
        }
    }

    /// Prepare an empty decoder for the machine's configured processors.
    pub fn with_cpu_topology(topology: PcCpuTopology) -> Self {
        Self {
            topology: Some(topology),
            application_processor: topology
                .is_occupied(PcProcessor::Application)
                .then(PcProcessorSections::default),
            ..Self::empty()
        }
    }

    pub const fn cpu_topology(&self) -> PcCpuTopology {
        match self.topology {
            Some(topology) => topology,
            None if self.application_processor.is_some() => PcCpuTopology::TwoSockets,
            None => PcCpuTopology::Single,
        }
    }

    /// The decoded records for an application processor. The bootstrap CPU
    /// records are available in `cpu`, `cpu_common`, and `local_apic`.
    pub fn application_records(&self, processor: PcProcessor) -> Option<&PcProcessorSections> {
        match processor {
            PcProcessor::Bootstrap => None,
            PcProcessor::Application => self.application_processor.as_ref(),
            processor => self.additional_application_processors.get(processor),
        }
    }

    /// Edit the decoded records for an application processor by QEMU slot ID.
    pub fn application_records_mut(
        &mut self,
        processor: PcProcessor,
    ) -> Option<&mut PcProcessorSections> {
        match processor {
            PcProcessor::Bootstrap => None,
            PcProcessor::Application => self.application_processor.as_mut(),
            processor => self.additional_application_processors.get_mut(processor),
        }
    }

    fn application_records_or_default(
        &mut self,
        processor: PcProcessor,
    ) -> Option<&mut PcProcessorSections> {
        match processor {
            PcProcessor::Bootstrap => None,
            PcProcessor::Application => Some(
                self.application_processor
                    .get_or_insert_with(PcProcessorSections::default),
            ),
            processor => self.additional_application_processors.or_default(processor),
        }
    }

    fn application_instance(&self, section: &DeviceSection) -> Option<PcProcessor> {
        let topology = self.cpu_topology();
        let instance = section.instance().wire();
        match section.name().as_bytes() {
            // QEMU registers LAPIC instances by the original APIC address,
            // and CPU and cpu_common instances by the configured CPU slot.
            b"apic" => topology.application_processors().find(|processor| {
                topology.slot_apic_id(processor.index() as u32).bits() == instance
            }),
            b"cpu" | b"cpu_common" => PcProcessor::from_index(instance as usize)
                .filter(|cpu| *cpu != PcProcessor::Bootstrap && topology.is_occupied(*cpu)),
            _ => None,
        }
    }

    /// Write a device body for the shared QEMU checkpoint encoder. A restored
    /// IDE body can reference a PIO buffer in its original input stream.
    /// `read_ide_buffer` must read from that same position origin.
    pub fn write_section<W: SnapWrite>(
        &self,
        section: &DeviceSection,
        target: &mut W,
        mut read_ide_buffer: impl FnMut(
            rusty_box_core::snap::StreamOffset,
            &mut [u8],
        ) -> rusty_box_core::snap::StreamResult<W::Error>,
    ) -> PcStateResult<(), W::Error> {
        self.write_section_with_ide_sources(section, target, |_, offset, bytes| {
            read_ide_buffer(offset, bytes)
        })
    }

    fn write_section_with_ide_sources<W: SnapWrite>(
        &self,
        section: &DeviceSection,
        target: &mut W,
        read_ide_buffer: impl FnMut(
            crate::emulator::AtaSlot,
            rusty_box_core::snap::StreamOffset,
            &mut [u8],
        ) -> rusty_box_core::snap::StreamResult<W::Error>,
    ) -> PcStateResult<(), W::Error> {
        let missing =
            || SnapError::Rejected(PcStateFault::MissingOutputSection { section: *section });
        macro_rules! write_record {
            ($field:ident, $version:literal) => {{
                check_section(section, $version, false)?;
                self.$field
                    .as_ref()
                    .ok_or_else(missing)?
                    .write_body(target)?;
            }};
        }
        if let Some(processor) = self.application_instance(section) {
            macro_rules! write_processor_record {
                ($field:ident, $version:literal) => {{
                    check_version(section, $version, false)?;
                    self.application_records(processor)
                        .ok_or_else(missing)?
                        .$field
                        .as_ref()
                        .ok_or_else(missing)?
                        .write_body(target)?;
                    return Ok(());
                }};
            }
            match section.name().as_bytes() {
                b"apic" => write_processor_record!(local_apic, 3),
                b"cpu_common" => write_processor_record!(cpu_common, 1),
                b"cpu" => write_processor_record!(cpu, 12),
                _ => {}
            }
        }

        match section.name().as_bytes() {
            b"apic" => write_record!(local_apic, 3),
            b"timer" => write_record!(timers, 2),
            b"cpu_common" => write_record!(cpu_common, 1),
            b"cpu" => write_record!(cpu, 12),
            b"kvm-tpr-opt" => write_record!(vapic, 1),
            b"0000:00:00.0/I440FX" => write_record!(i440fx, 3),
            b"PCIHost" => write_record!(pci_host, 1),
            b"PCIBUS" => write_record!(pci_bus, 1),
            b"fw_cfg" => write_record!(fw_cfg, 2),
            b"fdc" => write_record!(fdc, 2),
            b"mc146818rtc" => write_record!(rtc, 3),
            b"i2c_bus" => write_record!(i2c, 1),
            b"smbus-eeprom" => {
                let slot = smbus_eeprom_slot(section)?;
                check_version(section, 1, false)?;
                let state = self.smbus_eeprom[slot].as_ref().ok_or_else(missing)?;
                state.validate_section(section, slot)?;
                state.write_body(target)?;
            }
            b"0000:00:01.3/piix4_pm" => {
                check_section(section, 3, false)?;
                let state = self.pm.as_ref().ok_or_else(missing)?;
                let expected = self.cpu_topology();
                if !state.cpu_hotplug.matches_topology(expected) {
                    return Err(SnapError::Rejected(PcStateFault::CpuHotplugLayout {
                        expected,
                    }));
                }
                state.write_body(target)?;
            }
            b"0000:00:01.0/PIIX3" => write_record!(piix3, 3),
            b"ioapic" => write_record!(ioapic, 3),
            b"hpet" => write_record!(hpet, 2),
            b"i8254" => write_record!(pit, 3),
            b"pcspk" => write_record!(pc_speaker, 1),
            b"ps2kbd" => write_record!(ps2_keyboard, 3),
            b"ps2mouse" => write_record!(ps2_mouse, 2),
            b"pckbd" => write_record!(pckbd, 3),
            b"port92" => write_record!(port92, 1),
            b"vmmouse" => write_record!(vmmouse, 0),
            b"acpi_build" => write_record!(acpi_build, 1),
            b"globalstate" => write_record!(global_state, 1),
            b"serial" => {
                let record = self.serial.as_ref().ok_or_else(missing)?;
                check_section(section, record.version().wire(), false)?;
                record.write_body(target)?;
            }
            b"0000:00:01.1/ide" => {
                check_section(section, 3, false)?;
                self.ide
                    .as_ref()
                    .ok_or_else(missing)?
                    .write_body_with_sources(target, read_ide_buffer)?;
            }
            b"dma" => {
                let controller = dma_controller(section)?;
                check_version(section, 1, false)?;
                let record = self.dma[controller.index()].as_ref().ok_or_else(missing)?;
                if record.controller != controller {
                    return Err(SnapError::Rejected(
                        PcStateFault::OutputControllerMismatch { section: *section },
                    ));
                }
                record.write_body(target)?;
            }
            b"i8259" => {
                let (controller, index) = pic_controller(section)?;
                check_version(section, 1, false)?;
                let record = self.pic[index].as_ref().ok_or_else(missing)?;
                if record.controller() != controller {
                    return Err(SnapError::Rejected(
                        PcStateFault::OutputControllerMismatch { section: *section },
                    ));
                }
                record.write_body(target)?;
            }
            _ => {
                return Err(SnapError::Rejected(PcStateFault::UnsupportedSection {
                    section: *section,
                }));
            }
        }
        Ok(())
    }

    /// Decode one supported full record. The enclosing stream reader must
    /// verify the corresponding footer after this call.
    pub fn read_section<R: SnapRead>(
        &mut self,
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> PcStateResult<(), R::Error> {
        use wire::Wire;

        if let Some(processor) = self.application_instance(section) {
            macro_rules! read_processor_record {
                ($field:ident, $body:ty, $version:literal) => {{
                    let exists = self
                        .application_records(processor)
                        .is_some_and(|processor| processor.$field.is_some());
                    check_version(section, $version, exists)?;
                    let record = <$body>::read(source)?;
                    let slot = self.application_records_or_default(processor).ok_or(
                        SnapError::Rejected(PcStateFault::SectionInstance { section: *section }),
                    )?;
                    slot.$field = Some(record);
                    return Ok(());
                }};
            }
            match section.name().as_bytes() {
                b"apic" => read_processor_record!(local_apic, LocalApicState, 3),
                b"cpu_common" => read_processor_record!(cpu_common, CpuCommonState, 1),
                b"cpu" => read_processor_record!(cpu, X86CpuState, 12),
                _ => {}
            }
        }
        match section.name().as_bytes() {
            b"apic" => {
                check_section(section, 3, self.local_apic.is_some())?;
                self.local_apic = Some(LocalApicState::read(source)?);
            }
            b"timer" => {
                check_section(section, 2, self.timers.is_some())?;
                let timers = TimerState::read(source)?;
                if let Some(subsection) = read_subsection(source, b"timer")? {
                    return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                        subsection,
                    }));
                }
                self.timers = Some(timers);
            }
            b"cpu_common" => {
                check_section(section, 1, self.cpu_common.is_some())?;
                self.cpu_common = Some(CpuCommonState::read(source)?);
            }
            b"cpu" => {
                check_section(section, 12, self.cpu.is_some())?;
                self.cpu = Some(X86CpuState::read(source)?);
            }
            b"kvm-tpr-opt" => {
                check_section(section, 1, self.vapic.is_some())?;
                self.vapic = Some(VapicState::read(source)?);
            }
            b"0000:00:00.0/I440FX" => {
                check_section(section, 3, self.i440fx.is_some())?;
                self.i440fx = Some(I440FxState::read(source)?);
            }
            b"PCIHost" => {
                check_section(section, 1, self.pci_host.is_some())?;
                self.pci_host = Some(PciHostState::read(source)?);
            }
            b"PCIBUS" => {
                check_section(section, 1, self.pci_bus.is_some())?;
                self.pci_bus = Some(PciBusState::read(source)?);
            }
            b"fw_cfg" => {
                check_section(section, 2, self.fw_cfg.is_some())?;
                self.fw_cfg = Some(FwCfgState::read(source)?);
            }
            b"dma" => {
                let controller = dma_controller(section)?;
                let slot = &mut self.dma[controller.index()];
                check_version(section, 1, slot.is_some())?;
                *slot = Some(DmaState::read(source, controller)?);
            }
            b"fdc" => {
                check_section(section, 2, self.fdc.is_some())?;
                self.fdc = Some(FdcState::read(source)?);
            }
            b"mc146818rtc" => {
                check_section(section, 3, self.rtc.is_some())?;
                self.rtc = Some(RtcState::read(source)?);
            }
            b"0000:00:01.1/ide" => {
                check_section(section, 3, self.ide.is_some())?;
                self.ide = Some(PiixIdeState::read(source)?);
            }
            b"i2c_bus" => {
                check_section(section, 1, self.i2c.is_some())?;
                self.i2c = Some(I2cBusState::read(source)?);
            }
            b"smbus-eeprom" => {
                let slot = smbus_eeprom_slot(section)?;
                check_version(section, 1, self.smbus_eeprom[slot].is_some())?;
                self.smbus_eeprom[slot] = Some(SmbusEepromState::read_body(section, slot, source)?);
            }
            b"0000:00:01.3/piix4_pm" => {
                check_section(section, 3, self.pm.is_some())?;
                self.pm = Some(PiixPmState::read(source, self.cpu_topology())?);
            }
            b"0000:00:01.0/PIIX3" => {
                check_section(section, 3, self.piix3.is_some())?;
                self.piix3 = Some(Piix3State::read(source)?);
            }
            b"i8259" => {
                let (controller, index) = pic_controller(section)?;
                let slot = &mut self.pic[index];
                check_version(section, 1, slot.is_some())?;
                *slot = Some(PicState::read(source, controller)?);
            }
            b"ioapic" => {
                check_section(section, 3, self.ioapic.is_some())?;
                self.ioapic = Some(IoApicState::read(source)?);
            }
            b"hpet" => {
                check_section(section, 2, self.hpet.is_some())?;
                self.hpet = Some(HpetState::read(source)?);
            }
            b"i8254" => {
                check_section(section, 3, self.pit.is_some())?;
                self.pit = Some(PitState::read(source)?);
            }
            b"pcspk" => {
                check_section(section, 1, self.pc_speaker.is_some())?;
                self.pc_speaker = Some(PcSpeakerState::read(source)?);
            }
            b"ps2kbd" => {
                check_section(section, 3, self.ps2_keyboard.is_some())?;
                self.ps2_keyboard = Some(Ps2KeyboardState::read(source)?);
            }
            b"ps2mouse" => {
                check_section(section, 2, self.ps2_mouse.is_some())?;
                self.ps2_mouse = Some(Ps2MouseState::read(source)?);
            }
            b"pckbd" => {
                check_section(section, 3, self.pckbd.is_some())?;
                self.pckbd = Some(PckbdState::read(source)?);
            }
            b"port92" => {
                check_section(section, 1, self.port92.is_some())?;
                self.port92 = Some(Port92State::read(source)?);
            }
            b"serial" => {
                if self.serial.is_some() {
                    return Err(SnapError::Rejected(PcStateFault::DuplicateSection {
                        section: *section,
                    }));
                }
                self.serial = Some(PcSerialState::read(section, source)?);
            }
            b"vmmouse" => {
                check_section(section, 0, self.vmmouse.is_some())?;
                self.vmmouse = Some(VmMouseState::read(source)?);
            }
            b"acpi_build" => {
                check_section(section, 1, self.acpi_build.is_some())?;
                self.acpi_build = Some(AcpiBuildState::read(source)?);
            }
            b"globalstate" => {
                check_section(section, 1, self.global_state.is_some())?;
                self.global_state = Some(GlobalStateRecord::read(section, source)?);
            }
            _ => {
                return Err(SnapError::Rejected(PcStateFault::UnsupportedSection {
                    section: *section,
                }));
            }
        }
        Ok(())
    }
}

fn smbus_eeprom_slot<E>(section: &DeviceSection) -> PcStateResult<usize, E> {
    let slot = section.instance().wire() as usize;
    if slot >= SMBUS_EEPROM_SLOTS {
        return Err(SnapError::Rejected(PcStateFault::SectionInstance {
            section: *section,
        }));
    }
    Ok(slot)
}

fn dma_controller<E>(section: &DeviceSection) -> PcStateResult<DmaController, E> {
    match section.instance().wire() {
        0 => Ok(DmaController::EightBit),
        1 => Ok(DmaController::SixteenBit),
        _ => Err(SnapError::Rejected(PcStateFault::SectionInstance {
            section: *section,
        })),
    }
}

fn pic_controller<E>(section: &DeviceSection) -> PcStateResult<(PicController, usize), E> {
    match section.instance().wire() {
        0 => Ok((PicController::Master, 0)),
        1 => Ok((PicController::Slave, 1)),
        _ => Err(SnapError::Rejected(PcStateFault::SectionInstance {
            section: *section,
        })),
    }
}

impl CheckpointSink for PcCheckpointSections {
    type Fault = PcStateFault;

    fn ram_block(&mut self, _block: RamBlock) -> Result<(), Self::Fault> {
        Ok(())
    }

    fn ram_page(&mut self, _page: RamPage<'_>) -> Result<(), Self::Fault> {
        Ok(())
    }

    fn complete_section<R: SnapRead>(
        &mut self,
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> PcStateResult<(), R::Error> {
        self.read_section(section, source)
    }

    fn finish(&mut self, _inventory: &CheckpointInventory<'_>) -> Result<(), Self::Fault> {
        for (present, section) in [
            (self.cpu.is_some(), PcRequiredSection::Cpu),
            (self.cpu_common.is_some(), PcRequiredSection::CpuCommon),
            (self.local_apic.is_some(), PcRequiredSection::LocalApic),
            (self.timers.is_some(), PcRequiredSection::Timer),
        ] {
            if !present {
                return Err(PcStateFault::MissingRequiredSection(section));
            }
        }
        for processor in self.cpu_topology().application_processors() {
            let records = self
                .application_records(processor)
                .ok_or_else(|| processor.missing_section(PcRequiredSection::Cpu))?;
            for (present, section) in [
                (records.cpu.is_some(), PcRequiredSection::Cpu),
                (records.cpu_common.is_some(), PcRequiredSection::CpuCommon),
                (records.local_apic.is_some(), PcRequiredSection::LocalApic),
            ] {
                if !present {
                    return Err(processor.missing_section(section));
                }
            }
        }
        Ok(())
    }
}

fn check_section<E>(section: &DeviceSection, version: u32, exists: bool) -> PcStateResult<(), E> {
    if section.instance().wire() != 0 {
        return Err(SnapError::Rejected(PcStateFault::SectionInstance {
            section: *section,
        }));
    }
    check_version(section, version, exists)
}

fn check_version<E>(section: &DeviceSection, version: u32, exists: bool) -> PcStateResult<(), E> {
    let expected = MigrationSectionVersion::from_wire(version);
    if section.version() != expected {
        return Err(SnapError::Rejected(PcStateFault::SectionVersion {
            section: *section,
            expected,
        }));
    }
    if exists {
        return Err(SnapError::Rejected(PcStateFault::DuplicateSection {
            section: *section,
        }));
    }
    Ok(())
}

fn read_subsection<R: SnapRead>(
    source: &mut SectionReader<R>,
    parent: &[u8],
) -> PcStateResult<Option<DeviceSubsection>, R::Error> {
    source
        .read_subsection(parent)
        .map_err(|error| error.map_fault(PcStateFault::Framing))
}

fn check_subsection<E>(subsection: DeviceSubsection, version: u32) -> PcStateResult<(), E> {
    if subsection.version().wire() != version {
        return Err(SnapError::Rejected(PcStateFault::SubsectionVersion {
            subsection,
        }));
    }
    Ok(())
}

fn write_subsection<W: SnapWrite, V: wire::Wire>(
    target: &mut W,
    name: &[u8],
    version: u32,
    value: &V,
) -> PcStateResult<(), W::Error> {
    let id = MigrationSectionVersion::from_wire(version);
    let subsection = DeviceSubsection::new(name, id)
        .map_err(|fault| SnapError::Rejected(PcStateFault::Framing(fault)))?;
    subsection.write(target)?;
    value.write(target)?;
    Ok(())
}
