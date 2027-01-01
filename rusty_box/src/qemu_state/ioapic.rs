//! QEMU 11.2 userspace IOAPIC v3, `hw/intc/ioapic_common.c`.

use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};
use rusty_box_devices::api::IrqLine;

use super::wire::Wire;
use super::{PcStateFault, PcStateResult, read_subsection};
use crate::cpu::Instrumentation;
use crate::emulator::Emulator;
use crate::iodev::ioapic::{IOAPIC_NUM_PINS, IoRedirectEntry};

impl Wire for IoRedirectEntry {
    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> StreamResult<R::Error, Self> {
        Ok(Self::from_encoded(u64::read(source)?))
    }

    fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        let bits = u64::from(self.get_hi_part()) << 32 | u64::from(self.get_lo_part());
        bits.write(target)
    }
}

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    pub struct IoApicState {
        id: u8,
        register_selector: u8,
        padding: [u8; 8],
        pending: u32,
        routes: [IoRedirectEntry; IOAPIC_NUM_PINS],
    }
}

impl IoApicState {
    pub(crate) fn from_live(
        id: u8,
        register_selector: u8,
        pending: u32,
        routes: [IoRedirectEntry; IOAPIC_NUM_PINS],
    ) -> Self {
        Self {
            id,
            register_selector,
            padding: [0; 8],
            pending,
            routes,
        }
    }

    pub const fn id(&self) -> u8 {
        self.id
    }

    pub const fn register_selector(&self) -> u8 {
        self.register_selector
    }

    /// State of a request latch, indexed by IOAPIC pin after ISA routing.
    pub fn pending(&self, pin: IrqLine) -> Option<bool> {
        self.route(pin).map(|_| self.pending & (1 << pin.0) != 0)
    }

    pub fn route(&self, pin: IrqLine) -> Option<&IoRedirectEntry> {
        self.routes.get(usize::from(pin.0))
    }

    pub(crate) fn routing(&self) -> (u32, &[IoRedirectEntry; IOAPIC_NUM_PINS]) {
        (self.pending, &self.routes)
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let state = <Self as Wire>::read(source)?;
        if let Some(subsection) = read_subsection(source, b"ioapic")? {
            return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                subsection,
            }));
        }
        Ok(state)
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.write(target)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum IoApicRestoreFault {
    #[error("the destination CPU topology is outside the QEMU IOAPIC profile")]
    CpuTopology,
    #[error("destination does not have the pinned IOAPIC mapping")]
    Mapping,
    #[error("destination IOAPIC has undelivered native messages")]
    PendingDelivery,
    #[error("the IOAPIC has not been activated in QEMU mode")]
    InactiveProfile,
    #[error("saved IOAPIC ID exceeds four bits: {0:#x}")]
    Id(u8),
    #[error("saved IOAPIC request mask exceeds 24 pins: {0:#x}")]
    Pins(u32),
    #[error("saved IOAPIC route for {0:?} cannot be activated")]
    Route(IrqLine),
}

impl<T: Instrumentation> Emulator<T> {
    /// Install the pinned QEMU IOAPIC without delivering requests during
    /// restore. LAPIC, PIC, and the devices driving the pins are restored
    /// separately. On QEMU, a level route's IRR is its only saved input latch.
    pub fn restore_qemu_ioapic(&mut self, state: &IoApicState) -> Result<(), IoApicRestoreFault> {
        if super::PcCpuTopology::from_native(self.config().cpu_params.cpu_topology()).is_none() {
            return Err(IoApicRestoreFault::CpuTopology);
        }
        let fabric = self.device_manager.irq_mut();
        fabric.ioapic_mut().restore_qemu(state)?;
        fabric.pic_mut().use_qemu_inputs();
        Ok(())
    }

    /// Read the active QEMU IOAPIC at a boundary with no unsent messages.
    pub fn capture_qemu_ioapic(&self) -> Result<IoApicState, IoApicRestoreFault> {
        self.device_manager.irq.ioapic().capture_qemu()
    }
}
