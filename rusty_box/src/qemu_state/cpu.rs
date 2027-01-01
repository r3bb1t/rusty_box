//! `vmstate_x86_cpu`, QEMU 11.2 `target/i386/machine.c`.

use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite};

use super::wire::Wire;
use super::{PcStateFault, PcStateResult, check_subsection, read_subsection, write_subsection};

const POLL_CONTROL: &[u8] = b"cpu/poll_control_msr";
const X87_ENVIRONMENT: &[u8] = b"cpu/fpop_ip_dp";
const TSC_ADJUST: &[u8] = b"cpu/msr_tsc_adjust";
const TSC_DEADLINE: &[u8] = b"cpu/msr_tscdeadline";
const MISC_ENABLE: &[u8] = b"cpu/msr_ia32_misc_enable";
const FEATURE_CONTROL: &[u8] = b"cpu/msr_ia32_feature_control";

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq, Default)]
    pub struct X87Register {
        pub significand: u64,
        pub sign_exponent: u16,
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct FloatingPointState {
        pub control: u16,
        pub status: u16,
        /// Bit `i` means physical x87 register `i` is nonempty.
        pub occupied: u16,
        format: u16,
        pub registers: [X87Register; 8],
    }
}

impl FloatingPointState {
    /// Return a logical ST register with TOP applied and the occupancy checked.
    pub fn st(&self, index: usize) -> Option<&X87Register> {
        if index >= self.registers.len() {
            return None;
        }
        let top = usize::from((self.status >> 11) & 7);
        let physical = (top + index) & 7;
        (self.occupied & (1 << physical) != 0).then(|| &self.registers[physical])
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq, Default)]
    pub struct SegmentCache {
        pub selector: u32,
        pub base: u64,
        pub limit: u32,
        pub descriptor_flags: u32,
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct SegmentState {
        pub es: SegmentCache,
        pub cs: SegmentCache,
        pub ss: SegmentCache,
        pub ds: SegmentCache,
        pub fs: SegmentCache,
        pub gs: SegmentCache,
        pub ldt: SegmentCache,
        pub task: SegmentCache,
        pub gdt: SegmentCache,
        pub idt: SegmentCache,
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ControlState {
        pub cr0: u64,
        pub cr2: u64,
        pub cr3: u64,
        pub cr4: u64,
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct SystemCallState {
        pub efer: u64,
        pub star: u64,
        pub lstar: u64,
        pub cstar: u64,
        pub fmask: u64,
        pub kernel_gs_base: u64,
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct SvmState {
        pub host_save_address: u64,
        pub vmcb_address: u64,
        pub tsc_offset: u64,
        pub intercept: u64,
        pub intercept_cr_read: u16,
        pub intercept_cr_write: u16,
        pub intercept_dr_read: u16,
        pub intercept_dr_write: u16,
        pub intercept_exceptions: u32,
        pub virtual_tpr: u8,
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq, Default)]
    pub struct MtrrPair {
        pub base: u64,
        pub mask: u64,
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct MtrrState {
        pub fixed: [u64; 11],
        pub default_type: u64,
        pub variable: [MtrrPair; 8],
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct InterruptState {
        pub injected_vector: i32,
        pub processor_state: u32,
        pub tsc: u64,
        pub exception_vector: i32,
        pub software_interrupt: u8,
        pub nmi_injected: u8,
        pub nmi_pending: u8,
        pub has_error_code: u8,
        pub startup_vector: u32,
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct MachineCheckState {
        pub capabilities: u64,
        pub status: u64,
        pub control: u64,
        pub banks: [[u64; 4]; 10],
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ParavirtualClock {
        pub system_time_msr: u64,
        pub wall_clock_msr: u64,
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ExtendedState {
        pub xcr0: u64,
        pub state_bitmap: u64,
        /// The upper 128 bits of each YMM register, low lane first.
        pub ymm_upper: [[u64; 2]; 16],
    }
}

wire_state! {
    /// Fixed v12 body emitted by `qemu-system-x86_64`.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct X86CpuBody {
        /// Architectural register numbering (RAX, RCX, RDX, RBX, RSP, RBP,
        /// RSI, RDI, followed by R8 through R15).
        pub general: [u64; 16],
        pub instruction_pointer: u64,
        pub flags: u64,
        /// QEMU's execution flags, including interrupt shadow and SMM.
        pub hidden_flags: u32,
        pub floating_point: FloatingPointState,
        pub segments: SegmentState,
        pub sysenter_cs: u32,
        pub sysenter_esp: u64,
        pub sysenter_eip: u64,
        pub control: ControlState,
        pub debug: [u64; 8],
        pub a20_mask: i32,
        pub mxcsr: u32,
        /// The 128-bit XMM registers, low lane first.
        pub xmm: [[u64; 2]; 16],
        pub system_call: SystemCallState,
        pub smbase: u32,
        pub pat: u64,
        pub hidden_flags2: u32,
        pub svm: SvmState,
        pub mtrr: MtrrState,
        pub interrupts: InterruptState,
        pub machine_check: MachineCheckState,
        pub tsc_aux: u64,
        pub paravirtual_clock: ParavirtualClock,
        pub extended: ExtendedState,
    }
}

wire_state! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct X87Environment {
        pub opcode: u16,
        pub instruction_pointer: u64,
        pub data_pointer: u64,
    }
}

/// A v12 boot processor body and its supported optional subsections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X86CpuState {
    pub body: X86CpuBody,
    pub poll_control: Option<u64>,
    pub x87_environment: Option<X87Environment>,
    pub tsc_adjust: Option<u64>,
    pub tsc_deadline: Option<u64>,
    pub misc_enable: Option<u64>,
    pub feature_control: Option<u64>,
}

impl X86CpuState {
    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let body = X86CpuBody::read(source)?;
        if body.floating_point.format != 0 {
            return Err(SnapError::Rejected(
                PcStateFault::FloatingPointRegisterFormat {
                    found: body.floating_point.format,
                },
            ));
        }
        let mut state = Self {
            body,
            poll_control: None,
            x87_environment: None,
            tsc_adjust: None,
            tsc_deadline: None,
            misc_enable: None,
            feature_control: None,
        };
        while let Some(subsection) = read_subsection(source, b"cpu")? {
            check_subsection(subsection, 1)?;
            macro_rules! read_once {
                ($field:ident) => {{
                    if state.$field.is_some() {
                        return Err(SnapError::Rejected(PcStateFault::DuplicateSubsection {
                            subsection,
                        }));
                    }
                    state.$field = Some(Wire::read(source)?);
                }};
            }
            match subsection.name().as_bytes() {
                POLL_CONTROL => read_once!(poll_control),
                X87_ENVIRONMENT => read_once!(x87_environment),
                TSC_ADJUST => read_once!(tsc_adjust),
                TSC_DEADLINE => read_once!(tsc_deadline),
                MISC_ENABLE => read_once!(misc_enable),
                FEATURE_CONTROL => read_once!(feature_control),
                _ => {
                    return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                        subsection,
                    }));
                }
            }
        }
        Ok(state)
    }

    /// Re-encode the body and its subsections in QEMU 11.2 order.
    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        self.body.write(target)?;
        if let Some(value) = self.poll_control.as_ref() {
            write_subsection(target, POLL_CONTROL, 1, value)?;
        }
        if let Some(value) = self.x87_environment.as_ref() {
            write_subsection(target, X87_ENVIRONMENT, 1, value)?;
        }
        for (name, value) in [
            (TSC_ADJUST, self.tsc_adjust.as_ref()),
            (TSC_DEADLINE, self.tsc_deadline.as_ref()),
            (MISC_ENABLE, self.misc_enable.as_ref()),
            (FEATURE_CONTROL, self.feature_control.as_ref()),
        ] {
            if let Some(value) = value {
                write_subsection(target, name, 1, value)?;
            }
        }
        Ok(())
    }
}
