#![allow(unused_assignments, dead_code)]
//! 8042 Keyboard Controller (PS/2 Controller) Emulation
//!
//! Ported from Bochs `iodev/keyboard.cc` (1477 lines).
//!
//! # Architecture Overview
//!
//! The 8042 (or compatible) is the PS/2 controller chip that sits between the
//! CPU's I/O bus and two serial devices: the keyboard and the PS/2 mouse.
//! It has its own internal processor and firmware, but from the host CPU's
//! perspective it exposes just 4 I/O ports:
//!
//! ```text
//! Port 0x60 (Data Port):
//!   READ:  Returns data from the output buffer.
//!          - If AUXB=0: keyboard data (scancode or command response)
//!          - If AUXB=1: mouse data (movement packet or command response)
//!          Reading clears the OBF (Output Buffer Full) status bit.
//!   WRITE: Sends data to the keyboard device.
//!          Unless a controller command is pending (e.g., 0x60, 0xD4),
//!          the byte is forwarded to the keyboard via kbd_ctrl_to_kbd().
//!
//! Port 0x61 (System Control Port B) is NOT handled here: it belongs to
//! the PIT, exactly as in Bochs (pit.cc bx_pit_c::init registers 0x0061).
//! See iodev/pit.rs.
//!
//! Port 0x64 (Status Port / Command Port):
//!   READ:  Returns the Status Register (assembled from boolean flags):
//!     Bit 0: OBF   — Output Buffer Full (data available at port 0x60)
//!     Bit 1: IBF   — Input Buffer Full (controller busy processing input)
//!     Bit 2: SYSF  — System Flag (POST passed = 1)
//!     Bit 3: A2    — Address line A2 (0=data was written, 1=command was written)
//!     Bit 4: INH   — Keyboard Inhibit (0=keyboard locked, 1=keyboard enabled)
//!     Bit 5: AUXB  — Auxiliary Output Buffer (1=mouse data in output buffer)
//!     Bit 6: TIM   — Timeout Error (keyboard or mouse response timeout)
//!     Bit 7: PARE  — Parity Error
//!   WRITE: Sends a controller command (see Controller Commands below).
//! ```
//!
//! # Output Buffer Semantics (from Bochs keyboard.cc comments)
//!
//! The output buffer flag (OBF/outb) and auxiliary buffer flag (AUXB/auxb) work
//! together to indicate what data is available:
//!
//! ```text
//! auxb=0, outb=0 : Both buffers empty (nothing to read)
//! auxb=0, outb=1 : Keyboard data in output buffer
//! auxb=1, outb=0 : Not used
//! auxb=1, outb=1 : Mouse data in output buffer
//! ```
//!
//! # Data Flow Architecture
//!
//! The controller uses a multi-level buffering scheme:
//!
//! ```text
//! Keyboard Device                          Host CPU
//!   |                                        ^
//!   v                                        |
//! kbd_internal_buffer (ring, 16 entries)    port 0x60 read
//!   |                                        ^
//!   +---> controller_enQ() ----+             |
//!                              |       kbd_output_buffer (1 byte)
//!                              v             ^
//!                        controller_Q        |
//!                     (overflow, 5 entries)   |
//!                              |             |
//!                              +---> periodic() transfers
//!
//! Mouse Device
//!   |
//!   v
//! mouse_internal_buffer (ring, 48 entries)
//!   |
//!   +---> controller_enQ(source=1) ---> aux_output_buffer (1 byte)
//! ```
//!
//! ## Data Transfer Timing
//!
//! Data does not immediately appear in the output buffer. Instead:
//! 1. Device data is enqueued into the internal ring buffer
//! 2. `activate_timer()` sets `timer_pending = 1`
//! 3. On the next `periodic()` call (driven by the system timer):
//!    - If the output buffer is empty (`outb == 0`):
//!      - Dequeues from keyboard buffer (priority) or mouse buffer
//!      - Sets `outb = 1` and requests the appropriate IRQ
//!    - If the output buffer is full: waits until the host reads it
//!
//! # Controller Commands (port 0x64 write)
//!
//! ```text
//! 0x20: Read Command/Configuration Byte (CCB)
//!       Returns CCB with interrupt enables, translation mode, clock controls
//! 0x60: Write CCB (next byte written to port 0x60 is the CCB value)
//!       Bit 0: kbd_clock_enabled (keyboard IRQ1 enable)
//!       Bit 1: aux_clock_enabled (mouse IRQ12 enable)
//!       Bit 4: kbd_clock_enabled (0=disabled, 1=enabled)
//!       Bit 5: aux_clock_enabled (0=disabled, 1=enabled)
//!       Bit 6: scancodes_translate (1=translate set 2 to set 1)
//! 0xA7: Disable auxiliary (mouse) interface
//! 0xA8: Enable auxiliary (mouse) interface
//! 0xA9: Test mouse port (returns 0x00 = OK)
//! 0xAA: Controller self-test (returns 0x55 = passed)
//! 0xAB: Keyboard interface test (returns 0x00 = OK)
//! 0xAD: Disable keyboard interface (clears kbd_clock_enabled)
//! 0xAE: Enable keyboard interface (sets kbd_clock_enabled)
//! 0xD0: Read output port (A20 line state, system reset)
//! 0xD1: Write output port (next byte to port 0x60: bit 1 = A20, bit 0 = reset)
//! 0xD2: Write keyboard output buffer (next byte appears as keyboard data)
//! 0xD3: Write mouse output buffer (next byte appears as mouse data)
//! 0xD4: Write to mouse (next byte to port 0x60 is forwarded to mouse device)
//! 0xDD: Disable A20 gate
//! 0xDF: Enable A20 gate
//! 0xFE: System reset (pulse reset line)
//! ```
//!
//! # Keyboard Commands (port 0x60 write, forwarded to keyboard device)
//!
//! ```text
//! 0xED: Set LEDs (next byte: bit 0=ScrollLock, bit 1=NumLock, bit 2=CapsLock)
//! 0xEE: Echo (returns 0xEE)
//! 0xF0: Select scancode set (next byte: 0=query current, 1-3=select set)
//! 0xF2: Identify keyboard (AT: ACK, MF-II: ACK+0xAB+0x41/0x83)
//! 0xF3: Set typematic rate/delay (next byte: bits 6-5=delay, bits 4-0=rate)
//! 0xF4: Enable scanning
//! 0xF5: Reset to defaults + disable scanning
//! 0xF6: Reset to defaults + enable scanning
//! 0xF7-0xFD: PS/2 key type commands (silently ignored)
//! 0xFE: Resend (panics in Bochs)
//! 0xFF: Reset keyboard + BAT (returns ACK + 0xAA)
//! ```
//!
//! # Mouse Commands (via controller command 0xD4)
//!
//! ```text
//! 0xE6: Set scaling 1:1
//! 0xE7: Set scaling 2:1
//! 0xE8: Set resolution (next byte: 0=1cpmm, 1=2, 2=4, 3=8 counts/mm)
//! 0xE9: Status request (returns: status byte, resolution, sample rate)
//! 0xEA: Set stream mode
//! 0xEB: Read data (returns a movement packet in remote mode)
//! 0xEC: Reset wrap mode
//! 0xEE: Set wrap mode (echoes all bytes except 0xFF and 0xEC)
//! 0xF0: Set remote mode (host must poll with 0xEB)
//! 0xF2: Read device type (0x00=standard, 0x03=wheel/IntelliMouse)
//! 0xF3: Set sample rate (next byte: rate in Hz)
//!        Magic sequence 200,100,80 enables IntelliMouse wheel mode
//! 0xF4: Enable reporting (stream mode)
//! 0xF5: Disable reporting (stream mode)
//! 0xF6: Set defaults (100 Hz, 4 cpmm, 1:1 scaling, stream mode, disabled)
//! 0xFF: Reset (returns ACK + 0xAA + device ID 0x00)
//! ```

use super::IoPort;
#[cfg(feature = "std")]
use crate::snapshot::{
    SNAPSHOT_SECTION_VERSION, SnapError, SnapRead, SnapResult, SnapWrite, bounds,
    checked_snapshot_len_add,
};

// I/O Ports
pub const KBD_DATA_PORT: IoPort = IoPort::new(0x0060);
pub const KBD_STATUS_PORT: IoPort = IoPort::new(0x0064);
pub const KBD_COMMAND_PORT: IoPort = IoPort::new(0x0064);

// Buffer sizes (matching Bochs)
// Bochs iodev/iodev.h: `#define BX_KBD_ELEMENTS 16`. The keyboard ring overflows
// (drops the incoming scancode) at 16 queued bytes; a larger ring silently
// accepts more before dropping, so it must match for overflow parity.
const BX_KBD_ELEMENTS: usize = 16;
const BX_MOUSE_BUFF_SIZE: usize = 48;
const BX_KBD_CONTROLLER_QSIZE: usize = 5;

// Keyboard types
const BX_KBD_XT_TYPE: u8 = 0;
const BX_KBD_MF_TYPE: u8 = 2;

// Mouse modes
const MOUSE_MODE_RESET: u8 = 10;
const MOUSE_MODE_STREAM: u8 = 11;
const MOUSE_MODE_REMOTE: u8 = 12;
const MOUSE_MODE_WRAP: u8 = 13;

// Mouse types
const BX_MOUSE_TYPE_PS2: u8 = 2;
const BX_MOUSE_TYPE_IMPS2: u8 = 3;

// ---- 8042 Controller Commands (written to port 0x64) ----
// Reference: keyboard.cc
const CTRL_CMD_GET_CCB: u8 = 0x20;
const CTRL_CMD_WRITE_CCB: u8 = 0x60;
const CTRL_CMD_BIOS_NAME: u8 = 0xA0;
const CTRL_CMD_BIOS_VERSION: u8 = 0xA1;
const CTRL_CMD_DISABLE_AUX: u8 = 0xA7;
const CTRL_CMD_ENABLE_AUX: u8 = 0xA8;
const CTRL_CMD_TEST_MOUSE_PORT: u8 = 0xA9;
const CTRL_CMD_SELF_TEST: u8 = 0xAA;
const CTRL_CMD_INTERFACE_TEST: u8 = 0xAB;
const CTRL_CMD_DISABLE_KBD: u8 = 0xAD;
const CTRL_CMD_ENABLE_KBD: u8 = 0xAE;
const CTRL_CMD_GET_VERSION: u8 = 0xAF;
const CTRL_CMD_READ_INPUT_PORT: u8 = 0xC0;
const CTRL_CMD_READ_KBD_MODE: u8 = 0xCA;
const CTRL_CMD_WRITE_KBD_MODE: u8 = 0xCB;
const CTRL_CMD_READ_OUTPUT_PORT: u8 = 0xD0;
const CTRL_CMD_WRITE_OUTPUT_PORT: u8 = 0xD1;
const CTRL_CMD_WRITE_KBD_OUTBUF: u8 = 0xD2;
const CTRL_CMD_WRITE_MOUSE_OUTBUF: u8 = 0xD3;
const CTRL_CMD_WRITE_TO_MOUSE: u8 = 0xD4;
const CTRL_CMD_DISABLE_A20: u8 = 0xDD;
const CTRL_CMD_ENABLE_A20: u8 = 0xDF;
const CTRL_CMD_SYSTEM_RESET: u8 = 0xFE;

// ---- Keyboard Commands (written to port 0x60 directly) ----
// Reference: keyboard.cc
const KBD_CMD_SET_LEDS: u8 = 0xED;
const KBD_CMD_ECHO: u8 = 0xEE;
const KBD_CMD_SELECT_SCAN_SET: u8 = 0xF0;
const KBD_CMD_IDENTIFY: u8 = 0xF2;
const KBD_CMD_SET_TYPEMATIC: u8 = 0xF3;
const KBD_CMD_ENABLE_SCANNING: u8 = 0xF4;
const KBD_CMD_RESET_DISABLE: u8 = 0xF5;
const KBD_CMD_RESET_ENABLE: u8 = 0xF6;
const KBD_CMD_RESEND: u8 = 0xFE;
const KBD_CMD_RESET: u8 = 0xFF;

// ---- Mouse Commands (via 0xD4 controller command) ----
// Reference: keyboard.cc
const MOUSE_CMD_READ_SECONDARY_ID: u8 = 0xE1;
const MOUSE_CMD_SET_SCALING_1_1: u8 = 0xE6;
const MOUSE_CMD_SET_SCALING_2_1: u8 = 0xE7;
const MOUSE_CMD_SET_RESOLUTION: u8 = 0xE8;
const MOUSE_CMD_GET_INFO: u8 = 0xE9;
const MOUSE_CMD_SET_STREAM_MODE: u8 = 0xEA;
const MOUSE_CMD_READ_DATA: u8 = 0xEB;
const MOUSE_CMD_RESET_WRAP_MODE: u8 = 0xEC;
const MOUSE_CMD_SET_WRAP_MODE: u8 = 0xEE;
const MOUSE_CMD_SET_REMOTE_MODE: u8 = 0xF0;
const MOUSE_CMD_READ_DEVICE_TYPE: u8 = 0xF2;
const MOUSE_CMD_SET_SAMPLE_RATE: u8 = 0xF3;
const MOUSE_CMD_ENABLE: u8 = 0xF4;
const MOUSE_CMD_DISABLE: u8 = 0xF5;
const MOUSE_CMD_SET_DEFAULTS: u8 = 0xF6;
const MOUSE_CMD_RESET: u8 = 0xFF;

// ---- Keyboard/Controller Response Bytes ----
const KBD_RESP_ACK: u8 = 0xFA;
const KBD_RESP_RESEND: u8 = 0xFE;
const KBD_RESP_ERROR: u8 = 0xFF;
const KBD_RESP_ECHO: u8 = 0xEE;
const KBD_RESP_SELF_TEST_OK: u8 = 0x55;
const KBD_RESP_BAT_OK: u8 = 0xAA;
const KBD_RESP_TEST_OK: u8 = 0x00;
const KBD_ID_MF2_BYTE1: u8 = 0xAB;
const KBD_ID_MF2_XLAT: u8 = 0x41;
const KBD_ID_MF2_NO_XLAT: u8 = 0x83;
const MOUSE_ID_STANDARD: u8 = 0x00;
const MOUSE_ID_WHEEL: u8 = 0x03;

// ---- Output Port Bits (port 0xD1 write) ----
const OUT_PORT_A20_GATE: u8 = 0x02;
const OUT_PORT_CPU_RESET: u8 = 0x01;
#[cfg(feature = "qemu-state")]
const OUT_PORT_BUFFER_FLAGS: u8 = 0x30;
#[cfg(feature = "qemu-state")]
const CCB_DISABLE_KBD: u8 = 0x10;
#[cfg(feature = "qemu-state")]
const CCB_DISABLE_AUX: u8 = 0x20;

// ---- Periodic return bitmask ----
const KBD_IRQ_BIT_KBD: u8 = 0x01;
const KBD_IRQ_BIT_MOUSE: u8 = 0x02;

/// Bochs config.cc keyboard `serial_delay` default (microseconds): the period
/// of the CONTINUOUS 8042 timer keyboard.cc init() registers
/// (`DEV_register_timer(..., serial_delay, 1, 1, ...)`). The timer never
/// stops; every fire runs `periodic(1)`.
pub(crate) const KBD_SERIAL_DELAY_USEC: u32 = 150;

/// Result of consuming port 0x60 through the DeviceManager-owned PIC path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyboardPort60Read {
    pub(crate) value: u32,
    pub(crate) consumed: bool,
    pub(crate) irq_to_lower: Option<u8>,
}

// ---- Typematic sub-command masks ----
const TYPEMATIC_DELAY_MASK: u8 = 0x03;
const TYPEMATIC_RATE_MASK: u8 = 0x1F;

/// 8042 scancode set 2 → set 1 translation table.
/// Bochs scancodes.cc — `translation8042[256]`.
/// Used when `scancodes_translate` is true (CCB bit 6 = 1).
/// The 0xF0 prefix byte (set 2 break) is consumed and ORed as 0x80 onto the
/// next translated byte, producing the set 1 break code convention.
const TRANSLATION_8042: [u8; 256] = [
    0xFF, 0x43, 0x41, 0x3F, 0x3D, 0x3B, 0x3C, 0x58, 0x64, 0x44, 0x42, 0x40, 0x3E, 0x0F, 0x29, 0x59,
    0x65, 0x38, 0x2A, 0x70, 0x1D, 0x10, 0x02, 0x5A, 0x66, 0x71, 0x2C, 0x1F, 0x1E, 0x11, 0x03, 0x5B,
    0x67, 0x2E, 0x2D, 0x20, 0x12, 0x05, 0x04, 0x5C, 0x68, 0x39, 0x2F, 0x21, 0x14, 0x13, 0x06, 0x5D,
    0x69, 0x31, 0x30, 0x23, 0x22, 0x15, 0x07, 0x5E, 0x6A, 0x72, 0x32, 0x24, 0x16, 0x08, 0x09, 0x5F,
    0x6B, 0x33, 0x25, 0x17, 0x18, 0x0B, 0x0A, 0x60, 0x6C, 0x34, 0x35, 0x26, 0x27, 0x19, 0x0C, 0x61,
    0x6D, 0x73, 0x28, 0x74, 0x1A, 0x0D, 0x62, 0x6E, 0x3A, 0x36, 0x1C, 0x1B, 0x75, 0x2B, 0x63, 0x76,
    0x55, 0x56, 0x77, 0x78, 0x79, 0x7A, 0x0E, 0x7B, 0x7C, 0x4F, 0x7D, 0x4B, 0x47, 0x7E, 0x7F, 0x6F,
    0x52, 0x53, 0x50, 0x4C, 0x4D, 0x48, 0x01, 0x45, 0x57, 0x4E, 0x51, 0x4A, 0x37, 0x49, 0x46, 0x54,
    0x80, 0x81, 0x82, 0x41, 0x54, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A, 0x8B, 0x8C, 0x8D, 0x8E, 0x8F,
    0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0x9B, 0x9C, 0x9D, 0x9E, 0x9F,
    0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xAB, 0xAC, 0xAD, 0xAE, 0xAF,
    0xB0, 0xB1, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xBB, 0xBC, 0xBD, 0xBE, 0xBF,
    0xC0, 0xC1, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xCB, 0xCC, 0xCD, 0xCE, 0xCF,
    0xD0, 0xD1, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xDB, 0xDC, 0xDD, 0xDE, 0xDF,
    0xE0, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xEB, 0xEC, 0xED, 0xEE, 0xEF,
    0xF0, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA, 0xFB, 0xFC, 0xFD, 0xFE, 0xFF,
];

/// 8042 Controller state (Bochs `bx_keyb_c::s.kbd_controller`).
///
/// The status register is assembled from individual boolean flags on each read
/// of port 0x64, rather than stored as a single byte. This matches the Bochs
/// implementation and makes it easy to set/clear individual status bits from
/// various controller operations.
///
/// ## Status Register Layout (port 0x64 read)
///
/// ```text
/// Bit 7 (PARE): Parity error on last byte received from keyboard
/// Bit 6 (TIM):  General timeout — cleared on each status register read
/// Bit 5 (AUXB): Auxiliary output buffer full (1=mouse data, 0=keyboard data)
///               Only meaningful when OBF (bit 0) is also set
/// Bit 4 (KEYL): Keyboard inhibit — reflects keyboard lock switch state
///               1=keyboard enabled (not locked), 0=keyboard locked
/// Bit 3 (C/D):  Command/Data flag — 1=last write was to port 0x64 (command),
///               0=last write was to port 0x60 (data)
/// Bit 2 (SYSF): System Flag — 0 after power-on reset, set to 1 after
///               successful controller self-test (command 0xAA)
/// Bit 1 (IBF):  Input Buffer Full — 1=controller is processing a command/data
///               byte, software should wait for this to clear before writing
/// Bit 0 (OBF):  Output Buffer Full — 1=data available in output buffer
///               (port 0x60), cleared when host reads port 0x60
/// ```
#[derive(Debug, Clone)]
pub struct KbdController {
    // Status register bits (assembled on port 0x64 read)
    /// Bit 7: Parity error on last byte received from keyboard/mouse
    pub(crate) pare: bool,
    /// Bit 6: General timeout error. Cleared on each status register read.
    /// Set when a device fails to respond within the expected time.
    pub(crate) tim: bool,
    /// Bit 5: Auxiliary output buffer full. When both auxb=1 and outb=1,
    /// the data in the output buffer came from the mouse (auxiliary port).
    pub(crate) auxb: bool,
    /// Bit 4: Keyboard inhibit (lock). true=keyboard enabled (not locked).
    /// Reflects the physical keyboard lock switch; initialized to true.
    pub(crate) keyl: bool,
    /// Bit 3: Command/Data. Set to true when port 0x64 is written (command),
    /// cleared when port 0x60 is written (data).
    pub(crate) c_d: bool,
    /// Bit 2: System flag. Set after successful self-test (command 0xAA returns 0x55).
    /// BIOS checks this to determine if POST has completed.
    pub(crate) sysf: bool,
    /// Bit 1: Input buffer full. Set when software writes to port 0x60 or 0x64,
    /// cleared when the controller has processed the byte.
    pub(crate) inpb: bool,
    /// Bit 0: Output buffer full. Set when data is available at port 0x60,
    /// cleared when the host reads port 0x60.
    pub(crate) outb: bool,

