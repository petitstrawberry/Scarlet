//! The memory-mapped registers of the virtual GICv3 (`super::vgic`).
//!
//! The guest reaches them through stage-2 faults, and a VMM saves and restores
//! them through the KVM device attributes. The GIC has a single security state,
//! affinity routing only, and no LPIs.

use super::vgic::{
    CpuSet, GICD_CTLR_ENABLE_GRP0, GICD_CTLR_ENABLE_GRP1, Irq, PRIVATE_IRQS, State, Vgic, affinity,
};
use crate::sync::IrqSpinLock;

pub(super) const DIST_SIZE: u64 = 0x1_0000;
/// The frames of one redistributor: RD_base and SGI_base.
pub(super) const REDIST_SIZE: u64 = 0x2_0000;

const GICD_CTLR: u64 = 0x0000;
const GICD_TYPER: u64 = 0x0004;
const GICD_IIDR: u64 = 0x0008;
const GIC_PIDR2: u64 = 0xffe8;
const IGROUPR: u64 = 0x0080;
const ISENABLER: u64 = 0x0100;
const ICENABLER: u64 = 0x0180;
const ISPENDR: u64 = 0x0200;
const ICPENDR: u64 = 0x0280;
const ISACTIVER: u64 = 0x0300;
const ICACTIVER: u64 = 0x0380;
const IPRIORITYR: u64 = 0x0400;
const IPRIORITYR_END: u64 = 0x0800;
const ICFGR: u64 = 0x0c00;
const ICFGR_END: u64 = 0x0d00;
const IROUTER: u64 = 0x6000;
const IROUTER_END: u64 = 0x8000;

const GICR_IIDR: u64 = 0x0004;
const GICR_TYPER: u64 = 0x0008;
const GICR_WAKER: u64 = 0x0014;
const GICR_SGI_BASE: u64 = 0x1_0000;

const GICD_CTLR_ARE: u32 = 1 << 4;
const GICD_CTLR_DS: u32 = 1 << 6;
/// Ten bits of INTID, as there are no LPIs.
const GICD_TYPER_IDBITS: u32 = 9 << 19;
const GICR_TYPER_LAST: u64 = 1 << 4;
const GICR_WAKER_PROCESSOR_SLEEP: u32 = 1 << 1;
const GICR_WAKER_CHILDREN_ASLEEP: u32 = 1 << 2;
const IIDR_ARM: u32 = 0x43b;
const PIDR2_GICV3: u32 = 0x30;

/// Who accesses a register.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Accessor {
    /// The guest, on the vCPU with this index.
    Guest(usize),
    /// The VMM. A write to `ISPENDR` then sets the pending state as a whole,
    /// and lines have an attribute of their own.
    Vmm,
}

impl Accessor {
    fn cpu(self) -> Option<usize> {
        match self {
            Self::Guest(cpu) => Some(cpu),
            Self::Vmm => None,
        }
    }
}

/// Which registers an address belongs to.
#[derive(Clone, Copy)]
pub(super) enum Frame {
    Distributor,
    /// Of the vCPU with this index.
    Redistributor(usize),
}

/// Where the guest finds the GIC.
pub(super) struct GicMap(IrqSpinLock<(Option<u64>, Option<u64>)>);

impl GicMap {
    pub const fn new() -> Self {
        Self(IrqSpinLock::new((None, None)))
    }

    pub fn set_distributor(&self, base: u64) {
        self.0.lock().0 = Some(base);
    }

    pub fn set_redistributors(&self, base: u64) {
        self.0.lock().1 = Some(base);
    }

    pub fn distributor(&self) -> Option<u64> {
        self.0.lock().0
    }

    pub fn redistributors(&self) -> Option<u64> {
        self.0.lock().1
    }
}

/// The registers that affect a range of interrupts, `bits` each.
fn interrupts(offset: u64, base: u64, bits: usize) -> (usize, usize) {
    let per_register = 32 / bits;
    ((offset - base) as usize / 4 * per_register, per_register)
}

