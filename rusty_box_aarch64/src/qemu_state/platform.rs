use core::fmt;

use rusty_box_core::snap::qemu::configuration::MachineProfile;
use rusty_box_core::snap::qemu::firmware::{FirmwareConfiguration, FirmwareStateFault};
use rusty_box_core::snap::qemu::global_state::{GlobalState, GlobalStateFault};
use rusty_box_core::snap::qemu::ram::{RamBlock, RamPage};
use rusty_box_core::snap::qemu::{
    CheckpointInventory, CheckpointSink, DecodeFault, DecodeOptions, DeviceSection,
    DeviceSubsection, FramingFault, SectionReader, decode_checkpoint,
};
use rusty_box_core::snap::{ByteCount, SnapError, SnapRead};

use super::acpi_ged::GED;
use super::gic::GIC;
use super::gpex::{BUS, HOST, ROOT};
use super::pl011::PL011;
use super::pl031::PL031;
use super::virtio_blk::BLOCK;
use super::{
    ArmAcpiBuildFault, ArmAcpiBuildState, ArmCpuFault, ArmCpuSection, ArmGedFault, ArmGedSection,
    ArmGicFault, ArmGicSection, ArmPciBusSection, ArmPciFault, ArmPciHostSection,
    ArmPciRootSection, ArmRtcFault, ArmRtcSection, ArmUartFault, ArmUartSection,
    ArmVirtioBlockFault, ArmVirtioBlockSection,
};
use crate::board::FLASH_BANK_SIZE;

const TIMER: &[u8] = b"timer";
const ICOUNT: &[u8] = b"timer/icount";
const FLASH: &[u8] = b"pflash_cfi01";
const FLASH_WRITE: &[u8] = b"pflash_cfi01_blk_write";
const CPU_COMMON: &[u8] = b"cpu_common";
const EXCEPTION_INDEX: &[u8] = b"cpu_common/exception_index";
const CRASH_OCCURRED: &[u8] = b"cpu_common/crash_occurred";
const CPU: &[u8] = b"cpu";
const WRITE_BLOCK: usize = 4096;
const FLASH_NAMES: [&[u8]; 2] = [b"virt.flash0", b"virt.flash1"];

type ArmResult<T, E> = Result<T, SnapError<ArmCheckpointFault, E>>;

/// Decoded device state in one QEMU 11.2 `virt` checkpoint. The end marker
/// closes the device inventory independently of native restore eligibility.
pub struct ArmCheckpointInspection {
    pub clock: ArmClockState,
    pub flash: [FlashSection; 2],
    pub execution: ArmExecutionState,
    pub cpu: ArmCpuSection,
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
    pub global: GlobalState,
    pub first_unsupported: Option<DeviceSection>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmCheckpointFault {
    Cpu(ArmCpuFault),
    Gic(ArmGicFault),
    Uart(ArmUartFault),
    Rtc(ArmRtcFault),
    Pci(ArmPciFault),
    Ged(ArmGedFault),
    Firmware(FirmwareStateFault),
    VirtioBlock(ArmVirtioBlockFault),
    AcpiBuild(ArmAcpiBuildFault),
    Global(GlobalStateFault),
    Framing(FramingFault),
    SectionVersionOrInstance(DeviceSection),
    UnsupportedSection(DeviceSection),
    Subsection(DeviceSubsection),
    RepeatedSubsection(DeviceSubsection),
    MissingSection { name: &'static [u8], instance: u32 },
    FlashLength { instance: u32, length: ByteCount },
    FlashCommandCycle { instance: u32, cycle: u8 },
    FlashBufferRange { instance: u32, offset: u32 },
    MissingFlashRam { instance: u32 },
    NonzeroTimerReservedField,
}

impl fmt::Display for ArmCheckpointFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU Arm checkpoint: {self:?}")
    }
}