    // Internal controller state (not directly visible via status register)
    /// Keyboard clock enable. When disabled, the keyboard's serial clock line
    /// is held low, preventing the keyboard from sending scancodes.
    /// Controlled by CCB bit 4 and commands 0xAD (disable) / 0xAE (enable).
    pub(crate) kbd_clock_enabled: bool,
    /// Auxiliary (mouse) clock enable. Similar to kbd_clock_enabled but for
    /// the mouse port. Controlled by CCB bit 5 and commands 0xA7/0xA8.
    pub(crate) aux_clock_enabled: bool,
    /// Allow keyboard IRQ1 — set from CCB bit 0. When true and OBF transitions
    /// to full with keyboard data, IRQ1 is requested.
    pub(crate) allow_irq1: bool,
    /// Allow mouse IRQ12 — set from CCB bit 1. When true and OBF transitions
    /// to full with mouse data, IRQ12 is requested.
    pub(crate) allow_irq12: bool,
    /// Keyboard output buffer — holds one byte of keyboard data ready for
    /// the host to read via port 0x60. Loaded from kbd_internal_buffer by periodic().
    pub(crate) kbd_output_buffer: u8,
    /// Auxiliary (mouse) output buffer — holds one byte of mouse data ready
    /// for the host to read via port 0x60. Loaded from mouse_internal_buffer.
    pub(crate) aux_output_buffer: u8,
    /// Last controller command received (port 0x64 write value).
    /// Used to determine how to handle the next data byte written to port 0x60.
    pub(crate) last_comm: u8,
    /// Tracks which controller command expects a follow-up byte on port 0x60.
    /// Non-zero means the next port 0x60 write is a parameter for this command
    /// (e.g., 0x60=write CCB, 0xD1=write output port, 0xD4=write to mouse).
    pub(crate) expecting_port60h: u8,
    /// Mouse is expecting a parameter byte (e.g., after 0xF3 Set Sample Rate)
    pub(crate) expecting_mouse_parameter: u8,
    /// Last mouse command (used to interpret the parameter byte)
    pub(crate) last_mouse_command: u8,
    /// Timer countdown. When non-zero, `periodic()` decrements it. When it
    /// reaches zero, periodic() transfers data from internal buffers to the
    /// output buffer. Simulates the serial transfer delay from device to controller.
    pub(crate) timer_pending: u32,
    /// IRQ1 (keyboard) request pending — checked and cleared by periodic()
    pub(crate) irq1_requested: bool,
    /// IRQ12 (mouse) request pending — checked and cleared by periodic()
    pub(crate) irq12_requested: bool,
    /// Scancode translation mode (CCB bit 6). When true, scan code set 2
    /// bytes are translated to scan code set 1 (legacy AT compatibility).
    pub(crate) scancodes_translate: bool,
    /// Keyboard is expecting a scancode set parameter (after 0xF0 command)
    pub(crate) expecting_scancodes_set: bool,
    /// Current scancode set (0=set 1, 1=set 2, 2=set 3). Default is set 1.
    pub(crate) current_scancodes_set: u8,
    /// BAT (Basic Assurance Test) is in progress. Set on keyboard reset (0xFF),
    /// cleared after BAT result (0xAA) is sent. During BAT, keyboard data is
    /// accepted even if kbd_clock_enabled is false.
    pub(crate) bat_in_progress: bool,
    /// Keyboard type (BX_KBD_XT_TYPE=0 or BX_KBD_MF_TYPE=2).
    /// Determines the response to the Identify command (0xF2):
    /// XT sends nothing, MF-II sends ACK + 0xAB + 0x41/0x83.
    pub(crate) kbd_type: u8,
}

/// Keyboard internal ring buffer (Bochs `bx_keyb_c::s.kbd_internal_buffer`).
///
/// This is a circular queue that holds scancodes from the keyboard device and
/// command responses (ACK=0xFA, BAT=0xAA, etc.) waiting to be transferred to
/// the controller's output buffer. The `periodic()` function dequeues from this
/// buffer into `kbd_output_buffer` when the output buffer is empty.
///
/// The buffer also holds keyboard device state for multi-byte command sequences:
/// - **Typematic**: After 0xF3 command, the next byte sets delay (bits 6-5:
///   250/500/750/1000 ms) and repeat rate (bits 4-0: 30 Hz down to 2 Hz)
/// - **LED write**: After 0xED command, the next byte sets LED state
///   (bit 0=ScrollLock, bit 1=NumLock, bit 2=CapsLock)
/// - **Scancode set**: After 0xF0, the next byte selects set 1/2/3 or queries
#[derive(Debug, Clone)]
pub struct KbdInternalBuffer {
    pub(crate) buffer: [u8; BX_KBD_ELEMENTS],
    pub(crate) head: usize,
    pub(crate) num_elements: usize,
    /// Keyboard expects typematic rate/delay parameter (after 0xF3)
    pub(crate) expecting_typematic: bool,
    /// Keyboard expects LED state byte (after 0xED)
    pub(crate) expecting_led_write: bool,
    /// Typematic delay (0=250ms, 1=500ms, 2=750ms, 3=1000ms)
    pub(crate) delay: u8,
    /// Typematic repeat rate (0-31, maps to 30.0-2.0 characters per second)
    pub(crate) repeat_rate: u8,
    /// Current LED state (bit 0=ScrollLock, bit 1=NumLock, bit 2=CapsLock)
    pub(crate) led_status: u8,
    /// Scanning enabled — when false, keyboard does not send scancodes.
    /// Set by 0xF4 (enable), cleared by 0xF5 (disable) or reset.
    pub(crate) scanning_enabled: bool,
}

/// Mouse internal ring buffer (Bochs `bx_keyb_c::s.mouse_internal_buffer`).
///
/// Larger than the keyboard buffer (48 vs 16 entries) because mouse packets
/// are 3-4 bytes each (standard PS/2 = 3 bytes, IntelliMouse = 4 bytes with
/// scroll wheel), and movement can generate many packets.
#[derive(Debug, Clone)]
pub struct MouseInternalBuffer {
    pub(crate) buffer: [u8; BX_MOUSE_BUFF_SIZE],
    pub(crate) head: usize,
    pub(crate) num_elements: usize,
}

/// Mouse device state (Bochs `bx_keyb_c::s.mouse`).
///
/// ## PS/2 Mouse Packet Format (standard, 3 bytes)
///
/// ```text
/// Byte 1: YO XO YS XS 1 MB RB LB
///   YO/XO: Y/X overflow (movement exceeded 9-bit range)
///   YS/XS: Y/X sign bits (1=negative)
///   Bit 3:  Always 1
///   MB/RB/LB: Middle, Right, Left button states
///
/// Byte 2: X movement (8 bits, sign in byte 1 bit 4)
/// Byte 3: Y movement (8 bits, sign in byte 1 bit 5)
/// ```
///
/// ## IntelliMouse Extension (4 bytes, im_mode=true)
///
/// Byte 4 contains the scroll wheel Z movement (-8 to +7).
/// IntelliMouse mode is enabled by a magic sample rate sequence:
/// set rate 200, set rate 100, set rate 80. If the mouse type is
/// IMPS2, `im_mode` is set to true and Read Device Type returns 0x03.
#[derive(Debug, Clone)]
pub struct MouseState {
    /// Mouse type (BX_MOUSE_TYPE_PS2=2, BX_MOUSE_TYPE_IMPS2=3)
    pub(crate) mouse_type: u8,
    /// Sample rate in Hz (default 100). Set by 0xF3 command.
    pub(crate) sample_rate: u8,
    /// Resolution in counts per millimeter (1, 2, 4, or 8). Set by 0xE8.
    pub(crate) resolution_cpmm: u8,
    /// Scaling factor (1=1:1, 2=2:1). Set by 0xE6/0xE7 commands.
    pub(crate) scaling: u8,
    /// Current operating mode (RESET=10, STREAM=11, REMOTE=12, WRAP=13)
    pub(crate) mode: u8,
    /// Saved mode before entering wrap mode (restored by 0xEC Reset Wrap Mode)
    pub(crate) saved_mode: u8,
    /// Reporting enabled (stream mode only). Set by 0xF4, cleared by 0xF5.
    pub(crate) enable: bool,
    /// Current button state (bit 0=left, bit 1=right, bit 2=middle)
    pub(crate) button_status: u8,
    /// Accumulated X movement not yet reported in a packet
    pub(crate) delayed_dx: i16,
    /// Accumulated Y movement not yet reported in a packet
    pub(crate) delayed_dy: i16,
    /// Accumulated Z (scroll wheel) movement
    pub(crate) delayed_dz: i16,
    /// IntelliMouse detection state machine counter.
    /// Tracks progress through the magic sequence: 200 -> 100 -> 80 Hz.
    /// 0=idle, 1=saw 200, 2=saw 100, triggers on 80.
    pub(crate) im_request: u8,
    /// IntelliMouse wheel mode active. When true, packets are 4 bytes
    /// (includes scroll wheel) and device ID reports 0x03 instead of 0x00.
    pub(crate) im_mode: bool,
}

/// 8042 Keyboard Controller — full Bochs-compatible implementation.
///
/// This is the top-level PS/2 controller structure containing all sub-components:
/// the controller state machine, keyboard and mouse device state, internal buffers,
/// and the controller overflow queue.
///
/// ## Controller Queue (controller_q)
///
/// When `controller_enQ()` is called but the output buffer is already full
/// (outb=1), the byte is stored in the controller overflow queue (max 5 entries).
/// When the host reads port 0x60 and empties the output buffer, `periodic()`
/// will drain the overflow queue before pulling from the internal device buffers.
///
/// This queue is necessary because some command responses require multiple bytes
/// (e.g., keyboard Identify returns ACK + 0xAB + 0x41/0x83, or mouse reset
/// returns ACK + 0xAA + 0x00) and they must be delivered in order even if the
/// host hasn't read the previous byte yet.
#[derive(Debug)]
pub struct BxKeyboardC {
    /// Controller state machine and status register bits
    pub(crate) kbd_controller: KbdController,
    /// Keyboard device internal ring buffer (scancodes and command responses)
    pub(crate) kbd_internal_buffer: KbdInternalBuffer,
    /// Mouse device internal ring buffer (packets and command responses)
    pub(crate) mouse_internal_buffer: MouseInternalBuffer,
    /// Mouse device state (mode, resolution, buttons, accumulated movement)
    pub(crate) mouse: MouseState,
    /// Controller overflow queue — holds bytes that could not be placed in the
    /// output buffer because it was already full. Max 5 entries.
    pub(crate) controller_q: [u8; BX_KBD_CONTROLLER_QSIZE],
    /// Number of bytes currently in the controller overflow queue
    pub(crate) controller_q_size: usize,
    /// Source of bytes in controller_q (0=keyboard, 1=mouse).
    /// All entries in the queue must be from the same source.
    pub(crate) controller_q_source: u8,
    /// PC-system handle of the continuous 8042 serial-delay timer
    /// (Bochs keyboard.cc `timer_handle`).
    pub(crate) timer_handle: Option<usize>,
    /// A20 gate state. Controlled via output port (command 0xD1) bit 1 or
    /// dedicated commands 0xDD (disable) / 0xDF (enable).
    pub(crate) a20_enabled: bool,
    /// Flag set when A20 state changes, cleared by emulator after propagation
    /// to the memory subsystem.
    pub(crate) a20_change_pending: bool,
    /// Diagnostic: count of port 0x60 reads (keyboard data reads)
    pub(crate) diag_port60_read_count: u64,
    /// Diagnostic: last value returned from port 0x60
    pub(crate) diag_port60_last_value: u8,
    /// First self-test flag (Bochs static `kbd_initialized`).
    /// Prevents double-initialization.
    kbd_initialized: bool,
    /// Set 2→1 translation escape flag. When `scancodes_translate` is true and a
    /// 0xF0 prefix (set 2 break) is received via `send_scancode`, this flag is
    /// set to `true`. The next non-0xF0 byte is then translated AND ORed with
    /// 0x80 to produce the set 1 break code. Matches Bochs gen_scancode() logic
    /// (keyboard.cc).
    scancode_escaped: bool,
    /// System software reset requested via controller command 0xFE or output-port reset.
    /// Checked by emulator loop to trigger Bochs-compatible software reset.
    pub(crate) reset_requested: Option<crate::cpu::ResetReason>,
    /// Serial-delay periods this controller has been run for.
    ///
    /// Under `DeviceClock::Ticks` the 8042's timer is continuous, so this
    /// counts periods of guest time that actually elapsed — which is what a
    /// test asserting that a large advance of device time replayed every
    /// missed period reads, rather than asserting only that the clock moved.
    /// Under `DeviceClock::HostTime` the timer is a one-shot armed only when
    /// something is latched (divergence H6), and this counts the ticks that
    /// carried it — the guest-visible evidence that host input got in.
    ///
    /// Not `#[cfg(test)]`: a machine's driver lives in another crate, and a
    /// field compiled only into this crate's own test build is invisible to
    /// it. Surfaced through `Emulator::keyboard_serial_ticks`.
    pub(crate) serial_fires_seen: u64,
    #[cfg(feature = "qemu-state")]
    qemu_idle: Option<QemuIdleKeyboard>,
}

#[cfg(feature = "qemu-state")]
#[derive(Debug)]
struct QemuIdleKeyboard {
    keyboard: crate::qemu_state::Ps2KeyboardState,
    mouse: crate::qemu_state::Ps2MouseState,
    controller: crate::qemu_state::PckbdState,
    native_activity: bool,
}

impl Default for BxKeyboardC {
    fn default() -> Self {
        Self::new()
    }
}

