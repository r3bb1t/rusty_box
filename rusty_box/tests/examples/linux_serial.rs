use std::cell::RefCell;
use std::rc::Rc;

use rusty_box::cpu::instrumentation::{IoPort, MemAccessRW};
use rusty_box::events::App;

use super::*;

fn write_com1(tracer: &mut impl Instrumentation, bytes: &[u8]) {
    for &value in bytes {
        tracer.outp(&IoHookEvent {
            port: IoPort::new(0x3F8),
            size: 1,
            value: u32::from(value),
            access: MemAccessRW::Write,
        });
    }
}

#[test]
fn serial_write_delivers_the_report_and_shares_extraction() {
    let observed = Rc::new(RefCell::new(Vec::new()));
    let observations = observed.clone();
    let app = App::fallible()
        .route(move |report: &ExecReported, process: &ExecHeader| {
            observations
                .borrow_mut()
                .push((report.path.clone(), process.pid, process.entry));
        })
        .route(|_: &ExecReported, _: &ExecHeader| {})
        .with_state(());
    let mut tracer = SerialReports::new(app);

    write_com1(
        &mut tracer,
        b"RB_EXEC 0000000c 08049000 00000000 00000000 00000000 00000000\n",
    );
    assert!(observed.borrow().is_empty());
    write_com1(&mut tracer, b"RB_EXE /bin/program_sum\n");

    assert_eq!(
        *observed.borrow(),
        [("/bin/program_sum".to_owned(), 12, 0x08049000)]
    );
    assert_eq!(tracer.extractions, 1);
    assert_eq!(tracer.delivery, Ok(ExecutionRequest::None));
}

#[test]
fn event_only_handler_skips_parsing_process_metadata() {
    let app = App::fallible().route(|_: &ExecReported| {}).with_state(());
    let mut tracer = SerialReports::new(app);

    write_com1(
        &mut tracer,
        b"RB_EXEC bad metadata\nRB_EXE /bin/program_sum\n",
    );

    assert_eq!(tracer.execs, 1);
    assert_eq!(tracer.extractions, 0);
    assert_eq!(tracer.delivery, Ok(ExecutionRequest::None));
}

#[test]
fn invalid_process_metadata_stops_delivery_when_requested() {
    fn unexpected_extraction(_: &ExecReported, _: &ExecHeader) {
        panic!("handler received invalid process metadata");
    }

    let app = App::fallible().route(unexpected_extraction).with_state(());
    let mut tracer = SerialReports::new(app);

    write_com1(
        &mut tracer,
        b"RB_EXEC bad metadata\nRB_EXE /bin/program_sum\n",
    );

    assert_eq!(tracer.extractions, 1);
    assert_eq!(tracer.delivery, Err(ReportError::InvalidExec));
}

#[test]
fn guest_port_writes_drive_the_app_inside_a_run() {
    use rusty_box::Emulator;
    use rusty_box::config::BxPhyAddress;
    use rusty_box::cpu::CpuSetupMode;

    for request in [
        Ok(ExecutionRequest::None),
        Ok(ExecutionRequest::Stop),
        Err(ReportError::GuestFailed),
    ] {
        let should_stop = request != Ok(ExecutionRequest::None);
        let app = App::fallible()
            .route(
                move |_: &ExecReported, header: &ExecHeader, seen: &mut Vec<u32>| {
                    seen.push(header.pid);
                    request
                },
            )
            .with_state(Vec::new());
        let mut tracer = SerialReports::new(app);
        tracer.ready = true;
        let mut pc = Emulator::<_>::new_with_mode_and_instrumentation(
            EmulatorConfig::default(),
            CpuSetupMode::FlatProtected32,
            tracer,
        )
        .unwrap();
        let stop = pc.stop_handle();
        pc.instrumentation_mut().stop = Some(stop.clone());
        let mut code = vec![0xBA, 0xF8, 3, 0, 0]; // mov edx, COM1
        for &byte in b"RB_EXEC 0000000c 08049000\nRB_EXE /a\nRB_EXEC 0000000d 08049000\nRB_EXE /b\n"
        {
            code.extend([0xB0, byte, 0xEE]); // mov al, byte; out dx, al
        }
        code.extend([0xEB, 0xFE]); // stay active until the stop or budget
        pc.mem_write(BxPhyAddress::new(0x10000), &code).unwrap();
        let outcome = pc.emu_start(0x10000, None, None, Some(1000)).unwrap();
        assert_eq!(
            outcome == rusty_box::cpu::instrumentation::EmuStopReason::Stopped,
            should_stop,
        );
        let reports = pc.instrumentation();
        let expected: &[u32] = if should_stop { &[12] } else { &[12, 13] };
        assert_eq!(reports.app.as_ref().unwrap().state(), expected);
        assert_eq!(reports.delivery, request);
        assert_eq!(stop.is_stopping(), should_stop);
    }
}
