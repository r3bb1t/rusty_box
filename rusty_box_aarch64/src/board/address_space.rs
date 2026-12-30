//! Checked, static physical mappings for small AArch64 boards.
//!
//! A [`MappedDevice`] serves guest loads and stores in one [`AddressRange`].
//! Use [`MappedDevice::from_block`] for a shared [`RegisterBlock`] or
//! [`MappedDevice::registers`] to attach existing read, write and reset methods.
//! For interrupts or deadlines, implement [`IrqMmioModel`] and [`ClockedDevice`]
//! and use [`MappedDevice::new`]. The map checks alignment and access width
//! before calling the model. Use [`MappedDevice::with_events`] to deliver
//! write notifications to a [`crate::events::App`] finalized with state.

use core::convert::Infallible;
use core::fmt;
use core::marker::PhantomData;

use rusty_box_core::{VmClock, VmInstant};
pub use rusty_box_devices::api::WindowOffset;
use rusty_box_devices::composition::{
    Emit, ExecutionRequest, Subscriptions, publish_events, register_bytes,
};
pub use rusty_box_devices::composition::{
    InterruptOutput, IrqMmioModel, MmioWrite, RegisterBlock, RegisterWidth,
};

use crate::bus::{
    AccessWidth, BusFault, CodeEpoch, FetchSource, PhysAddr, PhysBus, load_le, store_le,
};
use crate::machine::custom::{BoardInputs, MachineBoard, ProcessorOutputs};

/// A nonempty physical interval with a representable exclusive end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddressRange {
    base: PhysAddr,
    end: u64,
}

impl AddressRange {
    pub fn new(base: PhysAddr, len: u64) -> Result<Self, MapError> {
        let end = base
            .get()
            .checked_add(len)
            .filter(|&end| end > base.get())
            .ok_or(MapError::InvalidRange)?;
        Ok(Self { base, end })
    }

    #[inline]
    fn len(self) -> u64 {
        self.end - self.base.get()
    }

    #[inline]
    fn overlaps(self, other: Self) -> bool {
        self.base.get() < other.end && other.base.get() < self.end
    }

    #[inline]
    fn offset(self, address: PhysAddr) -> Option<u64> {
        address
            .offset_in(self.base.get(), self.len())
            .map(|offset| offset.get())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapError {
    /// A range is empty, unrepresentable, or cannot hold its access width.
    InvalidRange,
    Overlap,
}

impl fmt::Display for MapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidRange => "invalid physical range",
            Self::Overlap => "physical mappings overlap",
        })
    }
}

impl core::error::Error for MapError {}

/// Validation refused a mapping before taking any resources from the caller.
pub struct MappingRefused<R> {
    pub reason: MapError,
    pub resources: R,
}

impl<R> fmt::Debug for MappingRefused<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.reason.fmt(f)
    }
}

impl<R> fmt::Display for MappingRefused<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.reason.fmt(f)
    }
}

impl<R> core::error::Error for MappingRefused<R> {}

/// The inputs to a device mount. Recover these to retry with a new range.
pub struct MountParts<D> {
    pub range: AddressRange,
    pub width: AccessWidth,
    pub device: D,
}

/// Borrowed RAM or ROM, with its length checked against the physical map.
pub struct MemoryRegion<B> {
    range: AddressRange,
    bytes: B,
}

pub type Ram<'a> = MemoryRegion<&'a mut [u8]>;
pub type Rom<'a> = MemoryRegion<&'a [u8]>;

impl<B: AsRef<[u8]>> MemoryRegion<B> {
    pub fn new(base: PhysAddr, bytes: B) -> Result<Self, MapError> {
        let range = AddressRange::new(base, bytes.as_ref().len() as u64)?;
        Ok(Self { range, bytes })
    }

    #[inline]
    fn read(&self, address: PhysAddr, width: AccessWidth) -> Option<u64> {
        load_le(
            self.bytes.as_ref(),
            self.range.offset(address)? as usize,
            width,
        )
    }
}

/// A scalar interrupt-capable model with clock and reset behavior. It has no
/// DMA or machine access. A timed model consumes due work in `advance` and
/// reports its next strictly future deadline.
///
/// ```compile_fail,E0599
/// use rusty_box_devices::composition::InterruptOutput;
/// fn attempt_dma<I: InterruptOutput>(irq: &mut I) {
///     irq.write(0x1000, &[42]);
/// }
/// ```
pub trait ClockedDevice: IrqMmioModel {
    fn advance<I: InterruptOutput>(&mut self, _clock: VmClock, _irq: &mut I) -> Option<VmInstant> {
        None
    }

