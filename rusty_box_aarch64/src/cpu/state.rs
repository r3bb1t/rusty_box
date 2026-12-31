//! The processor as a host sees it: named register access, the architectural
//! state at one moment, reset, and saving and restoring the whole processor.

use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite};

use super::debug::Stepped;
use super::el2::{El2State, El2Storage};
use super::features::{Feature, Features, LeveledImplementation};
use super::impdef::ImpdefRegs;
use super::mmu::{El2RegimeContext, El10Context, TlbContext};
use super::pmu::Pmu;
use super::regs::{CpuState, CpuStateEl2, PstateRefusal, Reg, RegClass, VReg};
use super::sysreg::{
    DBGBCR_FIELDS, DBGCLAIM_TAGS, DBGPRCR_CORENPDRQ, DBGWCR_FIELDS, MDSCR_FIELDS, OSDLR_DLK,
    OSLSR_OSLK, RMR_RR,
};
use super::timer::VirtualCount;
use super::wait::{EventRegister, Wait};
use super::{
    Activity, Btype, Cpu, El, ExclusiveMonitor, Levels, PC_HISTORY, Pstate, SysRegs, id, pauth,
    reset, sme,
};
use crate::snapshot::{ArmSnapshotFault, CpuSnapshotFault, SnapResult};

/// How a snapshot names the processor's activity.
mod activity_tag {
    pub(super) const RUNNING: u8 = 0;
    pub(super) const INTERRUPT: u8 = 1;
    pub(super) const INTERRUPT_UNTIL: u8 = 2;
    pub(super) const EVENT: u8 = 3;
    pub(super) const EVENT_UNTIL: u8 = 4;
}

/// `FPCR` bits a processor implementing `imp` keeps: AHP, DN, FZ and RMode,
/// FZ16 with FEAT_FP16, and FIZ, AH and NEP with FEAT_AFP (RES0 without
/// them). The trap enables read as zero on a core without trapped
/// floating-point exceptions.
pub(crate) const fn fpcr_mask<L: Levels>(imp: LeveledImplementation<L>) -> u64 {
    use crate::softfloat::{FPCR_AH, FPCR_FIZ, FPCR_FZ16, FPCR_NEP};
    const BASE: u64 = 0x07C0_0000;
    let imp = imp.get();
    let fp16 = if imp.has(Feature::Fp16) { FPCR_FZ16 } else { 0 };
    let afp = if imp.has(Feature::Afp) {
        FPCR_FIZ | FPCR_AH | FPCR_NEP
    } else {
        0
    };
    BASE | fp16 | afp
}

/// `FPSR` bits this core keeps: N, Z, C, V, QC and the cumulative exception
/// flags.
pub(crate) const FPSR_MASK: u64 =
    0xF000_0000 | super::simd_arith::FPSR_QC | crate::softfloat::FPSR_CUMULATIVE_MASK;

/// The `SPSR_ELx` bits that hold a field of the `PSTATE` of a processor
/// implementing `features`: [`Pstate::BASE`], and those of the fields
/// [`Cpu::held`] keeps there (`BTYPE` with FEAT_BTI, `PAN`, `UAO`, `DIT`
/// and `SSBS` with theirs). The rest are RES0.
pub(crate) const fn spsr_mask_of(features: Features) -> u64 {
    let mut mask = Pstate::BASE;
    if features.has(Feature::Bti) {
        mask |= Btype::Jump.bits() << 10;
    }
    if features.has(Feature::Pan) {
        mask |= Pstate::PAN;
    }
    if features.has(Feature::Uao) {
        mask |= Pstate::UAO;
    }
    if features.has(Feature::Dit) {
        mask |= Pstate::DIT;
    }
    if features.has(Feature::Ssbs) {
        mask |= Pstate::SSBS;
    }
    mask
}

/// How many system register values a snapshot carries, in
/// [`SysRegs::to_array`] order.
const SYSREG_COUNT: usize = 61;

impl SysRegs {
    pub(super) fn to_array(&self) -> [u64; SYSREG_COUNT] {
        [
            self.sctlr_el1,
            self.actlr_el1,
            self.cpacr_el1,
            self.ttbr0_el1,
            self.ttbr1_el1,
            self.tcr_el1,
            self.spsr_el1,
            self.elr_el1,
            self.esr_el1,
            self.far_el1,
            self.afsr0_el1,
            self.afsr1_el1,
            self.par_el1,
            self.mair_el1,
            self.amair_el1,
            self.vbar_el1,
            self.contextidr_el1,
            self.tpidr_el0,
            self.tpidrro_el0,
            self.tpidr_el1,
            self.tpidr2_el0,
            self.smcr_el1,
            self.csselr_el1,
            self.cntkctl_el1,
            self.cntfrq_el0,
            self.cntp_ctl_el0,
            self.cntp_cval_el0,
            self.cntv_ctl_el0,
            self.cntv_cval_el0,
            self.mdscr_el1,
            self.mdccint_el1,
            self.oslsr_el1,
            self.osdlr_el1,
            self.oseccr_el1,
            self.dbgprcr_el1,
            self.dbgclaim,
            self.dbgbvr[0],
            self.dbgbvr[1],
            self.dbgbvr[2],
            self.dbgbvr[3],
            self.dbgbvr[4],
            self.dbgbvr[5],
            self.dbgbcr[0],
            self.dbgbcr[1],
            self.dbgbcr[2],
            self.dbgbcr[3],
            self.dbgbcr[4],
            self.dbgbcr[5],
            self.dbgwvr[0],
            self.dbgwvr[1],
            self.dbgwvr[2],
            self.dbgwvr[3],
            self.dbgwcr[0],
            self.dbgwcr[1],
            self.dbgwcr[2],
            self.dbgwcr[3],
            self.disr_el1,
            u64::from(self.dtrrx),
            u64::from(self.dtrtx),
            self.rvbar,
            self.rmr,
        ]
    }

