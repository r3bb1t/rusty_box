#![allow(unused_assignments, dead_code)]
//! 16550 UART Serial Port Controller
//!
//! Based on Bochs iodev/serial.cc (1815 lines) + serial.h (264 lines)
//! Implements a fully functional 16550A UART with 16-byte FIFOs.
//!
//! Port layout:
//!   COM1: 0x3F8-0x3FF, IRQ 4
//!   COM2: 0x2F8-0x2FF, IRQ 3
//!   COM3: 0x3E8-0x3EF, IRQ 4
//!   COM4: 0x2E8-0x2EF, IRQ 3

use rusty_box_devices::api::{
    DeviceCtx, DeviceKind, IoLen, IoPort, IrqLine, PioDevice, TimedDevice, TimerKey,
};

use crate::ring_buffer::RingBuffer;
#[cfg(feature = "std")]
use crate::snapshot::{
    SNAPSHOT_SECTION_VERSION, SnapError, SnapRead, SnapResult, SnapWrite, bounds,
    checked_snapshot_len_add, checked_snapshot_len_mul,
};

/// UART crystal oscillator frequency (Hz) — Bochs BX_PC_CLOCK_XTL
const UART_CLOCK_HZ: u32 = 1_843_200;

/// UARTs this device models — Bochs `serial.h` `BX_SERIAL_MAXDEV`.
///
/// Every per-port array below is sized by this, and it is the bound the
/// machine's serial role handle checks, so the modelled set has exactly one
/// definition (doctrine R5) — shrinking the array can never leave the handle
/// indexing past its end.
pub(crate) const SERIAL_PORT_COUNT: usize = 4;

/// COM port base addresses
const COM_BASES: [IoPort; SERIAL_PORT_COUNT] = [
    IoPort::new(0x03F8),
    IoPort::new(0x02F8),
    IoPort::new(0x03E8),
    IoPort::new(0x02E8),
];
/// COM port IRQ assignments — COM1=IRQ4, COM2=IRQ3, COM3=IRQ4, COM4=IRQ3
const COM_IRQS: [u8; SERIAL_PORT_COUNT] = [4, 3, 4, 3];

/// FIFO size (16550A standard)
const FIFO_SIZE: usize = 16;

/// Bounded host-visible output retained when no consumer has drained it yet.
const TX_OUTPUT_CAPACITY: usize = 4096;

/// Draining iterator over one UART's transmitted bytes.
///
/// A named type rather than `impl Iterator` (doctrine R0): the machine's
/// serial role handle forwards this return, and an anonymous type cannot be
/// forwarded, stored, or documented. Wrapping also keeps
/// `TX_OUTPUT_CAPACITY` out of the public signature, so the buffer can be
/// resized without a breaking change.
pub struct SerialTxDrain<'a>(crate::ring_buffer::Drain<'a, u8, TX_OUTPUT_CAPACITY>);

#[cfg(feature = "qemu-state")]
#[derive(Debug)]
struct QemuSerialRuntime {
    source: crate::qemu_state::QemuVirtualClockDeadline,
    native: rusty_box_core::time::VmClock,
    receive_deadline: Option<u64>,
    modem_poll_parked: bool,
    fifo_dma_mode: bool,
}

#[cfg(feature = "qemu-state")]
impl QemuSerialRuntime {
    fn now(&self, clock: rusty_box_core::time::VmClock) -> u64 {
        let elapsed = clock.now().since(self.native.now()).ticks();
        let elapsed = rusty_box_core::time::VmInstant::from_ticks(elapsed);
        self.source
            .nanoseconds()
            .saturating_add(self.native.rate().nanos_at(elapsed))
    }
}

impl Iterator for SerialTxDrain<'_> {
    type Item = u8;

    #[inline]
    fn next(&mut self) -> Option<u8> {
        self.0.next()
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl ExactSizeIterator for SerialTxDrain<'_> {}

/// RX FIFO trigger levels indexed by 2-bit rxtrigger field
const RX_FIFO_TRIGGERS: [u8; 4] = [1, 4, 8, 14];

// Register offsets from base address
const REG_RBR_THR: u16 = 0; // RBR (read) / THR (write) when DLAB=0; DLL when DLAB=1
const REG_IER_DLM: u16 = 1; // IER when DLAB=0; DLM when DLAB=1
const REG_IIR_FCR: u16 = 2; // IIR (read) / FCR (write)
const REG_LCR: u16 = 3; // Line Control Register
const REG_MCR: u16 = 4; // Modem Control Register
const REG_LSR: u16 = 5; // Line Status Register
const REG_MSR: u16 = 6; // Modem Status Register
const REG_SCR: u16 = 7; // Scratch Register

/// Interrupt source types (matching Bochs BX_SER_INT_*)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum IntSource {
    Ier = 0,     // IER changed — re-evaluate pending interrupts
    RxData = 1,  // Received data available
    TxHold = 2,  // THR empty
    RxLstat = 3, // Receiver line status error
    ModStat = 4, // Modem status change
    Fifo = 5,    // FIFO character timeout
}

/// Interrupt Enable Register bits
#[derive(Debug, Default, Clone, Copy)]
struct IntEnable {
    rxdata_enable: bool,
    txhold_enable: bool,
    rxlstat_enable: bool,
    modstat_enable: bool,
}

/// Interrupt Identification Register state
#[derive(Debug, Clone, Copy)]
struct IntIdent {
    ipending: bool, // true = NO interrupt pending (inverted logic!)
    int_id: u8,     // Interrupt ID code (0-6)
}

impl Default for IntIdent {
    fn default() -> Self {
        Self {
            ipending: true, // No interrupt pending by default
            int_id: 0,
        }
    }
}

/// FIFO Control state
#[derive(Debug, Default, Clone, Copy)]
struct FifoControl {
    enable: bool,
    rxtrigger: u8, // 2-bit trigger level selector
}

/// Line Control Register state
#[derive(Debug, Clone, Copy, Default)]
struct LineControl {
    wordlen_sel: u8, // 0=5, 1=6, 2=7, 3=8 bits
    stopbits: bool,  // 0=1 stop, 1=1.5/2 stop
    parity_enable: bool,
    evenparity_sel: bool,
    stick_parity: bool,
    break_cntl: bool,
    dlab: bool, // Divisor Latch Access Bit
}

/// Modem Control Register state
#[derive(Debug, Default, Clone, Copy)]
struct ModemControl {
    dtr: bool,
    rts: bool,
    out1: bool,
    out2: bool, // MUST be set for interrupts to reach PIC
    local_loopback: bool,
}

/// Line Status Register state
#[derive(Debug, Clone, Copy)]
struct LineStatus {
    rxdata_ready: bool,
    overrun_error: bool,
    parity_error: bool,
    framing_error: bool,
    break_int: bool,
    thr_empty: bool,
    tsr_empty: bool,
    fifo_error: bool,
}

impl Default for LineStatus {
    fn default() -> Self {
        Self {
            rxdata_ready: false,
            overrun_error: false,
            parity_error: false,
            framing_error: false,
            break_int: false,
            thr_empty: true, // THR starts empty
            tsr_empty: true, // TSR starts empty
            fifo_error: false,
        }
    }
}

/// Modem Status Register state
#[derive(Debug, Default, Clone, Copy)]
struct ModemStatus {
    delta_cts: bool,
    delta_dsr: bool,
    ri_trailedge: bool,
    delta_dcd: bool,
    cts: bool,
    dsr: bool,
    ri: bool,
    dcd: bool,
}

/// State for one serial port
#[derive(Debug)]
struct SerialPort {
    // Interrupt tracking
    ls_interrupt: bool,
    ms_interrupt: bool,
    rx_interrupt: bool,
    tx_interrupt: bool,
    fifo_interrupt: bool,
    ls_ipending: bool,
    ms_ipending: bool,
    rx_ipending: bool,
    fifo_ipending: bool,

    irq: u8,
    base: IoPort,

    // FIFOs
    rx_fifo: RingBuffer<u8, 16>,
    tx_fifo: RingBuffer<u8, 16>,

    // Registers
    rxbuffer: u8,
    thrbuffer: u8,
    tsrbuffer: u8,
    int_enable: IntEnable,
    int_ident: IntIdent,
    fifo_cntl: FifoControl,
    line_cntl: LineControl,
    modem_cntl: ModemControl,
    line_status: LineStatus,
    modem_status: ModemStatus,
    scratch: u8,

    // Divisor latch
    divisor_lsb: u8,
    divisor_msb: u8,

    // Baud rate and character timing (Bochs serial.h)
    baudrate: u32,
    /// Microseconds per data byte, computed from baudrate and word length.
    /// Formula (Bochs serial.cc):
    ///   databyte_usec = (1000000 / baudrate) * (wordlen_sel + 7)
    /// where wordlen_sel + 7 = total bits (start + data + stop).
    /// Default: 87 usec at 115200 baud, 8-bit word (Bochs serial.cc).
    databyte_usec: u32,
    #[cfg(feature = "qemu-state")]
    qemu_uart: Option<QemuSerialRuntime>,

    // Each configured UART owns one FIFO-timeout timer and one TX-shift timer.
    // The handles survive reset because the pc-system registration does too.
    fifo_timer_handle: Option<usize>,

    // `Some` means the scheduler must arm/rearm the one-shot after this I/O
    // operation. The value is captured when the byte arrives so a later baud
    // rate change cannot alter its already-established deadline.
    fifo_timeout_delay_usec: Option<u64>,
    /// True when the scheduler must consume the current activate/deactivate
    /// state. Unrelated UART I/O must not restart an existing deadline.
    fifo_timer_request_pending: bool,

    // TX shift-register timer (Bochs serial.cc tx_timer): paces transmission at
    // one byte per `databyte_usec` so THRE interrupts match the baud rate
    // instead of firing immediately on every THR write. Same deferred-arm shape
    // as the FIFO timer above.
    tx_timer_handle: Option<usize>,
    /// `Some(delay)` arms/rearms the TX one-shot; `None` deactivates it. Set
    /// when a byte moves into the shift register at the transmission instant.
    tx_timer_delay_usec: Option<u64>,
    /// True when the scheduler must consume the TX activate/deactivate state.
    tx_timer_request_pending: bool,

    // TX output buffer — bytes written by guest, drained by host
    tx_output: RingBuffer<u8, TX_OUTPUT_CAPACITY>,
}

impl SerialPort {
    fn new(port_index: usize) -> Self {
        let mut s = Self {
            ls_interrupt: false,
            ms_interrupt: false,
            rx_interrupt: false,
            tx_interrupt: false,
            fifo_interrupt: false,
            ls_ipending: false,
            ms_ipending: false,
            rx_ipending: false,
            fifo_ipending: false,

            irq: COM_IRQS[port_index],
            base: COM_BASES[port_index],

            rx_fifo: RingBuffer::new(),
            tx_fifo: RingBuffer::new(),

            rxbuffer: 0,
            thrbuffer: 0,
            tsrbuffer: 0,
            int_enable: IntEnable::default(),
            int_ident: IntIdent::default(),
            fifo_cntl: FifoControl::default(),
            line_cntl: LineControl::default(),
            modem_cntl: ModemControl::default(),
            line_status: LineStatus::default(),
            modem_status: ModemStatus::default(),
            scratch: 0,

            divisor_lsb: 1, // Default divisor=1 → 115200 baud
            divisor_msb: 0,

            // Bochs serial.cc: default 115200 baud, 87 usec/byte
            baudrate: 115200,
            databyte_usec: 87,
            #[cfg(feature = "qemu-state")]
            qemu_uart: None,

            fifo_timer_handle: None,
            fifo_timeout_delay_usec: None,
            fifo_timer_request_pending: false,

            tx_timer_handle: None,
            tx_timer_delay_usec: None,
            tx_timer_request_pending: false,

            tx_output: RingBuffer::new(),
        };
        // Simulate connected device
        s.modem_status.cts = true;
        s.modem_status.dsr = true;
        s
    }

    const fn uses_qemu_uart(&self) -> bool {
        #[cfg(feature = "qemu-state")]
        {
            self.qemu_uart.is_some()
        }
        #[cfg(not(feature = "qemu-state"))]
        {
            false
        }
    }

    fn interrupt_identification(&self) -> u8 {
        let source = if self.ls_interrupt {
            0x06
        } else if self.fifo_interrupt {
            0x0C
        } else if self.rx_interrupt {
            0x04
        } else if self.tx_interrupt {
            0x02
        } else if self.ms_interrupt {
            0x00
        } else {
            0x01
        };
        source | if self.fifo_cntl.enable { 0xC0 } else { 0 }
    }

    fn interrupt_enable_bits(&self) -> u8 {
        let enable = self.int_enable;
        register_bits([
            enable.rxdata_enable,
            enable.txhold_enable,
            enable.rxlstat_enable,
            enable.modstat_enable,
        ])
    }

    fn line_control_bits(&self) -> u8 {
        let line = self.line_cntl;
        line.wordlen_sel
            | (register_bits([
                line.stopbits,
                line.parity_enable,
                line.evenparity_sel,
                line.stick_parity,
                line.break_cntl,
                line.dlab,
            ]) << 2)
    }

    fn modem_control_bits(&self) -> u8 {
        let modem = self.modem_cntl;
        register_bits([
            modem.dtr,
            modem.rts,
            modem.out1,
            modem.out2,
            modem.local_loopback,
        ])
    }

    fn line_status_bits(&self) -> u8 {
        let line = self.line_status;
        register_bits([
            line.rxdata_ready,
            line.overrun_error,
            line.parity_error,
            line.framing_error,
            line.break_int,
            line.thr_empty,
            line.tsr_empty,
            line.fifo_error,
        ])
    }

    fn modem_status_bits(&self) -> u8 {
        let modem = self.modem_status;
        register_bits([
            modem.delta_cts,
            modem.delta_dsr,
            modem.ri_trailedge,
            modem.delta_dcd,
            modem.cts,
            modem.dsr,
            modem.ri,
            modem.dcd,
        ])
    }

    fn update_qemu_baud_rate(&mut self) {
        let divisor = u16::from_le_bytes([self.divisor_lsb, self.divisor_msb]);
        let frame_bits = u64::from(self.line_cntl.wordlen_sel)
            + 7
            + u64::from(self.line_cntl.stopbits)
            + u64::from(self.line_cntl.parity_enable);
        (self.baudrate, self.databyte_usec) = if divisor == 0 {
            (3_500, (frame_bits * 1_000_000).div_ceil(3_500) as u32)
        } else {
            let baudbase = u64::from(UART_CLOCK_HZ / 16);
            (
                (baudbase / u64::from(divisor)) as u32,
                (frame_bits * 1_000_000 * u64::from(divisor)).div_ceil(baudbase) as u32,
            )
        };
    }
}

/// Computes the timing derived from the UART's architectural divisor and line
/// format. A zero divisor has no representable baud rate.
#[inline]
fn serial_timing_from_registers(
    divisor_lsb: u8,
    divisor_msb: u8,
    wordlen_sel: u8,
) -> Option<(u32, u32)> {
    if wordlen_sel > 0x03 {
        return None;
    }

    let divisor = u16::from_le_bytes([divisor_lsb, divisor_msb]);
    if divisor == 0 {
        return None;
    }

    let baudrate = UART_CLOCK_HZ / (u32::from(divisor) * 16);
    if baudrate == 0 {
        return None;
    }

    let frame_bits = u32::from(wordlen_sel) + 7;
    let databyte_usec = 1_000_000u32.checked_mul(frame_bits)? / baudrate;
    Some((baudrate, databyte_usec))
}