    fn reset(&mut self, _clock: VmClock) {
        self.reset_registers();
    }
}

type Event<D> = <<D as IrqMmioModel>::Events as IntoIterator>::Item;

#[derive(Default)]
struct Line(bool);

impl InterruptOutput for Line {
    fn set_level(&mut self, asserted: bool) {
        self.0 = asserted;
    }
}

/// Physical processor input driven by a device. Each input ORs its own
/// sources. A board requiring interrupt IDs or priorities needs a controller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InterruptRoute {
    #[default]
    Irq,
    Fiq,
}

/// A model and one naturally aligned scalar access width in a physical range.
pub struct MappedDevice<D: ClockedDevice, S = Subscriptions<Event<D>>> {
    range: AddressRange,
    width: AccessWidth,
    device: D,
    irq: Line,
    route: InterruptRoute,
    sink: S,
    stop: ExecutionRequest,
}

impl<D: ClockedDevice> MappedDevice<D> {
    pub fn new(
        range: AddressRange,
        width: AccessWidth,
        device: D,
    ) -> Result<Self, MappingRefused<MountParts<D>>> {
        if !range.base.get().is_multiple_of(width.bytes())
            || !range.len().is_multiple_of(width.bytes())
        {
            return Err(MappingRefused {
                reason: MapError::InvalidRange,
                resources: MountParts {
                    range,
                    width,
                    device,
                },
            });
        }
        Ok(Self {
            range,
            width,
            device,
            irq: Line::default(),
            route: InterruptRoute::Irq,
            sink: Subscriptions::new(),
            stop: ExecutionRequest::None,
        })
    }
}

/// A portable block on the Arm bus. Only the register methods see accesses.
pub struct Passive<D>(pub D);

impl<D: RegisterBlock> IrqMmioModel for Passive<D> {
    type Events = D::Events;

    fn read(&mut self, offset: WindowOffset, _: usize) -> u64 {
        self.0.read(offset)
    }

    fn write(&mut self, access: MmioWrite, _: &mut impl InterruptOutput) -> Self::Events {
        self.0.write(access)
    }

    fn reset_registers(&mut self) {
        self.0.reset();
    }
}

impl<D: RegisterBlock> ClockedDevice for Passive<D> {}

impl<D: RegisterBlock> MappedDevice<Passive<D>> {
    /// Mount the exact register extent at a board-selected physical address.
    /// On overflow or misalignment the caller recovers the original block.
    pub fn from_block(base: PhysAddr, block: D) -> Result<Self, MappingRefused<D>> {
        let width = match D::WIDTH {
            RegisterWidth::U8 => AccessWidth::Byte,
            RegisterWidth::U16 => AccessWidth::Half,
            RegisterWidth::U32 => AccessWidth::Word,
            RegisterWidth::U64 => AccessWidth::Dword,
        };
        let range = match AddressRange::new(base, register_bytes::<D>()) {
            Ok(range) => range,
            Err(reason) => {
                return Err(MappingRefused {
                    reason,
                    resources: block,
                });
            }
        };
        Self::new(range, width, Passive(block)).map_err(|error| MappingRefused {
            reason: error.reason,
            resources: error.resources.device.0,
        })
    }
}

/// A passive peripheral attached with [`MappedDevice::registers`].
/// Its callbacks receive only the model and the register access.
pub struct RegisterDevice<D, R, W, F> {
    model: D,
    read: R,
    write: W,
    reset: F,
}

impl<D, R, W, F> RegisterDevice<D, R, W, F> {
    pub fn model(&self) -> &D {
        &self.model
    }

    pub fn model_mut(&mut self) -> &mut D {
        &mut self.model
    }

    /// Recover the model after a refused mapping, dropping the callbacks.
    pub fn into_model(self) -> D {
        self.model
    }
}

impl<D, R, W, F, E> IrqMmioModel for RegisterDevice<D, R, W, F>
where
    R: FnMut(&mut D, WindowOffset, usize) -> u64,
    W: FnMut(&mut D, MmioWrite) -> E,
    E: IntoIterator,
{
    type Events = E;

    fn read(&mut self, offset: WindowOffset, len: usize) -> u64 {
        (self.read)(&mut self.model, offset, len)
    }

    fn write(&mut self, access: MmioWrite, _: &mut impl InterruptOutput) -> E {
        (self.write)(&mut self.model, access)
    }
}