impl Vgic {
    /// The frame at guest address `ipa` and the offset in it, once the guest
    /// programs this GIC.
    pub fn decode(&self, map: &GicMap, ipa: u64) -> Option<(Frame, u64)> {
        let (distributor, redistributors) = *map.0.lock();
        if let Some(offset) = distributor.and_then(|base| ipa.checked_sub(base))
            && offset < DIST_SIZE
        {
            return self
                .is_initialized()
                .then_some((Frame::Distributor, offset));
        }
        let offset = redistributors.and_then(|base| ipa.checked_sub(base))?;
        let id = u32::try_from(offset / REDIST_SIZE).ok()?;
        let state = self.state.lock();
        let cpu = state.registers.then(|| state.cpu_by_id(id))??;
        Some((Frame::Redistributor(cpu), offset % REDIST_SIZE))
    }

    /// Read `size` bytes. What is not a register reads as zero.
    pub fn read(&self, accessor: Accessor, frame: Frame, offset: u64, size: u8) -> u64 {
        let state = self.state.lock();
        let word = |offset: u64| u64::from(state.read_word(accessor, frame, offset));
        let aligned = offset & !3;
        match size {
            8 => word(aligned) | word(aligned + 4) << 32,
            4 => word(aligned),
            _ => word(aligned) >> ((offset % 4) * 8) & ((1 << (size * 8)) - 1),
        }
    }

    /// Write `size` bytes. A write to what is not a register has no effect.
    pub fn write(&self, accessor: Accessor, frame: Frame, offset: u64, size: u8, value: u64) {
        let mut state = self.state.lock();
        let aligned = offset & !3;
        let mut affected = CpuSet::default();
        let mut write = |offset: u64, value: u32, mask: u32| {
            state.write_word(accessor, frame, offset, value, mask, &mut affected);
        };
        match size {
            8 => {
                write(aligned, value as u32, u32::MAX);
                write(aligned + 4, (value >> 32) as u32, u32::MAX);
            }
            4 => write(aligned, value as u32, u32::MAX),
            _ => {
                let shift = (offset % 4) * 8;
                let mask = ((1u32 << (size * 8)) - 1) << shift;
                write(aligned, (value as u32) << shift, mask);
            }
        }
        drop(state);
        self.notify(affected);
    }

    /// The lines of the 32 interrupts from `first` on.
    pub fn read_lines(&self, cpu: usize, first: usize) -> u32 {
        let state = self.state.lock();
        state.collect(Some(cpu), first, 1, |irq| u32::from(irq.line))
    }

    pub fn write_lines(&self, cpu: usize, first: usize, lines: u32) {
        let mut state = self.state.lock();
        let mut affected = CpuSet::default();
        for bit in 0..32 {
            affected.insert(state.update(Some(cpu), first + bit, |irq| {
                irq.line = lines >> bit & 1 != 0;
            }));
        }
        drop(state);
        self.notify(affected);
    }
}

impl State {
    /// A register made of `bits` per interrupt.
    fn collect(
        &self,
        cpu: Option<usize>,
        first: usize,
        bits: usize,
        field: impl Fn(&Irq) -> u32,
    ) -> u32 {
        (0..32 / bits).fold(0, |value, index| {
            let irq = self.irq(cpu, first + index);
            value | irq.map_or(0, &field) << (index * bits)
        })
    }

