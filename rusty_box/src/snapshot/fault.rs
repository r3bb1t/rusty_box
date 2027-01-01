//! Validation failures for native PC snapshots.

use core::fmt;
use std::io;

use rusty_box_core::snap::{EncodedSnapshotVersion, ItemCount, SectionTag};
use rusty_box_devices::display::vga::VgaSnapshotFault;

#[derive(Debug)]
pub enum PcSnapshotFault {
    Vga(VgaSnapshotFault),
    OverflowFile(io::Error),
    Journal {
        operation: JournalSnapshotOperation,
        source: io::Error,
    },
    Reservation {
        resource: SnapshotReservation,
        count: ItemCount,
        source: alloc::collections::TryReserveError,
    },
    HostMappingsPresent,
    UnboundDisk {
        slot: crate::emulator::AtaSlot,
    },
    DiskBinding(rusty_box_bximage::checkpoint::CheckpointFault),
    DiskAccessMismatch {
        slot: crate::emulator::AtaSlot,
    },
    Apply(crate::Error),
    PacingRearm(crate::pc_system::PcSystemError),
    IrqMismatch(SnapshotIrq),
    LiveMappingChanged,
    PicTriggerMismatch,
    SlowdownOwnerMismatch,
    Acpi(AcpiSnapshotFault),
    Ata(AtaSnapshotFault),
    Cmos(CmosSnapshotFault),
    Container(ContainerSnapshotFault),
    Cpu(CpuSnapshotFault),
    Devices(DevicesSnapshotFault),
    Dma(DmaSnapshotFault),
    FwCfg(FwCfgSnapshotFault),
    FloppyQemuProfile,
    InputQemuProfile,
    Hpet(HpetSnapshotFault),
    IoApic(IoApicSnapshotFault),
    IoBus(IoBusSnapshotFault),
    Keyboard(KeyboardSnapshotFault),
    Lapic(LapicSnapshotFault),
    Memory(MemorySnapshotFault),
    PcSystem(PcSystemSnapshotFault),
    Pci(PciSnapshotFault),
    PciIde(PciIdeSnapshotFault),
    PciIsa(PciIsaSnapshotFault),
    Pic(PicSnapshotFault),
    Pit(PitSnapshotFault),
    Serial(SerialSnapshotFault),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotIrq {
    Keyboard,
    Mouse,
    RealTimeClock,
    Acpi,
    Ata(rusty_box_devices::api::IrqLine),
    Serial(rusty_box_devices::api::IrqLine),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalSnapshotOperation {
    ReadSector,
    CreateReplacement,
    WriteSector,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotReservation {
    BlockDescriptors,
    ResidentSlots,
    SlotValidation,
}

impl fmt::Display for PcSnapshotFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vga(source) => source.fmt(f),
            Self::OverflowFile(source) => write!(f, "snapshot overflow file: {source}"),
            Self::Journal { operation, source } => {
                write!(f, "snapshot journal {operation:?}: {source}")
            }
            Self::Reservation {
                resource,
                count,
                source,
            } => write!(
                f,
                "snapshot {resource:?} reservation for {} items: {source}",
                count.items()
            ),
            Self::UnboundDisk { slot } => {
                write!(f, "disk {slot:?} lacks a validated checkpoint generation")
            }
            Self::DiskBinding(source) => source.fmt(f),
            Self::DiskAccessMismatch { slot } => {
                write!(f, "checkpoint disk {slot:?} has different write access")
            }
            Self::HostMappingsPresent => {
                f.write_str("snapshots require host MMIO mappings to be removed")
            }
            Self::Apply(source) => source.fmt(f),
            Self::PacingRearm(source) => write!(f, "restoring slowdown timer: {source}"),
            Self::IrqMismatch(irq) => write!(f, "{irq:?} level disagrees with restored PIC line"),
            Self::LiveMappingChanged => {
                f.write_str("live mapping topology changed while restoring")
            }
            Self::PicTriggerMismatch => f.write_str("PIIX and PIC trigger modes disagree"),
            Self::SlowdownOwnerMismatch => {
                f.write_str("snapshot slowdown pacing owner does not match live configuration")
            }
            Self::Acpi(source) => source.fmt(f),
            Self::Ata(source) => source.fmt(f),
            Self::Cmos(source) => source.fmt(f),
            Self::Container(source) => source.fmt(f),
            Self::Cpu(source) => source.fmt(f),
            Self::Devices(source) => source.fmt(f),
            Self::Dma(source) => source.fmt(f),
            Self::FwCfg(source) => source.fmt(f),
            Self::FloppyQemuProfile => {
                f.write_str("QEMU floppy state requires the QEMU checkpoint format")
            }
            Self::InputQemuProfile => {
                f.write_str("QEMU keyboard and port 92 state require the QEMU checkpoint format")
            }
            Self::Hpet(source) => source.fmt(f),
            Self::IoApic(source) => source.fmt(f),
            Self::IoBus(source) => source.fmt(f),
            Self::Keyboard(source) => source.fmt(f),
            Self::Lapic(source) => source.fmt(f),
            Self::Memory(source) => source.fmt(f),
            Self::PcSystem(source) => source.fmt(f),
            Self::Pci(source) => source.fmt(f),
            Self::PciIde(source) => source.fmt(f),
            Self::PciIsa(source) => source.fmt(f),
            Self::Pic(source) => source.fmt(f),
            Self::Pit(source) => source.fmt(f),
            Self::Serial(source) => source.fmt(f),
        }
    }
}

impl core::error::Error for PcSnapshotFault {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Vga(source) => Some(source),
            Self::OverflowFile(source) | Self::Journal { source, .. } => Some(source),
            Self::Apply(source) => Some(source),
            Self::PacingRearm(source) => Some(source),
            Self::DiskBinding(source) => Some(source),
            Self::Reservation { source, .. } => Some(source),
            Self::HostMappingsPresent
            | Self::UnboundDisk { .. }
            | Self::DiskAccessMismatch { .. }
            | Self::IrqMismatch(_)
            | Self::LiveMappingChanged
            | Self::FloppyQemuProfile
            | Self::InputQemuProfile
            | Self::PicTriggerMismatch
            | Self::SlowdownOwnerMismatch => None,
            Self::Acpi(source) => Some(source),
            Self::Ata(source) => Some(source),
            Self::Cmos(source) => Some(source),
            Self::Container(source) => Some(source),
            Self::Cpu(source) => Some(source),
            Self::Devices(source) => Some(source),
            Self::Dma(source) => Some(source),
            Self::FwCfg(source) => Some(source),
            Self::Hpet(source) => Some(source),
            Self::IoApic(source) => Some(source),
            Self::IoBus(source) => Some(source),
            Self::Keyboard(source) => Some(source),
            Self::Lapic(source) => Some(source),
            Self::Memory(source) => Some(source),
            Self::PcSystem(source) => Some(source),
            Self::Pci(source) => Some(source),
            Self::PciIde(source) => Some(source),
            Self::PciIsa(source) => Some(source),
            Self::Pic(source) => Some(source),
            Self::Pit(source) => Some(source),
            Self::Serial(source) => Some(source),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcpiSnapshotFault {
    QemuProfile,
    ImmutablePCIIdentityDiffers,
    PMBaseMalformedOrDoesNotMatchPCIBAR,
    SMBusBaseMalformedOrDoesNotMatchPCIBAR,
    PCIDeviceFunctionDiffersFromLiveConfiguration,
    UEFIConfigurationDiffersFromLiveConfiguration,
    PMRegisterContainsReservedBits,
    SMBusBlockIndexInvalid,
    PMRegisterLengthDoesNotFit,
    SMBusDataLengthDoesNotFit,
    PCIConfigLengthDoesNotFit,
    TimerHandleDoesNotFit,
    PayloadExceedsImplementationBound,
    UnsupportedACPISectionVersion,
    TimerHandleDoesNotFitHostIndex,
    RealtimeConfigurationDoesNotMatch,
}

impl core::fmt::Display for AcpiSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::QemuProfile => f.write_str("QEMU ACPI state requires the QEMU checkpoint format"),
            Self::ImmutablePCIIdentityDiffers => f.write_str("ACPI immutable PCI identity differs"),
            Self::PMBaseMalformedOrDoesNotMatchPCIBAR => {
                f.write_str("ACPI PM base is malformed or does not match its PCI BAR")
            }
            Self::SMBusBaseMalformedOrDoesNotMatchPCIBAR => {
                f.write_str("ACPI SMBus base is malformed or does not match its PCI BAR")
            }
            Self::PCIDeviceFunctionDiffersFromLiveConfiguration => {
                f.write_str("ACPI PCI device/function differs from live configuration")
            }
            Self::UEFIConfigurationDiffersFromLiveConfiguration => {
                f.write_str("ACPI UEFI configuration differs from live configuration")
            }
            Self::PMRegisterContainsReservedBits => {
                f.write_str("ACPI PM register contains reserved bits")
            }
            Self::SMBusBlockIndexInvalid => f.write_str("ACPI SMBus block index is invalid"),
            Self::PMRegisterLengthDoesNotFit => f.write_str("ACPI PM register length does not fit"),
            Self::SMBusDataLengthDoesNotFit => f.write_str("ACPI SMBus data length does not fit"),
            Self::PCIConfigLengthDoesNotFit => f.write_str("ACPI PCI config length does not fit"),
            Self::TimerHandleDoesNotFit => f.write_str("ACPI timer handle does not fit"),
            Self::PayloadExceedsImplementationBound => {
                f.write_str("ACPI snapshot payload exceeds implementation bound")
            }
            Self::UnsupportedACPISectionVersion => {
                f.write_str("unsupported ACPI snapshot section version")
            }
            Self::TimerHandleDoesNotFitHostIndex => {
                f.write_str("ACPI timer handle does not fit host index")
            }
            Self::RealtimeConfigurationDoesNotMatch => {
                f.write_str("ACPI realtime configuration does not match")
            }
        }
    }
}

