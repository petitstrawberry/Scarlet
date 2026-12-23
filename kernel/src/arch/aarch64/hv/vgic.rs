//! The virtual GICv3 of a VM.
//!
//! [`Vgic`] is the distributor and the redistributors: it knows the state of
//! every interrupt of the VM. What is due for a vCPU goes into its list
//! registers right before each guest entry ([`Vgic::load`]), and what the guest
//! did with it comes back right after each exit ([`Vgic::store`]), so no list
//! register is in use while the host runs. `super::vgic_mmio` holds the
//! registers a guest programs all this with.
//!
//! A VM whose VMM emulates the GIC itself never calls [`Vgic::init`]. The guest
//! then has no way to enable an interrupt here, so each counts as enabled, and
//! goes to the vCPU the VMM raises it on.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::arch::asm;

use crate::hypervisor::vcpu::RunningCpu;
use crate::sync::{IrqSpinLock, Waker};

const ICH_LR_PENDING: u64 = 0b01 << 62;
const ICH_LR_ACTIVE: u64 = 0b10 << 62;
const ICH_LR_GROUP1: u64 = 1 << 60;
const ICH_LR_PRIORITY_SHIFT: u32 = 48;
const ICH_LR_VINTID_MASK: u64 = (1 << 32) - 1;
/// Raise the maintenance interrupt when the guest deactivates this interrupt.
const ICH_LR_EOI: u64 = 1 << 41;

const ICH_HCR_EN: u64 = 1 << 0;
/// Maintenance interrupt when at most one list register is in use.
const ICH_HCR_UIE: u64 = 1 << 1;
/// Maintenance interrupt when no list register is pending.
const ICH_HCR_NPIE: u64 = 1 << 3;
const ICH_HCR_EOICOUNT_SHIFT: u32 = 27;

const ICH_VMCR_VENG0: u64 = 1 << 0;
const ICH_VMCR_VENG1: u64 = 1 << 1;
const ICH_VMCR_VCBPR: u64 = 1 << 4;
const ICH_VMCR_VEOIM: u64 = 1 << 9;
const ICH_VMCR_VBPR1_SHIFT: u32 = 18;
const ICH_VMCR_VBPR0_SHIFT: u32 = 21;
const ICH_VMCR_VPMR_SHIFT: u32 = 24;

const ICH_VTR_PRIBITS_SHIFT: u32 = 29;
const ICH_VTR_PREBITS_SHIFT: u32 = 26;
const ICH_VTR_IDBITS_SHIFT: u32 = 23;

const ICC_CTLR_CBPR: u64 = 1 << 0;
const ICC_CTLR_EOIMODE: u64 = 1 << 1;
const ICC_CTLR_PRIBITS_SHIFT: u32 = 8;
const ICC_CTLR_IDBITS_SHIFT: u32 = 11;
/// System registers only, and no bypass of the GIC.
const ICC_SRE_VALUE: u64 = 0b111;

/// SGIs and PPIs, which every vCPU has for itself.
pub(super) const PRIVATE_IRQS: usize = 32;
const SGIS: usize = 16;
/// INTIDs from here on are special or LPIs.
const MAX_IRQS: usize = 1020;
const DEFAULT_IRQS: usize = 256;
const MAX_LIST_REGISTERS: usize = 16;
const DEFAULT_PRIORITY: u8 = 0x80;

/// The PPI of the EL1 virtual timer.
pub(super) const VIRTUAL_TIMER_PPI: u32 = 27;

pub(super) const GICD_CTLR_ENABLE_GRP0: u32 = 1 << 0;
pub(super) const GICD_CTLR_ENABLE_GRP1: u32 = 1 << 1;

const NO_CPU: usize = usize::MAX;
/// How many vCPUs a VM can have.
pub(super) const MAX_VCPUS: usize = 128;

/// vCPUs, by index, that have to look at their interrupts again.
#[derive(Clone, Copy, Default)]
pub(super) struct CpuSet(u128);

impl CpuSet {
    pub fn insert(&mut self, cpu: Option<usize>) {
        self.0 |= cpu.map_or(0, |cpu| 1 << cpu);
    }
}

/// Wakes a vCPU that sleeps, or has it leave the guest if it runs.
pub(super) struct VcpuSignal {
    pub waker: Waker,
    pub running: RunningCpu,
}

impl VcpuSignal {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            waker: Waker::new_interruptible("aarch64-vcpu-wfi"),
            running: RunningCpu::new(),
        })
    }

    /// Have the vCPU notice something that was just recorded for it.
    pub fn notify(&self) {
        self.waker.wake_all();
        self.running.kick();
    }
}

#[derive(Clone, Copy)]
pub(super) struct Irq {
    pub enabled: bool,
    pub group1: bool,
    pub edge: bool,
    pub priority: u8,
    /// Pending without a line: an edge, an SGI or a write to `ISPENDR`.
    pub latch: bool,
    /// The level a device drives.
    pub line: bool,
    pub active: bool,
    /// `IROUTER` of an SPI.
    pub route: u64,
    /// The vCPU an SPI goes to, or `NO_CPU`.
    target: usize,
    /// The vCPU that has it active or in a list register, or `NO_CPU`.
    owner: usize,
    /// It is in a list register, whose state is newer than this one.
    loaded: bool,
    /// The guest cleared the state in the owner's list register.
    drop_pending: bool,
    drop_active: bool,
    /// What `InterruptEvents` calls the connections this delivery is for.
    generation: u64,
}

