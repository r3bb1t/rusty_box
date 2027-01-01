//! Encode a resumed i440FX PC at a native execution boundary.

use alloc::boxed::Box;
use alloc::vec::Vec;

use rusty_box_core::snap::qemu::configuration::MachineProfile;
use rusty_box_core::snap::qemu::ram::{RamBlock, RamBlockName, RamPageOffset};
use rusty_box_core::snap::qemu::{
    CheckpointLayout, CheckpointSource, DeviceSection, EncodeFault, EncodeOptions, FramingFault,
    MigrationInstanceId, MigrationSectionId, MigrationSectionVersion, encode_checkpoint,
};
use rusty_box_core::snap::{SnapError, SnapWrite};

use super::{
    DmaRestoreFault, HpetCaptureFault, IdeCaptureFault, IoApicRestoreFault, PcCheckpointSections,
    PcInputRestoreFault, PcProcessor, PcProcessorCaptureFault, PcProcessorSections,
    PcRequiredSection, PcSerialCaptureFault, PcStateFault, PciChipsetRestoreFault, PicRestoreFault,
    PitCaptureFault, PmCaptureFault, RtcCaptureFault,
};
use crate::Emulator;
use crate::cpu::CpuError;
use crate::iodev::fw_cfg::PcFirmwarePages;

pub(super) struct PcCaptureLayout {
    pub(super) ram: Vec<RamBlock>,
    pub(super) ram_id: MigrationSectionId,
    pub(super) devices: Vec<DeviceSection>,
    pub(super) firmware: PcFirmwarePages,
}

/// A resumed i440FX machine and the stream layout needed to export it to QEMU.
pub struct PcResumedCheckpoint {
    pub(super) machine: Box<Emulator>,
    pub(super) source: PcCheckpointSections,
    pub(super) layout: PcCaptureLayout,
}