impl BxKeyboardC {
    /// Create a new keyboard controller (matching Bochs keyboard.cc init())
    pub fn new() -> Self {
        Self {
            kbd_controller: KbdController {
                pare: false,
                tim: false,
                auxb: false,
                keyl: true,  // keyboard lock = locked initially
                c_d: true,   // last write was command
                sysf: false, // not set until self-test passes
                inpb: false,
                outb: false,
                kbd_clock_enabled: true,
                aux_clock_enabled: false,
                allow_irq1: true,
                allow_irq12: true,
                kbd_output_buffer: 0,
                aux_output_buffer: 0,
                last_comm: 0,
                expecting_port60h: 0,
                expecting_mouse_parameter: 0,
                last_mouse_command: 0,
                timer_pending: 0,
                irq1_requested: false,
                irq12_requested: false,
                scancodes_translate: true,
                expecting_scancodes_set: false,
                current_scancodes_set: 1, // mf2 (0-indexed: 0=set1, 1=set2, 2=set3)
                bat_in_progress: false,
                kbd_type: BX_KBD_MF_TYPE,
            },
            kbd_internal_buffer: KbdInternalBuffer {
                buffer: [0; BX_KBD_ELEMENTS],
                head: 0,
                num_elements: 0,
                expecting_typematic: false,
                expecting_led_write: false,
                delay: 1,          // 500 mS
                repeat_rate: 0x0B, // 10.9 chars/sec
                led_status: 0,
                scanning_enabled: true,
            },
            mouse_internal_buffer: MouseInternalBuffer {
                buffer: [0; BX_MOUSE_BUFF_SIZE],
                head: 0,
                num_elements: 0,
            },
            mouse: MouseState {
                mouse_type: BX_MOUSE_TYPE_PS2,
                sample_rate: 100,
                resolution_cpmm: 4,
                scaling: 1,
                mode: MOUSE_MODE_RESET,
                saved_mode: 0, // Bochs: zeroed by memset, not explicitly set in init()
                enable: false,
                button_status: 0,
                delayed_dx: 0,
                delayed_dy: 0,
                delayed_dz: 0,
                im_request: 0,
                im_mode: false,
            },
            controller_q: [0; BX_KBD_CONTROLLER_QSIZE],
            controller_q_size: 0,
            controller_q_source: 0,
            timer_handle: None,
            a20_enabled: true,
            a20_change_pending: false,
            diag_port60_read_count: 0,
            diag_port60_last_value: 0,
            kbd_initialized: false,
            scancode_escaped: false,
            reset_requested: None,
            serial_fires_seen: 0,
            #[cfg(feature = "qemu-state")]
            qemu_idle: None,
        }
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn restore_qemu_idle(
        &mut self,
        keyboard: &crate::qemu_state::Ps2KeyboardState,
        mouse: &crate::qemu_state::Ps2MouseState,
        controller: &crate::qemu_state::PckbdState,
    ) -> Result<(), crate::qemu_state::PcInputRestoreFault> {
        use crate::qemu_state::PcInputRestoreFault;

        if keyboard.common.count != 0
            || keyboard.common.write_cmd != -1
            || keyboard.command_reply_write_index.is_some()
            || keyboard.need_high_bit == Some(true)
            || !matches!(keyboard.scan_enabled, 0 | 1)
            || !matches!(keyboard.translate, 0 | 1)
            || !matches!(keyboard.scancode_set, 1..=3)
            || !matches!(keyboard.led_state.unwrap_or(0), 0..=7)
        {
            return Err(PcInputRestoreFault::KeyboardActive);
        }
        if mouse.common.count != 0
            || mouse.common.write_cmd != -1
            || mouse.status != 0
            || mouse.resolution > 3
            || mouse.wrap != 0
            || mouse.mouse_type != 0
            || mouse.detect_state != 0
            || (mouse.dx, mouse.dy, mouse.dz, mouse.buttons) != (0, 0, 0, 0)
        {
            return Err(PcInputRestoreFault::MouseActive);
        }
        let outport = controller.effective_output_port();
        if controller.write_cmd != 0
            || controller.pending != 0
            || controller.status & 0x63 != 0
            || controller
                .extended
                .is_some_and(|ext| ext.migration_flags != 0)
            || keyboard.translate != i32::from((controller.mode >> 6) & 1)
            || outport & !0x02 != 0xCD
        {
            return Err(PcInputRestoreFault::ControllerActive);
        }

        let mut restored = Self::new();
        restored.timer_handle = self.timer_handle;
        restored.kbd_controller.pare = controller.status & 0x80 != 0;
        restored.kbd_controller.keyl = controller.status & 0x10 != 0;
        restored.kbd_controller.c_d = controller.status & 0x08 != 0;
        restored.kbd_controller.sysf = controller.status & 0x04 != 0;
        restored.kbd_controller.kbd_clock_enabled = controller.mode & CCB_DISABLE_KBD == 0;
        restored.kbd_controller.aux_clock_enabled = controller.mode & CCB_DISABLE_AUX == 0;
        restored.kbd_controller.allow_irq1 = controller.mode & 0x01 != 0;
        restored.kbd_controller.allow_irq12 = controller.mode & 0x02 != 0;
        restored.kbd_controller.scancodes_translate = keyboard.translate != 0;
        restored.kbd_controller.current_scancodes_set = (keyboard.scancode_set - 1) as u8;
        restored.kbd_controller.kbd_output_buffer =
            controller.extended.map_or(0, |ext| ext.output_data);
        restored.kbd_internal_buffer.scanning_enabled = keyboard.scan_enabled != 0;
        restored.kbd_internal_buffer.led_status = keyboard.led_state.unwrap_or(0) as u8;
        restored.mouse.mode = MOUSE_MODE_STREAM;
        restored.mouse.sample_rate = mouse.sample_rate;
        restored.mouse.resolution_cpmm = 1 << mouse.resolution;
        restored.a20_enabled = outport & 0x02 != 0;
        restored.qemu_idle = Some(QemuIdleKeyboard {
            keyboard: keyboard.clone(),
            mouse: mouse.clone(),
            controller: *controller,
            native_activity: false,
        });
        *self = restored;
        Ok(())
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn capture_qemu_idle(
        &self,
    ) -> Result<
        (
            &crate::qemu_state::Ps2KeyboardState,
            &crate::qemu_state::Ps2MouseState,
            &crate::qemu_state::PckbdState,
        ),
        crate::qemu_state::PcInputRestoreFault,
    > {
        use crate::qemu_state::PcInputRestoreFault;

        let Some(idle) = &self.qemu_idle else {
            return Err(PcInputRestoreFault::InactiveProfile);
        };
        if idle.native_activity {
            return Err(PcInputRestoreFault::NativeInputActivity);
        }
        Ok((&idle.keyboard, &idle.mouse, &idle.controller))
    }

    #[cfg(feature = "qemu-state")]
    fn note_qemu_profile_activity(&mut self) {
        if let Some(idle) = &mut self.qemu_idle {
            idle.native_activity = true;
        }
    }

    /// Initialize the keyboard controller
    pub fn init(&mut self) {
        tracing::debug!("Keyboard: Initializing 8042 PS/2 Controller");
        self.resetinternals(true);
    }

    /// Reset the keyboard controller (matches Bochs keyboard.cc reset())
    pub fn reset(&mut self) {
        #[cfg(feature = "qemu-state")]
        self.note_qemu_profile_activity();
        self.kbd_internal_buffer.led_status = 0;
    }

    /// Flush internal buffer and reset keyboard settings (keyboard.cc)
    fn resetinternals(&mut self, powerup: bool) {
        self.kbd_internal_buffer.num_elements = 0;
        self.kbd_internal_buffer.buffer = [0; BX_KBD_ELEMENTS];
        self.kbd_internal_buffer.head = 0;
        self.kbd_internal_buffer.expecting_typematic = false;

        // Default scancode set is mf2 (translation controlled by 8042)
        self.kbd_controller.expecting_scancodes_set = false;
        self.kbd_controller.current_scancodes_set = 1;
        self.scancode_escaped = false;

        if powerup {
            self.kbd_internal_buffer.expecting_led_write = false;
            self.kbd_internal_buffer.delay = 1; // 500 mS
            self.kbd_internal_buffer.repeat_rate = 0x0B; // 10.9 chars/sec
        }
    }

    // =========================================================================
    // Port read handler (Bochs `bx_keyb_c::read`, keyboard.cc)
    // =========================================================================

    /// Read from keyboard controller I/O port.
    ///
    /// - **Port 0x60**: Returns data from the output buffer (keyboard or mouse byte
    ///   depending on AUXB flag). Clears OBF. If the controller overflow queue has
    ///   pending bytes, drains one into the output buffer immediately.
    /// - **Port 0x64**: Status register (assembled from boolean flags each read).
    ///   TIM bit is cleared on each read.
    ///
    /// Port 0x61 (System Control B) is handled by the PIT (Bochs pit.cc).
    pub fn read(&mut self, port: IoPort, _io_len: u8) -> u32 {
        match port {
            KBD_DATA_PORT => self.read_port_60(),
            KBD_STATUS_PORT => self.read_port_64(),
            _ => {
                tracing::warn!("Keyboard: Unknown read port {:#06x}", port);
                0xFF
            }
        }
    }

    /// Consume port 0x60 while preserving the pre-consumption OBF/AUX state
    /// so the DeviceManager can lower the corresponding PIC input immediately.
    pub(crate) fn read_data_port_for_device_manager(&mut self) -> KeyboardPort60Read {
        let consumed = self.kbd_controller.outb;
        let irq_to_lower = consumed.then_some(if self.kbd_controller.auxb { 12 } else { 1 });
        let value = self.read_port_60();
        KeyboardPort60Read {
            value,
            consumed,
            irq_to_lower,
        }
    }

    /// Port 0x60 read — keyboard.cc
    fn read_port_60(&mut self) -> u32 {
        self.diag_port60_read_count += 1;
        #[cfg(feature = "qemu-state")]
        if self.kbd_controller.outb {
            if let Some(outport) = self
                .qemu_idle
                .as_mut()
                .and_then(|idle| idle.controller.output_port.as_mut())
            {
                *outport &= !OUT_PORT_BUFFER_FLAGS;
            }
        }
        if self.kbd_controller.outb && self.kbd_controller.auxb {
            // Mouse byte available
            let val = self.kbd_controller.aux_output_buffer;
            self.kbd_controller.aux_output_buffer = 0;
            self.kbd_controller.outb = false;
            self.kbd_controller.auxb = false;
            self.kbd_controller.irq12_requested = false;

            if self.controller_q_size > 0 {
                self.kbd_controller.aux_output_buffer = self.controller_q[0];
                self.kbd_controller.outb = true;
                self.kbd_controller.auxb = true;
                if self.kbd_controller.allow_irq12 {
                    self.kbd_controller.irq12_requested = true;
                }
                for i in 0..self.controller_q_size - 1 {
                    self.controller_q[i] = self.controller_q[i + 1];
                }
                self.controller_q_size -= 1;
            }

            self.activate_timer();
            tracing::trace!("Keyboard: Read port 0x60 [mouse] = {:#04x}", val);
            val as u32
        } else if self.kbd_controller.outb {
            // Keyboard byte available
            let val = self.kbd_controller.kbd_output_buffer;
            self.kbd_controller.outb = false;
            self.kbd_controller.auxb = false;
            self.kbd_controller.irq1_requested = false;
            self.kbd_controller.bat_in_progress = false;

            if self.controller_q_size > 0 {
                // Drain controller_Q — matching Bochs line 325-338
                self.kbd_controller.aux_output_buffer = self.controller_q[0];
                self.kbd_controller.outb = true;
                self.kbd_controller.auxb = true;
                if self.kbd_controller.allow_irq1 {
                    self.kbd_controller.irq1_requested = true;
                }
                for i in 0..self.controller_q_size - 1 {
                    self.controller_q[i] = self.controller_q[i + 1];
                }
                self.controller_q_size -= 1;
            }

            self.activate_timer();
            self.diag_port60_last_value = val;
            tracing::trace!("Keyboard: Read port 0x60 [kbd] = {:#04x}", val);
            val as u32
        } else {
            // Nothing ready — return last value
            let val = self.kbd_controller.kbd_output_buffer;
            self.diag_port60_last_value = val;
            tracing::trace!("Keyboard: Read port 0x60 (outb empty) = {:#04x}", val);
            val as u32
        }
    }

    /// Port 0x64 read — assemble status byte from individual booleans (keyboard.cc)
    fn read_port_64(&mut self) -> u32 {
        let val = ((self.kbd_controller.pare as u8) << 7)
            | ((self.kbd_controller.tim as u8) << 6)
            | ((self.kbd_controller.auxb as u8) << 5)
            | ((self.kbd_controller.keyl as u8) << 4)
            | ((self.kbd_controller.c_d as u8) << 3)
            | ((self.kbd_controller.sysf as u8) << 2)
            | ((self.kbd_controller.inpb as u8) << 1)
            | (self.kbd_controller.outb as u8);
        self.kbd_controller.tim = false; // cleared on each status read
        val as u32
    }

    // =========================================================================
    // Port write handler (Bochs `bx_keyb_c::write`, keyboard.cc)
    // =========================================================================

    /// Write to keyboard controller I/O port.
    ///
    /// - **Port 0x60 (Data)**: Context-dependent behavior:
    ///   - If `expecting_port60h` is set (from a prior controller command):
    ///     the byte is interpreted as a parameter for that command (CCB write,
    ///     output port write, write-to-mouse, etc.)
    ///   - Otherwise: the byte is forwarded to the keyboard device via
    ///     `kbd_ctrl_to_kbd()` for processing as a keyboard command
    ///
    /// - **Port 0x64 (Command)**: Dispatches controller commands. Sets `c_d=1`
    ///   to indicate a command was written. Some commands set `expecting_port60h`
    ///   to capture the next port 0x60 write as a parameter.
    ///
    /// Port 0x61 (System Control B) is handled by the PIT (Bochs pit.cc).
    pub fn write(&mut self, port: IoPort, value: u32, _io_len: u8) {
        let value_u8 = value as u8;
        match port {
            KBD_DATA_PORT => self.write_port_60(value_u8),
            KBD_COMMAND_PORT => self.write_port_64(value_u8),
            _ => {
                tracing::warn!(
                    "Keyboard: Unknown write port {:#06x} value={:#04x}",
                    port,
                    value_u8
                );
            }
        }
    }

    /// Port 0x60 write — keyboard.cc
    fn write_port_60(&mut self, value: u8) {
        #[cfg(feature = "qemu-state")]
        self.note_qemu_profile_activity();
        tracing::trace!("Keyboard: Write port 0x60 = {:#04x}", value);

        if self.kbd_controller.expecting_port60h != 0 {
            // Bochs keyboard.cc — warn if input buffer still full
            if self.kbd_controller.inpb {
                tracing::warn!("Keyboard: port 0x60 write while inpb set");
            }
            self.kbd_controller.expecting_port60h = 0;
            // data byte written to port 60h
            self.kbd_controller.c_d = false;

            match self.kbd_controller.last_comm {
                CTRL_CMD_WRITE_CCB => {
                    // Write command byte (CCB) — keyboard.cc
                    #[cfg(feature = "qemu-state")]
                    if let Some(idle) = &mut self.qemu_idle {
                        idle.controller.mode = value;
                    }
                    let scan_convert = (value >> 6) & 0x01 != 0;
                    let disable_aux = (value >> 5) & 0x01 != 0;
                    let disable_keyboard = (value >> 4) & 0x01 != 0;
                    self.kbd_controller.sysf = (value >> 2) & 0x01 != 0;
                    self.kbd_controller.allow_irq1 = value & 0x01 != 0;
                    self.kbd_controller.allow_irq12 = (value >> 1) & 0x01 != 0;
                    self.set_kbd_clock_enable(!disable_keyboard);
                    self.set_aux_clock_enable(!disable_aux);
                    if self.kbd_controller.allow_irq12 && self.kbd_controller.auxb {
                        self.kbd_controller.irq12_requested = true;
                    } else if self.kbd_controller.allow_irq1 && self.kbd_controller.outb {
                        self.kbd_controller.irq1_requested = true;
                    }
                    self.kbd_controller.scancodes_translate = scan_convert;
                    tracing::trace!(
                        "Keyboard: CCB written: irq1={}, irq12={}, xlat={}, sysf={}, kbd_clk={}, aux_clk={}",
                        self.kbd_controller.allow_irq1,
                        self.kbd_controller.allow_irq12,
                        scan_convert,
                        self.kbd_controller.sysf,
                        self.kbd_controller.kbd_clock_enabled,
                        self.kbd_controller.aux_clock_enabled
                    );
                }
                CTRL_CMD_WRITE_KBD_MODE => {
                    // Write keyboard controller mode
                    tracing::trace!("Keyboard: Write controller mode {:#04x}", value);
                }
                CTRL_CMD_WRITE_OUTPUT_PORT => {
                    // Bochs keyboard.cc applies the requested bit directly to
                    // the machine gate. Queue every desired value so this
                    // controller's stale mirror cannot suppress a transition
                    // made by port 92h.
                    tracing::trace!("Keyboard: Write output port {:#04x}", value);
                    self.request_a20(value & OUT_PORT_A20_GATE != 0);
                    #[cfg(feature = "qemu-state")]
                    if let Some(idle) = &mut self.qemu_idle {
                        idle.controller.output_port = Some(value);
                    }
                    tracing::trace!("Keyboard: A20 gate = {} via output port", self.a20_enabled);
                    if (value & OUT_PORT_CPU_RESET) == 0 {
                        self.reset_requested = Some(crate::cpu::ResetReason::Software);
                    }
                }
                CTRL_CMD_WRITE_TO_MOUSE => {
                    // Write to mouse — keyboard.cc
                    self.kbd_ctrl_to_mouse(value);
                    #[cfg(feature = "qemu-state")]
                    if self.qemu_idle.is_some() {
                        self.set_aux_clock_enable(true);
                    }
                }
                CTRL_CMD_WRITE_MOUSE_OUTBUF => {
                    // Write mouse output buffer — keyboard.cc
                    self.controller_enq(value, 1);
                }
                CTRL_CMD_WRITE_KBD_OUTBUF => {
                    // Write keyboard output buffer — keyboard.cc
                    self.controller_enq(value, 0);
                }
                _ => {
                    tracing::warn!(
                        "Keyboard: Unsupported port 0x60 write (last_comm={:#04x}): {:#04x}",
                        self.kbd_controller.last_comm,
                        value
                    );
                }
            }
        } else {
            // Data byte to keyboard — keyboard.cc
            self.kbd_controller.c_d = false;
            self.kbd_controller.expecting_port60h = 0;
            if !self.kbd_controller.kbd_clock_enabled {
                self.set_kbd_clock_enable(true);
            }
            self.kbd_ctrl_to_kbd(value);
        }
    }

    /// Port 0x64 write — keyboard.cc
    fn write_port_64(&mut self, value: u8) {
        #[cfg(feature = "qemu-state")]
        self.note_qemu_profile_activity();
        tracing::trace!("Keyboard: Write command 0x64 = {:#04x}", value);

        // Command byte written to port 64h
        self.kbd_controller.c_d = true;
        self.kbd_controller.last_comm = value;
        // Most commands do NOT expect port60h write next
        self.kbd_controller.expecting_port60h = 0;

        match value {
            CTRL_CMD_GET_CCB => {
                // Get keyboard command byte (CCB) — keyboard.cc
                if self.kbd_controller.outb {
                    tracing::warn!("Keyboard: OUTB set for GET_CCB cmd");
                    return;
                }
                let command_byte = (((self.kbd_controller.scancodes_translate as u8) << 6)
                    | ((!self.kbd_controller.aux_clock_enabled as u8) << 5)
                    | ((!self.kbd_controller.kbd_clock_enabled as u8) << 4))
                    | ((self.kbd_controller.sysf as u8) << 2)
                    | ((self.kbd_controller.allow_irq12 as u8) << 1)
                    | (self.kbd_controller.allow_irq1 as u8);
                // QEMU stores the CCB separately from the self-test status.
                #[cfg(feature = "qemu-state")]
                let command_byte = self
                    .qemu_idle
                    .as_ref()
                    .map_or(command_byte, |idle| idle.controller.mode);
                self.controller_enq(command_byte, 0);
            }
            CTRL_CMD_WRITE_CCB => {
                // Write command byte — next byte to port 60h
                self.kbd_controller.expecting_port60h = 1;
            }
            CTRL_CMD_BIOS_NAME | CTRL_CMD_BIOS_VERSION => {
                // BIOS name / version — not supported
            }
            CTRL_CMD_DISABLE_AUX => {
                // Disable aux device — keyboard.cc
                self.set_aux_clock_enable(false);
                tracing::trace!("Keyboard: Aux device disabled");
            }
            CTRL_CMD_ENABLE_AUX => {
                // Enable aux device — keyboard.cc
                self.set_aux_clock_enable(true);
                tracing::trace!("Keyboard: Aux device enabled");
            }
            CTRL_CMD_TEST_MOUSE_PORT => {
                // Test mouse port — keyboard.cc
                if self.kbd_controller.outb {
                    tracing::warn!("Keyboard: OUTB set for TEST_MOUSE_PORT cmd");
                    return;
                }
                self.controller_enq(KBD_RESP_TEST_OK, 0);
            }
            CTRL_CMD_SELF_TEST => {
                // Motherboard controller self test — keyboard.cc
                if !self.kbd_initialized {
                    self.controller_q_size = 0;
                    self.kbd_controller.outb = false;
                    self.kbd_initialized = true;
                }
                if self.kbd_controller.outb {
                    tracing::warn!("Keyboard: OUTB set for SELF_TEST cmd");
                    return;
                }
                self.kbd_controller.sysf = true; // self test complete
                self.controller_enq(KBD_RESP_SELF_TEST_OK, 0);
                tracing::trace!("Keyboard: Self-test passed");
            }
            CTRL_CMD_INTERFACE_TEST => {
                // Interface test — keyboard.cc
                if self.kbd_controller.outb {
                    tracing::warn!("Keyboard: OUTB set for INTERFACE_TEST cmd");
                    return;
                }
                self.controller_enq(KBD_RESP_TEST_OK, 0);
            }
            CTRL_CMD_DISABLE_KBD => {
                // Disable keyboard — keyboard.cc
                self.set_kbd_clock_enable(false);
                tracing::trace!("Keyboard: Keyboard disabled");
            }
            CTRL_CMD_ENABLE_KBD => {
                // Enable keyboard — keyboard.cc
                self.set_kbd_clock_enable(true);
                tracing::trace!("Keyboard: Keyboard enabled");
            }
            CTRL_CMD_GET_VERSION => {
                // Get controller version — not supported
            }
            CTRL_CMD_READ_INPUT_PORT => {
                // Read input port — keyboard.cc
                if self.kbd_controller.outb {
                    tracing::warn!("Keyboard: OUTB set for READ_INPUT_PORT cmd");
                    return;
                }
                self.controller_enq(0x80, 0); // keyboard not inhibited
            }
            CTRL_CMD_READ_KBD_MODE => {
                // Read keyboard controller mode
                self.controller_enq(0x01, 0); // PS/2 (MCA) interface
            }
            CTRL_CMD_WRITE_KBD_MODE => {
                // Write keyboard controller mode
                self.kbd_controller.expecting_port60h = 1;
            }
            CTRL_CMD_READ_OUTPUT_PORT => {
                // Read output port — keyboard.cc
                if self.kbd_controller.outb {
                    tracing::warn!("Keyboard: OUTB set for READ_OUTPUT_PORT cmd");
                    return;
                }
                let output_port_val = ((self.kbd_controller.irq12_requested as u8) << 5)
                    | ((self.kbd_controller.irq1_requested as u8) << 4)
                    | ((self.a20_enabled as u8) << 1)
                    | OUT_PORT_CPU_RESET;
                #[cfg(feature = "qemu-state")]
                let output_port_val = self.qemu_idle.as_ref().map_or(output_port_val, |idle| {
                    idle.controller.effective_output_port()
                });
                self.controller_enq(output_port_val, 0);
            }
            CTRL_CMD_WRITE_OUTPUT_PORT => {
                // Write output port — next byte to port 60h
                self.kbd_controller.expecting_port60h = 1;
            }
            CTRL_CMD_WRITE_KBD_OUTBUF => {
                // Write keyboard output buffer — keyboard.cc
                self.kbd_controller.expecting_port60h = 1;
            }
            CTRL_CMD_WRITE_MOUSE_OUTBUF => {
                // Write mouse output buffer — keyboard.cc
                self.kbd_controller.expecting_port60h = 1;
            }
            CTRL_CMD_WRITE_TO_MOUSE => {
                // Write to mouse — keyboard.cc
                self.kbd_controller.expecting_port60h = 1;
            }
            CTRL_CMD_DISABLE_A20 => {
                // Disable A20 Address Line — keyboard.cc
                self.request_a20(false);
                tracing::trace!("Keyboard: A20 disabled via 0xDD");
            }
            CTRL_CMD_ENABLE_A20 => {
                // Enable A20 Address Line — keyboard.cc
                self.request_a20(true);
                tracing::trace!("Keyboard: A20 enabled via 0xDF");
            }
            CTRL_CMD_SYSTEM_RESET => {
                // System reset — keyboard.cc
                tracing::warn!("Keyboard: System reset via 0xFE");
                self.reset_requested = Some(crate::cpu::ResetReason::Software);
            }
            _ => {
                if value == 0xFF || (0xF0..=0xFD).contains(&value) {
                    // Useless pulse output bit commands
                } else {
                    tracing::warn!("Keyboard: Unknown command {:#04x}", value);
                }
            }
        }
    }

    // =========================================================================
    // Controller queue and buffer management
    // =========================================================================

    /// Queue data from controller to output buffer (Bochs `controller_enQ`, keyboard.cc).
    ///
    /// `source`: 0 = keyboard, 1 = mouse.
    ///
    /// If the output buffer is already full (`outb == true`), the data byte is
    /// pushed into the controller overflow queue (`controller_q`, max 5 entries).
    /// If the overflow queue is also full, this panics (matching Bochs behavior).
    ///
    /// If the output buffer is empty, the data goes directly into either
    /// `kbd_output_buffer` (source=0) or `aux_output_buffer` (source=1), and
    /// `outb` is set to true. The appropriate IRQ flag is set if enabled:
    /// - source=0, allow_irq1=true: sets irq1_requested
    /// - source=1, allow_irq12=true: sets irq12_requested
    ///
    /// The `auxb` flag is set to match `source` so the host knows which buffer
    /// to read on the next port 0x60 read. `inpb` is cleared since the
    /// controller is no longer busy processing input.
    fn controller_enq(&mut self, data: u8, source: u8) {
        tracing::trace!("Keyboard: controller_enQ({:#04x}) source={}", data, source);

        if self.kbd_controller.outb {
            // Output buffer full — queue for later
            if self.controller_q_size >= BX_KBD_CONTROLLER_QSIZE {
                tracing::error!("Keyboard: controller_Q full!");
                return;
            }
            self.controller_q[self.controller_q_size] = data;
            self.controller_q_size += 1;
            self.controller_q_source = source;
            return;
        }

        // Q is empty, put directly in output buffer
        if source == 0 {
            // Keyboard
            self.kbd_controller.kbd_output_buffer = data;
            self.kbd_controller.outb = true;
            self.kbd_controller.auxb = false;
            self.kbd_controller.inpb = false;
            if self.kbd_controller.allow_irq1 {
                self.kbd_controller.irq1_requested = true;
            }
        } else {
            // Mouse
            self.kbd_controller.aux_output_buffer = data;
            self.kbd_controller.outb = true;
            self.kbd_controller.auxb = true;
            self.kbd_controller.inpb = false;
            if self.kbd_controller.allow_irq12 {
                self.kbd_controller.irq12_requested = true;
            }
        }
    }

    /// Immediate enqueue to keyboard output buffer (keyboard.cc)
    ///
    /// Bypasses internal buffer — used for LED-write ACK (0xFA).
    fn kbd_enq_imm(&mut self, val: u8) {
        // Bochs keyboard.cc — check buffer capacity before writing
        if self.kbd_internal_buffer.num_elements >= BX_KBD_ELEMENTS {
            tracing::warn!("Keyboard: kbd_enq_imm buffer full, ignoring {:#04x}", val);
            return;
        }
        self.kbd_controller.kbd_output_buffer = val;
        self.kbd_controller.outb = true;
        if self.kbd_controller.allow_irq1 {
            self.kbd_controller.irq1_requested = true;
        }
    }

    /// How many bytes wait in the internal keyboard ring — Bochs keyboard.cc
    /// `get_elements`, which the host's paced text reads before each
    /// character (devices.cc `service_paste_buf`).
    pub fn get_elements(&self) -> usize {
        self.kbd_internal_buffer.num_elements
    }

    /// Queue a scancode in the internal keyboard ring — Bochs keyboard.cc.
    /// Returns whether it fit; a full ring drops the byte, as upstream does.
    ///
    /// The byte is NOT immediately visible in the output buffer. It must be
    /// transferred by `periodic()` (called from the device tick path).
    ///
    /// Reporting rather than logging is what lets the two kinds of caller
    /// differ. A device replying to its own command cannot un-generate the
    /// reply, so it can only note the loss and carry on — Bochs's behaviour.
    /// A host injecting keystrokes CAN act: it stops and retries, which is the
    /// difference between backpressure and silently feeding a guest a
    /// truncated key.
    #[must_use]
    fn kbd_enq(&mut self, scancode: u8) -> bool {
        if self.kbd_internal_buffer.num_elements >= BX_KBD_ELEMENTS {
            return false;
        }

        #[cfg(feature = "qemu-state")]
        self.note_qemu_profile_activity();
        let tail = (self.kbd_internal_buffer.head + self.kbd_internal_buffer.num_elements)
            % BX_KBD_ELEMENTS;
        self.kbd_internal_buffer.buffer[tail] = scancode;
        self.kbd_internal_buffer.num_elements += 1;

        if !self.kbd_controller.outb && self.kbd_controller.kbd_clock_enabled {
            self.activate_timer();
        }
        true
    }

    /// Queue a byte the keyboard itself produced — an ACK, a command reply, a
    /// typematic repeat. Bochs logs a full ring and continues, because a device
    /// cannot refuse to have generated its own reply; that is the entire
    /// reaction available here, and naming it once keeps it off the 20-odd
    /// call sites that would otherwise each have to ignore a result.
    fn kbd_enq_reply(&mut self, byte: u8) {
        if !self.kbd_enq(byte) {
            tracing::warn!("Keyboard: internal buffer full, dropping reply {byte:#04x}");
        }
    }

    /// Queue byte in internal mouse ring buffer (keyboard.cc)
    fn mouse_enq(&mut self, data: u8) {
        if self.mouse_internal_buffer.num_elements >= BX_MOUSE_BUFF_SIZE {
            tracing::warn!("Keyboard: Mouse buffer full, ignoring {:#04x}", data);
            return;
        }

        let tail = (self.mouse_internal_buffer.head + self.mouse_internal_buffer.num_elements)
            % BX_MOUSE_BUFF_SIZE;
        self.mouse_internal_buffer.buffer[tail] = data;
        self.mouse_internal_buffer.num_elements += 1;

        if !self.kbd_controller.outb && self.kbd_controller.aux_clock_enabled {
            self.activate_timer();
        }
    }

    /// Enqueue a full PS/2 mouse packet (3 bytes, or 4 in IntelliMouse mode).
    /// Returns false when the internal buffer lacks room for the whole packet.
    /// Bochs keyboard.cc mouse_enQ_packet.
    fn mouse_enq_packet(&mut self, b1: u8, b2: u8, b3: u8, b4: u8) -> bool {
        let bytes: usize = if self.mouse.im_mode { 4 } else { 3 };

        if self.mouse_internal_buffer.num_elements + bytes >= BX_MOUSE_BUFF_SIZE {
            return false; // buffer doesn't have the space
        }

        self.mouse_enq(b1);
        self.mouse_enq(b2);
        self.mouse_enq(b3);
        if self.mouse.im_mode {
            self.mouse_enq(b4);
        }

        true
    }

    /// Build and enqueue a PS/2 movement packet from the accumulated deltas.
    /// Bochs keyboard.cc create_mouse_packet.
    ///
    /// Returns whether a packet reached the guest. `false` also covers the two
    /// cases where there was nothing to send — a packet already pending, or no
    /// movement to report — because from a caller's point of view those are the
    /// same fact: the guest did not receive a packet from this call.
    ///
    /// Unlike the keyboard, this cannot half-deliver: `mouse_enq_packet` checks
    /// room for the whole 3- or 4-byte packet before writing any of it, exactly
    /// as Bochs's `mouse_enQ_packet` does, so a full ring drops the packet
    /// entire rather than leaving the guest a torn one.
    #[must_use]
    fn create_mouse_packet(&mut self, force_enq: bool) -> bool {
        if self.mouse_internal_buffer.num_elements != 0 && !force_enq {
            return false;
        }

        let mut delta_x = self.mouse.delayed_dx;
        let mut delta_y = self.mouse.delayed_dy;
        let button_state = self.mouse.button_status | 0x08;

        if !force_enq && delta_x == 0 && delta_y == 0 {
            return false;
        }

        if delta_x > 254 {
            delta_x = 254;
        }
        if delta_x < -254 {
            delta_x = -254;
        }
        if delta_y > 254 {
            delta_y = 254;
        }
        if delta_y < -254 {
            delta_y = -254;
        }

        let mut b1 = (button_state & 0x0F) | 0x08; // bit3 always set
        let b2;
        let b3;

        if (0..=255).contains(&delta_x) {
            b2 = delta_x as u8;
            self.mouse.delayed_dx = self.mouse.delayed_dx.wrapping_sub(delta_x);
        } else if delta_x > 255 {
            b2 = 0xFF;
            self.mouse.delayed_dx = self.mouse.delayed_dx.wrapping_sub(255);
        } else if delta_x >= -256 {
            b2 = delta_x as u8;
            b1 |= 0x10;
            self.mouse.delayed_dx = self.mouse.delayed_dx.wrapping_sub(delta_x);
        } else {
            b2 = 0x00;
            b1 |= 0x10;
            self.mouse.delayed_dx = self.mouse.delayed_dx.wrapping_add(256);
        }

        if (0..=255).contains(&delta_y) {
            b3 = delta_y as u8;
            self.mouse.delayed_dy = self.mouse.delayed_dy.wrapping_sub(delta_y);
        } else if delta_y > 255 {
            b3 = 0xFF;
            self.mouse.delayed_dy = self.mouse.delayed_dy.wrapping_sub(255);
        } else if delta_y >= -256 {
            b3 = delta_y as u8;
            b1 |= 0x20;
            self.mouse.delayed_dy = self.mouse.delayed_dy.wrapping_sub(delta_y);
        } else {
            b3 = 0x00;
            b1 |= 0x20;
            self.mouse.delayed_dy = self.mouse.delayed_dy.wrapping_add(256);
        }

        let b4 = self.mouse.delayed_dz.wrapping_neg() as u8;

        self.mouse_enq_packet(b1, b2, b3, b4)
    }

    /// Flush residual delayed motion during the device's own periodic tick —
    /// Bochs keyboard.cc `periodic()` calls `create_mouse_packet` here so
    /// clamped or deferred motion does not stick until the next host event.
    ///
    /// The one place the packet verdict is deliberately not propagated, and the
    /// reason is that it carries nothing a tick could act on: `false` is
    /// ordinarily just "no motion pending", and when it does mean a full ring
    /// the deltas stay accumulated and the next tick retries. A host-driven
    /// update is the opposite case, and reports.
    fn flush_delayed_mouse_motion(&mut self) {
        let _flushed_or_nothing_pending = self.create_mouse_packet(false);
    }

    /// Flush any pending movement and clear accumulated deltas when the host
    /// toggles PS/2 mouse capture. Bochs keyboard.cc mouse_enabled_changed.
    pub(crate) fn mouse_enabled_changed(&mut self, enabled: bool) {
        if (self.mouse.delayed_dx != 0 || self.mouse.delayed_dy != 0 || self.mouse.delayed_dz != 0)
            && !self.create_mouse_packet(true)
        {
            // The deltas are cleared below regardless, so a refused flush loses
            // that movement outright. Nothing else can be done — the host has
            // already changed capture state — but it is worth saying.
            tracing::debug!("PS/2 mouse ring full on capture change; pending movement discarded");
        }
        self.mouse.delayed_dx = 0;
        self.mouse.delayed_dy = 0;
        self.mouse.delayed_dz = 0;
        tracing::debug!(
            "PS/2 mouse {}",
            if enabled { "enabled" } else { "disabled" }
        );
    }

    /// Host mouse movement / button update. Accumulates relative deltas and
    /// enqueues PS/2 packets as needed. Bochs keyboard.cc mouse_motion (relative
    /// path only; absolute-position tablets are not modeled here).
    /// Returns whether this update reached the guest as a packet.
    ///
    /// `false` covers three different situations that are one fact to a caller:
    /// the guest put the mouse in remote mode or disabled reporting (it is
    /// polling, not listening), nothing actually changed, or its 16-byte ring
    /// was full. Only the last is backpressure, and a host cannot usefully tell
    /// them apart — in all three the movement did not arrive.
    ///
    /// Motion lost this way is largely self-correcting: PS/2 deltas are
    /// relative and accumulate in `delayed_dx`/`dy`, so a refused packet folds
    /// into the next one. A refused BUTTON edge does not, which is why this
    /// reports at all.
    pub(crate) fn mouse_motion(
        &mut self,
        mut delta_x: i32,
        mut delta_y: i32,
        mut delta_z: i32,
        mut button_state: u8,
    ) -> bool {
        let mut force_enq = false;

        // Don't generate interrupts if we are in remote mode.
        if self.mouse.mode == MOUSE_MODE_REMOTE {
            return false;
        }
        // Note: `enable` only applies in stream mode.
        if !self.mouse.enable {
            return false;
        }

        // Scale down the motion.
        if delta_x < -1 || delta_x > 1 {
            delta_x /= 2;
        }
        if delta_y < -1 || delta_y > 1 {
            delta_y /= 2;
        }

        if !self.mouse.im_mode {
            delta_z = 0;
            button_state &= !0x04;
        }

        if delta_x == 0
            && delta_y == 0
            && delta_z == 0
            && self.mouse.button_status == (button_state & 0x7)
        {
            return false; // useless call, nothing changed
        }

        if self.mouse.button_status != (button_state & 0x7) || delta_z != 0 {
            force_enq = true;
        }

        self.mouse.button_status = button_state & 0x7;

        if delta_x > 255 {
            delta_x = 255;
        }
        if delta_y > 255 {
            delta_y = 255;
        }
        if delta_x < -256 {
            delta_x = -256;
        }
        if delta_y < -256 {
            delta_y = -256;
        }

        self.mouse.delayed_dx = self.mouse.delayed_dx.wrapping_add(delta_x as i16);
        self.mouse.delayed_dy = self.mouse.delayed_dy.wrapping_add(delta_y as i16);
        self.mouse.delayed_dz = delta_z as i16;

        if self.mouse.delayed_dx > 255
            || self.mouse.delayed_dx < -256
            || self.mouse.delayed_dy > 255
            || self.mouse.delayed_dy < -256
        {
            force_enq = true;
        }

        self.create_mouse_packet(force_enq)
    }

    /// Set timer_pending flag (keyboard.cc)
    fn activate_timer(&mut self) {
        // Bochs keyboard.cc activate_timer(): latch one pending count for the
        // continuous serial-delay timer to consume on its next fire.
        if self.kbd_controller.timer_pending == 0 {
            self.kbd_controller.timer_pending = 1;
        }
    }

    /// Store the scheduler's single keyboard owner timer handle.
    pub(crate) fn set_timer_handle(&mut self, handle: usize) {
        self.timer_handle = Some(handle);
    }

    /// Return the scheduler's keyboard owner timer handle, if registered.
    pub(crate) fn timer_handle(&self) -> Option<usize> {
        self.timer_handle
    }

    /// Whether the 8042 has anything for a serial-delay tick to carry.
    ///
    /// Under `DeviceClock::Ticks` this is never asked: the timer is CONTINUOUS
    /// there, exactly as Bochs `keyboard.cc init()` arms it, and fires whether
    /// or not there is anything to do. A machine on host time cannot afford
    /// that — a continuous 150 µs timer is a device deadline every 150 µs, and
    /// a device thread that wakes for it never sleeps — so it arms a ONE-SHOT
    /// instead, and this is the question that decides when (divergence H6).
    ///
    /// All three sources, because all three are what a tick would carry:
    /// `timer_pending` is a delay some path asked for, and the two IRQ flags
    /// are a byte latched for the guest that only a tick delivers.
    pub(crate) fn needs_serial_tick(&self) -> bool {
        self.kbd_controller.timer_pending != 0
            || self.kbd_controller.irq1_requested
            || self.kbd_controller.irq12_requested
    }

    /// One continuous serial-delay tick — Bochs keyboard.cc timer_handler:
    /// `periodic(1)`, returning the IRQ mask (bit 0 = IRQ1, bit 1 = IRQ12)
    /// for the caller to raise. The 8042 timer never stops, so latched
    /// `irqN_requested` flags (CCB rewrites, controller_enQ responses,
    /// kbd_enQ_imm ACKs) are collected within one serial-delay period even
    /// when no byte transfer armed anything.
    pub(crate) fn timer_callback(&mut self) -> u8 {
        self.periodic(1)
    }

    // =========================================================================
    // Keyboard command handler (Bochs `kbd_ctrl_to_kbd`, keyboard.cc)
    // =========================================================================

    /// Process a command byte sent to the keyboard device.
    ///
    /// Called when the host writes to port 0x60 and no controller command is
    /// pending (`expecting_port60h == 0`). The byte is interpreted as a keyboard
    /// device command.
    ///
    /// ## Multi-byte Command Protocol
    ///
    /// Some commands expect a parameter byte. The keyboard sets a flag
    /// (e.g., `expecting_typematic`, `expecting_led_write`, `expecting_scancodes_set`)
    /// and returns ACK (0xFA). The next call to this function receives the
    /// parameter byte, processes it, and returns another ACK.
    ///
    /// ## Command Summary
    ///
    /// | Cmd  | Name                     | Response                        |
    /// |------|--------------------------|---------------------------------|
    /// | 0xED | Set LEDs                 | ACK, then wait for LED byte     |
    /// | 0xEE | Echo                     | 0xEE                            |
    /// | 0xF0 | Select scancode set      | ACK, then wait for set number   |
    /// | 0xF2 | Identify keyboard        | ACK (+0xAB+0x41 for MF-II)      |
    /// | 0xF3 | Set typematic rate       | ACK, then wait for rate byte    |
    /// | 0xF4 | Enable scanning          | ACK                             |
    /// | 0xF5 | Reset + disable scanning | ACK                             |
    /// | 0xF6 | Reset + enable scanning  | ACK                             |
    /// | 0xFF | Reset + BAT              | ACK + 0xAA (BAT passed)         |
    fn kbd_ctrl_to_kbd(&mut self, value: u8) {
        tracing::trace!("Keyboard: kbd_ctrl_to_kbd({:#04x})", value);

        if self.kbd_internal_buffer.expecting_typematic {
            self.kbd_internal_buffer.expecting_typematic = false;
            self.kbd_internal_buffer.delay = (value >> 5) & TYPEMATIC_DELAY_MASK;
            self.kbd_internal_buffer.repeat_rate = value & TYPEMATIC_RATE_MASK;
            self.kbd_enq_reply(KBD_RESP_ACK);
            return;
        }

        if self.kbd_internal_buffer.expecting_led_write {
            self.kbd_internal_buffer.led_status = value;
            self.kbd_internal_buffer.expecting_led_write = false;
            self.kbd_enq_reply(KBD_RESP_ACK);
            return;
        }

        if self.kbd_controller.expecting_scancodes_set {
            self.kbd_controller.expecting_scancodes_set = false;
            if value != 0 {
                if value < 4 {
                    self.kbd_controller.current_scancodes_set = value - 1;
                    self.kbd_enq_reply(KBD_RESP_ACK);
                } else {
                    self.kbd_enq_reply(KBD_RESP_ERROR);
                }
            } else {
                // Query current set: send ACK then set number
                self.kbd_enq_reply(KBD_RESP_ACK);
                self.kbd_enq_reply(1 + self.kbd_controller.current_scancodes_set);
            }
            return;
        }

        match value {
            0x00 => {
                self.kbd_enq_reply(KBD_RESP_ACK);
            }
            0x05 => {
                // (mch) trying to get this to work...
                self.kbd_controller.sysf = true;
                self.kbd_enq_imm(KBD_RESP_RESEND);
            }
            KBD_CMD_SET_LEDS => {
                // LED Write
                self.kbd_internal_buffer.expecting_led_write = true;
                self.kbd_enq_imm(KBD_RESP_ACK);
            }
            KBD_CMD_ECHO => {
                // Echo
                self.kbd_enq_reply(KBD_RESP_ECHO);
            }
            KBD_CMD_SELECT_SCAN_SET => {
                // Select alternate scan code set
                self.kbd_controller.expecting_scancodes_set = true;
                self.kbd_enq_reply(KBD_RESP_ACK);
            }
            KBD_CMD_IDENTIFY => {
                // Identify keyboard — keyboard.cc
                if self.kbd_controller.kbd_type != BX_KBD_XT_TYPE {
                    self.kbd_enq_reply(KBD_RESP_ACK);
                    if self.kbd_controller.kbd_type == BX_KBD_MF_TYPE {
                        self.kbd_enq_reply(KBD_ID_MF2_BYTE1);
                        if self.kbd_controller.scancodes_translate {
                            self.kbd_enq_reply(KBD_ID_MF2_XLAT);
                        } else {
                            self.kbd_enq_reply(KBD_ID_MF2_NO_XLAT);
                        }
                    }
                }
            }
            KBD_CMD_SET_TYPEMATIC => {
                // Set typematic rate
                self.kbd_internal_buffer.expecting_typematic = true;
                self.kbd_enq_reply(KBD_RESP_ACK);
            }
            KBD_CMD_ENABLE_SCANNING => {
                // Enable scanning
                self.kbd_internal_buffer.scanning_enabled = true;
                self.kbd_enq_reply(KBD_RESP_ACK);
            }
            KBD_CMD_RESET_DISABLE => {
                // Reset keyboard and disable scanning
                self.resetinternals(true);
                self.kbd_enq_reply(KBD_RESP_ACK);
                self.kbd_internal_buffer.scanning_enabled = false;
            }
            KBD_CMD_RESET_ENABLE => {
                // Reset keyboard and enable scanning
                self.resetinternals(true);
                self.kbd_enq_reply(KBD_RESP_ACK);
                self.kbd_internal_buffer.scanning_enabled = true;
            }
            KBD_CMD_RESEND => {
                // Resend — not supported
                tracing::warn!("Keyboard: Resend command (0xFE) received");
            }
            KBD_CMD_RESET => {
                // Reset keyboard + BAT — keyboard.cc
                tracing::trace!("Keyboard: Reset command received");
                self.resetinternals(true);
                self.kbd_enq_reply(KBD_RESP_ACK);
                self.kbd_controller.bat_in_progress = true;
                self.kbd_enq_reply(KBD_RESP_BAT_OK);
            }
            0xD3 => {
                self.kbd_enq_reply(KBD_RESP_ACK);
            }
            0xF7..=0xFD => {
                // PS/2 extensions not supported — return error (Bochs returns 0xFE NACK)
                self.kbd_enq_reply(KBD_RESP_RESEND);
            }
            _ => {
                tracing::warn!("Keyboard: Unknown kbd command {:#04x}", value);
                self.kbd_enq_reply(KBD_RESP_RESEND);
            }
        }
    }

    // =========================================================================
    // Mouse command handler (Bochs `kbd_ctrl_to_mouse`, keyboard.cc)
    // =========================================================================

    /// Process a command byte sent to the PS/2 mouse device.
    ///
    /// Called when the host has previously written 0xD4 to port 0x64 (Write to Mouse),
    /// and then writes the mouse command byte to port 0x60. The response bytes are
    /// enqueued via `controller_enq(data, 1)` (source=1 for mouse).
    ///
    /// ## ACK Protocol
    ///
    /// An ACK (0xFA) is always the first response to any valid command, except
    /// for Set-Wrap-Mode (0xEE) and Resend (0xFE) which have special handling.
    ///
    /// ## Wrap Mode (0xEE)
    ///
    /// In wrap mode, the mouse echoes all received bytes back to the host
    /// unchanged, except for 0xFF (Reset) and 0xEC (Reset Wrap Mode) which
    /// are processed normally. This is used for diagnostics.
    ///
    /// ## IntelliMouse Detection Sequence
    ///
    /// The host enables wheel mouse (IntelliMouse) mode by sending a specific
    /// sequence of Set Sample Rate (0xF3) commands:
    /// 1. Set rate to 200 Hz
    /// 2. Set rate to 100 Hz
    /// 3. Set rate to 80 Hz
    ///
    /// If the mouse type supports it (BX_MOUSE_TYPE_IMPS2), `im_mode` is set
    /// to true, packets become 4 bytes (with scroll wheel), and Read Device
    /// Type (0xF2) returns 0x03 instead of 0x00.
    fn kbd_ctrl_to_mouse(&mut self, value: u8) {
        let is_ps2 = self.mouse.mouse_type == BX_MOUSE_TYPE_PS2
            || self.mouse.mouse_type == BX_MOUSE_TYPE_IMPS2;

        tracing::trace!("Keyboard: kbd_ctrl_to_mouse({:#04x})", value);

        if self.kbd_controller.expecting_mouse_parameter != 0 {
            self.kbd_controller.expecting_mouse_parameter = 0;
            match self.kbd_controller.last_mouse_command {
                MOUSE_CMD_SET_SAMPLE_RATE => {
                    // Set sample rate
                    self.mouse.sample_rate = value;
                    // Wheel mouse detection sequence
                    match (value, self.mouse.im_request) {
                        (200, 0) => self.mouse.im_request = 1,
                        (100, 1) => self.mouse.im_request = 2,
                        (80, 2) => {
                            if self.mouse.mouse_type == BX_MOUSE_TYPE_IMPS2 {
                                self.mouse.im_mode = true;
                            }
                            self.mouse.im_request = 0;
                        }
                        _ => self.mouse.im_request = 0,
                    }
                    self.controller_enq(KBD_RESP_ACK, 1);
                }
                MOUSE_CMD_SET_RESOLUTION => {
                    // Set resolution
                    self.mouse.resolution_cpmm = match value {
                        0 => 1,
                        1 => 2,
                        2 => 4,
                        3 => 8,
                        _ => 4,
                    };
                    self.controller_enq(KBD_RESP_ACK, 1);
                }
                _ => {
                    tracing::warn!(
                        "Keyboard: Unknown mouse param for cmd {:#04x}",
                        self.kbd_controller.last_mouse_command
                    );
                }
            }
            return;
        }

        self.kbd_controller.expecting_mouse_parameter = 0;
        self.kbd_controller.last_mouse_command = value;

        // Wrap mode handling
        if self.mouse.mode == MOUSE_MODE_WRAP
            && value != MOUSE_CMD_RESET
            && value != MOUSE_CMD_RESET_WRAP_MODE
        {
            self.controller_enq(value, 1);
            return;
        }

        match value {
            MOUSE_CMD_SET_SCALING_1_1 => {
                // Scaling 1:1. Bochs keyboard.cc case 0xe6 sets scaling = 2 —
                // an upstream copy/paste quirk (identical to the 0xe7 2:1 case)
                // that leaves the 0xE9 Get-Info status bit 4 set after a 1:1
                // command. Matched bug-for-bug for strict parity.
                self.controller_enq(KBD_RESP_ACK, 1);
                self.mouse.scaling = 2;
            }
            MOUSE_CMD_SET_SCALING_2_1 => {
                // Scaling 2:1
                self.controller_enq(KBD_RESP_ACK, 1);
                self.mouse.scaling = 2;
            }
            MOUSE_CMD_SET_RESOLUTION => {
                // Set resolution (next byte)
                self.controller_enq(KBD_RESP_ACK, 1);
                self.kbd_controller.expecting_mouse_parameter = 1;
            }
            MOUSE_CMD_GET_INFO => {
                // Get mouse information
                self.controller_enq(KBD_RESP_ACK, 1);
                let status = self.get_mouse_status_byte();
                self.controller_enq(status, 1);
                let resolution = self.get_mouse_resolution_byte();
                self.controller_enq(resolution, 1);
                self.controller_enq(self.mouse.sample_rate, 1);
            }
            MOUSE_CMD_SET_STREAM_MODE => {
                // Set stream mode
                self.mouse.mode = MOUSE_MODE_STREAM;
                self.controller_enq(KBD_RESP_ACK, 1);
            }
            MOUSE_CMD_RESET_WRAP_MODE => {
                // Reset wrap mode
                if self.mouse.mode == MOUSE_MODE_WRAP {
                    self.mouse.mode = self.mouse.saved_mode;
                    self.controller_enq(KBD_RESP_ACK, 1);
                }
            }
            MOUSE_CMD_SET_WRAP_MODE => {
                // Set wrap mode
                self.mouse.saved_mode = self.mouse.mode;
                self.mouse.mode = MOUSE_MODE_WRAP;
                self.controller_enq(KBD_RESP_ACK, 1);
            }
            MOUSE_CMD_SET_REMOTE_MODE => {
                // Set remote mode
                self.mouse.mode = MOUSE_MODE_REMOTE;
                self.controller_enq(KBD_RESP_ACK, 1);
            }
            MOUSE_CMD_READ_DEVICE_TYPE => {
                // Read device type
                self.controller_enq(KBD_RESP_ACK, 1);
                if self.mouse.im_mode {
                    self.controller_enq(MOUSE_ID_WHEEL, 1);
                } else {
                    self.controller_enq(MOUSE_ID_STANDARD, 1);
                }
            }
            MOUSE_CMD_SET_SAMPLE_RATE => {
                // Set sample rate (next byte)
                self.controller_enq(KBD_RESP_ACK, 1);
                self.kbd_controller.expecting_mouse_parameter = 1;
            }
            MOUSE_CMD_ENABLE => {
                // Enable (stream mode)
                if is_ps2 {
                    self.mouse.enable = true;
                    self.controller_enq(KBD_RESP_ACK, 1);
                } else {
                    self.controller_enq(KBD_RESP_RESEND, 1);
                    self.kbd_controller.tim = true;
                }
            }
            MOUSE_CMD_DISABLE => {
                // Disable
                self.mouse.enable = false;
                self.controller_enq(KBD_RESP_ACK, 1);
            }
            MOUSE_CMD_SET_DEFAULTS => {
                // Set defaults
                self.mouse.sample_rate = 100;
                self.mouse.resolution_cpmm = 4;
                self.mouse.scaling = 1;
                self.mouse.enable = false;
                self.mouse.mode = MOUSE_MODE_STREAM;
                self.controller_enq(KBD_RESP_ACK, 1);
            }
            MOUSE_CMD_RESET => {
                // Reset mouse
                if is_ps2 {
                    self.mouse.sample_rate = 100;
                    self.mouse.resolution_cpmm = 4;
                    self.mouse.scaling = 1;
                    self.mouse.mode = MOUSE_MODE_RESET;
                    self.mouse.enable = false;
                    self.mouse.im_mode = false;
                    self.controller_enq(KBD_RESP_ACK, 1);
                    self.controller_enq(KBD_RESP_BAT_OK, 1); // Completion
                    self.controller_enq(MOUSE_ID_STANDARD, 1); // ID
                } else {
                    self.controller_enq(KBD_RESP_RESEND, 1);
                    self.kbd_controller.tim = true;
                }
            }
            MOUSE_CMD_READ_SECONDARY_ID => {
                // Read secondary ID
                self.controller_enq(KBD_RESP_ACK, 1);
                self.controller_enq(MOUSE_ID_STANDARD, 1);
            }
            0xBB => {
                // OS/2 Warp 3 compatibility — Bochs keyboard.cc case 0xbb only
                // logs and breaks, enqueueing NOTHING (no ACK, OBF/AUXB/IRQ12
                // untouched). Match exactly: no controller_enq.
                tracing::trace!("Keyboard: mouse command 0xBB (OS/2 Warp 3 compat), ignoring");
            }
            MOUSE_CMD_READ_DATA => {
                // Bochs keyboard.cc case 0xeb: ACK, then the movement packet is
                // sent via mouse_enq_packet (mouse internal buffer + aux-clock
                // gating, IntelliMouse 4th byte handled there), not straight to
                // the controller output buffer.
                self.controller_enq(KBD_RESP_ACK, 1);
                self.mouse_enq_packet(0x08 | (self.mouse.button_status & 0x0F), 0x00, 0x00, 0x00);
            }
            _ => {
                if is_ps2 {
                    tracing::warn!("Keyboard: Unknown mouse command {:#04x}", value);
                    self.controller_enq(KBD_RESP_RESEND, 1);
                }
            }
        }
    }

    fn get_mouse_status_byte(&self) -> u8 {
        let mut ret: u8 = if self.mouse.mode == MOUSE_MODE_REMOTE {
            0x40
        } else {
            0
        };
        ret |= (self.mouse.enable as u8) << 5;
        if self.mouse.scaling != 1 {
            ret |= 1 << 4;
        }
        ret |= (self.mouse.button_status & 0x01) << 2;
        ret |= self.mouse.button_status & 0x02;
        ret
    }

    fn get_mouse_resolution_byte(&self) -> u8 {
        match self.mouse.resolution_cpmm {
            1 => 0,
            2 => 1,
            4 => 2,
            8 => 3,
            _ => 2,
        }
    }

    // =========================================================================
    // Clock enable (Bochs keyboard.cc)
    //
    // The keyboard and mouse have serial clock lines controlled by the 8042.
    // When the clock is disabled (held low), the device cannot send data.
    // When the clock transitions from disabled to enabled and the output
    // buffer is empty, activate_timer() is called to start transferring
    // any queued data from the device's internal buffer.
    // =========================================================================

    fn set_kbd_clock_enable(&mut self, enable: bool) {
        #[cfg(feature = "qemu-state")]
        if let Some(idle) = &mut self.qemu_idle {
            idle.controller.mode = (idle.controller.mode & !CCB_DISABLE_KBD)
                | if enable { 0 } else { CCB_DISABLE_KBD };
        }
        if !enable {
            self.kbd_controller.kbd_clock_enabled = false;
        } else {
            let prev = self.kbd_controller.kbd_clock_enabled;
            self.kbd_controller.kbd_clock_enabled = true;
            if !prev && !self.kbd_controller.outb {
                self.activate_timer();
            }
        }
    }

    fn set_aux_clock_enable(&mut self, enable: bool) {
        #[cfg(feature = "qemu-state")]
        if let Some(idle) = &mut self.qemu_idle {
            idle.controller.mode = (idle.controller.mode & !CCB_DISABLE_AUX)
                | if enable { 0 } else { CCB_DISABLE_AUX };
        }
        if !enable {
            self.kbd_controller.aux_clock_enabled = false;
        } else {
            let prev = self.kbd_controller.aux_clock_enabled;
            self.kbd_controller.aux_clock_enabled = true;
            if !prev && !self.kbd_controller.outb {
                self.activate_timer();
            }
        }
    }

    fn request_a20(&mut self, enabled: bool) {
        self.a20_enabled = enabled;
        self.a20_change_pending = true;
        #[cfg(feature = "qemu-state")]
        if let Some(idle) = &mut self.qemu_idle {
            let outport = idle.controller.effective_output_port();
            idle.controller.output_port =
                Some((outport & !OUT_PORT_A20_GATE) | (u8::from(enabled) << 1));
        }
    }

    // =========================================================================
    // Periodic timer (Bochs `bx_keyb_c::periodic`, keyboard.cc)
    // =========================================================================

    /// Timer-driven transfer from internal device buffers to the output buffer.
    ///
    /// This is the core data pump of the PS/2 controller. The registered
    /// keyboard owner invokes it at the exact scheduler deadline.
    ///
    /// Returns an IRQ bitmask: bit 0 = raise IRQ1 (keyboard), bit 1 = raise IRQ12 (mouse).
    ///
    /// ## Algorithm (matching Bochs keyboard.cc)
    ///
    /// 1. Collect any pending IRQ requests and clear them
    /// 2. If `timer_pending == 0`, return immediately (nothing to transfer)
    /// 3. Decrement `timer_pending` by `usec_delta`. If still non-zero, return
    /// 4. Timer has expired. If output buffer is full (`outb == true`), return
    ///    (host hasn't read the previous byte yet)
    /// 5. Transfer priority:
    ///    a. **Keyboard buffer** (if `kbd_clock_enabled` or `bat_in_progress`):
    ///    Dequeue from `kbd_internal_buffer.head`, set `outb=true`, request IRQ1
    ///    b. **Mouse buffer** (if `aux_clock_enabled`):
    ///    Dequeue from `mouse_internal_buffer.head`, set `outb=true`, `auxb=true`,
    ///    request IRQ12
    ///    c. Neither: log "no keys waiting"
    pub fn periodic(&mut self, usec_delta: u32) -> u8 {
        // Collect pending IRQ requests
        let mut retval: u8 = 0;
        if self.kbd_controller.irq1_requested {
            retval |= KBD_IRQ_BIT_KBD;
        }
        if self.kbd_controller.irq12_requested {
            retval |= KBD_IRQ_BIT_MOUSE;
        }
        self.kbd_controller.irq1_requested = false;
        self.kbd_controller.irq12_requested = false;

        if self.kbd_controller.timer_pending == 0 {
            return retval;
        }

        if usec_delta >= self.kbd_controller.timer_pending {
            self.kbd_controller.timer_pending = 0;
        } else {
            self.kbd_controller.timer_pending -= usec_delta;
            return retval;
        }

        // Timer expired — try to transfer a byte to output buffer
        if self.kbd_controller.outb {
            return retval;
        }

        // Transfer from keyboard internal buffer
        if self.kbd_internal_buffer.num_elements > 0
            && (self.kbd_controller.kbd_clock_enabled || self.kbd_controller.bat_in_progress)
        {
            self.kbd_controller.kbd_output_buffer =
                self.kbd_internal_buffer.buffer[self.kbd_internal_buffer.head];
            self.kbd_controller.outb = true;
            self.kbd_internal_buffer.head = (self.kbd_internal_buffer.head + 1) % BX_KBD_ELEMENTS;
            self.kbd_internal_buffer.num_elements -= 1;
            if self.kbd_controller.allow_irq1 {
                // Bochs keyboard.cc periodic(): the transfer path only LATCHES
                // irq1_requested; the freshly latched IRQ is delivered on the
                // NEXT continuous fire's top-of-function collection (one
                // serial-delay period later), not this tick.
                self.kbd_controller.irq1_requested = true;
            }
        } else {
            self.flush_delayed_mouse_motion();
            // Try mouse internal buffer
            if self.kbd_controller.aux_clock_enabled && self.mouse_internal_buffer.num_elements > 0
            {
                self.kbd_controller.aux_output_buffer =
                    self.mouse_internal_buffer.buffer[self.mouse_internal_buffer.head];
                self.kbd_controller.outb = true;
                self.kbd_controller.auxb = true;
                self.mouse_internal_buffer.head =
                    (self.mouse_internal_buffer.head + 1) % BX_MOUSE_BUFF_SIZE;
                self.mouse_internal_buffer.num_elements -= 1;
                if self.kbd_controller.allow_irq12 {
                    // Bochs keyboard.cc periodic(): latch only; the next
                    // continuous fire's top collection raises IRQ12.
                    self.kbd_controller.irq12_requested = true;
                }
            }
        }

        retval
    }

    // =========================================================================
    // External API
    // =========================================================================

    /// Emit the scancode sequence for a host key press or release.
    ///
    /// Port of Bochs `bx_keyb_c::gen_scancode` (keyboard.cc): the bytes come
    /// from `scancodes[key][current_scancodes_set]`, so selecting set 1 or 3
    /// with the 0xF0 command changes what the guest sees. When the 8042 is
    /// translating (CCB bit 6) each byte goes through `translation8042`, with a
    /// 0xF0 break prefix folded into bit 7 of the following byte instead of
    /// being emitted.
    ///
    /// Returns whether the key reached the ring, which it does whole or not at
    /// all. Bochs enqueues byte by byte, so a ring that fills mid-sequence
    /// leaves the guest a prefix with no code after it; here the key is refused
    /// before any byte is queued, so a host that holds it and sends it again
    /// never delivers a prefix twice (divergence D14). `false` also covers a
    /// keyboard whose clock is low or whose scanning the guest disabled.
    pub fn gen_scancode(&mut self, key: super::scancodes::BxKey, pressed: bool) -> bool {
        // Ignore scancode if the keyboard clock is driven low.
        if !self.kbd_controller.kbd_clock_enabled {
            return false;
        }
        // Ignore scancode if scanning is disabled.
        if !self.kbd_internal_buffer.scanning_enabled {
            return false;
        }

        let set = (self.kbd_controller.current_scancodes_set as usize).min(2);
        let entry = &super::scancodes::SCANCODES[key.index()][set];
        let bytes: &'static [u8] = if pressed { entry.make } else { entry.brek };

        // A host key reaches the guest whole or not at all (divergence D14).
        // Bochs enqueues the bytes that fit and drops the rest; a host that
        // holds a refused key and sends it again would then hand the guest
        // the prefix twice. Under translation a `0xF0` folds into the next
        // byte and takes no slot.
        let rendered = if self.kbd_controller.scancodes_translate {
            bytes.iter().filter(|&&byte| byte != 0xF0).count()
        } else {
            bytes.len()
        };
        if BX_KBD_ELEMENTS - self.get_elements() < rendered {
            return false;
        }

        // Each byte is still checked as Bochs checks it; with the room proved
        // above, none is refused.
        let mut delivered_intact = true;
        if self.kbd_controller.scancodes_translate {
            let mut escaped = 0x00u8;
            for &byte in bytes {
                if byte == 0xF0 {
                    escaped = 0x80;
                } else {
                    delivered_intact &= self.kbd_enq(TRANSLATION_8042[byte as usize] | escaped);
                    escaped = 0x00;
                }
            }
        } else {
            for &byte in bytes {
                delivered_intact &= self.kbd_enq(byte);
            }
        }
        delivered_intact
    }

    /// Send one raw scancode byte from the host.
    ///
    /// The byte is set 2, the PS/2 default. When the 8042 is translating (CCB
    /// bit 6) it is translated to set 1 through `TRANSLATION_8042` before being
    /// queued, and a 0xF0 break prefix is consumed and ORed as 0x80 onto the
    /// next translated byte — Bochs keyboard.cc's translation.
    ///
    /// Returns whether the byte reached the ring. A `0xF0` break prefix under
    /// translation enqueues nothing by design and so always reports success.
    pub fn send_scancode(&mut self, scancode: u8) -> bool {
        if !self.kbd_controller.kbd_clock_enabled || !self.kbd_internal_buffer.scanning_enabled {
            return false;
        }

        if self.kbd_controller.scancodes_translate {
            // Set 2 → Set 1 translation (Bochs keyboard.cc)
            if scancode == 0xF0 {
                // 0xF0 = Set 2 break prefix: set escaped flag, don't enqueue
                #[cfg(feature = "qemu-state")]
                self.note_qemu_profile_activity();
                self.scancode_escaped = true;
                true
            } else {
                let escaped = if self.scancode_escaped {
                    0x80u8
                } else {
                    0x00u8
                };
                self.scancode_escaped = false;
                self.kbd_enq(TRANSLATION_8042[scancode as usize] | escaped)
            }
        } else {
            // Raw mode — send bytes unmodified
            self.kbd_enq(scancode)
        }
    }

    /// Get A20 gate state
    pub fn get_a20_enabled(&self) -> bool {
        self.a20_enabled
    }

    /// Check and clear IRQ1 pending (compatibility — prefer periodic() return value)
    #[inline]
    pub fn check_irq1(&mut self) -> bool {
        let pending = self.kbd_controller.irq1_requested;
        self.kbd_controller.irq1_requested = false;
        pending
    }

    /// Check and clear IRQ12 pending (compatibility — prefer periodic() return value)
    #[inline]
    pub fn check_irq12(&mut self) -> bool {
        let pending = self.kbd_controller.irq12_requested;
        self.kbd_controller.irq12_requested = false;
        pending
    }
}

#[cfg(feature = "std")]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyboardSnapshotRestore {
    pub(crate) led_status: u8,
    pub(crate) irq1_level: bool,
    pub(crate) irq12_level: bool,
    pub(crate) timer_handle: Option<usize>,
    pub(crate) timer_pending: u32,
    pub(crate) timer_armed: bool,
    pub(crate) a20_source_enabled: bool,
    pub(crate) a20_change_pending: bool,
    pub(crate) reset_requested: Option<crate::cpu::ResetReason>,
}

#[cfg(feature = "std")]
impl crate::snapshot::SnapshotSection for BxKeyboardC {
    type Fault = crate::snapshot::PcSnapshotFault;
    type Restored = KeyboardSnapshotRestore;

