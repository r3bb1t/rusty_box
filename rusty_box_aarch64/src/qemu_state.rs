//! Versioned section codecs for QEMU 11.2.0 Arm checkpoints.
//!
//! These codecs operate on individual sections of a QEMU migration stream.
//! Full-machine continuation additionally requires a verified board profile,
//! migration clock, RAM and device state.

mod acpi_ged;
mod cpu;
mod firmware;
mod gic;
mod gpex;
mod pl011;
mod pl031;
mod platform;
mod virtio_blk;

pub use acpi_ged::{ArmGedFault, ArmGedSection, GedEvent, QemuVirtGed};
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
pub use pl011::{ArmUartFault, ArmUartSection, QemuVirtUart};
pub use pl031::{ArmRtcFault, ArmRtcSection, QemuRtcClocks, QemuRtcInstant, QemuVirtRtc};
pub use platform::{
    ArmCheckpointFault, ArmCheckpointInspection, ArmClockState, ArmExecutionState,
    ArmFlashRestoreFault, FlashSection, FlashWriteBuffer, IcountState, inspect_arm_checkpoint,
    inspect_arm_checkpoint_with_ram,
};
pub use virtio_blk::{
    ArmVirtioBlockFault, ArmVirtioBlockSection, AvailableRingIndex, BlockFeatures, BlockGeometry,
    BlockInterruptStatus, BlockProfile, GuestRam, QemuVirtioBlock, SavedSplitQueue,
    SplitQueueRestoreFault,
};
