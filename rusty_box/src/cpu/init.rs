#![allow(non_snake_case, dead_code)]

#[cfg(feature = "alloc")]
use tracing::info;

use super::Result;
use crate::config::{BxLinAddress, BxPhyAddress};
use crate::cpu::BxCpuC;
use crate::cpu::apic::BX_LAPIC_BASE_ADDR;
#[cfg(feature = "alloc")]
use crate::cpu::avx::AMX;
use crate::cpu::cpu::{CpuActivityState, CpuMode};
use crate::cpu::decoder::features::X86Feature;
use crate::cpu::decoder::{BX_GENERAL_REGISTERS, BX_NIL_REGISTER, BxSegregs};
use crate::cpu::descriptor::{
    BxDataAndCodeDescriptorEnum, SEG_ACCESS_ROK, SEG_ACCESS_WOK, SEG_VALID_CACHE,
    SystemAndGateDescriptorEnum,
};
use crate::cpu::eflags::EFlags;
use crate::cpu::i387::BxPackedRegister;
use crate::cpu::segment_ctrl_pro::parse_selector;
use crate::cpu::svm::VmcbCache;
use crate::cpu::vmx::BX_INVALID_VMCSPTR;
use crate::cpu::xmm::MXCSR_RESET;
use crate::params::BxParams;

// Minimal MXCSR/feature related masks used at reset-time.
const MXCSR_DAZ: u32 = 1 << 6;
/// Bochs xmm.h `MXCSR_MISALIGNED_EXCEPTION_MASK` (0x00020000).
const MXCSR_MISALIGNED_EXCEPTION_MASK: u32 = super::xmm::Mxcsr::MM.bits();

use super::cpudb::intel::core_i7_skylake::Corei7SkylakeX;
use super::cpuid::BxCpuIdTrait;

pub(super) fn cpuid_factory() -> impl BxCpuIdTrait {
    // Note: hardcode this for now
    Corei7SkylakeX::new()
}

// ResetReason is defined in cpu/mod.rs (always available without alloc)
use super::ResetReason;

impl<T: crate::cpu::instrumentation::Instrumentation> BxCpuC<T> {
    /// Turn one ISA extension on or off in the bitmask every gate reads.
    ///
    /// The bitmask is what decides whether an opcode decodes and what
    /// [`Self::get_xcr0_allow_mask`] will let a guest enable, so this is the
    /// one place a feature is granted or withheld (R5). `CPUID` answers the
    /// leaves that depend on it from the same bitmask, which is what keeps a
    /// guest from being told it has a register file `XSETBV` would refuse.
    pub(super) fn set_isa_extension(&mut self, feature: X86Feature, present: bool) {
        let index = feature as usize;
        let (word, bit) = (index / 32, 1u32 << (index % 32));
        if present {
            self.ia_extensions_bitmask[word] |= bit;
        } else {
            self.ia_extensions_bitmask[word] &= !bit;
        }
    }

    /// Choose what a triple fault that reaches this processor does. Set by
    /// `initialize` for a machine that boots firmware, and by
    /// `Emulator::setup_cpu_mode` for one that does not.
    pub(crate) fn set_on_triple_fault(&mut self, action: crate::params::OnTripleFault) {
        self.on_triple_fault = action;
    }

