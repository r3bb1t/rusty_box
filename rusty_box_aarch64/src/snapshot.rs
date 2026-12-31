//! Validation failures for native AArch64 snapshots.

use core::convert::Infallible;
use core::fmt;

use rusty_box_bximage::checkpoint::CheckpointFault;
use rusty_box_core::snap::{EncodedSnapshotVersion, SnapError};

pub type SnapResult<T = (), E = Infallible> = Result<T, SnapError<ArmSnapshotFault, E>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmSnapshotFault {
    Cpu(CpuSnapshotFault),
    El2(El2SnapshotFault),
    Flash(FlashSnapshotFault),
    GicV2(GicV2SnapshotFault),
    GicV2Virtual(GicV2VirtualSnapshotFault),
    GicV3(GicV3SnapshotFault),
    GicV3Its(GicV3ItsSnapshotFault),
    GicV3Lpi(GicV3LpiSnapshotFault),
    GicV3Virtual(GicV3VirtualSnapshotFault),
    Gpu(GpuSnapshotFault),
    ImplementationDefined(ImplementationDefinedSnapshotFault),
    InterruptMap(InterruptMapSnapshotFault),
    Machine(MachineSnapshotFault),
    Pmu(PmuSnapshotFault),
    Queue(QueueSnapshotFault),
    Rtc(RtcSnapshotFault),
    Sme(SmeSnapshotFault),
    Tlb(TlbSnapshotFault),
    Uart(UartSnapshotFault),
    Virtio(VirtioSnapshotFault),
}

impl fmt::Display for ArmSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cpu(source) => source.fmt(f),
            Self::El2(source) => source.fmt(f),
            Self::Flash(source) => source.fmt(f),
            Self::GicV2(source) => source.fmt(f),
            Self::GicV2Virtual(source) => source.fmt(f),
            Self::GicV3(source) => source.fmt(f),
            Self::GicV3Its(source) => source.fmt(f),
            Self::GicV3Lpi(source) => source.fmt(f),
            Self::GicV3Virtual(source) => source.fmt(f),
            Self::Gpu(source) => source.fmt(f),
            Self::ImplementationDefined(source) => source.fmt(f),
            Self::InterruptMap(source) => source.fmt(f),
            Self::Machine(source) => source.fmt(f),
            Self::Pmu(source) => source.fmt(f),
            Self::Queue(source) => source.fmt(f),
            Self::Rtc(source) => source.fmt(f),
            Self::Sme(source) => source.fmt(f),
            Self::Tlb(source) => source.fmt(f),
            Self::Uart(source) => source.fmt(f),
            Self::Virtio(source) => source.fmt(f),
        }
    }
}

