//! The machine: a processor on the `virt` board, the run loop that advances
//! them together, and everything a host drives a guest with.
//!
//! The run loop is where determinism is kept:
//!
//! - interrupts are taken only at instruction boundaries, from line levels
//!   that change only at instructions (an MMIO access, a timer register
//!   write), at a precomputed tick (`next_event`) or instruction count (the
//!   PMU's next overflow, `pmu_event`), or at a host action between runs;
//! - a waiting processor (`WFI`, `WFE`, `WFIT`, `WFET`) jumps time straight
//!   to the next event or to the tick its wait ends by itself, and stays in
//!   the waiting state across calls, so a run that is cut into budgets
//!   behaves exactly like one that is not;
//! - nothing reads the host clock.
//!
//! A machine is built by [`MachineBuilder`], whose type says how the guest
//! starts — firmware, a Linux kernel loaded directly, or nothing at all — so
//! a machine with no way to start cannot be built and a kernel command line
//! cannot be given to firmware.

#[cfg(feature = "alloc")]
use alloc::{boxed::Box, sync::Arc, vec};
use core::marker::PhantomData;
use core::sync::atomic::{AtomicBool, Ordering};

use rusty_box_bximage::checkpoint::{CheckpointFault, DiskBinding, DiskSlot};
#[cfg(feature = "std")]
use rusty_box_bximage::{
    disk::DiskAccess,
    files::checkpoint::{CaptureRuntimeCheckpoint, RuntimeCheckpointError, RuntimeCheckpointStage},
};
use rusty_box_core::input::pointer::{PointerButton, PointerInput, PointerPos, WheelSteps};
use rusty_box_core::input::terminal::TerminalKeyboard;
use rusty_box_core::input::{Key, KeyAction, KeyStroke, KeyboardInput, Typed};
use rusty_box_core::machine::{Machine, RunOutcome, SerialPort};
use rusty_box_core::snap::{SnapRead, SnapWrite};
use rusty_box_core::{ClockHz, Progress, RunBudget, SnapError, VmClock, VmInstant};
#[cfg(feature = "alloc")]
use rusty_box_devices::display::Resolution;
#[cfg(feature = "alloc")]
use rusty_box_devices::display::sink::{DisplaySink, Refreshed};

use crate::board::{
    BoardGic, FLASH_BANK_SIZE, FLASH0_BASE, GicVersion, Plugged, Plugs, RAM_BASE, RAM_LIMIT,
    TransportOrder, VirtBoard, VirtioDevices, WithGicV3,
};
use crate::boot::fdt::{self, Edit, NodePath, Removal, Value};
use crate::boot::tree::{BoardTree, Chosen, El2Timers, InitrdRange};
use crate::boot::{
    self, DEVICE_TREE_CAPACITY, DeviceTreeError, KernelLayout, LinuxImage, PlacementError,
};
use crate::bus::{AccessWidth, BusFault, PhysAddr, PhysBus, PhysSpan, load_le};
use crate::cpu::{
    Activity, CounterRate, Cpu, CpuConfig, CpuModel, CpuState, DebugStops, FixedCounterRate,
    GicCpuInterface, Levels, NoEl2, NoTranslation, PSCI_COMPATIBLE, PsciConduit, Pstate,
    PstateRefusal, Reg, SpectreReport, Step, StopCause, SysReg, SysRegRefusal,
    SystemRegisterInterface, UndefinedInsn, VReg, WithEl2, WriteEffect,
};
use crate::devices::gicv2::{GicExtensions, GicShape, PriorityBits};
use crate::devices::pl011::TX_CAPACITY;
use crate::devices::virtio::input::InputKind;
use crate::disk::{Access, Disk};
use crate::identity::BoardIdentity;
use crate::instrumentation::{Instrumentation, NoInstrumentation};
use crate::interrupt_map::{InterruptMap, InterruptMapError, InterruptSource, Spi, Wiring};
use crate::layout::{DeviceLayout, DeviceWindows, TransportRegister};
use crate::snapshot::{ArmSnapshotFault, MachineSnapshotFault, SnapResult};
#[cfg(feature = "alloc")]
use crate::storage::OwnedStorage;
use crate::storage::{GuestStorage, LentStorage};

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// What a machine does when its guest asks for a system reset (PSCI
/// `SYSTEM_RESET`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OnResetRequest {
    /// Reset and carry on running, as QEMU does unless told `-no-reboot`.
    Reset,
    /// Stop with [`StopReason::ResetRequested`] and leave the reset to the
    /// host ([`Power::reset`]).
    Stop,
}

/// How a machine runs, whatever it boots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtConfig {
    /// Emulated instructions per second: the rate of the tick count, and so
    /// of every clock the guest can read.
    pub ips: ClockHz,
    /// The processor.
    pub cpu: CpuModel,
    /// The system counter's frequency, which `CNTFRQ_EL0` reads at reset.
    /// A processor whose architecture fixes it takes [`CounterRate::DEFAULT`]
    /// alone ([`CpuModel::counter_rate_fixed`]).
    pub counter: CounterRate,
    /// What the RTC reads at power-on, in seconds since the Unix epoch
    /// modulo 2^32. It stays there until the guest starts the RTC.
    pub rtc_epoch: crate::RtcEpoch,
    /// Faults that stop the machine instead of reaching the guest.
    pub debug_stops: DebugStops,
    pub on_reset_request: OnResetRequest,
    /// What the board's firmware tells the guest of the speculative-execution
    /// workarounds (SMCCC `SMCCC_ARCH_FEATURES`).
    pub spectre: SpectreReport,
    /// The GIC's SPIs and priority bits.
    pub gic: GicShape,
    /// Which GIC the board has: a GICv2, or a GICv3 whose CPU interface,
    /// with its virtualization support where the processor has EL2, the
    /// processor reaches through its System registers.
    pub gic_version: GicVersion,
    /// The SPIs the devices drive, and the GICv2m frame's, which the GIC
    /// must have for the layout's virtio transports
    /// ([`InterruptMap::check`]); a GICv3 board has an ITS for MSIs instead
    /// of the frame, and its SPIs are left unused; [`InterruptMap::own`]
    /// gives a layout the
    /// board's own. A host's device tree ([`MachineBuilder::device_tree`])
    /// names the devices' interrupts itself, and is refused where it names
    /// others ([`BuildError::HostTreeInterrupt`]).
    pub interrupts: InterruptMap,
    /// Which free virtio-mmio transport each device plugged in takes.
    pub transport_order: TransportOrder,
    /// Where the devices sit, and how many virtio transports there are,
    /// which `interrupts` gives a run of SPIs. A host's device tree
    /// ([`MachineBuilder::device_tree`]) names their addresses itself, and
    /// is refused where it names others ([`BuildError::HostTreeAddress`]).
    pub layout: DeviceLayout,
}

impl VirtConfig {
    pub const DEFAULT: Self = Self {
        ips: ClockHz::BOCHS_DEFAULT,
        cpu: CpuModel::CortexA57,
        counter: CounterRate::DEFAULT,
        rtc_epoch: crate::RtcEpoch::DEFAULT,
        debug_stops: DebugStops {
            on_undefined: false,
            on_bus_fault: false,
        },
        on_reset_request: OnResetRequest::Reset,
        spectre: SpectreReport::DEFAULT,
        gic: GicShape::DEFAULT,
        gic_version: GicVersion::DEFAULT,
        interrupts: InterruptMap::DEFAULT,
        transport_order: TransportOrder::DEFAULT,
        layout: DeviceLayout::DEFAULT,
    };
    /// 2026-01-01T00:00:00Z.
    pub const DEFAULT_RTC_EPOCH: u64 = crate::RtcEpoch::DEFAULT.unix_seconds() as u64;

    /// Set PL031 power-on time without changing the virtual tick rate.
    pub const fn with_rtc_epoch(mut self, epoch: crate::RtcEpoch) -> Self {
        self.rtc_epoch = epoch;
        self
    }
}

impl Default for VirtConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// How much RAM a machine has (R4: a size, not a count of anything else).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RamSize(u64);

impl RamSize {
    /// The RAM a machine has when its host names none: 256 MiB, room for a
    /// distribution's installer kernel and initramfs. QEMU's default for
    /// `virt` is 128 MiB (`machine_class_init` `default_ram_size` in
    /// `hw/core/machine.c`); a machine of that size is `RamSize::mib(128)`.
    pub const DEFAULT: Self = Self(256 << 20);
    /// The most the board can map.
    pub const MAX: Self = Self(RAM_LIMIT);
    /// The least a machine can have: room for the device tree.
    pub const MIN: Self = Self(DEVICE_TREE_CAPACITY as u64);

    /// `bytes` of RAM, if it is a whole number of 4 KiB pages between
    /// [`RamSize::MIN`] and [`RamSize::MAX`].
    pub const fn bytes(bytes: u64) -> Option<Self> {
        if bytes.is_multiple_of(4096) && bytes >= Self::MIN.0 && bytes <= Self::MAX.0 {
            Some(Self(bytes))
        } else {
            None
        }
    }

    /// `mib` mebibytes of RAM, within the same bounds.
    pub const fn mib(mib: u64) -> Option<Self> {
        match mib.checked_mul(1 << 20) {
            Some(bytes) => Self::bytes(bytes),
            None => None,
        }
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Why a machine could not be built.
///
/// Closed (R5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuildError {
    /// The firmware image is larger than its 64 MiB flash bank.
    FirmwareTooLarge,
    /// The variable-store image is larger than its flash bank, or than the
    /// buffer lent for it.
    VariablesTooLarge,
    /// The RAM lent to [`MachineBuilder::build_in`] is not the size the
    /// builder was configured with.
    LentRamSize { lent: u64, configured: u64 },
    /// The device tree could not be edited to describe this machine.
    DeviceTree(DeviceTreeError),
    /// The kernel, initrd or device tree does not fit in RAM.
    Placement(PlacementError),
    /// The configuration asked for a counter rate the processor model
    /// cannot count at ([`CpuModel::counter_rate_fixed`]).
    FixedCounterRate(FixedCounterRate),
    /// The configuration's interrupt map does not fit its GIC
    /// ([`InterruptMap::check`]).
    InterruptMap(InterruptMapError),
    /// A host's device tree ([`MachineBuilder::device_tree`]) names, for
    /// one of the board's devices, an interrupt the configuration's
    /// interrupt map does not wire it to.
    HostTreeInterrupt(HostTreeInterrupt),
    /// A host's device tree puts one of the board's devices where the
    /// configuration's layout does not.
    HostTreeAddress(HostTreeAddress),
    /// A host's device tree puts a key on a line of the board's GPIO other
    /// than the one the configuration's layout has the power button on.
    HostTreePowerButton(HostTreePowerButton),
    /// The configuration gives a GICv3 board's CPU interface priority bits
    /// the processor's own CPU interface does not have.
    GicCpuInterface(GicCpuInterfaceBits),
}

/// A GICv3 board whose GIC's priority bits ([`GicShape::priority_bits`])
/// are not those of its processor's GIC CPU interface, which the processor
/// implements itself: the Cortex-A57's has five (DDI 0488H Table 8-13,
/// `PRIbits` 0b100).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GicCpuInterfaceBits {
    pub cpu: CpuModel,
    /// The bits the processor's CPU interface implements.
    pub interface: PriorityBits,
    /// The bits the configuration gives the GIC.
    pub configured: PriorityBits,
}

impl core::fmt::Display for GicCpuInterfaceBits {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let Self {
            cpu,
            interface,
            configured,
        } = self;
        write!(
            f,
            "the {cpu}'s GIC CPU interface has {} priority bits, and a GICv3 with {} \
             would not match it; a GIC of {} boots",
            interface.count(),
            configured.count(),
            interface.count()
        )
    }
}

impl core::error::Error for GicCpuInterfaceBits {}

/// A host's device tree whose `gpio-keys` names a line of the board's GPIO
/// that the power button does not drive
/// ([`DeviceLayout::power_button_line`]): a guest following the tree would
/// wait on a line that never changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HostTreePowerButton {
    /// The line the tree names.
    pub named: u32,
    /// The line the layout has the power button on.
    pub wired: u8,
}

impl core::fmt::Display for HostTreePowerButton {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let Self { named, wired } = self;
        write!(
            f,
            "the device tree puts a key on GPIO line {named}, where the layout has \
             the power button on line {wired}; the layout the tree was written for \
             boots it"
        )
    }
}

impl core::error::Error for HostTreePowerButton {}

/// One of the board's devices for which a host's device tree names an
/// interrupt other than the one the configuration's interrupt map wires it
/// to ([`VirtConfig::interrupts`]): a guest following the tree would wait
/// on a line the device does not drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HostTreeInterrupt {
    pub source: InterruptSource,
    /// The SPI the tree names for it, `None` where it names no SPI (a PPI,
    /// or a specifier the GIC binding does not read as one).
    pub named: Option<Spi>,
    /// The SPI the map wires it to.
    pub wired: Spi,
}

impl core::fmt::Display for HostTreeInterrupt {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let Self {
            source,
            named,
            wired,
        } = self;
        match named {
            Some(named) => write!(f, "the device tree gives {source} {named}")?,
            None => write!(f, "the device tree gives {source} no SPI")?,
        }
        write!(
            f,
            ", where the interrupt map wires it to {wired}; an interrupt map \
             wiring the devices as the tree names them boots it"
        )
    }
}

impl core::error::Error for HostTreeInterrupt {}

impl core::fmt::Display for BuildError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::FirmwareTooLarge => {
                f.write_str("the firmware is larger than a 64 MiB flash bank")
            }
            Self::VariablesTooLarge => {
                f.write_str("the variable store is larger than its flash bank")
            }
            Self::LentRamSize { lent, configured } => {
                write!(
                    f,
                    "{lent} bytes of RAM were lent for a machine configured with {configured}"
                )
            }
            Self::DeviceTree(e) => write!(f, "device tree: {e}"),
            Self::Placement(e) => write!(f, "{e}"),
            Self::FixedCounterRate(e) => write!(f, "{e}"),
            Self::InterruptMap(e) => write!(f, "interrupt map: {e}"),
            Self::HostTreeInterrupt(e) => write!(f, "{e}"),
            Self::HostTreeAddress(e) => write!(f, "{e}"),
            Self::HostTreePowerButton(e) => write!(f, "{e}"),
            Self::GicCpuInterface(e) => write!(f, "{e}"),
        }
    }
}

impl core::error::Error for BuildError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::DeviceTree(e) => Some(e),
            Self::Placement(e) => Some(e),
            Self::FixedCounterRate(e) => Some(e),
            Self::InterruptMap(e) => Some(e),
            Self::HostTreeInterrupt(e) => Some(e),
            Self::HostTreeAddress(e) => Some(e),
            Self::HostTreePowerButton(e) => Some(e),
            Self::GicCpuInterface(e) => Some(e),
            Self::FirmwareTooLarge | Self::VariablesTooLarge | Self::LentRamSize { .. } => None,
        }
    }
}

impl From<DeviceTreeError> for BuildError {
    fn from(e: DeviceTreeError) -> Self {
        Self::DeviceTree(e)
    }
}

impl From<PlacementError> for BuildError {
    fn from(e: PlacementError) -> Self {
        Self::Placement(e)
    }
}

// ---------------------------------------------------------------------------
// The builder
// ---------------------------------------------------------------------------

/// A builder that has not been told how the guest starts. It cannot build.
#[derive(Debug, Clone, Copy)]
pub struct NoBoot;

/// Boot UEFI firmware from flash bank 0, as QEMU's `-bios`/`-pflash` does.
#[derive(Debug, Clone, Copy)]
pub struct Firmware<'i> {
    code: &'i [u8],
    variables: Option<&'i [u8]>,
}

/// Load a Linux kernel directly, as QEMU's `-kernel` does without firmware.
#[derive(Debug, Clone, Copy)]
pub struct DirectKernel<'i> {
    image: LinuxImage<'i>,
    initrd: &'i [u8],
    command_line: &'i str,
}

/// Load nothing: the processor starts at the base of RAM, for a host that
/// writes its own code there.
#[derive(Debug, Clone, Copy)]
pub struct Bare;

/// Assembles a machine. The `B` parameter records how the guest starts;
/// only a builder that knows ([`Firmware`], [`DirectKernel`], [`Bare`]) has
/// `build` (with `alloc`: the machine owns its memory) and `build_in` (the
/// caller lends it). The `L` parameter is the exception levels its
/// processor implements: [`NoEl2`] unless [`MachineBuilder::with_el2`]
/// gave it EL2.
///
/// A machine is about 750 KiB and a build moves it by value, so it is built
/// on a thread with room for it: a Windows main thread has 1 MiB.
///
/// ```
/// use rusty_box_aarch64::machine::{MachineBuilder, MemoryLoan, RamSize, VirtConfig};
///
/// let ticks = std::thread::Builder::new()
///     .stack_size(16 << 20)
///     .spawn(|| {
///         let mut ram = vec![0u8; 16 << 20];
///         let machine = MachineBuilder::new(VirtConfig::default())
///             .ram(RamSize::mib(16).expect("a valid size"))
///             .bare()
///             .build_in(MemoryLoan {
///                 ram: &mut ram,
///                 vars: &mut [],
///             })
///             .expect("a bare machine builds");
///         machine.ticks()
///     })
///     .expect("a thread for the machine")
///     .join()
///     .expect("the machine thread");
/// assert_eq!(ticks, 0);
/// ```
#[must_use = "a builder does nothing until it builds"]
pub struct MachineBuilder<'i, B = NoBoot, L: Levels = NoEl2, I = NoInstrumentation> {
    config: VirtConfig,
    ram: RamSize,
    device_tree: TreeSource<'i>,
    boot: B,
    levels: PhantomData<L>,
    observer: I,
    plugs: Plugs,
    identity: BoardIdentity,
}