impl Irq {
    const RESET: Self = Self {
        enabled: false,
        group1: true,
        edge: false,
        priority: DEFAULT_PRIORITY,
        latch: false,
        line: false,
        active: false,
        route: 0,
        target: 0,
        owner: NO_CPU,
        loaded: false,
        drop_pending: false,
        drop_active: false,
        generation: 0,
    };

    pub fn pending(&self) -> bool {
        self.latch || (self.line && !self.edge)
    }

    /// Whether another vCPU than `cpu` may use it in a list register.
    fn loaded_elsewhere(&self, cpu: Option<usize>) -> bool {
        self.loaded && Some(self.owner) != cpu
    }
}

pub(super) struct Cpu {
    id: u32,
    signal: Arc<VcpuSignal>,
    irqs: [Irq; PRIVATE_IRQS],
    /// The interrupts of `irqs` that are pending or active.
    busy: u32,
    pub asleep: bool,
}

impl Cpu {
    fn new(id: u32, signal: Arc<VcpuSignal>) -> Self {
        let mut irqs = [Irq::RESET; PRIVATE_IRQS];
        for irq in &mut irqs[..SGIS] {
            irq.edge = true;
        }
        Self {
            id,
            signal,
            irqs,
            busy: 0,
            asleep: true,
        }
    }
}

pub(super) struct State {
    /// The guest programs this GIC, rather than one its VMM emulates.
    pub registers: bool,
    pub ctlr: u32,
    pub cpus: Vec<Cpu>,
    spis: Vec<Irq>,
    /// The SPIs that are pending or active.
    busy: [u64; MAX_IRQS.div_ceil(64)],
}

/// The affinity fields of the vCPU with this ID, as KVM assigns them: sixteen
/// to a cluster, so that one SGI can reach a whole one.
pub(super) fn affinity(id: u32) -> u32 {
    (id & 0xf) | (((id >> 4) & 0xff) << 8) | (((id >> 12) & 0xff) << 16)
}

pub(super) fn mpidr(id: u32) -> u64 {
    (1 << 31) | u64::from(affinity(id))
}

impl State {
    fn new() -> Self {
        Self {
            registers: false,
            ctlr: 0,
            cpus: Vec::new(),
            spis: alloc::vec![Irq::RESET; DEFAULT_IRQS - PRIVATE_IRQS],
            busy: [0; MAX_IRQS.div_ceil(64)],
        }
    }

    pub fn irq_count(&self) -> usize {
        PRIVATE_IRQS + self.spis.len()
    }

    pub fn last_cpu_id(&self) -> Option<u32> {
        self.cpus.iter().map(|cpu| cpu.id).max()
    }

    pub fn cpu_by_id(&self, id: u32) -> Option<usize> {
        self.cpus.iter().position(|cpu| cpu.id == id)
    }

    pub fn cpu_id(&self, cpu: usize) -> u32 {
        self.cpus[cpu].id
    }

    /// Interrupt `intid` as `cpu` sees it. SPIs need no `cpu`.
    pub fn irq(&self, cpu: Option<usize>, intid: usize) -> Option<&Irq> {
        if intid < PRIVATE_IRQS {
            Some(&self.cpus[cpu?].irqs[intid])
        } else {
            self.spis.get(intid - PRIVATE_IRQS)
        }
    }

    fn irq_mut(&mut self, cpu: Option<usize>, intid: usize) -> Option<&mut Irq> {
        if intid < PRIVATE_IRQS {
            Some(&mut self.cpus.get_mut(cpu?)?.irqs[intid])
        } else {
            self.spis.get_mut(intid - PRIVATE_IRQS)
        }
    }

    /// Whether the distributor forwards `irq` while it is pending.
    fn forwards(&self, irq: &Irq) -> bool {
        let group = if irq.group1 {
            GICD_CTLR_ENABLE_GRP1
        } else {
            GICD_CTLR_ENABLE_GRP0
        };
        !self.registers || (irq.enabled && self.ctlr & group != 0)
    }

    /// Change an interrupt. Returns the vCPU that has to look at its interrupts
    /// again for it, see [`Vgic::notify`].
    pub fn update(
        &mut self,
        cpu: Option<usize>,
        intid: usize,
        change: impl FnOnce(&mut Irq),
    ) -> Option<usize> {
        let irq = self.irq_mut(cpu, intid)?;
        change(irq);
        let irq = *irq;
        let busy = irq.pending() || irq.active || irq.loaded;
        if intid < PRIVATE_IRQS {
            let bit = 1 << intid;
            let word = &mut self.cpus[cpu?].busy;
            *word = if busy { *word | bit } else { *word & !bit };
        } else {
            let bit = 1 << (intid % 64);
            let word = &mut self.busy[intid / 64];
            *word = if busy { *word | bit } else { *word & !bit };
        }
        let target = if irq.drop_pending || irq.drop_active || irq.active {
            irq.owner
        } else {
            irq.target_of(cpu, intid)
        };
        // An active level interrupt is looked at again once the guest is done
        // with it.
        let due = irq.drop_pending
            || irq.drop_active
            || (irq.pending() && self.forwards(&irq) && (irq.edge || !irq.active));
        (due && target < self.cpus.len()).then_some(target)
    }

    /// `accessor` is the vCPU whose guest makes the change, if one does. Its
    /// own list registers are not in use, as it is not in the guest.
    pub fn set_pending(irq: &mut Irq, accessor: Option<usize>, pending: bool) {
        irq.latch = pending;
        irq.drop_pending = !pending && irq.loaded_elsewhere(accessor);
    }

