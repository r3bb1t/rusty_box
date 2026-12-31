//! `vmstate_pl011` v2 in QEMU 11.2.0 `hw/char/pl011.c`.

use core::fmt;

use rusty_box_core::snap::qemu::{
    DeviceSection, DeviceSubsection, FramingFault, MigrationSectionVersion, SectionReader,
};
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite};

use crate::bus::{AccessWidth, BusFault, RegOffset, read_by_words, write_by_words};

pub(super) const PL011: &[u8] = b"pl011";
const CLOCK: &[u8] = b"pl011/clock";
const DEVICE_CLOCK: &[u8] = b"clock";
const FIFO_DEPTH: usize = 16;
const ID: [u8; 8] = [0x11, 0x10, 0x14, 0, 0x0D, 0xF0, 0x05, 0xB1];

const FLAG_RX_EMPTY: u32 = 1 << 4;
const FLAG_TX_FULL: u32 = 1 << 5;
const FLAG_RX_FULL: u32 = 1 << 6;
const FLAG_TX_EMPTY: u32 = 1 << 7;
const INT_RX: u32 = 1 << 4;
const INT_TX: u32 = 1 << 5;
const INT_MASK: u32 = 0x7FF;
const LCR_BREAK: u32 = 1;
const LCR_FIFO: u32 = 1 << 4;
const CR_LOOPBACK: u32 = 1 << 7;
const RX_BREAK: u32 = 1 << 10;

type UartResult<T, E> = Result<T, SnapError<ArmUartFault, E>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmUartFault {
    Framing(FramingFault),
    Section(DeviceSection),
    Subsection(DeviceSubsection),
    ReservedWord(u32),
    FifoPosition(u32),
    FifoCount(u32),
    ReadTrigger(u32),
    ClockPeriod(u64),
    MissingClock,
}

impl fmt::Display for ArmUartFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU Arm UART state: {self:?}")
    }
}

impl core::error::Error for ArmUartFault {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Framing(source) => Some(source),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Registers {
    flags: u32,
    line_control: u32,
    receive_status: u32,
    control: u32,
    dma_control: u32,
    interrupt_mask: u32,
    interrupt_status: u32,
    receive_fifo: [u32; FIFO_DEPTH],
    irda_low_power: u32,
    integer_divisor: u32,
    fractional_divisor: u32,
    fifo_levels: u32,
    receive_position: u32,
    receive_count: u32,
}

/// Saved state of the primary UART on `virt-11.2` with secure mode and its
/// second serial port disabled. Its clock input is disconnected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArmUartSection(Registers);

impl ArmUartSection {
    pub fn read<R: SnapRead>(
        section: &DeviceSection,
        src: &mut SectionReader<R>,
    ) -> UartResult<Self, R::Error> {
        if section.name().as_bytes() != PL011
            || section.version().wire() != 2
            || section.instance().wire() != 0
        {
            return Err(SnapError::Rejected(ArmUartFault::Section(*section)));
        }
        let reserved = src.read_be_u32()?;
        if reserved != 0 {
            return Err(SnapError::Rejected(ArmUartFault::ReservedWord(reserved)));
        }
        let flags = src.read_be_u32()?;
        let line_control = src.read_be_u32()?;
        let receive_status = src.read_be_u32()?;
        let control = src.read_be_u32()?;
        let dma_control = src.read_be_u32()?;
        let interrupt_mask = src.read_be_u32()?;
        let interrupt_status = src.read_be_u32()?;
        let mut receive_fifo = [0; FIFO_DEPTH];
        for value in &mut receive_fifo {
            *value = src.read_be_u32()?;
        }
        let registers = Registers {
            flags,
            line_control,
            receive_status,
            control,
            dma_control,
            interrupt_mask,
            interrupt_status,
            receive_fifo,
            irda_low_power: src.read_be_u32()?,
            integer_divisor: src.read_be_u32()?,
            fractional_divisor: src.read_be_u32()?,
            fifo_levels: src.read_be_u32()?,
            receive_position: src.read_be_u32()?,
            receive_count: src.read_be_u32()?,
        };
        let trigger = src.read_be_u32()?;
        registers.check_fifo().map_err(SnapError::Rejected)?;
        if trigger != 1 {
            return Err(SnapError::Rejected(ArmUartFault::ReadTrigger(trigger)));
        }
        let clock = src
            .read_subsection(PL011)
            .map_err(|error| error.map_fault(ArmUartFault::Framing))?
            .ok_or(SnapError::Rejected(ArmUartFault::MissingClock))?;
        if clock.name().as_bytes() != CLOCK || clock.version().wire() != 1 {
            return Err(SnapError::Rejected(ArmUartFault::Subsection(clock)));
        }
        let period = src.read_be_u64()?;
        if period != 0 {
            return Err(SnapError::Rejected(ArmUartFault::ClockPeriod(period)));
        }
        for parent in [DEVICE_CLOCK, PL011] {
            if let Some(subsection) = src
                .read_subsection(parent)
                .map_err(|error| error.map_fault(ArmUartFault::Framing))?
            {
                return Err(SnapError::Rejected(ArmUartFault::Subsection(subsection)));
            }
        }
        Ok(Self(registers))
    }

