//! `arm_gic` v12 in QEMU 11.2.0 `hw/intc/arm_gic_common.c`.

use core::fmt;

use rusty_box_core::snap::qemu::{DeviceSection, DeviceSubsection, FramingFault, SectionReader};
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};

use crate::devices::gicv2::{
    GicShape, GicV2, PhysicalGicRestoreFault, PhysicalGicState, PhysicalInterruptState,
    PriorityBits,
};
use crate::snapshot::ArmSnapshotFault;

pub(super) const GIC: &[u8] = b"arm_gic";
const VERSION: u32 = 12;
const WIRE_CPU_COUNT: usize = 8;
const WIRE_IRQ_COUNT: usize = 1020;
const PRIVATE_IRQ_COUNT: usize = 32;
const SGI_COUNT: usize = 16;
const ACTIVE_PRIORITY_REGISTERS: usize = 4;
const IRQ_COUNT: usize = PRIVATE_IRQ_COUNT + 256;

type GicResult<T, E> = Result<T, SnapError<ArmGicFault, E>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GicCpuField {
    Control,
    Priority(u16),
    SgiSources(u8),
    PriorityMask,
    RunningPriority,
    CurrentPending,
    BinaryPoint,
    AliasedBinaryPoint,
    ActivePriority(u8),
    NonsecureActivePriority(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GicInterruptField {
    Enabled,
    Pending,
    Active,
    Level,
    Model,
    Group,
    Target,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmGicFault {
    Framing(FramingFault),
    Section(DeviceSection),
    Subsection(DeviceSubsection),
    DistributorControl(u32),
    CpuField {
        register: GicCpuField,
        cpu: u8,
        value: u32,
    },
    InterruptField {
        interrupt: u16,
        field: GicInterruptField,
        value: u8,
    },
    UnimplementedInterrupt(u16),
    NativeShape {
        shape: GicShape,
        virtual_interface: bool,
    },
    Native(SnapError<ArmSnapshotFault>),
    PendingMismatch {
        saved: u16,
        derived: u32,
    },
}

impl fmt::Display for ArmGicFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "QEMU Arm GIC state: {self:?}")
    }
}

impl core::error::Error for ArmGicFault {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Framing(source) => Some(source),
            Self::Native(source) => Some(source),
            _ => None,
        }
    }
}

/// Interrupt state for the one CPU in the supported wire profile. The mask
/// fields retain QEMU's distinction between CPU0 and shared broadcasts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GicInterrupt {
    pub enabled: u8,
    pub pending: u8,
    pub active: u8,
    pub level: u8,
    pub edge_trigger: bool,
    pub group: u8,
    pub priority: u8,
}

/// GICv2 state for one TCG CPU with 256 SPIs, eight priority bits, and no
/// security or virtualization extensions. The v12 body reserves enough
/// space for eight CPUs and 1020 interrupts even on this smaller machine.
pub struct ArmGicSection {
    dist_ctlr: u32,
    cpu_ctlr: u32,
    interrupts: [GicInterrupt; IRQ_COUNT],
    sgi_sources: [u8; SGI_COUNT],
    priority_mask: u8,
    running_priority: u16,
    current_pending: u16,
    binary_point: u8,
    aliased_binary_point: u8,
    apr: [u32; ACTIVE_PRIORITY_REGISTERS],
    nsapr: [u32; ACTIVE_PRIORITY_REGISTERS],
}

impl ArmGicSection {
    pub(super) fn capture_from(gic: &GicV2) -> Result<Self, ArmGicFault> {
        let shape = gic.shape();
        let virtual_interface =
            gic.extensions() == crate::devices::gicv2::GicExtensions::Virtualization;
        if shape.spis.get() != (IRQ_COUNT - PRIVATE_IRQ_COUNT) as u32
            || shape.priority_bits != PriorityBits::Eight
            || virtual_interface
        {
            return Err(ArmGicFault::NativeShape {
                shape,
                virtual_interface,
            });
        }
        let state = gic.physical_checkpoint();
        let interrupts = core::array::from_fn(|id| {
            let saved = gic.physical_interrupt(id);
            let shared = if id < PRIVATE_IRQ_COUNT { 1 } else { 0xFF };
            GicInterrupt {
                enabled: if id < SGI_COUNT {
                    0xFF
                } else {
                    u8::from(saved.enabled) * shared
                },
                pending: u8::from(saved.pending),
                active: u8::from(saved.active),
                level: u8::from(saved.level) * shared,
                edge_trigger: saved.edge,
                group: u8::from(saved.group1) * shared,
                priority: saved.priority,
            }
        });
        Ok(Self {
            dist_ctlr: state.dist_ctlr,
            cpu_ctlr: state.cpu_ctlr,
            interrupts,
            sgi_sources: state.sgi_sources,
            priority_mask: state.pmr,
            running_priority: state.running_priority,
            current_pending: state.current_pending,
            binary_point: state.bpr,
            aliased_binary_point: state.abpr,
            apr: state.apr,
            nsapr: state.nsapr,
        })
    }

