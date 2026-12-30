//! Record and verify interpreted machine operations at their actual boundaries.
//!
//! Keep the initial machine inputs separately, including the captured calendar,
//! disk contents and processor configuration. Use exclusive, caller-driven
//! machines. A live GUI, asynchronous stop flag or a hook that consults the
//! host supplies additional inputs outside this log.
//!
//! Records borrow the caller's bytes and text. A fixed array works without an
//! allocator. Equal-time operations always run in slice order. A run records
//! where it actually stopped, even if it passed the requested tick budget.

use crate::input::{Key, KeyAction, KeyboardInput, Typed};
use crate::machine::{Machine, SerialPort};
use crate::{RunBudget, VmInstant};

/// One explicit interaction with a machine. Each offer is made exactly once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action<'a> {
    Step(RunBudget),
    Serial { port: usize, bytes: &'a [u8] },
    Key(Key, KeyAction),
    Tap(Key),
    Text(&'a str),
}

/// What the machine accepted, or its architecture-specific stop and progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect<O> {
    Stepped(O),
    /// A missing port differs from a port that accepted zero bytes.
    Serial(Option<usize>),
    Key(bool),
    Text(Typed),
}

/// An executed action and the observation to reproduce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub struct Record<'a, O> {
    pub action: Action<'a>,
    pub before: VmInstant,
    pub after: VmInstant,
    pub effect: Effect<O>,
}

impl<'a> Action<'a> {
    /// Execute once. A failed step propagates the machine error. Discard a
    /// partially executed machine before restarting a recording.
    pub fn record<M: Machine>(self, machine: &mut M) -> Result<Record<'a, M::Outcome>, M::Error> {
        let before = VmInstant::from_ticks(machine.ticks());
        let effect = match self {
            Self::Step(budget) => Effect::Stepped(machine.step(budget)?),
            Self::Serial { port, bytes } => {
                Effect::Serial(machine.serial(port).map(|mut uart| uart.send(bytes)))
            }
            Self::Key(key, action) => Effect::Key(machine.keyboard().key(key, action)),
            Self::Tap(key) => Effect::Key(machine.keyboard().tap(key)),
            Self::Text(text) => Effect::Text(machine.keyboard().type_text(text)),
        };
        Ok(Record {
            action: self,
            before,
            after: VmInstant::from_ticks(machine.ticks()),
            effect,
        })
    }
}

/// First discrepancy. The expected values are in the supplied log at `index`.
#[derive(Debug, PartialEq, Eq)]
pub enum ReplayError<O, E> {
    /// Rejected before applying the next action.
    WrongStart {
        index: usize,
        actual: VmInstant,
    },
    /// The action has already run. No retry or rollback is attempted.
    Diverged {
        index: usize,
        after: VmInstant,
        effect: Effect<O>,
    },
    Machine {
        index: usize,
        source: E,
    },
}

impl<O, E: core::fmt::Display> core::fmt::Display for ReplayError<O, E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::WrongStart { index, actual } => {
                write!(f, "action {index} started at an unexpected tick {actual:?}")
            }
            Self::Diverged { index, after, .. } => {
                write!(f, "action {index} diverged at {after:?}")
            }
            Self::Machine { index, source } => write!(f, "action {index} failed with {source}"),
        }
    }
}

impl<O: core::fmt::Debug, E: core::error::Error + 'static> core::error::Error
    for ReplayError<O, E>
{
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Machine { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Reapply a recording to an independently initialized machine. Check both
/// ticks and results, including partial input acceptance, before proceeding.
/// Inspect output and application-specific state separately.
pub fn replay<M: Machine>(
    machine: &mut M,
    log: &[Record<'_, M::Outcome>],
) -> Result<(), ReplayError<M::Outcome, M::Error>>
where
    M::Outcome: PartialEq,
{
    for (index, expected) in log.iter().enumerate() {
        let actual = VmInstant::from_ticks(machine.ticks());
        if actual != expected.before {
            return Err(ReplayError::WrongStart { index, actual });
        }
        let recorded = expected
            .action
            .record(machine)
            .map_err(|source| ReplayError::Machine { index, source })?;
        if recorded.after != expected.after || recorded.effect != expected.effect {
            return Err(ReplayError::Diverged {
                index,
                after: recorded.after,
                effect: recorded.effect,
            });
        }
    }
    Ok(())
}
