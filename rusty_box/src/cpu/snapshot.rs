//! CPU state save/restore for the snapshot mechanism.
//! This file lives in cpu/ so it has pub(super) access to BxCpuC fields.

use super::cpu::{BX_MSR_MAX_INDEX, BxCpuC, CpuActivityState, CpuMode};
use super::crregs::{BxCr0, BxCr4, BxDr6, BxDr7, BxEfer, Xcr0};
use super::eflags::EFlags;
use crate::config::{A20Mask, BxLinAddress, BxPhyAddress};
use crate::snapshot::{
    SnapError, SnapRead, SnapResult, SnapWrite, bounds, checked_snapshot_len_add,
    checked_snapshot_len_mul,
};

// ============================================================================
// V3 streaming CPU record
// ============================================================================

impl<T: crate::cpu::instrumentation::Instrumentation> BxCpuC<T> {
    /// Exact byte count for one CPU body in the v3 CPU section. The enclosing
    /// CPU section owns its version and per-record `{ cpu_id, state_len }`
    /// framing, so this method deliberately has neither.
    pub(crate) fn snapshot_v3_body_len(&self) -> SnapResult<u64> {
        let vmm_count = u64::try_from(self.vmm.len()).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::VectorRegisterCountDoesNotFitU64,
            ))
        })?;
        let generic_msr_count = u64::try_from(self.msrs.len()).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::GenericMSRCountDoesNotFitU64,
            ))
        })?;
        checked_snapshot_len_mul(vmm_count, 64)?;
        checked_snapshot_len_mul(generic_msr_count, 40)?;

        let mut counter = SnapshotLenWriter::default();
        self.save_snapshot_v3_body(&mut counter)?;
        Ok(checked_snapshot_len_add(0, counter.len)?)
    }

    /// Returns the restored A20 gate mask for the machine-wide cross-check
    /// against the PC system's authoritative gate state.
    #[cfg(feature = "std")]
    pub(crate) const fn snapshot_a20_mask(&self) -> u64 {
        self.a20_mask.bits()
    }

    /// Rejects a CPU/APIC pairing whose architectural APIC-base MSR does not
    /// describe the restored LAPIC MMIO base and mode bits.
    #[cfg(feature = "std")]
    pub(crate) fn validate_snapshot_lapic_binding(
        &self,
        lapic_base: u64,
        lapic_mode: u64,
    ) -> SnapResult<()> {
        if self.msr.apicbase & !0xFFF != lapic_base || (self.msr.apicbase >> 10) & 3 != lapic_mode {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::APICBaseMSRDisagreesRestoredLAPIC,
            )));
        }
        Ok(())
    }

    /// Streams one architectural CPU record. Host mappings, TLBs, decode
    /// caches, instruction handlers, instrumentation, and diagnostics stay
    /// live and are rebuilt by the machine-level post-restore phase.
    pub(crate) fn save_snapshot_v3_body<W: SnapWrite>(
        &self,
        writer: &mut W,
    ) -> SnapResult<(), W::Error> {
        if self.vmm.len() > bounds::MAX_SNAPSHOT_COUNT
            || self.msrs.len() > bounds::MAX_SNAPSHOT_COUNT
        {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::FixedStateExceedsBound,
            )));
        }
        for extension in &self.ia_extensions_bitmask {
            writer.write_u32(*extension)?;
        }
        match self.vmx_extensions_bitmask.as_ref() {
            Some(extensions) => {
                writer.write_bool(true)?;
                writer.write_u32(extensions.bits())?;
            }
            None => writer.write_bool(false)?,
        }
        match self.svm_extensions_bitmask.as_ref() {
            Some(extensions) => {
                writer.write_bool(true)?;
                writer.write_u32(extensions.bits())?;
            }
            None => writer.write_bool(false)?,
        }
        writer.write_u8(self.smp_trace_quantum)?;

        for reg in &self.gen_reg {
            writer.write_u64(reg.rrx())?;
        }

        writer.write_u32(self.eflags_materialized())?;
        writer.write_u64(self.icount)?;
        writer.write_u64(self.tick_surplus)?;
        writer.write_u64(self.ticks_last_sync)?;
        writer.write_u64(self.prev_rip)?;
        writer.write_u64(self.prev_rsp)?;
        writer.write_u64(self.prev_ssp)?;
        writer.write_bool(self.speculative_rsp)?;
        writer.write_u32(self.inhibit_mask)?;
        writer.write_u64(self.inhibit_icount)?;
        writer.write_u64(self.oszapc.result)?;
        writer.write_u64(self.oszapc.auxbits)?;

        for seg in &self.sregs {
            write_v3_seg_reg(writer, seg)?;
        }
        write_v3_global_seg(writer, &self.gdtr)?;
        write_v3_global_seg(writer, &self.idtr)?;
        write_v3_seg_reg(writer, &self.ldtr)?;
        write_v3_seg_reg(writer, &self.tr)?;

        writer.write_u32(self.cr0.bits())?;
        writer.write_u64(self.cr2)?;
        writer.write_u64(self.cr3)?;
        writer.write_u64(self.cr4.bits())?;
        writer.write_u64(self.cr4_suppmask)?;
        writer.write_u32(self.efer.bits())?;
        writer.write_u32(self.efer_suppmask)?;
        for entry in &self.pdptrcache.entry {
            writer.write_u64(*entry)?;
        }
        for reg in &self.dr {
            writer.write_u64(*reg)?;
        }
        writer.write_u32(self.dr6.bits())?;
        writer.write_u32(self.dr7.bits())?;
        writer.write_u32(self.debug_trap)?;

        writer.write_u32(self.xcr0.value)?;
        writer.write_u32(self.xcr0_suppmask)?;
        writer.write_u32(self.ia32_xss_suppmask)?;
        writer.write_u32(self.pkru)?;
        writer.write_u32(self.pkrs)?;
        writer.write_u8(self.linaddr_width)?;
        writer.write_i64(self.tsc_adjust)?;
        writer.write_i64(self.tsc_offset)?;

        writer.write_u16(self.the_i387.cwd)?;
        writer.write_u16(self.the_i387.get_status_word())?;
        writer.write_u16(self.the_i387.twd)?;
        writer.write_u16(self.the_i387.foo)?;
        writer.write_u64(self.the_i387.fip)?;
        writer.write_u64(self.the_i387.fdp)?;
        writer.write_u16(self.the_i387.fcs)?;
        writer.write_u16(self.the_i387.fds)?;
        for st in &self.the_i387.st_space {
            writer.write_u64(st.signif)?;
            writer.write_u16(st.sign_exp)?;
        }

        for vmm in &self.vmm {
            writer.write_bytes(vmm.raw())?;
        }
        writer.write_u32(self.mxcsr.mxcsr)?;
        writer.write_u32(self.mxcsr_mask)?;
        for mask in &self.opmask {
            writer.write_u64(mask.rrx())?;
        }

        writer.write_u64(self.monitor.monitor_addr.get())?;
        writer.write_u32(self.monitor.armed_by)?;

        writer.write_u64(self.uintr.ui_handler)?;
        writer.write_u64(self.uintr.stack_adjust)?;
        writer.write_u32(self.uintr.uinv)?;
        writer.write_u32(self.uintr.uitt_size)?;
        writer.write_u64(self.uintr.uitt_addr)?;
        writer.write_u64(self.uintr.upid_addr)?;
        writer.write_u64(self.uintr.uirr)?;
        writer.write_bool(self.uintr.uif)?;

        save_v3_fixed_msrs(writer, &self.msr)?;
        for msr in &self.msrs {
            writer.write_u32(msr.index)?;
            writer.write_u32(msr.r#type)?;
            writer.write_u64(msr.val64)?;
            writer.write_u64(msr.reset_value)?;
            writer.write_u64(msr.reserved)?;
            writer.write_u64(msr.ignored)?;
        }

        write_v3_amx(writer, self.amx.as_deref())?;

        writer.write_u32(cpu_mode_to_wire(self.cpu_mode))?;
        writer.write_u32(activity_state_to_wire(self.activity_state))?;
        writer.write_u32(self.pending_event)?;
        writer.write_u32(self.event_mask)?;
        writer.write_u32(self.async_event)?;
        writer.write_bool(self.user_pl)?;
        writer.write_bool(self.in_smm)?;
        writer.write_bool(self.in_event)?;
        writer.write_bool(self.ext)?;
        writer.write_bool(self.nmi_unblocking_iret)?;
        write_i32(writer, self.last_exception_type)?;
        writer.write_u32(self.smbase)?;
        writer.write_u32(self.alignment_check_mask)?;
        writer.write_u64(self.a20_mask.bits())?;
        writer.write_u32(self.fred_event_info)?;
        writer.write_u64(self.fred_event_data)?;

        writer.write_bool(self.in_vmx)?;
        writer.write_bool(self.in_vmx_guest)?;
        writer.write_bool(self.in_smm_vmx)?;
        writer.write_bool(self.in_smm_vmx_guest)?;
        writer.write_u64(self.vmcsptr.get())?;
        writer.write_u32(self.vmcs_memtype)?;
        writer.write_u64(self.vmxonptr.get())?;
        save_v3_vmcs_cache(writer, &self.vmcs)?;

        writer.write_bool(self.in_svm_guest)?;
        writer.write_bool(self.svm_gif)?;
        writer.write_u64(self.vmcbptr.get())?;
        writer.write_u32(self.vmcb_memtype)?;
        // Whether the stream carries a VMCB block is a fact about the CPU
        // MODEL, so it is read from the model rather than from a second copy
        // kept beside the cache. The wire layout is unchanged: the flag, then
        // the block when it is set.
        let has_vmcb = self.svm_supported();
        writer.write_bool(has_vmcb)?;
        if has_vmcb {
            save_v3_vmcb_cache(writer, &self.vmcb)?;
        }

        Ok(())
    }

    /// Restores one bounded CPU body after the container has already validated
    /// the record's `cpu_id` and selected this configured CPU. It intentionally
    /// does not invalidate caches or wire handlers; those machine-wide hooks
    /// run only after every section succeeds. It does rebuild CPU-local
    /// derived state from the decoded architectural inputs.
    pub(crate) fn restore_snapshot_v3_body<R: SnapRead>(
        &mut self,
        reader: &mut R,
        expected_cpu_id: u32,
    ) -> SnapResult<(), R::Error> {
        if self.bx_cpuid != expected_cpu_id {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::RecordDoesNotMatchConfiguredCPUID,
            )));
        }
        if self.vmm.len() > bounds::MAX_SNAPSHOT_COUNT
            || self.msrs.len() != BX_MSR_MAX_INDEX
            || self.msrs.len() > bounds::MAX_SNAPSHOT_COUNT
        {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::ConfiguredCPUFixedStateIncompatible,
            )));
        }

        for extension in &self.ia_extensions_bitmask {
            if reader.read_u32()? != *extension {
                return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                    crate::snapshot::CpuSnapshotFault::ISACapabilitySetDiffersFrom,
                )));
            }
        }
        let saved_vmx_extensions = if reader.read_bool()? {
            Some(reader.read_u32()?)
        } else {
            None
        };
        if saved_vmx_extensions != self.vmx_extensions_bitmask.as_ref().map(|bits| bits.bits()) {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::VMXCapabilitySetDiffersFrom,
            )));
        }
        let saved_svm_extensions = if reader.read_bool()? {
            Some(reader.read_u32()?)
        } else {
            None
        };
        if saved_svm_extensions != self.svm_extensions_bitmask.as_ref().map(|bits| bits.bits()) {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::SVMCapabilitySetDiffersFrom,
            )));
        }
        let smp_trace_quantum = reader.read_u8()?;
        if smp_trace_quantum > 32 || smp_trace_quantum != self.smp_trace_quantum {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::SMPTraceQuantumDiffersFromConfiguredCPU,
            )));
        }
        for reg in &mut self.gen_reg {
            reg.set_rrx(reader.read_u64()?);
        }

        let eflags = EFlags::from_bits(reader.read_u32()?).ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::EFLAGSContainsReservedBits,
            ))
        })?;
        if !eflags.contains(EFlags::R1) {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::EFLAGSRequiredBitClear,
            )));
        }
        self.eflags = eflags;
        self.icount = reader.read_u64()?;
        self.tick_surplus = reader.read_u64()?;
        self.ticks_last_sync = reader.read_u64()?;
        self.prev_rip = reader.read_u64()?;
        self.prev_rsp = reader.read_u64()?;
        self.prev_ssp = reader.read_u64()?;
        self.speculative_rsp = reader.read_bool()?;
        self.inhibit_mask = reader.read_u32()?;
        self.inhibit_icount = reader.read_u64()?;
        self.oszapc.result = reader.read_u64()?;
        self.oszapc.auxbits = reader.read_u64()?;

        for seg in &mut self.sregs {
            read_v3_seg_reg(reader, seg)?;
        }
        read_v3_global_seg(reader, &mut self.gdtr)?;
        read_v3_global_seg(reader, &mut self.idtr)?;
        read_v3_seg_reg(reader, &mut self.ldtr)?;
        read_v3_seg_reg(reader, &mut self.tr)?;

        let cr0 = BxCr0::from_bits(reader.read_u32()?).ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::CR0ContainsReservedBits,
            ))
        })?;
        self.cr2 = reader.read_u64()?;
        self.cr3 = reader.read_u64()?;
        let cr4 = BxCr4::from_bits(reader.read_u64()?).ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::CR4ContainsReservedBits,
            ))
        })?;
        let cr4_suppmask = reader.read_u64()?;
        if cr4_suppmask != self.cr4_suppmask || (cr4.bits() & !cr4_suppmask) != 0 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::CR4StateIncompatibleCPUCapabilities,
            )));
        }
        let efer = BxEfer::from_bits(reader.read_u32()?).ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::EFERContainsReservedBits,
            ))
        })?;
        let efer_suppmask = reader.read_u32()?;
        if efer_suppmask != self.efer_suppmask || (efer.bits() & !efer_suppmask) != 0 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::EFERStateIncompatibleCPUCapabilities,
            )));
        }
        for entry in &mut self.pdptrcache.entry {
            *entry = reader.read_u64()?;
        }
        self.cr0 = cr0;
        self.cr4 = cr4;
        self.efer = efer;
        for reg in &mut self.dr {
            *reg = reader.read_u64()?;
        }
        self.dr6 = BxDr6::from_bits_retain(reader.read_u32()?);
        self.dr7 = BxDr7::from_bits_retain(reader.read_u32()?);
        self.debug_trap = reader.read_u32()?;

        let xcr0 = reader.read_u32()?;
        let xcr0_suppmask = reader.read_u32()?;
        let ia32_xss_suppmask = reader.read_u32()?;
        if xcr0_suppmask != self.xcr0_suppmask
            || ia32_xss_suppmask != self.ia32_xss_suppmask
            || xcr0 & !xcr0_suppmask != 0
            || xcr0 & 1 == 0
        {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::XSAVEStateIncompatibleCPUCapabilities,
            )));
        }
        self.xcr0 = Xcr0 { value: xcr0 };
        self.pkru = reader.read_u32()?;
        self.pkrs = reader.read_u32()?;
        let linaddr_width = reader.read_u8()?;
        let expected_linaddr_width = if cr4.la57() { 57 } else { 48 };
        if linaddr_width != expected_linaddr_width {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::LinearAddressWidthDisagreesCR4,
            )));
        }
        self.linaddr_width = linaddr_width;
        self.tsc_adjust = reader.read_i64()?;
        self.tsc_offset = reader.read_i64()?;

        self.the_i387.cwd = reader.read_u16()?;
        self.the_i387.set_status_word(reader.read_u16()?);
        self.the_i387.twd = reader.read_u16()?;
        self.the_i387.foo = reader.read_u16()?;
        self.the_i387.fip = reader.read_u64()?;
        self.the_i387.fdp = reader.read_u64()?;
        self.the_i387.fcs = reader.read_u16()?;
        self.the_i387.fds = reader.read_u16()?;
        for st in &mut self.the_i387.st_space {
            st.signif = reader.read_u64()?;
            st.sign_exp = reader.read_u16()?;
        }

        for vmm in &mut self.vmm {
            reader.read_bytes(vmm.raw_mut())?;
        }
        let mxcsr = reader.read_u32()?;
        let mxcsr_mask = reader.read_u32()?;
        if mxcsr_mask != self.mxcsr_mask || mxcsr & !mxcsr_mask != 0 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::MXCSRStateDisagreesConfiguredCPU,
            )));
        }
        self.mxcsr.mxcsr = mxcsr;
        for mask in &mut self.opmask {
            mask.set_rrx(reader.read_u64()?);
        }

        let monitor_addr = reader.read_u64()?;
        let monitor_armed_by = reader.read_u32()?;
        if monitor_addr & 63 != 0 || monitor_armed_by > super::cpu::BX_MONITOR_ARMED_BY_UMONITOR {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::MonitorStateInvalid,
            )));
        }
        self.monitor.monitor_addr = BxPhyAddress::new(monitor_addr);
        self.monitor.armed_by = monitor_armed_by;

        let supports_uintr =
            self.bx_cpuid_support_isa_extension(super::decoder::features::X86Feature::IsaUintr);
        restore_v3_uintr(reader, &mut self.uintr, supports_uintr, self.linaddr_width)?;
        restore_v3_fixed_msrs(reader, &mut self.msr, self.ia32_xss_suppmask)?;
        for msr in &mut self.msrs {
            let index = reader.read_u32()?;
            let kind = reader.read_u32()?;
            let value = reader.read_u64()?;
            let reset_value = reader.read_u64()?;
            let reserved = reader.read_u64()?;
            let ignored = reader.read_u64()?;
            if kind > 2
                || index != msr.index
                || kind != msr.r#type
                || reset_value != msr.reset_value
                || reserved != msr.reserved
                || ignored != msr.ignored
            {
                return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                    crate::snapshot::CpuSnapshotFault::GenericMSRConfigurationMismatch,
                )));
            }
            msr.val64 = value;
        }

        restore_v3_amx(reader, &mut self.amx)?;

        let mode = cpu_mode_from_wire(reader.read_u32()?)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        let activity_state = activity_state_from_wire(reader.read_u32()?)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        validate_mode_state(mode, self.cr0, self.efer, self.eflags, &self.sregs)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        self.cpu_mode = mode;
        self.activity_state = activity_state;
        let pending_event = reader.read_u32()?;
        let event_mask = reader.read_u32()?;
        let async_event = reader.read_u32()?;
        const EVENT_BITS: u32 = 0x0000_FEF7;
        const ASYNC_BITS: u32 = 1 | (1 << 30) | (1 << 31);
        if pending_event & !EVENT_BITS != 0
            || event_mask & !EVENT_BITS != 0
            || async_event & !ASYNC_BITS != 0
        {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::EventStateContainsUnknownBits,
            )));
        }
        self.pending_event = pending_event;
        self.event_mask = event_mask;
        self.async_event = async_event;
        self.user_pl = reader.read_bool()?;
        self.in_smm = reader.read_bool()?;
        self.in_event = reader.read_bool()?;
        self.ext = reader.read_bool()?;
        self.nmi_unblocking_iret = reader.read_bool()?;
        self.last_exception_type = read_i32(reader)?;
        validate_last_exception_type(self.last_exception_type)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        self.smbase = reader.read_u32()?;
        self.alignment_check_mask = reader.read_u32()?;
        let a20_mask = reader.read_u64()?;
        if a20_mask != u64::MAX && a20_mask != 0xFFFF_FFFF_FFEF_FFFF {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::A20MaskInvalid,
            )));
        }
        self.a20_mask = A20Mask::from_bits(a20_mask);
        self.fred_event_info = reader.read_u32()?;
        self.fred_event_data = reader.read_u64()?;

        self.in_vmx = reader.read_bool()?;
        self.in_vmx_guest = reader.read_bool()?;
        self.in_smm_vmx = reader.read_bool()?;
        self.in_smm_vmx_guest = reader.read_bool()?;
        let vmcsptr = reader.read_u64()?;
        let vmcs_memtype = reader.read_u32()?;
        let vmxonptr = reader.read_u64()?;
        let supports_vmx =
            self.bx_cpuid_support_isa_extension(super::decoder::features::X86Feature::IsaVmx);
        validate_vmx_state(
            supports_vmx,
            vmcsptr,
            vmcs_memtype,
            vmxonptr,
            self.in_vmx,
            self.in_vmx_guest,
            self.in_smm_vmx,
            self.in_smm_vmx_guest,
        )
        .map_err(crate::snapshot::SnapError::with_transport)?;
        self.vmcsptr = BxPhyAddress::new(vmcsptr);
        self.vmcs_memtype = vmcs_memtype;
        self.vmxonptr = BxPhyAddress::new(vmxonptr);
        restore_v3_vmcs_cache(reader, &mut self.vmcs)?;

        self.in_svm_guest = reader.read_bool()?;
        self.svm_gif = reader.read_bool()?;
        let vmcbptr = reader.read_u64()?;
        let vmcb_memtype = reader.read_u32()?;
        let has_vmcb = reader.read_bool()?;
        if vmcb_memtype > 8 || self.in_svm_guest && !has_vmcb {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::SVMStateInvalid,
            )));
        }
        // A second line behind the whole-ISA capability check above, which
        // normally rejects a cross-model image first. It is kept because it
        // guards this field specifically: it is what makes reading the VMCB
        // block conditional on the same answer that wrote it.
        if has_vmcb != self.svm_supported() {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::SVMCapabilityDoesNotMatch,
            )));
        }
        if vmcbptr != 0 && vmcbptr & 0xFFF != 0 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::VMCBPointerNotPageAligned,
            )));
        }
        self.vmcbptr = BxPhyAddress::new(vmcbptr);
        self.vmcb_memtype = vmcb_memtype;
        if has_vmcb {
            restore_v3_vmcb_cache(reader, &mut self.vmcb)?;
        }

        // These fields are caches derived by normal CR/mode writes.  They are
        // intentionally rebuilt only after every architectural input decoded.
        self.set_pkeys(self.pkru, self.pkrs);
        self.handle_fpu_mmx_mode_change();
        self.handle_sse_mode_change();
        self.handle_avx_mode_change();
        self.update_fetch_mode_mask();
        self.handle_alignment_check();

        // The VMCB backing is a host mapping and stays deliberately absent until
        // the parent restores memory and runs its post-restore cache hook.
        self.vmcb_host_offset = None;
        Ok(())
    }
}