    /// `cpu` is where the interrupt gets active; without one, an SPI does where
    /// it is routed.
    pub fn set_active(irq: &mut Irq, cpu: Option<usize>, accessor: Option<usize>, active: bool) {
        // A list register of a vCPU in the guest may have it active already.
        irq.drop_active = !active && irq.loaded_elsewhere(accessor);
        irq.active = active;
        if active && irq.owner == NO_CPU {
            irq.owner = cpu.unwrap_or(irq.target);
        } else if !active && !irq.loaded {
            irq.owner = NO_CPU;
        }
    }

    pub fn set_route(&mut self, intid: usize, route: u64) -> Option<usize> {
        const ANY_CPU: u64 = 1 << 31;
        let affinity = (route & 0xff_ffff) as u32;
        let target = if route & ANY_CPU != 0 {
            0
        } else {
            self.cpus
                .iter()
                .position(|cpu| self::affinity(cpu.id) == affinity && route >> 32 == 0)
                .unwrap_or(NO_CPU)
        };
        self.update(None, intid, |irq| {
            irq.route = route;
            irq.target = target;
        })
    }

    /// The interrupts a guest entry of `cpu` has to consider.
    fn for_each_candidate(&self, cpu: usize, mut visit: impl FnMut(usize, &Irq)) {
        let mut bits = self.cpus[cpu].busy;
        while bits != 0 {
            let intid = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            visit(intid, &self.cpus[cpu].irqs[intid]);
        }
        for (index, word) in self.busy.iter().enumerate() {
            let mut bits = *word;
            while bits != 0 {
                let intid = index * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let irq = &self.spis[intid - PRIVATE_IRQS];
                let owner = if irq.owner == NO_CPU {
                    irq.target
                } else {
                    irq.owner
                };
                if owner == cpu {
                    visit(intid, irq);
                }
            }
        }
    }
}

impl Irq {
    fn target_of(&self, cpu: Option<usize>, intid: usize) -> usize {
        if intid < PRIVATE_IRQS {
            cpu.unwrap_or(NO_CPU)
        } else {
            self.target
        }
    }
}

/// The virtual CPU interface of a vCPU.
pub(super) struct VgicCpu {
    pub num_lrs: usize,
    pub hcr: u64,
    pub vmcr: u64,
    /// Active priorities of group 0 and group 1. Lost with a switch to another
    /// vCPU, a guest would take no further interrupts of the same priority.
    pub ap0r: [u64; 4],
    pub ap1r: [u64; 4],
    pub num_aprs: usize,
    /// `used` list registers are valid.
    pub lrs: [u64; MAX_LIST_REGISTERS],
    used: usize,
}

/// A level interrupt that the guest has deactivated, and its generation.
pub(super) type Completions = [(u32, u64); MAX_LIST_REGISTERS];

impl VgicCpu {
    pub fn new() -> Self {
        let vtr = read_vtr();
        Self {
            num_lrs: ((vtr & 0x1f) as usize + 1).min(MAX_LIST_REGISTERS),
            hcr: ICH_HCR_EN,
            // A guest of a VMM with its own GIC might not set these up.
            vmcr: (0xff << ICH_VMCR_VPMR_SHIFT) | ICH_VMCR_VENG0 | ICH_VMCR_VENG1,
            ap0r: [0; 4],
            ap1r: [0; 4],
            num_aprs: match ((vtr >> ICH_VTR_PREBITS_SHIFT) & 0x7) + 1 {
                7.. => 4,
                6 => 2,
                _ => 1,
            },
            lrs: [0; MAX_LIST_REGISTERS],
            used: 0,
        }
    }

    /// The state of a CPU interface out of reset, for a guest that programs it.
    pub fn reset(&mut self) {
        self.vmcr = 0;
        self.ap0r = [0; 4];
        self.ap1r = [0; 4];
    }

    pub fn holds(&self, intid: u32) -> bool {
        self.lrs[..self.used]
            .iter()
            .any(|lr| lr & ICH_LR_VINTID_MASK == u64::from(intid))
    }

    fn accepts(&self, irq: &Irq) -> bool {
        let enable = if irq.group1 {
            ICH_VMCR_VENG1
        } else {
            ICH_VMCR_VENG0
        };
        self.vmcr & enable != 0 && u64::from(irq.priority) < self.vmcr >> ICH_VMCR_VPMR_SHIFT & 0xff
    }

    /// Read a `ICC_*_EL1` register by its (CRn, CRm, op2), as the guest would.
    pub fn read_register(&self, register: (u32, u32, u32)) -> Option<u64> {
        let vtr = read_vtr();
        let field = |shift: u32, mask: u64| (self.vmcr >> shift) & mask;
        Some(match register {
            (4, 6, 0) => field(ICH_VMCR_VPMR_SHIFT, 0xff),
            (12, 8, 3) => field(ICH_VMCR_VBPR0_SHIFT, 7),
            (12, 12, 3) => field(ICH_VMCR_VBPR1_SHIFT, 7),
            (12, 8, n @ 4..=7) => self.ap0r[n as usize - 4],
            (12, 9, n @ 0..=3) => self.ap1r[n as usize],
            (12, 12, 4) => {
                let mut value = ((vtr >> ICH_VTR_PRIBITS_SHIFT) & 7) << ICC_CTLR_PRIBITS_SHIFT
                    | ((vtr >> ICH_VTR_IDBITS_SHIFT) & 7) << ICC_CTLR_IDBITS_SHIFT;
                if self.vmcr & ICH_VMCR_VCBPR != 0 {
                    value |= ICC_CTLR_CBPR;
                }
                if self.vmcr & ICH_VMCR_VEOIM != 0 {
                    value |= ICC_CTLR_EOIMODE;
                }
                value
            }
            (12, 12, 5) => ICC_SRE_VALUE,
            (12, 12, 6) => field(0, 1),
            (12, 12, 7) => field(1, 1),
            _ => return None,
        })
    }