    /// Decode the pinned physical GIC without reading an unknown subsection.
    pub fn read<R: SnapRead>(
        section: &DeviceSection,
        src: &mut SectionReader<R>,
    ) -> GicResult<Self, R::Error> {
        if section.name().as_bytes() != GIC
            || section.instance().wire() != 0
            || section.version().wire() != VERSION
        {
            return Err(SnapError::Rejected(ArmGicFault::Section(*section)));
        }
        let dist_ctlr = src.read_be_u32()?;
        if dist_ctlr & !3 != 0 {
            return Err(SnapError::Rejected(ArmGicFault::DistributorControl(
                dist_ctlr,
            )));
        }
        let cpu_ctlr = read_cpu_field(src, GicCpuField::Control, SectionReader::read_be_u32)?;
        if cpu_ctlr & !0x21F != 0 {
            return Err(cpu_fault(GicCpuField::Control, 0, cpu_ctlr));
        }
        let mut interrupts = [GicInterrupt::default(); IRQ_COUNT];
        for id in 0..WIRE_IRQ_COUNT {
            let enabled = src.read_u8()?;
            let pending = src.read_u8()?;
            let active = src.read_u8()?;
            let level = src.read_u8()?;
            let model = src.read_bool()?;
            let edge_trigger = src.read_bool()?;
            let group = src.read_u8()?;
            let interrupt = GicInterrupt {
                enabled,
                pending,
                active,
                level,
                edge_trigger,
                group,
                priority: 0,
            };
            if let Some(slot) = interrupts.get_mut(id) {
                check_interrupt(id, model, interrupt).map_err(SnapError::Rejected)?;
                *slot = interrupt;
            } else if model || interrupt != GicInterrupt::default() {
                return Err(SnapError::Rejected(ArmGicFault::UnimplementedInterrupt(
                    id as u16,
                )));
            }
        }
        for id in 0..WIRE_IRQ_COUNT {
            let value = src.read_u8()?;
            if value != 1 {
                return Err(SnapError::Rejected(ArmGicFault::InterruptField {
                    interrupt: id as u16,
                    field: GicInterruptField::Target,
                    value,
                }));
            }
        }
        for (id, interrupt) in interrupts[..PRIVATE_IRQ_COUNT].iter_mut().enumerate() {
            interrupt.priority = read_cpu_field(
                src,
                GicCpuField::Priority(id as u16),
                SectionReader::read_u8,
            )?;
        }
        for id in PRIVATE_IRQ_COUNT..WIRE_IRQ_COUNT {
            let priority = src.read_u8()?;
            if let Some(interrupt) = interrupts.get_mut(id) {
                interrupt.priority = priority;
            } else if priority != 0 {
                return Err(SnapError::Rejected(ArmGicFault::UnimplementedInterrupt(
                    id as u16,
                )));
            }
        }
        let mut sgi_sources = [0; SGI_COUNT];
        for (id, sources) in sgi_sources.iter_mut().enumerate() {
            let field = GicCpuField::SgiSources(id as u8);
            *sources = read_cpu_field(src, field, SectionReader::read_u8)?;
            check_cpu_range(field, (*sources).into(), 0, 1)?;
        }
        let mask = read_cpu_field(src, GicCpuField::PriorityMask, SectionReader::read_be_u16)?;
        let priority_mask =
            u8::try_from(mask).map_err(|_| cpu_fault(GicCpuField::PriorityMask, 0, mask.into()))?;
        let running_priority = read_cpu_field(
            src,
            GicCpuField::RunningPriority,
            SectionReader::read_be_u16,
        )?;
        check_cpu_range(
            GicCpuField::RunningPriority,
            running_priority.into(),
            0,
            0x100,
        )?;
        let current_pending =
            read_cpu_field(src, GicCpuField::CurrentPending, SectionReader::read_be_u16)?;
        if current_pending != 1023 && usize::from(current_pending) >= IRQ_COUNT {
            return Err(cpu_fault(
                GicCpuField::CurrentPending,
                0,
                current_pending.into(),
            ));
        }
        let binary_point = read_cpu_field(src, GicCpuField::BinaryPoint, SectionReader::read_u8)?;
        check_cpu_range(GicCpuField::BinaryPoint, binary_point.into(), 0, 7)?;
        let aliased_binary_point =
            read_cpu_field(src, GicCpuField::AliasedBinaryPoint, SectionReader::read_u8)?;
        check_cpu_range(
            GicCpuField::AliasedBinaryPoint,
            aliased_binary_point.into(),
            1,
            7,
        )?;
        let mut apr = [0; ACTIVE_PRIORITY_REGISTERS];
        for (index, value) in apr.iter_mut().enumerate() {
            *value = read_cpu_field(
                src,
                GicCpuField::ActivePriority(index as u8),
                SectionReader::read_be_u32,
            )?;
        }
        let mut nsapr = [0; ACTIVE_PRIORITY_REGISTERS];
        for (index, value) in nsapr.iter_mut().enumerate() {
            *value = read_cpu_field(
                src,
                GicCpuField::NonsecureActivePriority(index as u8),
                SectionReader::read_be_u32,
            )?;
        }
        if let Some(subsection) = src
            .read_subsection(GIC)
            .map_err(|error| error.map_fault(ArmGicFault::Framing))?
        {
            return Err(SnapError::Rejected(ArmGicFault::Subsection(subsection)));
        }
        Ok(Self {
            dist_ctlr,
            cpu_ctlr,
            interrupts,
            sgi_sources,
            priority_mask,
            running_priority,
            current_pending,
            binary_point,
            aliased_binary_point,
            apr,
            nsapr,
        })
    }