/// A sink that keeps only the length of what was written to it.
///
/// The CPU body's declared length is derived by encoding it once against this,
/// so the figure cannot disagree with what [`BxCpuC::save_snapshot_v3_body`]
/// actually writes — the two are the same code path.
#[derive(Default)]
struct SnapshotLenWriter {
    len: u64,
}

impl SnapWrite for SnapshotLenWriter {
    type Error = core::convert::Infallible;

    fn write_bytes(&mut self, bytes: &[u8]) -> rusty_box_core::snap::StreamResult<Self::Error> {
        let bytes_len = u64::try_from(bytes.len())
            .map_err(|_| rusty_box_core::snap::LengthFault::BufferLengthDoesNotFitWire)?;
        self.len = checked_snapshot_len_add(self.len, bytes_len)?;
        Ok(())
    }
}

fn write_i32<W: SnapWrite>(writer: &mut W, value: i32) -> SnapResult<(), W::Error> {
    Ok(writer.write_u32(u32::from_le_bytes(value.to_le_bytes()))?)
}

fn read_i32<R: SnapRead>(reader: &mut R) -> SnapResult<i32, R::Error> {
    Ok(i32::from_le_bytes(reader.read_u32()?.to_le_bytes()))
}

fn cpu_mode_to_wire(mode: CpuMode) -> u32 {
    match mode {
        CpuMode::Ia32Real => 0,
        CpuMode::Ia32V8086 => 1,
        CpuMode::Ia32Protected => 2,
        CpuMode::LongCompat => 3,
        CpuMode::Long64 => 4,
    }
}