impl<D, R, W, F> ClockedDevice for RegisterDevice<D, R, W, F>
where
    Self: IrqMmioModel,
    F: FnMut(&mut D),
{
    fn reset(&mut self, _: VmClock) {
        (self.reset)(&mut self.model);
    }
}

impl<D, R, W, F, E> MappedDevice<RegisterDevice<D, R, W, F>>
where
    R: FnMut(&mut D, WindowOffset, usize) -> u64,
    W: FnMut(&mut D, MmioWrite) -> E,
    F: FnMut(&mut D),
    E: IntoIterator,
{
    /// Mount ordinary register methods without granting an interrupt or DMA.
    ///
    /// The board checks width and alignment before calling the same read and
    /// write methods accepted by the PC's `MmioWindow::registers`. A write
    /// returns notifications such as `Option<Event>`. The board calls `reset`
    /// on machine reset, leaving the attached event sink intact.
    ///
    /// A model may borrow storage for the lifetime of the mapping. The host
    /// can edit it through [`RegisterDevice::model_mut`] between runs.
    ///
    /// ```compile_fail,E0506
    /// use rusty_box_aarch64::board::address_space::{AddressRange, MappedDevice};
    /// use rusty_box_aarch64::{AccessWidth, PhysAddr};
    ///
    /// let mut byte = 0u8;
    /// let range = AddressRange::new(PhysAddr::new(0x1000), 1).unwrap();
    /// let mounted = MappedDevice::registers(
    ///     range,
    ///     AccessWidth::Byte,
    ///     &mut byte,
    ///     |value, _, _| u64::from(**value),
    ///     |value, write| {
    ///         **value = write.value as u8;
    ///         Some(**value)
    ///     },
    ///     |value| **value = 0,
    /// )
    /// .unwrap();
    /// byte = 1; // The mounted model holds the exclusive loan.
    /// assert_eq!(**mounted.device().model(), 0);
    /// ```
    pub fn registers(
        range: AddressRange,
        width: AccessWidth,
        model: D,
        read: R,
        write: W,
        reset: F,
    ) -> Result<Self, MappingRefused<MountParts<RegisterDevice<D, R, W, F>>>> {
        Self::new(
            range,
            width,
            RegisterDevice {
                model,
                read,
                write,
                reset,
            },
        )
    }
}

impl<D: ClockedDevice, S> MappedDevice<D, S> {
    /// Select the physical input before mounting. Defaults to IRQ.
    #[must_use]
    pub fn with_interrupt(mut self, route: InterruptRoute) -> Self {
        self.route = route;
        self
    }

    /// Replace the sink before constructing the board. Delivery lends only
    /// the event and can request a stop after the register write.
    pub fn with_events<T>(self, sink: T) -> MappedDevice<D, T>
    where
        T: Emit<Event<D>, Error = Infallible>,
    {
        MappedDevice {
            range: self.range,
            width: self.width,
            device: self.device,
            irq: self.irq,
            route: self.route,
            sink,
            stop: self.stop,
        }
    }

    pub fn device(&self) -> &D {
        &self.device
    }

    /// Exclusive access to this particular mounted model.
    pub fn device_mut(&mut self) -> &mut D {
        &mut self.device
    }

    #[inline]
    fn offset(
        &self,
        address: PhysAddr,
        width: AccessWidth,
    ) -> Option<Result<WindowOffset, BusFault>> {
        let offset = self.range.offset(address)?;
        Some(
            if self.width == width && offset.is_multiple_of(width.bytes()) {
                Ok(WindowOffset(offset))
            } else {
                Err(BusFault::Unmapped)
            },
        )
    }
}

/// The statically typed pair of two nonoverlapping device subtrees.
pub struct DevicePair<A, B> {
    first: A,
    second: B,
}

pub struct DevicePairParts<A, B> {
    pub first: A,
    pub second: B,
}