    pub fn initialize(&mut self, _config: BxParams) -> Result<()> {
        let topology = _config.cpu_topology();
        #[cfg(feature = "qemu-state")]
        let slots = topology
            .checked_cpu_count(self.cpuid.threads_per_core_limit())
            .map_err(super::CpuError::CpuTopology)?;
        #[cfg(feature = "qemu-state")]
        if self.cpuid.uses_model_cpuid() {
            if !self
                .cpuid
                .initial_apic_id(topology, slots - 1)
                .is_xapic_unicast()
            {
                return Err(super::CpuError::QemuCpuTopology(topology));
            }
            if !_config.cpu_include_features.is_empty() || !_config.cpu_exclude_features.is_empty()
            {
                return Err(super::CpuError::QemuCpuFeatureOverrides);
            }
            self.configure_apic_population(topology, _config.cpu_count());
        }
        tracing::debug!("Initialized cpu model {}", self.cpuid.get_name());

        // Populate ISA extensions bitmask from CPUID model — matches Bochs init.cc
        self.ia_extensions_bitmask = self.cpuid.get_isa_extensions_bitmask();
        // Then what the machine was configured to add or hold back — Bochs
        // `cpuid: avx=0` and friends, which edit the same bitmask before
        // anything reads it. Both lists are empty unless a caller filled them,
        // so a machine that says nothing gets its model's processor whole.
        //
        // Exclusion runs second and therefore wins: a caller naming the same
        // feature twice is asking a question with one sensible answer, which
        // is the narrower one.
        for feature in _config.cpu_include_features.iter() {
            self.set_isa_extension(*feature, true);
        }
        for feature in _config.cpu_exclude_features.iter() {
            self.set_isa_extension(*feature, false);
        }
        let tsc_deadline_supported =
            self.bx_cpuid_support_isa_extension(X86Feature::IsaTscDeadline);
        self.lapic
            .set_tsc_deadline_supported(tsc_deadline_supported);
        // Bochs apic.cc constructor: `xapic = simulate_xapic`. The processor is
        // built over a zeroed allocation, so the model it simulates is written
        // here, before the first `reset` reads it to choose the local APIC's
        // version register, ID width and spurious-vector layout.
        self.lapic.set_simulated_apic_model();
        self.cpu_topology = topology;
        self.on_triple_fault = _config.on_triple_fault_with_firmware();

        // Establish the per-pkey allow-mask invariant documented on `rd_pkey`
        // ("when no protection keys are enabled all bits should be set for all
        // keys") from CONSTRUCTION, not only from `reset`. The masks are AND-ed
        // into every TLB permission test, so a zeroed array denies every access.
        // Bochs only needs this in reset() because its CPU is always reset
        // before use; here a builder-constructed CPU is directly usable, and
        // set_pkeys is idempotent — PKRU/PKRS/CR0.WP/CR4.PKE are all zero at
        // this point, exactly as they are when reset() calls it.
        self.set_pkeys(0, 0);

        // Populate VMX/SVM bitmasks — matches Bochs init.cc
        self.vmx_extensions_bitmask = self.cpuid.get_vmx_extensions_bitmask();
        self.svm_extensions_bitmask = self.cpuid.get_svm_extensions_bitmask();

        // Note: sanity_checks() is called separately after initialize() to match original Bochs
        // Original order: initialize() -> sanity_checks() -> register_state()

        #[cfg(feature = "alloc")]
        self.init_fetch_decode_tables()?;

        self.xsave_xrestor_init();

        #[cfg(feature = "alloc")]
        {
            self.amx = if self.bx_cpuid_support_isa_extension(X86Feature::IsaAmx) {
                Some(alloc::boxed::Box::new(AMX::default()))
            } else {
                None
            };
        }
        // No-alloc builds carry an `Option<Infallible>` placeholder \u2014 it is
        // permanently `None` by construction, so AMX is unsupported and no init is
        // required.

        // Bochs cpu.h keeps `vmcb` as a plain member, so a model without SVM
        // has a zeroed block nothing reads rather than an absence every
        // caller has to answer for. Whether the model has SVM is `CPUID`'s to
        // say, and `svm_supported` is the one place that asks.
        self.vmcb = VmcbCache::default();

        self.init_msrs();

        self.smram_map = Self::init_smram()?;

        self.init_statistics();

        Ok(())
    }