/// Where a machine's device tree comes from.
///
/// Closed (R5): the board's own, or one the host gives.
#[derive(Debug, Clone, Copy)]
enum TreeSource<'i> {
    /// The board's own, written from what the board is
    /// (`crate::boot::tree`).
    Board,
    /// The host's, which describes the processor as the host wrote it, as
    /// QEMU takes a `-dtb` tree.
    Host(&'i [u8]),
}

impl<'i> MachineBuilder<'i, NoBoot, NoEl2, NoInstrumentation> {
    /// A builder with [`RamSize::DEFAULT`] of RAM, the board's own device
    /// tree, a processor without EL2, and the identity
    /// [`BoardIdentity::RUSTY_BOX`].
    pub fn new(config: VirtConfig) -> Self {
        Self {
            config,
            ram: RamSize::DEFAULT,
            device_tree: TreeSource::Board,
            boot: NoBoot,
            levels: PhantomData,
            observer: NoInstrumentation,
            plugs: Plugs::NONE,
            identity: BoardIdentity::RUSTY_BOX,
        }
    }
}

impl<'i, B, I> MachineBuilder<'i, B, NoEl2, I> {
    /// Give the processor EL2, the exception level a hypervisor runs at
    /// (QEMU `-M virt,virtualization=on`): it starts there (Arm
    /// `AArch64_TakeReset` starts at the highest implemented level, and there
    /// is no EL3), `HVC` belongs to the guest's hypervisor, and PSCI is
    /// called with `SMC`, as the device tree's `/psci` `method` says. Every
    /// processor model has EL2 so asked: the Cortex-A57 as QEMU's
    /// `cortex-a57` has it, the Armv9.2 model with FEAT_VHE and the other
    /// EL2 features Arm requires of an Armv9.2 processor with EL2.
    pub fn with_el2(self) -> MachineBuilder<'i, B, WithEl2, I> {
        MachineBuilder {
            config: self.config,
            ram: self.ram,
            device_tree: self.device_tree,
            boot: self.boot,
            levels: PhantomData,
            observer: self.observer,
            plugs: self.plugs,
            identity: self.identity,
        }
    }
}

impl<'i, B, L: Levels, I> MachineBuilder<'i, B, L, I> {
    /// How much RAM the machine has. The device tree's memory node is set to
    /// match.
    pub fn ram(mut self, size: RamSize) -> Self {
        self.ram = size;
        self
    }

    /// Describe the board with this device tree instead of its own. As QEMU
    /// edits a `-dtb` tree (`arm_load_dtb`), its memory nodes are replaced by
    /// one for the RAM, `/chosen` is added where it has none and for a
    /// kernel given its command line and initrd, and its `/psci` node is
    /// replaced by the board's, for PSCI 1.0 and 0.2, whose method names the
    /// conduit the levels `L` give PSCI; its processor and GIC nodes stay as
    /// given. Its `/model` and root `compatible` are the machine's
    /// identity's ([`MachineBuilder::identity`]), and its `fw-cfg` and
    /// `platform-bus` nodes go, as the board has neither. The build refuses
    /// it where it names, for one of the devices, an interrupt the
    /// configuration's interrupt map does not wire it to
    /// ([`BuildError::HostTreeInterrupt`]).
    pub fn device_tree(mut self, tree: &'i [u8]) -> Self {
        self.device_tree = TreeSource::Host(tree);
        self
    }

    /// Watch the guest with `observer`.
    pub fn instrumentation<J: Instrumentation>(self, observer: J) -> MachineBuilder<'i, B, L, J> {
        MachineBuilder {
            config: self.config,
            ram: self.ram,
            device_tree: self.device_tree,
            boot: self.boot,
            levels: PhantomData,
            observer,
            plugs: self.plugs,
            identity: self.identity,
        }
    }

    /// Name the machine `identity` rather than
    /// [`BoardIdentity::RUSTY_BOX`]: what the device tree gives as `/model`
    /// and root `compatible`, the board's tree or one the host gives
    /// ([`MachineBuilder::device_tree`]), every virtio-mmio transport's
    /// `VendorID`, the GIC's identification registers (a GICv3's ITS's
    /// `GITS_IIDR` among them), the GICv2m frame's `MSI_IIDR`, the virtio
    /// keyboard's and
    /// tablet's names, vendor, products and versions, and the virtio
    /// display's EDID maker, product, name and date. The identity
    /// is part of the machine's shape: a snapshot restores only into a
    /// machine of the same identity.
    pub fn identity(mut self, identity: BoardIdentity) -> Self {
        self.identity = identity;
        self
    }

    /// Plug in a virtio-gpu (QEMU `-device virtio-gpu-device`) whose display
    /// asks the guest for `preferred` pixels. The guest draws through it —
    /// Linux's `virtio_gpu` DRM driver and fbcon, EDK2's `VirtioGpuDxe` —
    /// and the host shows it through [`VirtMachine::display`]. Its resources
    /// are host memory the guest sizes, hence `alloc`.
    #[cfg(feature = "alloc")]
    pub fn virtio_display(mut self, preferred: Resolution) -> Self {
        self.plugs.devices.display = Some(preferred);
        self
    }

    /// Plug in a virtio keyboard (QEMU `-device virtio-keyboard-device`).
    /// [`VirtMachine::keyboard`] then types into it rather than into the
    /// serial console.
    pub fn virtio_keyboard(mut self) -> Self {
        self.plugs.devices.keyboard = Plugged::Yes;
        self
    }

    /// Plug in a virtio tablet (QEMU `-device virtio-tablet-device`), the
    /// absolute pointer [`VirtMachine::pointer`] drives.
    pub fn virtio_tablet(mut self) -> Self {
        self.plugs.devices.tablet = Plugged::Yes;
        self
    }

    /// Plug in a virtio-blk over `disk` (QEMU `-drive
    /// file=…,format=raw,if=none,id=hd0 -device virtio-blk-device,drive=hd0`),
    /// which Linux sees as `/dev/vda`. The machine keeps the disk:
    /// [`VirtMachine::disk`] reaches it again. A disk is host memory or a
    /// host file, hence `alloc`.
    pub fn virtio_disk(mut self, disk: Disk) -> Self {
        self.plugs.disk = Some(disk);
        self
    }
}

impl<'i, L: Levels, I> MachineBuilder<'i, NoBoot, L, I> {
    /// Start from UEFI firmware built for QEMU's `virt` (EDK2
    /// `ArmVirtQemu`). The image goes in flash bank 0 unpadded.
    pub fn firmware(self, code: &'i [u8]) -> MachineBuilder<'i, Firmware<'i>, L, I> {
        self.with_boot(Firmware {
            code,
            variables: None,
        })
    }

    /// Start a Linux kernel directly.
    pub fn linux(self, kernel: LinuxImage<'i>) -> MachineBuilder<'i, DirectKernel<'i>, L, I> {
        self.with_boot(DirectKernel {
            image: kernel,
            initrd: &[],
            command_line: "",
        })
    }

    /// Start nothing.
    pub fn bare(self) -> MachineBuilder<'i, Bare, L, I> {
        self.with_boot(Bare)
    }

    fn with_boot<B>(self, boot: B) -> MachineBuilder<'i, B, L, I> {
        MachineBuilder {
            config: self.config,
            ram: self.ram,
            device_tree: self.device_tree,
            boot,
            levels: PhantomData,
            observer: self.observer,
            plugs: self.plugs,
            identity: self.identity,
        }
    }
}

impl<'i, L: Levels, I> MachineBuilder<'i, Firmware<'i>, L, I> {
    /// The variable store's initial contents (an EDK2 `VARS.fd`). `build`
    /// puts it at the front of an otherwise erased bank, and without one the
    /// store starts erased; `build_in` copies it over the front of the lent
    /// array, and without one uses that array as it is.
    pub fn variables(mut self, image: &'i [u8]) -> Self {
        self.boot.variables = Some(image);
        self
    }
}

impl<'i, L: Levels, I> MachineBuilder<'i, DirectKernel<'i>, L, I> {
    /// An initial RAM filesystem.
    pub fn initrd(mut self, initrd: &'i [u8]) -> Self {
        self.boot.initrd = initrd;
        self
    }

    /// The kernel command line (`/chosen/bootargs`). Empty, the default,
    /// leaves the property out as QEMU does; the device tree's `stdout-path`
    /// still gives the kernel the UART as its console.
    /// [`boot::SERIAL_CONSOLE_COMMAND_LINE`] adds early messages.
    pub fn command_line(mut self, command_line: &'i str) -> Self {
        self.boot.command_line = command_line;
        self
    }
}

/// The RAM and variable store a caller lends [`MachineBuilder::build_in`].
///
/// A build that is refused leaves both as they were: everything that can
/// fail is checked before either is written.
pub struct MemoryLoan<'m> {
    /// Guest RAM: exactly the size the builder was configured with. The
    /// builder zeroes it, so a guest never reads what the caller left there.
    pub ram: &'m mut [u8],
    /// The variable store's array, no larger than its 64 MiB flash bank,
    /// used as it is unless the builder was given
    /// [`MachineBuilder::variables`]. Empty is allowed: the bank then reads
    /// as erased flash and ignores programming.
    pub vars: &'m mut [u8],
}

/// How the guest starts, with the builder's type erased into data.
#[derive(Clone, Copy)]
enum BootChoice<'i> {
    Firmware(Firmware<'i>),
    Kernel(DirectKernel<'i>),
    Bare,
}

/// How the machine starts again after a reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BootRecord {
    Firmware,
    Kernel { layout: KernelLayout },
    Bare,
}

impl BootRecord {
    fn tag(self) -> u8 {
        match self {
            Self::Firmware => 0,
            Self::Kernel { .. } => 1,
            Self::Bare => 2,
        }
    }
}

macro_rules! build_methods {
    ($boot:ty, $choice:expr) => {
        #[cfg(feature = "alloc")]
        impl<'i, L: Levels, I: Instrumentation> MachineBuilder<'i, $boot, L, I> {
            /// Build a machine that owns its memory.
            ///
            /// # Errors
            ///
            /// [`BuildError`] when an image does not fit where it has to go.
            pub fn build(self) -> Result<VirtMachine<OwnedStorage, L, I>, BuildError> {
                let choice = ($choice)(self.boot);
                let plan = plan::<L>(
                    self.device_tree,
                    choice,
                    self.ram,
                    &self.config,
                    &self.identity,
                )?;
                let storage = owned_storage(self.ram, choice)?;
                Ok(assemble(
                    self.config,
                    plan,
                    storage,
                    self.observer,
                    self.plugs,
                    self.identity,
                ))
            }
        }

        impl<'i, L: Levels, I: Instrumentation> MachineBuilder<'i, $boot, L, I> {
            /// Build a machine that runs in memory the caller lends it,
            /// borrowing the firmware and kernel images where they are.
            ///
            /// # Errors
            ///
            /// [`BuildError`] when the loan is not the configured size or an
            /// image does not fit where it has to go; the loan is untouched.
            pub fn build_in<'m>(
                self,
                loan: MemoryLoan<'m>,
            ) -> Result<VirtMachine<LentStorage<'m>, L, I>, BuildError>
            where
                'i: 'm,
            {
                let choice = ($choice)(self.boot);
                let plan = plan::<L>(
                    self.device_tree,
                    choice,
                    self.ram,
                    &self.config,
                    &self.identity,
                )?;
                let storage = lent_storage(self.ram, choice, loan)?;
                Ok(assemble(
                    self.config,
                    plan,
                    storage,
                    self.observer,
                    self.plugs,
                    self.identity,
                ))
            }
        }
    };
}

build_methods!(Firmware<'i>, BootChoice::Firmware);
build_methods!(DirectKernel<'i>, BootChoice::Kernel);
build_methods!(Bare, |_: Bare| BootChoice::Bare);

/// The images a boot keeps for a reset.
fn kernel_images<'i>(choice: BootChoice<'i>) -> (&'i [u8], &'i [u8]) {
    match choice {
        BootChoice::Kernel(k) => (k.image.bytes(), k.initrd),
        BootChoice::Firmware(_) | BootChoice::Bare => (&[], &[]),
    }
}

#[cfg(feature = "alloc")]
fn owned_storage(ram: RamSize, choice: BootChoice<'_>) -> Result<OwnedStorage, BuildError> {
    let (code, vars) = match choice {
        BootChoice::Firmware(fw) => {
            if fw.code.len() as u64 > FLASH_BANK_SIZE {
                return Err(BuildError::FirmwareTooLarge);
            }
            let mut vars = vec![0xFFu8; FLASH_BANK_SIZE as usize].into_boxed_slice();
            if let Some(image) = fw.variables {
                vars.get_mut(..image.len())
                    .ok_or(BuildError::VariablesTooLarge)?
                    .copy_from_slice(image);
            }
            (Box::from(fw.code), vars)
        }
        BootChoice::Kernel(_) | BootChoice::Bare => (Box::default(), Box::default()),
    };
    let (kernel, initrd) = kernel_images(choice);
    Ok(OwnedStorage {
        ram: vec![0u8; ram.get() as usize].into_boxed_slice(),
        code,
        vars,
        kernel: Box::from(kernel),
        initrd: Box::from(initrd),
    })
}

fn lent_storage<'m>(
    ram: RamSize,
    choice: BootChoice<'m>,
    loan: MemoryLoan<'m>,
) -> Result<LentStorage<'m>, BuildError> {
    if loan.ram.len() as u64 != ram.get() {
        return Err(BuildError::LentRamSize {
            lent: loan.ram.len() as u64,
            configured: ram.get(),
        });
    }
    // Flash bank 1 decodes the lent array whatever the boot, so it is held
    // to the bank's size whatever the boot.
    if loan.vars.len() as u64 > FLASH_BANK_SIZE {
        return Err(BuildError::VariablesTooLarge);
    }
    let (code, variables): (&'m [u8], &'m [u8]) = match choice {
        BootChoice::Firmware(fw) => {
            if fw.code.len() as u64 > FLASH_BANK_SIZE {
                return Err(BuildError::FirmwareTooLarge);
            }
            (fw.code, fw.variables.unwrap_or_default())
        }
        BootChoice::Kernel(_) | BootChoice::Bare => (&[], &[]),
    };
    let initial_vars = loan
        .vars
        .get_mut(..variables.len())
        .ok_or(BuildError::VariablesTooLarge)?;
    // Every check has passed: only now is the loan written.
    initial_vars.copy_from_slice(variables);
    loan.ram.fill(0);
    let (kernel, initrd) = kernel_images(choice);
    Ok(LentStorage {
        ram: loan.ram,
        code,
        vars: loan.vars,
        kernel,
        initrd,
    })
}

/// The edited device tree a machine keeps, so a reset can place it again.
struct DeviceTree {
    bytes: [u8; DEVICE_TREE_CAPACITY],
    len: usize,
}

impl DeviceTree {
    const EMPTY: Self = Self {
        bytes: [0; DEVICE_TREE_CAPACITY],
        len: 0,
    };

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// The GIC of a machine whose processor implements `L`: with the
/// Virtualization Extensions where it has EL2, as QEMU's `virt` builds its
/// GICv2 under `virtualization=on`; a GICv3's CPU interface, with its
/// virtualization support there (Arm's register data: `ICH_HCR_EL2` and
/// the other `ICH_*_EL2` exist wherever FEAT_GICv3 and EL2 do).
const fn gic_extensions<L: Levels>() -> GicExtensions {
    if L::EL2 {
        GicExtensions::Virtualization
    } else {
        GicExtensions::Absent
    }
}

/// How the run loop reaches the board's GIC: the processor's bus and its
/// interrupt inputs. A run takes the board's once, at its start
/// ([`VirtMachine::run`]), and its loop is compiled for it: a board with a
/// GICv2 runs the loop it would with no GICv3 to choose.
trait GicPath {
    /// The GIC: with a GICv2 the board is the processor's bus, with a GICv3
    /// [`WithGicV3`] is ([`VirtMachine::run_slice`]'s one trace).
    const VERSION: GicVersion;

    /// Drive `cpu`'s interrupt inputs, physical and virtual, from `board`'s
    /// GIC.
    fn drive<S: GuestStorage, L: Levels>(cpu: &mut Cpu<L>, board: &VirtBoard<S>);
}

/// The path of a board with a GICv2 ([`GicVersion::V2`]): the board is the
/// processor's bus, and the GICv2 drives its inputs.
enum ThroughGicV2 {}

impl GicPath for ThroughGicV2 {
    const VERSION: GicVersion = GicVersion::V2;

