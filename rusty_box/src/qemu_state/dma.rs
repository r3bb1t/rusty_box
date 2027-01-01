use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};

use super::wire::Wire;
use super::{PcStateFault, PcStateResult};
use crate::cpu::Instrumentation;
use crate::emulator::Emulator;
use crate::iodev::{DevSlot, IoPort};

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

    pub(crate) const fn address_shift(self) -> i32 {
        self as i32
    }
}

wire_state! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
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
#[derive(Clone, Debug, PartialEq, Eq)]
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

    fn validate(&self) -> Result<(), DmaRestoreFault> {
        let shift = self.controller.address_shift();
        let maximum_address = i32::from(u16::MAX) << shift;
        let maximum_count = 0x10000 << shift;
        let alignment_mask = (1 << shift) - 1;
        for (index, channel) in self.channels.iter().enumerate() {
            let id = (self.controller.index() * 4 + index) as u8;
            let address = channel.initial_byte_address;
            if !(0..=maximum_address).contains(&address) || address & alignment_mask != 0 {
                return Err(DmaRestoreFault::Address {
                    channel: id,
                    address,
                });
            }
            let bytes = channel.transferred_bytes;
            if !(0..=maximum_count).contains(&bytes) {
                return Err(DmaRestoreFault::Progress { channel: id, bytes });
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum DmaRestoreFault {
    #[error("the destination CPU topology is outside the QEMU ISA DMA profile")]
    CpuTopology,
    #[error(
        "ISA DMA restore requires the eight-bit controller followed by the sixteen-bit controller"
    )]
    Controllers,
    #[error("the ISA DMA pair has not been activated in QEMU mode")]
    InactiveProfile,
    #[error("the machine has an active or unpublished DMA hold")]
    PendingHold,
    #[error("the {controller:?} ISA DMA status {status:#x} has no VMState field")]
    Status {
        controller: DmaController,
        status: u8,
    },
    #[error("ISA DMA channel {channel} has an unsupported initial byte address {address:#x}")]
    Address { channel: u8, address: i32 },
    #[error("ISA DMA channel {channel} has an unsupported byte progress {bytes}")]
    Progress { channel: u8, bytes: i32 },
    #[error("ISA DMA channel {0} is reserved by a native DMA handler")]
    NativeHandler(u8),
    #[error("QEMU ISA DMA port {0:#06x} is occupied")]
    Port(IoPort),
}

impl<T: Instrumentation> Emulator<T> {
    /// Activate the two QEMU ISA DMA controllers. Their VMState omits the
    /// request and terminal-count status, which starts clear. Restore
    /// peripherals that drive DMA request pins after installing this pair.
    pub fn restore_qemu_dma(
        &mut self,
        eight_bit: &DmaState,
        sixteen_bit: &DmaState,
    ) -> Result<(), DmaRestoreFault> {
        if super::PcCpuTopology::from_native(self.config().cpu_params.cpu_topology()).is_none() {
            return Err(DmaRestoreFault::CpuTopology);
        }
        if eight_bit.controller != DmaController::EightBit
            || sixteen_bit.controller != DmaController::SixteenBit
        {
            return Err(DmaRestoreFault::Controllers);
        }
        if self.pc_system.get_hrq() || self.devices.hrq_level_pending() {
            return Err(DmaRestoreFault::PendingHold);
        }

        eight_bit.validate()?;
        sixteen_bit.validate()?;
        let dma = &mut self.device_manager.dma;
        let first_install = !dma.uses_qemu_profile();
        let aliases = (0xC1..=0xDF).step_by(2).map(IoPort::new);
        if first_install {
            if let Some(port) = aliases
                .clone()
                .find(|port| self.devices.port_is_mapped(*port))
            {
                return Err(DmaRestoreFault::Port(port));
            }
        }
        dma.install_qemu([eight_bit.clone(), sixteen_bit.clone()])?;
        if first_install {
            for port in aliases {
                self.devices
                    .register_io_handler(DevSlot::DMA, port, "DMA controller", 0x7);
            }
        }
        Ok(())
    }

    /// Capture the eight-bit and sixteen-bit controllers in stream order.
    /// The QEMU wire format can represent a boundary after request pins
    /// drop and the guest has read any outstanding terminal-count status.
    pub fn capture_qemu_dma(&self) -> Result<[DmaState; 2], DmaRestoreFault> {
        if super::PcCpuTopology::from_native(self.config().cpu_params.cpu_topology()).is_none() {
            return Err(DmaRestoreFault::CpuTopology);
        }
        if self.pc_system.get_hrq() || self.devices.hrq_level_pending() {
            return Err(DmaRestoreFault::PendingHold);
        }
        self.device_manager.dma.capture_qemu()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dma::BxDmaC;

    fn saved(controller: DmaController, mask: u8) -> DmaState {
        DmaState {
            controller,
            command: 0,
            mask,
            next_access_high: false,
            channels: core::array::from_fn(|_| DmaChannelState::default()),
        }
    }

    #[test]
    fn pair_preserves_byte_progress_and_exposes_qemu_registers() {
        let mut eight_bit = saved(DmaController::EightBit, 0xA4);
        let mut sixteen_bit = saved(DmaController::SixteenBit, 0x5B);
        eight_bit.channels[2] = DmaChannelState {
            initial_byte_address: 0x2100,
            transferred_bytes: 2,
            base_address: 0x2199,
            base_count: 0x0103,
            mode: 0x26,
            page: 0x05,
            high_page: 0x22,
            acknowledge: 3,
            end_of_process: 4,
        };
        sixteen_bit.next_access_high = true;
        sixteen_bit.channels[1].initial_byte_address = 0x1FFFC;
        sixteen_bit.channels[1].transferred_bytes = 3;
        sixteen_bit.channels[1].base_count = 0x0202;
        sixteen_bit.channels[1].mode = 0x49;
        eight_bit.validate().unwrap();
        sixteen_bit.validate().unwrap();

        let mut dma = BxDmaC::new();
        dma.install_qemu([eight_bit.clone(), sixteen_bit.clone()])
            .unwrap();
        assert_eq!(dma.capture_qemu().unwrap(), [eight_bit, sixteen_bit]);
        assert_eq!(dma.read(IoPort::new(0x04), 1), 0xFE);
        assert_eq!(dma.read(IoPort::new(0x04), 1), 0x20);
        assert_eq!(dma.read(IoPort::new(0xC5), 1), 0xFF);
        assert_eq!(dma.read(IoPort::new(0xC7), 1), 0x00);
        assert_eq!(dma.read(IoPort::new(0xC6), 1), 0x02);
        assert_eq!(dma.read(IoPort::new(0x81), 1), 0x05);
        assert_eq!(dma.read(IoPort::new(0x0F), 1), 0xA4);
        assert_eq!(dma.read(IoPort::new(0xDE), 1), 0x5B);

        dma.write(IoPort::new(0x04), 0x33, 1);
        let [partial, _] = dma.capture_qemu().unwrap();
        assert!(partial.next_access_high);
        assert_eq!(partial.channels[2].base_address, 0x2133);
        assert_eq!(partial.channels[2].initial_byte_address, 0x2100);
        assert_eq!(partial.channels[2].transferred_bytes, 2);

        dma.write(IoPort::new(0x05), 0x12, 1);
        let [complete, _] = dma.capture_qemu().unwrap();
        assert!(!complete.next_access_high);
        assert_eq!(complete.channels[2].base_count, 0x1203);
        assert_eq!(complete.channels[2].initial_byte_address, 0x2133);
        assert_eq!(complete.channels[2].transferred_bytes, 0);
        assert_eq!(complete.channels[2].high_page, 0x22);
    }

    #[test]
    fn floppy_hold_uses_its_own_controller_and_capture_checks_unsaved_status() {
        let mut dma = BxDmaC::new();
        dma.reserve_floppy_channel();
        dma.install_qemu([
            saved(DmaController::EightBit, 0xFF),
            saved(DmaController::SixteenBit, 0xFF),
        ])
        .unwrap();
        dma.set_drq(2, true);
        assert_eq!(dma.take_hrq_request(), Some(false));
        assert_eq!(dma.read(IoPort::new(0x08), 1), 1 << 6);
        dma.write(IoPort::new(0x0A), 2, 1);
        assert_eq!(dma.take_hrq_request(), Some(true));
        assert_eq!(dma.capture_qemu(), Err(DmaRestoreFault::PendingHold));
        dma.set_drq(2, false);
        assert_eq!(dma.take_hrq_request(), Some(false));

        dma.write(IoPort::new(0xD2), 5, 1);
        assert_eq!(dma.take_hrq_request(), Some(false));
        assert_eq!(
            dma.capture_qemu(),
            Err(DmaRestoreFault::Status {
                controller: DmaController::SixteenBit,
                status: 1 << 5,
            })
        );
        dma.write(IoPort::new(0xD2), 1, 1);
        assert_eq!(dma.take_hrq_request(), Some(false));
        let [eight_bit, sixteen_bit] = dma.capture_qemu().unwrap();
        assert_eq!(eight_bit.mask, 0xFB);
        assert_eq!(sixteen_bit.mask, 0xFF);
    }
}