impl core::error::Error for ArmSnapshotFault {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Cpu(source) => Some(source),
            Self::El2(source) => Some(source),
            Self::Flash(source) => Some(source),
            Self::GicV2(source) => Some(source),
            Self::GicV2Virtual(source) => Some(source),
            Self::GicV3(source) => Some(source),
            Self::GicV3Its(source) => Some(source),
            Self::GicV3Lpi(source) => Some(source),
            Self::GicV3Virtual(source) => Some(source),
            Self::Gpu(source) => Some(source),
            Self::ImplementationDefined(source) => Some(source),
            Self::InterruptMap(source) => Some(source),
            Self::Machine(source) => Some(source),
            Self::Pmu(source) => Some(source),
            Self::Queue(source) => Some(source),
            Self::Rtc(source) => Some(source),
            Self::Sme(source) => Some(source),
            Self::Tlb(source) => Some(source),
            Self::Uart(source) => Some(source),
            Self::Virtio(source) => Some(source),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuSnapshotFault {
    RMRELxBitOtherRRSet,
    DebugChannelDataRegisterWider32Bits,
    MDSCREL1RES0BitSet,
    DBGBCREL1RES0BitSet,
    WatchpointRegisterRES0BitSet,
    OSLSREL1BitOtherOSLKChanged,
    DebugRegisterBitSetNoWriteStores,
    ProcessorImplementingOtherFeatures,
    AnotherProcessor,
    ProcessorOtherBreakpointsOrWatchpoints,
    ProcessorStateNamesExceptionLevelOrModeCoreLacks,
    ProcessorStateNamesExceptionLevelProcessorLacks,
    ProcessorStateHoldsFieldFeatureProcessorLacks,
    HoldsBreakpointOrWatchpointProcessorDoesNotHave,
    HoldsAuxiliaryRegisterBitsProcessorCannotSet,
    HoldsSMERegisterBitsProcessorCannotSet,
    SSPSREL1HoldsBitsProcessorCannotSet,
    SCNTKCTLEL1HoldsBitsProcessorCannotSet,
    SDISREL1HoldsBitsProcessorCannotSet,
    SOSDLREL1HoldsBitsProcessorCannotSet,
    ExclusiveMonitorArmedWhatNoLoadExclusiveMarks,
    ProcessorActivityNamesWaitCoreLacks,
    ProcessorWaitsTimeoutProcessorWithoutFEATWFxT,
    SoftwareStepNamesNoKindInstructionStepped,
    ProcessorRetiredMoreInstructionsTicksPassed,
    ProcessorPCHistoryLongerItHolds,
    ProcessorPCHistoryLongerInstructionsItRetired,
}

impl fmt::Display for CpuSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RMRELxBitOtherRRSet => f.write_str("RMR_ELx with a bit other than RR set"),
            Self::DebugChannelDataRegisterWider32Bits => {
                f.write_str("debug channel data register wider than 32 bits")
            }
            Self::MDSCREL1RES0BitSet => f.write_str("MDSCR_EL1 with a RES0 bit set"),
            Self::DBGBCREL1RES0BitSet => f.write_str("DBGBCR_EL1 with a RES0 bit set"),
            Self::WatchpointRegisterRES0BitSet => {
                f.write_str("a watchpoint register with a RES0 bit set")
            }
            Self::OSLSREL1BitOtherOSLKChanged => {
                f.write_str("OSLSR_EL1 with a bit other than OSLK changed")
            }
            Self::DebugRegisterBitSetNoWriteStores => {
                f.write_str("a debug register with a bit set that no write stores")
            }
            Self::ProcessorImplementingOtherFeatures => {
                f.write_str("snapshot of a processor implementing other features")
            }
            Self::AnotherProcessor => f.write_str("snapshot of another processor"),
            Self::ProcessorOtherBreakpointsOrWatchpoints => {
                f.write_str("snapshot of a processor with other breakpoints or watchpoints")
            }
            Self::ProcessorStateNamesExceptionLevelOrModeCoreLacks => {
                f.write_str("processor state names an exception level or mode this core lacks")
            }
            Self::ProcessorStateNamesExceptionLevelProcessorLacks => {
                f.write_str("processor state names an exception level this processor lacks")
            }
            Self::ProcessorStateHoldsFieldFeatureProcessorLacks => {
                f.write_str("processor state holds a field of a feature this processor lacks")
            }
            Self::HoldsBreakpointOrWatchpointProcessorDoesNotHave => f.write_str(
                "snapshot holds a breakpoint or watchpoint this processor does not have",
            ),
            Self::HoldsAuxiliaryRegisterBitsProcessorCannotSet => {
                f.write_str("snapshot holds auxiliary register bits this processor cannot set")
            }
            Self::HoldsSMERegisterBitsProcessorCannotSet => {
                f.write_str("snapshot holds SME register bits this processor cannot set")
            }
            Self::SSPSREL1HoldsBitsProcessorCannotSet => {
                f.write_str("snapshot's SPSR_EL1 holds bits this processor cannot set")
            }
            Self::SCNTKCTLEL1HoldsBitsProcessorCannotSet => {
                f.write_str("snapshot's CNTKCTL_EL1 holds bits this processor cannot set")
            }
            Self::SDISREL1HoldsBitsProcessorCannotSet => {
                f.write_str("snapshot's DISR_EL1 holds bits this processor cannot set")
            }
            Self::SOSDLREL1HoldsBitsProcessorCannotSet => {
                f.write_str("snapshot's OSDLR_EL1 holds bits this processor cannot set")
            }
            Self::ExclusiveMonitorArmedWhatNoLoadExclusiveMarks => {
                f.write_str("exclusive monitor armed on what no load-exclusive marks")
            }
            Self::ProcessorActivityNamesWaitCoreLacks => {
                f.write_str("processor activity names a wait this core lacks")
            }
            Self::ProcessorWaitsTimeoutProcessorWithoutFEATWFxT => {
                f.write_str("processor waits with a timeout on a processor without FEAT_WFxT")
            }
            Self::SoftwareStepNamesNoKindInstructionStepped => {
                f.write_str("Software Step names no kind of instruction stepped")
            }
            Self::ProcessorRetiredMoreInstructionsTicksPassed => {
                f.write_str("processor retired more instructions than ticks passed")
            }
            Self::ProcessorPCHistoryLongerItHolds => {
                f.write_str("processor PC history is longer than it holds")
            }
            Self::ProcessorPCHistoryLongerInstructionsItRetired => {
                f.write_str("processor PC history is longer than the instructions it retired")
            }
        }
    }
}