    pub fn interrupt(&self, interrupt: u16) -> Option<GicInterrupt> {
        self.interrupts.get(usize::from(interrupt)).copied()
    }

    /// The interrupt selected by the saved GIC, if any.
    pub const fn current_pending(&self) -> Option<u16> {
        if self.current_pending == 1023 {
            None
        } else {
            Some(self.current_pending)
        }
    }

    pub const fn running_priority(&self) -> u16 {
        self.running_priority
    }

    /// Validate and restore the distributor and CPU interface of a matching
    /// native GICv2. Board identity and interrupt wiring belong to the GIC.
    pub fn restore_into(&self, gic: &mut GicV2) -> Result<(), ArmGicFault> {
        let interrupts = self.interrupts.iter().map(|irq| PhysicalInterruptState {
            enabled: irq.enabled & 1 != 0,
            pending: irq.pending & 1 != 0,
            active: irq.active & 1 != 0,
            level: irq.level & 1 != 0,
            group1: irq.group & 1 != 0,
            edge: irq.edge_trigger,
            priority: irq.priority,
        });
        let state = PhysicalGicState {
            priority_bits: PriorityBits::Eight,
            dist_ctlr: self.dist_ctlr,
            cpu_ctlr: self.cpu_ctlr,
            sgi_sources: self.sgi_sources,
            pmr: self.priority_mask,
            running_priority: self.running_priority,
            current_pending: self.current_pending,
            bpr: self.binary_point,
            abpr: self.aliased_binary_point,
            apr: self.apr,
            nsapr: self.nsapr,
        };
        gic.restore_physical_state(state, interrupts)
            .map_err(|error| match error {
                PhysicalGicRestoreFault::Shape {
                    shape,
                    virtual_interface,
                } => ArmGicFault::NativeShape {
                    shape,
                    virtual_interface,
                },
                PhysicalGicRestoreFault::Invalid(source) => ArmGicFault::Native(source),
                PhysicalGicRestoreFault::PendingMismatch { saved, derived } => {
                    ArmGicFault::PendingMismatch { saved, derived }
                }
            })
    }

