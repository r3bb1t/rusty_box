//! Run x86 code with your own memory or build a complete PC.
//!
//! - [`cpu::memory_session::MemorySession`] borrows a CPU and its physical memory.
//!   With `alloc`, `cpu::CpuEmulator` can own the RAM for you.
//! - [`emulator::MachineBuilder`] assembles a PC with firmware and devices.
//! - [`emulator::hardware::MmioWindow`] connects guest loads and stores to a device.
//!   Its writes can publish events to a typed [`events::App`] during execution.
//!
//! The AArch64 interpreter and board APIs live in `rusty_box_aarch64`.

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;

#[cfg(not(feature = "alloc"))]
extern crate self as tracing;

#[cfg(not(feature = "alloc"))]
#[macro_export]
macro_rules! trace {
    // `tracing` lets a call name the target it belongs to, and code shared
    // with the alloc build does. The target is a compile-time string with no
    // subscriber here to route it, so it is accepted and discarded — but the
    // arm has to exist, or every `target:` call site is a syntax error in this
    // build alone. That is a different compile, not a subset of the other one.
    (target: $target:expr, $($arg:tt)*) => {{
        let _ = $target;
        core::format_args!($($arg)*);
    }};
    ($($arg:tt)*) => {{
        core::format_args!($($arg)*);
    }};
}

#[cfg(not(feature = "alloc"))]
#[macro_export]
macro_rules! debug {
    // `tracing` lets a call name the target it belongs to, and code shared
    // with the alloc build does. The target is a compile-time string with no
    // subscriber here to route it, so it is accepted and discarded — but the
    // arm has to exist, or every `target:` call site is a syntax error in this
    // build alone. That is a different compile, not a subset of the other one.
    (target: $target:expr, $($arg:tt)*) => {{
        let _ = $target;
        core::format_args!($($arg)*);
    }};
    ($($arg:tt)*) => {{
        core::format_args!($($arg)*);
    }};
}

#[cfg(not(feature = "alloc"))]
#[macro_export]
macro_rules! info {
    // `tracing` lets a call name the target it belongs to, and code shared
    // with the alloc build does. The target is a compile-time string with no
    // subscriber here to route it, so it is accepted and discarded — but the
    // arm has to exist, or every `target:` call site is a syntax error in this
    // build alone. That is a different compile, not a subset of the other one.
    (target: $target:expr, $($arg:tt)*) => {{
        let _ = $target;
        core::format_args!($($arg)*);
    }};
    ($($arg:tt)*) => {{
        core::format_args!($($arg)*);
    }};
}

#[cfg(not(feature = "alloc"))]
#[macro_export]
macro_rules! warn {
    // `tracing` lets a call name the target it belongs to, and code shared
    // with the alloc build does. The target is a compile-time string with no
    // subscriber here to route it, so it is accepted and discarded — but the
    // arm has to exist, or every `target:` call site is a syntax error in this
    // build alone. That is a different compile, not a subset of the other one.
    (target: $target:expr, $($arg:tt)*) => {{
        let _ = $target;
        core::format_args!($($arg)*);
    }};
    ($($arg:tt)*) => {{
        core::format_args!($($arg)*);
    }};
}

#[cfg(not(feature = "alloc"))]
#[macro_export]
macro_rules! error {
    // `tracing` lets a call name the target it belongs to, and code shared
    // with the alloc build does. The target is a compile-time string with no
    // subscriber here to route it, so it is accepted and discarded — but the
    // arm has to exist, or every `target:` call site is a syntax error in this
    // build alone. That is a different compile, not a subset of the other one.
    (target: $target:expr, $($arg:tt)*) => {{
        let _ = $target;
        core::format_args!($($arg)*);
    }};
    ($($arg:tt)*) => {{
        core::format_args!($($arg)*);
    }};
}

#[cfg(not(feature = "alloc"))]
#[macro_export]
macro_rules! enabled {
    ($($arg:tt)*) => {
        false
    };
}

#[cfg(not(feature = "alloc"))]
#[allow(non_camel_case_types)]
pub enum Level {
    TRACE,
    DEBUG,
    INFO,
    WARN,
    ERROR,
}

// Always available: core emulation modules (no alloc needed)
pub mod config;
pub(crate) mod convert;
pub mod cpu;
mod crc;
pub mod error;
pub use error::{Error, Result};
pub mod boot;
pub mod dma;
pub mod memory;
pub mod params;
pub mod pc_system;
pub mod pic;
/// The ring buffer every fixed-capacity device FIFO is built on. It is
/// arch-neutral, so it lives in the core crate; re-exported under its
/// established path because `RingBuffer<T, N>` appears in public device
/// signatures.
pub use rusty_box_core::ring_buffer;
pub use rusty_box_core::{events, replay};
pub(crate) mod vec_diag;

// Emulator modules — core types always available,
// alloc-dependent methods gated internally per-method.
pub mod emulator;
pub mod emulator_api;
#[cfg(feature = "alloc")]
pub use emulator_api::StopHandle;
/// Device role handles. Transient `&mut` borrows of one role, obtained from
/// the machine — the supported path to device state now that machine parts are
/// crate-private (doctrine R3).
pub use emulator_api::{DebugPort, PostCodes, Serial};

/// The hosted automation guide's Rust blocks are compiled with the `std`
/// feature, as used in the guide's setup.
#[cfg(all(doctest, feature = "std"))]
#[doc = include_str!("../../docs/automation.md")]
struct AutomationGuide;
#[cfg(feature = "alloc")]
pub mod gui;
pub mod iodev;
#[cfg(feature = "qemu-state")]
pub mod qemu_state;
#[cfg(feature = "std")]
pub mod snapshot;

// Re-export commonly used types
pub use cpu::CpuidFreq;
pub use emulator::{Emulator, EmulatorConfig, TimerInputError, TimerSource};
#[cfg(feature = "std")]
pub use iodev::cmos::host_local_epoch;
/// The guest-physical map and the vocabulary it is written in. The window
/// types come from the core crate because a permission on guest memory means
/// the same thing to every execution engine; the derivation is this machine's.
pub use memory::plan::{MemoryPlan, MemoryPlanError};
pub use rusty_box_core::{
    GUEST_PAGE, GpaPerms, GpaPlan, GpaPlanError, GpaWindow, HostOffset, RtcEpoch, RtcEpochError,
};
