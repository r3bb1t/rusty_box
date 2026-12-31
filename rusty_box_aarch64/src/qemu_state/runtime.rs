//! Opt-in Cortex-A57 board for the pinned QEMU 11.2 `virt` checkpoint.
//!
//! The map and device wiring follow QEMU 11.2 `hw/arm/virt.c`. Guest RAM,
//! flash, and the firmware catalog are owned by the caller and lent to the
//! machine. Execution uses the ordinary AArch64 custom-board scheduler.

use core::fmt;

use rusty_box_core::ring_buffer::RingBuffer;
use rusty_box_core::snap::ByteCount;
use rusty_box_core::snap::qemu::DeviceSection;
use rusty_box_core::snap::qemu::firmware::FirmwareConfiguration;
use rusty_box_core::{ClockHz, VmClock, VmInstant};

use super::{
    ArmAcpiBuildState, ArmCheckpointInspection, ArmCpuFault, ArmFlashRestoreFault, ArmGedSection,
    ArmGicFault, ArmGicSection, ArmPciBusSection, ArmPciHostSection, ArmPciRootSection,
    ArmRtcFault, ArmRtcSection, ArmUartFault, ArmUartSection, ArmVirtioBlockFault,
    ArmVirtioBlockSection, BlockProfile, FirmwareCatalog, FirmwareDmaMemory, FirmwareRestoreFault,
    FlashSection, GedEvent, GuestRam, IcountState, QemuRtcClocks, QemuRtcInstant, QemuVirtFirmware,
    QemuVirtGed, QemuVirtPci, QemuVirtRtc, QemuVirtUart, QemuVirtioBlock,
};
use crate::Disk;
use crate::board::{
    FLASH_BANK_SIZE, FLASH0_BASE, FLASH1_BASE, PPI_PHYSICAL_TIMER, PPI_PMU, PPI_VIRTUAL_TIMER,
    RAM_BASE,
};
use crate::bus::{
    AccessWidth, BusFault, CodeEpoch, FetchSource, PhysAddr, PhysBus, RegOffset, Writes, le_value,
};
use crate::cpu::{CounterRate, Cpu, NoEl2, VirtualLines};
use crate::devices::cfi_flash::{CfiFlash, FlashArray};
use crate::devices::gicv2::{GicNames, GicShape, GicV2, MsiFrame, PriorityBits, SpiCount};
use crate::devices::virtio_mmio::{Layout as VirtioLayout, read_empty_transport};
use crate::identity::{
    FlashDeviceCode, FlashIdentity, FlashManufacturer, GicCpuIidr, GicDistFields, GicDistIidr,
    GicIdentity, IidrFields, MsiFrameIidr, VirtioVendorId,
};
use crate::interrupt_map::{MsiCount, Spi};
use crate::machine::custom::{
    Aarch64Machine, BoardInputs, InvalidDeadline, MachineBoard, ProcessorOutputs,
};

const FIXED_CLOCK_HZ: u64 = 1_000_000_000;
const GIC_DIST: u64 = 0x0800_0000;
const GIC_CPU: u64 = 0x0801_0000;
const GIC_V2M: u64 = 0x0802_0000;
const UART: u64 = 0x0900_0000;
const RTC: u64 = 0x0901_0000;
const GED: u64 = 0x0908_0000;
const VIRTIO_FIRST: u64 = 0x0A00_0000;
const VIRTIO_STRIDE: u64 = 0x200;
const NUM_VIRTIO: u64 = 32;
const BLOCK_SLOT: u64 = NUM_VIRTIO - 1;
const HIGH_ECAM: u64 = 0x40_1000_0000;
const HIGH_ECAM_LENGTH: u64 = 0x1000_0000;
const FIXED_IO_BASE: u64 = 0x40_0000_0000;
const UART_IRQ: u32 = 33;
const RTC_IRQ: u32 = 34;
const GED_IRQ: u32 = 41;
const BLOCK_IRQ: u32 = 79;
const SERIAL_YIELD_THRESHOLD: usize = 4096;
// One instruction can write each of the four bytes in UARTDR separately.
// The scheduler can only yield after the instruction completes.
const SERIAL_CAPACITY: usize = SERIAL_YIELD_THRESHOLD + 3;
const PAGE_SIZE: usize = 4096;

