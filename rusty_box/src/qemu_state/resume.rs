//! Stage a QEMU PC checkpoint as a native interpreter machine.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use rusty_box_bximage::checkpoint::{
    ActivatedCheckpoint, BoundDisk, CheckpointFault, CheckpointSet, DiskSlot, ReadCheckpointState,
    StateCarrier, StateOffset, StateReadError,
};
use rusty_box_bximage::disk::Attachment;
use rusty_box_core::snap::qemu::global_state::{GlobalState, RunState, Suspension};
use rusty_box_core::snap::qemu::ram::{
    RamBlock, RamBlockName, RamPage, RamPageOffset, RamPageSize,
};
use rusty_box_core::snap::qemu::{
    CheckpointInventory, CheckpointSink, DecodeFault, DeviceSection, SectionReader,
    decode_checkpoint,
};
use rusty_box_core::snap::{
    BoundedReader, ByteCount, ItemCount, SnapError, SnapRead, StreamError, StreamOffset,
};

use super::export::{PcCaptureLayout, PcResumedCheckpoint};
use super::{
    DmaController, DmaRestoreFault, FwCfgRestoreFault, HpetRestoreFault, IdeRestoreFault,
    IoApicRestoreFault, LocalApicRestoreFault, PcCdrom, PcCheckpointSections, PcCpuRuntimeFault,
    PcCpuTopology, PcFirmwareMemory, PcInputRestoreFault, PcProcessor, PcRequiredSection,
    PcSerialRestoreFault, PcStateFault, PciChipsetRestoreFault, PicController, PicRestoreFault,
    PitInstant, PitRestoreFault, PmRestoreFault, QemuVirtualClockDeadline, RegisterImageFault,
    RtcClockInstant, RtcRestoreFault, VapicMode, pc_checkpoint_decode_options, qemu64_cpu_model,
};
use crate::Emulator;
use crate::config::{A20Mask, BxPhyAddress};
use crate::cpu::arch_state::ArchStateError;
use crate::emulator::{AtaSlot, DiskGeometry, EmulatorConfig, Ips, MachineBuilder, MemorySize};
use crate::iodev::floppy::{FloppyClockInstant, FloppyDrive, FloppyFault};
use crate::memory::memory_rusty_box::BX_PCI_HOLE_START;
use crate::params::BxParams;

const PAGE_BYTES: usize = RamPageSize::Kib4.bytes();
const BIOS_MAX_BYTES: usize = 4 * 1024 * 1024;
const OPTION_ROM_BYTES: usize = 128 * 1024;

/// Geometry for the populated sockets on an i440FX IDE controller.
#[derive(Clone, Copy, Debug, Default)]
pub struct PcIdeGeometry {
    slots: [Option<DiskGeometry>; AtaSlot::ALL.len()],
}

impl PcIdeGeometry {
    pub const fn new() -> Self {
        Self {
            slots: [None; AtaSlot::ALL.len()],
        }
    }

    pub const fn with_disk(mut self, slot: AtaSlot, geometry: DiskGeometry) -> Self {
        self.slots[slot.index()] = Some(geometry);
        self
    }

    pub const fn geometry(self, slot: AtaSlot) -> Option<DiskGeometry> {
        self.slots[slot.index()]
    }

    fn require_slots<D: ReadCheckpointState>(
        &self,
        checkpoint: &CheckpointSet<'_, D>,
    ) -> Result<(), PcResumeFault<D::Error>> {
        for binding in checkpoint.disk_bindings() {
            let found = binding.slot();
            if let Some(slot) = AtaSlot::from_checkpoint_slot(found) {
                if self.geometry(slot).is_none() {
                    return Err(PcResumeFault::MissingGeometry { slot });
                }
            } else if FloppyDrive::from_checkpoint_slot(found).is_none() {
                return Err(PcResumeFault::DiskSlot { found });
            }
        }
        for slot in AtaSlot::ALL {
            if self.geometry(slot).is_some()
                && !checkpoint
                    .disk_bindings()
                    .any(|disk| disk.slot() == slot.checkpoint_slot())
            {
                return Err(PcResumeFault::UnexpectedGeometry { slot });
            }
        }
        Ok(())
    }
}