    pub fn write_body<W: SnapWrite>(&self, dest: &mut W) -> UartResult<(), W::Error> {
        let r = &self.0;
        let prefix = [
            0,
            r.flags,
            r.line_control,
            r.receive_status,
            r.control,
            r.dma_control,
            r.interrupt_mask,
            r.interrupt_status,
        ];
        let suffix = [
            r.irda_low_power,
            r.integer_divisor,
            r.fractional_divisor,
            r.fifo_levels,
            r.receive_position,
            r.receive_count,
            1,
        ];
        for value in prefix.iter().chain(&r.receive_fifo).chain(&suffix) {
            dest.write_bytes(&value.to_be_bytes())?;
        }
        DeviceSubsection::new(CLOCK, MigrationSectionVersion::from_wire(1))
            .map_err(|error| SnapError::Rejected(ArmUartFault::Framing(error)))?
            .write(dest)?;
        dest.write_bytes(&0_u64.to_be_bytes())?;
        Ok(())
    }

    /// Activate the UART using the same FIFO and divisor normalization as
    /// `pl011_post_load`. Serial output is delivered by the caller of `write`.
    pub fn restore(&self) -> QemuVirtUart {
        let mut registers = self.0;
        if registers.depth() == 1 && registers.receive_count != 0 && registers.receive_position != 0
        {
            registers.receive_fifo[0] = registers.receive_fifo[registers.receive_position as usize];
            registers.receive_position = 0;
        }
        registers.integer_divisor &= 0xFFFF;
        registers.fractional_divisor &= 0x3F;
        QemuVirtUart { registers }
    }
}

impl Registers {
    fn check_fifo(&self) -> Result<(), ArmUartFault> {
        if self.receive_position >= FIFO_DEPTH as u32 {
            return Err(ArmUartFault::FifoPosition(self.receive_position));
        }
        if self.receive_count > FIFO_DEPTH as u32 {
            return Err(ArmUartFault::FifoCount(self.receive_count));
        }
        Ok(())
    }

    fn depth(&self) -> u32 {
        if self.line_control & LCR_FIFO == 0 {
            1
        } else {
            FIFO_DEPTH as u32
        }
    }

    fn push(&mut self, value: u32) {
        let depth = self.depth();
        // The QEMU loopback path advances the count even with a full FIFO.
        let index = self.receive_position.wrapping_add(self.receive_count) & (depth - 1);
        self.receive_fifo[index as usize] = value;
        self.receive_count = self.receive_count.saturating_add(1);
        self.flags &= !FLAG_RX_EMPTY;
        if self.receive_count == depth {
            self.flags |= FLAG_RX_FULL;
        }
        if self.receive_count == 1 {
            self.interrupt_status |= INT_RX;
        }
    }

    fn pop(&mut self) -> u32 {
        self.flags &= !FLAG_RX_FULL;
        let value = self.receive_fifo[self.receive_position as usize];
        if self.receive_count != 0 {
            self.receive_count -= 1;
            self.receive_position = (self.receive_position + 1) & (self.depth() - 1);
        }
        if self.receive_count == 0 {
            self.flags |= FLAG_RX_EMPTY;
            self.interrupt_status &= !INT_RX;
        }
        self.receive_status = value >> 8;
        value
    }

    fn loopback(&self) -> bool {
        self.control & CR_LOOPBACK != 0
    }

    fn set_control(&mut self, value: u32) {
        self.control = value;
        if self.loopback() {
            for (output, input, interrupt) in [(13, 8, 0), (12, 2, 2), (11, 0, 1), (10, 1, 3)] {
                let asserted = (value >> output) & 1;
                self.flags = (self.flags & !(1 << input)) | (asserted << input);
                self.interrupt_status =
                    (self.interrupt_status & !(1 << interrupt)) | (asserted << interrupt);
            }
        }
    }