fn cpu_mode_from_wire(value: u32) -> SnapResult<CpuMode> {
    match value {
        0 => Ok(CpuMode::Ia32Real),
        1 => Ok(CpuMode::Ia32V8086),
        2 => Ok(CpuMode::Ia32Protected),
        3 => Ok(CpuMode::LongCompat),
        4 => Ok(CpuMode::Long64),
        _ => Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::ModeInvalid,
        ))),
    }
}

fn activity_state_to_wire(state: CpuActivityState) -> u32 {
    match state {
        CpuActivityState::Active => 0,
        CpuActivityState::Hlt => 1,
        CpuActivityState::Shutdown => 2,
        CpuActivityState::WaitForSipi | CpuActivityState::VmxLastActivityState => 3,
        CpuActivityState::Mwait => 4,
        CpuActivityState::MwaitIf => 5,
    }
}

fn activity_state_from_wire(value: u32) -> SnapResult<CpuActivityState> {
    match value {
        0 => Ok(CpuActivityState::Active),
        1 => Ok(CpuActivityState::Hlt),
        2 => Ok(CpuActivityState::Shutdown),
        3 => Ok(CpuActivityState::WaitForSipi),
        4 => Ok(CpuActivityState::Mwait),
        5 => Ok(CpuActivityState::MwaitIf),
        _ => Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::ActivityStateInvalid,
        ))),
    }
}

fn validate_last_exception_type(value: i32) -> SnapResult<()> {
    if matches!(value, -1 | 0 | 1 | 2 | 10) {
        Ok(())
    } else {
        Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::LastExceptionTypeInvalid,
        )))
    }
}

fn validate_mode_state(
    mode: CpuMode,
    cr0: BxCr0,
    efer: BxEfer,
    eflags: EFlags,
    sregs: &[BxSegmentReg; 6],
) -> SnapResult<()> {
    let pe = cr0.contains(BxCr0::PE);
    let lma = efer.contains(BxEfer::LMA);
    let vm = eflags.contains(EFlags::VM);
    let cs_long = sregs
        .get(1)
        .ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::SegmentRegisterTopologyInvalid,
            ))
        })?
        .cache
        .u
        .segment_l();
    let valid = match mode {
        CpuMode::Ia32Real => !pe && !lma && !vm,
        CpuMode::Ia32V8086 => pe && !lma && vm,
        CpuMode::Ia32Protected => pe && !lma && !vm,
        CpuMode::LongCompat => pe && lma && !vm && !cs_long,
        CpuMode::Long64 => pe && lma && !vm && cs_long,
    };
    if valid {
        Ok(())
    } else {
        Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::ModeConflictsControlAndSegmentState,
        )))
    }
}

fn is_canonical_to_width(address: u64, width: u32) -> bool {
    if width == 0 || width > 64 {
        return false;
    }
    let signed = i64::from_ne_bytes(address.to_ne_bytes());
    let shifted = signed >> (width - 1);
    u64::from_ne_bytes(shifted.wrapping_add(1).to_ne_bytes()) < 2
}

// ============================================================================
// Segment register helpers
// ============================================================================

use super::descriptor::{BxGlobalSegmentReg, BxSegmentReg};

