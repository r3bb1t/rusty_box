//! cargo run -p rusty_box_embedded_controller
use rusty_box_aarch64::events::App;
use rusty_box_aarch64::machine::link::{ConnectedPair, PairStop};
use rusty_box_aarch64::{ClockHz, VmDuration};
use rusty_box_embedded_controller::{
    OutputChanged, RAM_LEN, controller, controller_with_events, digital_link, firmware, set_inputs,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rom = firmware();
    let mut ram_a = [0; RAM_LEN];
    let mut ram_b = [0; RAM_LEN];
    let rate = ClockHz::new(1_000_000).ok_or("invalid tick rate")?;
    let controller_a = controller(&mut ram_a, &rom, rate)?;
    let events = App::new()
        .route(|&OutputChanged(value): &OutputChanged| println!("B wrote GPIO {value}"))
        .with_state(());
    let controller_b = controller_with_events(&mut ram_b, &rom, rate, events)?;
    let mut pair = ConnectedPair::new(controller_a, controller_b, digital_link())?;
    let quantum = VmDuration::from_ticks(32);
    if pair.run(1, quantum)?.stop != PairStop::Completed {
        return Err("a controller stopped during boot".into());
    }
    set_inputs(pair.first_mut(), 90, 5);
    let delivery = pair.run(2, quantum)?;
    if delivery.stop != PairStop::Completed || delivery.frames != 1 {
        return Err("expected one delivered frame".into());
    }
    println!("Delivered {} frame", delivery.frames);
    Ok(())
}