    pub fn reset(&mut self, source: ResetReason) {
        match source {
            ResetReason::Software if self.bx_cpuid == 0 => {
                info!("cpu 0 software reset")
            }
            ResetReason::Software => tracing::debug!("cpu {} software reset", self.bx_cpuid),
            ResetReason::Hardware => info!("cpu {} hardware reset", self.bx_cpuid),
        }

        for i in 0..BX_GENERAL_REGISTERS {
            self.gen_reg[i].set_rrx(0)
        }

        self.gen_reg[BX_NIL_REGISTER].set_rrx(0);

        // Bochs init.cc: all general registers reset to 0
        // (includes ESP — BIOS sets SS:SP before any stack operations)

        self.eflags = EFlags::from_bits_retain(0x2); // Bit1 is always set
        // Bochs init.cc: clearEFlagsOSZAPC() = SET_FLAGS_OSZAPC_LOGIC_32(1).
        self.oszapc.set_oszapc_logic_32(1);
        if source == ResetReason::Hardware {
            self.icount = 0;
            // tick_surplus travels with icount: cpu_ticks() restarts from 0
            // on a hardware reset and stays monotone across software resets.
            self.tick_surplus = 0;
        }
        // The breakpoints are the debugger's and outlive a reset, as Bochs's
        // `bx_guard` does; the boundary last reported does not.
        self.code_breakpoints.forget_reported();

        self.ticks_last_sync = self.cpu_ticks();

        self.inhibit_mask = 0;
        self.inhibit_icount = 0;

        self.activity_state = CpuActivityState::Active;
        self.debug_trap = 0;
        self.async_event = 0;

        self.prev_rip = 0x0000FFF0;
        self.set_rip(0x0000FFF0);

        /* CS (Code Segment) and descriptor cache */
        /* Note: on a real cpu, CS initially points to upper memory.  After
         * the 1st jump, the descriptor base is zero'd out.  Since I'm just
         * going to jump to my BIOS, I don't need to do this.
         * For future reference:
         *   processor  cs.selector   cs.base    cs.limit    EIP
         *        8086    FFFF          FFFF0        FFFF   0000
         *        286     F000         FF0000        FFFF   FFF0
         *        386+    F000       FFFF0000        FFFF   FFF0
         */
        let cs_index = BxSegregs::Cs as usize;
        parse_selector(0xF000, &mut self.sregs[cs_index].selector);

        self.sregs[cs_index].cache.valid = SEG_VALID_CACHE | SEG_ACCESS_ROK | SEG_ACCESS_WOK;
        self.sregs[cs_index].cache.p = true;
        self.sregs[cs_index].cache.dpl = 0;
        self.sregs[cs_index].cache.segment = true; /* data/code segment */
        self.sregs[cs_index].cache.r#type = BxDataAndCodeDescriptorEnum::DataReadWriteAccessed as _;

        self.sregs[cs_index]
            .cache
            .u
            .set_segment_base(BxLinAddress::new(0xFFFF0000));
        self.sregs[cs_index]
            .cache
            .u
            .set_segment_limit_scaled(0xFFFF);

        self.sregs[cs_index].cache.u.set_segment_g(false); /* byte granular */
        self.sregs[cs_index].cache.u.set_segment_d_b(false); /* 16bit default size */
        self.sregs[cs_index].cache.u.set_segment_l(false); /* 16bit default size */
        self.sregs[cs_index].cache.u.set_segment_avl(false); /* 16bit default size */

        // flushICaches();

        /* DS (Data Segment) and descriptor cache */
        let ds_index = BxSegregs::Ds as usize;
        parse_selector(0x0000, &mut self.sregs[ds_index].selector);
        self.sregs[ds_index].cache.valid = SEG_VALID_CACHE | SEG_ACCESS_ROK | SEG_ACCESS_WOK;
        self.sregs[ds_index].cache.p = true;
        self.sregs[ds_index].cache.dpl = 0;
        self.sregs[ds_index].cache.segment = true; /* data/code segment */
        self.sregs[ds_index].cache.r#type = BxDataAndCodeDescriptorEnum::DataReadWriteAccessed as _;

        self.sregs[ds_index]
            .cache
            .u
            .set_segment_base(BxLinAddress::new(0x00000000));
        self.sregs[ds_index]
            .cache
            .u
            .set_segment_limit_scaled(0xFFFF);

        self.sregs[ds_index].cache.u.set_segment_avl(false); /* 16bit default size */
        self.sregs[ds_index].cache.u.set_segment_g(false); /* byte granular */
        self.sregs[ds_index].cache.u.set_segment_d_b(false); /* 16bit default size */
        self.sregs[ds_index].cache.u.set_segment_l(false); /* 16bit default size */

        // use DS segment as template for the others
        self.sregs[BxSegregs::Ss as usize] = self.sregs[ds_index].clone();
        self.sregs[BxSegregs::Es as usize] = self.sregs[ds_index].clone();
        self.sregs[BxSegregs::Fs as usize] = self.sregs[ds_index].clone();
        self.sregs[BxSegregs::Gs as usize] = self.sregs[ds_index].clone();

        /* GDTR (Global Descriptor Table Register) */
        self.gdtr.base = BxLinAddress::new(0);
        self.gdtr.limit = 0xFFFF;

        /* IDTR (Interrupt Descriptor Table Register) */
        self.idtr.base = BxLinAddress::new(0);
        self.idtr.limit = 0xFFFF; /* always byte granular */

        /* LDTR (Local Descriptor Table Register) */
        self.ldtr.selector.value = 0x0000;
        self.ldtr.selector.index = 0x0000;
        self.ldtr.selector.ti = 0;
        self.ldtr.selector.rpl = 0;

        self.ldtr.cache.valid = SEG_VALID_CACHE; /* valid */
        self.ldtr.cache.p = true; /* present */
        self.ldtr.cache.dpl = 0; /* field not used */
        self.ldtr.cache.segment = false; /* system segment */
        /* system segment */
        self.ldtr.cache.r#type = SystemAndGateDescriptorEnum::BxSysSegmentLdt as _;
        self.ldtr
            .cache
            .u
            .set_segment_base(BxLinAddress::new(0x00000000));
        self.ldtr.cache.u.set_segment_limit_scaled(0xFFFF);
        self.ldtr.cache.u.set_segment_avl(false);
        self.ldtr.cache.u.set_segment_g(false); /* byte granular */

        /* TR (Task Register) */
        self.tr.selector.value = 0x0000;
        self.tr.selector.index = 0x0000; /* undefined */
        self.tr.selector.ti = 0;
        self.tr.selector.rpl = 0;

        self.tr.cache.valid = SEG_VALID_CACHE; /* valid */
        self.tr.cache.p = true; /* present */
        self.tr.cache.dpl = 0; /* field not used */
        self.tr.cache.segment = false; /* system segment */
        /* system segment */
        self.tr.cache.r#type = SystemAndGateDescriptorEnum::BxSysSegmentBusy386Tss as _;
        self.tr
            .cache
            .u
            .set_segment_base(BxLinAddress::new(0x00000000));
        self.tr.cache.u.set_segment_limit_scaled(0xFFFF);
        self.tr.cache.u.set_segment_avl(false);
        self.tr.cache.u.set_segment_g(false); /* byte granular */

        self.cpu_mode = CpuMode::Ia32Real;

        // DR0 - DR7 (Debug Registers)
        self.dr = [0; 5];

        self.dr6.set32(0xFFFF0FF0);
        self.dr7.set32(0x00000400);

        self.in_smm = false;

        self.pending_event = 0;
        self.event_mask = 0;
        self.handle_interrupt_mask_change();

        if source == ResetReason::Hardware {
            self.smbase = 0x30000; // do not change SMBASE on INIT
        }

        if self.bx_cpuid_support_isa_extension(X86Feature::IsaX87) {
            self.cr0.set32(0x60000010);
        } else {
            // Bochs init.cc: without x87, CR0 = 0x60000000 (no ET bit)
            self.cr0.set32(0x60000000);
        }

        // handle reserved bits
        self.cr2 = 0;
        self.cr3 = 0;

        self.cr4.set_val(0);

        self.cr4_suppmask = self.get_cr4_allow_mask();

        self.linaddr_width = 48;

        if source == ResetReason::Hardware {
            self.xcr0.set32(0x1);
        }

        self.xcr0_suppmask = self.get_xcr0_allow_mask();
        self.ia32_xss_suppmask = self.get_ia32_xss_allow_mask();

        self.msr.ia32_xss = 0;

        self.msr.ia32_umwait_ctrl = 0;

        self.msr.ia32_user_msr_ctrl = 0;

        self.msr.svm_hsave_pa = 0;
        self.msr.svm_vm_cr = 0; // enable SVME if was disabled, clear LOCK bit

        self.msr.ia32_interrupt_ssp_table = 0;

        self.msr.ia32_cet_control[0] = 0;
        self.msr.ia32_cet_control[1] = 0;

        self.msr.ia32_pl_ssp = [0; 4];

        self.msr.ia32_spec_ctrl = 0;

        // Bochs init.cc — set_PKeys(0, 0) at reset to rebuild the per-pkey allow
        // masks from the zeroed PKRU/PKRS and current CR0.WP / CR4.PKE+PKS.
        self.set_pkeys(0, 0);

        /* initialise MSR registers to defaults */
        self.msr.apicbase = BX_LAPIC_BASE_ADDR.get();
        self.lapic.reset(source as u8);
        self.msr.apicbase |= 0x800;
        if self.bx_cpuid == 0 {
            self.msr.apicbase |= 0x100;
        }
        self.lapic.set_base(self.msr.apicbase);
        // Bochs init.cc: the AMD extended xAPIC registers exist only on a model
        // whose CPUID claims BX_ISA_XAPIC_EXT.
        if self.bx_cpuid_support_isa_extension(X86Feature::IsaXapicExt) {
            self.lapic.enable_xapic_extensions();
        }
        if self.bx_cpuid != 0 {
            // Bochs init.cc: every non-bootstrap CPU is an application
            // processor and halts in WAIT_FOR_SIPI after RESET/INIT. Do not
            // gate this on the current topology value; no-alloc callers may
            // provide fixed AP storage before deciding how many APs to expose.
            // Bochs init.cc: enter_sleep_state(BX_ACTIVITY_STATE_WAIT_FOR_SIPI),
            // which masks INIT/SMI/NMI and clears IF on the way in.
            self.enter_sleep_state(CpuActivityState::WaitForSipi);
        }

        self.efer.set32(0);
        self.efer_suppmask = self.get_efer_allow_mask();
        self.msr.star = 0;

        if self.bx_cpuid_support_isa_extension(X86Feature::IsaLongMode) {
            if source == ResetReason::Hardware {
                self.msr.lstar = 0;
                self.msr.cstar = 0;
            }
            self.msr.fmask = 0x00020200;
            self.msr.kernelgsbase = 0;

            if source == ResetReason::Hardware {
                self.msr.tsc_aux = 0;
            }
        }

        self.tsc_offset = 0;

        if source == ResetReason::Hardware {
            // Set TSC to 0 on hardware reset
            // Pass 0 for system_ticks since we're at reset time
            self.set_tsc(0, 0);
        }

        if source == ResetReason::Hardware {
            self.msr.sysenter_cs_msr = 0;
            self.msr.sysenter_esp_msr = 0;
            self.msr.sysenter_eip_msr = 0;
        }

        // MTRR/PAT registers must NOT change on INIT (software reset).
        // Bochs init.cc: all MTRR init is inside if (source == BX_RESET_HARDWARE).
        if source == ResetReason::Hardware {
            self.msr.mtrrphys = [0; 16];

            // Bochs init.cc: MTRR fix ranges initialized to 0 (not PAT default)
            self.msr.mtrrfix64k = BxPackedRegister { bytes: [0; 8] };
            self.msr.mtrrfix16k[0] = BxPackedRegister { bytes: [0; 8] };
            self.msr.mtrrfix16k[1] = BxPackedRegister { bytes: [0; 8] };

            self.msr.mtrrfix4k = [BxPackedRegister { bytes: [0; 8] }; 8];

            self.msr.pat = BxPackedRegister {
                bytes: 0x0007040600070406u64.to_le_bytes(),
            };
            self.msr.mtrr_deftype = 0;
        }

        // All configurable MSRs do not change on INIT.
        #[cfg(feature = "qemu-state")]
        if self.cpuid.uses_model_cpuid() {
            self.reset_qemu_profile_msrs();
        } else {
            self.msrs.fill(Default::default());
        }
        #[cfg(not(feature = "qemu-state"))]
        self.msrs.fill(Default::default());

        self.ext = false;
        self.last_exception_type = -1; // BX_ET_NONE

        // invalidate the code prefetch queue
        self.eip_page_bias = 0;
        self.eip_page_window_size = 0;
        self.eip_fetch_window = None;

        // invalidate current stack page
        self.esp_page_bias = 0;
        self.esp_page_window_size = 0;

        // Reset the Floating Point Unit
        if source == ResetReason::Hardware {
            self.the_i387.reset();
        }

        self.cpu_state_use_ok = 0;

        // Reset XMM state - unchanged on #INIT
        if source == ResetReason::Hardware {
            self.mxcsr.mxcsr = MXCSR_RESET;
            self.mxcsr_mask = 0x0000FFBF;
            if self.bx_cpuid_support_isa_extension(X86Feature::IsaSse2) {
                self.mxcsr_mask |= MXCSR_DAZ
            }

            if self.bx_cpuid_support_isa_extension(X86Feature::IsaMisalignedSse) {
                self.mxcsr_mask |= MXCSR_MISALIGNED_EXCEPTION_MASK
            }

            (0..8).for_each(|index| self.bx_write_opmask(index, 0));
        }

        self.in_vmx = false;
        self.in_vmx_guest = false;

        self.in_smm_vmx = false;
        self.in_smm_vmx_guest = false;

        self.vmcsptr = BX_INVALID_VMCSPTR;
        self.vmxonptr = BX_INVALID_VMCSPTR;

        self.set_VMCSPTR(self.vmcsptr);
        if source == ResetReason::Hardware {
            self.msr.ia32_feature_ctrl = 0;
        }

        self.set_VMCBPTR(BxPhyAddress::new(0));
        self.in_svm_guest = false;
        self.svm_gif = true;

        self.in_event = false;
        self.fred_event_info = 0;
        self.fred_event_data = 0;

        self.nmi_unblocking_iret = false;

        self.handle_cpu_context_change();

        if self.instrumentation.active.has_any() {
            let reset_type = match source {
                ResetReason::Hardware => super::instrumentation::ResetType::Hardware,
                ResetReason::Software => super::instrumentation::ResetType::Software,
            };
            self.instrumentation.fire_reset(reset_type);
        }
    }