impl<A: DeviceMap, B: DeviceMap> DevicePair<A, B> {
    pub fn new(first: A, second: B) -> Result<Self, MappingRefused<DevicePairParts<A, B>>> {
        let mut overlaps = false;
        first.ranges(&mut |range| {
            overlaps |= second.overlaps(range);
        });
        if overlaps {
            return Err(MappingRefused {
                reason: MapError::Overlap,
                resources: DevicePairParts { first, second },
            });
        }
        Ok(Self { first, second })
    }

    pub fn first(&self) -> &A {
        &self.first
    }

    pub fn second(&self) -> &B {
        &self.second
    }
}

/// A short host loan of the devices on one board. Only model state is
/// mutable through it. The checked intervals cannot be replaced.
///
/// ```compile_fail
/// use rusty_box_aarch64::{Aarch64Machine, NoEl2};
/// use rusty_box_aarch64::board::address_space::{AddressSpace, ClockedDevice, MappedDevice, Mounted};
/// fn retain<'a, 'mem, D: ClockedDevice>(
///     machine: &'a mut Aarch64Machine<AddressSpace<'mem, MappedDevice<D>>, NoEl2>,
/// ) -> &'a mut D {
///     machine.with_devices_mut(|devices| devices.select::<Mounted>())
/// }
/// ```
pub struct DevicesMut<'a, D>(&'a mut D);

impl<'a, D> DevicesMut<'a, D> {
    /// Borrow the concrete model at a named slot in this tree.
    pub fn get<K: DeviceSlot<D>>(&mut self) -> &mut K::Model {
        K::project(DevicesMut(self.0))
    }

    /// Consume the view and retain its lifetime while selecting a model.
    pub fn select<K: DeviceSlot<D>>(self) -> &'a mut K::Model {
        K::project(self)
    }
}

/// A typed position in a static device tree. Name a path with a type alias
/// such as `type SensorSlot = First<Mounted>`.
///
/// ```compile_fail,E0277
/// use rusty_box_aarch64::board::address_space::{DevicesMut, First, Mounted};
/// fn missing_slot(mut devices: DevicesMut<'_, ()>) {
///     devices.get::<First<Mounted>>();
/// }
/// ```
pub trait DeviceSlot<D> {
    type Model: ClockedDevice;

    fn project(devices: DevicesMut<'_, D>) -> &mut Self::Model;
}

/// Select a mounted model at the current position.
pub struct Mounted;
/// Select a slot within the first child of a pair.
pub struct First<K>(PhantomData<fn() -> K>);
/// Select a slot within the second child of a pair.
pub struct Second<K>(PhantomData<fn() -> K>);

impl<D: ClockedDevice, S> DeviceSlot<MappedDevice<D, S>> for Mounted {
    type Model = D;

    fn project(devices: DevicesMut<'_, MappedDevice<D, S>>) -> &mut D {
        devices.device()
    }
}

impl<A: DeviceMap, B: DeviceMap, K: DeviceSlot<A>> DeviceSlot<DevicePair<A, B>> for First<K> {
    type Model = K::Model;

    fn project(devices: DevicesMut<'_, DevicePair<A, B>>) -> &mut Self::Model {
        devices.first().select::<K>()
    }
}

impl<A: DeviceMap, B: DeviceMap, K: DeviceSlot<B>> DeviceSlot<DevicePair<A, B>> for Second<K> {
    type Model = K::Model;

    fn project(devices: DevicesMut<'_, DevicePair<A, B>>) -> &mut Self::Model {
        devices.second().select::<K>()
    }
}

impl<'a, A: DeviceMap, B: DeviceMap> DevicesMut<'a, DevicePair<A, B>> {
    pub fn first(self) -> DevicesMut<'a, A> {
        DevicesMut(&mut self.0.first)
    }

    pub fn second(self) -> DevicesMut<'a, B> {
        DevicesMut(&mut self.0.second)
    }
}

impl<'a, D: ClockedDevice, S> DevicesMut<'a, MappedDevice<D, S>> {
    pub fn device(self) -> &'a mut D {
        self.0.device_mut()
    }
}

/// A sealed tree of checked MMIO mappings. Use `()`, `MappedDevice` or
/// nested `DevicePair`s. Each address decodes at most one member.
pub trait DeviceMap: sealed::Regions {}

impl<T: sealed::Regions> DeviceMap for T {}

use sealed::{Regions, Signals};

mod sealed {
    use super::*;

    #[derive(Default)]
    pub struct Signals {
        pub(super) irq: bool,
        pub(super) fiq: bool,
        pub(super) deadline: Option<VmInstant>,
        pub(super) stop: bool,
    }

