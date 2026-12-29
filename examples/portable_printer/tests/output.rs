use std::process::Command;

#[test]
fn each_guest_prints_a_line_and_reads_its_own_byte_count() {
    let output = Command::new(env!("CARGO_BIN_EXE_rusty_box_portable_printer"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Printed Hello\nx86 guest counted 6 bytes\nPrinted Hello\nArm guest counted 6 bytes\n"
    );
}