    #[inline(always)]
    fn drive<S: GuestStorage, L: Levels>(cpu: &mut Cpu<L>, board: &VirtBoard<S>) {
        let gic = &board.gic;
        cpu.set_interrupt_lines(gic.irq_out(), gic.fiq_out());
        cpu.set_virtual_interrupt_lines(gic.virtual_lines());
    }
}

/// The path of a board with a GICv3 ([`GicVersion::V3`]): the board as
/// [`WithGicV3`] decodes it, and the GICv3 drives the inputs, the virtual
/// ones from its virtual CPU interface where the processor has EL2.
enum ThroughGicV3 {}

impl GicPath for ThroughGicV3 {
    const VERSION: GicVersion = GicVersion::V3;

    #[inline(always)]
    fn drive<S: GuestStorage, L: Levels>(cpu: &mut Cpu<L>, board: &VirtBoard<S>) {
        let lines = board.gic_v3_lines();
        cpu.set_interrupt_lines(lines.irq, lines.fiq);
        cpu.set_virtual_interrupt_lines(board.gic_v3_virtual_lines());
    }
}

/// `values` as a device tree property's big-endian cells, each `width`
/// bytes (4, one cell, or 8, two), into exactly `N` bytes.
const fn big_endian_cells<const N: usize>(values: &[u64], width: usize) -> [u8; N] {
    assert!(values.len() * width == N, "the cells fill the property");
    let mut cells = [0u8; N];
    let mut n = 0;
    while n < values.len() {
        let bytes = values[n].to_be_bytes();
        let mut b = 0;
        while b < width {
            cells[n * width + b] = bytes[8 - width + b];
            b += 1;
        }
        n += 1;
    }
    cells
}

/// What a machine's level set decides of its device tree, all from the one
/// `L` with its processor `model` ([`TreeLevels::of`]): the conduit the
/// processor's firmware answers on, whether the GIC has the Virtualization
/// Extensions, and whether the timer node names the EL2 virtual timer,
/// which a processor of `L` has with FEAT_VHE.
#[derive(Clone, Copy)]
struct TreeLevels {
    psci: PsciConduit,
    gic: GicExtensions,
    el2_timers: El2Timers,
}

impl TreeLevels {
    const fn of<L: Levels>(model: CpuModel) -> Self {
        Self {
            psci: PsciConduit::of::<L>(),
            gic: gic_extensions::<L>(),
            el2_timers: if model.has_el2_virtual_timer::<L>() {
                El2Timers::PhysicalAndVirtual
            } else {
                El2Timers::Physical
            },
        }
    }
}

/// What `describe` needs to know about the machine besides where its tree
/// comes from.
#[derive(Clone, Copy)]
struct Description<'i> {
    ram_len: u64,
    cpu: CpuModel,
    choice: BootChoice<'i>,
    layout: Option<KernelLayout>,
    levels: TreeLevels,
    wiring: Wiring,
    devices: DeviceLayout,
    gic_version: GicVersion,
}

impl<'i> Description<'i> {
    /// What `/chosen` says of the boot: the kernel's command line and
    /// where its initrd lies, when it has them.
    fn chosen(&self) -> Chosen<'i> {
        let initrd = match (self.choice, self.layout.and_then(|l| l.initrd_offset)) {
            (BootChoice::Kernel(k), Some(offset)) => {
                let start = RAM_BASE + offset;
                Some(InitrdRange {
                    start: PhysAddr::new(start),
                    end: PhysAddr::new(start + k.initrd.len() as u64),
                })
            }
            (BootChoice::Kernel(_), None) | (BootChoice::Firmware(_) | BootChoice::Bare, _) => None,
        };
        let bootargs = match self.choice {
            BootChoice::Kernel(k) if !k.command_line.is_empty() => Some(k.command_line),
            BootChoice::Kernel(_) | BootChoice::Firmware(_) | BootChoice::Bare => None,
        };
        Chosen { bootargs, initrd }
    }
}

/// The device tree describing the machine `machine` names, into `out`:
/// the board's own, written whole (`crate::boot::tree`), or a host's,
/// edited ([`edit_host_tree`]). Either names the board `identity`'s way.
fn describe(
    source: TreeSource<'_>,
    machine: Description<'_>,
    identity: &BoardIdentity,
    out: &mut DeviceTree,
) -> Result<(), DeviceTreeError> {
    out.len = match source {
        TreeSource::Board => {
            let TreeLevels {
                psci,
                gic,
                el2_timers,
            } = machine.levels;
            let board = BoardTree {
                identity,
                ram_len: machine.ram_len,
                cpu: machine.cpu,
                psci,
                gic_version: machine.gic_version,
                gic,
                el2_timers,
                chosen: machine.chosen(),
                wiring: machine.wiring,
                layout: machine.devices,
            };
            boot::tree::write(&board, &mut out.bytes)?
        }
        TreeSource::Host(tree) => edit_host_tree(tree, &machine, identity, &mut out.bytes)?,
    };
    Ok(())
}

/// Refuse a host's `tree` that puts one of the board's devices where the
/// layout `devices` does not, or names, for one of them that drives an
/// interrupt line — the UART, the RTC, the GPIO and the virtio transports —
/// an interrupt `wiring` does not give it: QEMU's `arm_load_dtb` takes such
/// a tree, and its guest drives registers nothing answers at or waits on a
/// line the device does not drive. The PCIe host's INTA to INTD and the
/// GICv2m frame's SPIs no device of the board drives, the bus having none,
/// so how the tree describes them is its own.
///
/// The tree is read as the board's tree and QEMU's are written: the devices
/// are children of the root, and their interrupts go to an interrupt
/// controller of three-cell specifiers, as the GIC's are. Each enabled child
/// ([`fdt::TreeNode::is_enabled`]) that is one of the board's devices
/// ([`TreeDevice::regions_of`]) must have each `reg` region the device has, in the
/// root's `#address-cells` and `#size-cells` (Devicetree Specification
/// 2.3.5, two and one when absent), where the layout has it
/// ([`BuildError::HostTreeAddress`]): the frames of the GIC of version
/// `gic` as its binding lists them, as many of them as the node names — a
/// GICv2's distributor, CPU interface, virtual interface control and
/// virtual CPU interface, a GICv3's distributor and Redistributor region;
/// every other device's first region. A child whose `reg` holds no such address is none
/// of the board's. The GICv2m frame and the ITS, children of the GIC's node
/// to which no device of the board's empty bus sends an MSI, the tree
/// places as it likes. A device's
/// interrupt is the first its `interrupts-extended`
/// names (2.4.1.3), which Linux reads before `interrupts`
/// (`of_irq_parse_one`), or else its `interrupts` first specifier, whose
/// parent is its `interrupt-parent`, or the root's (2.4.1.1); either is
/// read as the GIC binding reads a specifier (a type cell, 0 for an SPI,
/// then the SPI's number), and one whose parent is no such controller names
/// no SPI of the GIC's. A device the tree leaves out, or gives no
/// interrupt, the tree leaves alone. The keys of an enabled `gpio-keys`
/// child of the root are checked as [`check_key`] says.
fn check_host_tree(
    tree: &[u8],
    wiring: Wiring,
    devices: DeviceLayout,
    gic: GicVersion,
) -> Result<(), BuildError> {
    let windows = devices.windows();
    let mut cells = RegCells::DEFAULT;
    let mut root_parent = None;
    let mut parents = ParentCache::EMPTY;
    // Whether the child of the root last met is an enabled `gpio-keys`,
    // whose own children are its keys.
    let mut in_keys = false;
    fdt::each_node(tree, |node| {
        match node.depth() {
            0 => {
                cells = RegCells {
                    address: node.cell_or("#address-cells", RegCells::DEFAULT.address)?,
                    size: node.cell_or("#size-cells", RegCells::DEFAULT.size)?,
                };
                root_parent = node
                    .property("interrupt-parent")?
                    .map(|p| fdt::cell(p, 0))
                    .transpose()?;
                return Ok(());
            }
            1 => {}
            2 if in_keys => return check_key(tree, node, cells, devices),
            _ => return Ok(()),
        }
        let enabled = node.is_enabled()?;
        in_keys = enabled && compatible_names(node, b"gpio-keys")?;
        if !enabled {
            return Ok(());
        }
        let Some(reg) = node.property("reg")? else {
            return Ok(());
        };
        let Some(address) = reg_address(reg, cells, 0) else {
            return Ok(());
        };
        if let Some(regions) = TreeDevice::regions_of(node, gic)? {
            for (region, &frame) in regions.iter().enumerate() {
                let Some(named) = reg_address(reg, cells, region) else {
                    break;
                };
                if !frame.is_at(named, windows, gic) {
                    return Err(BuildError::HostTreeAddress(HostTreeAddress {
                        device: frame,
                        named,
                        board: frame.board_address(windows, gic),
                    }));
                }
            }
        }
        let Some(wired) = device_at(address, wiring, windows) else {
            return Ok(());
        };
        // An empty property names no interrupt (2.4.1.1, 2.4.1.3).
        let named = match (
            node.property("interrupts-extended")?
                .filter(|v| !v.is_empty()),
            node.property("interrupts")?.filter(|v| !v.is_empty()),
        ) {
            (Some(extended), _) => {
                let parent = fdt::cell(extended, 0)?;
                gic_spi(tree, &mut parents, parent, extended.get(4..))?
            }
            (None, Some(interrupts)) => {
                let own = node
                    .property("interrupt-parent")?
                    .map(|p| fdt::cell(p, 0))
                    .transpose()?;
                match own.or(root_parent) {
                    Some(parent) => gic_spi(tree, &mut parents, parent, Some(interrupts))?,
                    None => None,
                }
            }
            (None, None) => return Ok(()),
        };
        if named == Some(wired.spi) {
            Ok(())
        } else {
            Err(BuildError::HostTreeInterrupt(HostTreeInterrupt {
                source: wired.source,
                named,
                wired: wired.spi,
            }))
        }
    })
}

/// Refuse a host tree's `gpio-keys` key on the board's GPIO that names a
/// line other than the one the power button drives
/// ([`DeviceLayout::power_button_line`]), which is the only line of the
/// board's that anything outside drives: a guest following the tree would
/// wait on a line that never changes ([`BuildError::HostTreePowerButton`]).
/// A key is an enabled child of `gpio-keys` whose `gpios` names a GPIO
/// controller's phandle and then the line (the `gpio-keys` and PL061
/// bindings, `#gpio-cells` 2: the line, then its flags); the controller is
/// the board's GPIO when it is a child of the root whose first `reg` region,
/// in the root's `cells`, is where the layout has the GPIO, and a phandle no
/// node has is a malformed tree. A key named only by its `interrupts`, or on
/// another controller, the tree describes as it likes.
fn check_key(
    tree: &[u8],
    key: fdt::TreeNode<'_>,
    cells: RegCells,
    devices: DeviceLayout,
) -> Result<(), BuildError> {
    if !key.is_enabled()? {
        return Ok(());
    }
    let Some(gpios) = key.property("gpios")?.filter(|v| !v.is_empty()) else {
        return Ok(());
    };
    let named = fdt::cell(gpios, 1)?;
    let controller =
        fdt::node_with_phandle(tree, fdt::cell(gpios, 0)?)?.ok_or(DeviceTreeError::Malformed)?;
    let address = match controller.property("reg")? {
        Some(reg) if controller.depth() == 1 => reg_address(reg, cells, 0),
        Some(_) | None => None,
    };
    let wired = devices.power_button_line();
    if address != Some(devices.windows().gpio) || named == u32::from(wired) {
        Ok(())
    } else {
        Err(BuildError::HostTreePowerButton(HostTreePowerButton {
            named,
            wired,
        }))
    }
}

/// Whether `node`'s `compatible` list holds `name` (Devicetree
/// Specification 2.3.1).
fn compatible_names(node: fdt::TreeNode<'_>, name: &[u8]) -> Result<bool, DeviceTreeError> {
    Ok(node
        .property("compatible")?
        .is_some_and(|list| list.split(|&b| b == 0).any(|c| c == name)))
}

/// What kind of interrupt parent a node is.
///
/// Closed (R5).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ParentKind {
    /// An interrupt controller of three-cell specifiers, as the GIC is.
    GicLike,
    /// Any other node.
    Other,
}

impl ParentKind {
    /// What kind `node` is.
    fn of(node: fdt::TreeNode<'_>) -> Result<Self, DeviceTreeError> {
        let controller = node.property("interrupt-controller")?.is_some();
        Ok(if controller && node.cell_or("#interrupt-cells", 0)? == 3 {
            Self::GicLike
        } else {
            Self::Other
        })
    }
}

/// An interrupt parent looked up, by its phandle.
#[derive(Clone, Copy)]
struct KnownParent {
    phandle: u32,
    kind: ParentKind,
}

/// The interrupt parent last looked up: the devices of a tree share one, so
/// each build looks it up once.
struct ParentCache {
    last: Option<KnownParent>,
}

impl ParentCache {
    const EMPTY: Self = Self { last: None };
}

/// The SPI the specifier at the head of `specifier` names, its parent the
/// node whose phandle is `parent`: `None` where the parent is no interrupt
/// controller of three-cell specifiers, or the specifier is no SPI's.
fn gic_spi(
    tree: &[u8],
    parents: &mut ParentCache,
    parent: u32,
    specifier: Option<&[u8]>,
) -> Result<Option<Spi>, DeviceTreeError> {
    let kind = match parents.last {
        Some(known) if known.phandle == parent => known.kind,
        Some(_) | None => {
            let node = fdt::node_with_phandle(tree, parent)?.ok_or(DeviceTreeError::Malformed)?;
            let kind = ParentKind::of(node)?;
            parents.last = Some(KnownParent {
                phandle: parent,
                kind,
            });
            kind
        }
    };
    Ok(match (specifier, kind) {
        (Some(specifier), ParentKind::GicLike) => specifier_spi(specifier),
        (Some(_), ParentKind::Other) | (None, _) => None,
    })
}

/// One of the board's devices, by the SPI the wiring gives it.
struct WiredDevice {
    source: InterruptSource,
    spi: Spi,
}

/// The device whose registers are at `address` in the layout `windows`, if
/// one of the board's devices with an interrupt line is: the UART, the RTC,
/// the GPIO or a virtio transport.
fn device_at(address: PhysAddr, wiring: Wiring, windows: DeviceWindows) -> Option<WiredDevice> {
    let wired = |source, spi| Some(WiredDevice { source, spi });
    if address == windows.uart {
        wired(InterruptSource::Uart, wiring.uart())
    } else if address == windows.rtc {
        wired(InterruptSource::Rtc, wiring.rtc())
    } else if address == windows.gpio {
        wired(InterruptSource::Gpio, wiring.gpio())
    } else {
        match windows.virtio.slot_of(address) {
            Some(TransportRegister { slot, reg }) if reg.get() == 0 => {
                wired(InterruptSource::Virtio, wiring.virtio(slot))
            }
            Some(_) | None => None,
        }
    }
}

/// One of the board's devices a host's tree describes by its registers.
///
/// Closed (R5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TreeDevice {
    /// The GIC's distributor, the GIC node's first `reg` region.
    GicDistributor,
    /// The GIC's CPU interface, its second.
    GicCpuInterface,
    /// The GIC's virtual interface control registers (`GICH`), its third.
    GicVirtualControl,
    /// The GIC's virtual CPU interface (`GICV`), its fourth.
    GicVirtualCpu,
    /// A GICv3's Redistributor region, the GIC node's second `reg` region.
    GicRedistributors,
    Uart,
    Rtc,
    Gpio,
    /// A virtio-mmio transport.
    Virtio,
    /// The PCIe host bridge, by its configuration space.
    PcieHost,
}

