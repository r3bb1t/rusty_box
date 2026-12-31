//! `vmstate_pl031` v1 in QEMU 11.2.0 `hw/rtc/pl031.c`.

use core::fmt;

use rusty_box_core::snap::qemu::{
    DeviceSection, DeviceSubsection, FramingFault, MigrationSectionVersion, SectionReader,
};
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite};

use crate::bus::{AccessWidth, RegOffset, read_by_words};

pub(super) const PL031: &[u8] = b"pl031";
const TICK_OFFSET: &[u8] = b"pl031/tick-offset";
const NANOS_PER_SECOND: i64 = 1_000_000_000;
const ID: [u8; 8] = [0x31, 0x10, 0x14, 0, 0x0D, 0xF0, 0x05, 0xB1];

type RtcResult<T, E> = Result<T, SnapError<ArmRtcFault, E>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmRtcFault {
    Framing(FramingFault),
    Section(DeviceSection),
    Subsection(DeviceSubsection),
    InvalidInterruptState { mask: u32, pending: u32 },
    DeadlineOverflow { now: QemuRtcInstant, seconds: u32 },
}

impl fmt::Display for ArmRtcFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU Arm RTC state: {self:?}")
    }
}

impl core::error::Error for ArmRtcFault {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Framing(source) => Some(source),
            _ => None,
        }
    }
}

/// A point on one of QEMU's 64-bit nanosecond clocks, within its timer range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct QemuRtcInstant(i64);

impl QemuRtcInstant {
    pub fn from_nanos(nanos: u64) -> Option<Self> {
        i64::try_from(nanos).ok().map(Self)
    }

    pub const fn nanos(self) -> u64 {
        self.0 as u64
    }

    pub(super) fn saturating_from_nanos(nanos: u64) -> Self {
        Self(nanos.min(i64::MAX as u64) as i64)
    }

    fn seconds(self) -> u32 {
        (self.0 / NANOS_PER_SECOND) as u32
    }
}

/// Simultaneous samples at the destination. `rtc` uses the clock source
/// selected by QEMU's `-rtc clock` option. With `clock=vm` both samples agree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QemuRtcClocks {
    pub rtc: QemuRtcInstant,
    pub virtual_machine: QemuRtcInstant,
}

impl QemuRtcClocks {
    fn rtc_minus_virtual_seconds(self) -> u32 {
        ((self.rtc.0 - self.virtual_machine.0) / NANOS_PER_SECOND) as u32
    }
}

/// State in the primary `virt` RTC section. QEMU reconstructs its timer from
/// the matching register and the destination clock on load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArmRtcSection {
    virtual_offset: u32,
    rtc_offset: Option<u32>,
    matching: u32,
    load: u32,
    control_wire: u32,
    interrupt_mask: u32,
    interrupt_pending: u32,
}

impl ArmRtcSection {
    pub fn read<R: SnapRead>(
        section: &DeviceSection,
        src: &mut SectionReader<R>,
    ) -> RtcResult<Self, R::Error> {
        if section.name().as_bytes() != PL031
            || section.version().wire() != 1
            || section.instance().wire() != 0
        {
            return Err(SnapError::Rejected(ArmRtcFault::Section(*section)));
        }
        let mut state = Self {
            virtual_offset: src.read_be_u32()?,
            rtc_offset: None,
            matching: src.read_be_u32()?,
            load: src.read_be_u32()?,
            control_wire: src.read_be_u32()?,
            interrupt_mask: src.read_be_u32()?,
            interrupt_pending: src.read_be_u32()?,
        };
        if state.interrupt_mask > 1 || state.interrupt_pending > 1 {
            return Err(SnapError::Rejected(ArmRtcFault::InvalidInterruptState {
                mask: state.interrupt_mask,
                pending: state.interrupt_pending,
            }));
        }
        while let Some(subsection) = src
            .read_subsection(PL031)
            .map_err(|error| error.map_fault(ArmRtcFault::Framing))?
        {
            if subsection.name().as_bytes() != TICK_OFFSET
                || subsection.version().wire() != 1
                || state.rtc_offset.is_some()
            {
                return Err(SnapError::Rejected(ArmRtcFault::Subsection(subsection)));
            }
            state.rtc_offset = Some(src.read_be_u32()?);
        }
        Ok(state)
    }

    pub fn write_body<W: SnapWrite>(&self, dest: &mut W) -> RtcResult<(), W::Error> {
        for value in [
            self.virtual_offset,
            self.matching,
            self.load,
            self.control_wire,
            self.interrupt_mask,
            self.interrupt_pending,
        ] {
            dest.write_bytes(&value.to_be_bytes())?;
        }
        if let Some(offset) = self.rtc_offset {
            DeviceSubsection::new(TICK_OFFSET, MigrationSectionVersion::from_wire(1))
                .map_err(|error| SnapError::Rejected(ArmRtcFault::Framing(error)))?
                .write(dest)?;
            dest.write_bytes(&offset.to_be_bytes())?;
        }
        Ok(())
    }