    /// The inverse of [`SysRegs::to_array`]. Refuses a Debug Communications
    /// Channel data register wider than its 32 bits, and any of the debug
    /// registers or `RMR_ELx` with a bit set that no write stores.
    fn from_array(a: [u64; SYSREG_COUNT]) -> SnapResult<Self> {
        let [
            sctlr_el1,
            actlr_el1,
            cpacr_el1,
            ttbr0_el1,
            ttbr1_el1,
            tcr_el1,
            spsr_el1,
            elr_el1,
            esr_el1,
            far_el1,
            afsr0_el1,
            afsr1_el1,
            par_el1,
            mair_el1,
            amair_el1,
            vbar_el1,
            contextidr_el1,
            tpidr_el0,
            tpidrro_el0,
            tpidr_el1,
            tpidr2_el0,
            smcr_el1,
            csselr_el1,
            cntkctl_el1,
            cntfrq_el0,
            cntp_ctl_el0,
            cntp_cval_el0,
            cntv_ctl_el0,
            cntv_cval_el0,
            mdscr_el1,
            mdccint_el1,
            oslsr_el1,
            osdlr_el1,
            oseccr_el1,
            dbgprcr_el1,
            dbgclaim,
            bvr0,
            bvr1,
            bvr2,
            bvr3,
            bvr4,
            bvr5,
            bcr0,
            bcr1,
            bcr2,
            bcr3,
            bcr4,
            bcr5,
            wvr0,
            wvr1,
            wvr2,
            wvr3,
            wcr0,
            wcr1,
            wcr2,
            wcr3,
            disr_el1,
            dtrrx,
            dtrtx,
            rvbar,
            rmr,
        ] = a;
        let dbgbvr = [bvr0, bvr1, bvr2, bvr3, bvr4, bvr5];
        let dbgbcr = [bcr0, bcr1, bcr2, bcr3, bcr4, bcr5];
        let dbgwvr = [wvr0, wvr1, wvr2, wvr3];
        let dbgwcr = [wcr0, wcr1, wcr2, wcr3];
        if rmr & !RMR_RR != 0 {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::RMRELxBitOtherRRSet,
            )));
        }
        let data_register = |value: u64| {
            u32::try_from(value).map_err(|_| {
                SnapError::Rejected(ArmSnapshotFault::Cpu(
                    CpuSnapshotFault::DebugChannelDataRegisterWider32Bits,
                ))
            })
        };
        let dtrrx = data_register(dtrrx)?;
        let dtrtx = data_register(dtrtx)?;
        if mdscr_el1 & !MDSCR_FIELDS != 0 {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::MDSCREL1RES0BitSet,
            )));
        }
        if dbgbcr.iter().any(|control| control & !DBGBCR_FIELDS != 0) {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::DBGBCREL1RES0BitSet,
            )));
        }
        if dbgwcr.iter().any(|control| control & !DBGWCR_FIELDS != 0)
            || dbgwvr.iter().any(|value| value & 3 != 0)
        {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::WatchpointRegisterRES0BitSet,
            )));
        }
        if oslsr_el1 & !OSLSR_OSLK != id::OSLSR_EL1_RESET & !OSLSR_OSLK {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::OSLSREL1BitOtherOSLKChanged,
            )));
        }
        if osdlr_el1 & !OSDLR_DLK != 0
            || oseccr_el1 >> 32 != 0
            || dbgprcr_el1 & !DBGPRCR_CORENPDRQ != 0
            || dbgclaim & !DBGCLAIM_TAGS != 0
        {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::DebugRegisterBitSetNoWriteStores,
            )));
        }
        Ok(Self {
            sctlr_el1,
            actlr_el1,
            cpacr_el1,
            ttbr0_el1,
            ttbr1_el1,
            tcr_el1,
            spsr_el1,
            elr_el1,
            esr_el1,
            far_el1,
            afsr0_el1,
            afsr1_el1,
            par_el1,
            mair_el1,
            amair_el1,
            vbar_el1,
            contextidr_el1,
            tpidr_el0,
            tpidrro_el0,
            tpidr_el1,
            tpidr2_el0,
            smcr_el1,
            csselr_el1,
            cntkctl_el1,
            cntfrq_el0,
            cntp_ctl_el0,
            cntp_cval_el0,
            cntv_ctl_el0,
            cntv_cval_el0,
            mdscr_el1,
            mdccint_el1,
            oslsr_el1,
            osdlr_el1,
            oseccr_el1,
            dbgprcr_el1,
            dbgclaim,
            dbgbvr,
            dbgbcr,
            dbgwvr,
            dbgwcr,
            dtrrx,
            dtrtx,
            disr_el1,
            rvbar,
            rmr,
        })
    }
}

impl<L: Levels> Cpu<L> {
    /// Instructions retired since the machine was built.
    #[inline]
    pub fn instructions(&self) -> u64 {
        self.retired
    }

    /// Arm `AArch64_TakeReset`: every register to its reset value and
    /// execution at `reset_pc` at the highest implemented level, EL2h with
    /// FEAT_EL2 and EL1h without, with interrupts masked. Time is the
    /// machine's, not the processor's, so the tick and instruction counts
    /// carry on across a system reset, as the board's counter does.
    /// `RVBAR_ELx` reads `reset_pc` afterwards, the address this reset
    /// started execution from.
    ///
    /// The processor is reset where it is, rather than replaced by a new
    /// one: it holds its trace cache, which is far larger than the rest of
    /// it and would be a second copy on the stack. Every field is named, so
    /// a field added to [`Cpu`] has to be decided here; the values are
    /// [`Cpu::implementing`]'s, which
    /// `a_reset_keeps_time_and_restores_reset_values` checks.
    pub(crate) fn reset_keeping_time(&mut self, reset_pc: u64) {
        let count = self.counter();
        let Cpu {
            x,
            sp_el0,
            sp_el1,
            el2_state,
            pc,
            pstate,
            v,
            fpcr,
            fpsr,
            svcr,
            scalable,
            pac_keys,
            imp,
            sys,
            impdef,
            pmu,
            monitor,
            event,
            tlb,
            traces,
            trace_break,
            in_guarded_page,
            step_each,
            watch_armed,
            data_checked,
            stepped,
            should_advance_ss,
            activity,
            icount: _,
            retired,
            ips: _,
            outputs_dirty,
            irq_line,
            fiq_line,
            debug_stops: _,
            spectre: _,
            history,
        } = self;
        *x = reset::GENERAL;
        *sp_el0 = reset::SP_EL0;
        *sp_el1 = reset::SP_EL1;
        *el2_state = L::State::keep(El2State::reset(*imp));
        *pc = reset_pc;
        *pstate = Pstate::reset::<L>();
        *v = reset::SIMD_FP;
        *fpcr = 0;
        *fpsr = 0;
        *svcr = sme::Svcr::RESET;
        *scalable = sme::ScalableRegs::ZERO;
        *pac_keys = pauth::PacKeys::RESET;
        *sys = SysRegs::reset(imp.get(), reset_pc);
        *impdef = ImpdefRegs::reset(imp.impdef);
        *pmu = Pmu::reset(imp.features, imp.pmu, *retired);
        *monitor = ExclusiveMonitor::CLEAR;
        *event = EventRegister::at(false, count);
        tlb.reset();
        traces.flush();
        *trace_break = true;
        *in_guarded_page = false;
        *step_each = false;
        *watch_armed = false;
        *data_checked = false;
        *stepped = Stepped::Nothing;
        *should_advance_ss = false;
        *activity = Activity::Running;
        *outputs_dirty = true;
        *irq_line = false;
        *fiq_line = false;
        history.jump(reset_pc, *retired);
    }