impl TreeDevice {
    pub const fn name(self) -> &'static str {
        match self {
            Self::GicDistributor => "the GIC's distributor",
            Self::GicCpuInterface => "the GIC's CPU interface",
            Self::GicVirtualControl => "the GIC's virtual interface control",
            Self::GicVirtualCpu => "the GIC's virtual CPU interface",
            Self::GicRedistributors => "the GIC's Redistributors",
            Self::Uart => "the UART",
            Self::Rtc => "the RTC",
            Self::Gpio => "the GPIO",
            Self::Virtio => "a virtio transport",
            Self::PcieHost => "the PCIe host",
        }
    }

    /// What a node's `reg` regions are, in order, if it is one of the
    /// board's devices: by its being an interrupt controller of three-cell
    /// specifiers, the frames of the GIC of version `gic` as its binding
    /// lists them; by its `compatible` (each one's binding), any other
    /// device's one.
    fn regions_of(
        node: fdt::TreeNode<'_>,
        gic: GicVersion,
    ) -> Result<Option<&'static [Self]>, DeviceTreeError> {
        if ParentKind::of(node)? == ParentKind::GicLike {
            return Ok(Some(match gic {
                GicVersion::V2 => &[
                    Self::GicDistributor,
                    Self::GicCpuInterface,
                    Self::GicVirtualControl,
                    Self::GicVirtualCpu,
                ],
                GicVersion::V3 => &[Self::GicDistributor, Self::GicRedistributors],
            }));
        }
        let Some(compatible) = node.property("compatible")? else {
            return Ok(None);
        };
        let names = |name: &[u8]| compatible.split(|&b| b == 0).any(|c| c == name);
        Ok(if names(b"arm,pl011") {
            Some(&[Self::Uart])
        } else if names(b"arm,pl031") {
            Some(&[Self::Rtc])
        } else if names(b"arm,pl061") {
            Some(&[Self::Gpio])
        } else if names(b"virtio,mmio") {
            Some(&[Self::Virtio])
        } else if names(b"pci-host-ecam-generic") {
            Some(&[Self::PcieHost])
        } else {
            None
        })
    }

    /// Whether `address` is where the layout `windows` has the device, with
    /// a GIC of version `gic`: for a virtio transport, any transport's
    /// registers.
    fn is_at(self, address: PhysAddr, windows: DeviceWindows, gic: GicVersion) -> bool {
        match self {
            Self::GicDistributor
            | Self::GicCpuInterface
            | Self::GicVirtualControl
            | Self::GicVirtualCpu
            | Self::GicRedistributors
            | Self::Uart
            | Self::Rtc
            | Self::Gpio
            | Self::PcieHost => address == self.board_address(windows, gic),
            Self::Virtio => matches!(
                windows.virtio.slot_of(address),
                Some(TransportRegister { reg, .. }) if reg.get() == 0
            ),
        }
    }

    /// Where the layout `windows` has the device, with a GIC of version
    /// `gic`: for the virtio transports, the first.
    fn board_address(self, windows: DeviceWindows, gic: GicVersion) -> PhysAddr {
        match self {
            Self::GicDistributor => match gic {
                GicVersion::V2 => windows.gic.dist,
                GicVersion::V3 => windows.gic_v3.dist,
            },
            Self::GicRedistributors => windows.gic_v3.redist,
            Self::GicCpuInterface => windows.gic.cpu,
            Self::GicVirtualControl => windows.gic.hyp,
            Self::GicVirtualCpu => windows.gic.vcpu,
            Self::Uart => windows.uart,
            Self::Rtc => windows.rtc,
            Self::Gpio => windows.gpio,
            Self::Virtio => windows.virtio.first,
            Self::PcieHost => windows.pcie.ecam.base,
        }
    }
}

impl core::fmt::Display for TreeDevice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.name())
    }
}

/// One of the board's devices a host's device tree puts at an address the
/// configuration's layout ([`VirtConfig::layout`]) does not: a guest
/// following the tree would drive registers no device answers at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HostTreeAddress {
    pub device: TreeDevice,
    /// Where the tree puts it.
    pub named: PhysAddr,
    /// Where the layout has it; for the virtio transports, the first.
    pub board: PhysAddr,
}

impl core::fmt::Display for HostTreeAddress {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "the device tree puts {} at {:#x}, where the device layout has it at {:#x}; \
             the board has its devices where its layout puts them, so a tree describing \
             them there, or a layout that has them where the tree does, boots",
            self.device,
            self.named.get(),
            self.board.get()
        )
    }
}

impl core::error::Error for HostTreeAddress {}

/// The SPI an interrupt specifier of the GIC binding names: its type cell
/// 0, then the SPI's number; `None` for any other.
fn specifier_spi(specifier: &[u8]) -> Option<Spi> {
    match (fdt::cell(specifier, 0), fdt::cell(specifier, 1)) {
        (Ok(0), Ok(number)) => Spi::new(number),
        _ => None,
    }
}

/// The address of a `reg`'s region `region` (from 0), its regions `cells`
/// long, if it has that region and 64 bits hold its address.
fn reg_address(reg: &[u8], cells: RegCells, region: usize) -> Option<PhysAddr> {
    // The cell counts are the tree's, so a count no `reg` could hold names
    // no region rather than overflowing.
    let per_region = usize::try_from(cells.address.checked_add(cells.size)?).ok()?;
    let first = region.checked_mul(per_region)?;
    let mut address = 0u64;
    for i in 0..cells.address as usize {
        if address >> 32 != 0 {
            return None;
        }
        address = address << 32 | u64::from(fdt::cell(reg, first.checked_add(i)?).ok()?);
    }
    Some(PhysAddr::new(address))
}

/// How many cells a `reg` region's address and size take, its parent's
/// `#address-cells` and `#size-cells` (Devicetree Specification 2.3.5,
/// two and one when absent).
#[derive(Clone, Copy)]
struct RegCells {
    address: u32,
    size: u32,
}

impl RegCells {
    const DEFAULT: Self = Self {
        address: 2,
        size: 1,
    };
}

/// A host's tree edited as QEMU edits a `-dtb` tree (`arm_load_dtb`), in
/// its order, into `out`, returning its length: every memory node replaced
/// by one for the RAM; `/chosen` added where the tree lacks it, and its
/// command line and initrd set; and the `/psci` node replaced by the
/// board's (as `fdt_add_psci_node` deletes the node a tree has, its
/// function identifiers being the firmware's to name), whose `method`
/// names the conduit the processor's firmware answers on
/// ([`PsciConduit::of`]). The board has no `fw_cfg` and no platform bus,
/// so a `fw-cfg` or `platform-bus` node that is a child of the root, where
/// QEMU's `virt` puts them, goes too; a node of either name deeper in the
/// tree is the host's own and stays. The rest of the tree, its processor
/// and GIC nodes among it, is the host's, but for `/model` and the root
/// `compatible`, which are `identity`'s.
fn edit_host_tree(
    tree: &[u8],
    machine: &Description<'_>,
    identity: &BoardIdentity,
    out: &mut [u8],
) -> Result<usize, DeviceTreeError> {
    const ROOT: NodePath<'static> = NodePath::of("");
    const MEMORY: NodePath<'static> = NodePath::of("memory@40000000");
    const CHOSEN: NodePath<'static> = NodePath::of("chosen");
    const PSCI: NodePath<'static> = NodePath::of("psci");
    const REMOVALS: [Removal<'static>; 4] = [
        Removal::Named("memory"),
        Removal::At(PSCI),
        Removal::RootChild("fw-cfg"),
        Removal::RootChild("platform-bus"),
    ];
    /// The most edits a host's tree gets: the board's two names, the memory
    /// node's two properties, `/chosen` and its command line, the initrd's
    /// two properties, and the `/psci` node's two. A kernel boot with a
    /// command line and an initrd makes them all (`tests/virtualization.rs`,
    /// `a_host_tree_booting_a_kernel_gets_every_edit`).
    const MOST_EDITS: usize = 2 + 2 + 2 + 2 + 2;
    let chosen = machine.chosen();
    let reg: [u8; 16] = big_endian_cells(&[RAM_BASE, machine.ram_len], 8);
    let initrd = chosen
        .initrd
        .map(|r| (r.start.get().to_be_bytes(), r.end.get().to_be_bytes()));
    let mut edits = [Edit::node(CHOSEN); MOST_EDITS];
    let mut count = 0;
    let mut push = |edit| {
        edits[count] = edit;
        count += 1;
    };
    push(Edit::set(ROOT, "model", Value::String(identity.model())));
    push(Edit::set(
        ROOT,
        "compatible",
        Value::Bytes(identity.compatible().property()),
    ));
    // `fdt_add_memory_node`.
    push(Edit::set(MEMORY, "device_type", Value::String("memory")));
    push(Edit::set(MEMORY, "reg", Value::Bytes(&reg)));
    // `/chosen`, added where the tree lacks it.
    push(Edit::node(CHOSEN));
    if let Some(bootargs) = chosen.bootargs {
        push(Edit::set(CHOSEN, "bootargs", Value::String(bootargs)));
    }
    if let Some((start, end)) = &initrd {
        push(Edit::set(CHOSEN, "linux,initrd-start", Value::Bytes(start)));
        push(Edit::set(CHOSEN, "linux,initrd-end", Value::Bytes(end)));
    }
    // The board's `/psci` node, as `fdt_add_psci_node` writes its own.
    push(Edit::set(PSCI, "compatible", Value::Bytes(PSCI_COMPATIBLE)));
    push(Edit::set(
        PSCI,
        "method",
        Value::String(machine.levels.psci.method()),
    ));
    fdt::rebuild(tree, &REMOVALS, &edits[..count], out)
}

/// What a build works out before it touches any memory: where the boot's
/// pieces go, the device tree that describes them, and the SPIs the
/// devices drive.
struct Plan {
    boot: BootRecord,
    device_tree: DeviceTree,
    wiring: Wiring,
}

/// Place the boot's images in `ram` and describe the machine `config`
/// gives, its processor of the levels `L`, whose firmware answers PSCI on
/// the conduit they give it, named `identity`, refusing what does not fit.
/// Nothing is allocated or written yet, so a refusal leaves a caller's loan
/// untouched.
fn plan<L: Levels>(
    source_tree: TreeSource<'_>,
    choice: BootChoice<'_>,
    ram: RamSize,
    config: &VirtConfig,
    identity: &BoardIdentity,
) -> Result<Plan, BuildError> {
    let cpu = config.cpu;
    cpu.check_counter_rate(config.counter)
        .map_err(BuildError::FixedCounterRate)?;
    check_gic(config)?;
    let wiring = config
        .interrupts
        .wire(config.gic.spis, config.layout)
        .map_err(BuildError::InterruptMap)?;
    if let TreeSource::Host(tree) = source_tree {
        check_host_tree(tree, wiring, config.layout, config.gic_version)?;
    }
    let ram_len = ram.get();
    let boot = match choice {
        BootChoice::Firmware(_) => BootRecord::Firmware,
        BootChoice::Kernel(k) => BootRecord::Kernel {
            layout: boot::layout(ram_len, &k.image, k.initrd.len() as u64)?,
        },
        BootChoice::Bare => BootRecord::Bare,
    };
    let mut device_tree = DeviceTree::EMPTY;
    let layout = match boot {
        BootRecord::Kernel { layout } => Some(layout),
        BootRecord::Firmware | BootRecord::Bare => None,
    };
    if !matches!(boot, BootRecord::Bare) {
        let machine = Description {
            ram_len,
            cpu,
            choice,
            layout,
            levels: TreeLevels::of::<L>(cpu),
            wiring,
            devices: config.layout,
            gic_version: config.gic_version,
        };
        describe(source_tree, machine, identity, &mut device_tree)?;
        let tree_len = device_tree.len as u64;
        match layout {
            Some(layout) => layout.fit_device_tree(ram_len, tree_len)?,
            None if tree_len > ram_len => {
                return Err(BuildError::DeviceTree(DeviceTreeError::TooLarge));
            }
            None => {}
        }
    }
    Ok(Plan {
        boot,
        device_tree,
        wiring,
    })
}

/// Refuse a GIC the configuration's processor cannot have: a GICv3 whose
/// priority bits are not those of the CPU interface the processor
/// implements ([`BuildError::GicCpuInterface`]).
fn check_gic(config: &VirtConfig) -> Result<(), BuildError> {
    match config.gic_version {
        GicVersion::V2 => Ok(()),
        GicVersion::V3 => match config.cpu.gic_cpu_interface_bits() {
            Some(interface) if interface != config.gic.priority_bits => {
                Err(BuildError::GicCpuInterface(GicCpuInterfaceBits {
                    cpu: config.cpu,
                    interface,
                    configured: config.gic.priority_bits,
                }))
            }
            Some(_) | None => Ok(()),
        },
    }
}

/// The processor's System register interface to the GIC CPU interface: a
/// GICv3's, of its priority bits and the processor's virtual interface, or
/// none with a GICv2.
const fn gic_cpu_interface(config: &VirtConfig) -> GicCpuInterface {
    match config.gic_version {
        GicVersion::V2 => GicCpuInterface::Absent,
        GicVersion::V3 => GicCpuInterface::SystemRegisters(SystemRegisterInterface {
            priority_bits: config.gic.priority_bits,
            virtual_interface: config.cpu.gic_virtual_interface(config.gic.priority_bits),
        }),
    }
}

/// The machine `plan` describes, in `storage`, its devices named `identity`,
/// started.
fn assemble<S: GuestStorage, L: Levels, I: Instrumentation>(
    config: VirtConfig,
    plan: Plan,
    storage: S,
    observer: I,
    plugs: Plugs,
    identity: BoardIdentity,
) -> VirtMachine<S, L, I> {
    let Plan {
        boot,
        device_tree,
        wiring,
    } = plan;
    // The plan checked the model's counter rate
    // (`CpuModel::check_counter_rate`). The processor's
    // PERIPHBASE input is tied to where the layout has the GIC.
    let mut cpu = Cpu::<L>::implementing(
        CpuConfig {
            ips: config.ips,
            reset_pc: FLASH0_BASE,
        },
        config
            .cpu
            .implementation()
            .counting_at(config.counter)
            .with_periphbase(config.layout.windows().gic.periphbase)
            .with_gic(gic_cpu_interface(&config)),
    );
    cpu.set_debug_stops(config.debug_stops);
    cpu.set_spectre_report(config.spectre);
    #[cfg(feature = "alloc")]
    cpu.cover_code_memory(storage.ram().len() as u64);
    let devices = plugs.devices;
    let mut machine = VirtMachine {
        cpu,
        board: VirtBoard::new(
            storage,
            // The PL031 is a 32-bit wrapping counter, including before 1970.
            u64::from(config.rtc_epoch.unix_seconds() as u32),
            plugs,
            &identity,
            BoardGic {
                version: config.gic_version,
                extensions: gic_extensions::<L>(),
                virtual_interface: config.cpu.gic_virtual_interface(config.gic.priority_bits),
                shape: config.gic,
            },
            wiring,
            config.transport_order,
            config.layout,
        ),
        identity_hash: identity_hash(&identity),
        observer,
        config,
        boot,
        devices,
        device_tree,
        next_event: 0,
        pmu_event: u64::MAX,
        power: PowerState::Running,
        terminal: TerminalKeyboard::new(),
        exits: Exits::EMPTY,
        stop: StopSource::None,
    };
    machine.start();
    machine
}

// ---------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------

/// Why a run returned.
///
/// Closed (R5): each variant names one way a run ends.
/// [`BatchOutcome::is_terminal`] is there for a caller that only needs to
/// know whether stepping again makes progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StopReason {
    /// The budget was spent; running again continues.
    BudgetExhausted,
    /// The processor waits and nothing is scheduled to end its wait: no
    /// interrupt, no event, no timeout. With a tick budget, time advanced to
    /// the end of it; only the host (serial input, the power button) can
    /// wake the guest now.
    Halted,
    /// A host flag or a device subscriber requested a stop. A raised host
    /// flag remains in effect until the host lowers it.
    StopRequested,
    /// The program counter reached an exit address ([`VirtMachine::set_exits`]
    /// or [`VirtMachine::emu_start`]'s `until`). Nothing at it has executed.
    ExitReached,
    /// PSCI `SYSTEM_OFF`: the guest switched the machine off.
    PoweredOff,
    /// PSCI `SYSTEM_RESET`, with [`OnResetRequest::Stop`]: the guest asked
    /// for a reset and the host decides ([`Power::reset`]).
    ResetRequested,
    /// PSCI `CPU_OFF` on the only processor: nothing can run again until a
    /// reset.
    ProcessorOff,
    /// An UNDEFINED instruction, with `DebugStops::on_undefined` set.
    Undefined(UndefinedInsn),
    /// An access to nothing, with `DebugStops::on_bus_fault` set.
    BusFault { pc: u64, addr: u64 },
}

/// What one run did.
///
/// A named struct rather than a tuple (R0): one field says how far the run
/// got, the other why it stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[must_use = "the stop reason says whether stepping again makes progress"]
pub struct BatchOutcome {
    /// Instructions retired. Time a waiting processor skipped is not in it;
    /// [`VirtMachine::ticks`] tells time.
    pub progress: Progress,
    pub stop: StopReason,
}

impl BatchOutcome {
    /// Whether the machine should not be stepped again without host action.
    ///
    /// `BudgetExhausted` and `Halted` are ordinary yields. `ExitReached`
    /// ends the run a caller asked for. The rest mean execution cannot
    /// continue as it is: the guest switched off or asked for a reset, the
    /// host asked to stop, or the processor met something it will meet
    /// again.
    pub fn is_terminal(&self) -> bool {
        match self.stop {
            StopReason::BudgetExhausted | StopReason::Halted => false,
            StopReason::StopRequested
            | StopReason::ExitReached
            | StopReason::PoweredOff
            | StopReason::ResetRequested
            | StopReason::ProcessorOff
            | StopReason::Undefined(_)
            | StopReason::BusFault { .. } => true,
        }
    }
}

/// What state a machine's power is in, asked at any time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PowerState {
    /// Executing, or waiting (`WFI`, `WFE` and their timed forms) — either
    /// way, alive.
    Running,
    /// The guest called PSCI `SYSTEM_OFF`.
    PoweredOff,
    /// The guest called PSCI `CPU_OFF` on the only processor.
    ProcessorOff,
}

/// How often a run looks at its stop flag, in ticks: often enough that a
/// stop lands within a millisecond of host time, rarely enough that the
/// look is free.
const STOP_POLL_TICKS: u64 = 1 << 16;

// A slice bounds the run of a burst (`Cpu::bound_run`), which is shorter
// than 2^32 instructions.
const _: () = assert!(STOP_POLL_TICKS < 1 << 32);

