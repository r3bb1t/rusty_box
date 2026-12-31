//! Versioned section codecs for QEMU 11.2.0 Arm checkpoints.
//!
//! These codecs operate on individual sections of a QEMU migration stream.
//! Full-machine continuation additionally requires a verified board profile,
//! migration clock, RAM and device state.

mod acpi_ged;
mod checkpoint;
mod cpu;
mod firmware;
mod gic;
mod gpex;
#[cfg(feature = "std")]
mod hosted;
mod pl011;
mod pl031;
mod platform;
mod runtime;
mod virtio_blk;

pub use acpi_ged::{ArmGedFault, ArmGedSection, GedEvent, QemuVirtGed};
pub use checkpoint::{
    ArmCheckpointExportFault, ArmCheckpointResumeFault, ArmResumeInputs, ArmResumedCheckpoint,
    resume_arm_checkpoint,
};
pub use cpu::{
    ArmCpuFault, ArmCpuRegisters, ArmCpuSection, ArmTimerDeadlines, ArmTimerKind, KvmRegisterId,
};
pub use firmware::{
    ArmAcpiBuildFault, ArmAcpiBuildState, EncodedAcpiPatchedFlag, FirmwareAcpiState,
    FirmwareCatalog, FirmwareDmaMemory, FirmwareRegisterWrite, FirmwareRestoreFault,
    QemuVirtFirmware,
};
pub use gic::{ArmGicFault, ArmGicSection, GicCpuField, GicInterrupt, GicInterruptField};
pub use gpex::{ArmPciBusSection, ArmPciFault, ArmPciHostSection, ArmPciRootSection, QemuVirtPci};
#[cfg(feature = "std")]
pub use hosted::{
    HOSTED_ARM_CHECKPOINT_MIN_SCRATCH, HostedArmCaptureFault, HostedArmCheckpointDisk,
    HostedArmCheckpointInspection, HostedArmInspectionFault, HostedArmResumeFault,
    inspect_hosted_arm_checkpoint, resume_hosted_arm_checkpoint,
};
pub use pl011::{ArmUartFault, ArmUartSection, QemuVirtUart};
pub use pl031::{ArmRtcFault, ArmRtcSection, QemuRtcClocks, QemuRtcInstant, QemuVirtRtc};
pub use platform::{
    ArmAuxiliaryRam, ArmCheckpointFault, ArmCheckpointInspection, ArmClockState, ArmExecutionState,
    ArmFlashRestoreFault, FlashSection, FlashWriteBuffer, IcountState, inspect_arm_checkpoint,
    inspect_arm_checkpoint_with_ram, inspect_arm_checkpoint_with_ram_records,
};
pub use runtime::{
    ArmDeviceCapture, QemuArmBoard, QemuArmFlashAccess, QemuArmFlashBank, QemuArmFlashProfile,
    QemuArmMachine, QemuArmMemory, QemuArmResumeProfile, QemuArmRuntimeFault,
};
pub use virtio_blk::{
    ArmVirtioBlockFault, ArmVirtioBlockSection, AvailableRingIndex, BlockFeatures, BlockGeometry,
    BlockInterruptStatus, BlockProfile, BlockSerial, BlockSerialFault, GuestRam, QemuVirtioBlock,
    SavedSplitQueue, SplitQueueRestoreFault,
};