    /// The value of `reg`.
    pub fn reg(&self, reg: Reg) -> u64 {
        match reg.class() {
            RegClass::General(n) => self.x[n],
            RegClass::Sp => self.sp_current(),
            RegClass::SpEl0 => self.sp_el0,
            RegClass::SpEl1 => self.sp_el1,
            RegClass::Pc => self.pc,
            RegClass::Nzcv => self.pstate.nzcv(),
            RegClass::Daif => self.pstate.daif(),
            RegClass::Fpcr => self.fpcr,
            RegClass::Fpsr => self.fpsr,
        }
    }

    /// Set `reg`. `Nzcv`, `Daif`, `Fpcr` and `Fpsr` keep only the bits an
    /// `MSR` would. Writing `Pc` moves execution, by no branch: PSTATE.BTYPE
    /// becomes 00, so no branch check applies at the new PC. A waiting
    /// processor keeps waiting.
    pub(crate) fn set_reg(&mut self, reg: Reg, value: u64) {
        match reg.class() {
            RegClass::General(n) => self.x[n] = value,
            RegClass::Sp => self.set_sp_current(value),
            RegClass::SpEl0 => self.sp_el0 = value,
            RegClass::SpEl1 => self.sp_el1 = value,
            RegClass::Pc => {
                self.pc = value;
                self.pstate.btype = Btype::None;
                self.history.jump(value, self.retired);
            }
            RegClass::Nzcv => self.pstate.set_nzcv(value),
            RegClass::Daif => self.pstate.set_daif(value),
            RegClass::Fpcr => self.fpcr = value & fpcr_mask(self.imp),
            RegClass::Fpsr => self.fpsr = value & FPSR_MASK,
        }
    }

    /// The SIMD&FP register `reg`.
    pub fn v(&self, reg: VReg) -> u128 {
        self.v[usize::from(reg.index())]
    }

    pub(crate) fn set_v(&mut self, reg: VReg, value: u128) {
        self.write_v(usize::from(reg.index()), value);
    }

    /// Replace `PSTATE` with what of `pstate` this processor can hold, unless
    /// it names a level the processor lacks: a field of a feature it lacks
    /// is a bit it holds as zero, but no level stands in for an absent one.
    pub(crate) fn set_pstate(&mut self, pstate: Pstate) -> Result<(), PstateRefusal> {
        if pstate.el > self.highest_el() {
            return Err(PstateRefusal::AbsentLevel);
        }
        // The instructions so far are counted at the level they ran at.
        self.pmu_settle(self.retired);
        self.pstate = self.held(pstate);
        Ok(())
    }

    /// `pstate`, at a level this processor implements (its callers refuse
    /// any other), as the processor holds it: at EL0 the only stack pointer
    /// is `SP_EL0`, so `sp_sel` is cleared there, and a field of a feature
    /// the processor lacks is clear (`btype` 00).
    pub(crate) fn held(&self, pstate: Pstate) -> Pstate {
        let has = |feature| self.implements(feature);
        Pstate {
            sp_sel: pstate.sp_sel && pstate.el != El::El0,
            btype: if has(Feature::Bti) {
                pstate.btype
            } else {
                Btype::None
            },
            pan: pstate.pan && has(Feature::Pan),
            uao: pstate.uao && has(Feature::Uao),
            dit: pstate.dit && has(Feature::Dit),
            ssbs: pstate.ssbs && has(Feature::Ssbs),
            ..pstate
        }
    }

    /// The `SPSR_EL1` bits that hold a field of this processor's `PSTATE`
    /// ([`spsr_mask_of`]).
    pub(crate) fn spsr_mask(&self) -> u64 {
        spsr_mask_of(self.imp.features)
    }

    /// A copy of the architectural state now.
    pub fn state(&self) -> CpuState {
        CpuState {
            x: self.x,
            sp_el0: self.sp_el0,
            sp_el1: self.sp_el1,
            pc: self.pc,
            pstate: self.pstate,
            v: self.v,
            fpcr: self.fpcr,
            fpsr: self.fpsr,
            elr_el1: self.sys.elr_el1,
            spsr_el1: self.sys.spsr_el1,
            esr_el1: self.sys.esr_el1,
            far_el1: self.sys.far_el1,
            vbar_el1: self.sys.vbar_el1,
            sctlr_el1: self.sys.sctlr_el1,
            tcr_el1: self.sys.tcr_el1,
            ttbr0_el1: self.sys.ttbr0_el1,
            ttbr1_el1: self.sys.ttbr1_el1,
            mair_el1: self.sys.mair_el1,
            el2: self.el2_state.get().map(|state| CpuStateEl2 {
                sp_el2: state.sp_el2,
                elr_el2: state.regs.elr,
                spsr_el2: state.regs.spsr,
                esr_el2: state.regs.esr,
                far_el2: state.regs.far,
                vbar_el2: state.regs.vbar,
                sctlr_el2: state.regs.sctlr,
                hcr_el2: state.regs.hcr,
            }),
            activity: self.activity,
            instructions: self.retired,
            ticks: self.icount,
        }
    }