impl core::error::Error for CpuSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum El2SnapshotFault {
    SEL2RegisterHoldsBitsProcessorCannotSet,
}

impl fmt::Display for El2SnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SEL2RegisterHoldsBitsProcessorCannotSet => {
                f.write_str("snapshot's EL2 register holds bits this processor cannot set")
            }
        }
    }
}

impl core::error::Error for El2SnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlashSnapshotFault {
    CFIFlashWriteCyclePastLastOneCommand,
    CFIFlashBufferedWriteNotAtWriteBlockBank,
}

impl fmt::Display for FlashSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CFIFlashWriteCyclePastLastOneCommand => {
                f.write_str("CFI flash write cycle is past the last one a command has")
            }
            Self::CFIFlashBufferedWriteNotAtWriteBlockBank => {
                f.write_str("CFI flash buffered write is not at a write block in the bank")
            }
        }
    }
}

impl core::error::Error for FlashSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GicV2SnapshotFault {
    QemuPpiModel,
    GICExtensionsTagOutRange,
    GICImageSVirtualizationExtensionsDifferFromBoardS,
    GICBinaryPointOutsideRegisterSRange,
    GICPriorityUnimplementedBit,
    GICActivePriorityPreemptionLevelDoesNotExist,
    GICStateInterruptDoesNotExist,
    GICSGIOrPPIConfigurationRegistersCannotHold,
    GICRunningPriorityDisagreesActivePriorities,
    GICSGIPendingFromProcessorDoesNotExist,
    GICSGISourceDisagreesPendingState,
    GICMaintenanceInterruptLineDisagreesVirtualInterface,
}

impl fmt::Display for GicV2SnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QemuPpiModel => f.write_str("native GIC snapshot cannot represent QEMU PPIs"),
            Self::GICExtensionsTagOutRange => f.write_str("GIC extensions tag out of range"),
            Self::GICImageSVirtualizationExtensionsDifferFromBoardS => {
                f.write_str("GIC image's Virtualization Extensions differ from the board's")
            }
            Self::GICBinaryPointOutsideRegisterSRange => {
                f.write_str("GIC binary point outside its register's range")
            }
            Self::GICPriorityUnimplementedBit => {
                f.write_str("GIC priority with an unimplemented bit")
            }
            Self::GICActivePriorityPreemptionLevelDoesNotExist => {
                f.write_str("GIC active priority of a preemption level that does not exist")
            }
            Self::GICStateInterruptDoesNotExist => {
                f.write_str("GIC state of an interrupt that does not exist")
            }
            Self::GICSGIOrPPIConfigurationRegistersCannotHold => {
                f.write_str("GIC SGI or PPI configuration its registers cannot hold")
            }
            Self::GICRunningPriorityDisagreesActivePriorities => {
                f.write_str("GIC running priority disagrees with its active priorities")
            }
            Self::GICSGIPendingFromProcessorDoesNotExist => {
                f.write_str("GIC SGI pending from a processor that does not exist")
            }
            Self::GICSGISourceDisagreesPendingState => {
                f.write_str("GIC SGI source disagrees with its pending state")
            }
            Self::GICMaintenanceInterruptLineDisagreesVirtualInterface => {
                f.write_str("GIC maintenance interrupt line disagrees with the virtual interface")
            }
        }
    }
}