    pub trait Regions {
        fn ranges<F: FnMut(AddressRange)>(&self, visit: &mut F);
        fn read(&mut self, address: PhysAddr, width: AccessWidth) -> Option<Result<u64, BusFault>>;
        fn write(
            &mut self,
            address: PhysAddr,
            width: AccessWidth,
            value: u64,
        ) -> Option<Result<(), BusFault>>;
        fn advance(&mut self, clock: VmClock, signals: &mut Signals);
        fn reset(&mut self, clock: VmClock);

        fn overlaps(&self, target: AddressRange) -> bool {
            let mut found = false;
            self.ranges(&mut |range| found |= range.overlaps(target));
            found
        }
    }
}

impl Regions for () {
    fn ranges<F: FnMut(AddressRange)>(&self, _: &mut F) {}

    fn read(&mut self, _: PhysAddr, _: AccessWidth) -> Option<Result<u64, BusFault>> {
        None
    }

    fn write(&mut self, _: PhysAddr, _: AccessWidth, _: u64) -> Option<Result<(), BusFault>> {
        None
    }

    fn advance(&mut self, _: VmClock, _: &mut Signals) {}

    fn reset(&mut self, _: VmClock) {}
}

impl<D, S> Regions for MappedDevice<D, S>
where
    D: ClockedDevice,
    S: Emit<Event<D>, Error = Infallible>,
{
    fn ranges<F: FnMut(AddressRange)>(&self, visit: &mut F) {
        visit(self.range);
    }

    #[inline]
    fn read(&mut self, address: PhysAddr, width: AccessWidth) -> Option<Result<u64, BusFault>> {
        Some(
            self.offset(address, width)?.map(|offset| {
                self.device.read(offset, width.bytes() as usize) & width.value_mask()
            }),
        )
    }

    #[inline]
    fn write(
        &mut self,
        address: PhysAddr,
        width: AccessWidth,
        value: u64,
    ) -> Option<Result<(), BusFault>> {
        Some(self.offset(address, width)?.map(|offset| {
            let write = MmioWrite {
                offset,
                len: width.bytes() as usize,
                value: value & width.value_mask(),
            };
            let Ok(request) = publish_events(
                self.device.write(write, &mut self.irq),
                &mut self.sink,
                &mut (),
            );
            if request == ExecutionRequest::Stop {
                self.stop = request;
            }
        }))
    }

    fn advance(&mut self, clock: VmClock, signals: &mut Signals) {
        if let Some(at) = self.device.advance(clock, &mut self.irq) {
            signals.deadline = Some(signals.deadline.map_or(at, |earlier| earlier.min(at)));
        }
        match self.route {
            InterruptRoute::Irq => signals.irq |= self.irq.0,
            InterruptRoute::Fiq => signals.fiq |= self.irq.0,
        }
        signals.stop |= core::mem::take(&mut self.stop) == ExecutionRequest::Stop;
    }

    fn reset(&mut self, clock: VmClock) {
        self.device.reset(clock);
        self.irq = Line::default();
        self.stop = ExecutionRequest::None;
    }
}

impl<A: DeviceMap, B: DeviceMap> Regions for DevicePair<A, B> {
    fn ranges<F: FnMut(AddressRange)>(&self, visit: &mut F) {
        self.first.ranges(visit);
        self.second.ranges(visit);
    }

    #[inline]
    fn read(&mut self, address: PhysAddr, width: AccessWidth) -> Option<Result<u64, BusFault>> {
        self.first
            .read(address, width)
            .or_else(|| self.second.read(address, width))
    }

    #[inline]
    fn write(
        &mut self,
        address: PhysAddr,
        width: AccessWidth,
        value: u64,
    ) -> Option<Result<(), BusFault>> {
        self.first
            .write(address, width, value)
            .or_else(|| self.second.write(address, width, value))
    }

    fn advance(&mut self, clock: VmClock, signals: &mut Signals) {
        self.first.advance(clock, signals);
        self.second.advance(clock, signals);
    }

    fn reset(&mut self, clock: VmClock) {
        self.first.reset(clock);
        self.second.reset(clock);
    }
}