    fn write_32bit_regz(&mut self, index: usize, val: u64) {
        self.gen_reg[index].set_rrx(val)
    }

    // Minimal platform housekeeping helpers used during reset/context changes.

    /// TLB entry + host-pointer invalidation shared by the guest `tlb_flush`
    /// and the host-side rewire. Deliberately excludes the guest-visible
    /// `wakeup_monitor` and the icache link break so each caller composes only
    /// the pieces it needs: a guest flush wakes/disarms the monitor, a host
    /// rewire must not (that would clobber a monitor being restored).
    fn tlb_flush_hosts(&mut self) {
        self.invalidate_prefetch_q();
        self.invalidate_stack_cache();
        self.dtlb.flush();
        self.itlb.flush();
    }

    /// Flush all TLB entries (both DTLB and ITLB) and invalidate prefetch/stack caches.
    /// Matching Bochs paging.cc TLB_flush(): flushes DTLB, ITLB, prefetch queue,
    /// stack cache, wakes/disarms the monitor, and breaks icache trace links.
    pub(crate) fn tlb_flush(&mut self) {
        self.tlb_flush_hosts();
        // Bochs paging.cc TLB_flush — a flush can change the monitored page's
        // translation, so disarm the monitor / wake any MWAIT sleep.
        self.wakeup_monitor();
        // Bochs paging.cc — iCache.breakLinks()
        // Invalidates page-split icache entries and increments trace link timestamp.
        // Without this, page-boundary instructions survive TLB flush and serve
        // stale bytes from old physical pages after page remapping.
        self.i_cache.break_links();
    }