impl core::error::Error for AcpiSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtaSnapshotFault {
    QemuProfile,
    LengthDoesNotFitU64,
    IndexDoesNotFitUsize,
    IndexExceedsFixedBuffer,
    SignedValueDoesNotFitI32,
    InvalidDeviceType,
    InvalidStatusFlags,
    InvalidErrorFlags,
    BufferIndexExceedsBufferSize,
    ReservedControlBitsSet,
    HeadNumberExceedsTaskfileWidth,
    InvalidMultipleSectorCount,
    IndexPulseCounterOutRange,
    InvalidDMAModeBits,
    NegativeATAPITransferState,
    ATAPIDRQLengthInvalid,
    ATAPIDRQLengthExceedsBuffer,
    ATAPIDRQCursorInvalid,
    ATAPIDRQCursorExceedsCycle,
    NegativeCDBlockCount,
    CDLBACursorExceedsMedia,
    MediaChangeStateInvalid,
    InvalidSCSISenseKey,
    InvalidSCSIASC,
    InvalidSCSIASCQ,
    NegativeSeekPosition,
    VolatileMediaDisappeared,
    DriveMultipleLiveMediaBackings,
    AbsentDriveLiveMedia,
    DrivePathExistsWithoutOpenMediaResource,
    FileMediaNoConfiguredIdentity,
    DiskFileDoesNotMatchDriveType,
    CDROMFileDoesNotMatchDriveType,
    FileBackingDisappeared,
    CannotInspectLiveFileMedia,
    OwnedMediaExceedsBound,
    DriveInvalidLiveMediaTag,
    DriveIdentityLengthExceedsFixedField,
    OwnedMediaDisappeared,
    OwnedMediaUnavailableWithoutAllocation,
    ModelLengthExceedsFixedField,
    SerialLengthExceedsFixedField,
    FirmwareLengthExceedsFixedField,
    DriveIdentityDoesNotMatchLiveConfiguration,
    SeekPositionExceedsMedia,
    MediaBackingDoesNotMatchLiveMedia,
    OwnedMediaLengthDoesNotMatch,
    BoundMediaLengthDoesNotMatch,
    StaticMediaDoesNotMatchLiveMedia,
    FileMediaDoesNotMatchLiveResource,
    VolatileJournalBelongsImageModifiedSinceItSaved,
    VolatileJournalExceedsBound,
    VolatileJournalHoldsMoreSectorsImage,
    VolatileJournalNamesSectorPastImage,
    VolatileJournalNotSectorOrder,
    InvalidMediaTag,
    LiveDriveSelectionOutRange,
    UnsupportedATASectionVersion,
    ChannelConfigurationDoesNotMatch,
    DriveSelectionOutRange,
    VolatileJournalsExceedSectionLimit,
    UnboundImageAttachment,
}

impl core::fmt::Display for AtaSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::QemuProfile => {
                f.write_str("native snapshot format does not encode QEMU IDE mode")
            }
            Self::LengthDoesNotFitU64 => f.write_str("ATA snapshot length does not fit u64"),
            Self::IndexDoesNotFitUsize => f.write_str("ATA snapshot index does not fit usize"),
            Self::IndexExceedsFixedBuffer => f.write_str("ATA snapshot index exceeds fixed buffer"),
            Self::SignedValueDoesNotFitI32 => {
                f.write_str("ATA snapshot signed value does not fit i32")
            }
            Self::InvalidDeviceType => f.write_str("ATA snapshot has an invalid device type"),
            Self::InvalidStatusFlags => f.write_str("ATA snapshot has invalid status flags"),
            Self::InvalidErrorFlags => f.write_str("ATA snapshot has invalid error flags"),
            Self::BufferIndexExceedsBufferSize => {
                f.write_str("ATA snapshot buffer index exceeds buffer size")
            }
            Self::ReservedControlBitsSet => {
                f.write_str("ATA snapshot has reserved control bits set")
            }
            Self::HeadNumberExceedsTaskfileWidth => {
                f.write_str("ATA snapshot head number exceeds taskfile width")
            }
            Self::InvalidMultipleSectorCount => {
                f.write_str("ATA snapshot has invalid multiple-sector count")
            }
            Self::IndexPulseCounterOutRange => {
                f.write_str("ATA snapshot index pulse counter is out of range")
            }
            Self::InvalidDMAModeBits => f.write_str("ATA snapshot has invalid DMA mode bits"),
            Self::NegativeATAPITransferState => {
                f.write_str("ATA snapshot has negative ATAPI transfer state")
            }
            Self::ATAPIDRQLengthInvalid => f.write_str("ATA snapshot ATAPI DRQ length is invalid"),
            Self::ATAPIDRQLengthExceedsBuffer => {
                f.write_str("ATA snapshot ATAPI DRQ length exceeds buffer")
            }
            Self::ATAPIDRQCursorInvalid => f.write_str("ATA snapshot ATAPI DRQ cursor is invalid"),
            Self::ATAPIDRQCursorExceedsCycle => {
                f.write_str("ATA snapshot ATAPI DRQ cursor exceeds cycle")
            }
            Self::NegativeCDBlockCount => f.write_str("ATA snapshot has negative CD block count"),
            Self::CDLBACursorExceedsMedia => {
                f.write_str("ATA snapshot CD LBA cursor exceeds media")
            }
            Self::MediaChangeStateInvalid => {
                f.write_str("ATA snapshot media-change state is invalid")
            }
            Self::InvalidSCSISenseKey => f.write_str("ATA snapshot has invalid SCSI sense key"),
            Self::InvalidSCSIASC => f.write_str("ATA snapshot has invalid SCSI ASC"),
            Self::InvalidSCSIASCQ => f.write_str("ATA snapshot has invalid SCSI ASCQ"),
            Self::NegativeSeekPosition => f.write_str("ATA snapshot has negative seek position"),
            Self::VolatileMediaDisappeared => f.write_str("ATA volatile media disappeared"),
            Self::DriveMultipleLiveMediaBackings => {
                f.write_str("ATA drive has multiple live media backings")
            }
            Self::AbsentDriveLiveMedia => f.write_str("ATA absent drive has live media"),
            Self::DrivePathExistsWithoutOpenMediaResource => {
                f.write_str("ATA drive path exists without an open media resource")
            }
            Self::FileMediaNoConfiguredIdentity => {
                f.write_str("ATA file media has no configured identity")
            }
            Self::DiskFileDoesNotMatchDriveType => {
                f.write_str("ATA disk file does not match drive type")
            }
            Self::CDROMFileDoesNotMatchDriveType => {
                f.write_str("ATA CD-ROM file does not match drive type")
            }
            Self::FileBackingDisappeared => f.write_str("ATA file backing disappeared"),
            Self::CannotInspectLiveFileMedia => f.write_str("ATA cannot inspect live file media"),
            Self::OwnedMediaExceedsBound => f.write_str("ATA owned media exceeds snapshot bound"),
            Self::DriveInvalidLiveMediaTag => f.write_str("ATA drive has invalid live media tag"),
            Self::DriveIdentityLengthExceedsFixedField => {
                f.write_str("ATA drive identity length exceeds fixed field")
            }
            Self::OwnedMediaDisappeared => f.write_str("ATA owned media disappeared"),
            Self::OwnedMediaUnavailableWithoutAllocation => {
                f.write_str("ATA owned media is unavailable without allocation")
            }
            Self::ModelLengthExceedsFixedField => {
                f.write_str("ATA snapshot model length exceeds fixed field")
            }
            Self::SerialLengthExceedsFixedField => {
                f.write_str("ATA snapshot serial length exceeds fixed field")
            }
            Self::FirmwareLengthExceedsFixedField => {
                f.write_str("ATA snapshot firmware length exceeds fixed field")
            }
            Self::DriveIdentityDoesNotMatchLiveConfiguration => {
                f.write_str("ATA snapshot drive identity does not match live configuration")
            }
            Self::SeekPositionExceedsMedia => {
                f.write_str("ATA snapshot seek position exceeds media")
            }
            Self::MediaBackingDoesNotMatchLiveMedia => {
                f.write_str("ATA snapshot media backing does not match live media")
            }
            Self::OwnedMediaLengthDoesNotMatch => {
                f.write_str("ATA snapshot owned media length does not match")
            }
            Self::BoundMediaLengthDoesNotMatch => {
                f.write_str("bound disk length does not match checkpoint")
            }
            Self::StaticMediaDoesNotMatchLiveMedia => {
                f.write_str("ATA snapshot static media does not match live media")
            }
            Self::FileMediaDoesNotMatchLiveResource => {
                f.write_str("ATA snapshot file media does not match live resource")
            }
            Self::VolatileJournalBelongsImageModifiedSinceItSaved => f.write_str(
                "ATA snapshot volatile journal belongs to an image modified since it was saved",
            ),
            Self::VolatileJournalExceedsBound => {
                f.write_str("ATA snapshot volatile journal exceeds bound")
            }
            Self::VolatileJournalHoldsMoreSectorsImage => {
                f.write_str("ATA snapshot volatile journal holds more sectors than its image")
            }
            Self::VolatileJournalNamesSectorPastImage => {
                f.write_str("ATA snapshot volatile journal names a sector past the image")
            }
            Self::VolatileJournalNotSectorOrder => {
                f.write_str("ATA snapshot volatile journal is not in sector order")
            }
            Self::InvalidMediaTag => f.write_str("ATA snapshot has invalid media tag"),
            Self::LiveDriveSelectionOutRange => {
                f.write_str("ATA live drive selection is out of range")
            }
            Self::UnsupportedATASectionVersion => {
                f.write_str("unsupported ATA snapshot section version")
            }
            Self::ChannelConfigurationDoesNotMatch => {
                f.write_str("ATA snapshot channel configuration does not match")
            }
            Self::DriveSelectionOutRange => {
                f.write_str("ATA snapshot drive selection is out of range")
            }
            Self::VolatileJournalsExceedSectionLimit => {
                f.write_str("volatile journals exceed the snapshot section limit")
            }
            Self::UnboundImageAttachment => {
                f.write_str("disk attachment lacks a validated checkpoint generation")
            }
        }
    }
}

impl core::error::Error for AtaSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmosSnapshotFault {
    RAMLengthDoesNotFitU64,
    RAMExceedsBound,
    TimerCountDoesNotFitU64,
    UnsupportedCMOSSectionVersion,
    QemuClockAnchorUnsupported,
    TimerHandleDoesNotFitU64,
    TimerHandleDoesNotFitUsize,
    AddressOutRange,
    ExtendedAddressOutRange,
    StatusBModeBitsAreInvalid,
    StatusCFlagsAreInvalid,
    StatusDModeInvalid,
    TimevalChangeStateInvalid,
    PeriodicIntervalDoesNotMatchStatus,
    RegisterAddressOutRange,
    PeriodicIntervalOverflows,
    PeriodicIntervalOutRange,
}

impl core::fmt::Display for CmosSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::RAMLengthDoesNotFitU64 => f.write_str("CMOS RAM length does not fit u64"),
            Self::RAMExceedsBound => f.write_str("CMOS RAM exceeds snapshot bound"),
            Self::TimerCountDoesNotFitU64 => f.write_str("CMOS timer count does not fit u64"),
            Self::UnsupportedCMOSSectionVersion => f.write_str("unsupported CMOS section version"),
            Self::QemuClockAnchorUnsupported => {
                f.write_str("native CMOS snapshots cannot encode the QEMU RTC clock anchor")
            }
            Self::TimerHandleDoesNotFitU64 => f.write_str("CMOS timer handle does not fit u64"),
            Self::TimerHandleDoesNotFitUsize => f.write_str("CMOS timer handle does not fit usize"),
            Self::AddressOutRange => f.write_str("CMOS address is out of range"),
            Self::ExtendedAddressOutRange => f.write_str("CMOS extended address is out of range"),
            Self::StatusBModeBitsAreInvalid => f.write_str("CMOS status-B mode bits are invalid"),
            Self::StatusCFlagsAreInvalid => f.write_str("CMOS status-C flags are invalid"),
            Self::StatusDModeInvalid => f.write_str("CMOS status-D mode is invalid"),
            Self::TimevalChangeStateInvalid => f.write_str("CMOS timeval-change state is invalid"),
            Self::PeriodicIntervalDoesNotMatchStatus => {
                f.write_str("CMOS periodic interval does not match status-A")
            }
            Self::RegisterAddressOutRange => f.write_str("CMOS register address is out of range"),
            Self::PeriodicIntervalOverflows => f.write_str("CMOS periodic interval overflows"),
            Self::PeriodicIntervalOutRange => f.write_str("CMOS periodic interval is out of range"),
        }
    }
}