    pub fn write_register(&mut self, register: (u32, u32, u32), value: u64) -> Option<()> {
        let mut field = |shift: u32, mask: u64, value: u64| {
            self.vmcr = self.vmcr & !(mask << shift) | (value & mask) << shift;
        };
        match register {
            (4, 6, 0) => field(ICH_VMCR_VPMR_SHIFT, 0xff, value),
            (12, 8, 3) => field(ICH_VMCR_VBPR0_SHIFT, 7, value),
            (12, 12, 3) => field(ICH_VMCR_VBPR1_SHIFT, 7, value),
            (12, 8, n @ 4..=7) => self.ap0r[n as usize - 4] = value,
            (12, 9, n @ 0..=3) => self.ap1r[n as usize] = value,
            (12, 12, 4) => {
                let set = |bit: u64| u64::from(value & bit != 0);
                field(ICH_VMCR_VCBPR.trailing_zeros(), 1, set(ICC_CTLR_CBPR));
                field(ICH_VMCR_VEOIM.trailing_zeros(), 1, set(ICC_CTLR_EOIMODE));
            }
            // Fixed, but a VMM may write back what it read.
            (12, 12, 5) if value & 1 != 0 => {}
            (12, 12, 6) => field(0, 1, value),
            (12, 12, 7) => field(1, 1, value),
            _ => return None,
        }
        Some(())
    }
}

pub(super) struct Vgic {
    pub(super) state: IrqSpinLock<State>,
}

impl Vgic {
    pub fn new() -> Self {
        Self {
            state: IrqSpinLock::new(State::new()),
        }
    }