/// Primary RAM, optional extra RAM banks, optional ROM and a static device tree.
/// A scalar access must fit in one region. Extra banks are searched only
/// after missing primary RAM. The default has no secondary lookup.
pub struct AddressSpace<'mem, D, const EXTRA: usize = 0> {
    ram: Ram<'mem>,
    extra: [Ram<'mem>; EXTRA],
    rom: Option<Rom<'mem>>,
    devices: D,
    touched: bool,
}

pub struct AddressSpaceParts<'mem, D> {
    pub ram: Ram<'mem>,
    pub rom: Option<Rom<'mem>>,
    pub devices: D,
}

impl<'mem, D: DeviceMap> AddressSpace<'mem, D> {
    pub fn new(
        ram: Ram<'mem>,
        rom: Option<Rom<'mem>>,
        devices: D,
    ) -> Result<Self, MappingRefused<AddressSpaceParts<'mem, D>>> {
        if devices.overlaps(ram.range)
            || rom
                .as_ref()
                .is_some_and(|rom| ram.range.overlaps(rom.range) || devices.overlaps(rom.range))
        {
            return Err(MappingRefused {
                reason: MapError::Overlap,
                resources: AddressSpaceParts { ram, rom, devices },
            });
        }
        Ok(Self {
            ram,
            extra: [],
            rom,
            devices,
            touched: false,
        })
    }

    /// Add independently borrowed banks before launching the machine. On
    /// failure all loans, devices and subscriptions remain recoverable.
    ///
    /// ```compile_fail,E0506
    /// use rusty_box_aarch64::{PhysAddr, board::address_space::{AddressSpace, Ram}};
    /// let mut main = [0; 8];
    /// let mut data = [0; 8];
    /// let board = AddressSpace::new(Ram::new(PhysAddr::new(0), &mut main).unwrap(), None, ())
    ///     .unwrap()
    ///     .with_extra_ram([Ram::new(PhysAddr::new(8), &mut data).unwrap()])
    ///     .unwrap();
    /// data[0] = 1; // The board still owns the exclusive loan.
    /// let _ = board.read_ram(PhysAddr::new(8), 1);
    /// ```
    pub fn with_extra_ram<const N: usize>(
        self,
        banks: [Ram<'mem>; N],
    ) -> Result<AddressSpace<'mem, D, N>, MappingRefused<ExtraRam<'mem, D, N>>> {
        for (index, bank) in banks.iter().enumerate() {
            let range = bank.range;
            if self.ram.range.overlaps(range)
                || self
                    .rom
                    .as_ref()
                    .is_some_and(|rom| rom.range.overlaps(range))
                || self.devices.overlaps(range)
                || banks[..index]
                    .iter()
                    .any(|other| other.range.overlaps(range))
            {
                return Err(MappingRefused {
                    reason: MapError::Overlap,
                    resources: ExtraRam { board: self, banks },
                });
            }
        }
        Ok(AddressSpace {
            ram: self.ram,
            extra: banks,
            rom: self.rom,
            devices: self.devices,
            touched: self.touched,
        })
    }
}

/// Resources returned if [`AddressSpace::with_extra_ram`] finds an overlap.
pub struct ExtraRam<'mem, D, const N: usize> {
    pub board: AddressSpace<'mem, D>,
    pub banks: [Ram<'mem>; N],
}

impl<'mem, D: DeviceMap, const EXTRA: usize> AddressSpace<'mem, D, EXTRA> {
    pub fn devices(&self) -> &D {
        &self.devices
    }