    /// Everything that decides what the processor does next, TLB included:
    /// a translation cached before the save is cached after the restore, so
    /// a guest that changed a table without invalidating sees the same stale
    /// entry either way. The trace cache is not saved: it is kept coherent
    /// with memory, so it cannot change an outcome, and a restore empties
    /// it.
    pub(crate) fn save<W: SnapWrite>(&self, w: &mut W) -> SnapResult<(), W::Error> {
        let features = self.imp.features.bits();
        w.write_u64(features as u64)?;
        w.write_u64((features >> 64) as u64)?;
        w.write_u32(self.imp.max_svl.bits())?;
        w.write_u64(self.imp.midr)?;
        w.write_u64(self.imp.counter_hz.get())?;
        w.write_u8(self.imp.debug.breakpoints() as u8)?;
        w.write_u8(self.imp.debug.context_aware() as u8)?;
        w.write_u8(self.imp.debug.watchpoints() as u8)?;
        for x in self.x {
            w.write_u64(x)?;
        }
        w.write_u64(self.sp_el0)?;
        w.write_u64(self.sp_el1)?;
        w.write_u64(self.pc)?;
        w.write_u64(self.pstate.to_spsr())?;
        for v in self.v {
            w.write_u64(v as u64)?;
            w.write_u64((v >> 64) as u64)?;
        }
        w.write_u64(self.fpcr)?;
        w.write_u64(self.fpsr)?;
        for value in self.sys.to_array() {
            w.write_u64(value)?;
        }
        self.save_el2(w)?;
        w.write_bool(self.monitor.armed)?;
        w.write_u64(self.monitor.addr)?;
        w.write_u64(self.monitor.va)?;
        w.write_u64(self.monitor.bytes)?;
        let (tag, timeout) = match self.activity {
            Activity::Running => (activity_tag::RUNNING, None),
            Activity::Waiting(Wait::Interrupt) => (activity_tag::INTERRUPT, None),
            Activity::Waiting(Wait::InterruptUntil(t)) => (activity_tag::INTERRUPT_UNTIL, Some(t)),
            Activity::Waiting(Wait::Event) => (activity_tag::EVENT, None),
            Activity::Waiting(Wait::EventUntil(t)) => (activity_tag::EVENT_UNTIL, Some(t)),
        };
        w.write_u8(tag)?;
        if let Some(t) = timeout {
            w.write_u64(t.get())?;
        }
        w.write_bool(self.event_register())?;
        w.write_u8(self.stepped.code())?;
        w.write_u64(self.icount)?;
        w.write_u64(self.retired)?;
        self.tlb.save(w)?;
        let recent = self.recent_pcs();
        w.write_u8(recent.len() as u8)?;
        for pc in recent {
            w.write_u64(pc)?;
        }
        self.save_sme(w)?;
        self.save_pauth(w)?;
        self.save_pmu(w)?;
        self.save_impdef(w)
    }

    /// The inverse of [`Cpu::save`]. The interrupt inputs are not part of
    /// the image: the machine drives them from its interrupt controller.
    /// An image of another implementation — other features, another
    /// streaming vector length, another `MIDR_EL1`, another system counter
    /// or other breakpoints and watchpoints — is refused before anything
    /// changes. An image refused
    /// later leaves the TLB as out of reset, so that it holds nothing made
    /// under registers the processor may not hold.
    pub(crate) fn restore<R: SnapRead>(&mut self, r: &mut R) -> SnapResult<(), R::Error> {
        self.restore_implementation(r)?;
        let restored = self.restore_parts(r);
        if restored.is_err() {
            self.tlb.reset();
        }
        restored
    }

