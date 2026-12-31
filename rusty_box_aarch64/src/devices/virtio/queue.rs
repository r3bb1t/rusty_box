//! Split virtqueues, from the device's side, over guest RAM.
//!
//! Provenance (R7): the virtio 1.2 specification, section 2.7 ("Split
//! Virtqueues"), as QEMU `hw/virtio/virtio.c` implements it for a device
//! that offers `VIRTIO_RING_F_INDIRECT_DESC` and `VIRTIO_RING_F_EVENT_IDX`:
//! `virtio_queue_set_num`, `virtio_queue_set_rings` and
//! `virtio_init_region_cache` (the rings must lie in guest memory when the
//! driver enables the queue), `virtqueue_split_pop` with
//! `virtqueue_num_heads`, `virtqueue_get_head` and `virtqueue_map_desc` (the
//! checks a chain must pass, each a `virtio_error`), `virtqueue_unpop`,
//! `virtqueue_split_fill` and `virtqueue_split_flush`, and
//! `virtio_split_should_notify` with `vring_need_event`,
//! `virtio_queue_set_notification` (which the block device turns off while
//! it works through its queue, so it publishes its `avail_event` only once
//! it is done) and `virtqueue_detach_element`.
//!
//! A chain is walked again from guest memory each time the device reads or
//! writes it, where QEMU maps its buffers once when it takes it. The two
//! agree for every driver that keeps the specification's rule of not
//! changing descriptors it has made available until the device has used
//! them; they differ only when a driver has the device write over such
//! descriptors itself.
//!
//! Where it follows the specification over QEMU (README, "Where the
//! references differ"):
//!
//! - An indirect descriptor may end a chain of normal ones, not only head
//!   it (2.7.5.3.2: "The device MUST handle the case of zero or more normal
//!   chained descriptors followed by a single descriptor with
//!   flags&VIRTQ_DESC_F_INDIRECT"); QEMU's `virtqueue_split_pop` looks for
//!   one at the head only. Its `NEXT` is ignored, as at the head, and an
//!   indirect descriptor inside an indirect table, which 2.7.5.3.1 forbids
//!   the driver, breaks the device.
//! - A buffer of no bytes is a buffer, which section 2.7 does not forbid;
//!   QEMU's `virtqueue_map_desc` breaks the device for one.

use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite};

use crate::board::RAM_BASE;
use crate::bus::{PhysAddr, Writes};
use crate::snapshot::{
    ArmSnapshotFault, ChainCount, EncodedQueueSize, QueueCapacity, QueueSnapshotFault, SnapResult,
};

/// A rule the driver broke, each one of QEMU's `virtio_error` reports. The
/// device stops using its queues until it is reset (virtio 1.2 2.1.2,
/// `DEVICE_NEEDS_RESET`).
///
/// Closed (R5): the errors QEMU's split ring and transport raise for the
/// features these devices offer, the one nested indirect tables raise, and
/// the block device's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueFault {
    /// `QueueNum` larger than the device's queue ("queue size exceeds max
    /// size").
    QueueTooLarge,
    /// A ring the driver enabled lies outside guest memory ("Failed to map
    /// descriptor ring" and its used and available ring siblings).
    UnmappableRing,
    /// More chains taken than the queue holds ("Virtqueue size exceeded").
    SizeExceeded,
    /// An available-ring entry past the descriptor table ("Guest says index
    /// is available").
    BadHead,
    /// A chain taken from a queue whose rings were never mapped ("Region
    /// caches not initialized").
    NoRings,
    /// An indirect table of no entries or of a partial one ("Invalid size
    /// for indirect buffer table").
    BadIndirectSize,
    /// An indirect table outside guest memory ("Cannot map indirect
    /// buffer").
    UnmappableIndirect,
    /// An indirect descriptor inside an indirect table (2.7.5.3.1: "The
    /// driver MUST NOT set the VIRTQ_DESC_F_INDIRECT flag within an
    /// indirect descriptor").
    NestedIndirect,
    /// More than `VIRTQUEUE_MAX_SIZE` buffers in one chain ("too many write
    /// descriptors in indirect table").
    TooManyBuffers,
    /// A buffer outside guest memory ("bogus descriptor or out of
    /// resources").
    UnmappableBuffer,
    /// A device-readable buffer after a device-writable one ("Incorrect
    /// order for descriptors").
    OutOfOrder,
    /// A chain longer than its table ("Looped descriptor").
    Looped,
    /// A `next` past the end of the table ("Desc next is").
    BadNext,
    /// A block request with no device-readable or no device-writable buffer
    /// ("virtio-blk missing headers").
    BlockMissingHeaders,
    /// A block request whose readable buffers are shorter than its header
    /// ("virtio-blk request outhdr too short").
    BlockHeaderShort,
    /// A discard or write-zeroes request without a whole range
    /// ("virtio-blk discard/write_zeroes header too short").
    BlockRangeShort,
}

impl QueueFault {
    /// A snapshot's code for the fault, never 0.
    pub fn code(self) -> u8 {
        match self {
            Self::QueueTooLarge => 1,
            Self::UnmappableRing => 2,
            Self::SizeExceeded => 3,
            Self::BadHead => 4,
            Self::NoRings => 5,
            Self::BadIndirectSize => 6,
            Self::UnmappableIndirect => 7,
            Self::NestedIndirect => 8,
            Self::TooManyBuffers => 9,
            Self::UnmappableBuffer => 10,
            Self::OutOfOrder => 11,
            Self::Looped => 12,
            Self::BadNext => 13,
            Self::BlockMissingHeaders => 14,
            Self::BlockHeaderShort => 15,
            Self::BlockRangeShort => 16,
        }
    }

