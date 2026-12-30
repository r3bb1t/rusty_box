//! Per-controller counters for the optional interactive trace. Only a
//! caller that installs the sink pays for storage. Never part of guest state.

#[derive(Debug, Default)]
pub(crate) struct Counts<const N: usize> {
    #[cfg(feature = "std")]
    slots: Option<alloc::boxed::Box<[u64; N]>>,
}

impl<const N: usize> Counts<N> {
    #[cfg(feature = "std")]
    pub(crate) fn start(&mut self) {
        self.slots = Some(alloc::boxed::Box::new([0; N]));
    }

    #[inline]
    pub(crate) fn count(&mut self, _slot: usize) {
        #[cfg(feature = "std")]
        if let Some(slots) = &mut self.slots {
            slots[_slot] = slots[_slot].saturating_add(1);
        }
    }

    #[cfg(feature = "std")]
    pub(crate) fn collect_into(&self, out: &mut [u64]) {
        if let Some(slots) = &self.slots {
            for (dest, count) in out.iter_mut().zip(slots.iter()) {
                *dest = dest.saturating_add(*count);
            }
        }
    }
}