    /// Read the image's implementation, refusing one that is not this
    /// processor's; nothing changes.
    fn restore_implementation<R: SnapRead>(&self, r: &mut R) -> SnapResult<(), R::Error> {
        let features = u128::from(r.read_u64()?) | (u128::from(r.read_u64()?) << 64);
        let max_svl = r.read_u32()?;
        let midr = r.read_u64()?;
        let counter_hz = r.read_u64()?;
        let breakpoints = usize::from(r.read_u8()?);
        let context_aware = usize::from(r.read_u8()?);
        let watchpoints = usize::from(r.read_u8()?);
        if features != self.imp.features.bits() || max_svl != self.imp.max_svl.bits() {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::ProcessorImplementingOtherFeatures,
            )));
        }
        if midr != self.imp.midr || counter_hz != self.imp.counter_hz.get() {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::AnotherProcessor,
            )));
        }
        let points = self.imp.debug;
        if breakpoints != points.breakpoints()
            || context_aware != points.context_aware()
            || watchpoints != points.watchpoints()
        {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::ProcessorOtherBreakpointsOrWatchpoints,
            )));
        }
        Ok(())
    }

    /// [`Cpu::restore`] past the implementation, leaving what it restored
    /// so far where it refuses the image.
    fn restore_parts<R: SnapRead>(&mut self, r: &mut R) -> SnapResult<(), R::Error> {
        let mut x = [0u64; 31];
        for reg in x.iter_mut() {
            *reg = r.read_u64()?;
        }
        let sp_el0 = r.read_u64()?;
        let sp_el1 = r.read_u64()?;
        let pc = r.read_u64()?;
        let pstate =
            Pstate::from_spsr(r.read_u64()?).ok_or(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::ProcessorStateNamesExceptionLevelOrModeCoreLacks,
            )))?;
        if pstate.el > self.highest_el() {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::ProcessorStateNamesExceptionLevelProcessorLacks,
            )));
        }
        if self.held(pstate) != pstate {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::ProcessorStateHoldsFieldFeatureProcessorLacks,
            )));
        }
        let mut v = [0u128; 32];
        for reg in v.iter_mut() {
            let lo = r.read_u64()?;
            let hi = r.read_u64()?;
            *reg = u128::from(lo) | (u128::from(hi) << 64);
        }
        let fpcr = r.read_u64()? & fpcr_mask(self.imp);
        let fpsr = r.read_u64()? & FPSR_MASK;
        let mut sys = [0u64; SYSREG_COUNT];
        for value in sys.iter_mut() {
            *value = r.read_u64()?;
        }
        let el2 = self.read_el2(r)?;
        let sys = SysRegs::from_array(sys).map_err(SnapError::with_transport)?;
        if !self.imp.debug.cover(&sys) {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::HoldsBreakpointOrWatchpointProcessorDoesNotHave,
            )));
        }
        if !self.auxiliary_restorable(&sys) {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::HoldsAuxiliaryRegisterBitsProcessorCannotSet,
            )));
        }
        if !self.sme_registers_restorable(&sys) {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::HoldsSMERegisterBitsProcessorCannotSet,
            )));
        }
        if sys.spsr_el1 & !self.spsr_mask() != 0 {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::SSPSREL1HoldsBitsProcessorCannotSet,
            )));
        }
        if sys.cntkctl_el1 & !self.cntkctl_mask() != 0 {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::SCNTKCTLEL1HoldsBitsProcessorCannotSet,
            )));
        }
        if sys.disr_el1 & !self.disr_mask() != 0 {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::SDISREL1HoldsBitsProcessorCannotSet,
            )));
        }
        let osdlr_mask = if self.implements(Feature::DoubleLock) {
            OSDLR_DLK
        } else {
            0
        };
        if sys.osdlr_el1 & !osdlr_mask != 0 {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::SOSDLREL1HoldsBitsProcessorCannotSet,
            )));
        }
        let monitor = ExclusiveMonitor {
            armed: r.read_bool()?,
            addr: r.read_u64()?,
            va: r.read_u64()?,
            bytes: r.read_u64()?,
        };
        if monitor.armed
            && !(monitor.bytes.is_power_of_two()
                && monitor.bytes <= 16
                && monitor.addr >> id::pa_bits(self.imp.features) == 0)
        {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::ExclusiveMonitorArmedWhatNoLoadExclusiveMarks,
            )));
        }
        let activity = match r.read_u8()? {
            activity_tag::RUNNING => Activity::Running,
            activity_tag::INTERRUPT => Activity::Waiting(Wait::Interrupt),
            activity_tag::INTERRUPT_UNTIL => {
                Activity::Waiting(Wait::InterruptUntil(VirtualCount::new(r.read_u64()?)))
            }
            activity_tag::EVENT => Activity::Waiting(Wait::Event),
            activity_tag::EVENT_UNTIL => {
                Activity::Waiting(Wait::EventUntil(VirtualCount::new(r.read_u64()?)))
            }
            _ => {
                return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                    CpuSnapshotFault::ProcessorActivityNamesWaitCoreLacks,
                )));
            }
        };
        let timed = matches!(
            activity,
            Activity::Waiting(Wait::InterruptUntil(_) | Wait::EventUntil(_))
        );
        if timed && !self.implements(Feature::WfxT) {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::ProcessorWaitsTimeoutProcessorWithoutFEATWFxT,
            )));
        }
        let event = r.read_bool()?;
        let stepped = Stepped::from_code(r.read_u8()?).ok_or(SnapError::Rejected(
            ArmSnapshotFault::Cpu(CpuSnapshotFault::SoftwareStepNamesNoKindInstructionStepped),
        ))?;
        let icount = r.read_u64()?;
        let retired = r.read_u64()?;
        if retired > icount {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::ProcessorRetiredMoreInstructionsTicksPassed,
            )));
        }
        let el2_regs = el2.get().map(|state| &state.regs);
        let tlb_context = TlbContext {
            features: self.imp.features,
            el10: El10Context::of(&sys, el2_regs),
            el2: el2_regs.map_or(El2RegimeContext::NONE, El2RegimeContext::of),
        };
        self.tlb.restore(r, &tlb_context)?;
        let history_len = usize::from(r.read_u8()?);
        if history_len > PC_HISTORY {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::ProcessorPCHistoryLongerItHolds,
            )));
        }
        if history_len as u64 > retired {
            return Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::ProcessorPCHistoryLongerInstructionsItRetired,
            )));
        }
        let mut recent = [0u64; PC_HISTORY];
        for slot in recent.iter_mut().take(history_len) {
            *slot = r.read_u64()?;
        }
        self.history =
            super::history::PcHistory::from_addresses(&recent[..history_len], retired, pc);
        self.x = x;
        self.sp_el0 = sp_el0;
        self.sp_el1 = sp_el1;
        self.el2_state = el2;
        self.pc = pc;
        self.pstate = pstate;
        self.v = v;
        self.fpcr = fpcr;
        self.fpsr = fpsr;
        self.sys = sys;
        self.derive_debug_controls();
        self.stepped = stepped;
        self.monitor = monitor;
        self.activity = activity;
        self.icount = icount;
        self.retired = retired;
        self.event = EventRegister::at(event, self.counter());
        self.outputs_dirty = true;
        // The image's memory replaces the memory the traces were read from.
        self.flush_traces();
        self.restore_sme(r)?;
        self.restore_pauth(r)?;
        self.restore_pmu(r)?;
        self.restore_impdef(r)
    }
}

#[cfg(test)]
mod tests {
    use rusty_box_core::ClockHz;

    use super::*;
    use crate::cpu::debug::DebugPoints;
    use crate::cpu::features::Implementation;
    use crate::cpu::{CpuConfig, NoEl2};

    /// The implementation the tests' processor has.
    const IMP: Implementation = Implementation {
        counter_hz: ClockHz::BOCHS_DEFAULT,
        ..Implementation::CORTEX_A57
    };

    fn cpu() -> Cpu<NoEl2> {
        Cpu::implementing(
            CpuConfig {
                ips: ClockHz::BOCHS_DEFAULT,
                reset_pc: 0x1000,
            },
            IMP,
        )
    }

    #[test]
    fn spsr_and_pstate_round_trip_and_illegal_modes_are_refused() {
        let p = Pstate {
            n: true,
            c: true,
            el: El::El0,
            sp_sel: false,
            ..Pstate::RESET
        };
        assert_eq!(Pstate::from_spsr(p.to_spsr()), Some(p));
        assert_eq!(Pstate::from_spsr(0x10), None, "AArch32");
        assert_eq!(Pstate::from_spsr(0x0D), None, "EL3h");
        assert_eq!(Pstate::from_spsr(0x01), None, "EL0 with SP_EL1 selected");
        // EL2h is a state an SPSR encodes; a processor without EL2 refuses a
        // host's write of it.
        let el2h = Pstate::from_spsr(0x09).expect("EL2h");
        assert_eq!((el2h.el, el2h.sp_sel), (El::El2, true));
        let mut c = cpu();
        let before = c.pstate;
        assert_eq!(c.set_pstate(el2h), Err(PstateRefusal::AbsentLevel));
        assert_eq!(c.pstate, before, "nothing changed");
    }

