use core::fmt;

macro_rules! unit {
    ($name:ident, $raw:ty, $get:ident) => {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr(transparent)]
        pub struct $name($raw);

        impl $name {
            pub const fn new(value: $raw) -> Self {
                Self(value)
            }

            pub const fn $get(self) -> $raw {
                self.0
            }
        }
    };
}

unit!(UserVa, u32, bits);
unit!(DispatchBudget, u64, count);
unit!(DispatchCount, u64, count);
unit!(SyscallCount, u64, count);
unit!(BufferLength, usize, bytes);
unit!(SyscallNumber, u32, bits);
unit!(ExitStatus, u8, code);
unit!(ExceptionCode, u32, bits);

impl fmt::LowerHex for UserVa {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::LowerHex::fmt(&self.0, f)
    }
}

impl fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl DispatchBudget {
    pub const ZERO: Self = Self(0);
}

impl DispatchCount {
    pub(crate) fn advance(&mut self, completed: u64) {
        self.0 = self.0.saturating_add(completed);
    }
}

impl SyscallCount {
    pub(crate) fn acknowledge(&mut self) {
        self.0 = self.0.saturating_add(1);
    }
}

/// A processor exception routed to a supervisor exception stub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultVector(u8);

impl FaultVector {
    pub(crate) const fn decode(value: u32) -> Option<Self> {
        if value < 32 {
            Some(Self(value as u8))
        } else {
            None
        }
    }

    pub const fn number(self) -> u8 {
        self.0
    }
}