#[cfg(feature = "std")]
const SERIAL_SNAPSHOT_HEADER_LEN: u64 = 8;

/// Per-port bytes excluding logical FIFO/output contents and present optional
/// `u64` timer values. FIFO and output counts are included in this fixed part.
/// Covers the FIFO-timeout and TX-shift timer bool flags (each optional u64
/// payload is added separately in `serial_port_snapshot_v3_len`).
#[cfg(feature = "std")]
const SERIAL_SNAPSHOT_PORT_FIXED_LEN: u64 = 74;

#[cfg(feature = "std")]
fn checked_serial_count(count: usize) -> SnapResult<u32> {
    if count > bounds::MAX_SNAPSHOT_QUEUE_LEN {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::CountExceedsImplementationBound,
            ),
        ));
    }
    u32::try_from(count).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Serial(
            crate::snapshot::SerialSnapshotFault::CountDoesNotFitU32,
        ))
    })
}

#[cfg(feature = "std")]
fn validate_serial_ring_len<const N: usize>(ring: &RingBuffer<u8, N>) -> SnapResult<()> {
    if ring.len() > N.min(bounds::MAX_SNAPSHOT_QUEUE_LEN) {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::RingLengthExceedsLiveCapacity,
            ),
        ));
    }
    Ok(())
}

#[cfg(feature = "std")]
fn write_serial_ring<W: SnapWrite, const N: usize>(
    writer: &mut W,
    ring: &RingBuffer<u8, N>,
) -> SnapResult<(), W::Error> {
    validate_serial_ring_len(ring).map_err(crate::snapshot::SnapError::with_transport)?;
    writer.write_u32(
        checked_serial_count(ring.len()).map_err(crate::snapshot::SnapError::with_transport)?,
    )?;
    for byte in ring.iter() {
        writer.write_u8(byte)?;
    }
    Ok(())
}

#[cfg(feature = "std")]
fn read_serial_ring<R: SnapRead, const N: usize>(
    reader: &mut R,
) -> SnapResult<RingBuffer<u8, N>, R::Error> {
    let count = reader
        .read_count(rusty_box_core::snap::ItemLimit::new(
            N.min(bounds::MAX_SNAPSHOT_QUEUE_LEN),
        ))?
        .items();
    let mut ring = RingBuffer::new();
    for _ in 0..count {
        ring.push_back(reader.read_u8()?);
    }
    Ok(ring)
}

#[cfg(feature = "std")]
fn write_optional_handle<W: SnapWrite>(
    writer: &mut W,
    handle: Option<usize>,
) -> SnapResult<(), W::Error> {
    match handle {
        Some(handle) => {
            writer.write_bool(true)?;
            Ok(writer.write_u64(u64::try_from(handle).map_err(|_| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::Serial(
                    crate::snapshot::SerialSnapshotFault::TimerHandleDoesNotFitU64,
                ))
            })?)?)
        }
        None => Ok(writer.write_bool(false)?),
    }
}

#[cfg(feature = "std")]
fn read_optional_handle<R: SnapRead>(reader: &mut R) -> SnapResult<Option<usize>, R::Error> {
    if !reader.read_bool()? {
        return Ok(None);
    }
    usize::try_from(reader.read_u64()?).map(Some).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Serial(
            crate::snapshot::SerialSnapshotFault::TimerHandleDoesNotFitUsize,
        ))
    })
}

#[cfg(feature = "std")]
fn write_optional_u64<W: SnapWrite>(
    writer: &mut W,
    value: Option<u64>,
) -> SnapResult<(), W::Error> {
    match value {
        Some(value) => {
            writer.write_bool(true)?;
            Ok(writer.write_u64(value)?)
        }
        None => Ok(writer.write_bool(false)?),
    }
}

#[cfg(feature = "std")]
fn read_optional_u64<R: SnapRead>(reader: &mut R) -> SnapResult<Option<u64>, R::Error> {
    if reader.read_bool()? {
        Ok(Some(reader.read_u64()?))
    } else {
        Ok(None)
    }
}

#[cfg(feature = "std")]
fn valid_interrupt_id(value: u8) -> bool {
    matches!(value, 0 | 1 | 2 | 3 | 6)
}

#[cfg(feature = "std")]
fn validate_fifo_timeout_state(
    fifo_cntl: FifoControl,
    rx_fifo: &RingBuffer<u8, FIFO_SIZE>,
    fifo_timeout_delay_usec: Option<u64>,
) -> SnapResult<()> {
    let Some(delay) = fifo_timeout_delay_usec else {
        return Ok(());
    };
    if delay == 0 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::FIFOTimeoutDelayMustBeNonzero,
            ),
        ));
    }
    if !fifo_cntl.enable || rx_fifo.is_empty() {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::FIFOTimeoutArmedWithoutReceiveData,
            ),
        ));
    }
    let trigger = RX_FIFO_TRIGGERS
        .get(usize::from(fifo_cntl.rxtrigger))
        .copied()
        .ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::FIFOTriggerInvalid,
            ))
        })?;
    if rx_fifo.len() >= usize::from(trigger) {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::FIFOTimeoutArmedAtReceiveTrigger,
            ),
        ));
    }
    Ok(())
}

#[cfg(feature = "std")]
fn validate_serial_port_for_snapshot(port: &SerialPort) -> SnapResult<()> {
    if port.uses_qemu_uart() {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::QemuProfile,
            ),
        ));
    }
    validate_serial_ring_len(&port.rx_fifo)?;
    validate_serial_ring_len(&port.tx_fifo)?;
    validate_serial_ring_len(&port.tx_output)?;
    if !port.fifo_cntl.enable && (!port.rx_fifo.is_empty() || !port.tx_fifo.is_empty()) {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::FIFOsContainDataWhileFIFOModeDisabled,
            ),
        ));
    }
    if !valid_interrupt_id(port.int_ident.int_id) {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::InterruptIdentifierInvalid,
            ),
        ));
    }
    if port.fifo_cntl.rxtrigger > 0x03 {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::FIFOTriggerInvalid,
            ),
        ));
    }
    if serial_timing_from_registers(
        port.divisor_lsb,
        port.divisor_msb,
        port.line_cntl.wordlen_sel,
    )
    .is_none()
    {
        return Err(SnapError::Rejected(
            crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::DivisorOrLineFormatInvalid,
            ),
        ));
    }
    validate_fifo_timeout_state(port.fifo_cntl, &port.rx_fifo, port.fifo_timeout_delay_usec)
}

#[cfg(feature = "std")]
fn serial_port_snapshot_v3_len(port: &SerialPort) -> SnapResult<u64> {
    validate_serial_port_for_snapshot(port)?;
    let rx_len = checked_snapshot_len_mul(
        u64::try_from(port.rx_fifo.len()).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::RXFIFOLengthDoesNotFitU64,
            ))
        })?,
        1,
    )?;
    let tx_len = checked_snapshot_len_mul(
        u64::try_from(port.tx_fifo.len()).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::TXFIFOLengthDoesNotFitU64,
            ))
        })?,
        1,
    )?;
    let output_len = checked_snapshot_len_mul(
        u64::try_from(port.tx_output.len()).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::TXOutputLengthDoesNotFitU64,
            ))
        })?,
        1,
    )?;

    let mut len = checked_snapshot_len_add(SERIAL_SNAPSHOT_PORT_FIXED_LEN, rx_len)?;
    len = checked_snapshot_len_add(len, tx_len)?;
    len = checked_snapshot_len_add(len, output_len)?;
    if port.fifo_timer_handle.is_some() {
        len = checked_snapshot_len_add(len, 8)?;
    }
    if port.fifo_timeout_delay_usec.is_some() {
        len = checked_snapshot_len_add(len, 8)?;
    }
    if port.tx_timer_handle.is_some() {
        len = checked_snapshot_len_add(len, 8)?;
    }
    if port.tx_timer_delay_usec.is_some() {
        len = checked_snapshot_len_add(len, 8)?;
    }
    Ok(len)
}

#[cfg(feature = "std")]
fn save_serial_port_snapshot_v3<W: SnapWrite>(
    port: &SerialPort,
    pending_irq_raise: bool,
    pending_irq_lower: bool,
    writer: &mut W,
) -> SnapResult<(), W::Error> {
    validate_serial_port_for_snapshot(port).map_err(crate::snapshot::SnapError::with_transport)?;

    writer.write_u16(port.base.get())?;
    writer.write_u8(port.irq)?;

    writer.write_bool(port.ls_interrupt)?;
    writer.write_bool(port.ms_interrupt)?;
    writer.write_bool(port.rx_interrupt)?;
    writer.write_bool(port.tx_interrupt)?;
    writer.write_bool(port.fifo_interrupt)?;
    writer.write_bool(port.ls_ipending)?;
    writer.write_bool(port.ms_ipending)?;
    writer.write_bool(port.rx_ipending)?;
    writer.write_bool(port.fifo_ipending)?;

    write_serial_ring(writer, &port.rx_fifo)?;
    write_serial_ring(writer, &port.tx_fifo)?;

    writer.write_u8(port.rxbuffer)?;
    writer.write_u8(port.thrbuffer)?;
    writer.write_u8(port.tsrbuffer)?;

    writer.write_bool(port.int_enable.rxdata_enable)?;
    writer.write_bool(port.int_enable.txhold_enable)?;
    writer.write_bool(port.int_enable.rxlstat_enable)?;
    writer.write_bool(port.int_enable.modstat_enable)?;

    writer.write_bool(port.int_ident.ipending)?;
    writer.write_u8(port.int_ident.int_id)?;

    writer.write_bool(port.fifo_cntl.enable)?;
    writer.write_u8(port.fifo_cntl.rxtrigger)?;

    writer.write_u8(port.line_cntl.wordlen_sel)?;
    writer.write_bool(port.line_cntl.stopbits)?;
    writer.write_bool(port.line_cntl.parity_enable)?;
    writer.write_bool(port.line_cntl.evenparity_sel)?;
    writer.write_bool(port.line_cntl.stick_parity)?;
    writer.write_bool(port.line_cntl.break_cntl)?;
    writer.write_bool(port.line_cntl.dlab)?;

    writer.write_bool(port.modem_cntl.dtr)?;
    writer.write_bool(port.modem_cntl.rts)?;
    writer.write_bool(port.modem_cntl.out1)?;
    writer.write_bool(port.modem_cntl.out2)?;
    writer.write_bool(port.modem_cntl.local_loopback)?;

    writer.write_bool(port.line_status.rxdata_ready)?;
    writer.write_bool(port.line_status.overrun_error)?;
    writer.write_bool(port.line_status.parity_error)?;
    writer.write_bool(port.line_status.framing_error)?;
    writer.write_bool(port.line_status.break_int)?;
    writer.write_bool(port.line_status.thr_empty)?;
    writer.write_bool(port.line_status.tsr_empty)?;
    writer.write_bool(port.line_status.fifo_error)?;

    writer.write_bool(port.modem_status.delta_cts)?;
    writer.write_bool(port.modem_status.delta_dsr)?;
    writer.write_bool(port.modem_status.ri_trailedge)?;
    writer.write_bool(port.modem_status.delta_dcd)?;
    writer.write_bool(port.modem_status.cts)?;
    writer.write_bool(port.modem_status.dsr)?;
    writer.write_bool(port.modem_status.ri)?;
    writer.write_bool(port.modem_status.dcd)?;

    writer.write_u8(port.scratch)?;
    writer.write_u8(port.divisor_lsb)?;
    writer.write_u8(port.divisor_msb)?;
    write_optional_handle(writer, port.fifo_timer_handle)?;
    write_optional_u64(writer, port.fifo_timeout_delay_usec)?;
    writer.write_bool(port.fifo_timer_request_pending)?;
    write_optional_handle(writer, port.tx_timer_handle)?;
    write_optional_u64(writer, port.tx_timer_delay_usec)?;
    writer.write_bool(port.tx_timer_request_pending)?;
    write_serial_ring(writer, &port.tx_output)?;
    writer.write_bool(pending_irq_raise)?;
    Ok(writer.write_bool(pending_irq_lower)?)
}

#[cfg(feature = "std")]
struct SerialPortSnapshot {
    ls_interrupt: bool,
    ms_interrupt: bool,
    rx_interrupt: bool,
    tx_interrupt: bool,
    fifo_interrupt: bool,
    ls_ipending: bool,
    ms_ipending: bool,
    rx_ipending: bool,
    fifo_ipending: bool,
    rx_fifo: RingBuffer<u8, FIFO_SIZE>,
    tx_fifo: RingBuffer<u8, FIFO_SIZE>,
    rxbuffer: u8,
    thrbuffer: u8,
    tsrbuffer: u8,
    int_enable: IntEnable,
    int_ident: IntIdent,
    fifo_cntl: FifoControl,
    line_cntl: LineControl,
    modem_cntl: ModemControl,
    line_status: LineStatus,
    modem_status: ModemStatus,
    scratch: u8,
    divisor_lsb: u8,
    divisor_msb: u8,
    fifo_timer_handle: Option<usize>,
    fifo_timeout_delay_usec: Option<u64>,
    fifo_timer_request_pending: bool,
    tx_timer_handle: Option<usize>,
    tx_timer_delay_usec: Option<u64>,
    tx_timer_request_pending: bool,
    tx_output: RingBuffer<u8, TX_OUTPUT_CAPACITY>,
    pending_irq_raise: bool,
    pending_irq_lower: bool,
}