impl core::error::Error for CmosSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerSnapshotFault {
    MemoryBlockOffsetOverflows,
    MemoryBlockExceedsGuestRAM,
    MemoryDescriptorLengthOverflows,
    MemoryPayloadLengthOverflows,
    UnsupportedMemorySectionVersion,
    MemoryBlockSizeZero,
    MemoryGeometryOverflows,
    MemoryGeometryDoesNotMatchMachine,
    MemoryBlockCountDoesNotFitUsize,
    ResidentCapacityDoesNotFitUsize,
    ResidentSlotDoesNotFitUsize,
    ResidentSlotInvalidOrDuplicate,
    ResidentSlotOffsetOverflows,
    ResidentSlotExtentOverflows,
    ResidentSlotExceedsHostRAM,
    MemoryResidencyTagInvalid,
    UsedCountDoesNotFitUsize,
    MemoryResidencyCountInconsistent,
    CPUCountDoesNotFit,
    BadMagic {
        found: [u8; 8],
    },
    UnsupportedVersion {
        found: EncodedSnapshotVersion,
    },
    SectionCountDoesNotFitUsize,
    SectionCountOutOfRange {
        found: ItemCount,
    },
    SectionOutOfOrder {
        found: SectionTag,
        expected: Option<SectionTag>,
    },
    UnsupportedPlatformSectionVersion,
    UnsupportedPCISectionVersion,
    MissingRequiredSection {
        expected: SectionTag,
    },
    TrailingBytes,
    PlatformSectionNotDecoded,
    PITSectionNotDecoded,
    CMOSSectionNotDecoded,
    KeyboardSectionNotDecoded,
    ACPISectionNotDecoded,
    PCISectionNotDecoded,
    VGASectionNotDecoded,
    IOPlatformStateNotDecoded,
    CPUAndPCSystemA20MasksDisagree,
    MappingTargetsDisagreeAcrossSections,
    UnsupportedCPUSectionVersion,
    CPUCountDoesNotMatchMachine,
    CPUIDNotConfiguredOrder,
    UnsupportedLAPICSectionVersion,
    LAPICCountDoesNotMatchMachine,
    LAPICCPUIDNotConfiguredOrder,
}

impl core::fmt::Display for ContainerSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::MemoryBlockOffsetOverflows => {
                f.write_str("snapshot memory block offset overflows")
            }
            Self::MemoryBlockExceedsGuestRAM => {
                f.write_str("snapshot memory block exceeds guest RAM")
            }
            Self::MemoryDescriptorLengthOverflows => {
                f.write_str("snapshot memory descriptor length overflows")
            }
            Self::MemoryPayloadLengthOverflows => {
                f.write_str("snapshot memory payload length overflows")
            }
            Self::UnsupportedMemorySectionVersion => {
                f.write_str("unsupported memory snapshot section version")
            }
            Self::MemoryBlockSizeZero => f.write_str("snapshot memory block size is zero"),
            Self::MemoryGeometryOverflows => f.write_str("snapshot memory geometry overflows"),
            Self::MemoryGeometryDoesNotMatchMachine => {
                f.write_str("snapshot memory geometry does not match machine")
            }
            Self::MemoryBlockCountDoesNotFitUsize => {
                f.write_str("snapshot memory block count does not fit usize")
            }
            Self::ResidentCapacityDoesNotFitUsize => {
                f.write_str("snapshot resident capacity does not fit usize")
            }
            Self::ResidentSlotDoesNotFitUsize => {
                f.write_str("snapshot resident slot does not fit usize")
            }
            Self::ResidentSlotInvalidOrDuplicate => {
                f.write_str("snapshot resident slot is invalid or duplicate")
            }
            Self::ResidentSlotOffsetOverflows => {
                f.write_str("snapshot resident slot offset overflows")
            }
            Self::ResidentSlotExtentOverflows => {
                f.write_str("snapshot resident slot extent overflows")
            }
            Self::ResidentSlotExceedsHostRAM => {
                f.write_str("snapshot resident slot exceeds host RAM")
            }
            Self::MemoryResidencyTagInvalid => {
                f.write_str("snapshot memory residency tag is invalid")
            }
            Self::UsedCountDoesNotFitUsize => f.write_str("snapshot used count does not fit usize"),
            Self::MemoryResidencyCountInconsistent => {
                f.write_str("snapshot memory residency count is inconsistent")
            }
            Self::CPUCountDoesNotFit => f.write_str("CPU count does not fit snapshot"),
            Self::BadMagic { found } => write!(f, "invalid PC snapshot magic {found:02x?}"),
            Self::UnsupportedVersion { found } => {
                write!(f, "snapshot version {} is not supported", found.wire())
            }
            Self::SectionCountDoesNotFitUsize => {
                f.write_str("snapshot section count does not fit usize")
            }
            Self::SectionCountOutOfRange { found } => write!(
                f,
                "snapshot section count {} is out of range",
                found.items()
            ),
            Self::SectionOutOfOrder { found, expected } => {
                write!(f, "unexpected section {found:?}, expected {expected:?}")
            }
            Self::UnsupportedPlatformSectionVersion => {
                f.write_str("unsupported platform snapshot section version")
            }
            Self::UnsupportedPCISectionVersion => {
                f.write_str("unsupported PCI snapshot section version")
            }
            Self::MissingRequiredSection { expected } => {
                write!(f, "missing snapshot section {expected:?}")
            }
            Self::TrailingBytes => f.write_str("snapshot has trailing bytes"),
            Self::PlatformSectionNotDecoded => {
                f.write_str("snapshot platform section was not decoded")
            }
            Self::PITSectionNotDecoded => f.write_str("snapshot PIT section was not decoded"),
            Self::CMOSSectionNotDecoded => f.write_str("snapshot CMOS section was not decoded"),
            Self::KeyboardSectionNotDecoded => {
                f.write_str("snapshot keyboard section was not decoded")
            }
            Self::ACPISectionNotDecoded => f.write_str("snapshot ACPI section was not decoded"),
            Self::PCISectionNotDecoded => f.write_str("snapshot PCI section was not decoded"),
            Self::VGASectionNotDecoded => f.write_str("snapshot VGA section was not decoded"),
            Self::IOPlatformStateNotDecoded => {
                f.write_str("snapshot I/O platform state was not decoded")
            }
            Self::CPUAndPCSystemA20MasksDisagree => {
                f.write_str("snapshot CPU and PC-system A20 masks disagree")
            }
            Self::MappingTargetsDisagreeAcrossSections => {
                f.write_str("snapshot mapping targets disagree across sections")
            }
            Self::UnsupportedCPUSectionVersion => {
                f.write_str("unsupported CPU snapshot section version")
            }
            Self::CPUCountDoesNotMatchMachine => {
                f.write_str("snapshot CPU count does not match machine")
            }
            Self::CPUIDNotConfiguredOrder => {
                f.write_str("snapshot CPU ID is not in configured order")
            }
            Self::UnsupportedLAPICSectionVersion => {
                f.write_str("unsupported LAPIC snapshot section version")
            }
            Self::LAPICCountDoesNotMatchMachine => {
                f.write_str("snapshot LAPIC count does not match machine")
            }
            Self::LAPICCPUIDNotConfiguredOrder => {
                f.write_str("snapshot LAPIC CPU ID is not in configured order")
            }
        }
    }
}

impl core::error::Error for ContainerSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuSnapshotFault {
    VectorRegisterCountDoesNotFitU64,
    GenericMSRCountDoesNotFitU64,
    APICBaseMSRDisagreesRestoredLAPIC,
    FixedStateExceedsBound,
    RecordDoesNotMatchConfiguredCPUID,
    ConfiguredCPUFixedStateIncompatible,
    ISACapabilitySetDiffersFrom,
    VMXCapabilitySetDiffersFrom,
    SVMCapabilitySetDiffersFrom,
    SMPTraceQuantumDiffersFromConfiguredCPU,
    EFLAGSContainsReservedBits,
    EFLAGSRequiredBitClear,
    CR0ContainsReservedBits,
    CR4ContainsReservedBits,
    CR4StateIncompatibleCPUCapabilities,
    EFERContainsReservedBits,
    EFERStateIncompatibleCPUCapabilities,
    XSAVEStateIncompatibleCPUCapabilities,
    LinearAddressWidthDisagreesCR4,
    MXCSRStateDisagreesConfiguredCPU,
    MonitorStateInvalid,
    GenericMSRConfigurationMismatch,
    EventStateContainsUnknownBits,
    A20MaskInvalid,
    SVMStateInvalid,
    SVMCapabilityDoesNotMatch,
    VMCBPointerNotPageAligned,
    EncodedCPULengthDoesNotFitU64,
    ModeInvalid,
    ActivityStateInvalid,
    LastExceptionTypeInvalid,
    SegmentRegisterTopologyInvalid,
    ModeConflictsControlAndSegmentState,
    SelectorRPLDoesNotFitU8,
    SegmentSelectorCacheInconsistent,
    SegmentCacheInvalid,
    IA32XSSContainsUnsupportedStateBits,
    UINTRStateInvalid,
    AMXCapabilityDoesNotMatch,
    AMXPaletteOrStartRowInvalid,
    AMXTileConfigurationInvalid,
    VMCSActivityOrControlFieldInvalid,
    VMCSTPRThresholdInvalid,
    VMXStateInvalid,
    VMCBHostEFERContainsReservedBits,
    VMCBHostCR0ContainsReservedBits,
    VMCBHostCR4ContainsReservedBits,
    VMCBHostEFLAGSContainsReservedBits,
    VMCBVirtualInterruptPriorityInvalid,
}