    pub fn restore(&self, clocks: QemuRtcClocks) -> Result<QemuVirtRtc, ArmRtcFault> {
        let rtc_offset = self.rtc_offset.unwrap_or_else(|| {
            self.virtual_offset
                .wrapping_sub(clocks.rtc_minus_virtual_seconds())
        });
        let mut rtc = QemuVirtRtc {
            state: *self,
            rtc_offset,
            deadline: None,
        };
        rtc.arm(clocks.rtc)?;
        Ok(rtc)
    }
}

/// The always-running RTC in the explicit QEMU `virt-11.2` compatibility
/// profile. The regular Arm board uses `devices::pl031::Pl031`.
#[derive(Clone, Copy)]
pub struct QemuVirtRtc {
    state: ArmRtcSection,
    rtc_offset: u32,
    deadline: Option<QemuRtcInstant>,
}

impl QemuVirtRtc {
    /// Capture the live RTC registers and both representations of the clock offset.
    pub fn capture(&self, clocks: QemuRtcClocks) -> ArmRtcSection {
        ArmRtcSection {
            virtual_offset: self
                .rtc_offset
                .wrapping_add(clocks.rtc_minus_virtual_seconds()),
            rtc_offset: Some(self.rtc_offset),
            ..self.state
        }
    }

    pub fn irq(&self) -> bool {
        self.state.interrupt_mask & self.state.interrupt_pending != 0
    }

    pub fn deadline(&self) -> Option<QemuRtcInstant> {
        self.deadline
    }

    /// Run QEMU's one-shot alarm when the RTC clock reaches its deadline.
    pub fn advance_to(&mut self, now: QemuRtcInstant) {
        if self.deadline.is_some_and(|deadline| deadline <= now) {
            self.deadline = None;
            self.state.interrupt_pending = 1;
        }
    }

    pub fn read(&self, offset: RegOffset, width: AccessWidth, now: QemuRtcInstant) -> u64 {
        if offset.get() >= 0x1000 {
            return 0;
        }
        read_by_words(offset, width, |offset| {
            u64::from(match offset.get() {
                0x00 => self.counter(now),
                0x04 => self.state.matching,
                0x08 => self.state.load,
                0x0C => 1,
                0x10 => self.state.interrupt_mask,
                0x14 => self.state.interrupt_pending,
                0x18 => u32::from(self.irq()),
                id @ 0xFE0..=0xFFF => u32::from(ID[((id - 0xFE0) >> 2) as usize]),
                _ => 0,
            })
        }) & width.value_mask()
    }

    pub fn write(
        &mut self,
        offset: RegOffset,
        width: AccessWidth,
        value: u64,
        now: QemuRtcInstant,
    ) -> Result<(), ArmRtcFault> {
        if offset.get() >= 0x1000 {
            return Ok(());
        }
        let value = value & width.value_mask();
        let mut next = *self;
        next.write_word(offset.get(), value as u32, now)?;
        if width == AccessWidth::Dword {
            next.write_word(offset.get() + 4, (value >> 32) as u32, now)?;
        }
        *self = next;
        Ok(())
    }

    fn write_word(
        &mut self,
        offset: u64,
        value: u32,
        now: QemuRtcInstant,
    ) -> Result<(), ArmRtcFault> {
        match offset {
            0x04 => {
                self.state.matching = value;
                self.arm(now)?;
            }
            0x08 => {
                self.state.load = value;
                self.rtc_offset = value.wrapping_sub(now.seconds());
                self.arm(now)?;
            }
            0x10 => self.state.interrupt_mask = value & 1,
            0x1C => self.state.interrupt_pending &= !value,
            _ => {}
        }
        Ok(())
    }

    fn counter(&self, now: QemuRtcInstant) -> u32 {
        self.rtc_offset.wrapping_add(now.seconds())
    }

    fn arm(&mut self, now: QemuRtcInstant) -> Result<(), ArmRtcFault> {
        let seconds = self.state.matching.wrapping_sub(self.counter(now));
        if seconds == 0 {
            self.deadline = None;
            self.state.interrupt_pending = 1;
        } else {
            // pl031_set_alarm keeps the fractional phase of the write or
            // load when scheduling the one-shot alarm.
            let deadline = now
                .0
                .checked_add(i64::from(seconds) * NANOS_PER_SECOND)
                .ok_or(ArmRtcFault::DeadlineOverflow { now, seconds })?;
            self.deadline = Some(QemuRtcInstant(deadline));
        }
        Ok(())
    }
}