    pub fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::QueueTooLarge,
            2 => Self::UnmappableRing,
            3 => Self::SizeExceeded,
            4 => Self::BadHead,
            5 => Self::NoRings,
            6 => Self::BadIndirectSize,
            7 => Self::UnmappableIndirect,
            8 => Self::NestedIndirect,
            9 => Self::TooManyBuffers,
            10 => Self::UnmappableBuffer,
            11 => Self::OutOfOrder,
            12 => Self::Looped,
            13 => Self::BadNext,
            14 => Self::BlockMissingHeaders,
            15 => Self::BlockHeaderShort,
            16 => Self::BlockRangeShort,
            _ => return None,
        })
    }
}

/// Guest RAM, addressed by guest-physical address, as a device reaches it:
/// what the device writes is noted, for the processor to forget any code it
/// decoded there.
pub struct GuestRam<'a> {
    ram: &'a mut [u8],
    written: Writes,
}

impl<'a> GuestRam<'a> {
    pub fn new(ram: &'a mut [u8]) -> Self {
        Self {
            ram,
            written: Writes::NONE,
        }
    }

    /// The physical spans written or taken for in-place device writes.
    /// Account for them before the processor next fetches decoded code.
    pub fn written(&self) -> Writes {
        self.written
    }

    fn range(&self, addr: u64, len: u64) -> Option<core::ops::Range<usize>> {
        Self::range_in(addr, len, self.ram.len())
    }

    pub(crate) fn range_in(
        addr: u64,
        len: u64,
        capacity: usize,
    ) -> Option<core::ops::Range<usize>> {
        let start = usize::try_from(addr.checked_sub(RAM_BASE)?).ok()?;
        let end = start.checked_add(usize::try_from(len).ok()?)?;
        (end <= capacity).then_some(start..end)
    }

    /// Whether `len` bytes at `addr` are all guest RAM, the only memory the
    /// board's devices reach (QEMU's `dma_memory_map` also maps the flash
    /// banks and, through its bounce buffer, MMIO; see the README's "Where
    /// the references differ").
    pub fn contains(&self, addr: u64, len: u64) -> bool {
        self.range(addr, len).is_some()
    }

    /// The `len` bytes at `addr`, if they are all RAM.
    pub fn bytes(&self, addr: u64, len: u64) -> Option<&[u8]> {
        let range = self.range(addr, len)?;
        Some(&self.ram[range])
    }

    /// The `len` bytes at `addr` to store into, if they are all RAM: a
    /// buffer a device fills in place, as QEMU's block layer fills a request's
    /// mapped buffers.
    pub fn bytes_mut(&mut self, addr: u64, len: u64) -> Option<&mut [u8]> {
        let range = self.range(addr, len)?;
        self.written.add(PhysAddr::new(addr), len);
        Some(&mut self.ram[range])
    }

    /// `out.len()` bytes at `addr`, or `None` if they are not all RAM.
    pub fn read(&self, addr: u64, out: &mut [u8]) -> Option<()> {
        let range = self.range(addr, out.len() as u64)?;
        out.copy_from_slice(&self.ram[range]);
        Some(())
    }

    /// Store `data` at `addr`. Every store a device makes is into a range it
    /// checked lies in RAM when it mapped it (a ring when the queue was
    /// enabled, a buffer when its chain was taken), and guest RAM does not
    /// move, so a store always lands; a range that were not all RAM would
    /// not be written at all.
    pub fn store(&mut self, addr: u64, data: &[u8]) {
        if let Some(range) = self.range(addr, data.len() as u64) {
            self.ram[range].copy_from_slice(data);
            self.written.add(PhysAddr::new(addr), data.len() as u64);
        }
    }

    fn read_u16(&self, addr: u64) -> Option<u16> {
        let mut b = [0u8; 2];
        self.read(addr, &mut b)?;
        Some(u16::from_le_bytes(b))
    }
}

/// `VIRTQUEUE_MAX_SIZE`: the largest queue a driver may ask for, and the
/// most buffers one chain may map to.
pub const VIRTQUEUE_MAX_SIZE: u16 = 1024;

/// The size of every queue of the board's devices, which `QueueNumMax`
/// reads: 256 entries, whose descriptor table, 16 bytes an entry (virtio
/// 1.2 2.7), is one 4 KiB page, the translation granule every processor
/// here has (`ID_AA64MMFR0_EL1.TGran4`) and UEFI's page, the unit drivers
/// allocate a queue in; its available and used rings, 518 and 2054 bytes,
/// fit a second page together. A split queue's size is a power of two of
/// at most 32768 (2.7), which a page of descriptors is. The devices take
/// and complete every chain when the driver notifies them, so a queue
/// holds no request across the driver's next instruction and its depth
/// costs a device nothing: it bounds only what a driver makes available
/// between notifications and, for virtio-blk, a request's buffers
/// (`seg_max`).
pub const QUEUE_SIZE: u16 = 256;
const _: () = assert!(
    QUEUE_SIZE.is_power_of_two()
        && QUEUE_SIZE <= VIRTQUEUE_MAX_SIZE
        && DESC_SIZE * QUEUE_SIZE as u64 == 4096
        && (4 + 2 * QUEUE_SIZE as u64 + 2).next_multiple_of(4) + 4 + 8 * QUEUE_SIZE as u64 + 2
            <= 4096,
    "a page of descriptors, and the rings in a second page"
);