fn write_v3_seg_reg<W: SnapWrite>(writer: &mut W, seg: &BxSegmentReg) -> SnapResult<(), W::Error> {
    writer.write_u16(seg.selector.value)?;
    writer.write_u16(seg.selector.index)?;
    writer.write_u16(seg.selector.ti)?;
    writer.write_u8(seg.selector.rpl)?;
    writer.write_u32(seg.cache.valid)?;
    writer.write_bool(seg.cache.p)?;
    writer.write_u8(seg.cache.dpl)?;
    writer.write_bool(seg.cache.segment)?;
    writer.write_u8(seg.cache.r#type)?;
    writer.write_u64(seg.cache.u.segment_base().get())?;
    writer.write_u32(seg.cache.u.segment_limit_scaled())?;
    writer.write_bool(seg.cache.u.segment_g())?;
    writer.write_bool(seg.cache.u.segment_d_b())?;
    writer.write_bool(seg.cache.u.segment_l())?;
    Ok(writer.write_bool(seg.cache.u.segment_avl())?)
}

fn read_v3_seg_reg<R: SnapRead>(
    reader: &mut R,
    seg: &mut BxSegmentReg,
) -> SnapResult<(), R::Error> {
    let selector_value = reader.read_u16()?;
    let selector_index = reader.read_u16()?;
    let selector_ti = reader.read_u16()?;
    let selector_rpl = reader.read_u8()?;
    let expected_index = selector_value >> 3;
    let expected_ti = (selector_value >> 2) & 1;
    let expected_rpl = u8::try_from(selector_value & 3).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::SelectorRPLDoesNotFitU8,
        ))
    })?;
    if selector_index != expected_index
        || selector_ti != expected_ti
        || selector_rpl != expected_rpl
    {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::SegmentSelectorCacheInconsistent,
        )));
    }

    let valid = reader.read_u32()?;
    let present = reader.read_bool()?;
    let dpl = reader.read_u8()?;
    let segment = reader.read_bool()?;
    let descriptor_type = reader.read_u8()?;
    let base = reader.read_u64()?;
    let limit_scaled = reader.read_u32()?;
    let granularity = reader.read_bool()?;
    let default_size = reader.read_bool()?;
    let long_mode = reader.read_bool()?;
    let available = reader.read_bool()?;
    const VALID_CACHE_BITS: u32 = super::descriptor::SegAccess::VALID.bits()
        | super::descriptor::SegAccess::ALL_ACCESS.bits();
    if valid & !VALID_CACHE_BITS != 0
        || dpl > 3
        || descriptor_type > 0x0F
        || granularity && limit_scaled & 0x0FFF != 0x0FFF
        || long_mode && (!segment || default_size)
    {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::SegmentCacheInvalid,
        )));
    }

    seg.selector.value = selector_value;
    seg.selector.index = selector_index;
    seg.selector.ti = selector_ti;
    seg.selector.rpl = selector_rpl;
    seg.cache.valid = valid;
    seg.cache.p = present;
    seg.cache.dpl = dpl;
    seg.cache.segment = segment;
    seg.cache.r#type = descriptor_type;
    seg.cache.u.set_segment_base(BxLinAddress::new(base));
    seg.cache.u.set_segment_limit_scaled(limit_scaled);
    seg.cache.u.set_segment_g(granularity);
    seg.cache.u.set_segment_d_b(default_size);
    seg.cache.u.set_segment_l(long_mode);
    seg.cache.u.set_segment_avl(available);
    Ok(())
}

fn write_v3_global_seg<W: SnapWrite>(
    writer: &mut W,
    seg: &BxGlobalSegmentReg,
) -> SnapResult<(), W::Error> {
    writer.write_u64(seg.base.get())?;
    Ok(writer.write_u16(seg.limit)?)
}

fn read_v3_global_seg<R: SnapRead>(
    reader: &mut R,
    seg: &mut BxGlobalSegmentReg,
) -> SnapResult<(), R::Error> {
    seg.base = BxLinAddress::new(reader.read_u64()?);
    seg.limit = reader.read_u16()?;
    Ok(())
}

fn save_v3_fixed_msrs<W: SnapWrite>(
    writer: &mut W,
    msr: &super::cpu::BxRegsMsr,
) -> SnapResult<(), W::Error> {
    writer.write_u64(msr.apicbase)?;
    writer.write_u64(msr.star)?;
    writer.write_u64(msr.lstar)?;
    writer.write_u64(msr.cstar)?;
    writer.write_u32(msr.fmask)?;
    writer.write_u64(msr.kernelgsbase)?;
    writer.write_u32(msr.tsc_aux)?;
    writer.write_u32(msr.sysenter_cs_msr)?;
    writer.write_u64(msr.sysenter_esp_msr)?;
    writer.write_u64(msr.sysenter_eip_msr)?;
    writer.write_u64(msr.pat.U64())?;
    for value in &msr.mtrrphys {
        writer.write_u64(*value)?;
    }
    writer.write_u64(msr.mtrrfix64k.U64())?;
    for value in &msr.mtrrfix16k {
        writer.write_u64(value.U64())?;
    }
    for value in &msr.mtrrfix4k {
        writer.write_u64(value.U64())?;
    }
    writer.write_u32(msr.mtrr_deftype)?;
    writer.write_u32(msr.ia32_feature_ctrl)?;
    writer.write_u32(msr.svm_vm_cr)?;
    writer.write_u64(msr.svm_hsave_pa)?;
    writer.write_u64(msr.ia32_xss)?;
    for value in &msr.ia32_cet_control {
        writer.write_u64(*value)?;
    }
    for value in &msr.ia32_pl_ssp {
        writer.write_u64(*value)?;
    }
    writer.write_u64(msr.ia32_interrupt_ssp_table)?;
    for value in &msr.ia32_fred_rsp {
        writer.write_u64(*value)?;
    }
    for value in &msr.ia32_fred_ssp {
        writer.write_u64(*value)?;
    }
    writer.write_u64(msr.ia32_fred_stack_levels)?;
    writer.write_u64(msr.ia32_fred_cfg)?;
    writer.write_u32(msr.ia32_umwait_ctrl)?;
    writer.write_u32(msr.ia32_spec_ctrl)?;
    Ok(writer.write_u64(msr.ia32_user_msr_ctrl)?)
}

fn restore_v3_fixed_msrs<R: SnapRead>(
    reader: &mut R,
    msr: &mut super::cpu::BxRegsMsr,
    ia32_xss_suppmask: u32,
) -> SnapResult<(), R::Error> {
    msr.apicbase = reader.read_u64()?;
    msr.star = reader.read_u64()?;
    msr.lstar = reader.read_u64()?;
    msr.cstar = reader.read_u64()?;
    msr.fmask = reader.read_u32()?;
    msr.kernelgsbase = reader.read_u64()?;
    msr.tsc_aux = reader.read_u32()?;
    msr.sysenter_cs_msr = reader.read_u32()?;
    msr.sysenter_esp_msr = reader.read_u64()?;
    msr.sysenter_eip_msr = reader.read_u64()?;
    msr.pat.set_U64(reader.read_u64()?);
    for value in &mut msr.mtrrphys {
        *value = reader.read_u64()?;
    }
    msr.mtrrfix64k.set_U64(reader.read_u64()?);
    for value in &mut msr.mtrrfix16k {
        value.set_U64(reader.read_u64()?);
    }
    for value in &mut msr.mtrrfix4k {
        value.set_U64(reader.read_u64()?);
    }
    msr.mtrr_deftype = reader.read_u32()?;
    msr.ia32_feature_ctrl = reader.read_u32()?;
    msr.svm_vm_cr = reader.read_u32()?;
    msr.svm_hsave_pa = reader.read_u64()?;
    let ia32_xss = reader.read_u64()?;
    if ia32_xss & !u64::from(ia32_xss_suppmask) != 0 {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::IA32XSSContainsUnsupportedStateBits,
        )));
    }
    msr.ia32_xss = ia32_xss;
    for value in &mut msr.ia32_cet_control {
        *value = reader.read_u64()?;
    }
    for value in &mut msr.ia32_pl_ssp {
        *value = reader.read_u64()?;
    }
    msr.ia32_interrupt_ssp_table = reader.read_u64()?;
    for value in &mut msr.ia32_fred_rsp {
        *value = reader.read_u64()?;
    }
    for value in &mut msr.ia32_fred_ssp {
        *value = reader.read_u64()?;
    }
    msr.ia32_fred_stack_levels = reader.read_u64()?;
    msr.ia32_fred_cfg = reader.read_u64()?;
    msr.ia32_umwait_ctrl = reader.read_u32()?;
    msr.ia32_spec_ctrl = reader.read_u32()?;
    msr.ia32_user_msr_ctrl = reader.read_u64()?;
    Ok(())
}

fn restore_v3_uintr<R: SnapRead>(
    reader: &mut R,
    uintr: &mut super::cpu::Uintr,
    supports_uintr: bool,
    linaddr_width: u8,
) -> SnapResult<(), R::Error> {
    let ui_handler = reader.read_u64()?;
    let stack_adjust = reader.read_u64()?;
    let uinv = reader.read_u32()?;
    let uitt_size = reader.read_u32()?;
    let uitt_addr = reader.read_u64()?;
    let upid_addr = reader.read_u64()?;
    let uirr = reader.read_u64()?;
    let uif = reader.read_bool()?;
    if uinv > u32::from(u8::MAX)
        || !is_canonical_to_width(ui_handler, u32::from(linaddr_width))
        || !is_canonical_to_width(stack_adjust, u32::from(linaddr_width))
        || !is_canonical_to_width(uitt_addr, u32::from(linaddr_width))
        || !is_canonical_to_width(upid_addr, u32::from(linaddr_width))
        || upid_addr & 0x3F != 0
        || uitt_addr & 0x0E != 0
        || !supports_uintr
            && (ui_handler != 0
                || stack_adjust != 0
                || uinv != 0
                || uitt_size != 0
                || uitt_addr != 0
                || upid_addr != 0
                || uirr != 0
                || uif)
    {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::UINTRStateInvalid,
        )));
    }
    uintr.ui_handler = ui_handler;
    uintr.stack_adjust = stack_adjust;
    uintr.uinv = uinv;
    uintr.uitt_size = uitt_size;
    uintr.uitt_addr = uitt_addr;
    uintr.upid_addr = upid_addr;
    uintr.uirr = uirr;
    uintr.uif = uif;
    Ok(())
}