#[cfg(feature = "std")]
impl SerialPortSnapshot {
    fn read<R: SnapRead>(
        reader: &mut R,
        expected_base: IoPort,
        expected_irq: u8,
    ) -> SnapResult<Self, R::Error> {
        let base = IoPort::new(reader.read_u16()?);
        let irq = reader.read_u8()?;
        if base != expected_base || irq != expected_irq {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Serial(
                    crate::snapshot::SerialSnapshotFault::PortTopologyDoesNotMatchLiveConfiguration,
                ),
            ));
        }

        let ls_interrupt = reader.read_bool()?;
        let ms_interrupt = reader.read_bool()?;
        let rx_interrupt = reader.read_bool()?;
        let tx_interrupt = reader.read_bool()?;
        let fifo_interrupt = reader.read_bool()?;
        let ls_ipending = reader.read_bool()?;
        let ms_ipending = reader.read_bool()?;
        let rx_ipending = reader.read_bool()?;
        let fifo_ipending = reader.read_bool()?;
        let rx_fifo = read_serial_ring(reader)?;
        let tx_fifo = read_serial_ring(reader)?;

        let rxbuffer = reader.read_u8()?;
        let thrbuffer = reader.read_u8()?;
        let tsrbuffer = reader.read_u8()?;

        let int_enable = IntEnable {
            rxdata_enable: reader.read_bool()?,
            txhold_enable: reader.read_bool()?,
            rxlstat_enable: reader.read_bool()?,
            modstat_enable: reader.read_bool()?,
        };
        let int_ident_ipending = reader.read_bool()?;
        let int_ident_id = reader.read_u8()?;
        if !valid_interrupt_id(int_ident_id) {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Serial(
                    crate::snapshot::SerialSnapshotFault::InterruptIdentifierInvalid,
                ),
            ));
        }
        let int_ident = IntIdent {
            ipending: int_ident_ipending,
            int_id: int_ident_id,
        };

        let fifo_enable = reader.read_bool()?;
        let fifo_rxtrigger = reader.read_u8()?;
        if fifo_rxtrigger > 0x03 {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Serial(
                    crate::snapshot::SerialSnapshotFault::FIFOTriggerInvalid,
                ),
            ));
        }
        let fifo_cntl = FifoControl {
            enable: fifo_enable,
            rxtrigger: fifo_rxtrigger,
        };
        if !fifo_enable && (!rx_fifo.is_empty() || !tx_fifo.is_empty()) {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Serial(
                    crate::snapshot::SerialSnapshotFault::FIFOsContainDataWhileFIFOModeDisabled,
                ),
            ));
        }

        let line_wordlen_sel = reader.read_u8()?;
        if line_wordlen_sel > 0x03 {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Serial(
                    crate::snapshot::SerialSnapshotFault::LineWordLengthSelectorInvalid,
                ),
            ));
        }
        let line_cntl = LineControl {
            wordlen_sel: line_wordlen_sel,
            stopbits: reader.read_bool()?,
            parity_enable: reader.read_bool()?,
            evenparity_sel: reader.read_bool()?,
            stick_parity: reader.read_bool()?,
            break_cntl: reader.read_bool()?,
            dlab: reader.read_bool()?,
        };

        let modem_cntl = ModemControl {
            dtr: reader.read_bool()?,
            rts: reader.read_bool()?,
            out1: reader.read_bool()?,
            out2: reader.read_bool()?,
            local_loopback: reader.read_bool()?,
        };
        let line_status = LineStatus {
            rxdata_ready: reader.read_bool()?,
            overrun_error: reader.read_bool()?,
            parity_error: reader.read_bool()?,
            framing_error: reader.read_bool()?,
            break_int: reader.read_bool()?,
            thr_empty: reader.read_bool()?,
            tsr_empty: reader.read_bool()?,
            fifo_error: reader.read_bool()?,
        };
        let modem_status = ModemStatus {
            delta_cts: reader.read_bool()?,
            delta_dsr: reader.read_bool()?,
            ri_trailedge: reader.read_bool()?,
            delta_dcd: reader.read_bool()?,
            cts: reader.read_bool()?,
            dsr: reader.read_bool()?,
            ri: reader.read_bool()?,
            dcd: reader.read_bool()?,
        };

        let scratch = reader.read_u8()?;
        let divisor_lsb = reader.read_u8()?;
        let divisor_msb = reader.read_u8()?;
        if serial_timing_from_registers(divisor_lsb, divisor_msb, line_wordlen_sel).is_none() {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Serial(
                    crate::snapshot::SerialSnapshotFault::DivisorOrLineFormatInvalid,
                ),
            ));
        }

        let fifo_timer_handle = read_optional_handle(reader)?;
        let fifo_timeout_delay_usec = read_optional_u64(reader)?;
        validate_fifo_timeout_state(fifo_cntl, &rx_fifo, fifo_timeout_delay_usec)
            .map_err(crate::snapshot::SnapError::with_transport)?;
        let fifo_timer_request_pending = reader.read_bool()?;
        let tx_timer_handle = read_optional_handle(reader)?;
        let tx_timer_delay_usec = read_optional_u64(reader)?;
        let tx_timer_request_pending = reader.read_bool()?;
        let tx_output = read_serial_ring(reader)?;
        let pending_irq_raise = reader.read_bool()?;
        let pending_irq_lower = reader.read_bool()?;

        Ok(Self {
            ls_interrupt,
            ms_interrupt,
            rx_interrupt,
            tx_interrupt,
            fifo_interrupt,
            ls_ipending,
            ms_ipending,
            rx_ipending,
            fifo_ipending,
            rx_fifo,
            tx_fifo,
            rxbuffer,
            thrbuffer,
            tsrbuffer,
            int_enable,
            int_ident,
            fifo_cntl,
            line_cntl,
            modem_cntl,
            line_status,
            modem_status,
            scratch,
            divisor_lsb,
            divisor_msb,
            fifo_timer_handle,
            fifo_timeout_delay_usec,
            fifo_timer_request_pending,
            tx_timer_handle,
            tx_timer_delay_usec,
            tx_timer_request_pending,
            tx_output,
            pending_irq_raise,
            pending_irq_lower,
        })
    }

    fn apply_to(self, port: &mut SerialPort) {
        #[cfg(feature = "qemu-state")]
        {
            port.qemu_uart = None;
        }
        port.ls_interrupt = self.ls_interrupt;
        port.ms_interrupt = self.ms_interrupt;
        port.rx_interrupt = self.rx_interrupt;
        port.tx_interrupt = self.tx_interrupt;
        port.fifo_interrupt = self.fifo_interrupt;
        port.ls_ipending = self.ls_ipending;
        port.ms_ipending = self.ms_ipending;
        port.rx_ipending = self.rx_ipending;
        port.fifo_ipending = self.fifo_ipending;
        port.rx_fifo = self.rx_fifo;
        port.tx_fifo = self.tx_fifo;
        port.rxbuffer = self.rxbuffer;
        port.thrbuffer = self.thrbuffer;
        port.tsrbuffer = self.tsrbuffer;
        port.int_enable = self.int_enable;
        port.int_ident = self.int_ident;
        port.fifo_cntl = self.fifo_cntl;
        port.line_cntl = self.line_cntl;
        port.modem_cntl = self.modem_cntl;
        port.line_status = self.line_status;
        port.modem_status = self.modem_status;
        port.scratch = self.scratch;
        port.divisor_lsb = self.divisor_lsb;
        port.divisor_msb = self.divisor_msb;
        port.fifo_timer_handle = self.fifo_timer_handle;
        port.fifo_timeout_delay_usec = self.fifo_timeout_delay_usec;
        port.fifo_timer_request_pending = self.fifo_timer_request_pending;
        port.tx_timer_handle = self.tx_timer_handle;
        port.tx_timer_delay_usec = self.tx_timer_delay_usec;
        port.tx_timer_request_pending = self.tx_timer_request_pending;
        port.tx_output = self.tx_output;
    }
}

/// Stack-allocated iterator for pending serial IRQ actions.
/// Avoids heap allocation on the hot tick path.
pub struct PendingIrqs {
    buf: [(u8, bool); 8],
    len: usize,
    pos: usize,
}