pub type QemuArmMachine<'a, C> = Aarch64Machine<QemuArmBoard<'a, C>, NoEl2>;

pub struct QemuArmMemory<'a> {
    pub ram: &'a mut [u8],
    pub flash0: &'a mut [u8],
    pub flash1: &'a mut [u8],
}

/// Configured properties outside the VMState stream. The machine uses a
/// shift-zero TCG clock, RTC clock `vm`, one CPU and no EL2 or EL3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QemuArmResumeProfile {
    pub counter: CounterRate,
    pub block: BlockProfile,
    pub flash: QemuArmFlashProfile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QemuArmFlashBank {
    Boot,
    Variables,
}

impl QemuArmFlashBank {
    pub(super) const fn index(self) -> usize {
        match self {
            Self::Boot => 0,
            Self::Variables => 1,
        }
    }
}

/// Whether the matching source machine allowed program and erase commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QemuArmFlashAccess {
    ReadOnly,
    Writable,
}

/// Pflash backend permissions belong to the machine profile rather than its
/// VMState. Both bank arrays are still loaded into borrowed memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QemuArmFlashProfile {
    pub boot: QemuArmFlashAccess,
    pub variables: QemuArmFlashAccess,
}

impl QemuArmFlashProfile {
    pub const WRITABLE: Self = Self {
        boot: QemuArmFlashAccess::Writable,
        variables: QemuArmFlashAccess::Writable,
    };
}

#[derive(Debug, PartialEq, Eq)]
pub enum QemuArmRuntimeFault<E> {
    Unsupported(DeviceSection),
    Memory(ByteCount),
    FlashSize {
        bank: QemuArmFlashBank,
        bytes: ByteCount,
    },
    FlashState {
        bank: QemuArmFlashBank,
        fault: ArmFlashRestoreFault,
    },
    Clock,
    Topology,
    Cpu(ArmCpuFault),
    Gic(ArmGicFault),
    Uart(ArmUartFault),
    Rtc(ArmRtcFault),
    Firmware(FirmwareRestoreFault<E>),
    Block(ArmVirtioBlockFault),
}

impl<E: fmt::Debug> fmt::Display for QemuArmRuntimeFault<E> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU Arm board checkpoint: {self:?}")
    }
}

impl<E: core::error::Error + 'static> core::error::Error for QemuArmRuntimeFault<E> {}

/// Device bodies captured at an instruction boundary for the same profile.
pub struct ArmDeviceCapture {
    pub flash: [FlashSection; 2],
    pub gic: ArmGicSection,
    pub uart: ArmUartSection,
    pub rtc: ArmRtcSection,
    pub pci_root: ArmPciRootSection,
    pub pci_host: ArmPciHostSection,
    pub pci_bus: ArmPciBusSection,
    pub ged: ArmGedSection,
    pub firmware: FirmwareConfiguration,
    pub block: ArmVirtioBlockSection,
    pub acpi_build: ArmAcpiBuildState,
}

pub struct QemuArmBoard<'a, C> {
    memory: QemuArmMemory<'a>,
    flash: [CfiFlash; 2],
    flash_profile: QemuArmFlashProfile,
    gic: GicV2,
    uart: QemuVirtUart,
    rtc: QemuVirtRtc,
    pci: QemuVirtPci,
    pci_host: ArmPciHostSection,
    pci_bus: ArmPciBusSection,
    ged: QemuVirtGed,
    firmware: QemuVirtFirmware<C>,
    acpi_build: ArmAcpiBuildState,
    block: QemuVirtioBlock,
    dma: Writes,
    mmio_touched: bool,
    flash_changed: bool,
    serial: RingBuffer<u8, SERIAL_CAPACITY>,
}

pub(super) struct ArmBoardResumeState<C> {
    cpu: Cpu<NoEl2>,
    flash: [CfiFlash; 2],
    gic: GicV2,
    rtc: QemuVirtRtc,
    firmware: QemuVirtFirmware<C>,
    pub(super) icount: IcountState,
}