    /// Drop every CPU-held host-memory reference before machine backing is
    /// replaced or restored. This is a host-side rewire, not a guest TLB flush,
    /// so it uses the monitor-neutral `tlb_flush_hosts`: running the guest
    /// `wakeup_monitor` here would disarm a monitor (and wake an MWAIT / cancel
    /// the mwaitx timer) that a snapshot restore has just reinstated.
    pub(crate) fn invalidate_host_memory_mappings(&mut self) {
        self.vmcb_host_offset = None;
        self.tlb_flush_hosts();
        self.i_cache.break_links();
        self.i_cache.flush_all();
        // The bases those mappings were measured from need no clearing: they
        // are taken when an `ExecCtx` is assembled, so the next execution scope
        // measures them fresh against whatever backing it is handed. Dropping
        // the mappings here is what leaves nothing behind that names the old
        // one.
    }

    /// Flush non-global TLB entries only (preserves entries with G bit set).
    /// Used by CR3 writes when CR4.PGE is enabled.
    /// Matching Bochs paging.cc TLB_flushNonGlobal().
    pub(super) fn tlb_flush_non_global(&mut self) {
        self.invalidate_prefetch_q();
        self.invalidate_stack_cache();
        self.flush_non_global_tlbs();
        // Bochs paging.cc TLB_flushNonGlobal — disarm the monitor / wake MWAIT.
        self.wakeup_monitor();
        // Bochs paging.cc — iCache.breakLinks()
        self.i_cache.break_links();
    }

