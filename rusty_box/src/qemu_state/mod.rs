//! Selected QEMU 11.2 VMState sections for the single-vCPU x86-64 i440FX PC.
//!
//! The CPU, interrupt, clock, chipset and ISA DMA records are detached from
//! live emulators. A complete checkpoint also requires machine configuration,
//! RAM and the remaining device state.

#[macro_use]
mod wire;
mod chipset;
mod cpu;
mod dma;
mod hpet;
mod ide;
mod ioapic;
mod pic;
mod pit;
mod platform;
mod pm;
mod registers;
mod rtc;

use core::fmt;

pub use chipset::{
    FwCfgAcpiMemory, FwCfgState, I440FxState, PciBusState, PciHostState, Piix3State, VapicHandlers,
    VapicMode, VapicRomState, VapicState,
};
pub use cpu::{
    ControlState, ExtendedState, FloatingPointState, InterruptState, MachineCheckState, MtrrPair,
    MtrrState, ParavirtualClock, SegmentCache, SegmentState, SvmState, SystemCallState, X86CpuBody,
    X86CpuState, X87Environment, X87Register,
};
pub use dma::{DmaChannelState, DmaController, DmaState};
pub use hpet::{HpetComparatorState, HpetRestoreFault, HpetState, HpetTicks};
pub use ide::{
    IdeBusError, IdeBusState, IdeChannel, IdeChs, IdeDmaProgress, IdeDmaState, IdeDriveState,
    IdeFault, IdeMediaEvents, IdePioState, IdeRecovery, IdeRestoreFault, IdeRetryRange,
    IdeTaskFile, IdeTransferEnd, IdeTrayState, IdeUnit, PiixIdeState,
};
pub use ioapic::{IoApicRestoreFault, IoApicState};
pub use pic::{PicController, PicState};
pub(crate) use pit::QemuPitRuntime;
pub use pit::{PcSpeakerState, PitChannelState, PitFault, PitInstant, PitRestoreFault, PitState};
pub use platform::{
    ApicSipi, CpuCommonState, LocalApicBody, LocalApicRegister, LocalApicRestoreFault,
    LocalApicState, TimerState,
};
pub use pm::{
    AcpiCpuHotplug, AcpiCpuSelector, AcpiGpeState, AcpiMemorySlotSelector, AcpiPciBusSelector,
    AcpiPciHotplug, AcpiPciIndex, AcpiPciSlotEvents, AcpiPciSlotMask, AcpiPmRegisters, AcpiPmTicks,
    AcpiPmTimer, ApmState, I2cAddress, I2cBusState, I2cSelection, PiixPmState, PmSmbusState,
    PmSubsection, QemuVirtualClockDeadline, SmbusBlockIndex,
};
pub use registers::{RegisterImageFault, SegmentName};
pub use rtc::{RtcClockInstant, RtcClockProjection, RtcInterpolationFault, RtcState, RtcTimer};
use rusty_box_core::snap::qemu::ram::{RamBlock, RamPage};
use rusty_box_core::snap::qemu::{
    CheckpointInventory, CheckpointSink, DeviceSection, DeviceSubsection, FramingFault,
    MigrationSectionVersion, SectionReader,
};
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite};

/// Select the CPUID and ISA reference model for the single `qemu64`
/// processor exposed by QEMU 11.2 TCG on `pc-i440fx-11.2`. Complete PC
/// checkpoint continuation also requires the machine-check MSRs, firmware,
/// memory map, device state and clock configuration.
pub const fn qemu64_cpu_model() -> crate::cpu::CpuModel {
    crate::cpu::CpuModel::qemu64()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcStateFault {
    Framing(FramingFault),
    UnqualifiedMachine,
    UnsupportedSection {
        section: DeviceSection,
    },
    SectionInstance {
        section: DeviceSection,
    },
    SectionVersion {
        section: DeviceSection,
        expected: MigrationSectionVersion,
    },
    DuplicateSection {
        section: DeviceSection,
    },
    UnsupportedSubsection {
        subsection: DeviceSubsection,
    },
    SubsectionVersion {
        subsection: DeviceSubsection,
    },
    DuplicateSubsection {
        subsection: DeviceSubsection,
    },
    FloatingPointRegisterFormat {
        found: u16,
    },
    VapicMode {
        found: u32,
    },
    PciDeviceVersion {
        found: MigrationSectionVersion,
    },
    PciDeviceIdentity {
        vendor: u16,
        device: u16,
    },
    PciInterruptLevel {
        pin: u8,
        found: u32,
    },
    PciBusInterruptCount {
        found: i32,
    },
    DmaAddressShift {
        controller: DmaController,
        found: i32,
    },
    DmaByteFlipFlop {
        controller: DmaController,
        found: u8,
    },
    RtcIndex {
        found: u8,
    },
    RtcDeadline {
        timer: RtcTimer,
        found: i64,
    },
    Ide(IdeFault),
    Pit(PitFault),
    MissingPmSubsection(PmSubsection),
    PmTimerDeadline {
        found: i64,
    },
    HpetComparatorCount {
        found: u8,
    },
    HpetComparatorNumber {
        expected: u8,
        found: u8,
    },
    HpetDeadline {
        comparator: u8,
        found: i64,
    },
}

impl fmt::Display for PcStateFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "PC QEMU VMState: {self:?}")
    }
}