impl<C: FirmwareCatalog> ArmBoardResumeState<C> {
    pub(super) fn prepare(
        checkpoint: &ArmCheckpointInspection,
        memory: &QemuArmMemory<'_>,
        catalog: C,
        profile: QemuArmResumeProfile,
    ) -> Result<Self, QemuArmRuntimeFault<C::RestoreError>> {
        if let Some(section) = checkpoint.first_unsupported {
            return Err(QemuArmRuntimeFault::Unsupported(section));
        }
        if memory.ram.is_empty()
            || !memory.ram.len().is_multiple_of(PAGE_SIZE)
            || memory.ram.len() as u64 > FIXED_IO_BASE - RAM_BASE
        {
            return Err(QemuArmRuntimeFault::Memory(ByteCount::new(
                memory.ram.len() as u64,
            )));
        }
        let rate = ClockHz::new(FIXED_CLOCK_HZ).ok_or(QemuArmRuntimeFault::Clock)?;
        let icount = checkpoint.clock.icount.ok_or(QemuArmRuntimeFault::Clock)?;
        if icount.instructions < 0 {
            return Err(QemuArmRuntimeFault::Clock);
        }
        let nanos = icount
            .instructions
            .checked_add(icount.bias_ns)
            .and_then(|nanos| u64::try_from(nanos).ok())
            .ok_or(QemuArmRuntimeFault::Clock)?;
        let clock = VmClock::new(VmInstant::from_ticks(nanos), rate);
        let cpu = checkpoint
            .cpu
            .project_cortex_a57_el1_strict(checkpoint.execution, clock, profile.counter)
            .map_err(QemuArmRuntimeFault::Cpu)?;
        let flash0 = restore_flash(QemuArmFlashBank::Boot, memory.flash0, &checkpoint.flash[0])?;
        let flash1 = restore_flash(
            QemuArmFlashBank::Variables,
            memory.flash1,
            &checkpoint.flash[1],
        )?;
        let mut gic = make_gic()?;
        checkpoint
            .gic
            .restore_into(&mut gic)
            .map_err(QemuArmRuntimeFault::Gic)?;
        let rtc = checkpoint
            .rtc
            .restore(rtc_clocks(clock))
            .map_err(QemuArmRuntimeFault::Rtc)?;
        checkpoint
            .block
            .validate_profile(profile.block)
            .map_err(QemuArmRuntimeFault::Block)?;
        let firmware =
            QemuVirtFirmware::restore(checkpoint.firmware, Some(checkpoint.acpi_build), catalog)
                .map_err(QemuArmRuntimeFault::Firmware)?;
        Ok(Self {
            cpu,
            flash: [flash0, flash1],
            gic,
            rtc,
            firmware,
            icount,
        })
    }
}