impl core::error::Error for GicV2SnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GicV2VirtualSnapshotFault {
    GICVirtualInterfaceRegisterBitsItDoesNotKeep,
    GICVirtualBinaryPointOutsideRegisterSRange,
    GICListRegisterReservedBitsSet,
}

impl fmt::Display for GicV2VirtualSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GICVirtualInterfaceRegisterBitsItDoesNotKeep => {
                f.write_str("GIC virtual interface register with bits it does not keep")
            }
            Self::GICVirtualBinaryPointOutsideRegisterSRange => {
                f.write_str("GIC virtual binary point outside its register's range")
            }
            Self::GICListRegisterReservedBitsSet => {
                f.write_str("GIC List register with reserved bits set")
            }
        }
    }
}

impl core::error::Error for GicV2VirtualSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GicV3SnapshotFault {
    GICv3RedistributorSleepStateOutRange,
    GICv3ControlRegisterBitNoFieldHolds,
    GICv3BinaryPointOutsideRegisterSRange,
    GICv3PriorityUnimplementedBit,
    GICv3ActivePriorityPreemptionLevelDoesNotExist,
    GICv3StateInterruptDoesNotExist,
    GICv3RouteBitNoFieldHolds,
    GICv3SGIOrPPIConfigurationRegistersCannotHold,
    GICv3MaintenanceInterruptLineDisagreesICHMISREL2,
}

impl fmt::Display for GicV3SnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GICv3RedistributorSleepStateOutRange => {
                f.write_str("GICv3 Redistributor sleep state out of range")
            }
            Self::GICv3ControlRegisterBitNoFieldHolds => {
                f.write_str("GICv3 control register with a bit no field holds")
            }
            Self::GICv3BinaryPointOutsideRegisterSRange => {
                f.write_str("GICv3 binary point outside its register's range")
            }
            Self::GICv3PriorityUnimplementedBit => {
                f.write_str("GICv3 priority with an unimplemented bit")
            }
            Self::GICv3ActivePriorityPreemptionLevelDoesNotExist => {
                f.write_str("GICv3 active priority of a preemption level that does not exist")
            }
            Self::GICv3StateInterruptDoesNotExist => {
                f.write_str("GICv3 state of an interrupt that does not exist")
            }
            Self::GICv3RouteBitNoFieldHolds => f.write_str("GICv3 route with a bit no field holds"),
            Self::GICv3SGIOrPPIConfigurationRegistersCannotHold => {
                f.write_str("GICv3 SGI or PPI configuration its registers cannot hold")
            }
            Self::GICv3MaintenanceInterruptLineDisagreesICHMISREL2 => {
                f.write_str("GICv3 maintenance interrupt line disagrees with ICH_MISR_EL2")
            }
        }
    }
}

impl core::error::Error for GicV3SnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GicV3ItsSnapshotFault {
    GITSRegisterBitNoFieldHolds,
    GITSCREADROutsideCommandQueue,
}

impl fmt::Display for GicV3ItsSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GITSRegisterBitNoFieldHolds => {
                f.write_str("GITS register with a bit no field holds")
            }
            Self::GITSCREADROutsideCommandQueue => {
                f.write_str("GITS_CREADR outside the ITS command queue")
            }
        }
    }
}

impl core::error::Error for GicV3ItsSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GicV3LpiSnapshotFault {
    GICv3LPITableBaseRegisterBitNoFieldHolds,
    GICv3LPIStateCachedWhileNoLPIRange,
}

impl fmt::Display for GicV3LpiSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GICv3LPITableBaseRegisterBitNoFieldHolds => {
                f.write_str("GICv3 LPI table base register with a bit no field holds")
            }
            Self::GICv3LPIStateCachedWhileNoLPIRange => {
                f.write_str("GICv3 LPI state cached while no LPI is in range")
            }
        }
    }
}

impl core::error::Error for GicV3LpiSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GicV3VirtualSnapshotFault {
    ICHHCREL2BitNoFieldHolds,
    ICHVMCREL2ValueFieldsCannotHold,
    VirtualActivePriorityPreemptionLevelDoesNotExist,
    ListRegisterBitNoFieldHolds,
    ICCSREEL2FieldsCannotHold,
}