    fn read_word(&self, accessor: Accessor, frame: Frame, offset: u64) -> u32 {
        match frame {
            Frame::Distributor => match offset {
                GICD_CTLR => self.ctlr | GICD_CTLR_ARE | GICD_CTLR_DS,
                GICD_TYPER => (self.irq_count().div_ceil(32) as u32 - 1) | GICD_TYPER_IDBITS,
                GICD_IIDR => IIDR_ARM,
                GIC_PIDR2 => PIDR2_GICV3,
                IROUTER..IROUTER_END => {
                    let intid = (offset - IROUTER) as usize / 8;
                    let route = self.spi(intid).map_or(0, |irq| irq.route);
                    (route >> (offset % 8 * 8)) as u32
                }
                _ => self.read_irqs(accessor, None, offset),
            },
            Frame::Redistributor(cpu) => match offset {
                GICR_IIDR => IIDR_ARM,
                GICR_TYPER => self.redistributor_type(cpu) as u32,
                0x000c => (self.redistributor_type(cpu) >> 32) as u32,
                GICR_WAKER if self.cpus[cpu].asleep => {
                    GICR_WAKER_PROCESSOR_SLEEP | GICR_WAKER_CHILDREN_ASLEEP
                }
                GIC_PIDR2 => PIDR2_GICV3,
                GICR_SGI_BASE.. => self.read_irqs(accessor, Some(cpu), offset - GICR_SGI_BASE),
                _ => 0,
            },
        }
    }

    fn redistributor_type(&self, cpu: usize) -> u64 {
        let id = self.cpu_id(cpu);
        let last = self.last_cpu_id() == Some(id);
        u64::from(affinity(id)) << 32
            | u64::from(id & 0xffff) << 8
            | if last { GICR_TYPER_LAST } else { 0 }
    }

    fn spi(&self, intid: usize) -> Option<&Irq> {
        (intid >= PRIVATE_IRQS).then(|| self.irq(None, intid))?
    }

    /// A register that the distributor has for SPIs and, without a `cpu`,
    /// nothing else, and each redistributor for the private interrupts.
    fn read_irqs(&self, accessor: Accessor, cpu: Option<usize>, offset: u64) -> u32 {
        let register = |base: u64, bits: usize, field: &dyn Fn(&Irq) -> u32| {
            let (first, count) = interrupts(offset, base, bits);
            let private = first + count <= PRIVATE_IRQS;
            if private == cpu.is_some() {
                self.collect(cpu, first, bits, field)
            } else {
                0
            }
        };
        match offset {
            IGROUPR..ISENABLER => register(IGROUPR, 1, &|irq| irq.group1.into()),
            ISENABLER..ICENABLER => register(ISENABLER, 1, &|irq| irq.enabled.into()),
            ICENABLER..ISPENDR => register(ICENABLER, 1, &|irq| irq.enabled.into()),
            ISPENDR..ISACTIVER => {
                let base = offset & !(ICPENDR - ISPENDR - 1);
                register(base, 1, &|irq| {
                    // The VMM reads the line by itself.
                    let pending = match accessor {
                        Accessor::Guest(_) => irq.pending(),
                        Accessor::Vmm => irq.latch,
                    };
                    pending.into()
                })
            }
            ISACTIVER..ICACTIVER => register(ISACTIVER, 1, &|irq| irq.active.into()),
            ICACTIVER..IPRIORITYR => register(ICACTIVER, 1, &|irq| irq.active.into()),
            IPRIORITYR..IPRIORITYR_END => register(IPRIORITYR, 8, &|irq| irq.priority.into()),
            ICFGR..ICFGR_END => register(ICFGR, 2, &|irq| u32::from(irq.edge) << 1),
            _ => 0,
        }
    }