impl core::fmt::Display for CpuSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::VectorRegisterCountDoesNotFitU64 => {
                f.write_str("vector register count does not fit u64")
            }
            Self::GenericMSRCountDoesNotFitU64 => f.write_str("generic MSR count does not fit u64"),
            Self::APICBaseMSRDisagreesRestoredLAPIC => {
                f.write_str("CPU APIC-base MSR disagrees with restored LAPIC")
            }
            Self::FixedStateExceedsBound => f.write_str("CPU fixed state exceeds snapshot bound"),
            Self::RecordDoesNotMatchConfiguredCPUID => {
                f.write_str("CPU record does not match configured CPU ID")
            }
            Self::ConfiguredCPUFixedStateIncompatible => {
                f.write_str("configured CPU fixed state is incompatible")
            }
            Self::ISACapabilitySetDiffersFrom => {
                f.write_str("CPU ISA capability set differs from snapshot")
            }
            Self::VMXCapabilitySetDiffersFrom => {
                f.write_str("VMX capability set differs from snapshot")
            }
            Self::SVMCapabilitySetDiffersFrom => {
                f.write_str("SVM capability set differs from snapshot")
            }
            Self::SMPTraceQuantumDiffersFromConfiguredCPU => {
                f.write_str("SMP trace quantum differs from configured CPU")
            }
            Self::EFLAGSContainsReservedBits => f.write_str("EFLAGS contains reserved bits"),
            Self::EFLAGSRequiredBitClear => f.write_str("EFLAGS required bit is clear"),
            Self::CR0ContainsReservedBits => f.write_str("CR0 contains reserved bits"),
            Self::CR4ContainsReservedBits => f.write_str("CR4 contains reserved bits"),
            Self::CR4StateIncompatibleCPUCapabilities => {
                f.write_str("CR4 state is incompatible with CPU capabilities")
            }
            Self::EFERContainsReservedBits => f.write_str("EFER contains reserved bits"),
            Self::EFERStateIncompatibleCPUCapabilities => {
                f.write_str("EFER state is incompatible with CPU capabilities")
            }
            Self::XSAVEStateIncompatibleCPUCapabilities => {
                f.write_str("XSAVE state is incompatible with CPU capabilities")
            }
            Self::LinearAddressWidthDisagreesCR4 => {
                f.write_str("linear-address width disagrees with CR4")
            }
            Self::MXCSRStateDisagreesConfiguredCPU => {
                f.write_str("MXCSR state disagrees with configured CPU")
            }
            Self::MonitorStateInvalid => f.write_str("monitor state is invalid"),
            Self::GenericMSRConfigurationMismatch => {
                f.write_str("generic MSR configuration mismatch")
            }
            Self::EventStateContainsUnknownBits => {
                f.write_str("CPU event state contains unknown bits")
            }
            Self::A20MaskInvalid => f.write_str("CPU A20 mask is invalid"),
            Self::SVMStateInvalid => f.write_str("SVM state is invalid"),
            Self::SVMCapabilityDoesNotMatch => {
                f.write_str("SVM capability does not match snapshot")
            }
            Self::VMCBPointerNotPageAligned => f.write_str("VMCB pointer is not page aligned"),
            Self::EncodedCPULengthDoesNotFitU64 => {
                f.write_str("encoded CPU length does not fit u64")
            }
            Self::ModeInvalid => f.write_str("CPU mode is invalid"),
            Self::ActivityStateInvalid => f.write_str("CPU activity state is invalid"),
            Self::LastExceptionTypeInvalid => f.write_str("last exception type is invalid"),
            Self::SegmentRegisterTopologyInvalid => {
                f.write_str("CPU segment register topology is invalid")
            }
            Self::ModeConflictsControlAndSegmentState => {
                f.write_str("CPU mode conflicts with control and segment state")
            }
            Self::SelectorRPLDoesNotFitU8 => f.write_str("selector RPL does not fit u8"),
            Self::SegmentSelectorCacheInconsistent => {
                f.write_str("segment selector cache is inconsistent")
            }
            Self::SegmentCacheInvalid => f.write_str("segment cache is invalid"),
            Self::IA32XSSContainsUnsupportedStateBits => {
                f.write_str("IA32_XSS contains unsupported state bits")
            }
            Self::UINTRStateInvalid => f.write_str("UINTR state is invalid"),
            Self::AMXCapabilityDoesNotMatch => {
                f.write_str("AMX capability does not match snapshot")
            }
            Self::AMXPaletteOrStartRowInvalid => f.write_str("AMX palette or start row is invalid"),
            Self::AMXTileConfigurationInvalid => f.write_str("AMX tile configuration is invalid"),
            Self::VMCSActivityOrControlFieldInvalid => {
                f.write_str("VMCS activity or control field is invalid")
            }
            Self::VMCSTPRThresholdInvalid => f.write_str("VMCS TPR threshold is invalid"),
            Self::VMXStateInvalid => f.write_str("VMX state is invalid"),
            Self::VMCBHostEFERContainsReservedBits => {
                f.write_str("VMCB host EFER contains reserved bits")
            }
            Self::VMCBHostCR0ContainsReservedBits => {
                f.write_str("VMCB host CR0 contains reserved bits")
            }
            Self::VMCBHostCR4ContainsReservedBits => {
                f.write_str("VMCB host CR4 contains reserved bits")
            }
            Self::VMCBHostEFLAGSContainsReservedBits => {
                f.write_str("VMCB host EFLAGS contains reserved bits")
            }
            Self::VMCBVirtualInterruptPriorityInvalid => {
                f.write_str("VMCB virtual interrupt priority is invalid")
            }
        }
    }
}

impl core::error::Error for CpuSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevicesSnapshotFault {
    DeviceTimerRequestTagInvalid,
    DebugConsoleQueueLengthDoesNotFit,
    POSTCodeQueueLengthDoesNotFit,
    DebugConsoleQueueLengthDoesNotFitU32,
    POSTCodeQueueLengthDoesNotFitU32,
    PCIEnablementDoesNotMatchLiveConfiguration,
    TimerRequestLacksSchedulerBoundaryLatch,
    OutputQueueExceedsFixedCapacity,
    DeviceTimerRequestLacksSchedulerBoundaryLatch,
}

impl core::fmt::Display for DevicesSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::DeviceTimerRequestTagInvalid => {
                f.write_str("snapshot device timer request tag is invalid")
            }
            Self::DebugConsoleQueueLengthDoesNotFit => {
                f.write_str("snapshot debug-console queue length does not fit")
            }
            Self::POSTCodeQueueLengthDoesNotFit => {
                f.write_str("snapshot POST-code queue length does not fit")
            }
            Self::DebugConsoleQueueLengthDoesNotFitU32 => {
                f.write_str("snapshot debug-console queue length does not fit u32")
            }
            Self::POSTCodeQueueLengthDoesNotFitU32 => {
                f.write_str("snapshot POST-code queue length does not fit u32")
            }
            Self::PCIEnablementDoesNotMatchLiveConfiguration => {
                f.write_str("snapshot PCI enablement does not match live configuration")
            }
            Self::TimerRequestLacksSchedulerBoundaryLatch => {
                f.write_str("snapshot timer request lacks scheduler-boundary latch")
            }
            Self::OutputQueueExceedsFixedCapacity => {
                f.write_str("snapshot output queue exceeds fixed capacity")
            }
            Self::DeviceTimerRequestLacksSchedulerBoundaryLatch => {
                f.write_str("device timer request lacks scheduler-boundary latch")
            }
        }
    }
}

impl core::error::Error for DevicesSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaSnapshotFault {
    QemuProfile,
    ChannelOwnershipMismatch,
    CascadeOwnershipMismatch,
    UnsupportedDMASectionVersion,
    DisabledFlagDisagreesCommandRegister,
    TransferModeInvalid,
    TransferTypeInvalid,
}

impl core::fmt::Display for DmaSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::QemuProfile => f.write_str("QEMU DMA state requires the QEMU checkpoint format"),
            Self::ChannelOwnershipMismatch => {
                f.write_str("DMA snapshot channel ownership does not match live handlers")
            }
            Self::CascadeOwnershipMismatch => {
                f.write_str("DMA snapshot cascade ownership is invalid")
            }
            Self::UnsupportedDMASectionVersion => {
                f.write_str("unsupported DMA snapshot section version")
            }
            Self::DisabledFlagDisagreesCommandRegister => {
                f.write_str("DMA disabled flag disagrees with command register")
            }
            Self::TransferModeInvalid => f.write_str("DMA transfer mode is invalid"),
            Self::TransferTypeInvalid => f.write_str("DMA transfer type is invalid"),
        }
    }
}

impl core::error::Error for DmaSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FwCfgSnapshotFault {
    QemuCatalog,
    SlotCountDoesNotFitU64,
    DataPoolLengthDoesNotFitU64,
    FileDirectoryLengthDoesNotFitU64,
    SlotCountDoesNotFitU16,
    FileCountDoesNotFitU16,
    FwCfgCountExceedsCapacity,
    FwCfgDataPoolExceedsCapacity,
    FwCfgSlotKeyInvalid,
    FwCfgSlotRangeOverflows,
    FwCfgSlotExceedsDataPool,
    FwCfgSlotKeyDuplicated,
    FwCfgSlotRangesOverlap,
    FwCfgInvalidSelectorNonzeroOffset,
    FwCfgCurrentSelectorNoSlot,
    FwCfgCurrentOffsetExceedsSelectedEntry,
    FwCfgFileDirectoryExceedsCapacity,
    FwCfgFileDirectorySlotAbsent,
    FwCfgFileDirectorySlotLengthDisagreesMetadata,
    FwCfgFileDirectorySlotRangeOverflows,
    FwCfgFileDirectorySlotExceedsDataPool,
    FwCfgFileDirectoryDataDisagreesPool,
    FwCfgEmptyFileDirectoryFiles,
    FwCfgFileCountOverflows,
    FwCfgFileDirectoryLengthOverflows,
    FwCfgFileDirectoryShorterEntries,
    FwCfgFileDirectoryHeaderMissing,
    FwCfgFileCountDoesNotFitUsize,
    FwCfgFileDirectoryCountDisagreesMetadata,
    FwCfgFileIndexOverflows,
    FwCfgFileEntryOffsetOverflows,
    FwCfgFileEntryRangeOverflows,
    FwCfgFileEntryExceedsDirectory,
    FwCfgFileSizeMissing,
    FwCfgFileSelectorMissing,
    FwCfgFileSelectorOverflows,
    FwCfgFileSelectorDoesNotFitU16,
    FwCfgFileSelectorOutOrder,
    FwCfgFileEntrySlotAbsent,
    FwCfgFileSizeDisagreesSlot,
}

