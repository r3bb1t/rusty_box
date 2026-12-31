#![cfg(feature = "qemu-state")]

use rusty_box_aarch64::qemu_state::{ArmCpuFault, ArmCpuSection, ArmExecutionState};
use rusty_box_aarch64::{CounterRate, El, SysReg};
use rusty_box_core::snap::SnapError;
use rusty_box_core::snap::qemu::{
    DeviceSection, MigrationInstanceId, MigrationSectionId, MigrationSectionVersion,
    SectionFooters, SectionReader,
};
use rusty_box_core::{ClockHz, VmClock, VmInstant};

// CPU section body and footer from QMP snapshot-save on QEMU 11.2.0 TCG,
// virt-11.2, cortex-a57, one vCPU, GICv2, no EL2/EL3, fixed icount shift 0.
// The guest in qemu_arm_anchor.S was stopped after writing X to the UART.
fn fixture() -> Vec<u8> {
    include_str!("qemu_arm_anchor.hex")
        .split_ascii_whitespace()
        .map(|byte| u8::from_str_radix(byte, 16).unwrap())
        .collect()
}

fn cpu_section(version: u32) -> DeviceSection {
    DeviceSection::new(
        MigrationSectionId::from_wire(6),
        b"cpu",
        MigrationInstanceId::from_wire(0),
        MigrationSectionVersion::from_wire(version),
    )
    .unwrap()
}

#[test]
fn cortex_a57_cpu_section_from_qmp() {
    let bytes = fixture();
    let section = cpu_section(22);
    let mut source = SectionReader::new(bytes.as_slice());
    let cpu = ArmCpuSection::read(&section, &mut source).unwrap();
    SectionFooters::Present
        .read(&mut source, section.id())
        .unwrap();

    let regs = cpu.registers().unwrap();
    assert_eq!(regs.pc, 0x70);
    assert_eq!(regs.x[0], 0x0A57_452A);
    assert_eq!(regs.x[7], u64::from(b'X'));
    assert_eq!(regs.sp_el, [0x2637, 0x4000_0400, 0]);
    assert_eq!(regs.pstate.el, El::El1);
    assert!(regs.pstate.sp_sel);
    assert_eq!(regs.v[4], 0x0A57_452A_0000_0000_0A57_452A);
    assert_eq!(regs.fpcr, 0x0100_0000);
    assert_eq!(regs.fpsr, 0x0800_0000);
    assert_eq!(cpu.coprocessor_registers().len(), 274);
    assert_eq!(cpu.system_register(SysReg::TPIDR_EL1), Some(0x1234));
    assert_eq!(cpu.system_register(SysReg::CNTFRQ_EL0), Some(62_500_000));
    assert_eq!(cpu.system_register(SysReg::CNTV_CTL_EL0), Some(1));
    assert_eq!(cpu.system_register(SysReg::CNTV_CVAL_EL0), Some(1 << 60));
    assert_eq!(cpu.timer_deadlines().physical_ns, None);
    assert_eq!(cpu.timer_deadlines().virtual_ns, Some(i64::MAX));
    assert_eq!(cpu.timer_deadlines().wait_ns, None);
    assert!(!cpu.powered_off());
    assert_eq!(cpu.irq_line_state(), 0);

    let mut rewritten = Vec::new();
    cpu.write(&mut rewritten).unwrap();
    SectionFooters::Present
        .write(&mut rewritten, section.id())
        .unwrap();
    assert_eq!(rewritten, bytes);
}

#[test]
fn refuses_bad_arm_cpu_state() {
    let mut bytes = fixture();
    let section = cpu_section(22);
    let decode = |bytes: &[u8]| ArmCpuSection::read(&section, &mut SectionReader::new(bytes));
    let wrong = cpu_section(21);
    assert!(matches!(
        ArmCpuSection::read(&wrong, &mut SectionReader::new(bytes.as_slice())),
        Err(SnapError::Rejected(ArmCpuFault::Section(section))) if section == wrong,
    ));
    assert!(matches!(decode(&bytes[..1000]), Err(SnapError::Stream(_))));

    // Both coprocessor arrays follow the fixed 568-byte base-register prefix.
    bytes[568..572].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(matches!(
        decode(bytes.as_slice()),
        Err(SnapError::Rejected(ArmCpuFault::RegisterCount { .. }))
    ));
    bytes[568..572].copy_from_slice(&274_u32.to_be_bytes());

    bytes.copy_within(572..580, 580);
    assert!(matches!(
        decode(bytes.as_slice()),
        Err(SnapError::Rejected(ArmCpuFault::RegisterOrder { .. }))
    ));
}

#[test]
fn projects_qemu_el1_system_state_and_counter() {
    let bytes = fixture();
    let state =
        ArmCpuSection::read(&cpu_section(22), &mut SectionReader::new(bytes.as_slice())).unwrap();
    let clock = VmClock::new(
        VmInstant::from_ticks(1024),
        ClockHz::new(1_000_000_000).unwrap(),
    );
    let execution = ArmExecutionState {
        halted: 0,
        interrupt_request: 0,
        exception_index: None,
        crash_occurred: None,
    };
    let counter = CounterRate::new(62_500_000).unwrap();
    let cpu = state
        .project_cortex_a57_el1(execution, clock, counter)
        .unwrap();
    assert_eq!(cpu.pc(), 0x70);
    assert_eq!(cpu.sysreg(SysReg::TPIDR_EL1), Ok(0x1234));
    assert_eq!(cpu.sysreg(SysReg::VBAR_EL1), Ok(0));
    assert_eq!(cpu.sysreg(SysReg::CNTFRQ_EL0), Ok(62_500_000));
    assert_eq!(cpu.sysreg(SysReg::CNTVCT_EL0), Ok(64));
    assert_eq!(cpu.sysreg(SysReg::CNTV_CVAL_EL0), Ok(1 << 60));
    assert!(matches!(
        state.project_cortex_a57_el1(execution, clock, CounterRate::new(64_000_000).unwrap()),
        Err(ArmCpuFault::CounterRate { .. })
    ));
    assert!(matches!(
        state.project_cortex_a57_el1(
            ArmExecutionState {
                halted: 1,
                ..execution
            },
            clock,
            counter
        ),
        Err(ArmCpuFault::Halted)
    ));
}

#[test]
fn refuses_unrepresentable_current_processor_state() {
    let mut bytes = fixture();
    bytes[328..332].copy_from_slice(&0x13_u32.to_be_bytes());
    let cpu =
        ArmCpuSection::read(&cpu_section(22), &mut SectionReader::new(bytes.as_slice())).unwrap();
    assert_eq!(
        cpu.registers(),
        Err(ArmCpuFault::UnsupportedPstate { encoded: 0x13 })
    );
}

#[cfg(feature = "qemu-interop")]
#[path = "support/qemu_arm_checkpoint.rs"]
mod interop;

#[path = "support/qemu_arm_firmware.rs"]
mod firmware;