    /// Invalidate a single page — Bochs paging.cc `TLB_invlpg`. Drops the
    /// prefetch queue and stack cache, invalidates the DTLB+ITLB entry with
    /// fused Track-B pin publication, wakes/disarms the monitor, and breaks
    /// icache trace links. Shared by the INVLPG instruction, MOV to DR0-3, and
    /// INVLPGA — each a `TLB_invlpg` in Bochs (crregs.cc `MOV_DdRd`, svm.cc
    /// `INVLPGA`).
    pub(super) fn tlb_invlpg(&mut self, laddr: BxLinAddress) {
        self.invalidate_prefetch_q();
        self.invalidate_stack_cache();
        self.invlpg_tlbs(laddr);
        // Bochs paging.cc TLB_invlpg — a remapped monitored page must not leave
        // a subsequent MWAIT waiting forever.
        self.wakeup_monitor();
        // Bochs paging.cc — iCache.breakLinks()
        self.i_cache.break_links();
    }

    pub(super) fn invalidate_prefetch_q(&mut self) {
        self.eip_fetch_window = None;
        self.eip_page_bias = 0;
        self.eip_page_window_size = 0;
    }

    pub(super) fn invalidate_stack_cache(&mut self) {
        self.esp_page_bias = 0;
        self.esp_page_window_size = 0;
    }

