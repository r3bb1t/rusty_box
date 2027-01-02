#![allow(unused_assignments, dead_code)]

use core::num::NonZeroU32;

use crate::cpu::decoder::features::X86Feature;

const MAX_FEATURES: usize = 64;
pub const BX_CPU_PROCESSORS_LIMIT: u32 = 255;
pub const BX_CPU_CORES_LIMIT: u32 = 8;
pub const BX_CPU_HT_THREADS_LIMIT: u32 = 4;
pub const BX_MAX_SMP_THREADS_SUPPORTED: u32 = 254;
/// Number of unicast addresses in xAPIC mode.
pub const XAPIC_MAX_LOGICAL_PROCESSORS: u32 = u8::MAX as u32;

/// Fixed-width CPU bitmap shared by the topology and scheduler.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CpuMask([u64; 4]);

impl CpuMask {
    #[inline]
    const fn bit(index: usize) -> Option<(usize, u64)> {
        if index < 256 {
            Some((index / 64, 1u64 << (index % 64)))
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn assign(&mut self, index: usize, enabled: bool) {
        let Some((word, bit)) = Self::bit(index) else {
            return;
        };
        if enabled {
            self.0[word] |= bit;
        } else {
            self.0[word] &= !bit;
        }
    }

    #[inline]
    pub(crate) const fn count(self, limit: usize) -> usize {
        let limit = if limit < 256 { limit } else { 256 };
        let full_words = limit / 64;
        let tail_bits = limit % 64;
        let mut count = 0usize;
        let mut index = 0;
        while index < full_words {
            count += self.0[index].count_ones() as usize;
            index += 1;
        }
        if tail_bits != 0 {
            count += (self.0[full_words] & ((1u64 << tail_bits) - 1)).count_ones() as usize;
        }
        count
    }

    #[inline]
    pub(crate) fn next_set(self, from: usize, limit: usize) -> Option<usize> {
        let limit = limit.min(256);
        if from >= limit {
            return None;
        }

        let mut word_index = from / 64;
        let mut word = self.0[word_index] & (u64::MAX << (from % 64));
        loop {
            if word != 0 {
                let index = word_index * 64 + word.trailing_zeros() as usize;
                return (index < limit).then_some(index);
            }
            word_index += 1;
            if word_index * 64 >= limit {
                return None;
            }
            word = self.0[word_index];
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn contains(&self, index: usize) -> bool {
        Self::bit(index)
            .map(|(word, bit)| self.0[word] & bit != 0)
            .unwrap_or(false)
    }
}

/// Position of a logical processor in the configured socket, core and thread layout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CpuSlot(u8);

impl CpuSlot {
    pub const BOOTSTRAP: Self = Self(0);

    pub const fn from_index(index: usize) -> Option<Self> {
        if index < XAPIC_MAX_LOGICAL_PROCESSORS as usize {
            Some(Self(index as u8))
        } else {
            None
        }
    }

    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CpuPopulation(CpuMask);

impl CpuPopulation {
    pub(crate) fn leading(count: NonZeroU32) -> Self {
        let mut population = Self::default();
        for index in 0..count.get() as usize {
            population.0.assign(index, true);
        }
        population
    }

    pub(crate) fn occupy(&mut self, slot: CpuSlot) {
        self.0.assign(slot.index(), true);
    }

    pub(crate) fn contains(self, slot: CpuSlot) -> bool {
        self.0.contains(slot.index())
    }

    pub(crate) const fn count(self) -> usize {
        self.0.count(XAPIC_MAX_LOGICAL_PROCESSORS as usize)
    }

    fn first_slot_outside(self, count: u32) -> Option<CpuSlot> {
        self.0
            .next_set(count as usize, XAPIC_MAX_LOGICAL_PROCESSORS as usize)
            .and_then(CpuSlot::from_index)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct CpuLayoutLimits {
    cores: u32,
    threads: u32,
    logical: u32,
}

impl CpuLayoutLimits {
    pub(crate) const BOCHS: Self = Self {
        cores: BX_CPU_CORES_LIMIT,
        threads: BX_CPU_HT_THREADS_LIMIT,
        logical: BX_MAX_SMP_THREADS_SUPPORTED,
    };
    #[cfg(feature = "qemu-state")]
    pub(crate) const XAPIC: Self = Self {
        cores: XAPIC_MAX_LOGICAL_PROCESSORS,
        threads: XAPIC_MAX_LOGICAL_PROCESSORS,
        logical: XAPIC_MAX_LOGICAL_PROCESSORS,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTopology {
    n_processors: u32,
    n_cores: u32,
    n_threads: u32,
}

impl CpuTopology {
    #[inline]
    pub const fn new_unchecked(n_processors: u32, n_cores: u32, n_threads: u32) -> Self {
        Self {
            n_processors,
            n_cores,
            n_threads,
        }
    }

    #[inline]
    pub const fn n_processors(self) -> u32 {
        self.n_processors
    }

    #[inline]
    pub const fn n_cores(self) -> u32 {
        self.n_cores
    }

    #[inline]
    pub const fn n_threads(self) -> u32 {
        self.n_threads
    }

    #[inline]
    pub const fn package_logical_count(self) -> u32 {
        self.n_cores * self.n_threads
    }

    #[inline]
    pub const fn cpu_count(self) -> u32 {
        self.n_processors * self.n_cores * self.n_threads
    }

    pub(crate) fn checked_cpu_count(self, limits: CpuLayoutLimits) -> Result<u32, BxParamError> {
        validate_component(
            "n_processors",
            self.n_processors,
            1,
            BX_CPU_PROCESSORS_LIMIT,
        )?;
        validate_component("n_cores", self.n_cores, 1, limits.cores)?;
        validate_component("n_threads", self.n_threads, 1, limits.threads)?;

        let count = self.cpu_count();
        if count > limits.logical {
            return Err(BxParamError::TooManyLogicalProcessors {
                count,
                max: limits.logical,
            });
        }
        Ok(count)
    }
}

impl Default for CpuTopology {
    fn default() -> Self {
        Self::new_unchecked(1, 1, 1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BxParamError {
    TopologyComponentOutOfRange {
        component: &'static str,
        value: u32,
        min: u32,
        max: u32,
    },
    TooManyLogicalProcessors {
        count: u32,
        max: u32,
    },
    PresentProcessorsExceedSlots {
        present: NonZeroU32,
        configured: CpuTopology,
    },
    MissingBootstrapProcessor,
    OccupiedSlotOutsideLayout {
        slot: CpuSlot,
        configured: CpuTopology,
    },
}

/// Fixed-capacity list of CPU features, replacing `Vec<X86Feature>` for no-alloc support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureList {
    features: [X86Feature; MAX_FEATURES],
    len: usize,
}

impl FeatureList {
    pub const fn new() -> Self {
        // X86Feature is repr-safe; use first variant as filler (never read past `len`).
        Self {
            features: [X86Feature::Isa386; MAX_FEATURES],
            len: 0,
        }
    }

    pub fn push(&mut self, feature: X86Feature) {
        assert!(self.len < MAX_FEATURES, "FeatureList overflow");
        self.features[self.len] = feature;
        self.len += 1;
    }

    pub fn iter(&self) -> impl Iterator<Item = &X86Feature> {
        self.features[..self.len].iter()
    }

    pub fn contains(&self, feature: &X86Feature) -> bool {
        self.features[..self.len].contains(feature)
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn len(&self) -> usize {
        self.len
    }
}

impl Default for FeatureList {
    fn default() -> Self {
        Self::new()
    }
}

/// What a triple fault does to the machine — Bochs `cpu: reset_on_triple_fault`.
///
/// Whichever is chosen, a processor running a VMX guest takes a triple-fault
/// VM exit first, and one running an SVM guest that intercepts `SHUTDOWN`
/// takes that exit; only a fault that reaches the host processor gets here.
///
/// Left unchosen ([`BxParams::on_triple_fault`] never called), a machine that
/// boots firmware resets, as Bochs does, and a machine set up without
/// firmware — [`Emulator::new_with_mode`](crate::emulator::Emulator::new_with_mode)
/// and [`Emulator::setup_cpu_mode`](crate::emulator::Emulator::setup_cpu_mode)
/// — shuts the processor down, because a reset would start it at a reset
/// vector nothing was loaded at. Bochs always boots firmware, so the second
/// default is this port's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum OnTripleFault {
    /// Reset the whole machine, processors and devices, as a hardware reset
    /// does. Bochs's default (`reset_on_triple_fault=1`), and what a guest
    /// that reboots by triple-faulting relies on.
    ResetTheMachine = 0,
    /// Leave the processor in the shutdown state, where only NMI, SMI and
    /// INIT reach it.
    ShutDown = 1,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BxParams {
    cpu_topology: CpuTopology,
    reserved_population: Option<CpuPopulation>,

    pub(crate) cpu_include_features: FeatureList,
    pub(crate) cpu_exclude_features: FeatureList,

    /// `None` until a caller chooses; see [`OnTripleFault`] for what the
    /// machine does then.
    pub(crate) cpu_on_triple_fault: Option<OnTripleFault>,
}

impl Default for BxParams {
    fn default() -> Self {
        Self {
            cpu_topology: CpuTopology::default(),
            reserved_population: None,
            cpu_include_features: FeatureList::new(),
            cpu_exclude_features: FeatureList::new(),
            cpu_on_triple_fault: None,
        }
    }
}

impl BxParams {
    #[inline]
    pub fn with_topology(
        self,
        n_processors: u32,
        n_cores: u32,
        n_threads: u32,
    ) -> core::result::Result<Self, BxParamError> {
        self.with_cpu_layout(
            CpuTopology::new_unchecked(n_processors, n_cores, n_threads),
            None,
            CpuLayoutLimits::BOCHS,
        )
    }

    /// Configure CPU slots and optionally populate only their leading slots.
    pub(crate) fn with_cpu_layout(
        mut self,
        configured: CpuTopology,
        present: Option<NonZeroU32>,
        limits: CpuLayoutLimits,
    ) -> core::result::Result<Self, BxParamError> {
        let count = configured.checked_cpu_count(limits)?;

        if let Some(present) = present.filter(|present| present.get() > count) {
            return Err(BxParamError::PresentProcessorsExceedSlots {
                present,
                configured,
            });
        }

        self.cpu_topology = configured;
        self.reserved_population = present
            .filter(|present| present.get() < count)
            .map(CpuPopulation::leading);
        Ok(self)
    }

    pub(crate) fn with_cpu_population(
        mut self,
        configured: CpuTopology,
        population: Option<CpuPopulation>,
        limits: CpuLayoutLimits,
    ) -> Result<Self, BxParamError> {
        let count = configured.checked_cpu_count(limits)?;
        if let Some(population) = population {
            if !population.contains(CpuSlot::BOOTSTRAP) {
                return Err(BxParamError::MissingBootstrapProcessor);
            }
            if let Some(slot) = population.first_slot_outside(count) {
                return Err(BxParamError::OccupiedSlotOutsideLayout { slot, configured });
            }
        }
        self.cpu_topology = configured;
        self.reserved_population = population.filter(|set| set.count() < count as usize);
        Ok(self)
    }

    #[inline]
    /// Hold a feature back from the processor this machine offers its guest.
    ///
    /// Bochs `cpuid: <feature>=0`. The feature leaves the ISA bitmask at
    /// initialisation, which is what every decode gate, `XSETBV` and the
    /// `CPUID` leaves derived from it all read — so a guest is never told it
    /// has something one of them would refuse.
    ///
    /// A machine setting rather than an engine one, deliberately: a guest that
    /// enabled a register file keeps it across a switch between engines, so
    /// the two must offer the same processor or the switch changes the
    /// hardware under a running guest.
    #[must_use]
    pub fn excluding(mut self, feature: X86Feature) -> Self {
        self.cpu_exclude_features.push(feature);
        self
    }

    /// Offer a feature the model does not carry — Bochs `cpuid: <feature>=1`.
    #[must_use]
    pub fn including(mut self, feature: X86Feature) -> Self {
        self.cpu_include_features.push(feature);
        self
    }

    /// Choose what a triple fault does — Bochs `cpu: reset_on_triple_fault`.
    /// See [`OnTripleFault`] for what happens when nothing is chosen.
    #[must_use]
    pub fn on_triple_fault(mut self, action: OnTripleFault) -> Self {
        self.cpu_on_triple_fault = Some(action);
        self
    }

    /// What a triple fault does on a machine that boots firmware: the
    /// caller's choice, or Bochs's default reset.
    pub(crate) fn on_triple_fault_with_firmware(&self) -> OnTripleFault {
        self.cpu_on_triple_fault
            .unwrap_or(OnTripleFault::ResetTheMachine)
    }

    /// What a triple fault does on a machine set up without firmware: the
    /// caller's choice, or shutdown, since nothing waits at its reset vector.
    pub(crate) fn on_triple_fault_without_firmware(&self) -> OnTripleFault {
        self.cpu_on_triple_fault.unwrap_or(OnTripleFault::ShutDown)
    }

    /// The configured CPU layout, including any reserved slots.
    pub fn cpu_topology(&self) -> CpuTopology {
        self.cpu_topology
    }

    /// The number of present processors.
    #[inline]
    pub fn cpu_count(&self) -> u32 {
        self.reserved_population
            .map_or_else(|| self.cpu_topology.cpu_count(), |set| set.count() as u32)
    }

    pub(crate) const fn reserved_population(&self) -> Option<CpuPopulation> {
        self.reserved_population
    }

    pub(crate) fn occupied_cpu_slots(&self) -> impl Iterator<Item = CpuSlot> + '_ {
        (0..self.cpu_topology.cpu_count() as usize)
            .filter_map(CpuSlot::from_index)
            .filter(|&slot| {
                self.reserved_population
                    .is_none_or(|set| set.contains(slot))
            })
    }
}

#[inline]
fn validate_component(
    component: &'static str,
    value: u32,
    min: u32,
    max: u32,
) -> core::result::Result<(), BxParamError> {
    if value < min || value > max {
        return Err(BxParamError::TopologyComponentOutOfRange {
            component,
            value,
            min,
            max,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_topology_is_uniprocessor() {
        let params = BxParams::default();

        assert_eq!(params.cpu_topology(), CpuTopology::new_unchecked(1, 1, 1));
        assert_eq!(params.cpu_count(), 1);
    }

    #[test]
    fn configured_cpu_layout_bounds_the_present_population() {
        let configured = CpuTopology::new_unchecked(1, 4, 1);
        let params = BxParams::default()
            .with_cpu_layout(configured, NonZeroU32::new(2), CpuLayoutLimits::BOCHS)
            .unwrap();
        assert_eq!(params.cpu_topology(), configured);
        assert_eq!(params.cpu_count(), 2);
        assert_eq!(params.with_topology(1, 4, 1).unwrap().cpu_count(), 4);

        let present = NonZeroU32::new(5).unwrap();
        assert_eq!(
            BxParams::default().with_cpu_layout(configured, Some(present), CpuLayoutLimits::BOCHS),
            Err(BxParamError::PresentProcessorsExceedSlots {
                present,
                configured
            })
        );
    }

    #[test]
    fn topology_uses_bochs_smp_limits_and_xapic_cap() {
        let params = BxParams::default()
            .with_topology(2, 4, 2)
            .expect("valid Bochs SMP topology");

        assert_eq!(params.cpu_topology(), CpuTopology::new_unchecked(2, 4, 2));
        assert_eq!(params.cpu_count(), 16);
        let four_thread_core = BxParams::default()
            .with_topology(1, 1, 4)
            .expect("Bochs allows up to four hardware threads per core");
        assert_eq!(
            four_thread_core.cpu_topology(),
            CpuTopology::new_unchecked(1, 1, 4)
        );
        assert_eq!(four_thread_core.cpu_count(), 4);

        assert_eq!(
            BxParams::default().with_topology(0, 1, 1),
            Err(BxParamError::TopologyComponentOutOfRange {
                component: "n_processors",
                value: 0,
                min: 1,
                max: BX_CPU_PROCESSORS_LIMIT,
            })
        );
        assert_eq!(
            BxParams::default().with_topology(BX_CPU_PROCESSORS_LIMIT + 1, 1, 1),
            Err(BxParamError::TopologyComponentOutOfRange {
                component: "n_processors",
                value: BX_CPU_PROCESSORS_LIMIT + 1,
                min: 1,
                max: BX_CPU_PROCESSORS_LIMIT,
            })
        );
        assert_eq!(
            BxParams::default().with_topology(1, BX_CPU_CORES_LIMIT + 1, 1),
            Err(BxParamError::TopologyComponentOutOfRange {
                component: "n_cores",
                value: BX_CPU_CORES_LIMIT + 1,
                min: 1,
                max: BX_CPU_CORES_LIMIT,
            })
        );
        assert_eq!(
            BxParams::default().with_topology(1, 1, BX_CPU_HT_THREADS_LIMIT + 1),
            Err(BxParamError::TopologyComponentOutOfRange {
                component: "n_threads",
                value: BX_CPU_HT_THREADS_LIMIT + 1,
                min: 1,
                max: BX_CPU_HT_THREADS_LIMIT,
            })
        );
        assert_eq!(
            BxParams::default().with_topology(BX_CPU_PROCESSORS_LIMIT, 1, 1),
            Err(BxParamError::TooManyLogicalProcessors {
                count: BX_CPU_PROCESSORS_LIMIT,
                max: BX_MAX_SMP_THREADS_SUPPORTED,
            })
        );
    }
}