    fn write_word(
        &mut self,
        accessor: Accessor,
        frame: Frame,
        offset: u64,
        value: u32,
        mask: u32,
        affected: &mut CpuSet,
    ) {
        match (frame, offset) {
            (Frame::Distributor, GICD_CTLR) => {
                self.ctlr = value & (GICD_CTLR_ENABLE_GRP0 | GICD_CTLR_ENABLE_GRP1);
                // What was held back may be due now, on any vCPU.
                (0..self.cpus.len()).for_each(|cpu| affected.insert(Some(cpu)));
            }
            (Frame::Distributor, IROUTER..IROUTER_END) => {
                let intid = (offset - IROUTER) as usize / 8;
                let Some(irq) = self.spi(intid) else { return };
                let shift = offset % 8 * 8;
                let mask = u64::from(mask) << shift;
                let route = irq.route & !mask | u64::from(value) << shift & mask;
                affected.insert(self.set_route(intid, route));
            }
            (Frame::Distributor, _) => {
                self.write_irqs(accessor, None, offset, value, mask, affected);
            }
            (Frame::Redistributor(cpu), GICR_WAKER) => {
                self.cpus[cpu].asleep = value & GICR_WAKER_PROCESSOR_SLEEP != 0;
            }
            (Frame::Redistributor(cpu), GICR_SGI_BASE..) => {
                let offset = offset - GICR_SGI_BASE;
                self.write_irqs(accessor, Some(cpu), offset, value, mask, affected);
            }
            _ => {}
        }
    }