const DESC_SIZE: u64 = 16;
const VRING_DESC_F_NEXT: u16 = 1;
const VRING_DESC_F_WRITE: u16 = 2;
const VRING_DESC_F_INDIRECT: u16 = 4;
const VRING_AVAIL_F_NO_INTERRUPT: u16 = 1;
const VRING_USED_F_NO_NOTIFY: u16 = 1;

/// One descriptor as the driver wrote it.
#[derive(Debug, Clone, Copy)]
struct Descriptor {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

impl Descriptor {
    fn read(ram: &GuestRam<'_>, table: u64, index: u32) -> Option<Self> {
        let mut raw = [0u8; DESC_SIZE as usize];
        ram.read(table.checked_add(DESC_SIZE * u64::from(index))?, &mut raw)?;
        Some(Self {
            addr: u64::from_le_bytes([
                raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
            ]),
            len: u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]),
            flags: u16::from_le_bytes([raw[12], raw[13]]),
            next: u16::from_le_bytes([raw[14], raw[15]]),
        })
    }

    fn device_writes(&self) -> bool {
        self.flags & VRING_DESC_F_WRITE != 0
    }
}

/// The ring features a driver accepted, as the queue code consults them
/// (QEMU `virtio_vdev_has_feature`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RingFeatures {
    /// `VIRTIO_RING_F_EVENT_IDX`.
    pub event_idx: bool,
}

/// A descriptor table: where it is and how many entries it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Table {
    addr: u64,
    len: u32,
}

/// A descriptor chain the device took from the available ring: where its
/// descriptors are, for walking its buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chain {
    /// The head descriptor's index in the queue's table, which also
    /// identifies the chain in the used ring.
    pub head: u16,
    /// The queue's descriptor table.
    table: Table,
    /// The indirect table the chain's last descriptor in the queue's table
    /// refers to, if it ends in one.
    indirect: Option<Table>,
    /// How many device-readable and device-writable buffers it has (QEMU
    /// `out_num` and `in_num`), buffers of no bytes among them, which a walk
    /// of its buffers passes over.
    pub readable: u32,
    pub writable: u32,
    /// The total length of each (QEMU `iov_size` of `out_sg` and `in_sg`).
    pub readable_len: u64,
    pub writable_len: u64,
}

/// Where a walk of a chain has got to: the table it is in, the indirect
/// table it has yet to enter, the next entry, and how many entries of the
/// table it has read.
struct Walk {
    table: Table,
    pending_indirect: Option<Table>,
    next: Option<u32>,
    steps: u32,
}

impl Walk {
    /// The next buffer's descriptor, each table's entries bounded by its
    /// length; the descriptor naming the indirect table moves the walk to
    /// that table's first entry. A descriptor naming an indirect table where
    /// the chain has none left to enter, which [`Queue::pop`] refused, ends
    /// the walk. A buffer of no bytes is passed over: it holds nothing to
    /// read or write, and its address, which `Queue::pop` does not check,
    /// need not be in RAM.
    fn step(&mut self, ram: &GuestRam<'_>) -> Option<Descriptor> {
        loop {
            let index = self.next?;
            if self.steps == self.table.len {
                return None;
            }
            self.steps += 1;
            let desc = Descriptor::read(ram, self.table.addr, index)?;
            if desc.flags & VRING_DESC_F_INDIRECT != 0 {
                self.table = self.pending_indirect.take()?;
                self.next = Some(0);
                self.steps = 0;
                continue;
            }
            self.next = (desc.flags & VRING_DESC_F_NEXT != 0
                && u32::from(desc.next) < self.table.len)
                .then_some(u32::from(desc.next));
            if desc.len != 0 {
                return Some(desc);
            }
        }
    }
}

/// Guest memory one buffer's bytes cover, or part of them.
#[derive(Debug, Clone, Copy)]
struct Span {
    addr: u64,
    len: u64,
}

/// Temporary span storage sized for a validated descriptor chain.
pub(super) struct ZeroScratch([Span; VIRTQUEUE_MAX_SIZE as usize]);

impl ZeroScratch {
    pub(super) const fn new() -> Self {
        Self([Span { addr: 0, len: 0 }; VIRTQUEUE_MAX_SIZE as usize])
    }
}

/// Which of a chain's buffers a walk of spans covers: the device-readable
/// ones, which come first, or the device-writable ones after them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    /// Walked only by `Chain::read`, which the devices built with `alloc`
    /// call.
    #[cfg_attr(not(feature = "alloc"), allow(dead_code))]
    Readable,
    Writable,
}

/// A span, and how far into the bytes a walk of spans covers it starts.
#[derive(Debug, Clone, Copy)]
struct Placed {
    span: Span,
    at: u64,
}

/// A walk over one side of a chain, `left` bytes from an offset, a span per
/// buffer. Like `Buffers` it holds no borrow of guest memory between
/// steps, so a device can fill one span before it looks at the next.
///
/// Lengths are `u64`: a chain's buffers may hold more than a 32-bit host's
/// `usize` counts.
struct Spans {
    walk: Walk,
    side: Side,
    skip: u64,
    left: u64,
    /// How many bytes the spans so far held.
    done: u64,
}

