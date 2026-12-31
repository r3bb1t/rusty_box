//! virtio devices behind the board's virtio-mmio transports.
//!
//! Provenance (R7): the virtio 1.2 specification, sections 2 (device status,
//! feature bits, the configuration space and its generation count) and 4.2
//! (virtio over MMIO, the version 2 register layout), as QEMU implements
//! them:
//!
//! - `hw/virtio/virtio-mmio.c` with `force-legacy=false`: `virtio_mmio_read`
//!   and `virtio_mmio_write` (32-bit register accesses only; the queue
//!   registers latched per queue index and handed to the device when the
//!   driver sets `QueueReady`; `QueueReady` kept for every index below
//!   `VIRTIO_QUEUE_MAX`), `virtio_mmio_soft_reset` and `virtio_mmio_reset`;
//!   its accesses go through QEMU's memory core four bytes at most, so an
//!   eight-byte access is two, low half first;
//! - `hw/virtio/virtio.c`: `virtio_set_status`, `virtio_set_features_ex`,
//!   `virtio_reset`, `virtio_error` (`DEVICE_NEEDS_RESET` and a device that
//!   ignores its queues until reset), `virtio_notify`, `virtio_queue_notify`,
//!   `virtio_queue_reset`, and the features every device offers
//!   (`DEFINE_VIRTIO_COMMON_FEATURES`: indirect descriptors, event index and
//!   queue reset, the transport adding `VIRTIO_F_VERSION_1`);
//! - `hw/virtio/virtio-config-io.c`: `virtio_config_modern_read*` and
//!   `_write*` (the device's configuration refreshed into a buffer on every
//!   read, a write stored into that buffer and handed to the device; an
//!   access past the configuration reads all ones and writes nothing).
//!
//! Where it follows the specification over QEMU (README, "Where the
//! references differ"):
//!
//! - `QueueReset` (0x0C0) resets the selected queue (4.2.2.1: "The device
//!   MUST reset the queue when 1 is written to QueueReset"), which QEMU's
//!   transport offers `VIRTIO_F_RING_RESET` for and has no register for.
//! - A queue whose `QueueReady` is 0 is not touched (4.2.2.1: "The device
//!   MUST NOT access virtual queue contents when QueueReady is zero"), and
//!   no queue is before `DRIVER_OK` (2.1.2); QEMU keeps using the rings it
//!   was given, and runs the device whatever the status. A queue's buffers
//!   made available before `DRIVER_OK` are taken when the driver sets it,
//!   and a queue's made ready again after it when it is (2.6.1.2).
//! - `DeviceFeaturesSel` and `DriverFeaturesSel` select any 32-bit word of
//!   the 128 feature bits (Table 4.1), the words past the second all zero;
//!   QEMU takes every selector but 0 for the second word.
//! - A driver that accepts a feature the device did not offer finds
//!   `FEATURES_OK` clear (2.2.2: the device "MUST fail to set the
//!   FEATURES_OK device status bit" for a subset it does not accept); QEMU
//!   drops the feature and sets the bit. The legacy features QEMU offers
//!   but keeps out of `DeviceFeatures` (notify-on-empty, any-layout) are
//!   therefore not offered at all. A `Status` write clears no bit (2.1.1),
//!   `DRIVER_OK` counts only once `FEATURES_OK` holds (3.1.1), and a
//!   driver's reset forgets the features it wrote, which QEMU keeps until a
//!   system reset.
//! - A `QueueNotify` value past 16 bits is no virtqueue index (4.2.3.3) and
//!   notifies nothing; QEMU keeps its low 16 bits.
//! - `QueueSel` takes any value, and a queue the device does not have
//!   reads `QueueNumMax` 0 (Table 4.1); QEMU ignores a selector past its
//!   1024 queues, leaving the previous one selected.
//! - `SHMBase` reads all ones, as `SHMLen` does, for the shared memory
//!   region the device does not have (Table 4.1); QEMU reads it as 0.
//! - A configuration change raises only the configuration bit of
//!   `InterruptStatus` (4.2.2.1: "Bits which do not represent events
//!   which took place MUST be zero"); QEMU's `virtio_notify_config` sets
//!   the used-buffer bit too.
//! - The interrupt line follows `InterruptStatus` on a broken device too,
//!   and `DEVICE_NEEDS_RESET`, the device's alone to set (2.1), is set
//!   however far negotiation has gone and stays set until a reset whatever
//!   the driver writes to `Status`, a device broken before `DRIVER_OK`
//!   notifying the configuration change when the driver sets it (2.1.2);
//!   QEMU's `virtio_error` sets the bit only once `VIRTIO_F_VERSION_1` is
//!   negotiated, its `virtio_notify_vector` leaves a broken device's line
//!   where it was, and its `Status` takes what is written. A broken device
//!   gives no buffer back, so it sets no used-buffer bit; QEMU's
//!   `virtio_irq` sets the bit before `virtio_notify_vector` looks at
//!   whether the device is broken, which a virtio-input status-queue
//!   notification reaches with no buffer taken.
//!
//! A device is plugged into the transport the board's transport order gives
//! it (`crate::board::TransportOrder`), and transport `n` raises the `n`th of the
//! SPIs the board's interrupt map gives them ([`crate::interrupt_map`]). A board
//! with devices is QEMU's `virt` given `-global virtio-mmio.force-legacy=false`,
//! which every transport then follows ([`super::virtio_mmio`]): the devices
//! here are virtio 1.0 devices, which Linux's drivers refuse on a legacy
//! transport (`virtinput_probe`, `virtio_gpu_init`).

pub(crate) mod input;
pub(crate) mod queue;