impl core::error::Error for ArmCheckpointFault {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Cpu(source) => Some(source),
            Self::Gic(source) => Some(source),
            Self::Uart(source) => Some(source),
            Self::Rtc(source) => Some(source),
            Self::Pci(source) => Some(source),
            Self::Ged(source) => Some(source),
            Self::Firmware(source) => Some(source),
            Self::VirtioBlock(source) => Some(source),
            Self::AcpiBuild(source) => Some(source),
            Self::Global(source) => Some(source),
            Self::Framing(source) => Some(source),
            _ => None,
        }
    }
}

/// The clock offsets for `timer` VMState v2 (`system/cpu-timers.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArmClockState {
    pub cpu_ticks_offset: i64,
    pub virtual_clock_offset_ns: i64,
    pub icount: Option<IcountState>,
}

/// Fixed-rate `timer/icount` v1. QEMU takes the shift from machine settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IcountState {
    pub bias_ns: i64,
    pub instructions: i64,
}

/// `cpu_common` v1 (`hw/core/cpu-system.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArmExecutionState {
    pub halted: u32,
    pub interrupt_request: u32,
    pub exception_index: Option<i32>,
    pub crash_occurred: Option<bool>,
}

/// One `pflash_cfi01` v1 command state. Flash contents are in RAM sections.
/// The QEMU `virt` wiring has two x16 devices per bank with a 4 KiB buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlashSection {
    pub cycle: u8,
    pub command: u8,
    pub status: u8,
    pub counter: u64,
    pub write_buffer: Option<FlashWriteBuffer>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlashWriteBuffer {
    pub offset: u32,
    pub bytes: [u8; WRITE_BLOCK],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmFlashRestoreFault {
    CommandCycle,
    CounterWidth,
    BufferedCommandState,
    BufferedBlock { at: crate::bus::RegOffset },
}

impl fmt::Display for ArmFlashRestoreFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU Arm flash restore: {self:?}")
    }
}

impl core::error::Error for ArmFlashRestoreFault {}

/// Read the QEMU Arm stream through the CPU and early board state using real
/// section boundaries. `scratch` holds a 4 KiB migration RAM page.
pub fn inspect_arm_checkpoint<R: SnapRead>(
    source: R,
    scratch: &mut [u8],
) -> Result<ArmCheckpointInspection, SnapError<DecodeFault<ArmCheckpointFault>, R::Error>> {
    inspect_arm_checkpoint_with_ram(source, scratch, |_| {})
}

/// As [`inspect_arm_checkpoint`], with a visitor for the RAM pages encountered
/// before the inspection boundary. The visitor borrows each decoded page
/// until it returns, and any collected data is provisional until inspection
/// succeeds.
pub fn inspect_arm_checkpoint_with_ram<R: SnapRead, F: FnMut(RamPage<'_>)>(
    source: R,
    scratch: &mut [u8],
    ram_page: F,
) -> Result<ArmCheckpointInspection, SnapError<DecodeFault<ArmCheckpointFault>, R::Error>> {
    let mut sections = [None; 17];
    let mut sink = ArmInspectionSink {
        ram_page,
        clock: None,
        flash: [None, None],
        flash_ram: [false, false],
        execution: None,
        cpu: None,
        gic: None,
        uart: None,
        rtc: None,
        pci_root: None,
        pci_host: None,
        pci_bus: None,
        ged: None,
        firmware: None,
        block: None,
        acpi_build: None,
        global: None,
    };
    let result = decode_checkpoint(
        source,
        DecodeOptions::new(MachineProfile::ArmVirtV11_2),
        scratch,
        &mut sections,
        &mut sink,
    );
    let first_unsupported = match result {
        Err(SnapError::Rejected(DecodeFault::Destination(
            ArmCheckpointFault::UnsupportedSection(section),
        ))) => Some(section),
        Err(error) => return Err(error),
        Ok(_) => None,
    };
    sink.into_inspection(first_unsupported)
        .map_err(|error| SnapError::Rejected(DecodeFault::Destination(error)))
}