impl Spans {
    /// The next span, or `None` past the last of its side, the bytes asked
    /// for, or a buffer whose bytes are not all RAM.
    fn next(&mut self, ram: &GuestRam<'_>) -> Option<Placed> {
        while self.left > 0 {
            let desc = self.walk.step(ram)?;
            match (self.side, desc.device_writes()) {
                (Side::Readable, false) | (Side::Writable, true) => {}
                // The readable buffers end where the writable ones begin.
                (Side::Readable, true) => return None,
                (Side::Writable, false) => continue,
            }
            let len = u64::from(desc.len);
            if self.skip >= len {
                self.skip -= len;
                continue;
            }
            let n = (len - self.skip).min(self.left);
            let addr = desc.addr.checked_add(self.skip)?;
            if !ram.contains(addr, n) {
                return None;
            }
            let placed = Placed {
                span: Span { addr, len: n },
                at: self.done,
            };
            self.skip = 0;
            self.left -= n;
            self.done += n;
            return Some(placed);
        }
        None
    }
}

/// One buffer of a chain, as the driver described it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Buffer {
    pub addr: u64,
    pub len: u32,
    pub device_writes: bool,
}

/// A walk over a chain's buffers in order. It holds no borrow of guest
/// memory between steps, so a device can fill one buffer before it looks at
/// the next.
pub struct Buffers {
    walk: Walk,
}

impl Buffers {
    /// The next buffer that has bytes, or `None` past the last.
    pub fn next_buffer(&mut self, ram: &GuestRam<'_>) -> Option<Buffer> {
        let desc = self.walk.step(ram)?;
        Some(Buffer {
            addr: desc.addr,
            len: desc.len,
            device_writes: desc.device_writes(),
        })
    }
}

impl Chain {
    fn walk(&self) -> Walk {
        Walk {
            table: self.table,
            pending_indirect: self.indirect,
            next: Some(u32::from(self.head)),
            steps: 0,
        }
    }

    /// Its buffers, one at a time.
    pub fn buffers(&self) -> Buffers {
        Buffers { walk: self.walk() }
    }

    /// The `side` buffers' bytes from `offset` in, `len` of them at most.
    fn spans(&self, side: Side, offset: u64, len: u64) -> Spans {
        Spans {
            walk: self.walk(),
            side,
            skip: offset,
            left: len,
            done: 0,
        }
    }

    /// QEMU `iov_to_buf` over the device-readable buffers: copy what lies
    /// `offset` bytes in into `out`, returning how many bytes there were.
    pub fn read(&self, ram: &GuestRam<'_>, offset: usize, out: &mut [u8]) -> usize {
        let mut spans = self.spans(Side::Readable, offset as u64, out.len() as u64);
        while let Some(placed) = spans.next(ram) {
            // Both are within `out`, whose length is a `usize`.
            let (at, n) = (placed.at as usize, placed.span.len as usize);
            if ram.read(placed.span.addr, &mut out[at..at + n]).is_none() {
                return at;
            }
        }
        spans.done as usize
    }

    /// Zero `len` bytes of the device-writable buffers starting `offset`
    /// bytes in, returning how many there were: [`Chain::write`] of zeros,
    /// with no buffer of them.
    ///
    /// Buffers may overlap, and zeroing a byte twice leaves what zeroing it
    /// once does, so the memory they cover is zeroed once: the cost is
    /// bounded by guest RAM, not by how often a chain names the same bytes.
    pub(super) fn zero(
        &self,
        ram: &mut GuestRam<'_>,
        offset: u64,
        len: u64,
        scratch: &mut ZeroScratch,
    ) -> Result<u64, QueueFault> {
        let mut count = 0;
        let mut walk = self.spans(Side::Writable, offset, len);
        while let Some(placed) = walk.next(ram) {
            let slot = scratch.0.get_mut(count).ok_or(QueueFault::TooManyBuffers)?;
            *slot = placed.span;
            count += 1;
        }
        let done = walk.done;
        let spans = &mut scratch.0[..count];
        spans.sort_unstable_by_key(|span| span.addr);
        let mut run: Option<Span> = None;
        for &span in spans.iter() {
            run = match run {
                // Each span lies in RAM, so neither end overflows.
                Some(r) if span.addr <= r.addr + r.len => Some(Span {
                    addr: r.addr,
                    len: (span.addr + span.len).max(r.addr + r.len) - r.addr,
                }),
                Some(r) => {
                    Self::fill_zero(ram, r);
                    Some(span)
                }
                None => Some(span),
            };
        }
        if let Some(r) = run {
            Self::fill_zero(ram, r);
        }
        Ok(done)
    }

    /// Zero a run of touching spans a walk of [`Spans`] found in RAM.
    /// Guest RAM is one range, so a run of ranges in it with no gap between
    /// them is in it too, and the run is always zeroed.
    fn fill_zero(ram: &mut GuestRam<'_>, run: Span) {
        if let Some(bytes) = ram.bytes_mut(run.addr, run.len) {
            bytes.fill(0);
        }
    }

    /// QEMU `iov_from_buf` over the device-writable buffers: store `data`
    /// starting `offset` bytes in, returning how many bytes fitted.
    pub fn write(&self, ram: &mut GuestRam<'_>, offset: usize, data: &[u8]) -> usize {
        let mut spans = self.spans(Side::Writable, offset as u64, data.len() as u64);
        while let Some(placed) = spans.next(ram) {
            // Both are within `data`, whose length is a `usize`.
            let (at, n) = (placed.at as usize, placed.span.len as usize);
            ram.store(placed.span.addr, &data[at..at + n]);
        }
        spans.done as usize
    }
}

