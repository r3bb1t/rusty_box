//! QEMU 11.2 `i8259` v1, `hw/intc/i8259_common.c`.

use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite};
use rusty_box_devices::api::IrqLine;

use super::wire::Wire;
use super::{PcStateFault, PcStateResult, check_subsection, read_subsection, write_subsection};
use crate::cpu::{BxCpuC, Instrumentation};
use crate::emulator::Emulator;
use crate::pic::{Pic8259State, PicInitState};

const NAME: &[u8] = b"i8259";
const LTIM: &[u8] = b"i8259/ltim";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PicController {
    Master,
    Slave,
}

impl PicController {
    const fn elcr_mask(self) -> u8 {
        match self {
            Self::Master => 0xF8,
            Self::Slave => 0xDE,
        }
    }

    fn validate_field(
        self,
        field: &'static str,
        value: u8,
        valid: bool,
    ) -> Result<(), PicRestoreFault> {
        if valid {
            Ok(())
        } else {
            Err(PicRestoreFault::Field {
                controller: self,
                field,
                value,
            })
        }
    }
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

    /// Saved input latch, independent of the request and in-service latches.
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

    fn validate(&self) -> Result<(), PicRestoreFault> {
        let controller = self.controller;
        let body = &self.body;
        for (field, value) in [
            ("read_reg_select", body.read_register),
            ("poll", body.poll),
            ("special_mask", body.special_mask),
            ("auto_eoi", body.auto_eoi),
            ("rotate_on_auto_eoi", body.rotate_on_auto_eoi),
            ("special_fully_nested_mode", body.special_fully_nested_mode),
            ("init4", body.expects_icw4),
        ] {
            controller.validate_field(field, value, value <= 1)?;
        }
        for (field, value, valid) in [
            (
                "priority_add",
                body.priority_offset,
                body.priority_offset <= 7,
            ),
            ("irq_base", body.vector_base, body.vector_base & 7 == 0),
            (
                "init_state",
                body.initialization_step,
                body.initialization_step <= 3,
            ),
            (
                "single_mode",
                body.single_mode,
                matches!(body.single_mode, 0 | 2),
            ),
            ("elcr", body.elcr, body.elcr & !controller.elcr_mask() == 0),
        ] {
            controller.validate_field(field, value, valid)?;
        }
        if let Some(level) = self.level_trigger_mode {
            controller.validate_field("ltim", level, level == 8)?;
        }
        Ok(())
    }

    fn native(&self) -> Result<Pic8259State, PicRestoreFault> {
        self.validate()?;
        let body = &self.body;
        let mut chip = Pic8259State {
            master: self.controller == PicController::Master,
            interrupt_offset: body.vector_base,
            sfnm: body.special_fully_nested_mode != 0,
            auto_eoi: body.auto_eoi != 0,
            imr: body.mask,
            isr: body.in_service,
            irr: body.requests,
            read_reg_select: body.read_register != 0,
            // QEMU stores the highest priority line. The native PIC stores
            // the preceding line, which is the lowest priority after wrap.
            lowest_priority: body.priority_offset.wrapping_sub(1) & 7,
            irq_in: core::array::from_fn(|irq| (body.last_input >> irq) & 1),
            init: PicInitState {
                in_init: body.initialization_step != 0,
                requires_4: body.expects_icw4 != 0,
                byte_expected: if body.initialization_step == 0 {
                    0
                } else {
                    body.initialization_step + 1
                },
            },
            special_mask: body.special_mask != 0,
            polled: body.poll != 0,
            rotate_on_autoeoi: body.rotate_on_auto_eoi != 0,
            edge_level: body.elcr,
            qemu_level_triggered: self.level_trigger_mode.is_some(),
            qemu_single_mode: body.single_mode != 0,
            ..Pic8259State::default()
        };
        let pending = chip.pending_qemu_irq();
        chip.irq = pending.unwrap_or_default();
        chip.int_pin = pending.is_some();
        Ok(chip)
    }