impl core::fmt::Display for FwCfgSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::QemuCatalog => {
                f.write_str("a QEMU firmware catalog requires the QEMU checkpoint format")
            }
            Self::SlotCountDoesNotFitU64 => f.write_str("slot count does not fit u64"),
            Self::DataPoolLengthDoesNotFitU64 => f.write_str("data-pool length does not fit u64"),
            Self::FileDirectoryLengthDoesNotFitU64 => {
                f.write_str("file-directory length does not fit u64")
            }
            Self::SlotCountDoesNotFitU16 => f.write_str("slot count does not fit u16"),
            Self::FileCountDoesNotFitU16 => f.write_str("file count does not fit u16"),
            Self::FwCfgCountExceedsCapacity => f.write_str("fw_cfg count exceeds capacity"),
            Self::FwCfgDataPoolExceedsCapacity => f.write_str("fw_cfg data pool exceeds capacity"),
            Self::FwCfgSlotKeyInvalid => f.write_str("fw_cfg slot key is invalid"),
            Self::FwCfgSlotRangeOverflows => f.write_str("fw_cfg slot range overflows"),
            Self::FwCfgSlotExceedsDataPool => f.write_str("fw_cfg slot exceeds data pool"),
            Self::FwCfgSlotKeyDuplicated => f.write_str("fw_cfg slot key is duplicated"),
            Self::FwCfgSlotRangesOverlap => f.write_str("fw_cfg slot ranges overlap"),
            Self::FwCfgInvalidSelectorNonzeroOffset => {
                f.write_str("fw_cfg invalid selector has a nonzero offset")
            }
            Self::FwCfgCurrentSelectorNoSlot => f.write_str("fw_cfg current selector has no slot"),
            Self::FwCfgCurrentOffsetExceedsSelectedEntry => {
                f.write_str("fw_cfg current offset exceeds selected entry")
            }
            Self::FwCfgFileDirectoryExceedsCapacity => {
                f.write_str("fw_cfg file directory exceeds capacity")
            }
            Self::FwCfgFileDirectorySlotAbsent => {
                f.write_str("fw_cfg file directory slot is absent")
            }
            Self::FwCfgFileDirectorySlotLengthDisagreesMetadata => {
                f.write_str("fw_cfg file directory slot length disagrees with metadata")
            }
            Self::FwCfgFileDirectorySlotRangeOverflows => {
                f.write_str("fw_cfg file directory slot range overflows")
            }
            Self::FwCfgFileDirectorySlotExceedsDataPool => {
                f.write_str("fw_cfg file directory slot exceeds data pool")
            }
            Self::FwCfgFileDirectoryDataDisagreesPool => {
                f.write_str("fw_cfg file directory data disagrees with pool")
            }
            Self::FwCfgEmptyFileDirectoryFiles => {
                f.write_str("fw_cfg empty file directory has files")
            }
            Self::FwCfgFileCountOverflows => f.write_str("fw_cfg file count overflows"),
            Self::FwCfgFileDirectoryLengthOverflows => {
                f.write_str("fw_cfg file directory length overflows")
            }
            Self::FwCfgFileDirectoryShorterEntries => {
                f.write_str("fw_cfg file directory is shorter than its entries")
            }
            Self::FwCfgFileDirectoryHeaderMissing => {
                f.write_str("fw_cfg file directory header is missing")
            }
            Self::FwCfgFileCountDoesNotFitUsize => {
                f.write_str("fw_cfg file count does not fit usize")
            }
            Self::FwCfgFileDirectoryCountDisagreesMetadata => {
                f.write_str("fw_cfg file directory count disagrees with metadata")
            }
            Self::FwCfgFileIndexOverflows => f.write_str("fw_cfg file index overflows"),
            Self::FwCfgFileEntryOffsetOverflows => {
                f.write_str("fw_cfg file entry offset overflows")
            }
            Self::FwCfgFileEntryRangeOverflows => f.write_str("fw_cfg file entry range overflows"),
            Self::FwCfgFileEntryExceedsDirectory => {
                f.write_str("fw_cfg file entry exceeds directory")
            }
            Self::FwCfgFileSizeMissing => f.write_str("fw_cfg file size is missing"),
            Self::FwCfgFileSelectorMissing => f.write_str("fw_cfg file selector is missing"),
            Self::FwCfgFileSelectorOverflows => f.write_str("fw_cfg file selector overflows"),
            Self::FwCfgFileSelectorDoesNotFitU16 => {
                f.write_str("fw_cfg file selector does not fit u16")
            }
            Self::FwCfgFileSelectorOutOrder => f.write_str("fw_cfg file selector is out of order"),
            Self::FwCfgFileEntrySlotAbsent => f.write_str("fw_cfg file entry slot is absent"),
            Self::FwCfgFileSizeDisagreesSlot => {
                f.write_str("fw_cfg file size disagrees with its slot")
            }
        }
    }
}

impl core::error::Error for FwCfgSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HpetSnapshotFault {
    QemuProfile,
    UnsupportedHPETSectionVersion,
}

impl core::fmt::Display for HpetSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::QemuProfile => {
                f.write_str("native snapshot format does not encode QEMU HPET mode")
            }
            Self::UnsupportedHPETSectionVersion => {
                f.write_str("unsupported HPET snapshot section version")
            }
        }
    }
}

impl core::error::Error for HpetSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoApicSnapshotFault {
    QemuProfile,
    PendingQueueCountTooLarge,
    PendingQueueExceedsCapacity,
    UnsupportedIOAPICSectionVersion,
    PendingQueueCapacityExceedsBounds,
    MMIOConfigurationDoesNotMatchLiveTopology,
    IDExceedsCapability,
    PinStateExceedsCapability,
    RedirectionEntryContainsReservedBits,
    DeliveryModeDoesNotFit,
    VectorDoesNotFit,
    DestinationDoesNotFit,
    DeliveryModeReserved,
    InterruptVectorInvalid,
    EdgeTriggeredRouteRemoteIRRSet,
    DestinationExceedsCapability,
    PendingDeliveryInvalid,
}

impl core::fmt::Display for IoApicSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::QemuProfile => {
                f.write_str("native snapshot format does not encode QEMU IOAPIC mode")
            }
            Self::PendingQueueCountTooLarge => {
                f.write_str("IOAPIC pending queue count is too large")
            }
            Self::PendingQueueExceedsCapacity => {
                f.write_str("IOAPIC pending queue exceeds capacity")
            }
            Self::UnsupportedIOAPICSectionVersion => {
                f.write_str("unsupported IOAPIC snapshot section version")
            }
            Self::PendingQueueCapacityExceedsBounds => {
                f.write_str("IOAPIC pending queue capacity exceeds snapshot bounds")
            }
            Self::MMIOConfigurationDoesNotMatchLiveTopology => {
                f.write_str("IOAPIC MMIO configuration does not match live topology")
            }
            Self::IDExceedsCapability => f.write_str("IOAPIC ID exceeds capability"),
            Self::PinStateExceedsCapability => f.write_str("IOAPIC pin state exceeds capability"),
            Self::RedirectionEntryContainsReservedBits => {
                f.write_str("IOAPIC redirection entry contains reserved bits")
            }
            Self::DeliveryModeDoesNotFit => f.write_str("IOAPIC delivery mode does not fit"),
            Self::VectorDoesNotFit => f.write_str("IOAPIC vector does not fit"),
            Self::DestinationDoesNotFit => f.write_str("IOAPIC destination does not fit"),
            Self::DeliveryModeReserved => f.write_str("IOAPIC delivery mode is reserved"),
            Self::InterruptVectorInvalid => f.write_str("IOAPIC interrupt vector is invalid"),
            Self::EdgeTriggeredRouteRemoteIRRSet => {
                f.write_str("IOAPIC edge-triggered route has remote IRR set")
            }
            Self::DestinationExceedsCapability => {
                f.write_str("IOAPIC destination exceeds capability")
            }
            Self::PendingDeliveryInvalid => f.write_str("IOAPIC pending delivery is invalid"),
        }
    }
}

impl core::error::Error for IoApicSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoBusSnapshotFault {
    IOMappingBaseNotCanonicallyAligned,
    IOMappingRangeOverflows,
    IOMappingRangeExceedsPortSpace,
    PCIMemoryBARNotCanonicallyAligned,
    PCIMemoryBARRangeOverflows,
    MappingFlagAndBasesAreIncoherent,
    Port92hResetReasonInvalid,
    Port92hCannotCarryHardwareResetRequest,
    LiveACPIPortRegistrationStateIncoherent,
    VGAMappingFlagAndBasesAreIncoherent,
}

impl core::fmt::Display for IoBusSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::IOMappingBaseNotCanonicallyAligned => {
                f.write_str("snapshot I/O mapping base is not canonically aligned")
            }
            Self::IOMappingRangeOverflows => f.write_str("snapshot I/O mapping range overflows"),
            Self::IOMappingRangeExceedsPortSpace => {
                f.write_str("snapshot I/O mapping range exceeds the port space")
            }
            Self::PCIMemoryBARNotCanonicallyAligned => {
                f.write_str("snapshot PCI memory BAR is not canonically aligned")
            }
            Self::PCIMemoryBARRangeOverflows => {
                f.write_str("snapshot PCI memory BAR range overflows")
            }
            Self::MappingFlagAndBasesAreIncoherent => {
                f.write_str("snapshot mapping flag and bases are incoherent")
            }
            Self::Port92hResetReasonInvalid => {
                f.write_str("snapshot port 92h reset reason is invalid")
            }
            Self::Port92hCannotCarryHardwareResetRequest => {
                f.write_str("port 92h cannot carry a hardware reset request")
            }
            Self::LiveACPIPortRegistrationStateIncoherent => {
                f.write_str("live ACPI port registration state is incoherent")
            }
            Self::VGAMappingFlagAndBasesAreIncoherent => {
                f.write_str("snapshot VGA mapping flag and bases are incoherent")
            }
        }
    }
}

impl core::error::Error for IoBusSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyboardSnapshotFault {
    ControllerQueueExceedsCapacity,
    ControllerQueueSourceInvalid,
    RingCountTooLarge,
    MouseRingCountTooLarge,
    ControllerQueueCountTooLarge,
    ControllerQueueExceedsCapacityEncoding,
    TimerHandleTooLarge,
    UnsupportedKeyboardSectionVersion,
    TimerHandleDoesNotFitUsize,
    TypeDoesNotMatchLiveTopology,
    MouseTypeDoesNotMatchLiveTopology,
    RingCapacityExceedsBounds,
    RingHeadOrCountExceedsCapacity,
    RingIndexOverflows,
    RingHeadTooLarge,
    RingIndexInvalid,
    CommandParameterStateInvalid,
    ScancodeSetInvalid,
    TypeInvalid,
    TimerPendingStateInvalid,
    AuxiliaryBufferFlagRequiresOutputData,
    MouseParameterCommandInvalid,
    ArmedTimerNoRegisteredHandle,
    TypematicStateInvalid,
    LEDStateInvalid,
    MouseTypeInvalid,
    MouseStateInvalid,
    HardwareResetRequestInvalid,
    ResetReasonInvalid,
}

