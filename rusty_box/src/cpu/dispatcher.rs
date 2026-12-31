#![allow(unused_unsafe)]

//! Instruction dispatcher for x86 CPU emulation
//!
//! Maps decoded opcodes to their implementation methods.
//! This is the central dispatch table, equivalent to Bochs cpu.cc's
//! BX_CPU_C::cpu_loop() switch statement.

use super::avx::{VexFmaForm, VexPackedFmaOp, VexScalarFmaOp, VexVarShiftOp};
use super::avx512::PmovWiden;
use super::avx512_gather::VexGatherForm;
use super::avx512_misc::{PmovDst, PmovSat, PmovSrc};
use super::decoder::{Instruction, Opcode};
use super::{Result, simd_int};

impl<T: crate::cpu::instrumentation::Instrumentation> crate::cpu::exec_ctx::ExecCtx<'_, T> {
    /// Execute one decoded instruction.
    ///
    /// A fault a handler reports as `CpuError::BadVector` rather than raising
    /// is raised here, through `exception` — Bochs's handlers call
    /// `exception()`, which never returns to them. One place for every
    /// handler (R5), so no instruction can turn a guest's #GP, #SS, #NP or
    /// #TS into an error that stops the emulator; and an RSP_SPECULATIVE the
    /// handler left open is still open, so the fault restores RSP and SSP.
    ///
    /// The success path returns a fresh `Ok(())` rather than passing the
    /// handler's value on: a handler writes only the tag of its `Result`, and
    /// moving the whole 32-byte value would reload bytes it never wrote — a
    /// store-forwarding stall on every retired instruction.
    pub(super) fn execute_instruction(&mut self, instr: &Instruction) -> Result<()> {
        match self.dispatch_instruction(instr) {
            Ok(()) => Ok(()),
            Err(super::error::CpuError::BadVector { vector, error_code }) => {
                self.exception(vector, error_code)
            }
            Err(other) => Err(other),
        }
    }

    fn dispatch_instruction(&mut self, instr: &Instruction) -> Result<()> {
        use crate::cpu::{arith8, arith16, arith32, data_xfer8, data_xfer16, data_xfer32};

        match instr.get_ia_opcode() {
            // =========================================================================
            // Data transfer (MOV) instructions - 32-bit
            // =========================================================================
            Opcode::MovOp32GdEd => {
                data_xfer32::MOV_GdEd(self, instr)?;
                Ok(())
            }
            Opcode::MovOp32EdGd => {
                data_xfer32::MOV_EdGd(self, instr)?;
                Ok(())
            }
            Opcode::MovEdId => {
                data_xfer32::MOV_EdId(self, instr)?;
                Ok(())
            }

            // =========================================================================
            // Data transfer (MOV) instructions - 8-bit
            // =========================================================================
            Opcode::MovGbEb => {
                self.mov_gb_eb(instr)?;
                Ok(())
            }
            Opcode::MovEbGb => {
                self.mov_eb_gb(instr)?;
                Ok(())
            }
            Opcode::MovEbIb => {
                self.mov_eb_ib(instr)?;
                Ok(())
            }

            // =========================================================================
            // 8-bit Arithmetic instructions (ADD, SUB, etc.)
            // =========================================================================
            Opcode::AddEbGb => arith8::ADD_EbGb(self, instr),
            Opcode::AddGbEb => arith8::ADD_GbEb(self, instr),
            Opcode::AdcEbGb => arith8::ADC_EbGb(self, instr),
            Opcode::AdcGbEb => arith8::ADC_GbEb(self, instr),
            Opcode::AdcGwEw => arith16::ADC_GwEw(self, instr),
            Opcode::AdcEwGw => arith16::ADC_EwGw(self, instr),
            Opcode::AdcEwsIb => arith16::ADC_EwsIb(self, instr),
            Opcode::AdcAxiw => arith16::ADC_AX_Iw(self, instr),
            Opcode::AdcEwIw => arith16::ADC_EwIw(self, instr),
            Opcode::AdcEdGd => arith32::ADC_EdGd(self, instr),
            Opcode::AdcGdEd => arith32::ADC_GdEd(self, instr),
            Opcode::AdcEaxid => {
                arith32::ADC_EAX_Id(self, instr);
                Ok(())
            }
            Opcode::AdcEdId => arith32::ADC_EdId(self, instr),
            Opcode::AdcEdsIb => arith32::ADC_EdsIb(self, instr),
            Opcode::SubEbGb => arith8::SUB_EbGb(self, instr),
            Opcode::SubGbEb => arith8::SUB_GbEb(self, instr),
            Opcode::AndEbGb => {
                self.and_eb_gb(instr)?;
                Ok(())
            }
            Opcode::AndGbEb => {
                self.and_gb_eb(instr)?;
                Ok(())
            }
            Opcode::AndEbIb => {
                self.and_eb_ib(instr)?;
                Ok(())
            }
            Opcode::OrEbGb => {
                self.or_eb_gb(instr)?;
                Ok(())
            }
            Opcode::OrGbEb => {
                self.or_gb_eb(instr)?;
                Ok(())
            }
            Opcode::OrEbIb => {
                self.or_eb_ib(instr)?;
                Ok(())
            }
            Opcode::XorEbGb => {
                self.xor_eb_gb(instr)?;
                Ok(())
            }
            Opcode::XorGbEb => {
                self.xor_gb_eb(instr)?;
                Ok(())
            }
            Opcode::XorEbIb => {
                self.xor_eb_ib(instr)?;
                Ok(())
            }
            Opcode::NotEb => {
                self.not_eb(instr)?;
                Ok(())
            }
            Opcode::TestEbGb => {
                self.test_eb_gb(instr)?;
                Ok(())
            }
            Opcode::TestEbIb => {
                self.test_eb_ib(instr)?;
                Ok(())
            }

            // =========================================================================
            // Data transfer (MOV) instructions - 16-bit
            // =========================================================================
            Opcode::MovGwEw => {
                self.mov_gw_ew(instr)?;
                Ok(())
            }
            Opcode::MovEwGw => {
                self.mov_ew_gw(instr)?;
                Ok(())
            }
            Opcode::MovEwIw => {
                self.mov_ew_iw(instr)?;
                Ok(())
            }

            // =========================================================================
            // Segment register MOV
            // =========================================================================
            Opcode::MovEwSw => {
                self.mov_ew_sw(instr)?;
                Ok(())
            }
            Opcode::MovSwEw => {
                self.mov_sw_ew(instr)?;
                Ok(())
            }

            // =========================================================================
            // MOV with direct memory offset
            // =========================================================================
            Opcode::MovAlod => data_xfer8::MOV_ALOd(self, instr),
            Opcode::MovAxod => data_xfer16::MOV_AXOd(self, instr),
            Opcode::MovOdAl => data_xfer8::MOV_OdAL(self, instr),
            Opcode::MovOdAx => data_xfer16::MOV_OdAX(self, instr),
            Opcode::MovEaxod => data_xfer32::MOV_EAXOd(self, instr),
            Opcode::MovOdEax => data_xfer32::MOV_OdEAX(self, instr),

            // =========================================================================
            // PUSH/POP segment registers
            // =========================================================================
            Opcode::PushOp16Sw => self.push_op16_sw(instr),
            Opcode::PopOp16Sw => self.pop_op16_sw(instr),
            Opcode::PushIw => {
                self.push_iw(instr)?;
                Ok(())
            }
            Opcode::PushSIb16 => {
                self.push_sib16(instr)?;
                Ok(())
            }

            // =========================================================================
            // Arithmetic (ADD) instructions
            // =========================================================================
            Opcode::AddGdEd => {
                arith32::ADD_GdEd(self, instr)?;
                Ok(())
            }
            Opcode::AddEdGd => {
                arith32::ADD_EdGd(self, instr)?;
                Ok(())
            }
            Opcode::AddEaxid => {
                arith32::ADD_EAX_Id(self, instr);
                Ok(())
            }
            Opcode::AddAxiw => arith16::ADD_Axiw(self, instr),
            Opcode::AddAlib => arith8::ADD_ALIb(self, instr),
            Opcode::AddEbIb => arith8::ADD_EbIb(self, instr),
            Opcode::SubEbIb => arith8::SUB_EbIb(self, instr),
            Opcode::AdcAlib => arith8::ADC_ALIb(self, instr),
            Opcode::AdcEbIb => arith8::ADC_EbIb(self, instr),
            Opcode::SbbAlib => arith8::SBB_ALIb(self, instr),
            Opcode::SbbEbIb => arith8::SBB_EbIb(self, instr),
            Opcode::SbbEbGb => arith8::SBB_EbGb(self, instr),
            Opcode::SbbGbEb => arith8::SBB_GbEb(self, instr),
            Opcode::AddEwsIb => arith16::ADD_EwsIb(self, instr),
            Opcode::AddEwIw => arith16::ADD_EwIw(self, instr),
            Opcode::AddEwGw => arith16::ADD_EwGw(self, instr),
            Opcode::AddGwEw => arith16::ADD_GwEw(self, instr),
            Opcode::AddEdsIb | Opcode::AddEdId => {
                arith32::ADD_EdId(self, instr)?;
                Ok(())
            }

            // =========================================================================
            // Arithmetic (SUB) instructions
            // =========================================================================
            Opcode::SubGdEd => {
                arith32::SUB_GdEd(self, instr)?;
                Ok(())
            }
            Opcode::SubEdGd => {
                arith32::SUB_EdGd(self, instr)?;
                Ok(())
            }
            Opcode::SubGwEw => arith16::SUB_GwEw(self, instr),
            Opcode::SubEwGw => arith16::SUB_EwGw(self, instr),
            Opcode::SbbGwEw => arith16::SBB_GwEw(self, instr),
            Opcode::SbbEwGw => arith16::SBB_EwGw(self, instr),
            Opcode::SbbAxiw => arith16::SBB_AX_Iw(self, instr),
            Opcode::SbbEwIw => arith16::SBB_EwIw(self, instr),
            Opcode::SbbEwsIb => arith16::SBB_EwsIb(self, instr),
            Opcode::SbbEdGd => arith32::SBB_EdGd(self, instr),
            Opcode::SbbGdEd => arith32::SBB_GdEd(self, instr),
            Opcode::SbbEaxid => {
                arith32::SBB_EAX_Id(self, instr);
                Ok(())
            }
            Opcode::SbbEdId => arith32::SBB_EdId(self, instr),
            Opcode::SbbEdsIb => arith32::SBB_EdsIb(self, instr),
            Opcode::SubEaxid => {
                arith32::SUB_EAX_Id(self, instr);
                Ok(())
            }
            Opcode::SubAlib => arith8::SUB_AL_Ib(self, instr),
            Opcode::SubAxiw => arith16::SUB_AX_Iw(self, instr),
            Opcode::SubEwIw => arith16::SUB_EwIw(self, instr),
            Opcode::SubEwsIb => arith16::SUB_EwsIb(self, instr),
            Opcode::SubEdsIb | Opcode::SubEdId => {
                arith32::SUB_EdId(self, instr)?;
                Ok(())
            }
            // SUB zero idioms (SUB reg, reg where src==dst -> result is always 0)
            Opcode::SubEwGwZeroIdiom | Opcode::SubGwEwZeroIdiom => {
                self.zero_idiom_gw_r(instr);
                Ok(())
            }
            Opcode::SubEdGdZeroIdiom | Opcode::SubGdEdZeroIdiom => {
                self.zero_idiom_gd_r(instr);
                Ok(())
            }

            // =========================================================================
            // XOR instructions
            // =========================================================================
            Opcode::XorEdGd => {
                self.xor_ed_gd(instr)?;
                Ok(())
            }
            Opcode::XorEdGdZeroIdiom | Opcode::XorGdEdZeroIdiom => {
                self.zero_idiom_gd_r(instr);
                Ok(())
            }
            Opcode::XorGdEd => {
                self.xor_gd_ed(instr)?;
                Ok(())
            }
            Opcode::XorEwGw => {
                self.xor_ew_gw(instr)?;
                Ok(())
            }
            Opcode::XorGwEw => {
                self.xor_gw_ew(instr)?;
                Ok(())
            }
            Opcode::XorEwGwZeroIdiom | Opcode::XorGwEwZeroIdiom => {
                self.zero_idiom_gw_r(instr);
                Ok(())
            }
            Opcode::XorAlib => {
                self.xor_al_ib(instr);
                Ok(())
            }
            Opcode::XorAxiw => {
                self.xor_ax_iw(instr);
                Ok(())
            }
            Opcode::XorEaxid => {
                self.xor_eax_id(instr);
                Ok(())
            }

            // =========================================================================
            // FAR JMP
            // =========================================================================
            Opcode::JmpfAp => {
                tracing::trace!(
                    "DISPATCH JmpfAp: RIP={:#x} CS={:#x}",
                    self.prev_rip,
                    self.cs_selector_value()
                );
                self.jmpf_ap(instr)
            }

            // =========================================================================
            // Flag manipulation instructions
            // =========================================================================
            Opcode::Clc => self.clc(instr),
            Opcode::Stc => self.stc(instr),
            Opcode::Cmc => self.cmc(instr),
            Opcode::Cli => self.cli(instr),
            Opcode::Sti => self.sti(instr),

            // =========================================================================
            // Descriptor table / task register loads
            // =========================================================================
            Opcode::LidtMs => {
                self.lidt_ms(instr)?;
                Ok(())
            }
            Opcode::LgdtMs => {
                self.lgdt_ms(instr)?;
                Ok(())
            }
            Opcode::LldtEw => {
                self.lldt_ew(instr)?;
                Ok(())
            }
            Opcode::LtrEw => {
                self.ltr_ew(instr)?;
                Ok(())
            }
            Opcode::SgdtMs => self.sgdt_ms(instr),
            Opcode::SidtMs => self.sidt_ms(instr),
            Opcode::SldtEw => self.sldt_ew(instr),
            Opcode::StrEw => self.str_ew(instr),
            Opcode::SmswEw => self.smsw_ew(instr),
            Opcode::ArplEwGw => self.arpl_ew_gw(instr),
            Opcode::LarGwEw | Opcode::LarGdEw => self.lar_gv_ew(instr),
            Opcode::LslGwEw | Opcode::LslGdEw => self.lsl_gv_ew(instr),
            Opcode::VerrEw => self.verr_ew(instr),
            Opcode::VerwEw => self.verw_ew(instr),

            // =========================================================================
            // Control Register Read Operations (MOV r32, CRx)
            // =========================================================================
            Opcode::MovRdCr0 => {
                self.mov_rd_cr0(instr)?;
                Ok(())
            }
            Opcode::MovRdCr2 => {
                self.mov_rd_cr2(instr)?;
                Ok(())
            }
            Opcode::MovRdCr3 => {
                self.mov_rd_cr3(instr)?;
                Ok(())
            }
            Opcode::MovRdCr4 => {
                self.mov_rd_cr4(instr)?;
                Ok(())
            }

            // =========================================================================
            // Control Register Write Operations (MOV CRx, r32)
            // =========================================================================
            Opcode::MovCr0rd => {
                self.mov_cr0_rd(instr)?;
                Ok(())
            }
            Opcode::MovCr2rd => {
                self.mov_cr2_rd(instr)?;
                Ok(())
            }
            Opcode::MovCr3rd => {
                self.mov_cr3_rd(instr)?;
                Ok(())
            }
            Opcode::MovCr4rd => {
                self.mov_cr4_rd(instr)?;
                Ok(())
            }

            // Debug Register Operations (0F 21 / 0F 23)
            Opcode::MovRdDd => self.mov_rd_dd(instr),
            Opcode::MovDdRd => self.mov_dd_rd(instr),

            Opcode::LmswEw => {
                self.lmsw_ew(instr)?;
                Ok(())
            }

            Opcode::Cld => self.cld(instr),
            Opcode::Std => self.std_(instr),
            Opcode::Nop => Ok(()), // NOP is architecturally defined as no-op (Bochs proc_ctrl.cc)
            Opcode::Pause => self.pause(instr),
            Opcode::Endbranch32 => self.endbranch32(instr),
            Opcode::Endbranch64 => self.endbranch64(instr),
            // CET shadow-stack control (Bochs cet.cc)
            Opcode::Incsspd => self.incsspd(instr),
            Opcode::Incsspq => self.incsspq(instr),
            Opcode::Rdsspd => self.rdsspd(instr),
            Opcode::Rdsspq => self.rdsspq(instr),
            Opcode::Saveprevssp => self.saveprevssp(instr),
            Opcode::Rstorssp => self.rstorssp(instr),
            Opcode::Wrssd => self.wrssd(instr),
            Opcode::Wrssq => self.wrssq(instr),
            Opcode::Wrussd => self.wrussd(instr),
            Opcode::Wrussq => self.wrussq(instr),
            Opcode::Setssbsy => self.setssbsy(instr),
            Opcode::Clrssbsy => self.clrssbsy(instr),

            // =========================================================================
            // I/O port instructions
            // =========================================================================
            Opcode::InAlib => self.in_al_ib(instr),
            Opcode::InAxib => self.in_ax_ib(instr),
            Opcode::InEaxib => self.in_eax_ib(instr),
            Opcode::OutIbAl => self.out_ib_al(instr),
            Opcode::OutIbAx => self.out_ib_ax(instr),
            Opcode::OutIbEax => self.out_ib_eax(instr),
            Opcode::InAlDx => self.in_al_dx(instr),
            Opcode::InAxDx => self.in_ax_dx(instr),
            Opcode::InEaxDx => self.in_eax_dx(instr),
            Opcode::OutDxAl => self.out_dx_al(instr),
            Opcode::OutDxAx => self.out_dx_ax(instr),
            Opcode::OutDxEax => self.out_dx_eax(instr),

            // INS/OUTS string I/O
            Opcode::RepInsbYbDx => self.insb_dispatch(instr),
            Opcode::RepInswYwDx => self.insw_dispatch(instr),
            Opcode::RepInsdYdDx => self.insd_dispatch(instr),
            Opcode::RepOutsbDxxb => self.outsb_dispatch(instr),
            Opcode::RepOutswDxxw => self.outsw_dispatch(instr),
            Opcode::RepOutsdDxxd => self.outsd_dispatch(instr),

            // =========================================================================
            // Conditional jumps (8-bit displacement, 16-bit mode)
            // =========================================================================
            Opcode::JoJbw => {
                self.jo_jb(instr)?;
                Ok(())
            }
            Opcode::JnoJbw => {
                self.jno_jb(instr)?;
                Ok(())
            }
            Opcode::JbJbw => {
                self.jb_jb(instr)?;
                Ok(())
            }
            Opcode::JnbJbw => {
                self.jnb_jb(instr)?;
                Ok(())
            }
            Opcode::JzJbw => {
                self.jz_jb(instr)?;
                Ok(())
            }
            Opcode::JnzJbw => {
                self.jnz_jb(instr)?;
                Ok(())
            }
            Opcode::JbeJbw => {
                self.jbe_jb(instr)?;
                Ok(())
            }
            Opcode::JnbeJbw => {
                self.jnbe_jb(instr)?;
                Ok(())
            }
            Opcode::JsJbw => {
                self.js_jb(instr)?;
                Ok(())
            }
            Opcode::JnsJbw => {
                self.jns_jb(instr)?;
                Ok(())
            }
            Opcode::JpJbw => {
                self.jp_jb(instr)?;
                Ok(())
            }
            Opcode::JnpJbw => {
                self.jnp_jb(instr)?;
                Ok(())
            }
            Opcode::JlJbw => {
                self.jl_jb(instr)?;
                Ok(())
            }
            Opcode::JnlJbw => {
                self.jnl_jb(instr)?;
                Ok(())
            }
            Opcode::JleJbw => {
                self.jle_jb(instr)?;
                Ok(())
            }
            Opcode::JnleJbw => {
                self.jnle_jb(instr)?;
                Ok(())
            }

            // Conditional jumps (16-bit displacement)
            Opcode::JzJw => {
                self.jz_jw(instr)?;
                Ok(())
            }
            Opcode::JnzJw => {
                self.jnz_jw(instr)?;
                Ok(())
            }

            // =========================================================================
            // JMP instructions
            // =========================================================================
            Opcode::JmpJbw => {
                self.jmp_jb(instr)?;
                Ok(())
            }
            Opcode::JmpJw => {
                self.jmp_jw(instr)?;
                Ok(())
            }
            Opcode::JmpJd => {
                self.jmp_jd(instr)?;
                Ok(())
            }
            Opcode::JmpJbd => {
                self.jmp_jd(instr)?;
                Ok(())
            }
            Opcode::JmpEw => {
                self.jmp_ew(instr)?;
                Ok(())
            }
            Opcode::JmpEd => {
                self.jmp_ed(instr)?;
                Ok(())
            }

            // =========================================================================
            // CALL instructions
            // =========================================================================
            Opcode::CallJw => {
                self.call_jw(instr)?;
                Ok(())
            }
            Opcode::CallJd => {
                self.call_jd(instr)?;
                Ok(())
            }
            Opcode::CallEw => {
                self.call_ew(instr)?;
                Ok(())
            }
            Opcode::CallEd => {
                self.call_ed(instr)?;
                Ok(())
            }

            // =========================================================================
            // RET instructions
            // =========================================================================
            // Bochs gives RET and RET imm16 one handler each width, the
            // immediate-less form running it with Iw zero.
            Opcode::RetOp16 | Opcode::RetOp16Iw => self.ret_near16_iw(instr),
            Opcode::RetOp32 | Opcode::RetOp32Iw => self.ret_near32_iw(instr),

            // =========================================================================
            // LOOP instructions
            // =========================================================================
            Opcode::LoopJbw => {
                self.loop16_jb(instr)?;
                Ok(())
            }
            Opcode::LoopeJbw => {
                self.loope16_jb(instr)?;
                Ok(())
            }
            Opcode::LoopneJbw => {
                self.loopne16_jb(instr)?;
                Ok(())
            }
            Opcode::JcxzJbw => {
                self.jcxz_jb(instr)?;
                Ok(())
            }
            Opcode::JecxzJbd => {
                self.jecxz_jb(instr)?;
                Ok(())
            }

            // =========================================================================
            // Far CALL instructions (32-bit)
            // =========================================================================
            Opcode::CallfOp32Ap => self.call32_ap(instr),
            Opcode::CallfOp32Ep => self.call32_ep(instr),

            // =========================================================================
            // Far JMP instructions (32-bit)
            // =========================================================================
            Opcode::JmpfOp32Ep => self.jmp32_ep(instr),

            // =========================================================================
            // Far RET instructions (32-bit)
            // =========================================================================
            Opcode::RetfOp32 | Opcode::RetfOp32Iw => self.retfar32_iw(instr),

            // =========================================================================
            // Conditional jumps with 32-bit displacement (Jd variants)
            // =========================================================================
            Opcode::JoJd | Opcode::JoJbd => {
                self.jo_jd(instr)?;
                Ok(())
            }
            Opcode::JnoJd | Opcode::JnoJbd => {
                self.jno_jd(instr)?;
                Ok(())
            }
            Opcode::JbJd | Opcode::JbJbd => {
                self.jb_jd(instr)?;
                Ok(())
            }
            Opcode::JnbJd | Opcode::JnbJbd => {
                self.jnb_jd(instr)?;
                Ok(())
            }
            Opcode::JzJd | Opcode::JzJbd => {
                self.jz_jd(instr)?;
                Ok(())
            }
            Opcode::JnzJd | Opcode::JnzJbd => {
                self.jnz_jd(instr)?;
                Ok(())
            }
            Opcode::JbeJd | Opcode::JbeJbd => {
                self.jbe_jd(instr)?;
                Ok(())
            }
            Opcode::JnbeJd | Opcode::JnbeJbd => {
                self.jnbe_jd(instr)?;
                Ok(())
            }
            Opcode::JsJd | Opcode::JsJbd => {
                self.js_jd(instr)?;
                Ok(())
            }
            Opcode::JnsJd | Opcode::JnsJbd => {
                self.jns_jd(instr)?;
                Ok(())
            }
            Opcode::JpJd | Opcode::JpJbd => {
                self.jp_jd(instr)?;
                Ok(())
            }
            Opcode::JnpJd | Opcode::JnpJbd => {
                self.jnp_jd(instr)?;
                Ok(())
            }
            Opcode::JlJd | Opcode::JlJbd => {
                self.jl_jd(instr)?;
                Ok(())
            }
            Opcode::JnlJd | Opcode::JnlJbd => {
                self.jnl_jd(instr)?;
                Ok(())
            }
            Opcode::JleJd | Opcode::JleJbd => {
                self.jle_jd(instr)?;
                Ok(())
            }
            Opcode::JnleJd | Opcode::JnleJbd => {
                self.jnle_jd(instr)?;
                Ok(())
            }

            // LOOP instructions: 32-bit variants
            Opcode::LoopJbd => {
                self.loop32_jb(instr)?;
                Ok(())
            }
            Opcode::LoopeJbd => {
                self.loope32_jb(instr)?;
                Ok(())
            }
            Opcode::LoopneJbd => {
                self.loopne32_jb(instr)?;
                Ok(())
            }

            // =========================================================================
            // Far CALL instructions (16-bit)
            // =========================================================================
            Opcode::CallfOp16Ap => self.call16_ap(instr),
            Opcode::CallfOp16Ep => self.call16_ep(instr),

            // =========================================================================
            // Far JMP instructions (16-bit)
            // =========================================================================
            Opcode::JmpfOp16Ep => self.jmp16_ep(instr),

            // =========================================================================
            // Far RET instructions (16-bit)
            // =========================================================================
            Opcode::RetfOp16 | Opcode::RetfOp16Iw => self.retfar16_iw(instr),

            // =========================================================================
            // Conditional jumps with 16-bit displacement (Jw variants)
            // =========================================================================
            Opcode::JoJw => {
                self.jo_jw(instr)?;
                Ok(())
            }
            Opcode::JnoJw => {
                self.jno_jw(instr)?;
                Ok(())
            }
            Opcode::JbJw => {
                self.jb_jw(instr)?;
                Ok(())
            }
            Opcode::JnbJw => {
                self.jnb_jw(instr)?;
                Ok(())
            }
            Opcode::JbeJw => {
                self.jbe_jw(instr)?;
                Ok(())
            }
            Opcode::JnbeJw => {
                self.jnbe_jw(instr)?;
                Ok(())
            }
            Opcode::JsJw => {
                self.js_jw(instr)?;
                Ok(())
            }
            Opcode::JnsJw => {
                self.jns_jw(instr)?;
                Ok(())
            }
            Opcode::JpJw => {
                self.jp_jw(instr)?;
                Ok(())
            }
            Opcode::JnpJw => {
                self.jnp_jw(instr)?;
                Ok(())
            }
            Opcode::JlJw => {
                self.jl_jw(instr)?;
                Ok(())
            }
            Opcode::JnlJw => {
                self.jnl_jw(instr)?;
                Ok(())
            }
            Opcode::JleJw => {
                self.jle_jw(instr)?;
                Ok(())
            }
            Opcode::JnleJw => {
                self.jnle_jw(instr)?;
                Ok(())
            }

            // =========================================================================
            // CMP instructions
            // =========================================================================
            Opcode::CmpGbEb => {
                self.cmp_gb_eb(instr)?;
                Ok(())
            }
            Opcode::CmpGwEw => {
                self.cmp_gw_ew(instr)?;
                Ok(())
            }
            Opcode::CmpGdEd => {
                arith32::CMP_GdEd(self, instr)?;
                Ok(())
            }
            Opcode::CmpEwGw => arith16::CMP_EwGw(self, instr),
            Opcode::CmpAlib => {
                self.cmp_al_ib(instr);
                Ok(())
            }
            Opcode::CmpEbIb => {
                self.cmp_eb_ib(instr)?;
                Ok(())
            }
            Opcode::CmpEbGb => {
                self.cmp_eb_gb(instr)?;
                Ok(())
            }
            Opcode::CmpAxiw => {
                self.cmp_ax_iw(instr);
                Ok(())
            }
            Opcode::CmpEaxid => {
                self.cmp_eax_id(instr);
                Ok(())
            }
            Opcode::CmpEwIw | Opcode::CmpEwsIb => {
                self.cmp_ew_iw(instr)?;
                Ok(())
            }
            Opcode::CmpEdId | Opcode::CmpEdsIb => {
                arith32::CMP_EdId(self, instr)?;
                Ok(())
            }
            Opcode::CmpEdGd => {
                arith32::CMP_EdGd(self, instr)?;
                Ok(())
            }

            // =========================================================================
            // TEST instructions
            // =========================================================================
            Opcode::TestEwGw => {
                self.test_ew_gw(instr)?;
                Ok(())
            }
            Opcode::TestEdGd => {
                self.test_ed_gd(instr)?;
                Ok(())
            }
            Opcode::TestAlib => {
                self.test_al_ib(instr);
                Ok(())
            }
            Opcode::TestAxiw => {
                self.test_ax_iw(instr);
                Ok(())
            }
            Opcode::TestEaxid => {
                self.test_eax_id(instr);
                Ok(())
            }
            Opcode::TestEwIw | Opcode::TestEwsIb => {
                // TestEwsIb: Bochs ia_opcodes.def — sign-extended imm8 aliases
                // into the same TEST_EwIwR/TEST_EwIwM handlers. Decoder front-end
                // widens the imm8 to imm16 before populating the Instruction.
                self.test_ew_iw(instr)?;
                Ok(())
            }
            Opcode::TestEdId | Opcode::TestEdsIb => {
                // TestEdsIb: Bochs ia_opcodes.def — sign-extended imm8 aliases
                // into the same TEST_EdIdR/TEST_EdIdM handlers.
                self.test_ed_id(instr)?;
                Ok(())
            }

            // =========================================================================
            // AND/OR/NOT instructions
            // =========================================================================
            Opcode::AndGwEw => {
                self.and_gw_ew(instr)?;
                Ok(())
            }
            Opcode::AndEwGw => {
                self.and_ew_gw(instr)?;
                Ok(())
            }
            Opcode::AndGdEd => {
                self.and_gd_ed(instr)?;
                Ok(())
            }
            Opcode::AndEdGd => {
                self.and_ed_gd(instr)?;
                Ok(())
            }
            Opcode::AndAlib => {
                self.and_al_ib(instr);
                Ok(())
            }
            Opcode::AndAxiw => {
                self.and_ax_iw(instr);
                Ok(())
            }
            Opcode::AndEaxid => {
                self.and_eax_id(instr);
                Ok(())
            }
            Opcode::AndEwIw | Opcode::AndEwsIb => {
                self.and_ew_iw(instr)?;
                Ok(())
            }
            Opcode::AndEdId | Opcode::AndEdsIb => {
                self.and_ed_id(instr)?;
                Ok(())
            }

            Opcode::OrGwEw => {
                self.or_gw_ew(instr)?;
                Ok(())
            }
            Opcode::OrEwGw => {
                self.or_ew_gw(instr)?;
                Ok(())
            }
            Opcode::OrGdEd => {
                self.or_gd_ed(instr)?;
                Ok(())
            }
            Opcode::OrEdGd => {
                self.or_ed_gd(instr)?;
                Ok(())
            }
            Opcode::OrAlib => {
                self.or_al_ib(instr);
                Ok(())
            }
            Opcode::OrAxiw => {
                self.or_ax_iw(instr);
                Ok(())
            }
            Opcode::OrEaxid => {
                self.or_eax_id(instr);
                Ok(())
            }
            Opcode::OrEwIw | Opcode::OrEwsIb => {
                self.or_ew_iw(instr)?;
                Ok(())
            }
            Opcode::OrEdId | Opcode::OrEdsIb => {
                self.or_ed_id(instr)?;
                Ok(())
            }
            Opcode::XorEwIw | Opcode::XorEwsIb => {
                self.xor_ew_iw(instr)?;
                Ok(())
            }
            Opcode::XorEdId | Opcode::XorEdsIb => {
                self.xor_ed_id(instr)?;
                Ok(())
            }
            Opcode::NotEw => {
                self.not_ew(instr)?;
                Ok(())
            }
            Opcode::NotEd => {
                self.not_ed(instr)?;
                Ok(())
            }
            Opcode::NegEb => {
                arith8::NEG_Eb(self, instr)?;
                Ok(())
            }
            Opcode::NegEw => {
                arith16::NEG_Ew(self, instr)?;
                Ok(())
            }
            Opcode::NegEd => {
                arith32::NEG_Ed(self, instr)?;
                Ok(())
            }

            // =========================================================================
            // Bit Test instructions (BT, BTS, BTR, BTC)
            // =========================================================================
            Opcode::BtEdIb => {
                self.bt_ed_ib(instr)?;
                Ok(())
            }
            Opcode::BtsEdIb => {
                self.bts_ed_ib(instr)?;
                Ok(())
            }
            Opcode::BtrEdIb => {
                self.btr_ed_ib(instr)?;
                Ok(())
            }
            Opcode::BtcEdIb => {
                self.btc_ed_ib(instr)?;
                Ok(())
            }
            Opcode::BtEdGd => {
                self.bt_ed_gd(instr)?;
                Ok(())
            }
            Opcode::BtsEdGd => {
                self.bts_ed_gd(instr)?;
                Ok(())
            }
            Opcode::BtrEdGd => {
                self.btr_ed_gd(instr)?;
                Ok(())
            }
            Opcode::BtcEdGd => {
                self.btc_ed_gd(instr)?;
                Ok(())
            }
            // 16-bit BT/BTS/BTR/BTC
            Opcode::BtEwIb => self.bt_ew_ib(instr),
            Opcode::BtsEwIb => self.bts_ew_ib(instr),
            Opcode::BtrEwIb => self.btr_ew_ib(instr),
            Opcode::BtcEwIb => self.btc_ew_ib(instr),
            Opcode::BtEwGw => self.bt_ew_gw(instr),
            Opcode::BtsEwGw => self.bts_ew_gw(instr),
            Opcode::BtrEwGw => self.btr_ew_gw(instr),
            Opcode::BtcEwGw => self.btc_ew_gw(instr),

            // =========================================================================
            // Bit Scan instructions (BSF, BSR)
            // =========================================================================
            Opcode::BsfGdEd => self.bsf_gd_ed(instr),
            Opcode::BsrGdEd => self.bsr_gd_ed(instr),
            Opcode::BsfGwEw => self.bsf_gw_ew(instr),
            Opcode::BsrGwEw => self.bsr_gw_ew(instr),
            Opcode::PopcntGdEd => self.popcnt_gd_ed(instr),
            Opcode::PopcntGwEw => self.popcnt_gw_ew(instr),
            Opcode::LzcntGdEd => self.lzcnt_gd_ed(instr),
            Opcode::LzcntGwEw => self.lzcnt_gw_ew(instr),
            Opcode::TzcntGdEd => self.tzcnt_gd_ed(instr),
            Opcode::TzcntGwEw => self.tzcnt_gw_ew(instr),
            Opcode::Crc32GdEb => self.crc32_gd_eb(instr),
            Opcode::Crc32GdEd => self.crc32_gd_ed(instr),
            Opcode::Crc32GdEw => self.crc32_gd_ew(instr),
            Opcode::Crc32GdEq => self.crc32_gd_eq(instr),
            Opcode::MovbeGdMd => self.movbe_gd_md(instr),
            Opcode::MovbeMdGd => self.movbe_md_gd(instr),
            Opcode::MovbeGwMw => self.movbe_gw_mw(instr),
            Opcode::MovbeMwGw => self.movbe_mw_gw(instr),
            Opcode::MovbeGqMq => self.movbe_gq_mq(instr),
            Opcode::MovbeMqGq => self.movbe_mq_gq(instr),

            // =========================================================================
            // Multiplication and Division instructions
            // =========================================================================
            Opcode::MulAleb => self.mul_al_eb(instr),
            Opcode::ImulAleb => self.imul_al_eb(instr),
            Opcode::DivAleb => self.div_al_eb(instr),
            Opcode::IdivAleb => self.idiv_al_eb(instr),
            Opcode::MulAxew => self.mul_ax_ew(instr),
            Opcode::ImulAxew => self.imul_ax_ew(instr),
            Opcode::DivAxew => self.div_ax_ew(instr),
            Opcode::IdivAxew => self.idiv_ax_ew(instr),
            Opcode::MulEaxed => self.mul_eax_ed(instr),
            Opcode::ImulEaxed => self.imul_eax_ed(instr),
            Opcode::ImulGdEdsIb => self.imul_gd_ed_ib(instr),
            Opcode::ImulGdEdId => self.imul_gd_ed_id(instr),
            Opcode::ImulGdEd => self.imul_gd_ed(instr),
            Opcode::ImulGwEw => self.imul_gw_ew(instr),
            Opcode::ImulGwEwIw => self.imul_gw_ew_iw(instr),
            Opcode::ImulGwEwsIb => self.imul_gw_ew_sib(instr),
            Opcode::DivEaxed => self.div_eax_ed(instr),
            Opcode::IdivEaxed => self.idiv_eax_ed(instr),

            // =========================================================================
            // INC/DEC instructions
            // =========================================================================
            Opcode::IncEb => arith8::inc_eb_dispatch(self, instr),
            Opcode::DecEb => arith8::dec_eb_dispatch(self, instr),
            Opcode::IncEw => self.inc_ew(instr),
            Opcode::IncEd => self.inc_ed(instr),
            Opcode::DecEw => self.dec_ew(instr),
            Opcode::DecEd => self.dec_ed(instr),

            // =========================================================================
            // PUSH/POP instructions
            // =========================================================================
            Opcode::PushEw => self.push_ew(instr),
            Opcode::PushEd => self.push_ed(instr),
            Opcode::PushId => {
                self.push_id(instr)?;
                Ok(())
            }
            Opcode::PushSIb32 => {
                self.push_id(instr)?;
                Ok(())
            }
            Opcode::PopEw => self.pop_ew(instr),
            Opcode::PopEd => self.pop_ed(instr),
            Opcode::PopOp32Sw => {
                self.pop32_sw(instr)?;
                Ok(())
            }
            Opcode::EnterOp32IwIb => {
                self.enter32_iw_ib(instr)?;
                Ok(())
            }
            Opcode::LeaveOp32 => {
                self.leave_op32(instr)?;
                Ok(())
            }
            Opcode::PushOp32Sw => {
                self.push_op32_sw(instr)?;
                Ok(())
            }
            Opcode::PushaOp16 => {
                self.pusha16(instr)?;
                Ok(())
            }
            Opcode::PushaOp32 => {
                self.pusha32(instr)?;
                Ok(())
            }
            Opcode::PopaOp16 => {
                self.popa16(instr)?;
                Ok(())
            }
            Opcode::PopaOp32 => {
                self.popa32(instr)?;
                Ok(())
            }
            Opcode::PushfFw => {
                self.pushf_fw(instr)?;
                Ok(())
            }
            Opcode::PopfFw => {
                self.popf_fw(instr)?;
                Ok(())
            }
            Opcode::PushfFd => {
                self.pushf_fd(instr)?;
                Ok(())
            }
            Opcode::PopfFd => {
                self.popf_fd(instr)?;
                Ok(())
            }
            Opcode::EnterOp16IwIb => {
                self.enter16_iw_ib(instr)?;
                Ok(())
            }
            Opcode::LeaveOp16 => {
                self.leave16(instr)?;
                Ok(())
            }

            // =========================================================================
            // String instructions
            // =========================================================================
            Opcode::RepMovsbYbXb => self.movsb_dispatch(instr),
            Opcode::RepMovswYwXw => self.movsw_dispatch(instr),
            Opcode::RepMovsdYdXd => self.movsd_dispatch(instr),
            Opcode::RepStosbYbAl => self.stosb_dispatch(instr),
            Opcode::RepStoswYwAx => self.stosw_dispatch(instr),
            Opcode::RepStosdYdEax => self.stosd_dispatch(instr),
            Opcode::RepLodsbAlxb => self.lodsb_dispatch(instr),
            Opcode::RepLodswAxxw => self.lodsw_dispatch(instr),
            Opcode::RepLodsdEaxxd => self.lodsd_dispatch(instr),
            Opcode::RepScasbAlyb => self.scasb_dispatch(instr),
            Opcode::RepScaswAxyw => self.scasw_dispatch(instr),
            Opcode::RepScasdEaxyd => self.scasd_dispatch(instr),
            Opcode::RepCmpsbXbYb => self.cmpsb_dispatch(instr),
            Opcode::RepCmpswXwYw => self.cmpsw_dispatch(instr),
            Opcode::RepCmpsdXdYd => self.cmpsd_dispatch(instr),

            // =========================================================================
            // Software interrupts
            // =========================================================================
            Opcode::IntIb => self.int_ib(instr),
            Opcode::INT3 => self.int3(instr),
            Opcode::INT1 => self.int1(instr),
            // Bochs ia_opcodes.def BX_IA_INTO → BX_CPU_C::INTO (opcode 0xCE).
            Opcode::Into => self.into_overflow(instr),
            Opcode::IretOp16 => {
                self.iret16(instr)?;
                Ok(())
            }
            Opcode::IretOp32 => {
                self.iret32(instr)?;
                Ok(())
            }

            // =========================================================================
            // BOUND - Check Array Index Against Bounds
            // =========================================================================
            Opcode::BoundGwMa => {
                self.bound_gw_ma(instr)?;
                Ok(())
            }
            Opcode::BoundGdMa => {
                self.bound_gd_ma(instr)?;
                Ok(())
            }

            // =========================================================================
            // 64-bit arithmetic instructions (arith64.rs)
            // =========================================================================
            Opcode::AddEqGq => self.add_eq_gq(instr),
            Opcode::AddGqEq => self.add_gq_eq(instr),
            Opcode::AddEqId => self.add_eq_id(instr),
            Opcode::AddEqsIb => self.add_eqs_ib(instr),
            Opcode::AddRaxid => {
                self.add_rax_id(instr);
                Ok(())
            }
            Opcode::AdcEqGq => self.adc_eq_gq(instr),
            Opcode::AdcGqEq => self.adc_gq_eq(instr),
            Opcode::AdcEqId => self.adc_eq_id(instr),
            Opcode::AdcEqsIb => self.adc_eqs_ib(instr),
            Opcode::AdcRaxid => {
                self.adc_rax_id(instr);
                Ok(())
            }
            Opcode::SubEqGq => self.sub_eq_gq(instr),
            Opcode::SubGqEq | Opcode::SubGqEqZeroIdiom => self.sub_gq_eq(instr),
            Opcode::SubEqId => self.sub_eq_id(instr),
            Opcode::SubEqsIb => self.sub_eqs_ib(instr),
            Opcode::SubRaxid => {
                self.sub_rax_id(instr);
                Ok(())
            }
            Opcode::SbbEqGq => self.sbb_eq_gq(instr),
            Opcode::SbbGqEq => self.sbb_gq_eq(instr),
            Opcode::SbbEqId => self.sbb_eq_id(instr),
            Opcode::SbbEqsIb => self.sbb_eqs_ib(instr),
            Opcode::SbbRaxid => {
                self.sbb_rax_id(instr);
                Ok(())
            }
            Opcode::NegEq => self.neg_eq(instr),
            Opcode::IncEq => self.inc_eq(instr),
            Opcode::DecEq => self.dec_eq(instr),
            Opcode::XaddEqGq => self.xadd_eq_gq(instr),
            Opcode::CmpxchgEqGq => self.cmpxchg_eq_gq(instr),
            Opcode::CMPXCHG16B => self.cmpxchg16b(instr),
            Opcode::Cdqe => {
                self.cdqe(instr);
                Ok(())
            }
            Opcode::Cqo => {
                self.cqo(instr);
                Ok(())
            }

            // =========================================================================
            // 64-bit logical instructions (logical64.rs)
            // =========================================================================
            Opcode::XorEqGq | Opcode::XorEqGqZeroIdiom => self.xor_eq_gq(instr),
            Opcode::XorGqEq | Opcode::XorGqEqZeroIdiom => self.xor_gq_eq(instr),
            Opcode::XorEqId => self.xor_eq_id(instr),
            Opcode::XorEqsIb => self.xor_eq_id(instr),
            Opcode::XorRaxid => {
                self.xor_rax_id(instr);
                Ok(())
            }
            Opcode::OrEqGq => self.or_eq_gq(instr),
            Opcode::OrGqEq => self.or_gq_eq(instr),
            Opcode::OrEqId => self.or_eq_id(instr),
            Opcode::OrEqsIb => self.or_eq_id(instr),
            Opcode::OrRaxid => {
                self.or_rax_id(instr);
                Ok(())
            }
            Opcode::AndEqGq => self.and_eq_gq(instr),
            Opcode::AndGqEq => self.and_gq_eq(instr),
            Opcode::AndEqId => self.and_eq_id(instr),
            Opcode::AndEqsIb => self.and_eq_id(instr),
            Opcode::AndRaxid => {
                self.and_rax_id(instr);
                Ok(())
            }
            Opcode::NotEq => self.not_eq(instr),
            Opcode::TestEqGq => self.test_eq_gq(instr),
            Opcode::TestEqId => self.test_eq_id(instr),
            Opcode::TestEqsIb => self.test_eq_id(instr),
            Opcode::TestRaxid => {
                self.test_rax_id(instr);
                Ok(())
            }
            Opcode::CmpEqGq => self.cmp_eq_gq(instr),
            Opcode::CmpGqEq => self.cmp_gq_eq(instr),
            Opcode::CmpEqId => self.cmp_eq_id(instr),
            Opcode::CmpEqsIb => self.cmp_eqs_ib(instr),
            Opcode::CmpRaxid => {
                self.cmp_rax_id(instr);
                Ok(())
            }
            Opcode::SubEqGqZeroIdiom => {
                // Zero idiom: SUB r64, r64 where dst==src — zero the register
                self.zero_idiom_gq_r(instr);
                Ok(())
            }

            // =========================================================================
            // 64-bit shift/rotate instructions (shift64.rs)
            // =========================================================================
            Opcode::ShlEqI1 => self.shl_eq_1(instr),
            Opcode::ShlEq => self.shl_eq_cl(instr),
            Opcode::ShlEqIb => self.shl_eq_ib(instr),
            Opcode::ShrEqI1 => self.shr_eq_1(instr),
            Opcode::ShrEq => self.shr_eq_cl(instr),
            Opcode::ShrEqIb => self.shr_eq_ib(instr),
            Opcode::SarEqI1 => self.sar_eq_1(instr),
            Opcode::SarEq => self.sar_eq_cl(instr),
            Opcode::SarEqIb => self.sar_eq_ib(instr),
            Opcode::RolEqI1 => self.rol_eq_1(instr),
            Opcode::RolEq => self.rol_eq_cl(instr),
            Opcode::RolEqIb => self.rol_eq_ib(instr),
            Opcode::RorEqI1 => self.ror_eq_1(instr),
            Opcode::RorEq => self.ror_eq_cl(instr),
            Opcode::RorEqIb => self.ror_eq_ib(instr),
            Opcode::RclEqI1 => self.rcl_eq_1(instr),
            Opcode::RclEq => self.rcl_eq_cl(instr),
            Opcode::RclEqIb => self.rcl_eq_ib(instr),
            Opcode::RcrEqI1 => self.rcr_eq_1(instr),
            Opcode::RcrEq => self.rcr_eq_cl(instr),
            Opcode::RcrEqIb => self.rcr_eq_ib(instr),
            Opcode::ShldEqGqIb => self.shld_eq_gq_ib(instr),
            Opcode::ShldEqGq => self.shld_eq_gq_cl(instr),
            Opcode::ShrdEqGqIb => self.shrd_eq_gq_ib(instr),
            Opcode::ShrdEqGq => self.shrd_eq_gq_cl(instr),

            // =========================================================================
            // 64-bit multiply/divide instructions (mult64.rs)
            // =========================================================================
            Opcode::MulRaxeq => self.mul_rax_eq(instr),
            Opcode::ImulRaxeq => self.imul_rax_eq(instr),
            Opcode::DivRaxeq => self.div_rax_eq(instr),
            Opcode::IdivRaxeq => self.idiv_rax_eq(instr),
            Opcode::ImulGqEq => self.imul_gq_eq(instr),
            Opcode::ImulGqEqId => self.imul_gq_eq_id(instr),
            Opcode::ImulGqEqsIb => self.imul_gq_eq_sib(instr),

            // =========================================================================
            // 64-bit data transfer (data_xfer64.rs)
            // =========================================================================
            Opcode::MovEqId => self.mov_eq_id(instr),
            Opcode::XchgEqGq => self.xchg_eq_gq(instr),
            Opcode::XchgRrxRax => {
                self.xchg_rrx_rax(instr);
                Ok(())
            }
            Opcode::MovsxGqEb => self.movsx_gq_eb(instr),
            Opcode::MovsxGqEw => self.movsx_gq_ew(instr),
            Opcode::MovsxdGqEd => self.movsxd_gq_ed(instr),
            Opcode::MovzxGqEb => self.movzx_gq_eb(instr),
            Opcode::MovzxGqEw => self.movzx_gq_ew(instr),
            Opcode::MovRrxiq => {
                self.mov_rrxiq(instr);
                Ok(())
            }

            // =========================================================================
            // 64-bit stack operations (stack64.rs)
            // =========================================================================
            Opcode::PushEq => self.push_eq(instr),
            Opcode::PopEq => self.pop_eq(instr),
            Opcode::PushfFq => self.pushf_fq(instr),
            Opcode::PopfFq => self.popf_fq(instr),
            Opcode::PushOp64Id => self.push_iq(instr),
            Opcode::PushOp64SIb => self.push_op64_sib(instr),
            Opcode::PushOp64Sw => self.push_op64_sw(instr),
            Opcode::PopOp64Sw => self.pop_op64_sw(instr),

            // =========================================================================
            // 64-bit BSWAP
            // =========================================================================
            Opcode::BswapRrx => {
                self.bswap_rqx(instr);
                Ok(())
            }

            // =========================================================================
            // 64-bit control transfer instructions
            // =========================================================================
            Opcode::CallJq => self.call_jq(instr),
            Opcode::CallEq => self.call_eq(instr),
            Opcode::CallfOp64Ep => self.call64_ep(instr),
            Opcode::JmpJq | Opcode::JmpJbq => self.jmp_jq(instr),
            Opcode::JmpEq => self.jmp_eq(instr),
            Opcode::JmpfOp64Ep => self.jmp64_ep(instr),
            // Bochs ia_opcodes.def: RET_Op64 and RETF_Op64 decode with Iw = 0
            // and share the _Iw handlers.
            Opcode::RetOp64 | Opcode::RetOp64Iw => self.retnear64_iw(instr),
            Opcode::RetfOp64 | Opcode::RetfOp64Iw => self.retfar64_iw(instr),
            Opcode::IretOp64 => self.iret64(instr),
            Opcode::EnterOp64IwIb => self.enter64_iw_ib(instr),
            Opcode::LeaveOp64 => self.leave64(instr),
            Opcode::JrcxzJbq => self.jrcxz_jb(instr),
            Opcode::LoopJbq => self.loop64_jb(instr),
            Opcode::LoopeJbq => self.loope64_jb(instr),
            Opcode::LoopneJbq => self.loopne64_jb(instr),

            // =========================================================================
            // Conditional jumps — 64-bit near (Jq) and short (Jbq) variants
            // Jbq uses same handler as Jq: decoder pre-decodes byte displacement
            // =========================================================================
            Opcode::JoJq | Opcode::JoJbq => self.jo_jq(instr),
            Opcode::JnoJq | Opcode::JnoJbq => self.jno_jq(instr),
            Opcode::JbJq | Opcode::JbJbq => self.jb_jq(instr),
            Opcode::JnbJq | Opcode::JnbJbq => self.jnb_jq(instr),
            Opcode::JzJq | Opcode::JzJbq => self.jz_jq(instr),
            Opcode::JnzJq | Opcode::JnzJbq => self.jnz_jq(instr),
            Opcode::JbeJq | Opcode::JbeJbq => self.jbe_jq(instr),
            Opcode::JnbeJq | Opcode::JnbeJbq => self.jnbe_jq(instr),
            Opcode::JsJq | Opcode::JsJbq => self.js_jq(instr),
            Opcode::JnsJq | Opcode::JnsJbq => self.jns_jq(instr),
            Opcode::JpJq | Opcode::JpJbq => self.jp_jq(instr),
            Opcode::JnpJq | Opcode::JnpJbq => self.jnp_jq(instr),
            Opcode::JlJq | Opcode::JlJbq => self.jl_jq(instr),
            Opcode::JnlJq | Opcode::JnlJbq => self.jnl_jq(instr),
            Opcode::JleJq | Opcode::JleJbq => self.jle_jq(instr),
            Opcode::JnleJq | Opcode::JnleJbq => self.jnle_jq(instr),

            // =========================================================================
            // System instructions
            // =========================================================================
            Opcode::Hlt => self.hlt(instr),
            Opcode::Wbinvd => self.wbinvd(instr),
            Opcode::Invd => self.invd(instr),
            // VMX — operation mode, VMCS pointer management, VMREAD/VMWRITE,
            // and the VMLAUNCH/VMRESUME entry path. Bochs cpu/vmx.cc.
            Opcode::VmxonMq => self.vmxon(instr),
            Opcode::Vmxoff => self.vmxoff(instr),
            Opcode::VmclearMq => self.vmclear(instr),
            Opcode::VmptrldMq => self.vmptrld(instr),
            Opcode::VmreadEdGd => self.vmread_ed_gd(instr),
            Opcode::VmreadEqGq => self.vmread_eq_gq(instr),
            Opcode::VmwriteGdEd => self.vmwrite_gd_ed(instr),
            Opcode::VmwriteGqEq => self.vmwrite_gq_eq(instr),
            Opcode::VmptrstMq => self.vmptrst(instr),
            Opcode::Vmlaunch => self.vmlaunch(instr),
            Opcode::Vmresume => self.vmresume(instr),
            Opcode::Vmcall => self.vmcall(instr),
            Opcode::Vmfunc => self.vmfunc(instr),
            Opcode::Invlpg => self.invlpg(instr),
            Opcode::Invpcid => self.invpcid(instr),
            Opcode::Invept => self.invept(instr),
            Opcode::Invvpid => self.invvpid(instr),
            Opcode::Clts => self.clts(instr),

            // =========================================================================
            // LES/LDS/LSS/LFS/LGS - Load Far Pointer
            // =========================================================================
            Opcode::LesGwMp => self.les_gw_mp(instr),
            Opcode::LesGdMp => self.les_gd_mp(instr),
            Opcode::LdsGwMp => self.lds_gw_mp(instr),
            Opcode::LdsGdMp => self.lds_gd_mp(instr),
            Opcode::LssGwMp => self.lss_gw_mp(instr),
            Opcode::LssGdMp => self.lss_gd_mp(instr),
            Opcode::LfsGwMp => self.lfs_gw_mp(instr),
            Opcode::LfsGdMp => self.lfs_gd_mp(instr),
            Opcode::LgsGwMp => self.lgs_gw_mp(instr),
            Opcode::LgsGdMp => self.lgs_gd_mp(instr),
            Opcode::LssGqMp => self.lss_gq_mp(instr),
            Opcode::LfsGqMp => self.lfs_gq_mp(instr),
            Opcode::LgsGqMp => self.lgs_gq_mp(instr),

            Opcode::Cpuid => self.cpuid(instr),
            Opcode::Rdtsc => self.rdtsc(instr),
            Opcode::Rdpmc => self.rdpmc(instr),
            // Bochs ia_opcodes.def sends every MSR form to one of four
            // handlers, which tell the forms apart by opcode.
            Opcode::Rdmsr | Opcode::RdmsrEqId => self.rdmsr(instr),
            Opcode::Wrmsr | Opcode::Wrmsrns | Opcode::WrmsrnsIdEq => self.wrmsr(instr),
            Opcode::UrdmsrEqId | Opcode::UrdmsrEqGq => self.urdmsr(instr),
            Opcode::UwrmsrIdEq | Opcode::UwrmsrGqEq => self.uwrmsr(instr),
            Opcode::Rdmsrlist => self.rdmsrlist(),
            Opcode::Wrmsrlist => self.wrmsrlist(),
            Opcode::Sysenter => self.sysenter(instr),
            Opcode::Sysexit => self.sysexit(instr),
            Opcode::Syscall | Opcode::SyscallLegacy => self.syscall(instr),
            Opcode::Sysret | Opcode::SysretLegacy => self.sysret(instr),
            Opcode::Rsm => self.rsm(instr),
            Opcode::Xgetbv => self.xgetbv(instr),
            Opcode::Xsetbv => self.xsetbv(instr),
            Opcode::Xsave => self.xsave(instr),
            Opcode::Xrstor => self.xrstor(instr),
            Opcode::Xsaveopt => self.xsaveopt(instr),
            Opcode::Xsavec => self.xsavec(instr, false),
            Opcode::Xsaves => self.xsavec(instr, true),
            Opcode::Xrstors => self.xrstor_unified(instr, true),
            Opcode::Monitor | Opcode::Monitorx => self.monitor(instr),
            Opcode::Mwait | Opcode::Mwaitx => self.mwait(instr),
            // WAITPKG: user-mode MONITOR / MWAIT / timed-PAUSE.
            // Bochs mwait.cc. UmonitorEq=64-bit addr, UmonitorEd=32-bit addr;
            // Bochs routes both through UMONITOR_Eq.
            Opcode::UmonitorEq | Opcode::UmonitorEd => self.umonitor(instr),
            Opcode::UmwaitEd => self.umwait(instr),
            Opcode::TpauseEd => self.tpause(instr),
            Opcode::Clac => self.clac(instr),
            Opcode::Stac => self.stac(instr),
            Opcode::Clflush | Opcode::Clflushopt | Opcode::Clwb => self.clflush(instr),
            Opcode::Clzero => self.clzero(instr),
            Opcode::Rdtscp => self.rdtscp(instr),
            Opcode::Swapgs => self.swapgs(instr),

            // FSGSBASE — Read/Write FS/GS base registers (proc_ctrl.rs)
            Opcode::RdfsbaseEd => self.rdfsbase_ed(instr),
            Opcode::RdfsbaseEq => self.rdfsbase_eq(instr),
            Opcode::RdgsbaseEd => self.rdgsbase_ed(instr),
            Opcode::RdgsbaseEq => self.rdgsbase_eq(instr),
            Opcode::WrfsbaseEd => self.wrfsbase_ed(instr),
            Opcode::WrfsbaseEq => self.wrfsbase_eq(instr),
            Opcode::WrgsbaseEd => self.wrgsbase_ed(instr),
            Opcode::WrgsbaseEq => self.wrgsbase_eq(instr),

            // =========================================================================
            // 64-bit CR/DR moves
            // =========================================================================
            Opcode::MovRqCr0 => self.mov_rq_cr0(instr),
            Opcode::MovRqCr2 => self.mov_rq_cr2(instr),
            Opcode::MovRqCr3 => self.mov_rq_cr3(instr),
            Opcode::MovRqCr4 => self.mov_rq_cr4(instr),
            // 64-bit MOV CRn, Rq — proper 64-bit handlers (CR2 is full 64-bit, CR0/CR4 check upper bits)
            Opcode::MovCr0rq => {
                self.mov_cr0_rq(instr)?;
                Ok(())
            }
            Opcode::MovCr2rq => {
                self.mov_cr2_rq(instr)?;
                Ok(())
            }
            Opcode::MovCr3rq => {
                self.mov_cr3_rq(instr)?;
                Ok(())
            }
            Opcode::MovCr4rq => {
                self.mov_cr4_rq(instr)?;
                Ok(())
            }
            Opcode::MovRqDq => self.mov_rq_dq(instr),
            Opcode::MovDqRq => self.mov_dq_rq(instr),

            // =========================================================================
            // 64-bit LGDT/LIDT/SGDT/SIDT
            // =========================================================================
            Opcode::SgdtOp64Ms => self.sgdt_op64_ms(instr),
            Opcode::SidtOp64Ms => self.sidt_op64_ms(instr),
            Opcode::LgdtOp64Ms => self.lgdt_op64_ms(instr),
            Opcode::LidtOp64Ms => self.lidt_op64_ms(instr),

            // =========================================================================
            // 64-bit BT/BTS/BTR/BTC (bit test) + BSF/BSR
            // =========================================================================
            Opcode::BtEqGq => self.bt_eq_gq(instr),
            Opcode::BtsEqGq => self.bts_eq_gq(instr),
            Opcode::BtrEqGq => self.btr_eq_gq(instr),
            Opcode::BtcEqGq => self.btc_eq_gq(instr),
            Opcode::BtEqIb => self.bt_eq_ib(instr),
            Opcode::BtsEqIb => self.bts_eq_ib(instr),
            Opcode::BtrEqIb => self.btr_eq_ib(instr),
            Opcode::BtcEqIb => self.btc_eq_ib(instr),
            Opcode::BsfGqEq => self.bsf_gq_eq(instr),
            Opcode::BsrGqEq => self.bsr_gq_eq(instr),
            Opcode::PopcntGqEq => self.popcnt_gq_eq(instr),
            Opcode::LzcntGqEq => self.lzcnt_gq_eq(instr),
            Opcode::TzcntGqEq => self.tzcnt_gq_eq(instr),

            // =========================================================================
            // 64-bit MOV moffs
            // =========================================================================
            Opcode::MovAloq => self.mov_aloq(instr),
            Opcode::MovOqAl => self.mov_oq_al(instr),
            Opcode::MovAxoq => self.mov_ax_oq(instr),
            Opcode::MovOqAx => self.mov_oq_ax(instr),
            Opcode::MovEaxoq => self.mov_eax_oq(instr),
            Opcode::MovOqEax => self.mov_oq_eax(instr),
            Opcode::MovRaxoq => self.mov_rax_oq(instr),
            Opcode::MovOqRax => self.mov_oq_rax(instr),

            // =========================================================================
            // 64-bit string operations
            // =========================================================================
            Opcode::RepMovsqYqXq => self.movsq_dispatch(instr),
            Opcode::RepStosqYqRax => self.stosq_dispatch(instr),
            Opcode::RepLodsqRaxxq => self.lodsq_dispatch(instr),
            Opcode::RepCmpsqXqYq => self.cmpsq_dispatch(instr),
            Opcode::RepScasqRaxyq => self.scasq_dispatch(instr),

            // =========================================================================
            // Shift/Rotate instructions
            // =========================================================================
            Opcode::ShlEbI1 => {
                self.shl_eb_1(instr)?;
                Ok(())
            }
            Opcode::ShlEb => {
                self.shl_eb_cl(instr)?;
                Ok(())
            }
            Opcode::ShlEbIb => {
                self.shl_eb_ib(instr)?;
                Ok(())
            }
            Opcode::ShlEwI1 => {
                self.shl_ew_1(instr)?;
                Ok(())
            }
            Opcode::ShlEw => {
                self.shl_ew_cl(instr)?;
                Ok(())
            }
            Opcode::ShlEwIb => {
                self.shl_ew_ib(instr)?;
                Ok(())
            }
            Opcode::ShlEdI1 => {
                self.shl_ed_1(instr)?;
                Ok(())
            }
            Opcode::ShlEd => {
                self.shl_ed_cl(instr)?;
                Ok(())
            }
            Opcode::ShlEdIb => {
                self.shl_ed_ib(instr)?;
                Ok(())
            }
            Opcode::ShldEwGwIb => {
                self.shld_ew_gw_ib(instr)?;
                Ok(())
            }
            Opcode::ShldEwGw => {
                self.shld_ew_gw_cl(instr)?;
                Ok(())
            }
            Opcode::ShrdEwGwIb => {
                self.shrd_ew_gw_ib(instr)?;
                Ok(())
            }
            Opcode::ShrdEwGw => {
                self.shrd_ew_gw_cl(instr)?;
                Ok(())
            }
            Opcode::ShldEdGdIb => {
                self.shld_ed_gd_ib(instr)?;
                Ok(())
            }
            Opcode::ShldEdGd => {
                self.shld_ed_gd_cl(instr)?;
                Ok(())
            }
            Opcode::ShrdEdGdIb => {
                self.shrd_ed_gd_ib(instr)?;
                Ok(())
            }
            Opcode::ShrdEdGd => {
                self.shrd_ed_gd_cl(instr)?;
                Ok(())
            }
            Opcode::SarEbIb => {
                self.sar_eb_ib(instr)?;
                Ok(())
            }

            Opcode::ShrEbI1 => {
                self.shr_eb_1(instr)?;
                Ok(())
            }
            Opcode::ShrEb => {
                self.shr_eb_cl(instr)?;
                Ok(())
            }
            Opcode::ShrEbIb => {
                self.shr_eb_ib(instr)?;
                Ok(())
            }
            Opcode::ShrEwI1 => {
                self.shr_ew_1(instr)?;
                Ok(())
            }
            Opcode::ShrEw => {
                self.shr_ew_cl(instr)?;
                Ok(())
            }
            Opcode::ShrEwIb => {
                self.shr_ew_ib(instr)?;
                Ok(())
            }
            Opcode::ShrEdI1 => {
                self.shr_ed_1(instr)?;
                Ok(())
            }
            Opcode::ShrEd => {
                self.shr_ed_cl(instr)?;
                Ok(())
            }
            Opcode::ShrEdIb => {
                self.shr_ed_ib(instr)?;
                Ok(())
            }

            // ROL - Rotate Left
            Opcode::RolEbI1 => {
                self.rol_eb_1(instr)?;
                Ok(())
            }
            Opcode::RolEb => {
                self.rol_eb_cl(instr)?;
                Ok(())
            }
            Opcode::RolEbIb => {
                self.rol_eb_ib(instr)?;
                Ok(())
            }
            Opcode::RolEwI1 => {
                self.rol_ew_1(instr)?;
                Ok(())
            }
            Opcode::RolEw => {
                self.rol_ew_cl(instr)?;
                Ok(())
            }
            Opcode::RolEwIb => {
                self.rol_ew_ib(instr)?;
                Ok(())
            }
            Opcode::RolEdI1 => {
                self.rol_ed_1(instr)?;
                Ok(())
            }
            Opcode::RolEd => {
                self.rol_ed_cl(instr)?;
                Ok(())
            }
            Opcode::RolEdIb => {
                self.rol_ed_ib(instr)?;
                Ok(())
            }
            Opcode::RorEbI1 => {
                self.ror_eb_1(instr)?;
                Ok(())
            }
            Opcode::RorEb => {
                self.ror_eb_cl(instr)?;
                Ok(())
            }
            Opcode::RorEbIb => {
                self.ror_eb_ib(instr)?;
                Ok(())
            }
            Opcode::RorEwI1 => {
                self.ror_ew_1(instr)?;
                Ok(())
            }
            Opcode::RorEw => {
                self.ror_ew_cl(instr)?;
                Ok(())
            }
            Opcode::RorEwIb => {
                self.ror_ew_ib(instr)?;
                Ok(())
            }
            Opcode::RorEdI1 => {
                self.ror_ed_1(instr)?;
                Ok(())
            }
            Opcode::RorEd => {
                self.ror_ed_cl(instr)?;
                Ok(())
            }
            Opcode::RorEdIb => {
                self.ror_ed_ib(instr)?;
                Ok(())
            }

            // =========================================================================
            // RCL - Rotate through Carry Left
            // =========================================================================
            Opcode::RclEbI1 => self.rcl_eb_1(instr),
            Opcode::RclEb => self.rcl_eb_cl(instr),
            Opcode::RclEbIb => self.rcl_eb_ib(instr),
            Opcode::RclEwI1 => self.rcl_ew_1(instr),
            Opcode::RclEw => self.rcl_ew_cl(instr),
            Opcode::RclEwIb => self.rcl_ew_ib(instr),
            Opcode::RclEdI1 => self.rcl_ed_1(instr),
            Opcode::RclEd => self.rcl_ed_cl(instr),
            Opcode::RclEdIb => self.rcl_ed_ib(instr),

            // =========================================================================
            // RCR - Rotate through Carry Right
            // =========================================================================
            Opcode::RcrEbI1 => self.rcr_eb_1(instr),
            Opcode::RcrEb => self.rcr_eb_cl(instr),
            Opcode::RcrEbIb => self.rcr_eb_ib(instr),
            Opcode::RcrEwI1 => self.rcr_ew_1(instr),
            Opcode::RcrEw => self.rcr_ew_cl(instr),
            Opcode::RcrEwIb => self.rcr_ew_ib(instr),
            Opcode::RcrEdI1 => self.rcr_ed_1(instr),
            Opcode::RcrEd => self.rcr_ed_cl(instr),
            Opcode::RcrEdIb => self.rcr_ed_ib(instr),

            Opcode::SarEbI1 => {
                self.sar_eb_1(instr)?;
                Ok(())
            }
            Opcode::SarEb => {
                self.sar_eb_cl(instr)?;
                Ok(())
            }
            Opcode::SarEwI1 => {
                self.sar_ew_1(instr)?;
                Ok(())
            }
            Opcode::SarEw => {
                self.sar_ew_cl(instr)?;
                Ok(())
            }
            Opcode::SarEwIb => {
                self.sar_ew_ib(instr)?;
                Ok(())
            }
            Opcode::SarEdI1 => {
                self.sar_ed_1(instr)?;
                Ok(())
            }
            Opcode::SarEd => {
                self.sar_ed_cl(instr)?;
                Ok(())
            }
            Opcode::SarEdIb => {
                self.sar_ed_ib(instr)?;
                Ok(())
            }

            // =========================================================================
            // Data transfer extensions
            // =========================================================================
            Opcode::LeaGwM => {
                self.lea_gw_m(instr);
                Ok(())
            }
            Opcode::LeaGdM => {
                self.lea_gd_m(instr);
                Ok(())
            }
            Opcode::XchgEbGb => self.xchg_eb_gb_dispatch(instr),
            Opcode::XchgEwGw => self.xchg_ew_gw_dispatch(instr),
            Opcode::XchgEdGd => self.xchg_ed_gd_dispatch(instr),
            Opcode::XchgErxEax => {
                self.xchg_eax_rd(instr);
                Ok(())
            }
            Opcode::XchgRxax => {
                self.xchg_ax_rw(instr);
                Ok(())
            }

            // =========================================================================
            // CMPXCHG — Compare and Exchange
            // =========================================================================
            Opcode::CmpxchgEbGb => crate::cpu::arith8::CMPXCHG_EbGb(self, instr),
            Opcode::CmpxchgEwGw => crate::cpu::arith16::CMPXCHG_EwGw(self, instr),
            Opcode::CmpxchgEdGd => crate::cpu::arith32::CMPXCHG_EdGd(self, instr),
            Opcode::Cmpxchg8b => crate::cpu::arith32::CMPXCHG8B(self, instr),

            // =========================================================================
            // XADD — Exchange and Add
            // =========================================================================
            Opcode::XaddEbGb => crate::cpu::arith8::XADD_EbGb(self, instr),
            Opcode::XaddEwGw => crate::cpu::arith16::XADD_EwGw(self, instr),
            Opcode::XaddEdGd => crate::cpu::arith32::XADD_EdGd(self, instr),

            // =========================================================================
            // BSWAP — Byte Swap
            // =========================================================================
            Opcode::BswapRx => {
                self.bswap_rx(instr);
                Ok(())
            }
            Opcode::BswapErx => {
                self.bswap_erx(instr);
                Ok(())
            }

            // =========================================================================
            // SETcc Eb - Set byte on condition
            // =========================================================================
            Opcode::SetoEb => self.seto_eb(instr),
            Opcode::SetnoEb => self.setno_eb(instr),
            Opcode::SetbEb => self.setb_eb(instr),
            Opcode::SetnbEb => self.setnb_eb(instr),
            Opcode::SetzEb => self.setz_eb(instr),
            Opcode::SetnzEb => self.setnz_eb(instr),
            Opcode::SetbeEb => self.setbe_eb(instr),
            Opcode::SetnbeEb => self.setnbe_eb(instr),
            Opcode::SetsEb => self.sets_eb(instr),
            Opcode::SetnsEb => self.setns_eb(instr),
            Opcode::SetpEb => self.setp_eb(instr),
            Opcode::SetnpEb => self.setnp_eb(instr),
            Opcode::SetlEb => self.setl_eb(instr),
            Opcode::SetnlEb => self.setnl_eb(instr),
            Opcode::SetleEb => self.setle_eb(instr),
            Opcode::SetnleEb => self.setnle_eb(instr),

            Opcode::Cbw => {
                self.cbw(instr);
                Ok(())
            }
            Opcode::MovsxGdEb => {
                self.movsx_gd_eb(instr)?;
                Ok(())
            }
            Opcode::MovsxGdEw => {
                self.movsx_gd_ew(instr)?;
                Ok(())
            }
            Opcode::MovzxGdEb => {
                data_xfer32::MOVZX_GdEb_unified(self, instr)?;
                Ok(())
            }
            Opcode::MovzxGdEw => {
                data_xfer32::MOVZX_GdEw_unified(self, instr)?;
                Ok(())
            }
            Opcode::MovzxGwEb => self.movzx_gw_eb(instr),
            Opcode::MovsxGwEb => self.movsx_gw_eb(instr),
            Opcode::Cwd => {
                self.cwd(instr);
                Ok(())
            }
            Opcode::Cwde => {
                self.cwde(instr);
                Ok(())
            }
            Opcode::Cdq => {
                self.cdq(instr);
                Ok(())
            }
            Opcode::Xlat => self.xlat(instr),
            Opcode::Lahf | Opcode::LahfLm => {
                self.lahf(instr);
                Ok(())
            }
            Opcode::Sahf | Opcode::SahfLm => {
                self.sahf(instr);
                Ok(())
            }
            Opcode::Salc => self.salc(instr),

            // =========================================================================
            // Data transfer (64-bit) instructions
            // =========================================================================
            Opcode::MovOp64GdEd => {
                if instr.mod_c0() {
                    self.mov64_gd_ed_r(instr);
                    Ok(())
                } else {
                    self.mov64_gd_ed_m(instr)
                }
            }
            Opcode::MovOp64EdGd => {
                if instr.mod_c0() {
                    self.mov64_ed_gd_r(instr);
                    Ok(())
                } else {
                    self.mov64_ed_gd_m(instr)
                }
            }
            Opcode::MovEqGq => self.mov_eq_gq(instr),
            Opcode::MovGqEq => self.mov_gq_eq(instr),
            Opcode::LeaGqM => {
                self.lea_gq_m(instr);
                Ok(())
            }

            // =========================================================================
            // CMOVcc (Conditional Move) instructions - 16-bit and 32-bit
            // Unified wrappers handle both register and memory forms per x86 spec:
            // memory operand is always read regardless of condition.
            // =========================================================================
            Opcode::CmovoGwEw => self.cmovo_gw_ew(instr),
            Opcode::CmovnoGwEw => self.cmovno_gw_ew(instr),
            Opcode::CmovbGwEw => self.cmovb_gw_ew(instr),
            Opcode::CmovnbGwEw => self.cmovnb_gw_ew(instr),
            Opcode::CmovzGwEw => self.cmovz_gw_ew(instr),
            Opcode::CmovnzGwEw => self.cmovnz_gw_ew(instr),
            Opcode::CmovbeGwEw => self.cmovbe_gw_ew(instr),
            Opcode::CmovnbeGwEw => self.cmovnbe_gw_ew(instr),
            Opcode::CmovsGwEw => self.cmovs_gw_ew(instr),
            Opcode::CmovnsGwEw => self.cmovns_gw_ew(instr),
            Opcode::CmovpGwEw => self.cmovp_gw_ew(instr),
            Opcode::CmovnpGwEw => self.cmovnp_gw_ew(instr),
            Opcode::CmovlGwEw => self.cmovl_gw_ew(instr),
            Opcode::CmovnlGwEw => self.cmovnl_gw_ew(instr),
            Opcode::CmovleGwEw => self.cmovle_gw_ew(instr),
            Opcode::CmovnleGwEw => self.cmovnle_gw_ew(instr),
            Opcode::CmovoGdEd => self.cmovo_gd_ed(instr),
            Opcode::CmovnoGdEd => self.cmovno_gd_ed(instr),
            Opcode::CmovbGdEd => self.cmovb_gd_ed(instr),
            Opcode::CmovnbGdEd => self.cmovnb_gd_ed(instr),
            Opcode::CmovzGdEd => self.cmovz_gd_ed(instr),
            Opcode::CmovnzGdEd => self.cmovnz_gd_ed(instr),
            Opcode::CmovbeGdEd => self.cmovbe_gd_ed(instr),
            Opcode::CmovnbeGdEd => self.cmovnbe_gd_ed(instr),
            Opcode::CmovsGdEd => self.cmovs_gd_ed(instr),
            Opcode::CmovnsGdEd => self.cmovns_gd_ed(instr),
            Opcode::CmovpGdEd => self.cmovp_gd_ed(instr),
            Opcode::CmovnpGdEd => self.cmovnp_gd_ed(instr),
            Opcode::CmovlGdEd => self.cmovl_gd_ed(instr),
            Opcode::CmovnlGdEd => self.cmovnl_gd_ed(instr),
            Opcode::CmovleGdEd => self.cmovle_gd_ed(instr),
            Opcode::CmovnleGdEd => self.cmovnle_gd_ed(instr),

            // =========================================================================
            // CMOVcc (Conditional Move) instructions - 64-bit (unified: register + memory)
            // =========================================================================
            Opcode::CmovoGqEq => self.cmovo_gq_eq(instr),
            Opcode::CmovnoGqEq => self.cmovno_gq_eq(instr),
            Opcode::CmovbGqEq => self.cmovb_gq_eq(instr),
            Opcode::CmovnbGqEq => self.cmovnb_gq_eq(instr),
            Opcode::CmovzGqEq => self.cmovz_gq_eq(instr),
            Opcode::CmovnzGqEq => self.cmovnz_gq_eq(instr),
            Opcode::CmovbeGqEq => self.cmovbe_gq_eq(instr),
            Opcode::CmovnbeGqEq => self.cmovnbe_gq_eq(instr),
            Opcode::CmovsGqEq => self.cmovs_gq_eq(instr),
            Opcode::CmovnsGqEq => self.cmovns_gq_eq(instr),
            Opcode::CmovpGqEq => self.cmovp_gq_eq(instr),
            Opcode::CmovnpGqEq => self.cmovnp_gq_eq(instr),
            Opcode::CmovlGqEq => self.cmovl_gq_eq(instr),
            Opcode::CmovnlGqEq => self.cmovnl_gq_eq(instr),
            Opcode::CmovleGqEq => self.cmovle_gq_eq(instr),
            Opcode::CmovnleGqEq => self.cmovnle_gq_eq(instr),

            // =========================================================================
            // BCD (Binary Coded Decimal) instructions
            // =========================================================================
            Opcode::Aaa => crate::cpu::bcd::AAA(self, instr),
            Opcode::Aas => crate::cpu::bcd::AAS(self, instr),
            Opcode::Aam => crate::cpu::bcd::AAM(self, instr),
            Opcode::Aad => crate::cpu::bcd::AAD(self, instr),
            Opcode::Daa => crate::cpu::bcd::DAA(self, instr),
            Opcode::Das => crate::cpu::bcd::DAS(self, instr),

            // =========================================================================
            // x87 FPU instructions — Core (fpu.rs)
            // =========================================================================
            Opcode::Fninit => self.fninit(instr),
            Opcode::Fnclex => self.fnclex(instr),
            Opcode::Fnop => self.fnop(instr),
            Opcode::Fplegacy => self.fplegacy(instr),
            Opcode::Fwait => self.fwait(instr),
            // Bochs fpu_emu.cc `FPU_ESC`: an x87 escape with no FPU behind it
            // does nothing once the state gate has let it through.
            Opcode::Fpuesc => Ok(()),
            Opcode::Fldcw => self.fldcw(instr),
            Opcode::Fnstcw => self.fnstcw(instr),
            Opcode::Fnstsw => self.fnstsw(instr),
            Opcode::FnstswAx => self.fnstsw_ax(instr),
            Opcode::Fnstenv => self.fnstenv(instr),
            Opcode::Fldenv => self.fldenv(instr),
            Opcode::Fnsave => self.fnsave(instr),
            Opcode::Frstor => self.frstor(instr),

            // =========================================================================
            // x87 FPU — Load/Store (fpu_load_store.rs)
            // =========================================================================
            Opcode::FldSti => self.fld_sti(instr),
            Opcode::FldSingleReal => self.fld_single_real(instr),
            Opcode::FldDoubleReal => self.fld_double_real(instr),
            Opcode::FldExtendedReal => self.fld_extended_real(instr),
            Opcode::FildWordInteger => self.fild_word_integer(instr),
            Opcode::FildDwordInteger => self.fild_dword_integer(instr),
            Opcode::FildQwordInteger => self.fild_qword_integer(instr),
            Opcode::FbldPackedBcd => self.fbld_packed_bcd(instr),
            Opcode::FstSti | Opcode::FstpSti | Opcode::FstpSpecialSti => self.fst_sti(instr),
            Opcode::FstSingleReal => self.fst_single_real(instr),
            Opcode::FstpSingleReal => self.fstp_single_real(instr),
            Opcode::FstDoubleReal => self.fst_double_real(instr),
            Opcode::FstpDoubleReal => self.fstp_double_real(instr),
            Opcode::FstpExtendedReal => self.fstp_extended_real(instr),
            Opcode::FistWordInteger => self.fist_word_integer(instr),
            Opcode::FistpWordInteger => self.fistp_word_integer(instr),
            Opcode::FistDwordInteger => self.fist_dword_integer(instr),
            Opcode::FistpDwordInteger => self.fistp_dword_integer(instr),
            Opcode::FistpQwordInteger => self.fistp_qword_integer(instr),
            Opcode::FbstpPackedBcd => self.fbstp_packed_bcd(instr),
            Opcode::FisttpMw => self.fisttp16(instr),
            Opcode::FisttpMd => self.fisttp32(instr),
            Opcode::FisttpMq => self.fisttp64(instr),

            // =========================================================================
            // x87 FPU — Arithmetic (fpu_arith.rs)
            // =========================================================================
            Opcode::FaddSt0Stj => self.fadd_st0_stj(instr),
            Opcode::FaddStiSt0 => self.fadd_sti_st0(instr),
            Opcode::FaddpStiSt0 => self.faddp_sti_st0(instr),
            Opcode::FaddSingleReal => self.fadd_single_real(instr),
            Opcode::FaddDoubleReal => self.fadd_double_real(instr),
            Opcode::FiaddWordInteger => self.fiadd_word_integer(instr),
            Opcode::FiaddDwordInteger => self.fiadd_dword_integer(instr),
            Opcode::FmulSt0Stj => self.fmul_st0_stj(instr),
            Opcode::FmulStiSt0 => self.fmul_sti_st0(instr),
            Opcode::FmulpStiSt0 => self.fmulp_sti_st0(instr),
            Opcode::FmulSingleReal => self.fmul_single_real(instr),
            Opcode::FmulDoubleReal => self.fmul_double_real(instr),
            Opcode::FimulWordInteger => self.fimul_word_integer(instr),
            Opcode::FimulDwordInteger => self.fimul_dword_integer(instr),
            Opcode::FsubSt0Stj => self.fsub_st0_stj(instr),
            Opcode::FsubrSt0Stj => self.fsubr_st0_stj(instr),
            Opcode::FsubStiSt0 => self.fsub_sti_st0(instr),
            Opcode::FsubpStiSt0 => self.fsubp_sti_st0(instr),
            Opcode::FsubrStiSt0 => self.fsubr_sti_st0(instr),
            Opcode::FsubrpStiSt0 => self.fsubrp_sti_st0(instr),
            Opcode::FsubSingleReal => self.fsub_single_real(instr),
            Opcode::FsubrSingleReal => self.fsubr_single_real(instr),
            Opcode::FsubDoubleReal => self.fsub_double_real(instr),
            Opcode::FsubrDoubleReal => self.fsubr_double_real(instr),
            Opcode::FisubWordInteger => self.fisub_word_integer(instr),
            Opcode::FisubrWordInteger => self.fisubr_word_integer(instr),
            Opcode::FisubDwordInteger => self.fisub_dword_integer(instr),
            Opcode::FisubrDwordInteger => self.fisubr_dword_integer(instr),
            Opcode::FdivSt0Stj => self.fdiv_st0_stj(instr),
            Opcode::FdivrSt0Stj => self.fdivr_st0_stj(instr),
            Opcode::FdivStiSt0 => self.fdiv_sti_st0(instr),
            Opcode::FdivpStiSt0 => self.fdivp_sti_st0(instr),
            Opcode::FdivrStiSt0 => self.fdivr_sti_st0(instr),
            Opcode::FdivrpStiSt0 => self.fdivrp_sti_st0(instr),
            Opcode::FdivSingleReal => self.fdiv_single_real(instr),
            Opcode::FdivrSingleReal => self.fdivr_single_real(instr),
            Opcode::FdivDoubleReal => self.fdiv_double_real(instr),
            Opcode::FdivrDoubleReal => self.fdivr_double_real(instr),
            Opcode::FidivWordInteger => self.fidiv_word_integer(instr),
            Opcode::FidivrWordInteger => self.fidivr_word_integer(instr),
            Opcode::FidivDwordInteger => self.fidiv_dword_integer(instr),
            Opcode::FidivrDwordInteger => self.fidivr_dword_integer(instr),
            Opcode::Fsqrt => self.fsqrt(instr),
            Opcode::Frndint => self.frndint(instr),

            // =========================================================================
            // x87 FPU — Compare (fpu_compare.rs)
            // =========================================================================
            Opcode::FcomSti => self.fcom_sti(instr),
            Opcode::FcompSti => self.fcomp_sti(instr),
            Opcode::FucomSti => self.fucom_sti(instr),
            Opcode::FucompSti => self.fucomp_sti(instr),
            Opcode::FcomSingleReal => self.fcom_single_real(instr),
            Opcode::FcompSingleReal => self.fcomp_single_real(instr),
            Opcode::FcomDoubleReal => self.fcom_double_real(instr),
            Opcode::FcompDoubleReal => self.fcomp_double_real(instr),
            Opcode::FicomWordInteger => self.ficom_word_integer(instr),
            Opcode::FicompWordInteger => self.ficomp_word_integer(instr),
            Opcode::FicomDwordInteger => self.ficom_dword_integer(instr),
            Opcode::FicompDwordInteger => self.ficomp_dword_integer(instr),
            Opcode::Fcompp | Opcode::Fucompp => self.fcompp(instr),
            Opcode::FcomiSt0Stj => self.fcomi_st0_stj(instr),
            Opcode::FcomipSt0Stj => self.fcomip_st0_stj(instr),
            Opcode::FucomiSt0Stj => self.fucomi_st0_stj(instr),
            Opcode::FucomipSt0Stj => self.fucomip_st0_stj(instr),
            Opcode::Ftst => self.ftst(instr),
            Opcode::Fxam => self.fxam(instr),

            // =========================================================================
            // x87 FPU — Misc (fpu_misc.rs)
            // =========================================================================
            Opcode::FxchSti => self.fxch_sti(instr),
            Opcode::Fchs => self.fchs(instr),
            Opcode::Fabs => self.fabs_(instr),
            Opcode::Fdecstp => self.fdecstp(instr),
            Opcode::Fincstp => self.fincstp(instr),
            Opcode::FfreeSti => self.ffree_sti(instr),
            Opcode::FfreepSti => self.ffreep_sti(instr),

            // =========================================================================
            // x87 FPU — Constants (fpu_const.rs)
            // =========================================================================
            Opcode::FLD1 => self.fld1(instr),
            Opcode::Fldl2t => self.fldl2t(instr),
            Opcode::Fldl2e => self.fldl2e(instr),
            Opcode::Fldpi => self.fldpi(instr),
            Opcode::Fldlg2 => self.fldlg2(instr),
            Opcode::Fldln2 => self.fldln2(instr),
            Opcode::Fldz => self.fldz(instr),

            // =========================================================================
            // x87 FPU — Conditional Move (fpu_cmov.rs)
            // =========================================================================
            Opcode::FcmovbSt0Stj => self.fcmovb_st0_stj(instr),
            Opcode::FcmoveSt0Stj => self.fcmove_st0_stj(instr),
            Opcode::FcmovbeSt0Stj => self.fcmovbe_st0_stj(instr),
            Opcode::FcmovuSt0Stj => self.fcmovu_st0_stj(instr),
            Opcode::FcmovnbSt0Stj => self.fcmovnb_st0_stj(instr),
            Opcode::FcmovneSt0Stj => self.fcmovne_st0_stj(instr),
            Opcode::FcmovnbeSt0Stj => self.fcmovnbe_st0_stj(instr),
            Opcode::FcmovnuSt0Stj => self.fcmovnu_st0_stj(instr),

            // =========================================================================
            // x87 FPU — Transcendentals (fpu_trans.rs)
            // =========================================================================
            Opcode::Fscale => self.fscale(instr),
            Opcode::Fxtract => self.fxtract(instr),
            Opcode::Fprem => self.fprem(instr),
            Opcode::FPREM1 => self.fprem1(instr),
            Opcode::F2XM1 => self.f2xm1(instr),
            Opcode::FYL2X => self.fyl2x(instr),
            Opcode::FYL2XP1 => self.fyl2xp1(instr),
            Opcode::Fptan => self.fptan(instr),
            Opcode::Fpatan => self.fpatan(instr),
            Opcode::Fsin => self.fsin(instr),
            Opcode::Fcos => self.fcos(instr),
            Opcode::Fsincos => self.fsincos(instr),

            // =========================================================================
            // MMX Instructions (mmx.rs)
            // =========================================================================

            // --- Core MMX (Pentium) ---
            Opcode::PunpcklbwPqQd => self.punpcklbw_pq_qd(instr),
            Opcode::PunpcklwdPqQd => self.punpcklwd_pq_qd(instr),
            Opcode::PunpckldqPqQd => self.punpckldq_pq_qd(instr),
            Opcode::PacksswbPqQq => self.packsswb_pq_qq(instr),
            Opcode::PcmpgtbPqQq => self.pcmpgtb_pq_qq(instr),
            Opcode::PcmpgtwPqQq => self.pcmpgtw_pq_qq(instr),
            Opcode::PcmpgtdPqQq => self.pcmpgtd_pq_qq(instr),
            Opcode::PackuswbPqQq => self.packuswb_pq_qq(instr),
            Opcode::PunpckhbwPqQq => self.punpckhbw_pq_qq(instr),
            Opcode::PunpckhwdPqQq => self.punpckhwd_pq_qq(instr),
            Opcode::PunpckhdqPqQq => self.punpckhdq_pq_qq(instr),
            Opcode::PackssdwPqQq => self.packssdw_pq_qq(instr),
            // MOVD Pq, Ed — check mod_c0 for register vs memory form
            Opcode::MovdPqEd => {
                if instr.mod_c0() {
                    self.movd_pq_ed_r(instr)
                } else {
                    self.movd_pq_ed_m(instr)
                }
            }
            // MOVQ Pq, Eq (REX.W + 0F 6E) — 64-bit GPR/mem to MMX
            Opcode::MovqPqEq => {
                if instr.mod_c0() {
                    self.movq_pq_eq_r(instr)
                } else {
                    self.movq_pq_eq_m(instr)
                }
            }
            // MOVQ Pq, Qq — check mod_c0 for register vs memory form
            Opcode::MovqPqQq => {
                if instr.mod_c0() {
                    self.movq_pq_qq_r(instr)
                } else {
                    self.movq_pq_qq_m(instr)
                }
            }
            Opcode::PcmpeqbPqQq => self.pcmpeqb_pq_qq(instr),
            Opcode::PcmpeqwPqQq => self.pcmpeqw_pq_qq(instr),
            Opcode::PcmpeqdPqQq => self.pcmpeqd_pq_qq(instr),
            Opcode::Emms => self.emms(instr),
            Opcode::Vzeroupper => self.vzeroupper(instr),
            Opcode::Vzeroall => self.vzeroall(instr),
            // MOVD Ed, Pq — check mod_c0 for register vs memory form
            Opcode::MovdEdPq => {
                if instr.mod_c0() {
                    self.movd_ed_pq_r(instr)
                } else {
                    self.movd_ed_pq_m(instr)
                }
            }
            // MOVQ Eq, Pq (REX.W + 0F 7E) — MMX to 64-bit GPR/mem
            Opcode::MovqEqPq => {
                if instr.mod_c0() {
                    self.movq_eq_pq_r(instr)
                } else {
                    self.movq_eq_pq_m(instr)
                }
            }
            // MOVQ Qq, Pq — check mod_c0 for register vs memory form
            Opcode::MovqQqPq => {
                if instr.mod_c0() {
                    self.movq_qq_pq_r(instr)
                } else {
                    self.movq_qq_pq_m(instr)
                }
            }
            Opcode::PsrlwPqQq => self.psrlw_pq_qq(instr),
            Opcode::PsrldPqQq => self.psrld_pq_qq(instr),
            Opcode::PsrlqPqQq => self.psrlq_pq_qq(instr),
            Opcode::PmullwPqQq => self.pmullw_pq_qq(instr),
            Opcode::PsubusbPqQq => self.psubusb_pq_qq(instr),
            Opcode::PsubuswPqQq => self.psubusw_pq_qq(instr),
            Opcode::PandPqQq => self.pand_pq_qq(instr),
            Opcode::PaddusbPqQq => self.paddusb_pq_qq(instr),
            Opcode::PadduswPqQq => self.paddusw_pq_qq(instr),
            Opcode::PandnPqQq => self.pandn_pq_qq(instr),
            Opcode::PsrawPqQq => self.psraw_pq_qq(instr),
            Opcode::PsradPqQq => self.psrad_pq_qq(instr),
            Opcode::PmulhwPqQq => self.pmulhw_pq_qq(instr),
            Opcode::PsubsbPqQq => self.psubsb_pq_qq(instr),
            Opcode::PsubswPqQq => self.psubsw_pq_qq(instr),
            Opcode::PorPqQq => self.por_pq_qq(instr),
            Opcode::PaddsbPqQq => self.paddsb_pq_qq(instr),
            Opcode::PaddswPqQq => self.paddsw_pq_qq(instr),
            Opcode::PxorPqQq => self.pxor_pq_qq(instr),
            Opcode::PsllwPqQq => self.psllw_pq_qq(instr),
            Opcode::PslldPqQq => self.pslld_pq_qq(instr),
            Opcode::PsllqPqQq => self.psllq_pq_qq(instr),
            Opcode::PmaddwdPqQq => self.pmaddwd_pq_qq(instr),
            Opcode::PsubbPqQq => self.psubb_pq_qq(instr),
            Opcode::PsubwPqQq => self.psubw_pq_qq(instr),
            Opcode::PsubdPqQq => self.psubd_pq_qq(instr),
            Opcode::PaddbPqQq => self.paddb_pq_qq(instr),
            Opcode::PaddwPqQq => self.paddw_pq_qq(instr),
            Opcode::PadddPqQq => self.paddd_pq_qq(instr),
            // Immediate shifts
            Opcode::PsrlwNqIb => self.psrlw_nq_ib(instr),
            Opcode::PsrawNqIb => self.psraw_nq_ib(instr),
            Opcode::PsllwNqIb => self.psllw_nq_ib(instr),
            Opcode::PsrldNqIb => self.psrld_nq_ib(instr),
            Opcode::PsradNqIb => self.psrad_nq_ib(instr),
            Opcode::PslldNqIb => self.pslld_nq_ib(instr),
            Opcode::PsrlqNqIb => self.psrlq_nq_ib(instr),
            Opcode::PsllqNqIb => self.psllq_nq_ib(instr),

            // --- SSE-era MMX extensions ---
            Opcode::PshufwPqQqIb => self.pshufw_pq_qq_ib(instr),
            Opcode::PinsrwPqEwIb => self.pinsrw_pq_ew_ib(instr),
            Opcode::PextrwGdNqIb => self.pextrw_gd_nq_ib(instr),
            Opcode::PmovmskbGdNq => self.pmovmskb_gd_nq(instr),
            Opcode::PminubPqQq => self.pminub_pq_qq(instr),
            Opcode::PmaxubPqQq => self.pmaxub_pq_qq(instr),
            Opcode::PavgbPqQq => self.pavgb_pq_qq(instr),
            Opcode::PavgwPqQq => self.pavgw_pq_qq(instr),
            Opcode::PmulhuwPqQq => self.pmulhuw_pq_qq(instr),
            Opcode::MovntqMqPq => self.movntq_mq_pq(instr),
            Opcode::PminswPqQq => self.pminsw_pq_qq(instr),
            Opcode::PmaxswPqQq => self.pmaxsw_pq_qq(instr),
            Opcode::PsadbwPqQq => self.psadbw_pq_qq(instr),
            Opcode::MaskmovqPqNq => self.maskmovq_pq_nq(instr),

            // --- SSE2-era MMX extensions ---
            Opcode::PaddqPqQq => self.paddq_pq_qq(instr),
            Opcode::PsubqPqQq => self.psubq_pq_qq(instr),
            Opcode::PmuludqPqQq => self.pmuludq_pq_qq(instr),

            // --- SSSE3 MMX extensions ---
            Opcode::PshufbPqQq => self.pshufb_pq_qq(instr),
            Opcode::PhaddwPqQq => self.phaddw_pq_qq(instr),
            Opcode::PhadddPqQq => self.phaddd_pq_qq(instr),
            Opcode::PhaddswPqQq => self.phaddsw_pq_qq(instr),
            Opcode::PmaddubswPqQq => self.pmaddubsw_pq_qq(instr),
            Opcode::PhsubwPqQq => self.phsubw_pq_qq(instr),
            Opcode::PhsubdPqQq => self.phsubd_pq_qq(instr),
            Opcode::PhsubswPqQq => self.phsubsw_pq_qq(instr),
            Opcode::PsignbPqQq => self.psignb_pq_qq(instr),
            Opcode::PsignwPqQq => self.psignw_pq_qq(instr),
            Opcode::PsigndPqQq => self.psignd_pq_qq(instr),
            Opcode::PmulhrswPqQq => self.pmulhrsw_pq_qq(instr),
            Opcode::PabsbPqQq => self.pabsb_pq_qq(instr),
            Opcode::PabswPqQq => self.pabsw_pq_qq(instr),
            Opcode::PabsdPqQq => self.pabsd_pq_qq(instr),
            Opcode::PalignrPqQqIb => self.palignr_pq_qq_ib(instr),

            // =========================================================================
            // SSE/SSE2 Infrastructure (proc_ctrl.rs, xmm.rs)
            // =========================================================================
            Opcode::Fxsave => self.fxsave(instr),
            Opcode::Fxrstor => self.fxrstor(instr),
            Opcode::Ldmxcsr => self.ldmxcsr(instr),
            Opcode::Stmxcsr => self.stmxcsr(instr),

            // Prefetch hints — NOPs in emulation, but fire instrumentation
            Opcode::PrefetchMb
            | Opcode::PrefetchwMb
            | Opcode::Prefetcht0Mb
            | Opcode::Prefetcht1Mb
            | Opcode::Prefetcht2Mb
            | Opcode::PrefetchntaMb => {
                if self.instrumentation.active.has_cache() {
                    use super::instrumentation::PrefetchHint;
                    let hint = match instr.get_ia_opcode() {
                        Opcode::PrefetchntaMb => PrefetchHint::Nta,
                        Opcode::Prefetcht0Mb => PrefetchHint::T0,
                        Opcode::Prefetcht1Mb => PrefetchHint::T1,
                        Opcode::Prefetcht2Mb => PrefetchHint::T2,
                        _ => PrefetchHint::Nta, // PrefetchMb, PrefetchwMb
                    };
                    let offset = self.resolve_addr(instr);
                    let ev = super::instrumentation::PrefetchEvent {
                        what: hint,
                        seg: instr.segment_reg(),
                        offset,
                    };
                    self.instrumentation.fire_prefetch_hint(&ev);
                }
                Ok(())
            }
            // Memory fences — NOPs in emulation
            Opcode::Lfence | Opcode::Sfence | Opcode::Mfence => Ok(()),

            // =========================================================================
            // SSE/SSE2 Data Movement (sse_move.rs)
            // =========================================================================

            // MOVUPS load — legacy SSE (preserves upper YMM)
            Opcode::MovupsVpsWps => self.movdqu_load_sse(instr),
            // MOVUPS store — legacy SSE
            Opcode::MovupsWpsVps => {
                if instr.mod_c0() {
                    self.movdqu_load_sse(instr) // reg-to-reg
                } else {
                    self.vmovdqu_store(instr)
                }
            }
            // MOVUPD load — legacy SSE (preserves upper YMM)
            Opcode::MovupdVpdWpd => self.movdqu_load_sse(instr),
            // MOVUPD store — legacy SSE
            Opcode::MovupdWpdVpd => {
                if instr.mod_c0() {
                    self.movdqu_load_sse(instr) // reg-to-reg
                } else {
                    self.vmovdqu_store(instr)
                }
            }
            // MOVAPS load — legacy SSE (preserves upper YMM)
            Opcode::MovapsVpsWps => self.movdqa_load_sse(instr),
            // MOVAPS store — legacy SSE
            Opcode::MovapsWpsVps => self.movdqa_store_sse(instr),
            // MOVAPD load — legacy SSE (preserves upper YMM)
            Opcode::MovapdVpdWpd => self.movdqa_load_sse(instr),
            // MOVAPD store — legacy SSE
            Opcode::MovapdWpdVpd => self.movdqa_store_sse(instr),
            // MOVDQA load — legacy SSE (preserves upper YMM)
            Opcode::MovdqaVdqWdq => self.movdqa_load_sse(instr),
            // MOVDQA store — legacy SSE
            Opcode::MovdqaWdqVdq => self.movdqa_store_sse(instr),
            // MOVDQU load — legacy SSE (preserves upper YMM)
            Opcode::MovdquVdqWdq => self.movdqu_load_sse(instr),
            // MOVDQU store — legacy SSE
            Opcode::MovdquWdqVdq => {
                if instr.mod_c0() {
                    self.movdqu_load_sse(instr) // reg-to-reg same as load
                } else {
                    self.vmovdqu_store(instr)
                }
            }

            // MOVSS (scalar single) — different R vs M semantics
            Opcode::MovssVssWss => {
                if instr.mod_c0() {
                    self.movss_vss_wss_r(instr)
                } else {
                    self.movss_vss_wss_m(instr)
                }
            }
            Opcode::MovssWssVss => {
                if instr.mod_c0() {
                    self.movss_wss_vss_r(instr)
                } else {
                    self.movss_wss_vss_m(instr)
                }
            }
            // MOVSD (scalar double) — different R vs M semantics
            Opcode::MovsdVsdWsd => {
                if instr.mod_c0() {
                    self.movsd_vsd_wsd_r(instr)
                } else {
                    self.movsd_vsd_wsd_m(instr)
                }
            }
            Opcode::MovsdWsdVsd => {
                if instr.mod_c0() {
                    self.movsd_wsd_vsd_r(instr)
                } else {
                    self.movsd_wsd_vsd_m(instr)
                }
            }

            // MOVLPS/MOVHLPS — 0F 12 (memory=MOVLPS, register=MOVHLPS)
            Opcode::MovlpsVpsMq => self.movlps_vps_mq(instr),
            Opcode::MovhlpsVpsWps => self.movhlps_vps_wps(instr),
            Opcode::MovlpsMqVps => self.movlps_mq_vps(instr),
            // MOVHPS/MOVLHPS — 0F 16 (memory=MOVHPS, register=MOVLHPS)
            Opcode::MovhpsVpsMq => self.movhps_vps_mq(instr),
            Opcode::MovlhpsVpsWps => self.movlhps_vps_wps(instr),
            Opcode::MovhpsMqVps => self.movhps_mq_vps(instr),

            // MOVLPD/MOVHPD (memory only)
            Opcode::MovlpdVsdMq => self.movlpd_vpd_mq(instr),
            Opcode::MovlpdMqVsd => self.movlps_mq_vps(instr),
            Opcode::MovhpdVsdMq => self.movhpd_vpd_mq(instr),
            Opcode::MovhpdMqVsd => self.movhps_mq_vps(instr),

            // Non-temporal stores (memory only)
            Opcode::MovntpsMpsVps => self.movntps_mps_vps(instr),
            Opcode::MovntpdMpdVpd => self.movntpd_mpd_vpd(instr),
            Opcode::MovntdqMdqVdq => self.movntdq_mdq_vdq(instr),
            // SSE4A (AMD). The scalar non-temporal stores are Bochs's MOVSS
            // and MOVSD stores; the decoder admits their memory forms alone.
            Opcode::MovntssMssVss => self.movss_wss_vss_m(instr),
            Opcode::MovntsdMsdVsd => self.movsd_wsd_vsd_m(instr),
            Opcode::ExtrqUdqIbIb => self.extrq_udq_ib_ib(instr),
            Opcode::ExtrqVdqUq => self.extrq_vdq_uq(instr),
            Opcode::InsertqVdqUqIbIb => self.insertq_vdq_uq_ib_ib(instr),
            Opcode::InsertqVdqUdq => self.insertq_vdq_udq(instr),
            Opcode::MovntiOp32MdGd => self.movnti_md_gd(instr),
            Opcode::MovntiOp64MdGd => self.movnti_op64_md_gd(instr),
            Opcode::MovntiMqGq => self.movnti_mq_gq(instr),

            // Extract sign bits to GPR (register only)
            Opcode::MovmskpsGdUps => self.movmskps_gd_ups(instr),
            Opcode::MovmskpdGdUpd => self.movmskpd_gd_upd(instr),

            // MOVD (GPR ↔ XMM)
            Opcode::MovdVdqEd => {
                if instr.mod_c0() {
                    self.movd_vdq_ed_r(instr)
                } else {
                    self.movd_vdq_ed_m(instr)
                }
            }
            Opcode::MovdEdVd => {
                if instr.mod_c0() {
                    self.movd_ed_vdq_r(instr)
                } else {
                    self.movd_ed_vdq_m(instr)
                }
            }
            // MOVQ (XMM ↔ XMM/mem)
            Opcode::MovqVqWq => {
                if instr.mod_c0() {
                    self.movq_vq_wq_r(instr)
                } else {
                    self.movq_vq_wq_m(instr)
                }
            }
            Opcode::MovqWqVq => {
                if instr.mod_c0() {
                    self.movq_wq_vq_r(instr)
                } else {
                    self.movq_wq_vq_m(instr)
                }
            }

            // MMX ↔ SSE transfer
            Opcode::Movdq2qPqUdq => self.movdq2q_pq_udq(instr),
            Opcode::Movq2dqVdqQq => self.movq2dq_vdq_qq(instr),

            // MOVQ xmm ↔ r/m64 (66 REX.W 0F 6E / 66 REX.W 0F 7E)
            Opcode::MovqVdqEq => self.movq_vdq_eq(instr),
            Opcode::MovqEqVq => self.movq_eq_vq(instr),

            // SSE3 duplicate moves
            Opcode::MovddupVpdWq => {
                if instr.mod_c0() {
                    self.movddup_vpd_wq_r(instr)
                } else {
                    self.movddup_vpd_wq_m(instr)
                }
            }
            Opcode::MovsldupVpsWps => {
                if instr.mod_c0() {
                    self.movsldup_vps_wps_r(instr)
                } else {
                    self.movsldup_vps_wps_m(instr)
                }
            }
            Opcode::MovshdupVpsWps => {
                if instr.mod_c0() {
                    self.movshdup_vps_wps_r(instr)
                } else {
                    self.movshdup_vps_wps_m(instr)
                }
            }

            // =========================================================================
            // SSE/SSE2 Floating-Point Arithmetic (sse_pfp.rs)
            // =========================================================================
            Opcode::AddpsVpsWps => self.addps_vps_wps(instr),
            Opcode::AddpdVpdWpd => self.addpd_vpd_wpd(instr),
            Opcode::AddssVssWss => self.addss_vss_wss(instr),
            Opcode::AddsdVsdWsd => self.addsd_vsd_wsd(instr),
            Opcode::SubpsVpsWps => self.subps_vps_wps(instr),
            Opcode::SubpdVpdWpd => self.subpd_vpd_wpd(instr),
            Opcode::SubssVssWss => self.subss_vss_wss(instr),
            Opcode::SubsdVsdWsd => self.subsd_vsd_wsd(instr),
            Opcode::MulpsVpsWps => self.mulps_vps_wps(instr),
            Opcode::MulpdVpdWpd => self.mulpd_vpd_wpd(instr),
            Opcode::MulssVssWss => self.mulss_vss_wss(instr),
            Opcode::MulsdVsdWsd => self.mulsd_vsd_wsd(instr),
            Opcode::DivpsVpsWps => self.divps_vps_wps(instr),
            Opcode::DivpdVpdWpd => self.divpd_vpd_wpd(instr),
            Opcode::DivssVssWss => self.divss_vss_wss(instr),
            Opcode::DivsdVsdWsd => self.divsd_vsd_wsd(instr),
            Opcode::SqrtpsVpsWps => self.sqrtps_vps_wps(instr),
            Opcode::SqrtpdVpdWpd => self.sqrtpd_vpd_wpd(instr),
            Opcode::SqrtssVssWss => self.sqrtss_vss_wss(instr),
            Opcode::SqrtsdVsdWsd => self.sqrtsd_vsd_wsd(instr),
            Opcode::MinpsVpsWps => self.minps_vps_wps(instr),
            Opcode::MinpdVpdWpd => self.minpd_vpd_wpd(instr),
            Opcode::MinssVssWss => self.minss_vss_wss(instr),
            Opcode::MinsdVsdWsd => self.minsd_vsd_wsd(instr),
            Opcode::MaxpsVpsWps => self.maxps_vps_wps(instr),
            Opcode::MaxpdVpdWpd => self.maxpd_vpd_wpd(instr),
            Opcode::MaxssVssWss => self.maxss_vss_wss(instr),
            Opcode::MaxsdVsdWsd => self.maxsd_vsd_wsd(instr),
            Opcode::RoundpsVpsWpsIb => self.roundps_vps_wps_ib(instr),
            Opcode::RoundpdVpdWpdIb => self.roundpd_vpd_wpd_ib(instr),
            Opcode::RoundssVssWssIb => self.roundss_vss_wss_ib(instr),
            Opcode::RoundsdVsdWsdIb => self.roundsd_vsd_wsd_ib(instr),

            // SSE/SSE2 Reciprocal & Reciprocal Square Root (sse_rcp.rs)
            Opcode::RcppsVpsWps => self.rcpps_vps_wps(instr),
            Opcode::RcpssVssWss => self.rcpss_vss_wss(instr),
            Opcode::RsqrtpsVpsWps => self.rsqrtps_vps_wps(instr),
            Opcode::RsqrtssVssWss => self.rsqrtss_vss_wss(instr),

            // SSE/SSE2 Floating-Point Bitwise (sse_pfp.rs)
            Opcode::AndpsVpsWps => self.andps_vps_wps(instr),
            Opcode::AndpdVpdWpd => self.andpd_vpd_wpd(instr),
            Opcode::AndnpsVpsWps => self.andnps_vps_wps(instr),
            Opcode::AndnpdVpdWpd => self.andnpd_vpd_wpd(instr),
            Opcode::OrpsVpsWps => self.orps_vps_wps(instr),
            Opcode::OrpdVpdWpd => self.orpd_vpd_wpd(instr),
            Opcode::XorpsVpsWps => self.xorps_vps_wps(instr),
            Opcode::XorpdVpdWpd => self.xorpd_vpd_wpd(instr),

            // SSE/SSE2 Floating-Point Compare (sse_pfp.rs)
            Opcode::CmppsVpsWpsIb => self.cmpps_vps_wps_ib(instr),
            Opcode::CmppdVpdWpdIb => self.cmppd_vpd_wpd_ib(instr),
            Opcode::CmpssVssWssIb => self.cmpss_vss_wss_ib(instr),
            Opcode::CmpsdVsdWsdIb => self.cmpsd_vsd_wsd_ib(instr),
            Opcode::ComissVssWss => self.comiss_vss_wss(instr),
            Opcode::ComisdVsdWsd => self.comisd_vsd_wsd(instr),
            Opcode::UcomissVssWss => self.ucomiss_vss_wss(instr),
            Opcode::UcomisdVsdWsd => self.ucomisd_vsd_wsd(instr),

            // SSE/SSE2 Floating-Point Conversion (sse_pfp.rs)
            Opcode::Cvtsi2ssVssEd => self.cvtsi2ss_vss_ed(instr),
            Opcode::Cvtsi2sdVsdEd => self.cvtsi2sd_vsd_ed(instr),
            Opcode::Cvtss2siGdWss => self.cvtss2si_gd_wss(instr),
            Opcode::Cvtsd2siGdWsd => self.cvtsd2si_gd_wsd(instr),
            Opcode::Cvttss2siGdWss => self.cvttss2si_gd_wss(instr),
            Opcode::Cvttsd2siGdWsd => self.cvttsd2si_gd_wsd(instr),
            // 64-bit integer ↔ float conversions (REX.W forms)
            Opcode::Cvtsi2ssVssEq => self.cvtsi2ss_vss_eq(instr),
            Opcode::Cvtsi2sdVsdEq => self.cvtsi2sd_vsd_eq(instr),
            Opcode::Cvttss2siGqWss => self.cvttss2si_gq_wss(instr),
            Opcode::Cvttsd2siGqWsd => self.cvttsd2si_gq_wsd(instr),
            Opcode::Cvtss2siGqWss => self.cvtss2si_gq_wss(instr),
            Opcode::Cvtsd2siGqWsd => self.cvtsd2si_gq_wsd(instr),
            Opcode::Cvtps2pdVpdWps => self.cvtps2pd_vpd_wps(instr),
            Opcode::Cvtpd2psVpsWpd => self.cvtpd2ps_vps_wpd(instr),
            Opcode::Cvtss2sdVsdWss => self.cvtss2sd_vsd_wss(instr),
            Opcode::Cvtsd2ssVssWsd => self.cvtsd2ss_vss_wsd(instr),
            Opcode::Cvtpi2psVpsQq => self.cvtpi2ps_vps_qq(instr),
            Opcode::Cvtpi2pdVpdQq => self.cvtpi2pd_vpd_qq(instr),
            Opcode::Cvttps2piPqWps => self.cvttps2pi_pq_wps(instr),
            Opcode::Cvttpd2piPqWpd => self.cvttpd2pi_pq_wpd(instr),
            Opcode::Cvtps2piPqWps => self.cvtps2pi_pq_wps(instr),
            Opcode::Cvtpd2piPqWpd => self.cvtpd2pi_pq_wpd(instr),
            Opcode::Cvtdq2psVpsWdq => self.cvtdq2ps_vps_wdq(instr),
            Opcode::Cvtps2dqVdqWps => self.cvtps2dq_vdq_wps(instr),
            Opcode::Cvttps2dqVdqWps => self.cvttps2dq_vdq_wps(instr),
            Opcode::Cvtdq2pdVpdWq => self.cvtdq2pd_vpd_wq(instr),
            Opcode::Cvtpd2dqVqWpd => self.cvtpd2dq_vq_wpd(instr),
            Opcode::Cvttpd2dqVqWpd => self.cvttpd2dq_vq_wpd(instr),

            // SSE/SSE2 Floating-Point Shuffle/Unpack (sse_pfp.rs)
            Opcode::ShufpsVpsWpsIb => self.shufps_vps_wps_ib(instr),
            Opcode::ShufpdVpdWpdIb => self.shufpd_vpd_wpd_ib(instr),
            Opcode::UnpcklpsVpsWdq => self.unpcklps_vps_wps(instr),
            Opcode::UnpckhpsVpsWdq => self.unpckhps_vps_wps(instr),
            Opcode::UnpcklpdVpdWdq => self.unpcklpd_vpd_wpd(instr),
            Opcode::UnpckhpdVpdWdq => self.unpckhpd_vpd_wpd(instr),

            // SSE3 Horizontal Add/Subtract (sse_pfp.rs)
            Opcode::HaddpsVpsWps => self.haddps_vps_wps(instr),
            Opcode::HaddpdVpdWpd => self.haddpd_vpd_wpd(instr),
            Opcode::HsubpsVpsWps => self.hsubps_vps_wps(instr),
            Opcode::HsubpdVpdWpd => self.hsubpd_vpd_wpd(instr),

            // SSE3 Add/Subtract (sse_pfp.rs)
            Opcode::AddsubpsVpsWps => self.addsubps_vps_wps(instr),
            Opcode::AddsubpdVpdWpd => self.addsubpd_vpd_wpd(instr),

            // SSE4.1 Dot Products (sse_pfp.rs)
            Opcode::DppsVpsWpsIb => self.dpps_vps_wps_ib(instr),
            Opcode::DppdVpdWpdIb => self.dppd_vpd_wpd_ib(instr),

            // =========================================================================
            // SSE2 Packed Integer (sse.rs)
            // =========================================================================

            // Arithmetic
            Opcode::PaddbVdqWdq => self.paddb_vdq_wdq(instr),
            Opcode::PaddwVdqWdq => self.paddw_vdq_wdq(instr),
            Opcode::PadddVdqWdq => self.paddd_vdq_wdq(instr),
            Opcode::PaddqVdqWdq => self.paddq_vdq_wdq(instr),
            Opcode::PsubbVdqWdq => self.psubb_vdq_wdq(instr),
            Opcode::PsubwVdqWdq => self.psubw_vdq_wdq(instr),
            Opcode::PsubdVdqWdq => self.psubd_vdq_wdq(instr),
            Opcode::PsubqVdqWdq => self.psubq_vdq_wdq(instr),
            Opcode::PaddsbVdqWdq => self.paddsb_vdq_wdq(instr),
            Opcode::PaddswVdqWdq => self.paddsw_vdq_wdq(instr),
            Opcode::PaddusbVdqWdq => self.paddusb_vdq_wdq(instr),
            Opcode::PadduswVdqWdq => self.paddusw_vdq_wdq(instr),
            Opcode::PsubsbVdqWdq => self.psubsb_vdq_wdq(instr),
            Opcode::PsubswVdqWdq => self.psubsw_vdq_wdq(instr),
            Opcode::PsubusbVdqWdq => self.psubusb_vdq_wdq(instr),
            Opcode::PsubuswVdqWdq => self.psubusw_vdq_wdq(instr),
            Opcode::PmullwVdqWdq => self.pmullw_vdq_wdq(instr),
            Opcode::PmulhwVdqWdq => self.pmulhw_vdq_wdq(instr),
            Opcode::PmulhuwVdqWdq => self.pmulhuw_vdq_wdq(instr),
            Opcode::PmuludqVdqWdq => self.pmuludq_vdq_wdq(instr),
            Opcode::PmulhrswVdqWdq => self.pmulhrsw_vdq_wdq(instr),
            Opcode::PmaddwdVdqWdq => self.pmaddwd_vdq_wdq(instr),

            // Compare
            Opcode::PcmpeqbVdqWdq => self.pcmpeqb_vdq_wdq(instr),
            Opcode::PcmpeqwVdqWdq => self.pcmpeqw_vdq_wdq(instr),
            Opcode::PcmpeqdVdqWdq => self.pcmpeqd_vdq_wdq(instr),
            Opcode::PcmpgtbVdqWdq => self.pcmpgtb_vdq_wdq(instr),
            Opcode::PcmpgtwVdqWdq => self.pcmpgtw_vdq_wdq(instr),
            Opcode::PcmpgtdVdqWdq => self.pcmpgtd_vdq_wdq(instr),

            // Logical
            Opcode::PandVdqWdq => self.pand_vdq_wdq(instr),
            Opcode::PandnVdqWdq => self.pandn_vdq_wdq(instr),
            Opcode::PorVdqWdq => self.por_vdq_wdq(instr),
            Opcode::PxorVdqWdq => self.pxor_vdq_wdq(instr),

            // Shift by XMM register
            Opcode::PsrlwVdqWdq => self.psrlw_vdq_wdq(instr),
            Opcode::PsrldVdqWdq => self.psrld_vdq_wdq(instr),
            Opcode::PsrlqVdqWdq => self.psrlq_vdq_wdq(instr),
            Opcode::PsrawVdqWdq => self.psraw_vdq_wdq(instr),
            Opcode::PsradVdqWdq => self.psrad_vdq_wdq(instr),
            Opcode::PsllwVdqWdq => self.psllw_vdq_wdq(instr),
            Opcode::PslldVdqWdq => self.pslld_vdq_wdq(instr),
            Opcode::PsllqVdqWdq => self.psllq_vdq_wdq(instr),

            // Shift by immediate
            Opcode::PsrlwUdqIb => self.psrlw_udq_ib(instr),
            Opcode::PsrldUdqIb => self.psrld_udq_ib(instr),
            Opcode::PsrlqUdqIb => self.psrlq_udq_ib(instr),
            Opcode::PsrawUdqIb => self.psraw_udq_ib(instr),
            Opcode::PsradUdqIb => self.psrad_udq_ib(instr),
            Opcode::PsllwUdqIb => self.psllw_udq_ib(instr),
            Opcode::PslldUdqIb => self.pslld_udq_ib(instr),
            Opcode::PsllqUdqIb => self.psllq_udq_ib(instr),
            Opcode::PsrldqUdqIb => self.psrldq_udq_ib(instr),
            Opcode::PslldqUdqIb => self.pslldq_udq_ib(instr),

            // Unpack/interleave
            Opcode::PunpcklbwVdqWdq => self.punpcklbw_vdq_wdq(instr),
            Opcode::PunpcklwdVdqWdq => self.punpcklwd_vdq_wdq(instr),
            Opcode::PunpckldqVdqWdq => self.punpckldq_vdq_wdq(instr),
            Opcode::PunpcklqdqVdqWdq => self.punpcklqdq_vdq_wdq(instr),
            Opcode::PunpckhbwVdqWdq => self.punpckhbw_vdq_wdq(instr),
            Opcode::PunpckhwdVdqWdq => self.punpckhwd_vdq_wdq(instr),
            Opcode::PunpckhdqVdqWdq => self.punpckhdq_vdq_wdq(instr),
            Opcode::PunpckhqdqVdqWdq => self.punpckhqdq_vdq_wdq(instr),

            // Pack
            Opcode::PacksswbVdqWdq => self.packsswb_vdq_wdq(instr),
            Opcode::PackssdwVdqWdq => self.packssdw_vdq_wdq(instr),
            Opcode::PackuswbVdqWdq => self.packuswb_vdq_wdq(instr),

            // Shuffle
            Opcode::PshufdVdqWdqIb => self.pshufd_vdq_wdq_ib(instr),
            Opcode::PshufhwVdqWdqIb => self.pshufhw_vdq_wdq_ib(instr),
            Opcode::PshuflwVdqWdqIb => self.pshuflw_vdq_wdq_ib(instr),

            // Insert/extract
            Opcode::PinsrwVdqEwIb => self.pinsrw_vdq_ew_ib(instr),
            Opcode::PextrwGdUdqIb => self.pextrw_gd_udq_ib(instr),

            // Min/max/average
            Opcode::PminubVdqWdq => self.pminub_vdq_wdq(instr),
            Opcode::PmaxubVdqWdq => self.pmaxub_vdq_wdq(instr),
            Opcode::PminswVdqWdq => self.pminsw_vdq_wdq(instr),
            Opcode::PmaxswVdqWdq => self.pmaxsw_vdq_wdq(instr),
            Opcode::PavgbVdqWdq => self.pavgb_vdq_wdq(instr),
            Opcode::PavgwVdqWdq => self.pavgw_vdq_wdq(instr),

            // Misc integer
            Opcode::PmovmskbGdUdq => self.pmovmskb_gd_udq(instr),
            Opcode::PsadbwVdqWdq => self.psadbw_vdq_wdq(instr),
            Opcode::MaskmovdquVdqUdq => self.maskmovdqu_vdq_udq(instr),

            // =========================================================================
            // SSSE3 128-bit Packed Integer (sse.rs)
            // =========================================================================
            Opcode::PshufbVdqWdq => self.pshufb_vdq_wdq(instr),
            Opcode::PmaddubswVdqWdq => self.pmaddubsw_vdq_wdq(instr),
            Opcode::PsignbVdqWdq => self.psignb_vdq_wdq(instr),
            Opcode::PsignwVdqWdq => self.psignw_vdq_wdq(instr),
            Opcode::PsigndVdqWdq => self.psignd_vdq_wdq(instr),
            Opcode::PalignrVdqWdqIb => self.palignr_vdq_wdq_ib(instr),
            Opcode::PabsbVdqWdq => self.pabsb_vdq_wdq(instr),
            Opcode::PabswVdqWdq => self.pabsw_vdq_wdq(instr),
            Opcode::PabsdVdqWdq => self.pabsd_vdq_wdq(instr),
            Opcode::PhaddwVdqWdq => self.phaddw_vdq_wdq(instr),
            Opcode::PhadddVdqWdq => self.phaddd_vdq_wdq(instr),
            Opcode::PhaddswVdqWdq => self.phaddsw_vdq_wdq(instr),
            Opcode::PhsubwVdqWdq => self.phsubw_vdq_wdq(instr),
            Opcode::PhsubdVdqWdq => self.phsubd_vdq_wdq(instr),
            Opcode::PhsubswVdqWdq => self.phsubsw_vdq_wdq(instr),

            // SSE3 LDDQU — unaligned 128-bit load, same semantics as MOVDQU
            // (Bochs ia_opcodes.def BX_IA_LDDQU_VdqMdq → MOVUPS_VpsWpsM)
            Opcode::LddquVdqMdq => self.movdqu_load_sse(instr),

            // =========================================================================
            // SSE4.1 128-bit Packed Integer (sse.rs)
            // =========================================================================
            Opcode::PblendvbVdqWdq => self.pblendvb_vdq_wdq(instr),
            Opcode::PtestVdqWdq => self.ptest_vdq_wdq(instr),
            Opcode::PmuldqVdqWdq => self.pmuldq_vdq_wdq(instr),
            Opcode::PminudVdqWdq => self.pminud_vdq_wdq(instr),
            Opcode::PmaxudVdqWdq => self.pmaxud_vdq_wdq(instr),
            Opcode::PmulldVdqWdq => self.pmulld_vdq_wdq(instr),
            Opcode::PblendwVdqWdqIb => self.pblendw_vdq_wdq_ib(instr),
            Opcode::MpsadbwVdqWdqIb => self.mpsadbw_vdq_wdq_ib(instr),
            Opcode::PhminposuwVdqWdq => self.phminposuw_vdq_wdq(instr),
            Opcode::InsertpsVpsWssIb => self.insertps_vps_wss_ib(instr),
            Opcode::PminsbVdqWdq => self.pminsb_vdq_wdq(instr),
            Opcode::PminsdVdqWdq => self.pminsd_vdq_wdq(instr),
            Opcode::PminuwVdqWdq => self.pminuw_vdq_wdq(instr),
            Opcode::PmaxsbVdqWdq => self.pmaxsb_vdq_wdq(instr),
            Opcode::PmaxsdVdqWdq => self.pmaxsd_vdq_wdq(instr),
            Opcode::PmaxuwVdqWdq => self.pmaxuw_vdq_wdq(instr),
            Opcode::PcmpeqqVdqWdq => self.pcmpeqq_vdq_wdq(instr),
            Opcode::PackusdwVdqWdq => self.packusdw_vdq_wdq(instr),
            // SSE4.2
            Opcode::PcmpgtqVdqWdq => self.pcmpgtq_vdq_wdq(instr),

            // SSE4.1 FP blends (sse.rs)
            Opcode::BlendpsVpsWpsIb => self.blendps_vps_wps_ib(instr),
            Opcode::BlendpdVpdWpdIb => self.blendpd_vpd_wpd_ib(instr),
            Opcode::BlendvpsVpsWps => self.blendvps_vps_wps(instr),
            Opcode::BlendvpdVpdWpd => self.blendvpd_vpd_wpd(instr),

            // SSE4.1 Insert/Extract (PEXTRB/D/Q, PINSRB/D/Q)
            Opcode::PextrbEdVdqIbR => self.pextrb_ed_vdq_ib_r(instr),
            Opcode::PextrbMbVdqIbM => self.pextrb_mb_vdq_ib_m(instr),
            Opcode::PextrdEdVdqIb => self.pextrd_ed_vdq_ib(instr),
            // Bochs gives EXTRACTPS the PEXTRD handlers outright.
            Opcode::ExtractpsEdVpsIb => self.pextrd_ed_vdq_ib(instr),
            Opcode::PextrqEqVdqIb => self.pextrq_eq_vdq_ib(instr),
            Opcode::PinsrbVdqEbIb => self.pinsrb_vdq_eb_ib(instr),
            Opcode::PinsrdVdqEdIb => self.pinsrd_vdq_ed_ib(instr),
            Opcode::PinsrqVdqEqIb => self.pinsrq_vdq_eq_ib(instr),

            // =========================================================================
            // SSE4.1 Sign/Zero Extend (sse_move.rs)
            // =========================================================================
            Opcode::PmovsxbwVdqWq => {
                if instr.mod_c0() {
                    self.pmovsxbw_vdq_wq_r(instr)
                } else {
                    self.pmovsxbw_vdq_wq_m(instr)
                }
            }
            Opcode::PmovsxbdVdqWd => {
                if instr.mod_c0() {
                    self.pmovsxbd_vdq_wd_r(instr)
                } else {
                    self.pmovsxbd_vdq_wd_m(instr)
                }
            }
            Opcode::PmovsxbqVdqWw => {
                if instr.mod_c0() {
                    self.pmovsxbq_vdq_ww_r(instr)
                } else {
                    self.pmovsxbq_vdq_ww_m(instr)
                }
            }
            Opcode::PmovsxwdVdqWq => {
                if instr.mod_c0() {
                    self.pmovsxwd_vdq_wq_r(instr)
                } else {
                    self.pmovsxwd_vdq_wq_m(instr)
                }
            }
            Opcode::PmovsxwqVdqWd => {
                if instr.mod_c0() {
                    self.pmovsxwq_vdq_wd_r(instr)
                } else {
                    self.pmovsxwq_vdq_wd_m(instr)
                }
            }
            Opcode::PmovsxdqVdqWq => {
                if instr.mod_c0() {
                    self.pmovsxdq_vdq_wq_r(instr)
                } else {
                    self.pmovsxdq_vdq_wq_m(instr)
                }
            }
            Opcode::PmovzxbwVdqWq => {
                if instr.mod_c0() {
                    self.pmovzxbw_vdq_wq_r(instr)
                } else {
                    self.pmovzxbw_vdq_wq_m(instr)
                }
            }
            Opcode::PmovzxbdVdqWd => {
                if instr.mod_c0() {
                    self.pmovzxbd_vdq_wd_r(instr)
                } else {
                    self.pmovzxbd_vdq_wd_m(instr)
                }
            }
            Opcode::PmovzxbqVdqWw => {
                if instr.mod_c0() {
                    self.pmovzxbq_vdq_ww_r(instr)
                } else {
                    self.pmovzxbq_vdq_ww_m(instr)
                }
            }
            Opcode::PmovzxwdVdqWq => {
                if instr.mod_c0() {
                    self.pmovzxwd_vdq_wq_r(instr)
                } else {
                    self.pmovzxwd_vdq_wq_m(instr)
                }
            }
            Opcode::PmovzxwqVdqWd => {
                if instr.mod_c0() {
                    self.pmovzxwq_vdq_wd_r(instr)
                } else {
                    self.pmovzxwq_vdq_wd_m(instr)
                }
            }
            Opcode::PmovzxdqVdqWq => {
                if instr.mod_c0() {
                    self.pmovzxdq_vdq_wq_r(instr)
                } else {
                    self.pmovzxdq_vdq_wq_m(instr)
                }
            }

            // =========================================================================
            // RDRAND / RDSEED (rdrand.rs — matching Bochs rdrand.cc)
            // =========================================================================
            Opcode::RdrandEw => self.rdrand_ew(instr),
            Opcode::RdrandEd => self.rdrand_ed(instr),
            Opcode::RdrandEq => self.rdrand_eq(instr),
            Opcode::RdseedEw => self.rdseed_ew(instr),
            Opcode::RdseedEd => self.rdseed_ed(instr),
            Opcode::RdseedEq => self.rdseed_eq(instr),

            // =========================================================================
            // BMI1 (bmi32.rs / bmi64.rs — matching Bochs bmi32.cc / bmi64.cc)
            // =========================================================================
            Opcode::AndnGdBdEd => self.andn_gd_bd_ed(instr),
            Opcode::AndnGqBqEq => self.andn_gq_bq_eq(instr),
            Opcode::BlsiBdEd => self.blsi_bd_ed(instr),
            Opcode::BlsiBqEq => self.blsi_bq_eq(instr),
            Opcode::BlsmskBdEd => self.blsmsk_bd_ed(instr),
            Opcode::BlsmskBqEq => self.blsmsk_bq_eq(instr),
            Opcode::BlsrBdEd => self.blsr_bd_ed(instr),
            Opcode::BlsrBqEq => self.blsr_bq_eq(instr),
            Opcode::BextrGdEdBd => self.bextr_gd_ed_bd(instr),
            Opcode::BextrGqEqBq => self.bextr_gq_eq_bq(instr),

            // =========================================================================
            // BMI2 (bmi32.rs / bmi64.rs — matching Bochs bmi32.cc / bmi64.cc)
            // =========================================================================
            Opcode::MulxGdBdEd => self.mulx_gd_bd_ed(instr),
            Opcode::MulxGqBqEq => self.mulx_gq_bq_eq(instr),
            Opcode::RorxGdEdIb => self.rorx_gd_ed_ib(instr),
            Opcode::RorxGqEqIb => self.rorx_gq_eq_ib(instr),
            Opcode::ShlxGdEdBd => self.shlx_gd_ed_bd(instr),
            Opcode::ShlxGqEqBq => self.shlx_gq_eq_bq(instr),
            Opcode::ShrxGdEdBd => self.shrx_gd_ed_bd(instr),
            Opcode::ShrxGqEqBq => self.shrx_gq_eq_bq(instr),
            Opcode::SarxGdEdBd => self.sarx_gd_ed_bd(instr),
            Opcode::SarxGqEqBq => self.sarx_gq_eq_bq(instr),
            Opcode::BzhiGdBdEd => self.bzhi_gd_bd_ed(instr),
            Opcode::BzhiGqBqEq => self.bzhi_gq_bq_eq(instr),
            Opcode::PextGdBdEd => self.pext_gd_bd_ed(instr),
            Opcode::PextGqBqEq => self.pext_gq_bq_eq(instr),
            Opcode::PdepGdBdEd => self.pdep_gd_bd_ed(instr),
            Opcode::PdepGqBqEq => self.pdep_gq_bq_eq(instr),

            // =========================================================================
            // ADX (bmi32.rs / bmi64.rs — matching Bochs bmi32.cc / bmi64.cc)
            // =========================================================================
            Opcode::AdcxGdEd => self.adcx_gd_ed(instr),
            Opcode::AdoxGdEd => self.adox_gd_ed(instr),
            Opcode::AdcxGqEq => self.adcx_gq_eq(instr),
            Opcode::AdoxGqEq => self.adox_gq_eq(instr),

            // =========================================================================
            // AES-NI + PCLMULQDQ (aes.rs — matching Bochs aes.cc)
            // =========================================================================
            Opcode::AesimcVdqWdq => self.aesimc_vdq_wdq(instr),
            Opcode::AesencVdqWdq => self.aesenc_vdq_wdq(instr),
            Opcode::AesenclastVdqWdq => self.aesenclast_vdq_wdq(instr),
            Opcode::AesdecVdqWdq => self.aesdec_vdq_wdq(instr),
            Opcode::AesdeclastVdqWdq => self.aesdeclast_vdq_wdq(instr),
            Opcode::AeskeygenassistVdqWdqIb => self.aeskeygenassist_vdq_wdq_ib(instr),
            Opcode::PclmulqdqVdqWdqIb => self.pclmulqdq_vdq_wdq_ib(instr),

            // =========================================================================
            // GFNI — GF(2) polynomial instructions (gf2.rs — matching Bochs gf2.cc)
            // =========================================================================
            Opcode::Gf2p8affineqbVdqWdqIb => self.gf2p8affineqb_vdq_wdq_ib(instr),
            Opcode::Gf2p8affineinvqbVdqWdqIb => self.gf2p8affineinvqb_vdq_wdq_ib(instr),
            Opcode::Gf2p8mulbVdqWdq => self.gf2p8mulb_vdq_wdq(instr),

            // =========================================================================
            // SHA-NI (sha.rs — matching Bochs sha.cc)
            // =========================================================================
            Opcode::Sha1nexteVdqWdq => self.sha1nexte_vdq_wdq(instr),
            Opcode::Sha1msg1VdqWdq => self.sha1msg1_vdq_wdq(instr),
            Opcode::Sha1msg2VdqWdq => self.sha1msg2_vdq_wdq(instr),
            Opcode::Sha256rnds2VdqWdq => self.sha256rnds2_vdq_wdq(instr),
            Opcode::Sha256msg1VdqWdq => self.sha256msg1_vdq_wdq(instr),
            Opcode::Sha256msg2VdqWdq => self.sha256msg2_vdq_wdq(instr),
            Opcode::Sha1rnds4VdqWdqIb => self.sha1rnds4_vdq_wdq_ib(instr),

            // =========================================================================
            // SSE4.2 String Operations (sse_string.rs — matching Bochs sse_string.cc)
            // =========================================================================
            Opcode::PcmpestrmVdqWdqIb => self.pcmpestrm_vdq_wdq_ib(instr),
            Opcode::PcmpestriVdqWdqIb => self.pcmpestri_vdq_wdq_ib(instr),
            Opcode::PcmpistrmVdqWdqIb => self.pcmpistrm_vdq_wdq_ib(instr),
            Opcode::PcmpistriVdqWdqIb => self.pcmpistri_vdq_wdq_ib(instr),

            // Bochs `BxEndTrace`, the end-of-trace sentinel. Nothing in this
            // port builds one — trace construction leaves a trace holding only
            // guest instructions (see `icache.rs`, beside `flush_smc`) — so
            // this arm is reachable only if something starts. It ends the trace
            // rather than executing an instruction that is not there.
            Opcode::InsertedOpcode => {
                self.async_event |= super::cpu::BX_ASYNC_EVENT_STOP_TRACE;
                Ok(())
            }

            // IaError — illegal/unsupported opcode, raise #UD
            // Bochs stores IaError in the trace and executes it like any instruction.
            // The execution raises #UD with prev_rip correctly set to the faulting address.
            Opcode::IaError => {
                self.bx_error(instr)?;
                Ok(())
            }

            // The instruction decoded fine but needs CPU state the guest has
            // not enabled. `assign_handler` substituted these at icache fill,
            // exactly as Bochs assignHandler substitutes BxNoFPU /
            // BxNoMMX / BxNoSSE / BxNoAVX / BxNoEVEX; the handlers pick #UD or
            // #NM from the actual reason.
            Opcode::NoFpuState => self.bx_no_fpu(instr),
            Opcode::NoMmxState => self.bx_no_mmx(instr),
            Opcode::NoSseState => self.bx_no_sse(instr),
            Opcode::NoAvxState => self.bx_no_avx(instr),
            Opcode::NoEvexState => self.bx_no_evex(instr),

            // =========================================================================
            // AVX/AVX-512 specific opcodes
            // =========================================================================
            // VPRORD/VPROLD: dispatched below with other EVEX rotate handlers

            // EVEX AVX-512F integer instructions (avx512.rs handlers)
            Opcode::EvexVmovdqu32VdqWdq | Opcode::EvexVmovdqu32VdqWdqKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu32_load_r(instr)
                } else {
                    self.evex_vmovdqu32_load_m(instr)
                }
            }
            Opcode::EvexVmovdqu32WdqVdq | Opcode::EvexVmovdqu32WdqVdqKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu32_store_r(instr)
                } else {
                    self.evex_vmovdqu32_store_m(instr)
                }
            }
            Opcode::EvexVmovdqu64VdqWdq | Opcode::EvexVmovdqu64VdqWdqKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu64_load_r(instr)
                } else {
                    self.evex_vmovdqu64_load_m(instr)
                }
            }
            Opcode::EvexVmovdqu64WdqVdq | Opcode::EvexVmovdqu64WdqVdqKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu64_store_r(instr)
                } else {
                    self.evex_vmovdqu64_store_m(instr)
                }
            }
            Opcode::EvexVmovdqa32VdqWdq | Opcode::EvexVmovdqa32VdqWdqKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu32_load_r(instr)
                } else {
                    self.evex_vmovaps_load_m(instr)
                }
            }
            Opcode::EvexVmovdqa32WdqVdq | Opcode::EvexVmovdqa32WdqVdqKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu32_store_r(instr)
                } else {
                    self.evex_vmovaps_store_m(instr)
                }
            }
            Opcode::EvexVmovdqa64VdqWdq | Opcode::EvexVmovdqa64VdqWdqKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu64_load_r(instr)
                } else {
                    self.evex_vmovaps_load_m(instr)
                }
            }
            Opcode::EvexVmovdqa64WdqVdq | Opcode::EvexVmovdqa64WdqVdqKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu64_store_r(instr)
                } else {
                    self.evex_vmovaps_store_m(instr)
                }
            }
            Opcode::EvexVpadddVdqHdqWdq | Opcode::EvexVpadddVdqHdqWdqKmask => {
                self.evex_vpaddd(instr)
            }
            Opcode::EvexVpaddqVdqHdqWdq | Opcode::EvexVpaddqVdqHdqWdqKmask => {
                self.evex_vpaddq(instr)
            }
            Opcode::EvexVpsubdVdqHdqWdq | Opcode::EvexVpsubdVdqHdqWdqKmask => {
                self.evex_vpsubd(instr)
            }
            Opcode::EvexVpsubqVdqHdqWdq | Opcode::EvexVpsubqVdqHdqWdqKmask => {
                self.evex_vpsubq(instr)
            }
            Opcode::EvexVpxordVdqHdqWdq | Opcode::EvexVpxordVdqHdqWdqKmask => {
                self.evex_vpxord(instr)
            }
            Opcode::EvexVpxorqVdqHdqWdq | Opcode::EvexVpxorqVdqHdqWdqKmask => {
                self.evex_vpxorq(instr)
            }
            Opcode::EvexVpordVdqHdqWdq | Opcode::EvexVpordVdqHdqWdqKmask => self.evex_vpord(instr),
            Opcode::EvexVporqVdqHdqWdq | Opcode::EvexVporqVdqHdqWdqKmask => self.evex_vporq(instr),
            Opcode::EvexVpanddVdqHdqWdq | Opcode::EvexVpanddVdqHdqWdqKmask => {
                self.evex_vpandd(instr)
            }
            Opcode::EvexVpandqVdqHdqWdq | Opcode::EvexVpandqVdqHdqWdqKmask => {
                self.evex_vpandq(instr)
            }
            Opcode::EvexVpandndVdqHdqWdq | Opcode::EvexVpandndVdqHdqWdqKmask => {
                self.evex_vpandnd(instr)
            }
            Opcode::EvexVpandnqVdqHdqWdq | Opcode::EvexVpandnqVdqHdqWdqKmask => {
                self.evex_vpandnq(instr)
            }
            Opcode::EvexVpbroadcastdVdqWd | Opcode::EvexVpbroadcastdVdqWdKmask => {
                self.evex_vpbroadcastd(instr)
            }
            Opcode::EvexVpbroadcastqVdqWq | Opcode::EvexVpbroadcastqVdqWqKmask => {
                self.evex_vpbroadcastq(instr)
            }
            Opcode::EvexVpbroadcastdVdqEd | Opcode::EvexVpbroadcastdVdqEdKmask => {
                self.evex_vpbroadcastd_gpr(instr)
            }
            Opcode::EvexVpbroadcastqVdqEq | Opcode::EvexVpbroadcastqVdqEqKmask => {
                self.evex_vpbroadcastq_gpr(instr)
            }

            // AVX-512F: VPTERNLOG, VPSHUFB, VPSHUFD, shifts, insert/extract
            Opcode::EvexVpternlogdVdqHdqWdqIb | Opcode::EvexVpternlogdVdqHdqWdqIbKmask => {
                self.evex_vpternlogd(instr)
            }
            Opcode::EvexVpternlogqVdqHdqWdqIb | Opcode::EvexVpternlogqVdqHdqWdqIbKmask => {
                self.evex_vpternlogq(instr)
            }
            Opcode::EvexVpshufdVdqWdqIb | Opcode::EvexVpshufdVdqWdqIbKmask => {
                self.evex_vpshufd(instr)
            }
            Opcode::EvexVpshufbVdqHdqWdq | Opcode::EvexVpshufbVdqHdqWdqKmask => {
                self.evex_vpshufb(instr)
            }
            Opcode::EvexVinserti32x4VdqHdqWdqIb | Opcode::EvexVinserti32x4VdqHdqWdqIbKmask => {
                self.evex_vinserti32x4(instr)
            }
            Opcode::EvexVinsertf32x4VpsHpsWpsIb | Opcode::EvexVinsertf32x4VpsHpsWpsIbKmask => {
                self.evex_vinserti32x4(instr)
            }
            Opcode::EvexVextracti32x4WdqVdqIb | Opcode::EvexVextracti32x4WdqVdqIbKmask => {
                self.evex_vextracti32x4(instr)
            }
            Opcode::EvexVextractf32x4WpsVpsIb | Opcode::EvexVextractf32x4WpsVpsIbKmask => {
                self.evex_vextracti32x4(instr)
            }
            Opcode::EvexVpslldUdqIb | Opcode::EvexVpslldUdqIbKmask => self.evex_vpslld_imm(instr),
            Opcode::EvexVpsllqUdqIb | Opcode::EvexVpsllqUdqIbKmask => self.evex_vpsllq_imm(instr),
            Opcode::EvexVpsrldUdqIb | Opcode::EvexVpsrldUdqIbKmask => self.evex_vpsrld_imm(instr),
            Opcode::EvexVpsrlqUdqIb | Opcode::EvexVpsrlqUdqIbKmask => self.evex_vpsrlq_imm(instr),
            Opcode::EvexVpsradUdqIb | Opcode::EvexVpsradUdqIbKmask => self.evex_vpsrad_imm(instr),
            Opcode::EvexVpsraqUdqIb | Opcode::EvexVpsraqUdqIbKmask => self.evex_vpsraq_imm(instr),
            // Shift by XMM register
            Opcode::EvexVpslldVdqHdqWdq | Opcode::EvexVpslldVdqHdqWdqKmask => {
                self.evex_vpslld_reg(instr)
            }
            Opcode::EvexVpsllqVdqHdqWdq | Opcode::EvexVpsllqVdqHdqWdqKmask => {
                self.evex_vpsllq_reg(instr)
            }
            Opcode::EvexVpsrldVdqHdqWdq | Opcode::EvexVpsrldVdqHdqWdqKmask => {
                self.evex_vpsrld_reg(instr)
            }
            Opcode::EvexVpsrlqVdqHdqWdq | Opcode::EvexVpsrlqVdqHdqWdqKmask => {
                self.evex_vpsrlq_reg(instr)
            }
            Opcode::EvexVpsradVdqHdqWdq | Opcode::EvexVpsradVdqHdqWdqKmask => {
                self.evex_vpsrad_reg(instr)
            }
            Opcode::EvexVpsraqVdqHdqWdq | Opcode::EvexVpsraqVdqHdqWdqKmask => {
                self.evex_vpsraq_reg(instr)
            }
            // Packed compare → opmask
            Opcode::EvexVpcmpdKgwHdqWdqIb => self.evex_vpcmpd(instr),
            // --- F16C. VCVTPH2PSX/VCVTPS2PHX are AVX512_FP16 and stay #UD. ---
            Opcode::EvexVcvtph2psVpsWps | Opcode::EvexVcvtph2psVpsWpsKmask => {
                self.evex_vcvtph2ps(instr)
            }
            Opcode::EvexVcvtps2phWpsVpsIb | Opcode::EvexVcvtps2phWpsVpsIbKmask => {
                self.evex_vcvtps2ph(instr)
            }

            // --- VRCP14 / VRSQRT14 (table-driven, raise no exception) ---
            Opcode::EvexVrcp14psVpsWpsKmask => self.evex_vrcp14ps(instr),
            Opcode::EvexVrcp14pdVpdWpdKmask => self.evex_vrcp14pd(instr),
            Opcode::EvexVrsqrt14psVpsWpsKmask => self.evex_vrsqrt14ps(instr),
            Opcode::EvexVrsqrt14pdVpdWpdKmask => self.evex_vrsqrt14pd(instr),
            Opcode::EvexVrcp14ssVssHpsWssKmask => self.evex_vrcp14ss(instr),
            Opcode::EvexVrcp14sdVsdHpdWsdKmask => self.evex_vrcp14sd(instr),
            Opcode::EvexVrsqrt14ssVssHpsWssKmask => self.evex_vrsqrt14ss(instr),
            Opcode::EvexVrsqrt14sdVsdHpdWsdKmask => self.evex_vrsqrt14sd(instr),

            // --- VFIXUPIMM, VEXPAND, VCOMPRESS ---
            Opcode::EvexVfixupimmpsVpsHpsWpsIb | Opcode::EvexVfixupimmpsVpsHpsWpsIbKmask => {
                self.evex_vfixupimmps(instr)
            }
            Opcode::EvexVfixupimmpdVpdHpdWpdIb | Opcode::EvexVfixupimmpdVpdHpdWpdIbKmask => {
                self.evex_vfixupimmpd(instr)
            }
            Opcode::EvexVfixupimmssVssHssWssIbKmask => self.evex_vfixupimmss(instr),
            Opcode::EvexVfixupimmsdVsdHsdWsdIbKmask => self.evex_vfixupimmsd(instr),
            Opcode::EvexVexpandpsVpsWps | Opcode::EvexVexpandpsVpsWpsKmask => {
                self.evex_vexpandps(instr)
            }
            Opcode::EvexVexpandpdVpdWpd | Opcode::EvexVexpandpdVpdWpdKmask => {
                self.evex_vexpandpd(instr)
            }
            Opcode::EvexVcompresspsWpsVps | Opcode::EvexVcompresspsWpsVpsKmask => {
                self.evex_vcompressps(instr)
            }
            Opcode::EvexVcompresspdWpdVpd | Opcode::EvexVcompresspdWpdVpdKmask => {
                self.evex_vcompresspd(instr)
            }

            // --- insert/extract, conflict, opmask broadcast, VDBPSADBW ---
            // The insert and extract forms take no writemask, so upstream's EVEX
            // def entries name the same VEX and legacy symbols used here.
            Opcode::EvexVpinsrbVdqEbIb => self.vpinsrb(instr),
            Opcode::EvexVpinsrwVdqEwIb => self.vpinsrw(instr),
            Opcode::EvexVpinsrdVdqEdIb => self.vpinsrd(instr),
            Opcode::EvexVpinsrqVdqEqIb => self.vpinsrq(instr),
            Opcode::EvexVpextrbEdVdqIbR => self.pextrb_ed_vdq_ib_r(instr),
            Opcode::EvexVpextrbMbVdqIbM => self.pextrb_mb_vdq_ib_m(instr),
            Opcode::EvexVpextrwEdVdqIbR => self.pextrw_ed_vdq_ib_r(instr),
            Opcode::EvexVpextrwMwVdqIbM => self.pextrw_mw_vdq_ib_m(instr),
            Opcode::EvexVpextrwGdUdqIb => self.pextrw_gd_udq_ib(instr),
            Opcode::EvexVpextrdEdVdqIb => self.pextrd_ed_vdq_ib(instr),
            Opcode::EvexVpextrqEqVdqIb => self.pextrq_eq_vdq_ib(instr),
            Opcode::EvexVinsertpsVpsWssIb => self.vinsertps(instr),
            Opcode::EvexVpconflictqVdqWdqKmask => self.evex_vpconflictq(instr),
            Opcode::EvexVpbroadcastmb2qVdqKeb => self.evex_vpbroadcastmb2q(instr),
            Opcode::EvexVpbroadcastmw2dVdqKew => self.evex_vpbroadcastmw2d(instr),
            Opcode::EvexVdbpsadbwVdqHdqWdqIbKmask => self.evex_vdbpsadbw(instr),
            // VBROADCASTI32x2 is the integer spelling of the same operation and
            // shares upstream's handler.
            Opcode::EvexVbroadcastf32x2VpsWq
            | Opcode::EvexVbroadcastf32x2VpsWqKmask
            | Opcode::EvexVbroadcasti32x2VdqWq
            | Opcode::EvexVbroadcasti32x2VdqWqKmask => self.evex_vbroadcastf32x2(instr),

            // --- VMOVDQU8 / VMOVDQU16 (byte- and word-granular masked moves) ---
            Opcode::EvexVmovdqu8VdqWdq | Opcode::EvexVmovdqu8VdqWdqKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu8_load_r(instr)
                } else {
                    self.evex_vmovdqu8_load_m(instr)
                }
            }
            Opcode::EvexVmovdqu8WdqVdq | Opcode::EvexVmovdqu8WdqVdqKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu8_store_r(instr)
                } else {
                    self.evex_vmovdqu8_store_m(instr)
                }
            }
            Opcode::EvexVmovdqu16VdqWdq | Opcode::EvexVmovdqu16VdqWdqKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu16_load_r(instr)
                } else {
                    self.evex_vmovdqu16_load_m(instr)
                }
            }
            Opcode::EvexVmovdqu16WdqVdq | Opcode::EvexVmovdqu16WdqVdqKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu16_store_r(instr)
                } else {
                    self.evex_vmovdqu16_store_m(instr)
                }
            }

            // --- EVEX MOVD/MOVQ/MOVHLPS/MOVLHPS/MOVHP/MOVLP ---
            // Upstream's EVEX def entries name these same legacy and VEX
            // symbols: none of them takes a writemask, and the register-form
            // writers already clear the upper register file exactly when the
            // encoding is VEX or EVEX (Bochs BX_WRITE_XMM_REGZ's `if (vlen)`).
            Opcode::EvexVmovdVdqEd => {
                if instr.mod_c0() {
                    self.movd_vdq_ed_r(instr)
                } else {
                    self.movd_vdq_ed_m(instr)
                }
            }
            Opcode::EvexVmovdEdVd => {
                if instr.mod_c0() {
                    self.movd_ed_vdq_r(instr)
                } else {
                    self.movd_ed_vdq_m(instr)
                }
            }
            Opcode::EvexVmovqVqWq => {
                if instr.mod_c0() {
                    self.movq_vq_wq_r(instr)
                } else {
                    self.movq_vq_wq_m(instr)
                }
            }
            Opcode::EvexVmovqWqVq => {
                if instr.mod_c0() {
                    self.movq_wq_vq_r(instr)
                } else {
                    self.movq_wq_vq_m(instr)
                }
            }
            Opcode::EvexVmovqVdqEq => self.movq_vdq_eq(instr),
            Opcode::EvexVmovqEqVq => self.movq_eq_vq(instr),
            Opcode::EvexVmovhlpsVpsHpsWps => self.vmovhlps(instr),
            Opcode::EvexVmovlhpsVpsHpsWps => self.vmovlhps(instr),
            Opcode::EvexVmovhpsMqVps => self.movhps_mq_vps(instr),
            Opcode::EvexVmovhpdMqVsd => self.movhps_mq_vps(instr),
            Opcode::EvexVmovlpsMqVps => self.movlps_mq_vps(instr),
            Opcode::EvexVmovlpdMqVsd => self.movlps_mq_vps(instr),
            Opcode::EvexVmovhpsVpsHpsMq | Opcode::EvexVmovhpdVpdHpdMq => self.vmovhp(instr),
            Opcode::EvexVmovlpsVpsHpsMq | Opcode::EvexVmovlpdVpdHpdMq => self.vmovlp(instr),

            // --- two-table permutes, VPERMW/PD variable forms, VPMULLQ ---
            // The PS/PD spellings are bit-identical to the D/Q ones; upstream
            // gives them separate symbols with the same body.
            Opcode::EvexVpermt2dVdqHdqWdqKmask => self.evex_vpermt2d(instr),
            Opcode::EvexVpermt2psVpsHpsWpsKmask => self.evex_vpermt2d(instr),
            Opcode::EvexVpermi2dVdqHdqWdqKmask => self.evex_vpermi2d(instr),
            Opcode::EvexVpermi2psVpsHpsWpsKmask => self.evex_vpermi2d(instr),
            Opcode::EvexVpermt2qVdqHdqWdqKmask => self.evex_vpermt2q(instr),
            Opcode::EvexVpermt2pdVpdHpdWpdKmask => self.evex_vpermt2q(instr),
            Opcode::EvexVpermi2qVdqHdqWdqKmask => self.evex_vpermi2q(instr),
            Opcode::EvexVpermi2pdVpdHpdWpdKmask => self.evex_vpermi2q(instr),
            Opcode::EvexVpermt2wVdqHdqWdqKmask => self.evex_vpermt2w(instr),
            Opcode::EvexVpermi2wVdqHdqWdqKmask => self.evex_vpermi2w(instr),
            Opcode::EvexVpermwVdqHdqWdqKmask => self.evex_vpermw(instr),
            Opcode::EvexVpermpdVpdHpdWpdKmask => self.evex_vpermpd_var(instr),
            Opcode::EvexVpermilpdVpdHpdWpd | Opcode::EvexVpermilpdVpdHpdWpdKmask => {
                self.evex_vpermilpd_reg(instr)
            }
            Opcode::EvexVpmullqVdqHdqWdq | Opcode::EvexVpmullqVdqHdqWdqKmask => {
                self.evex_vpmullq(instr)
            }

            // --- element duplication, align, FP blend, scalar compare ---
            Opcode::EvexVmovsldupVpsWps | Opcode::EvexVmovsldupVpsWpsKmask => {
                self.evex_vmovsldup(instr)
            }
            Opcode::EvexVmovshdupVpsWps | Opcode::EvexVmovshdupVpsWpsKmask => {
                self.evex_vmovshdup(instr)
            }
            Opcode::EvexVmovddupVpdWpd | Opcode::EvexVmovddupVpdWpdKmask => {
                self.evex_vmovddup(instr)
            }
            Opcode::EvexVpshuflwVdqWdqIb | Opcode::EvexVpshuflwVdqWdqIbKmask => {
                self.evex_vpshuflw(instr)
            }
            Opcode::EvexVpshufhwVdqWdqIb | Opcode::EvexVpshufhwVdqWdqIbKmask => {
                self.evex_vpshufhw(instr)
            }
            Opcode::EvexValigndVdqHdqWdqIbKmask => self.evex_valignd(instr),
            Opcode::EvexValignqVdqHdqWdqIbKmask => self.evex_valignq(instr),
            Opcode::EvexVcmpssKgbHssWssIb => self.evex_vcmpss(instr),
            Opcode::EvexVcmpsdKgbHsdWsdIb => self.evex_vcmpsd(instr),
            // VBLENDMPS/PD select per mask bit exactly as VPBLENDMD/Q do —
            // upstream implements both with the same simd_blendp[sd].
            Opcode::EvexVblendmpsVpsHpsWps => self.evex_vpblendmd(instr),
            Opcode::EvexVblendmpdVpdHpdWpd => self.evex_vpblendmq(instr),
            // COMISS/UCOMISS set EFLAGS and have no vvvv operand, so the
            // legacy handlers are the EVEX behaviour unchanged.
            Opcode::EvexVcomissVssWss => self.comiss_vss_wss(instr),
            Opcode::EvexVcomisdVsdWsd => self.comisd_vsd_wsd(instr),
            Opcode::EvexVucomissVssWss => self.ucomiss_vss_wss(instr),
            Opcode::EvexVucomisdVsdWsd => self.ucomisd_vsd_wsd(instr),

            // --- EVEX scalar GPR <-> float conversions ---
            // The float -> signed GPR forms have no vvvv operand and are
            // byte-identical to the legacy handlers, which already apply the
            // EVEX embedded-rounding override; upstream's def file names those
            // same symbols for its EVEX entries.
            Opcode::EvexVcvtss2siGdWss => self.cvtss2si_gd_wss(instr),
            Opcode::EvexVcvtss2siGqWss => self.cvtss2si_gq_wss(instr),
            Opcode::EvexVcvtsd2siGdWsd => self.cvtsd2si_gd_wsd(instr),
            Opcode::EvexVcvtsd2siGqWsd => self.cvtsd2si_gq_wsd(instr),
            Opcode::EvexVcvttss2siGdWss => self.cvttss2si_gd_wss(instr),
            Opcode::EvexVcvttss2siGqWss => self.cvttss2si_gq_wss(instr),
            Opcode::EvexVcvttsd2siGdWsd => self.cvttsd2si_gd_wsd(instr),
            Opcode::EvexVcvttsd2siGqWsd => self.cvttsd2si_gq_wsd(instr),
            Opcode::EvexVcvtss2usiGdWss => self.evex_vcvtss2usi_gd(instr),
            Opcode::EvexVcvtss2usiGqWss => self.evex_vcvtss2usi_gq(instr),
            Opcode::EvexVcvttss2usiGdWss => self.evex_vcvttss2usi_gd(instr),
            Opcode::EvexVcvttss2usiGqWss => self.evex_vcvttss2usi_gq(instr),
            Opcode::EvexVcvtsd2usiGdWsd => self.evex_vcvtsd2usi_gd(instr),
            Opcode::EvexVcvtsd2usiGqWsd => self.evex_vcvtsd2usi_gq(instr),
            Opcode::EvexVcvttsd2usiGdWsd => self.evex_vcvttsd2usi_gd(instr),
            Opcode::EvexVcvttsd2usiGqWsd => self.evex_vcvttsd2usi_gq(instr),
            Opcode::EvexVcvtsi2ssVssEd => self.evex_vcvtsi2ss_ed(instr),
            Opcode::EvexVcvtsi2ssVssEq => self.evex_vcvtsi2ss_eq(instr),
            Opcode::EvexVcvtsi2sdVsdEd => self.evex_vcvtsi2sd_ed(instr),
            Opcode::EvexVcvtsi2sdVsdEq => self.evex_vcvtsi2sd_eq(instr),
            Opcode::EvexVcvtusi2ssVssEd => self.evex_vcvtusi2ss_ed(instr),
            Opcode::EvexVcvtusi2ssVssEq => self.evex_vcvtusi2ss_eq(instr),
            Opcode::EvexVcvtusi2sdVsdEd => self.evex_vcvtusi2sd_ed(instr),
            Opcode::EvexVcvtusi2sdVsdEq => self.evex_vcvtusi2sd_eq(instr),
            Opcode::EvexVcvtsd2ssVssWsd | Opcode::EvexVcvtsd2ssVssWsdKmask => {
                self.evex_vcvtsd2ss(instr)
            }
            Opcode::EvexVcvtss2sdVsdWss | Opcode::EvexVcvtss2sdVsdWssKmask => {
                self.evex_vcvtss2sd(instr)
            }

            // --- VFPCLASS / VREDUCE / VRANGE (avx512_cmp.rs, avx512_round.rs, avx512_scalar.rs) ---
            Opcode::EvexVfpclasspsKgwWpsIbKmask => self.evex_vfpclassps(instr),
            Opcode::EvexVfpclasspdKgbWpdIbKmask => self.evex_vfpclasspd(instr),
            Opcode::EvexVfpclassssKgbWssIbKmask => self.evex_vfpclassss(instr),
            Opcode::EvexVfpclasssdKgbWsdIbKmask => self.evex_vfpclasssd(instr),
            Opcode::EvexVreducepsVpsWpsIbKmask => self.evex_vreduceps(instr),
            Opcode::EvexVreducepdVpdWpdIbKmask => self.evex_vreducepd(instr),
            Opcode::EvexVreducessVssHpsWssIbKmask => self.evex_vreducess(instr),
            Opcode::EvexVreducesdVsdHpdWsdIbKmask => self.evex_vreducesd(instr),
            Opcode::EvexVrangepsVpsHpsWpsIbKmask => self.evex_vrangeps(instr),
            Opcode::EvexVrangepdVpdHpdWpdIbKmask => self.evex_vrangepd(instr),
            Opcode::EvexVrangessVssHpsWssIbKmask => self.evex_vrangess(instr),
            Opcode::EvexVrangesdVsdHpdWsdIbKmask => self.evex_vrangesd(instr),

            // --- AVX512_DQ qword <-> float conversions (avx512_cvt.rs) ---
            Opcode::EvexVcvtpd2qqVdqWpd | Opcode::EvexVcvtpd2qqVdqWpdKmask => {
                self.evex_vcvtpd2qq(instr)
            }
            Opcode::EvexVcvttpd2qqVdqWpd | Opcode::EvexVcvttpd2qqVdqWpdKmask => {
                self.evex_vcvttpd2qq(instr)
            }
            Opcode::EvexVcvtpd2uqqVdqWpd | Opcode::EvexVcvtpd2uqqVdqWpdKmask => {
                self.evex_vcvtpd2uqq(instr)
            }
            Opcode::EvexVcvttpd2uqqVdqWpd | Opcode::EvexVcvttpd2uqqVdqWpdKmask => {
                self.evex_vcvttpd2uqq(instr)
            }
            Opcode::EvexVcvtqq2pdVpdWdq | Opcode::EvexVcvtqq2pdVpdWdqKmask => {
                self.evex_vcvtqq2pd(instr)
            }
            Opcode::EvexVcvtuqq2pdVpdWdq | Opcode::EvexVcvtuqq2pdVpdWdqKmask => {
                self.evex_vcvtuqq2pd(instr)
            }
            Opcode::EvexVcvtqq2psVpsWdq | Opcode::EvexVcvtqq2psVpsWdqKmask => {
                self.evex_vcvtqq2ps(instr)
            }
            Opcode::EvexVcvtuqq2psVpsWdq | Opcode::EvexVcvtuqq2psVpsWdqKmask => {
                self.evex_vcvtuqq2ps(instr)
            }
            Opcode::EvexVcvtps2qqVdqWps | Opcode::EvexVcvtps2qqVdqWpsKmask => {
                self.evex_vcvtps2qq(instr)
            }
            Opcode::EvexVcvttps2qqVdqWps | Opcode::EvexVcvttps2qqVdqWpsKmask => {
                self.evex_vcvttps2qq(instr)
            }
            Opcode::EvexVcvtps2uqqVdqWps | Opcode::EvexVcvtps2uqqVdqWpsKmask => {
                self.evex_vcvtps2uqq(instr)
            }
            Opcode::EvexVcvttps2uqqVdqWps | Opcode::EvexVcvttps2uqqVdqWpsKmask => {
                self.evex_vcvttps2uqq(instr)
            }
            Opcode::EvexVcvtudq2pdVpdWdq | Opcode::EvexVcvtudq2pdVpdWdqKmask => {
                self.evex_vcvtudq2pd(instr)
            }

            // --- EVEX scalar getexp/scalef/getmant + pd->udq (avx512_scalar.rs, avx512_cvt.rs) ---
            Opcode::EvexVgetexpssVssHpsWss | Opcode::EvexVgetexpssVssHpsWssKmask => {
                self.evex_vgetexpss(instr)
            }
            Opcode::EvexVgetexpsdVsdHpdWsd | Opcode::EvexVgetexpsdVsdHpdWsdKmask => {
                self.evex_vgetexpsd(instr)
            }
            Opcode::EvexVscalefssVssHpsWss | Opcode::EvexVscalefssVssHpsWssKmask => {
                self.evex_vscalefss(instr)
            }
            Opcode::EvexVscalefsdVsdHpdWsd | Opcode::EvexVscalefsdVsdHpdWsdKmask => {
                self.evex_vscalefsd(instr)
            }
            Opcode::EvexVcvtpd2udqVdqWpd | Opcode::EvexVcvtpd2udqVdqWpdKmask => {
                self.evex_vcvtpd2udq(instr)
            }
            Opcode::EvexVcvttpd2udqVdqWpd | Opcode::EvexVcvttpd2udqVdqWpdKmask => {
                self.evex_vcvttpd2udq(instr)
            }
            Opcode::EvexVgetmantssVssHpsWssIbKmask => self.evex_vgetmantss(instr),
            Opcode::EvexVgetmantsdVsdHpdWsdIbKmask => self.evex_vgetmantsd(instr),

            // --- byte/word opmask<->vector, blends, GPR broadcasts ---
            Opcode::EvexVpmovm2bVdqKeq => self.evex_vpmovm2b(instr),
            Opcode::EvexVpmovm2wVdqKed => self.evex_vpmovm2w(instr),
            Opcode::EvexVpmovb2mKgqWdq => self.evex_vpmovb2m(instr),
            Opcode::EvexVpmovw2mKgdWdq => self.evex_vpmovw2m(instr),
            Opcode::EvexVpblendmbVdqHdqWdq => self.evex_vpblendmb(instr),
            Opcode::EvexVpblendmwVdqHdqWdq => self.evex_vpblendmw(instr),
            Opcode::EvexVpbroadcastbVdqEb | Opcode::EvexVpbroadcastbVdqEbKmask => {
                self.evex_vpbroadcastb_gpr(instr)
            }
            Opcode::EvexVpbroadcastwVdqEw | Opcode::EvexVpbroadcastwVdqEwKmask => {
                self.evex_vpbroadcastw_gpr(instr)
            }

            // --- byte/word/qword compares producing an opmask (avx512_cmp.rs) ---
            Opcode::EvexVpcmpeqbKgqHdqWdq => self.evex_vpcmpeqb(instr),
            Opcode::EvexVpcmpeqwKgdHdqWdq => self.evex_vpcmpeqw(instr),
            Opcode::EvexVpcmpgtbKgqHdqWdq => self.evex_vpcmpgtb(instr),
            Opcode::EvexVpcmpgtwKgdHdqWdq => self.evex_vpcmpgtw(instr),
            Opcode::EvexVptestmbKgqHdqWdq => self.evex_vptestmb(instr),
            Opcode::EvexVptestmwKgdHdqWdq => self.evex_vptestmw(instr),
            Opcode::EvexVptestnmbKgqHdqWdq => self.evex_vptestnmb(instr),
            Opcode::EvexVptestnmwKgdHdqWdq => self.evex_vptestnmw(instr),
            Opcode::EvexVpcmpbKgqHdqWdqIb => self.evex_vpcmpb(instr),
            Opcode::EvexVpcmpwKgdHdqWdqIb => self.evex_vpcmpw(instr),
            Opcode::EvexVpcmpubKgqHdqWdqIb => self.evex_vpcmpub(instr),
            Opcode::EvexVpcmpuwKgdHdqWdqIb => self.evex_vpcmpuw(instr),
            Opcode::EvexVpcmpqKgbHdqWdqIb => self.evex_vpcmpq(instr),
            Opcode::EvexVpcmpuqKgbHdqWdqIb => self.evex_vpcmpuq(instr),
            Opcode::EvexVpcmpudKgwHdqWdqIb => self.evex_vpcmpud(instr),
            // Multiply / Min / Max
            Opcode::EvexVpmulldVdqHdqWdq | Opcode::EvexVpmulldVdqHdqWdqKmask => {
                self.evex_vpmulld(instr)
            }
            Opcode::EvexVpminsdVdqHdqWdq | Opcode::EvexVpminsdVdqHdqWdqKmask => {
                self.evex_vpminsd(instr)
            }
            Opcode::EvexVpmaxsdVdqHdqWdq | Opcode::EvexVpmaxsdVdqHdqWdqKmask => {
                self.evex_vpmaxsd(instr)
            }
            // Rotate by immediate
            Opcode::EvexVproldUdqIb | Opcode::EvexVproldUdqIbKmask => self.evex_vprold_imm(instr),
            Opcode::EvexVprordUdqIb | Opcode::EvexVprordUdqIbKmask => self.evex_vprord_imm(instr),
            Opcode::EvexVprolqUdqIb | Opcode::EvexVprolqUdqIbKmask => self.evex_vprolq_imm(instr),
            Opcode::EvexVprorqUdqIb | Opcode::EvexVprorqUdqIbKmask => self.evex_vprorq_imm(instr),
            // Permute
            Opcode::EvexVpermdVdqHdqWdqKmask => self.evex_vpermd(instr),
            Opcode::EvexVpermqVdqHdqWdqKmask => self.evex_vpermq_reg(instr),
            Opcode::EvexVpermqVdqWdqIbKmask => self.evex_vpermq_imm(instr),
            // Unpack
            Opcode::EvexVpunpckldqVdqHdqWdq | Opcode::EvexVpunpckldqVdqHdqWdqKmask => {
                self.evex_vpunpckldq(instr)
            }
            Opcode::EvexVpunpckhdqVdqHdqWdq | Opcode::EvexVpunpckhdqVdqHdqWdqKmask => {
                self.evex_vpunpckhdq(instr)
            }
            Opcode::EvexVpunpcklqdqVdqHdqWdq | Opcode::EvexVpunpcklqdqVdqHdqWdqKmask => {
                self.evex_vpunpcklqdq(instr)
            }
            Opcode::EvexVpunpckhqdqVdqHdqWdq | Opcode::EvexVpunpckhqdqVdqHdqWdqKmask => {
                self.evex_vpunpckhqdq(instr)
            }
            Opcode::EvexVpblendmdVdqHdqWdq => self.evex_vpblendmd(instr),
            Opcode::EvexVpblendmqVdqHdqWdq => self.evex_vpblendmq(instr),
            Opcode::EvexVpabsdVdqWdq | Opcode::EvexVpabsdVdqWdqKmask => self.evex_vpabsd(instr),
            Opcode::EvexVpabsqVdqWdq | Opcode::EvexVpabsqVdqWdqKmask => self.evex_vpabsq(instr),
            Opcode::EvexVpslldqUdqIb => self.evex_vpslldq(instr),
            Opcode::EvexVpsrldqUdqIb => self.evex_vpsrldq(instr),
            // Variable shifts
            Opcode::EvexVpsllvdVdqHdqWdq | Opcode::EvexVpsllvdVdqHdqWdqKmask => {
                self.evex_vpsllvd(instr)
            }
            Opcode::EvexVpsllvqVdqHdqWdq | Opcode::EvexVpsllvqVdqHdqWdqKmask => {
                self.evex_vpsllvq(instr)
            }
            Opcode::EvexVpsrlvdVdqHdqWdq | Opcode::EvexVpsrlvdVdqHdqWdqKmask => {
                self.evex_vpsrlvd(instr)
            }
            Opcode::EvexVpsrlvqVdqHdqWdq | Opcode::EvexVpsrlvqVdqHdqWdqKmask => {
                self.evex_vpsrlvq(instr)
            }
            Opcode::EvexVpsravdVdqHdqWdq | Opcode::EvexVpsravdVdqHdqWdqKmask => {
                self.evex_vpsravd(instr)
            }
            Opcode::EvexVpsravqVdqHdqWdq | Opcode::EvexVpsravqVdqHdqWdqKmask => {
                self.evex_vpsravq(instr)
            }
            // Variable rotates
            Opcode::EvexVprolvdVdqHdqWdq | Opcode::EvexVprolvdVdqHdqWdqKmask => {
                self.evex_vprolvd(instr)
            }
            Opcode::EvexVprolvqVdqHdqWdq | Opcode::EvexVprolvqVdqHdqWdqKmask => {
                self.evex_vprolvq(instr)
            }
            Opcode::EvexVprorvdVdqHdqWdq | Opcode::EvexVprorvdVdqHdqWdqKmask => {
                self.evex_vprorvd(instr)
            }
            Opcode::EvexVprorvqVdqHdqWdq | Opcode::EvexVprorvqVdqHdqWdqKmask => {
                self.evex_vprorvq(instr)
            }
            // VPMULUDQ
            Opcode::EvexVpmuludqVdqHdqWdq | Opcode::EvexVpmuludqVdqHdqWdqKmask => {
                self.evex_vpmuludq(instr)
            }
            // Compare → opmask
            Opcode::EvexVpcmpeqdKgwHdqWdq => self.evex_vpcmpeqd(instr),
            Opcode::EvexVpcmpgtdKgwHdqWdq => self.evex_vpcmpgtd(instr),
            Opcode::EvexVpcmpeqqKgbHdqWdq => self.evex_vpcmpeqq(instr),
            Opcode::EvexVpcmpgtqKgbHdqWdq => self.evex_vpcmpgtq(instr),
            // --- VPMOVSX / VPMOVZX widening conversions ---
            Opcode::EvexVpmovsxbwVdqWdq | Opcode::EvexVpmovsxbwVdqWdqKmask => {
                self.evex_vpmov_widen(instr, PmovWiden::Bw, true)
            }
            Opcode::EvexVpmovsxbdVdqWdq | Opcode::EvexVpmovsxbdVdqWdqKmask => {
                self.evex_vpmov_widen(instr, PmovWiden::Bd, true)
            }
            Opcode::EvexVpmovsxbqVdqWdq | Opcode::EvexVpmovsxbqVdqWdqKmask => {
                self.evex_vpmov_widen(instr, PmovWiden::Bq, true)
            }
            Opcode::EvexVpmovsxwdVdqWdq | Opcode::EvexVpmovsxwdVdqWdqKmask => {
                self.evex_vpmov_widen(instr, PmovWiden::Wd, true)
            }
            Opcode::EvexVpmovsxwqVdqWdq | Opcode::EvexVpmovsxwqVdqWdqKmask => {
                self.evex_vpmov_widen(instr, PmovWiden::Wq, true)
            }
            Opcode::EvexVpmovsxdqVdqWdq | Opcode::EvexVpmovsxdqVdqWdqKmask => {
                self.evex_vpmov_widen(instr, PmovWiden::Dq, true)
            }
            Opcode::EvexVpmovzxbwVdqWdq | Opcode::EvexVpmovzxbwVdqWdqKmask => {
                self.evex_vpmov_widen(instr, PmovWiden::Bw, false)
            }
            Opcode::EvexVpmovzxbdVdqWdq | Opcode::EvexVpmovzxbdVdqWdqKmask => {
                self.evex_vpmov_widen(instr, PmovWiden::Bd, false)
            }
            Opcode::EvexVpmovzxbqVdqWdq | Opcode::EvexVpmovzxbqVdqWdqKmask => {
                self.evex_vpmov_widen(instr, PmovWiden::Bq, false)
            }
            Opcode::EvexVpmovzxwdVdqWdq | Opcode::EvexVpmovzxwdVdqWdqKmask => {
                self.evex_vpmov_widen(instr, PmovWiden::Wd, false)
            }
            Opcode::EvexVpmovzxwqVdqWdq | Opcode::EvexVpmovzxwqVdqWdqKmask => {
                self.evex_vpmov_widen(instr, PmovWiden::Wq, false)
            }
            Opcode::EvexVpmovzxdqVdqWdq | Opcode::EvexVpmovzxdqVdqWdqKmask => {
                self.evex_vpmov_widen(instr, PmovWiden::Dq, false)
            }
            // VPALIGNR EVEX
            Opcode::EvexVpalignrVdqHdqWdqIb | Opcode::EvexVpalignrVdqHdqWdqIbKmask => {
                self.evex_vpalignr(instr)
            }
            // VMOVUPS/VMOVUPD reuse the VMOVDQU handlers directly. VMOVAPS and
            // VMOVAPD are the same operation except that the memory form must
            // be aligned to the full vector width, so they take the checking
            // wrapper — Bochs avx512_move.cc raises #GP(0) there.
            Opcode::EvexVmovupsVpsWps | Opcode::EvexVmovupsVpsWpsKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu32_load_r(instr)
                } else {
                    self.evex_vmovdqu32_load_m(instr)
                }
            }
            Opcode::EvexVmovapsVpsWps | Opcode::EvexVmovapsVpsWpsKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu32_load_r(instr)
                } else {
                    self.evex_vmovaps_load_m(instr)
                }
            }
            Opcode::EvexVmovupsWpsVps | Opcode::EvexVmovupsWpsVpsKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu32_store_r(instr)
                } else {
                    self.evex_vmovdqu32_store_m(instr)
                }
            }
            Opcode::EvexVmovapsWpsVps | Opcode::EvexVmovapsWpsVpsKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu32_store_r(instr)
                } else {
                    self.evex_vmovaps_store_m(instr)
                }
            }
            Opcode::EvexVmovupdVpdWpd | Opcode::EvexVmovupdVpdWpdKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu64_load_r(instr)
                } else {
                    self.evex_vmovdqu64_load_m(instr)
                }
            }
            Opcode::EvexVmovapdVpdWpd | Opcode::EvexVmovapdVpdWpdKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu64_load_r(instr)
                } else {
                    self.evex_vmovaps_load_m(instr)
                }
            }
            Opcode::EvexVmovupdWpdVpd | Opcode::EvexVmovupdWpdVpdKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu64_store_r(instr)
                } else {
                    self.evex_vmovdqu64_store_m(instr)
                }
            }
            Opcode::EvexVmovapdWpdVpd | Opcode::EvexVmovapdWpdVpdKmask => {
                if instr.mod_c0() {
                    self.evex_vmovdqu64_store_r(instr)
                } else {
                    self.evex_vmovaps_store_m(instr)
                }
            }
            // VMOVNT* are memory-only and unmasked, but otherwise the aligned
            // full-vector move. Bochs routes them to VMOVAPS_*psM.
            Opcode::EvexVmovntdqaVdqMdq => self.evex_vmovaps_load_m(instr),
            Opcode::EvexVmovntdqMdqVdq
            | Opcode::EvexVmovntpsMpsVps
            | Opcode::EvexVmovntpdMpdVpd => self.evex_vmovaps_store_m(instr),
            // The FP gathers are bit-identical to the integer ones: the
            // element width, not the interpretation, is all that matters.
            Opcode::EvexVgatherdpsVpsVsib => self.evex_vpgatherdd(instr),
            Opcode::EvexVgatherdpdVpdVsib => self.evex_vpgatherdq(instr),
            Opcode::EvexVgatherqpsVpsVsib => self.evex_vpgatherqd(instr),
            Opcode::EvexVgatherqpdVpdVsib => self.evex_vpgatherqq(instr),

            // --- EVEX FP scalar (avx512_scalar.rs) ---
            Opcode::EvexVaddssVssHpsWss | Opcode::EvexVaddssVssHpsWssKmask => {
                self.evex_vaddss(instr)
            }
            Opcode::EvexVaddsdVsdHpdWsd | Opcode::EvexVaddsdVsdHpdWsdKmask => {
                self.evex_vaddsd(instr)
            }
            Opcode::EvexVsubssVssHpsWss | Opcode::EvexVsubssVssHpsWssKmask => {
                self.evex_vsubss(instr)
            }
            Opcode::EvexVsubsdVsdHpdWsd | Opcode::EvexVsubsdVsdHpdWsdKmask => {
                self.evex_vsubsd(instr)
            }
            Opcode::EvexVmulssVssHpsWss | Opcode::EvexVmulssVssHpsWssKmask => {
                self.evex_vmulss(instr)
            }
            Opcode::EvexVmulsdVsdHpdWsd | Opcode::EvexVmulsdVsdHpdWsdKmask => {
                self.evex_vmulsd(instr)
            }
            Opcode::EvexVdivssVssHpsWss | Opcode::EvexVdivssVssHpsWssKmask => {
                self.evex_vdivss(instr)
            }
            Opcode::EvexVdivsdVsdHpdWsd | Opcode::EvexVdivsdVsdHpdWsdKmask => {
                self.evex_vdivsd(instr)
            }
            Opcode::EvexVminssVssHpsWss | Opcode::EvexVminssVssHpsWssKmask => {
                self.evex_vminss(instr)
            }
            Opcode::EvexVminsdVsdHpdWsd | Opcode::EvexVminsdVsdHpdWsdKmask => {
                self.evex_vminsd(instr)
            }
            Opcode::EvexVmaxssVssHpsWss | Opcode::EvexVmaxssVssHpsWssKmask => {
                self.evex_vmaxss(instr)
            }
            Opcode::EvexVmaxsdVsdHpdWsd | Opcode::EvexVmaxsdVsdHpdWsdKmask => {
                self.evex_vmaxsd(instr)
            }
            Opcode::EvexVsqrtssVssHpsWss | Opcode::EvexVsqrtssVssHpsWssKmask => {
                self.evex_vsqrtss(instr)
            }
            Opcode::EvexVsqrtsdVsdHpdWsd | Opcode::EvexVsqrtsdVsdHpdWsdKmask => {
                self.evex_vsqrtsd(instr)
            }
            // VMOVSS/VMOVSD load/store
            Opcode::EvexVmovssVssWss
            | Opcode::EvexVmovssVssWssKmask
            | Opcode::EvexVmovssVssHpsWss
            | Opcode::EvexVmovssVssHpsWssKmask => self.evex_vmovss_load(instr),
            Opcode::EvexVmovssWssVss
            | Opcode::EvexVmovssWssVssKmask
            | Opcode::EvexVmovssWssHpsVss
            | Opcode::EvexVmovssWssHpsVssKmask => self.evex_vmovss_store(instr),
            Opcode::EvexVmovsdVsdWsd
            | Opcode::EvexVmovsdVsdWsdKmask
            | Opcode::EvexVmovsdVsdHpdWsd
            | Opcode::EvexVmovsdVsdHpdWsdKmask => self.evex_vmovsd_load(instr),
            Opcode::EvexVmovsdWsdVsd
            | Opcode::EvexVmovsdWsdVsdKmask
            | Opcode::EvexVmovsdWsdHpdVsd
            | Opcode::EvexVmovsdWsdHpdVsdKmask => self.evex_vmovsd_store(instr),

            // Packed FP arithmetic (EVEX)
            Opcode::EvexVaddpsVpsHpsWps | Opcode::EvexVaddpsVpsHpsWpsKmask => {
                self.evex_vaddps(instr)
            }
            Opcode::EvexVaddpdVpdHpdWpd | Opcode::EvexVaddpdVpdHpdWpdKmask => {
                self.evex_vaddpd(instr)
            }
            Opcode::EvexVsubpsVpsHpsWps | Opcode::EvexVsubpsVpsHpsWpsKmask => {
                self.evex_vsubps(instr)
            }
            Opcode::EvexVsubpdVpdHpdWpd | Opcode::EvexVsubpdVpdHpdWpdKmask => {
                self.evex_vsubpd(instr)
            }
            Opcode::EvexVmulpsVpsHpsWps | Opcode::EvexVmulpsVpsHpsWpsKmask => {
                self.evex_vmulps(instr)
            }
            Opcode::EvexVmulpdVpdHpdWpd | Opcode::EvexVmulpdVpdHpdWpdKmask => {
                self.evex_vmulpd(instr)
            }
            Opcode::EvexVdivpsVpsHpsWps | Opcode::EvexVdivpsVpsHpsWpsKmask => {
                self.evex_vdivps(instr)
            }
            Opcode::EvexVdivpdVpdHpdWpd | Opcode::EvexVdivpdVpdHpdWpdKmask => {
                self.evex_vdivpd(instr)
            }
            Opcode::EvexVmaxpsVpsHpsWps | Opcode::EvexVmaxpsVpsHpsWpsKmask => {
                self.evex_vmaxps(instr)
            }
            Opcode::EvexVmaxpdVpdHpdWpd | Opcode::EvexVmaxpdVpdHpdWpdKmask => {
                self.evex_vmaxpd(instr)
            }
            Opcode::EvexVminpsVpsHpsWps | Opcode::EvexVminpsVpsHpsWpsKmask => {
                self.evex_vminps(instr)
            }
            Opcode::EvexVminpdVpdHpdWpd | Opcode::EvexVminpdVpdHpdWpdKmask => {
                self.evex_vminpd(instr)
            }
            Opcode::EvexVsqrtpsVpsWps | Opcode::EvexVsqrtpsVpsWpsKmask => self.evex_vsqrtps(instr),
            Opcode::EvexVsqrtpdVpdWpd | Opcode::EvexVsqrtpdVpdWpdKmask => self.evex_vsqrtpd(instr),
            // Scalar FP: already wired above (lines ~3068-3081)

            // --- EVEX FP conversions (avx512_cvt.rs) ---
            Opcode::EvexVcvtdq2psVpsWdq | Opcode::EvexVcvtdq2psVpsWdqKmask => {
                self.evex_vcvtdq2ps(instr)
            }
            Opcode::EvexVcvtps2dqVdqWps | Opcode::EvexVcvtps2dqVdqWpsKmask => {
                self.evex_vcvtps2dq(instr)
            }
            Opcode::EvexVcvttps2dqVdqWps | Opcode::EvexVcvttps2dqVdqWpsKmask => {
                self.evex_vcvttps2dq(instr)
            }
            Opcode::EvexVcvtdq2pdVpdWdq | Opcode::EvexVcvtdq2pdVpdWdqKmask => {
                self.evex_vcvtdq2pd(instr)
            }
            Opcode::EvexVcvtpd2dqVdqWpd | Opcode::EvexVcvtpd2dqVdqWpdKmask => {
                self.evex_vcvtpd2dq(instr)
            }
            Opcode::EvexVcvttpd2dqVdqWpd | Opcode::EvexVcvttpd2dqVdqWpdKmask => {
                self.evex_vcvttpd2dq(instr)
            }
            Opcode::EvexVcvtps2pdVpdWps | Opcode::EvexVcvtps2pdVpdWpsKmask => {
                self.evex_vcvtps2pd(instr)
            }
            Opcode::EvexVcvtpd2psVpsWpd | Opcode::EvexVcvtpd2psVpsWpdKmask => {
                self.evex_vcvtpd2ps(instr)
            }
            Opcode::EvexVcvtudq2psVpsWdq | Opcode::EvexVcvtudq2psVpsWdqKmask => {
                self.evex_vcvtudq2ps(instr)
            }
            Opcode::EvexVcvtps2udqVdqWps | Opcode::EvexVcvtps2udqVdqWpsKmask => {
                self.evex_vcvtps2udq(instr)
            }
            Opcode::EvexVcvttps2udqVdqWps | Opcode::EvexVcvttps2udqVdqWpsKmask => {
                self.evex_vcvttps2udq(instr)
            }

            // --- VEX FMA3 (avx.rs) ---
            Opcode::Vfmaddsub132psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F132, VexPackedFmaOp::FmaddSub)
            }
            Opcode::Vfmaddsub132pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F132, VexPackedFmaOp::FmaddSub)
            }
            Opcode::Vfmsubadd132psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F132, VexPackedFmaOp::FmsubAdd)
            }
            Opcode::Vfmsubadd132pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F132, VexPackedFmaOp::FmsubAdd)
            }
            Opcode::Vfmadd132psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F132, VexPackedFmaOp::Fmadd)
            }
            Opcode::Vfmadd132pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F132, VexPackedFmaOp::Fmadd)
            }
            Opcode::Vfmadd132ssVpsHssWss => {
                self.vex_fma_scalar_ss(instr, VexFmaForm::F132, VexScalarFmaOp::Fmadd)
            }
            Opcode::Vfmadd132sdVpdHsdWsd => {
                self.vex_fma_scalar_sd(instr, VexFmaForm::F132, VexScalarFmaOp::Fmadd)
            }
            Opcode::Vfmsub132psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F132, VexPackedFmaOp::Fmsub)
            }
            Opcode::Vfmsub132pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F132, VexPackedFmaOp::Fmsub)
            }
            Opcode::Vfmsub132ssVpsHssWss => {
                self.vex_fma_scalar_ss(instr, VexFmaForm::F132, VexScalarFmaOp::Fmsub)
            }
            Opcode::Vfmsub132sdVpdHsdWsd => {
                self.vex_fma_scalar_sd(instr, VexFmaForm::F132, VexScalarFmaOp::Fmsub)
            }
            Opcode::Vfnmadd132psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F132, VexPackedFmaOp::Fnmadd)
            }
            Opcode::Vfnmadd132pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F132, VexPackedFmaOp::Fnmadd)
            }
            Opcode::Vfnmadd132ssVpsHssWss => {
                self.vex_fma_scalar_ss(instr, VexFmaForm::F132, VexScalarFmaOp::Fnmadd)
            }
            Opcode::Vfnmadd132sdVpdHsdWsd => {
                self.vex_fma_scalar_sd(instr, VexFmaForm::F132, VexScalarFmaOp::Fnmadd)
            }
            Opcode::Vfnmsub132psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F132, VexPackedFmaOp::Fnmsub)
            }
            Opcode::Vfnmsub132pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F132, VexPackedFmaOp::Fnmsub)
            }
            Opcode::Vfnmsub132ssVpsHssWss => {
                self.vex_fma_scalar_ss(instr, VexFmaForm::F132, VexScalarFmaOp::Fnmsub)
            }
            Opcode::Vfnmsub132sdVpdHsdWsd => {
                self.vex_fma_scalar_sd(instr, VexFmaForm::F132, VexScalarFmaOp::Fnmsub)
            }
            Opcode::Vfmaddsub213psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F213, VexPackedFmaOp::FmaddSub)
            }
            Opcode::Vfmaddsub213pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F213, VexPackedFmaOp::FmaddSub)
            }
            Opcode::Vfmsubadd213psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F213, VexPackedFmaOp::FmsubAdd)
            }
            Opcode::Vfmsubadd213pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F213, VexPackedFmaOp::FmsubAdd)
            }
            Opcode::Vfmadd213psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F213, VexPackedFmaOp::Fmadd)
            }
            Opcode::Vfmadd213pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F213, VexPackedFmaOp::Fmadd)
            }
            Opcode::Vfmadd213ssVpsHssWss => {
                self.vex_fma_scalar_ss(instr, VexFmaForm::F213, VexScalarFmaOp::Fmadd)
            }
            Opcode::Vfmadd213sdVpdHsdWsd => {
                self.vex_fma_scalar_sd(instr, VexFmaForm::F213, VexScalarFmaOp::Fmadd)
            }
            Opcode::Vfmsub213psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F213, VexPackedFmaOp::Fmsub)
            }
            Opcode::Vfmsub213pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F213, VexPackedFmaOp::Fmsub)
            }
            Opcode::Vfmsub213ssVpsHssWss => {
                self.vex_fma_scalar_ss(instr, VexFmaForm::F213, VexScalarFmaOp::Fmsub)
            }
            Opcode::Vfmsub213sdVpdHsdWsd => {
                self.vex_fma_scalar_sd(instr, VexFmaForm::F213, VexScalarFmaOp::Fmsub)
            }
            Opcode::Vfnmadd213psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F213, VexPackedFmaOp::Fnmadd)
            }
            Opcode::Vfnmadd213pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F213, VexPackedFmaOp::Fnmadd)
            }
            Opcode::Vfnmadd213ssVpsHssWss => {
                self.vex_fma_scalar_ss(instr, VexFmaForm::F213, VexScalarFmaOp::Fnmadd)
            }
            Opcode::Vfnmadd213sdVpdHsdWsd => {
                self.vex_fma_scalar_sd(instr, VexFmaForm::F213, VexScalarFmaOp::Fnmadd)
            }
            Opcode::Vfnmsub213psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F213, VexPackedFmaOp::Fnmsub)
            }
            Opcode::Vfnmsub213pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F213, VexPackedFmaOp::Fnmsub)
            }
            Opcode::Vfnmsub213ssVpsHssWss => {
                self.vex_fma_scalar_ss(instr, VexFmaForm::F213, VexScalarFmaOp::Fnmsub)
            }
            Opcode::Vfnmsub213sdVpdHsdWsd => {
                self.vex_fma_scalar_sd(instr, VexFmaForm::F213, VexScalarFmaOp::Fnmsub)
            }
            Opcode::Vfmaddsub231psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F231, VexPackedFmaOp::FmaddSub)
            }
            Opcode::Vfmaddsub231pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F231, VexPackedFmaOp::FmaddSub)
            }
            Opcode::Vfmsubadd231psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F231, VexPackedFmaOp::FmsubAdd)
            }
            Opcode::Vfmsubadd231pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F231, VexPackedFmaOp::FmsubAdd)
            }
            Opcode::Vfmadd231psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F231, VexPackedFmaOp::Fmadd)
            }
            Opcode::Vfmadd231pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F231, VexPackedFmaOp::Fmadd)
            }
            Opcode::Vfmadd231ssVpsHssWss => {
                self.vex_fma_scalar_ss(instr, VexFmaForm::F231, VexScalarFmaOp::Fmadd)
            }
            Opcode::Vfmadd231sdVpdHsdWsd => {
                self.vex_fma_scalar_sd(instr, VexFmaForm::F231, VexScalarFmaOp::Fmadd)
            }
            Opcode::Vfmsub231psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F231, VexPackedFmaOp::Fmsub)
            }
            Opcode::Vfmsub231pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F231, VexPackedFmaOp::Fmsub)
            }
            Opcode::Vfmsub231ssVpsHssWss => {
                self.vex_fma_scalar_ss(instr, VexFmaForm::F231, VexScalarFmaOp::Fmsub)
            }
            Opcode::Vfmsub231sdVpdHsdWsd => {
                self.vex_fma_scalar_sd(instr, VexFmaForm::F231, VexScalarFmaOp::Fmsub)
            }
            Opcode::Vfnmadd231psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F231, VexPackedFmaOp::Fnmadd)
            }
            Opcode::Vfnmadd231pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F231, VexPackedFmaOp::Fnmadd)
            }
            Opcode::Vfnmadd231ssVpsHssWss => {
                self.vex_fma_scalar_ss(instr, VexFmaForm::F231, VexScalarFmaOp::Fnmadd)
            }
            Opcode::Vfnmadd231sdVpdHsdWsd => {
                self.vex_fma_scalar_sd(instr, VexFmaForm::F231, VexScalarFmaOp::Fnmadd)
            }
            Opcode::Vfnmsub231psVpsHpsWps => {
                self.vex_fma_packed_ps(instr, VexFmaForm::F231, VexPackedFmaOp::Fnmsub)
            }
            Opcode::Vfnmsub231pdVpdHpdWpd => {
                self.vex_fma_packed_pd(instr, VexFmaForm::F231, VexPackedFmaOp::Fnmsub)
            }
            Opcode::Vfnmsub231ssVpsHssWss => {
                self.vex_fma_scalar_ss(instr, VexFmaForm::F231, VexScalarFmaOp::Fnmsub)
            }
            Opcode::Vfnmsub231sdVpdHsdWsd => {
                self.vex_fma_scalar_sd(instr, VexFmaForm::F231, VexScalarFmaOp::Fnmsub)
            }

            // --- EVEX FMA (avx512_fma.rs) ---
            Opcode::EvexVfmadd132psVpsHpsWps | Opcode::EvexVfmadd132psVpsHpsWpsKmask => {
                self.evex_vfmadd132ps(instr)
            }
            Opcode::EvexVfmadd132pdVpdHpdWpd | Opcode::EvexVfmadd132pdVpdHpdWpdKmask => {
                self.evex_vfmadd132pd(instr)
            }
            Opcode::EvexVfmadd213psVpsHpsWps | Opcode::EvexVfmadd213psVpsHpsWpsKmask => {
                self.evex_vfmadd213ps(instr)
            }
            Opcode::EvexVfmadd213pdVpdHpdWpd | Opcode::EvexVfmadd213pdVpdHpdWpdKmask => {
                self.evex_vfmadd213pd(instr)
            }
            Opcode::EvexVfmadd231psVpsHpsWps | Opcode::EvexVfmadd231psVpsHpsWpsKmask => {
                self.evex_vfmadd231ps(instr)
            }
            Opcode::EvexVfmadd231pdVpdHpdWpd | Opcode::EvexVfmadd231pdVpdHpdWpdKmask => {
                self.evex_vfmadd231pd(instr)
            }
            Opcode::EvexVfmsub132psVpsHpsWps | Opcode::EvexVfmsub132psVpsHpsWpsKmask => {
                self.evex_vfmsub132ps(instr)
            }
            Opcode::EvexVfmsub132pdVpdHpdWpd | Opcode::EvexVfmsub132pdVpdHpdWpdKmask => {
                self.evex_vfmsub132pd(instr)
            }
            Opcode::EvexVfmsub213psVpsHpsWps | Opcode::EvexVfmsub213psVpsHpsWpsKmask => {
                self.evex_vfmsub213ps(instr)
            }
            Opcode::EvexVfmsub213pdVpdHpdWpd | Opcode::EvexVfmsub213pdVpdHpdWpdKmask => {
                self.evex_vfmsub213pd(instr)
            }
            Opcode::EvexVfmsub231psVpsHpsWps | Opcode::EvexVfmsub231psVpsHpsWpsKmask => {
                self.evex_vfmsub231ps(instr)
            }
            Opcode::EvexVfmsub231pdVpdHpdWpd | Opcode::EvexVfmsub231pdVpdHpdWpdKmask => {
                self.evex_vfmsub231pd(instr)
            }
            Opcode::EvexVfnmadd132psVpsHpsWps | Opcode::EvexVfnmadd132psVpsHpsWpsKmask => {
                self.evex_vfnmadd132ps(instr)
            }
            Opcode::EvexVfnmadd132pdVpdHpdWpd | Opcode::EvexVfnmadd132pdVpdHpdWpdKmask => {
                self.evex_vfnmadd132pd(instr)
            }
            Opcode::EvexVfnmadd213psVpsHpsWps | Opcode::EvexVfnmadd213psVpsHpsWpsKmask => {
                self.evex_vfnmadd213ps(instr)
            }
            Opcode::EvexVfnmadd213pdVpdHpdWpd | Opcode::EvexVfnmadd213pdVpdHpdWpdKmask => {
                self.evex_vfnmadd213pd(instr)
            }
            Opcode::EvexVfnmadd231psVpsHpsWps | Opcode::EvexVfnmadd231psVpsHpsWpsKmask => {
                self.evex_vfnmadd231ps(instr)
            }
            Opcode::EvexVfnmadd231pdVpdHpdWpd | Opcode::EvexVfnmadd231pdVpdHpdWpdKmask => {
                self.evex_vfnmadd231pd(instr)
            }
            Opcode::EvexVfnmsub132psVpsHpsWps | Opcode::EvexVfnmsub132psVpsHpsWpsKmask => {
                self.evex_vfnmsub132ps(instr)
            }
            Opcode::EvexVfnmsub132pdVpdHpdWpd | Opcode::EvexVfnmsub132pdVpdHpdWpdKmask => {
                self.evex_vfnmsub132pd(instr)
            }
            Opcode::EvexVfnmsub213psVpsHpsWps | Opcode::EvexVfnmsub213psVpsHpsWpsKmask => {
                self.evex_vfnmsub213ps(instr)
            }
            Opcode::EvexVfnmsub213pdVpdHpdWpd | Opcode::EvexVfnmsub213pdVpdHpdWpdKmask => {
                self.evex_vfnmsub213pd(instr)
            }
            Opcode::EvexVfnmsub231psVpsHpsWps | Opcode::EvexVfnmsub231psVpsHpsWpsKmask => {
                self.evex_vfnmsub231ps(instr)
            }
            Opcode::EvexVfnmsub231pdVpdHpdWpd | Opcode::EvexVfnmsub231pdVpdHpdWpdKmask => {
                self.evex_vfnmsub231pd(instr)
            }
            // --- EVEX alternating add/sub FMA (avx512_fma.rs) ---
            Opcode::EvexVfmaddsub132psVpsHpsWps | Opcode::EvexVfmaddsub132psVpsHpsWpsKmask => {
                self.evex_vfmaddsub132ps(instr)
            }
            Opcode::EvexVfmaddsub132pdVpdHpdWpd | Opcode::EvexVfmaddsub132pdVpdHpdWpdKmask => {
                self.evex_vfmaddsub132pd(instr)
            }
            Opcode::EvexVfmaddsub213psVpsHpsWps | Opcode::EvexVfmaddsub213psVpsHpsWpsKmask => {
                self.evex_vfmaddsub213ps(instr)
            }
            Opcode::EvexVfmaddsub213pdVpdHpdWpd | Opcode::EvexVfmaddsub213pdVpdHpdWpdKmask => {
                self.evex_vfmaddsub213pd(instr)
            }
            Opcode::EvexVfmaddsub231psVpsHpsWps | Opcode::EvexVfmaddsub231psVpsHpsWpsKmask => {
                self.evex_vfmaddsub231ps(instr)
            }
            Opcode::EvexVfmaddsub231pdVpdHpdWpd | Opcode::EvexVfmaddsub231pdVpdHpdWpdKmask => {
                self.evex_vfmaddsub231pd(instr)
            }
            Opcode::EvexVfmsubadd132psVpsHpsWps | Opcode::EvexVfmsubadd132psVpsHpsWpsKmask => {
                self.evex_vfmsubadd132ps(instr)
            }
            Opcode::EvexVfmsubadd132pdVpdHpdWpd | Opcode::EvexVfmsubadd132pdVpdHpdWpdKmask => {
                self.evex_vfmsubadd132pd(instr)
            }
            Opcode::EvexVfmsubadd213psVpsHpsWps | Opcode::EvexVfmsubadd213psVpsHpsWpsKmask => {
                self.evex_vfmsubadd213ps(instr)
            }
            Opcode::EvexVfmsubadd213pdVpdHpdWpd | Opcode::EvexVfmsubadd213pdVpdHpdWpdKmask => {
                self.evex_vfmsubadd213pd(instr)
            }
            Opcode::EvexVfmsubadd231psVpsHpsWps | Opcode::EvexVfmsubadd231psVpsHpsWpsKmask => {
                self.evex_vfmsubadd231ps(instr)
            }
            Opcode::EvexVfmsubadd231pdVpdHpdWpd | Opcode::EvexVfmsubadd231pdVpdHpdWpdKmask => {
                self.evex_vfmsubadd231pd(instr)
            }

            // --- EVEX FP compare (avx512_cmp.rs) ---
            Opcode::EvexVcmppsKgwHpsWpsIb => {
                if instr.mod_c0() {
                    self.evex_vcmpps_r(instr)
                } else {
                    self.evex_vcmpps_m(instr)
                }
            }
            Opcode::EvexVcmppdKgbHpdWpdIb => {
                if instr.mod_c0() {
                    self.evex_vcmppd_r(instr)
                } else {
                    self.evex_vcmppd_m(instr)
                }
            }
            Opcode::EvexVptestmdKgwHdqWdq => {
                if instr.mod_c0() {
                    self.evex_vptestmd_r(instr)
                } else {
                    self.evex_vptestmd_m(instr)
                }
            }
            Opcode::EvexVptestmqKgbHdqWdq => {
                if instr.mod_c0() {
                    self.evex_vptestmq_r(instr)
                } else {
                    self.evex_vptestmq_m(instr)
                }
            }
            Opcode::EvexVptestnmdKgwHdqWdq => {
                if instr.mod_c0() {
                    self.evex_vptestnmd_r(instr)
                } else {
                    self.evex_vptestnmd_m(instr)
                }
            }
            Opcode::EvexVptestnmqKgbHdqWdq => {
                if instr.mod_c0() {
                    self.evex_vptestnmq_r(instr)
                } else {
                    self.evex_vptestnmq_m(instr)
                }
            }
            Opcode::EvexVpmovm2dVdqKew => self.evex_vpmovm2d(instr),
            Opcode::EvexVpmovm2qVdqKeb => self.evex_vpmovm2q(instr),
            Opcode::EvexVpmovd2mKgwWdq => self.evex_vpmovd2m(instr),
            Opcode::EvexVpmovq2mKgbWdq => self.evex_vpmovq2m(instr),

            // --- EVEX BW byte/word ops (avx512_bw.rs) ---
            Opcode::EvexVpaddbVdqHdqWdq | Opcode::EvexVpaddbVdqHdqWdqKmask => {
                self.evex_vpaddb(instr)
            }
            Opcode::EvexVpaddwVdqHdqWdq | Opcode::EvexVpaddwVdqHdqWdqKmask => {
                self.evex_vpaddw(instr)
            }
            Opcode::EvexVpsubbVdqHdqWdq | Opcode::EvexVpsubbVdqHdqWdqKmask => {
                self.evex_vpsubb(instr)
            }
            Opcode::EvexVpsubwVdqHdqWdq | Opcode::EvexVpsubwVdqHdqWdqKmask => {
                self.evex_vpsubw(instr)
            }

            // --- AVX512_BW word shifts (avx512_bw.rs) ---
            Opcode::EvexVpsrlwVdqHdqWdq | Opcode::EvexVpsrlwVdqHdqWdqKmask => {
                self.evex_vpsrlw_reg(instr)
            }
            Opcode::EvexVpsrlwUdqIb | Opcode::EvexVpsrlwUdqIbKmask => self.evex_vpsrlw_imm(instr),
            Opcode::EvexVpsrawVdqHdqWdq | Opcode::EvexVpsrawVdqHdqWdqKmask => {
                self.evex_vpsraw_reg(instr)
            }
            Opcode::EvexVpsrawUdqIb | Opcode::EvexVpsrawUdqIbKmask => self.evex_vpsraw_imm(instr),
            Opcode::EvexVpsllwVdqHdqWdq | Opcode::EvexVpsllwVdqHdqWdqKmask => {
                self.evex_vpsllw_reg(instr)
            }
            Opcode::EvexVpsllwUdqIb | Opcode::EvexVpsllwUdqIbKmask => self.evex_vpsllw_imm(instr),
            Opcode::EvexVpsrlvwVdqHdqWdq | Opcode::EvexVpsrlvwVdqHdqWdqKmask => {
                self.evex_vpsrlvw(instr)
            }
            Opcode::EvexVpsravwVdqHdqWdq | Opcode::EvexVpsravwVdqHdqWdqKmask => {
                self.evex_vpsravw(instr)
            }
            Opcode::EvexVpsllvwVdqHdqWdq | Opcode::EvexVpsllvwVdqHdqWdqKmask => {
                self.evex_vpsllvw(instr)
            }

            // --- AVX512_BW saturating / min-max / pack / abs (avx512_bw.rs) ---
            Opcode::EvexVpaddsbVdqHdqWdq | Opcode::EvexVpaddsbVdqHdqWdqKmask => {
                self.evex_vpaddsb(instr)
            }
            Opcode::EvexVpaddswVdqHdqWdq | Opcode::EvexVpaddswVdqHdqWdqKmask => {
                self.evex_vpaddsw(instr)
            }
            Opcode::EvexVpaddusbVdqHdqWdq | Opcode::EvexVpaddusbVdqHdqWdqKmask => {
                self.evex_vpaddusb(instr)
            }
            Opcode::EvexVpadduswVdqHdqWdq | Opcode::EvexVpadduswVdqHdqWdqKmask => {
                self.evex_vpaddusw(instr)
            }
            Opcode::EvexVpsubsbVdqHdqWdq | Opcode::EvexVpsubsbVdqHdqWdqKmask => {
                self.evex_vpsubsb(instr)
            }
            Opcode::EvexVpsubswVdqHdqWdq | Opcode::EvexVpsubswVdqHdqWdqKmask => {
                self.evex_vpsubsw(instr)
            }
            Opcode::EvexVpsubusbVdqHdqWdq | Opcode::EvexVpsubusbVdqHdqWdqKmask => {
                self.evex_vpsubusb(instr)
            }
            Opcode::EvexVpsubuswVdqHdqWdq | Opcode::EvexVpsubuswVdqHdqWdqKmask => {
                self.evex_vpsubusw(instr)
            }
            Opcode::EvexVpminsbVdqHdqWdq | Opcode::EvexVpminsbVdqHdqWdqKmask => {
                self.evex_vpminsb(instr)
            }
            Opcode::EvexVpmaxsbVdqHdqWdq | Opcode::EvexVpmaxsbVdqHdqWdqKmask => {
                self.evex_vpmaxsb(instr)
            }
            Opcode::EvexVpminuwVdqHdqWdq | Opcode::EvexVpminuwVdqHdqWdqKmask => {
                self.evex_vpminuw(instr)
            }
            Opcode::EvexVpmaxuwVdqHdqWdq | Opcode::EvexVpmaxuwVdqHdqWdqKmask => {
                self.evex_vpmaxuw(instr)
            }
            Opcode::EvexVpmulhrswVdqHdqWdq | Opcode::EvexVpmulhrswVdqHdqWdqKmask => {
                self.evex_vpmulhrsw(instr)
            }
            Opcode::EvexVpacksswbVdqHdqWdq | Opcode::EvexVpacksswbVdqHdqWdqKmask => {
                self.evex_vpacksswb(instr)
            }
            Opcode::EvexVpackuswbVdqHdqWdq | Opcode::EvexVpackuswbVdqHdqWdqKmask => {
                self.evex_vpackuswb(instr)
            }
            Opcode::EvexVpabsbVdqWdq | Opcode::EvexVpabsbVdqWdqKmask => self.evex_vpabsb(instr),
            Opcode::EvexVpabswVdqWdq | Opcode::EvexVpabswVdqWdqKmask => self.evex_vpabsw(instr),
            Opcode::EvexVpmullwVdqHdqWdq | Opcode::EvexVpmullwVdqHdqWdqKmask => {
                self.evex_vpmullw(instr)
            }
            Opcode::EvexVpavgbVdqHdqWdq | Opcode::EvexVpavgbVdqHdqWdqKmask => {
                self.evex_vpavgb(instr)
            }
            Opcode::EvexVpavgwVdqHdqWdq | Opcode::EvexVpavgwVdqHdqWdqKmask => {
                self.evex_vpavgw(instr)
            }
            Opcode::EvexVpmaxubVdqHdqWdq | Opcode::EvexVpmaxubVdqHdqWdqKmask => {
                self.evex_vpmaxub(instr)
            }
            Opcode::EvexVpminubVdqHdqWdq | Opcode::EvexVpminubVdqHdqWdqKmask => {
                self.evex_vpminub(instr)
            }
            Opcode::EvexVpmaxswVdqHdqWdq | Opcode::EvexVpmaxswVdqHdqWdqKmask => {
                self.evex_vpmaxsw(instr)
            }
            Opcode::EvexVpminswVdqHdqWdq | Opcode::EvexVpminswVdqHdqWdqKmask => {
                self.evex_vpminsw(instr)
            }
            Opcode::EvexVpackssdwVdqHdqWdq | Opcode::EvexVpackssdwVdqHdqWdqKmask => {
                self.evex_vpackssdw(instr)
            }
            Opcode::EvexVpackusdwVdqHdqWdq | Opcode::EvexVpackusdwVdqHdqWdqKmask => {
                self.evex_vpackusdw(instr)
            }
            Opcode::EvexVpunpcklbwVdqHdqWdq | Opcode::EvexVpunpcklbwVdqHdqWdqKmask => {
                self.evex_vpunpcklbw(instr)
            }
            Opcode::EvexVpunpckhbwVdqHdqWdq | Opcode::EvexVpunpckhbwVdqHdqWdqKmask => {
                self.evex_vpunpckhbw(instr)
            }
            Opcode::EvexVpunpcklwdVdqHdqWdq | Opcode::EvexVpunpcklwdVdqHdqWdqKmask => {
                self.evex_vpunpcklwd(instr)
            }
            Opcode::EvexVpunpckhwdVdqHdqWdq | Opcode::EvexVpunpckhwdVdqHdqWdqKmask => {
                self.evex_vpunpckhwd(instr)
            }

            // --- EVEX integer (avx512_int.rs) ---
            Opcode::EvexVpmuldqVdqHdqWdq | Opcode::EvexVpmuldqVdqHdqWdqKmask => {
                self.evex_vpmuldq(instr)
            }
            Opcode::EvexVpmulhuwVdqHdqWdq | Opcode::EvexVpmulhuwVdqHdqWdqKmask => {
                self.evex_vpmulhuw(instr)
            }
            Opcode::EvexVpmulhwVdqHdqWdq | Opcode::EvexVpmulhwVdqHdqWdqKmask => {
                self.evex_vpmulhw(instr)
            }
            Opcode::EvexVpmaddwdVdqHdqWdq | Opcode::EvexVpmaddwdVdqHdqWdqKmask => {
                self.evex_vpmaddwd(instr)
            }
            Opcode::EvexVpmaddubswVdqHdqWdq | Opcode::EvexVpmaddubswVdqHdqWdqKmask => {
                self.evex_vpmaddubsw(instr)
            }
            Opcode::EvexVpsadbwVdqHdqWdq => self.evex_vpsadbw(instr),
            Opcode::EvexVpminudVdqHdqWdq | Opcode::EvexVpminudVdqHdqWdqKmask => {
                self.evex_vpminud(instr)
            }
            Opcode::EvexVpmaxudVdqHdqWdq | Opcode::EvexVpmaxudVdqHdqWdqKmask => {
                self.evex_vpmaxud(instr)
            }
            Opcode::EvexVpminuqVdqHdqWdq | Opcode::EvexVpminuqVdqHdqWdqKmask => {
                self.evex_vpminuq(instr)
            }
            Opcode::EvexVpmaxuqVdqHdqWdq | Opcode::EvexVpmaxuqVdqHdqWdqKmask => {
                self.evex_vpmaxuq(instr)
            }
            Opcode::EvexVpminsqVdqHdqWdq | Opcode::EvexVpminsqVdqHdqWdqKmask => {
                self.evex_vpminsq(instr)
            }
            Opcode::EvexVpmaxsqVdqHdqWdq | Opcode::EvexVpmaxsqVdqHdqWdqKmask => {
                self.evex_vpmaxsq(instr)
            }

            // --- EVEX rounding/scale/getexp/getmant (avx512_round.rs) ---
            Opcode::EvexVrndscalepsVpsWpsIbKmask => self.evex_vrndscaleps(instr),
            Opcode::EvexVrndscalepdVpdWpdIbKmask => self.evex_vrndscalepd(instr),
            Opcode::EvexVrndscalessVssHpsWssIbKmask => self.evex_vrndscaless(instr),
            Opcode::EvexVrndscalesdVsdHpdWsdIbKmask => self.evex_vrndscalesd(instr),
            Opcode::EvexVscalefpsVpsHpsWps | Opcode::EvexVscalefpsVpsHpsWpsKmask => {
                self.evex_vscalefps(instr)
            }
            Opcode::EvexVscalefpdVpdHpdWpd | Opcode::EvexVscalefpdVpdHpdWpdKmask => {
                self.evex_vscalefpd(instr)
            }
            Opcode::EvexVgetexppsVpsWps | Opcode::EvexVgetexppsVpsWpsKmask => {
                self.evex_vgetexpps(instr)
            }
            Opcode::EvexVgetexppdVpdWpd | Opcode::EvexVgetexppdVpdWpdKmask => {
                self.evex_vgetexppd(instr)
            }
            Opcode::EvexVgetmantpsVpsWpsIbKmask => self.evex_vgetmantps(instr),
            Opcode::EvexVgetmantpdVpdWpdIbKmask => self.evex_vgetmantpd(instr),

            // --- EVEX shuffle/permute (avx512_perm.rs) ---
            Opcode::EvexVshuff32x4VpsHpsWpsIbKmask => self.evex_vshuff32x4(instr),
            Opcode::EvexVshuff64x2VpdHpdWpdIbKmask => self.evex_vshuff64x2(instr),
            Opcode::EvexVshufi32x4VdqHdqWdqIbKmask => self.evex_vshuff32x4(instr),
            Opcode::EvexVshufi64x2VdqHdqWdqIbKmask => self.evex_vshuff64x2(instr),
            Opcode::EvexVpermilpsVpsWpsIb | Opcode::EvexVpermilpsVpsWpsIbKmask => {
                self.evex_vpermilps_imm(instr)
            }
            Opcode::EvexVpermilpdVpdWpdIb | Opcode::EvexVpermilpdVpdWpdIbKmask => {
                self.evex_vpermilpd_imm(instr)
            }
            Opcode::EvexVpermilpsVpsHpsWps | Opcode::EvexVpermilpsVpsHpsWpsKmask => {
                self.evex_vpermilps_reg(instr)
            }
            Opcode::EvexVpermpdVpdWpdIbKmask => self.evex_vpermpd_imm(instr),
            Opcode::EvexVpermpsVpsHpsWpsKmask => self.evex_vpermps(instr),
            Opcode::EvexVshufpsVpsHpsWpsIb | Opcode::EvexVshufpsVpsHpsWpsIbKmask => {
                self.evex_vshufps(instr)
            }
            Opcode::EvexVshufpdVpdHpdWpdIb | Opcode::EvexVshufpdVpdHpdWpdIbKmask => {
                self.evex_vshufpd(instr)
            }
            Opcode::EvexVunpcklpsVpsHpsWps | Opcode::EvexVunpcklpsVpsHpsWpsKmask => {
                self.evex_vunpcklps(instr)
            }
            Opcode::EvexVunpckhpsVpsHpsWps | Opcode::EvexVunpckhpsVpsHpsWpsKmask => {
                self.evex_vunpckhps(instr)
            }
            Opcode::EvexVunpcklpdVpdHpdWpd | Opcode::EvexVunpcklpdVpdHpdWpdKmask => {
                self.evex_vunpcklpd(instr)
            }
            Opcode::EvexVunpckhpdVpdHpdWpd | Opcode::EvexVunpckhpdVpdHpdWpdKmask => {
                self.evex_vunpckhpd(instr)
            }

            // --- EVEX insert/extract (avx512_insert.rs) ---
            Opcode::EvexVinserti64x2VdqHdqWdqIb | Opcode::EvexVinserti64x2VdqHdqWdqIbKmask => {
                self.evex_vinserti64x2(instr)
            }
            Opcode::EvexVinsertf64x2VpdHpdWpdIb | Opcode::EvexVinsertf64x2VpdHpdWpdIbKmask => {
                self.evex_vinsertf64x2(instr)
            }
            Opcode::EvexVinserti32x8VdqHdqWdqIb | Opcode::EvexVinserti32x8VdqHdqWdqIbKmask => {
                self.evex_vinserti32x8(instr)
            }
            Opcode::EvexVinsertf32x8VpsHpsWpsIb | Opcode::EvexVinsertf32x8VpsHpsWpsIbKmask => {
                self.evex_vinsertf32x8(instr)
            }
            Opcode::EvexVinserti64x4VdqHdqWdqIb | Opcode::EvexVinserti64x4VdqHdqWdqIbKmask => {
                self.evex_vinserti64x4(instr)
            }
            Opcode::EvexVinsertf64x4VpdHpdWpdIb | Opcode::EvexVinsertf64x4VpdHpdWpdIbKmask => {
                self.evex_vinsertf64x4(instr)
            }
            Opcode::EvexVextracti64x2WdqVdqIb | Opcode::EvexVextracti64x2WdqVdqIbKmask => {
                self.evex_vextracti64x2(instr)
            }
            Opcode::EvexVextractf64x2WpdVpdIb | Opcode::EvexVextractf64x2WpdVpdIbKmask => {
                self.evex_vextractf64x2(instr)
            }
            Opcode::EvexVextracti32x8WdqVdqIb | Opcode::EvexVextracti32x8WdqVdqIbKmask => {
                self.evex_vextracti32x8(instr)
            }
            Opcode::EvexVextractf32x8WpsVpsIb | Opcode::EvexVextractf32x8WpsVpsIbKmask => {
                self.evex_vextractf32x8(instr)
            }
            Opcode::EvexVextracti64x4WdqVdqIb | Opcode::EvexVextracti64x4WdqVdqIbKmask => {
                self.evex_vextracti64x4(instr)
            }
            Opcode::EvexVextractf64x4WpdVpdIb | Opcode::EvexVextractf64x4WpdVpdIbKmask => {
                self.evex_vextractf64x4(instr)
            }
            Opcode::EvexVextractpsEdVpsIb => self.evex_vextractps(instr),

            // --- EVEX broadcast (avx512_bcast.rs) ---
            Opcode::EvexVbroadcastssVpsWss | Opcode::EvexVbroadcastssVpsWssKmask => {
                self.evex_vbroadcastss(instr)
            }
            Opcode::EvexVbroadcastsdVpdWsd | Opcode::EvexVbroadcastsdVpdWsdKmask => {
                self.evex_vbroadcastsd(instr)
            }
            Opcode::EvexVbroadcasti32x4VdqWdq | Opcode::EvexVbroadcasti32x4VdqWdqKmask => {
                self.evex_vbroadcasti32x4(instr)
            }
            Opcode::EvexVbroadcastf32x4VpsWps | Opcode::EvexVbroadcastf32x4VpsWpsKmask => {
                self.evex_vbroadcastf32x4(instr)
            }
            Opcode::EvexVbroadcasti64x2VdqWdq | Opcode::EvexVbroadcasti64x2VdqWdqKmask => {
                self.evex_vbroadcasti64x2(instr)
            }
            Opcode::EvexVbroadcastf64x2VpdWpd | Opcode::EvexVbroadcastf64x2VpdWpdKmask => {
                self.evex_vbroadcastf64x2(instr)
            }
            Opcode::EvexVbroadcasti32x8VdqWdq | Opcode::EvexVbroadcasti32x8VdqWdqKmask => {
                self.evex_vbroadcasti32x8(instr)
            }
            Opcode::EvexVbroadcastf32x8VpsWps | Opcode::EvexVbroadcastf32x8VpsWpsKmask => {
                self.evex_vbroadcastf32x8(instr)
            }
            Opcode::EvexVbroadcasti64x4VdqWdq | Opcode::EvexVbroadcasti64x4VdqWdqKmask => {
                self.evex_vbroadcasti64x4(instr)
            }
            Opcode::EvexVbroadcastf64x4VpdWpd | Opcode::EvexVbroadcastf64x4VpdWpdKmask => {
                self.evex_vbroadcastf64x4(instr)
            }
            Opcode::EvexVpbroadcastbVdqWb | Opcode::EvexVpbroadcastbVdqWbKmask => {
                self.evex_vpbroadcastb(instr)
            }
            Opcode::EvexVpbroadcastwVdqWw | Opcode::EvexVpbroadcastwVdqWwKmask => {
                self.evex_vpbroadcastw(instr)
            }

            // --- EVEX misc (avx512_misc.rs) ---
            Opcode::EvexVpcompressdWdqVdq | Opcode::EvexVpcompressdWdqVdqKmask => {
                self.evex_vpcompressd(instr)
            }
            Opcode::EvexVpcompressqWdqVdq | Opcode::EvexVpcompressqWdqVdqKmask => {
                self.evex_vpcompressq(instr)
            }
            Opcode::EvexVpexpanddVdqWdq | Opcode::EvexVpexpanddVdqWdqKmask => {
                self.evex_vpexpandd(instr)
            }
            Opcode::EvexVpexpandqVdqWdq | Opcode::EvexVpexpandqVdqWdqKmask => {
                self.evex_vpexpandq(instr)
            }
            // --- VPMOV narrowing conversions (register forms) ---
            // Source width, destination width, and how an out-of-range value
            // is reduced: truncate, signed-saturate (S), unsigned-saturate (US).
            Opcode::EvexVpmovqbWdqVdq | Opcode::EvexVpmovqbWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Qword, PmovDst::Byte, PmovSat::Truncate)
            }
            Opcode::EvexVpmovqwWdqVdq | Opcode::EvexVpmovqwWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Qword, PmovDst::Word, PmovSat::Truncate)
            }
            Opcode::EvexVpmovqdWdqVdq | Opcode::EvexVpmovqdWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Qword, PmovDst::Dword, PmovSat::Truncate)
            }
            Opcode::EvexVpmovdbWdqVdq | Opcode::EvexVpmovdbWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Dword, PmovDst::Byte, PmovSat::Truncate)
            }
            Opcode::EvexVpmovdwWdqVdq | Opcode::EvexVpmovdwWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Dword, PmovDst::Word, PmovSat::Truncate)
            }
            Opcode::EvexVpmovwbWdqVdq | Opcode::EvexVpmovwbWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Word, PmovDst::Byte, PmovSat::Truncate)
            }
            Opcode::EvexVpmovsqbWdqVdq | Opcode::EvexVpmovsqbWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Qword, PmovDst::Byte, PmovSat::Signed)
            }
            Opcode::EvexVpmovsqwWdqVdq | Opcode::EvexVpmovsqwWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Qword, PmovDst::Word, PmovSat::Signed)
            }
            Opcode::EvexVpmovsqdWdqVdq | Opcode::EvexVpmovsqdWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Qword, PmovDst::Dword, PmovSat::Signed)
            }
            Opcode::EvexVpmovsdbWdqVdq | Opcode::EvexVpmovsdbWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Dword, PmovDst::Byte, PmovSat::Signed)
            }
            Opcode::EvexVpmovsdwWdqVdq | Opcode::EvexVpmovsdwWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Dword, PmovDst::Word, PmovSat::Signed)
            }
            Opcode::EvexVpmovswbWdqVdq | Opcode::EvexVpmovswbWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Word, PmovDst::Byte, PmovSat::Signed)
            }
            Opcode::EvexVpmovusqbWdqVdq | Opcode::EvexVpmovusqbWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Qword, PmovDst::Byte, PmovSat::Unsigned)
            }
            Opcode::EvexVpmovusqwWdqVdq | Opcode::EvexVpmovusqwWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Qword, PmovDst::Word, PmovSat::Unsigned)
            }
            Opcode::EvexVpmovusqdWdqVdq | Opcode::EvexVpmovusqdWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Qword, PmovDst::Dword, PmovSat::Unsigned)
            }
            Opcode::EvexVpmovusdbWdqVdq | Opcode::EvexVpmovusdbWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Dword, PmovDst::Byte, PmovSat::Unsigned)
            }
            Opcode::EvexVpmovusdwWdqVdq | Opcode::EvexVpmovusdwWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Dword, PmovDst::Word, PmovSat::Unsigned)
            }
            Opcode::EvexVpmovuswbWdqVdq | Opcode::EvexVpmovuswbWdqVdqKmask => {
                self.evex_vpmov_narrow(instr, PmovSrc::Word, PmovDst::Byte, PmovSat::Unsigned)
            }
            Opcode::EvexVpconflictdVdqWdqKmask => self.evex_vpconflictd(instr),
            Opcode::EvexVplzcntdVdqWdqKmask => self.evex_vplzcntd(instr),
            Opcode::EvexVplzcntqVdqWdqKmask => self.evex_vplzcntq(instr),

            // --- EVEX gather (avx512_gather.rs) ---
            Opcode::EvexVgatherddVdqVsib => self.evex_vpgatherdd(instr),
            Opcode::EvexVgatherdqVdqVsib => self.evex_vpgatherdq(instr),
            Opcode::EvexVgatherqdVdqVsib => self.evex_vpgatherqd(instr),
            Opcode::EvexVgatherqqVdqVsib => self.evex_vpgatherqq(instr),

            // --- EVEX scalar FMA (48 opcodes) ---
            // Bochs avx512_fma.cc EVEX_FMA_SCALAR_{SINGLE,DOUBLE}. The
            // 132/213/231 suffix selects the operand permutation, shared with
            // the VEX forms; ss/sd selects the element width.
            Opcode::EvexVfmadd132ssVpsHssWss | Opcode::EvexVfmadd132ssVpsHssWssKmask => {
                self.evex_fma_scalar_ss(instr, VexFmaForm::F132, VexScalarFmaOp::Fmadd)
            }
            Opcode::EvexVfmadd132sdVpdHsdWsd | Opcode::EvexVfmadd132sdVpdHsdWsdKmask => {
                self.evex_fma_scalar_sd(instr, VexFmaForm::F132, VexScalarFmaOp::Fmadd)
            }
            Opcode::EvexVfmadd213ssVpsHssWss | Opcode::EvexVfmadd213ssVpsHssWssKmask => {
                self.evex_fma_scalar_ss(instr, VexFmaForm::F213, VexScalarFmaOp::Fmadd)
            }
            Opcode::EvexVfmadd213sdVpdHsdWsd | Opcode::EvexVfmadd213sdVpdHsdWsdKmask => {
                self.evex_fma_scalar_sd(instr, VexFmaForm::F213, VexScalarFmaOp::Fmadd)
            }
            Opcode::EvexVfmadd231ssVpsHssWss | Opcode::EvexVfmadd231ssVpsHssWssKmask => {
                self.evex_fma_scalar_ss(instr, VexFmaForm::F231, VexScalarFmaOp::Fmadd)
            }
            Opcode::EvexVfmadd231sdVpdHsdWsd | Opcode::EvexVfmadd231sdVpdHsdWsdKmask => {
                self.evex_fma_scalar_sd(instr, VexFmaForm::F231, VexScalarFmaOp::Fmadd)
            }
            Opcode::EvexVfmsub132ssVpsHssWss | Opcode::EvexVfmsub132ssVpsHssWssKmask => {
                self.evex_fma_scalar_ss(instr, VexFmaForm::F132, VexScalarFmaOp::Fmsub)
            }
            Opcode::EvexVfmsub132sdVpdHsdWsd | Opcode::EvexVfmsub132sdVpdHsdWsdKmask => {
                self.evex_fma_scalar_sd(instr, VexFmaForm::F132, VexScalarFmaOp::Fmsub)
            }
            Opcode::EvexVfmsub213ssVpsHssWss | Opcode::EvexVfmsub213ssVpsHssWssKmask => {
                self.evex_fma_scalar_ss(instr, VexFmaForm::F213, VexScalarFmaOp::Fmsub)
            }
            Opcode::EvexVfmsub213sdVpdHsdWsd | Opcode::EvexVfmsub213sdVpdHsdWsdKmask => {
                self.evex_fma_scalar_sd(instr, VexFmaForm::F213, VexScalarFmaOp::Fmsub)
            }
            Opcode::EvexVfmsub231ssVpsHssWss | Opcode::EvexVfmsub231ssVpsHssWssKmask => {
                self.evex_fma_scalar_ss(instr, VexFmaForm::F231, VexScalarFmaOp::Fmsub)
            }
            Opcode::EvexVfmsub231sdVpdHsdWsd | Opcode::EvexVfmsub231sdVpdHsdWsdKmask => {
                self.evex_fma_scalar_sd(instr, VexFmaForm::F231, VexScalarFmaOp::Fmsub)
            }
            Opcode::EvexVfnmadd132ssVpsHssWss | Opcode::EvexVfnmadd132ssVpsHssWssKmask => {
                self.evex_fma_scalar_ss(instr, VexFmaForm::F132, VexScalarFmaOp::Fnmadd)
            }
            Opcode::EvexVfnmadd132sdVpdHsdWsd | Opcode::EvexVfnmadd132sdVpdHsdWsdKmask => {
                self.evex_fma_scalar_sd(instr, VexFmaForm::F132, VexScalarFmaOp::Fnmadd)
            }
            Opcode::EvexVfnmadd213ssVpsHssWss | Opcode::EvexVfnmadd213ssVpsHssWssKmask => {
                self.evex_fma_scalar_ss(instr, VexFmaForm::F213, VexScalarFmaOp::Fnmadd)
            }
            Opcode::EvexVfnmadd213sdVpdHsdWsd | Opcode::EvexVfnmadd213sdVpdHsdWsdKmask => {
                self.evex_fma_scalar_sd(instr, VexFmaForm::F213, VexScalarFmaOp::Fnmadd)
            }
            Opcode::EvexVfnmadd231ssVpsHssWss | Opcode::EvexVfnmadd231ssVpsHssWssKmask => {
                self.evex_fma_scalar_ss(instr, VexFmaForm::F231, VexScalarFmaOp::Fnmadd)
            }
            Opcode::EvexVfnmadd231sdVpdHsdWsd | Opcode::EvexVfnmadd231sdVpdHsdWsdKmask => {
                self.evex_fma_scalar_sd(instr, VexFmaForm::F231, VexScalarFmaOp::Fnmadd)
            }
            Opcode::EvexVfnmsub132ssVpsHssWss | Opcode::EvexVfnmsub132ssVpsHssWssKmask => {
                self.evex_fma_scalar_ss(instr, VexFmaForm::F132, VexScalarFmaOp::Fnmsub)
            }
            Opcode::EvexVfnmsub132sdVpdHsdWsd | Opcode::EvexVfnmsub132sdVpdHsdWsdKmask => {
                self.evex_fma_scalar_sd(instr, VexFmaForm::F132, VexScalarFmaOp::Fnmsub)
            }
            Opcode::EvexVfnmsub213ssVpsHssWss | Opcode::EvexVfnmsub213ssVpsHssWssKmask => {
                self.evex_fma_scalar_ss(instr, VexFmaForm::F213, VexScalarFmaOp::Fnmsub)
            }
            Opcode::EvexVfnmsub213sdVpdHsdWsd | Opcode::EvexVfnmsub213sdVpdHsdWsdKmask => {
                self.evex_fma_scalar_sd(instr, VexFmaForm::F213, VexScalarFmaOp::Fnmsub)
            }
            Opcode::EvexVfnmsub231ssVpsHssWss | Opcode::EvexVfnmsub231ssVpsHssWssKmask => {
                self.evex_fma_scalar_ss(instr, VexFmaForm::F231, VexScalarFmaOp::Fnmsub)
            }
            Opcode::EvexVfnmsub231sdVpdHsdWsd | Opcode::EvexVfnmsub231sdVpdHsdWsdKmask => {
                self.evex_fma_scalar_sd(instr, VexFmaForm::F231, VexScalarFmaOp::Fnmsub)
            }

            // --- EVEX scatter (0F38 A0-A3) ---
            // The integer and FP forms differ only in how the source register
            // is named; the store is the same width either way, so each pair
            // shares a handler.
            Opcode::EvexVscatterddVsibVdq | Opcode::EvexVscatterdpsVsibVps => {
                self.evex_vscatter_d_dword(instr)
            }
            Opcode::EvexVscatterdqVsibVdq | Opcode::EvexVscatterdpdVsibVpd => {
                self.evex_vscatter_d_qword(instr)
            }
            Opcode::EvexVscatterqdVsibVdq | Opcode::EvexVscatterqpsVsibVps => {
                self.evex_vscatter_q_dword(instr)
            }
            Opcode::EvexVscatterqqVsibVdq | Opcode::EvexVscatterqpdVsibVpd => {
                self.evex_vscatter_q_qword(instr)
            }

            // --- EVEX FP logical (reuse the integer bitwise handlers) ---
            // The single-precision forms are dword-granular and the
            // double-precision forms qword-granular: the bit result is the same
            // either way, but opmask bits and embedded broadcast are counted in
            // elements, so each must use the handler of its own width.
            Opcode::EvexVandpsVpsHpsWps | Opcode::EvexVandpsVpsHpsWpsKmask => {
                self.evex_vpandd(instr)
            }
            Opcode::EvexVandpdVpdHpdWpd | Opcode::EvexVandpdVpdHpdWpdKmask => {
                self.evex_vpandq(instr)
            }
            Opcode::EvexVandnpsVpsHpsWps | Opcode::EvexVandnpsVpsHpsWpsKmask => {
                self.evex_vpandnd(instr)
            }
            Opcode::EvexVandnpdVpdHpdWpd | Opcode::EvexVandnpdVpdHpdWpdKmask => {
                self.evex_vpandnq(instr)
            }
            Opcode::EvexVorpsVpsHpsWps | Opcode::EvexVorpsVpsHpsWpsKmask => self.evex_vpord(instr),
            Opcode::EvexVorpdVpdHpdWpd | Opcode::EvexVorpdVpdHpdWpdKmask => self.evex_vporq(instr),
            Opcode::EvexVxorpsVpsHpsWps | Opcode::EvexVxorpsVpsHpsWpsKmask => {
                self.evex_vpxord(instr)
            }
            Opcode::EvexVxorpdVpdHpdWpd | Opcode::EvexVxorpdVpdHpdWpdKmask => {
                self.evex_vpxorq(instr)
            }

            // --- VEX FP logical (Bochs HANDLE_AVX_2OP<xmm_*ps>) ---
            Opcode::VandpsVpsHpsWps | Opcode::VandpdVpdHpdWpd => self.vandps(instr),
            Opcode::VandnpsVpsHpsWps | Opcode::VandnpdVpdHpdWpd => self.vandnps(instr),
            Opcode::VorpsVpsHpsWps | Opcode::VorpdVpdHpdWpd => self.vorps(instr),
            Opcode::VxorpsVpsHpsWps | Opcode::VxorpdVpdHpdWpd => self.vxorps(instr),

            // --- VEX FP arithmetic (avx_pfp.rs, Bochs avx_pfp.cc) ---
            Opcode::VaddpsVpsHpsWps => self.vaddps(instr),
            Opcode::VaddpdVpdHpdWpd => self.vaddpd(instr),
            Opcode::VsubpsVpsHpsWps => self.vsubps(instr),
            Opcode::VsubpdVpdHpdWpd => self.vsubpd(instr),
            Opcode::VmulpsVpsHpsWps => self.vmulps(instr),
            Opcode::VmulpdVpdHpdWpd => self.vmulpd(instr),
            Opcode::VdivpsVpsHpsWps => self.vdivps(instr),
            Opcode::VdivpdVpdHpdWpd => self.vdivpd(instr),
            Opcode::VminpsVpsHpsWps => self.vminps(instr),
            Opcode::VminpdVpdHpdWpd => self.vminpd(instr),
            Opcode::VmaxpsVpsHpsWps => self.vmaxps(instr),
            Opcode::VmaxpdVpdHpdWpd => self.vmaxpd(instr),
            Opcode::VaddsubpsVpsHpsWps => self.vaddsubps(instr),
            Opcode::VaddsubpdVpdHpdWpd => self.vaddsubpd(instr),
            Opcode::VhaddpsVpsHpsWps => self.vhaddps(instr),
            Opcode::VhaddpdVpdHpdWpd => self.vhaddpd(instr),
            Opcode::VhsubpsVpsHpsWps => self.vhsubps(instr),
            Opcode::VhsubpdVpdHpdWpd => self.vhsubpd(instr),
            Opcode::VblendpsVpsHpsWpsIb => self.vblendps(instr),
            Opcode::VblendpdVpdHpdWpdIb => self.vblendpd(instr),
            Opcode::VblendvpsVpsHpsWpsIb => self.vblendvps(instr),
            Opcode::VblendvpdVpdHpdWpdIb => self.vblendvpd(instr),
            Opcode::VdppsVpsHpsWpsIb => self.vdpps(instr),
            Opcode::VdppdVpdHpdWpdIb => self.vdppd(instr),
            Opcode::VaddssVssHpsWss => self.vaddss(instr),
            Opcode::VaddsdVsdHpdWsd => self.vaddsd(instr),
            Opcode::VsubssVssHpsWss => self.vsubss(instr),
            Opcode::VsubsdVsdHpdWsd => self.vsubsd(instr),
            Opcode::VmulssVssHpsWss => self.vmulss(instr),
            Opcode::VmulsdVsdHpdWsd => self.vmulsd(instr),
            Opcode::VdivssVssHpsWss => self.vdivss(instr),
            Opcode::VdivsdVsdHpdWsd => self.vdivsd(instr),
            Opcode::VminssVssHpsWss => self.vminss(instr),
            Opcode::VminsdVsdHpdWsd => self.vminsd(instr),
            Opcode::VmaxssVssHpsWss => self.vmaxss(instr),
            Opcode::VmaxsdVsdHpdWsd => self.vmaxsd(instr),
            Opcode::VsqrtpsVpsWps => self.vsqrtps(instr),
            Opcode::VsqrtpdVpdWpd => self.vsqrtpd(instr),
            Opcode::VsqrtssVssHpsWss => self.vsqrtss(instr),
            Opcode::VsqrtsdVsdHpdWsd => self.vsqrtsd(instr),
            Opcode::VcmppsVpsHpsWpsIb => self.vcmpps(instr),
            Opcode::VcmppdVpdHpdWpdIb => self.vcmppd(instr),
            Opcode::VcmpssVssHpsWssIb => self.vcmpss(instr),
            Opcode::VcmpsdVsdHpdWsdIb => self.vcmpsd(instr),
            Opcode::VshufpsVpsHpsWpsIb => self.vshufps(instr),
            Opcode::VshufpdVpdHpdWpdIb => self.vshufpd(instr),
            Opcode::VunpcklpsVpsHpsWps => self.vunpcklps(instr),
            Opcode::VunpckhpsVpsHpsWps => self.vunpckhps(instr),
            Opcode::VunpcklpdVpdHpdWpd => self.vunpcklpd(instr),
            Opcode::VunpckhpdVpdHpdWpd => self.vunpckhpd(instr),
            Opcode::V128VmovssVssHpsWss => self.vmovss_load(instr),
            Opcode::V128VmovsdVsdHpdWsd => self.vmovsd_load(instr),
            Opcode::V128VmovssWssHpsVss => self.vmovss_store(instr),
            Opcode::V128VmovsdWsdHpdVsd => self.vmovsd_store(instr),
            Opcode::V128VmovlpsVpsHpsMq | Opcode::V128VmovlpdVpdHpdMq => self.vmovlp(instr),
            Opcode::V128VmovhpsVpsHpsMq | Opcode::V128VmovhpdVpdHpdMq => self.vmovhp(instr),
            Opcode::V128VmovhlpsVpsHpsWps => self.vmovhlps(instr),
            Opcode::V128VmovlhpsVpsHpsWps => self.vmovlhps(instr),
            Opcode::VmovsldupVpsWps => self.vmovsldup(instr),
            Opcode::VmovshdupVpsWps => self.vmovshdup(instr),
            Opcode::V128VmovddupVpdWpd | Opcode::V256VmovddupVpdWpd => self.vmovddup(instr),
            Opcode::Vcvtss2sdVsdWss => self.vcvtss2sd(instr),
            Opcode::Vcvtsd2ssVssWsd => self.vcvtsd2ss(instr),
            Opcode::Vcvtsi2sdVsdEd => self.vcvtsi2sd_ed(instr),
            Opcode::Vcvtsi2sdVsdEq => self.vcvtsi2sd_eq(instr),
            Opcode::Vcvtsi2ssVssEd => self.vcvtsi2ss_ed(instr),
            Opcode::Vcvtsi2ssVssEq => self.vcvtsi2ss_eq(instr),
            Opcode::Vcvtdq2psVpsWdq => self.vcvtdq2ps(instr),
            Opcode::Vcvtps2dqVdqWps => self.vcvtps2dq(instr),
            Opcode::Vcvttps2dqVdqWps => self.vcvttps2dq(instr),
            Opcode::Vcvtdq2pdVpdWdq => self.vcvtdq2pd(instr),
            Opcode::Vcvtps2pdVpdWps => self.vcvtps2pd(instr),
            Opcode::Vcvtpd2psVpsWpd => self.vcvtpd2ps(instr),
            Opcode::Vcvtpd2dqVdqWpd => self.vcvtpd2dq(instr),
            Opcode::Vcvttpd2dqVdqWpd => self.vcvttpd2dq(instr),
            Opcode::VroundpsVpsWpsIb => self.vroundps(instr),
            Opcode::VroundpdVpdWpdIb => self.vroundpd(instr),
            Opcode::VroundssVssHpsWssIb => self.vroundss(instr),
            Opcode::VroundsdVsdHpdWsdIb => self.vroundsd(instr),
            Opcode::VrcppsVpsWps => self.vrcpps(instr),
            Opcode::VrcpssVssHpsWss => self.vrcpss(instr),
            Opcode::VrsqrtpsVpsWps => self.vrsqrtps(instr),
            Opcode::VrsqrtssVssHpsWss => self.vrsqrtss(instr),

            Opcode::V256Vinsertf128VdqHdqWdqIb => self.vinsert_f128_i128(instr),
            Opcode::V256Vinserti128VdqHdqWdqIb => self.vinsert_f128_i128(instr),
            // VEXTRACTF128 and VEXTRACTI128 are bit-identical 128-bit lane
            // extracts; Bochs routes both to the same VEXTRACTF128 handler.
            Opcode::V256Vextractf128WdqVdqIb => self.vextracti128(instr),
            Opcode::V256Vextracti128WdqVdqIb => self.vextracti128(instr),
            Opcode::V256Vperm2f128VdqHdqWdqIb | Opcode::V256Vperm2i128VdqHdqWdqIb => {
                self.vperm2f128(instr)
            }

            // AVX1/AVX2 VBROADCAST (F128/I128 share handler, SS reuses D, SD reuses Q)
            Opcode::V256Vbroadcastf128VdqMdq | Opcode::V256Vbroadcasti128VdqMdq => {
                self.vbroadcast_f128_i128(instr)
            }
            Opcode::VbroadcastssVpsMss | Opcode::VbroadcastssVpsWss => self.vpbroadcastd(instr),
            Opcode::V256VbroadcastsdVpdMsd | Opcode::V256VbroadcastsdVpdWsd => {
                self.vpbroadcastq(instr)
            }
            // AVX2 VPBROADCAST
            Opcode::VpbroadcastbVdqWb => self.vpbroadcastb(instr),
            Opcode::VpbroadcastwVdqWw => self.vpbroadcastw(instr),
            Opcode::VpbroadcastdVdqWd => self.vpbroadcastd(instr),
            Opcode::VpbroadcastqVdqWq => self.vpbroadcastq(instr),
            // AVX2 VPERMD/VPERMQ
            Opcode::V256VpermdVdqHdqWdq => self.vpermd(instr),
            Opcode::V256VpermqVdqWdqIb => self.vpermq(instr),

            // =====================================================================
            // VEX-encoded (V128/V256) integer arithmetic
            // =====================================================================
            Opcode::V128VpadddVdqHdqWdq | Opcode::V256VpadddVdqHdqWdq => self.vpaddd(instr),
            Opcode::V128VpaddqVdqHdqWdq | Opcode::V256VpaddqVdqHdqWdq => self.vpaddq(instr),
            Opcode::V128VpaddwVdqHdqWdq | Opcode::V256VpaddwVdqHdqWdq => self.vpaddw(instr),
            Opcode::V128VpaddbVdqHdqWdq | Opcode::V256VpaddbVdqHdqWdq => self.vpaddb(instr),
            Opcode::V128VpsubdVdqHdqWdq | Opcode::V256VpsubdVdqHdqWdq => self.vpsubd(instr),
            Opcode::V128VpsubqVdqHdqWdq | Opcode::V256VpsubqVdqHdqWdq => self.vpsubq(instr),
            Opcode::V128VpsubwVdqHdqWdq | Opcode::V256VpsubwVdqHdqWdq => self.vpsubw(instr),
            Opcode::V128VpsubbVdqHdqWdq | Opcode::V256VpsubbVdqHdqWdq => self.vpsubb(instr),

            // VEX-encoded saturating add/sub
            Opcode::V128VpaddsbVdqHdqWdq | Opcode::V256VpaddsbVdqHdqWdq => self.vpaddsb(instr),
            Opcode::V128VpaddswVdqHdqWdq | Opcode::V256VpaddswVdqHdqWdq => self.vpaddsw(instr),
            Opcode::V128VpsubsbVdqHdqWdq | Opcode::V256VpsubsbVdqHdqWdq => self.vpsubsb(instr),
            Opcode::V128VpsubswVdqHdqWdq | Opcode::V256VpsubswVdqHdqWdq => self.vpsubsw(instr),
            Opcode::V128VpsubusbVdqHdqWdq | Opcode::V256VpsubusbVdqHdqWdq => self.vpsubusb(instr),
            Opcode::V128VpsubuswVdqHdqWdq | Opcode::V256VpsubuswVdqHdqWdq => self.vpsubusw(instr),
            Opcode::V128VpaddusbVdqHdqWdq | Opcode::V256VpaddusbVdqHdqWdq => self.vpaddusb(instr),
            Opcode::V128VpadduswVdqHdqWdq | Opcode::V256VpadduswVdqHdqWdq => self.vpaddusw(instr),

            // =====================================================================
            // VEX-encoded integer logical
            // =====================================================================
            Opcode::V128VpxorVdqHdqWdq | Opcode::V256VpxorVdqHdqWdq => self.vpxor(instr),
            Opcode::V128VpandVdqHdqWdq | Opcode::V256VpandVdqHdqWdq => self.vpand(instr),
            Opcode::V128VporVdqHdqWdq | Opcode::V256VporVdqHdqWdq => self.vpor(instr),
            Opcode::V128VpandnVdqHdqWdq | Opcode::V256VpandnVdqHdqWdq => self.vpandn(instr),

            // =====================================================================
            // VEX-encoded integer multiply
            // =====================================================================
            Opcode::V128VpmuludqVdqHdqWdq | Opcode::V256VpmuludqVdqHdqWdq => self.vpmuludq(instr),
            Opcode::V128VpmuldqVdqHdqWdq | Opcode::V256VpmuldqVdqHdqWdq => self.vpmuldq(instr),
            Opcode::V128VpmulldVdqHdqWdq | Opcode::V256VpmulldVdqHdqWdq => self.vpmulld(instr),
            Opcode::V128VpmullwVdqHdqWdq | Opcode::V256VpmullwVdqHdqWdq => self.vpmullw(instr),
            Opcode::V128VpmulhwVdqHdqWdq | Opcode::V256VpmulhwVdqHdqWdq => self.vpmulhw(instr),
            Opcode::V128VpmulhuwVdqHdqWdq | Opcode::V256VpmulhuwVdqHdqWdq => self.vpmulhuw(instr),
            Opcode::V128VpmulhrswVdqHdqWdq | Opcode::V256VpmulhrswVdqHdqWdq => {
                self.vpmulhrsw(instr)
            }

            Opcode::V128VpsadbwVdqHdqWdq | Opcode::V256VpsadbwVdqHdqWdq => self.vpsadbw(instr),

            // =====================================================================
            // VEX-encoded integer min/max
            // =====================================================================
            Opcode::V128VpminsbVdqHdqWdq | Opcode::V256VpminsbVdqHdqWdq => self.vpminsb(instr),
            Opcode::V128VpminswVdqHdqWdq | Opcode::V256VpminswVdqHdqWdq => self.vpminsw(instr),
            Opcode::V128VpminsdVdqHdqWdq | Opcode::V256VpminsdVdqHdqWdq => self.vpminsd(instr),
            Opcode::V128VpminubVdqHdqWdq | Opcode::V256VpminubVdqHdqWdq => self.vpminub(instr),
            Opcode::V128VpminuwVdqHdqWdq | Opcode::V256VpminuwVdqHdqWdq => self.vpminuw(instr),
            Opcode::V128VpminudVdqHdqWdq | Opcode::V256VpminudVdqHdqWdq => self.vpminud(instr),
            Opcode::V128VpmaxsbVdqHdqWdq | Opcode::V256VpmaxsbVdqHdqWdq => self.vpmaxsb(instr),
            Opcode::V128VpmaxswVdqHdqWdq | Opcode::V256VpmaxswVdqHdqWdq => self.vpmaxsw(instr),
            Opcode::V128VpmaxsdVdqHdqWdq | Opcode::V256VpmaxsdVdqHdqWdq => self.vpmaxsd(instr),
            Opcode::V128VpmaxubVdqHdqWdq | Opcode::V256VpmaxubVdqHdqWdq => self.vpmaxub(instr),
            Opcode::V128VpmaxuwVdqHdqWdq | Opcode::V256VpmaxuwVdqHdqWdq => self.vpmaxuw(instr),
            Opcode::V128VpmaxudVdqHdqWdq | Opcode::V256VpmaxudVdqHdqWdq => self.vpmaxud(instr),

            // =====================================================================
            // VEX-encoded lane operations shared with their legacy forms
            // (Bochs HANDLE_AVX_2OP over the simd_int.h body HANDLE_SSE_2OP uses)
            // =====================================================================
            Opcode::V128VphaddwVdqHdqWdq | Opcode::V256VphaddwVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_phaddw)
            }
            Opcode::V128VphadddVdqHdqWdq | Opcode::V256VphadddVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_phaddd)
            }
            Opcode::V128VphaddswVdqHdqWdq | Opcode::V256VphaddswVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_phaddsw)
            }
            Opcode::V128VphsubwVdqHdqWdq | Opcode::V256VphsubwVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_phsubw)
            }
            Opcode::V128VphsubdVdqHdqWdq | Opcode::V256VphsubdVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_phsubd)
            }
            Opcode::V128VphsubswVdqHdqWdq | Opcode::V256VphsubswVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_phsubsw)
            }
            Opcode::V128VpsignbVdqHdqWdq | Opcode::V256VpsignbVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_psignb)
            }
            Opcode::V128VpsignwVdqHdqWdq | Opcode::V256VpsignwVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_psignw)
            }
            Opcode::V128VpsigndVdqHdqWdq | Opcode::V256VpsigndVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_psignd)
            }
            Opcode::V128VpavgbVdqWdq | Opcode::V256VpavgbVdqWdq => {
                self.avx_2op(instr, simd_int::xmm_pavgb)
            }
            Opcode::V128VpavgwVdqWdq | Opcode::V256VpavgwVdqWdq => {
                self.avx_2op(instr, simd_int::xmm_pavgw)
            }
            Opcode::V128VpmaddwdVdqHdqWdq | Opcode::V256VpmaddwdVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_pmaddwd)
            }
            Opcode::V128VpmaddubswVdqHdqWdq | Opcode::V256VpmaddubswVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_pmaddubsw)
            }
            Opcode::V128VpacksswbVdqHdqWdq | Opcode::V256VpacksswbVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_packsswb)
            }
            Opcode::V128VpackuswbVdqHdqWdq | Opcode::V256VpackuswbVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_packuswb)
            }
            Opcode::V128VpackssdwVdqHdqWdq | Opcode::V256VpackssdwVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_packssdw)
            }
            Opcode::V128VpackusdwVdqHdqWdq | Opcode::V256VpackusdwVdqHdqWdq => {
                self.avx_2op(instr, simd_int::xmm_packusdw)
            }

            // =====================================================================
            // VEX-encoded integer compare
            // =====================================================================
            Opcode::V128VpcmpeqbVdqHdqWdq | Opcode::V256VpcmpeqbVdqHdqWdq => self.vpcmpeqb(instr),
            Opcode::V128VpcmpeqwVdqHdqWdq | Opcode::V256VpcmpeqwVdqHdqWdq => self.vpcmpeqw(instr),
            Opcode::V128VpcmpeqdVdqHdqWdq | Opcode::V256VpcmpeqdVdqHdqWdq => self.vpcmpeqd(instr),
            Opcode::V128VpcmpeqqVdqHdqWdq | Opcode::V256VpcmpeqqVdqHdqWdq => self.vpcmpeqq(instr),
            Opcode::V128VpcmpgtbVdqHdqWdq | Opcode::V256VpcmpgtbVdqHdqWdq => self.vpcmpgtb(instr),
            Opcode::V128VpcmpgtwVdqHdqWdq | Opcode::V256VpcmpgtwVdqHdqWdq => self.vpcmpgtw(instr),
            Opcode::V128VpcmpgtdVdqHdqWdq | Opcode::V256VpcmpgtdVdqHdqWdq => self.vpcmpgtd(instr),
            Opcode::V128VpcmpgtqVdqHdqWdq | Opcode::V256VpcmpgtqVdqHdqWdq => self.vpcmpgtq(instr),

            // =====================================================================
            // VEX-encoded integer shift by register
            // =====================================================================
            Opcode::V128VpsrlwVdqHdqWdq | Opcode::V256VpsrlwVdqHdqWdq => self.vpsrlw_reg(instr),
            Opcode::V128VpsrldVdqHdqWdq | Opcode::V256VpsrldVdqHdqWdq => self.vpsrld_reg(instr),
            Opcode::V128VpsrlqVdqHdqWdq | Opcode::V256VpsrlqVdqHdqWdq => self.vpsrlq_reg(instr),
            Opcode::V128VpsrawVdqHdqWdq | Opcode::V256VpsrawVdqHdqWdq => self.vpsraw_reg(instr),
            Opcode::V128VpsradVdqHdqWdq | Opcode::V256VpsradVdqHdqWdq => self.vpsrad_reg(instr),
            Opcode::V128VpsllwVdqHdqWdq | Opcode::V256VpsllwVdqHdqWdq => self.vpsllw_reg(instr),
            Opcode::V128VpslldVdqHdqWdq | Opcode::V256VpslldVdqHdqWdq => self.vpslld_reg(instr),
            Opcode::V128VpsllqVdqHdqWdq | Opcode::V256VpsllqVdqHdqWdq => self.vpsllq_reg(instr),

            // VEX-encoded integer shift by immediate
            Opcode::V128VpsrlwUdqIb | Opcode::V256VpsrlwUdqIb => self.vpsrlw_imm(instr),
            Opcode::V128VpsrldUdqIb | Opcode::V256VpsrldUdqIb => self.vpsrld_imm(instr),
            Opcode::V128VpsrlqUdqIb | Opcode::V256VpsrlqUdqIb => self.vpsrlq_imm(instr),
            Opcode::V128VpsrawUdqIb | Opcode::V256VpsrawUdqIb => self.vpsraw_imm(instr),
            Opcode::V128VpsradUdqIb | Opcode::V256VpsradUdqIb => self.vpsrad_imm(instr),
            Opcode::V128VpsllwUdqIb | Opcode::V256VpsllwUdqIb => self.vpsllw_imm(instr),
            Opcode::V128VpslldUdqIb | Opcode::V256VpslldUdqIb => self.vpslld_imm(instr),
            Opcode::V128VpsllqUdqIb | Opcode::V256VpsllqUdqIb => self.vpsllq_imm(instr),
            Opcode::V128VpsrldqUdqIb | Opcode::V256VpsrldqUdqIb => self.vpsrldq_imm(instr),
            Opcode::V128VpslldqUdqIb | Opcode::V256VpslldqUdqIb => self.vpslldq_imm(instr),

            // =====================================================================
            // VEX-encoded shuffle/unpack
            // =====================================================================
            Opcode::V128VpshufdVdqWdqIb | Opcode::V256VpshufdVdqWdqIb => self.vpshufd(instr),
            Opcode::V128VpshufhwVdqWdqIb | Opcode::V256VpshufhwVdqWdqIb => self.vpshufhw(instr),
            Opcode::V128VpshuflwVdqWdqIb | Opcode::V256VpshuflwVdqWdqIb => self.vpshuflw(instr),
            Opcode::V128VpshufbVdqHdqWdq | Opcode::V256VpshufbVdqHdqWdq => self.vpshufb(instr),
            Opcode::V128VpalignrVdqHdqWdqIb | Opcode::V256VpalignrVdqHdqWdqIb => {
                self.vpalignr(instr)
            }
            Opcode::VpblenddVdqHdqWdqIb => self.vpblendd(instr),
            Opcode::V128VpunpckldqVdqHdqWdq | Opcode::V256VpunpckldqVdqHdqWdq => {
                self.vpunpckldq(instr)
            }
            Opcode::V128VpunpckhdqVdqHdqWdq | Opcode::V256VpunpckhdqVdqHdqWdq => {
                self.vpunpckhdq(instr)
            }
            Opcode::V128VpunpcklbwVdqHdqWdq | Opcode::V256VpunpcklbwVdqHdqWdq => {
                self.vpunpcklbw(instr)
            }
            Opcode::V128VpunpckhbwVdqHdqWdq | Opcode::V256VpunpckhbwVdqHdqWdq => {
                self.vpunpckhbw(instr)
            }
            Opcode::V128VpunpcklwdVdqHdqWdq | Opcode::V256VpunpcklwdVdqHdqWdq => {
                self.vpunpcklwd(instr)
            }
            Opcode::V128VpunpckhwdVdqHdqWdq | Opcode::V256VpunpckhwdVdqHdqWdq => {
                self.vpunpckhwd(instr)
            }
            Opcode::V128VpunpcklqdqVdqHdqWdq | Opcode::V256VpunpcklqdqVdqHdqWdq => {
                self.vpunpcklqdq(instr)
            }
            Opcode::V128VpunpckhqdqVdqHdqWdq | Opcode::V256VpunpckhqdqVdqHdqWdq => {
                self.vpunpckhqdq(instr)
            }

            // =====================================================================
            // VEX-encoded move/store
            // =====================================================================
            // VEX-encoded stores (V128/V256 forms exist in opcode enum)
            Opcode::V128VmovdquWdqVdq | Opcode::V256VmovdquWdqVdq => self.vmovdqu_store(instr),
            Opcode::V128VmovdqaWdqVdq | Opcode::V256VmovdqaWdqVdq => self.vmovdqa_store(instr),
            Opcode::V128VmovupsWpsVps | Opcode::V256VmovupsWpsVps => self.vmovups_store(instr),
            Opcode::V128VmovapsWpsVps | Opcode::V256VmovapsWpsVps => self.vmovups_store(instr),
            Opcode::V128VmovapdWpdVpd | Opcode::V256VmovapdWpdVpd => self.vmovups_store(instr),
            Opcode::V128VmovupdWpdVpd | Opcode::V256VmovupdWpdVpd => self.vmovups_store(instr),
            Opcode::V128VmovntpsMpsVps | Opcode::V256VmovntpsMpsVps => self.vmovups_store(instr),
            Opcode::V128VmovntpdMpdVpd | Opcode::V256VmovntpdMpdVpd => self.vmovups_store(instr),
            Opcode::V128VmovntdqMdqVdq | Opcode::V256VmovntdqMdqVdq => self.vmovups_store(instr),
            // VEX-encoded loads (unprefixed opcode names — shared for V128/V256)
            Opcode::VmovdquVdqWdq => self.vmovdqu_load(instr),
            Opcode::VmovdqaVdqWdq => self.vmovdqa_load(instr),
            Opcode::VmovupsVpsWps => self.vmovups_load(instr),
            Opcode::VmovapsVpsWps => self.vmovups_load(instr),
            Opcode::VmovapdVpdWpd => self.vmovups_load(instr),
            Opcode::VmovupdVpdWpd => self.vmovups_load(instr),
            Opcode::V128VmovntdqaVdqMdq | Opcode::V256VmovntdqaVdqMdq => self.vmovdqa_load(instr),

            // VEX-encoded byte mask
            Opcode::V128VpmovmskbGdUdq | Opcode::V256VpmovmskbGdUdq => self.vpmovmskb(instr),

            // VEX-encoded FP sign masks (Bochs avx.cc VMOVMSKPS_GdUps/VMOVMSKPD_GdUpd)
            Opcode::VmovmskpsGdUps => self.vmovmskps(instr),
            Opcode::VmovmskpdGdUpd => self.vmovmskpd(instr),

            // VEX-encoded logical compare (Bochs avx.cc VPTEST_VdqWdqR)
            Opcode::VptestVdqWdq => self.vptest(instr),

            // VEX-encoded packed sign-bit compare (Bochs avx_pfp.cc
            // VTESTPS_VpsWpsR / VTESTPD_VpdWpdR)
            Opcode::VtestpsVpsWps => self.vtest(instr, false),
            Opcode::VtestpdVpdWpd => self.vtest(instr, true),

            // AVX in-lane FP permutes (Bochs HANDLE_AVX_3OP<xmm_permilps> and
            // avx.cc VPERMILPS_VpsWpsIbR / VPERMILPD_VpdWpdIbR)
            Opcode::VpermilpsVpsHpsWps => self.vpermilps(instr),
            Opcode::VpermilpdVpdHpdWpd => self.vpermilpd(instr),
            Opcode::VpermilpsVpsWpsIb => self.vpermilps_imm(instr),
            Opcode::VpermilpdVpdWpdIb => self.vpermilpd_imm(instr),

            // AVX2 cross-lane FP permutes. Bochs maps these onto the integer
            // handlers (ia_opcodes.def: VPERMPS → VPERMD_VdqHdqWdqR,
            // VPERMPD → VPERMQ_VdqWdqIbR) — the lane shuffle is identical.
            Opcode::V256VpermpsVpsHpsWps => self.vpermd(instr),
            Opcode::V256VpermpdVpdWpdIb => self.vpermq(instr),

            // VPCLMULQDQ under VEX — 3-operand, vvvv is the first source
            // (Bochs avx_pclmul.cc VPCLMULQDQ_VdqHdqWdqIbR).
            Opcode::V128VpclmulqdqVdqHdqWdqIb | Opcode::V256VpclmulqdqVdqHdqWdqIb => {
                self.vpclmulqdq(instr)
            }

            // VEX VL128-only forms that reuse the legacy SSE handlers. The
            // operands are identical (none of these take vvvv); the VEX-only
            // difference — clearing bits above 128 — is handled inside the
            // handler via write_xmm_regz.
            Opcode::V128VpextrbEdVdqIbR => self.pextrb_ed_vdq_ib_r(instr),
            Opcode::V128VpextrbMbVdqIbM => self.pextrb_mb_vdq_ib_m(instr),
            Opcode::V128VpextrwEdVdqIbR => self.pextrw_ed_vdq_ib_r(instr),
            Opcode::V128VpextrwMwVdqIbM => self.pextrw_mw_vdq_ib_m(instr),
            Opcode::V128VpextrdEdVdqIb => self.pextrd_ed_vdq_ib(instr),
            Opcode::V128VpextrqEqVdqIb => self.pextrq_eq_vdq_ib(instr),
            Opcode::V128VpcmpestrmVdqWdqIb => self.pcmpestrm_vdq_wdq_ib(instr),
            Opcode::V128VpcmpestriVdqWdqIb => self.pcmpestri_vdq_wdq_ib(instr),
            Opcode::V128VpcmpistrmVdqWdqIb => self.pcmpistrm_vdq_wdq_ib(instr),
            Opcode::V128VpcmpistriVdqWdqIb => self.pcmpistri_vdq_wdq_ib(instr),

            // These legacy SSE4.1 forms had no dispatcher arm at all, so they
            // raised #UD where Bochs implements them. MOVNTDQA maps to
            // MOVAPS_VpsWpsM in Bochs; PEXTRW r/m16 is the 0F3A 15 encoding
            // (distinct from the 0F C5 GPR-only form already wired below).
            Opcode::MovntdqaVdqMdq => self.movdqa_load_sse(instr),
            Opcode::PextrwEdVdqIbR => self.pextrw_ed_vdq_ib_r(instr),
            Opcode::PextrwMwVdqIbM => self.pextrw_mw_vdq_ib_m(instr),

            // AVX2 VSIB gathers (Bochs gather.cc VGATHERDPS_VpsHps and
            // siblings). The integer and FP names of each shape load the
            // same bits, so they share a handler.
            Opcode::VgatherddVdqHdq | Opcode::VgatherdpsVpsHps => {
                self.vex_vgather(instr, VexGatherForm::DIndexDword)
            }
            Opcode::VgatherqdVdqHdq | Opcode::VgatherqpsVpsHps => {
                self.vex_vgather(instr, VexGatherForm::QIndexDword)
            }
            Opcode::VgatherdqVdqHdq | Opcode::VgatherdpdVpdHpd => {
                self.vex_vgather(instr, VexGatherForm::DIndexQword)
            }
            Opcode::VgatherqqVdqHdq | Opcode::VgatherqpdVpdHpd => {
                self.vex_vgather(instr, VexGatherForm::QIndexQword)
            }

            // AVX/AVX2 masked moves (Bochs avx.cc VMASKMOVPS_VpsHpsMps and
            // avx512_helpers.cc avx_masked_load32 / avx_masked_store32). The
            // element width follows the opcode, not VEX.W's usual meaning:
            // PS/D are dword, PD/Q are qword.
            Opcode::VmaskmovpsVpsHpsMps => self.vmaskmov_load(instr, false),
            Opcode::VmaskmovdVdqHdqMdq => self.vmaskmov_load(instr, false),
            Opcode::VmaskmovpdVpdHpdMpd => self.vmaskmov_load(instr, true),
            Opcode::VmaskmovqVdqHdqMdq => self.vmaskmov_load(instr, true),
            Opcode::VmaskmovpsMpsHpsVps => self.vmaskmov_store(instr, false),
            Opcode::VmaskmovdMdqHdqVdq => self.vmaskmov_store(instr, false),
            Opcode::VmaskmovpdMpdHpdVpd => self.vmaskmov_store(instr, true),
            Opcode::VmaskmovqMdqHdqVdq => self.vmaskmov_store(instr, true),

            // F16C half-precision conversions (Bochs avx_cvt.cc
            // VCVTPH2PS_VpsWpsR / VCVTPS2PH_WpsVpsIb)
            Opcode::Vcvtph2psVpsWps => self.vcvtph2ps(instr),
            Opcode::Vcvtps2phWpsVpsIb => self.vcvtps2ph(instr),

            // AVX2 per-element variable shifts (Bochs HANDLE_AVX_2OP<xmm_psrlvd>)
            Opcode::VpsrlvdVdqHdqWdq => self.vex_var_shift(instr, VexVarShiftOp::SrlD),
            Opcode::VpsrlvqVdqHdqWdq => self.vex_var_shift(instr, VexVarShiftOp::SrlQ),
            Opcode::VpsravdVdqHdqWdq => self.vex_var_shift(instr, VexVarShiftOp::SraD),
            Opcode::VpsllvdVdqHdqWdq => self.vex_var_shift(instr, VexVarShiftOp::SllD),
            Opcode::VpsllvqVdqHdqWdq => self.vex_var_shift(instr, VexVarShiftOp::SllQ),

            // VEX-encoded zero/sign extend (Bochs avx2.cc VPMOVSX*/VPMOVZX*)
            Opcode::V128VpmovsxbwVdqWq | Opcode::V256VpmovsxbwVdqWdq => self.vpmovsxbw(instr),
            Opcode::V128VpmovsxbdVdqWd | Opcode::V256VpmovsxbdVdqWq => self.vpmovsxbd(instr),
            Opcode::V128VpmovsxbqVdqWw | Opcode::V256VpmovsxbqVdqWd => self.vpmovsxbq(instr),
            Opcode::V128VpmovsxwdVdqWq | Opcode::V256VpmovsxwdVdqWdq => self.vpmovsxwd(instr),
            Opcode::V128VpmovsxwqVdqWd | Opcode::V256VpmovsxwqVdqWq => self.vpmovsxwq(instr),
            Opcode::V128VpmovsxdqVdqWq | Opcode::V256VpmovsxdqVdqWdq => self.vpmovsxdq(instr),
            Opcode::V128VpmovzxbwVdqWq | Opcode::V256VpmovzxbwVdqWdq => self.vpmovzxbw(instr),
            Opcode::V128VpmovzxbdVdqWd | Opcode::V256VpmovzxbdVdqWq => self.vpmovzxbd(instr),
            Opcode::V128VpmovzxbqVdqWw | Opcode::V256VpmovzxbqVdqWd => self.vpmovzxbq(instr),
            Opcode::V128VpmovzxwdVdqWq | Opcode::V256VpmovzxwdVdqWdq => self.vpmovzxwd(instr),
            Opcode::V128VpmovzxwqVdqWd | Opcode::V256VpmovzxwqVdqWq => self.vpmovzxwq(instr),
            Opcode::V128VpmovzxdqVdqWq | Opcode::V256VpmovzxdqVdqWdq => self.vpmovzxdq(instr),

            // VEX-encoded packed absolute value (Bochs HANDLE_AVX_1OP<xmm_pabs*>)
            Opcode::V128VpabsbVdqWdq | Opcode::V256VpabsbVdqWdq => self.vpabsb(instr),
            Opcode::V128VpabswVdqWdq | Opcode::V256VpabswVdqWdq => self.vpabsw(instr),
            Opcode::V128VpabsdVdqWdq | Opcode::V256VpabsdVdqWdq => self.vpabsd(instr),

            // VLDDQU — identical to the VL-aware unaligned load (Bochs
            // ia_opcodes.def BX_IA_VLDDQU_VdqMdq → VMOVUPS_VpsWpsM)
            Opcode::VlddquVdqMdq => self.vmovdqu_load(instr),

            // VEX-encoded SSE4.1 forms (vvvv-sourced or upper-zeroing)
            Opcode::V128VinsertpsVpsWssIb => self.vinsertps(instr),
            // VEX integer-insert family — 3-operand (vvvv is the base vector),
            // upper YMM bits cleared. Distinct from the 2-operand SSE PINSR*.
            Opcode::V128VpinsrbVdqEbIb => self.vpinsrb(instr),
            Opcode::V128VpinsrwVdqEwIb => self.vpinsrw(instr),
            Opcode::V128VpinsrdVdqEdIb => self.vpinsrd(instr),
            Opcode::V128VpinsrqVdqEqIb => self.vpinsrq(instr),
            Opcode::V128VmpsadbwVdqHdqWdqIb | Opcode::V256VmpsadbwVdqHdqWdqIb => {
                self.vmpsadbw(instr)
            }
            Opcode::V128VphminposuwVdqWdq => self.vphminposuw(instr),
            Opcode::V128VpblendvbVdqHdqWdqIb | Opcode::V256VpblendvbVdqHdqWdqIb => {
                self.vpblendvb(instr)
            }

            // VMOVQ (VEX.128 F3 0F 7E load / 66 0F D6 store; upper-zeroing)
            Opcode::VmovqVqWq => self.vmovq_vq_wq(instr),
            Opcode::VmovqWqVq => self.vmovq_wq_vq(instr),

            // =========================================================================
            // AVX-512 Opmask (k-register) instructions (avx512_mask.rs)
            // =========================================================================

            // KMOV load (K←K register form, K←M memory form)
            Opcode::KmovwKgwKew => {
                if instr.mod_c0() {
                    self.kmovw_kgw_kew_r(instr)
                } else {
                    self.kmovw_kgw_kew_m(instr)
                }
            }
            Opcode::KmovqKgqKeq => {
                if instr.mod_c0() {
                    self.kmovq_kgq_keq_r(instr)
                } else {
                    self.kmovq_kgq_keq_m(instr)
                }
            }
            Opcode::KmovbKgbKeb => {
                if instr.mod_c0() {
                    self.kmovb_kgb_keb_r(instr)
                } else {
                    self.kmovb_kgb_keb_m(instr)
                }
            }
            Opcode::KmovdKgdKed => {
                if instr.mod_c0() {
                    self.kmovd_kgd_ked_r(instr)
                } else {
                    self.kmovd_kgd_ked_m(instr)
                }
            }

            // KMOV store (M←K)
            Opcode::KmovwKewKgw => self.kmovw_kew_kgw_m(instr),
            Opcode::KmovqKeqKgq => self.kmovq_keq_kgq_m(instr),
            Opcode::KmovbKebKgb => self.kmovb_keb_kgb_m(instr),
            Opcode::KmovdKedKgd => self.kmovd_ked_kgd_m(instr),

            // KMOV GPR→K
            Opcode::KmovwKgwEw => self.kmovw_kgw_ew_r(instr),
            Opcode::KmovbKgbEb => self.kmovb_kgb_eb_r(instr),
            Opcode::KmovdKgdEd => self.kmovd_kgd_ed_r(instr),
            Opcode::KmovqKgqEq => self.kmovq_kgq_eq_r(instr),

            // KMOV K→GPR
            Opcode::KmovwGdKew => self.kmovw_gd_kew_r(instr),
            Opcode::KmovbGdKeb => self.kmovb_gd_keb_r(instr),
            Opcode::KmovdGdKed => self.kmovd_gd_ked_r(instr),
            Opcode::KmovqGqKeq => self.kmovq_gq_keq_r(instr),

            // KAND
            Opcode::KandwKgwKhwKew => self.kandw_kgw_khw_kew_r(instr),
            Opcode::KandqKgqKhqKeq => self.kandq_kgq_khq_keq_r(instr),
            Opcode::KandbKgbKhbKeb => self.kandb_kgb_khb_keb_r(instr),
            Opcode::KanddKgdKhdKed => self.kandd_kgd_khd_ked_r(instr),

            // KANDN
            Opcode::KandnwKgwKhwKew => self.kandnw_kgw_khw_kew_r(instr),
            Opcode::KandnqKgqKhqKeq => self.kandnq_kgq_khq_keq_r(instr),
            Opcode::KandnbKgbKhbKeb => self.kandnb_kgb_khb_keb_r(instr),
            Opcode::KandndKgdKhdKed => self.kandnd_kgd_khd_ked_r(instr),

            // KOR
            Opcode::KorwKgwKhwKew => self.korw_kgw_khw_kew_r(instr),
            Opcode::KorqKgqKhqKeq => self.korq_kgq_khq_keq_r(instr),
            Opcode::KorbKgbKhbKeb => self.korb_kgb_khb_keb_r(instr),
            Opcode::KordKgdKhdKed => self.kord_kgd_khd_ked_r(instr),

            // KXOR
            Opcode::KxorwKgwKhwKew => self.kxorw_kgw_khw_kew_r(instr),
            Opcode::KxorqKgqKhqKeq => self.kxorq_kgq_khq_keq_r(instr),
            Opcode::KxorbKgbKhbKeb => self.kxorb_kgb_khb_keb_r(instr),
            Opcode::KxordKgdKhdKed => self.kxord_kgd_khd_ked_r(instr),

            // KXNOR
            Opcode::KxnorwKgwKhwKew => self.kxnorw_kgw_khw_kew_r(instr),
            Opcode::KxnorqKgqKhqKeq => self.kxnorq_kgq_khq_keq_r(instr),
            Opcode::KxnorbKgbKhbKeb => self.kxnorb_kgb_khb_keb_r(instr),
            Opcode::KxnordKgdKhdKed => self.kxnord_kgd_khd_ked_r(instr),

            // KNOT
            Opcode::KnotwKgwKew => self.knotw_kgw_kew_r(instr),
            Opcode::KnotqKgqKeq => self.knotq_kgq_keq_r(instr),
            Opcode::KnotbKgbKeb => self.knotb_kgb_keb_r(instr),
            Opcode::KnotdKgdKed => self.knotd_kgd_ked_r(instr),

            // KADD
            Opcode::KaddwKgwKhwKew => self.kaddw_kgw_khw_kew_r(instr),
            Opcode::KaddqKgqKhqKeq => self.kaddq_kgq_khq_keq_r(instr),
            Opcode::KaddbKgbKhbKeb => self.kaddb_kgb_khb_keb_r(instr),
            Opcode::KadddKgdKhdKed => self.kaddd_kgd_khd_ked_r(instr),

            // KUNPCK
            Opcode::KunpckbwKgwKhbKeb => self.kunpckbw_kgw_khb_keb_r(instr),
            Opcode::KunpckwdKgdKhwKew => self.kunpckwd_kgd_khw_kew_r(instr),
            Opcode::KunpckdqKgqKhdKed => self.kunpckdq_kgq_khd_ked_r(instr),

            // KORTEST
            Opcode::KortestwKgwKew => self.kortestw_kgw_kew_r(instr),
            Opcode::KortestqKgqKeq => self.kortestq_kgq_keq_r(instr),
            Opcode::KortestbKgbKeb => self.kortestb_kgb_keb_r(instr),
            Opcode::KortestdKgdKed => self.kortestd_kgd_ked_r(instr),

            // KTEST
            Opcode::KtestwKgwKew => self.ktestw_kgw_kew_r(instr),
            Opcode::KtestqKgqKeq => self.ktestq_kgq_keq_r(instr),
            Opcode::KtestbKgbKeb => self.ktestb_kgb_keb_r(instr),
            Opcode::KtestdKgdKed => self.ktestd_kgd_ked_r(instr),

            // KSHIFT memory form. Bochs ia_opcodes.def gives every
            // BX_IA_KSHIFT* opcode execute1 = BxError, and
            // fetchdecode_opmap_avx.cc BxOpcodeGroup_VEX_0F3A30..33 carry no
            // ATTR_MODC0, so mod != 11 decodes and raises #UD when it executes,
            // before any operand is read.
            Opcode::KshiftlbKgbKebIb
            | Opcode::KshiftlwKgwKewIb
            | Opcode::KshiftldKgdKedIb
            | Opcode::KshiftlqKgqKeqIb
            | Opcode::KshiftrbKgbKebIb
            | Opcode::KshiftrwKgwKewIb
            | Opcode::KshiftrdKgdKedIb
            | Opcode::KshiftrqKgqKeqIb
                if !instr.mod_c0() =>
            {
                self.bx_error(instr)
            }

            // KSHIFT left
            Opcode::KshiftlbKgbKebIb => self.kshiftlb_kgb_keb_ib_r(instr),
            Opcode::KshiftlwKgwKewIb => self.kshiftlw_kgw_kew_ib_r(instr),
            Opcode::KshiftldKgdKedIb => self.kshiftld_kgd_ked_ib_r(instr),
            Opcode::KshiftlqKgqKeqIb => self.kshiftlq_kgq_keq_ib_r(instr),

            // KSHIFT right
            Opcode::KshiftrbKgbKebIb => self.kshiftrb_kgb_keb_ib_r(instr),
            Opcode::KshiftrwKgwKewIb => self.kshiftrw_kgw_kew_ib_r(instr),
            Opcode::KshiftrdKgdKedIb => self.kshiftrd_kgd_ked_ib_r(instr),
            Opcode::KshiftrqKgqKeqIb => self.kshiftrq_kgq_keq_ib_r(instr),

            // SVM instructions
            Opcode::Vmrun => self.svm_vmrun(instr),
            Opcode::Vmmcall => self.svm_vmmcall(instr),
            Opcode::Vmload => self.svm_vmload(instr),
            Opcode::Vmsave => self.svm_vmsave(instr),
            Opcode::Skinit => self.svm_skinit(instr),
            Opcode::Clgi => self.svm_clgi(instr),
            Opcode::Stgi => self.svm_stgi(instr),
            Opcode::Invlpga => self.svm_invlpga(instr),

            // UD0/UD1/UD2 — intentional #UD exceptions (Linux uses UD2 for BUG()/WARN())
            Opcode::Ud0 | Opcode::Ud1 | Opcode::Ud2 => {
                self.exception(super::cpu::Exception::Ud, 0)?;
                Err(crate::cpu::CpuError::CpuLoopRestart)
            }

            _ => {
                #[cfg(debug_assertions)]
                {
                    self.diag_ia_error_count += 1;
                    self.diag_ia_error_last_rip = self.prev_rip;
                }
                tracing::error!(
                    "Unimplemented opcode: {:?} at RIP={:#x}",
                    instr.get_ia_opcode(),
                    self.prev_rip
                );
                Err(crate::cpu::CpuError::UnimplementedOpcode {
                    opcode: instr.get_ia_opcode(),
                })
            }
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::config::{BxEffAddress, BxPhyAddress};
    use crate::convert::u64_from_usize;
    use crate::cpu::builder::BxCpuBuilder;
    use crate::cpu::cpu::CpuMode;
    use crate::cpu::crregs::BxCr4;
    use crate::cpu::decoder::BxSegregs;

    /// Every opcode a CPU model admits must have somewhere to go.
    ///
    /// `execute_instruction` ends in a catch-all that returns
    /// `CpuError::UnimplementedOpcode` — an *emulator* error, which stops the
    /// host rather than faulting the guest. Upstream has no such state: Bochs
    /// points an unsupported opcode at `BxError`, and the guest takes #UD.
    ///
    /// The ISA gate (`isa_resolve_opcode`) is what keeps the two apart here: it
    /// rewrites an opcode whose CPUID feature the model lacks to
    /// `Opcode::IaError` before it can reach the dispatcher. That only holds if
    /// the set of opcodes a model *admits* is a subset of the set the
    /// dispatcher *handles* — and nothing enforced that. Advertising one more
    /// feature than the handlers cover turns a guest #UD into a host abort.
    ///
    /// Many EVEX opcodes decode but have no handler (AVX512-FP16, AVX10.2,
    /// VBMI2, AMX, ACE, VNNI, VAES, GFNI, BF16, …). Every one is gated on a
    /// feature neither shipped model advertises, so none is reachable. This
    /// test is what keeps that true.
    ///
    /// The handled set is read out of this file rather than probed by executing
    /// each opcode: executing would run real handlers against a synthetic
    /// instruction, which can fault, loop or trip a debug assertion, none of
    /// which distinguishes "handled" from "broken". Every `Opcode::` in the
    /// non-test body of this file is a match pattern — there are no comparison
    /// or call-position uses — so the parse is exact.
    #[test]
    fn every_opcode_a_model_admits_has_a_dispatcher_arm() {
        use rusty_box_decoder::opcode_isa::OPCODE_VARIANT_COUNT;

        use crate::cpu::decoder::Opcode;

        let source = include_str!("dispatcher.rs");
        let body = source.split("#[cfg(test)]").next().expect("non-test body");
        let mut handled = std::collections::HashSet::new();
        for line in body.lines() {
            let line = line.split("//").next().unwrap_or("");
            let mut rest = line;
            while let Some(at) = rest.find("Opcode::") {
                rest = &rest[at + "Opcode::".len()..];
                let end = rest
                    .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .unwrap_or(rest.len());
                handled.insert(rest[..end].to_string());
            }
        }
        assert!(
            handled.len() > 2000,
            "parsed only {} dispatcher arms — the parse broke, not the dispatcher",
            handled.len()
        );

        fn missing(
            model: crate::cpu::cpudb::CpuModel,
            handled: &std::collections::HashSet<String>,
        ) -> Vec<String> {
            let cpu = BxCpuBuilder::new_with_model(model).build().unwrap();
            (0..OPCODE_VARIANT_COUNT)
                .map(|i| Opcode::from_u16_const(i as u16))
                .filter(|op| cpu.isa_resolve_opcode(*op) == *op)
                .map(|op| std::format!("{op:?}"))
                .filter(|name| !handled.contains(name))
                .collect()
        }

        // Only a decodable opcode matters: an `Opcode` variant no table can
        // emit is unreachable however the gate resolves it. The decoder's own
        // tables are the authority, so they are read the same way this file
        // was.
        const DECODER_SRC: &[&str] = &[
            include_str!("../../../rusty_box_decoder/src/decoder/opmap.rs"),
            include_str!("../../../rusty_box_decoder/src/decoder/opmap_0f38.rs"),
            include_str!("../../../rusty_box_decoder/src/decoder/opmap_0f3a.rs"),
            include_str!("../../../rusty_box_decoder/src/decoder/opmap_evex.rs"),
            include_str!("../../../rusty_box_decoder/src/decoder/vex_shared.rs"),
            include_str!("../../../rusty_box_decoder/src/decoder/decode32.rs"),
            include_str!("../../../rusty_box_decoder/src/decoder/decode64.rs"),
            include_str!("../../../rusty_box_decoder/src/decoder/x87.rs"),
        ];
        // Collect every identifier, not just `Opcode::`-qualified ones:
        // `remap_sse_to_vex` does `use Opcode::*` and writes its arms bare, so
        // matching on the qualified form alone misses every VEX opcode the
        // remap produces — which is most of them.
        let mut decodable = std::collections::HashSet::new();
        for src in DECODER_SRC {
            for line in src.lines() {
                let line = line.split("//").next().unwrap_or("");
                for word in line.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
                    if word.starts_with(|c: char| c.is_ascii_uppercase()) {
                        decodable.insert(word.to_string());
                    }
                }
            }
        }

        // Decodable, advertised and unhandled: a guest running one of these
        // aborts the emulator instead of taking #UD. Every model counts,
        // because a gap on one model is a defect whether or not another
        // happens to hide it.
        let mut reachable = std::collections::BTreeSet::new();
        for gaps in [
            missing(crate::cpu::cpudb::CpuModel::corei7_skylake_x(), &handled),
            missing(crate::cpu::cpudb::CpuModel::amd_ryzen(), &handled),
        ] {
            reachable.extend(gaps.into_iter().filter(|g| decodable.contains(g)));
        }

        assert!(
            reachable.is_empty(),
            "{} decodable opcode(s) a shipped model admits have no dispatcher \
             arm, so a guest running one aborts the emulator instead of taking \
             #UD. Implement them, or stop advertising the feature: {reachable:?}",
            reachable.len()
        );
    }

    #[derive(Clone, Copy)]
    enum LaneWidth {
        Byte,
        Word,
        Dword,
    }

    #[derive(Clone, Copy)]
    struct VpminmaxCase {
        opcode: Opcode,
        vl: u8,
        width: LaneWidth,
        signed: bool,
        take_max: bool,
    }

    fn make_vpminmax_instr(opcode: Opcode, vl: u8) -> Instruction {
        let mut instr = Instruction::default();
        instr.set_ia_opcode(opcode);
        instr.set_vex(true);
        instr.set_vl(vl);
        instr.init(0, 0, 1, 1);
        instr.assert_mod_c0();
        instr.set_src_reg(0, 1);
        instr.set_src_reg(1, 3);
        instr.set_src_reg(2, 2);
        instr.set_seg(BxSegregs::Ds);
        instr
    }

    fn make_vpsadbw_instr(opcode: Opcode, vl: u8) -> Instruction {
        let mut instr = Instruction::default();
        instr.set_ia_opcode(opcode);
        instr.set_vex(true);
        instr.set_vl(vl);
        instr.init(0, 0, 1, 1);
        instr.assert_mod_c0();
        instr.set_src_reg(0, 1);
        instr.set_src_reg(1, 3);
        instr.set_src_reg(2, 2);
        instr.set_seg(BxSegregs::Ds);
        instr
    }

    fn make_vex_fp_logical_instr(opcode: Opcode, vl: u8) -> Instruction {
        let mut instr = Instruction::default();
        instr.set_ia_opcode(opcode);
        instr.set_vex(true);
        instr.set_vl(vl);
        instr.init(0, 0, 1, 1);
        instr.assert_mod_c0();
        instr.set_src_reg(0, 1);
        instr.set_src_reg(1, 3);
        instr.set_src_reg(2, 2);
        instr.set_seg(BxSegregs::Ds);
        instr
    }

    fn enable_sse<T: crate::cpu::instrumentation::Instrumentation>(
        cpu: &mut crate::cpu::cpu::BxCpuC<T>,
    ) {
        cpu.cr4.insert(BxCr4::OSFXSR);
        // `BxCpuBuilder::build()` only runs `initialize()`, not a hardware
        // reset, so MXCSR is left at the zeroed-allocation value — a state
        // no real CPU can be in, and one in which every exception is
        // *unmasked*. The FP handlers consult MXCSR, so an inexact result
        // there would raise #XM (or #UD, since these tests
        // leave CR4.OSXMMEXCPT clear). Apply the architectural reset value.
        cpu.mxcsr.mxcsr = crate::cpu::xmm::MXCSR_RESET;

        // A VEX-encoded write clears only as much of the register file as
        // XCR0 has made architecturally visible (Bochs `maxvl`). A builder-made
        // CPU has CR4.OSXSAVE and XCR0 clear, which on real hardware is a state
        // where every AVX instruction would #UD before reaching a handler — so
        // give these tests the register file an AVX-512-capable guest actually
        // runs with, rather than asserting against an unreachable one.
        cpu.cr4.insert(BxCr4::OSXSAVE);
        cpu.xcr0.set32(0xE7);
        cpu.handle_avx_mode_change();

        // `BxNoAVX` (Bochs proc_ctrl.cc) rejects every AVX instruction outside
        // protected mode, so a builder-made CPU — which comes up in real mode —
        // is the same unreachable configuration the comment above is about: a
        // guest cannot have XCR0.YMM enabled and still be in real mode. Put the
        // CPU in protected mode so handlers that gate on AVX availability, as
        // the BX_PREPARE_AVX ones must, see a state a guest can actually reach.
        cpu.cpu_mode = CpuMode::Ia32Protected;
    }

    fn make_legacy_round_instr(opcode: Opcode, dst: u8, src: u8, imm: u8) -> Instruction {
        let mut instr = Instruction::default();
        instr.set_ia_opcode(opcode);
        instr.init(0, 0, 1, 1);
        instr.assert_mod_c0();
        instr.set_src_reg(0, dst);
        instr.set_src_reg(1, src);
        instr.set_iq(imm as u64);
        instr.set_seg(BxSegregs::Ds);
        instr
    }
    #[test]
    fn unimplemented_opcode_error_reports_exact_opcode() {
        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = machine.ctx();
        let mut instr = Instruction::default();
        // AMX: an opcode with no dispatcher arm, which no decoder table
        // produces.
        instr.set_ia_opcode(Opcode::Tdpbf16psTnnnTrmTreg);

        let error = cpu.execute_instruction(&instr).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Unimplemented opcode: Tdpbf16psTnnnTrmTreg"
        );
        match error {
            crate::cpu::CpuError::UnimplementedOpcode { opcode } => {
                assert_eq!(format!("{opcode:?}"), "Tdpbf16psTnnnTrmTreg");
            }
            other => panic!("expected unimplemented opcode error, got {other:?}"),
        }
    }

    #[test]
    fn roundsd_legacy_regression_for_ubuntu_guest_userspace() {
        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = machine.ctx();
        enable_sse(&mut cpu);
        let instr = make_legacy_round_instr(Opcode::RoundsdVsdWsdIb, 1, 3, 3);

        for i in 0..8 {
            cpu.vmm[1].set_zmm64u(i, 0xA5A5_0000_0000_0000 | i as u64);
        }
        cpu.vmm[3].set_zmm64u(0, 1.75f64.to_bits());

        cpu.execute_instruction(&instr).unwrap();

        assert_eq!(cpu.vmm[1].zmm64u(0), 1.0f64.to_bits());
        for i in 1..8 {
            assert_eq!(cpu.vmm[1].zmm64u(i), 0xA5A5_0000_0000_0000 | i as u64);
        }
    }

    #[test]
    fn legacy_sse41_round_family_register_semantics() {
        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = machine.ctx();
        enable_sse(&mut cpu);

        for i in 0..8 {
            cpu.vmm[1].set_zmm64u(i, 0x5A5A_0000_0000_0000 | i as u64);
        }
        cpu.vmm[3].set_zmm32u(0, 1.25f32.to_bits());
        cpu.vmm[3].set_zmm32u(1, 1.75f32.to_bits());
        cpu.vmm[3].set_zmm32u(2, (-1.25f32).to_bits());
        cpu.vmm[3].set_zmm32u(3, (-1.75f32).to_bits());
        let instr = make_legacy_round_instr(Opcode::RoundpsVpsWpsIb, 1, 3, 1);
        cpu.execute_instruction(&instr).unwrap();
        assert_eq!(cpu.vmm[1].zmm32u(0), 1.0f32.to_bits());
        assert_eq!(cpu.vmm[1].zmm32u(1), 1.0f32.to_bits());
        assert_eq!(cpu.vmm[1].zmm32u(2), (-2.0f32).to_bits());
        assert_eq!(cpu.vmm[1].zmm32u(3), (-2.0f32).to_bits());
        assert_eq!(cpu.vmm[1].zmm64u(2), 0x5A5A_0000_0000_0000 | 2);

        cpu.vmm[3].set_zmm64u(0, 1.25f64.to_bits());
        cpu.vmm[3].set_zmm64u(1, (-1.25f64).to_bits());
        let instr = make_legacy_round_instr(Opcode::RoundpdVpdWpdIb, 1, 3, 2);
        cpu.execute_instruction(&instr).unwrap();
        assert_eq!(cpu.vmm[1].zmm64u(0), 2.0f64.to_bits());
        assert_eq!(cpu.vmm[1].zmm64u(1), (-1.0f64).to_bits());
        assert_eq!(cpu.vmm[1].zmm64u(2), 0x5A5A_0000_0000_0000 | 2);

        cpu.vmm[1].set_zmm32u(0, 0xDEAD_BEEF);
        cpu.vmm[1].set_zmm32u(1, 0xCAFE_BABE);
        cpu.vmm[1].set_zmm32u(2, 0xFEED_FACE);
        cpu.vmm[1].set_zmm32u(3, 0x8BAD_F00D);
        cpu.vmm[3].set_zmm32u(0, (-1.75f32).to_bits());
        let instr = make_legacy_round_instr(Opcode::RoundssVssWssIb, 1, 3, 3);
        cpu.execute_instruction(&instr).unwrap();
        assert_eq!(cpu.vmm[1].zmm32u(0), (-1.0f32).to_bits());
        assert_eq!(cpu.vmm[1].zmm32u(1), 0xCAFE_BABE);
        assert_eq!(cpu.vmm[1].zmm32u(2), 0xFEED_FACE);
        assert_eq!(cpu.vmm[1].zmm32u(3), 0x8BAD_F00D);

        cpu.vmm[1].set_zmm64u(0, 0xDEAD_BEEF_DEAD_BEEF);
        cpu.vmm[1].set_zmm64u(1, 0xCAFE_BABE_CAFE_BABE);
        cpu.vmm[3].set_zmm64u(0, (-2.5f64).to_bits());
        let instr = make_legacy_round_instr(Opcode::RoundsdVsdWsdIb, 1, 3, 0);
        cpu.execute_instruction(&instr).unwrap();
        assert_eq!(cpu.vmm[1].zmm64u(0), (-2.0f64).to_bits());
        assert_eq!(cpu.vmm[1].zmm64u(1), 0xCAFE_BABE_CAFE_BABE);
    }

    #[test]
    fn vex_vpminub_ymm_register_regression_for_ubuntu_opcode() {
        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = machine.ctx();
        enable_sse(&mut cpu);
        let instr = make_vpminmax_instr(Opcode::V256VpminubVdqHdqWdq, 1);

        for i in 0..64 {
            cpu.vmm[1].set_zmmubyte(i, 0xA5);
        }
        for i in 0..32 {
            let src1 = [0x80, 0xFF, 0x00, 0x7F][i % 4];
            let src2 = [0xFF, 0x00, 0x7F, 0x80][i % 4];
            cpu.vmm[2].set_zmmubyte(i, src1);
            cpu.vmm[3].set_zmmubyte(i, src2);
        }

        cpu.execute_instruction(&instr).unwrap();

        for i in 0..32 {
            let expected = core::cmp::min(cpu.vmm[2].zmmubyte(i), cpu.vmm[3].zmmubyte(i));
            assert_eq!(cpu.vmm[1].zmmubyte(i), expected, "byte lane {i}");
        }
        for i in 32..64 {
            assert_eq!(cpu.vmm[1].zmmubyte(i), 0, "upper byte lane {i}");
        }
    }

    #[test]
    fn vex_vpsadbw_register_semantics_cover_v128_v256() {
        for (opcode, vl, qword_count) in [
            (Opcode::V128VpsadbwVdqHdqWdq, 0, 2),
            (Opcode::V256VpsadbwVdqHdqWdq, 1, 4),
        ] {
            let mut machine =
                crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
            let mut cpu = machine.ctx();
            enable_sse(&mut cpu);
            let instr = make_vpsadbw_instr(opcode, vl);

            for i in 0..64 {
                cpu.vmm[1].set_zmmubyte(i, 0xA5);
            }
            for i in 0..(qword_count * 8) {
                let src1 = [0, 1, 127, 128, 254, 255, 42, 200][i % 8];
                let src2 = [255, 254, 128, 127, 1, 0, 200, 42][i % 8];
                cpu.vmm[2].set_zmmubyte(i, src1);
                cpu.vmm[3].set_zmmubyte(i, src2);
            }

            cpu.execute_instruction(&instr).unwrap();

            for qword in 0..qword_count {
                let expected = (0..8)
                    .map(|j| {
                        let byte = qword * 8 + j;
                        (cpu.vmm[2].zmmubyte(byte) as i16 - cpu.vmm[3].zmmubyte(byte) as i16)
                            .unsigned_abs() as u64
                    })
                    .sum::<u64>();
                assert_eq!(
                    cpu.vmm[1].zmm64u(qword),
                    expected,
                    "{opcode:?} qword {qword}"
                );
            }
            for qword in qword_count..8 {
                assert_eq!(
                    cpu.vmm[1].zmm64u(qword),
                    0,
                    "{opcode:?} upper qword {qword}"
                );
            }
        }
    }

    #[test]
    fn vex_vpsadbw_memory_source_uses_rm_operand() {
        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = machine.ctx();
        enable_sse(&mut cpu);

        let mut instr = Instruction::default();
        instr.set_ia_opcode(Opcode::V256VpsadbwVdqHdqWdq);
        instr.set_vex(true);
        instr.set_vl(1);
        instr.init(0, 0, 1, 1);
        instr.set_src_reg(0, 1);
        instr.set_src_reg(2, 2);
        instr.set_sib_base(rusty_box_decoder::instruction::GprIndex::Rbx as usize as u8);
        instr.set_sib_index(4);
        instr.set_sib_scale(0);
        instr.set_displ32(0);
        instr.set_seg(BxSegregs::Ds);

        cpu.set_gpr64(
            rusty_box_decoder::instruction::GprIndex::Rbx as usize,
            0x4000,
        );
        let mut rm_bytes = [0u8; 32];
        for (i, byte) in rm_bytes.iter_mut().enumerate() {
            *byte = [255, 0, 128, 127, 1, 254, 64, 192][i % 8];
            cpu.write_virtual_byte_64(
                BxSegregs::Ds,
                BxEffAddress::new(0x4000 + u64_from_usize(i)),
                *byte,
            )
            .unwrap();
            cpu.vmm[2].set_zmmubyte(i, [0, 255, 127, 128, 254, 1, 192, 64][i % 8]);
        }
        for i in 0..64 {
            cpu.vmm[1].set_zmmubyte(i, 0xA5);
        }

        cpu.execute_instruction(&instr).unwrap();

        for qword in 0..4 {
            let expected = (0..8)
                .map(|j| {
                    let byte = qword * 8 + j;
                    (cpu.vmm[2].zmmubyte(byte) as i16 - rm_bytes[byte] as i16).unsigned_abs() as u64
                })
                .sum::<u64>();
            assert_eq!(cpu.vmm[1].zmm64u(qword), expected, "qword {qword}");
        }
        for qword in 4..8 {
            assert_eq!(cpu.vmm[1].zmm64u(qword), 0, "upper qword {qword}");
        }
    }

    /// The two 4 KiB pages above 4 GiB the BTS tests address, and the physical
    /// frames `long_mode_with_high_pages` maps them onto. Their 32-bit
    /// truncations, 0x4000 and 0x5000, stay identity-mapped, so a truncated
    /// access and a correct one reach different RAM.
    const HIGH_DWORD_PAGE: u64 = 0x1_0000_4000;
    const HIGH_DWORD_FRAME: u64 = 0x2_0000;
    const HIGH_WORD_PAGE: u64 = 0x1_0000_5000;
    const HIGH_WORD_FRAME: u64 = 0x2_1000;

    /// A processor in 64-bit mode as a guest reaches it: a 64-bit code
    /// segment, CR0.PG, CR4.PAE and EFER.LMA over a 4-level map. The low
    /// 2 MiB is identity-mapped; `HIGH_DWORD_PAGE` and `HIGH_WORD_PAGE` map
    /// onto frames of their own. No GDT backs the selectors, so nothing here
    /// may reload a segment register.
    fn long_mode_with_high_pages(
        machine: &mut crate::cpu::exec_ctx::TestMachine,
    ) -> crate::cpu::exec_ctx::ExecCtx<'_, ()> {
        use crate::cpu::api_bridge::SegmentSize;
        use crate::cpu::instrumentation::X86Reg;

        const PML4: u64 = 0x1_0000;
        const PDPT: u64 = 0x1_1000;
        const LOW_DIRECTORY: u64 = 0x1_2000;
        const HIGH_DIRECTORY: u64 = 0x1_3000;
        const HIGH_TABLE: u64 = 0x1_4000;
        const PRESENT_WRITABLE: u64 = 0x3;
        const LARGE_PAGE: u64 = 0x80;
        /// PDPT slot of the gigabyte at 4 GiB, and each high page's slot in
        /// the table under it.
        const HIGH_PDPT_SLOT: u64 = HIGH_DWORD_PAGE >> 30;
        const HIGH_DWORD_SLOT: u64 = (HIGH_DWORD_PAGE >> 12) & 0x1FF;
        const HIGH_WORD_SLOT: u64 = (HIGH_WORD_PAGE >> 12) & 0x1FF;

        let memory = machine.memory_mut();
        let mut map = |at: u64, entry: u64| {
            let bytes = entry.to_le_bytes();
            let copied = memory
                .write_ram(BxPhyAddress::new(at), &bytes)
                .expect("the page tables are RAM");
            assert_eq!(
                copied,
                bytes.len(),
                "the entry at {at:#x} reached RAM whole"
            );
        };
        map(PML4, PDPT | PRESENT_WRITABLE);
        map(PDPT, LOW_DIRECTORY | PRESENT_WRITABLE);
        map(LOW_DIRECTORY, PRESENT_WRITABLE | LARGE_PAGE);
        map(PDPT + HIGH_PDPT_SLOT * 8, HIGH_DIRECTORY | PRESENT_WRITABLE);
        map(HIGH_DIRECTORY, HIGH_TABLE | PRESENT_WRITABLE);
        map(
            HIGH_TABLE + HIGH_DWORD_SLOT * 8,
            HIGH_DWORD_FRAME | PRESENT_WRITABLE,
        );
        map(
            HIGH_TABLE + HIGH_WORD_SLOT * 8,
            HIGH_WORD_FRAME | PRESENT_WRITABLE,
        );

        let mut cpu = machine.ctx();
        cpu.reset(crate::cpu::ResetReason::Hardware);
        cpu.set_seg_for_api(X86Reg::Cs, 0x08, 0, 0xFFFF_FFFF, SegmentSize::Long64);
        for reg in [X86Reg::Ds, X86Reg::Es, X86Reg::Ss, X86Reg::Fs, X86Reg::Gs] {
            cpu.set_seg_for_api(reg, 0x10, 0, 0xFFFF_FFFF, SegmentSize::Bits32);
        }
        cpu.enter_long_mode_for_api(PML4);
        assert!(cpu.long64_mode(), "the processor is in 64-bit mode");
        cpu
    }

    #[test]
    fn bts_ed_gd_memory_keeps_64_bit_effective_address() {
        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = long_mode_with_high_pages(&mut machine);

        const LOW_ADDR: u64 = 0x4000;
        const HIGH_ADDR: u64 = HIGH_DWORD_PAGE;
        cpu.write_virtual_dword_64(BxSegregs::Ds, BxEffAddress::new(LOW_ADDR), 0x1234_0000)
            .unwrap();
        cpu.write_virtual_dword_64(BxSegregs::Ds, BxEffAddress::new(HIGH_ADDR), 0xABCD_0000)
            .unwrap();
        cpu.set_rbx(HIGH_ADDR);
        cpu.set_r14(1);

        let mut instr = Instruction::default();
        instr.set_ia_opcode(Opcode::BtsEdGd);
        instr.init(1, 0, 0, 1);
        instr.set_src_reg(
            1,
            rusty_box_decoder::instruction::GprIndex::R14 as usize as u8,
        );
        instr.set_sib_base(rusty_box_decoder::instruction::GprIndex::Rbx as usize as u8);
        instr.set_sib_index(4);
        instr.set_sib_scale(0);
        instr.set_displ32(0);
        instr.set_seg(BxSegregs::Ds);

        cpu.execute_instruction(&instr).unwrap();
        assert_eq!(
            cpu.read_virtual_dword_64(BxSegregs::Ds, BxEffAddress::new(HIGH_ADDR))
                .unwrap(),
            0xABCD_0002,
            "BTS Ed,Gd sets the bit at its 64-bit effective address"
        );
        assert_eq!(
            cpu.read_virtual_dword_64(BxSegregs::Ds, BxEffAddress::new(LOW_ADDR))
                .unwrap(),
            0x1234_0000,
            "BTS Ed,Gd in 64-bit address mode must not truncate the memory address"
        );
    }

    #[test]
    fn bts_ew_gw_memory_keeps_64_bit_effective_address() {
        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = long_mode_with_high_pages(&mut machine);

        const LOW_ADDR: u64 = 0x5000;
        const HIGH_ADDR: u64 = HIGH_WORD_PAGE;
        cpu.write_virtual_word_64(BxSegregs::Ds, BxEffAddress::new(LOW_ADDR), 0x1200)
            .unwrap();
        cpu.write_virtual_word_64(BxSegregs::Ds, BxEffAddress::new(HIGH_ADDR), 0xAB00)
            .unwrap();
        cpu.set_rbx(HIGH_ADDR);
        cpu.set_r14(1);

        let mut instr = Instruction::default();
        instr.set_ia_opcode(Opcode::BtsEwGw);
        instr.init(0, 0, 0, 1);
        instr.set_src_reg(
            1,
            rusty_box_decoder::instruction::GprIndex::R14 as usize as u8,
        );
        instr.set_sib_base(rusty_box_decoder::instruction::GprIndex::Rbx as usize as u8);
        instr.set_sib_index(4);
        instr.set_sib_scale(0);
        instr.set_displ32(0);
        instr.set_seg(BxSegregs::Ds);

        cpu.execute_instruction(&instr).unwrap();
        assert_eq!(
            cpu.read_virtual_word_64(BxSegregs::Ds, BxEffAddress::new(HIGH_ADDR))
                .unwrap(),
            0xAB02,
            "BTS Ew,Gw sets the bit at its 64-bit effective address"
        );
        assert_eq!(
            cpu.read_virtual_word_64(BxSegregs::Ds, BxEffAddress::new(LOW_ADDR))
                .unwrap(),
            0x1200,
            "BTS Ew,Gw in 64-bit address mode must not truncate the memory address"
        );
    }

    #[derive(Clone, Copy)]
    enum VexLogicalOp {
        And,
        AndNot,
        Or,
        Xor,
    }

    fn expected_vex_logical(src1: u64, src2: u64, op: VexLogicalOp) -> u64 {
        match op {
            VexLogicalOp::And => src1 & src2,
            VexLogicalOp::AndNot => !src1 & src2,
            VexLogicalOp::Or => src1 | src2,
            VexLogicalOp::Xor => src1 ^ src2,
        }
    }

    #[test]
    fn vex_fp_logical_family_register_semantics_cover_vl128_vl256() {
        for (opcode, op) in [
            (Opcode::VandpsVpsHpsWps, VexLogicalOp::And),
            (Opcode::VandpdVpdHpdWpd, VexLogicalOp::And),
            (Opcode::VandnpsVpsHpsWps, VexLogicalOp::AndNot),
            (Opcode::VandnpdVpdHpdWpd, VexLogicalOp::AndNot),
            (Opcode::VorpsVpsHpsWps, VexLogicalOp::Or),
            (Opcode::VorpdVpdHpdWpd, VexLogicalOp::Or),
            (Opcode::VxorpsVpsHpsWps, VexLogicalOp::Xor),
            (Opcode::VxorpdVpdHpdWpd, VexLogicalOp::Xor),
        ] {
            for (vl, qword_count) in [(0, 2), (1, 4)] {
                let mut machine = crate::cpu::exec_ctx::TestMachine::with_model(
                    crate::cpu::CpuModel::amd_ryzen(),
                );
                let mut cpu = machine.ctx();
                enable_sse(&mut cpu);
                let instr = make_vex_fp_logical_instr(opcode, vl);
                for qword in 0..8 {
                    cpu.vmm[1].set_zmm64u(qword, 0xA5A5_A5A5_A5A5_A5A5);
                    cpu.vmm[2].set_zmm64u(
                        qword,
                        0xF0F0_0000_1234_5678u64.rotate_left((qword * 7) as u32),
                    );
                    cpu.vmm[3].set_zmm64u(
                        qword,
                        0x0F0F_FFFF_8765_4321u64.rotate_right((qword * 5) as u32),
                    );
                }

                cpu.execute_instruction(&instr).unwrap();

                for qword in 0..qword_count {
                    assert_eq!(
                        cpu.vmm[1].zmm64u(qword),
                        expected_vex_logical(
                            cpu.vmm[2].zmm64u(qword),
                            cpu.vmm[3].zmm64u(qword),
                            op
                        ),
                        "{opcode:?} VL{vl} qword {qword}"
                    );
                }
                for qword in qword_count..8 {
                    assert_eq!(
                        cpu.vmm[1].zmm64u(qword),
                        0,
                        "{opcode:?} VL{vl} upper qword {qword}"
                    );
                }
            }
        }
    }

    #[test]
    fn vex_vxorps_memory_source_uses_rm_operand() {
        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = machine.ctx();
        enable_sse(&mut cpu);

        let mut instr = Instruction::default();
        instr.set_ia_opcode(Opcode::VxorpsVpsHpsWps);
        instr.set_vex(true);
        instr.set_vl(1);
        instr.init(0, 0, 1, 1);
        instr.set_src_reg(0, 1);
        instr.set_src_reg(2, 2);
        instr.set_sib_base(rusty_box_decoder::instruction::GprIndex::Rbx as usize as u8);
        instr.set_sib_index(4);
        instr.set_sib_scale(0);
        instr.set_displ32(0);
        instr.set_seg(BxSegregs::Ds);

        cpu.set_rbx(0x6000);
        let mut rm_qwords = [0u64; 4];
        for qword in 0..4 {
            let src1 = 0x0123_4567_89AB_CDEFu64.rotate_left((qword * 11) as u32);
            let src2 = 0xFEDC_BA98_7654_3210u64.rotate_right((qword * 13) as u32);
            rm_qwords[qword] = src2;
            cpu.vmm[2].set_zmm64u(qword, src1);
            cpu.write_virtual_qword_64(
                BxSegregs::Ds,
                BxEffAddress::new(0x6000 + u64_from_usize(qword * 8)),
                src2,
            )
            .unwrap();
        }
        for qword in 0..8 {
            cpu.vmm[1].set_zmm64u(qword, 0x5A5A_5A5A_5A5A_5A5A);
        }

        cpu.execute_instruction(&instr).unwrap();

        for qword in 0..4 {
            assert_eq!(
                cpu.vmm[1].zmm64u(qword),
                cpu.vmm[2].zmm64u(qword) ^ rm_qwords[qword],
                "memory qword {qword}"
            );
        }
        for qword in 4..8 {
            assert_eq!(cpu.vmm[1].zmm64u(qword), 0, "upper qword {qword}");
        }
    }

    #[test]
    fn vex_vpermq_register_semantics_match_bochs() {
        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = machine.ctx();
        enable_sse(&mut cpu);

        let mut instr = Instruction::default();
        instr.set_ia_opcode(Opcode::V256VpermqVdqWdqIb);
        instr.set_vex(true);
        instr.set_vl(1);
        instr.init(0, 0, 1, 1);
        instr.assert_mod_c0();
        instr.set_src_reg(0, 1);
        instr.set_src_reg(1, 3);
        instr.set_iq(0b11_00_10_01);
        instr.set_seg(BxSegregs::Ds);

        let source = [
            0x1111_1111_1111_1111,
            0x2222_2222_2222_2222,
            0x3333_3333_3333_3333,
            0x4444_4444_4444_4444,
        ];
        for qword in 0..4 {
            cpu.vmm[3].set_zmm64u(qword, source[qword]);
        }
        for qword in 0..8 {
            cpu.vmm[1].set_zmm64u(qword, 0xA5A5_A5A5_A5A5_A5A5);
        }

        cpu.execute_instruction(&instr).unwrap();

        assert_eq!(cpu.vmm[1].zmm64u(0), source[1]);
        assert_eq!(cpu.vmm[1].zmm64u(1), source[2]);
        assert_eq!(cpu.vmm[1].zmm64u(2), source[0]);
        assert_eq!(cpu.vmm[1].zmm64u(3), source[3]);
        for qword in 4..8 {
            assert_eq!(cpu.vmm[1].zmm64u(qword), 0, "upper qword {qword}");
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum VexFmaForm {
        F132,
        F213,
        F231,
    }

    #[derive(Clone, Copy, Debug)]
    enum VexPackedFmaOp {
        Fmadd,
        Fmsub,
        Fnmadd,
        Fnmsub,
        FmaddSub,
        FmsubAdd,
    }

    #[derive(Clone, Copy, Debug)]
    enum VexScalarFmaOp {
        Fmadd,
        Fmsub,
        Fnmadd,
        Fnmsub,
    }

    fn vex_packed_fma_opcode(form: VexFmaForm, op: VexPackedFmaOp, is_double: bool) -> Opcode {
        match (form, op, is_double) {
            (VexFmaForm::F132, VexPackedFmaOp::Fmadd, false) => Opcode::Vfmadd132psVpsHpsWps,
            (VexFmaForm::F132, VexPackedFmaOp::Fmadd, true) => Opcode::Vfmadd132pdVpdHpdWpd,
            (VexFmaForm::F132, VexPackedFmaOp::Fmsub, false) => Opcode::Vfmsub132psVpsHpsWps,
            (VexFmaForm::F132, VexPackedFmaOp::Fmsub, true) => Opcode::Vfmsub132pdVpdHpdWpd,
            (VexFmaForm::F132, VexPackedFmaOp::Fnmadd, false) => Opcode::Vfnmadd132psVpsHpsWps,
            (VexFmaForm::F132, VexPackedFmaOp::Fnmadd, true) => Opcode::Vfnmadd132pdVpdHpdWpd,
            (VexFmaForm::F132, VexPackedFmaOp::Fnmsub, false) => Opcode::Vfnmsub132psVpsHpsWps,
            (VexFmaForm::F132, VexPackedFmaOp::Fnmsub, true) => Opcode::Vfnmsub132pdVpdHpdWpd,
            (VexFmaForm::F132, VexPackedFmaOp::FmaddSub, false) => Opcode::Vfmaddsub132psVpsHpsWps,
            (VexFmaForm::F132, VexPackedFmaOp::FmaddSub, true) => Opcode::Vfmaddsub132pdVpdHpdWpd,
            (VexFmaForm::F132, VexPackedFmaOp::FmsubAdd, false) => Opcode::Vfmsubadd132psVpsHpsWps,
            (VexFmaForm::F132, VexPackedFmaOp::FmsubAdd, true) => Opcode::Vfmsubadd132pdVpdHpdWpd,

            (VexFmaForm::F213, VexPackedFmaOp::Fmadd, false) => Opcode::Vfmadd213psVpsHpsWps,
            (VexFmaForm::F213, VexPackedFmaOp::Fmadd, true) => Opcode::Vfmadd213pdVpdHpdWpd,
            (VexFmaForm::F213, VexPackedFmaOp::Fmsub, false) => Opcode::Vfmsub213psVpsHpsWps,
            (VexFmaForm::F213, VexPackedFmaOp::Fmsub, true) => Opcode::Vfmsub213pdVpdHpdWpd,
            (VexFmaForm::F213, VexPackedFmaOp::Fnmadd, false) => Opcode::Vfnmadd213psVpsHpsWps,
            (VexFmaForm::F213, VexPackedFmaOp::Fnmadd, true) => Opcode::Vfnmadd213pdVpdHpdWpd,
            (VexFmaForm::F213, VexPackedFmaOp::Fnmsub, false) => Opcode::Vfnmsub213psVpsHpsWps,
            (VexFmaForm::F213, VexPackedFmaOp::Fnmsub, true) => Opcode::Vfnmsub213pdVpdHpdWpd,
            (VexFmaForm::F213, VexPackedFmaOp::FmaddSub, false) => Opcode::Vfmaddsub213psVpsHpsWps,
            (VexFmaForm::F213, VexPackedFmaOp::FmaddSub, true) => Opcode::Vfmaddsub213pdVpdHpdWpd,
            (VexFmaForm::F213, VexPackedFmaOp::FmsubAdd, false) => Opcode::Vfmsubadd213psVpsHpsWps,
            (VexFmaForm::F213, VexPackedFmaOp::FmsubAdd, true) => Opcode::Vfmsubadd213pdVpdHpdWpd,

            (VexFmaForm::F231, VexPackedFmaOp::Fmadd, false) => Opcode::Vfmadd231psVpsHpsWps,
            (VexFmaForm::F231, VexPackedFmaOp::Fmadd, true) => Opcode::Vfmadd231pdVpdHpdWpd,
            (VexFmaForm::F231, VexPackedFmaOp::Fmsub, false) => Opcode::Vfmsub231psVpsHpsWps,
            (VexFmaForm::F231, VexPackedFmaOp::Fmsub, true) => Opcode::Vfmsub231pdVpdHpdWpd,
            (VexFmaForm::F231, VexPackedFmaOp::Fnmadd, false) => Opcode::Vfnmadd231psVpsHpsWps,
            (VexFmaForm::F231, VexPackedFmaOp::Fnmadd, true) => Opcode::Vfnmadd231pdVpdHpdWpd,
            (VexFmaForm::F231, VexPackedFmaOp::Fnmsub, false) => Opcode::Vfnmsub231psVpsHpsWps,
            (VexFmaForm::F231, VexPackedFmaOp::Fnmsub, true) => Opcode::Vfnmsub231pdVpdHpdWpd,
            (VexFmaForm::F231, VexPackedFmaOp::FmaddSub, false) => Opcode::Vfmaddsub231psVpsHpsWps,
            (VexFmaForm::F231, VexPackedFmaOp::FmaddSub, true) => Opcode::Vfmaddsub231pdVpdHpdWpd,
            (VexFmaForm::F231, VexPackedFmaOp::FmsubAdd, false) => Opcode::Vfmsubadd231psVpsHpsWps,
            (VexFmaForm::F231, VexPackedFmaOp::FmsubAdd, true) => Opcode::Vfmsubadd231pdVpdHpdWpd,
        }
    }

    fn vex_scalar_fma_opcode(form: VexFmaForm, op: VexScalarFmaOp, is_double: bool) -> Opcode {
        match (form, op, is_double) {
            (VexFmaForm::F132, VexScalarFmaOp::Fmadd, false) => Opcode::Vfmadd132ssVpsHssWss,
            (VexFmaForm::F132, VexScalarFmaOp::Fmadd, true) => Opcode::Vfmadd132sdVpdHsdWsd,
            (VexFmaForm::F132, VexScalarFmaOp::Fmsub, false) => Opcode::Vfmsub132ssVpsHssWss,
            (VexFmaForm::F132, VexScalarFmaOp::Fmsub, true) => Opcode::Vfmsub132sdVpdHsdWsd,
            (VexFmaForm::F132, VexScalarFmaOp::Fnmadd, false) => Opcode::Vfnmadd132ssVpsHssWss,
            (VexFmaForm::F132, VexScalarFmaOp::Fnmadd, true) => Opcode::Vfnmadd132sdVpdHsdWsd,
            (VexFmaForm::F132, VexScalarFmaOp::Fnmsub, false) => Opcode::Vfnmsub132ssVpsHssWss,
            (VexFmaForm::F132, VexScalarFmaOp::Fnmsub, true) => Opcode::Vfnmsub132sdVpdHsdWsd,

            (VexFmaForm::F213, VexScalarFmaOp::Fmadd, false) => Opcode::Vfmadd213ssVpsHssWss,
            (VexFmaForm::F213, VexScalarFmaOp::Fmadd, true) => Opcode::Vfmadd213sdVpdHsdWsd,
            (VexFmaForm::F213, VexScalarFmaOp::Fmsub, false) => Opcode::Vfmsub213ssVpsHssWss,
            (VexFmaForm::F213, VexScalarFmaOp::Fmsub, true) => Opcode::Vfmsub213sdVpdHsdWsd,
            (VexFmaForm::F213, VexScalarFmaOp::Fnmadd, false) => Opcode::Vfnmadd213ssVpsHssWss,
            (VexFmaForm::F213, VexScalarFmaOp::Fnmadd, true) => Opcode::Vfnmadd213sdVpdHsdWsd,
            (VexFmaForm::F213, VexScalarFmaOp::Fnmsub, false) => Opcode::Vfnmsub213ssVpsHssWss,
            (VexFmaForm::F213, VexScalarFmaOp::Fnmsub, true) => Opcode::Vfnmsub213sdVpdHsdWsd,

            (VexFmaForm::F231, VexScalarFmaOp::Fmadd, false) => Opcode::Vfmadd231ssVpsHssWss,
            (VexFmaForm::F231, VexScalarFmaOp::Fmadd, true) => Opcode::Vfmadd231sdVpdHsdWsd,
            (VexFmaForm::F231, VexScalarFmaOp::Fmsub, false) => Opcode::Vfmsub231ssVpsHssWss,
            (VexFmaForm::F231, VexScalarFmaOp::Fmsub, true) => Opcode::Vfmsub231sdVpdHsdWsd,
            (VexFmaForm::F231, VexScalarFmaOp::Fnmadd, false) => Opcode::Vfnmadd231ssVpsHssWss,
            (VexFmaForm::F231, VexScalarFmaOp::Fnmadd, true) => Opcode::Vfnmadd231sdVpdHsdWsd,
            (VexFmaForm::F231, VexScalarFmaOp::Fnmsub, false) => Opcode::Vfnmsub231ssVpsHssWss,
            (VexFmaForm::F231, VexScalarFmaOp::Fnmsub, true) => Opcode::Vfnmsub231sdVpdHsdWsd,
        }
    }

    fn vex_fma_order_f32(form: VexFmaForm, v: f32, h: f32, w: f32) -> (f32, f32, f32) {
        match form {
            VexFmaForm::F132 => (v, w, h),
            VexFmaForm::F213 => (h, v, w),
            VexFmaForm::F231 => (h, w, v),
        }
    }

    fn vex_fma_order_f64(form: VexFmaForm, v: f64, h: f64, w: f64) -> (f64, f64, f64) {
        match form {
            VexFmaForm::F132 => (v, w, h),
            VexFmaForm::F213 => (h, v, w),
            VexFmaForm::F231 => (h, w, v),
        }
    }

    fn vex_packed_fma_result_f32(op: VexPackedFmaOp, lane: usize, a: f32, b: f32, c: f32) -> f32 {
        match op {
            VexPackedFmaOp::Fmadd => a.mul_add(b, c),
            VexPackedFmaOp::Fmsub => a.mul_add(b, -c),
            VexPackedFmaOp::Fnmadd => (-a).mul_add(b, c),
            VexPackedFmaOp::Fnmsub => (-a).mul_add(b, -c),
            VexPackedFmaOp::FmaddSub => {
                if lane % 2 == 0 {
                    a.mul_add(b, -c)
                } else {
                    a.mul_add(b, c)
                }
            }
            VexPackedFmaOp::FmsubAdd => {
                if lane % 2 == 0 {
                    a.mul_add(b, c)
                } else {
                    a.mul_add(b, -c)
                }
            }
        }
    }

    fn vex_packed_fma_result_f64(op: VexPackedFmaOp, lane: usize, a: f64, b: f64, c: f64) -> f64 {
        match op {
            VexPackedFmaOp::Fmadd => a.mul_add(b, c),
            VexPackedFmaOp::Fmsub => a.mul_add(b, -c),
            VexPackedFmaOp::Fnmadd => (-a).mul_add(b, c),
            VexPackedFmaOp::Fnmsub => (-a).mul_add(b, -c),
            VexPackedFmaOp::FmaddSub => {
                if lane % 2 == 0 {
                    a.mul_add(b, -c)
                } else {
                    a.mul_add(b, c)
                }
            }
            VexPackedFmaOp::FmsubAdd => {
                if lane % 2 == 0 {
                    a.mul_add(b, c)
                } else {
                    a.mul_add(b, -c)
                }
            }
        }
    }

    fn vex_scalar_fma_result_f32(op: VexScalarFmaOp, a: f32, b: f32, c: f32) -> f32 {
        match op {
            VexScalarFmaOp::Fmadd => a.mul_add(b, c),
            VexScalarFmaOp::Fmsub => a.mul_add(b, -c),
            VexScalarFmaOp::Fnmadd => (-a).mul_add(b, c),
            VexScalarFmaOp::Fnmsub => (-a).mul_add(b, -c),
        }
    }

    fn vex_scalar_fma_result_f64(op: VexScalarFmaOp, a: f64, b: f64, c: f64) -> f64 {
        match op {
            VexScalarFmaOp::Fmadd => a.mul_add(b, c),
            VexScalarFmaOp::Fmsub => a.mul_add(b, -c),
            VexScalarFmaOp::Fnmadd => (-a).mul_add(b, c),
            VexScalarFmaOp::Fnmsub => (-a).mul_add(b, -c),
        }
    }

    #[test]
    fn vex_fma3_packed_register_semantics_match_bochs() {
        for form in [VexFmaForm::F132, VexFmaForm::F213, VexFmaForm::F231] {
            for op in [
                VexPackedFmaOp::Fmadd,
                VexPackedFmaOp::Fmsub,
                VexPackedFmaOp::Fnmadd,
                VexPackedFmaOp::Fnmsub,
                VexPackedFmaOp::FmaddSub,
                VexPackedFmaOp::FmsubAdd,
            ] {
                for is_double in [false, true] {
                    for vl in [0, 1] {
                        let lanes = match (is_double, vl) {
                            (false, 0) => 4,
                            (false, 1) => 8,
                            (true, 0) => 2,
                            (true, 1) => 4,
                            _ => unreachable!(),
                        };
                        let opcode = vex_packed_fma_opcode(form, op, is_double);
                        let mut machine = crate::cpu::exec_ctx::TestMachine::with_model(
                            crate::cpu::CpuModel::amd_ryzen(),
                        );
                        let mut cpu = machine.ctx();
                        enable_sse(&mut cpu);

                        let mut instr = Instruction::default();
                        instr.set_ia_opcode(opcode);
                        instr.set_vex(true);
                        instr.set_vl(vl);
                        instr.init(0, 0, 1, 1);
                        instr.assert_mod_c0();
                        instr.set_src_reg(0, 1);
                        instr.set_src_reg(1, 3);
                        instr.set_src_reg(2, 2);
                        instr.set_seg(BxSegregs::Ds);

                        for qword in 0..8 {
                            cpu.vmm[1].set_zmm64u(qword, 0xA5A5_A5A5_A5A5_A5A5);
                            cpu.vmm[2].set_zmm64u(qword, 0);
                            cpu.vmm[3].set_zmm64u(qword, 0);
                        }

                        if is_double {
                            for lane in 0..lanes {
                                cpu.vmm[1].set_zmm64u(lane, (lane as f64 + 1.0).to_bits());
                                cpu.vmm[2].set_zmm64u(lane, (lane as f64 + 10.0).to_bits());
                                cpu.vmm[3].set_zmm64u(lane, (lane as f64 + 2.0).to_bits());
                            }
                        } else {
                            for lane in 0..lanes {
                                cpu.vmm[1].set_zmm32u(lane, (lane as f32 + 1.0).to_bits());
                                cpu.vmm[2].set_zmm32u(lane, (lane as f32 + 10.0).to_bits());
                                cpu.vmm[3].set_zmm32u(lane, (lane as f32 + 2.0).to_bits());
                            }
                        }

                        cpu.execute_instruction(&instr).unwrap();

                        if is_double {
                            for lane in 0..lanes {
                                let v = lane as f64 + 1.0;
                                let h = lane as f64 + 10.0;
                                let w = lane as f64 + 2.0;
                                let (a, b, c) = vex_fma_order_f64(form, v, h, w);
                                let expected = vex_packed_fma_result_f64(op, lane, a, b, c);
                                assert_eq!(
                                    cpu.vmm[1].zmm64u(lane),
                                    expected.to_bits(),
                                    "{opcode:?} {form:?} {op:?} lane {lane}"
                                );
                            }
                        } else {
                            for lane in 0..lanes {
                                let v = lane as f32 + 1.0;
                                let h = lane as f32 + 10.0;
                                let w = lane as f32 + 2.0;
                                let (a, b, c) = vex_fma_order_f32(form, v, h, w);
                                let expected = vex_packed_fma_result_f32(op, lane, a, b, c);
                                assert_eq!(
                                    cpu.vmm[1].zmm32u(lane),
                                    expected.to_bits(),
                                    "{opcode:?} {form:?} {op:?} lane {lane}"
                                );
                            }
                        }

                        let first_upper_qword = if vl == 0 { 2 } else { 4 };
                        for qword in first_upper_qword..8 {
                            assert_eq!(
                                cpu.vmm[1].zmm64u(qword),
                                0,
                                "{opcode:?} {form:?} {op:?} upper qword {qword}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn vex_fma3_scalar_register_semantics_match_bochs() {
        for form in [VexFmaForm::F132, VexFmaForm::F213, VexFmaForm::F231] {
            for op in [
                VexScalarFmaOp::Fmadd,
                VexScalarFmaOp::Fmsub,
                VexScalarFmaOp::Fnmadd,
                VexScalarFmaOp::Fnmsub,
            ] {
                for is_double in [false, true] {
                    let opcode = vex_scalar_fma_opcode(form, op, is_double);
                    let mut machine = crate::cpu::exec_ctx::TestMachine::with_model(
                        crate::cpu::CpuModel::amd_ryzen(),
                    );
                    let mut cpu = machine.ctx();
                    enable_sse(&mut cpu);

                    let mut instr = Instruction::default();
                    instr.set_ia_opcode(opcode);
                    instr.set_vex(true);
                    instr.set_vl(0);
                    instr.init(0, 0, 1, 1);
                    instr.assert_mod_c0();
                    instr.set_src_reg(0, 1);
                    instr.set_src_reg(1, 3);
                    instr.set_src_reg(2, 2);
                    instr.set_seg(BxSegregs::Ds);

                    for qword in 0..8 {
                        cpu.vmm[1].set_zmm64u(qword, 0xDEAD_BEEF_DEAD_BEEF);
                        cpu.vmm[2].set_zmm64u(qword, 0x2222_2222_2222_2222);
                        cpu.vmm[3].set_zmm64u(qword, 0x3333_3333_3333_3333);
                    }

                    if is_double {
                        cpu.vmm[1].set_zmm64u(0, 1.5f64.to_bits());
                        cpu.vmm[1].set_zmm64u(1, 0xCAFE_BABE_CAFE_BABE);
                        cpu.vmm[2].set_zmm64u(0, 4.0f64.to_bits());
                        cpu.vmm[3].set_zmm64u(0, 2.0f64.to_bits());
                    } else {
                        cpu.vmm[1].set_zmm32u(0, 1.5f32.to_bits());
                        cpu.vmm[1].set_zmm32u(1, 0xCAFE_BABE);
                        cpu.vmm[2].set_zmm32u(0, 4.0f32.to_bits());
                        cpu.vmm[3].set_zmm32u(0, 2.0f32.to_bits());
                    }

                    cpu.execute_instruction(&instr).unwrap();

                    if is_double {
                        let (a, b, c) = vex_fma_order_f64(form, 1.5, 4.0, 2.0);
                        let expected = vex_scalar_fma_result_f64(op, a, b, c);
                        assert_eq!(
                            cpu.vmm[1].zmm64u(0),
                            expected.to_bits(),
                            "{opcode:?} {form:?} {op:?} lane 0"
                        );
                        assert_eq!(cpu.vmm[1].zmm64u(1), 0xCAFE_BABE_CAFE_BABE);
                        for qword in 2..8 {
                            assert_eq!(
                                cpu.vmm[1].zmm64u(qword),
                                0,
                                "{opcode:?} {form:?} {op:?} upper qword {qword}"
                            );
                        }
                    } else {
                        let (a, b, c) = vex_fma_order_f32(form, 1.5, 4.0, 2.0);
                        let expected = vex_scalar_fma_result_f32(op, a, b, c);
                        assert_eq!(
                            cpu.vmm[1].zmm32u(0),
                            expected.to_bits(),
                            "{opcode:?} {form:?} {op:?} lane 0"
                        );
                        assert_eq!(cpu.vmm[1].zmm32u(1), 0xCAFE_BABE);
                        assert_eq!(cpu.vmm[1].zmm64u(1), 0xDEAD_BEEF_DEAD_BEEF);
                        for qword in 2..8 {
                            assert_eq!(
                                cpu.vmm[1].zmm64u(qword),
                                0,
                                "{opcode:?} {form:?} {op:?} upper qword {qword}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn vex_fma3_scalar_memory_runtime_sequences_use_rm_operand() {
        for (opcode, form, expected) in [
            (
                Opcode::Vfmadd213sdVpdHsdWsd,
                VexFmaForm::F213,
                5.0f64.mul_add(3.0, 7.0),
            ),
            (
                Opcode::Vfmadd231sdVpdHsdWsd,
                VexFmaForm::F231,
                5.0f64.mul_add(7.0, 3.0),
            ),
        ] {
            let mut machine =
                crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
            let mut cpu = machine.ctx();
            enable_sse(&mut cpu);
            cpu.cpu_mode = CpuMode::Long64;
            cpu.linaddr_width = 48;

            let mut instr = Instruction::default();
            instr.set_ia_opcode(opcode);
            instr.set_vex(true);
            instr.set_vl(0);
            instr.init(0, 0, 1, 1);
            instr.set_src_reg(0, 1);
            instr.set_src_reg(2, 2);
            instr.set_sib_base(rusty_box_decoder::instruction::GprIndex::Rbx as usize as u8);
            instr.set_sib_index(4);
            instr.set_sib_scale(0);
            instr.set_displ32(0);
            instr.set_seg(BxSegregs::Ds);

            cpu.set_rbx(0x7000);
            cpu.vmm[1].set_zmm64u(0, 3.0f64.to_bits());
            cpu.vmm[1].set_zmm64u(1, 0x1234_5678_9ABC_DEF0);
            cpu.vmm[2].set_zmm64u(0, 5.0f64.to_bits());
            cpu.write_virtual_qword_64(BxSegregs::Ds, BxEffAddress::new(0x7000), 7.0f64.to_bits())
                .unwrap();

            cpu.execute_instruction(&instr).unwrap();

            assert_eq!(
                cpu.vmm[1].zmm64u(0),
                expected.to_bits(),
                "{opcode:?} {form:?} must use the memory RM operand as W"
            );
            assert_eq!(cpu.vmm[1].zmm64u(1), 0x1234_5678_9ABC_DEF0);
            for qword in 2..8 {
                assert_eq!(
                    cpu.vmm[1].zmm64u(qword),
                    0,
                    "{opcode:?} {form:?} upper qword {qword}"
                );
            }
        }
    }

    // Build a scalar-ss FMA instruction: dst=vmm1, src1(rm)=vmm3, src2(vvvv)=vmm2.
    fn build_fma_scalar_ss(opcode: Opcode) -> Instruction {
        let mut instr = Instruction::default();
        instr.set_ia_opcode(opcode);
        instr.set_vex(true);
        instr.set_vl(0);
        instr.init(0, 0, 1, 1);
        instr.assert_mod_c0();
        instr.set_src_reg(0, 1); // dst  = vmm1  → handler `v`
        instr.set_src_reg(1, 3); // src1 = vmm3  → handler `w` (rm)
        instr.set_src_reg(2, 2); // src2 = vmm2  → handler `h` (vvvv)
        instr.set_seg(BxSegregs::Ds);
        instr
    }

    #[test]
    fn vex_fma_scalar_honors_mxcsr_rounding_mode() {
        use crate::cpu::softfloat3e::f32_mul_add::f32_mul_add;
        use crate::cpu::softfloat3e::softfloat::{ROUND_NEAR_EVEN, ROUND_TO_ZERO, SoftFloatStatus};

        // VFMADD213SS: result = h*v + w. With h=3, v=1, w=2^24 the fused sum
        // 3 + 2^24 = 16_777_219 is inexact and rounds differently: nearest →
        // 16_777_220, toward-zero → 16_777_218. Native f32::mul_add (nearest
        // only) would ignore MXCSR.RC and fail this test.
        let v = 1.0f32.to_bits(); // dst  → handler v
        let h = 3.0f32.to_bits(); // vvvv → handler h
        let w = 16_777_216.0f32.to_bits(); // rm → handler w  (= 2^24)
        // Form 213 permutation → (a,b,c) = (h, v, w).
        let (a, b, c) = (h, v, w);

        let mut st_rne = SoftFloatStatus::default();
        st_rne.softfloat_rounding_mode = ROUND_NEAR_EVEN;
        let expect_rne = f32_mul_add(a, b, c, 0, &mut st_rne);
        let mut st_rtz = SoftFloatStatus::default();
        st_rtz.softfloat_rounding_mode = ROUND_TO_ZERO;
        let expect_rtz = f32_mul_add(a, b, c, 0, &mut st_rtz);
        assert_ne!(
            expect_rne, expect_rtz,
            "test inputs must actually discriminate the rounding mode"
        );

        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = machine.ctx();
        enable_sse(&mut cpu);
        cpu.mxcsr.mxcsr = 0x1F80 | 0x6000; // all masked, RC = toward-zero

        let instr = build_fma_scalar_ss(Opcode::Vfmadd213ssVpsHssWss);
        cpu.vmm[1].set_zmm32u(0, v);
        cpu.vmm[2].set_zmm32u(0, h);
        cpu.vmm[3].set_zmm32u(0, w);

        cpu.execute_instruction(&instr).unwrap();
        assert_eq!(
            cpu.vmm[1].zmm32u(0),
            expect_rtz,
            "FMA must round per MXCSR.RC (toward-zero)"
        );
        assert_ne!(cpu.vmm[1].zmm32u(0), expect_rne);
    }

    #[test]
    fn vex_fma_scalar_sets_mxcsr_inexact_flag() {
        use crate::cpu::xmm::Mxcsr;

        // Same inexact case as above; default MXCSR (all masked, RC nearest)
        // so no #XM — only the sticky PE (inexact) status bit is set.
        let v = 1.0f32.to_bits();
        let h = 3.0f32.to_bits();
        let w = 16_777_216.0f32.to_bits();

        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = machine.ctx();
        enable_sse(&mut cpu);
        cpu.mxcsr.mxcsr = 0x1F80; // architectural reset: all exceptions masked
        assert!(!cpu.mxcsr.flags().contains(Mxcsr::PE));

        let instr = build_fma_scalar_ss(Opcode::Vfmadd213ssVpsHssWss);
        cpu.vmm[1].set_zmm32u(0, v);
        cpu.vmm[2].set_zmm32u(0, h);
        cpu.vmm[3].set_zmm32u(0, w);

        cpu.execute_instruction(&instr).unwrap(); // masked → Ok, no fault
        assert!(
            cpu.mxcsr.flags().contains(Mxcsr::PE),
            "inexact FMA result must set MXCSR.PE (native path never would)"
        );
    }

    #[test]
    fn vex_fma_scalar_honors_mxcsr_daz() {
        use crate::cpu::softfloat3e::f32_mul_add::f32_mul_add;
        use crate::cpu::softfloat3e::softfloat::SoftFloatStatus;
        use crate::cpu::sse_fp::mxcsr_to_softfloat_status_word;

        // VFMADD213SS: result = h*v + w. h = smallest positive subnormal,
        // v = 1.0, w = 0.0 → result is the subnormal itself, unless DAZ
        // flushes the subnormal input to +0 (→ result 0).
        let v = 1.0f32.to_bits();
        let h = 0x0000_0001u32; // smallest positive subnormal
        let w = 0.0f32.to_bits();
        let (a, b, c) = (h, v, w); // form 213 → (h, v, w)

        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = machine.ctx();
        enable_sse(&mut cpu);
        cpu.mxcsr.mxcsr = 0x1F80 | 0x0040; // all masked + DAZ (bit 6)

        let mut st_daz = mxcsr_to_softfloat_status_word(cpu.mxcsr);
        let expect_daz = f32_mul_add(a, b, c, 0, &mut st_daz);
        let mut st_off = SoftFloatStatus::default();
        let expect_off = f32_mul_add(a, b, c, 0, &mut st_off);
        assert_ne!(expect_daz, expect_off, "DAZ must change the result here");
        assert_eq!(expect_daz, 0, "DAZ flushes the subnormal input → +0 result");

        let instr = build_fma_scalar_ss(Opcode::Vfmadd213ssVpsHssWss);
        cpu.vmm[1].set_zmm32u(0, v);
        cpu.vmm[2].set_zmm32u(0, h);
        cpu.vmm[3].set_zmm32u(0, w);

        cpu.execute_instruction(&instr).unwrap();
        assert_eq!(
            cpu.vmm[1].zmm32u(0),
            expect_daz,
            "FMA must honor MXCSR.DAZ (flush subnormal input)"
        );
    }

    /// A legacy two-operand SSE instruction, register form.
    fn make_legacy_sse_instr(opcode: Opcode, dst: u8, src: u8) -> Instruction {
        let mut instr = Instruction::default();
        instr.set_ia_opcode(opcode);
        instr.init(0, 0, 1, 1);
        instr.assert_mod_c0();
        instr.set_src_reg(0, dst);
        instr.set_src_reg(1, src);
        instr.set_seg(BxSegregs::Ds);
        instr
    }

    // ── The SSE floating-point surface goes through SoftFloat, so MXCSR is
    // live. None of the four properties below could hold on the native-float
    // path this replaced. ──────────────────────────────────────────────────

    #[test]
    fn sse_scalar_fp_honors_mxcsr_rounding_mode() {
        // 1.0 / 5.0 is inexact and rounds *up* under round-to-nearest, so
        // round-toward-zero lands one ulp lower. (1/3 would not
        // discriminate — its residue rounds down under both modes.)
        let one = 1.0f64.to_bits();
        let five = 5.0f64.to_bits();

        let mut nearest_machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut nearest = nearest_machine.ctx();
        enable_sse(&mut nearest);
        nearest.vmm[1].set_zmm64u(0, one);
        nearest.vmm[3].set_zmm64u(0, five);
        nearest
            .execute_instruction(&make_legacy_sse_instr(Opcode::DivsdVsdWsd, 1, 3))
            .unwrap();

        let mut toward_zero_machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut toward_zero = toward_zero_machine.ctx();
        enable_sse(&mut toward_zero);
        toward_zero.mxcsr.mxcsr = 0x1F80 | 0x6000; // RC = toward zero
        toward_zero.vmm[1].set_zmm64u(0, one);
        toward_zero.vmm[3].set_zmm64u(0, five);
        toward_zero
            .execute_instruction(&make_legacy_sse_instr(Opcode::DivsdVsdWsd, 1, 3))
            .unwrap();

        assert_eq!(nearest.vmm[1].zmm64u(0), 0x3FC9_9999_9999_999A);
        assert_eq!(
            toward_zero.vmm[1].zmm64u(0),
            0x3FC9_9999_9999_9999,
            "DIVSD must round per MXCSR.RC"
        );
    }

    #[test]
    fn sse_packed_fp_sets_mxcsr_sticky_exception_flags() {
        use crate::cpu::xmm::Mxcsr;

        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = machine.ctx();
        enable_sse(&mut cpu);
        assert!(!cpu.mxcsr.flags().contains(Mxcsr::PE));

        // ADDPS lane 0: 2^24 + 1 is inexact in f32. Other lanes are exact.
        cpu.vmm[1].set_zmm32u(0, 16_777_216.0f32.to_bits());
        cpu.vmm[3].set_zmm32u(0, 1.0f32.to_bits());
        cpu.execute_instruction(&make_legacy_sse_instr(Opcode::AddpsVpsWps, 1, 3))
            .unwrap(); // masked → no fault

        assert!(
            cpu.mxcsr.flags().contains(Mxcsr::PE),
            "inexact packed add must set MXCSR.PE"
        );
        assert_eq!(cpu.vmm[1].zmm32u(0), 16_777_216.0f32.to_bits());
    }

    #[test]
    fn sse_unmasked_divide_by_zero_raises_and_leaves_destination_alone() {
        use crate::cpu::xmm::Mxcsr;

        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = machine.ctx();
        enable_sse(&mut cpu);
        cpu.cr4.insert(BxCr4::OSXMMEXCPT);
        // All masked except #Z (bit 9 = ZM).
        cpu.mxcsr.mxcsr = 0x1F80 & !Mxcsr::ZM.bits();

        let poison = 0xDEAD_BEEF_CAFE_BABEu64;
        cpu.vmm[1].set_zmm64u(0, 1.0f64.to_bits());
        cpu.vmm[1].set_zmm64u(1, poison);
        cpu.vmm[3].set_zmm64u(0, 0.0f64.to_bits());

        let err = cpu
            .execute_instruction(&make_legacy_sse_instr(Opcode::DivsdVsdWsd, 1, 3))
            .unwrap_err();
        assert!(matches!(err, crate::cpu::CpuError::CpuLoopRestart));

        assert!(cpu.mxcsr.flags().contains(Mxcsr::ZE), "ZE must be recorded");
        assert_eq!(
            cpu.vmm[1].zmm64u(0),
            1.0f64.to_bits(),
            "an unmasked exception must abort before the destination is written"
        );
        assert_eq!(cpu.vmm[1].zmm64u(1), poison);
    }

    #[test]
    fn sse_minmax_take_the_second_operand_on_nan() {
        // MINSD/MAXSD return the source operand whenever the comparison is
        // not strictly less/greater — including any NaN and ±0.0 ties.
        for (opcode, expect_snan_passthrough) in
            [(Opcode::MinsdVsdWsd, true), (Opcode::MaxsdVsdWsd, true)]
        {
            let mut machine =
                crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
            let mut cpu = machine.ctx();
            enable_sse(&mut cpu);
            let src = 2.0f64.to_bits();
            cpu.vmm[1].set_zmm64u(0, f64::NAN.to_bits());
            cpu.vmm[3].set_zmm64u(0, src);
            cpu.execute_instruction(&make_legacy_sse_instr(opcode, 1, 3))
                .unwrap();
            assert!(expect_snan_passthrough);
            assert_eq!(
                cpu.vmm[1].zmm64u(0),
                src,
                "{opcode:?} with a NaN first operand must return the second"
            );
        }

        // -0.0 vs +0.0 compare equal, so the second operand wins.
        let mut machine =
            crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
        let mut cpu = machine.ctx();
        enable_sse(&mut cpu);
        cpu.vmm[1].set_zmm64u(0, (-0.0f64).to_bits());
        cpu.vmm[3].set_zmm64u(0, 0.0f64.to_bits());
        cpu.execute_instruction(&make_legacy_sse_instr(Opcode::MinsdVsdWsd, 1, 3))
            .unwrap();
        assert_eq!(cpu.vmm[1].zmm64u(0), 0.0f64.to_bits());
    }

    fn all_vpminmax_cases() -> [VpminmaxCase; 24] {
        [
            VpminmaxCase {
                opcode: Opcode::V128VpminsbVdqHdqWdq,
                vl: 0,
                width: LaneWidth::Byte,
                signed: true,
                take_max: false,
            },
            VpminmaxCase {
                opcode: Opcode::V256VpminsbVdqHdqWdq,
                vl: 1,
                width: LaneWidth::Byte,
                signed: true,
                take_max: false,
            },
            VpminmaxCase {
                opcode: Opcode::V128VpminswVdqHdqWdq,
                vl: 0,
                width: LaneWidth::Word,
                signed: true,
                take_max: false,
            },
            VpminmaxCase {
                opcode: Opcode::V256VpminswVdqHdqWdq,
                vl: 1,
                width: LaneWidth::Word,
                signed: true,
                take_max: false,
            },
            VpminmaxCase {
                opcode: Opcode::V128VpminsdVdqHdqWdq,
                vl: 0,
                width: LaneWidth::Dword,
                signed: true,
                take_max: false,
            },
            VpminmaxCase {
                opcode: Opcode::V256VpminsdVdqHdqWdq,
                vl: 1,
                width: LaneWidth::Dword,
                signed: true,
                take_max: false,
            },
            VpminmaxCase {
                opcode: Opcode::V128VpminubVdqHdqWdq,
                vl: 0,
                width: LaneWidth::Byte,
                signed: false,
                take_max: false,
            },
            VpminmaxCase {
                opcode: Opcode::V256VpminubVdqHdqWdq,
                vl: 1,
                width: LaneWidth::Byte,
                signed: false,
                take_max: false,
            },
            VpminmaxCase {
                opcode: Opcode::V128VpminuwVdqHdqWdq,
                vl: 0,
                width: LaneWidth::Word,
                signed: false,
                take_max: false,
            },
            VpminmaxCase {
                opcode: Opcode::V256VpminuwVdqHdqWdq,
                vl: 1,
                width: LaneWidth::Word,
                signed: false,
                take_max: false,
            },
            VpminmaxCase {
                opcode: Opcode::V128VpminudVdqHdqWdq,
                vl: 0,
                width: LaneWidth::Dword,
                signed: false,
                take_max: false,
            },
            VpminmaxCase {
                opcode: Opcode::V256VpminudVdqHdqWdq,
                vl: 1,
                width: LaneWidth::Dword,
                signed: false,
                take_max: false,
            },
            VpminmaxCase {
                opcode: Opcode::V128VpmaxsbVdqHdqWdq,
                vl: 0,
                width: LaneWidth::Byte,
                signed: true,
                take_max: true,
            },
            VpminmaxCase {
                opcode: Opcode::V256VpmaxsbVdqHdqWdq,
                vl: 1,
                width: LaneWidth::Byte,
                signed: true,
                take_max: true,
            },
            VpminmaxCase {
                opcode: Opcode::V128VpmaxswVdqHdqWdq,
                vl: 0,
                width: LaneWidth::Word,
                signed: true,
                take_max: true,
            },
            VpminmaxCase {
                opcode: Opcode::V256VpmaxswVdqHdqWdq,
                vl: 1,
                width: LaneWidth::Word,
                signed: true,
                take_max: true,
            },
            VpminmaxCase {
                opcode: Opcode::V128VpmaxsdVdqHdqWdq,
                vl: 0,
                width: LaneWidth::Dword,
                signed: true,
                take_max: true,
            },
            VpminmaxCase {
                opcode: Opcode::V256VpmaxsdVdqHdqWdq,
                vl: 1,
                width: LaneWidth::Dword,
                signed: true,
                take_max: true,
            },
            VpminmaxCase {
                opcode: Opcode::V128VpmaxubVdqHdqWdq,
                vl: 0,
                width: LaneWidth::Byte,
                signed: false,
                take_max: true,
            },
            VpminmaxCase {
                opcode: Opcode::V256VpmaxubVdqHdqWdq,
                vl: 1,
                width: LaneWidth::Byte,
                signed: false,
                take_max: true,
            },
            VpminmaxCase {
                opcode: Opcode::V128VpmaxuwVdqHdqWdq,
                vl: 0,
                width: LaneWidth::Word,
                signed: false,
                take_max: true,
            },
            VpminmaxCase {
                opcode: Opcode::V256VpmaxuwVdqHdqWdq,
                vl: 1,
                width: LaneWidth::Word,
                signed: false,
                take_max: true,
            },
            VpminmaxCase {
                opcode: Opcode::V128VpmaxudVdqHdqWdq,
                vl: 0,
                width: LaneWidth::Dword,
                signed: false,
                take_max: true,
            },
            VpminmaxCase {
                opcode: Opcode::V256VpmaxudVdqHdqWdq,
                vl: 1,
                width: LaneWidth::Dword,
                signed: false,
                take_max: true,
            },
        ]
    }

    fn expected_u8(src1: u8, src2: u8, signed: bool, take_max: bool) -> u8 {
        let select_src2 = if signed {
            let a = src1 as i8;
            let b = src2 as i8;
            if take_max { b > a } else { b < a }
        } else if take_max {
            src2 > src1
        } else {
            src2 < src1
        };
        if select_src2 { src2 } else { src1 }
    }

    fn expected_u16(src1: u16, src2: u16, signed: bool, take_max: bool) -> u16 {
        let select_src2 = if signed {
            let a = src1 as i16;
            let b = src2 as i16;
            if take_max { b > a } else { b < a }
        } else if take_max {
            src2 > src1
        } else {
            src2 < src1
        };
        if select_src2 { src2 } else { src1 }
    }

    fn expected_u32(src1: u32, src2: u32, signed: bool, take_max: bool) -> u32 {
        let select_src2 = if signed {
            let a = src1 as i32;
            let b = src2 as i32;
            if take_max { b > a } else { b < a }
        } else if take_max {
            src2 > src1
        } else {
            src2 < src1
        };
        if select_src2 { src2 } else { src1 }
    }

    #[test]
    fn vex_vpmin_vpmax_family_register_semantics() {
        for case in all_vpminmax_cases() {
            let mut machine =
                crate::cpu::exec_ctx::TestMachine::with_model(crate::cpu::CpuModel::amd_ryzen());
            let mut cpu = machine.ctx();
            enable_sse(&mut cpu);
            let instr = make_vpminmax_instr(case.opcode, case.vl);
            for i in 0..64 {
                cpu.vmm[1].set_zmmubyte(i, 0xA5);
            }

            match case.width {
                LaneWidth::Byte => {
                    let src1_vals = if case.signed {
                        [0x80, 0x7F, 0xFF, 0x01, 0x80, 0x7F]
                    } else {
                        [0x80, 0xFF, 0x00, 0x7F, 0x80, 0xFF]
                    };
                    let src2_vals = if case.signed {
                        [0x7F, 0x80, 0x01, 0xFF, 0x80, 0x7F]
                    } else {
                        [0xFF, 0x00, 0x7F, 0x80, 0x80, 0xFF]
                    };
                    let lanes = if case.vl == 0 { 16 } else { 32 };
                    for i in 0..lanes {
                        cpu.vmm[2].set_zmmubyte(i, src1_vals[i % src1_vals.len()]);
                        cpu.vmm[3].set_zmmubyte(i, src2_vals[i % src2_vals.len()]);
                    }
                    cpu.execute_instruction(&instr).unwrap();
                    for i in 0..lanes {
                        let src1 = src1_vals[i % src1_vals.len()];
                        let src2 = src2_vals[i % src2_vals.len()];
                        assert_eq!(
                            cpu.vmm[1].zmmubyte(i),
                            expected_u8(src1, src2, case.signed, case.take_max),
                            "{:?} byte lane {i}",
                            case.opcode
                        );
                    }
                }
                LaneWidth::Word => {
                    let src1_vals = if case.signed {
                        [0x8000, 0x7FFF, 0xFFFF, 0x0001, 0x8000, 0x7FFF]
                    } else {
                        [0x8000, 0xFFFF, 0x0000, 0x7FFF, 0x8000, 0xFFFF]
                    };
                    let src2_vals = if case.signed {
                        [0x7FFF, 0x8000, 0x0001, 0xFFFF, 0x8000, 0x7FFF]
                    } else {
                        [0xFFFF, 0x0000, 0x7FFF, 0x8000, 0x8000, 0xFFFF]
                    };
                    let lanes = if case.vl == 0 { 8 } else { 16 };
                    for i in 0..lanes {
                        cpu.vmm[2].set_zmm16u(i, src1_vals[i % src1_vals.len()]);
                        cpu.vmm[3].set_zmm16u(i, src2_vals[i % src2_vals.len()]);
                    }
                    cpu.execute_instruction(&instr).unwrap();
                    for i in 0..lanes {
                        let src1 = src1_vals[i % src1_vals.len()];
                        let src2 = src2_vals[i % src2_vals.len()];
                        assert_eq!(
                            cpu.vmm[1].zmm16u(i),
                            expected_u16(src1, src2, case.signed, case.take_max),
                            "{:?} word lane {i}",
                            case.opcode
                        );
                    }
                }
                LaneWidth::Dword => {
                    let src1_vals = if case.signed {
                        [
                            0x8000_0000,
                            0x7FFF_FFFF,
                            0xFFFF_FFFF,
                            0x0000_0001,
                            0x8000_0000,
                            0x7FFF_FFFF,
                        ]
                    } else {
                        [
                            0x8000_0000,
                            0xFFFF_FFFF,
                            0x0000_0000,
                            0x7FFF_FFFF,
                            0x8000_0000,
                            0xFFFF_FFFF,
                        ]
                    };
                    let src2_vals = if case.signed {
                        [
                            0x7FFF_FFFF,
                            0x8000_0000,
                            0x0000_0001,
                            0xFFFF_FFFF,
                            0x8000_0000,
                            0x7FFF_FFFF,
                        ]
                    } else {
                        [
                            0xFFFF_FFFF,
                            0x0000_0000,
                            0x7FFF_FFFF,
                            0x8000_0000,
                            0x8000_0000,
                            0xFFFF_FFFF,
                        ]
                    };
                    let lanes = if case.vl == 0 { 4 } else { 8 };
                    for i in 0..lanes {
                        cpu.vmm[2].set_zmm32u(i, src1_vals[i % src1_vals.len()]);
                        cpu.vmm[3].set_zmm32u(i, src2_vals[i % src2_vals.len()]);
                    }
                    cpu.execute_instruction(&instr).unwrap();
                    for i in 0..lanes {
                        let src1 = src1_vals[i % src1_vals.len()];
                        let src2 = src2_vals[i % src2_vals.len()];
                        assert_eq!(
                            cpu.vmm[1].zmm32u(i),
                            expected_u32(src1, src2, case.signed, case.take_max),
                            "{:?} dword lane {i}",
                            case.opcode
                        );
                    }
                }
            }

            let first_upper_byte = if case.vl == 0 { 16 } else { 32 };
            for i in first_upper_byte..64 {
                assert_eq!(
                    cpu.vmm[1].zmmubyte(i),
                    0,
                    "{:?} upper byte lane {i}",
                    case.opcode
                );
            }
        }
    }
}