#[derive(Debug, thiserror::Error)]
pub enum PcCheckpointExportFault<E> {
    #[error(transparent)]
    State(#[from] PcCaptureFault),
    #[error("could not encode the PC checkpoint: {0}")]
    Stream(SnapError<EncodeFault<PcCaptureSourceFault>, E>),
}

#[derive(Debug, thiserror::Error)]
pub enum PcCaptureFault {
    #[error("the source checkpoint is missing {section:?} for {processor:?}")]
    MissingProcessor {
        processor: PcProcessor,
        section: PcRequiredSection,
    },
    #[error("required capture data is missing for {0:?}")]
    Missing(PcRequiredSection),
    #[error("the PC reset while settling the capture boundary")]
    Reset,
    #[error("the PC powered off before capture")]
    PoweredOff,
    #[error("the PC could not settle at a capture boundary: {0}")]
    Boundary(CpuError),
    #[error("mounted floppy media requires its own checkpoint generation")]
    FloppyMedia,
    #[error("the PC has an external MMIO device without QEMU VMState support")]
    ExternalMmio,
    #[error("the migration stream has no free section ID")]
    SectionId,
    #[error("an EEPROM section could not be added: {0}")]
    Section(FramingFault),
    #[error(transparent)]
    Processor(#[from] PcProcessorCaptureFault),
    #[error("the processors disagree on the machine-wide QEMU timer record")]
    ProcessorClock,
    #[error(transparent)]
    Chipset(#[from] PciChipsetRestoreFault),
    #[error(transparent)]
    Dma(#[from] DmaRestoreFault),
    #[error(transparent)]
    Rtc(#[from] RtcCaptureFault),
    #[error(transparent)]
    Ide(#[from] IdeCaptureFault),
    #[error(transparent)]
    PowerManagement(#[from] PmCaptureFault),
    #[error(transparent)]
    Pic(#[from] PicRestoreFault),
    #[error(transparent)]
    IoApic(#[from] IoApicRestoreFault),
    #[error(transparent)]
    Hpet(#[from] HpetCaptureFault),
    #[error(transparent)]
    Pit(#[from] PitCaptureFault),
    #[error(transparent)]
    Input(#[from] PcInputRestoreFault),
    #[error(transparent)]
    Serial(#[from] PcSerialCaptureFault),
}

#[derive(Debug, thiserror::Error)]
pub enum PcCaptureSourceFault {
    #[error("could not read {block:?} page {offset:?}: {source}")]
    Memory {
        block: RamBlockName,
        offset: RamPageOffset,
        source: crate::Error,
    },
    #[error("no firmware data for {block:?} page {offset:?}")]
    Firmware {
        block: RamBlockName,
        offset: RamPageOffset,
    },
    #[error(transparent)]
    Device(#[from] PcStateFault),
}

impl PcResumedCheckpoint {
    pub fn machine(&self) -> &Emulator {
        &self.machine
    }

    pub fn machine_mut(&mut self) -> &mut Emulator {
        &mut self.machine
    }

    pub fn into_machine(self) -> Box<Emulator> {
        self.machine
    }

    /// Emit the running PC's RAM and device state. Stage the disks at the same
    /// boundary before publishing the checkpoint. Keep the same optical media
    /// attached when loading the stream in QEMU. For mounted floppy media,
    /// use coordinated checkpoint publication to stage the media and state.
    pub fn write_qemu_checkpoint<W: SnapWrite>(
        &mut self,
        target: &mut W,
        scratch: &mut [u8],
    ) -> Result<(), PcCheckpointExportFault<W::Error>> {
        if self.machine.device_manager.floppy.has_mounted_media() {
            return Err(PcCaptureFault::FloppyMedia.into());
        }
        self.settle_for_export()?;
        self.write_settled_checkpoint(target, scratch)
    }

    fn settle_for_export(&mut self) -> Result<(), PcCaptureFault> {
        if !self.machine.cpu().mmio.is_empty() {
            return Err(PcCaptureFault::ExternalMmio);
        }
        if self
            .machine
            .service_scheduler_boundary(0)
            .map_err(PcCaptureFault::Boundary)?
        {
            return Err(PcCaptureFault::Reset);
        }
        if self.machine.qemu_checkpoint_powered_off() {
            return Err(PcCaptureFault::PoweredOff);
        }
        Ok(())
    }

    fn write_settled_checkpoint<W: SnapWrite>(
        &mut self,
        target: &mut W,
        scratch: &mut [u8],
    ) -> Result<(), PcCheckpointExportFault<W::Error>> {
        let state = self.capture_devices()?;
        let mut devices = self.layout.devices.clone();
        self.update_eeprom_sections(&state, &mut devices)?;
        encode_checkpoint(
            target,
            EncodeOptions {
                profile: MachineProfile::PcI440FxV11_2,
                ram_section: self.layout.ram_id,
                description: Some(br#"{"page_size":4096,"devices":[]}"#),
            },
            CheckpointLayout {
                ram: &self.layout.ram,
                devices: &devices,
            },
            scratch,
            &mut PcExportSource {
                machine: &mut self.machine,
                firmware: &self.layout.firmware,
                state: &state,
            },
        )
        .map_err(PcCheckpointExportFault::Stream)
    }

    fn update_eeprom_sections(
        &self,
        state: &PcCheckpointSections,
        devices: &mut Vec<DeviceSection>,
    ) -> Result<(), PcCaptureFault> {
        devices.retain(|section| {
            section.name().as_bytes() != b"smbus-eeprom"
                || state.smbus_eeprom[section.instance().wire() as usize].is_some()
        });
        let mut last_id = devices
            .iter()
            .map(|record| record.id().wire())
            .chain(core::iter::once(self.layout.ram_id.wire()))
            .max()
            .unwrap_or_default();
        for (slot, eeprom) in state.smbus_eeprom.iter().enumerate() {
            let instance = MigrationInstanceId::from_wire(slot as u32);
            if eeprom.is_none()
                || devices.iter().any(|section| {
                    section.name().as_bytes() == b"smbus-eeprom" && section.instance() == instance
                })
            {
                continue;
            }
            last_id = last_id.checked_add(1).ok_or(PcCaptureFault::SectionId)?;
            let section = DeviceSection::new(
                MigrationSectionId::from_wire(last_id),
                b"smbus-eeprom",
                instance,
                MigrationSectionVersion::from_wire(1),
            )
            .map_err(PcCaptureFault::Section)?;
            devices.push(section);
        }
        Ok(())
    }

    fn capture_devices(&mut self) -> Result<PcCheckpointSections, PcCaptureFault> {
        use PcRequiredSection as Required;

        let source = &self.source;
        let machine = &mut self.machine;
        let processor = machine.capture_qemu_processor_for(
            PcProcessor::Bootstrap,
            required(&source.cpu, Required::Cpu)?.clone(),
        )?;
        let topology = source.cpu_topology();
        let mut applications = [const { None }; super::MAX_PC_PROCESSORS - 1];
        for (slot, id) in applications
            .iter_mut()
            .zip(topology.application_processors())
        {
            let missing = || PcCaptureFault::MissingProcessor {
                processor: id,
                section: Required::Cpu,
            };
            let template = source
                .application_records(id)
                .and_then(|records| records.cpu.as_ref())
                .ok_or_else(missing)?;
            let capture = machine.capture_qemu_processor_for(id, template.clone())?;
            if capture.timers != processor.timers {
                return Err(PcCaptureFault::ProcessorClock);
            }
            *slot = Some(PcProcessorSections {
                local_apic: Some(capture.local_apic),
                cpu_common: Some(capture.common),
                cpu: Some(capture.cpu),
            });
        }
        let [
            application_processor,
            additional_application_processors @ ..,
        ] = applications;
        let chipset = machine.capture_qemu_chipset()?;
        let dma = machine.capture_qemu_dma()?.map(Some);
        let fdc = machine
            .capture_qemu_fdc()
            .cloned()
            .ok_or(PcCaptureFault::Missing(Required::Fdc))?;
        let rtc = machine.capture_qemu_rtc()?;
        let ide = machine.capture_qemu_ide(required(&source.ide, Required::Ide)?)?;
        let pm = machine.capture_qemu_pm()?;
        let pit = machine.capture_qemu_pit()?;
        let input = machine.capture_qemu_pc_input()?;
        let fw_cfg = machine
            .capture_qemu_fw_cfg(required(&source.fw_cfg, Required::FwCfg)?.clone())
            .ok_or(PcCaptureFault::Missing(Required::FwCfg))?;
        let serial = source
            .serial
            .as_ref()
            .map(|_| machine.capture_qemu_serial())
            .transpose()?;
        Ok(PcCheckpointSections {
            topology: Some(topology),
            local_apic: Some(processor.local_apic),
            timers: Some(processor.timers),
            cpu_common: Some(processor.common),
            cpu: Some(processor.cpu),
            application_processor,
            additional_application_processors,
            vapic: source.vapic.clone(),
            i440fx: Some(chipset.i440fx),
            pci_host: Some(chipset.pci_host),
            pci_bus: Some(chipset.pci_bus),
            fw_cfg: Some(fw_cfg),
            dma,
            fdc: Some(fdc),
            rtc: Some(rtc),
            ide: Some(ide),
            i2c: Some(pm.bus),
            pm: Some(pm.controller),
            smbus_eeprom: pm.eeprom,
            piix3: Some(chipset.piix3),
            pic: machine.capture_qemu_pic()?.map(Some),
            ioapic: Some(machine.capture_qemu_ioapic()?),
            hpet: Some(machine.capture_qemu_hpet()?),
            pit: Some(pit.counters),
            pc_speaker: Some(pit.speaker),
            ps2_keyboard: Some(input.keyboard),
            ps2_mouse: Some(input.mouse),
            pckbd: Some(input.controller),
            port92: Some(input.port92),
            serial,
            vmmouse: source.vmmouse.clone(),
            acpi_build: source.acpi_build,
            global_state: source.global_state.map(|record| record.paused()),
        })
    }
}

fn required<T>(value: &Option<T>, section: PcRequiredSection) -> Result<&T, PcCaptureFault> {
    value.as_ref().ok_or(PcCaptureFault::Missing(section))
}

struct PcExportSource<'a> {
    machine: &'a mut Emulator,
    firmware: &'a PcFirmwarePages,
    state: &'a PcCheckpointSections,
}

impl CheckpointSource for PcExportSource<'_> {
    type Fault = PcCaptureSourceFault;

    fn read_ram_page(
        &mut self,
        block: &RamBlock,
        offset: RamPageOffset,
        page: &mut [u8; 4096],
    ) -> Result<(), Self::Fault> {
        let memory = &mut self.machine.memory;
        let block_name = *block.name();
        match block_name.as_bytes() {
            b"pc.ram" => memory.read_qemu_ram_page(offset, page),
            b"pc.bios" => memory.read_qemu_rom_page(false, offset, page),
            b"pc.rom" => memory.read_qemu_rom_page(true, offset, page),
            _ if self.firmware.read(block, offset, page) => return Ok(()),
            _ => {
                return Err(PcCaptureSourceFault::Firmware {
                    block: block_name,
                    offset,
                });
            }
        }
        .map_err(|source| PcCaptureSourceFault::Memory {
            block: block_name,
            offset,
            source,
        })
    }

    fn write_device<W: SnapWrite>(
        &mut self,
        device: &DeviceSection,
        target: &mut W,
    ) -> Result<(), SnapError<Self::Fault, W::Error>> {
        self.state
            .write_section_with_ide_sources(device, target, |slot, at, out| {
                let bus = &self.machine.device_manager.ide.drives.channels[slot.channel()];
                let controller = &bus.drives[slot.drive()].controller;
                let active = match &bus.qemu_atapi_reply {
                    Some(reply) if usize::from(bus.drive_select) == slot.drive() => {
                        reply.pending_bytes()
                    }
                    _ => &controller.buffer[..controller.buffer_size],
                };
                let from = active.get(at.bytes() as usize..).unwrap_or_default();
                let count = from.len().min(out.len());
                out[..count].copy_from_slice(&from[..count]);
                // QEMU's fixed wire buffer is larger than a native ATA batch.
                out[count..].fill(0);
                Ok(())
            })
            .map_err(|error| error.map_fault(PcCaptureSourceFault::Device))
    }
}

#[cfg(feature = "std")]
mod hosted {
    use std::io::{self, Write};

    use rusty_box_bximage::checkpoint::DiskSlot;
    use rusty_box_bximage::disk::Attachment;
    use rusty_box_bximage::files::checkpoint::{
        CaptureRuntimeCheckpoint, RuntimeCheckpointError, RuntimeCheckpointStage,
        RuntimeStateWriter,
    };
    use rusty_box_core::snap::{StreamError, StreamResult};

    use super::*;
    use crate::emulator::AtaSlot;
    use crate::iodev::floppy::{FloppyDrive, FloppyFault};
    use crate::iodev::harddrv::DeviceType;

    #[derive(Debug, thiserror::Error)]
    pub enum HostedPcCaptureFault {
        #[error("no checkpoint carrier attachment at {slot:?}")]
        MissingCarrier { slot: DiskSlot },
        #[error(transparent)]
        Floppy(#[from] FloppyFault),
        #[error(transparent)]
        State(#[from] PcCheckpointExportFault<io::Error>),
    }

    impl CaptureRuntimeCheckpoint for PcResumedCheckpoint {
        type Error = HostedPcCaptureFault;

        fn capture_checkpoint(
            &mut self,
            stage: &mut RuntimeCheckpointStage<'_, '_>,
        ) -> Result<(), RuntimeCheckpointError<Self::Error>> {
            let carrier = stage.carrier_slot();
            if attachment(self.machine_mut(), carrier).is_none() {
                return Err(RuntimeCheckpointError::Machine(
                    HostedPcCaptureFault::MissingCarrier { slot: carrier },
                ));
            }
            // Flush disks only after device work has settled, so RAM and the
            // staged disk generations describe the same instruction boundary.
            self.settle_for_export().map_err(|error| {
                RuntimeCheckpointError::Machine(PcCheckpointExportFault::State(error).into())
            })?;
            self.machine
                .device_manager
                .floppy
                .validate_checkpoint_capture()
                .map_err(|error| RuntimeCheckpointError::Machine(error.into()))?;
            let disks = AtaSlot::ALL
                .into_iter()
                .map(AtaSlot::checkpoint_slot)
                .chain(
                    FloppyDrive::ALL
                        .into_iter()
                        .map(FloppyDrive::checkpoint_slot),
                );
            for slot in disks.filter(|slot| *slot != carrier) {
                if let Some(disk) = attachment(self.machine_mut(), slot) {
                    stage.stage_disk(slot, disk, disk.access())?;
                }
            }
            stage.stage_snapshot_carrier(|writer| {
                self.write_settled_checkpoint(&mut StateWriter(writer), &mut [0; 4096])?;
                attachment(self.machine_mut(), carrier)
                    .ok_or(HostedPcCaptureFault::MissingCarrier { slot: carrier })
            })?;
            Ok(())
        }
    }

    fn attachment(machine: &mut Emulator, slot: DiskSlot) -> Option<&mut Attachment> {
        if let Some(floppy) = FloppyDrive::from_checkpoint_slot(slot) {
            return machine
                .device_manager
                .floppy
                .checkpoint_attachment_mut(floppy);
        }
        let slot = AtaSlot::from_checkpoint_slot(slot)?;
        let drive =
            &mut machine.device_manager.ide.drives.channels[slot.channel()].drives[slot.drive()];
        if drive.device_type != DeviceType::Disk {
            return None;
        }
        drive.image_attachment_mut()
    }

    struct StateWriter<'a, 'file>(&'a mut RuntimeStateWriter<'file>);

    impl SnapWrite for StateWriter<'_, '_> {
        type Error = io::Error;

        fn write_bytes(&mut self, data: &[u8]) -> StreamResult<Self::Error> {
            self.0
                .write_all(data)
                .map_err(|source| StreamError::Write { at: None, source })
        }
    }
}

#[cfg(feature = "std")]
pub use hosted::HostedPcCaptureFault;