pub(crate) mod block;
#[cfg(feature = "alloc")]
pub(crate) mod edid;
#[cfg(feature = "alloc")]
pub(crate) mod gpu;

#[cfg(test)]
#[path = "../../../tests/unit/virtio_driver.rs"]
pub(crate) mod test_driver;

#[cfg(test)]
#[path = "../../../tests/unit/virtio_transport.rs"]
mod tests;

use input::Input;
use queue::{Chain, GuestRam, Queue, QueueFault, RingFeatures};
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite};

use crate::bus::{AccessWidth, RegOffset};
use crate::identity::VirtioVendorId;
use crate::snapshot::{ArmSnapshotFault, SnapResult, VirtioSnapshotFault};

/// "virt", little-endian.
pub const MAGIC: u32 = 0x7472_6976;
/// `Version` of a non-legacy transport.
pub const MODERN_VERSION: u32 = 2;
/// `VIRTIO_QUEUE_MAX`: the queue indices whose `QueueReady` the transport
/// keeps.
const VIRTIO_QUEUE_MAX: u32 = 1024;
/// The 32-bit words of `DriverFeatures` the transport keeps as the driver
/// wrote them: bits 0 to 127. Feature bits go on past them (2.2: "128 and
/// above" are reserved for future extensions); of a later word the
/// transport keeps only whether the driver ever set a bit in one
/// ([`Transport::guest_features_beyond`]).
const FEATURE_WORDS: usize = 4;
/// Where the device's configuration starts in a transport's registers.
const CONFIG_OFFSET: u64 = 0x100;
/// The largest configuration a device here has: `struct
/// virtio_input_config`.
const CONFIG_CAPACITY: usize = input::CONFIG_LEN;
#[cfg(feature = "alloc")]
const _: () = assert!(
    gpu::CONFIG_LEN <= CONFIG_CAPACITY && block::CONFIG_LEN <= CONFIG_CAPACITY,
    "every device's configuration fits the transport's copy of it"
);
/// The bytes a transport's registers and its device's configuration take
/// (virtio 1.2 4.2.2): the registers to the configuration's offset, then
/// the largest configuration a device here has. Every transport window
/// holds them ([`crate::layout::TransportStride`]).
pub const REGISTERS_AND_CONFIG: u64 = CONFIG_OFFSET + CONFIG_CAPACITY as u64;

const VIRTIO_RING_F_INDIRECT_DESC: u64 = 1 << 28;
const VIRTIO_RING_F_EVENT_IDX: u64 = 1 << 29;
const VIRTIO_F_VERSION_1: u64 = 1 << 32;
const VIRTIO_F_RING_RESET: u64 = 1 << 40;

/// The features every device here offers on a non-legacy virtio-mmio
/// transport, before the device adds its own.
const COMMON_FEATURES: u64 = VIRTIO_RING_F_INDIRECT_DESC
    | VIRTIO_RING_F_EVENT_IDX
    | VIRTIO_F_RING_RESET
    | VIRTIO_F_VERSION_1;

pub const STATUS_DRIVER_OK: u8 = 0x04;
const STATUS_FEATURES_OK: u8 = 0x08;
const STATUS_NEEDS_RESET: u8 = 0x40;

/// `InterruptStatus` bits.
const ISR_VRING: u8 = 1;
const ISR_CONFIG: u8 = 2;

/// The most virtio devices a board carries.
pub const MAX_DEVICES: usize = 4;

/// The most queues a device here has. A device with fewer gives the rest a
/// size of 0, which is how QEMU leaves a queue its device never added.
pub const QUEUES: usize = 2;

/// QEMU's `VirtIODevice` core: the state the transport and the device
/// share.
pub(crate) struct Core {
    status: u8,
    isr: u8,
    queue_sel: u32,
    host_features: u64,
    guest_features: u64,
    generation: u32,
    /// The rule the driver broke, if it broke one: the device ignores its
    /// queues until reset.
    broken: Option<QueueFault>,
}

impl Core {
    fn new(device_features: u64) -> Self {
        Self {
            status: 0,
            isr: 0,
            queue_sel: 0,
            host_features: COMMON_FEATURES | device_features,
            guest_features: 0,
            generation: 0,
            broken: None,
        }
    }

    /// QEMU `virtio_vdev_has_feature`: whether the driver accepted `bit`.
    fn has_feature(&self, bit: u64) -> bool {
        self.guest_features & bit != 0
    }

    fn ring_features(&self) -> RingFeatures {
        RingFeatures {
            event_idx: self.has_feature(VIRTIO_RING_F_EVENT_IDX),
        }
    }

    /// QEMU `virtio_device_disabled`.
    fn disabled(&self) -> bool {
        self.broken.is_some()
    }

    /// Whether the driver has set `DRIVER_OK`, before which the device
    /// uses no buffer (2.1.2).
    fn driver_ok(&self) -> bool {
        self.status & STATUS_DRIVER_OK != 0
    }

    /// QEMU `virtio_notify_config`: the configuration changed, the one
    /// event the configuration bit of `InterruptStatus` stands for. Nothing
    /// happens before the driver is ready.
    pub(crate) fn notify_config(&mut self) {
        if !self.driver_ok() {
            return;
        }
        self.isr |= ISR_CONFIG;
        self.generation = self.generation.wrapping_add(1);
    }

    /// QEMU `virtio_error`, `DEVICE_NEEDS_RESET` set whatever the driver
    /// has negotiated (2.1.2: the device "SHOULD set DEVICE_NEEDS_RESET
    /// when it enters an error state that a reset is needed"): QEMU sets it
    /// only once `VIRTIO_F_VERSION_1` is, a legacy device having no such
    /// bit, and this transport is never legacy.
    fn error(&mut self, fault: QueueFault) {
        self.status |= STATUS_NEEDS_RESET;
        self.notify_config();
        self.broken = Some(fault);
    }
}