/// The most exit addresses a machine watches at once.
pub const MAX_EXITS: usize = 16;

/// More exit addresses than a machine watches at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TooManyExits {
    pub requested: usize,
}

impl core::fmt::Display for TooManyExits {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{} exit addresses requested; a machine watches at most {MAX_EXITS}",
            self.requested
        )
    }
}

impl core::error::Error for TooManyExits {}

#[derive(Clone, Copy)]
struct Exits {
    addrs: [u64; MAX_EXITS + 1],
    len: usize,
}

impl Exits {
    const EMPTY: Self = Self {
        addrs: [0; MAX_EXITS + 1],
        len: 0,
    };

    #[inline]
    fn contains(&self, pc: u64) -> bool {
        self.addrs[..self.len].contains(&pc)
    }

    /// The exit addresses.
    #[inline]
    fn addresses(&self) -> &[u64] {
        &self.addrs[..self.len]
    }

    /// How many instructions, at most `limit`, run in sequence from `pc`
    /// before one at an exit address.
    #[inline]
    fn instructions_before(&self, pc: u64, limit: u64) -> u64 {
        self.addrs[..self.len]
            .iter()
            .filter(|&&exit| exit > pc && (exit - pc).is_multiple_of(4))
            .map(|&exit| (exit - pc) / 4)
            .fold(limit, u64::min)
    }
}

/// Where a machine's stop flag comes from.
enum StopSource {
    None,
    #[cfg(feature = "alloc")]
    Shared(Arc<AtomicBool>),
    Static(&'static AtomicBool),
}

impl StopSource {
    #[inline]
    fn raised(&self) -> bool {
        match self {
            Self::None => false,
            #[cfg(feature = "alloc")]
            Self::Shared(flag) => flag.load(Ordering::Relaxed),
            Self::Static(flag) => flag.load(Ordering::Relaxed),
        }
    }
}

/// A clonable handle that stops a machine from another thread.
///
/// Raising it ends the running batch within 65,536 ticks with
/// [`StopReason::StopRequested`], and every batch after, until it is lowered.
#[cfg(feature = "alloc")]
#[derive(Debug, Clone)]
pub struct StopHandle(Arc<AtomicBool>);

#[cfg(feature = "alloc")]
impl StopHandle {
    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Lower the flag, so the machine runs again.
    pub fn reset(&self) {
        self.0.store(false, Ordering::Relaxed);
    }

    pub fn is_stopping(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

// Expand into both static loops. This preserves the fixed board's field
// accesses and evaluation order in the interpreter's hot loop.
macro_rules! run_ends {
    ($cpu:expr, $budget:expr) => {
        match $budget {
            RunBudget::Ticks(n) => ($cpu.icount.saturating_add(n.ticks()), u64::MAX),
            RunBudget::Instructions(n) => (u64::MAX, $cpu.retired.saturating_add(n.get())),
        }
    };
}

macro_rules! wait_target {
    ($cpu:expr, $next_event:expr) => {{
        let own_end = $cpu.wake_deadline().map(VmInstant::ticks);
        $next_event.into_iter().chain(own_end).min()
    }};
}

#[cfg(feature = "custom-board")]
pub mod custom;
#[cfg(feature = "custom-board")]
pub mod link;

/// What bringing the machine up to date after a device access did to its
/// next event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NextEvent {
    /// A timer register write or a device moved a deadline, and the next
    /// event was worked out again.
    WorkedOutAgain,
    /// It is where it was.
    Unchanged,
}

/// How a slice of the run loop ended.
enum Slice {
    /// It reached its end tick; the run decides whether that was the budget.
    Done,
    Stopped(StopReason),
}

/// A processor of the model [`VirtConfig::cpu`] names on QEMU's `virt`
/// board.
///
/// `S` is where its memory lives (`OwnedStorage`, with `alloc`, or
/// [`LentStorage`]); `L` is the exception levels its processor implements
/// ([`NoEl2`], or [`WithEl2`] from [`MachineBuilder::with_el2`]); `I`
/// watches it run ([`NoInstrumentation`] unless the builder was given an
/// observer).
//
// The declared order is the layout (`repr(C)`), chosen for `run_until`,
// whose register allocation follows it (README "Speed"). The board is
// last, so that no device's size moves another field. Only fixed-size
// records come before the CPU, and neither the CPU nor the board is at
// offset 0: a field there shares the machine's address, and the loop's
// registers are allocated differently.
#[repr(C)]
pub struct VirtMachine<S, L: Levels, I = NoInstrumentation> {
    stop: StopSource,
    boot: BootRecord,
    cpu: Cpu<L>,
    /// The virtio devices it was built with.
    devices: VirtioDevices,
    /// What it tells the guest it is, as a snapshot fingerprints it
    /// ([`identity_hash`]).
    identity_hash: u64,
    config: VirtConfig,
    exits: Exits,
    terminal: TerminalKeyboard,
    device_tree: DeviceTree,
    /// The next tick at which a timer or device output changes by itself.
    next_event: u64,
    /// The instruction count at which a PMU counter can next overflow, at
    /// the soonest (`Cpu::pmu_outputs`): the PMU counts only while the
    /// processor runs, so its next event is an instruction count, not a
    /// tick.
    pmu_event: u64,
    power: PowerState,
    observer: I,
    board: VirtBoard<S>,
}

/// Copy `src` into `ram` at `offset`. The builder checked every placement
/// against the RAM it made, so this cannot run past the end; were it ever
/// to, nothing is written.
fn place(ram: &mut [u8], offset: u64, src: &[u8]) {
    let start = offset as usize;
    if let Some(dst) = start
        .checked_add(src.len())
        .and_then(|end| ram.get_mut(start..end))
    {
        dst.copy_from_slice(src);
    }
}

/// Guest RAM as a bus with nothing else on it, for walks a host makes: a
/// descriptor outside RAM reads as an external abort rather than as a
/// device register read that would change the device.
struct RamView<'a>(&'a [u8]);

impl PhysBus for RamView<'_> {
    fn read(
        &mut self,
        addr: PhysAddr,
        width: AccessWidth,
        _clock: rusty_box_core::VmClock,
    ) -> Result<u64, BusFault> {
        let off = addr.get().checked_sub(RAM_BASE).ok_or(BusFault::Unmapped)?;
        let off = usize::try_from(off).map_err(|_| BusFault::Unmapped)?;
        load_le(self.0, off, width).ok_or(BusFault::Unmapped)
    }

    fn write(
        &mut self,
        _addr: PhysAddr,
        _width: AccessWidth,
        _value: u64,
        _clock: rusty_box_core::VmClock,
    ) -> Result<(), BusFault> {
        Err(BusFault::Unmapped)
    }
}

/// Why a host memory access failed.
///
/// Closed (R5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryError {
    /// The physical address is not in RAM. Device windows are reached by
    /// running the guest, not by a host access that would change them.
    NotRam { addr: u64 },
    /// The virtual address has no translation.
    Translation { va: u64, fault: NoTranslation },
}

impl core::fmt::Display for MemoryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NotRam { addr } => write!(f, "{addr:#x} is not in RAM"),
            Self::Translation { va, .. } => write!(f, "{va:#x} does not translate"),
        }
    }
}

/// A failed translation's fault is the error's source, which the message
/// leaves to it.
impl core::error::Error for MemoryError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Translation { fault, .. } => Some(fault),
            Self::NotRam { .. } => None,
        }
    }
}

impl<S: GuestStorage, L: Levels, I: Instrumentation> VirtMachine<S, L, I> {
    /// Put the guest at its first instruction: the boot images in RAM, the
    /// processor at its entry state, the devices reset. Memory a boot does
    /// not load is left as it is.
    fn start(&mut self) {
        let reset_pc = match self.boot {
            BootRecord::Firmware => FLASH0_BASE,
            BootRecord::Kernel { layout } => RAM_BASE + layout.kernel_offset,
            BootRecord::Bare => RAM_BASE,
        };
        self.cpu.reset_keeping_time(reset_pc);
        self.board.reset_devices(self.cpu.clock());
        let parts = self.board.storage.parts();
        match self.boot {
            // Firmware finds the tree at the base of RAM, as on QEMU.
            BootRecord::Firmware => place(parts.ram, 0, self.device_tree.as_slice()),
            BootRecord::Kernel { layout } => {
                place(
                    parts.ram,
                    layout.device_tree_offset,
                    self.device_tree.as_slice(),
                );
                place(parts.ram, layout.kernel_offset, parts.kernel);
                if let Some(offset) = layout.initrd_offset {
                    place(parts.ram, offset, parts.initrd);
                }
                // booting.rst §4: x0 the device tree's physical address,
                // x1 to x3 zero; every other register keeps its reset
                // value (`cpu::reset`).
                self.cpu
                    .set_reg(Reg::X0, RAM_BASE + layout.device_tree_offset);
                for reserved in [Reg::X1, Reg::X2, Reg::X3] {
                    self.cpu.set_reg(reserved, 0);
                }
                // And the console set up, as firmware would leave it.
                self.board
                    .set_up_console(boot::DIRECT_BOOT_CONSOLE_BAUD, self.cpu.clock());
            }
            BootRecord::Bare => {}
        }
        self.power = PowerState::Running;
        self.sync_events();
    }

    /// Re-evaluate everything that changes with time or with a timer
    /// register: the timer PPIs, the DCC's and the PMU's, the time-driven
    /// devices, the processor's interrupt inputs, and the next tick at which
    /// any of them changes, and the next instruction at which a PMU counter
    /// can overflow.
    fn sync_events(&mut self) {
        match self.board.gic_v3 {
            Some(_) => self.sync_events_through::<ThroughGicV3>(),
            None => self.sync_events_through::<ThroughGicV2>(),
        }
    }

    /// [`VirtMachine::sync_events`], the processor's interrupt inputs
    /// driven from the GIC `G` reaches. Out of line: it runs at events, not
    /// between instructions, which keeps the run loop that calls it small.
    #[inline(never)]
    fn sync_events_through<G: GicPath>(&mut self) {
        self.cpu.take_outputs_dirty();
        self.board.set_timer_lines(self.cpu.timer_lines());
        self.board.set_dcc_line(self.cpu.dcc_interrupt());
        let pmu = self.cpu.pmu_outputs();
        self.board.set_pmu_line(pmu.interrupt);
        self.pmu_event = pmu.next_overflow.map_or(u64::MAX, |at| at.get());
        let device_deadline = self.board.advance_devices(self.cpu.clock());
        let timer_deadline = self.cpu.next_timer_deadline();
        self.next_event = timer_deadline
            .into_iter()
            .chain(device_deadline)
            .min()
            .map_or(u64::MAX, VmInstant::ticks);
        G::drive(&mut self.cpu, &self.board);
    }

    /// Run until `budget` is spent or something stops the machine.
    ///
    /// An instruction budget retires exactly that many instructions, across
    /// calls as within one. A tick budget advances guest time exactly, which
    /// is what a guest that waits for interrupts needs: a waiting processor
    /// retires nothing while its timers keep running.
    pub fn step(&mut self, budget: RunBudget) -> BatchOutcome {
        self.run::<false>(budget)
    }