    /// Add the vCPU `id`, or have its new signal replace that of a vCPU which
    /// had the same ID. Returns the index that the other calls take.
    pub fn add_cpu(&self, id: u32, signal: Arc<VcpuSignal>) -> Result<usize, &'static str> {
        let mut state = self.state.lock();
        if state.cpu_by_id(id).is_none() && state.cpus.len() == MAX_VCPUS {
            return Err("Too many vCPUs");
        }
        let new = Cpu::new(id, signal);
        let index = if let Some(index) = state.cpu_by_id(id) {
            state.cpus[index] = new;
            index
        } else {
            state.cpus.push(new);
            state.cpus.len() - 1
        };
        // An SPI may be routed to it already.
        for intid in PRIVATE_IRQS..state.irq_count() {
            let route = state.spis[intid - PRIVATE_IRQS].route;
            if state.registers && route != 0 {
                state.set_route(intid, route);
            }
        }
        Ok(index)
    }

    /// Have the guest program this GIC, which gets `irqs` interrupts.
    pub fn init(&self, irqs: usize) -> Result<(), &'static str> {
        if !(64..=1024).contains(&irqs) || irqs % 32 != 0 {
            return Err("Unsupported number of interrupts");
        }
        let mut state = self.state.lock();
        state.registers = true;
        let first_cpu = state.cpu_by_id(0).unwrap_or(0);
        state
            .spis
            .resize(irqs.min(MAX_IRQS) - PRIVATE_IRQS, Irq::RESET);
        for irq in &mut state.spis {
            irq.target = first_cpu;
        }
        Ok(())
    }

    pub fn is_initialized(&self) -> bool {
        self.state.lock().registers
    }

    /// Whether the guest programs this GIC and it has interrupt `intid`.
    pub fn has_irq(&self, intid: u32) -> bool {
        (intid as usize) < self.state.lock().irq_count()
    }

    /// Set the line of an interrupt. `cpu` matters for a private one, and for
    /// any one of a VM whose VMM emulates the GIC.
    pub fn set_line(&self, cpu: usize, intid: u32, level: bool) {
        self.change(cpu, intid, |irq| {
            irq.line = level;
            if irq.edge && level {
                irq.latch = true;
            }
        });
    }

    /// Make an interrupt pending once, or take that back.
    pub fn set_latch(&self, cpu: usize, intid: u32, pending: bool) {
        self.change(cpu, intid, |irq| State::set_pending(irq, None, pending));
    }

    fn change(&self, cpu: usize, intid: u32, change: impl FnOnce(&mut Irq)) {
        let mut state = self.state.lock();
        let route = !state.registers;
        let mut affected = CpuSet::default();
        affected.insert(state.update(Some(cpu), intid as usize, |irq| {
            if route {
                irq.target = cpu;
            }
            change(irq);
        }));
        drop(state);
        self.notify(affected);
    }

    /// Have vCPUs look at their interrupts again. The caller must not hold the
    /// state: waking a vCPU takes locks under which one looks at it.
    pub fn notify(&self, affected: CpuSet) {
        let mut remaining = affected.0;
        while remaining != 0 {
            let cpu = remaining.trailing_zeros() as usize;
            remaining &= remaining - 1;
            let signal = self.state.lock().cpus[cpu].signal.clone();
            signal.notify();
        }
    }

    /// As `set_line`, but by the vCPU itself on its way into the guest.
    pub fn set_own_line(&self, cpu: usize, intid: u32, level: bool) {
        let mut state = self.state.lock();
        if state.irq(Some(cpu), intid as usize).map(|irq| irq.line) != Some(level) {
            state.update(Some(cpu), intid as usize, |irq| irq.line = level);
        }
    }

    /// Send the SGI that a guest's write of `value` to `ICC_SGI1R_EL1` or, for
    /// group 0, `ICC_SGI0R_EL1` asks for.
    pub fn send_sgi(&self, source: usize, value: u64, group1: bool) {
        let intid = (value >> 24) as usize & 0xf;
        let mut state = self.state.lock();
        let source_id = state.cpus[source].id;
        let mut affected = CpuSet::default();
        for cpu in 0..state.cpus.len() {
            if !sgi_reaches(value, source_id, state.cpus[cpu].id)
                || (state.registers && state.cpus[cpu].irqs[intid].group1 != group1)
            {
                continue;
            }
            let target = state.update(Some(cpu), intid, |irq| irq.latch = true);
            affected.insert(target.filter(|target| *target != source));
        }
        drop(state);
        self.notify(affected);
    }

    /// Fill the list registers for a guest entry of `cpu`. `generation` names
    /// the connections that drive the line of an SPI.
    pub fn load(&self, cpu: usize, interface: &mut VgicCpu, generation: impl Fn(u32) -> u64) {
        let mut state = self.state.lock();
        // The most urgent candidates, active ones first: the guest will want to
        // deactivate those.
        let mut chosen = [(u16::MAX, 0usize); MAX_LIST_REGISTERS];
        let mut count = 0;
        let mut waiting = false;
        let mut pending = 0;
        let limit = interface.num_lrs;
        state.for_each_candidate(cpu, |intid, irq| {
            let due = irq.pending() && state.forwards(irq) && (irq.edge || !irq.active);
            if irq.loaded || !(irq.active || due) {
                return;
            }
            pending += usize::from(!irq.active);
            let rank = (u16::from(!irq.active) << 8) | u16::from(irq.priority);
            let at = chosen[..count].partition_point(|other| (other.0, other.1) < (rank, intid));
            waiting |= count == limit;
            if at < limit {
                count = (count + 1).min(limit);
                chosen[at..count].rotate_right(1);
                chosen[at] = (rank, intid);
            }
        });
        // Active interrupts must not keep out the pending one that may preempt
        // them.
        if waiting && pending != 0 && chosen[..count].iter().all(|(rank, _)| rank >> 8 == 0) {
            let mut best = (u16::MAX, 0);
            state.for_each_candidate(cpu, |intid, irq| {
                if !irq.loaded && !irq.active && irq.pending() && state.forwards(irq) {
                    best = best.min(((1 << 8) | u16::from(irq.priority), intid));
                }
            });
            chosen[count - 1] = best;
        }

        let mut in_flight = false;
        for (slot, (_, intid)) in chosen[..count].iter().enumerate() {
            let forwarded = state
                .irq(Some(cpu), *intid)
                .is_some_and(|irq| state.forwards(irq));
            let Some(irq) = state.irq_mut(Some(cpu), *intid) else {
                continue;
            };
            let mut lr = *intid as u64
                | u64::from(irq.priority) << ICH_LR_PRIORITY_SHIFT
                | if irq.group1 { ICH_LR_GROUP1 } else { 0 };
            if irq.active {
                lr |= ICH_LR_ACTIVE;
            }
            // Active and pending at once would hide that the guest is done with
            // a level interrupt, which is when to look at its line again.
            if irq.pending() && forwarded && (irq.edge || !irq.active) {
                lr |= ICH_LR_PENDING;
                in_flight = true;
                if irq.edge {
                    irq.latch = false;
                }
                if !irq.active {
                    irq.generation = generation(*intid as u32);
                }
            }
            if !irq.edge {
                lr |= ICH_LR_EOI;
            }
            irq.loaded = true;
            irq.owner = cpu;
            interface.lrs[slot] = lr;
        }
        interface.used = count;
        interface.lrs[count..].fill(0);
        interface.hcr = ICH_HCR_EN;
        if waiting {
            interface.hcr |= ICH_HCR_UIE | if in_flight { ICH_HCR_NPIE } else { 0 };
        }
    }

    /// Take back the state of the interrupts in the list registers after a
    /// guest exit. The caller reports the completions.
    pub fn store(&self, cpu: usize, interface: &mut VgicCpu) -> Completions {
        let mut completions = [(0, 0); MAX_LIST_REGISTERS];
        let lone_deactivations = (interface.hcr >> ICH_HCR_EOICOUNT_SHIFT) & 0x1f;
        if interface.used == 0 && lone_deactivations == 0 {
            return completions;
        }
        let mut affected = CpuSet::default();
        let mut state = self.state.lock();
        for (lr, completion) in interface.lrs[..interface.used].iter().zip(&mut completions) {
            let intid = (lr & ICH_LR_VINTID_MASK) as usize;
            let target = state.update(Some(cpu), intid, |irq| {
                let pending = lr & ICH_LR_PENDING != 0;
                irq.active = lr & ICH_LR_ACTIVE != 0 && !irq.drop_active;
                if irq.edge {
                    irq.latch |= pending && !irq.drop_pending;
                } else if !pending {
                    // The guest has seen what a write to ISPENDR asked for.
                    irq.latch = false;
                }
                if lr & (ICH_LR_PENDING | ICH_LR_ACTIVE) == 0 {
                    *completion = (intid as u32, core::mem::take(&mut irq.generation));
                }
                irq.loaded = false;
                irq.drop_pending = false;
                irq.drop_active = false;
                if !irq.active {
                    irq.owner = NO_CPU;
                }
            });
            // It may have been routed to another vCPU meanwhile.
            affected.insert(target.filter(|target| *target != cpu));
        }
        interface.used = 0;
        interface.lrs.fill(0);
        // The guest deactivated interrupts for which there was no list register.
        for _ in 0..lone_deactivations {
            let mut highest = (u8::MAX, usize::MAX);
            state.for_each_candidate(cpu, |intid, irq| {
                if irq.active && irq.owner == cpu {
                    highest = highest.min((irq.priority, intid));
                }
            });
            state.update(Some(cpu), highest.1, |irq| {
                State::set_active(irq, Some(cpu), Some(cpu), false)
            });
        }
        drop(state);
        self.notify(affected);
        completions
    }

    /// Whether an interrupt is due that ends a WFI of `cpu`.
    pub fn is_due(&self, cpu: usize, interface: &VgicCpu) -> bool {
        let state = self.state.lock();
        let mut due = false;
        state.for_each_candidate(cpu, |_, irq| {
            due |= irq.pending() && !irq.active && state.forwards(irq) && interface.accepts(irq);
        });
        due
    }
}