struct ArmInspectionSink<F> {
    ram_page: F,
    clock: Option<ArmClockState>,
    flash: [Option<FlashSection>; 2],
    flash_ram: [bool; 2],
    execution: Option<ArmExecutionState>,
    cpu: Option<ArmCpuSection>,
    gic: Option<ArmGicSection>,
    uart: Option<ArmUartSection>,
    rtc: Option<ArmRtcSection>,
    pci_root: Option<ArmPciRootSection>,
    pci_host: Option<ArmPciHostSection>,
    pci_bus: Option<ArmPciBusSection>,
    ged: Option<ArmGedSection>,
    firmware: Option<FirmwareConfiguration>,
    block: Option<ArmVirtioBlockSection>,
    acpi_build: Option<ArmAcpiBuildState>,
    global: Option<GlobalState>,
}

impl<F> ArmInspectionSink<F> {
    fn into_inspection(
        self,
        first_unsupported: Option<DeviceSection>,
    ) -> Result<ArmCheckpointInspection, ArmCheckpointFault> {
        let [flash0, flash1] = self.flash;
        Ok(ArmCheckpointInspection {
            clock: self.clock.ok_or(missing(TIMER, 0))?,
            flash: [
                flash0.ok_or(missing(FLASH, 0))?,
                flash1.ok_or(missing(FLASH, 1))?,
            ],
            execution: self.execution.ok_or(missing(CPU_COMMON, 0))?,
            cpu: self.cpu.ok_or(missing(CPU, 0))?,
            gic: self.gic.ok_or(missing(GIC, 0))?,
            uart: self.uart.ok_or(missing(PL011, 0))?,
            rtc: self.rtc.ok_or(missing(PL031, 0))?,
            pci_root: self.pci_root.ok_or(missing(ROOT, 0))?,
            pci_host: self.pci_host.ok_or(missing(HOST, 0))?,
            pci_bus: self.pci_bus.ok_or(missing(BUS, 0))?,
            ged: self.ged.ok_or(missing(GED, 0))?,
            firmware: self.firmware.ok_or(missing(b"fw_cfg", 0))?,
            block: self.block.ok_or(missing(BLOCK, 0))?,
            acpi_build: self.acpi_build.ok_or(missing(b"virt_acpi_build", 0))?,
            global: self.global.ok_or(missing(b"globalstate", 0))?,
            first_unsupported,
        })
    }
}

