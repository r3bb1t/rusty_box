//! The `qemu64` CPU model on QEMU 11.2 TCG `pc-i440fx-11.2`.

use crate::cpu::Result;
use crate::cpu::apic::ApicId;
use crate::cpu::cpuid::{BxCpuIdTrait, SVMExtensions, VMXExtensions};
use crate::cpu::decoder::BX_ISA_EXTENSIONS_ARRAY_SIZE;
use crate::cpu::decoder::features::X86Feature as Isa;
use crate::params::CpuTopology;

#[derive(Debug)]
pub struct Qemu64 {
    _profile: (),
}

const MAX_BASIC_LEAF: u32 = 0xD;
const MAX_HYPERVISOR_LEAF: u32 = 0x4000_0001;
const MAX_EXTENDED_LEAF: u32 = 0x8000_000A;
const VERSION: u32 = 0x0006_0FB1;
const VENDOR_EBX: u32 = u32::from_le_bytes(*b"Auth");
const VENDOR_EDX: u32 = u32::from_le_bytes(*b"enti");
const VENDOR_ECX: u32 = u32::from_le_bytes(*b"cAMD");
// QEMU target/i386/cpu.c builtin_x86_defs `qemu64` uses QEMU_HW_VERSION.
const BRAND: &[u8; 48] = b"QEMU Virtual CPU version 2.5+\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";

impl BxCpuIdTrait for Qemu64 {
    const INIT: Self = Self { _profile: () };

    fn get_name(&self) -> &'static str {
        "qemu64"
    }

    fn new() -> Self {
        Self::INIT
    }

    fn sanity_checks(&self) -> Result<()> {
        Ok(())
    }

    fn get_vmx_extensions_bitmask(&self) -> Option<VMXExtensions> {
        None
    }

    fn get_svm_extensions_bitmask(&self) -> Option<SVMExtensions> {
        Some(SVMExtensions::empty())
    }

    fn get_isa_extensions_bitmask(&self) -> [u32; BX_ISA_EXTENSIONS_ARRAY_SIZE] {
        // QEMU target/i386/cpu.c `builtin_x86_defs`, after TCG feature filtering.
        let supported = [
            Isa::Isa386,
            Isa::Isa486,
            Isa::IsaPentium,
            Isa::IsaP6,
            Isa::IsaAmd,
            Isa::IsaX87,
            Isa::IsaMmx,
            Isa::IsaDebugExtensions,
            Isa::IsaPse,
            Isa::IsaPae,
            Isa::IsaPge,
            Isa::IsaMtrr,
            Isa::IsaPat,
            Isa::IsaSyscallSysretLegacy,
            Isa::IsaSysenterSysexit,
            Isa::IsaClflush,
            Isa::IsaSse,
            Isa::IsaSse2,
            Isa::IsaSse3,
            Isa::IsaLongMode,
            Isa::IsaLongModeAmd,
            Isa::IsaLmLahfSahf,
            Isa::IsaNx,
            Isa::IsaCmpxchg16b,
            Isa::IsaSvm,
            Isa::IsaXapic,
        ];
        let mut mask = [0; BX_ISA_EXTENSIONS_ARRAY_SIZE];
        for feature in supported {
            let bit = feature as usize;
            mask[bit / 32] |= 1 << (bit % 32);
        }
        mask
    }

    fn get_cpuid_leaf(&self, leaf: u32, subleaf: u32) -> (u32, u32, u32, u32) {
        self.cpuid_for_processor(leaf, subleaf, CpuTopology::default(), 0)
    }
}

impl Qemu64 {
    pub(super) fn initial_apic_id(&self, topology: CpuTopology, index: u32) -> ApicId {
        // QEMU packs thread and core IDs into separate fields. A partially
        // filled field leaves unused addresses before the next core or socket.
        let threads = topology.n_threads().max(1);
        let cores = topology.n_cores().max(1);
        let thread_width = apic_field_width(threads);
        let package_offset = thread_width + apic_field_width(cores);
        let core_index = index / threads;
        let socket = u128::from(core_index / cores) << package_offset;
        let core = u128::from(core_index % cores) << thread_width;
        let thread = u128::from(index % threads);
        ApicId::new(u32::try_from(socket | core | thread).unwrap_or(u32::MAX))
    }