impl<'a, C: FirmwareCatalog> QemuArmBoard<'a, C> {
    pub(super) fn resume(
        checkpoint: &ArmCheckpointInspection,
        state: ArmBoardResumeState<C>,
        memory: QemuArmMemory<'a>,
        disk: Disk,
        profile: QemuArmResumeProfile,
    ) -> Result<QemuArmMachine<'a, C>, QemuArmRuntimeFault<C::RestoreError>> {
        let block = checkpoint
            .block
            .restore(disk, &GuestRam::new(memory.ram), profile.block)
            .map_err(QemuArmRuntimeFault::Block)?;
        let board = Self {
            memory,
            flash: state.flash,
            flash_profile: profile.flash,
            gic: state.gic,
            uart: checkpoint.uart.restore(),
            rtc: state.rtc,
            pci: checkpoint
                .pci_root
                .restore(checkpoint.pci_host, checkpoint.pci_bus),
            pci_host: checkpoint.pci_host,
            pci_bus: checkpoint.pci_bus,
            ged: checkpoint.ged.restore(),
            firmware: state.firmware,
            acpi_build: checkpoint.acpi_build,
            block,
            dma: Writes::NONE,
            mmio_touched: false,
            flash_changed: false,
            serial: RingBuffer::new(),
        };
        Ok(Aarch64Machine::from_checkpoint(
            state.cpu,
            board,
            PhysAddr::new(FLASH0_BASE),
        ))
    }

    pub fn ram(&self) -> &[u8] {
        self.memory.ram
    }

    pub fn flash0(&self) -> &[u8] {
        self.memory.flash0
    }

    pub fn flash1(&self) -> &[u8] {
        self.memory.flash1
    }

    pub const fn catalog(&self) -> &C {
        self.firmware.catalog()
    }

    /// Accept as many bytes as the QEMU UART FIFO can currently take.
    #[must_use]
    pub fn receive_serial(&mut self, bytes: &[u8]) -> ByteCount {
        ByteCount::new(self.uart.receive(bytes) as u64)
    }

    /// Drain bytes already transmitted by the guest. The machine yields
    /// before it needs to overwrite undrained bytes.
    #[must_use]
    pub fn read_serial(&mut self, out: &mut [u8]) -> ByteCount {
        let count = out.len().min(self.serial.len());
        for byte in &mut out[..count] {
            if let Some(transmitted) = self.serial.pop_front() {
                *byte = transmitted;
            }
        }
        ByteCount::new(count as u64)
    }

    pub fn receive_serial_break(&mut self) {
        self.uart.receive_break();
    }

    pub fn post_ged(&mut self, event: GedEvent) {
        self.ged.post(event, || {
            self.gic.set_line(GED_IRQ, true);
            self.gic.set_line(GED_IRQ, false);
        });
    }

    pub fn capture_devices(
        &self,
        clock: VmClock,
    ) -> Result<ArmDeviceCapture, QemuArmRuntimeFault<C::RestoreError>> {
        Ok(ArmDeviceCapture {
            flash: [
                self.flash[0].capture_qemu_commands(),
                self.flash[1].capture_qemu_commands(),
            ],
            gic: ArmGicSection::capture_from(&self.gic).map_err(QemuArmRuntimeFault::Gic)?,
            uart: self.uart.capture().map_err(QemuArmRuntimeFault::Uart)?,
            rtc: self.rtc.capture(rtc_clocks(clock)),
            pci_root: self.pci.capture_root(),
            pci_host: self.pci_host,
            pci_bus: self.pci_bus,
            ged: self.ged.capture(),
            firmware: self.firmware.capture(),
            block: self
                .block
                .capture(self.ram())
                .map_err(QemuArmRuntimeFault::Block)?,
            acpi_build: self.catalog().acpi_build_state().unwrap_or(self.acpi_build),
        })
    }

    fn read_flash(&mut self, bank: QemuArmFlashBank, offset: RegOffset, width: AccessWidth) -> u64 {
        let bytes: &[u8] = match bank {
            QemuArmFlashBank::Boot => self.memory.flash0,
            QemuArmFlashBank::Variables => self.memory.flash1,
        };
        let device = &mut self.flash[bank.index()];
        self.mmio_touched |= !device.reads_array();
        device.read(bytes, offset, width)
    }

    fn write_flash(
        &mut self,
        bank: QemuArmFlashBank,
        offset: RegOffset,
        width: AccessWidth,
        value: u64,
    ) {
        let (bytes, access) = match bank {
            QemuArmFlashBank::Boot => (&mut *self.memory.flash0, self.flash_profile.boot),
            QemuArmFlashBank::Variables => (&mut *self.memory.flash1, self.flash_profile.variables),
        };
        let array = match access {
            QemuArmFlashAccess::ReadOnly => FlashArray::ReadOnly(bytes),
            QemuArmFlashAccess::Writable => FlashArray::Writable(bytes),
        };
        self.flash[bank.index()].write(array, offset, width, value);
        self.flash_changed = true;
    }
}

impl<C: FirmwareCatalog> Aarch64Machine<QemuArmBoard<'_, C>, NoEl2> {
    /// Settle the devices and CPU interrupt lines before capturing a checkpoint.
    pub fn settle_for_checkpoint(&mut self) -> Result<(), InvalidDeadline> {
        self.settle_checkpoint()
    }

    /// Drain serial output while leaving CPU caches and reservations intact.
    #[must_use]
    pub fn read_serial(&mut self, out: &mut [u8]) -> ByteCount {
        self.checkpoint_board().read_serial(out)
    }

    /// Feed input directly to the UART. The next run settles its IRQ output.
    #[must_use]
    pub fn receive_serial(&mut self, bytes: &[u8]) -> ByteCount {
        self.checkpoint_board().receive_serial(bytes)
    }

    /// Feed a serial break. The next run settles its IRQ output.
    pub fn receive_serial_break(&mut self) {
        self.checkpoint_board().receive_serial_break();
    }

    /// Queue a GED event over the board's edge interrupt line.
    pub fn post_ged(&mut self, event: GedEvent) {
        self.checkpoint_board().post_ged(event);
    }

    /// Lend the attached disk to checkpoint coordination while the rest of the
    /// machine remains suspended and inaccessible to the borrower.
    pub fn disk_attachment_mut(&mut self) -> Option<&mut Disk> {
        self.checkpoint_board().block.disk_mut()
    }
}

