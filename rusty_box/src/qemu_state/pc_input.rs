//! QEMU 11.2 VMState for the ISA i8042, its PS/2 endpoints and port 0x92.

use rusty_box_core::snap::qemu::{DeviceSubsection, SectionReader};
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};

use super::wire::Wire;
use super::{PcStateFault, PcStateResult, check_subsection, read_subsection, write_subsection};
use crate::cpu::Instrumentation;
use crate::emulator::Emulator;

const KEYBOARD: &[u8] = b"ps2kbd";
const LED_STATE: &[u8] = b"ps2kbd/ledstate";
const NEED_HIGH_BIT: &[u8] = b"ps2kbd/need_high_bit";
const COMMAND_REPLY_QUEUE: &[u8] = b"ps2kbd/command_reply_queue";
const CONTROLLER: &[u8] = b"pckbd";
const OUTPORT: &[u8] = b"pckbd_outport";
const EXTENDED_STATE: &[u8] = b"pckbd/extended_state";
const PS2_BUFFER_BYTES: usize = 256;

wire_state! {
    /// Common device command latch and raw PS/2 ring, before QEMU post-load normalization.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct Ps2CommonState {
        /// A command awaiting a parameter, or -1 when idle.
        pub write_cmd: i32,
        pub read_index: i32,
        pub write_index: i32,
        pub count: i32,
        /// Includes inactive bytes, which QEMU also serializes.
        pub data: [u8; PS2_BUFFER_BYTES],
    }
}

/// Detached `ps2kbd` v3 state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ps2KeyboardState {
    pub common: Ps2CommonState,
    pub scan_enabled: i32,
    pub translate: i32,
    pub scancode_set: i32,
    /// Absent when the LED mask has its reset value of zero.
    pub led_state: Option<i32>,
    /// A break prefix has been consumed and the next translated byte needs bit 7 set.
    pub need_high_bit: Option<bool>,
    /// Ring index immediately after the priority command replies, when present.
    pub command_reply_write_index: Option<i32>,
}

impl Ps2KeyboardState {
    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let mut state = Self {
            common: Ps2CommonState::read(source)?,
            scan_enabled: i32::read(source)?,
            translate: i32::read(source)?,
            scancode_set: i32::read(source)?,
            led_state: None,
            need_high_bit: None,
            command_reply_write_index: None,
        };
        while let Some(subsection) = read_subsection(source, KEYBOARD)? {
            match subsection.name().as_bytes() {
                LED_STATE => {
                    check_optional(&state.led_state, subsection, 3)?;
                    state.led_state = Some(i32::read(source)?);
                }
                NEED_HIGH_BIT => {
                    check_optional(&state.need_high_bit, subsection, 1)?;
                    state.need_high_bit = Some(source.read_bool()?);
                }
                COMMAND_REPLY_QUEUE => {
                    check_optional(&state.command_reply_write_index, subsection, 0)?;
                    state.command_reply_write_index = Some(i32::read(source)?);
                }
                _ => return Err(unsupported_subsection(subsection)),
            }
        }
        Ok(state)
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        self.common.write(target)?;
        self.scan_enabled.write(target)?;
        self.translate.write(target)?;
        self.scancode_set.write(target)?;
        if let Some(led_state) = self.led_state {
            write_subsection(target, LED_STATE, 3, &led_state)?;
        }
        if let Some(need_high_bit) = self.need_high_bit {
            write_subsection(target, NEED_HIGH_BIT, 1, &u8::from(need_high_bit))?;
        }
        if let Some(index) = self.command_reply_write_index {
            write_subsection(target, COMMAND_REPLY_QUEUE, 0, &index)?;
        }
        Ok(())
    }
}

wire_state! {
    /// Detached `ps2mouse` v2 state.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct Ps2MouseState {
        pub common: Ps2CommonState,
        pub status: u8,
        pub resolution: u8,
        pub sample_rate: u8,
        pub wrap: u8,
        pub mouse_type: u8,
        pub detect_state: u8,
        pub dx: i32,
        pub dy: i32,
        pub dz: i32,
        pub buttons: u8,
    }
}

impl Ps2MouseState {
    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.write(target)
    }
}

wire_state! {
    /// The `pckbd/extended_state` v0 subsection.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct PckbdExtendedState {
        /// Bit 0 records a pending throttle timer. QEMU completes it on load.
        pub migration_flags: u32,
        /// Source flags for the output latch.
        pub output_source: u32,
        pub output_data: u8,
        pub controller_data: u8,
    }
}

