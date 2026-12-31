use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};

use super::wire::Wire;
use super::{PcStateFault, PcStateResult, check_subsection, read_subsection, write_subsection};
pub use crate::cpu::apic::{LocalApicRegister, LocalApicRestoreFault};

const EXCEPTION_INDEX: &[u8] = b"cpu_common/exception_index";
const CRASH_OCCURRED: &[u8] = b"cpu_common/crash_occurred";
const APIC_SIPI: &[u8] = b"apic_sipi";

/// Clock offsets carried by QEMU's `timer` v2 record (`system/cpu-timers.c`).
#[derive(Debug, PartialEq, Eq)]
pub struct TimerState {
    pub cpu_ticks_offset: i64,
    pub virtual_clock_offset: i64,
}

impl Wire for TimerState {
    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> StreamResult<R::Error, Self> {
        let cpu_ticks_offset = i64::read(source)?;
        let mut unused = [0; 8];
        source.read_bytes(&mut unused)?;
        Ok(Self {
            cpu_ticks_offset,
            virtual_clock_offset: i64::read(source)?,
        })
    }

    fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.cpu_ticks_offset.write(target)?;
        target.write_bytes(&[0; 8])?;
        self.virtual_clock_offset.write(target)
    }
}

impl TimerState {
    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.write(target)
    }
}

/// Generic execution state (`hw/core/cpu-system.c`, `cpu_common` v1).
#[derive(Debug, PartialEq, Eq)]
pub struct CpuCommonState {
    pub halted: u32,
    pub interrupt_request: u32,
    pub exception_index: Option<i32>,
    pub crash_occurred: Option<bool>,
}

impl CpuCommonState {
    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let mut state = Self {
            halted: source.read_be_u32()?,
            interrupt_request: source.read_be_u32()?,
            exception_index: None,
            crash_occurred: None,
        };
        while let Some(subsection) = read_subsection(source, b"cpu_common")? {
            check_subsection(subsection, 1)?;
            match subsection.name().as_bytes() {
                EXCEPTION_INDEX if state.exception_index.is_none() => {
                    state.exception_index = Some(i32::read(source)?);
                }
                CRASH_OCCURRED if state.crash_occurred.is_none() => {
                    state.crash_occurred = Some(source.read_bool()?);
                }
                EXCEPTION_INDEX | CRASH_OCCURRED => {
                    return Err(SnapError::Rejected(PcStateFault::DuplicateSubsection {
                        subsection,
                    }));
                }
                _ => {
                    return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                        subsection,
                    }));
                }
            }
        }
        Ok(state)
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        self.halted.write(target)?;
        self.interrupt_request.write(target)?;
        if let Some(value) = self.exception_index.as_ref() {
            write_subsection(target, EXCEPTION_INDEX, 1, value)?;
        }
        if let Some(value) = self.crash_occurred {
            write_subsection(target, CRASH_OCCURRED, 1, &u8::from(value))?;
        }
        Ok(())
    }
}

wire_state! {
    /// Fixed local APIC v3 body (`hw/intc/apic_common.c`).
    #[derive(Debug, PartialEq, Eq)]
    pub struct LocalApicBody {
        pub base: u32,
        pub id: u8,
        pub arbitration_id: u8,
        pub task_priority: u8,
        pub spurious_vector: u32,
        pub logical_destination: u8,
        pub destination_format: u8,
        pub in_service: [u32; 8],
        pub trigger_mode: [u32; 8],
        pub interrupt_request: [u32; 8],
        pub local_vectors: [u32; 6],
        pub error_status: u32,
        pub interrupt_command: [u32; 2],
        pub divide_configuration: u32,
        pub count_shift: i32,
        pub initial_count: u32,
        pub initial_count_load_time: i64,
        pub next_time: i64,
        pub timer_expiry: i64,
    }
}

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    pub struct ApicSipi {
        pub vector: i32,
        pub waiting: i32,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct LocalApicState {
    pub body: LocalApicBody,
    pub sipi: Option<ApicSipi>,
}

impl LocalApicState {
    /// Activate this state on its matching one-vCPU xAPIC processor. The
    /// processor's interrupt event is derived from the new IRR, ISR and TPR.
    /// Activation requires an unprogrammed timer. Scheduled work needs the
    /// machine clock.
    pub fn restore_into<T: crate::cpu::Instrumentation>(
        &self,
        cpu: &mut crate::cpu::BxCpuC<T>,
    ) -> Result<(), LocalApicRestoreFault> {
        cpu.restore_qemu_local_apic(self)
    }

    /// Capture the current QEMU xAPIC state at a processor boundary.
    pub fn capture_from<T: crate::cpu::Instrumentation>(
        cpu: &crate::cpu::BxCpuC<T>,
    ) -> Result<Self, LocalApicRestoreFault> {
        cpu.capture_qemu_local_apic()
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let mut state = Self {
            body: LocalApicBody::read(source)?,
            sipi: None,
        };
        while let Some(subsection) = read_subsection(source, b"apic")? {
            check_subsection(subsection, 1)?;
            if subsection.name().as_bytes() != APIC_SIPI {
                return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                    subsection,
                }));
            }
            if state.sipi.is_some() {
                return Err(SnapError::Rejected(PcStateFault::DuplicateSubsection {
                    subsection,
                }));
            }
            state.sipi = Some(ApicSipi::read(source)?);
        }
        Ok(state)
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        self.body.write(target)?;
        if let Some(sipi) = self.sipi.as_ref() {
            write_subsection(target, APIC_SIPI, 1, sipi)?;
        }
        Ok(())
    }
}

impl<T: crate::cpu::Instrumentation> crate::Emulator<T> {
    /// Activate QEMU's saved local interrupt controller on the sole CPU.
    pub fn restore_qemu_local_apic(
        &mut self,
        state: &LocalApicState,
    ) -> Result<(), LocalApicRestoreFault> {
        if self.cpu_count() != 1 {
            return Err(LocalApicRestoreFault::NativeProfile);
        }
        let pic_asserted = self.device_manager.irq().int_pin_asserted();
        let cpu = self.cpu_mut_at(0);
        state.restore_into(cpu)?;
        cpu.lapic.restore_qemu_lint0_level(pic_asserted);
        Ok(())
    }

    /// Capture the sole CPU's QEMU local interrupt controller.
    pub fn capture_qemu_local_apic(&self) -> Result<LocalApicState, LocalApicRestoreFault> {
        if self.cpu_count() != 1 {
            return Err(LocalApicRestoreFault::NativeProfile);
        }
        LocalApicState::capture_from(self.cpu_ref(0))
    }
}
