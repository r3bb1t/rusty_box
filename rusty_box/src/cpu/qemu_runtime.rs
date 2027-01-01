//! CPU execution state and MSRs of the QEMU 11.2 qemu64 TCG profile.

use super::MsrRefusal;
use super::cpu::BxCpuC;
#[cfg(feature = "alloc")]
use super::cpu::CpuActivityState;
use super::instrumentation::Instrumentation;
use super::msr::{BX_MSR_TSC, BX_MSR_TSC_AUX};
#[cfg(feature = "alloc")]
use crate::config::A20Mask;
#[cfg(feature = "alloc")]
use crate::qemu_state::{PcCpuRunState, PcCpuRuntime, PcCpuRuntimeFault, X86CpuState};

const MCG_CAP: u32 = 0x179;
const MCG_STATUS: u32 = 0x17A;
const MCG_CTL: u32 = 0x17B;
const MISC_ENABLE: u32 = 0x1A0;
const MC0_CTL: u32 = 0x400;
const MCA_BANK_COUNT: u32 = 10;
const MCA_BANK_WIDTH: u32 = 4;
const MCA_END: u32 = MC0_CTL + MCA_BANK_COUNT * MCA_BANK_WIDTH - 1;
// target/i386/cpu.c: MCE_CAP_DEF | MCE_BANKS_DEF and the model's LMCE bit.
const QEMU_MACHINE_CHECK_CAPABILITIES: u64 = 0x0100_010A;
// target/i386/cpu.c: MSR_IA32_MISC_ENABLE_DEFAULT for qemu64 without MONITOR.
const QEMU_MISC_ENABLE_RESET: u64 = 1;

impl<T: Instrumentation> BxCpuC<T> {
    #[cfg(feature = "alloc")]
    pub(crate) fn capture_qemu_runtime_registers(
        &self,
        state: &mut X86CpuState,
    ) -> Result<(), PcCpuRuntimeFault> {
        if !self.cpuid.uses_model_cpuid() || !self.lapic.uses_qemu_profile() {
            return Err(PcCpuRuntimeFault::NativeProfile);
        }
        if self.in_vmx || self.in_svm_guest || self.is_in_smm() {
            return Err(PcCpuRuntimeFault::ExecutionMode);
        }
        let body = &mut state.body;
        body.smbase = self.smbase;
        body.svm.tsc_offset = self.tsc_offset as u64;
        body.svm.host_save_address = self.msr.svm_hsave_pa;
        body.tsc_aux = u64::from(self.msr.tsc_aux);
        body.mtrr.default_type = u64::from(self.msr.mtrr_deftype);
        body.mtrr.fixed[0] = self.msr.mtrrfix64k.U64();
        for (target, register) in body.mtrr.fixed[1..3].iter_mut().zip(&self.msr.mtrrfix16k) {
            *target = register.U64();
        }
        for (target, register) in body.mtrr.fixed[3..].iter_mut().zip(&self.msr.mtrrfix4k) {
            *target = register.U64();
        }
        for (target, &[base, mask]) in body
            .mtrr
            .variable
            .iter_mut()
            .zip(self.msr.mtrrphys.as_chunks::<2>().0)
        {
            *target = crate::qemu_state::MtrrPair { base, mask };
        }
        body.machine_check.capabilities = self.msrs[MCG_CAP as usize].val64;
        body.machine_check.status = self.msrs[MCG_STATUS as usize].val64;
        body.machine_check.control = self.msrs[MCG_CTL as usize].val64;
        for (target, register) in body
            .machine_check
            .banks
            .as_flattened_mut()
            .iter_mut()
            .zip(&self.msrs[MC0_CTL as usize..=MCA_END as usize])
        {
            *target = register.val64;
        }
        let misc_enable = self.msrs[MISC_ENABLE as usize].val64;
        state.misc_enable = (state.misc_enable.is_some() || misc_enable != QEMU_MISC_ENABLE_RESET)
            .then_some(misc_enable);
        Ok(())
    }