impl core::error::Error for PcStateFault {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Framing(fault) => Some(fault),
            _ => None,
        }
    }
}

pub type PcStateResult<T, E = core::convert::Infallible> = Result<T, SnapError<PcStateFault, E>>;

/// Decoded full records for the early PC snapshot sections. A caller can
/// inspect the records collected so far when a later device body is refused.
#[derive(Debug, Default)]
pub struct PcCheckpointSections {
    pub local_apic: Option<LocalApicState>,
    pub timers: Option<TimerState>,
    pub cpu_common: Option<CpuCommonState>,
    pub cpu: Option<X86CpuState>,
    pub vapic: Option<VapicState>,
    pub i440fx: Option<I440FxState>,
    pub pci_host: Option<PciHostState>,
    pub pci_bus: Option<PciBusState>,
    pub fw_cfg: Option<FwCfgState>,
    /// Eight-bit and sixteen-bit ISA controllers, in stream instance order.
    pub dma: [Option<DmaState>; 2],
    pub rtc: Option<RtcState>,
    pub ide: Option<PiixIdeState>,
    pub i2c: Option<I2cBusState>,
    pub pm: Option<PiixPmState>,
    pub piix3: Option<Piix3State>,
    pub pic: [Option<PicState>; 2],
    pub ioapic: Option<IoApicState>,
    pub hpet: Option<HpetState>,
    pub pit: Option<PitState>,
    pub pc_speaker: Option<PcSpeakerState>,
}

impl PcCheckpointSections {
    /// Decode one supported full record. The enclosing stream reader must
    /// verify the corresponding footer after this call.
    pub fn read_section<R: SnapRead>(
        &mut self,
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> PcStateResult<(), R::Error> {
        use wire::Wire;

        match section.name().as_bytes() {
            b"apic" => {
                check_section(section, 3, self.local_apic.is_some())?;
                self.local_apic = Some(LocalApicState::read(source)?);
            }
            b"timer" => {
                check_section(section, 2, self.timers.is_some())?;
                let timers = TimerState::read(source)?;
                if let Some(subsection) = read_subsection(source, b"timer")? {
                    return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                        subsection,
                    }));
                }
                self.timers = Some(timers);
            }
            b"cpu_common" => {
                check_section(section, 1, self.cpu_common.is_some())?;
                self.cpu_common = Some(CpuCommonState::read(source)?);
            }
            b"cpu" => {
                check_section(section, 12, self.cpu.is_some())?;
                self.cpu = Some(X86CpuState::read(source)?);
            }
            b"kvm-tpr-opt" => {
                check_section(section, 1, self.vapic.is_some())?;
                self.vapic = Some(VapicState::read(source)?);
            }
            b"0000:00:00.0/I440FX" => {
                check_section(section, 3, self.i440fx.is_some())?;
                self.i440fx = Some(I440FxState::read(source)?);
            }
            b"PCIHost" => {
                check_section(section, 1, self.pci_host.is_some())?;
                self.pci_host = Some(PciHostState::read(source)?);
            }
            b"PCIBUS" => {
                check_section(section, 1, self.pci_bus.is_some())?;
                self.pci_bus = Some(PciBusState::read(source)?);
            }
            b"fw_cfg" => {
                check_section(section, 2, self.fw_cfg.is_some())?;
                self.fw_cfg = Some(FwCfgState::read(source)?);
            }
            b"dma" => {
                let controller = match section.instance().wire() {
                    0 => DmaController::EightBit,
                    1 => DmaController::SixteenBit,
                    _ => {
                        return Err(SnapError::Rejected(PcStateFault::SectionInstance {
                            section: *section,
                        }));
                    }
                };
                let slot = &mut self.dma[controller.index()];
                check_version(section, 1, slot.is_some())?;
                *slot = Some(DmaState::read(source, controller)?);
            }
            b"mc146818rtc" => {
                check_section(section, 3, self.rtc.is_some())?;
                self.rtc = Some(RtcState::read(source)?);
            }
            b"0000:00:01.1/ide" => {
                check_section(section, 3, self.ide.is_some())?;
                self.ide = Some(PiixIdeState::read(source)?);
            }
            b"i2c_bus" => {
                check_section(section, 1, self.i2c.is_some())?;
                self.i2c = Some(I2cBusState::read(source)?);
            }
            b"0000:00:01.3/piix4_pm" => {
                check_section(section, 3, self.pm.is_some())?;
                self.pm = Some(PiixPmState::read(source)?);
            }
            b"0000:00:01.0/PIIX3" => {
                check_section(section, 3, self.piix3.is_some())?;
                self.piix3 = Some(Piix3State::read(source)?);
            }
            b"i8259" => {
                let (controller, slot) = match section.instance().wire() {
                    0 => (PicController::Master, &mut self.pic[0]),
                    1 => (PicController::Slave, &mut self.pic[1]),
                    _ => {
                        return Err(SnapError::Rejected(PcStateFault::SectionInstance {
                            section: *section,
                        }));
                    }
                };
                check_version(section, 1, slot.is_some())?;
                *slot = Some(PicState::read(source, controller)?);
            }
            b"ioapic" => {
                check_section(section, 3, self.ioapic.is_some())?;
                self.ioapic = Some(IoApicState::read(source)?);
            }
            b"hpet" => {
                check_section(section, 2, self.hpet.is_some())?;
                self.hpet = Some(HpetState::read(source)?);
            }
            b"i8254" => {
                check_section(section, 3, self.pit.is_some())?;
                self.pit = Some(PitState::read(source)?);
            }
            b"pcspk" => {
                check_section(section, 1, self.pc_speaker.is_some())?;
                self.pc_speaker = Some(PcSpeakerState::read(source)?);
            }
            _ => {
                return Err(SnapError::Rejected(PcStateFault::UnsupportedSection {
                    section: *section,
                }));
            }
        }
        Ok(())
    }
}

