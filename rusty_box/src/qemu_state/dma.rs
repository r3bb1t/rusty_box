use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};

use super::wire::Wire;
use super::{PcStateFault, PcStateResult};

/// Controller identity for the two fixed `dma` instances of the i440FX PC.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DmaController {
    EightBit = 0,
    SixteenBit = 1,
}

impl DmaController {
    pub(super) const fn index(self) -> usize {
        self as usize
    }

    const fn address_shift(self) -> i32 {
        self as i32
    }
}

wire_state! {
    #[derive(Debug, Default, PartialEq, Eq)]
    pub struct DmaChannelState {
        pub initial_byte_address: i32,
        pub transferred_bytes: i32,
        pub base_address: u16,
        pub base_count: u16,
        pub mode: u8,
        pub page: u8,
        pub high_page: u8,
        pub acknowledge: u8,
        pub end_of_process: u8,
    }
}

/// QEMU 11.2 `hw/dma/i8257.c`, `dma` v1. The controller stores byte
/// progress per channel and carries the full eight-bit mask register.
/// The wire format omits the controller's request and terminal-count status.
#[derive(Debug, PartialEq, Eq)]
pub struct DmaState {
    pub controller: DmaController,
    pub command: u8,
    pub mask: u8,
    pub next_access_high: bool,
    pub channels: [DmaChannelState; 4],
}

impl DmaState {
    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
        controller: DmaController,
    ) -> PcStateResult<Self, R::Error> {
        let command = source.read_u8()?;
        let mask = source.read_u8()?;
        let next_access_high = match source.read_u8()? {
            0 => false,
            1 => true,
            found => {
                return Err(SnapError::Rejected(PcStateFault::DmaByteFlipFlop {
                    controller,
                    found,
                }));
            }
        };
        let shift = i32::read(source)?;
        if shift != controller.address_shift() {
            return Err(SnapError::Rejected(PcStateFault::DmaAddressShift {
                controller,
                found: shift,
            }));
        }
        Ok(Self {
            controller,
            command,
            mask,
            next_access_high,
            channels: Wire::read(source)?,
        })
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.command.write(target)?;
        self.mask.write(target)?;
        target.write_bool(self.next_access_high)?;
        self.controller.address_shift().write(target)?;
        self.channels.write(target)
    }
}