    fn write_irqs(
        &mut self,
        accessor: Accessor,
        cpu: Option<usize>,
        offset: u64,
        value: u32,
        mask: u32,
        affected: &mut CpuSet,
    ) {
        let vmm = accessor == Accessor::Vmm;
        let accessor = accessor.cpu();
        // SPIs have no vCPU of their own; one that the VMM makes active is
        // where it is routed.
        let mut each = |base: u64, bits: usize, change: &dyn Fn(&mut Irq, u32)| {
            let (first, count) = interrupts(offset, base, bits);
            if (first + count <= PRIVATE_IRQS) != cpu.is_some() {
                return;
            }
            for index in 0..count {
                let field = (1u32 << bits) - 1;
                if mask >> (index * bits) & field == 0 {
                    continue;
                }
                let field = value >> (index * bits) & field;
                affected.insert(self.update(cpu, first + index, |irq| change(irq, field)));
            }
        };
        match offset {
            IGROUPR..ISENABLER => each(IGROUPR, 1, &|irq, bit| irq.group1 = bit != 0),
            ISENABLER..ICENABLER => each(ISENABLER, 1, &|irq, bit| irq.enabled |= bit != 0),
            ICENABLER..ISPENDR => each(ICENABLER, 1, &|irq, bit| irq.enabled &= bit == 0),
            ISPENDR..ICPENDR => each(ISPENDR, 1, &|irq, bit| {
                if bit != 0 || vmm {
                    State::set_pending(irq, accessor, bit != 0);
                }
            }),
            ICPENDR..ISACTIVER => each(ICPENDR, 1, &|irq, bit| {
                if bit != 0 && !vmm {
                    State::set_pending(irq, accessor, false);
                }
            }),
            ISACTIVER..ICACTIVER => each(ISACTIVER, 1, &|irq, bit| {
                if bit != 0 {
                    State::set_active(irq, cpu.or(accessor), accessor, true);
                }
            }),
            ICACTIVER..IPRIORITYR => each(ICACTIVER, 1, &|irq, bit| {
                if bit != 0 {
                    State::set_active(irq, cpu.or(accessor), accessor, false);
                }
            }),
            IPRIORITYR..IPRIORITYR_END => {
                each(IPRIORITYR, 8, &|irq, value| irq.priority = value as u8);
            }
            // SGIs are always edges.
            ICFGR if cpu.is_some() => {}
            ICFGR..ICFGR_END => each(ICFGR, 2, &|irq, value| irq.edge = value & 2 != 0),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::vgic::VcpuSignal;
    use super::*;

    fn gic() -> Vgic {
        let gic = Vgic::new();
        for id in 0..2 {
            gic.add_cpu(id, VcpuSignal::new()).unwrap();
        }
        gic.init(96).unwrap();
        gic
    }

    const GUEST: Accessor = Accessor::Guest(0);

    #[test_case]
    fn frames_are_found_by_address() {
        let (gic, map) = (gic(), GicMap::new());
        assert!(gic.decode(&map, 0x800_0000).is_none());
        map.set_distributor(0x800_0000);
        map.set_redistributors(0x80a_0000);
        let find = |ipa| gic.decode(&map, ipa);
        assert!(matches!(
            find(0x800_0104),
            Some((Frame::Distributor, 0x104))
        ));
        assert!(find(0x801_0000).is_none());
        assert!(matches!(
            find(0x80d_0080),
            Some((Frame::Redistributor(1), 0x1_0080))
        ));
        assert!(find(0x80e_0000).is_none());
    }

    #[test_case]
    fn registers_describe_the_topology() {
        let gic = gic();
        let typer = |cpu| gic.read(GUEST, Frame::Redistributor(cpu), GICR_TYPER, 8);
        assert_eq!(typer(0), 0);
        assert_eq!(typer(1), 1 << 32 | 1 << 8 | GICR_TYPER_LAST);
        let distributor = |offset| gic.read(GUEST, Frame::Distributor, offset, 4);
        assert_eq!(distributor(GICD_TYPER) & 0x1f, 2);
        assert_eq!(distributor(GIC_PIDR2) >> 4 & 0xf, 3);
        assert_eq!(
            distributor(GICD_CTLR),
            u64::from(GICD_CTLR_ARE | GICD_CTLR_DS)
        );
    }

    #[test_case]
    fn set_and_clear_registers_affect_the_written_bits_only() {
        let gic = gic();
        let frame = Frame::Distributor;
        gic.write(GUEST, frame, ISENABLER + 4, 4, 0b1110);
        gic.write(GUEST, frame, ICENABLER + 4, 4, 0b0100);
        assert_eq!(gic.read(GUEST, frame, ISENABLER + 4, 4), 0b1010);
        // Private interrupts are not in the distributor.
        gic.write(GUEST, frame, ISENABLER, 4, 1);
        assert_eq!(gic.read(GUEST, frame, ISENABLER, 4), 0);
        gic.write(GUEST, frame, IPRIORITYR + 34, 1, 0x20);
        assert_eq!(gic.read(GUEST, frame, IPRIORITYR + 32, 4), 0x8020_8080);
        assert_eq!(gic.read(GUEST, frame, IPRIORITYR + 34, 1), 0x20);
        gic.write(GUEST, frame, IROUTER + 8 * 33, 8, 1);
        assert_eq!(gic.read(GUEST, frame, IROUTER + 8 * 33, 8), 1);
        // Redistributors keep theirs apart.
        let enable = GICR_SGI_BASE + ISENABLER;
        gic.write(GUEST, Frame::Redistributor(1), enable, 4, 1 << 27);
        assert_eq!(gic.read(GUEST, Frame::Redistributor(0), enable, 4), 0);
        assert_eq!(gic.read(GUEST, Frame::Redistributor(1), enable, 4), 1 << 27);
    }

    #[test_case]
    fn the_vmm_restores_pending_state_as_a_whole() {
        let gic = gic();
        let (vmm, frame) = (Accessor::Vmm, Frame::Distributor);
        gic.write(GUEST, frame, ISPENDR + 4, 4, 0b11);
        gic.write(vmm, frame, ISPENDR + 4, 4, 0b10);
        assert_eq!(gic.read(vmm, frame, ISPENDR + 4, 4), 0b10);
        gic.write_lines(0, 32, 0b100);
        assert_eq!(gic.read_lines(0, 32), 0b100);
        assert_eq!(gic.read(vmm, frame, ISPENDR + 4, 4), 0b10);
        assert_eq!(gic.read(GUEST, frame, ISPENDR + 4, 4), 0b110);
        gic.write(vmm, frame, ISACTIVER + 4, 4, 0b1);
        assert_eq!(gic.read(vmm, frame, ISACTIVER + 4, 4), 0b1);
    }
}