impl fmt::Display for GicV3VirtualSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ICHHCREL2BitNoFieldHolds => f.write_str("ICH_HCR_EL2 with a bit no field holds"),
            Self::ICHVMCREL2ValueFieldsCannotHold => {
                f.write_str("ICH_VMCR_EL2 with a value its fields cannot hold")
            }
            Self::VirtualActivePriorityPreemptionLevelDoesNotExist => {
                f.write_str("virtual active priority of a preemption level that does not exist")
            }
            Self::ListRegisterBitNoFieldHolds => {
                f.write_str("List register with a bit no field holds")
            }
            Self::ICCSREEL2FieldsCannotHold => f.write_str("ICC_SRE_EL2 its fields cannot hold"),
        }
    }
}

impl core::error::Error for GicV3VirtualSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuSnapshotFault {
    VirtioGpuResourcesPastWhatBudgetHolds,
    VirtioGpuResourceUnknownFormat,
    VirtioGpuResourceDeviceCouldNotHaveMade,
    VirtioGpuBackingListPastWhatBudgetLeft,
    VirtioGpuBackingEntryNoBytes,
    VirtioGpuCursorNeither6464NorUndefined,
    VirtioGpuScanoutDeviceCouldNotHaveSet,
}

impl fmt::Display for GpuSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VirtioGpuResourcesPastWhatBudgetHolds => {
                f.write_str("virtio-gpu resources past what the budget holds")
            }
            Self::VirtioGpuResourceUnknownFormat => {
                f.write_str("virtio-gpu resource in an unknown format")
            }
            Self::VirtioGpuResourceDeviceCouldNotHaveMade => {
                f.write_str("virtio-gpu resource the device could not have made")
            }
            Self::VirtioGpuBackingListPastWhatBudgetLeft => {
                f.write_str("virtio-gpu backing list past what the budget has left")
            }
            Self::VirtioGpuBackingEntryNoBytes => {
                f.write_str("virtio-gpu backing entry of no bytes")
            }
            Self::VirtioGpuCursorNeither6464NorUndefined => {
                f.write_str("virtio-gpu cursor that is neither 64 by 64 nor undefined")
            }
            Self::VirtioGpuScanoutDeviceCouldNotHaveSet => {
                f.write_str("virtio-gpu scanout the device could not have set")
            }
        }
    }
}

impl core::error::Error for GpuSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImplementationDefinedSnapshotFault {
    SIMPLEMENTATIONDEFINEDRegisterHoldsBitsProcessorCannotSet,
}

impl fmt::Display for ImplementationDefinedSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SIMPLEMENTATIONDEFINEDRegisterHoldsBitsProcessorCannotSet => f.write_str(
                "snapshot's IMPLEMENTATION DEFINED register holds bits this processor cannot set",
            ),
        }
    }
}

impl core::error::Error for ImplementationDefinedSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptMapSnapshotFault {
    WiringSPIOutRange,
    WiringMSICountOutRange,
    WiringTransportCountOutRange,
}

impl fmt::Display for InterruptMapSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WiringSPIOutRange => f.write_str("wiring SPI out of range"),
            Self::WiringMSICountOutRange => f.write_str("wiring MSI count out of range"),
            Self::WiringTransportCountOutRange => {
                f.write_str("wiring transport count out of range")
            }
        }
    }
}

impl core::error::Error for InterruptMapSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MachineSnapshotFault {
    UnboundDisk,
    DiskBinding(CheckpointFault),
    DiskAccessMismatch,
    BadMagic { found: [u8; 8] },
    UnsupportedVersion { found: EncodedSnapshotVersion },
    MachineBuiltDifferently,
    UnknownPowerState { found: EncodedPowerState },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodedPowerState(u8);

impl EncodedPowerState {
    pub(crate) const fn from_wire(raw: u8) -> Self {
        Self(raw)
    }