impl Iterator for PendingIrqs {
    type Item = (u8, bool);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.pos < self.len {
            let item = self.buf[self.pos];
            self.pos += 1;
            Some(item)
        } else {
            None
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.len - self.pos;
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for PendingIrqs {}

/// 16550 UART Serial Controller — supports up to 4 COM ports
#[derive(Debug)]
pub struct BxSerialC {
    ports: [SerialPort; SERIAL_PORT_COUNT],
    num_ports: usize,
    /// Pending IRQ raise/lower actions — processed by the PIC after handler returns
    pending_irq_raise: [bool; SERIAL_PORT_COUNT],
    pending_irq_lower: [bool; SERIAL_PORT_COUNT],
}

impl Default for BxSerialC {
    fn default() -> Self {
        Self::new(1) // Default: COM1 only
    }
}

fn register_bits<const N: usize>(flags: [bool; N]) -> u8 {
    flags
        .into_iter()
        .enumerate()
        .fold(0, |bits, (index, flag)| bits | (u8::from(flag) << index))
}

#[cfg(feature = "qemu-state")]
impl<T: crate::cpu::Instrumentation> crate::emulator::Emulator<T> {
    /// Capture the restored COM1 UART in its QEMU clock domain. Host output
    /// that has already left the UART remains available to the source host.
    pub fn capture_qemu_serial(
        &self,
    ) -> Result<crate::qemu_state::PcSerialState, crate::qemu_state::PcSerialCaptureFault> {
        use crate::qemu_state::{
            PcSerialCaptureFault as Fault, PcSerialState, SerialMigrationLatches, SerialRegisters,
        };

        let serial = &self.device_manager.serial;
        let uart = &serial.ports[0];
        if serial.num_ports != 1 {
            return Err(Fault::Profile);
        }
        let runtime = uart.qemu_uart.as_ref().ok_or(Fault::Profile)?;
        if self.devices.has_pending_boundary_work()
            || self.pc_system.has_fired_timers()
            || uart.fifo_timer_request_pending
            || uart.tx_timer_request_pending
            || serial.pending_irq_raise[0]
            || serial.pending_irq_lower[0]
        {
            return Err(Fault::PendingWork);
        }
        if !uart.line_status.thr_empty
            || !uart.line_status.tsr_empty
            || !uart.tx_fifo.is_empty()
            || uart
                .tx_timer_handle
                .is_some_and(|timer| self.pc_system.is_timer_active(timer))
        {
            return Err(Fault::TransmitPending);
        }
        if uart.modem_cntl.local_loopback {
            return Err(Fault::ModemLoopback);
        }
        let identify = uart.interrupt_identification();
        if (identify & 1 == 0) != self.device_manager.irq().pic().irq_line_level(COM_IRQS[0]) {
            return Err(Fault::InterruptLevel);
        }
        let fifo_timer = uart
            .fifo_timer_handle
            .filter(|&handle| handle != 0 && handle < self.pc_system.num_timers())
            .ok_or(Fault::ReceiveDeadline)?;
        if self.pc_system.is_timer_active(fifo_timer) != runtime.receive_deadline.is_some() {
            return Err(Fault::ReceiveDeadline);
        }
        let deadline = runtime
            .receive_deadline
            .map(i64::try_from)
            .transpose()
            .map_err(|_| Fault::ReceiveDeadline)?;
        Ok(PcSerialState::capture(
            SerialRegisters {
                divisor: u16::from_le_bytes([uart.divisor_lsb, uart.divisor_msb]),
                receive: uart.rxbuffer,
                enable: uart.interrupt_enable_bits(),
                identify,
                line_control: uart.line_control_bits(),
                modem_control: uart.modem_control_bits(),
                line_status: uart.line_status_bits(),
                modem_status: uart.modem_status_bits(),
                scratch: uart.scratch,
            },
            u8::from(uart.fifo_cntl.enable)
                | (u8::from(runtime.fifo_dma_mode) << 3)
                | (uart.fifo_cntl.rxtrigger << 6),
            uart.rx_fifo.iter(),
            SerialMigrationLatches {
                receive_deadline: deadline,
                receive_timeout: uart.fifo_ipending || uart.fifo_interrupt,
                transmit_interrupt: uart.tx_interrupt,
                modem_poll_parked: runtime.modem_poll_parked,
            },
        ))
    }

    /// Restore the headless QEMU COM1 UART after restoring PIC state. Host
    /// transmitter retries and modem polling require the source backend.
    pub fn restore_qemu_serial(
        &mut self,
        saved: &crate::qemu_state::PcSerialState,
        source_clock: crate::qemu_state::QemuVirtualClockDeadline,
    ) -> Result<(), crate::qemu_state::PcSerialRestoreFault> {
        use crate::pc_system::Repeat;
        use crate::qemu_state::PcSerialRestoreFault as Fault;

        let native_clock = self.pc_system.clock_at(self.pc_system.time_ticks());
        let serial = &mut self.device_manager.serial;
        if serial.num_ports != 1 {
            return Err(Fault::Topology);
        }
        let live = &serial.ports[0];
        let fifo_timer = live.fifo_timer_handle.ok_or(Fault::Timer)?;
        if live.fifo_timer_request_pending
            || live.tx_timer_request_pending
            || !live.rx_fifo.is_empty()
            || live.line_status.rxdata_ready
            || !live.tx_output.is_empty()
            || serial.pending_irq_raise[0]
            || serial.pending_irq_lower[0]
            || self.pc_system.is_timer_active(fifo_timer)
            || live
                .tx_timer_handle
                .is_some_and(|timer| self.pc_system.is_timer_active(timer))
        {
            return Err(Fault::DestinationBusy);
        }
        if saved.transmit_pending() {
            return Err(Fault::TransmitPending);
        }
        if saved.modem_polling() {
            return Err(Fault::ModemPoll);
        }

        let r = saved.registers;
        if r.enable & 0xF0 != 0 || r.modem_control & 0xE0 != 0 || saved.fifo_control & !0xC9 != 0 {
            return Err(Fault::Registers);
        }
        let bit = |value: u8, mask: u8| value & mask != 0;
        let mut uart = SerialPort::new(0);
        uart.qemu_uart = Some(QemuSerialRuntime {
            source: source_clock,
            native: native_clock,
            receive_deadline: None,
            modem_poll_parked: saved.modem_poll_parked(),
            fifo_dma_mode: saved.fifo_control & 8 != 0,
        });
        uart.fifo_timer_handle = Some(fifo_timer);
        uart.tx_timer_handle = live.tx_timer_handle;
        uart.rxbuffer = r.receive;
        uart.scratch = r.scratch;
        [uart.divisor_lsb, uart.divisor_msb] = r.divisor.to_le_bytes();
        uart.int_enable = IntEnable {
            rxdata_enable: bit(r.enable, 0x01),
            txhold_enable: bit(r.enable, 0x02),
            rxlstat_enable: bit(r.enable, 0x04),
            modstat_enable: bit(r.enable, 0x08),
        };
        uart.fifo_cntl = FifoControl {
            enable: bit(saved.fifo_control, 0x01),
            rxtrigger: saved.fifo_control >> 6,
        };
        uart.line_cntl = LineControl {
            wordlen_sel: r.line_control & 3,
            stopbits: bit(r.line_control, 0x04),
            parity_enable: bit(r.line_control, 0x08),
            evenparity_sel: bit(r.line_control, 0x10),
            stick_parity: bit(r.line_control, 0x20),
            break_cntl: bit(r.line_control, 0x40),
            dlab: bit(r.line_control, 0x80),
        };
        uart.modem_cntl = ModemControl {
            dtr: bit(r.modem_control, 0x01),
            rts: bit(r.modem_control, 0x02),
            out1: bit(r.modem_control, 0x04),
            out2: bit(r.modem_control, 0x08),
            local_loopback: bit(r.modem_control, 0x10),
        };
        uart.line_status = LineStatus {
            rxdata_ready: bit(r.line_status, 0x01),
            overrun_error: bit(r.line_status, 0x02),
            parity_error: bit(r.line_status, 0x04),
            framing_error: bit(r.line_status, 0x08),
            break_int: bit(r.line_status, 0x10),
            fifo_error: bit(r.line_status, 0x80),
            ..LineStatus::default()
        };
        uart.modem_status = ModemStatus {
            delta_cts: bit(r.modem_status, 0x01),
            delta_dsr: bit(r.modem_status, 0x02),
            ri_trailedge: bit(r.modem_status, 0x04),
            delta_dcd: bit(r.modem_status, 0x08),
            cts: bit(r.modem_status, 0x10),
            dsr: bit(r.modem_status, 0x20),
            ri: bit(r.modem_status, 0x40),
            dcd: bit(r.modem_status, 0x80),
        };
        uart.update_qemu_baud_rate();
        for byte in saved.received_bytes() {
            uart.rx_fifo.push_back(byte);
        }
        let buffered = !uart.rx_fifo.is_empty();
        let timed_out = saved.receive_timeout_pending();
        if (buffered && !uart.fifo_cntl.enable)
            || (uart.fifo_cntl.enable && uart.line_status.rxdata_ready != buffered)
            || (timed_out && !buffered)
        {
            return Err(Fault::ReceiveState);
        }

        let line_error = r.line_status & 0x1E != 0;
        let modem_changed = r.modem_status & 0x0F != 0;
        let at_trigger = !uart.fifo_cntl.enable
            || uart.rx_fifo.len()
                >= usize::from(RX_FIFO_TRIGGERS[uart.fifo_cntl.rxtrigger as usize]);
        let rx_ready = uart.line_status.rxdata_ready && at_trigger;
        uart.ls_interrupt = line_error && uart.int_enable.rxlstat_enable;
        uart.ls_ipending = line_error && !uart.int_enable.rxlstat_enable;
        uart.ms_interrupt = modem_changed && uart.int_enable.modstat_enable;
        uart.ms_ipending = modem_changed && !uart.int_enable.modstat_enable;
        uart.rx_interrupt = rx_ready && uart.int_enable.rxdata_enable;
        uart.rx_ipending = rx_ready && !uart.int_enable.rxdata_enable;
        uart.tx_interrupt = saved.transmit_interrupt_pending() && uart.int_enable.txhold_enable;
        uart.fifo_interrupt = timed_out && uart.int_enable.rxdata_enable;
        uart.fifo_ipending = timed_out && !uart.int_enable.rxdata_enable;
        let expected = uart.interrupt_identification();
        if expected != r.identify {
            return Err(Fault::InterruptIdentity {
                expected,
                found: r.identify,
            });
        }
        if (expected & 1 == 0) != self.device_manager.irq().pic().irq_line_level(COM_IRQS[0]) {
            return Err(Fault::IrqLevel);
        }
        if let Some(deadline) = saved.receive_timeout_deadline().filter(|_| buffered) {
            let nanoseconds = deadline
                .nanoseconds()
                .saturating_sub(source_clock.nanoseconds())
                .max(1);
            self.pc_system
                .activate_timer_nsec(fifo_timer, nanoseconds, Repeat::Once)
                .map_err(|_| Fault::Timer)?;
            uart.fifo_timeout_delay_usec = Some(nanoseconds.div_ceil(1_000));
            if let Some(runtime) = &mut uart.qemu_uart {
                runtime.receive_deadline = Some(deadline.nanoseconds());
            }
        }
        self.device_manager.serial.ports[0] = uart;
        Ok(())
    }
}

impl BxSerialC {
    pub fn new(num_ports: usize) -> Self {
        let num_ports = num_ports.min(SERIAL_PORT_COUNT);
        Self {
            ports: [
                SerialPort::new(0),
                SerialPort::new(1),
                SerialPort::new(2),
                SerialPort::new(3),
            ],
            num_ports,
            pending_irq_raise: [false; SERIAL_PORT_COUNT],
            pending_irq_lower: [false; SERIAL_PORT_COUNT],
        }
    }

    /// Drain transmitted bytes from a port (for host-side consumption)
    #[allow(dead_code)]
    pub fn drain_tx_output(&mut self, port_index: usize) -> SerialTxDrain<'_> {
        SerialTxDrain(self.ports[port_index].tx_output.drain())
    }

    pub fn tx_output_len(&self, port_index: usize) -> usize {
        self.ports[port_index].tx_output.len()
    }

    /// Number of UARTs that were configured at construction time.
    #[inline]
    pub(crate) const fn configured_port_count(&self) -> usize {
        self.num_ports
    }

    /// Level of a restored port's IRQ output pin (Bochs serial.cc
    /// raise_interrupt/lower_interrupt): high while any interrupt source flag
    /// is set, gated onto the bus by MCR.OUT2.
    #[cfg(feature = "std")]
    pub(crate) fn restored_irq_line(&self, port_index: usize) -> Option<(u8, bool)> {
        let s = self.ports.get(port_index)?;
        if port_index >= self.num_ports {
            return None;
        }
        let level = (s.uses_qemu_uart() || s.modem_cntl.out2)
            && (s.ls_interrupt
                || s.ms_interrupt
                || s.rx_interrupt
                || s.tx_interrupt
                || s.fifo_interrupt);
        Some((s.irq, level))
    }

    /// Whether a restored raise/lower edge is still queued for this port's
    /// first post-restore boundary.
    #[cfg(feature = "std")]
    pub(crate) fn has_pending_irq_transition(&self, port_index: usize) -> bool {
        self.pending_irq_raise
            .get(port_index)
            .copied()
            .unwrap_or(false)
            || self
                .pending_irq_lower
                .get(port_index)
                .copied()
                .unwrap_or(false)
    }

    /// Attach or clear this port's fixed `TimerOwner::SerialFifo` handle.
    ///
    /// The central scheduler owns registration. Keeping the handle here makes
    /// serial state snapshot-able and lets it verify the owner-to-port mapping.
    #[inline]
    pub(crate) fn set_fifo_timer_handle(&mut self, port_index: usize, handle: Option<usize>) {
        if port_index < self.num_ports {
            self.ports[port_index].fifo_timer_handle = handle;
        }
    }

    /// Return the registered fixed FIFO-timeout handle for one configured port.
    #[inline]
    pub(crate) fn fifo_timer_handle(&self, port_index: usize) -> Option<usize> {
        self.ports
            .get(port_index)
            .filter(|_| port_index < self.num_ports)
            .and_then(|port| port.fifo_timer_handle)
    }

    /// Return the relative delay for the port's pending FIFO timeout.
    ///
    /// `Some(delay)` directs the scheduler to activate/restart the fixed
    /// one-shot owner; `None` directs it to deactivate the owner.
    #[inline]
    pub(crate) fn fifo_timeout_delay_usec(&self, port_index: usize) -> Option<u64> {
        self.ports
            .get(port_index)
            .filter(|_| port_index < self.num_ports)
            .and_then(|port| port.fifo_timeout_delay_usec)
    }

    /// Drain one scheduler update without restarting the deadline on unrelated I/O.
    #[inline]
    pub(crate) fn take_fifo_timer_update(&mut self, port_index: usize) -> Option<Option<u64>> {
        let port = self
            .ports
            .get_mut(port_index)
            .filter(|_| port_index < self.num_ports)?;
        if !core::mem::take(&mut port.fifo_timer_request_pending) {
            return None;
        }
        Some(port.fifo_timeout_delay_usec)
    }

    /// Service a fixed `TimerOwner::SerialFifo(port_index)` callback.
    ///
    /// A stale or canceled callback is harmless. A live timeout only becomes a
    /// FIFO interrupt while data remains below its configured RX trigger.
    pub(crate) fn fifo_timer_fired(&mut self, port_index: usize) -> bool {
        if port_index >= self.num_ports {
            return false;
        }

        let should_assert = {
            let port = &mut self.ports[port_index];
            let was_armed = port.fifo_timeout_delay_usec.take().is_some();
            #[cfg(feature = "qemu-state")]
            if let Some(runtime) = &mut port.qemu_uart {
                runtime.receive_deadline = None;
            }
            port.fifo_timer_request_pending = false;
            let trigger = RX_FIFO_TRIGGERS[port.fifo_cntl.rxtrigger as usize] as usize;
            was_armed
                && port.fifo_cntl.enable
                && !port.rx_fifo.is_empty()
                && (port.uses_qemu_uart() || port.rx_fifo.len() < trigger)
        };

        if should_assert {
            self.ports[port_index].line_status.rxdata_ready = true;
            self.raise_interrupt(port_index, IntSource::Fifo);
        }

        should_assert
    }

    /// Attach or clear this port's fixed `TimerOwner::SerialTx` handle.
    #[inline]
    pub(crate) fn set_tx_timer_handle(&mut self, port_index: usize, handle: Option<usize>) {
        if port_index < self.num_ports {
            self.ports[port_index].tx_timer_handle = handle;
        }
    }

    /// Return the registered fixed TX-shift handle for one configured port.
    #[inline]
    pub(crate) fn tx_timer_handle(&self, port_index: usize) -> Option<usize> {
        self.ports
            .get(port_index)
            .filter(|_| port_index < self.num_ports)
            .and_then(|port| port.tx_timer_handle)
    }

    /// Drain one TX-timer scheduler update. `Some(Some(delay))` arms/rearms the
    /// one-shot; `Some(None)` deactivates; `None` leaves the deadline untouched.
    #[inline]
    pub(crate) fn take_tx_timer_update(&mut self, port_index: usize) -> Option<Option<u64>> {
        let port = self
            .ports
            .get_mut(port_index)
            .filter(|_| port_index < self.num_ports)?;
        if !core::mem::take(&mut port.tx_timer_request_pending) {
            return None;
        }
        Some(port.tx_timer_delay_usec)
    }

    /// Service a fixed `TimerOwner::SerialTx(port_index)` callback — Bochs
    /// serial.cc `tx_timer()`. Emit the shift-register byte, load the next
    /// queued byte, raise THRE when the hold register drains, and leave a
    /// re-arm request whenever transmission continues.
    pub(crate) fn tx_timer_fired(&mut self, port_index: usize) {
        if port_index >= self.num_ports {
            return;
        }
        {
            let port = &mut self.ports[port_index];
            // The armed one-shot has fired; consume its request.
            port.tx_timer_delay_usec = None;
            port.tx_timer_request_pending = false;
            if port.line_status.tsr_empty {
                // Shift register already idle — a cancelled/stale fire.
                return;
            }
            // Emit the shift-register byte (Bochs serial.cc tx_timer output).
            port.tx_output.push_back(port.tsrbuffer);
            port.line_status.tsr_empty = true;
        }
        let mut gen_int = false;
        {
            let port = &mut self.ports[port_index];
            if port.fifo_cntl.enable && !port.tx_fifo.is_empty() {
                if let Some(byte) = port.tx_fifo.pop_front() {
                    port.tsrbuffer = byte;
                    port.line_status.tsr_empty = false;
                    gen_int = port.tx_fifo.is_empty();
                }
            } else if !port.line_status.thr_empty {
                port.tsrbuffer = port.thrbuffer;
                port.line_status.tsr_empty = false;
                gen_int = true;
            }
        }
        if !self.ports[port_index].line_status.tsr_empty {
            if gen_int {
                self.ports[port_index].line_status.thr_empty = true;
                self.raise_interrupt(port_index, IntSource::TxHold);
            }
            // Arm for the next byte's transmission time.
            let delay = self.ports[port_index].databyte_usec as u64;
            let port = &mut self.ports[port_index];
            port.tx_timer_delay_usec = Some(delay);
            port.tx_timer_request_pending = true;
        }
    }

    /// Check if any IRQ actions are pending, and return them.
    /// Returns (irq_number, raise) pairs to process.
    /// Uses a fixed-size buffer to avoid heap allocation on every tick.
    #[inline]
    pub fn take_pending_irqs(&mut self) -> PendingIrqs {
        let mut buf = [(0u8, false); 8];
        let mut len = 0usize;
        for i in 0..self.num_ports {
            if self.pending_irq_raise[i] {
                self.pending_irq_raise[i] = false;
                buf[len] = (self.ports[i].irq, true);
                len += 1;
            }
            if self.pending_irq_lower[i] {
                self.pending_irq_lower[i] = false;
                buf[len] = (self.ports[i].irq, false);
                len += 1;
            }
        }
        PendingIrqs { buf, len, pos: 0 }
    }

    /// Return the configured UART index which owns an I/O address.
    #[inline]
    pub(crate) fn port_index_for_address(&self, port: IoPort) -> Option<usize> {
        self.port_for_addr(port)
    }

    /// Identify which COM port a given I/O address belongs to
    fn port_for_addr(&self, port: IoPort) -> Option<usize> {
        let base = IoPort::new(port.get() & 0xFFF8); // Mask off low 3 bits
        COM_BASES[..self.num_ports].iter().position(|&b| b == base)
    }

    // ========================================================================
    // Interrupt management (matching Bochs serial.cc raise_interrupt/lower_interrupt)
    // ========================================================================

    fn raise_interrupt(&mut self, port_idx: usize, source: IntSource) {
        let s = &mut self.ports[port_idx];
        let mut gen_int = false;

        match source {
            IntSource::RxData => {
                if s.int_enable.rxdata_enable {
                    s.rx_interrupt = true;
                    gen_int = true;
                } else {
                    s.rx_ipending = true;
                }
            }
            IntSource::TxHold => {
                if s.int_enable.txhold_enable {
                    s.tx_interrupt = true;
                    gen_int = true;
                }
                // No pending for TX — re-evaluated on IER change
            }
            IntSource::RxLstat => {
                if s.int_enable.rxlstat_enable {
                    s.ls_interrupt = true;
                    gen_int = true;
                } else {
                    s.ls_ipending = true;
                }
            }
            IntSource::ModStat => {
                // Bochs serial.cc: only promote to interrupt when
                // ms_ipending is already set AND modstat_enable is on
                if s.ms_ipending && s.int_enable.modstat_enable {
                    s.ms_interrupt = true;
                    s.ms_ipending = false;
                    gen_int = true;
                }
            }
            IntSource::Fifo => {
                if s.int_enable.rxdata_enable {
                    s.fifo_interrupt = true;
                    gen_int = true;
                } else {
                    s.fifo_ipending = true;
                }
            }
            IntSource::Ier => {
                gen_int = true;
            }
        }

        // Bochs raise_interrupt calls DEV_pic_raise_irq synchronously. The
        // deferred model coalesces to the LAST edge per drain window: a raise
        // supersedes a pending lower so a lower→raise sequence (e.g. an RBR read
        // then a freshly received byte before the next drain) nets HIGH, as in
        // Bochs — not the reverse. The PIC's raise/lower are already idempotent
        // (edge-latched on IRR), so emitting only the final edge is exact.
        if gen_int && (s.uses_qemu_uart() || s.modem_cntl.out2) {
            self.pending_irq_raise[port_idx] = true;
            self.pending_irq_lower[port_idx] = false;
        }
    }

    fn lower_interrupt(&mut self, port_idx: usize) {
        let s = &self.ports[port_idx];
        if !s.ls_interrupt
            && !s.ms_interrupt
            && !s.rx_interrupt
            && !s.tx_interrupt
            && !s.fifo_interrupt
        {
            // A pending lower supersedes a pending raise (last edge wins),
            // matching Bochs's synchronous DEV_pic_lower_irq ordering.
            self.pending_irq_lower[port_idx] = true;
            self.pending_irq_raise[port_idx] = false;
        }
    }

    // ========================================================================
    // RX FIFO enqueue (matching Bochs serial.cc rx_fifo_enq)
    // ========================================================================

    fn rx_fifo_enq(&mut self, port_idx: usize, data: u8) {
        if self.ports[port_idx].fifo_cntl.enable {
            if self.ports[port_idx].rx_fifo.len() >= FIFO_SIZE {
                self.ports[port_idx].line_status.overrun_error = true;
                self.raise_interrupt(port_idx, IntSource::RxLstat);
                return;
            }

            if self.ports[port_idx].uses_qemu_uart() {
                self.ports[port_idx].rx_fifo.push_back(data);
                self.update_qemu_receive_fifo(port_idx, false);
                return;
            }

            let reached_trigger = {
                let port = &mut self.ports[port_idx];
                port.rx_fifo.push_back(data);
                // Bochs serial.cc rx_fifo_enq: RXDATA fires only when the level
                // reaches EXACTLY the trigger (== 4/8/14). Trigger level 1
                // (rxtrigger 0, the switch default) fires on every byte. Using
                // `>=` would re-raise above the trigger and skip arming the
                // character-timeout one-shot.
                let reached_trigger = match port.fifo_cntl.rxtrigger {
                    1 => port.rx_fifo.len() == 4,
                    2 => port.rx_fifo.len() == 8,
                    3 => port.rx_fifo.len() == 14,
                    _ => true,
                };

                if reached_trigger {
                    // A receive-data interrupt supersedes a pending timeout.
                    port.fifo_timeout_delay_usec = None;
                    port.line_status.rxdata_ready = true;
                } else {
                    // Bochs arms a fresh one-shot for every byte below trigger.
                    port.fifo_timeout_delay_usec = Some(u64::from(port.databyte_usec) * 3);
                }
                port.fifo_timer_request_pending = true;

                reached_trigger
            };

            if reached_trigger {
                self.raise_interrupt(port_idx, IntSource::RxData);
            }
            return;
        }

        // Bochs serial.cc rx_fifo_enq (non-FIFO): an overrun raises RXLSTAT but
        // still falls through to overwrite RBR and raise RXDATA — the new byte
        // is delivered, not dropped.
        if self.ports[port_idx].line_status.rxdata_ready {
            self.ports[port_idx].line_status.overrun_error = true;
            self.raise_interrupt(port_idx, IntSource::RxLstat);
        }
        self.ports[port_idx].rxbuffer = data;
        self.ports[port_idx].line_status.rxdata_ready = true;
        self.raise_interrupt(port_idx, IntSource::RxData);
    }

    fn update_qemu_receive_fifo(&mut self, port_index: usize, clear_timeout: bool) {
        let port = &mut self.ports[port_index];
        let ready = port.fifo_cntl.enable && !port.rx_fifo.is_empty();
        port.line_status.rxdata_ready = ready;
        if clear_timeout {
            port.fifo_interrupt = false;
            port.fifo_ipending = false;
        }
        if !ready {
            port.line_status.break_int = false;
        }
        port.fifo_timeout_delay_usec = ready.then(|| u64::from(port.databyte_usec) * 4);
        port.fifo_timer_request_pending = true;
        self.sync_qemu_receive_irq(port_index);
    }

    fn sync_qemu_receive_irq(&mut self, port_index: usize) {
        let port = &mut self.ports[port_index];
        let trigger = usize::from(RX_FIFO_TRIGGERS[port.fifo_cntl.rxtrigger as usize]);
        let ready = port.line_status.rxdata_ready
            && (!port.fifo_cntl.enable || port.rx_fifo.len() >= trigger);
        port.rx_interrupt = ready && port.int_enable.rxdata_enable;
        port.rx_ipending = ready && !port.int_enable.rxdata_enable;
        self.sync_qemu_irq(port_index);
    }

    fn sync_qemu_irq(&mut self, port_index: usize) {
        if self.ports[port_index].interrupt_identification() & 1 == 0 {
            self.raise_interrupt(port_index, IntSource::Ier);
        } else {
            self.lower_interrupt(port_index);
        }
    }

    /// Whether a port's receiver takes one more host byte now.
    ///
    /// Bochs serial.cc `rx_timer` reads from the host source only while
    /// `(line_status.rxdata_ready == 0) || fifo_cntl.enable`. With the FIFO off
    /// that is this gate exactly. With it on, Bochs reads regardless and
    /// `rx_fifo_enq` drops a byte that finds the FIFO full, setting the
    /// overrun bit; here the byte is held until there is room instead
    /// (divergence D11). Named once so every host offer is gated the same way
    /// (R5).
    fn rx_has_room(&self, port_index: usize) -> bool {
        let port = &self.ports[port_index];
        if port.fifo_cntl.enable {
            port.rx_fifo.len() < FIFO_SIZE
        } else {
            !port.line_status.rxdata_ready
        }
    }

    /// Offer one host byte to a COM port's receiver, returning whether it was
    /// taken.
    ///
    /// A refusal is back-pressure, not an error: the receiver is full and the
    /// byte must be offered again once the guest has read from it. Bochs
    /// serial.cc `rx_timer` reads a host byte per character time, gated as
    /// `Self::rx_has_room` describes; there is no host serial descriptor to
    /// poll here, so the front end's queue is the source, the machine's input
    /// pump is the timer, and the gate is applied at the point of offer.
    /// Because a byte that finds the FIFO full is held rather than dropped
    /// (divergence D11), host input never overruns the modelled UART.
    ///
    /// In loopback mode the byte is taken and discarded, as `rx_timer`
    /// discards host input while `modem_cntl.local_loopback` is set: the
    /// receiver then carries only what the guest itself transmits, and that
    /// path still reaches `rx_fifo_enq`'s overrun as it does in Bochs.
    #[allow(dead_code)]
    #[must_use = "a refused byte never reached the guest and must be offered again"]
    pub fn receive_byte(&mut self, port_index: usize, data: u8) -> bool {
        if port_index >= self.num_ports || !self.rx_has_room(port_index) {
            return false;
        }
        if self.ports[port_index].modem_cntl.local_loopback {
            return true;
        }
        self.rx_fifo_enq(port_index, data);
        true
    }

    // ========================================================================
    // Register read handler (matching Bochs serial.cc read())
    // ========================================================================

    pub fn read(&mut self, port: IoPort, _io_len: u8) -> u32 {
        let port_idx = match self.port_for_addr(port) {
            Some(i) => i,
            None => return 0xFF,
        };
        let offset = port.get() & 0x07;

        // Use direct indexing instead of a long-lived mutable borrow to allow
        // calling self.lower_interrupt() within branches.
        match offset {
            REG_RBR_THR => {
                if self.ports[port_idx].line_cntl.dlab {
                    self.ports[port_idx].divisor_lsb as u32
                } else if self.ports[port_idx].uses_qemu_uart() {
                    let port = &mut self.ports[port_idx];
                    let data = if port.fifo_cntl.enable {
                        let data = port.rx_fifo.pop_front().unwrap_or(0);
                        self.update_qemu_receive_fifo(port_idx, true);
                        data
                    } else {
                        port.line_status.rxdata_ready = false;
                        port.line_status.break_int = false;
                        let data = port.rxbuffer;
                        self.sync_qemu_receive_irq(port_idx);
                        data
                    };
                    u32::from(data)
                } else {
                    let data = if self.ports[port_idx].fifo_cntl.enable {
                        // Any receive-data read cancels the outstanding timeout;
                        // a later byte below trigger starts a fresh one-shot.
                        self.ports[port_idx].fifo_timeout_delay_usec = None;
                        self.ports[port_idx].fifo_timer_request_pending = true;
                        let d = self.ports[port_idx].rx_fifo.pop_front().unwrap_or(0);
                        if self.ports[port_idx].rx_fifo.is_empty() {
                            self.ports[port_idx].line_status.rxdata_ready = false;
                            self.ports[port_idx].rx_interrupt = false;
                            self.ports[port_idx].rx_ipending = false;
                            self.ports[port_idx].fifo_interrupt = false;
                            self.ports[port_idx].fifo_ipending = false;
                        }
                        d
                    } else {
                        self.ports[port_idx].line_status.rxdata_ready = false;
                        self.ports[port_idx].rx_interrupt = false;
                        self.ports[port_idx].rx_ipending = false;
                        self.ports[port_idx].rxbuffer
                    };
                    self.lower_interrupt(port_idx);
                    data as u32
                }
            }

            REG_IER_DLM => {
                if self.ports[port_idx].line_cntl.dlab {
                    self.ports[port_idx].divisor_msb as u32
                } else {
                    u32::from(self.ports[port_idx].interrupt_enable_bits())
                }
            }

            REG_IIR_FCR => {
                let s = &self.ports[port_idx];
                let iir_val = s.interrupt_identification();
                if !s.uses_qemu_uart() || iir_val & 0x0F == 0x02 {
                    self.ports[port_idx].tx_interrupt = false;
                    self.lower_interrupt(port_idx);
                }
                iir_val as u32
            }

            REG_LCR => u32::from(self.ports[port_idx].line_control_bits()),

            REG_MCR => u32::from(self.ports[port_idx].modem_control_bits()),

            REG_LSR => {
                let val = self.ports[port_idx].line_status_bits();

                // Bochs serial.cc read() LSR clears only overrun/framing/break_int
                // (+ ls_interrupt/ls_ipending); parity_error and fifo_error persist.
                let s = &mut self.ports[port_idx];
                s.line_status.overrun_error = false;
                s.line_status.break_int = false;
                if s.uses_qemu_uart() {
                    let error = s.line_status.parity_error || s.line_status.framing_error;
                    s.ls_interrupt = error && s.int_enable.rxlstat_enable;
                    s.ls_ipending = error && !s.int_enable.rxlstat_enable;
                    self.sync_qemu_irq(port_idx);
                } else {
                    s.line_status.framing_error = false;
                    s.ls_interrupt = false;
                    s.ls_ipending = false;
                    self.lower_interrupt(port_idx);
                }
                val as u32
            }

            REG_MSR => {
                let s = &self.ports[port_idx];
                if s.uses_qemu_uart() && s.modem_cntl.local_loopback {
                    return (u32::from(s.modem_cntl.rts) << 4)
                        | (u32::from(s.modem_cntl.dtr) << 5)
                        | (u32::from(s.modem_cntl.out1) << 6)
                        | (u32::from(s.modem_cntl.out2) << 7);
                }
                let val = s.modem_status_bits();

                let s = &mut self.ports[port_idx];
                s.modem_status.delta_cts = false;
                s.modem_status.delta_dsr = false;
                s.modem_status.ri_trailedge = false;
                s.modem_status.delta_dcd = false;
                s.ms_interrupt = false;
                s.ms_ipending = false;

                self.lower_interrupt(port_idx);
                val as u32
            }

            REG_SCR => self.ports[port_idx].scratch as u32,

            _ => 0xFF,
        }
    }

    // ========================================================================
    // Register write handler (matching Bochs serial.cc write())
    // ========================================================================

    pub fn write(&mut self, port: IoPort, value: u32, _io_len: u8) {
        let port_idx = match self.port_for_addr(port) {
            Some(i) => i,
            None => return,
        };
        let offset = port.get() & 0x07;
        let val = value as u8;

        match offset {
            REG_RBR_THR => {
                let s = &mut self.ports[port_idx];
                if s.line_cntl.dlab {
                    // DLAB=1: write Divisor Latch LSB
                    s.divisor_lsb = val;
                    if s.uses_qemu_uart() {
                        s.update_qemu_baud_rate();
                    }
                } else {
                    // DLAB=0: write THR
                    let bitmask: u8 = 0xFF >> (3u8.saturating_sub(s.line_cntl.wordlen_sel));
                    let data = val & bitmask;

                    if s.line_status.thr_empty {
                        if s.fifo_cntl.enable && !s.modem_cntl.local_loopback {
                            s.tx_fifo.push_back(data);
                        } else {
                            s.thrbuffer = data;
                        }
                        s.line_status.thr_empty = false;

                        if s.line_status.tsr_empty {
                            // Move to shift register
                            if s.fifo_cntl.enable && !s.modem_cntl.local_loopback {
                                if let Some(byte) = s.tx_fifo.pop_front() {
                                    s.tsrbuffer = byte;
                                    s.line_status.thr_empty = s.tx_fifo.is_empty();
                                }
                            } else {
                                s.tsrbuffer = s.thrbuffer;
                                s.line_status.thr_empty = true;
                            }

                            if s.line_status.thr_empty {
                                self.raise_interrupt(port_idx, IntSource::TxHold);
                            }

                            let s = &mut self.ports[port_idx];
                            s.line_status.tsr_empty = false;

                            if s.modem_cntl.local_loopback {
                                // Loopback bypasses shift-register timing —
                                // Bochs serial.cc feeds the byte straight to RX.
                                let byte = s.tsrbuffer;
                                s.line_status.tsr_empty = true;
                                self.rx_fifo_enq(port_idx, byte);
                            } else {
                                // Bochs serial.cc: the shift-register byte is
                                // emitted by the TX timer after databyte_usec,
                                // not immediately — pacing THRE to the baud rate
                                // (activate_timer(tx_timer_index)).
                                let s = &mut self.ports[port_idx];
                                let delay = s.databyte_usec as u64;
                                s.tx_timer_delay_usec = Some(delay);
                                s.tx_timer_request_pending = true;
                            }
                        } else {
                            // TSR busy — clear TX interrupt, data queued
                            let s = &mut self.ports[port_idx];
                            s.tx_interrupt = false;
                            self.lower_interrupt(port_idx);
                        }
                    } else if s.fifo_cntl.enable {
                        // THR already busy, FIFO mode — queue the byte; the TX
                        // timer drains it. Bochs serial.cc drops on overflow.
                        if s.tx_fifo.len() < FIFO_SIZE {
                            s.tx_fifo.push_back(data);
                        }
                    }
                }
            }

            REG_IER_DLM => {
                let s = &mut self.ports[port_idx];
                if s.line_cntl.dlab {
                    // DLAB=1: write Divisor Latch MSB
                    s.divisor_msb = val;
                    if s.uses_qemu_uart() {
                        s.update_qemu_baud_rate();
                    }
                } else {
                    // DLAB=0: write IER
                    let new_rxdata = (val & 0x01) != 0;
                    let new_txhold = (val & 0x02) != 0;
                    let new_rxlstat = (val & 0x04) != 0;
                    let new_modstat = (val & 0x08) != 0;

                    // Bochs serial.cc IER write: each changed enable bit either
                    // promotes a pending source (→ gen_int, a single trailing
                    // raise) or demotes an active one (→ inline lower). Track both
                    // so the final raise/lower is conditional, not an
                    // unconditional pulse.
                    let mut gen_int = false;
                    let mut needs_lower = false;

                    // Modem status enable transition
                    if new_modstat && !s.int_enable.modstat_enable {
                        if s.ms_ipending {
                            s.ms_interrupt = true;
                            s.ms_ipending = false;
                            gen_int = true;
                        }
                    } else if !new_modstat && s.int_enable.modstat_enable && s.ms_interrupt {
                        s.ms_ipending = true;
                        s.ms_interrupt = false;
                        needs_lower = true;
                    }

                    // TX hold enable transition
                    if new_txhold && !s.int_enable.txhold_enable {
                        if s.line_status.thr_empty {
                            s.tx_interrupt = true;
                            gen_int = true;
                        }
                    } else if !new_txhold && s.int_enable.txhold_enable {
                        s.tx_interrupt = false;
                        needs_lower = true;
                    }

                    // RX data enable transition
                    if new_rxdata && !s.int_enable.rxdata_enable {
                        if s.fifo_ipending {
                            s.fifo_interrupt = true;
                            s.fifo_ipending = false;
                            gen_int = true;
                        }
                        if s.rx_ipending {
                            s.rx_interrupt = true;
                            s.rx_ipending = false;
                            gen_int = true;
                        }
                    } else if !new_rxdata && s.int_enable.rxdata_enable {
                        if s.rx_interrupt {
                            s.rx_ipending = true;
                            s.rx_interrupt = false;
                            needs_lower = true;
                        }
                        if s.fifo_interrupt {
                            s.fifo_ipending = true;
                            s.fifo_interrupt = false;
                            needs_lower = true;
                        }
                    }

                    // RX line status enable transition
                    if new_rxlstat && !s.int_enable.rxlstat_enable {
                        if s.ls_ipending {
                            s.ls_interrupt = true;
                            s.ls_ipending = false;
                            gen_int = true;
                        }
                    } else if !new_rxlstat && s.int_enable.rxlstat_enable && s.ls_interrupt {
                        s.ls_ipending = true;
                        s.ls_interrupt = false;
                        needs_lower = true;
                    }

                    s.int_enable.rxdata_enable = new_rxdata;
                    s.int_enable.txhold_enable = new_txhold;
                    s.int_enable.rxlstat_enable = new_rxlstat;
                    s.int_enable.modstat_enable = new_modstat;

                    // Order matches Bochs: demotions lower inline first, then a
                    // single raise if any promotion occurred, so a write that both
                    // promotes and demotes nets HIGH (the trailing raise wins).
                    if needs_lower {
                        self.lower_interrupt(port_idx);
                    }
                    if gen_int {
                        self.raise_interrupt(port_idx, IntSource::Ier);
                    }
                }
            }

            REG_IIR_FCR => {
                // FCR write (IIR is read-only)
                let s = &mut self.ports[port_idx];
                let new_enable = (val & 0x01) != 0;

                if s.uses_qemu_uart() {
                    let toggled = s.fifo_cntl.enable != new_enable;
                    s.fifo_cntl.enable = new_enable;
                    s.fifo_cntl.rxtrigger = val >> 6;
                    #[cfg(feature = "qemu-state")]
                    if let Some(runtime) = &mut s.qemu_uart {
                        runtime.fifo_dma_mode = val & 8 != 0;
                    }
                    if toggled || val & 0x04 != 0 {
                        s.tx_fifo.clear();
                        s.line_status.thr_empty = true;
                        s.tx_interrupt = s.int_enable.txhold_enable;
                    }
                    if toggled || val & 0x02 != 0 {
                        s.rx_fifo.clear();
                        self.update_qemu_receive_fifo(port_idx, true);
                    } else {
                        self.sync_qemu_receive_irq(port_idx);
                    }
                    return;
                }

                if new_enable && !s.fifo_cntl.enable {
                    // Enabling FIFOs
                    s.fifo_cntl.enable = true;
                    tracing::trace!("COM{}: FIFO enabled", port_idx + 1);
                } else if !new_enable && s.fifo_cntl.enable {
                    // Disabling FIFOs
                    s.fifo_cntl.enable = false;
                    s.rx_fifo.clear();
                    s.tx_fifo.clear();
                    tracing::trace!("COM{}: FIFO disabled", port_idx + 1);
                }

                // Reset RX FIFO (bit 1, self-clearing)
                if (val & 0x02) != 0 {
                    s.rx_fifo.clear();
                }
                // Reset TX FIFO (bit 2, self-clearing)
                if (val & 0x04) != 0 {
                    s.tx_fifo.clear();
                }

                s.fifo_cntl.rxtrigger = (val >> 6) & 0x03;
                let trigger = RX_FIFO_TRIGGERS[s.fifo_cntl.rxtrigger as usize] as usize;
                if !s.fifo_cntl.enable || s.rx_fifo.is_empty() || s.rx_fifo.len() >= trigger {
                    s.fifo_timeout_delay_usec = None;
                    s.fifo_timer_request_pending = true;
                }
            }

            REG_LCR => {
                let s = &mut self.ports[port_idx];
                let prev_dlab = s.line_cntl.dlab;

                s.line_cntl.wordlen_sel = val & 0x03;
                s.line_cntl.stopbits = (val & 0x04) != 0;
                s.line_cntl.parity_enable = (val & 0x08) != 0;
                s.line_cntl.evenparity_sel = (val & 0x10) != 0;
                s.line_cntl.stick_parity = (val & 0x20) != 0;
                s.line_cntl.break_cntl = (val & 0x40) != 0;
                s.line_cntl.dlab = (val & 0x80) != 0;

                // Bochs serial.cc: break in loopback mode
                let need_break_enq = s.modem_cntl.local_loopback && s.line_cntl.break_cntl;
                let check_dlab = prev_dlab && !s.line_cntl.dlab;
                if need_break_enq {
                    s.line_status.break_int = true;
                    s.line_status.framing_error = true;
                    self.rx_fifo_enq(port_idx, 0x00);
                }

                // When DLAB transitions from 1→0, recalculate baud rate and
                // databyte_usec (Bochs serial.cc).
                if self.ports[port_idx].uses_qemu_uart() {
                    self.ports[port_idx].update_qemu_baud_rate();
                } else if check_dlab {
                    let s = &mut self.ports[port_idx];
                    if let Some((new_baudrate, databyte_usec)) = serial_timing_from_registers(
                        s.divisor_lsb,
                        s.divisor_msb,
                        s.line_cntl.wordlen_sel,
                    ) {
                        if new_baudrate != s.baudrate {
                            s.baudrate = new_baudrate;
                            tracing::trace!(
                                "COM{}: baud rate set to {}",
                                port_idx + 1,
                                new_baudrate
                            );
                        }
                        s.databyte_usec = databyte_usec;
                        tracing::trace!("COM{}: databyte_usec={}", port_idx + 1, databyte_usec);
                    } else {
                        tracing::trace!("COM{}: ignoring invalid baud rate divisor", port_idx + 1);
                    }
                }
            }

            REG_MCR => {
                let s = &mut self.ports[port_idx];
                let prev_loopback = s.modem_cntl.local_loopback;

                s.modem_cntl.dtr = (val & 0x01) != 0;
                s.modem_cntl.rts = (val & 0x02) != 0;
                s.modem_cntl.out1 = (val & 0x04) != 0;
                s.modem_cntl.out2 = (val & 0x08) != 0;
                s.modem_cntl.local_loopback = (val & 0x10) != 0;

                // Bochs serial.cc: detect loopback transition
                let need_break_enq_mcr =
                    !prev_loopback && s.modem_cntl.local_loopback && s.line_cntl.break_cntl;
                let is_loopback = s.modem_cntl.local_loopback;
                if need_break_enq_mcr {
                    // Transition to loopback mode with break_cntl active
                    // Bochs serial.cc
                    s.line_status.break_int = true;
                    s.line_status.framing_error = true;
                    self.rx_fifo_enq(port_idx, 0x00);
                }

                if is_loopback {
                    let s = &mut self.ports[port_idx];
                    // Bochs serial.cc: Loopback MCR→MSR reflection
                    // Save previous MSR state before updating
                    let prev_cts = s.modem_status.cts;
                    let prev_dsr = s.modem_status.dsr;
                    let prev_ri = s.modem_status.ri;
                    let prev_dcd = s.modem_status.dcd;

                    // RTS → CTS, DTR → DSR, OUT1 → RI, OUT2 → DCD
                    s.modem_status.cts = s.modem_cntl.rts;
                    s.modem_status.dsr = s.modem_cntl.dtr;
                    s.modem_status.ri = s.modem_cntl.out1;
                    s.modem_status.dcd = s.modem_cntl.out2;

                    // Detect changes — set delta bits AND ms_ipending for each
                    if s.modem_status.cts != prev_cts {
                        s.modem_status.delta_cts = true;
                        s.ms_ipending = true;
                    }
                    if s.modem_status.dsr != prev_dsr {
                        s.modem_status.delta_dsr = true;
                        s.ms_ipending = true;
                    }
                    if s.modem_status.ri != prev_ri {
                        s.ms_ipending = true;
                    }
                    if !s.modem_status.ri && prev_ri {
                        s.modem_status.ri_trailedge = true;
                    }
                    if s.modem_status.dcd != prev_dcd {
                        s.modem_status.delta_dcd = true;
                        s.ms_ipending = true;
                    }

                    // Bochs always calls raise_interrupt here (it checks ms_ipending inside)
                    self.raise_interrupt(port_idx, IntSource::ModStat);
                } else if prev_loopback {
                    // Exiting loopback — restore CTS/DSR as "connected"
                    let s = &mut self.ports[port_idx];
                    s.modem_status.cts = true;
                    s.modem_status.dsr = true;
                    s.modem_status.ri = false;
                    s.modem_status.dcd = false;
                }
            }

            REG_LSR => {
                // LSR is mostly read-only. Writes are ignored per 16550 spec.
            }

            REG_MSR => {
                // MSR is read-only. Writes are ignored.
            }

            REG_SCR => {
                self.ports[port_idx].scratch = val;
            }

            _ => {}
        }
    }
}

#[cfg(feature = "std")]
impl crate::snapshot::SnapshotSection for BxSerialC {
    type Fault = crate::snapshot::PcSnapshotFault;
    type Restored = ();