    /// Write the fixed-width v12 body. The caller writes the section header
    /// and footer. Inactive slots were checked when decoded.
    pub fn write_body<W: SnapWrite>(&self, dest: &mut W) -> StreamResult<W::Error> {
        dest.write_bytes(&self.dist_ctlr.to_be_bytes())?;
        write_cpu_field(dest, self.cpu_ctlr.to_be_bytes())?;
        for irq in self.interrupts {
            dest.write_bytes(&[
                irq.enabled,
                irq.pending,
                irq.active,
                irq.level,
                0,
                u8::from(irq.edge_trigger),
                irq.group,
            ])?;
        }
        dest.write_bytes(&[0; (WIRE_IRQ_COUNT - IRQ_COUNT) * 7])?;
        dest.write_bytes(&[1; WIRE_IRQ_COUNT])?;
        for irq in &self.interrupts[..PRIVATE_IRQ_COUNT] {
            write_cpu_field(dest, [irq.priority])?;
        }
        for irq in &self.interrupts[PRIVATE_IRQ_COUNT..] {
            dest.write_u8(irq.priority)?;
        }
        dest.write_bytes(&[0; WIRE_IRQ_COUNT - IRQ_COUNT])?;
        for source in self.sgi_sources {
            write_cpu_field(dest, [source])?;
        }
        write_cpu_field(dest, u16::from(self.priority_mask).to_be_bytes())?;
        write_cpu_field(dest, self.running_priority.to_be_bytes())?;
        write_cpu_field(dest, self.current_pending.to_be_bytes())?;
        write_cpu_field(dest, [self.binary_point])?;
        write_cpu_field(dest, [self.aliased_binary_point])?;
        for priority in self.apr.into_iter().chain(self.nsapr) {
            write_cpu_field(dest, priority.to_be_bytes())?;
        }
        Ok(())
    }
}

fn check_interrupt(id: usize, model: bool, irq: GicInterrupt) -> Result<(), ArmGicFault> {
    use GicInterruptField::{Active, Enabled, Group, Level, Model, Pending};

    // SGIs and shared enables use QEMU's ALL_CPU_MASK. The active state
    // of an SPI can be set for CPU0 by IAR or for all slots by GICD.
    let shared = if id < PRIVATE_IRQ_COUNT { 1 } else { 0xFF };
    let enabled = if id < SGI_COUNT {
        irq.enabled == 0xFF
    } else {
        irq.enabled == 0 || irq.enabled == shared
    };
    let level = if id < SGI_COUNT {
        irq.level == 0
    } else {
        irq.level == 0 || irq.level == shared
    };
    for (field, value, valid) in [
        (Enabled, irq.enabled, enabled),
        (Pending, irq.pending, irq.pending <= 1),
        (Active, irq.active, irq.active <= 1 || irq.active == shared),
        (Level, irq.level, level),
        (Model, u8::from(model), !model),
        (Group, irq.group, irq.group == 0 || irq.group == shared),
    ] {
        if !valid {
            return Err(ArmGicFault::InterruptField {
                interrupt: id as u16,
                field,
                value,
            });
        }
    }
    Ok(())
}

fn read_cpu_field<R: SnapRead, T: Copy + Into<u32>>(
    src: &mut SectionReader<R>,
    register: GicCpuField,
    read: impl Fn(&mut SectionReader<R>) -> StreamResult<R::Error, T>,
) -> GicResult<T, R::Error> {
    let cpu0 = read(src)?;
    for cpu in 1..WIRE_CPU_COUNT as u8 {
        let value = read(src)?.into();
        if value != 0 {
            return Err(cpu_fault(register, cpu, value));
        }
    }
    Ok(cpu0)
}

fn write_cpu_field<const WIDTH: usize, W: SnapWrite>(
    dest: &mut W,
    value: [u8; WIDTH],
) -> StreamResult<W::Error> {
    dest.write_bytes(&value)?;
    let unused = [0; WIDTH];
    for _ in 1..WIRE_CPU_COUNT {
        dest.write_bytes(&unused)?;
    }
    Ok(())
}

fn check_cpu_range<E>(
    register: GicCpuField,
    value: u32,
    minimum: u32,
    maximum: u32,
) -> GicResult<(), E> {
    if !(minimum..=maximum).contains(&value) {
        return Err(cpu_fault(register, 0, value));
    }
    Ok(())
}

const fn cpu_fault<E>(register: GicCpuField, cpu: u8, value: u32) -> SnapError<ArmGicFault, E> {
    SnapError::Rejected(ArmGicFault::CpuField {
        register,
        cpu,
        value,
    })
}
