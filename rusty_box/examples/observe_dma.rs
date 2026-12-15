//! cargo run -p rusty_box --no-default-features --features std --example observe_dma
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::CpuSetupMode;
use rusty_box::cpu::registers::{EAX, EDI, ESI};
use rusty_box::emulator::hardware::{
    DmaWrite, ExecutionRequest, InterruptOutput, IsaIrq, MmioModel, MmioWindow, MmioWrite,
    SubscriberError, WindowOffset,
};
use rusty_box::events::App;
use rusty_box::{Emulator, EmulatorConfig};

struct PixelPort {
    destination: BxPhyAddress,
}

enum Transfer {
    Written([u8; 4]),
    Refused,
}

impl MmioModel for PixelPort {
    type Events = Option<Transfer>;

    fn read(&mut self, _: WindowOffset, _: usize) -> u64 {
        0 // This port only accepts writes.
    }

    fn write(
        &mut self,
        access: MmioWrite,
        dma: &mut impl DmaWrite,
        irq: &mut impl InterruptOutput,
    ) -> Self::Events {
        if access.offset.get() != 0 || access.len != 4 {
            return None;
        }
        let pixels = (access.value as u32).to_le_bytes();
        if dma.write(self.destination, &pixels).is_err() {
            return Some(Transfer::Refused);
        }
        irq.set_level(true);
        Some(Transfer::Written(pixels))
    }
}

fn report(event: &Transfer) -> Result<ExecutionRequest, SubscriberError> {
    match event {
        Transfer::Written(pixels) => println!("DMA wrote {pixels:?}"),
        Transfer::Refused => return Err(SubscriberError("DMA destination unavailable")),
    }
    Ok(ExecutionRequest::None)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut pc = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatProtected32)?;
    let port = 0x90000u32;
    let buffer = 0x18000u32;
    let device = PixelPort {
        destination: BxPhyAddress::new(buffer.into()),
    };
    let irq = IsaIrq::new(5).ok_or("invalid IRQ")?;
    let app = App::fallible().route(report).with_state(());

    MmioWindow::with_model(irq, device)
        .with_events(app)
        .on_with_irq(|_, line| {
            line.set_level(false); // Acknowledge after the app sees the transfer.
            Ok(ExecutionRequest::None)
        })
        .install(&mut pc, BxPhyAddress::new(port.into()))?;

    pc.regs().write(EDI, port);
    pc.regs().write(ESI, buffer);
    let code = [
        0xC7, 0x07, 1, 2, 3, 4, // mov dword [edi], 0x04030201
        0x8B, 0x06, // mov eax, [esi]
    ];
    pc.mem_write(BxPhyAddress::new(0x10000), &code)?;
    pc.emu_start(0x10000, None, None, Some(2))?;
    println!("Guest read {:#010x} from RAM", pc.regs().read(EAX));
    Ok(())
}