    const TAG: rusty_box_core::snap::SectionTag =
        rusty_box_core::snap::SectionTag::new(crate::snapshot::SEC_SERIAL);

    /// Encoded byte length of the complete SERIAL v3 section payload.
    fn snapshot_len(&self) -> SnapResult<rusty_box_core::snap::SectionLength> {
        let len = (|| -> SnapResult<u64> {
            if self.num_ports > self.ports.len() {
                return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Serial(crate::snapshot::SerialSnapshotFault::LivePortCountExceedsControllerCapacity)));
            }
            checked_serial_count(self.num_ports)?;

            let mut len = SERIAL_SNAPSHOT_HEADER_LEN;
            for port in self.ports.iter().take(self.num_ports) {
                len = checked_snapshot_len_add(len, serial_port_snapshot_v3_len(port)?)?;
            }
            Ok(len)
        })()?;
        Ok(rusty_box_core::snap::SectionLength::new(len))
    }

    /// Streams the complete SERIAL v3 section payload without staging a
    /// payload buffer or changing host output/callback wiring.
    fn save<W: SnapWrite>(&self, writer: &mut W) -> SnapResult<(), W::Error> {
        self.snapshot_len()
            .map_err(crate::snapshot::SnapError::with_transport)?;
        writer.write_u32(SNAPSHOT_SECTION_VERSION)?;
        writer.write_u32(
            checked_serial_count(self.num_ports)
                .map_err(crate::snapshot::SnapError::with_transport)?,
        )?;

        for ((port, pending_irq_raise), pending_irq_lower) in self
            .ports
            .iter()
            .take(self.num_ports)
            .zip(self.pending_irq_raise.iter())
            .zip(self.pending_irq_lower.iter())
        {
            save_serial_port_snapshot_v3(port, *pending_irq_raise, *pending_irq_lower, writer)?;
        }
        Ok(())
    }

    /// Decodes the complete SERIAL v3 section payload. Timer owner validation
    /// and derived timing are deliberately deferred to the restore hooks.
    fn restore<R: SnapRead>(&mut self, reader: &mut R) -> SnapResult<(), R::Error> {
        if reader.read_u32()? != SNAPSHOT_SECTION_VERSION {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Serial(
                    crate::snapshot::SerialSnapshotFault::SectionVersionUnsupported,
                ),
            ));
        }
        let saved_num_ports = usize::try_from(reader.read_u32()?).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Serial(
                crate::snapshot::SerialSnapshotFault::PortCountDoesNotFitUsize,
            ))
        })?;
        if saved_num_ports != self.num_ports || saved_num_ports > self.ports.len() {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Serial(crate::snapshot::SerialSnapshotFault::ConfiguredPortCountDoesNotMatchLiveConfiguration)));
        }

        let mut slots = self
            .ports
            .iter_mut()
            .take(self.num_ports)
            .zip(self.pending_irq_raise.iter_mut())
            .zip(self.pending_irq_lower.iter_mut());
        for _ in 0..saved_num_ports {
            let ((port, pending_irq_raise), pending_irq_lower) = slots.next().ok_or_else(|| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::Serial(
                    crate::snapshot::SerialSnapshotFault::LivePortTopologyIncomplete,
                ))
            })?;
            let snapshot = SerialPortSnapshot::read(reader, port.base, port.irq)?;
            let restored_pending_irq_raise = snapshot.pending_irq_raise;
            let restored_pending_irq_lower = snapshot.pending_irq_lower;
            snapshot.apply_to(port);
            *pending_irq_raise = restored_pending_irq_raise;
            *pending_irq_lower = restored_pending_irq_lower;
        }

        Ok(())
    }
}