    #[cfg(feature = "alloc")]
    pub(crate) fn install_qemu_runtime(
        &mut self,
        runtime: &PcCpuRuntime<'_>,
        native_ticks: u64,
    ) -> Result<(), PcCpuRuntimeFault> {
        if !self.cpuid.uses_model_cpuid() || !self.lapic.uses_qemu_profile() {
            return Err(PcCpuRuntimeFault::NativeProfile);
        }
        let cpu = &runtime.source.body;
        if cpu.machine_check.capabilities != QEMU_MACHINE_CHECK_CAPABILITIES {
            return Err(PcCpuRuntimeFault::MachineCheckCapabilities {
                capabilities: cpu.machine_check.capabilities,
            });
        }
        let intr_pending = self.pending_event
            & (Self::BX_EVENT_PENDING_INTR | Self::BX_EVENT_PENDING_LAPIC_INTR)
            != 0;
        // apic_update_irq queues POLL when called outside the vCPU thread.
        // In that case HARD is stale until QEMU's first apic_poll_irq, and
        // the interrupt level derived by the restored controllers is newer.
        if !runtime.interrupt_poll_pending && intr_pending != runtime.pic_or_apic_asserted {
            return Err(PcCpuRuntimeFault::InterruptLevel);
        }

        self.set_tsc(runtime.tsc, native_ticks);
        self.tsc_offset = cpu.svm.tsc_offset as i64;
        self.msr.svm_hsave_pa = cpu.svm.host_save_address;
        self.msr.tsc_aux = runtime.tsc_aux;
        self.smbase = cpu.smbase;
        self.msr.mtrr_deftype = runtime.mtrr_default_type;
        self.msr.mtrrfix64k.set_U64(cpu.mtrr.fixed[0]);
        for (dst, src) in self.msr.mtrrfix16k.iter_mut().zip(&cpu.mtrr.fixed[1..3]) {
            dst.set_U64(*src);
        }
        for (dst, src) in self.msr.mtrrfix4k.iter_mut().zip(&cpu.mtrr.fixed[3..]) {
            dst.set_U64(*src);
        }
        for (dst, src) in self
            .msr
            .mtrrphys
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(&cpu.mtrr.variable)
        {
            *dst = [src.base, src.mask];
        }

        self.msrs[MCG_CAP as usize].val64 = cpu.machine_check.capabilities;
        self.msrs[MCG_STATUS as usize].val64 = cpu.machine_check.status;
        self.msrs[MCG_CTL as usize].val64 = cpu.machine_check.control;
        for (slot, &value) in self.msrs[MC0_CTL as usize..=MCA_END as usize]
            .iter_mut()
            .zip(cpu.machine_check.banks.as_flattened())
        {
            slot.val64 = value;
        }
        self.msrs[MISC_ENABLE as usize].val64 =
            runtime.source.misc_enable.unwrap_or(QEMU_MISC_ENABLE_RESET);

        self.a20_mask = if runtime.a20_open {
            A20Mask::OPEN
        } else {
            A20Mask::CLOSED
        };
        self.invalidate_host_memory_mappings();
        self.activity_state = CpuActivityState::Active;
        self.async_event &= !Self::BX_ASYNC_EVENT_SLEEP;
        self.unmask_event(Self::BX_EVENT_INIT | Self::BX_EVENT_SMI);
        match runtime.activity {
            PcCpuRunState::Running => {}
            PcCpuRunState::Halted => self.enter_sleep_state(CpuActivityState::Hlt),
            PcCpuRunState::WaitingForSipi { .. } => {
                self.enter_sleep_state(CpuActivityState::WaitForSipi)
            }
        }
        if runtime.irq_shadow {
            // This checkpoint RIP is already at the inhibited boundary.
            // The mask expires as soon as its next instruction retires.
            self.inhibit_mask = Self::BX_INHIBIT_INTERRUPTS;
            self.inhibit_icount = self.icount;
        }
        if runtime.nmi_masked {
            self.mask_event(Self::BX_EVENT_NMI);
        } else {
            self.unmask_event(Self::BX_EVENT_NMI);
        }
        if runtime.nmi_pending {
            self.deliver_nmi();
        }
        if runtime.smi_pending {
            self.deliver_smi();
        }
        if runtime.init_pending {
            self.deliver_init();
        }
        Ok(())
    }

    pub(super) fn read_qemu_profile_msr(&self, index: u32) -> Option<u64> {
        if !self.cpuid.uses_model_cpuid() {
            return None;
        }
        match index {
            MCG_CAP | MCG_STATUS | MCG_CTL | MISC_ENABLE | MC0_CTL..=MCA_END => {
                Some(self.msrs[index as usize].val64)
            }
            BX_MSR_TSC_AUX => Some(u64::from(self.msr.tsc_aux)),
            _ => None,
        }
    }