fn write_v3_amx<W: SnapWrite>(
    writer: &mut W,
    amx: Option<&super::avx::AMX>,
) -> SnapResult<(), W::Error> {
    match amx {
        Some(amx) => {
            writer.write_bool(true)?;
            writer.write_u32(amx.palette_id)?;
            writer.write_u32(amx.start_row)?;
            for tilecfg in &amx.tilecfg {
                writer.write_u32(tilecfg.rows)?;
                writer.write_u32(tilecfg.bytes_per_row)?;
            }
            for tile in &amx.tile {
                writer.write_bytes(tile)?;
            }
            Ok(writer.write_u8(amx.tile_use_tracker)?)
        }
        None => Ok(writer.write_bool(false)?),
    }
}

fn restore_v3_amx<R: SnapRead>(
    reader: &mut R,
    amx: &mut Option<alloc::boxed::Box<super::avx::AMX>>,
) -> SnapResult<(), R::Error> {
    let has_amx = reader.read_bool()?;
    if has_amx != amx.is_some() {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::AMXCapabilityDoesNotMatch,
        )));
    }
    let Some(amx) = amx.as_deref_mut() else {
        return Ok(());
    };
    let palette_id = reader.read_u32()?;
    let start_row = reader.read_u32()?;
    if palette_id > 1 || start_row > 16 {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::AMXPaletteOrStartRowInvalid,
        )));
    }
    amx.palette_id = palette_id;
    amx.start_row = start_row;
    for tilecfg in &mut amx.tilecfg {
        let rows = reader.read_u32()?;
        let bytes_per_row = reader.read_u32()?;
        if rows > 16 || bytes_per_row > 64 {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
                crate::snapshot::CpuSnapshotFault::AMXTileConfigurationInvalid,
            )));
        }
        tilecfg.rows = rows;
        tilecfg.bytes_per_row = bytes_per_row;
    }
    for tile in &mut amx.tile {
        reader.read_bytes(tile)?;
    }
    amx.tile_use_tracker = reader.read_u8()?;
    Ok(())
}

macro_rules! write_v3_fields {
    ($writer:expr; $($method:ident($value:expr)),* $(,)?) => {
        $(
            $writer.$method($value)?;
        )*
    };
}

macro_rules! read_v3_fields {
    ($reader:expr, $target:ident; $($method:ident => $field:ident),* $(,)?) => {
        $(
            $target.$field = $reader.$method()?;
        )*
    };
}

fn save_v3_vmcs_cache<W: SnapWrite>(
    writer: &mut W,
    vm: &super::vmx::VmcsCache,
) -> SnapResult<(), W::Error> {
    write_v3_fields!(writer;
        write_u64(vm.host_cr0), write_u64(vm.host_cr3), write_u64(vm.host_cr4),
        write_u64(vm.host_rsp), write_u64(vm.host_rip),
        write_u16(vm.host_cs_selector), write_u16(vm.host_ss_selector),
        write_u16(vm.host_ds_selector), write_u16(vm.host_es_selector),
        write_u16(vm.host_fs_selector), write_u16(vm.host_gs_selector),
        write_u16(vm.host_tr_selector),
        write_u64(vm.host_fs_base), write_u64(vm.host_gs_base),
        write_u64(vm.host_tr_base), write_u64(vm.host_gdtr_base),
        write_u64(vm.host_idtr_base), write_u64(vm.host_ia32_efer),
        write_u64(vm.host_ia32_pat), write_u32(vm.host_sysenter_cs),
        write_u64(vm.host_sysenter_esp), write_u64(vm.host_sysenter_eip),
        write_u64(vm.host_perf_global_ctrl), write_u64(vm.host_pkrs),
        write_u64(vm.host_ia32_spec_ctrl), write_u64(vm.host_ia32_s_cet),
        write_u64(vm.host_ssp), write_u64(vm.host_interrupt_ssp_table_addr),
        write_u64(vm.host_fred_config)
    );
    for value in &vm.host_fred_rsp {
        writer.write_u64(*value)?;
    }
    writer.write_u64(vm.host_fred_stack_levels)?;
    for value in &vm.host_fred_ssp {
        writer.write_u64(*value)?;
    }
    write_v3_fields!(writer;
        write_u64(vm.guest_cr0), write_u64(vm.guest_cr3), write_u64(vm.guest_cr4),
        write_u64(vm.guest_rsp), write_u64(vm.guest_rip), write_u64(vm.guest_rflags),
        write_u64(vm.guest_dr7), write_u64(vm.guest_ia32_efer),
        write_u64(vm.guest_ia32_pat), write_u32(vm.guest_ia32_sysenter_cs),
        write_u64(vm.guest_ia32_sysenter_esp), write_u64(vm.guest_ia32_sysenter_eip),
        write_u16(vm.guest_cs_selector), write_u16(vm.guest_ss_selector),
        write_u16(vm.guest_ds_selector), write_u16(vm.guest_es_selector),
        write_u16(vm.guest_fs_selector), write_u16(vm.guest_gs_selector),
        write_u16(vm.guest_ldtr_selector), write_u16(vm.guest_tr_selector),
        write_u64(vm.guest_cs_base), write_u64(vm.guest_ss_base),
        write_u64(vm.guest_ds_base), write_u64(vm.guest_es_base),
        write_u64(vm.guest_fs_base), write_u64(vm.guest_gs_base),
        write_u64(vm.guest_ldtr_base), write_u64(vm.guest_tr_base),
        write_u64(vm.guest_gdtr_base), write_u64(vm.guest_idtr_base),
        write_u32(vm.guest_cs_limit), write_u32(vm.guest_ss_limit),
        write_u32(vm.guest_ds_limit), write_u32(vm.guest_es_limit),
        write_u32(vm.guest_fs_limit), write_u32(vm.guest_gs_limit),
        write_u32(vm.guest_ldtr_limit), write_u32(vm.guest_tr_limit),
        write_u32(vm.guest_gdtr_limit), write_u32(vm.guest_idtr_limit),
        write_u32(vm.guest_cs_ar), write_u32(vm.guest_ss_ar),
        write_u32(vm.guest_ds_ar), write_u32(vm.guest_es_ar),
        write_u32(vm.guest_fs_ar), write_u32(vm.guest_gs_ar),
        write_u32(vm.guest_ldtr_ar), write_u32(vm.guest_tr_ar),
        write_u32(vm.guest_activity_state), write_u32(vm.guest_interruptibility_state),
        write_u64(vm.guest_ia32_s_cet), write_u64(vm.guest_ssp),
        write_u64(vm.guest_interrupt_ssp_table_addr), write_u64(vm.guest_fred_config)
    );
    for value in &vm.guest_fred_rsp {
        writer.write_u64(*value)?;
    }
    writer.write_u64(vm.guest_fred_stack_levels)?;
    for value in &vm.guest_fred_ssp {
        writer.write_u64(*value)?;
    }
    write_v3_fields!(writer;
        write_u64(vm.guest_pkrs), write_u64(vm.guest_ia32_spec_ctrl),
        write_u64(vm.guest_pending_dbg_exceptions), write_u64(vm.guest_ia32_debugctl),
        write_u32(vm.guest_smbase), write_u64(vm.vmfunc_ctrls),
        write_u64(vm.eptp_list_address), write_u32(vm.vm_instruction_error),
        write_u32(vm.exit_reason), write_u64(vm.exit_qualification),
        write_u32(vm.exit_intr_info), write_u32(vm.exit_intr_error_code),
        write_u32(vm.exit_instruction_length), write_u32(vm.exit_instruction_info),
        write_u32(vm.idt_vectoring_info), write_u32(vm.idt_vectoring_error_code),
        write_u64(vm.guest_linear_addr), write_u32(vm.pin_based_ctls),
        write_u32(vm.proc_based_ctls), write_u32(vm.secondary_proc_based_ctls),
        write_u64(vm.tertiary_proc_based_ctls), write_u64(vm.ia32_spec_ctrl_mask),
        write_u64(vm.ia32_spec_ctrl_shadow),
        write_u32(vm.vm_exit_ctls), write_u64(vm.vm_exit_ctls2),
        write_u32(vm.vm_entry_ctls), write_u32(vm.vm_entry_intr_info),
        write_u32(vm.vm_entry_exception_error_code), write_u32(vm.vm_entry_instruction_length),
        write_u32(vm.exception_bitmap), write_u32(vm.vm_pf_mask),
        write_u32(vm.vm_pf_match), write_u32(vm.vm_cr3_target_cnt)
    );
    for value in &vm.vm_cr3_target_value {
        writer.write_u64(*value)?;
    }
    write_v3_fields!(writer;
        write_u64(vm.cr0_guest_host_mask), write_u64(vm.cr4_guest_host_mask),
        write_u64(vm.cr0_read_shadow), write_u64(vm.cr4_read_shadow),
        write_u64(vm.vmcs_link_pointer), write_u64(vm.tsc_offset),
        write_u64(vm.msr_bitmap_addr)
    );
    for value in &vm.io_bitmap_addr {
        writer.write_u64(*value)?;
    }
    write_v3_fields!(writer;
        write_u64(vm.vmread_bitmap_addr), write_u64(vm.vmwrite_bitmap_addr),
        write_u32(vm.vmx_preemption_timer_value), write_u32(vm.tpr_threshold),
        write_u64(vm.virtual_apic_page_addr), write_u64(vm.pi_desc_addr),
        write_u16(vm.pi_notification_vector), write_u16(vm.vpid),
        write_u64(vm.eptptr), write_u64(vm.guest_physical_addr),
        write_u64(vm.vmentry_msr_load_addr), write_u64(vm.vmexit_msr_store_addr),
        write_u64(vm.vmexit_msr_load_addr), write_u32(vm.vmentry_msr_load_cnt),
        write_u32(vm.vmexit_msr_store_cnt), write_u32(vm.vmexit_msr_load_cnt),
        write_bool(vm.shadow_stack_prematurely_busy),
        // Virtualised-APIC state. RVI/SVI/VPPR are the guest's interrupt
        // position: restoring without them resumes a guest that has forgotten
        // which virtual interrupt it was servicing.
        write_u8(vm.rvi), write_u8(vm.svi), write_u8(vm.vppr)
    );
    for value in &vm.eoi_exit_bitmap {
        writer.write_u32(*value)?;
    }
    Ok(())
}