/// Detached `pckbd` v3 ISA controller state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PckbdState {
    pub write_cmd: u8,
    pub status: u8,
    pub mode: u8,
    /// Legacy snapshots use bits 0 and 1 for the PS/2 pending flags.
    pub pending: u8,
    pub output_port: Option<u8>,
    pub extended: Option<PckbdExtendedState>,
}

impl PckbdState {
    /// Controller output latch after the QEMU default is applied.
    pub const fn effective_output_port(&self) -> u8 {
        match self.output_port {
            Some(output_port) => output_port,
            None => 0xCF | ((self.status & 1) << 4) | (self.status & 0x20),
        }
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let mut state = Self {
            write_cmd: u8::read(source)?,
            status: u8::read(source)?,
            mode: u8::read(source)?,
            pending: u8::read(source)?,
            output_port: None,
            extended: None,
        };
        while let Some(subsection) = read_subsection(source, CONTROLLER)? {
            match subsection.name().as_bytes() {
                OUTPORT => {
                    check_optional(&state.output_port, subsection, 1)?;
                    state.output_port = Some(u8::read(source)?);
                }
                EXTENDED_STATE => {
                    check_optional(&state.extended, subsection, 0)?;
                    state.extended = Some(PckbdExtendedState::read(source)?);
                }
                _ => return Err(unsupported_subsection(subsection)),
            }
        }
        Ok(state)
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        target.write_bytes(&[self.write_cmd, self.status, self.mode, self.pending])?;
        if let Some(output_port) = self.output_port {
            write_subsection(target, OUTPORT, 1, &output_port)?;
        }
        if let Some(extended) = &self.extended {
            write_subsection(target, EXTENDED_STATE, 0, extended)?;
        }
        Ok(())
    }
}

wire_state! {
    /// Detached `port92` v1 latch. The saved CPU also carries the effective A20 mask.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct Port92State {
        pub outport: u8,
    }
}

impl Port92State {
    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.write(target)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PcInputState {
    pub keyboard: Ps2KeyboardState,
    pub mouse: Ps2MouseState,
    pub controller: PckbdState,
    pub port92: Port92State,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcInputRestoreFault {
    InactiveProfile,
    KeyboardActive,
    MouseActive,
    ControllerActive,
    NativeInputActivity,
    PendingPort92,
}

impl core::fmt::Display for PcInputRestoreFault {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(out, "PC QEMU input state: {self:?}")
    }
}

impl core::error::Error for PcInputRestoreFault {}

impl<T: Instrumentation, E> Emulator<T, E> {
    /// Restore the idle stock ISA input devices. The CPU checkpoint owns the
    /// effective A20 gate and should be installed before these device latches.
    pub fn restore_qemu_pc_input(
        &mut self,
        keyboard: &Ps2KeyboardState,
        mouse: &Ps2MouseState,
        controller: &PckbdState,
        port92: &Port92State,
    ) -> Result<(), PcInputRestoreFault> {
        let manager = &mut self.device_manager;
        manager
            .keyboard
            .restore_qemu_idle(keyboard, mouse, controller)?;
        manager
            .port92
            .restore_qemu_outport(port92.outport, self.pc_system.get_enable_a20());
        Ok(())
    }

    /// Capture the supported idle input profile and the current port 0x92 latch.
    pub fn capture_qemu_pc_input(&self) -> Result<PcInputState, PcInputRestoreFault> {
        let manager = &self.device_manager;
        let (keyboard, mouse, controller) = manager.keyboard.capture_qemu_idle()?;
        let port92 = &manager.port92;
        if !port92.uses_qemu_outport() {
            return Err(PcInputRestoreFault::InactiveProfile);
        }
        if port92.a20_change_pending || port92.reset_request.is_some() {
            return Err(PcInputRestoreFault::PendingPort92);
        }
        Ok(PcInputState {
            keyboard: keyboard.clone(),
            mouse: mouse.clone(),
            controller: *controller,
            port92: Port92State {
                outport: port92.value,
            },
        })
    }
}

fn check_optional<T, E>(
    slot: &Option<T>,
    subsection: DeviceSubsection,
    version: u32,
) -> PcStateResult<(), E> {
    check_subsection(subsection, version)?;
    if slot.is_some() {
        return Err(SnapError::Rejected(PcStateFault::DuplicateSubsection {
            subsection,
        }));
    }
    Ok(())
}

fn unsupported_subsection<E>(subsection: DeviceSubsection) -> SnapError<PcStateFault, E> {
    SnapError::Rejected(PcStateFault::UnsupportedSubsection { subsection })
}

#[cfg(test)]
mod tests {
    use core::convert::Infallible;