/// What a device works with while it runs: guest memory, its queues and
/// the core it shares with its transport (QEMU's `VirtIODevice`, as a
/// device's handlers see it). A queue's errors are QEMU's `virtio_error`:
/// the device is broken, and the call that met the error finds nothing.
///
/// A queue the device may not use, because its `QueueReady` is 0 or the
/// driver has not set `DRIVER_OK`, has nothing available, takes nothing
/// back and raises no interrupt.
pub(crate) struct Vdev<'a, 'r> {
    ram: &'a mut GuestRam<'r>,
    queues: &'a mut [Queue; QUEUES],
    core: &'a mut Core,
    ready: &'a QueueReady,
}

impl Vdev<'_, '_> {
    /// Whether the device may touch queue `q`'s contents: it is not broken,
    /// and the queue is live ([`queue_live`]).
    fn usable(&self, q: usize) -> bool {
        queue_usable(self.ready, self.core, q)
    }

    /// Whether the driver has set `DRIVER_OK` since the last reset, the
    /// device live (QEMU's `vinput->active` for virtio-input).
    pub(crate) fn driver_ok(&self) -> bool {
        self.core.driver_ok()
    }

    /// QEMU `virtio_queue_ready`, the driver having given queue `q` an
    /// available ring, and the device allowed to use it ([`Vdev::usable`]).
    #[cfg(feature = "alloc")]
    pub(crate) fn queue_ready(&self, q: usize) -> bool {
        self.usable(q) && self.queues[q].is_ready()
    }

    /// How many chains queue `q` has ready for the device: how many pops
    /// would find one.
    pub(crate) fn available(&mut self, q: usize) -> u16 {
        if !self.usable(q) {
            return 0;
        }
        self.queues[q].available(self.ram)
    }

    /// QEMU `virtqueue_pop`.
    pub(crate) fn pop(&mut self, q: usize) -> Option<Chain> {
        if !self.usable(q) {
            return None;
        }
        let features = self.core.ring_features();
        match self.queues[q].pop(self.ram, features) {
            Ok(chain) => chain,
            Err(fault) => {
                self.core.error(fault);
                None
            }
        }
    }

    /// QEMU `virtqueue_unpop`.
    pub(crate) fn unpop(&mut self, q: usize) {
        self.queues[q].unpop();
    }

    /// QEMU `virtqueue_detach_element`.
    pub(crate) fn detach(&mut self, q: usize) {
        self.queues[q].detach();
    }

    /// QEMU `virtio_queue_set_notification`, on a ready queue of a driver
    /// past `DRIVER_OK`: a device broken while it worked through the queue
    /// still turns the driver's notifications back on, as QEMU's does.
    pub(crate) fn set_notification(&mut self, q: usize, enable: bool) {
        if !queue_live(self.ready, self.core, q) {
            return;
        }
        let features = self.core.ring_features();
        self.queues[q].set_notification(self.ram, features, enable);
    }

    /// QEMU `virtio_error`: the driver broke a rule the device checks.
    pub(crate) fn error(&mut self, fault: QueueFault) {
        self.core.error(fault);
    }

    /// QEMU `virtqueue_push`.
    pub(crate) fn push(&mut self, q: usize, chain: &Chain, len: u32) {
        let disabled = !self.usable(q);
        self.queues[q].push(self.ram, chain.head, len, disabled);
    }

    /// QEMU `virtio_notify`: interrupt the driver if it wants to hear about
    /// what queue `q` used.
    pub(crate) fn notify(&mut self, q: usize) {
        let features = self.core.ring_features();
        let disabled = !self.usable(q);
        if self.queues[q].should_notify(self.ram, features, disabled) {
            self.core.isr |= ISR_VRING;
        }
    }

    /// The device-readable bytes of `chain`, from `offset`.
    pub(crate) fn read(&self, chain: &Chain, offset: usize, out: &mut [u8]) -> usize {
        chain.read(self.ram, offset, out)
    }

    /// Fill the device-writable bytes of `chain`, from `offset`.
    pub(crate) fn write(&mut self, chain: &Chain, offset: usize, data: &[u8]) -> usize {
        chain.write(self.ram, offset, data)
    }

    /// Guest memory, for buffers a device keeps beyond a chain (a GPU
    /// resource's backing).
    #[cfg(feature = "alloc")]
    pub(crate) fn ram(&self) -> &GuestRam<'_> {
        self.ram
    }
}

/// What is plugged into a transport.
///
/// Closed (R5): every device this board models.
pub(crate) enum Device {
    Input(Input),
    #[cfg(feature = "alloc")]
    Gpu(gpu::Gpu),
    Block(block::Block),
}

impl Device {
    /// The virtio device ID (virtio 1.2 section 5).
    fn id(&self) -> u32 {
        match self {
            Self::Input(_) => 18,
            #[cfg(feature = "alloc")]
            Self::Gpu(_) => 16,
            Self::Block(_) => 2,
        }
    }

    /// The size of each queue (`virtio_add_queue`'s), 0 for one the device
    /// does not have.
    fn queue_sizes(&self) -> [u16; QUEUES] {
        match self {
            Self::Input(_) => [input::QUEUE_SIZE, input::QUEUE_SIZE],
            #[cfg(feature = "alloc")]
            Self::Gpu(_) => [gpu::CONTROL_QUEUE_SIZE, gpu::CURSOR_QUEUE_SIZE],
            Self::Block(_) => [block::QUEUE_SIZE, 0],
        }
    }