fn restore_v3_vmcs_cache<R: SnapRead>(
    reader: &mut R,
    vm: &mut super::vmx::VmcsCache,
) -> SnapResult<(), R::Error> {
    read_v3_fields!(reader, vm;
        read_u64 => host_cr0, read_u64 => host_cr3, read_u64 => host_cr4,
        read_u64 => host_rsp, read_u64 => host_rip,
        read_u16 => host_cs_selector, read_u16 => host_ss_selector,
        read_u16 => host_ds_selector, read_u16 => host_es_selector,
        read_u16 => host_fs_selector, read_u16 => host_gs_selector,
        read_u16 => host_tr_selector,
        read_u64 => host_fs_base, read_u64 => host_gs_base,
        read_u64 => host_tr_base, read_u64 => host_gdtr_base,
        read_u64 => host_idtr_base, read_u64 => host_ia32_efer,
        read_u64 => host_ia32_pat, read_u32 => host_sysenter_cs,
        read_u64 => host_sysenter_esp, read_u64 => host_sysenter_eip,
        read_u64 => host_perf_global_ctrl, read_u64 => host_pkrs,
        read_u64 => host_ia32_spec_ctrl, read_u64 => host_ia32_s_cet,
        read_u64 => host_ssp, read_u64 => host_interrupt_ssp_table_addr,
        read_u64 => host_fred_config
    );
    for value in &mut vm.host_fred_rsp {
        *value = reader.read_u64()?;
    }
    vm.host_fred_stack_levels = reader.read_u64()?;
    for value in &mut vm.host_fred_ssp {
        *value = reader.read_u64()?;
    }
    read_v3_fields!(reader, vm;
        read_u64 => guest_cr0, read_u64 => guest_cr3, read_u64 => guest_cr4,
        read_u64 => guest_rsp, read_u64 => guest_rip, read_u64 => guest_rflags,
        read_u64 => guest_dr7, read_u64 => guest_ia32_efer,
        read_u64 => guest_ia32_pat, read_u32 => guest_ia32_sysenter_cs,
        read_u64 => guest_ia32_sysenter_esp, read_u64 => guest_ia32_sysenter_eip,
        read_u16 => guest_cs_selector, read_u16 => guest_ss_selector,
        read_u16 => guest_ds_selector, read_u16 => guest_es_selector,
        read_u16 => guest_fs_selector, read_u16 => guest_gs_selector,
        read_u16 => guest_ldtr_selector, read_u16 => guest_tr_selector,
        read_u64 => guest_cs_base, read_u64 => guest_ss_base,
        read_u64 => guest_ds_base, read_u64 => guest_es_base,
        read_u64 => guest_fs_base, read_u64 => guest_gs_base,
        read_u64 => guest_ldtr_base, read_u64 => guest_tr_base,
        read_u64 => guest_gdtr_base, read_u64 => guest_idtr_base,
        read_u32 => guest_cs_limit, read_u32 => guest_ss_limit,
        read_u32 => guest_ds_limit, read_u32 => guest_es_limit,
        read_u32 => guest_fs_limit, read_u32 => guest_gs_limit,
        read_u32 => guest_ldtr_limit, read_u32 => guest_tr_limit,
        read_u32 => guest_gdtr_limit, read_u32 => guest_idtr_limit,
        read_u32 => guest_cs_ar, read_u32 => guest_ss_ar,
        read_u32 => guest_ds_ar, read_u32 => guest_es_ar,
        read_u32 => guest_fs_ar, read_u32 => guest_gs_ar,
        read_u32 => guest_ldtr_ar, read_u32 => guest_tr_ar,
        read_u32 => guest_activity_state, read_u32 => guest_interruptibility_state,
        read_u64 => guest_ia32_s_cet, read_u64 => guest_ssp,
        read_u64 => guest_interrupt_ssp_table_addr, read_u64 => guest_fred_config
    );
    for value in &mut vm.guest_fred_rsp {
        *value = reader.read_u64()?;
    }
    vm.guest_fred_stack_levels = reader.read_u64()?;
    for value in &mut vm.guest_fred_ssp {
        *value = reader.read_u64()?;
    }
    read_v3_fields!(reader, vm;
        read_u64 => guest_pkrs, read_u64 => guest_ia32_spec_ctrl,
        read_u64 => guest_pending_dbg_exceptions, read_u64 => guest_ia32_debugctl,
        read_u32 => guest_smbase, read_u64 => vmfunc_ctrls,
        read_u64 => eptp_list_address, read_u32 => vm_instruction_error,
        read_u32 => exit_reason, read_u64 => exit_qualification,
        read_u32 => exit_intr_info, read_u32 => exit_intr_error_code,
        read_u32 => exit_instruction_length, read_u32 => exit_instruction_info,
        read_u32 => idt_vectoring_info, read_u32 => idt_vectoring_error_code,
        read_u64 => guest_linear_addr, read_u32 => pin_based_ctls,
        read_u32 => proc_based_ctls, read_u32 => secondary_proc_based_ctls,
        read_u64 => tertiary_proc_based_ctls, read_u64 => ia32_spec_ctrl_mask,
        read_u64 => ia32_spec_ctrl_shadow,
        read_u32 => vm_exit_ctls, read_u64 => vm_exit_ctls2,
        read_u32 => vm_entry_ctls, read_u32 => vm_entry_intr_info,
        read_u32 => vm_entry_exception_error_code, read_u32 => vm_entry_instruction_length,
        read_u32 => exception_bitmap, read_u32 => vm_pf_mask,
        read_u32 => vm_pf_match, read_u32 => vm_cr3_target_cnt
    );
    if vm.guest_activity_state > 3 || vm.vm_cr3_target_cnt > 4 {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::VMCSActivityOrControlFieldInvalid,
        )));
    }
    for value in &mut vm.vm_cr3_target_value {
        *value = reader.read_u64()?;
    }
    read_v3_fields!(reader, vm;
        read_u64 => cr0_guest_host_mask, read_u64 => cr4_guest_host_mask,
        read_u64 => cr0_read_shadow, read_u64 => cr4_read_shadow,
        read_u64 => vmcs_link_pointer, read_u64 => tsc_offset,
        read_u64 => msr_bitmap_addr
    );
    for value in &mut vm.io_bitmap_addr {
        *value = reader.read_u64()?;
    }
    read_v3_fields!(reader, vm;
        read_u64 => vmread_bitmap_addr, read_u64 => vmwrite_bitmap_addr,
        read_u32 => vmx_preemption_timer_value, read_u32 => tpr_threshold,
        read_u64 => virtual_apic_page_addr, read_u64 => pi_desc_addr,
        read_u16 => pi_notification_vector, read_u16 => vpid,
        read_u64 => eptptr, read_u64 => guest_physical_addr,
        read_u64 => vmentry_msr_load_addr, read_u64 => vmexit_msr_store_addr,
        read_u64 => vmexit_msr_load_addr, read_u32 => vmentry_msr_load_cnt,
        read_u32 => vmexit_msr_store_cnt, read_u32 => vmexit_msr_load_cnt,
        read_bool => shadow_stack_prematurely_busy,
        read_u8 => rvi, read_u8 => svi, read_u8 => vppr
    );
    for value in &mut vm.eoi_exit_bitmap {
        *value = reader.read_u32()?;
    }
    if vm.tpr_threshold > 15 {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::VMCSTPRThresholdInvalid,
        )));
    }
    Ok(())
}

fn validate_vmx_state(
    supports_vmx: bool,
    vmcsptr: u64,
    vmcs_memtype: u32,
    vmxonptr: u64,
    in_vmx: bool,
    in_vmx_guest: bool,
    in_smm_vmx: bool,
    in_smm_vmx_guest: bool,
) -> SnapResult<()> {
    let invalid_ptr = super::vmx::BX_INVALID_VMCSPTR.get();
    if vmcs_memtype > 8
        || vmcsptr != invalid_ptr && vmcsptr & 0x0FFF != 0
        || vmxonptr != invalid_ptr && vmxonptr & 0x0FFF != 0
        || in_vmx_guest && !in_vmx
        || in_smm_vmx_guest && !in_smm_vmx
        || (in_vmx || in_vmx_guest || in_smm_vmx || in_smm_vmx_guest) && !supports_vmx
    {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::VMXStateInvalid,
        )));
    }
    Ok(())
}