    use super::*;

    const KEYBOARD_BODY_BYTES: usize = 284;
    const MOUSE_BODY_BYTES: usize = 291;
    const SECTION_FOOTER: u8 = 0x7E;

    struct Output<'a>(&'a mut [u8]);

    impl SnapWrite for Output<'_> {
        type Error = Infallible;

        fn write_bytes(&mut self, value: &[u8]) -> StreamResult<Self::Error> {
            let (head, tail) = core::mem::take(&mut self.0).split_at_mut(value.len());
            head.copy_from_slice(value);
            self.0 = tail;
            Ok(())
        }
    }

    #[test]
    fn keyboard_preserves_raw_ring_and_all_subsections() {
        let mut bytes = [0; 384];
        bytes[..16].copy_from_slice(b"\xff\xff\xff\xff\0\0\0\xfe\0\0\0\x01\0\0\0\x03");
        bytes[16] = 0x1C;
        bytes[270..272].copy_from_slice(&[0xFA, 0xAB]);
        bytes[272..284].copy_from_slice(b"\0\0\0\x01\0\0\0\x01\0\0\0\x02");
        let subsections = b"\x05\x0fps2kbd/ledstate\0\0\0\x03\0\0\0\x05\
                            \x05\x14ps2kbd/need_high_bit\0\0\0\x01\x01\
                            \x05\x1aps2kbd/command_reply_queue\0\0\0\0\0\0\0\0";
        let footer_at = KEYBOARD_BODY_BYTES + subsections.len();
        bytes[KEYBOARD_BODY_BYTES..footer_at].copy_from_slice(subsections);
        bytes[footer_at] = SECTION_FOOTER;
        let mut source = SectionReader::new(&bytes[..=footer_at]);
        let keyboard = Ps2KeyboardState::read(&mut source).unwrap();
        assert_eq!(keyboard.common.write_cmd, -1);
        assert_eq!(keyboard.common.read_index, 254);
        assert_eq!(keyboard.common.write_index, 1);
        assert_eq!(keyboard.common.count, 3);
        assert_eq!(keyboard.common.data[254..], [0xFA, 0xAB]);
        assert_eq!(keyboard.common.data[0], 0x1C);
        assert_eq!(
            (
                keyboard.scan_enabled,
                keyboard.translate,
                keyboard.scancode_set
            ),
            (1, 1, 2)
        );
        assert_eq!(keyboard.led_state, Some(5));
        assert_eq!(keyboard.need_high_bit, Some(true));
        assert_eq!(keyboard.command_reply_write_index, Some(0));
        assert_eq!(source.read_u8().unwrap(), SECTION_FOOTER);

        let mut output = [0; 384];
        keyboard.write_body(&mut Output(&mut output)).unwrap();
        assert_eq!(&output[..footer_at], &bytes[..footer_at]);
    }

    #[test]
    fn mouse_and_port92_use_their_fixed_body_lengths() {
        let mut bytes = [0; MOUSE_BODY_BYTES + 2];
        bytes[..4].copy_from_slice(&0xF3_i32.to_be_bytes());
        bytes[272..].copy_from_slice(
            b"\x70\x03\xc8\x01\x04\x03\xff\xff\xff\xfe\0\0\0\x05\xff\xff\xff\xff\x1f\xa2\x7e",
        );
        let mut source = SectionReader::new(bytes.as_slice());
        let mouse = Ps2MouseState::read(&mut source).unwrap();
        assert_eq!(mouse.common.write_cmd, 0xF3);
        assert_eq!(
            (
                mouse.status,
                mouse.resolution,
                mouse.sample_rate,
                mouse.wrap
            ),
            (0x70, 3, 200, 1)
        );
        assert_eq!((mouse.mouse_type, mouse.detect_state), (4, 3));
        assert_eq!(
            (mouse.dx, mouse.dy, mouse.dz, mouse.buttons),
            (-2, 5, -1, 31)
        );
        let port92 = Port92State::read(&mut source).unwrap();
        assert_eq!(port92.outport, 0xA2);
        assert_eq!(source.read_u8().unwrap(), SECTION_FOOTER);

        let mut output = [0; MOUSE_BODY_BYTES + 1];
        {
            let mut sink = Output(&mut output);
            mouse.write_body(&mut sink).unwrap();
            port92.write_body(&mut sink).unwrap();
        }
        assert_eq!(output, bytes[..=MOUSE_BODY_BYTES]);
    }

    #[test]
    fn controller_decodes_the_stock_extension_and_legacy_outport() {
        let stock = b"\0\x1c\x61\0\
                      \x05\x14pckbd/extended_state\0\0\0\0\0\0\0\0\0\0\0\x01\xfa\0\x7e";
        let mut source = SectionReader::new(stock.as_slice());
        let controller = PckbdState::read(&mut source).unwrap();
        assert_eq!(controller.status, 0x1C);
        assert_eq!(controller.mode, 0x61);
        assert_eq!(controller.effective_output_port(), 0xCF);
        assert_eq!(
            controller.extended,
            Some(PckbdExtendedState {
                migration_flags: 0,
                output_source: 1,
                output_data: 0xFA,
                controller_data: 0,
            })
        );
        assert_eq!(source.read_u8().unwrap(), SECTION_FOOTER);

        let explicit = b"\xd1\x21\x47\x0c\
                         \x05\x0dpckbd_outport\0\0\0\x01\x35\
                         \x05\x14pckbd/extended_state\0\0\0\0\0\0\0\x01\0\0\0\x04\xff\xaa\x7e";
        let mut source = SectionReader::new(explicit.as_slice());
        let controller = PckbdState::read(&mut source).unwrap();
        assert_eq!(controller.write_cmd, 0xD1);
        assert_eq!(controller.pending, 0x0C);
        assert_eq!(controller.effective_output_port(), 0x35);
        assert_eq!(controller.extended.unwrap().migration_flags, 1);
        assert_eq!(source.read_u8().unwrap(), SECTION_FOOTER);
        let mut output = [0; 80];
        controller.write_body(&mut Output(&mut output)).unwrap();
        assert_eq!(
            &output[..explicit.len() - 1],
            &explicit[..explicit.len() - 1]
        );
    }

    #[test]
    fn controller_rejects_duplicate_wrong_version_and_unknown_subsections() {
        let duplicate = b"\0\0\0\0\x05\x0dpckbd_outport\0\0\0\x01\0\
                         \x05\x0dpckbd_outport\0\0\0\x01\0\x7e";
        assert!(matches!(
            PckbdState::read(&mut SectionReader::new(duplicate.as_slice())),
            Err(SnapError::Rejected(
                PcStateFault::DuplicateSubsection { .. }
            ))
        ));
        let wrong_version = b"\0\0\0\0\x05\x0dpckbd_outport\0\0\0\x02\0\x7e";
        assert!(matches!(
            PckbdState::read(&mut SectionReader::new(wrong_version.as_slice())),
            Err(SnapError::Rejected(PcStateFault::SubsectionVersion { .. }))
        ));
        let unknown = b"\0\0\0\0\x05\x0dpckbd/unknown\0\0\0\0\0\x7e";
        assert!(matches!(
            PckbdState::read(&mut SectionReader::new(unknown.as_slice())),
            Err(SnapError::Rejected(
                PcStateFault::UnsupportedSubsection { .. }
            ))
        ));
    }

    fn sea_bios_idle_state() -> (Ps2KeyboardState, Ps2MouseState, PckbdState) {
        let mut key_bytes = [0; KEYBOARD_BODY_BYTES + 1];
        key_bytes[..4].copy_from_slice(&(-1_i32).to_be_bytes());
        key_bytes[272..284].copy_from_slice(b"\0\0\0\x01\0\0\0\x01\0\0\0\x02");
        key_bytes[KEYBOARD_BODY_BYTES] = SECTION_FOOTER;
        let keyboard =
            Ps2KeyboardState::read(&mut SectionReader::new(key_bytes.as_slice())).unwrap();
        let mut mouse_bytes = [0; MOUSE_BODY_BYTES];
        mouse_bytes[..4].copy_from_slice(&(-1_i32).to_be_bytes());
        let mouse = Ps2MouseState::read(&mut SectionReader::new(mouse_bytes.as_slice())).unwrap();
        let controller = PckbdState {
            write_cmd: 0,
            status: 0x1C,
            mode: 0x61,
            pending: 0,
            output_port: None,
            extended: Some(PckbdExtendedState {
                migration_flags: 0,
                output_source: 1,
                output_data: 0xFA,
                controller_data: 0,
            }),
        };
        (keyboard, mouse, controller)
    }

    #[test]
    fn idle_controller_delivers_host_key_and_refuses_a_stale_capture() {
        use crate::iodev::keyboard::{BxKeyboardC, KBD_DATA_PORT, KBD_STATUS_PORT};

        let (keyboard, mouse, controller) = sea_bios_idle_state();
        let mut native = BxKeyboardC::new();
        native
            .restore_qemu_idle(&keyboard, &mouse, &controller)
            .unwrap();
        assert_eq!(native.read(KBD_STATUS_PORT, 1), 0x1C);
        assert_eq!(native.read(KBD_DATA_PORT, 1), 0xFA);
        assert_eq!(
            native.capture_qemu_idle(),
            Ok((&keyboard, &mouse, &controller))
        );

        assert!(native.send_scancode(0x1C));
        assert_eq!(
            native.capture_qemu_idle(),
            Err(PcInputRestoreFault::NativeInputActivity)
        );
        native.periodic(1);
        assert_eq!(native.read(KBD_DATA_PORT, 1), 0x1E);
    }

    #[test]
    fn idle_controller_queries_return_the_qemu_latches_and_follow_guest_writes() {
        use crate::iodev::keyboard::{
            BxKeyboardC, KBD_COMMAND_PORT, KBD_DATA_PORT, KBD_STATUS_PORT,
        };

        let (keyboard, mouse, controller) = sea_bios_idle_state();
        let mut native = BxKeyboardC::new();
        native
            .restore_qemu_idle(&keyboard, &mouse, &controller)
            .unwrap();
        let mut query = |command| {
            native.write(KBD_COMMAND_PORT, command, 1);
            assert_ne!(native.read(KBD_STATUS_PORT, 1) & 1, 0);
            native.read(KBD_DATA_PORT, 1)
        };
        assert_eq!(query(0x20), 0x61);
        assert_eq!(query(0xD0), 0xCF);

        native.write(KBD_COMMAND_PORT, 0xAD, 1);
        native.write(KBD_COMMAND_PORT, 0xA8, 1);
        native.write(KBD_COMMAND_PORT, 0x20, 1);
        assert_eq!(native.read(KBD_DATA_PORT, 1), 0x51);

        native.write(KBD_COMMAND_PORT, 0x60, 1);
        native.write(KBD_DATA_PORT, 0x89, 1);
        native.write(KBD_COMMAND_PORT, 0x20, 1);
        assert_eq!(native.read(KBD_DATA_PORT, 1), 0x89);

        native.write(KBD_COMMAND_PORT, 0xD1, 1);
        native.write(KBD_DATA_PORT, 0x8B, 1);
        native.a20_enabled = false; // Another source changed the machine gate.
        native.write(KBD_COMMAND_PORT, 0xD0, 1);
        assert_eq!(native.read(KBD_DATA_PORT, 1), 0x8B);

        native.write(KBD_COMMAND_PORT, 0xDD, 1);
        native.write(KBD_COMMAND_PORT, 0xD0, 1);
        assert_eq!(native.read(KBD_DATA_PORT, 1), 0x89);
        assert_eq!(
            native.capture_qemu_idle(),
            Err(PcInputRestoreFault::NativeInputActivity)
        );
    }

    #[test]
    fn qemu_port92_reads_the_latch_and_requests_reset_only_on_a_rising_edge() {
        use crate::cpu::ResetReason;
        use crate::iodev::devices::SystemControlPort;

        let mut port = SystemControlPort::new();
        port.restore_qemu_outport(0x81, true);
        assert_eq!(port.read(), 0x81);
        assert!(port.a20_gate);
        assert!(!port.a20_change_pending);
        assert!(port.reset_request.is_none());

        port.write(0x81);
        assert!(!port.a20_gate);
        assert!(port.a20_change_pending);
        assert!(port.reset_request.is_none());
        port.write(0x82);
        port.write(0x83);
        assert_eq!(port.read(), 0x83);
        assert_eq!(port.reset_request, Some(ResetReason::Hardware));

        port.hardware_reset();
        assert_eq!(port.read(), 0x82);
        assert!(port.uses_qemu_outport());
        assert!(port.reset_request.is_none());
    }
}