    /// The device's own feature bits (its `get_features`).
    fn features(&self) -> u64 {
        match self {
            Self::Input(_) => 0,
            #[cfg(feature = "alloc")]
            Self::Gpu(_) => gpu::FEATURES,
            Self::Block(d) => d.features(),
        }
    }

    /// Bytes of configuration space (`virtio_init`'s `config_size`).
    fn config_len(&self) -> usize {
        match self {
            Self::Input(_) => input::CONFIG_LEN,
            #[cfg(feature = "alloc")]
            Self::Gpu(_) => gpu::CONFIG_LEN,
            Self::Block(_) => block::CONFIG_LEN,
        }
    }

    fn get_config(&self, config: &mut [u8]) {
        match self {
            Self::Input(d) => d.get_config(config),
            #[cfg(feature = "alloc")]
            Self::Gpu(d) => d.get_config(config),
            Self::Block(d) => d.get_config(config),
        }
    }

    fn set_config(&mut self, config: &[u8], core: &mut Core) {
        match self {
            Self::Input(d) => d.set_config(config, core),
            #[cfg(feature = "alloc")]
            Self::Gpu(d) => d.set_config(config),
            Self::Block(d) => d.set_config(config, core),
        }
    }

    /// The driver set `FEATURES_OK`, and the device took the features it
    /// accepted (QEMU's `set_features` hook). Only the block device reads
    /// them.
    fn features_ok(&mut self, core: &Core) {
        match self {
            Self::Input(_) => {}
            #[cfg(feature = "alloc")]
            Self::Gpu(_) => {}
            Self::Block(d) => d.features_ok(core),
        }
    }

    fn reset(&mut self) {
        match self {
            // Its only state past the configuration selector, whether the
            // driver has set `DRIVER_OK`, is the transport's.
            Self::Input(_) => {}
            #[cfg(feature = "alloc")]
            Self::Gpu(d) => d.reset(),
            Self::Block(d) => d.reset(),
        }
    }

    /// The driver notified queue `q` (the queue's `handle_output`).
    fn handle_output(&mut self, vdev: &mut Vdev<'_, '_>, q: usize) {
        match self {
            Self::Input(d) => d.handle_output(vdev, q),
            #[cfg(feature = "alloc")]
            Self::Gpu(d) => d.handle_output(vdev, q),
            Self::Block(d) => d.handle_output(vdev, q),
        }
    }

    fn save<W: SnapWrite>(&self, w: &mut W) -> SnapResult<(), W::Error> {
        match self {
            Self::Input(d) => d.save(w),
            #[cfg(feature = "alloc")]
            Self::Gpu(d) => d.save(w),
            Self::Block(d) => d.save(w),
        }
    }

    fn restore<R: SnapRead>(&mut self, r: &mut R) -> SnapResult<(), R::Error> {
        match self {
            Self::Input(d) => d.restore(r),
            #[cfg(feature = "alloc")]
            Self::Gpu(d) => d.restore(r),
            Self::Block(d) => d.restore(r),
        }
    }
}

/// Whether queue `q`'s contents are the device's to use, broken or not:
/// its `QueueReady` is 1 (4.2.2.1: "The device MUST NOT access virtual
/// queue contents when QueueReady is zero") and the driver has set
/// `DRIVER_OK` (2.1.2).
fn queue_live(ready: &QueueReady, core: &Core, q: usize) -> bool {
    ready.get(q as u32) && core.driver_ok()
}

/// Whether the device may take from and give back to queue `q`: it is
/// live ([`queue_live`]) and the device is not broken.
fn queue_usable(ready: &QueueReady, core: &Core, q: usize) -> bool {
    !core.disabled() && queue_live(ready, core, q)
}

/// `QueueReady` of every queue index below `VIRTIO_QUEUE_MAX`, a bit each
/// (QEMU `VirtIOMMIOQueue`'s `enabled`); past them it reads 0 and takes no
/// write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QueueReady([u64; (VIRTIO_QUEUE_MAX / 64) as usize]);

impl QueueReady {
    const NONE: Self = Self([0; (VIRTIO_QUEUE_MAX / 64) as usize]);

    fn get(&self, index: u32) -> bool {
        index < VIRTIO_QUEUE_MAX && self.0[(index / 64) as usize] & (1 << (index % 64)) != 0
    }

    fn set(&mut self, index: u32, on: bool) {
        if index >= VIRTIO_QUEUE_MAX {
            return;
        }
        let word = &mut self.0[(index / 64) as usize];
        if on {
            *word |= 1 << (index % 64);
        } else {
            *word &= !(1 << (index % 64));
        }
    }
}

/// The queue registers the driver writes, latched until it sets
/// `QueueReady` (QEMU `VirtIOMMIOQueue`).
#[derive(Debug, Clone, Copy, Default)]
struct ProxyQueue {
    num: u16,
    desc: [u32; 2],
    avail: [u32; 2],
    used: [u32; 2],
}

/// Driver-visible and device-side values for a drained single-queue block
/// transport. The caller binds the disk, board slot and offered features.
#[cfg(feature = "qemu-state")]
pub(crate) struct BlockTransportRestore {
    pub slot: u8,
    pub ring: queue::DrainedSplitQueue,
    pub latched_entries: u16,
    pub latched_desc: u64,
    pub latched_avail: u64,
    pub latched_used: u64,
    pub queue_ready: bool,
    pub queue_sel: u32,
    pub host_features_sel: u32,
    pub guest_features_sel: u32,
    pub host_features: u64,
    pub guest_features: u64,
    pub latched_features: u64,
    pub status: u8,
    pub isr: u8,
}