fn save_v3_vmcb_cache<W: SnapWrite>(
    writer: &mut W,
    vmcb: &super::svm::VmcbCache,
) -> SnapResult<(), W::Error> {
    for seg in &vmcb.host_state.sregs {
        write_v3_seg_reg(writer, seg)?;
    }
    write_v3_global_seg(writer, &vmcb.host_state.gdtr)?;
    write_v3_global_seg(writer, &vmcb.host_state.idtr)?;
    write_v3_fields!(writer;
        write_u32(vmcb.host_state.efer.bits()), write_u32(vmcb.host_state.cr0.bits()),
        write_u64(vmcb.host_state.cr4.bits()), write_u64(vmcb.host_state.cr3),
        write_u32(vmcb.host_state.eflags), write_u64(vmcb.host_state.rip),
        write_u64(vmcb.host_state.rsp), write_u64(vmcb.host_state.rax),
        write_u64(vmcb.host_state.pat_msr.U64()),
        write_u16(vmcb.ctrls.cr_rd_ctrl), write_u16(vmcb.ctrls.cr_wr_ctrl),
        write_u16(vmcb.ctrls.dr_rd_ctrl), write_u16(vmcb.ctrls.dr_wr_ctrl),
        write_u32(vmcb.ctrls.exceptions_intercept)
    );
    for value in &vmcb.ctrls.intercept_vector {
        writer.write_u32(*value)?;
    }
    write_v3_fields!(writer;
        write_u32(vmcb.ctrls.exitintinfo), write_u32(vmcb.ctrls.exitintinfo_error_code),
        write_u32(vmcb.ctrls.eventinj), write_u64(vmcb.ctrls.iopm_base.get()),
        write_u64(vmcb.ctrls.msrpm_base.get()), write_u8(vmcb.ctrls.v_tpr),
        write_u8(vmcb.ctrls.v_intr_prio), write_bool(vmcb.ctrls.v_ignore_tpr),
        write_bool(vmcb.ctrls.v_intr_masking), write_u8(vmcb.ctrls.v_intr_vector),
        write_bool(vmcb.ctrls.nested_paging), write_u64(vmcb.ctrls.ncr3),
        write_u16(vmcb.ctrls.pause_filter_count), write_u16(vmcb.ctrls.pause_filter_threshold),
        write_u64(vmcb.ctrls.last_pause_time)
    );
    Ok(())
}