    /// The static tree stays in its validated placement. Mounts expose their
    /// original concrete model through `device_mut`.
    pub fn devices_mut(&mut self) -> DevicesMut<'_, D> {
        DevicesMut(&mut self.devices)
    }

    /// The primary RAM bank, as passed to [`AddressSpace::new`].
    pub fn ram(&self) -> &[u8] {
        self.ram.bytes
    }

    /// A physical subrange of any one bank, excluding ROM and device registers.
    pub fn read_ram(&self, address: PhysAddr, len: usize) -> Result<&[u8], BusFault> {
        let bank = core::iter::once(&self.ram)
            .chain(&self.extra)
            .find(|bank| bank.range.offset(address).is_some())
            .ok_or(BusFault::Unmapped)?;
        let start = (address.get() - bank.range.base.get()) as usize;
        let end = start.checked_add(len).ok_or(BusFault::Unmapped)?;
        bank.bytes.get(start..end).ok_or(BusFault::Unmapped)
    }

    #[inline]
    fn writable(&mut self, address: PhysAddr) -> Option<&mut [u8]> {
        if let Some(offset) = self.ram.range.offset(address) {
            return self.ram.bytes.get_mut(offset as usize..);
        }
        self.extra.iter_mut().find_map(|bank| {
            let offset = bank.range.offset(address)?;
            bank.bytes.get_mut(offset as usize..)
        })
    }

    /// Write bytes to RAM between runs, borrowing the board through its
    /// machine so the processor invalidates old code and translations.
    pub fn write_ram(&mut self, address: PhysAddr, data: &[u8]) -> Result<(), BusFault> {
        self.writable(address)
            .and_then(|bytes| bytes.get_mut(..data.len()))
            .ok_or(BusFault::Unmapped)?
            .copy_from_slice(data);
        Ok(())
    }

    #[inline]
    fn memory_read(&self, address: PhysAddr, width: AccessWidth) -> Option<u64> {
        self.ram
            .read(address, width)
            .or_else(|| self.extra.iter().find_map(|bank| bank.read(address, width)))
            .or_else(|| self.rom.as_ref()?.read(address, width))
    }

    // Keep device decoding out of the monomorphized ordinary RAM paths.
    #[inline(never)]
    fn read_device(&mut self, addr: PhysAddr, width: AccessWidth) -> Result<u64, BusFault> {
        self.touched = true;
        self.devices
            .read(addr, width)
            .unwrap_or(Err(BusFault::Unmapped))
    }

    #[inline(never)]
    fn write_device(
        &mut self,
        addr: PhysAddr,
        width: AccessWidth,
        value: u64,
    ) -> Result<(), BusFault> {
        self.touched = true;
        self.devices
            .write(addr, width, value)
            .unwrap_or(Err(BusFault::Unmapped))
    }
}

impl<D: DeviceMap, const EXTRA: usize> PhysBus for AddressSpace<'_, D, EXTRA> {
    #[inline]
    fn read(&mut self, addr: PhysAddr, width: AccessWidth, _: VmClock) -> Result<u64, BusFault> {
        if let Some(value) = self.memory_read(addr, width) {
            return Ok(value);
        }
        self.read_device(addr, width)
    }

    #[inline]
    fn write(
        &mut self,
        addr: PhysAddr,
        width: AccessWidth,
        value: u64,
        _: VmClock,
    ) -> Result<(), BusFault> {
        if let Some(bytes) = self.writable(addr) {
            return store_le(bytes, 0, width, value).ok_or(BusFault::Unmapped);
        }
        self.write_device(addr, width, value)
    }

    #[inline]
    fn fetch(&mut self, addr: PhysAddr, _: VmClock) -> Result<u32, BusFault> {
        self.memory_read(addr, AccessWidth::Word)
            .map(|word| word as u32)
            .ok_or(BusFault::Unmapped)
    }

    #[inline]
    fn read_descriptor(&mut self, addr: PhysAddr, _: VmClock) -> Result<u64, BusFault> {
        self.memory_read(addr, AccessWidth::Dword)
            .ok_or(BusFault::Unmapped)
    }

    #[inline]
    fn fetch_source(&self, addr: PhysAddr) -> FetchSource {
        if self.ram.range.offset(addr).is_some()
            || self
                .extra
                .iter()
                .any(|bank| bank.range.offset(addr).is_some())
            || self
                .rom
                .as_ref()
                .is_some_and(|rom| rom.range.offset(addr).is_some())
        {
            FetchSource::Stable(CodeEpoch::new(0))
        } else {
            FetchSource::Volatile
        }
    }

    #[inline]
    fn devices_touched(&self) -> bool {
        self.touched
    }
}

impl<D: DeviceMap, const EXTRA: usize> MachineBoard for AddressSpace<'_, D, EXTRA> {
    fn synchronize(&mut self, clock: VmClock, _: ProcessorOutputs) -> BoardInputs {
        self.touched = false;
        let mut signals = Signals::default();
        self.devices.advance(clock, &mut signals);
        BoardInputs {
            irq: signals.irq,
            fiq: signals.fiq,
            deadline: signals.deadline,
            stop: signals.stop,
            ..BoardInputs::IDLE
        }
    }

    fn reset(&mut self, clock: VmClock) {
        self.devices.reset(clock);
        self.touched = false;
    }
}