    #[test]
    fn named_registers_reach_the_register_file() {
        let mut c = cpu();
        c.set_reg(Reg::X7, 0xDEAD);
        c.set_reg(Reg::Sp, 0x8000);
        c.set_reg(Reg::Nzcv, u64::MAX);
        assert_eq!(c.reg(Reg::X7), 0xDEAD);
        assert_eq!(c.reg(Reg::SpEl1), 0x8000, "EL1h selects SP_EL1");
        assert_eq!(c.reg(Reg::Nzcv), 0xF000_0000, "only NZCV's bits are kept");
        assert_eq!(Reg::x(31), None);
        assert_eq!(Reg::x(30), Some(Reg::X30));
    }

    #[test]
    fn a_reset_keeps_time_and_restores_reset_values() {
        let mut c = cpu();
        c.icount = 500;
        c.retired = 400;
        c.set_reg(Reg::X0, 1);
        c.set_reg(Reg::Sp, 0x8000);
        c.set_v(VReg::new(3).expect("V3 exists"), 7);
        c.sys.sctlr_el1 = 1;
        c.sys.vbar_el1 = 0x4000;
        c.sys.cntv_cval_el0 = 99;
        c.fpcr = fpcr_mask(c.imp);
        c.monitor.armed = true;
        c.send_event();
        c.activity = Activity::Waiting(Wait::Interrupt);
        c.set_interrupt_lines(true, true);
        c.reset_keeping_time(0x2000);
        // The Event Register is clear, with the event stream counted from now.
        assert_eq!(c.event, EventRegister::at(false, c.counter()));
        assert_eq!((c.icount, c.retired), (500, 400));
        assert_eq!(c.reg(Reg::Pc), 0x2000);
        // Everything else is as a processor built to start there has it.
        let mut fresh = Cpu::<NoEl2>::implementing(
            CpuConfig {
                ips: ClockHz::BOCHS_DEFAULT,
                reset_pc: 0x2000,
            },
            IMP,
        );
        fresh.icount = 500;
        fresh.retired = 400;
        assert_eq!(c.state(), fresh.state());
        assert_eq!(c.sys.to_array(), fresh.sys.to_array());
        assert_eq!(
            (
                c.pmu.controls,
                c.pmu.counts.ccntr,
                c.pmu.counts.evcntr,
                c.pmu.counts.ovs
            ),
            (
                fresh.pmu.controls,
                fresh.pmu.counts.ccntr,
                fresh.pmu.counts.evcntr,
                fresh.pmu.counts.ovs
            )
        );
        assert_eq!(c.pmu.counts.settled, 400, "counted from the reset on");
        assert_eq!(c.monitor, fresh.monitor);
        assert_eq!(
            (c.irq_line, c.fiq_line, c.outputs_dirty),
            (fresh.irq_line, fresh.fiq_line, fresh.outputs_dirty)
        );
        assert_eq!(c.sys.sctlr_el1, super::super::id::SCTLR_EL1_RESET);
    }

    #[test]
    fn a_processor_snapshot_restores_the_same_state() {
        let mut c = cpu();
        c.set_reg(Reg::X3, 33);
        c.set_v(
            VReg::new(5).expect("V5 exists"),
            0x1234_5678_9ABC_DEF0_1111_2222_3333_4444,
        );
        c.sys.vbar_el1 = 0x8000;
        c.icount = 99;
        c.retired = 90;
        c.history = crate::cpu::history::PcHistory::from_addresses(&[0x40], 90, 0x1000);
        let mut image = std::vec::Vec::new();
        c.save(&mut image).expect("save");
        let mut restored = cpu();
        let mut source: &[u8] = &image;
        restored.restore(&mut source).expect("restore");
        assert!(source.is_empty());
        assert_eq!(restored.state(), c.state());
        assert_eq!(restored.recent_pcs().collect::<std::vec::Vec<_>>(), [0x40]);
    }

    /// Where an image's system registers start: after the implementation's
    /// identity (its features, two words; its streaming vector length,
    /// `MIDR_EL1`, counter frequency, and its counts of breakpoints,
    /// context-aware breakpoints and watchpoints, a byte each), X0-X30,
    /// SP_EL0, SP_EL1, PC, PSTATE, V0-V31, FPCR and FPSR.
    const SYSREGS_AT: usize = 16 + 4 + 8 + 8 + 3 + (31 + 4) * 8 + 32 * 16 + 2 * 8;

    /// Where an image's `DBGBVR<n>_EL1` start: after the 36 system
    /// registers before them, `DBGCLAIMCLR_EL1`'s tags the last. Six of
    /// them, then six `DBGBCR<n>_EL1`, four `DBGWVR<n>_EL1` and four
    /// `DBGWCR<n>_EL1`.
    const BREAKPOINTS_AT: usize = SYSREGS_AT + 36 * 8;

    /// Where an image's exclusive monitor starts on a processor without
    /// EL2, whose image holds no EL2 registers: its armed flag, then its
    /// physical address, virtual address and size.
    const MONITOR_AT: usize = SYSREGS_AT + SYSREG_COUNT * 8;

    /// A monitor armed on anything a load-exclusive cannot mark is refused:
    /// every store compares its address against it.
    #[test]
    fn a_processor_snapshot_with_a_monitor_no_load_exclusive_arms_is_refused() {
        let mut image = std::vec::Vec::new();
        cpu().save(&mut image).expect("save");
        let restored = |addr: u64, bytes: u64| {
            let mut changed = image.clone();
            changed[MONITOR_AT] = 1;
            changed[MONITOR_AT + 1..MONITOR_AT + 9].copy_from_slice(&addr.to_le_bytes());
            changed[MONITOR_AT + 17..MONITOR_AT + 25].copy_from_slice(&bytes.to_le_bytes());
            let mut source: &[u8] = &changed;
            cpu().restore(&mut source).is_ok()
        };
        assert!(restored(0x4000_0000, 8));
        assert!(restored(0x4000_0000, 16));
        assert!(!restored(u64::MAX, 16), "the end overflows");
        assert!(!restored(1 << 44, 8), "past the physical address size");
        assert!(!restored(0x4000_0000, 3), "not an access size");
        assert!(!restored(0x4000_0000, 0), "not an access size");
        assert!(!restored(0x4000_0000, 32), "wider than any exclusive");
    }