impl core::fmt::Display for KeyboardSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ControllerQueueExceedsCapacity => {
                f.write_str("keyboard controller queue exceeds capacity")
            }
            Self::ControllerQueueSourceInvalid => {
                f.write_str("keyboard controller queue source is invalid")
            }
            Self::RingCountTooLarge => f.write_str("keyboard ring count is too large"),
            Self::MouseRingCountTooLarge => f.write_str("mouse ring count is too large"),
            Self::ControllerQueueCountTooLarge => {
                f.write_str("controller queue count is too large")
            }
            Self::ControllerQueueExceedsCapacityEncoding => {
                f.write_str("controller queue exceeds capacity")
            }
            Self::TimerHandleTooLarge => f.write_str("timer handle is too large"),
            Self::UnsupportedKeyboardSectionVersion => {
                f.write_str("unsupported keyboard snapshot section version")
            }
            Self::TimerHandleDoesNotFitUsize => f.write_str("timer handle does not fit usize"),
            Self::TypeDoesNotMatchLiveTopology => {
                f.write_str("keyboard type does not match live topology")
            }
            Self::MouseTypeDoesNotMatchLiveTopology => {
                f.write_str("mouse type does not match live topology")
            }
            Self::RingCapacityExceedsBounds => {
                f.write_str("keyboard ring capacity exceeds snapshot bounds")
            }
            Self::RingHeadOrCountExceedsCapacity => {
                f.write_str("keyboard ring head or count exceeds capacity")
            }
            Self::RingIndexOverflows => f.write_str("keyboard ring index overflows"),
            Self::RingHeadTooLarge => f.write_str("keyboard ring head is too large"),
            Self::RingIndexInvalid => f.write_str("keyboard ring index is invalid"),
            Self::CommandParameterStateInvalid => {
                f.write_str("keyboard command parameter state is invalid")
            }
            Self::ScancodeSetInvalid => f.write_str("keyboard scancode set is invalid"),
            Self::TypeInvalid => f.write_str("keyboard type is invalid"),
            Self::TimerPendingStateInvalid => {
                f.write_str("keyboard timer pending state is invalid")
            }
            Self::AuxiliaryBufferFlagRequiresOutputData => {
                f.write_str("keyboard auxiliary buffer flag requires output data")
            }
            Self::MouseParameterCommandInvalid => {
                f.write_str("keyboard mouse parameter command is invalid")
            }
            Self::ArmedTimerNoRegisteredHandle => {
                f.write_str("keyboard armed timer has no registered handle")
            }
            Self::TypematicStateInvalid => f.write_str("keyboard typematic state is invalid"),
            Self::LEDStateInvalid => f.write_str("keyboard LED state is invalid"),
            Self::MouseTypeInvalid => f.write_str("mouse type is invalid"),
            Self::MouseStateInvalid => f.write_str("mouse state is invalid"),
            Self::HardwareResetRequestInvalid => {
                f.write_str("keyboard hardware reset request is invalid")
            }
            Self::ResetReasonInvalid => f.write_str("keyboard reset reason is invalid"),
        }
    }
}

impl core::error::Error for KeyboardSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LapicSnapshotFault {
    QemuProfile,
    FIFOShapeInvalid,
    IPICountOverflows,
    CPUControlFIFOHole,
    IPIFIFOHole,
    CPUControlCountOverflows,
    BaseNotPageAligned,
    XAPICCapabilityMismatch,
    XAPICExtensionsAreInvalid,
    APICIDMismatch,
    CPUTopologyMismatch,
    VersionCapabilityMismatch,
    LegacyLAPICSpuriousVectorInvalid,
    TPRReservedBits,
    LDRReservedBits,
    DFRReservedBits,
    InterruptRegistersContainReservedLowVectors,
    TimerDivisorInvalid,
    TSCDeadlineCapabilityMismatch,
    TimerSelectsTSCDeadlineModeCPUDoesNotSupport,
    VMXTimerRateInvalid,
    CPUControlEventTagInvalid,
    PendingEOIContainsReservedLowVector,
    AuxiliaryTimerNoRegisteredSchedulerOwner,
    TimerCannotActivateAndDeactivateSimultaneously,
    ActivationRequestNoActiveTimer,
    TimerActivationDisagreesProgrammingEpoch,
    TSCDeadlineActivationIncoherent,
    TimerStateInconsistent,
    VMXTimerEpochOverflows,
    VMXTimerFireEpochInvalid,
    TimerHandleOverflows,
    TimerHandleDoesNotFitHost,
    ModeInvalid,
    LVTIndexInvalid,
    LVTInvalidReservedState,
    PendingIPIEncodingInvalid,
    PendingIPIDestinationInvalid,
}

impl core::fmt::Display for LapicSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::QemuProfile => {
                f.write_str("the native LAPIC snapshot does not encode the QEMU profile")
            }
            Self::FIFOShapeInvalid => f.write_str("LAPIC FIFO shape is invalid"),
            Self::IPICountOverflows => f.write_str("LAPIC IPI count overflows"),
            Self::CPUControlFIFOHole => f.write_str("LAPIC CPU-control FIFO has a hole"),
            Self::IPIFIFOHole => f.write_str("LAPIC IPI FIFO has a hole"),
            Self::CPUControlCountOverflows => f.write_str("LAPIC CPU-control count overflows"),
            Self::BaseNotPageAligned => f.write_str("LAPIC base is not page aligned"),
            Self::XAPICCapabilityMismatch => f.write_str("LAPIC xAPIC capability mismatch"),
            Self::XAPICExtensionsAreInvalid => f.write_str("LAPIC xAPIC extensions are invalid"),
            Self::APICIDMismatch => f.write_str("LAPIC APIC ID mismatch"),
            Self::CPUTopologyMismatch => f.write_str("LAPIC CPU topology mismatch"),
            Self::VersionCapabilityMismatch => f.write_str("LAPIC version capability mismatch"),
            Self::LegacyLAPICSpuriousVectorInvalid => {
                f.write_str("legacy LAPIC spurious vector is invalid")
            }
            Self::TPRReservedBits => f.write_str("LAPIC TPR has reserved bits"),
            Self::LDRReservedBits => f.write_str("LAPIC LDR has reserved bits"),
            Self::DFRReservedBits => f.write_str("LAPIC DFR has reserved bits"),
            Self::InterruptRegistersContainReservedLowVectors => {
                f.write_str("LAPIC interrupt registers contain reserved low vectors")
            }
            Self::TimerDivisorInvalid => f.write_str("LAPIC timer divisor is invalid"),
            Self::TSCDeadlineCapabilityMismatch => {
                f.write_str("LAPIC TSC deadline capability mismatch")
            }
            Self::TimerSelectsTSCDeadlineModeCPUDoesNotSupport => {
                f.write_str("LAPIC timer selects TSC-deadline mode the CPU does not support")
            }
            Self::VMXTimerRateInvalid => f.write_str("LAPIC VMX timer rate is invalid"),
            Self::CPUControlEventTagInvalid => {
                f.write_str("LAPIC CPU-control event tag is invalid")
            }
            Self::PendingEOIContainsReservedLowVector => {
                f.write_str("LAPIC pending EOI contains a reserved low vector")
            }
            Self::AuxiliaryTimerNoRegisteredSchedulerOwner => {
                f.write_str("LAPIC auxiliary timer has no registered scheduler owner")
            }
            Self::TimerCannotActivateAndDeactivateSimultaneously => {
                f.write_str("LAPIC timer cannot activate and deactivate simultaneously")
            }
            Self::ActivationRequestNoActiveTimer => {
                f.write_str("LAPIC activation request has no active timer")
            }
            Self::TimerActivationDisagreesProgrammingEpoch => {
                f.write_str("LAPIC timer activation disagrees with its programming epoch")
            }
            Self::TSCDeadlineActivationIncoherent => {
                f.write_str("LAPIC TSC-deadline activation is incoherent")
            }
            Self::TimerStateInconsistent => f.write_str("LAPIC timer state is inconsistent"),
            Self::VMXTimerEpochOverflows => f.write_str("LAPIC VMX timer epoch overflows"),
            Self::VMXTimerFireEpochInvalid => f.write_str("LAPIC VMX timer fire epoch is invalid"),
            Self::TimerHandleOverflows => f.write_str("LAPIC timer handle overflows"),
            Self::TimerHandleDoesNotFitHost => f.write_str("LAPIC timer handle does not fit host"),
            Self::ModeInvalid => f.write_str("LAPIC mode is invalid"),
            Self::LVTIndexInvalid => f.write_str("LAPIC LVT index is invalid"),
            Self::LVTInvalidReservedState => f.write_str("LAPIC LVT has invalid reserved state"),
            Self::PendingIPIEncodingInvalid => f.write_str("LAPIC pending IPI encoding is invalid"),
            Self::PendingIPIDestinationInvalid => {
                f.write_str("LAPIC pending IPI destination is invalid")
            }
        }
    }
}

impl core::error::Error for LapicSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemorySnapshotFault {
    GuestBlockConversionFailed,
    ResidentBlockOffsetOverflow,
    ResidentSlotConversionFailed,
    BlockSizeZero,
    BlockCountOverflow,
    GuestBlockOutRange,
    GuestBlockOffsetOverflow,
    GuestBlockStartsBeyondGuestRAM,
    ResidentSlotOutRange,
    LogicalBlockExceedsSlot,
    ResidentSlotOffsetOverflow,
    ResidentSlotLengthOverflow,
    ResidentSlotExceedsHostBacking,
    ResidentBlockOffsetUnaligned,
    OverflowOffsetOverflow,
    OverflowOffsetConversionFailed,
    BlockCountConversionFailed,
    ResidentCapacityConversionFailed,
    MemoryGeometryDoesNotMatchMachine,
    UsedBlockCountConversionFailed,
    UsedBlockCountOutRange,
    SwapCursorConversionFailed,
    SwapCursorOutRange,
    ResidentSlotsAreNotUnique,
    ResidentSlotsDoNotFormDenseUsedPrefix,
    FinalSlotTailOverflow,
}

impl core::fmt::Display for MemorySnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::GuestBlockConversionFailed => {
                f.write_str("snapshot guest block conversion failed")
            }
            Self::ResidentBlockOffsetOverflow => {
                f.write_str("snapshot resident block offset overflow")
            }
            Self::ResidentSlotConversionFailed => {
                f.write_str("snapshot resident slot conversion failed")
            }
            Self::BlockSizeZero => f.write_str("snapshot block size is zero"),
            Self::BlockCountOverflow => f.write_str("snapshot block count overflow"),
            Self::GuestBlockOutRange => f.write_str("snapshot guest block is out of range"),
            Self::GuestBlockOffsetOverflow => f.write_str("snapshot guest block offset overflow"),
            Self::GuestBlockStartsBeyondGuestRAM => {
                f.write_str("snapshot guest block starts beyond guest RAM")
            }
            Self::ResidentSlotOutRange => f.write_str("snapshot resident slot is out of range"),
            Self::LogicalBlockExceedsSlot => f.write_str("snapshot logical block exceeds slot"),
            Self::ResidentSlotOffsetOverflow => {
                f.write_str("snapshot resident slot offset overflow")
            }
            Self::ResidentSlotLengthOverflow => {
                f.write_str("snapshot resident slot length overflow")
            }
            Self::ResidentSlotExceedsHostBacking => {
                f.write_str("snapshot resident slot exceeds host backing")
            }
            Self::ResidentBlockOffsetUnaligned => {
                f.write_str("snapshot resident block offset is unaligned")
            }
            Self::OverflowOffsetOverflow => f.write_str("snapshot overflow offset overflow"),
            Self::OverflowOffsetConversionFailed => {
                f.write_str("snapshot overflow offset conversion failed")
            }
            Self::BlockCountConversionFailed => {
                f.write_str("snapshot block count conversion failed")
            }
            Self::ResidentCapacityConversionFailed => {
                f.write_str("snapshot resident capacity conversion failed")
            }
            Self::MemoryGeometryDoesNotMatchMachine => {
                f.write_str("snapshot memory geometry does not match machine")
            }
            Self::UsedBlockCountConversionFailed => {
                f.write_str("snapshot used block count conversion failed")
            }
            Self::UsedBlockCountOutRange => {
                f.write_str("snapshot used block count is out of range")
            }
            Self::SwapCursorConversionFailed => {
                f.write_str("snapshot swap cursor conversion failed")
            }
            Self::SwapCursorOutRange => f.write_str("snapshot swap cursor is out of range"),
            Self::ResidentSlotsAreNotUnique => {
                f.write_str("snapshot resident slots are not unique")
            }
            Self::ResidentSlotsDoNotFormDenseUsedPrefix => {
                f.write_str("snapshot resident slots do not form a dense used prefix")
            }
            Self::FinalSlotTailOverflow => f.write_str("snapshot final slot tail overflow"),
        }
    }
}