    /// Unicorn's `uc_emu_start`: run from `begin` until the program counter
    /// reaches `until` or an exit address, or `count` instructions retire.
    /// `None` leaves that bound off. A waiting processor is woken to run from
    /// `begin`.
    pub fn emu_start(
        &mut self,
        begin: u64,
        until: Option<u64>,
        count: Option<u64>,
    ) -> BatchOutcome {
        self.cpu.set_reg(Reg::Pc, begin);
        self.cpu.activity = Activity::Running;
        let configured = self.exits;
        if let Some(addr) = until {
            self.exits.addrs[self.exits.len] = addr;
            self.exits.len += 1;
        }
        let outcome = self.run::<true>(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(count.unwrap_or(u64::MAX)),
        ));
        self.exits = configured;
        outcome
    }

    /// End every run when the program counter reaches one of `exits`, before
    /// the instruction there executes. An empty list watches nothing.
    ///
    /// # Errors
    ///
    /// [`TooManyExits`] past [`MAX_EXITS`] addresses; the list is unchanged.
    pub fn set_exits(&mut self, exits: &[u64]) -> Result<(), TooManyExits> {
        if exits.len() > MAX_EXITS {
            return Err(TooManyExits {
                requested: exits.len(),
            });
        }
        self.exits.addrs[..exits.len()].copy_from_slice(exits);
        self.exits.len = exits.len();
        Ok(())
    }

    /// A run, its loop the one of the board's GIC ([`GicPath`]): chosen
    /// here, once a run, so that no instruction asks which GIC the board
    /// has.
    fn run<const WATCH: bool>(&mut self, budget: RunBudget) -> BatchOutcome {
        let started = self.cpu.retired;
        let stop = match self.board.gic_v3 {
            Some(_) => self.run_until::<WATCH, ThroughGicV3>(budget),
            None => self.run_until::<WATCH, ThroughGicV2>(budget),
        };
        BatchOutcome {
            progress: Progress::Instructions(rusty_box_core::InstructionCount::new(
                self.cpu.retired - started,
            )),
            stop,
        }
    }

    fn run_until<const WATCH: bool, G: GicPath>(&mut self, budget: RunBudget) -> StopReason {
        match self.power {
            PowerState::Running => {}
            PowerState::PoweredOff => return StopReason::PoweredOff,
            PowerState::ProcessorOff => return StopReason::ProcessorOff,
        }
        // Host actions since the last run (serial input, the power button, a
        // register write) may have changed what the processor sees. No burst
        // is counted yet, so the run starts from the next event as it now
        // is either way.
        match self.after_device_access::<G>() {
            NextEvent::WorkedOutAgain | NextEvent::Unchanged => {}
        }
        let (tick_end, instruction_end) = run_ends!(self.cpu, budget);
        // Watch every instruction for an exit only when there are exits.
        let watch = WATCH || self.exits.len > 0;
        loop {
            if self.stop.raised() {
                return StopReason::StopRequested;
            }
            let slice_end = tick_end.min(self.cpu.icount.saturating_add(STOP_POLL_TICKS));
            let slice = if watch {
                self.run_slice::<true, G>(slice_end, tick_end, instruction_end)
            } else {
                self.run_slice::<false, G>(slice_end, tick_end, instruction_end)
            };
            match slice {
                Slice::Done if self.cpu.icount >= tick_end => return StopReason::BudgetExhausted,
                Slice::Done => {}
                Slice::Stopped(reason) => return reason,
            }
        }
    }

    /// The interpreter loop, to tick `slice_end` at most.
    ///
    /// The checks between two instructions are split by how often their
    /// answers can change. The time, budget and wait checks run once per
    /// burst: every instruction retires exactly one tick, so they cannot
    /// change until the burst reaches the nearest of the next event, the
    /// slice end and the instruction budget, or an instruction moves the
    /// next event or puts the processor to sleep, which ends the burst.
    ///
    /// Within a burst the processor runs traces, some of them linked: run
    /// on from the trace before without coming back here, with the checks
    /// made here between them made there (`Cpu::linked_trace`). Interrupt
    /// delivery and the exit check happen before each; within one, neither
    /// can change: the
    /// interrupt lines are re-driven only after an instruction that reached
    /// a device or wrote a timer register, which ends the trace, and the
    /// masks change only by instructions that end a trace. A trace runs no
    /// further than what is left of the burst and the next exit address, so
    /// it stops where the per-instruction checks would have — as QEMU's
    /// icount, when fewer instructions are left than a translation block
    /// holds, runs a block of exactly that many (accel/tcg/cpu-exec.c
    /// `cpu_loop_exec_tb`, with `CF_COUNT_MASK`).
    #[inline(always)]
    fn run_slice<const WATCH: bool, G: GicPath>(
        &mut self,
        slice_end: u64,
        tick_end: u64,
        instruction_end: u64,
    ) -> Slice {
        'slice: loop {
            if self.cpu.icount >= self.next_event || self.cpu.retired >= self.pmu_event {
                self.sync_events_through::<G>();
            }
            if matches!(self.cpu.activity, Activity::Waiting(_)) && !self.cpu.wake_if_pending() {
                // The wait's own end (its timeout, or the event stream's next
                // event) is in the future: had it come, the wait would have
                // ended above.
                let Some(wake) = wait_target!(self.cpu, self.wake_tick()) else {
                    // Nothing will ever wake it but the host: let a tick
                    // budget's time pass at once, as it would idly.
                    if tick_end != u64::MAX {
                        self.cpu.wait_until(VmInstant::from_ticks(tick_end));
                    }
                    return Slice::Stopped(StopReason::Halted);
                };
                let until = wake.min(slice_end);
                self.cpu.wait_until(VmInstant::from_ticks(until));
                if until == slice_end {
                    return Slice::Done;
                }
                continue;
            }
            if self.cpu.icount >= slice_end {
                return Slice::Done;
            }
            if self.cpu.retired >= instruction_end {
                return Slice::Stopped(StopReason::BudgetExhausted);
            }
            // At least one instruction: a next event already due is worked
            // out again before every instruction until it is in the future.
            // The PMU's next overflow, worked out above once due, is past
            // the instructions retired so far.
            let burst = self
                .next_event
                .saturating_sub(self.cpu.icount)
                .max(1)
                .min(slice_end - self.cpu.icount)
                .min(instruction_end - self.cpu.retired)
                .min(self.pmu_event - self.cpu.retired);
            let mut left = burst;
            // A burst is at most a slice, fewer than 2^32 instructions.
            self.cpu.bound_run(burst);
            while left > 0 {
                if self.cpu.interrupt_deliverable() {
                    if let Some(taken) = self.cpu.deliver_interrupt() {
                        self.observer.exception(taken);
                    }
                }
                let pc = self.cpu.pc();
                let limit = if WATCH {
                    if self.exits.contains(pc) {
                        return Slice::Stopped(StopReason::ExitReached);
                    }
                    self.exits.instructions_before(pc, left)
                } else {
                    left
                };
                let retired = self.cpu.retired;
                // A counter poll may be fast-forwarded through the rest of
                // the burst, but past no exit address.
                let exits = if WATCH { self.exits.addresses() } else { &[] };
                // The trace, against the bus of the board's GIC: `G`'s, a
                // constant of the loop's.
                let step = match G::VERSION {
                    GicVersion::V2 => {
                        self.cpu
                            .run_trace(&mut self.board, &mut self.observer, limit, exits)
                    }
                    GicVersion::V3 => self.cpu.run_trace(
                        &mut WithGicV3(&mut self.board),
                        &mut self.observer,
                        limit,
                        exits,
                    ),
                };
                match step {
                    Step::Retired => {}
                    Step::Waiting => {
                        // The slice starts again either way, and a waiting
                        // processor sleeps to the next event as it now is.
                        match self.after_device_access::<G>() {
                            NextEvent::WorkedOutAgain | NextEvent::Unchanged => continue 'slice,
                        }
                    }
                    Step::Stop(cause) => match self.stopped(cause) {
                        Some(reason) => return Slice::Stopped(reason),
                        None => continue 'slice,
                    },
                }
                left -= self.cpu.retired - retired;
                // A burst was counted to the next event: one worked out
                // again ends it.
                if (self.cpu.outputs_dirty || self.board.touched)
                    && self.after_device_access::<G>() == NextEvent::WorkedOutAgain
                {
                    continue 'slice;
                }
            }
        }
    }

    /// Bring the processor's interrupt inputs and the next event up to date
    /// after an instruction that may have changed them.
    #[inline]
    fn after_device_access<G: GicPath>(&mut self) -> NextEvent {
        self.board.touched = false;
        // What a device wrote may be code the processor decoded.
        let written = self.board.dma.take();
        for &span in written.spans() {
            self.cpu.forget_code(span);
        }
        if self.events_moved() {
            self.sync_events_through::<G>();
            NextEvent::WorkedOutAgain
        } else {
            G::drive(&mut self.cpu, &self.board);
            NextEvent::Unchanged
        }
    }

    /// Whether a register access that moves the processor's outputs (a
    /// timer's, or COMMIRQ) or a device access has moved the next event, so
    /// it has to be worked out again.
    #[inline(always)]
    fn events_moved(&self) -> bool {
        self.cpu.outputs_dirty || self.board.deadline_moved
    }

    /// The tick a waiting processor sleeps to, unless its wait ends by
    /// itself sooner ([`Cpu::wake_deadline`]), once the events are worked
    /// out for now: the first tick strictly after now at
    /// which a timer or device output changes by itself, or `None` when
    /// nothing will. That is the next event whenever it is in the future,
    /// which working the events out makes it in every case but one: a
    /// device that reports a deadline it has reached and does not clear.
    /// Such a deadline changes nothing, so the processor sleeps past it.
    #[inline]
    fn wake_tick(&self) -> Option<u64> {
        if self.next_event > self.cpu.icount {
            (self.next_event != u64::MAX).then_some(self.next_event)
        } else {
            self.first_event_after_now()
        }
    }

    /// The first tick strictly after now at which a timer or device output
    /// changes by itself, if one will, passing over every deadline at or
    /// before now.
    #[cold]
    #[inline(never)]
    fn first_event_after_now(&self) -> Option<u64> {
        let now = self.cpu.icount;
        let timer = self
            .cpu
            .next_timer_deadline()
            .map(VmInstant::ticks)
            .filter(|&at| at > now);
        let device = self
            .board
            .next_deadline_after(VmInstant::from_ticks(now))
            .map(|at| at.ticks());
        match (timer, device) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    /// What the machine does about a step that stopped. `None` means it
    /// dealt with it and the run carries on.
    fn stopped(&mut self, cause: StopCause) -> Option<StopReason> {
        Some(match cause {
            StopCause::PowerOff => {
                self.power = PowerState::PoweredOff;
                StopReason::PoweredOff
            }
            StopCause::CpuOff => {
                self.power = PowerState::ProcessorOff;
                StopReason::ProcessorOff
            }
            StopCause::Reset => match self.config.on_reset_request {
                OnResetRequest::Reset => {
                    self.start();
                    return None;
                }
                OnResetRequest::Stop => StopReason::ResetRequested,
            },
            StopCause::Undefined(i) => StopReason::Undefined(i),
            StopCause::BusFault { pc, addr } => StopReason::BusFault { pc, addr },
        })
    }

    // ----- time -----

    /// Guest time since the machine was built, in ticks.
    pub fn ticks(&self) -> u64 {
        self.cpu.icount
    }

    /// Guest time since the machine was built.
    pub fn now(&self) -> VmInstant {
        self.cpu.now()
    }

    /// Instructions retired since the machine was built.
    pub fn instructions(&self) -> u64 {
        self.cpu.instructions()
    }

    /// How many ticks until a timer or device changes an output by itself,
    /// or a waiting processor's wait ends by itself (a `WFIT` or `WFET`
    /// timeout, the event stream ending a `WFE`) — how far a host may skip
    /// a waiting machine with [`RunBudget::Ticks`]. `None` when nothing is
    /// scheduled.
    pub fn ticks_to_next_timer_deadline(&self) -> Option<u64> {
        let deadlines = [
            self.cpu.next_timer_deadline(),
            self.board.next_deadline(),
            self.cpu.wake_deadline(),
        ];
        let next = deadlines.into_iter().flatten().min()?;
        Some(next.since(self.cpu.now()).ticks())
    }

    // ----- stopping -----

    /// A handle that stops this machine from another thread. Every call
    /// hands out a handle to the same flag.
    #[cfg(feature = "alloc")]
    pub fn stop_handle(&mut self) -> StopHandle {
        match &self.stop {
            StopSource::Shared(flag) => StopHandle(Arc::clone(flag)),
            StopSource::None | StopSource::Static(_) => {
                let flag = Arc::new(AtomicBool::new(false));
                self.stop = StopSource::Shared(Arc::clone(&flag));
                StopHandle(flag)
            }
        }
    }

    /// Stop on a flag the host owns for ever — the form a host without an
    /// allocator has. Replaces any stop handle.
    pub fn set_stop_flag(&mut self, flag: &'static AtomicBool) {
        self.stop = StopSource::Static(flag);
    }

    // ----- devices -----

    /// The UART `port` (0 is the only one `virt` has). `None` for any other.
    pub fn serial(&mut self, port: usize) -> Option<Serial<'_, S>> {
        (port == 0).then_some(Serial {
            board: &mut self.board,
            clock: self.cpu.clock(),
        })
    }

    /// The machine's keyboard: the virtio keyboard if the machine was built
    /// with one, else the keyboard of the terminal on the UART.
    pub fn keyboard(&mut self) -> Keyboard<'_, S> {
        let target = if self.board.has_input(InputKind::Keyboard) {
            KeyboardTarget::Virtio
        } else {
            KeyboardTarget::Terminal
        };
        Keyboard {
            board: &mut self.board,
            terminal: &mut self.terminal,
            target,
            clock: self.cpu.clock(),
        }
    }

    /// The keyboard of the terminal on the UART, whatever else is plugged
    /// in: key events become the bytes an xterm sends for them.
    pub fn terminal_keyboard(&mut self) -> Keyboard<'_, S> {
        Keyboard {
            board: &mut self.board,
            terminal: &mut self.terminal,
            target: KeyboardTarget::Terminal,
            clock: self.cpu.clock(),
        }
    }

    /// The virtio tablet, if the machine was built with one.
    pub fn pointer(&mut self) -> Option<Pointer<'_, S>> {
        if self.board.has_input(InputKind::Tablet) {
            Some(Pointer {
                board: &mut self.board,
            })
        } else {
            None
        }
    }

    /// The virtio-gpu's display, if the machine was built with one.
    #[cfg(feature = "alloc")]
    pub fn display(&mut self) -> Option<Display<'_, S>> {
        if self.devices.display.is_some() {
            Some(Display {
                board: &mut self.board,
            })
        } else {
            None
        }
    }

    /// The power controls.
    pub fn power(&mut self) -> Power<'_, S, L, I> {
        Power { machine: self }
    }

    /// The observer watching the guest.
    pub fn instrumentation(&self) -> &I {
        &self.observer
    }

    pub fn instrumentation_mut(&mut self) -> &mut I {
        &mut self.observer
    }

    // ----- memory -----

    /// Read guest-physical RAM.
    ///
    /// # Errors
    ///
    /// [`MemoryError::NotRam`] when any byte is outside RAM; nothing is read.
    pub fn mem_read(&self, addr: u64, buf: &mut [u8]) -> Result<(), MemoryError> {
        let src = ram_range(self.board.storage.ram(), addr, buf.len())?;
        buf.copy_from_slice(src);
        Ok(())
    }

    /// Write guest-physical RAM.
    ///
    /// # Errors
    ///
    /// [`MemoryError::NotRam`] when any byte is outside RAM; nothing is
    /// written.
    pub fn mem_write(&mut self, addr: u64, data: &[u8]) -> Result<(), MemoryError> {
        let ram = self.board.storage.ram_mut();
        let off = ram_offset(ram.len(), addr, data.len())?;
        ram[off..off + data.len()].copy_from_slice(data);
        if let Some(span) = PhysSpan::new(PhysAddr::new(addr), data.len() as u64) {
            self.cpu.forget_code(span);
        }
        Ok(())
    }

    /// Where data address `va` translates to under the current tables: the
    /// walks of every stage that translates it (stage 2's as well under
    /// `HCR_EL2.VM` or `DC`), checking none of the access's permissions,
    /// reading descriptors from RAM only, and neither reading nor filling
    /// the TLB. A mapping the guest rewrote without a `TLBI` shows its new
    /// translation here while the guest's own accesses may still use the
    /// cached one.
    ///
    /// # Errors
    ///
    /// [`NoTranslation`] when it has no translation: the fault, and the
    /// stage it arose in.
    pub fn virt_to_phys(&self, va: u64) -> Result<u64, NoTranslation> {
        self.cpu
            .debug_translate(&mut RamView(self.board.storage.ram()), va)
            .map(PhysAddr::get)
    }

    /// Read memory through the guest's page tables, one page at a time.
    ///
    /// # Errors
    ///
    /// The first address that does not translate or is not RAM; `buf` may
    /// hold the pages before it.
    pub fn virt_read(&self, va: u64, buf: &mut [u8]) -> Result<(), MemoryError> {
        let mut done = 0;
        while done < buf.len() {
            let at = va.wrapping_add(done as u64);
            let chunk = page_chunk(at, buf.len() - done);
            let pa = self
                .virt_to_phys(at)
                .map_err(|fault| MemoryError::Translation { va: at, fault })?;
            self.mem_read(pa, &mut buf[done..done + chunk])?;
            done += chunk;
        }
        Ok(())
    }

    /// Write memory through the guest's page tables, one page at a time.
    /// Permissions are not checked: a host may write what the guest maps
    /// read-only.
    ///
    /// # Errors
    ///
    /// The first address that does not translate or is not RAM; the pages
    /// before it are written.
    pub fn virt_write(&mut self, va: u64, data: &[u8]) -> Result<(), MemoryError> {
        let mut done = 0;
        while done < data.len() {
            let at = va.wrapping_add(done as u64);
            let chunk = page_chunk(at, data.len() - done);
            let pa = self
                .virt_to_phys(at)
                .map_err(|fault| MemoryError::Translation { va: at, fault })?;
            self.mem_write(pa, &data[done..done + chunk])?;
            done += chunk;
        }
        Ok(())
    }

    // ----- registers -----

    pub fn reg_read(&self, reg: Reg) -> u64 {
        self.cpu.reg(reg)
    }

    /// Write a register. `Nzcv`, `Daif`, `Fpcr` and `Fpsr` keep only the
    /// bits an `MSR` would.
    pub fn reg_write(&mut self, reg: Reg, value: u64) {
        self.cpu.set_reg(reg, value);
    }

    pub fn vreg_read(&self, reg: VReg) -> u128 {
        self.cpu.v(reg)
    }

    pub fn vreg_write(&mut self, reg: VReg, value: u128) {
        self.cpu.set_v(reg, value);
    }

    pub fn pstate(&self) -> Pstate {
        self.cpu.pstate()
    }

    /// Replace `PSTATE` (the exception level, the stack pointer selection,
    /// the masks and the flags) with what of `pstate` this processor can
    /// hold: at EL0 `sp_sel` is cleared, since EL0 has only `SP_EL0`, and
    /// the field of a feature the processor lacks is clear. [`Self::pstate`]
    /// reads back what was held.
    ///
    /// # Errors
    ///
    /// [`PstateRefusal::AbsentLevel`] for EL2 on a machine built without it
    /// ([`MachineBuilder::with_el2`]); `PSTATE` is left as it was.
    pub fn set_pstate(&mut self, pstate: Pstate) -> Result<(), PstateRefusal> {
        self.cpu.set_pstate(pstate)
    }

    /// Read a system register with the privilege of the highest implemented
    /// level (EL2 with FEAT_EL2, EL1 without) and none of the controls that
    /// trap a guest. At EL2 an EL1 identification register reads the
    /// processor's own value (`MIDR_EL1`, `MPIDR_EL1`), not the one
    /// `VPIDR_EL2` or `VMPIDR_EL2` gives EL1.
    ///
    /// # Errors
    ///
    /// [`SysRegRefusal`] for a register that does not exist or cannot be
    /// read.
    pub fn sysreg_read(&self, reg: SysReg) -> Result<u64, SysRegRefusal> {
        self.cpu.sysreg(reg)
    }

    /// Write a system register as an `MSR` at the highest implemented level
    /// (EL2 with FEAT_EL2, EL1 without) would, with none of the controls
    /// that trap a guest and the effects included: a translation register
    /// empties the TLB, whatever the value written, so writing one makes a
    /// changed translation table seen; a timer register, one COMMIRQ
    /// depends on, or a PMU register re-evaluates the processor's outputs
    /// before the next instruction.
    ///
    /// # Errors
    ///
    /// [`SysRegRefusal`] for a register that does not exist or cannot be
    /// written; nothing changes.
    pub fn sysreg_write(&mut self, reg: SysReg, value: u64) -> Result<(), SysRegRefusal> {
        match self.cpu.host_sysreg_write(reg, value)? {
            // The processor applied each itself: the TLB's, the outputs'
            // re-evaluation before the next instruction, and the debug
            // controls'.
            WriteEffect::None
            | WriteEffect::FlushTlb
            | WriteEffect::El10Context
            | WriteEffect::Timer
            | WriteEffect::Dcc
            | WriteEffect::Debug
            | WriteEffect::Pmu => Ok(()),
        }
    }

    /// The architectural state now.
    pub fn cpu_snapshot(&self) -> CpuState {
        self.cpu.state()
    }

    /// Recently executed instruction addresses, oldest first: where the
    /// guest was before it stopped.
    pub fn recent_pcs(&self) -> crate::cpu::RecentPcs {
        self.cpu.recent_pcs()
    }

    // ----- storage -----

    /// The variable store's array, for a host that persists it.
    pub fn variable_store(&self) -> &[u8] {
        self.board.storage.vars()
    }

    /// Guest RAM, whole.
    pub fn ram(&self) -> &[u8] {
        self.board.storage.ram()
    }

    /// The device tree the machine placed in RAM at boot.
    pub fn device_tree(&self) -> &[u8] {
        self.device_tree.as_slice()
    }

    /// The disk behind the virtio-blk, if the machine was built with one
    /// ([`MachineBuilder::virtio_disk`]).
    pub fn disk(&self) -> Option<&Disk> {
        self.board.block().map(|block| block.disk())
    }

    /// The disk, for a host that flushes it or takes its I/O errors.
    pub fn disk_mut(&mut self) -> Option<&mut Disk> {
        self.board.block_mut().map(|block| block.disk_mut())
    }

    /// How many sectors the disk has, if there is one.
    fn disk_sectors(&self) -> Option<u64> {
        if let Some(disk) = self.disk() {
            return Some(disk.sectors());
        }
        None
    }

    // ----- snapshots -----

    /// What a snapshot must match to be restored here.
    fn shape(&self) -> Shape {
        let storage = &self.board.storage;
        let images = storage.boot_images();
        let (kernel_offset, initrd_offset) = match self.boot {
            BootRecord::Kernel { layout } => (
                layout.kernel_offset,
                layout.initrd_offset.unwrap_or(u64::MAX),
            ),
            BootRecord::Firmware | BootRecord::Bare => (0, 0),
        };
        Shape {
            ram_len: storage.ram().len() as u64,
            vars_len: storage.vars().len() as u64,
            code_hash: fnv1a(storage.code()),
            kernel_hash: fnv1a(images.kernel),
            initrd_hash: fnv1a(images.initrd),
            identity_hash: self.identity_hash,
            ips: self.config.ips.get(),
            cpu: self.config.cpu.tag(),
            counter_hz: self.config.counter.hz().get(),
            boot: self.boot.tag(),
            kernel_offset,
            initrd_offset,
            devices: self.devices.mask(),
            disk: self.disk_sectors(),
            virtualization: u8::from(L::EL2),
            spectre: self.config.spectre.tag(),
            transports: self.board.occupied_transports(),
            layout: self.config.layout.tag(),
            gic_spis: self.config.gic.spis.get(),
            gic_priority_bits: self.config.gic.priority_bits.count(),
            gic_version: self.config.gic_version.tag(),
            wiring: self.board.wiring,
        }
    }

    /// Save the whole machine — processor, devices, RAM and the variable
    /// store — to `w`.
    ///
    /// Host-side state is not part of it: serial input not yet taken, the
    /// terminal keyboard's held modifiers, exit addresses, the stop flag and
    /// the observer stay with the machine they belong to. Firmware and
    /// kernel images are recorded by hash, not copied: a machine restores
    /// only an image taken from one built the same way. A disk's contents
    /// are not part of it either, only its size: like a QEMU migration over
    /// shared storage, a snapshot restores onto the disk as it is.
    ///
    /// # Errors
    ///
    /// Whatever `w` reports.
    pub fn save_snapshot<W: SnapWrite>(&self, w: &mut W) -> SnapResult<(), W::Error> {
        self.check_snapshot_disk()?;
        w.write_bytes(&SNAPSHOT_MAGIC)?;
        w.write_u32(SNAPSHOT_VERSION)?;
        self.save_snapshot_payload(w)
    }

    /// Save a native checkpoint whose disk is attached at a verified
    /// generation. The storage backend supplies the binding before attachment.
    pub fn save_bound_snapshot<W: SnapWrite>(&self, w: &mut W) -> SnapResult<(), W::Error> {
        let disk = self.bound_snapshot_disk()?;
        self.write_bound_snapshot(w, disk)
    }

    fn write_bound_snapshot<W: SnapWrite>(
        &self,
        w: &mut W,
        disk: SnapshotDisk,
    ) -> SnapResult<(), W::Error> {
        w.write_bytes(&SNAPSHOT_MAGIC)?;
        w.write_u32(BOUND_SNAPSHOT_VERSION)?;
        w.write_bytes(&disk.binding.encode())?;
        w.write_bool(disk.access == Access::ReadWrite)?;
        self.save_snapshot_payload(w)
    }

    fn save_snapshot_payload<W: SnapWrite>(&self, w: &mut W) -> SnapResult<(), W::Error> {
        self.shape().save(w)?;
        w.write_u8(match self.power {
            PowerState::Running => 0,
            PowerState::PoweredOff => 1,
            PowerState::ProcessorOff => 2,
        })?;
        w.write_u64(self.device_tree.len as u64)?;
        w.write_bytes(self.device_tree.as_slice())?;
        self.cpu.save(w)?;
        match &self.board.gic_v3 {
            Some(gic) => gic.save(w)?,
            None => self.board.gic.save(w)?,
        }
        self.board.uart.save(w)?;
        self.board.rtc.save(w)?;
        self.board.gpio.save(w)?;
        self.board.flash0.save(w)?;
        self.board.flash1.save(w)?;
        for transport in self.board.virtio.iter().flatten() {
            transport.save(w)?;
        }
        match self.board.power_button_release {
            Some(at) => {
                w.write_bool(true)?;
                w.write_u64(at.ticks())?;
            }
            None => w.write_bool(false)?,
        }
        w.write_bytes(self.board.storage.ram())?;
        w.write_bytes(self.board.storage.vars())
            .map_err(rusty_box_core::snap::SnapError::from)
    }

    /// Replace the whole machine with one [`VirtMachine::save_snapshot`]
    /// wrote.
    ///
    /// An image from a machine built differently — other RAM, other images,
    /// another boot method or clock — is refused before anything changes.
    /// Serial input waiting to be taken is dropped and the terminal's
    /// modifiers released: type again after restoring.
    ///
    /// # Errors
    ///
    /// [`SnapError`] for an image that is not one, was written by another
    /// version, or describes a different machine (nothing changes); or for
    /// one that is truncated or corrupt past its header, which leaves the
    /// machine switched off ([`PowerState::PoweredOff`]) until
    /// [`Power::reset`] starts it again.
    pub fn restore_snapshot<R: SnapRead>(&mut self, r: &mut R) -> SnapResult<(), R::Error> {
        self.check_snapshot_disk()?;
        Self::read_snapshot_header(r, SNAPSHOT_VERSION)?;
        self.restore_snapshot_payload(r)
    }

    /// Restore a native checkpoint only after matching the leased disk's
    /// slot, medium and generation. A fresh copy of the disk may be writable.
    pub fn restore_bound_snapshot<R: SnapRead>(&mut self, r: &mut R) -> SnapResult<(), R::Error> {
        let actual = self.bound_snapshot_disk()?;
        Self::read_snapshot_header(r, BOUND_SNAPSHOT_VERSION)?;
        let mut bytes = [0; DiskBinding::ENCODED_BYTES];
        r.read_bytes(&mut bytes)?;
        DiskBinding::decode(bytes)
            .require_match(actual.binding)
            .map_err(|fault| {
                SnapError::Rejected(ArmSnapshotFault::Machine(
                    MachineSnapshotFault::DiskBinding(fault),
                ))
            })?;
        if r.read_bool()? != (actual.access == Access::ReadWrite) {
            return Err(SnapError::Rejected(ArmSnapshotFault::Machine(
                MachineSnapshotFault::DiskAccessMismatch,
            )));
        }
        self.restore_snapshot_payload(r)
    }

    fn read_snapshot_header<R: SnapRead>(
        r: &mut R,
        expected_version: u32,
    ) -> SnapResult<(), R::Error> {
        let mut magic = [0u8; 8];
        r.read_bytes(&mut magic)?;
        if magic != SNAPSHOT_MAGIC {
            return Err(SnapError::Rejected(ArmSnapshotFault::Machine(
                MachineSnapshotFault::BadMagic { found: magic },
            )));
        }
        let version = rusty_box_core::snap::EncodedSnapshotVersion::new(r.read_u32()?);
        if version.wire() != expected_version {
            return Err(SnapError::Rejected(ArmSnapshotFault::Machine(
                MachineSnapshotFault::UnsupportedVersion { found: version },
            )));
        }
        Ok(())
    }

    fn restore_snapshot_payload<R: SnapRead>(&mut self, r: &mut R) -> SnapResult<(), R::Error> {
        if Shape::restore(r)? != self.shape() {
            return Err(SnapError::Rejected(ArmSnapshotFault::Machine(
                MachineSnapshotFault::MachineBuiltDifferently,
            )));
        }
        match self.restore_body(r) {
            Ok(()) => Ok(()),
            Err(e) => {
                self.power = PowerState::PoweredOff;
                Err(e)
            }
        }
    }

    fn bound_snapshot_disk<E>(&self) -> SnapResult<SnapshotDisk, E> {
        let disk = self
            .disk()
            .ok_or(SnapError::Rejected(ArmSnapshotFault::Machine(
                MachineSnapshotFault::UnboundDisk,
            )))?;
        let binding =
            disk.checkpoint_binding()
                .ok_or(SnapError::Rejected(ArmSnapshotFault::Machine(
                    MachineSnapshotFault::UnboundDisk,
                )))?;
        if binding.slot() != DiskSlot::new(0) {
            return Err(SnapError::Rejected(ArmSnapshotFault::Machine(
                MachineSnapshotFault::DiskBinding(CheckpointFault::UnexpectedDisk {
                    slot: binding.slot(),
                }),
            )));
        }
        Ok(SnapshotDisk {
            binding,
            access: disk.access(),
        })
    }

    fn check_snapshot_disk<E>(&self) -> SnapResult<(), E> {
        if self.disk().is_some_and(Disk::uses_image_attachment) {
            return Err(SnapError::Rejected(ArmSnapshotFault::Machine(
                MachineSnapshotFault::UnboundDisk,
            )));
        }
        Ok(())
    }

    fn restore_body<R: SnapRead>(&mut self, r: &mut R) -> SnapResult<(), R::Error> {
        let power = match r.read_u8()? {
            0 => PowerState::Running,
            1 => PowerState::PoweredOff,
            2 => PowerState::ProcessorOff,
            found => {
                return Err(SnapError::Rejected(ArmSnapshotFault::Machine(
                    MachineSnapshotFault::UnknownPowerState {
                        found: crate::snapshot::EncodedPowerState::from_wire(found),
                    },
                )));
            }
        };
        let tree_len = r.read_len(rusty_box_core::snap::LengthLimit::new(DEVICE_TREE_CAPACITY))?;
        r.read_bytes(&mut self.device_tree.bytes[..tree_len])?;
        self.device_tree.len = tree_len;
        self.cpu.restore(r)?;
        match &mut self.board.gic_v3 {
            Some(gic) => gic.restore(r)?,
            None => self.board.gic.restore(r)?,
        }
        self.board.uart.restore(r)?;
        self.board.rtc.restore(r)?;
        self.board.gpio.restore(r)?;
        self.board.flash0.restore(r)?;
        self.board.flash1.restore(r)?;
        for transport in self.board.virtio.iter_mut().flatten() {
            transport.restore(r)?;
        }
        self.board.power_button_release = if r.read_bool()? {
            Some(VmInstant::from_ticks(r.read_u64()?))
        } else {
            None
        };
        let parts = self.board.storage.parts();
        r.read_bytes(parts.ram)?;
        r.read_bytes(parts.vars)?;
        self.board.serial_input.clear();
        self.terminal = TerminalKeyboard::new();
        self.power = power;
        self.board.sync_device_lines();
        self.sync_events();
        Ok(())
    }
}

