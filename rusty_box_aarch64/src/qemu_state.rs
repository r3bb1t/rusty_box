//! Versioned section codecs for QEMU 11.2.0 Arm checkpoints.
//!
//! These codecs operate on individual sections of a QEMU migration stream.
//! Full-machine continuation additionally requires a verified board profile,
//! migration clock, RAM and device state.

mod cpu;
mod gic;
mod platform;

pub use cpu::{ArmCpuFault, ArmCpuRegisters, ArmCpuSection, ArmTimerDeadlines, KvmRegisterId};
pub use gic::{ArmGicFault, ArmGicSection, GicCpuField, GicInterrupt, GicInterruptField};
pub use platform::{
    ArmCheckpointFault, ArmCheckpointInspection, ArmClockState, ArmExecutionState, FlashSection,
    FlashWriteBuffer, IcountState, inspect_arm_checkpoint,
};
