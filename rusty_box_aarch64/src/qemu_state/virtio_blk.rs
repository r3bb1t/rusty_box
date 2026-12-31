//! QEMU 11.2 `virtio-blk` v2 on the modern Arm `virt` MMIO transport.
//! The checkpoint profile uses a single little-endian split queue and
//! drains its block requests before saving.

use core::fmt;

use rusty_box_bximage::disk::{GuestCapacity, SectorCount};
use rusty_box_core::snap::qemu::{
    DeviceSection, DeviceSubsection, FramingFault, MigrationSectionVersion, SectionReader,
};
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite};

use crate::bus::{AccessWidth, BusFault, PhysAddr, RegOffset, read_by_words, write_by_words};
pub use crate::devices::virtio::block::{BlockSerial, BlockSerialFault};
use crate::devices::virtio::queue::DrainedSplitQueue;
pub use crate::devices::virtio::queue::{GuestRam, SplitQueueRestoreFault};
use crate::devices::virtio::{BlockTransportRestore, Transport};
use crate::identity::VirtioVendorId;
use crate::snapshot::QueueCapacity;
use crate::{Access, Disk};

pub(super) const BLOCK: &[u8] = b"virtio-mmio@000000000a003e00/virtio-blk";
const FEATURES64: &[u8] = b"virtio/64bit_features";
const VIRTQUEUES: &[u8] = b"virtio/virtqueues";
const EXTRA: &[u8] = b"virtio/extra_state";
const MMIO: &[u8] = b"virtio_mmio";
const MMIO_STATE: &[u8] = b"virtio_mmio/state";
const STARTED: &[u8] = b"virtio/started";
const CONFIG_BYTES: usize = 60;
const PROFILE_CONFIG_BYTES: usize = 36;
const WIRE_QUEUES: usize = 1024;
const VERSION_1: u64 = 1 << 32;
const PACKED: u64 = 1 << 34;
// virtio-blk-device with fua, config-wce, discard and write-zeroes disabled.
const HOST_FEATURES: u64 = 0x0000_0101_3000_0654;
const CONFIG_START: u64 = 0x100;
const SHM_BASE_LOW: u64 = 0x0B8;
const SHM_BASE_HIGH: u64 = 0x0BC;
const QUEUE_RESET: u64 = 0x0C0;

type BlockResult<T, E> = Result<T, SnapError<ArmVirtioBlockFault, E>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmVirtioBlockFault {
    Framing(FramingFault),
    Section(DeviceSection),
    Subsection(DeviceSubsection),
    MissingSubsection(&'static [u8]),
    LegacyPageShift(u32),
    ConfigLength(u32),
    QueueCount(u32),
    QueueSelect(u16),
    FeatureSelectors {
        device: u32,
        driver: u32,
    },
    QueueSize(u32),
    QueueTopology(QueueCapacity),
    QueueAlignment(u32),
    QueueAddresses,
    InactiveQueue(usize),
    PendingBlockRequest(u8),
    DriverStatus(u8),
    InterruptStatus(u8),
    FeatureState(u64),
    HostFeatures(BlockFeatures),
    DiskCapacity {
        expected: SectorCount,
        found: SectorCount,
    },
    DiskAccess(Access),
    DiskGeometry(BlockGeometry),
    QueueState(SplitQueueRestoreFault),
}

impl fmt::Display for ArmVirtioBlockFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU Arm virtio-blk state: {self:?}")
    }
}

impl core::error::Error for ArmVirtioBlockFault {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Framing(source) => Some(source),
            _ => None,
        }
    }
}

/// Device-side state of the split ring. The used and shadow available
/// indices are rebuilt from the queue's guest RAM on restore.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedSplitQueue {
    pub capacity: QueueCapacity,
    pub descriptor_address: PhysAddr,
    pub available_address: PhysAddr,
    pub used_address: PhysAddr,
    pub last_available: AvailableRingIndex,
}