impl<C: FirmwareCatalog> PhysBus for QemuArmBoard<'_, C> {
    fn read(
        &mut self,
        address: PhysAddr,
        width: AccessWidth,
        clock: VmClock,
    ) -> Result<u64, BusFault> {
        if let Some(range) = GuestRam::range_in(address.get(), width.bytes(), self.memory.ram.len())
        {
            return Ok(le_value(&self.memory.ram[range]));
        }
        let (region, offset) = region::<C>(address, width).ok_or(BusFault::Unmapped)?;
        self.mmio_touched |= !matches!(region, Region::Flash(_));
        match region {
            Region::Flash(bank) => Ok(self.read_flash(bank, offset, width)),
            Region::GicDist => Ok(self.gic.dist_read(offset, width)),
            Region::GicCpu => Ok(self.gic.cpu_read(offset, width)),
            Region::GicV2m => Ok(self.gic.v2m_read(offset, width)),
            Region::Uart => self.uart.read(offset, width),
            Region::Rtc => Ok(self.rtc.read(offset, width, rtc_mmio_now(clock))),
            Region::Firmware => self.firmware.read(offset, width),
            Region::Ged => self.ged.read(offset, width),
            Region::Block => self.block.read(offset, width),
            Region::EmptyVirtio => Ok(read_empty_transport(
                offset,
                width,
                VirtioLayout::Modern,
                VirtioVendorId::from_ascii(*b"QEMU"),
            )),
            Region::Pci => Ok(self.pci.read_ecam(offset, width)),
        }
    }

    fn write(
        &mut self,
        address: PhysAddr,
        width: AccessWidth,
        value: u64,
        clock: VmClock,
    ) -> Result<(), BusFault> {
        if let Some(range) = GuestRam::range_in(address.get(), width.bytes(), self.memory.ram.len())
        {
            self.memory.ram[range].copy_from_slice(&value.to_le_bytes()[..width.bytes() as usize]);
            return Ok(());
        }
        let (region, offset) = region::<C>(address, width).ok_or(BusFault::Unmapped)?;
        self.mmio_touched = true;
        match region {
            Region::Flash(bank) => self.write_flash(bank, offset, width, value),
            Region::GicDist => self.gic.dist_write(offset, width, value),
            Region::GicCpu => self.gic.cpu_write(offset, width, value),
            Region::GicV2m => self.gic.v2m_write(offset, width, value),
            Region::Uart => self.uart.write(offset, width, value, |byte| {
                if self.serial.len() < SERIAL_CAPACITY {
                    self.serial.push_back(byte);
                }
            })?,
            Region::Rtc => self
                .rtc
                .write(offset, width, value, rtc_mmio_now(clock))
                .map_err(|_| BusFault::Unmapped)?,
            Region::Firmware => {
                let mut memory = DmaMemory {
                    ram: self.memory.ram,
                    written: &mut self.dma,
                };
                self.firmware.write(offset, width, value, &mut memory)?;
            }
            Region::Ged => self.ged.write(offset, width, value)?,
            Region::Block => {
                let mut ram = GuestRam::new(self.memory.ram);
                self.block.write(&mut ram, offset, width, value)?;
                self.dma.merge(&ram.written());
            }
            Region::EmptyVirtio => {}
            Region::Pci => self.pci.write_ecam(offset, width, value),
        }
        Ok(())
    }

    fn fetch_source(&self, address: PhysAddr) -> FetchSource {
        let in_ram = GuestRam::range_in(
            address.get(),
            AccessWidth::Word.bytes(),
            self.memory.ram.len(),
        )
        .is_some();
        let in_flash = [(FLASH0_BASE, &self.flash[0]), (FLASH1_BASE, &self.flash[1])]
            .into_iter()
            .any(|(base, flash)| {
                flash.reads_array()
                    && window(address, AccessWidth::Word, base, FLASH_BANK_SIZE).is_some()
            });
        if in_ram || in_flash {
            FetchSource::Stable(CodeEpoch::new(0))
        } else {
            FetchSource::Volatile
        }
    }

    fn devices_touched(&self) -> bool {
        self.mmio_touched
    }
}

