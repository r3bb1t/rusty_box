//! cargo run -p rusty_box_aarch64 --features custom-board --example aarch64_observe_device
use rusty_box_aarch64::board::address_space::{
    AddressRange, AddressSpace, ClockedDevice, InterruptOutput, IrqMmioModel, MappedDevice,
    MmioWrite, Ram, WindowOffset,
};
use rusty_box_aarch64::events::App;
use rusty_box_aarch64::{
    Aarch64Machine, AccessWidth, ClockHz, Cpu, CpuConfig, CpuModel, NoEl2, PhysAddr, Reg,
    RunBudget, StopReason, VmClock,
};

const LED: u64 = 0x90000;

// The device keeps the last brightness. The app counts writes separately.
struct Led(u8);
struct BrightnessSet(u8);

fn show(&BrightnessSet(level): &BrightnessSet, writes: &mut u32) {
    *writes += 1;
    println!("Write {writes} set brightness to {level}");
}

// The board accepts exactly one byte at LED. This device never raises an IRQ.
impl IrqMmioModel for Led {
    type Events = Option<BrightnessSet>;

    fn read(&mut self, _: WindowOffset, _: usize) -> u64 {
        u64::from(self.0)
    }

    fn write(&mut self, access: MmioWrite, _: &mut impl InterruptOutput) -> Self::Events {
        self.0 = access.value as u8;
        Some(BrightnessSet(self.0))
    }
}

impl ClockedDevice for Led {
    fn reset(&mut self, _: VmClock) {
        self.0 = 0;
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = App::new().route(show).with_state(0);
    let address = AddressRange::new(PhysAddr::new(LED), 1)?;
    let led = MappedDevice::new(address, AccessWidth::Byte, Led(0))?.with_events(app);

    let code = [
        0x5280_0320u32, // mov w0, #25
        0x3900_0020,    // strb w0, [x1]
        0x5280_0A00,    // mov w0, #80
        0x3900_0020,    // strb w0, [x1]
        0x3940_0022,    // ldrb w2, [x1]
    ];
    let mut bytes = [0; 4096];
    for (slot, word) in bytes.chunks_exact_mut(4).zip(code) {
        slot.copy_from_slice(&word.to_le_bytes());
    }
    let ram = Ram::new(PhysAddr::new(0), &mut bytes)?;
    let board = AddressSpace::new(ram, None, led).map_err(|error| error.reason)?;
    let config = CpuConfig {
        ips: ClockHz::new(1_000_000).ok_or("invalid tick rate")?,
        reset_pc: 0, // Start at the first instruction in RAM.
    };
    // This guest needs no hypervisor, so leave exception level 2 disabled.
    let cpu = Cpu::<NoEl2>::new(CpuModel::CortexA57, config);
    let mut machine = Aarch64Machine::new(cpu, board);
    machine.reg_write(Reg::X1, LED);
    let run = machine.step(RunBudget::Instructions(code.len() as u64))?;
    if run.stop != StopReason::BudgetExhausted {
        return Err(format!("Unexpected stop: {:?}", run.stop).into());
    }
    println!("Guest read {}", machine.reg_read(Reg::X2));
    Ok(())
}
