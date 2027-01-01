//! QEMU 11.2 VMState for the 16550A ISA COM1 UART.

use rusty_box_core::snap::qemu::{
    DeviceSection, DeviceSubsection, MigrationSectionVersion, SectionReader,
};
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};

use super::wire::Wire;
use super::{
    PcStateFault, PcStateResult, QemuVirtualClockDeadline, check_subsection, read_subsection,
    write_subsection,
};

const SERIAL: &[u8] = b"serial";
const TX_INTERRUPT: &[u8] = b"serial/thr_ipending";
const TRANSMITTER: &[u8] = b"serial/tsr";
const RECEIVE_FIFO: &[u8] = b"serial/recv_fifo";
const TRANSMIT_FIFO: &[u8] = b"serial/xmit_fifo";
const RECEIVE_TIMER: &[u8] = b"serial/fifo_timeout_timer";
const RECEIVE_TIMEOUT: &[u8] = b"serial/timeout_ipending";
const MODEM_POLL: &[u8] = b"serial/poll";
const FIFO_CAPACITY: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcSerialField {
    TransmitInterrupt,
    ReceiveTimeout,
    ModemPolling,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcSerialTimer {
    ReceiveFifo,
    ModemPoll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PcSerialFault {
    #[error("serial {field:?} has invalid saved value {found}")]
    Flag { field: PcSerialField, found: i32 },
    #[error("serial FIFO has invalid head {head} or length {length}")]
    Fifo { head: u32, length: u32 },
    #[error("serial timer {timer:?} has invalid deadline {found}")]
    Deadline { timer: PcSerialTimer, found: i64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PcSerialRestoreFault {
    #[error("QEMU COM1 restore requires a single configured UART")]
    Topology,
    #[error("the destination COM1 UART has scheduled or queued work")]
    DestinationBusy,
    #[error("QEMU COM1 has a transmit operation pending on its host backend")]
    TransmitPending,
    #[error("QEMU COM1 has active host modem polling")]
    ModemPoll,
    #[error("QEMU COM1 receive data disagrees with its FIFO and line status")]
    ReceiveState,
    #[error("QEMU COM1 has unsupported interrupt, modem or FIFO register bits")]
    Registers,
    #[error(
        "QEMU COM1 interrupt identification {found:#x} differs from restored sources {expected:#x}"
    )]
    InterruptIdentity { expected: u8, found: u8 },
    #[error("QEMU COM1 output differs from the saved PIC IRQ4 level")]
    IrqLevel,
    #[error("the QEMU COM1 receive timer cannot be represented by the destination scheduler")]
    Timer,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PcSerialCaptureFault {
    #[error("COM1 is outside the restored QEMU UART profile")]
    Profile,
    #[error("COM1 has pending scheduler or interrupt work")]
    PendingWork,
    #[error("COM1 has pending guest transmission")]
    TransmitPending,
    #[error("COM1 has active modem loopback")]
    ModemLoopback,
    #[error("COM1's receive deadline is outside the QEMU clock range")]
    ReceiveDeadline,
    #[error("COM1 interrupt identification disagrees with the saved IRQ4 line")]
    InterruptLevel,
}

wire_state! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct SerialRegisters {
        pub(crate) divisor: u16,
        pub(crate) receive: u8,
        pub(crate) enable: u8,
        pub(crate) identify: u8,
        pub(crate) line_control: u8,
        pub(crate) modem_control: u8,
        pub(crate) line_status: u8,
        pub(crate) modem_status: u8,
        pub(crate) scratch: u8,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SerialFifo {
    data: [u8; FIFO_CAPACITY],
    head: u32,
    length: u32,
}

impl SerialFifo {
    fn read_checked<R: SnapRead>(source: &mut SectionReader<R>) -> PcStateResult<Self, R::Error> {
        let fifo = <Self as Wire>::read(source)?;
        if fifo.head >= FIFO_CAPACITY as u32 || fifo.length > FIFO_CAPACITY as u32 {
            return Err(serial_fault(PcSerialFault::Fifo {
                head: fifo.head,
                length: fifo.length,
            }));
        }
        Ok(fifo)
    }

    fn logical(self) -> impl Iterator<Item = u8> {
        (0..self.length).map(move |offset| self.data[(self.head + offset) as usize % FIFO_CAPACITY])
    }
}

impl Wire for SerialFifo {
    fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        self.data.write(target)?;
        self.head.write(target)?;
        self.length.write(target)
    }

    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> StreamResult<R::Error, Self> {
        Ok(Self {
            data: Wire::read(source)?,
            head: source.read_be_u32()?,
            length: source.read_be_u32()?,
        })
    }
}

wire_state! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct SerialTransmitter {
        retries: u32,
        holding: u8,
        shift: u8,
    }
}

wire_state! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct SerialModemPoll {
        mode: i32,
        deadline: i64,
    }
}

/// The saved ISA COM1 registers and migration subsections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PcSerialState {
    version: MigrationSectionVersion,
    pub(crate) registers: SerialRegisters,
    pub(crate) fifo_control: u8,
    transmit_interrupt: Option<bool>,
    transmitter: Option<SerialTransmitter>,
    receive_fifo: Option<SerialFifo>,
    transmit_fifo: Option<SerialFifo>,
    receive_timer: Option<i64>,
    receive_timeout: Option<bool>,
    modem_poll: Option<SerialModemPoll>,
}