    pub(crate) fn cpuid_for_processor(
        &self,
        leaf: u32,
        subleaf: u32,
        topology: CpuTopology,
        processor_index: u32,
    ) -> (u32, u32, u32, u32) {
        // QEMU target/i386/cpu.c `cpu_x86_cpuid` applies a separate limit
        // to each range. The pinned maximum basic leaf reports zero for every
        // subleaf because qemu64 has no XSAVE capability.
        let limit = match leaf {
            0..0x4000_0000 => MAX_BASIC_LEAF,
            0x4000_0000..0x8000_0000 => MAX_HYPERVISOR_LEAF,
            0x8000_0000..0xC000_0000 => MAX_EXTENDED_LEAF,
            _ => 0,
        };
        let leaf = if leaf <= limit { leaf } else { MAX_BASIC_LEAF };
        let apic_id = self.initial_apic_id(topology, processor_index).bits();
        let package_count = topology.package_logical_count();
        let smt_width = apic_field_width(topology.n_threads());
        let package_width = smt_width + apic_field_width(topology.n_cores());
        match leaf {
            0 => (MAX_BASIC_LEAF, VENDOR_EBX, VENDOR_ECX, VENDOR_EDX),
            1 => {
                const HTT: u32 = 1 << 28;
                let mut ebx = (apic_id << 24) | 0x0800;
                let mut edx = 0x078B_FBFD;
                if package_count > 1 {
                    ebx |= package_count.min(255) << 16;
                    edx |= HTT;
                }
                (VERSION, ebx, 0x8000_2001, edx)
            }
            5 => (0, 0, 3, 0),
            0xB => {
                let (width, count, level_type) = match subleaf {
                    0 => (smt_width, topology.n_threads(), 1),
                    1 => (package_width, package_count, 2),
                    _ => (0, 0, 0),
                };
                (width, count, (level_type << 8) | (subleaf & 0xFF), apic_id)
            }
            0x4000_0000 => (
                MAX_HYPERVISOR_LEAF,
                u32::from_le_bytes(*b"TCGT"),
                u32::from_le_bytes(*b"CGTC"),
                u32::from_le_bytes(*b"GTCG"),
            ),
            0x8000_0000 => (MAX_EXTENDED_LEAF, VENDOR_EBX, VENDOR_ECX, VENDOR_EDX),
            0x8000_0001 => {
                const CMP_LEGACY: u32 = 1 << 1;
                let ecx = 0x0000_0005 | if package_count > 1 { CMP_LEGACY } else { 0 };
                (VERSION, 0, ecx, 0x2193_FBFD)
            }
            0x8000_0002..=0x8000_0004 => {
                let (words, _) = BRAND.as_chunks::<4>();
                let offset = 4 * (leaf - 0x8000_0002) as usize;
                (
                    u32::from_le_bytes(words[offset]),
                    u32::from_le_bytes(words[offset + 1]),
                    u32::from_le_bytes(words[offset + 2]),
                    u32::from_le_bytes(words[offset + 3]),
                )
            }
            0x8000_0005 => (0x01FF_01FF, 0x01FF_01FF, 0x4002_0140, 0x4002_0140),
            0x8000_0006 => (0, 0x4200_4200, 0x0200_8140, 0x0080_8140),
            0x8000_0008 => {
                let ecx = if package_count > 1 {
                    (package_width << 12) | (package_count - 1)
                } else {
                    0
                };
                (0x3028, 0, ecx, 0)
            }
            0x8000_000A => (1, 16, 0, 0),
            _ => (0, 0, 0, 0),
        }
    }
}

/// QEMU's `apicid_bitwidth_for_count` allocates zero bits to a singleton.
fn apic_field_width(count: u32) -> u32 {
    u32::BITS - count.saturating_sub(1).leading_zeros()
}