    pub const fn wire(self) -> u8 {
        self.0
    }
}

impl fmt::Display for MachineSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnboundDisk => f.write_str("disk lacks a validated checkpoint generation"),
            Self::DiskBinding(fault) => fault.fmt(f),
            Self::DiskAccessMismatch => f.write_str("checkpoint disk has different write access"),
            Self::BadMagic { found } => write!(f, "invalid AArch64 snapshot magic {found:02x?}"),
            Self::UnsupportedVersion { found } => write!(
                f,
                "AArch64 snapshot version {} is unsupported",
                found.wire()
            ),
            Self::MachineBuiltDifferently => {
                f.write_str("snapshot is of a machine built differently")
            }
            Self::UnknownPowerState { found } => {
                write!(f, "unknown snapshot power state {}", found.wire())
            }
        }
    }
}

impl core::error::Error for MachineSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmuSnapshotFault {
    SPMURegistersHoldBitsProcessorCannotSet,
}

impl fmt::Display for PmuSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SPMURegistersHoldBitsProcessorCannotSet => {
                f.write_str("snapshot's PMU registers hold bits this processor cannot set")
            }
        }
    }
}

impl core::error::Error for PmuSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodedQueueSize(u16);

impl EncodedQueueSize {
    pub(crate) const fn from_wire(value: u16) -> Self {
        Self(value)
    }

    pub const fn wire(self) -> u16 {
        self.0
    }

    pub(crate) fn validate(
        self,
        limit: QueueCapacity,
    ) -> Result<QueueCapacity, QueueSnapshotFault> {
        let capacity = QueueCapacity::from_device(self.0);
        if matches!(capacity, QueueCapacity::Absent) != matches!(limit, QueueCapacity::Absent)
            || capacity.entries() > limit.entries()
        {
            return Err(QueueSnapshotFault::SizeDisallowed {
                requested: self,
                limit,
            });
        }
        Ok(capacity)
    }
}

/// A queue may be absent from the device's topology.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueCapacity {
    Absent,
    Present(core::num::NonZeroU16),
}

impl QueueCapacity {
    pub(crate) const fn from_device(entries: u16) -> Self {
        match core::num::NonZeroU16::new(entries) {
            Some(entries) => Self::Present(entries),
            None => Self::Absent,
        }
    }

    pub const fn entries(self) -> u16 {
        match self {
            Self::Present(entries) => entries.get(),
            Self::Absent => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainCount(u16);

impl ChainCount {
    pub(crate) const fn from_wire(value: u16) -> Self {
        Self(value)
    }

    pub const fn chains(self) -> u16 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueSnapshotFault {
    SizeDisallowed {
        requested: EncodedQueueSize,
        limit: QueueCapacity,
    },
    TooManyChains {
        in_use: ChainCount,
        capacity: QueueCapacity,
    },
}

impl fmt::Display for QueueSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SizeDisallowed { requested, limit } => {
                write!(
                    f,
                    "virtqueue size {} exceeds device configuration {:?}",
                    requested.wire(),
                    limit
                )
            }
            Self::TooManyChains { in_use, capacity } => {
                write!(
                    f,
                    "virtqueue has {} active chains for {} entries",
                    in_use.chains(),
                    capacity.entries()
                )
            }
        }
    }
}

impl core::error::Error for QueueSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RtcSnapshotFault {
    RTCNeitherStoppedNorCounting,
    RTCAlarmNeitherArmedNorIdle,
}

impl fmt::Display for RtcSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RTCNeitherStoppedNorCounting => {
                f.write_str("RTC is neither stopped nor counting")
            }
            Self::RTCAlarmNeitherArmedNorIdle => f.write_str("RTC alarm is neither armed nor idle"),
        }
    }
}

impl core::error::Error for RtcSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmeSnapshotFault {
    SVCRSetsReservedBit,
}

impl fmt::Display for SmeSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SVCRSetsReservedBit => f.write_str("SVCR in the snapshot sets a reserved bit"),
        }
    }
}

impl core::error::Error for SmeSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlbSnapshotFault {
    TLBEntryNotOneWalkCanProduce,
    TLBEntrySContextNotOneTLBHolds,
    TLBHoldsContextNoProcessorFeaturesMakes,
    TLBSOrderContextsNamesPlaceOtherOnce,
    TLBNamesContextPastTable,
    TLBSCurrentContextNotRegisters,
    TLBEntryRegimeProcessorLacks,
    TLBEntryNamesNoTranslationRegime,
    TLBEntryGivesEL0PageFEATE0PDRefusesIt,
    TwoTLBEntriesClaimOneSlot,
}