impl From<DiskGeometry> for PcIdeGeometry {
    fn from(geometry: DiskGeometry) -> Self {
        Self::new().with_disk(AtaSlot::PRIMARY_MASTER, geometry)
    }
}

/// The source BIOS, memory and ATA geometry for a headless i440FX PC.
/// The checkpoint restores RAM and checks the BIOS byte for byte. Supply
/// mounted 720, 1440, or 2880 KiB floppy media as verified checkpoint peers in the slots
/// identified by [`FloppyDrive::checkpoint_slot`]. Use the same drive layout
/// and access mode when loading the saved set in QEMU.
pub struct PcResumeInputs<'a> {
    pub bios: &'a [u8],
    pub memory: MemorySize,
    pub disk_geometry: PcIdeGeometry,
    pub ips: Ips,
    pub firmware: PcFirmwareMemory,
    cpu_topology: PcCpuTopology,
    optical: [Option<PcCdrom>; AtaSlot::ALL.len()],
}

impl<'a> PcResumeInputs<'a> {
    pub fn new(
        bios: &'a [u8],
        memory: MemorySize,
        disk_geometry: impl Into<PcIdeGeometry>,
    ) -> Self {
        Self {
            bios,
            memory,
            disk_geometry: disk_geometry.into(),
            ips: Ips::BOCHS_DEFAULT,
            firmware: PcFirmwareMemory::default(),
            cpu_topology: PcCpuTopology::Single,
            optical: [const { None }; AtaSlot::ALL.len()],
        }
    }

    /// Configure the source machine's full CPU layout and the slots occupied
    /// at its checkpoint boundary. Use [`PcCpuTopology::from_occupied_slots`]
    /// when there are gaps between occupied slots.
    pub const fn with_cpu_topology(mut self, topology: PcCpuTopology) -> Self {
        self.cpu_topology = topology;
        self
    }

    /// Configure an optical socket from the original QEMU machine. The disc
    /// belongs to the hardware configuration outside the checkpoint disk set.
    pub fn with_cdrom(mut self, slot: AtaSlot, drive: PcCdrom) -> Self {
        self.optical[slot.index()] = Some(drive);
        self
    }

