//! QEMU 11.2 `i8259` v1, `hw/intc/i8259_common.c`.

use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite};
use rusty_box_devices::api::IrqLine;

use super::wire::Wire;
use super::{PcStateFault, PcStateResult, check_subsection, read_subsection, write_subsection};

const NAME: &[u8] = b"i8259";
const LTIM: &[u8] = b"i8259/ltim";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PicController {
    Master,
    Slave,
}

wire_state! {
    #[derive(Debug, PartialEq, Eq)]
    struct PicBody {
        last_input: u8,
        requests: u8,
        mask: u8,
        in_service: u8,
        priority_offset: u8,
        vector_base: u8,
        read_register: u8,
        poll: u8,
        special_mask: u8,
        initialization_step: u8,
        auto_eoi: u8,
        rotate_on_auto_eoi: u8,
        special_fully_nested_mode: u8,
        expects_icw4: u8,
        single_mode: u8,
        elcr: u8,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PicState {
    controller: PicController,
    body: PicBody,
    level_trigger_mode: Option<u8>,
}

impl PicState {
    pub const fn controller(&self) -> PicController {
        self.controller
    }

    /// Physical input level, independent of the request and in-service latches.
    pub fn input_level(&self, irq: IrqLine) -> Option<bool> {
        let base = match self.controller {
            PicController::Master => 0,
            PicController::Slave => 8,
        };
        (base..base + 8)
            .contains(&irq.0)
            .then(|| self.body.last_input & (1 << (irq.0 - base)) != 0)
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
        controller: PicController,
    ) -> PcStateResult<Self, R::Error> {
        let body = PicBody::read(source)?;
        let mut level_trigger_mode = None;
        while let Some(subsection) = read_subsection(source, NAME)? {
            if subsection.name().as_bytes() != LTIM {
                return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                    subsection,
                }));
            }
            check_subsection(subsection, 1)?;
            if level_trigger_mode.is_some() {
                return Err(SnapError::Rejected(PcStateFault::DuplicateSubsection {
                    subsection,
                }));
            }
            level_trigger_mode = Some(u8::read(source)?);
        }
        Ok(Self {
            controller,
            body,
            level_trigger_mode,
        })
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        self.body.write(target)?;
        if let Some(level) = &self.level_trigger_mode {
            write_subsection(target, LTIM, 1, level)?;
        }
        Ok(())
    }
}
