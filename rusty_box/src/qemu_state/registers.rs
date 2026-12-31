//! Convert QEMU CPU fields to the interpreter's architectural register groups.

use super::{LocalApicState, SegmentCache, X86CpuState, X87Register};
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
        if body.flags & !u64::from(EFlags::all().bits()) != 0
            || body.flags & u64::from(EFlags::R1.bits()) == 0
        {
            return Err(RegisterImageFault::Rflags(body.flags));
        }
        if body.control.cr0 & !u64::from(BxCr0::all().bits()) != 0 {
            return Err(RegisterImageFault::Cr0(body.control.cr0));
        }
        if body.control.cr4 & !BxCr4::all().bits() != 0 {
            return Err(RegisterImageFault::Cr4(body.control.cr4));
        }
        if body.system_call.efer & !u64::from(BxEfer::all().bits()) != 0 {
            return Err(RegisterImageFault::Efer(body.system_call.efer));
        }
        u32::try_from(body.system_call.fmask)
            .map_err(|_| RegisterImageFault::Fmask(body.system_call.fmask))?;
        for register in [6, 7] {
            let value = body.debug[register];
            u32::try_from(value).map_err(|_| RegisterImageFault::DebugRegister {
                register: register as u8,
                value,
            })?;
        }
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
