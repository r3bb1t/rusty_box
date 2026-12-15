//! cargo run -p rusty_box --no-default-features --features std --example hardware_topology
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::CpuSetupMode;
use rusty_box::cpu::instrumentation::EmuStopReason;
use rusty_box::cpu::registers::{EAX, EBX, EDI, ESI, RIP};
use rusty_box::emulator::hardware::{ExecutionRequest, MmioWindow, MmioWrite, WindowOffset};
use rusty_box::{Emulator, EmulatorConfig};

// Each dial sees offset zero, even though their guest addresses differ.
struct Dial(u8);

impl Dial {
    fn read(&mut self, offset: WindowOffset, len: usize) -> u64 {
        match (offset.get(), len) {
            (0, 1) => self.0.into(),
            _ => 0,
        }
    }

    fn write(&mut self, access: MmioWrite) -> Option<u8> {
        if access.offset.get() != 0 || access.len != 1 {
            return None;
        }
        self.0 = access.value as u8;
        Some(self.0)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let left = MmioWindow::registers(Dial(0), Dial::read, Dial::write)
        .on(|value| println!("Left dial set to {value}"));
    let right = MmioWindow::registers(Dial(0), Dial::read, Dial::write).try_on(|value| {
        println!("Right dial set to {value}");
        Ok(ExecutionRequest::Stop)
    });

    let mut pc = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatProtected32)?;
    let base = 0x90000u32;
    left.then(right)?
        .install(&mut pc, BxPhyAddress::new(base.into()))?;
    pc.regs().write(EDI, base);
    pc.regs().write(ESI, base + 4096); // Each window occupies one page.
    let code = [
        0xC6, 0x07, 42, // mov byte [edi], 42
        0xC6, 0x06, 17, // mov byte [esi], 17
        0x0F, 0xB6, 0x07, // movzx eax, byte [edi]
        0x0F, 0xB6, 0x1E, // movzx ebx, byte [esi]
    ];
    pc.mem_write(BxPhyAddress::new(0x10000), &code)?;
    if pc.emu_start(0x10000, None, None, Some(4))? != EmuStopReason::Stopped {
        return Err("expected the right dial to request a stop".into());
    }
    // Both stores committed. Continue with the two loads.
    let next = pc.regs().read(RIP);
    pc.emu_start(next, None, None, Some(2))?;
    let regs = pc.regs();
    println!("Guest read {} and {}", regs.read(EAX), regs.read(EBX));
    Ok(())
}