/// A split virtqueue's wrapping available index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvailableRingIndex(u16);

impl AvailableRingIndex {
    pub const fn index(self) -> u16 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockFeatures(u64);

impl BlockFeatures {
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u64 {
        self.0
    }
}

/// Disk geometry advertised by the selected QEMU machine configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockGeometry {
    pub cylinders: u16,
    pub heads: u8,
    pub sectors_per_track: u8,
}

/// Configured properties outside the VMState body. The configured queue has
/// 256 entries in this profile, regardless of the ring size the guest chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockProfile {
    pub host_features: BlockFeatures,
    pub queue_capacity: QueueCapacity,
    pub disk_capacity: GuestCapacity,
    pub geometry: BlockGeometry,
    pub serial: BlockSerial,
}

impl BlockProfile {
    pub(super) fn validate(
        self,
        disk_sectors: SectorCount,
        access: Access,
    ) -> Result<(), ArmVirtioBlockFault> {
        if self.host_features.bits() != HOST_FEATURES {
            return Err(ArmVirtioBlockFault::HostFeatures(self.host_features));
        }
        let expected = QueueCapacity::from_device(crate::devices::virtio::block::QUEUE_SIZE);
        if self.queue_capacity != expected {
            return Err(ArmVirtioBlockFault::QueueTopology(self.queue_capacity));
        }
        let expected = self.disk_capacity.sectors();
        if expected != disk_sectors {
            return Err(ArmVirtioBlockFault::DiskCapacity {
                expected,
                found: disk_sectors,
            });
        }
        if access != Access::ReadWrite {
            return Err(ArmVirtioBlockFault::DiskAccess(access));
        }
        let geometry = self.geometry;
        if geometry.cylinders == 0 || geometry.heads == 0 || geometry.sectors_per_track == 0 {
            return Err(ArmVirtioBlockFault::DiskGeometry(geometry));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockInterruptStatus(u8);

impl BlockInterruptStatus {
    pub const fn bits(self) -> u8 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MmioQueue {
    entries: u16,
    ready: bool,
    descriptor_address: u64,
    available_address: u64,
    used_address: u64,
}

impl MmioQueue {
    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> BlockResult<Self, R::Error> {
        Ok(Self {
            entries: source.read_be_u16()?,
            ready: source.read_bool()?,
            descriptor_address: read_words_as_address(source)?,
            available_address: read_words_as_address(source)?,
            used_address: read_words_as_address(source)?,
        })
    }

    fn write<W: SnapWrite>(&self, dest: &mut W) -> BlockResult<(), W::Error> {
        dest.write_bytes(&self.entries.to_be_bytes())?;
        dest.write_bool(self.ready)?;
        for address in [
            self.descriptor_address,
            self.available_address,
            self.used_address,
        ] {
            dest.write_bytes(&(address as u32).to_be_bytes())?;
            dest.write_bytes(&((address >> 32) as u32).to_be_bytes())?;
        }
        Ok(())
    }
}

/// Quiescent version 2 state on one modern virtio-mmio block transport.
/// Queue latches and the activated ring have separate representations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArmVirtioBlockSection {
    host_features_select: u32,
    guest_features_select: u32,
    driver_features: u64,
    negotiated_features: u64,
    status: u8,
    interrupt_status: u8,
    queue_select: u16,
    config_len: usize,
    config: [u8; CONFIG_BYTES],
    ring_alignment: u32,
    ring: SavedSplitQueue,
    latch: MmioQueue,
    started: bool,
}

impl ArmVirtioBlockSection {
    pub fn read<R: SnapRead>(
        section: &DeviceSection,
        src: &mut SectionReader<R>,
    ) -> BlockResult<Self, R::Error> {
        if section.name().as_bytes() != BLOCK
            || section.version().wire() != 2
            || section.instance().wire() != 0
        {
            return Err(SnapError::Rejected(ArmVirtioBlockFault::Section(*section)));
        }
        let host_features_select = src.read_be_u32()?;
        let guest_features_select = src.read_be_u32()?;
        if host_features_select > 1 || guest_features_select > 1 {
            return Err(SnapError::Rejected(ArmVirtioBlockFault::FeatureSelectors {
                device: host_features_select,
                driver: guest_features_select,
            }));
        }
        let shift = src.read_be_u32()?;
        if shift != 0 {
            return Err(SnapError::Rejected(ArmVirtioBlockFault::LegacyPageShift(
                shift,
            )));
        }
        let status = src.read_u8()?;
        let interrupt_status = src.read_u8()?;
        if interrupt_status & !3 != 0 {
            return Err(SnapError::Rejected(ArmVirtioBlockFault::InterruptStatus(
                interrupt_status,
            )));
        }
        let queue_select = src.read_be_u16()?;
        if usize::from(queue_select) >= WIRE_QUEUES {
            return Err(SnapError::Rejected(ArmVirtioBlockFault::QueueSelect(
                queue_select,
            )));
        }
        let features_lo = src.read_be_u32()?;
        let config_len = src.read_be_u32()?;
        if !(8..=CONFIG_BYTES as u32).contains(&config_len) {
            return Err(SnapError::Rejected(ArmVirtioBlockFault::ConfigLength(
                config_len,
            )));
        }
        let config_len = config_len as usize;
        let mut config = [0; CONFIG_BYTES];
        src.read_bytes(&mut config[..config_len])?;
        let queues = src.read_be_u32()?;
        if queues != 1 {
            return Err(SnapError::Rejected(ArmVirtioBlockFault::QueueCount(queues)));
        }
        let entries = src.read_be_u32()?;
        if !entries.is_power_of_two()
            || entries > u32::from(crate::devices::virtio::block::QUEUE_SIZE)
        {
            return Err(SnapError::Rejected(ArmVirtioBlockFault::QueueSize(entries)));
        }
        let ring_alignment = src.read_be_u32()?;
        if ring_alignment != 4096 {
            return Err(SnapError::Rejected(ArmVirtioBlockFault::QueueAlignment(
                ring_alignment,
            )));
        }
        let descriptor_address = src.read_be_u64()?;
        let last_available = src.read_be_u16()?;
        let request = src.read_u8()?;
        if request != 0 {
            return Err(SnapError::Rejected(
                ArmVirtioBlockFault::PendingBlockRequest(request),
            ));
        }

        require(src, b"virtio", FEATURES64)?;
        let negotiated_features = src.read_be_u64()?;
        if negotiated_features as u32 != features_lo || negotiated_features & PACKED != 0 {
            return Err(SnapError::Rejected(ArmVirtioBlockFault::FeatureState(
                negotiated_features,
            )));
        }
        require(src, b"virtio", VIRTQUEUES)?;
        let available_address = src.read_be_u64()?;
        let used_address = src.read_be_u64()?;
        for index in 1..WIRE_QUEUES {
            if src.read_be_u64()? | src.read_be_u64()? != 0 {
                return Err(SnapError::Rejected(ArmVirtioBlockFault::InactiveQueue(
                    index,
                )));
            }
        }
        require(src, b"virtio", EXTRA)?;
        require(src, MMIO, MMIO_STATE)?;
        let driver_features = read_words_as_address(src)?;
        let latch = MmioQueue::read(src)?;
        for index in 1..WIRE_QUEUES {
            if MmioQueue::read(src)? != MmioQueue::default() {
                return Err(SnapError::Rejected(ArmVirtioBlockFault::InactiveQueue(
                    index,
                )));
            }
        }
        let mut started = false;
        if let Some(subsection) = read_subsection(src, b"virtio")? {
            check(subsection, STARTED)?;
            started = src.read_bool()?;
            if !started {
                return Err(SnapError::Rejected(ArmVirtioBlockFault::Subsection(
                    subsection,
                )));
            }
            if let Some(extra) = read_subsection(src, b"virtio")? {
                return Err(SnapError::Rejected(ArmVirtioBlockFault::Subsection(extra)));
            }
        }
        let ring = SavedSplitQueue {
            capacity: QueueCapacity::from_device(entries as u16),
            descriptor_address: PhysAddr::new(descriptor_address),
            available_address: PhysAddr::new(available_address),
            used_address: PhysAddr::new(used_address),
            last_available: AvailableRingIndex(last_available),
        };
        if status & !0x0F != 0 || (status & 4 != 0) != started || (started && status != 0x0F) {
            return Err(SnapError::Rejected(ArmVirtioBlockFault::DriverStatus(
                status,
            )));
        }
        if (status & 8 == 0 && negotiated_features != 0)
            || (status & 8 != 0 && negotiated_features & VERSION_1 == 0)
        {
            return Err(SnapError::Rejected(ArmVirtioBlockFault::FeatureState(
                negotiated_features,
            )));
        }
        if (descriptor_address == 0
            && (available_address != 0 || used_address != 0 || last_available != 0))
            || (latch.ready
                && (descriptor_address == 0 || available_address == 0 || used_address == 0))
        {
            return Err(SnapError::Rejected(ArmVirtioBlockFault::QueueAddresses));
        }
        Ok(Self {
            host_features_select,
            guest_features_select,
            driver_features,
            negotiated_features,
            status,
            interrupt_status,
            queue_select,
            config_len,
            config,
            ring_alignment,
            ring,
            latch,
            started,
        })
    }

    pub const fn queue(&self) -> SavedSplitQueue {
        self.ring
    }

    pub const fn interrupt_status(&self) -> BlockInterruptStatus {
        BlockInterruptStatus(self.interrupt_status)
    }

    pub const fn negotiated_features(&self) -> BlockFeatures {
        BlockFeatures(self.negotiated_features)
    }

    pub(super) fn validate_profile(
        &self,
        profile: BlockProfile,
    ) -> Result<(), ArmVirtioBlockFault> {
        if self.negotiated_features & !profile.host_features.bits() != 0 {
            return Err(ArmVirtioBlockFault::FeatureState(self.negotiated_features));
        }
        if self.config_len != PROFILE_CONFIG_BYTES {
            return Err(ArmVirtioBlockFault::ConfigLength(self.config_len as u32));
        }
        Ok(())
    }

    /// Activate the matched single-queue block profile over its selected disk
    /// generation. DeviceFeatures come from the matching machine configuration;
    /// the migration stream carries the negotiated and latched bits.
    pub fn restore(
        &self,
        disk: Disk,
        guest_ram: &GuestRam<'_>,
        profile: BlockProfile,
    ) -> Result<QemuVirtioBlock, ArmVirtioBlockFault> {
        profile.validate(SectorCount::new(disk.sectors()), disk.access())?;
        self.validate_profile(profile)?;
        let transport = Transport::restore_drained_block(
            disk,
            guest_ram,
            BlockTransportRestore {
                slot: 31,
                ring: DrainedSplitQueue {
                    entries: self.ring.capacity.entries(),
                    desc: self.ring.descriptor_address.get(),
                    avail: self.ring.available_address.get(),
                    used: self.ring.used_address.get(),
                    last_avail_idx: self.ring.last_available.index(),
                },
                latched_entries: self.latch.entries,
                latched_desc: self.latch.descriptor_address,
                latched_avail: self.latch.available_address,
                latched_used: self.latch.used_address,
                queue_ready: self.latch.ready,
                queue_sel: u32::from(self.queue_select),
                host_features_sel: self.host_features_select,
                guest_features_sel: self.guest_features_select,
                host_features: profile.host_features.bits(),
                guest_features: self.negotiated_features,
                latched_features: self.driver_features,
                status: self.status,
                isr: self.interrupt_status,
            },
            profile.serial,
        )
        .map_err(ArmVirtioBlockFault::QueueState)?;
        Ok(QemuVirtioBlock {
            transport,
            geometry: profile.geometry,
            config: self.config,
        })
    }

    pub fn write_body<W: SnapWrite>(&self, dest: &mut W) -> BlockResult<(), W::Error> {
        for word in [self.host_features_select, self.guest_features_select, 0] {
            dest.write_bytes(&word.to_be_bytes())?;
        }
        dest.write_u8(self.status)?;
        dest.write_u8(self.interrupt_status)?;
        dest.write_bytes(&self.queue_select.to_be_bytes())?;
        dest.write_bytes(&(self.negotiated_features as u32).to_be_bytes())?;
        dest.write_bytes(&(self.config_len as u32).to_be_bytes())?;
        dest.write_bytes(&self.config[..self.config_len])?;
        dest.write_bytes(&1_u32.to_be_bytes())?;
        dest.write_bytes(&u32::from(self.ring.capacity.entries()).to_be_bytes())?;
        dest.write_bytes(&self.ring_alignment.to_be_bytes())?;
        dest.write_bytes(&self.ring.descriptor_address.get().to_be_bytes())?;
        dest.write_bytes(&self.ring.last_available.index().to_be_bytes())?;
        dest.write_u8(0)?;
        write_subsection(dest, FEATURES64)?;
        dest.write_bytes(&self.negotiated_features.to_be_bytes())?;
        write_subsection(dest, VIRTQUEUES)?;
        dest.write_bytes(&self.ring.available_address.get().to_be_bytes())?;
        dest.write_bytes(&self.ring.used_address.get().to_be_bytes())?;
        for _ in 1..WIRE_QUEUES {
            dest.write_bytes(&[0; 16])?;
        }
        write_subsection(dest, EXTRA)?;
        write_subsection(dest, MMIO_STATE)?;
        dest.write_bytes(&(self.driver_features as u32).to_be_bytes())?;
        dest.write_bytes(&((self.driver_features >> 32) as u32).to_be_bytes())?;
        self.latch.write(dest)?;
        for _ in 1..WIRE_QUEUES {
            dest.write_bytes(&[0; 27])?;
        }
        if self.started {
            write_subsection(dest, STARTED)?;
            dest.write_bool(true)?;
        }
        Ok(())
    }
}

/// A matched modern block transport using the native split queue and disk
/// service. The ordinary board retains its own vendor and device features.
pub struct QemuVirtioBlock {
    transport: Transport,
    geometry: BlockGeometry,
    config: [u8; CONFIG_BYTES],
}

impl QemuVirtioBlock {
    pub(super) fn disk_mut(&mut self) -> Option<&mut Disk> {
        self.transport.block_disk_mut()
    }

    pub(super) fn reset(&mut self) {
        self.transport.reset();
    }

    pub(super) fn capture(
        &self,
        memory: &[u8],
    ) -> Result<ArmVirtioBlockSection, ArmVirtioBlockFault> {
        let state = self
            .transport
            .capture_drained_block(memory)
            .map_err(ArmVirtioBlockFault::QueueState)?;
        let status = state.status;
        let started = status & 4 != 0;
        if status & !0x0F != 0 || (started && status != 0x0F) {
            return Err(ArmVirtioBlockFault::DriverStatus(status));
        }
        let queue_select = u16::try_from(state.queue_sel)
            .map_err(|_| ArmVirtioBlockFault::QueueSelect(u16::MAX))?;
        let ring = state.ring;
        Ok(ArmVirtioBlockSection {
            host_features_select: state.host_features_sel,
            guest_features_select: state.guest_features_sel,
            driver_features: state.latched_features,
            negotiated_features: state.guest_features,
            status,
            interrupt_status: state.isr,
            queue_select,
            config_len: PROFILE_CONFIG_BYTES,
            config: self.config,
            ring_alignment: 4096,
            ring: SavedSplitQueue {
                capacity: QueueCapacity::from_device(ring.entries),
                descriptor_address: PhysAddr::new(ring.desc),
                available_address: PhysAddr::new(ring.avail),
                used_address: PhysAddr::new(ring.used),
                last_available: AvailableRingIndex(ring.last_avail_idx),
            },
            latch: MmioQueue {
                entries: state.latched_entries,
                ready: state.queue_ready,
                descriptor_address: state.latched_desc,
                available_address: state.latched_avail,
                used_address: state.latched_used,
            },
            started,
        })
    }

    pub fn irq(&self) -> bool {
        self.transport.irq()
    }

    pub fn read(&mut self, offset: RegOffset, width: AccessWidth) -> Result<u64, BusFault> {
        check_access(offset, width)?;
        if offset.get() < CONFIG_START {
            return Ok(match offset.get() {
                SHM_BASE_LOW | SHM_BASE_HIGH => 0,
                _ => self
                    .transport
                    .read(offset, width, VirtioVendorId::from_ascii(*b"QEMU")),
            });
        }
        let bytes = width.bytes().min(4) as usize;
        if (offset.get() - CONFIG_START) as usize + bytes > PROFILE_CONFIG_BYTES {
            return Ok(width.value_mask());
        }
        // QEMU virtio_blk_update_config fills the configuration cache from
        // the live block backend on every guest configuration read.
        let config = &mut self.config[..PROFILE_CONFIG_BYTES];
        self.transport.read_device_config(config);
        config[16..18].copy_from_slice(&self.geometry.cylinders.to_le_bytes());
        config[18] = self.geometry.heads;
        config[19] = self.geometry.sectors_per_track;
        Ok(read_by_words(offset, width, |offset| {
            let start = (offset.get() - CONFIG_START) as usize;
            if start + bytes > config.len() {
                return u64::from(u32::MAX);
            }
            let mut word = [0; 4];
            word[..bytes].copy_from_slice(&config[start..start + bytes]);
            u64::from(u32::from_le_bytes(word))
        }) & width.value_mask())
    }

    pub fn write(
        &mut self,
        guest_ram: &mut GuestRam<'_>,
        offset: RegOffset,
        width: AccessWidth,
        value: u64,
    ) -> Result<(), BusFault> {
        check_access(offset, width)?;
        if offset.get() < CONFIG_START {
            let register_width = if width == AccessWidth::Dword {
                AccessWidth::Word
            } else {
                width
            };
            write_by_words(
                offset,
                width,
                value & width.value_mask(),
                |offset, value| {
                    if register_width != AccessWidth::Word {
                        return;
                    }
                    let value = match offset.get() {
                        0x014 | 0x024 => u64::from(value != 0),
                        0x030 if value >= WIRE_QUEUES as u64 => return,
                        // QEMU's MMIO transport leaves QueueReset reserved.
                        QUEUE_RESET => return,
                        _ => value,
                    };
                    self.transport
                        .write(guest_ram, offset, register_width, value);
                },
            );
        } else {
            // Modern MMIO updates the saved config cache even when no
            // writable configuration field was negotiated.
            let bytes = width.bytes().min(4) as usize;
            write_by_words(offset, width, value, |offset, value| {
                let at = (offset.get() - CONFIG_START) as usize;
                if let Some(field) = self.config[..PROFILE_CONFIG_BYTES].get_mut(at..at + bytes) {
                    field.copy_from_slice(&value.to_le_bytes()[..bytes]);
                }
            });
        }
        Ok(())
    }
}

fn check_access(offset: RegOffset, width: AccessWidth) -> Result<(), BusFault> {
    if offset.get() > 0x200 - width.bytes() || !offset.get().is_multiple_of(width.bytes()) {
        return Err(BusFault::Unmapped);
    }
    Ok(())
}

fn read_words_as_address<R: SnapRead>(src: &mut SectionReader<R>) -> BlockResult<u64, R::Error> {
    let low = u64::from(src.read_be_u32()?);
    let high = u64::from(src.read_be_u32()?);
    Ok(low | (high << 32))
}

fn read_subsection<R: SnapRead>(
    src: &mut SectionReader<R>,
    parent: &[u8],
) -> BlockResult<Option<DeviceSubsection>, R::Error> {
    src.read_subsection(parent)
        .map_err(|error| error.map_fault(ArmVirtioBlockFault::Framing))
}

fn require<R: SnapRead>(
    src: &mut SectionReader<R>,
    parent: &[u8],
    name: &'static [u8],
) -> BlockResult<(), R::Error> {
    let subsection = read_subsection(src, parent)?.ok_or(SnapError::Rejected(
        ArmVirtioBlockFault::MissingSubsection(name),
    ))?;
    check(subsection, name)
}

fn check<E>(subsection: DeviceSubsection, name: &[u8]) -> BlockResult<(), E> {
    if subsection.name().as_bytes() != name || subsection.version().wire() != 1 {
        return Err(SnapError::Rejected(ArmVirtioBlockFault::Subsection(
            subsection,
        )));
    }
    Ok(())
}

fn write_subsection<W: SnapWrite>(dest: &mut W, name: &[u8]) -> BlockResult<(), W::Error> {
    let subsection = DeviceSubsection::new(name, MigrationSectionVersion::from_wire(1))
        .map_err(|error| SnapError::Rejected(ArmVirtioBlockFault::Framing(error)))?;
    subsection.write(dest)?;
    Ok(())
}

#[cfg(all(test, feature = "alloc"))]
mod tests {
    use super::*;

    #[test]
    fn status_reset_preserves_qemu_feature_latches_and_restores_writeback() {
        const STATUS: RegOffset = RegOffset::new(0x070);
        const WRITEBACK: RegOffset = RegOffset::new(CONFIG_START + 32);
        let mut bytes = [];
        let mut ram = GuestRam::new(&mut bytes);
        let transport = Transport::restore_drained_block(
            Disk::memory(alloc::vec![0; 512]),
            &ram,
            BlockTransportRestore {
                slot: 31,
                ring: DrainedSplitQueue {
                    entries: 256,
                    desc: 0,
                    avail: 0,
                    used: 0,
                    last_avail_idx: 0,
                },
                latched_entries: 0,
                latched_desc: 0,
                latched_avail: 0,
                latched_used: 0,
                queue_ready: false,
                queue_sel: 0,
                host_features_sel: 0,
                guest_features_sel: 1,
                host_features: HOST_FEATURES,
                guest_features: VERSION_1,
                latched_features: VERSION_1,
                status: 0x0B, // ACKNOWLEDGE | DRIVER | FEATURES_OK
                isr: 0,
            },
            BlockSerial::EMPTY,
        )
        .unwrap();
        let mut block = QemuVirtioBlock {
            transport,
            geometry: BlockGeometry {
                cylinders: 1,
                heads: 1,
                sectors_per_track: 1,
            },
            config: [0; CONFIG_BYTES],
        };
        assert_eq!(block.read(WRITEBACK, AccessWidth::Byte).unwrap(), 1);
        block.write(&mut ram, STATUS, AccessWidth::Word, 0).unwrap();
        let saved = block.capture(&[]).unwrap();
        assert_eq!(saved.driver_features, VERSION_1);
        assert_eq!(saved.negotiated_features, 0);
        assert_eq!(saved.status, 0);

        block
            .write(&mut ram, STATUS, AccessWidth::Word, 0x0B)
            .unwrap();
        assert_eq!(block.read(WRITEBACK, AccessWidth::Byte).unwrap(), 1);
        block
            .write(&mut ram, STATUS, AccessWidth::Word, 0x0F)
            .unwrap();
        assert_eq!(block.read(WRITEBACK, AccessWidth::Byte).unwrap(), 0);
        assert_eq!(block.capture(&[]).unwrap().negotiated_features, VERSION_1);

        block.reset();
        assert_eq!(block.capture(&[]).unwrap().driver_features, 0);
    }
}