impl<C: FirmwareCatalog> MachineBoard for QemuArmBoard<'_, C> {
    fn synchronize(&mut self, clock: VmClock, outputs: ProcessorOutputs) -> BoardInputs {
        self.mmio_touched = false;
        self.rtc.advance_to(rtc_now(clock));
        for (id, high) in [
            (PPI_PHYSICAL_TIMER, outputs.timers.physical),
            (PPI_VIRTUAL_TIMER, outputs.timers.virtual_),
            (PPI_PMU, outputs.pmu),
            (UART_IRQ, self.uart.irq()),
            (RTC_IRQ, self.rtc.irq()),
            (BLOCK_IRQ, self.block.irq()),
        ] {
            self.gic.set_line(id, high);
        }
        let dma = self.dma.take();
        BoardInputs {
            irq: self.gic.irq_out(),
            fiq: self.gic.fiq_out(),
            virtual_lines: VirtualLines::NONE,
            deadline: self
                .rtc
                .deadline()
                .map(|deadline| VmInstant::from_ticks(deadline.nanos())),
            memory_changed: core::mem::take(&mut self.flash_changed) || !dma.spans().is_empty(),
            stop: self.serial.len() >= SERIAL_YIELD_THRESHOLD,
        }
    }

    fn reset(&mut self, _clock: VmClock) {
        for bank in &mut self.flash {
            bank.reset();
        }
        self.gic.reset();
        self.uart.reset();
        self.pci.reset();
        self.firmware.reset();
        self.acpi_build = ArmAcpiBuildState::NeedsUpdate;
        self.block.reset();
        self.flash_changed = true;
    }
}

enum Region {
    Flash(QemuArmFlashBank),
    GicDist,
    GicCpu,
    GicV2m,
    Uart,
    Rtc,
    Firmware,
    Ged,
    Block,
    EmptyVirtio,
    Pci,
}

fn region<C: FirmwareCatalog>(
    address: PhysAddr,
    width: AccessWidth,
) -> Option<(Region, RegOffset)> {
    if let Some(offset) = window(address, width, VIRTIO_FIRST, NUM_VIRTIO * VIRTIO_STRIDE) {
        let within_slot = offset.get() % VIRTIO_STRIDE;
        if within_slot + width.bytes() > VIRTIO_STRIDE {
            return None;
        }
        let region = if offset.get() / VIRTIO_STRIDE == BLOCK_SLOT {
            Region::Block
        } else {
            Region::EmptyVirtio
        };
        return Some((region, RegOffset::new(within_slot)));
    }
    [
        (
            FLASH0_BASE,
            FLASH_BANK_SIZE,
            Region::Flash(QemuArmFlashBank::Boot),
        ),
        (
            FLASH1_BASE,
            FLASH_BANK_SIZE,
            Region::Flash(QemuArmFlashBank::Variables),
        ),
        (GIC_DIST, 0x1000, Region::GicDist),
        (GIC_CPU, 0x2000, Region::GicCpu),
        (GIC_V2M, 0x1000, Region::GicV2m),
        (UART, 0x1000, Region::Uart),
        (RTC, 0x1000, Region::Rtc),
        (QemuVirtFirmware::<C>::BASE.get(), 0x18, Region::Firmware),
        (GED, 4, Region::Ged),
        (HIGH_ECAM, HIGH_ECAM_LENGTH, Region::Pci),
    ]
    .into_iter()
    .find_map(|(base, len, region)| Some((region, window(address, width, base, len)?)))
}

fn window(address: PhysAddr, width: AccessWidth, base: u64, len: u64) -> Option<RegOffset> {
    let last_start = len.checked_sub(width.bytes())?;
    address
        .offset_in(base, len)
        .filter(|offset| offset.get() <= last_start)
}

fn rtc_now(clock: VmClock) -> QemuRtcInstant {
    QemuRtcInstant::saturating_from_nanos(clock.nanos())
}

