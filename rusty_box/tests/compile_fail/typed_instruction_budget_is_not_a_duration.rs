use rusty_box_core::{InstructionCount, RunBudget};

fn main() {
    let instructions = InstructionCount::new(4);
    let _ = RunBudget::Ticks(instructions);
}