    #[test]
    fn a_processor_snapshot_with_a_debug_data_register_wider_than_32_bits_is_refused() {
        let mut c = cpu();
        c.sys.dtrrx = 0x1234_5678;
        c.sys.dtrtx = 0x9ABC_DEF0;
        let mut image = std::vec::Vec::new();
        c.save(&mut image).expect("save");
        // DTRRX and DTRTX are the two system registers before the last two,
        // RVBAR_ELx and RMR_ELx.
        let dtrrx = SYSREGS_AT + (SYSREG_COUNT - 4) * 8;
        assert_eq!(
            &image[dtrrx..dtrrx + 16],
            &[
                0x78, 0x56, 0x34, 0x12, 0, 0, 0, 0, 0xF0, 0xDE, 0xBC, 0x9A, 0, 0, 0, 0
            ]
        );
        for slot in [dtrrx, dtrrx + 8] {
            let mut wide = image.clone();
            wide[slot + 4] = 1;
            let mut restored = cpu();
            assert!(
                restored.restore(&mut wide.as_slice()).is_err(),
                "bit 32 set at byte {slot}"
            );
            assert_eq!(
                restored.sys.to_array(),
                cpu().sys.to_array(),
                "a refused image changes nothing"
            );
        }
        let mut restored = cpu();
        restored.restore(&mut image.as_slice()).expect("restore");
        assert_eq!(
            (restored.sys.dtrrx, restored.sys.dtrtx),
            (0x1234_5678, 0x9ABC_DEF0)
        );
    }

    #[test]
    fn a_processor_snapshot_with_an_mdscr_el1_res0_bit_set_is_refused() {
        let mut c = cpu();
        c.sys.mdscr_el1 = MDSCR_FIELDS;
        let mut image = std::vec::Vec::new();
        c.save(&mut image).expect("save");
        // MDSCR_EL1 is the 30th system register.
        let mdscr = SYSREGS_AT + 29 * 8;
        assert_eq!(&image[mdscr..mdscr + 8], &MDSCR_FIELDS.to_le_bytes());
        for bit in (0..64).filter(|bit| MDSCR_FIELDS & (1 << bit) == 0) {
            let mut res0 = image.clone();
            res0[mdscr..mdscr + 8].copy_from_slice(&(MDSCR_FIELDS | 1 << bit).to_le_bytes());
            let mut restored = cpu();
            assert!(
                restored.restore(&mut res0.as_slice()).is_err(),
                "RES0 bit {bit} set"
            );
            assert_eq!(
                restored.sys.to_array(),
                cpu().sys.to_array(),
                "a refused image changes nothing"
            );
        }
        let mut restored = cpu();
        restored.restore(&mut image.as_slice()).expect("restore");
        assert_eq!(restored.sys.mdscr_el1, MDSCR_FIELDS);
    }

    /// `RMR_ELx` stores RR alone, so an image holding any other of its
    /// bits is refused; one holding RR restores it.
    #[test]
    fn a_processor_snapshot_with_an_rmr_bit_other_than_rr_is_refused() {
        let mut c = cpu();
        c.sys.rmr = RMR_RR;
        let mut image = std::vec::Vec::new();
        c.save(&mut image).expect("save");
        // RMR_ELx is the last system register.
        let rmr = SYSREGS_AT + (SYSREG_COUNT - 1) * 8;
        assert_eq!(&image[rmr..rmr + 8], &RMR_RR.to_le_bytes());
        for bit in (0..64).filter(|bit| RMR_RR & (1 << bit) == 0) {
            let mut other = image.clone();
            other[rmr..rmr + 8].copy_from_slice(&(RMR_RR | 1 << bit).to_le_bytes());
            let mut restored = cpu();
            assert!(
                restored.restore(&mut other.as_slice()).is_err(),
                "bit {bit} set"
            );
            assert_eq!(
                restored.sys.to_array(),
                cpu().sys.to_array(),
                "a refused image changes nothing"
            );
        }
        let mut restored = cpu();
        restored.restore(&mut image.as_slice()).expect("restore");
        assert_eq!(restored.sys.rmr, RMR_RR);
    }