    const TAG: rusty_box_core::snap::SectionTag =
        rusty_box_core::snap::SectionTag::new(crate::snapshot::SEC_KEYBOARD);

    fn snapshot_len(&self) -> SnapResult<rusty_box_core::snap::SectionLength> {
        let len = (|| -> SnapResult<u64> {
            validate_keyboard_ring(
                self.kbd_internal_buffer.head,
                self.kbd_internal_buffer.num_elements,
                BX_KBD_ELEMENTS,
            )?;
            validate_keyboard_ring(
                self.mouse_internal_buffer.head,
                self.mouse_internal_buffer.num_elements,
                BX_MOUSE_BUFF_SIZE,
            )?;
            if self.controller_q_size > controller_queue_capacity()? {
                return Err(SnapError::Rejected(
                    crate::snapshot::PcSnapshotFault::Keyboard(
                        crate::snapshot::KeyboardSnapshotFault::ControllerQueueExceedsCapacity,
                    ),
                ));
            }
            if self.controller_q_source > 1 {
                return Err(SnapError::Rejected(
                    crate::snapshot::PcSnapshotFault::Keyboard(
                        crate::snapshot::KeyboardSnapshotFault::ControllerQueueSourceInvalid,
                    ),
                ));
            }
            validate_keyboard_controller(&self.kbd_controller)?;
            validate_keyboard_timer_state(&self.kbd_controller, self.timer_handle)?;
            validate_keyboard_buffer_state(&self.kbd_internal_buffer)?;
            validate_mouse_state(&self.mouse)?;

            let mut length = 82u64;
            if self.timer_handle.is_some() {
                length = checked_snapshot_len_add(length, 8)?;
            }
            length = checked_snapshot_len_add(
                length,
                u64::try_from(self.kbd_internal_buffer.num_elements).map_err(|_| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Keyboard(
                        crate::snapshot::KeyboardSnapshotFault::RingCountTooLarge,
                    ))
                })?,
            )?;
            length = checked_snapshot_len_add(
                length,
                u64::try_from(self.mouse_internal_buffer.num_elements).map_err(|_| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Keyboard(
                        crate::snapshot::KeyboardSnapshotFault::MouseRingCountTooLarge,
                    ))
                })?,
            )?;
            Ok(checked_snapshot_len_add(
                length,
                u64::try_from(self.controller_q_size).map_err(|_| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Keyboard(
                        crate::snapshot::KeyboardSnapshotFault::ControllerQueueCountTooLarge,
                    ))
                })?,
            )?)
        })()?;
        Ok(rusty_box_core::snap::SectionLength::new(len))
    }

    fn save<W: SnapWrite>(&self, writer: &mut W) -> SnapResult<(), W::Error> {
        self.snapshot_len()
            .map_err(crate::snapshot::SnapError::with_transport)?;
        writer.write_u32(SNAPSHOT_SECTION_VERSION)?;
        save_keyboard_controller(writer, &self.kbd_controller)?;
        save_keyboard_ring(
            writer,
            &self.kbd_internal_buffer.buffer,
            self.kbd_internal_buffer.head,
            self.kbd_internal_buffer.num_elements,
        )?;
        writer.write_bool(self.kbd_internal_buffer.expecting_typematic)?;
        writer.write_bool(self.kbd_internal_buffer.expecting_led_write)?;
        writer.write_u8(self.kbd_internal_buffer.delay)?;
        writer.write_u8(self.kbd_internal_buffer.repeat_rate)?;
        writer.write_u8(self.kbd_internal_buffer.led_status)?;
        writer.write_bool(self.kbd_internal_buffer.scanning_enabled)?;

        save_keyboard_ring(
            writer,
            &self.mouse_internal_buffer.buffer,
            self.mouse_internal_buffer.head,
            self.mouse_internal_buffer.num_elements,
        )?;
        save_mouse_state(writer, &self.mouse)?;

        writer.write_u32(u32::try_from(self.controller_q_size).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::ControllerQueueCountTooLarge,
            ))
        })?)?;
        writer.write_u8(self.controller_q_source)?;
        let queue = self
            .controller_q
            .get(..self.controller_q_size)
            .ok_or_else(|| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::Keyboard(
                    crate::snapshot::KeyboardSnapshotFault::ControllerQueueExceedsCapacityEncoding,
                ))
            })?;
        for value in queue {
            writer.write_u8(*value)?;
        }

        match self.timer_handle {
            Some(handle) => {
                writer.write_bool(true)?;
                writer.write_u64(u64::try_from(handle).map_err(|_| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Keyboard(
                        crate::snapshot::KeyboardSnapshotFault::TimerHandleTooLarge,
                    ))
                })?)?;
            }
            None => writer.write_bool(false)?,
        }
        writer.write_bool(self.a20_enabled)?;
        writer.write_bool(self.a20_change_pending)?;
        writer.write_bool(self.kbd_initialized)?;
        writer.write_bool(self.scancode_escaped)?;
        save_reset_request(writer, self.reset_requested)
    }

    fn restore<R: SnapRead>(
        &mut self,
        reader: &mut R,
    ) -> SnapResult<KeyboardSnapshotRestore, R::Error> {
        if reader.read_u32()? != SNAPSHOT_SECTION_VERSION {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Keyboard(
                    crate::snapshot::KeyboardSnapshotFault::UnsupportedKeyboardSectionVersion,
                ),
            ));
        }

        let mut restored = Self::new();
        restored.kbd_controller = restore_keyboard_controller(reader)?;
        let (kbd_head, kbd_count) =
            restore_keyboard_ring(reader, &mut restored.kbd_internal_buffer.buffer)?;
        restored.kbd_internal_buffer.head = kbd_head;
        restored.kbd_internal_buffer.num_elements = kbd_count;
        restored.kbd_internal_buffer.expecting_typematic = reader.read_bool()?;
        restored.kbd_internal_buffer.expecting_led_write = reader.read_bool()?;
        restored.kbd_internal_buffer.delay = reader.read_u8()?;
        restored.kbd_internal_buffer.repeat_rate = reader.read_u8()?;
        restored.kbd_internal_buffer.led_status = reader.read_u8()?;
        restored.kbd_internal_buffer.scanning_enabled = reader.read_bool()?;

        let (mouse_head, mouse_count) =
            restore_keyboard_ring(reader, &mut restored.mouse_internal_buffer.buffer)?;
        restored.mouse_internal_buffer.head = mouse_head;
        restored.mouse_internal_buffer.num_elements = mouse_count;
        restored.mouse = restore_mouse_state(reader)?;

        restored.controller_q_size = reader
            .read_count(rusty_box_core::snap::ItemLimit::new(
                controller_queue_capacity().map_err(crate::snapshot::SnapError::with_transport)?,
            ))?
            .items();
        restored.controller_q_source = reader.read_u8()?;
        if restored.controller_q_source > 1 {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Keyboard(
                    crate::snapshot::KeyboardSnapshotFault::ControllerQueueSourceInvalid,
                ),
            ));
        }
        restored.controller_q.fill(0);
        for slot in restored
            .controller_q
            .iter_mut()
            .take(restored.controller_q_size)
        {
            *slot = reader.read_u8()?;
        }

        restored.timer_handle = if reader.read_bool()? {
            Some(usize::try_from(reader.read_u64()?).map_err(|_| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::Keyboard(
                    crate::snapshot::KeyboardSnapshotFault::TimerHandleDoesNotFitUsize,
                ))
            })?)
        } else {
            None
        };
        restored.a20_enabled = reader.read_bool()?;
        restored.a20_change_pending = reader.read_bool()?;
        restored.kbd_initialized = reader.read_bool()?;
        restored.scancode_escaped = reader.read_bool()?;
        restored.reset_requested = restore_reset_request(reader)?;

        validate_keyboard_controller(&restored.kbd_controller)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        validate_keyboard_buffer_state(&restored.kbd_internal_buffer)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        validate_mouse_state(&restored.mouse)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        validate_keyboard_timer_state(&restored.kbd_controller, restored.timer_handle)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        if restored.kbd_controller.kbd_type != self.kbd_controller.kbd_type {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Keyboard(
                    crate::snapshot::KeyboardSnapshotFault::TypeDoesNotMatchLiveTopology,
                ),
            ));
        }
        if restored.mouse.mouse_type != self.mouse.mouse_type {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Keyboard(
                    crate::snapshot::KeyboardSnapshotFault::MouseTypeDoesNotMatchLiveTopology,
                ),
            ));
        }

        let timer_armed = restored.kbd_controller.timer_pending == 1;

        let restore = KeyboardSnapshotRestore {
            led_status: restored.kbd_internal_buffer.led_status,
            irq1_level: restored.kbd_controller.outb
                && !restored.kbd_controller.auxb
                && restored.kbd_controller.allow_irq1,
            irq12_level: restored.kbd_controller.outb
                && restored.kbd_controller.auxb
                && restored.kbd_controller.allow_irq12,
            timer_handle: restored.timer_handle,
            timer_pending: restored.kbd_controller.timer_pending,
            timer_armed,
            a20_source_enabled: restored.a20_enabled,
            a20_change_pending: restored.a20_change_pending,
            reset_requested: restored.reset_requested,
        };

        // The central restore hook owns timer rearming, LED updates, A20
        // propagation, reset handling, and final PIC levels. This assignment
        // intentionally performs none of those effects.
        self.kbd_controller = restored.kbd_controller;
        self.kbd_internal_buffer = restored.kbd_internal_buffer;
        self.mouse_internal_buffer = restored.mouse_internal_buffer;
        self.mouse = restored.mouse;
        self.controller_q = restored.controller_q;
        self.controller_q_size = restored.controller_q_size;
        self.controller_q_source = restored.controller_q_source;
        self.timer_handle = restored.timer_handle;
        self.a20_enabled = restored.a20_enabled;
        self.a20_change_pending = restored.a20_change_pending;
        self.kbd_initialized = restored.kbd_initialized;
        self.scancode_escaped = restored.scancode_escaped;
        self.reset_requested = restored.reset_requested;
        #[cfg(feature = "qemu-state")]
        {
            self.qemu_idle = None;
        }
        Ok(restore)
    }
}