    pub(super) fn write_qemu_profile_msr(
        &mut self,
        index: u32,
        value: u64,
    ) -> Option<Result<(), MsrRefusal>> {
        if !self.cpuid.uses_model_cpuid() {
            return None;
        }
        match index {
            // QEMU's TCG helper ignores IA32_TSC writes. Its raw tick
            // counter is machine-wide; each CPU has a separate SVM offset.
            BX_MSR_TSC => {}
            MCG_CAP => return Some(Err(MsrRefusal::ReadOnly)),
            MCG_CTL | MC0_CTL..=MCA_END => {
                let bank_control = index == MCG_CTL || (index - MC0_CTL) % MCA_BANK_WIDTH == 0;
                if bank_control && !matches!(value, 0 | u64::MAX) {
                    return Some(Err(MsrRefusal::WriteIgnored));
                }
                self.msrs[index as usize].val64 = value;
            }
            MCG_STATUS | MISC_ENABLE => self.msrs[index as usize].val64 = value,
            BX_MSR_TSC_AUX => match u32::try_from(value) {
                Ok(value) => self.msr.tsc_aux = value,
                Err(_) => return Some(Err(MsrRefusal::InvalidValue)),
            },
            _ => return None,
        }
        Some(Ok(()))
    }

    pub(super) fn init_qemu_profile_msrs(&mut self) {
        if self.cpuid.uses_model_cpuid() {
            self.msrs[MCG_CAP as usize].val64 = QEMU_MACHINE_CHECK_CAPABILITIES;
            self.msrs[MCG_CTL as usize].val64 = u64::MAX;
            for index in (MC0_CTL..=MCA_END).step_by(MCA_BANK_WIDTH as usize) {
                self.msrs[index as usize].val64 = u64::MAX;
            }
            self.msrs[MISC_ENABLE as usize].val64 = QEMU_MISC_ENABLE_RESET;
        }
    }

    pub(super) fn reset_qemu_profile_msrs(&mut self) {
        // QEMU keeps MCG_CAP, MCG_CTL and bank registers beyond the
        // end_reset_fields boundary of CPUX86State.
        for (index, slot) in self.msrs.iter_mut().enumerate() {
            if !matches!(index as u32, MCG_CAP | MCG_CTL | MC0_CTL..=MCA_END) {
                *slot = Default::default();
            }
        }
        self.msrs[MISC_ENABLE as usize].val64 = QEMU_MISC_ENABLE_RESET;
        self.msr.tsc_aux = 0;
    }
}

#[cfg(all(test, feature = "alloc"))]
mod tests {
    use super::*;
    use crate::cpu::exec_ctx::TestMachine;
    use crate::cpu::{CpuError, CpuModel, ResetReason};

    #[test]
    fn qemu64_machine_check_banks_remain_visible_after_cpu_reset() {
        let mut machine = TestMachine::with_model(CpuModel::qemu64());
        let mut cpu = machine.ctx();
        assert_eq!(
            cpu.rdmsr_value(MCG_CAP).unwrap(),
            QEMU_MACHINE_CHECK_CAPABILITIES
        );
        assert_eq!(cpu.rdmsr_value(MCG_CTL).unwrap(), u64::MAX);
        assert_eq!(cpu.rdmsr_value(MCA_END - 3).unwrap(), u64::MAX);

        cpu.wrmsr_value(MCG_CTL, 0).unwrap();
        cpu.wrmsr_value(MCG_CTL, 7).unwrap();
        assert_eq!(cpu.rdmsr_value(MCG_CTL).unwrap(), 0);
        cpu.wrmsr_value(MCA_END, 0x1234).unwrap();
        cpu.wrmsr_value(MCG_STATUS, 4).unwrap();
        cpu.wrmsr_value(MISC_ENABLE, 0).unwrap();
        assert_eq!(cpu.read_msr_for_api(MCA_END).unwrap(), 0x1234);
        assert!(matches!(
            cpu.write_msr_for_api(MCG_CAP, 0),
            Err(CpuError::MsrRefused {
                reason: MsrRefusal::ReadOnly,
                ..
            })
        ));

        cpu.reset(ResetReason::Hardware);
        assert_eq!(cpu.rdmsr_value(MCG_STATUS).unwrap(), 0);
        assert_eq!(cpu.rdmsr_value(MISC_ENABLE).unwrap(), 1);
        assert_eq!(cpu.rdmsr_value(MCG_CTL).unwrap(), 0);
        assert_eq!(cpu.rdmsr_value(MCA_END).unwrap(), 0x1234);
    }
}