#[cfg(feature = "std")]
impl<S: GuestStorage, L: Levels, I: Instrumentation> CaptureRuntimeCheckpoint
    for VirtMachine<S, L, I>
{
    type Error = SnapError<ArmSnapshotFault, std::io::Error>;

    fn capture_checkpoint(
        &mut self,
        stage: &mut RuntimeCheckpointStage<'_, '_>,
    ) -> Result<(), RuntimeCheckpointError<Self::Error>> {
        let unbound = || {
            RuntimeCheckpointError::Machine(SnapError::Rejected(ArmSnapshotFault::Machine(
                MachineSnapshotFault::UnboundDisk,
            )))
        };
        let disk = self.disk_mut().ok_or_else(unbound)?;
        let access = disk.access();
        let attachment = disk.image_attachment_mut().ok_or_else(unbound)?;
        let guest_access = match access {
            Access::ReadOnly => DiskAccess::ReadOnly,
            Access::ReadWrite => DiskAccess::ReadWrite,
        };
        let binding = stage.stage_disk(DiskSlot::new(0), attachment, guest_access)?;
        stage.write_state(|file| {
            self.write_bound_snapshot(
                &mut CheckpointFileWriter(file),
                SnapshotDisk { binding, access },
            )
        })
    }
}

#[cfg(feature = "std")]
struct CheckpointFileWriter<'a, W>(&'a mut W);

#[cfg(feature = "std")]
impl<W: std::io::Write> SnapWrite for CheckpointFileWriter<'_, W> {
    type Error = std::io::Error;

    fn write_bytes(&mut self, bytes: &[u8]) -> rusty_box_core::snap::StreamResult<Self::Error> {
        self.0
            .write_all(bytes)
            .map_err(|source| rusty_box_core::snap::StreamError::Write { at: None, source })
    }
}

/// The registers only a machine with EL2 has.
impl<S: GuestStorage, I: Instrumentation> VirtMachine<S, WithEl2, I> {
    /// `SP_EL2`, the stack pointer EL2 runs on with `PSTATE.SP` set.
    pub fn sp_el2(&self) -> u64 {
        self.cpu.sp_el2()
    }

    /// Write `SP_EL2`.
    pub fn set_sp_el2(&mut self, value: u64) {
        self.cpu.set_sp_el2(value);
    }
}

const SNAPSHOT_MAGIC: [u8; 8] = *b"RBA64SNP";
/// The image's version, which changes with its layout: an image of another
/// version is refused as one. What a machine was built with (its counter
/// rate, its GIC's shape, its interrupt map, its device layout, the
/// transports its devices sit behind, its firmware's speculation report)
/// the shape records, and a
/// machine built otherwise refuses the
/// image as one built differently. It holds the processor's level set (the
/// shape's `virtualization`, the EL2 registers, `CNTPOFF_EL2` among them), a
/// feature set of 128 bits, its counts of breakpoints, context-aware
/// breakpoints and watchpoints and the registers of six breakpoints and four
/// watchpoints (the most a model has, those beyond the processor's held
/// zero), the PMU's registers with FEAT_PMUv3 (six event counters and
/// their types, the most a model has, the counters as the instructions
/// retired leave them), the Cortex-A57's IMPLEMENTATION DEFINED registers
/// (`L2CTLR_EL1`, `L2ECTLR_EL1`, `L2ACTLR_EL1`, `CPUACTLR_EL1`,
/// `CPUECTLR_EL1` and the `RAMINDEX` data registers `IL1DATAn_EL1` and
/// `DL1DATAn_EL1`; its `CBAR_EL1` is the layout's), `RVBAR_ELx` and
/// `RMR_ELx` of the highest level,
/// what Software Step stepped, each TLB entry's stage 2 permissions and
/// level beside stage 1's and the memory each stage and both together map
/// it to, whether a walked entry's leaf is global (its `nG`, which TLB
/// maintenance by ASID reads), the TLB's kept stage 2 translations, its tables of EL1&0 and
/// stage 2 contexts, the shape's identity fingerprint, counter rate,
/// firmware speculation report, GIC version and shape, interrupt map with
/// the count of transports it wires, device layout and occupied transports,
/// and the board's devices: the GIC — a GICv2 with its Virtualization
/// Extensions where it has them, or a GICv3 with its Redistributor, its
/// LPIs (`GICR_CTLR.EnableLPIs`, `GICR_PROPBASER`, `GICR_PENDBASER`, the
/// LPI configuration the Redistributor caches and the pending LPIs), its
/// ITS's registers (`GITS_CTLR.Enabled`, `GITS_CBASER`, `GITS_CWRITER`,
/// `GITS_CREADR` with `Stalled`, `GITS_BASER0` and `GITS_BASER1`; its
/// tables are guest memory) and its CPU
/// interface, and where the processor has EL2 the CPU interface's
/// virtualization support (`ICH_HCR_EL2`, `ICH_VMCR_EL2`, the active
/// priority registers, the List registers of the processor's virtual
/// interface and `ICC_SRE_EL2`) — the PL011 (its modem status inputs those its `UARTCR` drives),
/// the PL031 (its alarm armed while its raw status is clear), the PL061,
/// both flash banks and every
/// virtio-mmio transport, each queue's state checked against the size its
/// device gives it (`QueueNumMax`). An image also holds what the guest was
/// told of the board, which the version keeps apart: the GPIO line the
/// power button drives on each layout
/// ([`DeviceLayout::power_button_line`]), the virtio transports each layout
/// has, the size of every virtio queue, the flash's CFI query table, the
/// processor's `SMIDR_EL1` and `ID_AA64DFR0_EL1`, the walk a `TxSZ`
/// out of its range takes (the limit, `regime::txsz_taken`), which the
/// TLB's entries were made under, the PL011's revision and the depth of
/// its FIFOs, which its image holds, the GIC's PPIs, the PMU the
/// processor's `ID_AA64DFR0_EL1` and device tree name, the Cortex-A57's
/// IMPLEMENTATION DEFINED registers, each walked TLB entry's nG, and with
/// EL2 the FEAT_VHE registers (`TTBR1_EL2`, `CNTHV_CTL_EL2`,
/// `CNTHV_CVAL_EL2`) and the EL2&0 regime's TLB entries, the fine-grained
/// trap registers (FEAT_FGT), `HCRX_EL2` (FEAT_HCX), and the TLB's stage 1
/// memory told apart by shareability and stage 2 memory by `HCR_EL2.FWB`'s
/// rule (FEAT_S2FWB), whose stage 2 contexts hold `FWB`, and `VNCR_EL2`
/// (FEAT_NV2) with the EL1&0 contexts' `HCR_EL2.NV` and `NV1` (FEAT_NV),
/// and on a GICv3 board with EL2 the CPU interface's virtualization
/// support and `HFGRTR_EL2` and `HFGWTR_EL2` with `ICC_IGRPENn_EL1`, and
/// on a GICv3 board its LPIs and its ITS, with the fourteen INTID bits of
/// its `GICD_TYPER` and no GICv2m frame.
const SNAPSHOT_VERSION: u32 = 42;
const BOUND_SNAPSHOT_VERSION: u32 = 43;