pub(crate) struct SerialMigrationLatches {
    pub(crate) receive_deadline: Option<i64>,
    pub(crate) receive_timeout: bool,
    pub(crate) transmit_interrupt: bool,
    pub(crate) modem_poll_parked: bool,
}

impl PcSerialState {
    pub(crate) fn capture(
        registers: SerialRegisters,
        fifo_control: u8,
        received: impl ExactSizeIterator<Item = u8>,
        latches: SerialMigrationLatches,
    ) -> Self {
        let length = received.len() as u32;
        let mut data = [0; FIFO_CAPACITY];
        for (slot, byte) in data.iter_mut().zip(received) {
            *slot = byte;
        }
        Self {
            version: MigrationSectionVersion::from_wire(3),
            registers,
            fifo_control,
            transmit_interrupt: Some(latches.transmit_interrupt),
            transmitter: None,
            receive_fifo: (length != 0).then_some(SerialFifo {
                data,
                head: 0,
                length,
            }),
            transmit_fifo: None,
            receive_timer: latches.receive_deadline,
            receive_timeout: latches.receive_timeout.then_some(true),
            modem_poll: latches.modem_poll_parked.then_some(SerialModemPoll {
                mode: 0,
                deadline: -1,
            }),
        }
    }

    pub const fn scratch(&self) -> u8 {
        self.registers.scratch
    }

    pub(super) const fn version(&self) -> MigrationSectionVersion {
        self.version
    }