#[cfg(feature = "std")]
impl BxSerialC {
    /// Validates decoded FIFO-timeout and TX-shift handles after PC_SYSTEM
    /// owners have been restored. `validate_fifo` must reject non-SerialFifo(port)
    /// owners and `validate_tx` must reject non-SerialTx(port) owners.
    pub(crate) fn validate_snapshot_v3_timer_handles<F, G>(
        &self,
        mut validate_fifo: F,
        mut validate_tx: G,
    ) -> SnapResult<()>
    where
        F: FnMut(usize, usize) -> SnapResult<()>,
        G: FnMut(usize, usize) -> SnapResult<()>,
    {
        if self.num_ports > self.ports.len() {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Serial(
                    crate::snapshot::SerialSnapshotFault::LivePortCountExceedsControllerCapacity,
                ),
            ));
        }
        for (port_index, port) in self.ports.iter().take(self.num_ports).enumerate() {
            if let Some(handle) = port.fifo_timer_handle {
                validate_fifo(port_index, handle)?;
            }
            if let Some(handle) = port.tx_timer_handle {
                validate_tx(port_index, handle)?;
            }
        }
        Ok(())
    }

    /// Rebuilds deterministic UART timing once every section and timer owner
    /// has restored. It does not schedule timers or emit IRQ edges.
    pub(crate) fn after_restore_snapshot_v3(&mut self) -> SnapResult<()> {
        if self.num_ports > self.ports.len() {
            return Err(SnapError::Rejected(
                crate::snapshot::PcSnapshotFault::Serial(
                    crate::snapshot::SerialSnapshotFault::LivePortCountExceedsControllerCapacity,
                ),
            ));
        }
        for port in self.ports.iter_mut().take(self.num_ports) {
            let (baudrate, databyte_usec) = serial_timing_from_registers(
                port.divisor_lsb,
                port.divisor_msb,
                port.line_cntl.wordlen_sel,
            )
            .ok_or_else(|| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::Serial(
                    crate::snapshot::SerialSnapshotFault::DivisorOrLineFormatInvalid,
                ))
            })?;
            port.baudrate = baudrate;
            port.databyte_usec = databyte_usec;
        }
        Ok(())
    }
}

