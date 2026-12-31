//! cargo run --locked -p rusty_box_portable_printer
use std::num::NonZeroU16;

use rusty_box_core::events::App;
use rusty_box_devices::api::WindowOffset;
use rusty_box_devices::composition::{MmioWrite, RegisterBlock, RegisterWidth};

const PORT: u32 = 0x90000;
const MESSAGE: &[u8] = b"Hello\n";

// Write bytes at offset 0. Read the number accepted (modulo 256) at offset 1.
struct Printer(u8);
struct Printed(u8);

impl RegisterBlock for Printer {
    type Events = Option<Printed>;

    const COUNT: NonZeroU16 = NonZeroU16::new(2).unwrap();
    const WIDTH: RegisterWidth = RegisterWidth::U8;

    fn read(&mut self, offset: WindowOffset) -> u64 {
        match offset.get() {
            1 => u64::from(self.0),
            _ => 0,
        }
    }

    fn write(&mut self, access: MmioWrite) -> Self::Events {
        if access.offset.get() != 0 {
            return None;
        }
        self.0 = self.0.wrapping_add(1);
        Some(Printed(access.value as u8))
    }

    fn reset(&mut self) {
        self.0 = 0;
    }
}

// The app assembles ASCII lines while the guest runs.
fn print_byte(&Printed(byte): &Printed, line: &mut String) {
    if byte == b'\n' {
        println!("Printed {line}");
        line.clear();
    } else {
        line.push(char::from(byte));
    }
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> Result<()> {
    println!("x86 guest counted {} bytes", run_pc()?);
    println!("Arm guest counted {} bytes", run_arm()?);
    Ok(())
}

fn run_pc() -> Result<u32> {
    use rusty_box::config::BxPhyAddress;
    use rusty_box::cpu::CpuSetupMode;
    use rusty_box::cpu::instrumentation::EmuStopReason;
    use rusty_box::cpu::registers::{EAX, ECX, EDI, ESI};
    use rusty_box::emulator::hardware::MmioWindow;
    use rusty_box::{Emulator, EmulatorConfig};

    let mut pc = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatProtected32)?;
    let app = App::new().route(print_byte).with_state(String::new());
    MmioWindow::from_block(Printer(0))
        .with_events(app)
        .install(&mut pc, BxPhyAddress::new(PORT.into()))?;

    let code = [
        0xAC, // next: lodsb
        0x88, 0x07, // mov [edi], al
        0xE2, 0xFB, // loop next
        0x0F, 0xB6, 0x47, 0x01, // movzx eax, byte [edi + 1]
    ];
    pc.mem_write(BxPhyAddress::new(0x10000), &code)?;
    pc.mem_write(BxPhyAddress::new(0x20000), MESSAGE)?;
    pc.regs().write(ESI, 0x20000);
    pc.regs().write(EDI, PORT);
    pc.regs().write(ECX, MESSAGE.len() as u32);
    let budget = 3 * MESSAGE.len() as u64 + 1;
    let stop = pc.emu_start(0x10000, None, None, Some(budget))?;
    if stop != EmuStopReason::CountExhausted {
        return Err(format!("Unexpected PC stop {stop:?}").into());
    }
    Ok(pc.regs().read(EAX))
}

fn run_arm() -> Result<u64> {
    use rusty_box_aarch64::board::address_space::{AddressSpace, MappedDevice, Ram};
    use rusty_box_aarch64::{
        Aarch64Machine, ClockHz, Cpu, CpuConfig, CpuModel, NoEl2, PhysAddr, Reg, RunBudget,
        StopReason,
    };

    let app = App::new().route(print_byte).with_state(String::new());
    let printer =
        MappedDevice::from_block(PhysAddr::new(PORT.into()), Printer(0))?.with_events(app);

    let code = [
        0x3840_1460u32, // next: ldrb w0, [x3], #1
        0x3900_0020,    // strb w0, [x1]
        0x7100_0484,    // subs w4, w4, #1
        0x54FF_FFA1,    // b.ne next
        0x3940_0422,    // ldrb w2, [x1, #1]
    ];
    let mut bytes = [0; 4096];
    let mut data = [0; 256];
    for (slot, word) in bytes.chunks_exact_mut(4).zip(code) {
        slot.copy_from_slice(&word.to_le_bytes());
    }
    let ram = Ram::new(PhysAddr::new(0), &mut bytes)?;
    let input = Ram::new(PhysAddr::new(0x20000), &mut data)?;
    let mut board = AddressSpace::new(ram, None, printer)
        .map_err(|error| error.reason)?
        .with_extra_ram([input])
        .map_err(|error| error.reason)?;
    board.write_ram(PhysAddr::new(0x20000), MESSAGE)?;
    let config = CpuConfig {
        ips: ClockHz::new(1_000_000).ok_or("invalid tick rate")?,
        reset_pc: 0,
    };
    let cpu = Cpu::<NoEl2>::new(CpuModel::CortexA57, config);
    let mut machine = Aarch64Machine::new(cpu, board);
    machine.reg_write(Reg::X1, PORT.into());
    machine.reg_write(Reg::X3, 0x20000);
    machine.reg_write(Reg::X4, MESSAGE.len() as u64);
    let budget = 4 * MESSAGE.len() as u64 + 1;
    let run = machine.step(RunBudget::Instructions(
        rusty_box_core::InstructionCount::new(budget),
    ))?;
    if run.stop != StopReason::BudgetExhausted {
        return Err(format!("Unexpected Arm stop {:?}", run.stop).into());
    }
    Ok(machine.reg_read(Reg::X2))
}
