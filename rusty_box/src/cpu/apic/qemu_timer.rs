//! QEMU 11.2 virtual-clock LAPIC timer (`hw/intc/apic_common.c`).

use rusty_box_core::time::{VmClock, VmInstant};

use super::{
    BxLocalApic, LocalApicRestoreFault, LocalApicTimerActivation, LocalVectorTableEntry, LvtBits,
};
use crate::qemu_state::LocalApicBody;

const NANOS_PER_SECOND: u128 = 1_000_000_000;

#[derive(Clone, Copy, Debug)]
pub(super) struct QemuLapicTimer {
    clock: VmClock,
    source_nanos: u64,
    load_nanos: u64,
    next_nanos: u64,
    expiry_nanos: Option<u64>,
}

impl QemuLapicTimer {
    pub(super) fn new(
        body: &LocalApicBody,
        source_nanos: u64,
        clock: VmClock,
    ) -> Result<Self, LocalApicRestoreFault> {
        let load_nanos = u64::try_from(body.initial_count_load_time)
            .map_err(|_| LocalApicRestoreFault::TimerClock)?;
        let next_nanos =
            u64::try_from(body.next_time).map_err(|_| LocalApicRestoreFault::TimerClock)?;
        if load_nanos > source_nanos {
            return Err(LocalApicRestoreFault::TimerClock);
        }
        let expiry_nanos = match body.timer_expiry {
            -1 => None,
            expiry
                if expiry == body.next_time
                    && next_nanos >= load_nanos
                    && body.initial_count != 0
                    && !LvtBits::from_raw(body.local_vectors[0]).contains(LvtBits::MASKED) =>
            {
                Some(next_nanos)
            }
            _ => return Err(LocalApicRestoreFault::TimerState),
        };
        Ok(Self {
            clock,
            source_nanos,
            load_nanos,
            next_nanos,
            expiry_nanos,
        })
    }

    pub(super) fn saved_times(self) -> (i64, i64, i64) {
        (
            self.load_nanos as i64,
            self.next_nanos as i64,
            self.expiry_nanos.map_or(-1, |expiry| expiry as i64),
        )
    }

    pub(super) fn reset(&mut self) {
        self.load_nanos = 0;
        self.next_nanos = 0;
        self.expiry_nanos = None;
    }

    pub(super) fn reload(&mut self, ticks: u64) {
        self.load_nanos = self.nanos_at(ticks);
    }

    pub(super) fn clock_nanos_at(self, ticks: u64) -> u64 {
        let elapsed = VmInstant::from_ticks(ticks.saturating_sub(self.clock.now().ticks()));
        self.source_nanos
            .saturating_add(self.clock.rate().nanos_at(elapsed))
    }

    fn nanos_at(self, ticks: u64) -> u64 {
        self.clock_nanos_at(ticks).min(i64::MAX as u64)
    }

    pub(super) fn current_count(
        self,
        ticks: u64,
        initial: u32,
        divider: u32,
        vector: LvtBits,
    ) -> u32 {
        let elapsed = self.nanos_at(ticks).saturating_sub(self.load_nanos) / u64::from(divider);
        let initial = u64::from(initial);
        let elapsed = if vector.contains(LvtBits::TIMER_PERIODIC) {
            elapsed % (initial + 1)
        } else {
            elapsed
        };
        initial.saturating_sub(elapsed) as u32
    }

    fn next_expiry(self, ticks: u64, initial: u32, divider: u32, vector: LvtBits) -> Option<u64> {
        if initial == 0 || vector.contains(LvtBits::MASKED) {
            return None;
        }
        let elapsed = self.nanos_at(ticks).saturating_sub(self.load_nanos);
        let initial = u64::from(initial);
        let period = (initial + 1) * u64::from(divider);
        let offset = if vector.contains(LvtBits::TIMER_PERIODIC) {
            // A native tick can cover several small QEMU periods. They all
            // raise the same pending vector at this scheduler boundary.
            (elapsed / period + 1).checked_mul(period)?
        } else if elapsed / u64::from(divider) < initial {
            period
        } else {
            return None;
        };
        self.load_nanos
            .checked_add(offset)
            .filter(|&next| next <= i64::MAX as u64)
    }

    pub(super) fn activation(
        self,
    ) -> Result<Option<LocalApicTimerActivation>, LocalApicRestoreFault> {
        let Some(expiry) = self.expiry_nanos else {
            return Ok(None);
        };
        let elapsed = expiry.saturating_sub(self.source_nanos);
        let ticks =
            (u128::from(elapsed) * u128::from(self.clock.rate().get())).div_ceil(NANOS_PER_SECOND);
        let ticks = u64::try_from(ticks)
            .ok()
            .and_then(|ticks| self.clock.now().ticks().checked_add(ticks))
            .ok_or(LocalApicRestoreFault::TimerClock)?;
        Ok(Some(LocalApicTimerActivation::at_ticks(ticks, false)))
    }
}

impl BxLocalApic {
    pub(super) fn rearm_qemu_timer(&mut self, current_ticks: u64) {
        let vector = self.lvt[LocalVectorTableEntry::Timer as usize];
        let Some(timer) = self.qemu_timer.as_mut() else {
            return;
        };
        timer.expiry_nanos = timer.next_expiry(
            current_ticks,
            self.timer_initial,
            self.timer_divide_factor,
            vector,
        );
        if let Some(next) = timer.expiry_nanos {
            timer.next_nanos = next;
        }
        let activation = timer.activation().unwrap_or(None);
        self.timer_deactivate_request |= self.timer_active && activation.is_none();
        self.timer_active = activation.is_some();
        self.timer_activate_request = activation;
    }
}