#[cfg(feature = "std")]
fn keyboard_ring_capacity(capacity: usize) -> SnapResult<usize> {
    if capacity == 0 || capacity > bounds::MAX_SNAPSHOT_QUEUE_LEN {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::RingCapacityExceedsBounds,
            ),
        ));
    }
    Ok(capacity)
}

#[cfg(feature = "std")]
fn controller_queue_capacity() -> SnapResult<usize> {
    keyboard_ring_capacity(BX_KBD_CONTROLLER_QSIZE)
}

#[cfg(feature = "std")]
fn validate_keyboard_ring(head: usize, count: usize, capacity: usize) -> SnapResult<()> {
    let capacity = keyboard_ring_capacity(capacity)?;
    if head >= capacity || count > capacity {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::RingHeadOrCountExceedsCapacity,
            ),
        ));
    }
    Ok(())
}

#[cfg(feature = "std")]
fn keyboard_ring_index(head: usize, offset: usize, capacity: usize) -> SnapResult<usize> {
    validate_keyboard_ring(head, offset, capacity)?;
    head.checked_add(offset)
        .map(|index| index % capacity)
        .ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::RingIndexOverflows,
            ))
        })
}

#[cfg(feature = "std")]
fn save_keyboard_ring<W: SnapWrite>(
    writer: &mut W,
    buffer: &[u8],
    head: usize,
    count: usize,
) -> SnapResult<(), W::Error> {
    validate_keyboard_ring(head, count, buffer.len())
        .map_err(crate::snapshot::SnapError::with_transport)?;
    writer.write_u32(u32::try_from(head).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Keyboard(
            crate::snapshot::KeyboardSnapshotFault::RingHeadTooLarge,
        ))
    })?)?;
    writer.write_u32(u32::try_from(count).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Keyboard(
            crate::snapshot::KeyboardSnapshotFault::RingCountTooLarge,
        ))
    })?)?;
    for offset in 0..count {
        let index = keyboard_ring_index(head, offset, buffer.len())
            .map_err(crate::snapshot::SnapError::with_transport)?;
        let value = buffer.get(index).ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::RingIndexInvalid,
            ))
        })?;
        writer.write_u8(*value)?;
    }
    Ok(())
}