/// One virtqueue's device-side state (QEMU `VirtQueue`).
#[derive(Debug, Clone, Copy)]
pub struct Queue {
    /// `vring.num_default`: the size the device gave the queue, which
    /// `QueueNumMax` reports and a driver may not exceed.
    num_default: u16,
    /// `vring.num`.
    num: u16,
    /// `vring.desc`, `vring.avail`, `vring.used`: the rings, as the driver
    /// last enabled the queue with.
    desc: u64,
    avail: u64,
    used: u64,
    /// The rings lie in guest memory (QEMU's region caches exist).
    mapped: bool,
    last_avail_idx: u16,
    /// The available index as the device last read it.
    shadow_avail_idx: u16,
    used_idx: u16,
    signalled_used: u16,
    signalled_used_valid: bool,
    /// Chains taken and not yet returned.
    inuse: u16,
    /// Whether the device wants the driver's notifications (QEMU
    /// `vq->notification`). Off only while a device works through the
    /// queue, so between guest accesses it is always on.
    notification: bool,
}

/// Saved device-side state of a split queue after all taken chains complete.
#[cfg(feature = "qemu-state")]
pub(crate) struct DrainedSplitQueue {
    pub entries: u16,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    pub last_avail_idx: u16,
}

#[cfg(feature = "qemu-state")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitQueueRestoreFault {
    Size,
    Addresses,
    AvailableIndex { guest: u16, device: u16 },
    InFlight { available: u16, used: u16 },
}

impl Queue {
    #[cfg(feature = "qemu-state")]
    pub(crate) fn capture_drained_split(
        &self,
        memory: &[u8],
    ) -> Result<DrainedSplitQueue, SplitQueueRestoreFault> {
        if self.inuse != 0 || self.used_idx != self.last_avail_idx {
            return Err(SplitQueueRestoreFault::InFlight {
                available: self.last_avail_idx,
                used: self.used_idx,
            });
        }
        if self.mapped {
            let index = |ring: u64| {
                let at = ring.checked_add(2)?;
                let range = GuestRam::range_in(at, 2, memory.len())?;
                Some(u16::from_le_bytes(memory[range].try_into().ok()?))
            };
            let avail = index(self.avail).ok_or(SplitQueueRestoreFault::Addresses)?;
            if avail.wrapping_sub(self.last_avail_idx) > self.num {
                return Err(SplitQueueRestoreFault::AvailableIndex {
                    guest: avail,
                    device: self.last_avail_idx,
                });
            }
            let used = index(self.used).ok_or(SplitQueueRestoreFault::Addresses)?;
            if used != self.used_idx {
                return Err(SplitQueueRestoreFault::InFlight {
                    available: self.last_avail_idx,
                    used,
                });
            }
        }
        Ok(DrainedSplitQueue {
            entries: self.num,
            desc: self.desc,
            avail: self.avail,
            used: self.used,
            last_avail_idx: self.last_avail_idx,
        })
    }

    /// A queue of `size` entries, as QEMU's `virtio_add_queue` makes it; a
    /// size of 0 is a queue the device does not have.
    pub const fn new(size: u16) -> Self {
        Self {
            num_default: size,
            num: size,
            desc: 0,
            avail: 0,
            used: 0,
            mapped: false,
            last_avail_idx: 0,
            shadow_avail_idx: 0,
            used_idx: 0,
            signalled_used: 0,
            signalled_used_valid: false,
            inuse: 0,
            notification: true,
        }
    }

    /// `QueueNumMax`.
    pub fn num_default(&self) -> u16 {
        self.num_default
    }

    /// QEMU `__virtio_queue_reset`.
    pub fn reset(&mut self) {
        *self = Self::new(self.num_default);
    }

    /// QEMU `virtio_queue_ready`: the driver has given the queue an
    /// available ring.
    #[cfg(feature = "alloc")]
    pub fn is_ready(&self) -> bool {
        self.avail != 0
    }

    /// The driver has given the queue a descriptor table, which QEMU's
    /// `virtio_queue_notify` requires before it runs the device.
    pub fn has_descriptors(&self) -> bool {
        self.desc != 0
    }

    /// QEMU `virtio_queue_set_num`: a size the queue cannot take is ignored,
    /// one larger than the device's is an error.
    pub fn set_num(&mut self, num: i32) -> Result<(), QueueFault> {
        if (num != 0) != (self.num != 0) || num > i32::from(VIRTQUEUE_MAX_SIZE) || num < 0 {
            return Ok(());
        }
        if num > i32::from(self.num_default) {
            return Err(QueueFault::QueueTooLarge);
        }
        self.num = num as u16;
        Ok(())
    }

    /// QEMU `virtio_queue_set_rings`.
    pub fn set_rings(
        &mut self,
        ram: &GuestRam<'_>,
        desc: u64,
        avail: u64,
        used: u64,
        features: RingFeatures,
    ) -> Result<(), QueueFault> {
        if self.num == 0 {
            return Ok(());
        }
        self.desc = desc;
        self.avail = avail;
        self.used = used;
        self.map_rings(ram, features)
    }

    /// QEMU `virtio_init_region_cache`: map the rings at their current size,
    /// or none while there is no descriptor table.
    pub fn map_rings(
        &mut self,
        ram: &GuestRam<'_>,
        features: RingFeatures,
    ) -> Result<(), QueueFault> {
        self.mapped = false;
        if self.desc == 0 {
            return Ok(());
        }
        let num = u64::from(self.num);
        let event = if features.event_idx { 2 } else { 0 };
        let mapped = ram.contains(self.desc, DESC_SIZE * num)
            && ram.contains(self.used, 4 + 8 * num + event)
            && ram.contains(self.avail, 4 + 2 * num + event);
        if !mapped {
            return Err(QueueFault::UnmappableRing);
        }
        self.mapped = true;
        Ok(())
    }

