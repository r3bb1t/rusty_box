#![forbid(unsafe_code)]
#![no_std]

#[cfg(test)]
extern crate std;

pub mod error;
pub use error::{DecodeError, DecodeResult};

pub mod features;

/// x86 instruction decoder pipeline — mirrors Bochs `cpu/decoder/` layout.
///
/// Internal modules:
/// - `decode32` / `decode64` — 32-bit and 64-bit fetch-decode implementations
/// - `tables` — generated constants, attributes, and decoding masks
/// - `opmap` / `opmap_0f38` / `opmap_0f3a` — opcode lookup tables
/// - `x87` — x87 FPU opcode tables
pub mod decoder;

/// Core instruction representation — flattened struct with named fields.
pub mod instruction;

/// x86 opcode enumeration — one variant per distinct instruction form.
pub mod opcode;

/// Per-opcode CPUID/ISA feature gate, generated from Bochs `ia_opcodes.def`.
pub mod opcode_isa;

/// Type-safe instruction enum — each opcode variant carries exactly its operands.
pub mod typed;

// Re-export key public types and functions at crate root for convenience.
pub use decoder::decode32::fetch_decode32;
pub use decoder::decode64::fetch_decode64;
pub use decoder::tables::{BxDecodeError, SsePrefix};
pub use decoder::{decode32, decode64};

#[cfg(test)]
mod tests;

pub const BX_ISA_EXTENSIONS_ARRAY_SIZE: usize = 5;

// Re-export X86Feature from features.rs as the canonical ISA feature enum.
pub use features::X86Feature;

/// Segment addressed by the decoder or emulator.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum BxSegregs {
    #[default]
    Es = 0,
    Cs = 1,
    Ss = 2,
    Ds = 3,
    Fs = 4,
    Gs = 5,
    /// The decoder's internal no-segment marker.
    Null = 7,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodedSegment(u8);

impl EncodedSegment {
    pub const fn new(bits: u8) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn decode(self) -> Result<BxSegregs, SegmentDecodeFault> {
        match self.0 {
            0 => Ok(BxSegregs::Es),
            1 => Ok(BxSegregs::Cs),
            2 => Ok(BxSegregs::Ss),
            3 => Ok(BxSegregs::Ds),
            4 => Ok(BxSegregs::Fs),
            5 => Ok(BxSegregs::Gs),
            7 => Ok(BxSegregs::Null),
            _ => Err(SegmentDecodeFault::ReservedEncoding { found: self }),
        }
    }

    pub const fn decode_source(self) -> Result<BxSegregs, SegmentDecodeFault> {
        match self.decode() {
            Ok(BxSegregs::Null) => Err(SegmentDecodeFault::ReservedEncoding { found: self }),
            decoded => decoded,
        }
    }

    pub const fn decode_destination(self) -> Result<BxSegregs, SegmentDecodeFault> {
        match self.decode_source() {
            Ok(BxSegregs::Cs) => Err(SegmentDecodeFault::CodeRegisterDestination),
            decoded => decoded,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentDecodeFault {
    ReservedEncoding { found: EncodedSegment },
    CodeRegisterDestination,
}

impl core::fmt::Display for SegmentDecodeFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ReservedEncoding { found } => {
                write!(f, "reserved segment register encoding {}", found.bits())
            }
            Self::CodeRegisterDestination => f.write_str("instruction cannot load the CS register"),
        }
    }
}

impl core::error::Error for SegmentDecodeFault {}

impl BxSegregs {
    pub const fn encoded(self) -> u8 {
        self as u8
    }

    pub const fn is_null(self) -> bool {
        matches!(self, Self::Null)
    }
}

impl TryFrom<EncodedSegment> for BxSegregs {
    type Error = SegmentDecodeFault;

    fn try_from(value: EncodedSegment) -> Result<Self, Self::Error> {
        value.decode()
    }
}

pub const BX_GENERAL_REGISTERS: usize = 16;

pub const BX_16BIT_REG_IP: usize = BX_GENERAL_REGISTERS;
pub const BX_32BIT_REG_EIP: usize = BX_GENERAL_REGISTERS;
pub const BX_64BIT_REG_RIP: usize = BX_GENERAL_REGISTERS;

pub const BX_32BIT_REG_SSP: usize = BX_GENERAL_REGISTERS + 1;
pub const BX_64BIT_REG_SSP: usize = BX_GENERAL_REGISTERS + 1;

pub const BX_TMP_REGISTER: usize = BX_GENERAL_REGISTERS + 2;
pub const BX_NIL_REGISTER: usize = BX_GENERAL_REGISTERS + 3;

pub const BX_XMM_REGISTERS: usize = 32;

#[cfg(test)]
mod test_call_decode;