impl<F: FnMut(RamPage<'_>)> CheckpointSink for ArmInspectionSink<F> {
    type Fault = ArmCheckpointFault;

    fn ram_block(&mut self, block: RamBlock) -> Result<(), Self::Fault> {
        for (instance, name) in FLASH_NAMES.into_iter().enumerate() {
            if block.name().as_bytes() == name {
                if block.length().bytes() != FLASH_BANK_SIZE {
                    return Err(ArmCheckpointFault::FlashLength {
                        instance: instance as u32,
                        length: block.length(),
                    });
                }
                self.flash_ram[instance] = true;
            }
        }
        Ok(())
    }

    fn ram_page(&mut self, page: RamPage<'_>) -> Result<(), Self::Fault> {
        (self.ram_page)(page);
        Ok(())
    }

    fn complete_section<R: SnapRead>(
        &mut self,
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> ArmResult<(), R::Error> {
        let (version, max_instance) = match section.name().as_bytes() {
            TIMER => (2, 0),
            FLASH => (1, 1),
            CPU_COMMON => (1, 0),
            CPU => {
                self.cpu = Some(
                    ArmCpuSection::read(section, source)
                        .map_err(|error| error.map_fault(ArmCheckpointFault::Cpu))?,
                );
                return Ok(());
            }
            GIC => {
                self.gic = Some(
                    ArmGicSection::read(section, source)
                        .map_err(|error| error.map_fault(ArmCheckpointFault::Gic))?,
                );
                return Ok(());
            }
            PL011 => {
                self.uart = Some(
                    ArmUartSection::read(section, source)
                        .map_err(|error| error.map_fault(ArmCheckpointFault::Uart))?,
                );
                return Ok(());
            }
            PL031 => {
                self.rtc = Some(
                    ArmRtcSection::read(section, source)
                        .map_err(|error| error.map_fault(ArmCheckpointFault::Rtc))?,
                );
                return Ok(());
            }
            ROOT => {
                self.pci_root = Some(
                    ArmPciRootSection::read(section, source)
                        .map_err(|error| error.map_fault(ArmCheckpointFault::Pci))?,
                );
                return Ok(());
            }
            HOST => {
                self.pci_host = Some(
                    ArmPciHostSection::read(section, source)
                        .map_err(|error| error.map_fault(ArmCheckpointFault::Pci))?,
                );
                return Ok(());
            }
            BUS => {
                self.pci_bus = Some(
                    ArmPciBusSection::read(section, source)
                        .map_err(|error| error.map_fault(ArmCheckpointFault::Pci))?,
                );
                return Ok(());
            }
            GED => {
                self.ged = Some(
                    ArmGedSection::read(section, source)
                        .map_err(|error| error.map_fault(ArmCheckpointFault::Ged))?,
                );
                return Ok(());
            }
            b"fw_cfg" => {
                self.firmware = Some(
                    FirmwareConfiguration::read(section, source)
                        .map_err(|error| error.map_fault(ArmCheckpointFault::Firmware))?,
                );
                return Ok(());
            }
            BLOCK => {
                self.block = Some(
                    ArmVirtioBlockSection::read(section, source)
                        .map_err(|error| error.map_fault(ArmCheckpointFault::VirtioBlock))?,
                );
                return Ok(());
            }
            b"virt_acpi_build" => {
                self.acpi_build = Some(
                    ArmAcpiBuildState::read(section, source)
                        .map_err(|error| error.map_fault(ArmCheckpointFault::AcpiBuild))?,
                );
                return Ok(());
            }
            b"globalstate" => {
                self.global = Some(
                    GlobalState::read(section, source)
                        .map_err(|error| error.map_fault(ArmCheckpointFault::Global))?,
                );
                return Ok(());
            }
            _ => {
                return Err(SnapError::Rejected(ArmCheckpointFault::UnsupportedSection(
                    *section,
                )));
            }
        };
        let instance = section.instance().wire();
        if section.version().wire() != version || instance > max_instance {
            return Err(SnapError::Rejected(
                ArmCheckpointFault::SectionVersionOrInstance(*section),
            ));
        }
        match section.name().as_bytes() {
            TIMER => self.clock = Some(read_clock(source)?),
            FLASH => {
                if !self.flash_ram[instance as usize] {
                    return Err(SnapError::Rejected(ArmCheckpointFault::MissingFlashRam {
                        instance,
                    }));
                }
                self.flash[instance as usize] = Some(read_flash(source, instance)?);
            }
            CPU_COMMON => self.execution = Some(read_execution(source)?),
            _ => {
                return Err(SnapError::Rejected(ArmCheckpointFault::UnsupportedSection(
                    *section,
                )));
            }
        }
        Ok(())
    }

    fn finish(&mut self, _: &CheckpointInventory<'_>) -> Result<(), Self::Fault> {
        Ok(())
    }
}

const fn missing(name: &'static [u8], instance: u32) -> ArmCheckpointFault {
    ArmCheckpointFault::MissingSection { name, instance }
}

fn read_clock<R: SnapRead>(source: &mut SectionReader<R>) -> ArmResult<ArmClockState, R::Error> {
    let cpu_ticks_offset = source.read_be_u64()? as i64;
    if source.read_be_u64()? != 0 {
        return Err(SnapError::Rejected(
            ArmCheckpointFault::NonzeroTimerReservedField,
        ));
    }
    let virtual_clock_offset_ns = source.read_be_u64()? as i64;
    let icount = if let Some(subsection) = read_subsection(source, TIMER)? {
        if subsection.name().as_bytes() != ICOUNT || subsection.version().wire() != 1 {
            return Err(SnapError::Rejected(ArmCheckpointFault::Subsection(
                subsection,
            )));
        }
        let state = IcountState {
            bias_ns: source.read_be_u64()? as i64,
            instructions: source.read_be_u64()? as i64,
        };
        if let Some(subsection) = read_subsection(source, TIMER)? {
            let fault = if subsection.name().as_bytes() == ICOUNT {
                ArmCheckpointFault::RepeatedSubsection(subsection)
            } else {
                ArmCheckpointFault::Subsection(subsection)
            };
            return Err(SnapError::Rejected(fault));
        }
        Some(state)
    } else {
        None
    };
    Ok(ArmClockState {
        cpu_ticks_offset,
        virtual_clock_offset_ns,
        icount,
    })
}

fn read_flash<R: SnapRead>(
    source: &mut SectionReader<R>,
    instance: u32,
) -> ArmResult<FlashSection, R::Error> {
    let cycle = source.read_u8()?;
    if cycle > 3 {
        return Err(SnapError::Rejected(ArmCheckpointFault::FlashCommandCycle {
            instance,
            cycle,
        }));
    }
    let command = source.read_u8()?;
    let status = source.read_u8()?;
    let counter = source.read_be_u64()?;
    let mut write_buffer = None;
    while let Some(subsection) = read_subsection(source, FLASH)? {
        if subsection.name().as_bytes() != FLASH_WRITE || subsection.version().wire() != 1 {
            return Err(SnapError::Rejected(ArmCheckpointFault::Subsection(
                subsection,
            )));
        }
        if write_buffer.is_some() {
            return Err(SnapError::Rejected(ArmCheckpointFault::RepeatedSubsection(
                subsection,
            )));
        }
        let mut bytes = [0; WRITE_BLOCK];
        source.read_bytes(&mut bytes)?;
        let offset = source.read_be_u32()?;
        if u64::from(offset) >= FLASH_BANK_SIZE || !(offset as usize).is_multiple_of(WRITE_BLOCK) {
            return Err(SnapError::Rejected(ArmCheckpointFault::FlashBufferRange {
                instance,
                offset,
            }));
        }
        write_buffer = Some(FlashWriteBuffer { offset, bytes });
    }
    Ok(FlashSection {
        cycle,
        command,
        status,
        counter,
        write_buffer,
    })
}

fn read_execution<R: SnapRead>(
    source: &mut SectionReader<R>,
) -> ArmResult<ArmExecutionState, R::Error> {
    let mut state = ArmExecutionState {
        halted: source.read_be_u32()?,
        interrupt_request: source.read_be_u32()?,
        exception_index: None,
        crash_occurred: None,
    };
    while let Some(subsection) = read_subsection(source, CPU_COMMON)? {
        if subsection.version().wire() != 1 {
            return Err(SnapError::Rejected(ArmCheckpointFault::Subsection(
                subsection,
            )));
        }
        match subsection.name().as_bytes() {
            EXCEPTION_INDEX if state.exception_index.is_none() => {
                state.exception_index = Some(source.read_be_u32()? as i32)
            }
            CRASH_OCCURRED if state.crash_occurred.is_none() => {
                state.crash_occurred = Some(source.read_bool()?)
            }
            EXCEPTION_INDEX | CRASH_OCCURRED => {
                return Err(SnapError::Rejected(ArmCheckpointFault::RepeatedSubsection(
                    subsection,
                )));
            }
            _ => {
                return Err(SnapError::Rejected(ArmCheckpointFault::Subsection(
                    subsection,
                )));
            }
        }
    }
    Ok(state)
}

fn read_subsection<R: SnapRead>(
    source: &mut SectionReader<R>,
    parent: &[u8],
) -> ArmResult<Option<DeviceSubsection>, R::Error> {
    source
        .read_subsection(parent)
        .map_err(|error| error.map_fault(ArmCheckpointFault::Framing))
}