/// TCG charges this MMIO instruction before it reads the virtual clock.
fn rtc_mmio_now(clock: VmClock) -> QemuRtcInstant {
    QemuRtcInstant::saturating_from_nanos(clock.nanos().saturating_add(1))
}

fn rtc_clocks(clock: VmClock) -> QemuRtcClocks {
    let instant = rtc_now(clock);
    QemuRtcClocks {
        rtc: instant,
        virtual_machine: instant,
    }
}

fn restore_flash<E>(
    bank: QemuArmFlashBank,
    bytes: &[u8],
    state: &FlashSection,
) -> Result<CfiFlash, QemuArmRuntimeFault<E>> {
    if bytes.len() as u64 != FLASH_BANK_SIZE {
        return Err(QemuArmRuntimeFault::FlashSize {
            bank,
            bytes: ByteCount::new(bytes.len() as u64),
        });
    }
    let manufacturer = FlashManufacturer::jep106(9).map_err(|_| QemuArmRuntimeFault::Topology)?;
    let identity = FlashIdentity {
        manufacturer,
        device: FlashDeviceCode::new(0x18),
    };
    let mut device = CfiFlash::new(FLASH_BANK_SIZE, identity).with_qemu_11_2_query();
    device
        .restore_qemu_commands(state)
        .map_err(|fault| QemuArmRuntimeFault::FlashState { bank, fault })?;
    Ok(device)
}

fn make_gic<E>() -> Result<GicV2, QemuArmRuntimeFault<E>> {
    let spis = SpiCount::new(256).ok_or(QemuArmRuntimeFault::Topology)?;
    let frame = MsiFrame {
        first: Spi::new(48).ok_or(QemuArmRuntimeFault::Topology)?,
        count: MsiCount::new(64).ok_or(QemuArmRuntimeFault::Topology)?,
    };
    let distributor = GicDistIidr::new(GicDistFields {
        product: 0,
        variant: 0,
        revision: 0,
        jep106_continuation: 4,
        jep106_identity: 0x3B,
    })
    .map_err(|_| QemuArmRuntimeFault::Topology)?;
    let cpu_interface = GicCpuIidr::new(IidrFields {
        product: 0,
        revision: 0,
        jep106_continuation: 4,
        jep106_identity: 0x3B,
    })
    .map_err(|_| QemuArmRuntimeFault::Topology)?;
    let msi_frame = MsiFrameIidr::new(IidrFields {
        product: u16::from(b'Q'),
        revision: 0,
        jep106_continuation: 0,
        jep106_identity: 0,
    })
    .map_err(|_| QemuArmRuntimeFault::Topology)?;
    let names = GicNames {
        gic: GicIdentity {
            distributor,
            cpu_interface,
        },
        msi_frame,
    };
    Ok(GicV2::new()
        .with_qemu_model()
        .shaped(GicShape {
            spis,
            priority_bits: PriorityBits::Eight,
        })
        .identified_as(names)
        .with_checked_msi_frame(frame))
}

struct DmaMemory<'a> {
    ram: &'a mut [u8],
    written: &'a mut Writes,
}

impl FirmwareDmaMemory for DmaMemory<'_> {
    fn read(&mut self, at: PhysAddr, out: &mut [u8]) -> Result<(), BusFault> {
        let range = GuestRam::range_in(at.get(), out.len() as u64, self.ram.len())
            .ok_or(BusFault::Unmapped)?;
        out.copy_from_slice(&self.ram[range]);
        Ok(())
    }

    fn write(&mut self, at: PhysAddr, data: &[u8]) -> Result<(), BusFault> {
        let len = data.len() as u64;
        let range = GuestRam::range_in(at.get(), len, self.ram.len()).ok_or(BusFault::Unmapped)?;
        self.ram[range].copy_from_slice(data);
        self.written.add(at, len);
        Ok(())
    }

    fn zero(&mut self, at: PhysAddr, length: ByteCount) -> Result<(), BusFault> {
        let range = GuestRam::range_in(at.get(), length.bytes(), self.ram.len())
            .ok_or(BusFault::Unmapped)?;
        self.ram[range].fill(0);
        self.written.add(at, length.bytes());
        Ok(())
    }
}