impl ProxyQueue {
    fn address(halves: [u32; 2]) -> u64 {
        (u64::from(halves[1]) << 32) | u64::from(halves[0])
    }
}

#[derive(Clone, Copy)]
enum MmioModel {
    Native,
    #[cfg(feature = "qemu-state")]
    Qemu,
}

impl MmioModel {
    const fn uses_qemu_rules(self) -> bool {
        match self {
            Self::Native => false,
            #[cfg(feature = "qemu-state")]
            Self::Qemu => true,
        }
    }
}

/// A non-legacy virtio-mmio transport with a device plugged in.
pub(crate) struct Transport {
    /// Which of the board's transports this is.
    slot: u8,
    model: MmioModel,
    pub(crate) device: Device,
    core: Core,
    queues: [Queue; QUEUES],
    proxy: [ProxyQueue; QUEUES],
    enabled: QueueReady,
    host_features_sel: u32,
    guest_features_sel: u32,
    /// `DriverFeatures`, each word as the driver last wrote it.
    guest_features: [u32; FEATURE_WORDS],
    /// Whether the driver has set a bit in a word past
    /// [`FEATURE_WORDS`] since the last reset, a bit no device here offers.
    /// It stays set even if the driver writes that word 0 again, which
    /// refuses a driver that rewrites such a word as well as one that keeps
    /// it.
    guest_features_beyond: bool,
    /// The configuration space as the device last filled it, with what the
    /// driver wrote since (QEMU `vdev->config`).
    config: [u8; CONFIG_CAPACITY],
}