fn sgi_reaches(value: u64, source: u32, target: u32) -> bool {
    const ALL_BUT_SELF: u64 = 1 << 40;
    if value & ALL_BUT_SELF != 0 {
        return source != target;
    }
    let cluster =
        ((value >> 48) & 0xff) << 24 | ((value >> 32) & 0xff) << 16 | ((value >> 16) & 0xff) << 8;
    let affinity = u64::from(affinity(target));
    let (range, bit) = ((affinity & 0xff) / 16, (affinity & 0xff) % 16);
    affinity & !0xff == cluster && (value >> 44) & 0xf == range && value & (1 << bit) != 0
}

/// Generates accessors that select a register by its index.
macro_rules! indexed_registers {
    ($read:ident, $write:ident, $($index:literal => $name:literal),+) => {
        fn $read(index: usize) -> u64 {
            let value: u64;
            match index {
                $(
                    // SAFETY: the caller runs at EL2 and passes the index of a
                    // register that the CPU has.
                    $index => unsafe {
                        asm!(concat!("mrs {}, ", $name), out(reg) value, options(nostack))
                    },
                )+
                _ => return 0,
            }
            value
        }

        fn $write(index: usize, value: u64) {
            match index {
                $(
                    // SAFETY: as for reading; the host uses none of these.
                    $index => unsafe {
                        asm!(concat!("msr ", $name, ", {}"), in(reg) value, options(nostack))
                    },
                )+
                _ => {}
            }
        }
    };
}

indexed_registers!(
    read_lr, write_lr,
    0 => "ich_lr0_el2", 1 => "ich_lr1_el2", 2 => "ich_lr2_el2", 3 => "ich_lr3_el2",
    4 => "ich_lr4_el2", 5 => "ich_lr5_el2", 6 => "ich_lr6_el2", 7 => "ich_lr7_el2",
    8 => "ich_lr8_el2", 9 => "ich_lr9_el2", 10 => "ich_lr10_el2", 11 => "ich_lr11_el2",
    12 => "ich_lr12_el2", 13 => "ich_lr13_el2", 14 => "ich_lr14_el2", 15 => "ich_lr15_el2"
);
indexed_registers!(
    read_ap0r, write_ap0r,
    0 => "ich_ap0r0_el2", 1 => "ich_ap0r1_el2", 2 => "ich_ap0r2_el2", 3 => "ich_ap0r3_el2"
);
indexed_registers!(
    read_ap1r, write_ap1r,
    0 => "ich_ap1r0_el2", 1 => "ich_ap1r1_el2", 2 => "ich_ap1r2_el2", 3 => "ich_ap1r3_el2"
);

/// `ICH_VTR_EL2`, which describes the CPU's virtual CPU interface.
fn read_vtr() -> u64 {
    // Unit tests may run at EL1 without a monitor, where no guest runs.
    if !super::super::is_vhe_enabled() {
        return super::nvhe::vgic_type();
    }
    let value: u64;
    // SAFETY: with VHE the kernel runs at EL2, where this is readable.
    unsafe { asm!("mrs {}, ich_vtr_el2", out(reg) value, options(nostack)) };
    value
}

/// The number of list registers.
pub fn probe_vgic() -> usize {
    (read_vtr() & 0x1f) as usize + 1
}

/// Hand the CPU interface to the guest that this CPU is about to enter.
pub(super) fn restore_guest_state(interface: &VgicCpu) {
    if super::super::has_el2_monitor() {
        super::nvhe::load_vgic(interface);
        return;
    }
    // SAFETY: with VHE the kernel runs at EL2, and it does not use the virtual
    // CPU interface itself.
    unsafe { asm!("msr ich_vmcr_el2, {}", in(reg) interface.vmcr, options(nostack)) };
    for index in 0..interface.num_aprs {
        write_ap0r(index, interface.ap0r[index]);
        write_ap1r(index, interface.ap1r[index]);
    }
    for index in 0..interface.num_lrs {
        write_lr(index, interface.lrs[index]);
    }
    // SAFETY: as above. The barrier has the guest see all of it.
    unsafe {
        asm!("msr ich_hcr_el2, {}", "isb", in(reg) interface.hcr, options(nostack));
    }
}

