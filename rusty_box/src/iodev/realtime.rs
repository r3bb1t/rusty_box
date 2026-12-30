//! Explicit elapsed-time inputs for PC devices in `TimerSource::External` mode.
//! Reading a register never asks the OS for the time.

#[derive(Clone, Copy, Debug)]
pub(crate) struct RealtimeClock(u64);

impl RealtimeClock {
    pub(crate) fn reading(usec: u64) -> Self {
        Self(usec)
    }

    pub(crate) fn advance(&mut self, usec: u32) {
        self.0 = self.0.saturating_add(u64::from(usec));
    }

    pub(crate) fn usec(&self) -> u64 {
        self.0
    }
}