impl Transport {
    pub(crate) fn new(slot: u8, device: Device) -> Self {
        let [a, b] = device.queue_sizes();
        Self {
            slot,
            model: MmioModel::Native,
            core: Core::new(device.features()),
            device,
            queues: [Queue::new(a), Queue::new(b)],
            proxy: [ProxyQueue::default(); QUEUES],
            enabled: QueueReady::NONE,
            host_features_sel: 0,
            guest_features_sel: 0,
            guest_features: [0; FEATURE_WORDS],
            guest_features_beyond: false,
            config: [0; CONFIG_CAPACITY],
        }
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn restore_drained_block(
        disk: crate::Disk,
        ram: &GuestRam<'_>,
        state: BlockTransportRestore,
        serial: block::BlockSerial,
    ) -> Result<Self, queue::SplitQueueRestoreFault> {
        fn split(address: u64) -> [u32; 2] {
            [address as u32, (address >> 32) as u32]
        }

        let mut transport = Self::new(
            state.slot,
            Device::Block(block::Block::new(disk).with_qemu_serial(serial)),
        );
        transport.model = MmioModel::Qemu;
        transport.core.host_features = state.host_features;
        transport.core.guest_features = state.guest_features;
        transport.core.queue_sel = state.queue_sel;
        transport.core.status = state.status;
        transport.core.isr = state.isr;
        transport.host_features_sel = state.host_features_sel;
        transport.guest_features_sel = state.guest_features_sel;
        transport.guest_features[..2].copy_from_slice(&split(state.latched_features));
        transport.proxy[0] = ProxyQueue {
            num: state.latched_entries,
            desc: split(state.latched_desc),
            avail: split(state.latched_avail),
            used: split(state.latched_used),
        };
        transport.enabled.set(0, state.queue_ready);
        transport.queues[0].restore_drained_split(
            ram,
            state.ring,
            transport.core.ring_features(),
        )?;
        if transport.core.driver_ok() {
            transport.device.features_ok(&transport.core);
        }
        Ok(transport)
    }

    pub(crate) fn slot(&self) -> u8 {
        self.slot
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn read_device_config(&self, out: &mut [u8]) {
        self.device.get_config(out);
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn block_disk_mut(&mut self) -> Option<&mut crate::Disk> {
        match &mut self.device {
            Device::Block(block) => Some(block.disk_mut()),
            _ => None,
        }
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn capture_drained_block(
        &self,
        memory: &[u8],
    ) -> Result<BlockTransportRestore, queue::SplitQueueRestoreFault> {
        let latch = self.proxy[0];
        Ok(BlockTransportRestore {
            slot: self.slot,
            ring: self.queues[0].capture_drained_split(memory)?,
            latched_entries: latch.num,
            latched_desc: ProxyQueue::address(latch.desc),
            latched_avail: ProxyQueue::address(latch.avail),
            latched_used: ProxyQueue::address(latch.used),
            queue_ready: self.enabled.get(0),
            queue_sel: self.core.queue_sel,
            host_features_sel: self.host_features_sel,
            guest_features_sel: self.guest_features_sel,
            host_features: self.core.host_features,
            guest_features: self.core.guest_features,
            latched_features: u64::from(self.guest_features[0])
                | (u64::from(self.guest_features[1]) << 32),
            status: self.core.status,
            isr: self.core.isr,
        })
    }

    /// Which input device this is, if it is one.
    pub(crate) fn input_kind(&self) -> Option<input::InputKind> {
        match &self.device {
            Device::Input(i) => Some(i.kind()),
            Device::Block(_) => None,
            #[cfg(feature = "alloc")]
            Device::Gpu(_) => None,
        }
    }

    /// The interrupt line, asserted while a bit of `InterruptStatus` is set
    /// (4.2.3.4).
    pub(crate) fn irq(&self) -> bool {
        self.core.isr != 0
    }

    /// Run `f` on the device with what it works with: guest memory, its
    /// queues and the shared core.
    pub(crate) fn with_device<T, F: FnOnce(&mut Device, &mut Vdev<'_, '_>) -> T>(
        &mut self,
        ram: &mut GuestRam<'_>,
        f: F,
    ) -> T {
        let mut vdev = Vdev {
            ram,
            queues: &mut self.queues,
            core: &mut self.core,
            ready: &self.enabled,
        };
        f(&mut self.device, &mut vdev)
    }

    /// The host changed the device's configuration (QEMU
    /// `virtio_notify_config`).
    #[cfg(feature = "alloc")]
    pub(crate) fn notify_config(&mut self) {
        self.core.notify_config();
    }

    /// QEMU `virtio_reset`, as a driver's write of 0 to `Status` or a
    /// system reset runs it.
    fn reset_device(&mut self) {
        self.device.reset();
        self.core.broken = None;
        self.core.guest_features = 0;
        self.core.queue_sel = 0;
        self.core.status = 0;
        self.core.isr = 0;
        for q in &mut self.queues {
            q.reset();
        }
    }

    /// QEMU `virtio_mmio_soft_reset` preserves the MMIO feature and queue latches.
    fn soft_reset(&mut self) {
        self.reset_device();
        self.enabled = QueueReady::NONE;
    }

    fn clear_driver_features(&mut self) {
        self.guest_features = [0; FEATURE_WORDS];
        self.guest_features_beyond = false;
    }

    /// QEMU `virtio_mmio_reset`: the system reset.
    pub(crate) fn reset(&mut self) {
        self.soft_reset();
        self.clear_driver_features();
        self.host_features_sel = 0;
        self.guest_features_sel = 0;
        self.proxy = [ProxyQueue::default(); QUEUES];
    }

    /// The selected queue, if the device has it.
    fn selected(&self) -> Option<usize> {
        let q = self.core.queue_sel as usize;
        (q < QUEUES).then_some(q)
    }

    /// `QueueReset` written 1 (QEMU `virtio_queue_reset`): the selected
    /// queue back to how the device made it, its latched registers cleared
    /// and `QueueReady` 0 (2.6.1.1.1). 4.2.2.1 puts no condition on it ("The
    /// device MUST reset the queue when 1 is written to QueueReset"), where
    /// Table 4.1 describes the register for a driver that accepted
    /// `VIRTIO_F_RING_RESET`; the device requirement is followed. The reset
    /// is done when the write is, so `QueueReset` always reads 0.
    fn reset_queue(&mut self) {
        if let Some(q) = self.selected() {
            self.queues[q].reset();
            self.proxy[q] = ProxyQueue::default();
        }
        self.enabled.set(self.core.queue_sel, false);
    }

    /// A read of `width` at `offset` of a transport on a board whose
    /// `VendorID` is `vendor` ([`crate::identity::BoardIdentity`]). The
    /// vendor is the board's, one value for every transport and for the
    /// slots no device fills ([`super::virtio_mmio::read_empty_transport`]),
    /// so the board holds it once and passes it to each read.
    pub(crate) fn read(
        &mut self,
        offset: RegOffset,
        width: AccessWidth,
        vendor: VirtioVendorId,
    ) -> u64 {
        if width == AccessWidth::Dword {
            let low = self.read_word(offset.get(), AccessWidth::Word, vendor);
            let high = self.read_word(offset.get() + 4, AccessWidth::Word, vendor);
            return low | (high << 32);
        }
        self.read_word(offset.get(), width, vendor)
    }

    fn read_word(&mut self, off: u64, width: AccessWidth, vendor: VirtioVendorId) -> u64 {
        if off >= CONFIG_OFFSET {
            return self.config_read((off - CONFIG_OFFSET) as usize, width);
        }
        if width != AccessWidth::Word {
            return 0;
        }
        u64::from(match off {
            0x000 => MAGIC,
            0x004 => MODERN_VERSION,
            0x008 => self.device.id(),
            0x00C => vendor.get(),
            0x010 => Self::feature_word(self.core.host_features, self.host_features_sel),
            0x034 => self
                .selected()
                .map_or(0, |q| u32::from(self.queues[q].num_default())),
            0x044 => u32::from(self.enabled.get(self.core.queue_sel)),
            0x060 => u32::from(self.core.isr),
            0x070 => u32::from(self.core.status),
            // No shared memory regions: their length and base read as all
            // ones.
            0x0B0 | 0x0B4 | 0x0B8 | 0x0BC => u32::MAX,
            // QueueReset: a reset is done when its write is.
            0x0C0 => 0,
            0x0FC => self.core.generation,
            _ => 0,
        })
    }

    /// Word `sel` of `features`: bits `32 * sel` to `32 * sel + 31`, zero
    /// past the 64 bits the board's devices have.
    fn feature_word(features: u64, sel: u32) -> u32 {
        match sel {
            0 => features as u32,
            1 => (features >> 32) as u32,
            _ => 0,
        }
    }

    /// QEMU `virtio_config_modern_read*`.
    fn config_read(&mut self, addr: usize, width: AccessWidth) -> u64 {
        let size = width.bytes() as usize;
        let len = self.device.config_len();
        if addr + size > len {
            return u64::from(u32::MAX) & width.value_mask();
        }
        self.device.get_config(&mut self.config[..len]);
        let mut value = 0u64;
        for (i, b) in self.config[addr..addr + size].iter().enumerate() {
            value |= u64::from(*b) << (8 * i);
        }
        value
    }

    /// QEMU `virtio_config_modern_write*`.
    fn config_write(&mut self, addr: usize, width: AccessWidth, value: u64) {
        let size = width.bytes() as usize;
        let len = self.device.config_len();
        if addr + size > len {
            return;
        }
        for (i, b) in self.config[addr..addr + size].iter_mut().enumerate() {
            *b = (value >> (8 * i)) as u8;
        }
        self.device.set_config(&self.config[..len], &mut self.core);
    }

    pub(crate) fn write(
        &mut self,
        ram: &mut GuestRam<'_>,
        offset: RegOffset,
        width: AccessWidth,
        value: u64,
    ) {
        if width == AccessWidth::Dword {
            self.write_word(ram, offset.get(), AccessWidth::Word, value & 0xFFFF_FFFF);
            self.write_word(ram, offset.get() + 4, AccessWidth::Word, value >> 32);
            return;
        }
        self.write_word(ram, offset.get(), width, value);
    }

    fn write_word(&mut self, ram: &mut GuestRam<'_>, off: u64, width: AccessWidth, value: u64) {
        if off >= CONFIG_OFFSET {
            self.config_write((off - CONFIG_OFFSET) as usize, width, value);
            return;
        }
        if width != AccessWidth::Word {
            return;
        }
        let v = value as u32;
        match off {
            0x014 => self.host_features_sel = v,
            0x020 => match self
                .guest_features
                .get_mut(self.guest_features_sel as usize)
            {
                Some(word) => *word = v,
                None => self.guest_features_beyond |= v != 0,
            },
            0x024 => self.guest_features_sel = v,
            0x030 => self.core.queue_sel = v,
            0x038 => {
                if let Some(q) = self.selected() {
                    if let Err(fault) = self.queues[q].set_num(v as i32) {
                        self.core.error(fault);
                    }
                    if let Err(fault) = self.queues[q].map_rings(ram, self.core.ring_features()) {
                        self.core.error(fault);
                    }
                    self.proxy[q].num = v as u16;
                }
            }
            0x044 => self.write_queue_ready(ram, v),
            0x050 => self.queue_notify(ram, v),
            0x064 => self.core.isr &= !(v as u8),
            0x070 => self.write_status(ram, v as u8),
            0x0C0 => {
                if v == 1 {
                    self.reset_queue();
                }
            }
            0x080 | 0x084 | 0x090 | 0x094 | 0x0A0 | 0x0A4 => {
                if let Some(q) = self.selected() {
                    let half = usize::from(off & 4 != 0);
                    let proxy = &mut self.proxy[q];
                    match off & !4 {
                        0x080 => proxy.desc[half] = v,
                        0x090 => proxy.avail[half] = v,
                        _ => proxy.used[half] = v,
                    }
                }
            }
            _ => {}
        }
    }

    /// `QueueReady`: setting it hands the latched size and rings to the
    /// queue.
    ///
    /// A queue made ready once the driver has set `DRIVER_OK` has what it
    /// already holds taken at once, as at `DRIVER_OK`. After a queue reset
    /// it starts from nothing, as at initialisation (2.6.1.2); made ready
    /// again without one, it goes on from where it stopped, the driver
    /// having been forbidden to alter the buffers it had made available
    /// ("A driver MUST NOT alter virtqueue entries for exposed buffers").
    fn write_queue_ready(&mut self, ram: &mut GuestRam<'_>, v: u32) {
        let index = self.core.queue_sel;
        if v == 0 {
            self.enabled.set(index, false);
            return;
        }
        if let Some(q) = self.selected() {
            let proxy = self.proxy[q];
            if let Err(fault) = self.queues[q].set_num(i32::from(proxy.num)) {
                self.core.error(fault);
            }
            let (desc, avail, used) = (
                ProxyQueue::address(proxy.desc),
                ProxyQueue::address(proxy.avail),
                ProxyQueue::address(proxy.used),
            );
            if let Err(fault) =
                self.queues[q].set_rings(ram, desc, avail, used, self.core.ring_features())
            {
                self.core.error(fault);
            }
        }
        let was_ready = self.enabled.get(index);
        self.enabled.set(index, true);
        if !was_ready {
            self.queue_notify(ram, index);
        }
    }

    /// QEMU `virtio_queue_notify`: run the device for queue `index`.
    /// The index is `QueueNotify`'s whole 32 bits: without
    /// `VIRTIO_F_NOTIFICATION_DATA`, which is not offered, the driver
    /// writes "the 16-bit virtqueue index" (4.2.3.3), so a value past 16
    /// bits names no queue and runs nothing, where QEMU keeps its low 16.
    fn queue_notify(&mut self, ram: &mut GuestRam<'_>, index: u32) {
        let q = index as usize;
        if q >= QUEUES
            || !self.queues[q].has_descriptors()
            || !queue_usable(&self.enabled, &self.core, q)
        {
            return;
        }
        self.with_device(ram, |device, vdev| device.handle_output(vdev, q));
    }

    /// `Status`: a reset when the driver writes 0; else the features the
    /// driver accepted taken when it sets `FEATURES_OK`, unless the device
    /// does not offer them all, then QEMU `virtio_set_status`. Once the
    /// driver sets `DRIVER_OK`, the device takes what each queue already
    /// holds, as a notification of it would have it do.
    ///
    /// A write adds bits to `Status` and clears none, which the driver may
    /// not do (2.1.1). Of what it writes, `DEVICE_NEEDS_RESET` is not
    /// kept, being the device's to set for an error it cannot recover from
    /// (2.1), nor `DRIVER_OK` while `FEATURES_OK` does not hold (3.1.1: the
    /// driver sets it only after `FEATURES_OK` has held), so a device whose
    /// features were refused does not start. QEMU stores what is written.
    fn write_status(&mut self, ram: &mut GuestRam<'_>, status: u8) {
        if status == 0 {
            self.soft_reset();
            if !self.model.uses_qemu_rules() {
                self.clear_driver_features();
            }
            return;
        }
        // A bit, once set, stays until a reset: the driver "MUST NOT clear a
        // device status bit" (2.1.1), and the features FEATURES_OK stands
        // for are taken once.
        let mut status = (status & !STATUS_NEEDS_RESET) | self.core.status;
        if status & STATUS_FEATURES_OK != 0 && self.core.status & STATUS_FEATURES_OK == 0 {
            let [low, high, rest @ ..] = self.guest_features;
            let accepted = (u64::from(high) << 32) | u64::from(low);
            if accepted & !self.core.host_features != 0
                || rest.iter().any(|&w| w != 0)
                || self.guest_features_beyond
            {
                status &= !STATUS_FEATURES_OK;
            } else {
                self.set_features(ram, accepted);
            }
        }
        if status & STATUS_FEATURES_OK == 0 {
            status &= !STATUS_DRIVER_OK;
        }
        // Taking the features may have broken the device.
        let status = status | (self.core.status & STATUS_NEEDS_RESET);
        let was_ok = self.core.driver_ok();
        self.core.status = status;
        if !was_ok && self.core.driver_ok() {
            if self.model.uses_qemu_rules() {
                self.device.features_ok(&self.core);
            }
            // A device broken before DRIVER_OK says so now, as it would
            // have when it broke had DRIVER_OK been set (2.1.2).
            if status & STATUS_NEEDS_RESET != 0 {
                self.core.notify_config();
            }
            for q in 0..QUEUES {
                self.queue_notify(ram, q as u32);
            }
        }
    }

    /// QEMU `virtio_set_features_ex`: the driver's features, a subset of
    /// what the device offers, then the device's hook on them.
    fn set_features(&mut self, ram: &GuestRam<'_>, features: u64) {
        self.core.guest_features = features;
        if !self.model.uses_qemu_rules() {
            self.device.features_ok(&self.core);
        }
        if self.core.has_feature(VIRTIO_RING_F_EVENT_IDX) {
            let ring = self.core.ring_features();
            for i in 0..QUEUES {
                if let Err(fault) = self.queues[i].map_rings(ram, ring) {
                    self.core.error(fault);
                }
            }
        }
    }

    pub(crate) fn save<W: SnapWrite>(&self, w: &mut W) -> SnapResult<(), W::Error> {
        for q in &self.queues {
            q.save(w)?;
        }
        for p in &self.proxy {
            w.write_u16(p.num)?;
            for v in p.desc.iter().chain(&p.avail).chain(&p.used) {
                w.write_u32(*v)?;
            }
        }
        for word in &self.enabled.0 {
            w.write_u64(*word)?;
        }
        w.write_u8(self.core.status)?;
        w.write_u8(self.core.isr)?;
        w.write_u32(self.core.queue_sel)?;
        w.write_u64(self.core.guest_features)?;
        w.write_u32(self.core.generation)?;
        w.write_u8(self.core.broken.map_or(0, QueueFault::code))?;
        w.write_u32(self.host_features_sel)?;
        w.write_u32(self.guest_features_sel)?;
        for word in &self.guest_features {
            w.write_u32(*word)?;
        }
        w.write_bool(self.guest_features_beyond)?;
        w.write_bytes(&self.config)?;
        self.device.save(w)
    }

    pub(crate) fn restore<R: SnapRead>(&mut self, r: &mut R) -> SnapResult<(), R::Error> {
        for q in &mut self.queues {
            q.restore(r)?;
        }
        for p in &mut self.proxy {
            p.num = r.read_u16()?;
            for v in p.desc.iter_mut().chain(&mut p.avail).chain(&mut p.used) {
                *v = r.read_u32()?;
            }
        }
        for word in &mut self.enabled.0 {
            *word = r.read_u64()?;
        }
        self.core.status = r.read_u8()?;
        self.core.isr = r.read_u8()?;
        self.core.queue_sel = r.read_u32()?;
        let guest_features = r.read_u64()?;
        if guest_features & !self.core.host_features != 0 {
            return Err(SnapError::Rejected(ArmSnapshotFault::Virtio(
                VirtioSnapshotFault::VirtioDriverFeaturesDeviceDoesNotOffer,
            )));
        }
        self.core.guest_features = guest_features;
        self.core.generation = r.read_u32()?;
        self.core.broken = match r.read_u8()? {
            0 => None,
            code => Some(QueueFault::from_code(code).ok_or(SnapError::Rejected(
                ArmSnapshotFault::Virtio(VirtioSnapshotFault::VirtioDeviceBrokenUnknownFault),
            ))?),
        };
        // What `write_status` and `Core::error` hold of every status.
        let status = self.core.status;
        if status & STATUS_DRIVER_OK != 0 && status & STATUS_FEATURES_OK == 0 {
            return Err(SnapError::Rejected(ArmSnapshotFault::Virtio(
                VirtioSnapshotFault::VirtioDRIVEROKWithoutFEATURESOK,
            )));
        }
        if (status & STATUS_NEEDS_RESET != 0) != self.core.broken.is_some() {
            return Err(SnapError::Rejected(ArmSnapshotFault::Virtio(
                VirtioSnapshotFault::VirtioDEVICENEEDSRESETApartFromBrokenDevice,
            )));
        }
        self.host_features_sel = r.read_u32()?;
        self.guest_features_sel = r.read_u32()?;
        for word in &mut self.guest_features {
            *word = r.read_u32()?;
        }
        self.guest_features_beyond = r.read_bool()?;
        r.read_bytes(&mut self.config)?;
        self.device.restore(r)
    }
}