    fn capture(chip: &Pic8259State, controller: PicController) -> Result<Self, PicRestoreFault> {
        if chip.master != (controller == PicController::Master) {
            return Err(PicRestoreFault::Controllers);
        }
        if chip.buffered_mode {
            return Err(PicRestoreFault::BufferedMode(controller));
        }
        controller.validate_field(
            "lowest_priority",
            chip.lowest_priority,
            chip.lowest_priority <= 7,
        )?;
        let initialization_step = if chip.init.in_init {
            let byte = chip.init.byte_expected;
            controller.validate_field("initialization byte", byte, (2..=4).contains(&byte))?;
            byte - 1
        } else {
            0
        };
        let mut last_input = 0;
        for (irq, level) in chip.irq_in.into_iter().enumerate() {
            controller.validate_field("input level", level, level <= 1)?;
            last_input |= level << irq;
        }
        if chip.master && chip.int_pin != chip.pending_qemu_irq().is_some() {
            return Err(PicRestoreFault::MasterOutput);
        }
        let state = Self {
            controller,
            body: PicBody {
                last_input,
                requests: chip.irr,
                mask: chip.imr,
                in_service: chip.isr,
                priority_offset: (chip.lowest_priority + 1) & 7,
                vector_base: chip.interrupt_offset,
                read_register: u8::from(chip.read_reg_select),
                poll: u8::from(chip.polled),
                special_mask: u8::from(chip.special_mask),
                initialization_step,
                auto_eoi: u8::from(chip.auto_eoi),
                rotate_on_auto_eoi: u8::from(chip.rotate_on_autoeoi),
                special_fully_nested_mode: u8::from(chip.sfnm),
                expects_icw4: u8::from(chip.init.requires_4),
                single_mode: u8::from(chip.qemu_single_mode) << 1,
                elcr: chip.edge_level,
            },
            level_trigger_mode: chip.qemu_level_triggered.then_some(8),
        };
        state.validate()?;
        Ok(state)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PicRestoreFault {
    #[error("the destination CPU topology is outside the QEMU 8259 profile")]
    CpuTopology,
    #[error("8259 restore requires the master controller followed by the slave controller")]
    Controllers,
    #[error("the 8259 pair has not been activated in QEMU mode")]
    InactiveProfile,
    #[error("the machine has an additional driver on ISA IRQ {0:?}")]
    SharedInput(IrqLine),
    #[error("the machine has an undelivered legacy interrupt pin change")]
    PendingDelivery,
    #[error("the {0:?} 8259 uses buffered mode")]
    BufferedMode(PicController),
    #[error("the 8259 master INT level disagrees with its saved priority state")]
    MasterOutput,
    #[error("the PIC and the guest ELCR ports disagree")]
    TriggerMode,
    #[error("the {controller:?} 8259 field {field} has an unsupported value {value:#x}")]
    Field {
        controller: PicController,
        field: &'static str,
        value: u8,
    },
}

impl<T: Instrumentation> Emulator<T> {
    /// Install the QEMU 8259 pair and synchronize the derived CPU INTR level.
    /// The saved cascade input and both request registers retain their exact
    /// latches. Restore leaves the LAPIC's saved interrupt requests in place.
    pub fn restore_qemu_pic(
        &mut self,
        master: &PicState,
        slave: &PicState,
    ) -> Result<(), PicRestoreFault> {
        if super::PcCpuTopology::from_native(self.config().cpu_params.cpu_topology()).is_none() {
            return Err(PicRestoreFault::CpuTopology);
        }
        if master.controller != PicController::Master || slave.controller != PicController::Slave {
            return Err(PicRestoreFault::Controllers);
        }
        if self.pc_system.intr_raised || self.pc_system.intr_cleared {
            return Err(PicRestoreFault::PendingDelivery);
        }
        self.check_qemu_pic_inputs()?;

        let master = master.native()?;
        let slave = slave.native()?;
        let asserted = master.int_pin;
        let manager = &mut self.device_manager;
        manager.pci2isa.elcr1 = master.edge_level;
        manager.pci2isa.elcr2 = slave.edge_level;
        manager.pci2isa.elcr1_changed = false;
        manager.pci2isa.elcr2_changed = false;
        let pic = manager.irq_mut().pic_mut();
        pic.master = master;
        pic.slave = slave;
        pic.use_qemu_profile();
        pic.irq_pending = false;
        pic.irq_cleared = false;
        let _ = self.devices.take_pic_intr_level();

        let cpu = self.cpu_mut_at(0);
        cpu.lapic.restore_qemu_lint0_level(asserted);
        if asserted && cpu.lapic.lint0_admits_ext_int() {
            cpu.signal_event(BxCpuC::<T>::BX_EVENT_PENDING_INTR);
        } else {
            cpu.clear_event(BxCpuC::<T>::BX_EVENT_PENDING_INTR);
        }
        Ok(())
    }

    /// Capture the master and slave records, in stream order, at a committed
    /// machine boundary.
    pub fn capture_qemu_pic(&self) -> Result<[PicState; 2], PicRestoreFault> {
        if super::PcCpuTopology::from_native(self.config().cpu_params.cpu_topology()).is_none() {
            return Err(PicRestoreFault::CpuTopology);
        }
        let manager = &self.device_manager;
        let pic = manager.irq().pic();
        if !pic.uses_qemu_profile() {
            return Err(PicRestoreFault::InactiveProfile);
        }
        self.check_qemu_pic_inputs()?;
        if pic.irq_pending
            || pic.irq_cleared
            || self.devices.pic_intr_level_pending()
            || self.pc_system.intr_raised
            || self.pc_system.intr_cleared
        {
            return Err(PicRestoreFault::PendingDelivery);
        }
        let bridge = &manager.pci2isa;
        if bridge.elcr1_changed
            || bridge.elcr2_changed
            || bridge.elcr1 != pic.master.edge_level
            || bridge.elcr2 != pic.slave.edge_level
        {
            return Err(PicRestoreFault::TriggerMode);
        }
        Ok([
            PicState::capture(&pic.master, PicController::Master)?,
            PicState::capture(&pic.slave, PicController::Slave)?,
        ])
    }

    fn check_qemu_pic_inputs(&self) -> Result<(), PicRestoreFault> {
        let fabric = self.device_manager.irq();
        if let Some(line) = (0..16)
            .map(IrqLine)
            .find(|line| fabric.composed_line_reserved(*line))
        {
            return Err(PicRestoreFault::SharedInput(line));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pic::{BxPicC, PIC_MASTER_CMD, PIC_SLAVE_CMD, PIC_SLAVE_DATA};

    fn saved(controller: PicController, vector_base: u8) -> PicState {
        PicState {
            controller,
            body: PicBody {
                last_input: 0,
                requests: 0,
                mask: 0,
                in_service: 0,
                priority_offset: 0,
                vector_base,
                read_register: 0,
                poll: 0,
                special_mask: 0,
                initialization_step: 0,
                auto_eoi: 0,
                rotate_on_auto_eoi: 0,
                special_fully_nested_mode: 0,
                expects_icw4: 0,
                single_mode: 0,
                elcr: 0,
            },
            level_trigger_mode: None,
        }
    }

    #[test]
    fn capture_preserves_independent_cascade_latches_and_resumes_pending_poll() {
        let mut master = saved(PicController::Master, 0x20);
        master.body.last_input = (1 << 0) | (1 << 3);
        master.body.requests = (1 << 2) | (1 << 3);
        master.body.mask = 1 << 5;
        master.body.in_service = 1 << 5;
        master.body.priority_offset = 3;
        master.body.poll = 1;
        master.body.read_register = 1;
        master.body.special_mask = 1;
        master.body.auto_eoi = 1;
        master.body.rotate_on_auto_eoi = 1;
        master.body.special_fully_nested_mode = 1;
        master.body.elcr = 1 << 3;

        let mut slave = saved(PicController::Slave, 0x28);
        slave.body.last_input = 1 << 6;
        slave.body.requests = 1 << 6;
        slave.level_trigger_mode = Some(8);

        let mut pic = BxPicC::new();
        pic.master = master.native().unwrap();
        pic.slave = slave.native().unwrap();
        pic.use_qemu_profile();
        assert!(pic.has_interrupt());
        assert!(pic.slave.int_pin);
        assert!(!pic.irq_line_level(2));
        assert!(!pic.irq_pending && !pic.irq_cleared);
        assert_eq!(
            PicState::capture(&pic.master, PicController::Master).unwrap(),
            master
        );
        assert_eq!(
            PicState::capture(&pic.slave, PicController::Slave).unwrap(),
            slave
        );

        // Acknowledge the pending poll at the rotated priority. With auto EOI
        // and rotation, servicing IRQ3 next makes it the lowest priority.
        assert_eq!(pic.read(PIC_MASTER_CMD, 1), 0x83);
        assert_eq!(pic.read(PIC_MASTER_CMD, 1), 1 << 5);
        assert_eq!(pic.master.lowest_priority, 3);
        assert_ne!(pic.master.irr & (1 << 3), 0);
        assert_eq!(pic.iac(), 0x2E);
        assert_ne!(pic.slave.irr & (1 << 6), 0);
        let _ = pic.set_irq_level(14, false);
        assert_eq!(pic.slave.irr & (1 << 6), 0);

        // IRQ0 was high when captured and its old edge had already been
        // consumed. A repeated high resamples the saved latch.
        let _ = pic.set_irq_level(0, true);
        assert_eq!(pic.master.irr & 1, 0);
        let _ = pic.set_irq_level(0, false);
        let _ = pic.set_irq_level(0, true);
        assert_ne!(pic.master.irr & 1, 0);
    }

    #[test]
    fn single_mode_and_global_level_trigger_survive_in_flight_initialization() {
        let mut state = saved(PicController::Slave, 0);
        state.body.initialization_step = 1;
        state.body.expects_icw4 = 1;
        state.body.single_mode = 2;
        state.level_trigger_mode = Some(8);
        let mut pic = BxPicC::new();
        pic.slave = state.native().unwrap();
        pic.use_qemu_profile();

        pic.write(PIC_SLAVE_DATA, 0x28, 1);
        let captured = PicState::capture(&pic.slave, PicController::Slave).unwrap();
        assert_eq!(captured.body.initialization_step, 3);
        assert_eq!(captured.body.single_mode, 2);
        assert_eq!(captured.level_trigger_mode, Some(8));

        pic.write(PIC_SLAVE_DATA, 0x03, 1);
        let _ = pic.set_irq_level(8, true);
        pic.write(PIC_SLAVE_CMD, 0x0C, 1);
        assert_eq!(pic.read(PIC_SLAVE_CMD, 1), 0x80);
        assert_eq!(pic.slave.irr, 1);
        assert_eq!(pic.slave.isr, 0);
        let _ = pic.set_irq_level(8, false);
        assert_eq!(pic.slave.irr, 0);
    }

    #[cfg(feature = "std")]
    #[test]
    fn restore_and_capture_publish_elcr_and_refuse_invalid_pair_atomically() {
        use crate::emulator::{EmulatorConfig, MachineBuilder};
        use crate::iodev::pci2isa::{ELCR1_PORT, ELCR2_PORT};
        use crate::pic::PIC_MASTER_DATA;
        use crate::snapshot::{PcSnapshotFault, PicSnapshotFault};

        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let mut machine = MachineBuilder::new(EmulatorConfig::default())
                    .build()
                    .unwrap();
                assert_eq!(
                    machine.capture_qemu_pic(),
                    Err(PicRestoreFault::InactiveProfile)
                );
                let mut master = saved(PicController::Master, 0x20);
                let mut slave = saved(PicController::Slave, 0x28);
                master.body.elcr = 0x20;
                master.body.requests = 1;
                slave.body.elcr = 0x02;
                machine.restore_qemu_pic(&master, &slave).unwrap();
                for (port, expected) in [(ELCR1_PORT, 0x20), (ELCR2_PORT, 0x02)] {
                    let io = machine.processor(0).into_io();
                    assert_eq!(
                        io.devices.inp(port, 1, 0, io.pc_system, io.device_manager),
                        expected
                    );
                }
                assert_eq!(machine.device_manager.irq().acknowledge_count(), 0);
                assert!(machine.device_manager.has_interrupt());
                assert_eq!(
                    machine.restore_qemu_pic(&slave, &master),
                    Err(PicRestoreFault::Controllers)
                );

                slave.body.elcr = 1;
                assert_eq!(
                    machine.restore_qemu_pic(&master, &slave),
                    Err(PicRestoreFault::Field {
                        controller: PicController::Slave,
                        field: "elcr",
                        value: 1,
                    })
                );
                slave.body.elcr = 0x02;
                let mut private_snapshot = Vec::new();
                assert!(matches!(
                    machine.save_snapshot(&mut private_snapshot),
                    Err(SnapError::Rejected(PcSnapshotFault::Pic(
                        PicSnapshotFault::QemuProfile
                    )))
                ));
                assert!(private_snapshot.is_empty());

                let io = machine.processor(0).into_io();
                io.devices.outp(
                    PIC_MASTER_DATA,
                    1,
                    1,
                    0,
                    io.pc_system,
                    io.device_manager,
                    io.memory,
                );
                assert_eq!(
                    machine.capture_qemu_pic(),
                    Err(PicRestoreFault::PendingDelivery)
                );
                machine.restore_qemu_pic(&master, &slave).unwrap();
                assert_eq!(machine.capture_qemu_pic().unwrap(), [master, slave]);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