impl core::error::Error for MemorySnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcSystemSnapshotFault {
    ValueDoesNotFitU32,
    ValueDoesNotFitU64,
    LAPICTimerCapacityDoesNotFitUsize,
    SerialTimerOwnerOutRange,
    LAPICTimerOwnerOutRange,
    HDSeekTimerOwnerOutRange,
    HPETTimerOwnerOutRange,
    FixedTimerOwnerArgument,
    SerialTimerOwnerArgumentTooLarge,
    LAPICTimerOwnerArgumentTooLarge,
    HDSeekTimerOwnerArgumentTooLarge,
    HPETTimerOwnerArgumentTooLarge,
    UnknownTimerOwnerTag,
    TimerIdentifierNonzeroBytesAfterTerminator,
    TimerIdentifierNotTerminated,
    ConfiguredIPSZero,
    TimerCountOutRange,
    FiredTimerQueueCountOutRange,
    CountdownStateInconsistent,
    TimerEpochOverflows,
    NextCountdownEventOverflows,
    A20StateAndMaskDisagree,
    TimerOutsideRegisteredRangeCarriesLiveState,
    NullTimerStateInconsistent,
    UnusedTimerLiveState,
    NonNullTimerUsesNullOwner,
    TimerOwnerRegisteredMoreOnce,
    TimerPeriodZero,
    ActiveTimerDeadlineNotFuture,
    ActiveTimerPrecedesNextCountdownEvent,
    TriggeredTimerOutRange,
    TriggeredTimerNotRegistered,
    NullTimerCannotBePendingDispatch,
    FiredTimerCountZero,
    FiredTimerOwnerDuplicated,
    FiredTimerOwnerDoesNotMapRegisteredTimer,
    UnsupportedPCSystemSectionVersion,
    ConfiguredIPSDoesNotMatch,
    ProcessorResetRequestInvalid,
    TimerCapacityDoesNotMatch,
    TimerFlagsContainUnknownBits,
    TimerHandleOutsideRegisteredRange,
    TimerHandleOutRange,
    TimerHandleNamesUnusedSlot,
    TimerHandleOwnerDoesNotMatch,
}

impl core::fmt::Display for PcSystemSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ValueDoesNotFitU32 => f.write_str("snapshot value does not fit in u32"),
            Self::ValueDoesNotFitU64 => f.write_str("snapshot value does not fit in u64"),
            Self::LAPICTimerCapacityDoesNotFitUsize => {
                f.write_str("LAPIC timer capacity does not fit in usize")
            }
            Self::SerialTimerOwnerOutRange => f.write_str("serial timer owner is out of range"),
            Self::LAPICTimerOwnerOutRange => f.write_str("LAPIC timer owner is out of range"),
            Self::HDSeekTimerOwnerOutRange => f.write_str("HD seek timer owner is out of range"),
            Self::HPETTimerOwnerOutRange => f.write_str("HPET timer owner is out of range"),
            Self::FixedTimerOwnerArgument => f.write_str("fixed timer owner has an argument"),
            Self::SerialTimerOwnerArgumentTooLarge => {
                f.write_str("serial timer owner argument is too large")
            }
            Self::LAPICTimerOwnerArgumentTooLarge => {
                f.write_str("LAPIC timer owner argument is too large")
            }
            Self::HDSeekTimerOwnerArgumentTooLarge => {
                f.write_str("HD seek timer owner argument is too large")
            }
            Self::HPETTimerOwnerArgumentTooLarge => {
                f.write_str("HPET timer owner argument is too large")
            }
            Self::UnknownTimerOwnerTag => f.write_str("unknown timer owner tag"),
            Self::TimerIdentifierNonzeroBytesAfterTerminator => {
                f.write_str("timer identifier has nonzero bytes after its terminator")
            }
            Self::TimerIdentifierNotTerminated => f.write_str("timer identifier is not terminated"),
            Self::ConfiguredIPSZero => f.write_str("configured IPS is zero"),
            Self::TimerCountOutRange => f.write_str("timer count is out of range"),
            Self::FiredTimerQueueCountOutRange => {
                f.write_str("fired timer queue count is out of range")
            }
            Self::CountdownStateInconsistent => f.write_str("countdown state is inconsistent"),
            Self::TimerEpochOverflows => f.write_str("timer epoch overflows"),
            Self::NextCountdownEventOverflows => f.write_str("next countdown event overflows"),
            Self::A20StateAndMaskDisagree => f.write_str("A20 state and mask disagree"),
            Self::TimerOutsideRegisteredRangeCarriesLiveState => {
                f.write_str("timer outside registered range carries live state")
            }
            Self::NullTimerStateInconsistent => f.write_str("null timer state is inconsistent"),
            Self::UnusedTimerLiveState => f.write_str("unused timer has live state"),
            Self::NonNullTimerUsesNullOwner => f.write_str("non-null timer uses null owner"),
            Self::TimerOwnerRegisteredMoreOnce => {
                f.write_str("timer owner is registered more than once")
            }
            Self::TimerPeriodZero => f.write_str("timer period is zero"),
            Self::ActiveTimerDeadlineNotFuture => {
                f.write_str("active timer deadline is not in the future")
            }
            Self::ActiveTimerPrecedesNextCountdownEvent => {
                f.write_str("active timer precedes the next countdown event")
            }
            Self::TriggeredTimerOutRange => f.write_str("triggered timer is out of range"),
            Self::TriggeredTimerNotRegistered => f.write_str("triggered timer is not registered"),
            Self::NullTimerCannotBePendingDispatch => {
                f.write_str("null timer cannot be pending for dispatch")
            }
            Self::FiredTimerCountZero => f.write_str("fired timer count is zero"),
            Self::FiredTimerOwnerDuplicated => f.write_str("fired timer owner is duplicated"),
            Self::FiredTimerOwnerDoesNotMapRegisteredTimer => {
                f.write_str("fired timer owner does not map to a registered timer")
            }
            Self::UnsupportedPCSystemSectionVersion => {
                f.write_str("unsupported PC-system section version")
            }
            Self::ConfiguredIPSDoesNotMatch => f.write_str("configured IPS does not match"),
            Self::ProcessorResetRequestInvalid => f.write_str("processor reset request is invalid"),
            Self::TimerCapacityDoesNotMatch => f.write_str("timer capacity does not match"),
            Self::TimerFlagsContainUnknownBits => f.write_str("timer flags contain unknown bits"),
            Self::TimerHandleOutsideRegisteredRange => {
                f.write_str("timer handle is outside the registered range")
            }
            Self::TimerHandleOutRange => f.write_str("timer handle is out of range"),
            Self::TimerHandleNamesUnusedSlot => f.write_str("timer handle names an unused slot"),
            Self::TimerHandleOwnerDoesNotMatch => f.write_str("timer handle owner does not match"),
        }
    }
}

impl core::error::Error for PcSystemSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PciSnapshotFault {
    QemuProfile,
    I440FXPCIIdentityDoesNotMatchLiveConfiguration,
    I440FXConfigSizeDoesNotFitU64,
    I440FXDRBASizeDoesNotFitU64,
    I440FXBodyExceedsSectionBound,
    I440FXDRAMDetectionBitsDoNotMatchDRBAState,
}

impl core::fmt::Display for PciSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::QemuProfile => {
                f.write_str("QEMU PCI chipset state requires the QEMU checkpoint format")
            }
            Self::I440FXPCIIdentityDoesNotMatchLiveConfiguration => {
                f.write_str("snapshot i440FX PCI identity does not match live configuration")
            }
            Self::I440FXConfigSizeDoesNotFitU64 => {
                f.write_str("i440FX config size does not fit u64")
            }
            Self::I440FXDRBASizeDoesNotFitU64 => f.write_str("i440FX DRBA size does not fit u64"),
            Self::I440FXBodyExceedsSectionBound => {
                f.write_str("i440FX snapshot body exceeds section bound")
            }
            Self::I440FXDRAMDetectionBitsDoNotMatchDRBAState => {
                f.write_str("i440FX DRAM-detection bits do not match DRBA state")
            }
        }
    }
}

impl core::error::Error for PciSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PciIdeSnapshotFault {
    PCIIDEIdentityDoesNotMatchLiveConfiguration,
    BMDMABufferTopDoesNotFitU64,
    BMDMABufferIndexDoesNotFitU64,
    BMDMATimerHandleDoesNotFitU32,
    BMDMATimerHandleDoesNotFitUsize,
    BMDMATimerHandleOutsideSchedulerCapacity,
    AbsentBMDMATimerHandleNonzeroValue,
    BMDMAStatusContainsReservedBits,
    BMDMAActiveStatusDoesNotMatchCommandState,
    BMDMAPRDPointerNotDwordAligned,
    BMDMABufferCursorsAreOutsideFixedBuffer,
    BMDMADeferredTimerRequestDelayInvalid,
    BMDMADeferredTimerRequestWrongOwner,
    AbsentBMDMADeferredTimerRequestNonzeroDelay,
    PCIIDEConfigSizeDoesNotFitU64,
    BMDMABufferSizeDoesNotFitU64,
    PCIIDEBodyExceedsSectionBound,
    PCIIDEBAR4BaseNot16ByteAligned,
    PCIIDEBAR4EncodingInvalid,
    PCIIDEChannelsShareTimerHandle,
}