    pub(super) fn handle_interrupt_mask_change(&mut self) {
        // Based on Bochs flag_ctrl_pro.cc handleInterruptMaskChange
        //
        // Bochs uses event_mask to gate interrupt delivery: when IF=0,
        // BX_EVENT_PENDING_INTR is added to event_mask (masked), so the
        // event stays in pending_event but is_unmasked_event_pending()
        // returns false. When IF=1, the event is unmasked, and if it was
        // pending, async_event is set to trigger delivery at next boundary.
        // A virtual interrupt and an interrupt-window exit are IF-maskable on
        // exactly the same terms as a real external interrupt, so all four
        // move together.
        let if_gated = Self::BX_EVENT_PENDING_INTR
            | Self::BX_EVENT_PENDING_LAPIC_INTR
            | Self::BX_EVENT_PENDING_VMX_VIRTUAL_INTR
            | Self::BX_EVENT_VMX_INTERRUPT_WINDOW_EXITING;

        if self.eflags.contains(super::eflags::EFlags::IF_) {
            self.unmask_event(if_gated);
            return;
        }

        // Bochs flag_ctrl_pro.cc: with external-interrupt exiting set, a VMX
        // guest's EFLAGS.IF does not block interrupts at all — they leave to
        // the host instead. What IF still gates there is the guest's own
        // virtual interrupt and its interrupt window.
        if self.in_vmx_guest
            && self.vmcs.pin_based_ctls
                & super::vmx::VMX_PIN_BASED_VMEXEC_CTRL_EXTERNAL_INTERRUPT_VMEXIT
                != 0
        {
            self.mask_event(
                Self::BX_EVENT_VMX_INTERRUPT_WINDOW_EXITING
                    | Self::BX_EVENT_PENDING_VMX_VIRTUAL_INTR,
            );
            self.unmask_event(Self::BX_EVENT_PENDING_INTR | Self::BX_EVENT_PENDING_LAPIC_INTR);
            return;
        }

        self.mask_event(if_gated);
    }

    /// Enable VMX in IA32_FEATURE_CONTROL MSR for external firmware.
    ///
    /// Sets the lock bit (bit 0) and VMX-outside-SMX enable bit (bit 2).
    /// The Bochs BIOS does this itself; UEFI firmware (OVMF) relies on the
    /// emulator to pre-configure it via the fw_cfg path.
    pub fn allow_vmx_for_firmware(&mut self) {
        if !self.bx_cpuid_support_isa_extension(X86Feature::IsaVmx) {
            return;
        }
        // Lock bit (0) | VMX outside SMX enable (2)
        const BX_IA32_FEATURE_CONTROL_BITS: u32 = 0x5;
        self.msr.ia32_feature_ctrl |= BX_IA32_FEATURE_CONTROL_BITS;
    }

