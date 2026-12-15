//! cargo run -p rusty_box --no-default-features --features std --example recover_topology
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::CpuSetupMode;
use rusty_box::cpu::registers::{EDI, ESI};
use rusty_box::emulator::hardware::{
    InterruptOutput, IrqMmioModel, IsaIrq, MmioTopologyError, MmioWindow, MmioWrite, WindowOffset,
};
use rusty_box::{Emulator, EmulatorConfig};

struct Doorbell;

impl IrqMmioModel for Doorbell {
    type Events = Option<()>;

    fn read(&mut self, _: WindowOffset, _: usize) -> u64 {
        0
    }

    fn write(&mut self, access: MmioWrite, irq: &mut impl InterruptOutput) -> Self::Events {
        if access.offset.get() != 0 || access.len != 1 {
            return None;
        }
        let pressed = access.value != 0;
        irq.set_level(pressed);
        pressed.then_some(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let line = IsaIrq::new(5).ok_or("invalid IRQ")?;
    let left = MmioWindow::with_model(line, Doorbell).on(|_| println!("Left bell rang"));
    let right = MmioWindow::with_model(line, Doorbell).on(|_| println!("Right bell rang"));

    // A failed join gives both devices back, including their handlers.
    let bells = match left.then(right) {
        Ok(bells) => bells,
        Err(failed) if failed.reason == MmioTopologyError::DuplicateIrq => {
            println!("IRQ 5 is taken. Moving the right bell to IRQ 10.");
            let spare = IsaIrq::new(10).ok_or("invalid IRQ")?;
            failed.left.then(failed.right.with_irq_line(spare))?
        }
        Err(failed) => return Err(failed.into()),
    };

    let mut pc = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatProtected32)?;
    let base = 0x90000u32;
    bells.install(&mut pc, BxPhyAddress::new(base.into()))?;
    pc.regs().write(EDI, base);
    pc.regs().write(ESI, base + 4096);
    let code = [
        0xC6, 0x07, 1, // mov byte [edi], 1
        0xC6, 0x06, 1, // mov byte [esi], 1
    ];
    pc.mem_write(BxPhyAddress::new(0x10000), &code)?;
    pc.emu_start(0x10000, None, None, Some(2))?;
    Ok(())
}