// ============================================================================
// Device-API conversion
//
// The UART's own logic is untouched: it still records interrupt transitions
// and timer deadlines in its internal latches, exactly as Bochs serial.cc
// does through its `s.` state. What changes is who drains them. Previously the
// central I/O dispatcher reached into the device afterwards to forward IRQs
// and to copy timer deadlines into a side table for later replay. Now the
// device drains its own latches into the capabilities it was handed, so the
// effects land during the access — the synchronous shape Bochs has.

impl BxSerialC {
    /// Timer id for a port's RX FIFO-timeout — Bochs serial.cc `fifo_timer`.
    #[inline]
    pub(crate) const fn fifo_timer_local(port_index: usize) -> u16 {
        (port_index as u16) * 2
    }

    /// Timer id for a port's TX shift register — Bochs serial.cc `tx_timer`.
    #[inline]
    pub(crate) const fn tx_timer_local(port_index: usize) -> u16 {
        (port_index as u16) * 2 + 1
    }

    #[inline]
    const fn timer_key(local: u16) -> TimerKey {
        TimerKey {
            device: DeviceKind::Serial,
            local,
        }
    }

    /// Deliver every interrupt transition the just-completed operation
    /// produced. Replaces the dispatcher's `forward_serial_irqs`.
    fn drain_irqs(&mut self, ctx: &mut DeviceCtx<'_>) {
        for (irq, level) in self.take_pending_irqs() {
            ctx.irq.set_level(IrqLine(irq), level);
        }
    }

    /// Apply the port's pending timer deadlines. A `None` update means the
    /// operation did not touch that deadline, which must leave an armed timer
    /// running rather than restarting it.
    fn drain_timers(&mut self, ctx: &mut DeviceCtx<'_>, port_index: usize) {
        if let Some(update) = self.take_fifo_timer_update(port_index) {
            let key = Self::timer_key(Self::fifo_timer_local(port_index));
            #[cfg(feature = "qemu-state")]
            if let Some(runtime) = &mut self.ports[port_index].qemu_uart {
                runtime.receive_deadline = update.map(|delay| {
                    runtime
                        .now(ctx.clock)
                        .saturating_add(delay.saturating_mul(1_000))
                });
            }
            match update {
                Some(delay_usec) => ctx.timers.arm_oneshot_usec(key, delay_usec),
                None => ctx.timers.cancel(key),
            }
        }
        if let Some(update) = self.take_tx_timer_update(port_index) {
            let key = Self::timer_key(Self::tx_timer_local(port_index));
            match update {
                Some(delay_usec) => ctx.timers.arm_oneshot_usec(key, delay_usec),
                None => ctx.timers.cancel(key),
            }
        }
    }

    /// Drain both latch kinds for whichever port an access addressed.
    fn drain_effects(&mut self, ctx: &mut DeviceCtx<'_>, port_index: Option<usize>) {
        self.drain_irqs(ctx);
        if let Some(index) = port_index {
            self.drain_timers(ctx, index);
        }
    }

    /// Drain latched work produced outside a port access or timer fire — a
    /// host byte delivered to the receive path leaves the same interrupt and
    /// FIFO-timeout state a guest-visible access would.
    pub(crate) fn drain_pending_effects(&mut self, ctx: &mut DeviceCtx<'_>, port_index: usize) {
        self.drain_effects(ctx, Some(port_index));
    }
}

impl PioDevice for BxSerialC {
    fn pio_read(&mut self, port: IoPort, len: IoLen, ctx: &mut DeviceCtx<'_>) -> u32 {
        let value = self.read(port, len.bytes());
        self.drain_effects(ctx, self.port_index_for_address(port));
        value
    }

    fn pio_write(&mut self, port: IoPort, value: u32, len: IoLen, ctx: &mut DeviceCtx<'_>) {
        self.write(port, value, len.bytes());
        self.drain_effects(ctx, self.port_index_for_address(port));
    }
}

impl TimedDevice for BxSerialC {
    /// `local` encodes the port and which of its two timers fired; see
    /// `BxSerialC::fifo_timer_local` and `BxSerialC::tx_timer_local`.
    ///
    /// Both are one-shots, so a coalesced multi-period expiry is serviced once
    /// — Bochs re-arms from inside the callback rather than accumulating.
    fn timer_fired(&mut self, local: u16, _fires: u32, ctx: &mut DeviceCtx<'_>) {
        let port_index = (local / 2) as usize;
        if local % 2 == 0 {
            // A timeout that finds the FIFO no longer eligible is a cancelled
            // callback; the device reports that and nothing else happens.
            let _asserted = self.fifo_timer_fired(port_index);
        } else {
            self.tx_timer_fired(port_index);
        }
        self.drain_effects(ctx, Some(port_index));
    }
}