#[cfg(feature = "std")]
fn restore_keyboard_ring<R: SnapRead>(
    reader: &mut R,
    buffer: &mut [u8],
) -> SnapResult<(usize, usize), R::Error> {
    let capacity =
        keyboard_ring_capacity(buffer.len()).map_err(crate::snapshot::SnapError::with_transport)?;
    let head = reader
        .read_count(rusty_box_core::snap::ItemLimit::new(capacity))?
        .items();
    let count = reader
        .read_count(rusty_box_core::snap::ItemLimit::new(capacity))?
        .items();
    validate_keyboard_ring(head, count, capacity)
        .map_err(crate::snapshot::SnapError::with_transport)?;
    buffer.fill(0);
    for offset in 0..count {
        let index = keyboard_ring_index(head, offset, capacity)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        let slot = buffer.get_mut(index).ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::RingIndexInvalid,
            ))
        })?;
        *slot = reader.read_u8()?;
    }
    Ok((head, count))
}

#[cfg(feature = "std")]
fn validate_keyboard_controller(controller: &KbdController) -> SnapResult<()> {
    if controller.expecting_port60h > 1 || controller.expecting_mouse_parameter > 1 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::CommandParameterStateInvalid,
            ),
        ));
    }
    if controller.current_scancodes_set > 2 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::ScancodeSetInvalid,
            ),
        ));
    }
    if !matches!(controller.kbd_type, BX_KBD_XT_TYPE | BX_KBD_MF_TYPE) {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::TypeInvalid,
            ),
        ));
    }
    if controller.timer_pending > 1 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::TimerPendingStateInvalid,
            ),
        ));
    }
    if controller.auxb && !controller.outb {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::AuxiliaryBufferFlagRequiresOutputData,
            ),
        ));
    }
    if controller.expecting_mouse_parameter != 0
        && !matches!(
            controller.last_mouse_command,
            MOUSE_CMD_SET_SAMPLE_RATE | MOUSE_CMD_SET_RESOLUTION
        )
    {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::MouseParameterCommandInvalid,
            ),
        ));
    }
    Ok(())
}

#[cfg(feature = "std")]
fn validate_keyboard_timer_state(
    controller: &KbdController,
    timer_handle: Option<usize>,
) -> SnapResult<()> {
    if controller.timer_pending == 1 && timer_handle.is_none() {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::ArmedTimerNoRegisteredHandle,
            ),
        ));
    }
    Ok(())
}

#[cfg(feature = "std")]
fn validate_keyboard_buffer_state(buffer: &KbdInternalBuffer) -> SnapResult<()> {
    validate_keyboard_ring(buffer.head, buffer.num_elements, BX_KBD_ELEMENTS)?;
    if buffer.delay > TYPEMATIC_DELAY_MASK || buffer.repeat_rate > TYPEMATIC_RATE_MASK {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::TypematicStateInvalid,
            ),
        ));
    }
    if buffer.led_status & !0x07 != 0 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::LEDStateInvalid,
            ),
        ));
    }
    Ok(())
}

#[cfg(feature = "std")]
fn valid_mouse_mode(mode: u8) -> bool {
    matches!(
        mode,
        MOUSE_MODE_RESET | MOUSE_MODE_STREAM | MOUSE_MODE_REMOTE | MOUSE_MODE_WRAP
    )
}