    fn set_line_control(&mut self, value: u32) {
        let changed = self.line_control ^ value;
        if changed & LCR_FIFO != 0 {
            self.receive_count = 0;
            self.receive_position = 0;
            self.flags &= !(FLAG_RX_FULL | FLAG_TX_FULL);
            self.flags |= FLAG_RX_EMPTY | FLAG_TX_EMPTY;
        }
        if changed & value & LCR_BREAK != 0 && self.loopback() {
            self.push(RX_BREAK);
        }
        self.line_control = value;
    }
}

/// The UART in the explicit `virt-11.2` checkpoint compatibility profile.
/// The regular Arm board uses `devices::pl011::Pl011` and its Arm-specified
/// FIFO and clocks.
pub struct QemuVirtUart {
    registers: Registers,
}

impl QemuVirtUart {
    pub(super) fn reset(&mut self) {
        self.registers = Registers {
            flags: FLAG_RX_EMPTY | FLAG_TX_EMPTY,
            line_control: 0,
            receive_status: 0,
            control: 0x300,
            dma_control: 0,
            interrupt_mask: 0,
            interrupt_status: 0,
            receive_fifo: self.registers.receive_fifo,
            irda_low_power: 0,
            integer_divisor: 0,
            fractional_divisor: 0,
            fifo_levels: 0x12,
            receive_position: 0,
            receive_count: 0,
        };
    }

    /// Capture the current UART state if QEMU can reload it.
    pub fn capture(&self) -> Result<ArmUartSection, ArmUartFault> {
        self.registers.check_fifo()?;
        Ok(ArmUartSection(self.registers))
    }

    /// The combined UART interrupt line connected to the GIC on `virt`.
    pub fn irq(&self) -> bool {
        self.registers.interrupt_status & self.registers.interrupt_mask & INT_MASK != 0
    }

    /// Receive bytes from the serial endpoint. In loopback QEMU consumes the
    /// endpoint's bytes but disconnects them from its receive FIFO.
    #[must_use]
    pub fn receive(&mut self, bytes: &[u8]) -> usize {
        let r = &mut self.registers;
        let count = bytes
            .len()
            .min(r.depth().saturating_sub(r.receive_count) as usize);
        if !r.loopback() {
            for &byte in &bytes[..count] {
                r.push(u32::from(byte));
            }
        }
        count
    }

    pub fn receive_break(&mut self) {
        if !self.registers.loopback() {
            self.registers.push(RX_BREAK);
        }
    }

    pub fn read(&mut self, offset: RegOffset, width: AccessWidth) -> Result<u64, BusFault> {
        check_access(offset, width)?;
        let r = &mut self.registers;
        Ok(read_by_words(offset, width, |offset| {
            u64::from(match offset.get() >> 2 {
                0 => r.pop(),
                1 => r.receive_status,
                6 => r.flags,
                8 => r.irda_low_power,
                9 => r.integer_divisor,
                10 => r.fractional_divisor,
                11 => r.line_control,
                12 => r.control,
                13 => r.fifo_levels,
                14 => r.interrupt_mask,
                15 => r.interrupt_status,
                16 => r.interrupt_status & r.interrupt_mask,
                18 => r.dma_control,
                id @ 0x3F8..=0x3FF => u32::from(ID[(id - 0x3F8) as usize]),
                _ => 0,
            })
        }) & width.value_mask())
    }

    pub fn write<T: FnMut(u8)>(
        &mut self,
        offset: RegOffset,
        width: AccessWidth,
        value: u64,
        mut transmit: T,
    ) -> Result<(), BusFault> {
        check_access(offset, width)?;
        let r = &mut self.registers;
        write_by_words(
            offset,
            width,
            value & width.value_mask(),
            |offset, value| {
                let value = value as u32;
                match offset.get() >> 2 {
                    0 => {
                        transmit(value as u8);
                        if r.loopback() {
                            r.push(value & 0xFF);
                        }
                        r.interrupt_status |= INT_TX;
                    }
                    1 => r.receive_status = 0,
                    8 => r.irda_low_power = value,
                    9 => r.integer_divisor = value & 0xFFFF,
                    10 => r.fractional_divisor = value & 0x3F,
                    11 => r.set_line_control(value),
                    12 => r.set_control(value),
                    13 => r.fifo_levels = value,
                    14 => r.interrupt_mask = value,
                    17 => r.interrupt_status &= !value,
                    18 => r.dma_control = value,
                    _ => {}
                }
            },
        );
        Ok(())
    }
}

fn check_access(offset: RegOffset, width: AccessWidth) -> Result<(), BusFault> {
    if offset.get() > 0x1000 - width.bytes() || !offset.get().is_multiple_of(width.bytes()) {
        return Err(BusFault::Unmapped);
    }
    Ok(())
}