impl CheckpointSink for PcCheckpointSections {
    type Fault = PcStateFault;

    fn ram_block(&mut self, _block: RamBlock) -> Result<(), Self::Fault> {
        Ok(())
    }

    fn ram_page(&mut self, _page: RamPage<'_>) -> Result<(), Self::Fault> {
        Ok(())
    }

    fn complete_section<R: SnapRead>(
        &mut self,
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> PcStateResult<(), R::Error> {
        self.read_section(section, source)
    }

    fn finish(&mut self, _inventory: &CheckpointInventory<'_>) -> Result<(), Self::Fault> {
        Err(PcStateFault::UnqualifiedMachine)
    }
}

fn check_section<E>(section: &DeviceSection, version: u32, exists: bool) -> PcStateResult<(), E> {
    if section.instance().wire() != 0 {
        return Err(SnapError::Rejected(PcStateFault::SectionInstance {
            section: *section,
        }));
    }
    check_version(section, version, exists)
}

fn check_version<E>(section: &DeviceSection, version: u32, exists: bool) -> PcStateResult<(), E> {
    let expected = MigrationSectionVersion::from_wire(version);
    if section.version() != expected {
        return Err(SnapError::Rejected(PcStateFault::SectionVersion {
            section: *section,
            expected,
        }));
    }
    if exists {
        return Err(SnapError::Rejected(PcStateFault::DuplicateSection {
            section: *section,
        }));
    }
    Ok(())
}

fn read_subsection<R: SnapRead>(
    source: &mut SectionReader<R>,
    parent: &[u8],
) -> PcStateResult<Option<DeviceSubsection>, R::Error> {
    source
        .read_subsection(parent)
        .map_err(|error| error.map_fault(PcStateFault::Framing))
}

fn check_subsection<E>(subsection: DeviceSubsection, version: u32) -> PcStateResult<(), E> {
    if subsection.version().wire() != version {
        return Err(SnapError::Rejected(PcStateFault::SubsectionVersion {
            subsection,
        }));
    }
    Ok(())
}

fn write_subsection<W: SnapWrite, V: wire::Wire>(
    target: &mut W,
    name: &[u8],
    version: u32,
    value: &V,
) -> PcStateResult<(), W::Error> {
    let id = MigrationSectionVersion::from_wire(version);
    let subsection = DeviceSubsection::new(name, id)
        .map_err(|fault| SnapError::Rejected(PcStateFault::Framing(fault)))?;
    subsection.write(target)?;
    value.write(target)?;
    Ok(())
}