#[cfg(feature = "std")]
fn validate_mouse_state(mouse: &MouseState) -> SnapResult<()> {
    if !matches!(mouse.mouse_type, BX_MOUSE_TYPE_PS2 | BX_MOUSE_TYPE_IMPS2) {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::MouseTypeInvalid,
            ),
        ));
    }
    if !matches!(mouse.resolution_cpmm, 1 | 2 | 4 | 8)
        || !matches!(mouse.scaling, 1 | 2)
        || !valid_mouse_mode(mouse.mode)
        || !(mouse.saved_mode == 0 || valid_mouse_mode(mouse.saved_mode))
        || mouse.button_status & !0x07 != 0
        || mouse.im_request > 2
        || (mouse.im_mode && mouse.mouse_type != BX_MOUSE_TYPE_IMPS2)
    {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::MouseStateInvalid,
            ),
        ));
    }
    Ok(())
}

#[cfg(feature = "std")]
fn save_keyboard_controller<W: SnapWrite>(
    writer: &mut W,
    controller: &KbdController,
) -> SnapResult<(), W::Error> {
    validate_keyboard_controller(controller).map_err(crate::snapshot::SnapError::with_transport)?;
    writer.write_bool(controller.pare)?;
    writer.write_bool(controller.tim)?;
    writer.write_bool(controller.auxb)?;
    writer.write_bool(controller.keyl)?;
    writer.write_bool(controller.c_d)?;
    writer.write_bool(controller.sysf)?;
    writer.write_bool(controller.inpb)?;
    writer.write_bool(controller.outb)?;
    writer.write_bool(controller.kbd_clock_enabled)?;
    writer.write_bool(controller.aux_clock_enabled)?;
    writer.write_bool(controller.allow_irq1)?;
    writer.write_bool(controller.allow_irq12)?;
    writer.write_u8(controller.kbd_output_buffer)?;
    writer.write_u8(controller.aux_output_buffer)?;
    writer.write_u8(controller.last_comm)?;
    writer.write_u8(controller.expecting_port60h)?;
    writer.write_u8(controller.expecting_mouse_parameter)?;
    writer.write_u8(controller.last_mouse_command)?;
    writer.write_u32(controller.timer_pending)?;
    writer.write_bool(controller.irq1_requested)?;
    writer.write_bool(controller.irq12_requested)?;
    writer.write_bool(controller.scancodes_translate)?;
    writer.write_bool(controller.expecting_scancodes_set)?;
    writer.write_u8(controller.current_scancodes_set)?;
    writer.write_bool(controller.bat_in_progress)?;
    Ok(writer.write_u8(controller.kbd_type)?)
}

#[cfg(feature = "std")]
fn restore_keyboard_controller<R: SnapRead>(reader: &mut R) -> SnapResult<KbdController, R::Error> {
    let controller = KbdController {
        pare: reader.read_bool()?,
        tim: reader.read_bool()?,
        auxb: reader.read_bool()?,
        keyl: reader.read_bool()?,
        c_d: reader.read_bool()?,
        sysf: reader.read_bool()?,
        inpb: reader.read_bool()?,
        outb: reader.read_bool()?,
        kbd_clock_enabled: reader.read_bool()?,
        aux_clock_enabled: reader.read_bool()?,
        allow_irq1: reader.read_bool()?,
        allow_irq12: reader.read_bool()?,
        kbd_output_buffer: reader.read_u8()?,
        aux_output_buffer: reader.read_u8()?,
        last_comm: reader.read_u8()?,
        expecting_port60h: reader.read_u8()?,
        expecting_mouse_parameter: reader.read_u8()?,
        last_mouse_command: reader.read_u8()?,
        timer_pending: reader.read_u32()?,
        irq1_requested: reader.read_bool()?,
        irq12_requested: reader.read_bool()?,
        scancodes_translate: reader.read_bool()?,
        expecting_scancodes_set: reader.read_bool()?,
        current_scancodes_set: reader.read_u8()?,
        bat_in_progress: reader.read_bool()?,
        kbd_type: reader.read_u8()?,
    };
    validate_keyboard_controller(&controller)
        .map_err(crate::snapshot::SnapError::with_transport)?;
    Ok(controller)
}

#[cfg(feature = "std")]
fn save_mouse_state<W: SnapWrite>(writer: &mut W, mouse: &MouseState) -> SnapResult<(), W::Error> {
    validate_mouse_state(mouse).map_err(crate::snapshot::SnapError::with_transport)?;
    writer.write_u8(mouse.mouse_type)?;
    writer.write_u8(mouse.sample_rate)?;
    writer.write_u8(mouse.resolution_cpmm)?;
    writer.write_u8(mouse.scaling)?;
    writer.write_u8(mouse.mode)?;
    writer.write_u8(mouse.saved_mode)?;
    writer.write_bool(mouse.enable)?;
    writer.write_u8(mouse.button_status)?;
    writer.write_u16(u16::from_le_bytes(mouse.delayed_dx.to_le_bytes()))?;
    writer.write_u16(u16::from_le_bytes(mouse.delayed_dy.to_le_bytes()))?;
    writer.write_u16(u16::from_le_bytes(mouse.delayed_dz.to_le_bytes()))?;
    writer.write_u8(mouse.im_request)?;
    Ok(writer.write_bool(mouse.im_mode)?)
}

#[cfg(feature = "std")]
fn restore_mouse_state<R: SnapRead>(reader: &mut R) -> SnapResult<MouseState, R::Error> {
    let mouse = MouseState {
        mouse_type: reader.read_u8()?,
        sample_rate: reader.read_u8()?,
        resolution_cpmm: reader.read_u8()?,
        scaling: reader.read_u8()?,
        mode: reader.read_u8()?,
        saved_mode: reader.read_u8()?,
        enable: reader.read_bool()?,
        button_status: reader.read_u8()?,
        delayed_dx: i16::from_le_bytes(reader.read_u16()?.to_le_bytes()),
        delayed_dy: i16::from_le_bytes(reader.read_u16()?.to_le_bytes()),
        delayed_dz: i16::from_le_bytes(reader.read_u16()?.to_le_bytes()),
        im_request: reader.read_u8()?,
        im_mode: reader.read_bool()?,
    };
    validate_mouse_state(&mouse).map_err(crate::snapshot::SnapError::with_transport)?;
    Ok(mouse)
}

#[cfg(feature = "std")]
fn save_reset_request<W: SnapWrite>(
    writer: &mut W,
    reset: Option<crate::cpu::ResetReason>,
) -> SnapResult<(), W::Error> {
    let tag = match reset {
        None => 0,
        Some(crate::cpu::ResetReason::Software) => 10,
        Some(crate::cpu::ResetReason::Hardware) => {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Keyboard(
                    crate::snapshot::KeyboardSnapshotFault::HardwareResetRequestInvalid,
                ),
            ));
        }
    };
    Ok(writer.write_u8(tag)?)
}

#[cfg(feature = "std")]
fn restore_reset_request<R: SnapRead>(
    reader: &mut R,
) -> SnapResult<Option<crate::cpu::ResetReason>, R::Error> {
    match reader.read_u8()? {
        0 => Ok(None),
        10 => Ok(Some(crate::cpu::ResetReason::Software)),
        11 => Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::HardwareResetRequestInvalid,
            ),
        )),
        _ => Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Keyboard(
                crate::snapshot::KeyboardSnapshotFault::ResetReasonInvalid,
            ),
        )),
    }
}

// ─── Device-API conversion ───────────────────────────────────────────────────

impl BxKeyboardC {
    const IRQ_AUX: rusty_box_devices::api::IrqLine = rusty_box_devices::api::IrqLine(12);
    /// IRQ lines the 8042 drives — Bochs keyboard.cc raises IRQ1 for the
    /// keyboard stream and IRQ12 for the auxiliary (mouse) stream.
    const IRQ_KEYBOARD: rusty_box_devices::api::IrqLine = rusty_box_devices::api::IrqLine(1);

    /// Raise whichever streams the controller latched, from the mask its
    /// periodic callback returns.
    fn raise_latched(&mut self, irq_mask: u8, ctx: &mut rusty_box_devices::api::DeviceCtx<'_>) {
        if irq_mask & 0x01 != 0 {
            ctx.irq.raise(Self::IRQ_KEYBOARD);
        }
        if irq_mask & 0x02 != 0 {
            ctx.irq.raise(Self::IRQ_AUX);
        }
    }
}

impl rusty_box_devices::api::PioDevice for BxKeyboardC {
    fn pio_read(
        &mut self,
        port: IoPort,
        len: rusty_box_devices::api::IoLen,
        ctx: &mut rusty_box_devices::api::DeviceCtx<'_>,
    ) -> u32 {
        if port != KBD_DATA_PORT {
            return self.read(port, len.bytes());
        }
        // Reading the output buffer consumes the pending byte, which drops the
        // stream's interrupt line (Bochs keyboard.cc read: the IRQ is lowered
        // for whichever stream owned the byte).
        let result = self.read_data_port_for_device_manager();
        if let Some(irq) = result.irq_to_lower {
            ctx.irq.lower(rusty_box_devices::api::IrqLine(irq));
        }
        result.value
    }

    fn pio_write(
        &mut self,
        port: IoPort,
        value: u32,
        len: rusty_box_devices::api::IoLen,
        _ctx: &mut rusty_box_devices::api::DeviceCtx<'_>,
    ) {
        // A command write only queues work; the controller's periodic timer
        // delivers whatever interrupts it produces.
        self.write(port, value, len.bytes());
    }
}