struct SnapshotDisk {
    binding: DiskBinding,
    access: Access,
}

/// Everything about how a machine was built that a snapshot depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shape {
    ram_len: u64,
    vars_len: u64,
    code_hash: u64,
    kernel_hash: u64,
    initrd_hash: u64,
    /// What the guest is told the machine is ([`identity_hash`]).
    identity_hash: u64,
    ips: u64,
    /// The processor model ([`CpuModel::tag`]).
    cpu: u8,
    /// The system counter's frequency in Hz ([`VirtConfig::counter`]).
    counter_hz: u64,
    boot: u8,
    kernel_offset: u64,
    initrd_offset: u64,
    /// Which display and input devices are plugged in
    /// ([`VirtioDevices::mask`]).
    devices: u8,
    /// The disk's size in sectors, if there is a disk.
    disk: Option<u64>,
    /// Whether the processor has EL2 ([`Levels::EL2`]): 1 with, 0 without.
    virtualization: u8,
    /// What the firmware tells the guest of the speculative-execution
    /// workarounds ([`SpectreReport::tag`]), which the guest may have read
    /// and acted on.
    spectre: u8,
    /// The transports a device sits behind ([`VirtBoard::occupied_transports`]),
    /// whose state the image holds by transport and which the guest found
    /// the devices at; the transport order a machine without devices was
    /// built with changes nothing and is not recorded.
    transports: u32,
    /// Where the devices sit ([`DeviceLayout::tag`]), which the guest's
    /// drivers were told.
    layout: u8,
    /// The GIC's SPIs ([`SpiCount::get`]) and priority bits
    /// ([`PriorityBits::count`]), the GIC's section of the image having the
    /// banks of the most a GIC has.
    gic_spis: u32,
    gic_priority_bits: u8,
    /// Which GIC the board has ([`GicVersion::tag`]), whose section of the
    /// image is that GIC's.
    gic_version: u8,
    /// The SPIs the devices drive and the GICv2m frame's, which the guest's
    /// drivers were told.
    wiring: Wiring,
}

impl Shape {
    fn save<W: SnapWrite>(&self, w: &mut W) -> SnapResult<(), W::Error> {
        for v in [
            self.ram_len,
            self.vars_len,
            self.code_hash,
            self.kernel_hash,
            self.initrd_hash,
            self.identity_hash,
            self.ips,
            self.counter_hz,
            self.kernel_offset,
            self.initrd_offset,
        ] {
            w.write_u64(v)?;
        }
        w.write_u8(self.cpu)?;
        w.write_u8(self.boot)?;
        w.write_u8(self.devices)?;
        w.write_bool(self.disk.is_some())?;
        w.write_u64(self.disk.unwrap_or(0))?;
        w.write_u8(self.virtualization)?;
        w.write_u8(self.spectre)?;
        w.write_u32(self.transports)?;
        w.write_u8(self.layout)?;
        w.write_u32(self.gic_spis)?;
        w.write_u8(self.gic_priority_bits)?;
        w.write_u8(self.gic_version)?;
        self.wiring.save(w)
    }

    fn restore<R: SnapRead>(r: &mut R) -> SnapResult<Self, R::Error> {
        let mut v = [0u64; 10];
        for value in v.iter_mut() {
            *value = r.read_u64()?;
        }
        let [
            ram_len,
            vars_len,
            code_hash,
            kernel_hash,
            initrd_hash,
            identity_hash,
            ips,
            counter_hz,
            kernel_offset,
            initrd_offset,
        ] = v;
        Ok(Self {
            ram_len,
            vars_len,
            code_hash,
            kernel_hash,
            initrd_hash,
            identity_hash,
            ips,
            counter_hz,
            cpu: r.read_u8()?,
            boot: r.read_u8()?,
            kernel_offset,
            initrd_offset,
            devices: r.read_u8()?,
            disk: {
                let present = r.read_bool()?;
                let sectors = r.read_u64()?;
                present.then_some(sectors)
            },
            virtualization: r.read_u8()?,
            spectre: r.read_u8()?,
            transports: r.read_u32()?,
            layout: r.read_u8()?,
            gic_spis: r.read_u32()?,
            gic_priority_bits: r.read_u8()?,
            gic_version: r.read_u8()?,
            wiring: Wiring::restore(r)?,
        })
    }
}

/// FNV-1a's offset basis, 64-bit.
const FNV_OFFSET_BASIS: u64 = 0xCBF2_9CE4_8422_2325;

/// FNV-1a, 64-bit: a fingerprint of an image a snapshot names but does not
/// carry.
fn fnv1a(bytes: &[u8]) -> u64 {
    fnv1a_from(FNV_OFFSET_BASIS, bytes)
}

/// FNV-1a, 64-bit, of `bytes` following what made `hash`.
fn fnv1a_from(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

/// FNV-1a over every name and number of `identity`
/// ([`BoardIdentity::each_part`]).
fn identity_hash(identity: &BoardIdentity) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    identity.each_part(|bytes| hash = fnv1a_from(hash, bytes));
    hash
}

/// The length of the next piece of a virtual access: to the end of the page
/// `va` is in, or `left`, whichever is less.
fn page_chunk(va: u64, left: usize) -> usize {
    let to_page_end = (0x1000 - (va & 0xFFF)) as usize;
    to_page_end.min(left)
}

fn ram_offset(ram_len: usize, addr: u64, len: usize) -> Result<usize, MemoryError> {
    let not_ram = MemoryError::NotRam { addr };
    let off = usize::try_from(addr.checked_sub(RAM_BASE).ok_or(not_ram)?).map_err(|_| not_ram)?;
    if off.checked_add(len).is_none_or(|end| end > ram_len) {
        return Err(not_ram);
    }
    Ok(off)
}

fn ram_range(ram: &[u8], addr: u64, len: usize) -> Result<&[u8], MemoryError> {
    let off = ram_offset(ram.len(), addr, len)?;
    Ok(&ram[off..off + len])
}

// ---------------------------------------------------------------------------
// Host handles
// ---------------------------------------------------------------------------

/// The machine's UART, as a host driving it sees it.
pub struct Serial<'m, S> {
    board: &'m mut VirtBoard<S>,
    /// The machine's clock, at which sent bytes reach the UART.
    clock: VmClock,
}

impl<S: GuestStorage> Serial<'_, S> {
    /// The bytes the guest has transmitted, oldest first. Draining is
    /// destructive, and the buffer is bounded: a host that never drains
    /// loses the oldest bytes rather than stalling the guest.
    pub fn take_output(&mut self) -> rusty_box_core::ring_buffer::Drain<'_, u8, TX_CAPACITY> {
        self.board.uart.drain_tx()
    }

    /// Send bytes for the guest to receive, returning how many the machine
    /// took. They wait where a QEMU character backend's input would and
    /// reach the UART's receive FIFO as it has room while the guest has the
    /// receiver enabled (`UARTCR.UARTEN` and `RXE`), so a whole command line
    /// goes in at once and the guest reads it at its own pace. A short count
    /// means the guest has stopped reading; send the rest later.
    #[must_use = "a short count means the rest never reached the guest"]
    pub fn send(&mut self, bytes: &[u8]) -> usize {
        self.board.send_serial(bytes, self.clock)
    }

    /// How many more bytes [`Serial::send`] would take now.
    pub fn input_room(&self) -> usize {
        self.board.serial_input_room()
    }
}

/// Where a [`Keyboard`]'s keys go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyboardTarget {
    /// The virtio keyboard, as Linux input events.
    Virtio,
    /// The terminal on the UART, as the bytes its keys send.
    Terminal,
}

/// A keyboard of the machine: the same key vocabulary and the same verbs as
/// an x86 machine's PS/2 keyboard ([`KeyboardInput`]).
///
/// The virtio keyboard ([`MachineBuilder::virtio_keyboard`],
/// [`VirtMachine::keyboard`]) sends keys as Linux input events, once its
/// driver is ready. The terminal's ([`VirtMachine::terminal_keyboard`], and
/// `keyboard` on a machine without a virtio keyboard, where `virt` has no
/// keyboard device) sends what a person types as the bytes their terminal
/// emulator sends, which is what QEMU's `-nographic` console carries,
/// rendered as xterm renders keys. Either way the key verbs are whole or
/// nothing: a key, a tap or a typed character that does not all fit is
/// refused, never cut. Raw [`Keyboard::bytes`] goes to the serial console
/// whatever the keyboard; it is a paste, and takes as much as fits.
pub struct Keyboard<'m, S> {
    board: &'m mut VirtBoard<S>,
    terminal: &'m mut TerminalKeyboard,
    target: KeyboardTarget,
    /// The machine's clock, at which typed bytes reach the UART.
    clock: VmClock,
}

impl<S: GuestStorage> Keyboard<'_, S> {
    /// Send raw bytes, as a terminal's paste would, returning how many were
    /// taken. `bytes[taken..]` is what still has to be sent; the split can
    /// fall inside a multi-byte UTF-8 character, so resume by byte count,
    /// not by characters.
    #[must_use = "a short count means the rest never reached the guest"]
    pub fn bytes(&mut self, bytes: &[u8]) -> usize {
        self.board.send_serial(bytes, self.clock)
    }

    /// Send `events` to the virtio keyboard, or apply them to the terminal
    /// and send what they produce, if all of it fits; otherwise change
    /// nothing.
    fn send_events<E: Iterator<Item = (Key, KeyAction)>>(&mut self, events: E) -> bool {
        match self.target {
            KeyboardTarget::Virtio => self.send_to_virtio(events),
            KeyboardTarget::Terminal => self.send_to_terminal(events),
        }
    }

    fn send_to_virtio<E: Iterator<Item = (Key, KeyAction)>>(&mut self, events: E) -> bool {
        // A stroke is at most Shift around a key: four events.
        let mut batch = [(Key::CtrlL, KeyAction::Press); 4];
        let mut count = 0;
        for event in events {
            let Some(slot) = batch.get_mut(count) else {
                return false;
            };
            *slot = event;
            count += 1;
        }
        self.board.input_event(InputKind::Keyboard, |input, vdev| {
            input.keys(vdev, &batch[..count])
        })
    }

    fn send_to_terminal<E: Iterator<Item = (Key, KeyAction)>>(&mut self, events: E) -> bool {
        let mut terminal = *self.terminal;
        let mut out = [0u8; 32];
        let mut len = 0;
        for (key, action) in events {
            let produced = terminal.apply(key, action);
            let bytes = produced.as_slice();
            match out.get_mut(len..len + bytes.len()) {
                Some(dst) => dst.copy_from_slice(bytes),
                None => return false,
            }
            len += bytes.len();
        }
        if len > self.board.serial_input_room() {
            return false;
        }
        *self.terminal = terminal;
        let sent = self.board.send_serial(&out[..len], self.clock);
        sent == len
    }
}

impl<S: GuestStorage> KeyboardInput for Keyboard<'_, S> {
    fn key(&mut self, key: Key, action: KeyAction) -> bool {
        self.send_events(core::iter::once((key, action)))
    }

    fn tap(&mut self, key: Key) -> bool {
        self.send_events([(key, KeyAction::Press), (key, KeyAction::Release)].into_iter())
    }

    fn type_text(&mut self, text: &str) -> Typed {
        let mut delivered = 0;
        for ch in text.chars() {
            let Some(stroke) = KeyStroke::for_char(ch) else {
                return Typed::Unmappable { delivered, ch };
            };
            if !self.send_events(stroke.events()) {
                return Typed::Refused { delivered };
            }
            delivered += 1;
        }
        Typed::All { delivered }
    }
}

/// The virtio tablet ([`MachineBuilder::virtio_tablet`]): an absolute
/// pointer, the same verbs every rusty_box machine's pointer has
/// ([`PointerInput`]). An event reaches the guest once the tablet's driver
/// is ready; before that, every one is refused.
pub struct Pointer<'m, S> {
    board: &'m mut VirtBoard<S>,
}

impl<S: GuestStorage> PointerInput for Pointer<'_, S> {
    fn move_to(&mut self, pos: PointerPos) -> bool {
        self.board
            .input_event(InputKind::Tablet, |input, vdev| input.move_to(vdev, pos))
    }

    fn button(&mut self, button: PointerButton, action: KeyAction) -> bool {
        self.board.input_event(InputKind::Tablet, |input, vdev| {
            input.button(vdev, button, action)
        })
    }

    fn wheel(&mut self, steps: WheelSteps) -> bool {
        self.board
            .input_event(InputKind::Tablet, |input, vdev| input.wheel(vdev, steps))
    }
}

/// The virtio-gpu's display ([`MachineBuilder::virtio_display`]), as the
/// host sees it.
#[cfg(feature = "alloc")]
pub struct Display<'m, S> {
    board: &'m mut VirtBoard<S>,
}

#[cfg(feature = "alloc")]
impl<S: GuestStorage> Display<'_, S> {
    /// The size of the picture the guest shows, or `None` while it shows
    /// none (before its driver sets a scanout).
    pub fn resolution(&mut self) -> Option<Resolution> {
        self.board.gpu().and_then(|gpu| gpu.resolution())
    }

    /// The size the display asks the guest for.
    pub fn preferred_resolution(&mut self) -> Option<Resolution> {
        self.board.gpu().map(|gpu| gpu.preferred())
    }

    /// Ask the guest to show `size` pixels instead, as a host window being
    /// resized does on QEMU; a size of no pixels says the display is off,
    /// as a closed window does. A guest whose driver follows display events
    /// (Linux's `virtio_gpu`) changes mode; the picture changes size when
    /// it does.
    pub fn request_resolution(&mut self, size: Resolution) {
        self.board.request_display_size(size);
    }

    /// Push what changed since the last refresh into `sink`: a new size
    /// first, then the changed rectangle, with the guest's cursor drawn
    /// over it.
    pub fn refresh<D: DisplaySink>(&mut self, sink: &mut D) -> Refreshed {
        match self.board.gpu() {
            Some(gpu) => gpu.refresh(sink),
            None => Refreshed::Unchanged,
        }
    }
}

// ---------------------------------------------------------------------------
// The verbs every rusty_box machine shares
// ---------------------------------------------------------------------------

impl RunOutcome for BatchOutcome {
    fn progress(&self) -> Progress {
        self.progress
    }

    fn is_terminal(&self) -> bool {
        BatchOutcome::is_terminal(self)
    }
}

impl<S: GuestStorage> SerialPort for Serial<'_, S> {
    type Output<'a>
        = rusty_box_core::ring_buffer::Drain<'a, u8, TX_CAPACITY>
    where
        Self: 'a;

    fn take_output(&mut self) -> Self::Output<'_> {
        Serial::take_output(self)
    }

    fn send(&mut self, bytes: &[u8]) -> usize {
        Serial::send(self, bytes)
    }
}

/// A run of this machine always ends with an outcome, so its error is
/// [`Infallible`](core::convert::Infallible).
impl<S: GuestStorage, L: Levels, I: Instrumentation> Machine for VirtMachine<S, L, I> {
    type Error = core::convert::Infallible;
    type Keyboard<'a>
        = Keyboard<'a, S>
    where
        Self: 'a;
    type Outcome = BatchOutcome;
    type Serial<'a>
        = Serial<'a, S>
    where
        Self: 'a;

    fn step(&mut self, budget: RunBudget) -> Result<BatchOutcome, core::convert::Infallible> {
        Ok(VirtMachine::step(self, budget))
    }

    fn ticks(&self) -> u64 {
        VirtMachine::ticks(self)
    }

    fn serial(&mut self, port: usize) -> Option<Serial<'_, S>> {
        VirtMachine::serial(self, port)
    }

    fn keyboard(&mut self) -> Keyboard<'_, S> {
        VirtMachine::keyboard(self)
    }
}

/// The machine's power and reset controls.
pub struct Power<'m, S, L: Levels, I> {
    machine: &'m mut VirtMachine<S, L, I>,
}

impl<S: GuestStorage, L: Levels, I: Instrumentation> Power<'_, S, L, I> {
    pub fn state(&self) -> PowerState {
        self.machine.power
    }

    /// Reset the machine, as QEMU's system reset does: the processor and the
    /// devices to their reset state, and the boot started again — firmware
    /// from its reset vector, a directly booted kernel loaded afresh with
    /// its initrd and device tree. RAM a boot does not load keeps its
    /// contents; guest time carries on. A machine that was switched off is
    /// on again.
    pub fn reset(&mut self) {
        self.machine.start();
    }

    /// Press the power button (a `gpio-key` on the GPIO line the layout
    /// gives it, [`DeviceLayout::power_button_line`]), for 100 ms of guest
    /// time. This is a request to the guest, not an order: a guest
    /// that handles `KEY_POWER` shuts itself down, at which point a run
    /// reports [`StopReason::PoweredOff`]; one that does not keeps running,
    /// as it would on the real board.
    pub fn press_power_button(&mut self) {
        let clock = self.machine.cpu.clock();
        self.machine.board.press_power_button(clock);
        // The release is a deadline the run loop has not seen.
        self.machine.sync_events();
    }
}

#[cfg(test)]
#[path = "../tests/unit/machine.rs"]
mod tests;