    /// Rebuild the DMA mappings and the two indices anchored in guest RAM.
    #[cfg(feature = "qemu-state")]
    pub(crate) fn restore_drained_split(
        &mut self,
        ram: &GuestRam<'_>,
        state: DrainedSplitQueue,
        features: RingFeatures,
    ) -> Result<(), SplitQueueRestoreFault> {
        if !state.entries.is_power_of_two() || state.entries > self.num_default {
            return Err(SplitQueueRestoreFault::Size);
        }
        let mut next = Self::new(self.num_default);
        next.num = state.entries;
        if state.desc == 0 {
            if state.avail != 0 || state.used != 0 || state.last_avail_idx != 0 {
                return Err(SplitQueueRestoreFault::Addresses);
            }
        } else {
            if state.desc % 16 != 0 || state.avail % 2 != 0 || state.used % 4 != 0 {
                return Err(SplitQueueRestoreFault::Addresses);
            }
            next.set_rings(ram, state.desc, state.avail, state.used, features)
                .map_err(|_| SplitQueueRestoreFault::Addresses)?;
            let avail = next.avail_u16(ram, 2);
            if avail.wrapping_sub(state.last_avail_idx) > state.entries {
                return Err(SplitQueueRestoreFault::AvailableIndex {
                    guest: avail,
                    device: state.last_avail_idx,
                });
            }
            let used = ram
                .read_u16(state.used + 2)
                .ok_or(SplitQueueRestoreFault::Addresses)?;
            if used != state.last_avail_idx {
                return Err(SplitQueueRestoreFault::InFlight {
                    available: state.last_avail_idx,
                    used,
                });
            }
            next.last_avail_idx = state.last_avail_idx;
            next.shadow_avail_idx = avail;
            next.used_idx = used;
        }
        *self = next;
        Ok(())
    }

    /// A 16-bit field of the available ring, 0 while it is not mapped.
    fn avail_u16(&self, ram: &GuestRam<'_>, offset: u64) -> u16 {
        if !self.mapped {
            return 0;
        }
        ram.read_u16(self.avail + offset).unwrap_or(0)
    }

    /// Store a 16-bit field of the used ring, if it is mapped.
    fn set_used_u16(&self, ram: &mut GuestRam<'_>, offset: u64, value: u16) {
        if self.mapped {
            ram.store(self.used + offset, &value.to_le_bytes());
        }
    }

    /// QEMU `vring_avail_idx`.
    fn read_avail_idx(&mut self, ram: &GuestRam<'_>) -> u16 {
        if !self.mapped {
            return 0;
        }
        self.shadow_avail_idx = self.avail_u16(ram, 2);
        self.shadow_avail_idx
    }

    /// How many chains the driver has made available that the device has not
    /// taken, the available index read afresh: how many successive pops find
    /// the queue not empty, since QEMU's `virtio_queue_split_empty` reads
    /// the index again whenever the device has caught up with the last
    /// read. An index further ahead than the queue holds is counted as it
    /// stands; QEMU's pop does not check it, and the chains past the queue's
    /// size fail as theirs do (`SizeExceeded`, `BadHead`).
    pub fn available(&mut self, ram: &GuestRam<'_>) -> u16 {
        if self.avail == 0 {
            return 0;
        }
        self.read_avail_idx(ram).wrapping_sub(self.last_avail_idx)
    }

    /// QEMU `virtio_queue_split_empty`.
    fn is_empty(&mut self, ram: &GuestRam<'_>) -> bool {
        if self.avail == 0 {
            return true;
        }
        if self.shadow_avail_idx != self.last_avail_idx {
            return false;
        }
        self.read_avail_idx(ram) == self.last_avail_idx
    }