/// Read back what the guest that just exited left, and turn the interface off.
/// This also ends a maintenance interrupt.
pub(super) fn save_guest_state(interface: &mut VgicCpu) {
    if super::super::has_el2_monitor() {
        super::nvhe::store_vgic(interface);
        return;
    }
    // SAFETY: as in `restore_guest_state`.
    unsafe {
        asm!(
            "mrs {hcr}, ich_hcr_el2",
            "mrs {vmcr}, ich_vmcr_el2",
            hcr = out(reg) interface.hcr,
            vmcr = out(reg) interface.vmcr,
            options(nostack),
        );
    }
    for index in 0..interface.num_aprs {
        interface.ap0r[index] = read_ap0r(index);
        interface.ap1r[index] = read_ap1r(index);
    }
    for index in 0..interface.used {
        interface.lrs[index] = read_lr(index);
        write_lr(index, 0);
    }
    // SAFETY: as in `restore_guest_state`.
    unsafe { asm!("msr ich_hcr_el2, xzr", "isb", options(nostack)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPI: u32 = 40;

    fn interface(num_lrs: usize) -> VgicCpu {
        VgicCpu {
            num_lrs,
            hcr: 0,
            vmcr: (0xff << ICH_VMCR_VPMR_SHIFT) | ICH_VMCR_VENG0 | ICH_VMCR_VENG1,
            ap0r: [0; 4],
            ap1r: [0; 4],
            num_aprs: 1,
            lrs: [0; MAX_LIST_REGISTERS],
            used: 0,
        }
    }

    fn gic(cpus: u32) -> Vgic {
        let gic = Vgic::new();
        for id in 0..cpus {
            gic.add_cpu(id, VcpuSignal::new()).unwrap();
        }
        gic
    }

    fn state_of(lr: u64) -> u64 {
        lr & (ICH_LR_PENDING | ICH_LR_ACTIVE)
    }

    fn acknowledge(interface: &mut VgicCpu, slot: usize) {
        interface.lrs[slot] = interface.lrs[slot] & !ICH_LR_PENDING | ICH_LR_ACTIVE;
    }

    fn deactivate(interface: &mut VgicCpu, slot: usize) {
        interface.lrs[slot] &= !(ICH_LR_PENDING | ICH_LR_ACTIVE);
    }

    #[test_case]
    fn level_completes_on_deactivation_and_is_delivered_again() {
        let (gic, mut cpu) = (gic(1), interface(4));
        gic.set_line(0, SPI, true);
        gic.load(0, &mut cpu, |_| 7);
        assert_eq!(state_of(cpu.lrs[0]), ICH_LR_PENDING);
        assert_ne!(cpu.lrs[0] & ICH_LR_EOI, 0);
        // Neither an exit in between nor the acknowledgement completes it.
        assert_eq!(gic.store(0, &mut cpu)[0], (0, 0));
        gic.load(0, &mut cpu, |_| 7);
        acknowledge(&mut cpu, 0);
        assert_eq!(gic.store(0, &mut cpu)[0], (0, 0));
        // Active, it is not pending as well, and keeps its generation.
        gic.load(0, &mut cpu, |_| 8);
        assert_eq!(state_of(cpu.lrs[0]), ICH_LR_ACTIVE);
        deactivate(&mut cpu, 0);
        assert_eq!(gic.store(0, &mut cpu)[0], (SPI, 7));
        gic.load(0, &mut cpu, |_| 8);
        assert_eq!(state_of(cpu.lrs[0]), ICH_LR_PENDING);
        deactivate(&mut cpu, 0);
        assert_eq!(gic.store(0, &mut cpu)[0], (SPI, 8));
        gic.set_line(0, SPI, false);
        gic.load(0, &mut cpu, |_| 9);
        assert_eq!(cpu.used, 0);
    }

    #[test_case]
    fn a_lowered_line_withdraws_the_interrupt_without_completion() {
        let (gic, mut cpu) = (gic(1), interface(4));
        gic.set_line(0, SPI, true);
        gic.load(0, &mut cpu, |_| 3);
        gic.set_line(0, SPI, false);
        assert_eq!(gic.store(0, &mut cpu), [(0, 0); MAX_LIST_REGISTERS]);
        gic.load(0, &mut cpu, |_| 3);
        assert_eq!(cpu.used, 0);
    }

    #[test_case]
    fn an_edge_is_kept_while_pending_or_active() {
        let (gic, mut cpu) = (gic(1), interface(4));
        gic.state.lock().spis[SPI as usize - PRIVATE_IRQS].edge = true;
        gic.set_latch(0, SPI, true);
        gic.load(0, &mut cpu, |_| 0);
        assert_eq!(state_of(cpu.lrs[0]), ICH_LR_PENDING);
        assert_eq!(cpu.lrs[0] & ICH_LR_EOI, 0);
        gic.store(0, &mut cpu);
        gic.load(0, &mut cpu, |_| 0);
        acknowledge(&mut cpu, 0);
        // Another edge arrives while the guest handles the first one.
        gic.set_latch(0, SPI, true);
        gic.store(0, &mut cpu);
        gic.load(0, &mut cpu, |_| 0);
        assert_eq!(state_of(cpu.lrs[0]), ICH_LR_PENDING | ICH_LR_ACTIVE);
        deactivate(&mut cpu, 0);
        gic.store(0, &mut cpu);
        gic.load(0, &mut cpu, |_| 0);
        assert_eq!(cpu.used, 0);
    }

    #[test_case]
    fn list_registers_go_to_the_most_urgent_interrupts() {
        let (gic, mut cpu) = (gic(1), interface(2));
        for (intid, priority) in [(40, 0x80), (41, 0x20), (42, 0xa0), (43, 0x40)] {
            gic.state.lock().spis[intid - PRIVATE_IRQS].priority = priority;
            gic.set_line(0, intid as u32, true);
        }
        gic.load(0, &mut cpu, |_| 0);
        let loaded = |cpu: &VgicCpu, slot: usize| cpu.lrs[slot] & ICH_LR_VINTID_MASK;
        assert_eq!((loaded(&cpu, 0), loaded(&cpu, 1)), (41, 43));
        assert_eq!(cpu.hcr, ICH_HCR_EN | ICH_HCR_UIE | ICH_HCR_NPIE);
        // Two active ones still leave room for a pending one.
        acknowledge(&mut cpu, 0);
        acknowledge(&mut cpu, 1);
        gic.store(0, &mut cpu);
        gic.load(0, &mut cpu, |_| 0);
        assert_eq!((loaded(&cpu, 0), loaded(&cpu, 1)), (41, 40));
        // The guest deactivates 43, which has no list register.
        cpu.hcr |= 1 << ICH_HCR_EOICOUNT_SHIFT;
        deactivate(&mut cpu, 0);
        gic.store(0, &mut cpu);
        let state = gic.state.lock();
        assert!((40..44).all(|intid| !state.spis[intid - PRIVATE_IRQS].active));
    }

    #[test_case]
    fn registers_decide_what_is_delivered_and_where() {
        let gic = gic(2);
        let (mut first, mut second) = (interface(4), interface(4));
        gic.init(96).unwrap();
        gic.set_line(0, VIRTUAL_TIMER_PPI, true);
        gic.set_line(0, SPI, true);
        assert!(!gic.is_due(0, &first));
        gic.load(0, &mut first, |_| 0);
        assert_eq!(first.used, 0);

        let mut state = gic.state.lock();
        state.ctlr = GICD_CTLR_ENABLE_GRP1;
        assert!(
            state
                .update(None, SPI as usize, |irq| irq.enabled = true)
                .is_some()
        );
        state.set_route(SPI as usize, 1);
        drop(state);
        assert!(!gic.is_due(0, &first));
        assert!(gic.is_due(1, &second));
        // A masked interrupt does not end a WFI.
        second.vmcr &= !(0xff << ICH_VMCR_VPMR_SHIFT);
        assert!(!gic.is_due(1, &second));
        gic.load(1, &mut second, |_| 0);
        assert_eq!(second.lrs[0] & ICH_LR_VINTID_MASK, u64::from(SPI));
        // Routed elsewhere, it stays with the vCPU that handles it.
        acknowledge(&mut second, 0);
        gic.state.lock().set_route(SPI as usize, 0);
        gic.store(1, &mut second);
        gic.load(0, &mut first, |_| 0);
        assert_eq!(first.used, 0);
        gic.load(1, &mut second, |_| 0);
        deactivate(&mut second, 0);
        gic.store(1, &mut second);
        gic.load(0, &mut first, |_| 0);
        assert_eq!(state_of(first.lrs[0]), ICH_LR_PENDING);
    }

    #[test_case]
    fn sgi_targets() {
        assert!(sgi_reaches((5 << 24) | 1, 0, 0));
        assert!(!sgi_reaches((5 << 24) | 1, 0, 1));
        // Sixteen vCPUs share a cluster.
        assert!(sgi_reaches((1 << 16) | 1, 0, 16));
        assert!(sgi_reaches((1 << 16) | (1 << 15), 0, 31));
        assert!(!sgi_reaches((1 << 16) | 1, 0, 0));
        assert!(!sgi_reaches((1 << 32) | 1, 0, 0));
        assert!(!sgi_reaches((1 << 48) | 1, 0, 0));
        assert!(!sgi_reaches((1 << 44) | 1, 0, 0));
        assert!(!sgi_reaches(1 << 40, 0, 0));
        assert!(sgi_reaches(1 << 40, 0, 1));

        let (gic, mut cpu) = (gic(3), interface(4));
        gic.send_sgi(0, (5 << 24) | 0b110, true);
        gic.load(0, &mut cpu, |_| 0);
        assert_eq!(cpu.used, 0);
        for target in [1, 2] {
            let mut cpu = interface(4);
            gic.load(target, &mut cpu, |_| 0);
            assert_eq!((cpu.used, cpu.lrs[0] & ICH_LR_VINTID_MASK), (1, 5));
        }
    }

    #[test_case]
    fn cpu_interface_registers_round_trip() {
        let mut cpu = interface(4);
        cpu.reset();
        for (register, value) in [
            ((4, 6, 0), 0xf0),
            ((12, 8, 3), 2),
            ((12, 12, 3), 3),
            ((12, 9, 0), 0x10),
            ((12, 12, 7), 1),
        ] {
            assert_eq!(cpu.read_register(register), Some(0));
            cpu.write_register(register, value).unwrap();
            assert_eq!(cpu.read_register(register), Some(value));
        }
        cpu.write_register((12, 12, 4), ICC_CTLR_EOIMODE).unwrap();
        assert_ne!(cpu.vmcr & ICH_VMCR_VEOIM, 0);
        assert!(cpu.read_register((12, 12, 1)).is_none());
    }
}
