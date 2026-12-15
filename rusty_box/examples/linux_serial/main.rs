//! The guest supervisor reports two execs over COM1 while Linux runs.
mod guest;

use std::path::Path;

use guest::{DemoError, ExecHeader, ExecReported, run_linux};
use rusty_box::events::App;

fn main() -> Result<(), DemoError> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let app = App::fallible().route(print_exec);
    match args.as_slice() {
        [kernel, initramfs] => {
            let app = app.route(print_process).with_state(ProcessCount::default());
            run_linux(Path::new(kernel), Path::new(initramfs), app)
        }
        [kernel, initramfs, flag] if flag == "--events-only" => run_linux(
            Path::new(kernel),
            Path::new(initramfs),
            app.with_state(ProcessCount::default()),
        ),
        _ => Err(DemoError::Usage),
    }
}

fn print_exec(report: &ExecReported) {
    println!("Guest reported exec of {}", report.path);
}

#[derive(Default)]
struct ProcessCount {
    observed: usize,
}

fn print_process(
    _: &ExecReported,
    &ExecHeader { pid, entry }: &ExecHeader,
    state: &mut ProcessCount,
) {
    state.observed += 1;
    println!("  Process {} has Linux PID {pid}", state.observed);
    println!("  entry {entry:#x}");
}
