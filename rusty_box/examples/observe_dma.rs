//! Observe a GPU transfer and acknowledge its interrupt during execution.
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::CpuSetupMode;
use rusty_box::cpu::registers::EBX;
use rusty_box::emulator::hardware::{
    EventEndpoint, ExecutionRequest, InterruptOutput, IsaIrq, PcAttachment, PcInterrupt,
    SubscriberError,
};
use rusty_box::events::{App, Subscriptions};
use rusty_box::{Emulator, EmulatorConfig};
use rusty_box_example_devices::gpu::{Gpu, GpuEvent};

#[derive(Default)]
struct TileLog {
    completed: usize,
}

fn record_tile(event: &GpuEvent, state: &mut TileLog) {
    if let Some(tile) = event.written() {
        state.completed += 1;
        println!(
            "Tile {} committed at {:#x}",
            state.completed, tile.destination
        );
    }
    if let Some(tile) = event.rejected() {
        eprintln!("Unwritable DMA destination {:#x}", tile.destination);
    }
}

fn acknowledge_tile(
    event: &GpuEvent,
    irq: &mut PcInterrupt<'_>,
) -> Result<ExecutionRequest, SubscriberError> {
    if event.written().is_some() {
        irq.set_level(false);
    }
    Ok(ExecutionRequest::None)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = App::fallible()
        .route(record_tile)
        .with_state(TileLog::default());
    let subscribers = Subscriptions::new().forward(app).on_with(acknowledge_tile);
    let gpu = PcAttachment::new(
        BxPhyAddress::new(0x90000),
        IsaIrq::new(5).ok_or("invalid GPU IRQ")?,
        EventEndpoint::with_subscriptions(Gpu::default(), subscribers),
    );

    let mut pc = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatProtected32)?;
    gpu.install(&mut pc)?;

    let code = [
        0xBF, 0, 0, 9, 0, // mov edi, 0x90000
        0xC7, 7, 0, 0x80, 1, 0, // set DMA destination to 0x18000
        0xC7, 0x47, 4, 1, 2, 3, 4, // submit four pixels
        0x8B, 0x1D, 0, 0x80, 1, 0, // load the transferred data into EBX
    ];
    pc.mem_write(BxPhyAddress::new(0x10000), &code)?;
    pc.emu_start(0x10000, None, None, Some(4))?;
    println!("Guest loaded tile data {:#x}", pc.regs().read(EBX));
    Ok(())
}