    /// `OSDLR_EL1.DLK` is the Cortex-A57's to set (FEAT_DoubleLock) and
    /// RES0 on the Armv9.2 model, which Armv9.0 forbids the feature: an
    /// image holding it restores on the one and is refused by the other.
    #[test]
    fn a_processor_snapshot_with_osdlr_dlk_needs_the_os_double_lock() {
        // OSDLR_EL1 is the 33rd system register.
        let osdlr = SYSREGS_AT + 32 * 8;
        let mut c = cpu();
        c.sys.osdlr_el1 = OSDLR_DLK;
        let mut image = std::vec::Vec::new();
        c.save(&mut image).expect("save");
        assert_eq!(&image[osdlr..osdlr + 8], &OSDLR_DLK.to_le_bytes());
        let mut restored = cpu();
        restored.restore(&mut image.as_slice()).expect("restore");
        assert_eq!(restored.sys.osdlr_el1, OSDLR_DLK);

        let armv9 = || {
            Cpu::<NoEl2>::implementing(
                CpuConfig {
                    ips: ClockHz::BOCHS_DEFAULT,
                    reset_pc: 0x1000,
                },
                Implementation::ARMV9P2,
            )
        };
        let mut image = std::vec::Vec::new();
        armv9().save(&mut image).expect("save");
        assert_eq!(&image[osdlr..osdlr + 8], &[0; 8]);
        image[osdlr] = 1;
        let mut restored = armv9();
        assert_eq!(
            restored.restore(&mut image.as_slice()),
            Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::SOSDLREL1HoldsBitsProcessorCannotSet
            )))
        );
        assert_eq!(
            restored.sys.to_array(),
            armv9().sys.to_array(),
            "a refused image changes nothing"
        );
    }

    /// `OSLSR_EL1`, `OSDLR_EL1`, `OSECCR_EL1`, `DBGPRCR_EL1` and the claim
    /// tags, at their places in [`SysRegs::to_array`], store only some of
    /// their bits, and an image holding any other is refused.
    #[test]
    fn a_processor_snapshot_with_a_debug_bit_no_write_stores_is_refused() {
        let mut image = std::vec::Vec::new();
        cpu().save(&mut image).expect("save");
        for (index, stored) in [
            (31, OSLSR_OSLK),
            (32, OSDLR_DLK),
            (33, 0xFFFF_FFFF),
            (34, DBGPRCR_CORENPDRQ),
            (35, DBGCLAIM_TAGS),
        ] {
            let at = SYSREGS_AT + index * 8;
            let mut value = [0; 8];
            value.copy_from_slice(&image[at..at + 8]);
            let value = u64::from_le_bytes(value);
            for bit in 0..64 {
                let mut other = image.clone();
                other[at..at + 8].copy_from_slice(&(value ^ (1 << bit)).to_le_bytes());
                assert_eq!(
                    cpu().restore(&mut other.as_slice()).is_err(),
                    stored & (1 << bit) == 0,
                    "register {index}, bit {bit}"
                );
            }
        }
    }

    /// `OSDLR_EL1.DLK` is RES0 on a processor without FEAT_DoubleLock.
    #[test]
    fn a_processor_snapshot_holding_the_double_lock_needs_the_feature() {
        let armv9 = || {
            Cpu::<NoEl2>::implementing(
                CpuConfig {
                    ips: ClockHz::BOCHS_DEFAULT,
                    reset_pc: 0x1000,
                },
                Implementation {
                    counter_hz: ClockHz::BOCHS_DEFAULT,
                    ..Implementation::ARMV9P2
                },
            )
        };
        let mut image = std::vec::Vec::new();
        armv9().save(&mut image).expect("save");
        let at = SYSREGS_AT + 32 * 8;
        image[at..at + 8].copy_from_slice(&OSDLR_DLK.to_le_bytes());
        assert!(armv9().restore(&mut image.as_slice()).is_err());
    }

    /// An image is refused by a processor of another identity or another
    /// system counter, with the same features, before anything changes.
    #[test]
    fn an_image_of_another_processor_is_refused() {
        let mut c = cpu();
        c.set_reg(Reg::X3, 33);
        let mut image = std::vec::Vec::new();
        c.save(&mut image).expect("save");
        let others = [
            Implementation {
                midr: super::super::id::MIDR_SOFTWARE_MODEL,
                ..IMP
            },
            Implementation {
                counter_hz: super::super::SYSTEM_COUNTER_HZ,
                ..IMP
            },
        ];
        for imp in others {
            let mut other = Cpu::<NoEl2>::implementing(
                CpuConfig {
                    ips: ClockHz::BOCHS_DEFAULT,
                    reset_pc: 0x1000,
                },
                imp,
            );
            let before = other.state();
            let mut source: &[u8] = &image;
            assert_eq!(
                other.restore(&mut source),
                Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                    CpuSnapshotFault::AnotherProcessor
                )))
            );
            assert_eq!(other.state(), before);
        }
    }

    /// An image is refused by a processor with other breakpoints or
    /// watchpoints, the rest of its implementation the same, before
    /// anything changes.
    #[test]
    fn an_image_of_a_processor_with_other_debug_points_is_refused() {
        let mut image = std::vec::Vec::new();
        cpu().save(&mut image).expect("save");
        let mut other = Cpu::<NoEl2>::implementing(
            CpuConfig {
                ips: ClockHz::BOCHS_DEFAULT,
                reset_pc: 0x1000,
            },
            Implementation {
                debug: DebugPoints::ARMV9P2,
                ..IMP
            },
        );
        let before = other.state();
        assert_eq!(
            other.restore(&mut image.as_slice()),
            Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                CpuSnapshotFault::ProcessorOtherBreakpointsOrWatchpoints
            )))
        );
        assert_eq!(other.state(), before);
    }

    /// An image holding a value in a register of a breakpoint or watchpoint
    /// the processor does not have is refused: the Armv9.2 model's third
    /// breakpoint or watchpoint, which the Cortex-A57 has and restores.
    #[test]
    fn a_processor_snapshot_holding_a_debug_point_beyond_its_own_is_refused() {
        let armv9 = || {
            Cpu::<NoEl2>::implementing(
                CpuConfig {
                    ips: ClockHz::BOCHS_DEFAULT,
                    reset_pc: 0x1000,
                },
                Implementation {
                    counter_hz: ClockHz::BOCHS_DEFAULT,
                    ..Implementation::ARMV9P2
                },
            )
        };
        // (index past BREAKPOINTS_AT, a value the register stores): DBGBVR2,
        // DBGBCR2 enabled, DBGWVR2, DBGWCR2 enabled.
        let slots = [(2, 0x4000), (6 + 2, 1), (12 + 2, 0x4000), (16 + 2, 1)];
        let mut image = std::vec::Vec::new();
        armv9().save(&mut image).expect("save");
        for (index, value) in slots {
            let at = BREAKPOINTS_AT + index * 8;
            assert_eq!(&image[at..at + 8], &[0; 8], "slot {index} out of reset");
            let mut beyond = image.clone();
            beyond[at..at + 8].copy_from_slice(&u64::to_le_bytes(value));
            let mut restored = armv9();
            assert_eq!(
                restored.restore(&mut beyond.as_slice()),
                Err(SnapError::Rejected(ArmSnapshotFault::Cpu(
                    CpuSnapshotFault::HoldsBreakpointOrWatchpointProcessorDoesNotHave
                ))),
                "slot {index}"
            );
            assert_eq!(
                restored.sys.to_array(),
                armv9().sys.to_array(),
                "a refused image changes nothing"
            );
        }

        let mut image = std::vec::Vec::new();
        cpu().save(&mut image).expect("save");
        for (index, value) in slots {
            let at = BREAKPOINTS_AT + index * 8;
            image[at..at + 8].copy_from_slice(&u64::to_le_bytes(value));
        }
        let mut restored = cpu();
        restored.restore(&mut image.as_slice()).expect("restore");
        let s = &restored.sys;
        assert_eq!(
            [s.dbgbvr[2], s.dbgbcr[2], s.dbgwvr[2], s.dbgwcr[2]],
            [0x4000, 1, 0x4000, 1]
        );
    }
}
