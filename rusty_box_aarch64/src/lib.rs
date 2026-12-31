//! An AArch64 (ARMv8.0-A) interpreter and a board compatible with QEMU's
//! `virt` machine, built the way the rest of rusty_box is: deterministic,
//! `no_std`, allocation-free at its core, and without `unsafe`.
//!
//! Determinism comes from time being a count of retired instructions
//! (`rusty_box_core::VmInstant`) at a stated rate (`ClockHz`), exactly as Bochs
//! keeps `ticks_total` at `ips`. The generic timer's counter, the RTC and every
//! timer deadline are functions of that count, never of the host clock, so the
//! same firmware and the same inputs produce the same run instruction for
//! instruction regardless of how a caller slices it into budgets.
//!
//! A machine is assembled by [`machine::MachineBuilder`], whose type records
//! how the guest starts (UEFI firmware, a Linux kernel loaded directly, or
//! nothing) and which builds either a machine that owns its memory (with
//! `alloc`) or one that runs in buffers a caller lends it. The machine is
//! driven the way an x86 rusty_box machine is — `step` with a
//! [`RunBudget`], serial and keyboard handles, registers and memory by name,
//! snapshots, and an observer type parameter — and the guide in
//! `docs/aarch64-automation.md` walks through it.
//!
//! The optional `custom-board` feature supplies the same trace execution
//! engine to caller-owned boards. It also supplies checked scalar MMIO
//! composition and a two-machine link. See `docs/aarch64-composable-machines.md`.
//!
//! The processor model is a Cortex-A57-shaped ARMv8.0 core with EL0 and EL1,
//! and EL2 on a machine built with `MachineBuilder::with_el2` (no EL3, no
//! AArch32), FP and Advanced SIMD, the
//! Cryptographic Extension (AES, 64-bit PMULL, SHA-1, SHA-256) and CRC32,
//! a 4 KiB-granule MMU, stage 1 and with EL2 stage 2, and a GICv2 or, as the
//! board's option, a GICv3 whose CPU interface is the processor's
//! System registers.
//! `cpu::id` records every identification value the guest can read, and
//! every instruction outside the features those values advertise is
//! UNDEFINED, as the architecture requires.
//!
//! Provenance (rusty_box R7): no Bochs upstream exists for any of this.
//! Arm's documents decide wherever they speak: the instruction semantics
//! follow the Arm Architecture Reference Manual for A-profile (DDI 0487)
//! pseudocode, the GICs IHI 0048B and IHI 0069G, the PL011 DDI 0183F, and the firmware
//! calls PSCI (DEN 0022E) and the SMC Calling Convention (DEN 0028F); the
//! virtio devices follow OASIS virtio 1.2 and the display's EDID VESA
//! E-EDID 1.4 where those speak. QEMU's `hw/arm/virt.c` and the device
//! models it instantiates decide what those documents do not — the memory
//! map, the interrupt wiring, the device tree, the choices the documents
//! leave to an implementation, and the devices no specification describes
//! — cited per file. README's "Where the references differ" lists every
//! departure from QEMU.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(feature = "alloc")]
extern crate alloc;
#[cfg(any(test, feature = "std"))]
extern crate std;

pub mod board;
pub mod boot;
pub mod bus;
pub mod cpu;
pub mod devices;
pub mod disk;
pub mod identity;
pub mod instrumentation;
pub mod interrupt_map;
pub mod layout;
pub mod machine;
#[cfg(feature = "qemu-state")]
pub mod qemu_state;
pub mod snapshot;
mod softfloat;
pub mod storage;

pub use board::{
    GicVersion, Plugged, TransportOrder, UnknownGicVersion, UnknownTransportOrder, VirtioDevices,
};
pub use bus::{
    AccessWidth, ApIndex, BusFault, GicEl1Traps, GicRegister, GicTrap, IccRegister, IchRegister,
    IcvRegister, LrIndex, NoGicSystemRegisters, PhysAddr, PhysBus,
};
pub use cpu::{
    Btype, CounterRate, Cpu, CpuConfig, CpuModel, CpuState, CpuStateEl2, El, FixedCounterRate,
    Levels, NoEl2, Pstate, PstateRefusal, Reg, SpectreReport, SysReg, SysRegRefusal,
    UnknownCpuModel, UnknownSpectreReport, VReg, WithEl2,
};
pub use devices::gicv2::{GicShape, MsiFrame, MsiFrameOutsideGic, PriorityBits, SpiCount};
pub use disk::{Access, Disk};
pub use identity::{
    BoardIdentity, CompatibleList, CompatibleStrings, EdidDate, EdidProductCode, EdidWeek,
    EdidWeekNumber, EdidYear, FlashDeviceCode, FlashIdentity, FlashManufacturer, GicCpuIidr,
    GicDistFields, GicDistIidr, GicIdentity, IdentityError, IdentityField, IdentityNames,
    IdentityProblem, Iidr, IidrField, IidrFields, InputDeviceId, InputProductId, InputVendorId,
    InputVersion, MsiFrameIidr, NotAnEdidWeek, NotAnEdidYear, NotIidrFields, NotJep106Number,
    NotPnpId, PnpId, VirtioVendorId,
};
pub use instrumentation::{Execution, Instrumentation, NoInstrumentation};
pub use interrupt_map::{
    InterruptMap, InterruptMapError, InterruptSource, MsiCount, MsiExtent, MsiSpis, Spi,
};
pub use layout::{DeviceLayout, UnknownDeviceLayout};
#[cfg(feature = "alloc")]
pub use machine::Display;
#[cfg(feature = "alloc")]
pub use machine::StopHandle;
#[cfg(feature = "custom-board")]
pub use machine::custom::Aarch64Machine;
pub use machine::{
    BatchOutcome, BuildError, GicCpuInterfaceBits, HostTreeAddress, HostTreeInterrupt, Keyboard,
    MachineBuilder, MemoryError, MemoryLoan, OnResetRequest, Pointer, PowerState, RamSize,
    StopReason, TreeDevice, VirtConfig, VirtMachine,
};
pub use rusty_box_core::input::pointer::{PointerButton, PointerInput, PointerPos, WheelSteps};
pub use rusty_box_core::input::{Key, KeyAction, KeyboardInput, Typed};
/// The verbs every rusty_box machine shares, whatever it emulates.
pub use rusty_box_core::machine::{Machine, RunOutcome, SerialPort};
pub use rusty_box_core::{
    ClockHz, InstructionCount, Progress, RtcEpoch, RtcEpochError, RunBudget, VmClock, VmDuration,
    VmInstant, events, replay,
};
pub use rusty_box_devices::display::Resolution;
/// What the display shows through: the size of a picture and the sink a
/// host implements to receive its frames, with every type its methods take,
/// shared with the x86 machine.
pub use rusty_box_devices::display::sink::{
    CursorPos, Dimensions, DisplaySink, NullDisplay, Redraw, Refreshed, Rgb, TilePos,
};
pub use rusty_box_devices::display::vga::VgaTextModeInfo;
#[cfg(feature = "alloc")]
pub use storage::OwnedStorage;
pub use storage::{GuestStorage, LentStorage};

/// The automation guide's Rust blocks are compiled by `cargo test --doc
/// --features std`, so the guide cannot promise a signature the crate does
/// not have.
#[cfg(all(doctest, feature = "std"))]
#[doc = include_str!("../../docs/aarch64-automation.md")]
struct AutomationGuide;