impl core::fmt::Display for PciIdeSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::PCIIDEIdentityDoesNotMatchLiveConfiguration => {
                f.write_str("snapshot PCI IDE identity does not match live configuration")
            }
            Self::BMDMABufferTopDoesNotFitU64 => f.write_str("BM-DMA buffer top does not fit u64"),
            Self::BMDMABufferIndexDoesNotFitU64 => {
                f.write_str("BM-DMA buffer index does not fit u64")
            }
            Self::BMDMATimerHandleDoesNotFitU32 => {
                f.write_str("BM-DMA timer handle does not fit u32")
            }
            Self::BMDMATimerHandleDoesNotFitUsize => {
                f.write_str("BM-DMA timer handle does not fit usize")
            }
            Self::BMDMATimerHandleOutsideSchedulerCapacity => {
                f.write_str("BM-DMA timer handle is outside scheduler capacity")
            }
            Self::AbsentBMDMATimerHandleNonzeroValue => {
                f.write_str("absent BM-DMA timer handle has a nonzero value")
            }
            Self::BMDMAStatusContainsReservedBits => {
                f.write_str("BM-DMA status contains reserved bits")
            }
            Self::BMDMAActiveStatusDoesNotMatchCommandState => {
                f.write_str("BM-DMA active status does not match command state")
            }
            Self::BMDMAPRDPointerNotDwordAligned => {
                f.write_str("BM-DMA PRD pointer is not dword aligned")
            }
            Self::BMDMABufferCursorsAreOutsideFixedBuffer => {
                f.write_str("BM-DMA buffer cursors are outside the fixed buffer")
            }
            Self::BMDMADeferredTimerRequestDelayInvalid => {
                f.write_str("BM-DMA deferred timer request delay is invalid")
            }
            Self::BMDMADeferredTimerRequestWrongOwner => {
                f.write_str("BM-DMA deferred timer request has the wrong owner")
            }
            Self::AbsentBMDMADeferredTimerRequestNonzeroDelay => {
                f.write_str("absent BM-DMA deferred timer request has a nonzero delay")
            }
            Self::PCIIDEConfigSizeDoesNotFitU64 => {
                f.write_str("PCI IDE config size does not fit u64")
            }
            Self::BMDMABufferSizeDoesNotFitU64 => {
                f.write_str("BM-DMA buffer size does not fit u64")
            }
            Self::PCIIDEBodyExceedsSectionBound => {
                f.write_str("PCI IDE snapshot body exceeds section bound")
            }
            Self::PCIIDEBAR4BaseNot16ByteAligned => {
                f.write_str("snapshot PCI IDE BAR4 base is not 16-byte aligned")
            }
            Self::PCIIDEBAR4EncodingInvalid => {
                f.write_str("snapshot PCI IDE BAR4 encoding is invalid")
            }
            Self::PCIIDEChannelsShareTimerHandle => {
                f.write_str("snapshot PCI IDE channels share a timer handle")
            }
        }
    }
}

impl core::error::Error for PciIdeSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PciIsaSnapshotFault {
    PIIX3PCIIdentityDoesNotMatchLiveConfiguration,
    PIIX3ConfigSizeDoesNotFitU64,
    PIIX3BodyExceedsSectionBound,
    PIIX3ResetReasonInvalid,
    PIIX3DeviceFunctionDoesNotMatchLiveTopology,
    PIIX3PIRQRouteUsesReservedBits,
    PIIX3PIRQRouteSelectsInvalidIRQ,
    PIIX3ELCRContainsFixedEdgeTriggeredBits,
    PIIX3ResetRegisterContainsReservedBits,
}

impl core::fmt::Display for PciIsaSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::PIIX3PCIIdentityDoesNotMatchLiveConfiguration => {
                f.write_str("snapshot PIIX3 PCI identity does not match live configuration")
            }
            Self::PIIX3ConfigSizeDoesNotFitU64 => f.write_str("PIIX3 config size does not fit u64"),
            Self::PIIX3BodyExceedsSectionBound => {
                f.write_str("PIIX3 snapshot body exceeds section bound")
            }
            Self::PIIX3ResetReasonInvalid => f.write_str("snapshot PIIX3 reset reason is invalid"),
            Self::PIIX3DeviceFunctionDoesNotMatchLiveTopology => {
                f.write_str("snapshot PIIX3 device/function does not match live topology")
            }
            Self::PIIX3PIRQRouteUsesReservedBits => {
                f.write_str("snapshot PIIX3 PIRQ route uses reserved bits")
            }
            Self::PIIX3PIRQRouteSelectsInvalidIRQ => {
                f.write_str("snapshot PIIX3 PIRQ route selects an invalid IRQ")
            }
            Self::PIIX3ELCRContainsFixedEdgeTriggeredBits => {
                f.write_str("snapshot PIIX3 ELCR contains fixed edge-triggered bits")
            }
            Self::PIIX3ResetRegisterContainsReservedBits => {
                f.write_str("snapshot PIIX3 reset register contains reserved bits")
            }
        }
    }
}

impl core::error::Error for PciIsaSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PicSnapshotFault {
    QemuProfile,
    UnsupportedPICSectionVersion,
    ChipTopologyDoesNotMatch,
    StateMalformed,
    ForwardingIRQInvalid,
}

impl core::fmt::Display for PicSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::QemuProfile => f.write_str("QEMU 8259 state requires the QEMU checkpoint format"),
            Self::UnsupportedPICSectionVersion => {
                f.write_str("unsupported PIC snapshot section version")
            }
            Self::ChipTopologyDoesNotMatch => f.write_str("PIC chip topology does not match"),
            Self::StateMalformed => f.write_str("PIC state is malformed"),
            Self::ForwardingIRQInvalid => f.write_str("PIC forwarding IRQ is invalid"),
        }
    }
}

impl core::error::Error for PicSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PitSnapshotFault {
    QemuProfile,
    CounterCountExceedsImplementationBound,
    CounterCountDoesNotFitU64,
    UnsupportedPITSectionVersion,
    RealtimeConfigurationDoesNotMatch,
    TimerHandleDoesNotFitU64,
    TimerHandleDoesNotFitUsize,
    ReadWriteStateOutRange,
    ModeOutRange,
    ReadWriteModeOutRange,
    LatchedStatusInvalid,
    BCDCountOutRange,
    IcountRemainderInvalid,
    TickRemainderInvalid,
}

impl core::fmt::Display for PitSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::QemuProfile => {
                f.write_str("native snapshot format does not encode QEMU PIT timing")
            }
            Self::CounterCountExceedsImplementationBound => {
                f.write_str("PIT counter count exceeds implementation bound")
            }
            Self::CounterCountDoesNotFitU64 => f.write_str("PIT counter count does not fit u64"),
            Self::UnsupportedPITSectionVersion => f.write_str("unsupported PIT section version"),
            Self::RealtimeConfigurationDoesNotMatch => {
                f.write_str("PIT realtime configuration does not match")
            }
            Self::TimerHandleDoesNotFitU64 => f.write_str("PIT timer handle does not fit u64"),
            Self::TimerHandleDoesNotFitUsize => f.write_str("PIT timer handle does not fit usize"),
            Self::ReadWriteStateOutRange => f.write_str("PIT read/write state is out of range"),
            Self::ModeOutRange => f.write_str("PIT mode is out of range"),
            Self::ReadWriteModeOutRange => f.write_str("PIT read/write mode is out of range"),
            Self::LatchedStatusInvalid => f.write_str("PIT latched status is invalid"),
            Self::BCDCountOutRange => f.write_str("PIT BCD count is out of range"),
            Self::IcountRemainderInvalid => f.write_str("PIT icount remainder is invalid"),
            Self::TickRemainderInvalid => f.write_str("PIT tick remainder is invalid"),
        }
    }
}

impl core::error::Error for PitSnapshotFault {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SerialSnapshotFault {
    QemuProfile,
    CountExceedsImplementationBound,
    CountDoesNotFitU32,
    RingLengthExceedsLiveCapacity,
    TimerHandleDoesNotFitU64,
    TimerHandleDoesNotFitUsize,
    FIFOTimeoutDelayMustBeNonzero,
    FIFOTimeoutArmedWithoutReceiveData,
    FIFOTriggerInvalid,
    FIFOTimeoutArmedAtReceiveTrigger,
    FIFOsContainDataWhileFIFOModeDisabled,
    InterruptIdentifierInvalid,
    DivisorOrLineFormatInvalid,
    RXFIFOLengthDoesNotFitU64,
    TXFIFOLengthDoesNotFitU64,
    TXOutputLengthDoesNotFitU64,
    PortTopologyDoesNotMatchLiveConfiguration,
    LineWordLengthSelectorInvalid,
    LivePortCountExceedsControllerCapacity,
    SectionVersionUnsupported,
    PortCountDoesNotFitUsize,
    ConfiguredPortCountDoesNotMatchLiveConfiguration,
    LivePortTopologyIncomplete,
}

impl core::fmt::Display for SerialSnapshotFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::QemuProfile => {
                f.write_str("QEMU serial state requires the QEMU checkpoint format")
            }
            Self::CountExceedsImplementationBound => {
                f.write_str("serial snapshot count exceeds implementation bound")
            }
            Self::CountDoesNotFitU32 => f.write_str("serial snapshot count does not fit u32"),
            Self::RingLengthExceedsLiveCapacity => {
                f.write_str("serial snapshot ring length exceeds live capacity")
            }
            Self::TimerHandleDoesNotFitU64 => f.write_str("serial timer handle does not fit u64"),
            Self::TimerHandleDoesNotFitUsize => {
                f.write_str("serial timer handle does not fit usize")
            }
            Self::FIFOTimeoutDelayMustBeNonzero => {
                f.write_str("serial FIFO timeout delay must be nonzero")
            }
            Self::FIFOTimeoutArmedWithoutReceiveData => {
                f.write_str("serial FIFO timeout is armed without receive data")
            }
            Self::FIFOTriggerInvalid => f.write_str("serial FIFO trigger is invalid"),
            Self::FIFOTimeoutArmedAtReceiveTrigger => {
                f.write_str("serial FIFO timeout is armed at receive trigger")
            }
            Self::FIFOsContainDataWhileFIFOModeDisabled => {
                f.write_str("serial FIFOs contain data while FIFO mode is disabled")
            }
            Self::InterruptIdentifierInvalid => {
                f.write_str("serial interrupt identifier is invalid")
            }
            Self::DivisorOrLineFormatInvalid => {
                f.write_str("serial divisor or line format is invalid")
            }
            Self::RXFIFOLengthDoesNotFitU64 => {
                f.write_str("serial RX FIFO length does not fit u64")
            }
            Self::TXFIFOLengthDoesNotFitU64 => {
                f.write_str("serial TX FIFO length does not fit u64")
            }
            Self::TXOutputLengthDoesNotFitU64 => {
                f.write_str("serial TX output length does not fit u64")
            }
            Self::PortTopologyDoesNotMatchLiveConfiguration => {
                f.write_str("serial port topology does not match live configuration")
            }
            Self::LineWordLengthSelectorInvalid => {
                f.write_str("serial line word length selector is invalid")
            }
            Self::LivePortCountExceedsControllerCapacity => {
                f.write_str("serial live port count exceeds controller capacity")
            }
            Self::SectionVersionUnsupported => {
                f.write_str("serial snapshot section version is unsupported")
            }
            Self::PortCountDoesNotFitUsize => f.write_str("serial port count does not fit usize"),
            Self::ConfiguredPortCountDoesNotMatchLiveConfiguration => {
                f.write_str("serial configured port count does not match live configuration")
            }
            Self::LivePortTopologyIncomplete => {
                f.write_str("serial live port topology is incomplete")
            }
        }
    }
}

impl core::error::Error for SerialSnapshotFault {}

impl From<VgaSnapshotFault> for PcSnapshotFault {
    fn from(source: VgaSnapshotFault) -> Self {
        Self::Vga(source)
    }
}