    /// QEMU `virtqueue_split_pop`: take the next chain the driver made
    /// available, after checking every descriptor of it. The caller has
    /// checked that the device is not disabled.
    pub fn pop(
        &mut self,
        ram: &mut GuestRam<'_>,
        features: RingFeatures,
    ) -> Result<Option<Chain>, QueueFault> {
        if self.num == 0 || self.is_empty(ram) {
            return Ok(None);
        }
        if self.inuse >= self.num {
            return Err(QueueFault::SizeExceeded);
        }
        let head = self.avail_u16(ram, 4 + 2 * u64::from(self.last_avail_idx % self.num));
        self.last_avail_idx = self.last_avail_idx.wrapping_add(1);
        if head >= self.num {
            return Err(QueueFault::BadHead);
        }
        if features.event_idx {
            self.set_avail_event(ram, self.last_avail_idx);
        }
        if !self.mapped {
            return Err(QueueFault::NoRings);
        }

        let ring = Table {
            addr: self.desc,
            len: u32::from(self.num),
        };
        let mut table = ring;
        let mut indirect = None;
        let mut desc =
            Descriptor::read(ram, table.addr, u32::from(head)).ok_or(QueueFault::UnmappableRing)?;

        let max_buffers = u32::from(VIRTQUEUE_MAX_SIZE);
        let (mut readable, mut writable, mut entries) = (0u32, 0u32, 0u32);
        let (mut readable_len, mut writable_len) = (0u64, 0u64);
        loop {
            if desc.flags & VRING_DESC_F_INDIRECT != 0 {
                if indirect.is_some() {
                    return Err(QueueFault::NestedIndirect);
                }
                // An entry of the queue's table like any other.
                entries += 1;
                if entries > table.len {
                    return Err(QueueFault::Looped);
                }
                // Its WRITE and NEXT flags are ignored (2.7.5.3.2): the
                // chain goes on in the table, and ends there.
                if desc.len == 0 || u64::from(desc.len) % DESC_SIZE != 0 {
                    return Err(QueueFault::BadIndirectSize);
                }
                if !ram.contains(desc.addr, u64::from(desc.len)) {
                    return Err(QueueFault::UnmappableIndirect);
                }
                table = Table {
                    addr: desc.addr,
                    len: desc.len / DESC_SIZE as u32,
                };
                indirect = Some(table);
                entries = 0;
                desc =
                    Descriptor::read(ram, table.addr, 0).ok_or(QueueFault::UnmappableIndirect)?;
                continue;
            }
            if desc.device_writes() {
                Self::map_buffer(ram, &desc, readable + writable, max_buffers)?;
                writable += 1;
                writable_len += u64::from(desc.len);
            } else {
                if writable != 0 {
                    return Err(QueueFault::OutOfOrder);
                }
                Self::map_buffer(ram, &desc, readable, max_buffers)?;
                readable += 1;
                readable_len += u64::from(desc.len);
            }
            // After the buffer is mapped, as QEMU's `virtqueue_split_pop`
            // counts `elem_entries`.
            entries += 1;
            if entries > table.len {
                return Err(QueueFault::Looped);
            }
            if desc.flags & VRING_DESC_F_NEXT == 0 {
                break;
            }
            if u32::from(desc.next) >= table.len {
                return Err(QueueFault::BadNext);
            }
            desc = Descriptor::read(ram, table.addr, u32::from(desc.next))
                .ok_or(QueueFault::UnmappableBuffer)?;
        }
        self.inuse += 1;
        Ok(Some(Chain {
            head,
            table: ring,
            indirect,
            readable,
            writable,
            readable_len,
            writable_len,
        }))
    }

    /// QEMU `vring_set_avail_event`: tell the driver where the device has
    /// got to, unless it has turned notifications off.
    fn set_avail_event(&self, ram: &mut GuestRam<'_>, idx: u16) {
        if self.notification {
            // used->ring[num].
            self.set_used_u16(ram, 4 + 8 * u64::from(self.num), idx);
        }
    }

    /// QEMU `virtio_queue_set_notification` for a split ring: with event
    /// indices, publish the available index just read (once notifications
    /// are on again); without, set or clear `VRING_USED_F_NO_NOTIFY`.
    pub fn set_notification(
        &mut self,
        ram: &mut GuestRam<'_>,
        features: RingFeatures,
        enable: bool,
    ) {
        self.notification = enable;
        if self.desc == 0 {
            return;
        }
        if features.event_idx {
            let idx = self.read_avail_idx(ram);
            self.set_avail_event(ram, idx);
        } else if self.mapped {
            let flags = ram.read_u16(self.used).unwrap_or(0);
            let flags = if enable {
                flags & !VRING_USED_F_NO_NOTIFY
            } else {
                flags | VRING_USED_F_NO_NOTIFY
            };
            self.set_used_u16(ram, 0, flags);
        }
    }

    /// QEMU `virtqueue_detach_element`: forget a chain taken from the queue
    /// without returning it.
    pub fn detach(&mut self) {
        self.inuse = self.inuse.wrapping_sub(1);
    }

    /// QEMU `virtqueue_map_desc` for one buffer, `mapped` buffers already
    /// mapped of at most `limit`. A buffer of no bytes maps nothing, so it
    /// may be anywhere.
    fn map_buffer(
        ram: &GuestRam<'_>,
        desc: &Descriptor,
        mapped: u32,
        limit: u32,
    ) -> Result<(), QueueFault> {
        if mapped == limit {
            return Err(QueueFault::TooManyBuffers);
        }
        if desc.len != 0 && !ram.contains(desc.addr, u64::from(desc.len)) {
            return Err(QueueFault::UnmappableBuffer);
        }
        Ok(())
    }

    /// QEMU `virtqueue_unpop`: put the chain taken last back, for the next
    /// `pop` to take again.
    pub fn unpop(&mut self) {
        self.last_avail_idx = self.last_avail_idx.wrapping_sub(1);
        self.inuse = self.inuse.wrapping_sub(1);
    }

    /// QEMU `virtqueue_push` (`virtqueue_split_fill` and
    /// `virtqueue_split_flush` of one chain): hand `head` back with `len`
    /// bytes of it written. A disabled device writes nothing.
    pub fn push(&mut self, ram: &mut GuestRam<'_>, head: u16, len: u32, disabled: bool) {
        if !disabled && self.used != 0 && self.mapped {
            let slot = u64::from(self.used_idx % self.num);
            let mut elem = [0u8; 8];
            elem[..4].copy_from_slice(&u32::from(head).to_le_bytes());
            elem[4..].copy_from_slice(&len.to_le_bytes());
            ram.store(self.used + 4 + 8 * slot, &elem);
        }
        if disabled {
            self.inuse = self.inuse.wrapping_sub(1);
            return;
        }
        if self.used == 0 {
            return;
        }
        let old = self.used_idx;
        let new = old.wrapping_add(1);
        self.set_used_u16(ram, 2, new);
        self.used_idx = new;
        self.inuse = self.inuse.wrapping_sub(1);
        if i32::from(new.wrapping_sub(self.signalled_used) as i16)
            < i32::from(new.wrapping_sub(old))
        {
            self.signalled_used_valid = false;
        }
    }

