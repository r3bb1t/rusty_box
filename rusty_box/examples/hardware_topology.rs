//! Mount one fixed aperture with a two-page register bank and a downstream bus.
use std::num::NonZeroU16;

use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::CpuSetupMode;
use rusty_box::cpu::instrumentation::EmuStopReason;
use rusty_box::cpu::registers::RIP;
use rusty_box::emulator::hardware::{ExecutionRequest, IsaIrq, MmioWindow};
use rusty_box::{Emulator, EmulatorConfig};
use rusty_box_example_devices::gpu::Gpu;
use rusty_box_example_devices::register_bank::RegisterBank;

fn store(code: &mut Vec<u8>, address: u32, value: u32) {
    code.extend_from_slice(&[0xC7, 0x05]);
    code.extend_from_slice(&address.to_le_bytes());
    code.extend_from_slice(&value.to_le_bytes());
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let registers = MmioWindow::registers(
        RegisterBank::new(0),
        RegisterBank::read,
        RegisterBank::write,
    )
    .with_pages(NonZeroU16::new(2).unwrap())
    .on(|event| println!("register at {:#x} is {}", event.offset.get(), event.value));
    let gpu = |line, stop| {
        MmioWindow::with_model(IsaIrq::new(line).unwrap(), Gpu::default())
            .on(move |event| {
                if let Some(tile) = event.written() {
                    println!("GPU on IRQ {line} DMA to {:#x}", tile.destination);
                } else if let Some(failure) = event.rejected() {
                    println!("GPU on IRQ {line} refused {:#x}", failure.destination);
                }
            })
            .try_on(move |_| {
                Ok(if stop {
                    ExecutionRequest::Stop
                } else {
                    ExecutionRequest::None
                })
            })
    };
    let downstream = gpu(5, false).then(gpu(10, true))?;
    let root = registers.then(downstream)?;
    let mut pc = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatProtected32)?;
    root.install(&mut pc, BxPhyAddress::new(0x90000))?;

    let mut code = Vec::new();
    store(&mut code, 0x91000, 42);
    store(&mut code, 0x92000, 0x18000);
    store(&mut code, 0x92004, 0x4433_2211);
    store(&mut code, 0x93000, 0x18004);
    store(&mut code, 0x93004, 0x8877_6655);
    code.push(0x90);
    let entry = 0x10000;
    pc.mem_write(BxPhyAddress::new(entry), &code)?;
    let stop = pc.emu_start(entry, None, None, Some(6))?;
    if !matches!(stop, EmuStopReason::Stopped) {
        return Err("expected the second GPU to request a stop".into());
    }

    let mut pixels = [0; 8];
    pc.mem_read(BxPhyAddress::new(0x18000), &mut pixels)?;
    println!("Pixels written by both GPUs: {pixels:02x?}");
    let resume = pc.regs().read(RIP);
    pc.emu_start(resume, None, None, Some(1))?;
    Ok(())
}
