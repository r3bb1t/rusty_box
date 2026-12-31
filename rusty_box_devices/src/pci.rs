//! The PCI configuration-space role, as a device sees it.
//!
//! The bridge, the routing table and the config-address latch are the
//! machine's; what lives here is only what a device model must implement to be
//! reachable through them.

use crate::api::IoLen;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciDeviceNumber(u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciFunctionNumber(u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodedPciDevice(u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodedPciFunction(u8);

impl EncodedPciDevice {
    pub const fn bits(self) -> u8 {
        self.0
    }
}

impl EncodedPciFunction {
    pub const fn bits(self) -> u8 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PciAddressFault {
    Device(EncodedPciDevice),
    Function(EncodedPciFunction),
}

impl core::fmt::Display for PciAddressFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Device(EncodedPciDevice(value)) => {
                write!(f, "PCI device number {value} exceeds 31")
            }
            Self::Function(EncodedPciFunction(value)) => {
                write!(f, "PCI function number {value} exceeds 7")
            }
        }
    }
}

impl core::error::Error for PciAddressFault {}

impl PciDeviceNumber {
    pub const ONE: Self = Self(1);
    pub const TWO: Self = Self(2);
    pub const ZERO: Self = Self(0);

    pub const fn from_encoded(encoded: u8) -> Result<Self, PciAddressFault> {
        if encoded < 32 {
            Ok(Self(encoded))
        } else {
            Err(PciAddressFault::Device(EncodedPciDevice(encoded)))
        }
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

impl PciFunctionNumber {
    pub const ONE: Self = Self(1);
    pub const THREE: Self = Self(3);
    pub const ZERO: Self = Self(0);

    pub const fn from_encoded(encoded: u8) -> Result<Self, PciAddressFault> {
        if encoded < 8 {
            Ok(Self(encoded))
        } else {
            Err(PciAddressFault::Function(EncodedPciFunction(encoded)))
        }
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

/// The device and function fields of a PCI bus address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DevFn {
    device: PciDeviceNumber,
    function: PciFunctionNumber,
}

impl DevFn {
    pub const fn new(device: PciDeviceNumber, function: PciFunctionNumber) -> Self {
        Self { device, function }
    }

    pub const fn from_register(encoded: u8) -> Self {
        Self::new(
            PciDeviceNumber(encoded >> 3),
            PciFunctionNumber(encoded & 7),
        )
    }

    pub const fn encoded(self) -> u8 {
        self.device.0 << 3 | self.function.0
    }

    pub const fn device(self) -> PciDeviceNumber {
        self.device
    }

    pub const fn function(self) -> PciFunctionNumber {
        self.function
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigOffset(u8);

impl ConfigOffset {
    pub const fn new(offset: u8) -> Self {
        Self(offset)
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigAccess {
    offset: ConfigOffset,
    width: IoLen,
}

impl ConfigAccess {
    pub const fn new(offset: ConfigOffset, width: IoLen) -> Self {
        Self { offset, width }
    }

    pub const fn offset(self) -> ConfigOffset {
        self.offset
    }

    pub const fn width(self) -> IoLen {
        self.width
    }

    pub fn read(self, space: &[u8; 256]) -> ConfigValue {
        let start = usize::from(self.offset.get());
        let mut bytes = [0; 4];
        for (index, output) in bytes[..usize::from(self.width.bytes())]
            .iter_mut()
            .enumerate()
        {
            if let Some(value) = space.get(start + index) {
                *output = *value;
            }
        }
        ConfigValue::from_bus(u32::from_le_bytes(bytes), self.width)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigValue {
    Byte(u8),
    Word(u16),
    Dword(u32),
}

impl ConfigValue {
    pub const fn from_bus(bits: u32, width: IoLen) -> Self {
        match width {
            IoLen::Byte => Self::Byte(bits as u8),
            IoLen::Word => Self::Word(bits as u16),
            IoLen::Dword => Self::Dword(bits),
        }
    }

    pub const fn width(self) -> IoLen {
        match self {
            Self::Byte(_) => IoLen::Byte,
            Self::Word(_) => IoLen::Word,
            Self::Dword(_) => IoLen::Dword,
        }
    }

    pub const fn bits(self) -> u32 {
        match self {
            Self::Byte(value) => value as u32,
            Self::Word(value) => value as u32,
            Self::Dword(value) => value,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigRead {
    Value(ConfigValue),
    Unclaimed,
}

impl ConfigRead {
    pub const fn bus_bits(self) -> u32 {
        match self {
            Self::Value(value) => value.bits(),
            Self::Unclaimed => u32::MAX,
        }
    }
}

/// A device that answers configuration space at one fixed bus-0 devfunc.
///
/// The devfunc travels with the device rather than with the dispatch arm, so
/// the routing table cannot send device 1 function 3's config cycles to
/// somebody else's registers.
///
/// Bochs registers each model's handler pair with `DEV_register_pci_handlers`
/// (pci.cc), which is where the devfunc and the handlers are married upstream.
pub trait PciDevice {
    /// `(device << 3) | function` on bus 0 — see [`DevFn`].
    ///
    /// A constant is correct because this port ships exactly one chipset.
    /// Upstream it is runtime data twice over: pci2isa.cc, pci_ide.cc and
    /// acpi.cc each pick device 7 under `BX_PCI_CHIPSET_I440BX` and device 1
    /// otherwise, and vga.cc passes 0 so `register_pci_handlers` auto-assigns
    /// the first free slot. Both reduce to fixed values here — i440FX gives
    /// the device-1 branch, and VGA, the only slot-taking device, takes slot 1,
    /// which `slot_to_dev[0]` maps to device 2. Porting i440BX or a second
    /// slot-taking device turns this back into runtime state.
    const DEVFUNC: DevFn;

    /// What a config write asks the machine to do that the device cannot do
    /// for itself: re-register a relocated BAR, re-derive a chipset mapping.
    /// `()` would mean a device whose registers affect nothing outside it —
    /// no PC device is currently that self-contained.
    type WriteEffects;

    fn pci_read(&self, access: ConfigAccess) -> ConfigRead;

    /// Dropping the returned effects strands a BAR at its old address. The
    /// `#[must_use]` that enforces that sits on `pci_config_write` in
    /// `devices.rs` — the one path every guest config write takes — rather
    /// than here, where it would only decorate register-semantics tests that
    /// assert on the device's own state instead.
    fn pci_write(&mut self, offset: ConfigOffset, value: ConfigValue) -> Self::WriteEffects;
}
