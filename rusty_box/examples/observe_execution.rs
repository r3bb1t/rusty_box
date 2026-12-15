//! cargo run -p rusty_box --no-default-features --features std --example observe_execution
//!
//! Count loop branches inside a single interpreter run.
use std::convert::Infallible;

use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::instrumentation::{BranchEvent, HookMask};
use rusty_box::cpu::{CpuSetupMode, Instrumentation};
use rusty_box::events::{App, Emit, ExecutionRequest};
use rusty_box::{Emulator, EmulatorConfig, StopHandle};

fn count(event: &BranchEvent, iterations: &mut u32) {
    *iterations += 1;
    match event {
        BranchEvent::CnearTaken { .. } => println!("Iteration {iterations} repeats"),
        BranchEvent::CnearNotTaken { .. } => println!("Iteration {iterations} exits"),
        _ => {}
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = App::new().route(count).with_state(0);
    let mut pc = Emulator::<Branches<_>>::new_with_mode_and_instrumentation(
        EmulatorConfig::default(),
        CpuSetupMode::FlatProtected32,
        Branches::default(),
    )?;
    let stop = pc.stop_handle();
    pc.instrumentation_mut().sink = Some((app, stop));

    let code = [
        0xB9, 3, 0, 0, 0,    // mov ecx, 3
        0x49, // dec ecx
        0x75, 0xFD, // jnz back to dec
    ];
    pc.mem_write(BxPhyAddress::new(0x10000), &code)?;
    pc.emu_start(0x10000, None, None, Some(7))?;
    println!("Run returned");
    Ok(())
}

// The CPU needs a default tracer before the machine supplies its stop handle.
struct Branches<A> {
    sink: Option<(A, StopHandle)>,
}

impl<A> Default for Branches<A> {
    fn default() -> Self {
        Self { sink: None }
    }
}

impl<A> Instrumentation for Branches<A>
where
    A: Emit<BranchEvent, Error = Infallible> + 'static,
{
    fn active_hooks(&self) -> HookMask {
        HookMask::BRANCH
    }

    fn branch(&mut self, event: &BranchEvent) {
        if let Some((app, stop)) = &mut self.sink {
            if app.emit(event, &mut ()) == Ok(ExecutionRequest::Stop) {
                stop.stop();
            }
        }
    }
}