impl fmt::Display for TlbSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TLBEntryNotOneWalkCanProduce => {
                f.write_str("TLB entry is not one a walk can produce")
            }
            Self::TLBEntrySContextNotOneTLBHolds => {
                f.write_str("TLB entry's context is not one the TLB holds")
            }
            Self::TLBHoldsContextNoProcessorFeaturesMakes => {
                f.write_str("TLB holds a context no processor of its features makes")
            }
            Self::TLBSOrderContextsNamesPlaceOtherOnce => {
                f.write_str("TLB's order of contexts names a place other than once")
            }
            Self::TLBNamesContextPastTable => f.write_str("TLB names a context past its table"),
            Self::TLBSCurrentContextNotRegisters => {
                f.write_str("TLB's current context is not the registers'")
            }
            Self::TLBEntryRegimeProcessorLacks => {
                f.write_str("TLB entry is of a regime this processor lacks")
            }
            Self::TLBEntryNamesNoTranslationRegime => {
                f.write_str("TLB entry names no translation regime")
            }
            Self::TLBEntryGivesEL0PageFEATE0PDRefusesIt => {
                f.write_str("TLB entry gives EL0 a page FEAT_E0PD refuses it")
            }
            Self::TwoTLBEntriesClaimOneSlot => f.write_str("two TLB entries claim one slot"),
        }
    }
}

impl core::error::Error for TlbSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UartSnapshotFault {
    PL011ReadPositionOutsideReceiveFIFO,
    PL011ReadPositionPastOneEntryReceiveHoldingRegister,
    PL011ReceiveCountBeyondReceiveFIFOSDepth,
    PL011TransmitCountBeyondTransmitFIFOSDepth,
    PL011CharactersWaitingBeTransmittedWhileTransmissionEnabled,
    PL011BaudRateDivisorWiderUARTIBRDAndUARTFBRD,
    PL011ReceiveTimeoutRunningNothingTime,
}

impl fmt::Display for UartSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PL011ReadPositionOutsideReceiveFIFO => {
                f.write_str("PL011 read position outside the receive FIFO")
            }
            Self::PL011ReadPositionPastOneEntryReceiveHoldingRegister => {
                f.write_str("PL011 read position past the one-entry receive holding register")
            }
            Self::PL011ReceiveCountBeyondReceiveFIFOSDepth => {
                f.write_str("PL011 receive count beyond the receive FIFO's depth")
            }
            Self::PL011TransmitCountBeyondTransmitFIFOSDepth => {
                f.write_str("PL011 transmit count beyond the transmit FIFO's depth")
            }
            Self::PL011CharactersWaitingBeTransmittedWhileTransmissionEnabled => f.write_str(
                "PL011 characters waiting to be transmitted while transmission is enabled",
            ),
            Self::PL011BaudRateDivisorWiderUARTIBRDAndUARTFBRD => {
                f.write_str("PL011 baud rate divisor wider than UARTIBRD and UARTFBRD")
            }
            Self::PL011ReceiveTimeoutRunningNothingTime => {
                f.write_str("PL011 receive timeout running with nothing to time")
            }
        }
    }
}

impl core::error::Error for UartSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtioSnapshotFault {
    VirtioDriverFeaturesDeviceDoesNotOffer,
    VirtioDeviceBrokenUnknownFault,
    VirtioDRIVEROKWithoutFEATURESOK,
    VirtioDEVICENEEDSRESETApartFromBrokenDevice,
}

impl fmt::Display for VirtioSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VirtioDriverFeaturesDeviceDoesNotOffer => {
                f.write_str("virtio driver features the device does not offer")
            }
            Self::VirtioDeviceBrokenUnknownFault => {
                f.write_str("virtio device broken by an unknown fault")
            }
            Self::VirtioDRIVEROKWithoutFEATURESOK => {
                f.write_str("virtio DRIVER_OK without FEATURES_OK")
            }
            Self::VirtioDEVICENEEDSRESETApartFromBrokenDevice => {
                f.write_str("virtio DEVICE_NEEDS_RESET apart from a broken device")
            }
        }
    }
}

impl core::error::Error for VirtioSnapshotFault {}
