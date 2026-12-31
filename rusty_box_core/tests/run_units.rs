use rusty_box_core::{InstructionCount, Progress, RunBudget, VmDuration};

#[test]
fn the_two_run_limits_preserve_their_units() {
    let instructions = InstructionCount::new(4);
    let elapsed = VmDuration::from_ticks(7);
    assert_eq!(
        RunBudget::Instructions(instructions).instruction_limit(),
        Some(instructions)
    );
    assert_eq!(RunBudget::Ticks(elapsed).time_limit(), Some(elapsed));
    assert_eq!(
        Progress::Instructions(instructions).instructions(),
        Some(instructions)
    );
    assert_eq!(Progress::Ticks(elapsed).duration(), Some(elapsed));
}