    pub(super) fn read<R: SnapRead>(
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        if section.instance().wire() != 0 {
            return Err(SnapError::Rejected(PcStateFault::SectionInstance {
                section: *section,
            }));
        }
        let version = section.version();
        if !matches!(version.wire(), 2 | 3) {
            return Err(SnapError::Rejected(PcStateFault::SectionVersion {
                section: *section,
                expected: MigrationSectionVersion::from_wire(3),
            }));
        }
        let mut state = Self {
            version,
            registers: SerialRegisters::read(source)?,
            fifo_control: if version.wire() == 3 {
                source.read_u8()?
            } else {
                0
            },
            transmit_interrupt: None,
            transmitter: None,
            receive_fifo: None,
            transmit_fifo: None,
            receive_timer: None,
            receive_timeout: None,
            modem_poll: None,
        };
        while let Some(subsection) = read_subsection(source, SERIAL)? {
            match subsection.name().as_bytes() {
                TX_INTERRUPT => {
                    check_unique(&state.transmit_interrupt, subsection)?;
                    state.transmit_interrupt =
                        Some(read_flag(source, PcSerialField::TransmitInterrupt)?);
                }
                TRANSMITTER => {
                    check_unique(&state.transmitter, subsection)?;
                    state.transmitter = Some(SerialTransmitter::read(source)?);
                }
                RECEIVE_FIFO => {
                    check_unique(&state.receive_fifo, subsection)?;
                    state.receive_fifo = Some(SerialFifo::read_checked(source)?);
                }
                TRANSMIT_FIFO => {
                    check_unique(&state.transmit_fifo, subsection)?;
                    state.transmit_fifo = Some(SerialFifo::read_checked(source)?);
                }
                RECEIVE_TIMER => {
                    check_unique(&state.receive_timer, subsection)?;
                    let deadline = i64::read(source)?;
                    check_deadline(PcSerialTimer::ReceiveFifo, deadline)?;
                    state.receive_timer = Some(deadline);
                }
                RECEIVE_TIMEOUT => {
                    check_unique(&state.receive_timeout, subsection)?;
                    state.receive_timeout = Some(read_flag(source, PcSerialField::ReceiveTimeout)?);
                }
                MODEM_POLL => {
                    check_unique(&state.modem_poll, subsection)?;
                    let poll = SerialModemPoll::read(source)?;
                    if !matches!(poll.mode, 0 | 1) {
                        return Err(serial_fault(PcSerialFault::Flag {
                            field: PcSerialField::ModemPolling,
                            found: poll.mode,
                        }));
                    }
                    check_deadline(PcSerialTimer::ModemPoll, poll.deadline)?;
                    state.modem_poll = Some(poll);
                }
                _ => {
                    return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                        subsection,
                    }));
                }
            }
        }
        Ok(state)
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        self.registers.write(target)?;
        if self.version.wire() == 3 {
            self.fifo_control.write(target)?;
        }
        if let Some(value) = self.transmit_interrupt {
            write_subsection(target, TX_INTERRUPT, 1, &i32::from(value))?;
        }
        if let Some(value) = &self.transmitter {
            write_subsection(target, TRANSMITTER, 1, value)?;
        }
        if let Some(value) = &self.receive_fifo {
            write_subsection(target, RECEIVE_FIFO, 1, value)?;
        }
        if let Some(value) = &self.transmit_fifo {
            write_subsection(target, TRANSMIT_FIFO, 1, value)?;
        }
        if let Some(value) = &self.receive_timer {
            write_subsection(target, RECEIVE_TIMER, 1, value)?;
        }
        if let Some(value) = self.receive_timeout {
            write_subsection(target, RECEIVE_TIMEOUT, 1, &i32::from(value))?;
        }
        if let Some(value) = &self.modem_poll {
            write_subsection(target, MODEM_POLL, 1, value)?;
        }
        Ok(())
    }

    pub fn received_bytes(&self) -> impl Iterator<Item = u8> {
        self.receive_fifo.into_iter().flat_map(SerialFifo::logical)
    }

    pub(crate) fn transmit_pending(&self) -> bool {
        self.transmitter.is_some()
            || self.transmit_fifo.is_some_and(|fifo| fifo.length != 0)
            || self.registers.line_status & 0x60 != 0x60
    }

    pub(crate) fn modem_polling(&self) -> bool {
        self.modem_poll
            .is_some_and(|poll| poll.mode != 0 || poll.deadline != -1)
    }

    pub(crate) fn modem_poll_parked(&self) -> bool {
        self.modem_poll
            .is_some_and(|poll| poll.mode == 0 && poll.deadline == -1)
    }

    pub(crate) fn transmit_interrupt_pending(&self) -> bool {
        self.transmit_interrupt
            .unwrap_or(self.registers.identify & 0x0E == 0x02)
    }

    pub(crate) fn receive_timeout_pending(&self) -> bool {
        self.receive_timeout.unwrap_or(false)
    }

    pub(crate) fn receive_timeout_deadline(&self) -> Option<QemuVirtualClockDeadline> {
        self.receive_timer
            .and_then(|value| u64::try_from(value).ok())
            .map(QemuVirtualClockDeadline::from_nanoseconds)
    }
}

fn check_unique<T, E>(state: &Option<T>, subsection: DeviceSubsection) -> PcStateResult<(), E> {
    check_subsection(subsection, 1)?;
    if state.is_some() {
        return Err(SnapError::Rejected(PcStateFault::DuplicateSubsection {
            subsection,
        }));
    }
    Ok(())
}

fn read_flag<R: SnapRead>(
    source: &mut SectionReader<R>,
    field: PcSerialField,
) -> PcStateResult<bool, R::Error> {
    match i32::read(source)? {
        0 => Ok(false),
        1 => Ok(true),
        found => Err(serial_fault(PcSerialFault::Flag { field, found })),
    }
}