    fn require_slots<D: ReadCheckpointState>(
        &self,
        checkpoint: &CheckpointSet<'_, D>,
    ) -> Result<(), PcResumeFault<D::Error>> {
        for slot in AtaSlot::ALL {
            if self.disk_geometry.geometry(slot).is_some() && self.optical[slot.index()].is_some() {
                return Err(PcResumeFault::IdeMediaConflict { slot });
            }
        }
        self.disk_geometry.require_slots(checkpoint)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcMemoryRegion {
    Ram,
    Bios,
    OptionRom,
}

#[derive(Debug, thiserror::Error)]
pub enum PcLoadFault {
    #[error(transparent)]
    State(#[from] PcStateFault),
    #[error(transparent)]
    Firmware(#[from] FwCfgRestoreFault),
    #[error("unmapped QEMU RAM block {name:?}")]
    UnsupportedRamBlock { name: RamBlockName },
    #[error("{region:?} block length {found:?} differs from the configured {expected:?}")]
    RegionSize {
        region: PcMemoryRegion,
        expected: ByteCount,
        found: ByteCount,
    },
    #[error("{region:?} is missing {missing:?} saved pages")]
    MissingPages {
        region: PcMemoryRegion,
        missing: ItemCount,
    },
    #[error("the source BIOS differs at page {offset:?}")]
    BiosMismatch { offset: RamPageOffset },
    #[error("could not stage {region:?} page at {offset:?}")]
    Memory {
        region: PcMemoryRegion,
        offset: RamPageOffset,
        #[source]
        source: crate::error::Error,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum PcResumeFault<E> {
    #[error(transparent)]
    Disk(#[from] CheckpointFault),
    #[error("checkpoint disk slot {found:?} has no corresponding IDE or floppy socket")]
    DiskSlot { found: DiskSlot },
    #[error("missing geometry for checkpoint disk at {slot:?}")]
    MissingGeometry { slot: AtaSlot },
    #[error("geometry was supplied for empty IDE socket {slot:?}")]
    UnexpectedGeometry { slot: AtaSlot },
    #[error("IDE socket {slot:?} has both hard disk geometry and an optical drive")]
    IdeMediaConflict { slot: AtaSlot },
    #[error("PC resume needs between 1 MiB and 3 GiB of page-aligned RAM, found {found:?}")]
    MemorySize { found: ByteCount },
    #[error("PC resume needs a BIOS in 64 KiB units up to 4 MiB, found {found:?}")]
    BiosSize { found: ByteCount },
    #[error("PC resume needs a nonzero emulated instruction rate")]
    InstructionRate,
    #[error("could not configure the destination PC CPU layout: {0:?}")]
    CpuTopology(crate::params::BxParamError),
    #[error("PC resume needs {required:?} of scratch space, found {supplied:?}")]
    Scratch {
        required: ByteCount,
        supplied: ByteCount,
    },
    #[error("could not build the destination PC")]
    Build(#[source] crate::error::Error),
    #[error("could not load the QEMU PC VMState stream")]
    Stream(#[source] SnapError<DecodeFault<PcLoadFault>, StateReadError<E>>),
    #[error(transparent)]
    MissingSection(#[from] PcStateFault),
    #[error("the source PC run state cannot be resumed: {0:?}")]
    RunState(GlobalState),
    #[error("the source PC uses active VMware mouse state")]
    VmMouse,
    #[error("the source PC uses active vAPIC firmware state")]
    Vapic,
    #[error("the source PC has a negative virtual clock sample")]
    VirtualClock,
    #[error(transparent)]
    Registers(#[from] RegisterImageFault),
    #[error(transparent)]
    Architecture(#[from] ArchStateError),
    #[error(transparent)]
    Processor(#[from] PcCpuRuntimeFault),
    #[error(transparent)]
    Chipset(#[from] PciChipsetRestoreFault),
    #[error("could not commit the PCI RAM mapping")]
    Mapping(#[source] crate::cpu::CpuError),
    #[error(transparent)]
    Firmware(#[from] FwCfgRestoreFault),
    #[error(transparent)]
    Dma(#[from] DmaRestoreFault),
    #[error(transparent)]
    Floppy(#[from] FloppyFault),
    #[error(transparent)]
    Rtc(#[from] RtcRestoreFault),
    #[error("could not restore the QEMU IDE controller")]
    Ide(#[source] SnapError<IdeRestoreFault, StateReadError<E>>),
    #[error(transparent)]
    Power(#[from] PmRestoreFault),
    #[error(transparent)]
    Pic(#[from] PicRestoreFault),
    #[error(transparent)]
    IoApic(#[from] IoApicRestoreFault),
    #[error(transparent)]
    LocalApic(#[from] LocalApicRestoreFault),
    #[error(transparent)]
    Hpet(#[from] HpetRestoreFault),
    #[error(transparent)]
    Pit(#[from] PitRestoreFault),
    #[error(transparent)]
    Input(#[from] PcInputRestoreFault),
    #[error(transparent)]
    Serial(#[from] PcSerialRestoreFault),
}

/// Restore a checkpoint with a single IDE disk. The returned machine owns
/// the attachment and is ready to step.
pub fn resume_pc_checkpoint<D: ReadCheckpointState>(
    checkpoint: CheckpointSet<'_, D>,
    disk: BoundDisk<Attachment>,
    inputs: PcResumeInputs<'_>,
    scratch: &mut [u8],
) -> Result<Box<Emulator>, PcResumeFault<D::Error>> {
    resume_pc_checkpoint_with_disks(checkpoint, [disk], inputs, scratch)
}

/// Restore a headless `pc-i440fx-11.2` checkpoint with `qemu64` TCG logical
/// processors using xAPIC, a VM-clock RTC, up to four IDE hard disks,
/// and optional floppy checkpoint peers. Supply each verified attachment
/// or byte-identical runtime fork in any order.
///
/// The layout uses xAPIC IDs determined by socket, core and thread position.
/// The ACPI CPU controller supports slot discovery, status reporting and
/// pending notifications on configured application processor slots. The
/// resumed processor population is fixed at the supplied checkpoint boundary.
pub fn resume_pc_checkpoint_with_disks<D: ReadCheckpointState>(
    checkpoint: CheckpointSet<'_, D>,
    disks: impl IntoIterator<Item = BoundDisk<Attachment>>,
    inputs: PcResumeInputs<'_>,
    scratch: &mut [u8],
) -> Result<Box<Emulator>, PcResumeFault<D::Error>> {
    resume_pc_checkpoint_for_export(checkpoint, disks, inputs, scratch)
        .map(PcResumedCheckpoint::into_machine)
}

/// Resume verified disk attachments and retain the information needed to export to QEMU.
pub fn resume_pc_checkpoint_for_export<D: ReadCheckpointState>(
    mut checkpoint: CheckpointSet<'_, D>,
    disks: impl IntoIterator<Item = BoundDisk<Attachment>>,
    inputs: PcResumeInputs<'_>,
    scratch: &mut [u8],
) -> Result<PcResumedCheckpoint, PcResumeFault<D::Error>> {
    inputs.require_slots(&checkpoint)?;
    let disks = bind_runtime_disks(&checkpoint, disks)?;
    let prepared = checkpoint.inspect(|carrier| load_pc_checkpoint(carrier, inputs, scratch))?;
    prepared.activate(checkpoint, disks)
}

#[derive(Default)]
struct RuntimeDisks {
    ide: [Option<BoundDisk<Attachment>>; AtaSlot::ALL.len()],
    floppy: [Option<BoundDisk<Attachment>>; FloppyDrive::ALL.len()],
}

fn bind_runtime_disks<D: ReadCheckpointState>(
    checkpoint: &CheckpointSet<'_, D>,
    disks: impl IntoIterator<Item = BoundDisk<Attachment>>,
) -> Result<RuntimeDisks, PcResumeFault<D::Error>> {
    let mut by_slot = RuntimeDisks::default();
    for disk in disks {
        let slot = disk.binding().slot();
        let target = if let Some(ata) = AtaSlot::from_checkpoint_slot(slot) {
            &mut by_slot.ide[ata.index()]
        } else if let Some(floppy) = FloppyDrive::from_checkpoint_slot(slot) {
            &mut by_slot.floppy[floppy.index()]
        } else {
            return Err(PcResumeFault::DiskSlot { found: slot });
        };
        if target.is_some() {
            return Err(CheckpointFault::DuplicateOpenedSlot { slot }.into());
        }
        *target = Some(disk);
    }
    checkpoint.require_runtime_disks(
        by_slot
            .ide
            .iter()
            .chain(&by_slot.floppy)
            .flatten()
            .map(BoundDisk::binding),
    )?;
    Ok(by_slot)
}

#[cfg(feature = "std")]
mod hosted {
    use std::path::Path;

    use rusty_box_bximage::files::checkpoint::{
        HostedCheckpoint, HostedCheckpointDisk, HostedCheckpointError, HostedStateError,
    };

    use super::*;

    #[derive(Debug, thiserror::Error)]
    pub enum HostedPcResumeFault {
        #[error(transparent)]
        Store(#[from] HostedCheckpointError),
        #[error(transparent)]
        Disk(#[from] CheckpointFault),
        #[error("the PC checkpoint has no machine state")]
        MissingState,
        #[error(transparent)]
        Machine(#[from] PcResumeFault<HostedStateError>),
    }

    /// Stage RAM and decode the PC under its checkpoint leases, then attach a
    /// private runtime fork for each IDE disk and mounted floppy. The state
    /// carrier can be any occupied IDE or floppy slot and the source QCOW2 snapshots
    /// remain available.
    pub fn resume_hosted_pc_checkpoint(
        checkpoint: &mut HostedCheckpoint,
        fork_directory: &Path,
        inputs: PcResumeInputs<'_>,
        scratch: &mut [u8],
    ) -> Result<Box<Emulator>, HostedPcResumeFault> {
        resume_hosted_pc_checkpoint_for_export(checkpoint, fork_directory, inputs, scratch)
            .map(PcResumedCheckpoint::into_machine)
    }

    /// Resume on private disk forks and retain the information needed to export to QEMU.
    pub fn resume_hosted_pc_checkpoint_for_export(
        checkpoint: &mut HostedCheckpoint,
        fork_directory: &Path,
        inputs: PcResumeInputs<'_>,
        scratch: &mut [u8],
    ) -> Result<PcResumedCheckpoint, HostedPcResumeFault> {
        let mut set = checkpoint_set(checkpoint)?;
        inputs.require_slots(&set)?;
        let prepared = set.inspect(|carrier| load_pc_checkpoint(carrier, inputs, scratch))?;
        let disks = checkpoint.fork_for_runtime(fork_directory, scratch)?;
        let set = checkpoint_set(checkpoint)?;
        let disks = bind_runtime_disks(&set, disks)?;
        Ok(prepared.activate(set, disks)?)
    }

    fn checkpoint_set(
        checkpoint: &mut HostedCheckpoint,
    ) -> Result<CheckpointSet<'_, HostedCheckpointDisk>, HostedPcResumeFault> {
        checkpoint
            .validate()?
            .ok_or(HostedPcResumeFault::MissingState)
    }
}

#[cfg(feature = "std")]
pub use hosted::{
    HostedPcResumeFault, resume_hosted_pc_checkpoint, resume_hosted_pc_checkpoint_for_export,
};

fn load_pc_checkpoint<D: ReadCheckpointState>(
    carrier: &mut StateCarrier<'_, D>,
    inputs: PcResumeInputs<'_>,
    scratch: &mut [u8],
) -> Result<PreparedPc, PcResumeFault<D::Error>> {
    if scratch.len() < PAGE_BYTES {
        return Err(PcResumeFault::Scratch {
            required: ByteCount::new(PAGE_BYTES as u64),
            supplied: ByteCount::new(scratch.len() as u64),
        });
    }
    let bytes = inputs.memory.guest_bytes();
    if !(1024 * 1024..=BX_PCI_HOLE_START.get() as usize).contains(&bytes)
        || !bytes.is_multiple_of(PAGE_BYTES)
    {
        return Err(PcResumeFault::MemorySize {
            found: ByteCount::new(bytes as u64),
        });
    }
    if !(65536..=BIOS_MAX_BYTES).contains(&inputs.bios.len())
        || !inputs.bios.len().is_multiple_of(65536)
    {
        return Err(PcResumeFault::BiosSize {
            found: ByteCount::new(inputs.bios.len() as u64),
        });
    }
    if inputs.ips.per_second() == 0 {
        return Err(PcResumeFault::InstructionRate);
    }
    let cpu_params = BxParams::default()
        .with_cpu_population(
            inputs.cpu_topology.as_native(),
            inputs.cpu_topology.reserved_population(),
            qemu64_cpu_model().topology_limits(),
        )
        .map_err(PcResumeFault::CpuTopology)?;
    let config = EmulatorConfig {
        memory: inputs.memory,
        ips: inputs.ips,
        cpu_params,
        ..EmulatorConfig::default()
    };
    let mut machine = MachineBuilder::new(config)
        .cpu_model(qemu64_cpu_model)
        .bios(inputs.bios)
        .build()
        .map_err(PcResumeFault::Build)?;
    for (slot, optical) in AtaSlot::ALL.into_iter().zip(inputs.optical) {
        if let Some(optical) = optical {
            machine
                .device_manager
                .ide
                .drives
                .attach_qemu_cdrom(slot, optical);
        }
    }
    machine
        .service_scheduler_boundary(0)
        .map_err(PcResumeFault::Mapping)?;
    let mut sink = PcLoad {
        machine,
        bios: inputs.bios,
        ram_pages: PageCoverage::new(bytes),
        bios_pages: PageCoverage::new(inputs.bios.len()),
        option_pages: PageCoverage::new(OPTION_ROM_BYTES),
        firmware: inputs.firmware,
        state: PcCheckpointSections::with_cpu_topology(inputs.cpu_topology),
        blocks: Vec::new(),
    };
    let source = BoundedReader::new(
        ByteCount::new(carrier.length().bytes()),
        |at: StreamOffset, out: &mut [u8]| carrier.read(StateOffset::from_bytes(at.bytes()), out),
    );
    let mut sections = alloc::vec![None; inputs.cpu_topology.checkpoint_section_capacity()];
    let inventory = decode_checkpoint(
        source,
        pc_checkpoint_decode_options(),
        scratch,
        &mut sections,
        &mut sink,
    )
    .map_err(PcResumeFault::Stream)?;
    let layout = PcCaptureLayout {
        ram: sink.blocks,
        ram_id: inventory.prefix().ram_section().id(),
        devices: inventory.sections().iter().flatten().copied().collect(),
        firmware: sink.firmware.capture_pages(),
    };
    Ok(PreparedPc {
        machine: sink.machine,
        state: sink.state,
        firmware: sink.firmware,
        disk_geometry: inputs.disk_geometry,
        layout,
    })
}

struct PageCoverage {
    seen: Box<[bool]>,
    remaining: usize,
}

impl PageCoverage {
    fn new(bytes: usize) -> Self {
        let count = bytes / PAGE_BYTES;
        Self {
            seen: vec![false; count].into_boxed_slice(),
            remaining: count,
        }
    }

    fn check_size(&self, region: PcMemoryRegion, block: RamBlock) -> Result<(), PcLoadFault> {
        let expected = ByteCount::new((self.seen.len() * PAGE_BYTES) as u64);
        if block.length() != expected {
            return Err(PcLoadFault::RegionSize {
                region,
                expected,
                found: block.length(),
            });
        }
        Ok(())
    }

    fn mark(&mut self, offset: RamPageOffset) {
        // Addresses in these three blocks have already been checked by the
        // RAM decoder against the registered length and fixed page size.
        let seen = &mut self.seen[offset.bytes() as usize / PAGE_BYTES];
        if !core::mem::replace(seen, true) {
            self.remaining -= 1;
        }
    }

    fn require_complete(&self, region: PcMemoryRegion) -> Result<(), PcLoadFault> {
        if self.remaining == 0 {
            return Ok(());
        }
        Err(PcLoadFault::MissingPages {
            region,
            missing: ItemCount::new(self.remaining),
        })
    }
}

struct PcLoad<'a> {
    machine: Box<Emulator>,
    bios: &'a [u8],
    ram_pages: PageCoverage,
    bios_pages: PageCoverage,
    option_pages: PageCoverage,
    firmware: PcFirmwareMemory,
    state: PcCheckpointSections,
    blocks: Vec<RamBlock>,
}

impl CheckpointSink for PcLoad<'_> {
    type Fault = PcLoadFault;

    fn ram_block(&mut self, block: RamBlock) -> Result<(), PcLoadFault> {
        match block.name().as_bytes() {
            b"pc.ram" => self.ram_pages.check_size(PcMemoryRegion::Ram, block),
            b"pc.bios" => self.bios_pages.check_size(PcMemoryRegion::Bios, block),
            b"pc.rom" => self
                .option_pages
                .check_size(PcMemoryRegion::OptionRom, block),
            _ if self.firmware.register(block)? => Ok(()),
            _ => Err(PcLoadFault::UnsupportedRamBlock {
                name: *block.name(),
            }),
        }?;
        self.blocks.push(block);
        Ok(())
    }

    fn ram_page(&mut self, page: RamPage<'_>) -> Result<(), PcLoadFault> {
        let offset = page.offset();
        match page.name().as_bytes() {
            b"pc.ram" => {
                let region = PcMemoryRegion::Ram;
                let written = self
                    .machine
                    .memory
                    .write_ram_with_mask(
                        BxPhyAddress::new(offset.bytes()),
                        page.data(),
                        A20Mask::OPEN,
                    )
                    .map_err(|source| PcLoadFault::Memory {
                        region,
                        offset,
                        source,
                    })?;
                if written != page.data().len() {
                    return Err(PcLoadFault::Memory {
                        region,
                        offset,
                        source: crate::memory::MemoryError::RamImageOutOfRange.into(),
                    });
                }
                self.ram_pages.mark(offset);
            }
            b"pc.bios" => {
                let start = offset.bytes() as usize;
                if self.bios[start..start + page.data().len()] != *page.data() {
                    return Err(PcLoadFault::BiosMismatch { offset });
                }
                self.bios_pages.mark(offset);
            }
            b"pc.rom" => {
                self.machine
                    .memory
                    .restore_qemu_option_rom(offset, page.data())
                    .map_err(|source| PcLoadFault::Memory {
                        region: PcMemoryRegion::OptionRom,
                        offset,
                        source,
                    })?;
                self.option_pages.mark(offset);
            }
            _ if self.firmware.load(page)? => {}
            _ => return Err(PcLoadFault::UnsupportedRamBlock { name: *page.name() }),
        }
        Ok(())
    }

    fn complete_section<R: SnapRead>(
        &mut self,
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> Result<(), SnapError<PcLoadFault, R::Error>> {
        self.state
            .complete_section(section, source)
            .map_err(|error| error.map_fault(PcLoadFault::State))
    }

    fn finish(&mut self, inventory: &CheckpointInventory<'_>) -> Result<(), PcLoadFault> {
        self.ram_pages.require_complete(PcMemoryRegion::Ram)?;
        self.bios_pages.require_complete(PcMemoryRegion::Bios)?;
        self.option_pages
            .require_complete(PcMemoryRegion::OptionRom)?;
        self.state.finish(inventory)?;
        Ok(())
    }
}

struct PreparedPc {
    machine: Box<Emulator>,
    state: PcCheckpointSections,
    firmware: PcFirmwareMemory,
    disk_geometry: PcIdeGeometry,
    layout: PcCaptureLayout,
}

impl PreparedPc {
    fn activate<D: ReadCheckpointState>(
        self,
        checkpoint: CheckpointSet<'_, D>,
        disks: RuntimeDisks,
    ) -> Result<PcResumedCheckpoint, PcResumeFault<D::Error>> {
        let prepared = checkpoint.prepare(|carrier| self.install(carrier, disks))?;
        Ok(prepared.activate(ActivatedCheckpoint::into_machine))
    }

    fn install<D: ReadCheckpointState>(
        self,
        carrier: &mut StateCarrier<'_, D>,
        disks: RuntimeDisks,
    ) -> Result<PcResumedCheckpoint, PcResumeFault<D::Error>> {
        use PcRequiredSection as Required;

        let Self {
            mut machine,
            state,
            firmware,
            disk_geometry,
            layout,
        } = self;
        if let Some(global) = state.global_state.map(|record| record.state()) {
            let normal_run_state = matches!(
                global.run_state,
                RunState::Paused | RunState::Running | RunState::SaveVm
            );
            let retrying_disk_dma = global.run_state == RunState::IoError
                && state
                    .ide
                    .as_ref()
                    .is_some_and(|ide| ide.has_disk_dma_recovery());
            if !(normal_run_state || retrying_disk_dma)
                || global.suspension == Suspension::Suspended
            {
                return Err(PcResumeFault::RunState(global));
            }
        }
        if state
            .vapic
            .as_ref()
            .is_some_and(|vapic| vapic.mode != VapicMode::Inactive)
        {
            return Err(PcResumeFault::Vapic);
        }
        if state
            .vmmouse
            .as_ref()
            .is_some_and(|mouse| mouse.queued_words() != 0 || mouse.status != u16::MAX)
        {
            return Err(PcResumeFault::VmMouse);
        }

        let timers = need(&state.timers, Required::Timer)?;
        let now =
            u64::try_from(timers.virtual_clock_offset).map_err(|_| PcResumeFault::VirtualClock)?;
        let cpu = need(&state.cpu, Required::Cpu)?;
        let apic = need(&state.local_apic, Required::LocalApic)?;
        let [dma8, dma16] = &state.dma;
        let [master, slave] = &state.pic;
        let slave = need(slave, Required::Pic(PicController::Slave))?;

        machine.restore_qemu_chipset(
            need(&state.i440fx, Required::I440Fx)?,
            need(&state.pci_host, Required::PciHost)?,
            need(&state.pci_bus, Required::PciBus)?,
            need(&state.piix3, Required::Piix3)?,
        )?;
        machine
            .service_scheduler_boundary(0)
            .map_err(PcResumeFault::Mapping)?;
        machine.restore_qemu_dma(
            need(dma8, Required::Dma(DmaController::EightBit))?,
            need(dma16, Required::Dma(DmaController::SixteenBit))?,
        )?;
        let fdc = need(&state.fdc, Required::Fdc)?;
        for (drive, disk) in FloppyDrive::ALL.into_iter().zip(disks.floppy) {
            if let Some(disk) = disk {
                machine.mount_qemu_floppy(drive, disk.into_attachment())?;
            }
        }
        machine
            .device_manager
            .floppy
            .validate_checkpoint_media(fdc)?;
        machine.restore_qemu_fdc(fdc, FloppyClockInstant::from_nanoseconds(now))?;
        machine.restore_qemu_rtc(
            need(&state.rtc, Required::Rtc)?,
            RtcClockInstant::from_nanoseconds(now),
        )?;
        machine.restore_qemu_pit(
            need(&state.pit, Required::Pit)?,
            *need(&state.pc_speaker, Required::PcSpeaker)?,
            PitInstant::from_nanoseconds(now),
        )?;
        machine.restore_qemu_hpet(
            need(&state.hpet, Required::Hpet)?,
            QemuVirtualClockDeadline::from_nanoseconds(now),
        )?;
        machine.restore_qemu_fw_cfg(
            need(&state.fw_cfg, Required::FwCfg)?,
            state.acpi_build.as_ref(),
            firmware,
        )?;
        machine.restore_qemu_pm_with_eeprom(
            need(&state.pm, Required::PiixPm)?,
            *need(&state.i2c, Required::I2c)?,
            QemuVirtualClockDeadline::from_nanoseconds(now),
            &state.smbus_eeprom,
        )?;
        for (slot, disk) in AtaSlot::ALL.into_iter().zip(disks.ide) {
            if let Some(disk) = disk {
                let geometry = disk_geometry
                    .geometry(slot)
                    .ok_or(PcResumeFault::MissingGeometry { slot })?;
                machine.attach_disk_image(slot, disk.into_attachment(), geometry);
            }
        }
        machine.restore_qemu_pic(need(master, Required::Pic(PicController::Master))?, slave)?;
        machine
            .restore_qemu_ide(need(&state.ide, Required::Ide)?, slave, |at, out| {
                carrier
                    .read(StateOffset::from_bytes(at.bytes()), out)
                    .map_err(|source| StreamError::Read {
                        at: Some(at),
                        source,
                    })
            })
            .map_err(PcResumeFault::Ide)?;
        machine.restore_qemu_ioapic(need(&state.ioapic, Required::IoApic)?)?;
        if let Some(serial) = &state.serial {
            machine.restore_qemu_serial(serial, QemuVirtualClockDeadline::from_nanoseconds(now))?;
        }
        install_processor(
            &mut machine,
            PcProcessor::Bootstrap,
            cpu,
            need(&state.cpu_common, Required::CpuCommon)?,
            apic,
            timers,
        )?;
        for processor in state.cpu_topology().application_processors() {
            let missing = |section| processor.missing_section(section);
            let records = state
                .application_records(processor)
                .ok_or_else(|| missing(Required::Cpu))?;
            install_processor(
                &mut machine,
                processor,
                records.cpu.as_ref().ok_or_else(|| missing(Required::Cpu))?,
                records
                    .cpu_common
                    .as_ref()
                    .ok_or_else(|| missing(Required::CpuCommon))?,
                records
                    .local_apic
                    .as_ref()
                    .ok_or_else(|| missing(Required::LocalApic))?,
                timers,
            )?;
        }
        machine.restore_qemu_pc_input(
            need(&state.ps2_keyboard, Required::Ps2Keyboard)?,
            need(&state.ps2_mouse, Required::Ps2Mouse)?,
            need(&state.pckbd, Required::Pckbd)?,
            need(&state.port92, Required::Port92)?,
        )?;
        Ok(PcResumedCheckpoint {
            machine,
            source: state,
            layout,
        })
    }
}

fn install_processor<E>(
    machine: &mut Emulator,
    processor: PcProcessor,
    cpu: &super::X86CpuState,
    common: &super::CpuCommonState,
    apic: &super::LocalApicState,
    timers: &super::TimerState,
) -> Result<(), PcResumeFault<E>> {
    let registers = cpu.architectural_registers(apic)?;
    let index = machine
        .qemu_processor_index(processor)
        .ok_or(LocalApicRestoreFault::NativeProfile)?;
    machine.restore_qemu_lapic_for_processor(processor, apic, timers)?;
    machine.cpu_mut_at(index).import_arch_state(&registers)?;
    machine.restore_qemu_cpu_runtime(processor, cpu, common, apic, timers)?;
    Ok(())
}

fn need<T>(value: &Option<T>, section: PcRequiredSection) -> Result<&T, PcStateFault> {
    value
        .as_ref()
        .ok_or(PcStateFault::MissingRequiredSection(section))
}
