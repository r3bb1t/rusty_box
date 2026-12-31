//! cargo run -p rusty_box_aarch64 --features custom-board --example aarch64_borrowed_memory
use rusty_box_aarch64::board::address_space::{AddressSpace, Ram};
use rusty_box_aarch64::{
    Aarch64Machine, ClockHz, Cpu, CpuConfig, CpuModel, NoEl2, PhysAddr, Reg, RunBudget, StopReason,
};

const RESULT: usize = 0x100;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut bytes = [0; 4096];
    let code = [
        0x1100_0C00u32, // add w0, w0, #3
        0xB900_0020,    // str w0, [x1]
    ];
    for (slot, word) in bytes.chunks_exact_mut(4).zip(code) {
        slot.copy_from_slice(&word.to_le_bytes());
    }

    {
        let ram = Ram::new(PhysAddr::new(0), &mut bytes)?;
        // Just RAM. No ROM or peripherals.
        let board = AddressSpace::new(ram, None, ()).map_err(|error| error.reason)?;
        let config = CpuConfig {
            ips: ClockHz::new(1_000_000).ok_or("invalid tick rate")?,
            reset_pc: 0, // Start at the first instruction in RAM.
        };
        // This guest needs no hypervisor, so leave exception level 2 disabled.
        let cpu = Cpu::<NoEl2>::new(CpuModel::CortexA57, config);
        let mut machine = Aarch64Machine::new(cpu, board);
        machine.reg_write(Reg::X0, 39);
        machine.reg_write(Reg::X1, RESULT as u64);
        let run = machine.step(RunBudget::Instructions(
            rusty_box_core::InstructionCount::new(code.len() as u64),
        ))?;
        if run.stop != StopReason::BudgetExhausted {
            return Err(format!("Unexpected stop: {:?}", run.stop).into());
        }
        println!("Stop: {:?}, X0 = {}", run.stop, machine.reg_read(Reg::X0));
    }

    // The machine has returned the loan. Inspect the same bytes the guest wrote.
    let value = u32::from_le_bytes(bytes[RESULT..RESULT + 4].try_into()?);
    println!("guest wrote {value} to caller-owned RAM at {RESULT:#x}");
    Ok(())
}