fn check_deadline<E>(timer: PcSerialTimer, found: i64) -> PcStateResult<(), E> {
    if found < -1 {
        return Err(serial_fault(PcSerialFault::Deadline { timer, found }));
    }
    Ok(())
}

fn serial_fault<E>(fault: PcSerialFault) -> SnapError<PcStateFault, E> {
    SnapError::Rejected(PcStateFault::Serial(fault))
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use rusty_box_core::snap::qemu::{MigrationInstanceId, MigrationSectionId};

    use super::*;

    fn section(version: u32) -> DeviceSection {
        DeviceSection::new(
            MigrationSectionId::from_wire(24),
            SERIAL,
            MigrationInstanceId::from_wire(0),
            MigrationSectionVersion::from_wire(version),
        )
        .unwrap()
    }

    fn receive_fixture(head: u32) -> Vec<u8> {
        let mut body = vec![0, 12, 0, 1, 0xCC, 3, 8, 0x61, 0xB0, 0, 0x41];
        let mut data = [0; FIFO_CAPACITY];
        data[15] = b'X';
        data[0] = b'Y';
        write_subsection(
            &mut body,
            RECEIVE_FIFO,
            1,
            &SerialFifo {
                data,
                head,
                length: 2,
            },
        )
        .unwrap();
        write_subsection(&mut body, RECEIVE_TIMEOUT, 1, &1_i32).unwrap();
        body.push(0x7E);
        body
    }

    #[test]
    fn serial_v3_preserves_fifo_ring_order_and_timeout() {
        let body = receive_fixture(15);
        let state =
            PcSerialState::read(&section(3), &mut SectionReader::new(body.as_slice())).unwrap();
        assert_eq!(state.received_bytes().collect::<Vec<_>>(), b"XY");
        assert!(state.receive_timeout_pending());
        let mut reencoded = Vec::new();
        state.write_body(&mut reencoded).unwrap();
        assert_eq!(reencoded, &body[..body.len() - 1]);
    }

    #[test]
    fn serial_rejects_a_fifo_head_outside_the_hardware_ring() {
        let body = receive_fixture(16);
        assert!(matches!(
            PcSerialState::read(&section(3), &mut SectionReader::new(body.as_slice())),
            Err(SnapError::Rejected(PcStateFault::Serial(
                PcSerialFault::Fifo {
                    head: 16,
                    length: 2
                }
            )))
        ));
    }

    #[test]
    fn serial_v2_omits_the_fifo_control_register() {
        let body = [0, 12, 0x54, 0, 1, 3, 8, 0x61, 0xB0, 0, 0x7E];
        let state =
            PcSerialState::read(&section(2), &mut SectionReader::new(body.as_slice())).unwrap();
        assert_eq!(state.registers.receive, 0x54);
        assert_eq!(state.fifo_control, 0);
        let mut reencoded = Vec::new();
        state.write_body(&mut reencoded).unwrap();
        assert_eq!(reencoded, &body[..body.len() - 1]);
    }

    #[test]
    fn headless_com1_recaptures_the_original_fifo_deadline_and_parked_poll() {
        std::thread::Builder::new()
            .stack_size(32 * 1024 * 1024)
            .spawn(|| {
                let source = PcSerialState::capture(
                    SerialRegisters {
                        divisor: 12,
                        receive: 0,
                        enable: 1,
                        identify: 0xC1,
                        line_control: 3,
                        modem_control: 8,
                        line_status: 0x61,
                        modem_status: 0xB0,
                        scratch: 0,
                    },
                    0x49,
                    b"XY".iter().copied(),
                    SerialMigrationLatches {
                        receive_deadline: Some(1001),
                        receive_timeout: false,
                        transmit_interrupt: false,
                        modem_poll_parked: true,
                    },
                );
                let mut machine = crate::emulator::MachineBuilder::new(
                    crate::emulator::EmulatorConfig::default(),
                )
                .build()
                .unwrap();
                machine
                    .restore_qemu_serial(&source, QemuVirtualClockDeadline::from_nanoseconds(1000))
                    .unwrap();
                let captured = machine.capture_qemu_serial().unwrap();
                assert_eq!(captured, source);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
