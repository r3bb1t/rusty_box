//! Narrow capabilities for independently implemented devices.

pub use rusty_box_core::events::{Emit, ExecutionRequest, Subscriptions, publish_events};

use crate::api::{BxPhyAddress, WindowOffset};

/// Write bytes into guest physical RAM.
///
/// A successful call writes all bytes. A failed call writes none. A backend
/// may refuse apertures, unsupported widths, or unavailable backing. The
/// implementation is responsible for instruction-cache coherence.
pub trait DmaWrite {
    type Error;

    fn write(&mut self, address: BxPhyAddress, bytes: &[u8]) -> Result<(), Self::Error>;
}

/// Drive one interrupt output. The board chooses how and where it is routed.
pub trait InterruptOutput {
    fn set_level(&mut self, asserted: bool);
}

/// One scalar little-endian write relative to a mapped device window.
/// A bus may split an access into several smaller writes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MmioWrite {
    pub offset: WindowOffset,
    pub len: usize,
    pub value: u64,
}

/// Width of a memory-mapped register. Names specify bits independently of
/// the board's terminology for words and double words.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegisterWidth {
    U8,
    U16,
    U32,
    U64,
}

impl RegisterWidth {
    pub const fn bytes(self) -> u64 {
        match self {
            Self::U8 => 1,
            Self::U16 => 2,
            Self::U32 => 4,
            Self::U64 => 8,
        }
    }

    pub const fn mask(self) -> u64 {
        u64::MAX >> (64 - self.bytes() * 8)
    }
}

/// A portable block of consecutive, naturally aligned registers.
///
/// The board owns the address, checks the access before calling the model,
/// and keeps the subscriber on hardware reset. Offsets are in bytes.
/// Use [`IrqMmioModel`] for a device that needs an interrupt output.
pub trait RegisterBlock {
    type Events: IntoIterator;

    const WIDTH: RegisterWidth;
    const COUNT: core::num::NonZeroU16 = core::num::NonZeroU16::MIN;

    fn read(&mut self, offset: WindowOffset) -> u64;
    fn write(&mut self, access: MmioWrite) -> Self::Events;
    fn reset(&mut self);
}

/// The exact byte extent, before board-specific mapping granularity.
pub const fn register_bytes<D: RegisterBlock>() -> u64 {
    D::WIDTH.bytes() * D::COUNT.get() as u64
}

/// A scalar register model that can use DMA and drive an interrupt line.
/// A write returns an owned notification sequence. An optional event or a
/// fixed array can be used without allocation. Commit device effects in
/// the write itself, before subscriber delivery begins.
pub trait MmioModel {
    type Events: IntoIterator;

    /// Reset device state when the board resets its hardware.
    fn hardware_reset(&mut self) {}

    fn read(&mut self, offset: WindowOffset, len: usize) -> u64;

    fn write(
        &mut self,
        access: MmioWrite,
        dma: &mut impl DmaWrite,
        irq: &mut impl InterruptOutput,
    ) -> Self::Events;
}

/// The notification type delivered by a register model.
pub type MmioEvent<D> = <<D as MmioModel>::Events as IntoIterator>::Item;

/// A register model that needs one interrupt output. Implementing this
/// trait gives the model a DMA-free implementation of [`MmioModel`].
pub trait IrqMmioModel {
    type Events: IntoIterator;

    /// Reset model state on a hardware reset. The board clears its IRQ line.
    fn reset_registers(&mut self) {}

    fn read(&mut self, offset: WindowOffset, len: usize) -> u64;

    fn write(&mut self, access: MmioWrite, irq: &mut impl InterruptOutput) -> Self::Events;
}

impl<D: IrqMmioModel> MmioModel for D {
    type Events = D::Events;

    fn hardware_reset(&mut self) {
        self.reset_registers();
    }

    #[inline]
    fn read(&mut self, offset: WindowOffset, len: usize) -> u64 {
        IrqMmioModel::read(self, offset, len)
    }

    #[inline]
    fn write(
        &mut self,
        access: MmioWrite,
        _: &mut impl DmaWrite,
        irq: &mut impl InterruptOutput,
    ) -> Self::Events {
        IrqMmioModel::write(self, access, irq)
    }
}

/// Publish a model's notifications after its write returns. The publisher
/// lends subscribers the IRQ output while the model and DMA remain separate.
/// A subscriber failure leaves the model's completed operation in effect.
pub fn write_and_publish<D: MmioModel, I: InterruptOutput, S: Emit<MmioEvent<D>, I>>(
    model: &mut D,
    access: MmioWrite,
    dma: &mut impl DmaWrite,
    irq: &mut I,
    subscribers: &mut S,
) -> Result<ExecutionRequest, S::Error> {
    publish_events(model.write(access, dma, irq), subscribers, irq)
}