// ============================================================================
// I/O port handler functions for the device infrastructure
#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;

    /// The port of register `offset` of the UART whose first port is `base`.
    fn reg(base: IoPort, offset: u16) -> IoPort {
        base.checked_add(offset)
            .expect("a UART's eight registers fit in the port space")
    }

    /// COM1's register `offset`.
    fn com1(offset: u16) -> IoPort {
        reg(COM_BASES[0], offset)
    }
    #[cfg(feature = "std")]
    use crate::snapshot::{SnapError, SnapshotReader, SnapshotSection, StreamError};

    #[cfg(feature = "std")]
    #[test]
    fn serial_snapshot_rejects_fifo_overflow() {
        // A snapshot claiming more buffered RX bytes than the 16-byte 16550
        // FIFO can hold is corrupt input and must be rejected before any
        // live state changes.
        let serial = BxSerialC::new(1);
        let mut saved = Vec::new();
        serial.save(&mut saved).unwrap();

        // Layout: header = version u32 + num_ports u32 (8 bytes); the first
        // port record starts with base u16 + irq u8 + 9 interrupt/pending
        // bools (12 bytes), placing the RX FIFO count u32 at offset 20.
        const RX_COUNT_OFFSET: usize = 8 + 12;
        saved[RX_COUNT_OFFSET..RX_COUNT_OFFSET + 4].copy_from_slice(&17u32.to_le_bytes());

        let mut target = BxSerialC::new(1);
        let mut reader = SnapshotReader::new(saved.as_slice(), saved.len() as u64).unwrap();
        let error = target.restore(&mut reader).unwrap_err();
        assert!(matches!(
            error,
            SnapError::Stream(StreamError::Length(
                rusty_box_core::snap::LengthFault::CountExceedsLimit { found: 17, limit }
            )) if limit.items() == 16
        ));
    }

    #[test]
    fn test_serial_creation() {
        let serial = BxSerialC::new(1);
        assert_eq!(serial.num_ports, 1);
        assert_eq!(serial.ports[0].base, IoPort::new(0x03F8));
        assert_eq!(serial.ports[0].irq, 4);
        assert_eq!(serial.port_index_for_address(IoPort::new(0x03F8)), Some(0));
        assert_eq!(serial.port_index_for_address(IoPort::new(0x02F8)), None);
    }

    #[test]
    fn test_scratch_register() {
        let mut serial = BxSerialC::new(1);
        // Write to scratch register
        serial.write(IoPort::new(0x03FF), 0xA5, 1); // base + 7 = SCR
        // Read it back
        assert_eq!(serial.read(IoPort::new(0x03FF), 1), 0xA5);
    }

    #[test]
    fn test_lsr_initial_state() {
        let mut serial = BxSerialC::new(1);
        let lsr = serial.read(IoPort::new(0x03FD), 1); // base + 5 = LSR
        // thr_empty(bit5) + tsr_empty(bit6) should be set
        assert_eq!(lsr & 0x60, 0x60);
    }

    #[test]
    fn test_iir_no_interrupt() {
        let mut serial = BxSerialC::new(1);
        let iir = serial.read(IoPort::new(0x03FA), 1); // base + 2 = IIR
        // ipending bit should be set (no interrupt)
        assert_eq!(iir & 0x01, 0x01);
    }

    #[test]
    fn test_divisor_latch() {
        let mut serial = BxSerialC::new(1);
        // Set DLAB=1 (LCR bit 7)
        serial.write(IoPort::new(0x03FB), 0x80, 1); // LCR = 0x80

        // Write divisor (12 = 9600 baud)
        serial.write(IoPort::new(0x03F8), 0x0C, 1); // DLL = 12
        serial.write(IoPort::new(0x03F9), 0x00, 1); // DLM = 0

        // Read back
        assert_eq!(serial.read(IoPort::new(0x03F8), 1), 0x0C);
        assert_eq!(serial.read(IoPort::new(0x03F9), 1), 0x00);

        // Clear DLAB
        serial.write(IoPort::new(0x03FB), 0x03, 1); // LCR = 0x03 (8-bit, no parity, 1 stop)
    }

    #[test]
    fn test_fifo_enable() {
        let mut serial = BxSerialC::new(1);
        // Enable FIFO
        serial.write(IoPort::new(0x03FA), 0x01, 1); // FCR = 0x01 (enable)
        // Read IIR — bits 7:6 should be 0xC0 (FIFO enabled)
        let iir = serial.read(IoPort::new(0x03FA), 1);
        assert_eq!(iir & 0xC0, 0xC0);
    }

    #[test]
    fn test_loopback() {
        let mut serial = BxSerialC::new(1);
        // Set 8-bit word length (LCR = 0x03)
        serial.write(IoPort::new(0x03FB), 0x03, 1);
        // Enable loopback (MCR bit 4) + OUT2 (bit 3) + DTR (bit 0) + RTS (bit 1)
        serial.write(IoPort::new(0x03FC), 0x1B, 1); // MCR = 0x1B

        // In loopback, RTS→CTS and DTR→DSR
        let msr = serial.read(IoPort::new(0x03FE), 1); // MSR
        assert_ne!(msr & 0x10, 0, "CTS should reflect RTS"); // CTS
        assert_ne!(msr & 0x20, 0, "DSR should reflect DTR"); // DSR

        // TX should loop to RX
        serial.write(IoPort::new(0x03F8), 0x42, 1); // Write THR
        let lsr = serial.read(IoPort::new(0x03FD), 1); // Check LSR
        assert_ne!(lsr & 0x01, 0, "rxdata_ready should be set"); // rxdata_ready

        // Read the looped-back data
        let data = serial.read(IoPort::new(0x03F8), 1);
        assert_eq!(data, 0x42);
    }

    #[test]
    fn test_thr_write_tx_output() {
        let mut serial = BxSerialC::new(1);
        // Set 8-bit word length (LCR = 0x03)
        serial.write(IoPort::new(0x03FB), 0x03, 1);
        // Write a byte to THR (not loopback, not FIFO)
        serial.write(IoPort::new(0x03F8), b'H' as u32, 1);
        serial.write(IoPort::new(0x03F8), b'i' as u32, 1);

        // Bochs serial.cc paces transmission: the shift register emits one byte
        // per TX-timer fire (databyte_usec), not immediately on the THR write.
        // Two queued bytes therefore need two fires before both reach output.
        assert!(serial.drain_tx_output(0).next().is_none());
        serial.tx_timer_fired(0);
        serial.tx_timer_fired(0);

        // Check TX output buffer
        let mut output = [0u8; 2];
        let mut i = 0;
        for b in serial.drain_tx_output(0) {
            output[i] = b;
            i += 1;
        }
        assert_eq!(i, 2);
        assert_eq!(&output, b"Hi");
    }

    #[test]
    fn thr_write_arms_tx_timer_and_defers_transmission() {
        let mut serial = BxSerialC::new(1);
        // 8-bit word (the reset default) at the default divisor=1 → 115200 baud.
        // Writing the already-default word length does not recompute the timing,
        // so databyte_usec stays at Bochs's reset default of 87 (serial.cc).
        serial.write(IoPort::new(0x03FB), 0x03, 1);
        serial.write(IoPort::new(0x03F8), b'X' as u32, 1);

        // The byte sits in the shift register — nothing transmitted yet — and
        // the TX timer is armed for one databyte_usec (Bochs activate_timer).
        assert!(serial.drain_tx_output(0).next().is_none());
        assert_eq!(serial.take_tx_timer_update(0), Some(Some(87)));
        // The pending request is one-shot; nothing new until the next arm.
        assert_eq!(serial.take_tx_timer_update(0), None);

        // The timer fire performs the actual transmission.
        serial.tx_timer_fired(0);
        assert_eq!(serial.drain_tx_output(0).collect::<Vec<_>>(), vec![b'X']);
        // Nothing more queued ⇒ no re-arm.
        assert_eq!(serial.take_tx_timer_update(0), None);
    }

    #[test]
    fn test_msr_initial_connected() {
        let mut serial = BxSerialC::new(1);
        let msr = serial.read(IoPort::new(0x03FE), 1); // MSR
        // CTS and DSR should be set (simulated connected device)
        assert_ne!(msr & 0x10, 0, "CTS should be set");
        assert_ne!(msr & 0x20, 0, "DSR should be set");
    }

    #[test]
    fn serial_configured_ports_keep_fifo_owner_handles() {
        let mut serial = BxSerialC::new(4);

        assert_eq!(serial.configured_port_count(), 4);
        for port_index in 0..serial.configured_port_count() {
            assert_eq!(serial.fifo_timer_handle(port_index), None);
            serial.set_fifo_timer_handle(port_index, Some(100 + port_index));
            assert_eq!(serial.fifo_timer_handle(port_index), Some(100 + port_index));
        }
    }

    fn fifo_serial_with_four_byte_trigger() -> BxSerialC {
        let mut serial = BxSerialC::new(1);
        serial.write(com1(REG_IIR_FCR), 0x41, 1);
        serial.write(com1(REG_MCR), 0x08, 1);
        serial.write(com1(REG_IER_DLM), 0x01, 1);
        let _ = serial.take_pending_irqs().count();
        serial
    }

    #[test]
    fn serial_fifo_timeout_uses_three_character_deadline() {
        let mut serial = fifo_serial_with_four_byte_trigger();

        assert!(serial.receive_byte(0, 0x11), "an empty FIFO has room");

        assert_eq!(serial.fifo_timeout_delay_usec(0), Some(3 * 87));
        assert_eq!(serial.read(com1(REG_IIR_FCR), 1) & 0x01, 0x01);

        let _ = serial.take_pending_irqs().count();
        assert!(serial.fifo_timer_fired(0));
        let mut irqs = serial.take_pending_irqs();
        assert_eq!(irqs.next(), Some((COM_IRQS[0], true)));
        assert_eq!(irqs.next(), None);
        assert_eq!(serial.fifo_timeout_delay_usec(0), None);
        assert_eq!(serial.read(com1(REG_IIR_FCR), 1) & 0x0E, 0x0C);
    }

    #[test]
    fn serial_fifo_byte_rearms_three_character_timeout() {
        let mut serial = fifo_serial_with_four_byte_trigger();

        assert!(serial.receive_byte(0, 0x11), "an empty FIFO has room");
        assert_eq!(serial.fifo_timeout_delay_usec(0), Some(3 * 87));

        assert!(serial.receive_byte(0, 0x22), "one byte in, fifteen to go");
        assert_eq!(serial.fifo_timeout_delay_usec(0), Some(3 * 87));
        assert_eq!(serial.read(com1(REG_IIR_FCR), 1) & 0x01, 0x01);
    }

    #[test]
    fn serial_fifo_trigger_cancels_timeout() {
        let mut serial = fifo_serial_with_four_byte_trigger();

        for byte in 0..4 {
            assert!(serial.receive_byte(0, byte), "byte {byte} fits in the FIFO");
        }

        assert_eq!(serial.fifo_timeout_delay_usec(0), None);
        assert!(!serial.fifo_timer_fired(0));
        assert_eq!(serial.read(com1(REG_IIR_FCR), 1) & 0x0E, 0x04);
    }

    #[test]
    fn serial_fifo_drain_cancels_timeout() {
        let mut serial = fifo_serial_with_four_byte_trigger();

        assert!(serial.receive_byte(0, 0x11), "an empty FIFO has room");
        assert_eq!(serial.fifo_timeout_delay_usec(0), Some(3 * 87));

        assert_eq!(serial.read(com1(REG_RBR_THR), 1), 0x11);
        assert_eq!(serial.fifo_timeout_delay_usec(0), None);
        assert!(!serial.fifo_timer_fired(0));
        assert_eq!(serial.read(com1(REG_IIR_FCR), 1) & 0x01, 0x01);
    }

    #[test]
    fn serial_rx_trigger_raises_only_at_exact_level() {
        // Bochs serial.cc rx_fifo_enq raises RXDATA when the FIFO level reaches
        // EXACTLY the trigger (4 here), then arms the character-timeout one-shot
        // for every byte above it — it does not re-raise. The old `>=` compare
        // re-raised on every byte at/above the trigger and never re-armed.
        let mut serial = fifo_serial_with_four_byte_trigger();

        // Three bytes: below the trigger — no RXDATA, timeout armed.
        for b in 0..3u8 {
            assert!(serial.receive_byte(0, b), "byte {b} fits in the FIFO");
        }
        assert_eq!(
            serial.take_pending_irqs().count(),
            0,
            "below trigger: no IRQ"
        );
        assert_eq!(serial.fifo_timeout_delay_usec(0), Some(3 * 87));

        // Fourth byte hits the trigger exactly — one RXDATA raise, timeout gone.
        assert!(serial.receive_byte(0, 3), "the fourth byte fits");
        let mut irqs = serial.take_pending_irqs();
        assert_eq!(irqs.next(), Some((COM_IRQS[0], true)));
        assert_eq!(irqs.next(), None);
        drop(irqs);
        assert_eq!(serial.fifo_timeout_delay_usec(0), None);

        // Fifth byte is above the trigger — no re-raise, timeout re-armed.
        assert!(serial.receive_byte(0, 4), "the fifth byte fits");
        assert_eq!(
            serial.take_pending_irqs().count(),
            0,
            "above trigger: no re-raise"
        );
        assert_eq!(serial.fifo_timeout_delay_usec(0), Some(3 * 87));
    }

    #[test]
    fn serial_non_fifo_overrun_overwrites_rbr_and_raises_rxdata() {
        // Bochs serial.cc rx_fifo_enq (non-FIFO): a byte arriving while RBR is
        // still full sets overrun_error AND falls through to overwrite RBR and
        // raise RXDATA — the new byte is delivered, not dropped. Loopback and
        // the modem-status paths still reach it that way, so it is asserted
        // where it lives rather than through `receive_byte`, which applies
        // rx_timer's gate and never lets a host byte overrun.
        let mut serial = BxSerialC::new(1);
        let base = COM_BASES[0];
        serial.write(reg(base, REG_LCR), 0x03, 1); // 8-bit word
        serial.write(reg(base, REG_MCR), 0x08, 1); // OUT2 gates the IRQ line
        serial.write(reg(base, REG_IER_DLM), 0x01, 1); // enable RXDATA interrupt
        let _ = serial.take_pending_irqs().count();

        assert!(serial.receive_byte(0, b'A'), "an empty RBR has room");
        let mut irqs = serial.take_pending_irqs();
        assert_eq!(irqs.next(), Some((COM_IRQS[0], true)));
        drop(irqs);

        // A host byte offered while RBR is still full is REFUSED, so the
        // front end holds it instead of losing 'A' — Bochs rx_timer reads
        // nothing from the host source in exactly this state.
        assert!(
            !serial.receive_byte(0, b'B'),
            "an unread RBR must refuse the next host byte, not overwrite it"
        );

        // Second byte without draining RBR, on the path that still bursts:
        // overrun.
        serial.rx_fifo_enq(0, b'B');
        // A fresh RXDATA raise fired for the overwriting byte.
        assert_eq!(serial.take_pending_irqs().next(), Some((COM_IRQS[0], true)));
        // overrun_error is reported (LSR bit 1) before the read clears it.
        assert_ne!(
            serial.read(reg(base, REG_LSR), 1) & 0x02,
            0,
            "overrun_error set"
        );
        // RBR now holds the NEW byte, not the stale 'A'.
        assert_eq!(serial.read(reg(base, REG_RBR_THR), 1), u32::from(b'B'));
    }

    #[test]
    fn a_full_receive_fifo_refuses_a_host_byte_rather_than_overrunning() {
        // Bochs serial.cc rx_fifo_enq drops a byte offered to a full FIFO and
        // sets only the overrun bit. Offering through `receive_byte` reports
        // the refusal instead, which is what lets a front end hold the byte
        // until the guest has read one out.
        let mut serial = BxSerialC::new(1);
        let base = COM_BASES[0];
        serial.write(reg(base, REG_LCR), 0x03, 1);
        serial.write(reg(base, REG_IIR_FCR), 0x01, 1); // enable the receive FIFO

        for i in 0..FIFO_SIZE {
            assert!(
                serial.receive_byte(0, i as u8),
                "byte {i} fits in a 16-entry FIFO"
            );
        }
        assert!(
            !serial.receive_byte(0, 0xFF),
            "the seventeenth byte must be refused, not dropped"
        );
        assert_eq!(
            serial.read(reg(base, REG_LSR), 1) & 0x02,
            0,
            "a held host byte raises no overrun, where Bochs would drop it and set OE"
        );

        // One read makes room for exactly one more.
        assert_eq!(serial.read(reg(base, REG_RBR_THR), 1), 0);
        assert!(serial.receive_byte(0, 0xFF), "a drained slot takes a byte");
    }

    /// Bochs serial.cc `rx_timer` reads host input in loopback mode and
    /// discards it: the receiver belongs to the guest's own transmitter then,
    /// and a host byte mixed into what it loops back would be a byte it never
    /// sent.
    #[test]
    fn host_input_is_discarded_while_the_guest_loops_back() {
        let mut serial = BxSerialC::new(1);
        let base = COM_BASES[0];
        serial.write(reg(base, REG_LCR), 0x03, 1);
        serial.write(reg(base, REG_MCR), 0x10, 1); // local loopback

        assert!(
            serial.receive_byte(0, 0x41),
            "the byte is taken, as Bochs reads it"
        );
        assert_eq!(
            serial.read(reg(base, REG_LSR), 1) & 0x01,
            0,
            "nothing reached the receiver"
        );
    }

    #[test]
    fn serial_lsr_read_keeps_parity_and_fifo_error() {
        // Bochs serial.cc read() LSR clears overrun/framing/break_int but leaves
        // parity_error and fifo_error latched.
        let mut serial = BxSerialC::new(1);
        serial.ports[0].line_status.parity_error = true;
        serial.ports[0].line_status.fifo_error = true;
        serial.ports[0].line_status.overrun_error = true;

        let lsr = serial.read(com1(REG_LSR), 1);
        assert_ne!(lsr & 0x02, 0, "OE reported");
        assert_ne!(lsr & 0x04, 0, "PE reported");
        assert_ne!(lsr & 0x80, 0, "FIFO error reported");

        assert!(
            !serial.ports[0].line_status.overrun_error,
            "overrun cleared on read"
        );
        assert!(serial.ports[0].line_status.parity_error, "PE persists");
        assert!(
            serial.ports[0].line_status.fifo_error,
            "fifo_error persists"
        );
    }

    #[cfg(feature = "std")]
    #[test]
    fn serial_snapshot_resumes_partial_fifo_and_irq_state() {
        let mut serial = BxSerialC::new(1);
        let base = COM_BASES[0];

        serial.set_fifo_timer_handle(0, Some(73));
        serial.write(reg(base, REG_LCR), 0x9B, 1);
        serial.write(reg(base, REG_RBR_THR), 12, 1);
        serial.write(reg(base, REG_IER_DLM), 0, 1);
        serial.write(reg(base, REG_LCR), 0x1B, 1);
        serial.write(reg(base, REG_IIR_FCR), 0x41, 1);
        serial.write(reg(base, REG_MCR), 0x0B, 1);
        serial.write(reg(base, REG_IER_DLM), 0x0F, 1);
        assert_eq!(serial.read(reg(base, REG_IIR_FCR), 1) & 0x0E, 0x02);

        for byte in [0x10u8, 0x11, 0x12] {
            assert!(serial.receive_byte(0, byte), "byte {byte:#04x} fits");
        }
        assert_eq!(serial.read(reg(base, REG_RBR_THR), 1), 0x10);
        assert!(serial.receive_byte(0, 0x13), "a drained slot takes a byte");

        // THR writes still drive the TX-hold interrupt raise (first byte frees
        // the hold register) and lower (second byte finds the shift register
        // busy) that this test snapshots. Under Bochs timing the shift register
        // drains on the TX timer, not immediately, so stage the exact TX buffer
        // contents the snapshot should capture rather than relying on an
        // instant transmit.
        serial.write(reg(base, REG_RBR_THR), b'a' as u32, 1);
        serial.write(reg(base, REG_RBR_THR), b'b' as u32, 1);
        serial.write(reg(base, REG_RBR_THR), b'c' as u32, 1);
        serial.write(reg(base, REG_RBR_THR), b'd' as u32, 1);

        let port = &mut serial.ports[0];
        port.tx_output.clear();
        for b in [b'b', b'c', b'd'] {
            port.tx_output.push_back(b);
        }
        port.tx_fifo.clear();
        for b in [0x21u8, 0x22, 0x23] {
            port.tx_fifo.push_back(b);
        }

        assert_eq!(serial.fifo_timeout_delay_usec(0), Some(3_123));
        // The last TX-hold edge here was a lower (writing 'b' found the shift
        // register busy and cleared tx_interrupt with no other source active);
        // it supersedes the earlier raise, so only a lower stays pending.
        assert!(!serial.pending_irq_raise[0]);
        assert!(serial.pending_irq_lower[0]);

        let mut saved = Vec::new();
        serial.save(&mut saved).unwrap();
        assert_eq!(saved.len() as u64, serial.snapshot_len().unwrap().bytes());

        // Move the live port away from the saved one in every field the
        // restore is checked on.
        let drained: Vec<u32> = (0..3)
            .map(|_| serial.read(reg(base, REG_RBR_THR), 1))
            .collect();
        assert_eq!(drained, vec![0x11, 0x12, 0x13]);
        serial.write(reg(base, REG_LCR), 0x03, 1);
        serial.write(reg(base, REG_IER_DLM), 0, 1);
        serial.write(reg(base, REG_MCR), 0, 1);
        serial.write(reg(base, REG_SCR), 0xFF, 1);
        assert!(
            serial.receive_byte(0, 0xEE),
            "the drained receiver takes a byte"
        );

        let mut reader = SnapshotReader::new(saved.as_slice(), saved.len() as u64).unwrap();
        serial.restore(&mut reader).unwrap();
        serial.after_restore_snapshot_v3().unwrap();

        assert_eq!(serial.fifo_timer_handle(0), Some(73));
        assert_eq!(serial.ports[0].baudrate, 9_600);
        assert_eq!(serial.ports[0].databyte_usec, 1_041);
        assert_eq!(serial.read(reg(base, REG_LCR), 1), 0x1B);
        assert_eq!(serial.read(reg(base, REG_IER_DLM), 1), 0x0F);
        assert_eq!(serial.read(reg(base, REG_MCR), 1), 0x0B);
        assert_eq!(serial.read(reg(base, REG_SCR), 1), 0);
        assert_eq!(
            serial.ports[0].tx_fifo.iter().collect::<Vec<_>>(),
            vec![0x21, 0x22, 0x23]
        );
        assert_eq!(serial.fifo_timeout_delay_usec(0), Some(3_123));
        assert_eq!(serial.take_fifo_timer_update(0), Some(Some(3_123)));

        assert_eq!(serial.read(reg(base, REG_RBR_THR), 1), 0x11);
        assert_eq!(serial.read(reg(base, REG_RBR_THR), 1), 0x12);
        assert_eq!(serial.read(reg(base, REG_RBR_THR), 1), 0x13);
        assert_eq!(serial.fifo_timeout_delay_usec(0), None);
        assert_eq!(
            serial.drain_tx_output(0).collect::<Vec<_>>(),
            vec![b'b', b'c', b'd']
        );
        assert_eq!(
            serial.take_pending_irqs().collect::<Vec<_>>(),
            vec![(COM_IRQS[0], false)]
        );
    }

    #[test]
    fn serial_lower_then_raise_in_one_window_nets_raise() {
        // Regression for the batched-IRQ chronology bug: an RBR read (lower)
        // followed by a freshly received byte (raise) before the next drain must
        // net the line HIGH, matching Bochs's synchronous DEV_pic_* ordering.
        // The old two-boolean drain emitted raise-before-lower and stalled the
        // guest on the last byte.
        let mut serial = BxSerialC::new(1);
        let base = COM_BASES[0];
        serial.write(reg(base, REG_LCR), 0x03, 1); // 8-bit word
        serial.write(reg(base, REG_MCR), 0x08, 1); // OUT2 gates the IRQ line
        serial.write(reg(base, REG_IER_DLM), 0x01, 1); // enable RXDATA interrupt (non-FIFO)
        let _ = serial.take_pending_irqs().count();

        // A byte arrives and raises RXDATA.
        assert!(serial.receive_byte(0, 0xAA), "an empty RBR has room");
        assert_eq!(serial.take_pending_irqs().next(), Some((COM_IRQS[0], true)));

        // Guest reads it (lowers), then a new byte arrives (raises) — both before
        // the next drain. Net must be a single raise, not a raise+lower pulse.
        assert_eq!(serial.read(reg(base, REG_RBR_THR), 1), 0xAA);
        assert!(serial.receive_byte(0, 0xBB), "the read emptied RBR");
        assert_eq!(
            serial.take_pending_irqs().collect::<Vec<_>>(),
            vec![(COM_IRQS[0], true)]
        );
    }

    #[test]
    fn serial_ier_enable_without_pending_source_raises_nothing() {
        // Bochs serial.cc IER write raises only on an actual promotion. Enabling
        // RXDATA with nothing pending must not queue a spurious raise (the old
        // code pulsed raise+lower unconditionally).
        let mut serial = BxSerialC::new(1);
        let base = COM_BASES[0];
        serial.write(reg(base, REG_LCR), 0x03, 1);
        serial.write(reg(base, REG_MCR), 0x08, 1); // OUT2
        let _ = serial.take_pending_irqs().count();

        // Enable RXDATA with no rx_ipending/fifo_ipending pending — no promotion,
        // so no raise should be queued.
        serial.write(reg(base, REG_IER_DLM), 0x01, 1);
        assert_eq!(
            serial.take_pending_irqs().count(),
            0,
            "IER enable with no pending source raises nothing"
        );
    }
}
