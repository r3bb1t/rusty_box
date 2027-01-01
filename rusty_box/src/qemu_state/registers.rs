//! Convert QEMU CPU fields to the interpreter's architectural register groups.

use super::{
    ControlState, LocalApicState, SegmentCache, SystemCallState, X86CpuState, X87Environment,
    X87Register,
};
use crate::cpu::arch_state::{
    DescriptorTableState, SegmentAttributes, SegmentState, VcpuArchState,
};
use crate::cpu::crregs::{BxCr0, BxCr4, BxEfer};
use crate::cpu::eflags::EFlags;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SegmentName {
    Es,
    Cs,
    Ss,
    Ds,
    Fs,
    Gs,
    Ldt,
    Task,
    Gdt,
    Idt,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RegisterImageFault {
    #[error("RFLAGS contains reserved bits or lacks its required bit: {0:#x}")]
    Rflags(u64),
    #[error("CR0 contains reserved bits: {0:#x}")]
    Cr0(u64),
    #[error("CR4 contains reserved bits: {0:#x}")]
    Cr4(u64),
    #[error("EFER contains reserved bits: {0:#x}")]
    Efer(u64),
    #[error("FMASK is wider than 32 bits: {0:#x}")]
    Fmask(u64),
    #[error("SYSENTER_CS is wider than 32 bits: {0:#x}")]
    SysenterCs(u64),
    #[error("DR{register} is wider than 32 bits: {value:#x}")]
    DebugRegister { register: u8, value: u64 },
    #[error("XCR0 is wider than 32 bits: {0:#x}")]
    Xcr0(u64),
    #[error("x87 occupancy includes unknown slots: {0:#x}")]
    X87Occupancy(u16),
    #[error("{register:?} stores a selector wider than 16 bits: {value:#x}")]
    SegmentSelector { register: SegmentName, value: u32 },
    #[error("{register:?} stores a limit inconsistent with its granularity: {value:#x}")]
    SegmentLimit { register: SegmentName, value: u32 },
    #[error("{register:?} stores a limit wider than 16 bits: {value:#x}")]
    TableLimit { register: SegmentName, value: u32 },
    #[error("{register:?} has reserved descriptor attribute bits: {value:#x}")]
    SegmentAttributes { register: SegmentName, value: u16 },
    #[error("the processor uses vector state outside the QEMU CPU body")]
    ExtendedVectorState,
}

impl X86CpuState {
    /// Project the decoded CPU and the local APIC's CR8 into the same register
    /// groups the native interpreter loads with `BxCpuC::import_arch_state`.
    ///
    /// The machine must already have the saved LAPIC decoder base and mode
    /// before it imports these register groups. The architectural import
    /// updates the shadow IA32_APIC_BASE register and CR8. Restoring LAPIC
    /// delivery, pending CPU events, the clock, A20 and extended MSRs
    /// requires the matching machine state.
    pub fn architectural_registers(
        &self,
        apic: &LocalApicState,
    ) -> Result<VcpuArchState, RegisterImageFault> {
        let body = &self.body;
        validate_register_words(
            body.flags,
            &body.control,
            &body.system_call,
            [body.debug[6], body.debug[7]],
        )?;
        let xcr0 = u32::try_from(body.extended.xcr0)
            .map_err(|_| RegisterImageFault::Xcr0(body.extended.xcr0))?;
        let occupied = u8::try_from(body.floating_point.occupied)
            .map_err(|_| RegisterImageFault::X87Occupancy(body.floating_point.occupied))?;
        let segments = &body.segments;
        let mut state = VcpuArchState {
            gprs: body.general,
            rip: body.instruction_pointer,
            rflags: body.flags,
            segments: [
                segment(&segments.es, SegmentName::Es)?,
                segment(&segments.cs, SegmentName::Cs)?,
                segment(&segments.ss, SegmentName::Ss)?,
                segment(&segments.ds, SegmentName::Ds)?,
                segment(&segments.fs, SegmentName::Fs)?,
                segment(&segments.gs, SegmentName::Gs)?,
            ],
            ldtr: segment(&segments.ldt, SegmentName::Ldt)?,
            tr: segment(&segments.task, SegmentName::Task)?,
            gdtr: descriptor_table(&segments.gdt, SegmentName::Gdt)?,
            idtr: descriptor_table(&segments.idt, SegmentName::Idt)?,
            cr0: body.control.cr0,
            cr2: body.control.cr2,
            cr3: body.control.cr3,
            cr4: body.control.cr4,
            cr8: u64::from(apic.body.task_priority >> 4),
            dr: core::array::from_fn(|i| body.debug[i]),
            dr6: body.debug[6],
            dr7: body.debug[7],
            mxcsr: body.mxcsr,
            xcr0,
            ..VcpuArchState::default()
        };
        state.msrs.apic_base = u64::from(apic.body.base);
        state.msrs.efer = body.system_call.efer;
        state.msrs.star = body.system_call.star;
        state.msrs.lstar = body.system_call.lstar;
        state.msrs.cstar = body.system_call.cstar;
        state.msrs.sfmask = body.system_call.fmask;
        state.msrs.kernel_gs_base = body.system_call.kernel_gs_base;
        state.msrs.sysenter_cs = u64::from(body.sysenter_cs);
        state.msrs.sysenter_esp = body.sysenter_esp;
        state.msrs.sysenter_eip = body.sysenter_eip;
        state.msrs.pat = body.pat;
        state.fpu.control_word = body.floating_point.control;
        state.fpu.status_word = body.floating_point.status;
        if let Some(environment) = &self.x87_environment {
            state.fpu.opcode = environment.opcode;
            state.fpu.instruction_pointer = environment.instruction_pointer;
            state.fpu.data_pointer = environment.data_pointer;
        }
        for (i, slot) in body.floating_point.registers.iter().enumerate() {
            state.fpu.stack[i] = (slot.significand, slot.sign_exponent);
            state.fpu.tag_word |= u16::from(x87_tag(slot, occupied & (1 << i) != 0)) << (2 * i);
        }
        for (i, slot) in state.vector[..body.xmm.len()].iter_mut().enumerate() {
            let (lanes, _) = slot.as_chunks_mut::<8>();
            for (lane, bits) in lanes
                .iter_mut()
                .zip(body.xmm[i].into_iter().chain(body.extended.ymm_upper[i]))
            {
                *lane = bits.to_le_bytes();
            }
        }
        Ok(state)
    }

    /// Update the architectural register projection of a QEMU 11.2 TCG CPU body.
    /// Sample interrupt state, the clock and local APIC separately at the
    /// same execution boundary. Rejected registers leave the body intact.
    pub fn update_architectural_registers(
        &mut self,
        registers: &VcpuArchState,
    ) -> Result<(), RegisterImageFault> {
        let control = ControlState {
            cr0: registers.cr0,
            cr2: registers.cr2,
            cr3: registers.cr3,
            cr4: registers.cr4,
        };
        let msrs = &registers.msrs;
        let system_call = SystemCallState {
            efer: msrs.efer,
            star: msrs.star,
            lstar: msrs.lstar,
            cstar: msrs.cstar,
            fmask: msrs.sfmask,
            kernel_gs_base: msrs.kernel_gs_base,
        };
        validate_register_words(
            registers.rflags,
            &control,
            &system_call,
            [registers.dr6, registers.dr7],
        )?;
        let sysenter_cs = u32::try_from(msrs.sysenter_cs)
            .map_err(|_| RegisterImageFault::SysenterCs(msrs.sysenter_cs))?;
        let [es, cs, ss, ds, fs, gs] = registers.segments;
        let segments = super::SegmentState {
            es: capture_segment(es, SegmentName::Es)?,
            cs: capture_segment(cs, SegmentName::Cs)?,
            ss: capture_segment(ss, SegmentName::Ss)?,
            ds: capture_segment(ds, SegmentName::Ds)?,
            fs: capture_segment(fs, SegmentName::Fs)?,
            gs: capture_segment(gs, SegmentName::Gs)?,
            ldt: capture_segment(registers.ldtr, SegmentName::Ldt)?,
            task: capture_segment(registers.tr, SegmentName::Task)?,
            gdt: capture_table(registers.gdtr),
            idt: capture_table(registers.idtr),
        };
        let (vectors, extended) = registers.vector.split_at(16);
        if registers.opmask.iter().any(|&mask| mask != 0)
            || extended.iter().flatten().any(|&byte| byte != 0)
            || vectors
                .iter()
                .any(|value| value[32..].iter().any(|&byte| byte != 0))
        {
            return Err(RegisterImageFault::ExtendedVectorState);
        }

        let body = &mut self.body;
        body.hidden_flags = execution_flags(body.hidden_flags, registers);
        body.general = registers.gprs;
        body.instruction_pointer = registers.rip;
        body.flags = registers.rflags;
        body.segments = segments;
        body.control = control;
        body.system_call = system_call;
        body.sysenter_cs = sysenter_cs;
        body.sysenter_esp = msrs.sysenter_esp;
        body.sysenter_eip = msrs.sysenter_eip;
        body.pat = msrs.pat;
        body.debug[..4].copy_from_slice(&registers.dr);
        body.debug[6] = registers.dr6;
        body.debug[7] = registers.dr7;
        body.mxcsr = registers.mxcsr;
        body.extended.xcr0 = u64::from(registers.xcr0);

        let fpu = &registers.fpu;
        body.floating_point.control = fpu.control_word;
        body.floating_point.status = fpu.status_word;
        body.floating_point.occupied = 0;
        for (index, (slot, &(significand, sign_exponent))) in body
            .floating_point
            .registers
            .iter_mut()
            .zip(&fpu.stack)
            .enumerate()
        {
            *slot = X87Register {
                significand,
                sign_exponent,
            };
            let occupied = (fpu.tag_word >> (index * 2)) & 3 != 3;
            body.floating_point.occupied |= u16::from(occupied) << index;
        }
        if self.x87_environment.is_some()
            || fpu.opcode != 0
            || fpu.instruction_pointer != 0
            || fpu.data_pointer != 0
        {
            self.x87_environment = Some(X87Environment {
                opcode: fpu.opcode,
                instruction_pointer: fpu.instruction_pointer,
                data_pointer: fpu.data_pointer,
            });
        }
        for ((lower, upper), vector) in body
            .xmm
            .iter_mut()
            .zip(&mut body.extended.ymm_upper)
            .zip(vectors)
        {
            let (lanes, _) = vector.as_chunks::<8>();
            for (word, &bytes) in lower.iter_mut().chain(upper).zip(lanes) {
                *word = u64::from_le_bytes(bytes);
            }
        }
        Ok(())
    }
}

fn validate_register_words(
    flags: u64,
    control: &ControlState,
    system_call: &SystemCallState,
    debug: [u64; 2],
) -> Result<(), RegisterImageFault> {
    if flags & !u64::from(EFlags::all().bits()) != 0 || flags & u64::from(EFlags::R1.bits()) == 0 {
        return Err(RegisterImageFault::Rflags(flags));
    }
    if control.cr0 & !u64::from(BxCr0::all().bits()) != 0 {
        return Err(RegisterImageFault::Cr0(control.cr0));
    }
    if control.cr4 & !BxCr4::all().bits() != 0 {
        return Err(RegisterImageFault::Cr4(control.cr4));
    }
    if system_call.efer & !u64::from(BxEfer::all().bits()) != 0 {
        return Err(RegisterImageFault::Efer(system_call.efer));
    }
    u32::try_from(system_call.fmask).map_err(|_| RegisterImageFault::Fmask(system_call.fmask))?;
    for (register, value) in [6, 7].into_iter().zip(debug) {
        u32::try_from(value).map_err(|_| RegisterImageFault::DebugRegister { register, value })?;
    }
    Ok(())
}

fn capture_segment(
    segment: SegmentState,
    register: SegmentName,
) -> Result<SegmentCache, RegisterImageFault> {
    let value = segment.attributes.bits();
    if value & !0xF0FF != 0 {
        return Err(RegisterImageFault::SegmentAttributes { register, value });
    }
    if segment.limit > 0x000F_FFFF {
        return Err(RegisterImageFault::SegmentLimit {
            register,
            value: segment.limit,
        });
    }
    Ok(SegmentCache {
        selector: u32::from(segment.selector),
        base: segment.base,
        limit: if segment.attributes.is_granular() {
            (segment.limit << 12) | 0xFFF
        } else {
            segment.limit
        },
        descriptor_flags: u32::from(value) << 8,
    })
}

fn capture_table(table: DescriptorTableState) -> SegmentCache {
    SegmentCache {
        base: table.base,
        limit: u32::from(table.limit),
        ..Default::default()
    }
}

fn execution_flags(saved: u32, registers: &VcpuArchState) -> u32 {
    // QEMU's TCG caches the segment execution mode and control bits in hflags.
    const CPL: u32 = 3;
    const CS32: u32 = 1 << 4;
    const SS32: u32 = 1 << 5;
    const ADDSEG: u32 = 1 << 6;
    const PE: u32 = 1 << 7;
    const CR0_MATH: u32 = 7 << 9;
    const LMA: u32 = 1 << 14;
    const CS64: u32 = 1 << 15;
    const SVME: u32 = 1 << 20;
    const OSFXSR: u32 = 1 << 22;
    const SMAP: u32 = 1 << 23;
    const UMIP: u32 = 1 << 27;
    // TCG adds these flags from env.eflags for each translation block.
    // Persisting them in env.hflags would keep them set after POPF or IRET.
    const FLAGS: u32 = EFlags::TF.bits()
        | EFlags::RF.bits()
        | EFlags::VM.bits()
        | EFlags::AC.bits()
        | EFlags::IOPL_MASK.bits();
    const DERIVED: u32 = CPL
        | CS32
        | SS32
        | ADDSEG
        | PE
        | CR0_MATH
        | LMA
        | CS64
        | SVME
        | OSFXSR
        | SMAP
        | UMIP
        | FLAGS;

    let [es, cs, ss, ds, ..] = registers.segments;
    let cr0 = BxCr0::from_bits_retain(registers.cr0 as u32);
    let cr4 = BxCr4::from_bits_retain(registers.cr4);
    let efer = BxEfer::from_bits_retain(registers.msrs.efer as u32);
    let flags = registers.rflags as u32 & FLAGS;
    let long = efer.contains(BxEfer::LMA);
    let protected = cr0.contains(BxCr0::PE);
    let code32 = cs.attributes.is_default_big();
    let mode = if long && cs.attributes.is_long() {
        CS64 | CS32 | SS32
    } else {
        let add_segment = !protected
            || flags & EFlags::VM.bits() != 0
            || !code32
            || (ds.base | es.base | ss.base) != 0;
        (u32::from(code32) * CS32)
            | (u32::from(ss.attributes.is_default_big()) * SS32)
            | (u32::from(add_segment) * ADDSEG)
    };
    (saved & !DERIVED)
        | mode
        | u32::from(ss.attributes.dpl())
        | (u32::from(protected) * PE)
        | ((cr0.bits() << 8) & CR0_MATH)
        | (u32::from(long) * LMA)
        | (u32::from(efer.contains(BxEfer::SVME)) * SVME)
        | (u32::from(cr4.contains(BxCr4::OSFXSR)) * OSFXSR)
        | (u32::from(cr4.contains(BxCr4::SMAP)) * SMAP)
        | (u32::from(cr4.contains(BxCr4::UMIP)) * UMIP)
}

fn segment(
    cache: &SegmentCache,
    register: SegmentName,
) -> Result<SegmentState, RegisterImageFault> {
    // QEMU target/i386/cpu.h `DESC_*`: bits 8..15 and 20..23 of
    // the upper descriptor dword are the attributes. The cache's limit
    // has already been scaled, unlike `SegmentState::limit`.
    let attributes = SegmentAttributes::from_bits(((cache.descriptor_flags >> 8) & 0xF0FF) as u16);
    let limit = if attributes.is_granular() && cache.limit & 0xFFF == 0xFFF {
        cache.limit >> 12
    } else if !attributes.is_granular() && cache.limit <= 0x000F_FFFF {
        cache.limit
    } else {
        return Err(RegisterImageFault::SegmentLimit {
            register,
            value: cache.limit,
        });
    };
    let selector =
        u16::try_from(cache.selector).map_err(|_| RegisterImageFault::SegmentSelector {
            register,
            value: cache.selector,
        })?;
    Ok(SegmentState {
        selector,
        base: cache.base,
        limit,
        attributes,
    })
}

fn descriptor_table(
    cache: &SegmentCache,
    register: SegmentName,
) -> Result<DescriptorTableState, RegisterImageFault> {
    let limit = u16::try_from(cache.limit).map_err(|_| RegisterImageFault::TableLimit {
        register,
        value: cache.limit,
    })?;
    Ok(DescriptorTableState {
        base: cache.base,
        limit,
    })
}

fn x87_tag(slot: &X87Register, occupied: bool) -> u8 {
    // Intel SDM FXSAVE abridged tag reconstruction uses the significand's
    // explicit integer bit and the exponent, and keeps an absent slot empty.
    const VALID: u8 = 0;
    const ZERO: u8 = 1;
    const SPECIAL: u8 = 2;
    const EMPTY: u8 = 3;
    if !occupied {
        return EMPTY;
    }
    let exponent = slot.sign_exponent & 0x7FFF;
    match exponent {
        0 if slot.significand == 0 => ZERO,
        1..=0x7FFE if slot.significand >> 63 != 0 => VALID,
        _ => SPECIAL,
    }
}