    /// QEMU `virtio_split_should_notify`: whether the driver wants an
    /// interrupt for what the device has used.
    pub fn should_notify(
        &mut self,
        ram: &GuestRam<'_>,
        features: RingFeatures,
        disabled: bool,
    ) -> bool {
        if disabled {
            return false;
        }
        if !features.event_idx {
            return self.avail_u16(ram, 0) & VRING_AVAIL_F_NO_INTERRUPT == 0;
        }
        let valid = self.signalled_used_valid;
        self.signalled_used_valid = true;
        let old = self.signalled_used;
        let new = self.used_idx;
        self.signalled_used = new;
        // vring_get_used_event: avail->ring[num].
        let used_event = self.avail_u16(ram, 4 + 2 * u64::from(self.num));
        !valid || vring_need_event(used_event, new, old)
    }

    pub fn save<W: SnapWrite>(&self, w: &mut W) -> SnapResult<(), W::Error> {
        w.write_u16(self.num)?;
        w.write_u64(self.desc)?;
        w.write_u64(self.avail)?;
        w.write_u64(self.used)?;
        w.write_bool(self.mapped)?;
        for v in [
            self.last_avail_idx,
            self.shadow_avail_idx,
            self.used_idx,
            self.signalled_used,
            self.inuse,
        ] {
            w.write_u16(v)?;
        }
        w.write_bool(self.signalled_used_valid)
            .map_err(rusty_box_core::snap::SnapError::from)
    }

    pub fn restore<R: SnapRead>(&mut self, r: &mut R) -> SnapResult<(), R::Error> {
        let capacity = EncodedQueueSize::from_wire(r.read_u16()?)
            .validate(QueueCapacity::from_device(self.num_default))
            .map_err(|source| SnapError::Rejected(ArmSnapshotFault::Queue(source)))?;
        // Preserve the live queue if any field or the stream itself is invalid.
        let mut restored = *self;
        restored.num = capacity.entries();
        restored.desc = r.read_u64()?;
        restored.avail = r.read_u64()?;
        restored.used = r.read_u64()?;
        restored.mapped = r.read_bool()?;
        restored.last_avail_idx = r.read_u16()?;
        restored.shadow_avail_idx = r.read_u16()?;
        restored.used_idx = r.read_u16()?;
        restored.signalled_used = r.read_u16()?;
        let in_use = ChainCount::from_wire(r.read_u16()?);
        if in_use.chains() > capacity.entries() {
            return Err(SnapError::Rejected(ArmSnapshotFault::Queue(
                QueueSnapshotFault::TooManyChains { in_use, capacity },
            )));
        }
        restored.inuse = in_use.chains();
        restored.signalled_used_valid = r.read_bool()?;
        *self = restored;
        Ok(())
    }
}

/// `vring_need_event` (Linux `include/uapi/linux/virtio_ring.h`): whether
/// moving the used index from `old` to `new` passed `event_idx`.
fn vring_need_event(event_idx: u16, new: u16, old: u16) -> bool {
    new.wrapping_sub(event_idx).wrapping_sub(1) < new.wrapping_sub(old)
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[cfg(feature = "qemu-state")]
    #[test]
    fn drained_split_restore_keeps_wrapping_available_heads() {
        let mut bytes = [0; 0x300];
        bytes[0x202..0x204].copy_from_slice(&u16::MAX.to_le_bytes());
        let mut memory = GuestRam::new(&mut bytes);
        let mut queue = Queue::new(8);
        let state = || DrainedSplitQueue {
            entries: 8,
            desc: RAM_BASE,
            avail: RAM_BASE + 0x100,
            used: RAM_BASE + 0x200,
            last_avail_idx: u16::MAX,
        };
        let ring = RingFeatures { event_idx: false };
        queue.restore_drained_split(&memory, state(), ring).unwrap();
        assert_eq!(queue.shadow_avail_idx.wrapping_sub(queue.last_avail_idx), 1);
        assert_eq!(queue.used_idx, u16::MAX);

        memory.store(RAM_BASE + 0x102, &8_u16.to_le_bytes());
        assert_eq!(
            queue.restore_drained_split(&memory, state(), ring),
            Err(SplitQueueRestoreFault::AvailableIndex {
                guest: 8,
                device: u16::MAX
            })
        );
        assert_eq!(queue.shadow_avail_idx, 0);
    }

    #[test]
    fn rejected_restore_does_not_change_live_queue() {
        let mut live = Queue::new(8);
        let mut invalid = Queue::new(4);
        invalid.desc = 0x1000;
        invalid.inuse = 5;
        let mut before = std::vec::Vec::new();
        live.save(&mut before).unwrap();
        let mut image = std::vec::Vec::new();
        invalid.save(&mut image).unwrap();

        assert!(matches!(
            live.restore(&mut image.as_slice()),
            Err(SnapError::Rejected(ArmSnapshotFault::Queue(
                QueueSnapshotFault::TooManyChains { in_use, capacity }
            ))) if in_use.chains() == 5 && capacity.entries() == 4
        ));

        let mut after = std::vec::Vec::new();
        live.save(&mut after).unwrap();
        assert_eq!(before, after);
    }
}