impl rusty_box_devices::api::TimedDevice for BxKeyboardC {
    /// The 8042's serial-delay timer is continuous (Bochs keyboard.cc init),
    /// so it is never re-armed here — the scheduler reloads the period — and
    /// each elapsed period runs one `periodic(1)` pass.
    fn timer_fired(
        &mut self,
        _local: u16,
        fires: u32,
        ctx: &mut rusty_box_devices::api::DeviceCtx<'_>,
    ) {
        self.serial_fires_seen = self.serial_fires_seen.saturating_add(u64::from(fires));
        for _ in 0..fires {
            let irq_mask = self.timer_callback();
            self.raise_latched(irq_mask, ctx);
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;

    #[test]
    fn test_keyboard_creation() {
        let kbd = BxKeyboardC::new();
        assert!(kbd.a20_enabled);
        assert!(!kbd.kbd_controller.sysf); // Not set until self-test
        assert!(kbd.kbd_controller.keyl);
        assert!(kbd.kbd_controller.kbd_clock_enabled);
        assert!(!kbd.kbd_controller.aux_clock_enabled);
    }

    #[test]
    fn test_keyboard_self_test() {
        let mut kbd = BxKeyboardC::new();

        // Send self-test command to port 0x64
        kbd.write(KBD_COMMAND_PORT, CTRL_CMD_SELF_TEST as u32, 1);

        // Should have self-test OK in output buffer immediately (via controller_enQ)
        assert!(kbd.kbd_controller.outb);
        assert!(kbd.kbd_controller.sysf);

        let response = kbd.read(KBD_DATA_PORT, 1);
        assert_eq!(response, KBD_RESP_SELF_TEST_OK as u32);
    }

    #[test]
    fn test_keyboard_interface_test() {
        let mut kbd = BxKeyboardC::new();

        // Self test first
        kbd.write(KBD_COMMAND_PORT, CTRL_CMD_SELF_TEST as u32, 1);
        kbd.read(KBD_DATA_PORT, 1);

        // Interface test
        kbd.write(KBD_COMMAND_PORT, CTRL_CMD_INTERFACE_TEST as u32, 1);
        assert!(kbd.kbd_controller.outb);

        let response = kbd.read(KBD_DATA_PORT, 1);
        assert_eq!(response, KBD_RESP_TEST_OK as u32);
    }

    #[test]
    fn test_keyboard_reset_bat() {
        let mut kbd = BxKeyboardC::new();

        // Self-test first
        kbd.write(KBD_COMMAND_PORT, CTRL_CMD_SELF_TEST as u32, 1);
        kbd.read(KBD_DATA_PORT, 1);

        // Enable keyboard
        kbd.write(KBD_COMMAND_PORT, CTRL_CMD_ENABLE_KBD as u32, 1);

        // Send reset (0xFF to port 0x60)
        kbd.write(KBD_DATA_PORT, KBD_CMD_RESET as u32, 1);

        // ACK and BAT are in internal buffer, need periodic() to transfer
        assert_eq!(kbd.kbd_internal_buffer.num_elements, 2);
        assert!(kbd.kbd_controller.bat_in_progress);

        // Transfer ACK (tick the controller; IRQ state is asserted elsewhere)
        let _irq = kbd.periodic(10);
        assert!(kbd.kbd_controller.outb);
        let ack = kbd.read(KBD_DATA_PORT, 1);
        assert_eq!(ack, KBD_RESP_ACK as u32);

        // Activate timer for next transfer
        // (read_port_60 calls activate_timer internally)
        let _irq = kbd.periodic(10);
        assert!(kbd.kbd_controller.outb);
        let bat = kbd.read(KBD_DATA_PORT, 1);
        assert_eq!(bat, KBD_RESP_BAT_OK as u32);
    }

    #[test]
    fn test_keyboard_disable_enable() {
        let mut kbd = BxKeyboardC::new();

        // Disable keyboard
        kbd.write(KBD_COMMAND_PORT, CTRL_CMD_DISABLE_KBD as u32, 1);
        assert!(!kbd.kbd_controller.kbd_clock_enabled);

        // Enable keyboard
        kbd.write(KBD_COMMAND_PORT, CTRL_CMD_ENABLE_KBD as u32, 1);
        assert!(kbd.kbd_controller.kbd_clock_enabled);
    }

    #[test]
    fn test_status_register_assembly() {
        let mut kbd = BxKeyboardC::new();

        // After init: keyl=1, c_d=1, everything else 0
        let status = kbd.read(KBD_STATUS_PORT, 1);
        // keyl(bit4)=1, c_d(bit3)=1 => 0x18
        assert_eq!(status, 0x18);

        // After self-test: sysf=1, outb=1 (0x55 in buffer)
        kbd.write(KBD_COMMAND_PORT, CTRL_CMD_SELF_TEST as u32, 1);
        let status = kbd.read(KBD_STATUS_PORT, 1);
        // keyl=1, c_d=1, sysf=1, outb=1 => 0x1D
        assert_eq!(status, 0x1D);
    }

    #[test]
    fn test_ccb_write_read() {
        let mut kbd = BxKeyboardC::new();

        // Self-test first
        kbd.write(KBD_COMMAND_PORT, CTRL_CMD_SELF_TEST as u32, 1);
        kbd.read(KBD_DATA_PORT, 1);

        // Write CCB: translate=1, disable_aux=1, sysf=1, irq1=1
        // = 0b01100101 = 0x65
        kbd.write(KBD_COMMAND_PORT, CTRL_CMD_WRITE_CCB as u32, 1);
        kbd.write(KBD_DATA_PORT, 0x65, 1);

        assert!(kbd.kbd_controller.scancodes_translate);
        assert!(!kbd.kbd_controller.aux_clock_enabled);
        assert!(kbd.kbd_controller.kbd_clock_enabled);
        assert!(kbd.kbd_controller.sysf);
        assert!(kbd.kbd_controller.allow_irq1);
        assert!(!kbd.kbd_controller.allow_irq12);

        // Read CCB back
        kbd.write(KBD_COMMAND_PORT, CTRL_CMD_GET_CCB as u32, 1);
        let ccb = kbd.read(KBD_DATA_PORT, 1);
        assert_eq!(ccb, 0x65);
    }

    #[test]
    fn controller_reset_commands_request_software_reset() {
        let mut kbd = BxKeyboardC::new();

        kbd.write(KBD_COMMAND_PORT, CTRL_CMD_SYSTEM_RESET as u32, 1);
        assert_eq!(kbd.reset_requested, Some(crate::cpu::ResetReason::Software));

        let mut kbd = BxKeyboardC::new();
        kbd.write(KBD_COMMAND_PORT, CTRL_CMD_WRITE_OUTPUT_PORT as u32, 1);
        kbd.write(KBD_DATA_PORT, 0x00, 1);
        assert_eq!(kbd.reset_requested, Some(crate::cpu::ResetReason::Software));
    }

    fn stream_mouse() -> BxKeyboardC {
        let mut kbd = BxKeyboardC::new();
        kbd.mouse.mode = MOUSE_MODE_STREAM;
        kbd.mouse.enable = true;
        kbd
    }

    /// The mouse differs from the keyboard in a way worth pinning: it is
    /// all-or-nothing. `mouse_enq_packet` checks room for the whole 3- or
    /// 4-byte packet before writing any of it (Bochs `mouse_enQ_packet`), so a
    /// full ring can never leave the guest a torn packet — where the keyboard,
    /// enqueuing byte by byte, can and does.
    ///
    /// It also reports, so a host can tell a delivered movement from a dropped
    /// one. That matters for button edges, which unlike motion do not fold
    /// into the next packet.
    #[test]
    fn a_full_mouse_ring_refuses_whole_packets_rather_than_tearing_them() {
        let mut kbd = stream_mouse();

        // Fill the ring with whole packets until one is refused.
        let mut delivered = 0;
        for _ in 0..BX_MOUSE_BUFF_SIZE {
            if !kbd.mouse_motion(4, 4, 0, 0) {
                break;
            }
            delivered += 1;
        }

        assert!(delivered > 0, "an empty ring must accept the first packet");
        assert!(
            !kbd.mouse_motion(4, 4, 0, 0),
            "a full ring must refuse, and say so"
        );

        // Whatever is queued is a whole number of packets — never a fragment.
        let packet_len = if kbd.mouse.im_mode { 4 } else { 3 };
        assert_eq!(
            kbd.mouse_internal_buffer.num_elements % packet_len,
            0,
            "a refusal must leave only whole packets queued, never a torn one"
        );
    }

    /// A guest that put its mouse in remote mode is polling, not listening, so
    /// nothing is enqueued and the caller is told.
    #[test]
    fn a_remote_mode_mouse_reports_that_nothing_was_delivered() {
        let mut kbd = stream_mouse();
        kbd.mouse.mode = MOUSE_MODE_REMOTE;

        assert!(!kbd.mouse_motion(4, 4, 0, 0));
        assert_eq!(
            kbd.mouse_internal_buffer.num_elements, 0,
            "remote mode enqueues nothing"
        );
    }

    fn mouse_byte(kbd: &BxKeyboardC, i: usize) -> u8 {
        let head = kbd.mouse_internal_buffer.head;
        kbd.mouse_internal_buffer.buffer[(head + i) % BX_MOUSE_BUFF_SIZE]
    }

    #[test]
    fn mouse_motion_builds_positive_ps2_packet() {
        let mut kbd = stream_mouse();

        // dx/dy > 1 are halved (Bochs mouse_motion scaling); left button held.
        kbd.mouse_motion(10, 6, 0, 0x01);

        assert_eq!(kbd.mouse_internal_buffer.num_elements, 3);
        // b1: bit3 always set (0x08) + left button (0x01), no sign bits.
        assert_eq!(
            [
                mouse_byte(&kbd, 0),
                mouse_byte(&kbd, 1),
                mouse_byte(&kbd, 2)
            ],
            [0x09, 0x05, 0x03]
        );
    }

    #[test]
    fn mouse_motion_sets_sign_bits_for_negative_delta() {
        let mut kbd = stream_mouse();

        kbd.mouse_motion(-10, -6, 0, 0x00);

        assert_eq!(kbd.mouse_internal_buffer.num_elements, 3);
        // b1: 0x08 | X-sign(0x10) | Y-sign(0x20); b2/b3 = two's-complement -5/-3.
        assert_eq!(
            [
                mouse_byte(&kbd, 0),
                mouse_byte(&kbd, 1),
                mouse_byte(&kbd, 2)
            ],
            [0x38, 0xFB, 0xFD]
        );
    }

    #[test]
    fn mouse_motion_ignored_when_reporting_disabled() {
        let mut kbd = BxKeyboardC::new();
        kbd.mouse.mode = MOUSE_MODE_STREAM;
        kbd.mouse.enable = false;

        kbd.mouse_motion(10, 10, 0, 0x00);

        assert_eq!(kbd.mouse_internal_buffer.num_elements, 0);
    }

    #[test]
    fn mouse_motion_ignored_in_remote_mode() {
        let mut kbd = stream_mouse();
        kbd.mouse.mode = MOUSE_MODE_REMOTE;

        kbd.mouse_motion(10, 10, 0, 0x00);

        assert_eq!(kbd.mouse_internal_buffer.num_elements, 0);
    }

    #[test]
    fn periodic_flushes_residual_mouse_motion() {
        // Bochs keyboard.cc periodic() calls create_mouse_packet(0) when the kbd
        // buffer is idle, flushing residual delayed motion into a packet so it
        // does not stick until the next host event.
        let mut kbd = stream_mouse();
        kbd.kbd_controller.aux_clock_enabled = true;
        kbd.kbd_controller.allow_irq12 = true;

        // Residual motion accumulated (e.g. it arrived while the mouse buffer was
        // busy); the kbd buffer is idle and the service timer is due.
        kbd.mouse.delayed_dx = 5;
        kbd.mouse.delayed_dy = -3;
        kbd.kbd_controller.timer_pending = 1;

        let _ = kbd.periodic(1);

        // The residual delta was drained into a packet and its first byte
        // delivered to the AUX output buffer with IRQ12 latched. Without the
        // flush the buffer stays empty and delayed_dx sticks at 5.
        assert_eq!(kbd.mouse.delayed_dx, 0);
        assert_eq!(kbd.mouse.delayed_dy, 0);
        assert!(kbd.kbd_controller.outb);
        assert!(kbd.kbd_controller.auxb);
        assert!(kbd.kbd_controller.irq12_requested);
    }

    #[test]
    fn intellimouse_packet_carries_wheel_byte() {
        let mut kbd = stream_mouse();
        kbd.mouse.im_mode = true;

        // Wheel down one notch, no motion. b4 = -delayed_dz.
        kbd.mouse_motion(0, 0, 1, 0x00);

        assert_eq!(kbd.mouse_internal_buffer.num_elements, 4);
        assert_eq!(
            [
                mouse_byte(&kbd, 0),
                mouse_byte(&kbd, 1),
                mouse_byte(&kbd, 2),
                mouse_byte(&kbd, 3)
            ],
            [0x08, 0x00, 0x00, 0xFF]
        );
    }

    #[test]
    fn non_intellimouse_drops_wheel_and_middle_button() {
        let mut kbd = stream_mouse();
        // im_mode stays false: dz cleared, middle-button bit masked off, and with
        // no motion and no (visible) button change the call produces no packet.
        kbd.mouse_motion(0, 0, 1, 0x04);

        assert_eq!(kbd.mouse_internal_buffer.num_elements, 0);
        assert_eq!(kbd.mouse.button_status, 0);
    }
    #[test]
    fn continuous_timer_fire_delivers_a_queued_keyboard_byte() {
        let mut kbd = BxKeyboardC::new();
        kbd.set_timer_handle(11);
        assert_eq!(kbd.timer_handle(), Some(11));

        // An idle fire moves nothing and raises nothing (Bochs periodic(1)
        // with timer_pending == 0).
        assert_eq!(kbd.timer_callback(), 0);

        assert!(kbd.kbd_enq(0x1E), "an empty ring takes the byte");
        assert_eq!(kbd.kbd_controller.timer_pending, 1);

        // Bochs keyboard.cc periodic(): the transfer fire makes the byte
        // readable (OBF) and LATCHES irq1_requested, but returns the
        // top-collected mask (0) — the IRQ is delivered on the NEXT fire.
        assert_eq!(kbd.timer_callback(), 0);
        assert!(kbd.kbd_controller.outb);
        assert!(kbd.kbd_controller.irq1_requested);

        // The following continuous fire's top collection raises IRQ1 once.
        assert_eq!(kbd.timer_callback(), KBD_IRQ_BIT_KBD);

        let read = kbd.read_data_port_for_device_manager();
        assert_eq!(read.value, 0x1E);
        assert!(read.consumed);
        assert_eq!(read.irq_to_lower, Some(1));
    }

    // Bochs keyboard.cc gen_scancode() renders a key through
    // scancodes[key][current_scancodes_set], so the 0xF0 "select scancode set"
    // command actually changes the bytes the guest receives. Previously the
    // selected set was tracked but never consulted.
    #[test]
    fn gen_scancode_honors_the_selected_scancode_set() {
        use super::super::scancodes::BxKey;

        // gen_scancode enqueues into the internal keyboard ring; the controller
        // output buffer is only filled later by the serial-delay timer, so read
        // the ring directly and reset it between cases.
        let drain = |kbd: &mut BxKeyboardC| -> alloc::vec::Vec<u8> {
            let n = kbd.kbd_internal_buffer.num_elements;
            let head = kbd.kbd_internal_buffer.head;
            let mut out = alloc::vec::Vec::new();
            for i in 0..n {
                out.push(kbd.kbd_internal_buffer.buffer[(head + i) % BX_KBD_ELEMENTS]);
            }
            kbd.kbd_internal_buffer.num_elements = 0;
            kbd.kbd_internal_buffer.head = 0;
            out
        };

        let mut kbd = BxKeyboardC::new();
        // Raw mode so the bytes are the table's, not 8042-translated.
        kbd.kbd_controller.scancodes_translate = false;

        // Set 2 (the power-on default): 'A' makes 0x1C, breaks 0xF0 0x1C.
        kbd.kbd_controller.current_scancodes_set = 1;
        kbd.gen_scancode(BxKey::A, true);
        assert_eq!(drain(&mut kbd), alloc::vec![0x1C]);
        kbd.gen_scancode(BxKey::A, false);
        assert_eq!(drain(&mut kbd), alloc::vec![0xF0, 0x1C]);

        // Set 1: 'A' makes 0x1E and breaks with the high bit set.
        kbd.kbd_controller.current_scancodes_set = 0;
        kbd.gen_scancode(BxKey::A, true);
        assert_eq!(drain(&mut kbd), alloc::vec![0x1E]);
        kbd.gen_scancode(BxKey::A, false);
        assert_eq!(drain(&mut kbd), alloc::vec![0x9E]);

        // Set 3 differs again from set 2 for keys like Enter.
        kbd.kbd_controller.current_scancodes_set = 2;
        kbd.gen_scancode(BxKey::A, true);
        let set3 = drain(&mut kbd);
        assert_eq!(set3, alloc::vec![0x1C]);

        // With 8042 translation on, set-2 bytes come out as set 1 and the 0xF0
        // break prefix folds into bit 7 rather than being emitted.
        kbd.kbd_controller.scancodes_translate = true;
        kbd.kbd_controller.current_scancodes_set = 1;
        kbd.gen_scancode(BxKey::A, true);
        assert_eq!(drain(&mut kbd), alloc::vec![0x1E]);
        kbd.gen_scancode(BxKey::A, false);
        assert_eq!(drain(&mut kbd), alloc::vec![0x9E]);
    }

    #[test]
    fn kbd_internal_ring_overflows_at_16_like_bochs() {
        // Bochs iodev.h BX_KBD_ELEMENTS = 16: the internal keyboard ring accepts
        // 16 queued scancodes, then drops further ones (num_elements caps at 16).
        let mut kbd = BxKeyboardC::new();
        for i in 0..16u8 {
            assert!(
                kbd.kbd_enq(0x10 + i),
                "byte {i} fits inside the 16-entry ring"
            );
        }
        assert_eq!(
            kbd.kbd_internal_buffer.num_elements, 16,
            "ring holds 16 entries"
        );
        // The 17th scancode is dropped, not queued — and says so, which is what
        // lets a host injecting input back off instead of losing keystrokes.
        assert!(
            !kbd.kbd_enq(0xFF),
            "a full ring must REPORT the refusal, not just silently not grow"
        );
        assert_eq!(
            kbd.kbd_internal_buffer.num_elements, 16,
            "the 17th scancode is dropped at the Bochs 16-entry limit"
        );
    }

    /// Poll status until OBF, then read the data port — Linux i8042_wait_read
    /// + data-port read in polled mode. Each poll iteration fires one tick of
    /// the continuous serial-delay timer (Bochs keyboard.cc timer_handler).
    fn wait_read(kbd: &mut BxKeyboardC) -> (u8, bool) {
        for _ in 0..100 {
            let _irq_mask = kbd.timer_callback();
            let status = kbd.read(KBD_STATUS_PORT, 1) as u8;
            if status & 0x01 != 0 {
                let aux = status & 0x20 != 0;
                return (kbd.read(KBD_DATA_PORT, 1) as u8, aux);
            }
        }
        panic!("i8042 output buffer never became full");
    }

    /// Linux i8042_check_aux probe sequence followed by the atkbd 0xF4
    /// enable — the exact flow that fails on Alpine ("i8042 AUX port"
    /// missing from dmesg + "atkbd: Failed to enable keyboard").
    #[test]
    fn linux_i8042_aux_probe_and_atkbd_enable_succeed() {
        let mut kbd = BxKeyboardC::new();
        kbd.init();

        // i8042_controller_init: read CCB, then write it back with both
        // interrupts disabled and both ports disabled (polled probing).
        kbd.write(KBD_COMMAND_PORT, 0x20, 1);
        let (ccb, _) = wait_read(&mut kbd);
        let probe_ccb = (ccb | 0x30) & !0x03;
        kbd.write(KBD_COMMAND_PORT, 0x60, 1);
        kbd.write(KBD_DATA_PORT, u32::from(probe_ccb), 1);

        // 1. AUX loopback (I8042_CMD_AUX_LOOP 0xD3): the byte must come back
        //    from the AUX buffer (status bit 5 set).
        kbd.write(KBD_COMMAND_PORT, 0xD3, 1);
        kbd.write(KBD_DATA_PORT, 0x5A, 1);
        let (loopback, from_aux) = wait_read(&mut kbd);
        assert_eq!(loopback, 0x5A, "aux loopback must echo the byte");
        assert!(from_aux, "loopback byte must carry the AUXB status bit");

        // 2. AUX interface test (I8042_CMD_AUX_TEST 0xA9) -> 0x00.
        kbd.write(KBD_COMMAND_PORT, 0xA9, 1);
        let (aux_test, _) = wait_read(&mut kbd);
        assert_eq!(aux_test, 0x00, "aux interface test must pass");

        // 3. i8042_toggle_aux: disable (0xA7) then enable (0xA8), reading the
        //    CCB each time to verify bit 5 tracks the state.
        kbd.write(KBD_COMMAND_PORT, 0xA7, 1);
        kbd.write(KBD_COMMAND_PORT, 0x20, 1);
        let (ccb_off, _) = wait_read(&mut kbd);
        assert_ne!(ccb_off & 0x20, 0, "CCB bit 5 must show aux disabled");
        kbd.write(KBD_COMMAND_PORT, 0xA8, 1);
        kbd.write(KBD_COMMAND_PORT, 0x20, 1);
        let (ccb_on, _) = wait_read(&mut kbd);
        assert_eq!(ccb_on & 0x20, 0, "CCB bit 5 must show aux enabled");

        // 4. Mouse reset through the controller (0xD4-prefixed 0xFF):
        //    ACK + BAT + mouse id, all from the AUX buffer.
        kbd.write(KBD_COMMAND_PORT, 0xD4, 1);
        kbd.write(KBD_DATA_PORT, 0xFF, 1);
        let (ack, ack_aux) = wait_read(&mut kbd);
        assert_eq!((ack, ack_aux), (0xFA, true), "mouse reset must ACK via AUX");
        let (bat, _) = wait_read(&mut kbd);
        assert_eq!(bat, 0xAA, "mouse BAT");
        let (id, _) = wait_read(&mut kbd);
        assert_eq!(id, 0x00, "standard PS/2 mouse id");

        // 5. atkbd enable: re-enable the keyboard port, then send 0xF4 to the
        //    keyboard device and expect an ACK.
        kbd.write(KBD_COMMAND_PORT, 0xAE, 1);
        kbd.write(KBD_DATA_PORT, 0xF4, 1);
        let (kbd_ack, kbd_aux) = wait_read(&mut kbd);
        assert_eq!(
            (kbd_ack, kbd_aux),
            (0xFA, false),
            "keyboard enable must ACK from the keyboard buffer"
        );
    }

    /// Bochs keyboard.cc `gen_scancode` renders a key through
    /// `scancodes[key][current_scancodes_set]`, so a guest that selected set 1
    /// with the 0xF0 command reads set-1 bytes. Text typed by a host has to
    /// take the same route: sending set-2 bytes to a set-1 guest hands it a
    /// different key, not a lost one.
    #[test]
    fn typed_text_uses_the_scancode_set_the_guest_selected() {
        use crate::emulator::Keyboard;

        let mut kbd = BxKeyboardC::new();
        kbd.init();

        // The guest turns 8042 translation off (CCB bit 6 clear) with both
        // ports enabled, so what it reads back is the keyboard's own set.
        kbd.write(KBD_COMMAND_PORT, 0x60, 1);
        kbd.write(KBD_DATA_PORT, 0x00, 1);

        // ... and selects set 1: the 0xF0 command, then the set number.
        kbd.write(KBD_DATA_PORT, 0xF0, 1);
        assert_eq!(wait_read(&mut kbd).0, 0xFA, "0xF0 is ACKed");
        kbd.write(KBD_DATA_PORT, 0x01, 1);
        assert_eq!(wait_read(&mut kbd).0, 0xFA, "the set number is ACKed");

        let typed = Keyboard::new(&mut kbd).type_text("a");
        assert_eq!(
            typed,
            crate::emulator::Typed::All { delivered: 1 },
            "one character, and the ring is empty"
        );

        // Set 1: 'a' makes 0x1E and breaks with bit 7 set. Set 2 would spell
        // the same key 0x1C, 0xF0, 0x1C.
        assert_eq!(wait_read(&mut kbd).0, 0x1E, "set-1 make for 'a'");
        assert_eq!(wait_read(&mut kbd).0, 0x9E, "set-1 break for 'a'");
    }

    /// The same route for set 3, through a key whose code differs in every
    /// set: Esc is 0x76 in set 2 and 0x08 in set 3.
    #[test]
    fn typed_text_reaches_a_set_3_guest_in_set_3() {
        use crate::emulator::Keyboard;

        let mut kbd = BxKeyboardC::new();
        kbd.init();
        kbd.write(KBD_COMMAND_PORT, 0x60, 1);
        kbd.write(KBD_DATA_PORT, 0x00, 1);
        kbd.write(KBD_DATA_PORT, 0xF0, 1);
        assert_eq!(wait_read(&mut kbd).0, 0xFA, "0xF0 is ACKed");
        kbd.write(KBD_DATA_PORT, 0x03, 1);
        assert_eq!(wait_read(&mut kbd).0, 0xFA, "the set number is ACKed");

        assert!(Keyboard::new(&mut kbd).type_text("\u{1B}").is_complete());

        assert_eq!(
            drain(&mut kbd),
            [0x08, 0xF0, 0x08],
            "set-3 make and break for Esc"
        );
    }

    /// A character with no key on the modelled US keyboard is not typed, and
    /// must not be counted as though it had been. Naming it is what lets a
    /// caller resume PAST it; a bare count would have it retried forever.
    #[test]
    fn typing_a_character_the_keyboard_cannot_produce_is_reported() {
        use crate::emulator::{Keyboard, Typed};

        let mut kbd = BxKeyboardC::new();
        kbd.init();

        let typed = Keyboard::new(&mut kbd).type_text("ab\u{20AC}cd");

        assert_eq!(
            typed,
            Typed::Unmappable {
                delivered: 2,
                ch: '\u{20AC}'
            },
            "only 'a' and 'b' can be typed; the euro sign has no key, so it \
             and everything after it did not reach the guest"
        );
        assert_eq!(typed.delivered(), 2);
        assert!(!typed.is_complete());

        // The caller skips the character it was told about and the rest types.
        let rest = Keyboard::new(&mut kbd).type_text("cd");
        assert_eq!(rest, Typed::All { delivered: 2 });
    }

    /// Everything the guest can read from port 0x60 right now, in order.
    fn drain(kbd: &mut BxKeyboardC) -> Vec<u8> {
        let mut bytes = Vec::new();
        'next: loop {
            for _ in 0..100 {
                let _irq_mask = kbd.timer_callback();
                if kbd.read(KBD_STATUS_PORT, 1) as u8 & 0x01 != 0 {
                    bytes.push(kbd.read(KBD_DATA_PORT, 1) as u8);
                    continue 'next;
                }
            }
            return bytes;
        }
    }

    /// A host key reaches the guest whole or not at all. The Up arrow is two
    /// bytes, `E0 48` under translation; with one slot free it is refused, and
    /// its `E0` must not be left behind, or the host's retry hands the guest
    /// `E0 E0 48`.
    #[test]
    fn a_key_that_does_not_fit_leaves_none_of_its_bytes_in_the_ring() {
        use super::super::scancodes::BxKey;
        use crate::emulator::{KeyAction, Keyboard};

        let mut kbd = BxKeyboardC::new();
        kbd.init();
        // Fifteen one-byte makes: one slot of sixteen left.
        for _ in 0..15 {
            assert!(Keyboard::new(&mut kbd).key(BxKey::A, KeyAction::Press));
        }

        assert!(
            !Keyboard::new(&mut kbd).key(BxKey::Up, KeyAction::Press),
            "two bytes do not fit in one slot"
        );
        assert_eq!(
            drain(&mut kbd),
            [0x1E; 15],
            "the guest reads the fifteen makes and nothing of the refused key"
        );

        assert!(Keyboard::new(&mut kbd).key(BxKey::Up, KeyAction::Press));
        assert_eq!(
            drain(&mut kbd),
            [0xE0, 0x48],
            "offered again, it arrives once"
        );
    }

    /// Bochs devices.cc `service_paste_buf` types a character only while fewer
    /// than eight bytes wait in the ring, and eight bytes hold any character,
    /// Shift included, so none is ever cut. A character cut after its make
    /// would reach the guest twice once the host sends it again: "root"
    /// becomes "rroot".
    #[test]
    fn typed_text_waits_for_room_for_a_whole_character() {
        use super::super::scancodes::BxKey;
        use crate::emulator::{KeyAction, Keyboard, Typed};

        let mut kbd = BxKeyboardC::new();
        kbd.init();
        for _ in 0..8 {
            assert!(Keyboard::new(&mut kbd).key(BxKey::A, KeyAction::Press));
        }

        assert_eq!(
            Keyboard::new(&mut kbd).type_text("ab"),
            Typed::Refused { delivered: 0 },
            "eight bytes wait, so no character starts"
        );
        assert_eq!(
            drain(&mut kbd),
            [0x1E; 8],
            "no part of 'a' reached the guest"
        );

        assert_eq!(
            Keyboard::new(&mut kbd).type_text("ab"),
            Typed::All { delivered: 2 }
        );
        assert_eq!(
            drain(&mut kbd),
            [0x1E, 0x9E, 0x30, 0xB0],
            "exactly one 'a' and one 'b'"
        );
    }

    /// A tap is a one-key character: it starts under the same rule, so a press
    /// never lands without its release, and a refused tap sent again arrives
    /// once.
    #[test]
    fn a_tap_that_cannot_finish_sends_nothing() {
        use super::super::scancodes::BxKey;
        use crate::emulator::{KeyAction, Keyboard};

        let mut kbd = BxKeyboardC::new();
        kbd.init();
        for _ in 0..8 {
            assert!(Keyboard::new(&mut kbd).key(BxKey::A, KeyAction::Press));
        }

        assert!(!Keyboard::new(&mut kbd).tap(BxKey::B));
        assert_eq!(drain(&mut kbd), [0x1E; 8], "no press without its release");

        assert!(Keyboard::new(&mut kbd).tap(BxKey::B));
        assert_eq!(drain(&mut kbd), [0x30, 0xB0], "the tap arrives once, whole");
    }
}