    /// Configure CPU for direct Linux kernel boot (bypassing BIOS).
    ///
    /// Sets up 32-bit protected mode with flat segments, matching what the
    /// Linux kernel's startup_32 entry point expects:
    /// - CR0.PE = 1 (protected mode)
    /// - CS = flat 32-bit code (selector 0x10)
    /// - DS = ES = FS = GS = SS = flat 32-bit data (selector 0x18)
    /// - GDT loaded with null + code + data entries
    /// - A20 enabled
    /// - Interrupts disabled
    ///
    /// After calling this, set ESP and ESI (boot_params pointer), then
    /// set RIP to the kernel entry point (code32_start, usually 0x100000).
    pub fn setup_for_direct_boot(&mut self, gdt_addr: u64) {
        // Set CR0: PE (protected mode) + ET (x87 extension type)
        self.cr0.set32(0x00000011);

        // Clear EFER (no long mode yet — kernel enables it itself)
        self.efer.set32(0);

        // Interrupts disabled, direction flag clear
        self.eflags = EFlags::from_bits_retain(0x2); // Bit 1 always set
        // Bochs-equivalent clearEFlagsOSZAPC(): SET_FLAGS_OSZAPC_LOGIC_32(1).
        self.oszapc.set_oszapc_logic_32(1);

        // Set up GDTR to point to GDT in memory
        self.gdtr.base = BxLinAddress::new(gdt_addr);
        self.gdtr.limit = 0x1F; // 4 entries × 8 bytes - 1 = 31

        // IDT: keep limit large enough that vector lookups don't #GP.
        // Entries will be null (zeroed RAM), but that's OK — the kernel
        // sets up its own IDT before enabling interrupts.
        self.idtr.base = BxLinAddress::new(0);
        self.idtr.limit = 0xFFFF;

        // CS: selector 0x10 = GDT entry 2 (flat 32-bit code)
        let cs = BxSegregs::Cs as usize;
        parse_selector(0x0010, &mut self.sregs[cs].selector);
        self.sregs[cs].cache.valid = SEG_VALID_CACHE | SEG_ACCESS_ROK | SEG_ACCESS_WOK;
        self.sregs[cs].cache.p = true;
        self.sregs[cs].cache.dpl = 0;
        self.sregs[cs].cache.segment = true;
        self.sregs[cs].cache.r#type = BxDataAndCodeDescriptorEnum::CodeExecReadAccessed as u8;
        self.sregs[cs]
            .cache
            .u
            .set_segment_base(BxLinAddress::new(0));
        self.sregs[cs].cache.u.set_segment_limit_scaled(0xFFFFFFFF);
        self.sregs[cs].cache.u.set_segment_g(true); // page granular
        self.sregs[cs].cache.u.set_segment_d_b(true); // 32-bit
        self.sregs[cs].cache.u.set_segment_l(false); // not 64-bit
        self.sregs[cs].cache.u.set_segment_avl(false);

        // DS/ES/FS/GS/SS: selector 0x18 = GDT entry 3 (flat 32-bit data)
        let data_segs = [
            BxSegregs::Ds as usize,
            BxSegregs::Es as usize,
            BxSegregs::Fs as usize,
            BxSegregs::Gs as usize,
            BxSegregs::Ss as usize,
        ];
        for &seg_idx in &data_segs {
            parse_selector(0x0018, &mut self.sregs[seg_idx].selector);
            self.sregs[seg_idx].cache.valid = SEG_VALID_CACHE | SEG_ACCESS_ROK | SEG_ACCESS_WOK;
            self.sregs[seg_idx].cache.p = true;
            self.sregs[seg_idx].cache.dpl = 0;
            self.sregs[seg_idx].cache.segment = true;
            self.sregs[seg_idx].cache.r#type =
                BxDataAndCodeDescriptorEnum::DataReadWriteAccessed as u8;
            self.sregs[seg_idx]
                .cache
                .u
                .set_segment_base(BxLinAddress::new(0));
            self.sregs[seg_idx]
                .cache
                .u
                .set_segment_limit_scaled(0xFFFFFFFF);
            self.sregs[seg_idx].cache.u.set_segment_g(true);
            self.sregs[seg_idx].cache.u.set_segment_d_b(true);
            self.sregs[seg_idx].cache.u.set_segment_l(false);
            self.sregs[seg_idx].cache.u.set_segment_avl(false);
        }

        // CPU mode = protected (kernel transitions to long mode itself)
        self.cpu_mode = CpuMode::Ia32Protected;

        // Update fetch mode mask for 32-bit mode
        self.fetch_mode_mask
            .set(super::fetch_mode::FetchModeMask::D_B, true);
        self.fetch_mode_mask
            .remove(super::fetch_mode::FetchModeMask::LONG64);

        // Mask external interrupts (IF=0)
        self.mask_event(Self::BX_EVENT_PENDING_INTR | Self::BX_EVENT_PENDING_LAPIC_INTR);

        info!("CPU configured for direct Linux boot (32-bit protected mode)");
    }

    fn init_statistics(&mut self) {
        // Not now
    }

    /// Perform CPU sanity checks
    ///
    /// Called after initialize() and before register_state() to match original Bochs order.
    /// Original: BX_CPU(0)->initialize(); BX_CPU(0)->sanity_checks(); BX_CPU(0)->register_state();
    pub fn sanity_checks(&mut self) -> Result<()> {
        // Late
        Ok(())
    }

    /// Register state for save/restore functionality.
    /// Called after initialize() and sanity_checks() in original Bochs.
    /// In Bochs this registers parameter tree nodes for save/restore.
    /// Our snapshot mechanism uses the bounded v3 codec in cpu/snapshot.rs
    /// (`save_snapshot_v3_body`/`restore_snapshot_v3_body`) instead.
    pub fn register_state(&self) {
        tracing::trace!("CPU state registered");
    }

    /// Sets the VMCS pointer and performs associated memory mapping setup
    /// Mirrors the C++ BX_CPU_C::set_VMCSPTR behavior
    fn set_VMCSPTR(&mut self, vmxptr: BxPhyAddress) {
        self.vmcsptr = vmxptr;
        // Bochs set_VMCSPTR additionally derives a host-side vmcshostptr via
        // getHostMemAddr() and a vmcs_memtype; rusty_box accesses the VMCS by
        // guest-physical address, so the host mapping is not maintained here.
    }

    /// Reset the cached VMCB mapping with the architectural VMCB address.
    ///
    /// A reset has no live VMCB host mapping; publish that transition before
    /// allocator checks can run again.
    fn set_VMCBPTR(&mut self, vmcb_ptr: BxPhyAddress) {
        self.vmcbptr = vmcb_ptr;
        self.vmcb_host_offset = None;
    }
}