fn restore_v3_vmcb_cache<R: SnapRead>(
    reader: &mut R,
    vmcb: &mut super::svm::VmcbCache,
) -> SnapResult<(), R::Error> {
    for seg in &mut vmcb.host_state.sregs {
        read_v3_seg_reg(reader, seg)?;
    }
    read_v3_global_seg(reader, &mut vmcb.host_state.gdtr)?;
    read_v3_global_seg(reader, &mut vmcb.host_state.idtr)?;
    vmcb.host_state.efer = BxEfer::from_bits(reader.read_u32()?).ok_or_else(|| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::VMCBHostEFERContainsReservedBits,
        ))
    })?;
    vmcb.host_state.cr0 = BxCr0::from_bits(reader.read_u32()?).ok_or_else(|| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::VMCBHostCR0ContainsReservedBits,
        ))
    })?;
    vmcb.host_state.cr4 = BxCr4::from_bits(reader.read_u64()?).ok_or_else(|| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::VMCBHostCR4ContainsReservedBits,
        ))
    })?;
    vmcb.host_state.cr3 = reader.read_u64()?;
    let host_eflags = reader.read_u32()?;
    EFlags::from_bits(host_eflags).ok_or_else(|| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::VMCBHostEFLAGSContainsReservedBits,
        ))
    })?;
    vmcb.host_state.eflags = host_eflags;
    vmcb.host_state.rip = reader.read_u64()?;
    vmcb.host_state.rsp = reader.read_u64()?;
    vmcb.host_state.rax = reader.read_u64()?;
    vmcb.host_state.pat_msr.set_U64(reader.read_u64()?);
    vmcb.ctrls.cr_rd_ctrl = reader.read_u16()?;
    vmcb.ctrls.cr_wr_ctrl = reader.read_u16()?;
    vmcb.ctrls.dr_rd_ctrl = reader.read_u16()?;
    vmcb.ctrls.dr_wr_ctrl = reader.read_u16()?;
    vmcb.ctrls.exceptions_intercept = reader.read_u32()?;
    for value in &mut vmcb.ctrls.intercept_vector {
        *value = reader.read_u32()?;
    }
    vmcb.ctrls.exitintinfo = reader.read_u32()?;
    vmcb.ctrls.exitintinfo_error_code = reader.read_u32()?;
    vmcb.ctrls.eventinj = reader.read_u32()?;
    vmcb.ctrls.iopm_base = BxPhyAddress::new(reader.read_u64()?);
    vmcb.ctrls.msrpm_base = BxPhyAddress::new(reader.read_u64()?);
    let v_tpr = reader.read_u8()?;
    let v_intr_prio = reader.read_u8()?;
    let v_ignore_tpr = reader.read_bool()?;
    let v_intr_masking = reader.read_bool()?;
    let v_intr_vector = reader.read_u8()?;
    let nested_paging = reader.read_bool()?;
    if v_tpr > 15 || v_intr_prio > 15 {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cpu(
            crate::snapshot::CpuSnapshotFault::VMCBVirtualInterruptPriorityInvalid,
        )));
    }
    vmcb.ctrls.v_tpr = v_tpr;
    vmcb.ctrls.v_intr_prio = v_intr_prio;
    vmcb.ctrls.v_ignore_tpr = v_ignore_tpr;
    vmcb.ctrls.v_intr_masking = v_intr_masking;
    vmcb.ctrls.v_intr_vector = v_intr_vector;
    vmcb.ctrls.nested_paging = nested_paging;
    vmcb.ctrls.ncr3 = reader.read_u64()?;
    vmcb.ctrls.pause_filter_count = reader.read_u16()?;
    vmcb.ctrls.pause_filter_threshold = reader.read_u16()?;
    vmcb.ctrls.last_pause_time = reader.read_u64()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::CpuMode;
    use crate::config::BxPhyAddress;
    use crate::cpu::builder::BxCpuBuilder;
    use crate::cpu::crregs::{BxCr0, BxEfer};
    use crate::cpu::decoder::BxSegregs;
    use crate::cpu::eflags::EFlags;
    use crate::cpu::{CpuModel, ResetReason};
    use crate::snapshot::SnapshotReader;

    /// Round-trip the VMX state through a CPU snapshot, on a model that has
    /// VMX. The tail assertions double as a lockstep check: any save/restore
    /// misalignment earlier in the blob corrupts them.
    ///
    /// VMX and SVM are tested apart because no processor has both, and the
    /// restore now says so: a machine claiming to be an SVM guest on a model
    /// without SVM is refused. One test setting both flags was describing a
    /// processor that cannot exist.
    #[test]
    fn snapshot_round_trips_vmx_state() {
        let mut cpu = BxCpuBuilder::new().build().unwrap();
        cpu.reset(ResetReason::Hardware);

        cpu.in_vmx = true;
        cpu.in_vmx_guest = true;
        cpu.in_smm_vmx = true;
        cpu.in_smm_vmx_guest = true;
        cpu.vmcsptr = BxPhyAddress::new(0x0012_3000);
        cpu.vmxonptr = BxPhyAddress::new(0x0056_7000);

        cpu.vmcs.host_cr0 = 0x8000_0031; // first serialized field
        cpu.vmcs.guest_cs_selector = 0x1234;
        cpu.vmcs.exit_reason = 0x77;
        cpu.vmcs.exit_qualification = 0xABCD_EF01;

        let mut blob = Vec::new();
        cpu.save_snapshot_v3_body(&mut blob).unwrap();

        let mut restored = BxCpuBuilder::new().build().unwrap();
        restored.reset(ResetReason::Hardware);
        let mut reader = SnapshotReader::new(blob.as_slice(), blob.len() as u64).unwrap();
        restored
            .restore_snapshot_v3_body(&mut reader, cpu.snapshot_cpu_id())
            .unwrap();
        reader.finish_exact().unwrap();

        assert!(restored.in_vmx);
        assert!(restored.in_vmx_guest);
        assert!(restored.in_smm_vmx);
        assert!(restored.in_smm_vmx_guest);
        assert_eq!(restored.vmcsptr, BxPhyAddress::new(0x0012_3000));
        assert_eq!(restored.vmxonptr, BxPhyAddress::new(0x0056_7000));

        assert_eq!(restored.vmcs.host_cr0, 0x8000_0031);
        assert_eq!(restored.vmcs.guest_cs_selector, 0x1234);
        assert_eq!(restored.vmcs.exit_reason, 0x77);
        assert_eq!(restored.vmcs.exit_qualification, 0xABCD_EF01);
    }

    /// Round-trip the SVM state, including the VMCB cache, on a model that
    /// has SVM. The tail assertions (VMCB pause fields) are the lockstep
    /// check for this blob.
    #[test]
    fn snapshot_round_trips_svm_state_including_the_vmcb_cache() {
        let mut cpu = BxCpuBuilder::new_with_model(CpuModel::amd_ryzen())
            .build()
            .unwrap();
        cpu.reset(ResetReason::Hardware);

        cpu.in_svm_guest = true;
        cpu.svm_gif = false;
        cpu.vmcbptr = BxPhyAddress::new(0x009A_B000);
        cpu.vmcb_host_offset = Some(0xDEAD_BEEF); // must NOT survive a restore
        cpu.msr.svm_hsave_pa = 0x00DE_F000;
        cpu.msr.svm_vm_cr = 0x2;

        cpu.vmcb.ctrls.intercept_vector[1] = 0xAA55;
        cpu.vmcb.ctrls.ncr3 = 0x0004_2000;
        cpu.vmcb.ctrls.v_tpr = 0x0F;
        cpu.vmcb.ctrls.nested_paging = true;
        cpu.vmcb.ctrls.pause_filter_count = 0x1111;
        cpu.vmcb.ctrls.pause_filter_threshold = 0x2222;
        cpu.vmcb.ctrls.last_pause_time = 0x3333_4444_5555_6666;
        cpu.vmcb.host_state.rax = 0x7777_8888;
        cpu.vmcb.host_state.eflags = 0x0000_0202;

        let mut blob = Vec::new();
        cpu.save_snapshot_v3_body(&mut blob).unwrap();

        let mut restored = BxCpuBuilder::new_with_model(CpuModel::amd_ryzen())
            .build()
            .unwrap();
        restored.reset(ResetReason::Hardware);
        let mut reader = SnapshotReader::new(blob.as_slice(), blob.len() as u64).unwrap();
        restored
            .restore_snapshot_v3_body(&mut reader, cpu.snapshot_cpu_id())
            .unwrap();
        reader.finish_exact().unwrap();

        assert!(restored.in_svm_guest);
        assert!(!restored.svm_gif);
        assert_eq!(restored.vmcbptr.get(), 0x009A_B000);
        assert_eq!(
            restored.vmcb_host_offset, None,
            "cached host pointer must be re-resolved after restore"
        );
        assert_eq!(restored.msr.svm_hsave_pa, 0x00DE_F000);
        assert_eq!(restored.msr.svm_vm_cr, 0x2);

        let vmcb = &restored.vmcb;
        assert_eq!(vmcb.ctrls.intercept_vector[1], 0xAA55);
        assert_eq!(vmcb.ctrls.ncr3, 0x0004_2000);
        assert_eq!(vmcb.ctrls.v_tpr, 0x0F);
        assert!(vmcb.ctrls.nested_paging);
        assert_eq!(vmcb.host_state.rax, 0x7777_8888);
        assert_eq!(vmcb.host_state.eflags, 0x0000_0202);
        assert_eq!(vmcb.ctrls.pause_filter_count, 0x1111);
        assert_eq!(vmcb.ctrls.pause_filter_threshold, 0x2222);
        assert_eq!(vmcb.ctrls.last_pause_time, 0x3333_4444_5555_6666);
    }

    /// Whether a snapshot carries a VMCB block is the CPU MODEL's answer, so
    /// a stream written by a model without SVM restores into another such
    /// model and is refused by one with SVM — rather than being read as
    /// though the block were there.
    ///
    /// This is the real scenario the check exists for: carrying an image
    /// between machines. It used to be staged by assigning the cache field
    /// directly, which tested the field rather than the capability, and could
    /// pass while the capability check was reading the wrong thing.
    #[test]
    fn a_snapshot_from_a_model_without_svm_is_refused_by_a_model_with_it() {
        let mut cpu = BxCpuBuilder::new().build().unwrap();
        cpu.reset(ResetReason::Hardware);
        assert!(
            !cpu.svm_supported(),
            "Skylake-X is the no-SVM side of this test"
        );

        let mut blob = Vec::new();
        cpu.save_snapshot_v3_body(&mut blob).unwrap();

        let mut restored = BxCpuBuilder::new().build().unwrap();
        restored.reset(ResetReason::Hardware);
        let mut reader = SnapshotReader::new(blob.as_slice(), blob.len() as u64).unwrap();
        restored
            .restore_snapshot_v3_body(&mut reader, cpu.snapshot_cpu_id())
            .unwrap();
        reader.finish_exact().unwrap();

        let mut mismatched = BxCpuBuilder::new_with_model(CpuModel::amd_ryzen())
            .build()
            .unwrap();
        mismatched.reset(ResetReason::Hardware);
        assert!(
            mismatched.svm_supported(),
            "Ryzen is the SVM side of this test"
        );
        let mut reader = SnapshotReader::new(blob.as_slice(), blob.len() as u64).unwrap();
        let error = mismatched
            .restore_snapshot_v3_body(&mut reader, cpu.snapshot_cpu_id())
            .unwrap_err();
        // The whole-ISA capability check fires first, and that is the one
        // that matters: what must not happen is the image loading. Asserting
        // the SVM-specific message instead would pin which guard wins rather
        // than the property, and would go green if the SVM guard were the
        // only one left.
        assert!(
            error.to_string().contains("differs from snapshot")
                || error.to_string().contains("SVM capability does not match"),
            "a cross-model image must be refused, not read: {error}"
        );
    }

    #[test]
    fn snapshot_resumes_a_populated_x87_stack() {
        use crate::cpu::memory_session::{EntryMode, MemorySession, SessionStop};
        use crate::memory::flat::FlatMemory;

        let mut source = BxCpuBuilder::new().build().unwrap();
        let mut ram = [0; 4096];
        let mut stamps = [0; 1];
        let mut memory = FlatMemory::new(&mut ram, &mut stamps).unwrap();
        memory
            .write(
                BxPhyAddress::new(0x100),
                &[
                    0xDB, 0xE3, // fninit
                    0xD9, 0xE8, // fld1
                    0xDF, 0x1E, 0x00, 0x02, // fistp word [0x200]
                ],
            )
            .unwrap();

        {
            let mut session = MemorySession::new(&mut source, memory.loan());
            session.reset_at(EntryMode::Real16, 0x100, 0x800).unwrap();
            assert!(matches!(
                session.run_controlled(2).stop,
                SessionStop::Budget
            ));
        }
        assert_eq!(source.the_i387.get_status_word() & 0x3800, 0x3800);
        let mut bytes = Vec::new();
        source.save_snapshot_v3_body(&mut bytes).unwrap();

        let mut restored = BxCpuBuilder::new().build().unwrap();
        restored.reset(ResetReason::Hardware);
        let mut reader = SnapshotReader::new(bytes.as_slice(), bytes.len() as u64).unwrap();
        restored
            .restore_snapshot_v3_body(&mut reader, source.snapshot_cpu_id())
            .unwrap();
        reader.finish_exact().unwrap();
        {
            let mut session = MemorySession::new(&mut restored, memory.loan());
            assert!(matches!(session.step().stop, SessionStop::Budget));
        }
        let mut output = [0; 2];
        memory.read(BxPhyAddress::new(0x200), &mut output).unwrap();
        assert_eq!(output, 1_u16.to_le_bytes());
    }

    #[test]
    fn v3_restore_rebuilds_cpu_derived_state() {
        let mut source = BxCpuBuilder::new().build().unwrap();
        source.reset(ResetReason::Hardware);

        source.cr0.insert(BxCr0::PE | BxCr0::AM | BxCr0::TS);
        source.cpu_mode = CpuMode::Long64;
        source.efer.insert(BxEfer::LMA);
        let cs = &mut source.sregs[BxSegregs::Cs as usize];
        cs.selector.value = (cs.selector.value & !3) | 3;
        cs.selector.rpl = 3;
        cs.cache.u.set_segment_d_b(false);
        cs.cache.u.set_segment_l(true);
        source.eflags.insert(EFlags::AC);

        source.set_pkeys(0b01, 0);
        source.handle_fpu_mmx_mode_change();
        source.handle_sse_mode_change();
        source.handle_avx_mode_change();
        source.update_fetch_mode_mask();
        source.handle_alignment_check();
        let expected_rd_pkey = source.rd_pkey;
        let expected_wr_pkey = source.wr_pkey;
        let expected_fetch_mode_mask = source.fetch_mode_mask;

        // Alignment state is derived from CS.RPL, CR0.AM, and RFLAGS.AC; a
        // stale serialized cache must not override those architectural inputs.
        source.alignment_check_mask = 0;
        let mut bytes = Vec::new();
        source.save_snapshot_v3_body(&mut bytes).unwrap();

        let mut restored = BxCpuBuilder::new().build().unwrap();
        restored.reset(ResetReason::Hardware);
        // None of these caches are serialized authoritatively. Seed them with
        // values that cannot accidentally satisfy the restored architecture.
        restored.rd_pkey = [0; 16];
        restored.wr_pkey = [0; 16];
        restored.fetch_mode_mask = Default::default();
        restored.alignment_check_mask = 0;
        let mut reader = SnapshotReader::new(bytes.as_slice(), bytes.len() as u64).unwrap();
        restored
            .restore_snapshot_v3_body(&mut reader, source.snapshot_cpu_id())
            .unwrap();
        reader.finish_exact().unwrap();

        assert_eq!(restored.rd_pkey, expected_rd_pkey);
        assert_eq!(restored.wr_pkey, expected_wr_pkey);
        assert_eq!(restored.fetch_mode_mask, expected_fetch_mode_mask);
        assert_eq!(restored.alignment_check_mask, 0xF);
    }
}
