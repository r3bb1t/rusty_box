//! QEMU 11.2 `fdc` v2 for the two-drive ISA floppy controller.

use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite};

use super::wire::Wire;
use super::{
    PcStateFault, PcStateResult, QemuVirtualClockDeadline, check_subsection, read_subsection,
    write_subsection,
};

const DRIVE_COUNT: u8 = 2;
// QEMU configures fifo_size at realization and encodes no array length.
const FIFO_BYTES: usize = 512;
const MEDIA_CHANGED: &[u8] = b"fdrive/media_changed";
const MEDIA_RATE: &[u8] = b"fdrive/media_rate";
const PERPENDICULAR: &[u8] = b"fdrive/perpendicular";
const RESET_SENSEI: &[u8] = b"fdc/reset_sensei";
const RESULT_TIMER: &[u8] = b"fdc/result_timer";
const PHASE: &[u8] = b"fdc/phase";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FdcFault {
    DriveCount { found: u8 },
    Direction { found: u8 },
    Phase { found: u8 },
    ResultTimerDeadline { found: i64 },
}

fn reject<E>(fault: FdcFault) -> SnapError<PcStateFault, E> {
    SnapError::Rejected(PcStateFault::Fdc(fault))
}

macro_rules! read_once {
    ($field:expr, $subsection:expr, $value:expr) => {{
        if ($field).is_some() {
            return Err(SnapError::Rejected(PcStateFault::DuplicateSubsection {
                subsection: $subsection,
            }));
        }
        ($field) = Some($value);
    }};
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum FdcDirection {
    Write = 0,
    Read = 1,
    ScanEqual = 2,
    ScanLowOrEqual = 3,
    ScanHighOrEqual = 4,
    Verify = 5,
}

impl FdcDirection {
    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> PcStateResult<Self, R::Error> {
        match u8::read(source)? {
            0 => Ok(Self::Write),
            1 => Ok(Self::Read),
            2 => Ok(Self::ScanEqual),
            3 => Ok(Self::ScanLowOrEqual),
            4 => Ok(Self::ScanHighOrEqual),
            5 => Ok(Self::Verify),
            found => Err(reject(FdcFault::Direction { found })),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum FdcPhase {
    /// Ask the destination to reconstruct the phase from the main status register.
    Reconstruct = 0,
    Command = 1,
    Execution = 2,
    Result = 3,
}

impl FdcPhase {
    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> PcStateResult<Self, R::Error> {
        match u8::read(source)? {
            0 => Ok(Self::Reconstruct),
            1 => Ok(Self::Command),
            2 => Ok(Self::Execution),
            3 => Ok(Self::Result),
            found => Err(reject(FdcFault::Phase { found })),
        }
    }

    /// Infer the phase using QEMU's legacy migration rule.
    pub const fn from_main_status(msr: u8) -> Self {
        const NON_DMA: u8 = 0x20;
        const DATA_IN: u8 = 0x40;
        const REQUEST_FOR_MASTER: u8 = 0x80;

        if msr & NON_DMA != 0 || msr & REQUEST_FOR_MASTER == 0 {
            Self::Execution
        } else if msr & DATA_IN != 0 {
            Self::Result
        } else {
            Self::Command
        }
    }
}

/// A QEMU timer record holds a virtual-clock deadline or the disarmed sentinel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FdcResultTimer(i64);

impl FdcResultTimer {
    pub fn from_nanoseconds(nanoseconds: u64) -> Option<Self> {
        i64::try_from(nanoseconds).ok().map(Self)
    }

    pub fn deadline(self) -> Option<QemuVirtualClockDeadline> {
        u64::try_from(self.0)
            .ok()
            .map(QemuVirtualClockDeadline::from_nanoseconds)
    }

    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> PcStateResult<Self, R::Error> {
        let expiry = i64::read(source)?;
        if expiry < -1 {
            return Err(reject(FdcFault::ResultTimerDeadline { found: expiry }));
        }
        Ok(Self(expiry))
    }
}

/// Drive position and the optional `fdrive` subsections for that position.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FdcDriveState {
    pub head: u8,
    pub track: u8,
    pub sect: u8,
    /// QEMU initializes the media changed flag to 1 if the subsection is absent.
    pub media_changed: Option<u8>,
    pub media_rate: Option<u8>,
    pub perpendicular: Option<u8>,
}

impl FdcDriveState {
    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> PcStateResult<Self, R::Error> {
        let mut state = Self {
            head: u8::read(source)?,
            track: u8::read(source)?,
            sect: u8::read(source)?,
            ..Self::default()
        };
        while let Some(subsection) = read_subsection(source, b"fdrive")? {
            check_subsection(subsection, 1)?;
            let field = match subsection.name().as_bytes() {
                MEDIA_CHANGED => &mut state.media_changed,
                MEDIA_RATE => &mut state.media_rate,
                PERPENDICULAR => &mut state.perpendicular,
                _ => {
                    return Err(SnapError::Rejected(PcStateFault::UnsupportedSubsection {
                        subsection,
                    }));
                }
            };
            read_once!(*field, subsection, u8::read(source)?);
        }
        Ok(state)
    }

    fn write<W: SnapWrite>(&self, target: &mut W) -> PcStateResult<(), W::Error> {
        self.head.write(target)?;
        self.track.write(target)?;
        self.sect.write(target)?;
        for (name, value) in [
            (MEDIA_CHANGED, self.media_changed),
            (MEDIA_RATE, self.media_rate),
            (PERPENDICULAR, self.perpendicular),
        ] {
            if let Some(value) = value {
                write_subsection(target, name, 1, &value)?;
            }
        }
        Ok(())
    }
}

/// Complete detached `fdc` v2 controller state, including in-flight FIFO data.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FdcState {
    pub sra: u8,
    pub srb: u8,
    /// Digital output register with the selected drive merged into bit 0.
    pub dor: u8,
    pub tdr: u8,
    pub dsr: u8,
    pub msr: u8,
    pub status0: u8,
    pub status1: u8,
    pub status2: u8,
    pub fifo: [u8; FIFO_BYTES],
    pub data_pos: u32,
    pub data_len: u32,
    pub data_state: u8,
    pub data_dir: FdcDirection,
    pub eot: u8,
    pub timer0: u8,
    pub timer1: u8,
    pub precomp_trk: u8,
    pub config: u8,
    pub lock: u8,
    pub pwrd: u8,
    pub drives: [FdcDriveState; DRIVE_COUNT as usize],
    pub reset_sensei: Option<i32>,
    pub result_timer: Option<FdcResultTimer>,
    pub phase_override: Option<FdcPhase>,
}

impl Default for FdcState {
    /// Reset state for the ISA controller with DMA and no attached drives.
    fn default() -> Self {
        Self {
            sra: 0x40,
            srb: 0xC0,
            dor: 0x0C,
            tdr: 0,
            dsr: 0,
            msr: 0x80,
            status0: 0,
            status1: 0,
            status2: 0,
            fifo: [0; FIFO_BYTES],
            data_pos: 0,
            data_len: 1,
            data_state: 0,
            data_dir: FdcDirection::Write,
            eot: 0,
            timer0: 0,
            timer1: 0,
            precomp_trk: 0,
            config: 0x60,
            lock: 0,
            pwrd: 0,
            drives: [FdcDriveState {
                media_rate: Some(0),
                ..FdcDriveState::default()
            }; DRIVE_COUNT as usize],
            reset_sensei: None,
            result_timer: None,
            phase_override: None,
        }
    }
}

impl FdcState {
    pub const fn phase(&self) -> FdcPhase {
        match self.phase_override {
            None | Some(FdcPhase::Reconstruct) => FdcPhase::from_main_status(self.msr),
            Some(phase) => phase,
        }
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let mut state = Self {
            sra: u8::read(source)?,
            srb: u8::read(source)?,
            dor: u8::read(source)?,
            tdr: u8::read(source)?,
            dsr: u8::read(source)?,
            msr: u8::read(source)?,
            status0: u8::read(source)?,
            status1: u8::read(source)?,
            status2: u8::read(source)?,
            fifo: {
                let mut fifo = [0; FIFO_BYTES];
                source.read_bytes(&mut fifo)?;
                fifo
            },
            data_pos: u32::read(source)?,
            data_len: u32::read(source)?,
            data_state: u8::read(source)?,
            data_dir: FdcDirection::read(source)?,
            eot: u8::read(source)?,
            timer0: u8::read(source)?,
            timer1: u8::read(source)?,
            precomp_trk: u8::read(source)?,
            config: u8::read(source)?,
            lock: u8::read(source)?,
            pwrd: u8::read(source)?,
            drives: {
                let count = u8::read(source)?;
                if count != DRIVE_COUNT {
                    return Err(reject(FdcFault::DriveCount { found: count }));
                }
                [FdcDriveState::read(source)?, FdcDriveState::read(source)?]
            },
            reset_sensei: None,
            result_timer: None,
            phase_override: None,
        };
        while let Some(subsection) = read_subsection(source, b"fdc")? {
            check_subsection(subsection, 1)?;
            match subsection.name().as_bytes() {
                RESET_SENSEI => read_once!(state.reset_sensei, subsection, i32::read(source)?),
                RESULT_TIMER => {
                    read_once!(
                        state.result_timer,
                        subsection,
                        FdcResultTimer::read(source)?
                    )
                }
                PHASE => read_once!(state.phase_override, subsection, FdcPhase::read(source)?),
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
        self.sra.write(target)?;
        self.srb.write(target)?;
        self.dor.write(target)?;
        self.tdr.write(target)?;
        self.dsr.write(target)?;
        self.msr.write(target)?;
        self.status0.write(target)?;
        self.status1.write(target)?;
        self.status2.write(target)?;
        target.write_bytes(&self.fifo)?;
        self.data_pos.write(target)?;
        self.data_len.write(target)?;
        self.data_state.write(target)?;
        (self.data_dir as u8).write(target)?;
        self.eot.write(target)?;
        self.timer0.write(target)?;
        self.timer1.write(target)?;
        self.precomp_trk.write(target)?;
        self.config.write(target)?;
        self.lock.write(target)?;
        self.pwrd.write(target)?;
        DRIVE_COUNT.write(target)?;
        for drive in &self.drives {
            drive.write(target)?;
        }
        if let Some(reset_sensei) = self.reset_sensei {
            write_subsection(target, RESET_SENSEI, 1, &reset_sensei)?;
        }
        if let Some(timer) = self.result_timer {
            write_subsection(target, RESULT_TIMER, 1, &timer.0)?;
        }
        if let Some(phase) = self.phase_override {
            write_subsection(target, PHASE, 1, &(phase as u8))?;
        }
        Ok(())
    }
}
