//! Both writes reach the app before the same run reads back the result.
use std::num::NonZeroU16;

use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::CpuSetupMode;
use rusty_box::cpu::registers::EAX;
use rusty_box::emulator::hardware::register_window;
use rusty_box::events::App;
use rusty_box::{Emulator, EmulatorConfig};
use rusty_box_example_devices::register_bank::{RegisterBank, RegisterChanged};

fn log_write(&RegisterChanged { value, .. }: &RegisterChanged, count: &mut u32) {
    *count += 1;
    println!("Write {count} = {value}");
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = App::fallible().route(log_write).with_state(0);
    let mut pc = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatProtected32)?;
    register_window(
        NonZeroU16::MIN,
        RegisterBank::new(0),
        RegisterBank::read,
        RegisterBank::write,
        app,
    )
    .install(&mut pc, BxPhyAddress::new(0x90000))?;

    let code = [
        0xBF, 0, 0, 9, 0, // mov edi, 0x90000
        0xC6, 0x07, 7, // mov byte [edi], 7
        0xC6, 0x07, 12, // mov byte [edi], 12
        0x8B, 0x07, // mov eax, [edi]
    ];
    pc.mem_write(BxPhyAddress::new(0x10000), &code)?;
    pc.emu_start(0x10000, None, None, Some(4))?;
    println!("Guest read {}", pc.regs().read(EAX));
    Ok(())
}
