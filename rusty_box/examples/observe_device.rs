//! cargo run -p rusty_box --no-default-features --features std --example observe_device
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::CpuSetupMode;
use rusty_box::cpu::instrumentation::EmuStopReason;
use rusty_box::cpu::registers::{EAX, EDI};
use rusty_box::emulator::hardware::{MmioWindow, MmioWrite, WindowOffset};
use rusty_box::events::App;
use rusty_box::{Emulator, EmulatorConfig};

const LED: u32 = 0x90000;

// The device keeps the last brightness. The app counts writes separately.
struct Led(u8);
struct BrightnessSet(u8);

fn show(&BrightnessSet(level): &BrightnessSet, writes: &mut u32) {
    *writes += 1;
    println!("Write {writes} set brightness to {level}");
}

impl Led {
    // The PC maps a whole page. Only the first byte belongs to our LED.
    fn read(&mut self, offset: WindowOffset, len: usize) -> u64 {
        match (offset.get(), len) {
            (0, 1) => u64::from(self.0),
            _ => 0,
        }
    }

    fn write(&mut self, access: MmioWrite) -> Option<BrightnessSet> {
        if access.offset.get() != 0 || access.len != 1 {
            return None;
        }
        self.0 = access.value as u8;
        Some(BrightnessSet(self.0))
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut pc = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatProtected32)?;
    let app = App::fallible().route(show).with_state(0);

    // Loads and stores at LED now call our device's read and write methods.
    MmioWindow::registers(Led(0), Led::read, Led::write)
        .with_events(app)
        .install(&mut pc, BxPhyAddress::new(LED.into()))?;

    let code = [
        0xC6, 0x07, 25, // mov byte [edi], 25
        0xC6, 0x07, 80, // mov byte [edi], 80
        0x0F, 0xB6, 0x07, // movzx eax, byte [edi]
    ];
    pc.regs().write(EDI, LED);
    pc.mem_write(BxPhyAddress::new(0x10000), &code)?;
    let stop = pc.emu_start(0x10000, None, None, Some(3))?;
    if stop != EmuStopReason::CountExhausted {
        return Err(format!("Unexpected stop: {stop:?}").into());
    }
    println!("Guest read {}", pc.regs().read(EAX));
    Ok(())
}
