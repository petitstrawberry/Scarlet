extern crate alloc;

use crate::sync::IrqSpinLock;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::arch::asm;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

use super::guest_vcpu::GuestVcpu;
use super::mmu::{
    alloc_vmid, flush_local_stage2_tlb, free_stage2, get_stage2_root, init_stage2,
    map_stage2_page_at_level, set_guest_root_stage2, unmap_stage2_range,
};
use super::switch::{
    HostHvContext, arch_run_guest_loop, current_host_hv_context, save_current_host_hv_context,
};
use super::sysreg::GuestSystemRegs;
use super::trap::arch_guest_trap_handler;
use super::vgic::VgicState;
use crate::arch::{Mode, Trapframe};
use crate::environment::MAX_NUM_CPUS;
use crate::hypervisor::memory::{MemorySlot, MemorySlotFlags, MemorySlotManager};
use crate::hypervisor::mmio::VirtualMmioDeviceRef;
use crate::hypervisor::types::{InterruptType, VmExit};
use crate::hypervisor::vcpu::{RunningCpu, VcpuId, VcpuObject};
use crate::hypervisor::vm::{ScarletVmMemoryRegion, VmId, VmObject, vm_ctl};
use crate::object::capability::ControlOps;
use crate::sync::Waker;
use crate::task::mytask;
use crate::vm::manager::{MappingBusy, UserPage, VirtualMemoryManager};
use crate::vm::observer::HostMappingObserver;

const IRQ_BIT_SOFTWARE: u64 = 1 << 0;
const IRQ_BIT_TIMER: u64 = 1 << 1;
const IRQ_BIT_EXTERNAL: u64 = 1 << 2;
const IRQ_BIT_EXTERNAL_LINE: u64 = 1 << 3;
const GUEST_TIMER_PPI: u32 = 27;
// Maintenance PPI of the GICv3 platform used by Scarlet's AArch64 VMM.
const VGIC_MAINTENANCE_PPI: u32 = 25;
const GUEST_IRQ_PRIORITY: u8 = 0x80;
const TIMER_CTL_ENABLE: u64 = 1 << 0;
const TIMER_CTL_IMASK: u64 = 1 << 1;
const TIMER_CTL_ISTATUS: u64 = 1 << 2;
const EXTERNAL_IRQ_BITMAP_WORDS: usize = 4;
const KVM_ARM_IRQ_TYPE_SHIFT: u32 = 24;
const KVM_ARM_IRQ_TYPE_MASK: u32 = 0xf;
const KVM_ARM_IRQ_NUM_MASK: u32 = 0xffff;
const KVM_ARM_IRQ_TYPE_CPU: u32 = 0;
const KVM_ARM_IRQ_TYPE_SPI: u32 = 1;
const KVM_ARM_IRQ_TYPE_PPI: u32 = 2;
static GUEST_TIMER_PPI_ENABLED_CPUS: AtomicU64 = AtomicU64::new(0);
static GUEST_TIMER_PPI_ENABLE_WARNED: AtomicU32 = AtomicU32::new(0);

#[inline]
fn cycles_to_timeout_ns(delta_cycles: u64, frequency_hz: u64) -> u64 {
    ((delta_cycles as u128)
        .saturating_mul(1_000_000_000)
        .saturating_div(frequency_hz as u128))
    .max(1)
    .min(u64::MAX as u128) as u64
}

fn sgi1r_targets_vcpu(value: u64, source: VcpuId, target: VcpuId) -> bool {
    if value & (1 << 40) != 0 {
        return source != target;
    }
    // The current virtual topology uses Aff0 = vCPU ID, Aff1..3 = 0.
    let affinity = ((value >> 16) & 0xff) | ((value >> 32) & 0xff) | ((value >> 48) & 0xff);
    let range = (value >> 44) & 0xf;
    affinity == 0
        && target < 256
        && u64::from(target / 16) == range
        && value & (1 << (target % 16)) != 0
}

#[cfg(test)]
mod tests {
    use super::{cycles_to_timeout_ns, sgi1r_targets_vcpu};

    #[test_case]
    fn guest_timer_timeout_saturates() {
        assert_eq!(cycles_to_timeout_ns(1, 1), 1_000_000_000);
        assert_eq!(cycles_to_timeout_ns(u64::MAX, 1), u64::MAX);
    }

    #[test_case]
    fn guest_sgi_targets_and_broadcast() {
        assert!(sgi1r_targets_vcpu((5 << 24) | 1, 0, 0));
        assert!(!sgi1r_targets_vcpu((5 << 24) | 1, 0, 1));
        assert!(!sgi1r_targets_vcpu((1 << 16) | 1, 0, 0));
        assert!(!sgi1r_targets_vcpu((1 << 32) | 1, 0, 0));
        assert!(!sgi1r_targets_vcpu((1 << 48) | 1, 0, 0));
        assert!(sgi1r_targets_vcpu((1 << 44) | 1, 0, 16));
        assert!(!sgi1r_targets_vcpu((1 << 44) | 1, 0, 0));
        assert!(!sgi1r_targets_vcpu(1 << 40, 0, 0));
        assert!(sgi1r_targets_vcpu(1 << 40, 0, 1));
    }
}

fn read_cntpct_el0() -> u64 {
    let value: u64;
    // SAFETY: reading the architected physical counter is side-effect free.
    unsafe {
        asm!("mrs {value}, cntpct_el0", value = out(reg) value, options(nostack));
    }
    value
}

fn read_cntfrq_el0() -> u64 {
    let value: u64;
    // SAFETY: reading the architected counter frequency is side-effect free.
    unsafe {
        asm!("mrs {value}, cntfrq_el0", value = out(reg) value, options(nostack));
    }
    value
}

pub(crate) fn guest_virtual_count(sysregs: &GuestSystemRegs) -> u64 {
    read_cntpct_el0().wrapping_sub(sysregs.cntvoff_el2)
}

fn enable_guest_timer_ppi_for_current_cpu() {
    let cpu_id = crate::arch::get_cpu().get_cpuid() as u32;
    let Some(cpu_mask) = 1u64.checked_shl(cpu_id) else {
        return;
    };

    if (GUEST_TIMER_PPI_ENABLED_CPUS.load(Ordering::Acquire) & cpu_mask) != 0 {
        return;
    }

    match crate::arch::interrupt::set_ppi_enabled(GUEST_TIMER_PPI, true) {
        Ok(()) => {
            // Software LRs with EOI set raise this PPI when deactivated. The
            // world-switch exit saves their state and clears the live LRs
            // before the normal host interrupt dispatcher acknowledges it.
            if let Err(error) = crate::arch::interrupt::set_ppi_enabled(VGIC_MAINTENANCE_PPI, true)
            {
                crate::println!(
                    "[AARCH64-HV] failed to enable VGIC maintenance PPI: {}",
                    error
                );
                return;
            }
            GUEST_TIMER_PPI_ENABLED_CPUS.fetch_or(cpu_mask, Ordering::Release);
        }
        Err(e) => {
            if GUEST_TIMER_PPI_ENABLE_WARNED.fetch_add(1, Ordering::Relaxed) == 0 {
                crate::println!(
                    "[AARCH64-HV] failed to enable guest virtual timer PPI: {}",
                    e
                );
            }
        }
    }
}

/// Save the EL2 state of a VHE host, which the guest exit path restores.
/// Without VHE, the EL2 monitor saves the host's state itself.
fn save_vhe_host_context() {
    let hcr: u64;
    let vbar_el2: u64;
    let vbar_el1: u64;
    let ich_hcr: u64;
    let ich_vmcr: u64;
    let tpidr_el1: u64;
    let daif: u64;
    let cnthctl_el2: u64;
    let cntv_ctl_el0: u64;
    let cntv_cval_el0: u64;
    let cntvoff_el2: u64;
    let sp_el0: u64;
    let tpidr_el0: u64;
    let tpidrro_el0: u64;
    let cntkctl_el1: u64;
    // SAFETY: the host kernel runs at EL2 in VHE mode, so EL2 register accesses are valid here.
    unsafe {
        asm!(
            "mrs {daif}, daif",
            "mrs {sp_el0}, sp_el0",
            "mrs {tpidr_el0}, tpidr_el0",
            "mrs {tpidrro_el0}, tpidrro_el0",
            "mrs {cntkctl_el1}, cntkctl_el1",
            "mrs {hcr}, hcr_el2",
            "mrs {vbar_el2}, vbar_el2",
            "mrs {vbar_el1}, vbar_el1",
            "mrs {ich_hcr}, ich_hcr_el2",
            "mrs {ich_vmcr}, ich_vmcr_el2",
            "mrs {tpidr_el1}, tpidr_el1",
            "mrs {cnthctl_el2}, cnthctl_el2",
            "mrs {cntv_ctl_el0}, cntv_ctl_el0",
            "mrs {cntv_cval_el0}, cntv_cval_el0",
            "mrs {cntvoff_el2}, cntvoff_el2",
            hcr = out(reg) hcr,
            vbar_el2 = out(reg) vbar_el2,
            vbar_el1 = out(reg) vbar_el1,
            ich_hcr = out(reg) ich_hcr,
            ich_vmcr = out(reg) ich_vmcr,
            tpidr_el1 = out(reg) tpidr_el1,
            daif = out(reg) daif,
            cnthctl_el2 = out(reg) cnthctl_el2,
            cntv_ctl_el0 = out(reg) cntv_ctl_el0,
            cntv_cval_el0 = out(reg) cntv_cval_el0,
            cntvoff_el2 = out(reg) cntvoff_el2,
            sp_el0 = out(reg) sp_el0,
            tpidr_el0 = out(reg) tpidr_el0,
            tpidrro_el0 = out(reg) tpidrro_el0,
            cntkctl_el1 = out(reg) cntkctl_el1,
            options(nostack),
        );
    }
    save_current_host_hv_context(HostHvContext {
        hcr_el2: hcr,
        vbar_el2,
        vbar_el1,
        ich_hcr_el2: ich_hcr,
        ich_vmcr_el2: ich_vmcr,
        tpidr_el1,
        daif,
        cnthctl_el2,
        cntv_ctl_el0,
        cntv_cval_el0,
        cntvoff_el2,
        sp_el0,
        tpidr_el0,
        tpidrro_el0,
        cntkctl_el1,
    });
}

/// Keep the guest timer's interrupt line off at this CPU's GIC while `masked`.
///
/// Without VHE the guest programs the timer itself, and the line stays high
/// until it handles the interrupt. An enabled line would end every entry at
/// once. The guest cannot see this mask, unlike one in `CNTV_CTL_EL0`.
fn mask_guest_timer_line(masked: bool) {
    static MASKED_CPUS: AtomicU64 = AtomicU64::new(0);
    let cpu_mask = 1u64 << crate::arch::get_cpu().get_cpuid();
    if (MASKED_CPUS.load(Ordering::Relaxed) & cpu_mask != 0) == masked {
        return;
    }
    MASKED_CPUS.fetch_xor(cpu_mask, Ordering::Relaxed);
    let result = crate::arch::interrupt::set_ppi_enabled(GUEST_TIMER_PPI, !masked);
    if let Err(error) = result {
        crate::println!("[AARCH64-HV] guest timer PPI: {}", error);
    }
}

/// Run the guest until its next exit.
fn enter_guest(trapframe: &mut Trapframe, guest: &GuestVcpu, arch: &crate::arch::Arch) {
    if super::super::has_el2_monitor() {
        super::nvhe::run(trapframe, guest);
    } else {
        // SAFETY: the guest world switch restores host EL2 state before
        // returning.
        unsafe { arch_run_guest_loop(trapframe, guest, arch) };
    }
}

fn save_host_user_fpu(task: &crate::task::Task) {
    #[cfg(feature = "user-fpu")]
    if crate::arch::user_fpu_enabled() {
        crate::arch::fpu::kernel_switch_out_user_fpu(&mut *task.vcpu.lock());
    }
}

fn restore_host_user_fpu(task: &crate::task::Task) {
    #[cfg(feature = "user-fpu")]
    if crate::arch::user_fpu_enabled() {
        crate::arch::fpu::kernel_switch_in_user_fpu(&mut *task.vcpu.lock());
    }
}

struct VcpuInternalState {
    guest: GuestVcpu,
    vgic: VgicState,
    /// Some external interrupt may be in a list register, so its completion
    /// has to be folded back after an exit.
    external_injected: bool,
    /// Some pending external interrupt may still need a list register, even
    /// if no line changes before the next entry.
    external_waiting: bool,
}

pub struct Aarch64VcpuObject {
    id: VcpuId,
    /// Keeps the VM alive as long as the vCPU; the VM refers back weakly.
    vm: Arc<Aarch64VmObject>,
    state: IrqSpinLock<VcpuInternalState>,
    irqs_pending: AtomicU64,
    irqs_pending_mask: AtomicU64,
    external_irqs_pending: IrqSpinLock<[u64; EXTERNAL_IRQ_BITMAP_WORDS]>,
    external_irqs_changed: IrqSpinLock<[u64; EXTERNAL_IRQ_BITMAP_WORDS]>,
    external_irqs_edge: IrqSpinLock<[u64; EXTERNAL_IRQ_BITMAP_WORDS]>,
    external_irqs_injected: IrqSpinLock<[u64; EXTERNAL_IRQ_BITMAP_WORDS]>,
    wfi_waker: Waker,
    running_cpu: RunningCpu,
    last_irq_state: AtomicU64,
    vgic_num_lrs: usize,
}

impl Aarch64VcpuObject {
    pub fn new(id: VcpuId, vm: &Arc<Aarch64VmObject>) -> Arc<Self> {
        let num_lrs = super::vgic::probe_vgic();
        Arc::new(Self {
            id,
            vm: Arc::clone(vm),
            state: IrqSpinLock::new(VcpuInternalState {
                guest: GuestVcpu::new(vm.id(), id),
                vgic: VgicState::new(num_lrs),
                external_injected: false,
                external_waiting: false,
            }),
            irqs_pending: AtomicU64::new(0),
            irqs_pending_mask: AtomicU64::new(0),
            external_irqs_pending: IrqSpinLock::new([0; EXTERNAL_IRQ_BITMAP_WORDS]),
            external_irqs_changed: IrqSpinLock::new([0; EXTERNAL_IRQ_BITMAP_WORDS]),
            external_irqs_edge: IrqSpinLock::new([0; EXTERNAL_IRQ_BITMAP_WORDS]),
            external_irqs_injected: IrqSpinLock::new([0; EXTERNAL_IRQ_BITMAP_WORDS]),
            wfi_waker: Waker::new_interruptible("aarch64-vcpu-wfi"),
            running_cpu: RunningCpu::new(),
            last_irq_state: AtomicU64::new(0),
            vgic_num_lrs: num_lrs,
        })
    }

    pub fn vm_id(&self) -> VmId {
        self.vm.id()
    }

    fn setup_for_guest(
        &self,
        task: &crate::task::Task,
        vcpu: &mut GuestVcpu,
        vgic: &mut VgicState,
        vm: &Aarch64VmObject,
        install_stage2: bool,
    ) {
        // Step 1: Save host EL2 state
        enable_guest_timer_ppi_for_current_cpu();

        if !super::super::has_el2_monitor() {
            save_vhe_host_context();
        }

        // Step 2: Set VTTBR_EL2 to guest stage-2 page table
        if install_stage2 {
            vm.set_guest_root_pagetable(self.id);
        }

        // Step 3: Restore guest VGIC state while still using the host VHE
        // translation regime. HCR_EL2 is switched only after this point so the
        // host does not execute general Rust code with guest trapping enabled.
        if super::super::has_el2_monitor() {
            // The line also stays off if no list register was free.
            let pending = self.irqs_pending.load(Ordering::Acquire) & IRQ_BIT_TIMER != 0;
            let in_flight = super::vgic::arm_shadow_eoi(vgic, GUEST_TIMER_PPI);
            mask_guest_timer_line(in_flight || pending);
            super::vgic::restore_guest_state(vgic);
        } else if vgic.hcr == 0 && vgic.vmcr == 0 {
            super::vgic::vgic_guest_entry_init(self.vgic_num_lrs);
            vgic.hcr = super::vgic::read_hcr();
            vgic.vmcr = super::vgic::read_vmcr();
            super::vgic::save_lrs(self.vgic_num_lrs, &mut vgic.lr_shadow);
        } else {
            super::vgic::restore_guest_state(vgic);
        }

        task.vcpu.lock().set_mode(vcpu.get_mode());

        // Ensure all the above setup is visible before guest entry.
        fence(Ordering::SeqCst);

        // The final HCR_EL2 switch and EL12 sysreg restore are performed in
        // the naked entry path immediately before eret. Keeping Rust execution
        // under the host HCR avoids trapping host sysreg and memory accesses.
    }

    fn save_guest_vgic_state(&self, vgic: &mut VgicState) {
        super::vgic::save_guest_state(vgic);
    }

    fn restore_host_vgic_state(&self) {
        if super::super::has_el2_monitor() {
            return;
        }
        let host_context = current_host_hv_context();
        let (ich_hcr, ich_vmcr) = (host_context.ich_hcr_el2, host_context.ich_vmcr_el2);
        super::vgic::restore_host_vgic(self.vgic_num_lrs, ich_hcr, ich_vmcr);
    }

    fn update_virtual_timer_irq(&self, guest: &mut GuestVcpu) {
        guest.sysregs.take_pending_into();

        let enabled = (guest.sysregs.cntv_ctl_el0 & TIMER_CTL_ENABLE) != 0;
        let masked = (guest.sysregs.cntv_ctl_el0 & TIMER_CTL_IMASK) != 0;
        let count = guest_virtual_count(&guest.sysregs);
        let expired = enabled && count >= guest.sysregs.cntv_cval_el0;

        if expired {
            guest.sysregs.cntv_ctl_el0 |= TIMER_CTL_ISTATUS;
        } else {
            guest.sysregs.cntv_ctl_el0 &= !TIMER_CTL_ISTATUS;
        }

        if expired && !masked {
            self.irqs_pending.fetch_or(IRQ_BIT_TIMER, Ordering::Release);
        } else {
            self.irqs_pending
                .fetch_and(!IRQ_BIT_TIMER, Ordering::AcqRel);
        }
        self.irqs_pending_mask
            .fetch_or(IRQ_BIT_TIMER, Ordering::Release);
    }

    fn sync_interrupts(&self, state: &mut VcpuInternalState) {
        let vgic = &mut state.vgic;
        if vgic.resample_generation.iter().any(|token| *token != 0) {
            for (interrupt, generation) in super::vgic::take_resample_completions(vgic) {
                if generation != 0 {
                    let index = interrupt as usize / 64;
                    if index < EXTERNAL_IRQ_BITMAP_WORDS {
                        self.external_irqs_injected.lock()[index] &= !(1u64 << (interrupt % 64));
                    }
                    // A line that is still high is delivered again.
                    state.external_waiting = true;
                    self.vm.irq_events.complete(
                        crate::hypervisor::irq::IrqRoute {
                            vcpu: self.id,
                            interrupt,
                        },
                        generation,
                    );
                }
            }
        }
        let last_irq_state = self.last_irq_state.load(Ordering::Acquire);
        let timer_shadowed = last_irq_state & IRQ_BIT_TIMER;
        if timer_shadowed != 0 {
            let timer_active = super::vgic::is_shadow_virq_pending(vgic, GUEST_TIMER_PPI);
            if !timer_active {
                self.irqs_pending
                    .fetch_and(!IRQ_BIT_TIMER, Ordering::AcqRel);
                self.irqs_pending_mask
                    .fetch_or(IRQ_BIT_TIMER, Ordering::Release);
                self.last_irq_state
                    .fetch_and(!IRQ_BIT_TIMER, Ordering::AcqRel);
            }
        }

        if !state.external_injected {
            return;
        }
        let edge_snapshot = *self.external_irqs_edge.lock();
        let injected_snapshot = *self.external_irqs_injected.lock();
        if injected_snapshot.iter().all(|word| *word == 0) {
            state.external_injected = false;
            return;
        }
        let mut completed = [0u64; EXTERNAL_IRQ_BITMAP_WORDS];
        for (word_index, word) in edge_snapshot.iter().enumerate() {
            let mut bits = *word & injected_snapshot[word_index];
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                let virq = (word_index * 64 + bit) as u32;
                if !super::vgic::is_shadow_virq_pending(vgic, virq) {
                    completed[word_index] |= 1u64 << bit;
                }
                bits &= !(1u64 << bit);
            }
        }

        if completed.iter().any(|word| *word != 0) {
            {
                let mut pending = self.external_irqs_pending.lock();
                let mut edge = self.external_irqs_edge.lock();
                let mut injected = self.external_irqs_injected.lock();
                for i in 0..EXTERNAL_IRQ_BITMAP_WORDS {
                    pending[i] &= !completed[i];
                    edge[i] &= !completed[i];
                    injected[i] &= !completed[i];
                }
                state.external_injected = injected.iter().any(|word| *word != 0);
            }
            {
                let mut changed = self.external_irqs_changed.lock();
                for i in 0..EXTERNAL_IRQ_BITMAP_WORDS {
                    changed[i] |= completed[i];
                }
            }
            self.irqs_pending_mask
                .fetch_or(IRQ_BIT_EXTERNAL_LINE, Ordering::Release);
        }
    }

    fn inject_pending_interrupts(&self, state: &mut VcpuInternalState) {
        let vgic = &mut state.vgic;
        let mask = self.irqs_pending_mask.swap(0, Ordering::AcqRel);
        let pending = self.irqs_pending.load(Ordering::Acquire);
        let val = pending & mask;
        let mut shadowed = self.last_irq_state.load(Ordering::Acquire);

        if (mask & IRQ_BIT_TIMER) != 0 {
            if (val & IRQ_BIT_TIMER) != 0 {
                let _ = super::vgic::inject_shadow_virq(
                    vgic,
                    GUEST_TIMER_PPI,
                    GUEST_IRQ_PRIORITY,
                    true,
                );
            } else {
                let _ = super::vgic::clear_shadow_virq(vgic, GUEST_TIMER_PPI);
            }
            shadowed = (shadowed & !IRQ_BIT_TIMER) | (val & IRQ_BIT_TIMER);
        }

        if (mask & IRQ_BIT_EXTERNAL) != 0 {
            if (val & IRQ_BIT_EXTERNAL) != 0 {
                let _ = super::vgic::inject_shadow_virq(vgic, 32, GUEST_IRQ_PRIORITY, true);
            } else {
                let _ = super::vgic::clear_shadow_virq(vgic, 32);
            }
            shadowed = (shadowed & !IRQ_BIT_EXTERNAL) | (val & IRQ_BIT_EXTERNAL);
        }

        if (mask & IRQ_BIT_SOFTWARE) != 0 {
            if (val & IRQ_BIT_SOFTWARE) != 0 {
                let _ = super::vgic::inject_shadow_virq(vgic, 3, GUEST_IRQ_PRIORITY, false);
            } else {
                let _ = super::vgic::clear_shadow_virq(vgic, 3);
            }
            shadowed = (shadowed & !IRQ_BIT_SOFTWARE) | (val & IRQ_BIT_SOFTWARE);
        }

        if mask != 0 {
            self.last_irq_state.store(shadowed, Ordering::Release);
        }

        if (mask & IRQ_BIT_EXTERNAL_LINE) != 0 {
            let changed = {
                let mut changed = self.external_irqs_changed.lock();
                let copy = *changed;
                *changed = [0; EXTERNAL_IRQ_BITMAP_WORDS];
                copy
            };
            let external = *self.external_irqs_pending.lock();
            for (word_index, word) in changed.iter().enumerate() {
                let mut bits = *word;
                while bits != 0 {
                    let bit = bits.trailing_zeros() as usize;
                    let virq = (word_index * 64 + bit) as u32;
                    if (external[word_index] & (1u64 << bit)) == 0 {
                        let _ = super::vgic::clear_shadow_virq(vgic, virq);
                    }
                    bits &= !(1u64 << bit);
                }
            }
        }

        if (mask & IRQ_BIT_EXTERNAL_LINE) == 0 && !state.external_waiting {
            return;
        }
        state.external_waiting = false;
        let external = *self.external_irqs_pending.lock();
        let injected_snapshot = *self.external_irqs_injected.lock();
        for (word_index, word) in external.iter().enumerate() {
            // Edge IRQs remain pending until the LR is consumed, but must not be
            // re-injected on every VM exit while the previous LR is still live.
            let mut bits = *word & !injected_snapshot[word_index];
            if bits != 0 {
                // Delivery can fail for want of a list register; look again
                // on the next entry.
                state.external_waiting = true;
                state.external_injected = true;
            }
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                let virq = (word_index * 64 + bit) as u32;
                self.vm.irq_events.with_delivery(
                    crate::hypervisor::irq::IrqRoute {
                        vcpu: self.id,
                        interrupt: virq,
                    },
                    |generation| {
                        // A disconnect may have invalidated our earlier
                        // snapshot. Publish LR, token and injected bit
                        // together before another registry update runs.
                        if self.external_irqs_pending.lock()[word_index] & (1u64 << bit) != 0
                            && super::vgic::inject_shadow_virq(vgic, virq, GUEST_IRQ_PRIORITY, true)
                        {
                            self.external_irqs_injected.lock()[word_index] |= 1u64 << bit;
                            super::vgic::arm_resample(vgic, virq, generation);
                        }
                    },
                );
                bits &= !(1u64 << bit);
            }
        }
    }

    fn decode_kvm_irq(&self, irq: u32) -> Option<u32> {
        let irq_type = (irq >> KVM_ARM_IRQ_TYPE_SHIFT) & KVM_ARM_IRQ_TYPE_MASK;
        let irq_num = irq & KVM_ARM_IRQ_NUM_MASK;
        match irq_type {
            KVM_ARM_IRQ_TYPE_SPI | KVM_ARM_IRQ_TYPE_PPI => Some(irq_num),
            KVM_ARM_IRQ_TYPE_CPU => Some(irq_num),
            _ => None,
        }
    }

    fn set_external_irq_line(&self, irq: u32, level: bool, edge: bool) {
        let Some(virq) = self.decode_kvm_irq(irq) else {
            return;
        };
        let word_index = (virq / 64) as usize;
        let bit = 1u64 << (virq % 64);
        if word_index >= EXTERNAL_IRQ_BITMAP_WORDS {
            return;
        }

        {
            let mut pending = self.external_irqs_pending.lock();
            if level {
                pending[word_index] |= bit;
            } else {
                pending[word_index] &= !bit;
            }
        }
        {
            let mut edge_bits = self.external_irqs_edge.lock();
            let mut injected = self.external_irqs_injected.lock();
            if level && edge {
                edge_bits[word_index] |= bit;
            } else if !level {
                edge_bits[word_index] &= !bit;
                injected[word_index] &= !bit;
            }
        }
        {
            let mut changed = self.external_irqs_changed.lock();
            changed[word_index] |= bit;
        }
        self.irqs_pending_mask
            .fetch_or(IRQ_BIT_EXTERNAL_LINE, Ordering::Release);
        if level {
            self.notify_interrupt();
        }
    }

    fn has_pending_wfi_interrupt(&self) -> bool {
        {
            let mut state = self.state.lock();
            self.update_virtual_timer_irq(&mut state.guest);
        }

        let pending = self.irqs_pending.load(Ordering::Acquire);
        if (pending & (IRQ_BIT_TIMER | IRQ_BIT_EXTERNAL | IRQ_BIT_SOFTWARE)) != 0 {
            return true;
        }

        self.external_irqs_pending
            .lock()
            .iter()
            .any(|word| *word != 0)
    }

    fn guest_timer_timeout_ns(&self) -> Option<u64> {
        let state = self.state.lock();
        let sysregs = &state.guest.sysregs;
        let enabled = (sysregs.cntv_ctl_el0 & TIMER_CTL_ENABLE) != 0;
        let masked = (sysregs.cntv_ctl_el0 & TIMER_CTL_IMASK) != 0;
        if !enabled || masked {
            return None;
        }

        let count = guest_virtual_count(sysregs);
        if count >= sysregs.cntv_cval_el0 {
            return Some(0);
        }

        let freq = read_cntfrq_el0();
        if freq == 0 {
            return Some(1);
        }

        Some(cycles_to_timeout_ns(sysregs.cntv_cval_el0 - count, freq))
    }

    /// Have the vCPU notice an interrupt that was just recorded, whether it
    /// sleeps in WFI or runs.
    fn notify_interrupt(&self) {
        self.wfi_waker.wake_all();
        self.running_cpu.kick();
    }

    fn prepare_normal_task_and_save_guest(
        &self,
        task: &crate::task::Task,
        vcpu: &mut GuestVcpu,
        guest_tf: &mut Trapframe,
    ) {
        vcpu.sysregs.take_pending_into();
        vcpu.save(guest_tf);

        let mut task_vcpu = task.vcpu.lock();
        task_vcpu.set_mode(Mode::User);
    }
}

impl Drop for Aarch64VcpuObject {
    fn drop(&mut self) {
        #[cfg(feature = "abi-linux")]
        crate::abi::linux::device::kvm::free_vcpu_run_page(self);
    }
}

impl VcpuObject for Aarch64VcpuObject {
    fn id(&self) -> VcpuId {
        self.id
    }

    fn inject_interrupt(&self, irq_type: InterruptType) {
        let bit = match irq_type {
            InterruptType::Software => IRQ_BIT_SOFTWARE,
            InterruptType::Timer => IRQ_BIT_TIMER,
            InterruptType::External => IRQ_BIT_EXTERNAL,
        };

        self.irqs_pending.fetch_or(bit, Ordering::Release);
        self.irqs_pending_mask.fetch_or(bit, Ordering::Release);
        self.notify_interrupt();
    }

    fn clear_interrupt(&self, irq_type: InterruptType) {
        let bit = match irq_type {
            InterruptType::Software => IRQ_BIT_SOFTWARE,
            InterruptType::Timer => IRQ_BIT_TIMER,
            InterruptType::External => IRQ_BIT_EXTERNAL,
        };

        self.irqs_pending.fetch_and(!bit, Ordering::AcqRel);
        self.irqs_pending_mask.fetch_or(bit, Ordering::Release);
    }

    fn set_irq_line(&self, irq: u32, level: bool) {
        self.set_external_irq_line(irq, level, false);
    }

    fn trigger_irq(&self, irq: u32) {
        self.set_external_irq_line(irq, true, true);
    }

    fn wait_for_interrupt(&self, trapframe: &mut Trapframe) {
        if self.has_pending_wfi_interrupt() {
            return;
        }

        let timeout_ns = self.guest_timer_timeout_ns();
        if matches!(timeout_ns, Some(0)) {
            return;
        }

        let Some(task) = mytask() else {
            return;
        };
        self.wfi_waker.wait_with_timeout_precision(
            task.get_id(),
            trapframe,
            timeout_ns,
            crate::timer::TimerPrecision::Exact,
        );
    }

    fn get_reg(&self, index: usize) -> Result<u64, &'static str> {
        self.state.lock().guest.get_reg(index)
    }

    fn set_reg(&self, index: usize, value: u64) -> Result<(), &'static str> {
        self.state.lock().guest.set_reg(index, value)
    }

    fn run(&self) -> Result<VmExit, &'static str> {
        let vm = &self.vm;
        let mut vcpu = self.state.lock();
        let arch = crate::arch::get_cpu();
        let task = mytask().ok_or("No current task")?;
        let mut guest_tf = Trapframe::new();

        save_host_user_fpu(&task);
        self.running_cpu.enter(arch.get_cpuid());

        {
            let vcpu_state = &mut *vcpu;
            self.update_virtual_timer_irq(&mut vcpu_state.guest);
            self.sync_interrupts(vcpu_state);
            self.inject_pending_interrupts(vcpu_state);
        }

        {
            let vcpu_state = &mut *vcpu;
            self.setup_for_guest(
                &task,
                &mut vcpu_state.guest,
                &mut vcpu_state.vgic,
                &vm,
                true,
            );
        }
        vcpu.guest.restore_fpu();
        enter_guest(&mut guest_tf, &vcpu.guest, arch);

        loop {
            self.save_guest_vgic_state(&mut vcpu.vgic);
            self.restore_host_vgic_state();
            // Fold completions before returning WFI to userspace, otherwise
            // the device waiting on resample could never wake the guest again.
            self.sync_interrupts(&mut vcpu);
            vcpu.guest.save(&guest_tf);

            match arch_guest_trap_handler(&mut guest_tf, &vm, &mut vcpu.guest) {
                Some(exit) => {
                    self.running_cpu.leave();
                    // Internal re-entry retains VTTBR while HCR disables stage-2
                    // for host Rust code. Retire it before releasing the IRQ lock
                    // and returning to a caller that can schedule or run another VM.
                    super::trap::clear_guest_mode();
                    // The kernel is built without FP/SIMD, so the guest's
                    // registers stay live until something else may run.
                    vcpu.guest.save_fpu();
                    self.prepare_normal_task_and_save_guest(&task, &mut vcpu.guest, &mut guest_tf);
                    restore_host_user_fpu(&task);
                    return Ok(exit);
                }
                None => {
                    vcpu.guest.save(&guest_tf);
                    {
                        let vcpu_state = &mut *vcpu;
                        self.update_virtual_timer_irq(&mut vcpu_state.guest);
                        // Completions were folded right after the exit.
                        self.inject_pending_interrupts(vcpu_state);
                        self.setup_for_guest(
                            &task,
                            &mut vcpu_state.guest,
                            &mut vcpu_state.vgic,
                            &vm,
                            // No scheduler switch is possible while the vCPU
                            // IRQ lock is held, and the world switch retains
                            // VTTBR until this KVM_RUN returns.
                            false,
                        );
                    }
                    enter_guest(&mut guest_tf, &vcpu.guest, arch);
                }
            }
        }
    }
}

struct VmInternalState {
    vcpus: Vec<(VcpuId, Weak<dyn VcpuObject>)>,
    memory_slots: MemorySlotManager,
    vmid: u16,
    fast_path_flags: u32,
    gic_dist_addr: Option<u64>,
    gic_cpu_addr: Option<u64>,
    gic_redist_addr: Option<u64>,
    mmio_devices: Vec<VirtualMmioDeviceRef>,
    vgic_nr_irqs: u32,
    vgic_initialized: bool,
}

pub type Vm = Aarch64VmObject;

pub struct Aarch64VmObject {
    id: VmId,
    owner_mm: VirtualMemoryManager,
    state: IrqSpinLock<VmInternalState>,
    irq_events: Arc<crate::hypervisor::irq::InterruptEvents>,
    /// Generation and number in the hardware VMID space; 0 before first entry.
    hardware_vmid: AtomicU64,
    /// The vCPU each CPU last ran for this VM.
    last_vcpu: [AtomicU32; MAX_NUM_CPUS],
}

// No CPU runs this VM: a vCPU holds it, and run() retires VTTBR_EL2 before it
// returns. Translations may remain in TLBs under the VM's hardware VMID, which
// is not used again before a rollover flushes every CPU.
impl Drop for Aarch64VmObject {
    fn drop(&mut self) {
        #[cfg(feature = "abi-linux")]
        crate::abi::linux::device::kvm::free_vm_state(self);
        let vmid = self.state.lock().vmid;
        free_stage2(vmid);
    }
}

impl Aarch64VmObject {
    pub fn new(id: VmId, owner_mm: VirtualMemoryManager) -> Result<Self, &'static str> {
        let vmid = alloc_vmid();
        init_stage2(vmid)?;

        Ok(Self {
            id,
            owner_mm,
            irq_events: crate::hypervisor::irq::InterruptEvents::new(),
            hardware_vmid: AtomicU64::new(0),
            last_vcpu: [const { AtomicU32::new(VcpuId::MAX) }; MAX_NUM_CPUS],
            state: IrqSpinLock::new(VmInternalState {
                vcpus: Vec::new(),
                memory_slots: MemorySlotManager::new(),
                vmid,
                fast_path_flags: 0,
                gic_dist_addr: None,
                gic_cpu_addr: None,
                gic_redist_addr: None,
                mmio_devices: Vec::new(),
                vgic_nr_irqs: 64,
                vgic_initialized: false,
            }),
        })
    }

    pub fn owner_mm(&self) -> &VirtualMemoryManager {
        &self.owner_mm
    }

    pub fn id(&self) -> VmId {
        self.id
    }

    pub fn vmid(&self) -> u16 {
        self.state.lock().vmid
    }

    pub fn set_gic_device_addr(&self, device_id: u64, addr_type: u64, addr: u64) {
        let mut state = self.state.lock();
        const KVM_ARM_DEVICE_VGIC_V2: u64 = 0;
        const KVM_VGIC_V2_ADDR_TYPE_DIST: u64 = 0;
        const KVM_VGIC_V2_ADDR_TYPE_CPU: u64 = 1;

        if device_id == KVM_ARM_DEVICE_VGIC_V2 {
            match addr_type {
                KVM_VGIC_V2_ADDR_TYPE_DIST => state.gic_dist_addr = Some(addr),
                KVM_VGIC_V2_ADDR_TYPE_CPU => state.gic_cpu_addr = Some(addr),
                _ => {}
            }
        }
    }

    pub fn gic_mmio_range(&self) -> Option<(u64, u64, Option<u64>)> {
        let state = self.state.lock();
        let dist = state.gic_dist_addr?;
        // GICv3: redist present
        if state.gic_redist_addr.is_some() {
            return Some((dist, 0x10000, state.gic_redist_addr));
        }
        // GICv2: cpu interface present
        Some((dist, 0x10000, state.gic_cpu_addr))
    }

    pub fn set_gicv3_addrs(&self, dist_addr: u64, redist_addr: u64) {
        let mut state = self.state.lock();
        state.gic_dist_addr = Some(dist_addr);
        state.gic_redist_addr = Some(redist_addr);
    }

    pub fn register_mmio_device(&self, device: VirtualMmioDeviceRef) {
        self.state.lock().mmio_devices.push(device);
    }

    pub fn find_mmio_device(&self, ipa: u64) -> Option<VirtualMmioDeviceRef> {
        let state = self.state.lock();
        for dev in &state.mmio_devices {
            if dev.handles(ipa) {
                return Some(Arc::clone(dev));
            }
        }
        None
    }

    pub fn set_vgicv3_dist_addr(&self, addr: u64) {
        self.state.lock().gic_dist_addr = Some(addr);
    }

    pub fn set_vgicv3_redist_addr(&self, addr: u64) {
        self.state.lock().gic_redist_addr = Some(addr);
    }

    pub fn set_vgic_nr_irqs(&self, nr_irqs: u32) {
        self.state.lock().vgic_nr_irqs = nr_irqs;
    }

    pub fn vgic_init(&self) -> Result<(), ()> {
        let mut state = self.state.lock();
        if state.vgic_initialized {
            return Ok(());
        }
        let dist_addr = state.gic_dist_addr.ok_or(())?;
        let redist_addr = state.gic_redist_addr.ok_or(())?;
        let nr_irqs = if state.vgic_nr_irqs == 0 {
            64
        } else {
            state.vgic_nr_irqs
        };
        let num_lrs = super::vgic::probe_vgic();

        let dist: VirtualMmioDeviceRef =
            Arc::new(super::vgic_mmio::VgicDist::new(dist_addr, nr_irqs, num_lrs));
        let redist: VirtualMmioDeviceRef =
            Arc::new(super::vgic_mmio::VgicRedist::new(redist_addr, num_lrs));

        state.mmio_devices.push(dist);
        state.mmio_devices.push(redist);
        state.vgic_initialized = true;
        drop(state);
        // crate::println!(
        //     "[VGIC] INIT: dist={:#x} redist={:#x} nr_irqs={}",
        //     dist_addr,
        //     redist_addr,
        //     nr_irqs
        // );
        Ok(())
    }

    /// The slot of `gpa`, and the generation that `map_stage2_page` needs for a
    /// host address found through it.
    pub fn memory_slot_for_mapping(&self, gpa: u64) -> Option<(MemorySlot, u64)> {
        let state = self.state.lock();
        let slot = state.memory_slots.find_slot(gpa)?.clone();
        Some((slot, state.memory_slots.generation()))
    }

    /// The host page to map for a guest access to `gpa`, in a slot from
    /// `memory_slot_for_mapping`. The guest may do only what the VMM may do.
    ///
    /// `Err` is the exit to make without one.
    pub fn resolve_slot_page(
        &self,
        slot: &MemorySlot,
        gpa: u64,
        write: bool,
        generation: u64,
    ) -> Result<UserPage, VmExit> {
        let address = slot.gpa_to_userspace_addr(gpa) as usize;
        match self.owner_mm.try_user_page(address, write) {
            Ok(Some(page)) => Ok(UserPage {
                writable: page.writable && !slot.flags.readonly,
                ..page
            }),
            // The memory may be gone because its slot went away first.
            Ok(None)
                if self
                    .memory_slot_for_mapping(gpa)
                    .is_some_and(|(_, now)| now == generation) =>
            {
                Err(VmExit::FailEntry {
                    hardware_entry_failure_reason: 0,
                })
            }
            // The guest faults again after the host had a chance to run the
            // thread that is in the way.
            Ok(None) | Err(MappingBusy) => Err(VmExit::HostInterrupt),
        }
    }

    /// Map the guest page of `gpa` to `page`.
    ///
    /// Does nothing if slots or the owner's pages have changed since
    /// `generation`, as `page` may no longer back the guest page. The guest
    /// faults again then.
    ///
    /// Always one 4 KiB page: a larger block needs host memory known to be
    /// physically contiguous, and a slot only describes its virtual range.
    pub fn map_stage2_page(
        &self,
        gpa: u64,
        page: UserPage,
        generation: u64,
    ) -> Result<(), &'static str> {
        let state = self.state.lock();
        if state.memory_slots.generation() != generation {
            return Ok(());
        }
        let root = get_stage2_root(state.vmid).ok_or("No Stage2 root")?;
        // SAFETY: get_stage2_root returns a valid raw pointer to a stage-2 page
        // table root owned by the hypervisor MMU subsystem for this vmid.
        let root = unsafe { &mut *root };
        map_stage2_page_at_level(root, gpa, page.paddr, page.writable, state.vmid, 0)
    }

    /// Install this VM's stage-2 tables to run `vcpu` on this CPU, which the
    /// caller must not leave until it retires them.
    fn set_guest_root_pagetable(&self, vcpu: VcpuId) {
        let cpu = crate::arch::get_cpu().get_cpuid();
        let vmid = self.state.lock().vmid;
        let Some(root) = get_stage2_root(vmid) else {
            return;
        };
        // SAFETY: get_stage2_root returns a valid raw pointer to this VM's
        // stage-2 root page table while the VM exists.
        set_guest_root_stage2(unsafe { &*root }, cpu, &self.hardware_vmid);
        // vCPUs share the VMID, but each may use the same ASID for a different
        // address space. Drop what another one left on this CPU.
        if self.last_vcpu[cpu].swap(vcpu, Ordering::Relaxed) != vcpu {
            flush_local_stage2_tlb();
        }
    }

    pub fn vcpu_count(&self) -> usize {
        let state = self.state.lock();
        let alive = |vcpu: &&(VcpuId, Weak<dyn VcpuObject>)| vcpu.1.strong_count() != 0;
        state.vcpus.iter().filter(alive).count()
    }

    pub fn get_vcpu(&self, vcpu_id: VcpuId) -> Option<Arc<dyn VcpuObject>> {
        let state = self.state.lock();
        let (_, vcpu) = state.vcpus.iter().find(|(id, _)| *id == vcpu_id)?;
        vcpu.upgrade()
    }

    pub fn send_sgi1r(&self, source: VcpuId, value: u64) {
        let interrupt = ((value >> 24) & 0xf) as u32;
        let targets: Vec<_> = self
            .state
            .lock()
            .vcpus
            .iter()
            .filter(|(id, _)| sgi1r_targets_vcpu(value, source, *id))
            .filter_map(|(_, vcpu)| vcpu.upgrade())
            .collect();
        // Queue through the existing edge IRQ path, retaining pending SGIs if
        // all list registers are occupied. Never execute the host SGI register.
        for target in targets {
            target.trigger_irq(interrupt);
        }
    }

    fn set_memory_region_impl(
        &self,
        slot_id: u32,
        guest_phys_addr: u64,
        memory_size: u64,
        host_vaddr: u64,
        flags: MemorySlotFlags,
    ) -> Result<(), &'static str> {
        let mut state = self.state.lock();
        let old = state.memory_slots.set_slot(MemorySlot {
            slot_id,
            guest_phys_addr,
            memory_size,
            userspace_addr: host_vaddr,
            flags,
        })?;
        // The caller may reuse the old memory as soon as this returns. Keep the
        // lock until then, so that no vCPU maps the range again too early.
        if let Some(old) = old
            && let Some(root) = get_stage2_root(state.vmid)
        {
            // SAFETY: same as map_stage2_page; the lock is held.
            unmap_stage2_range(unsafe { &mut *root }, old.guest_phys_addr, old.memory_size);
        }
        Ok(())
    }
}

// The owner's address space frees pages that a guest may have mapped only after
// this returns, and the guest cannot map them again: see `map_stage2_page`.
impl HostMappingObserver for Aarch64VmObject {
    fn host_range_changed(&self, start: usize, end: usize) {
        let mut state = self.state.lock();
        let ranges = state
            .memory_slots
            .host_range_changed(start as u64, end as u64);
        let Some(root) = get_stage2_root(state.vmid) else {
            return;
        };
        for (gpa, size) in ranges {
            // SAFETY: same as map_stage2_page; the lock is held.
            unmap_stage2_range(unsafe { &mut *root }, gpa, size);
        }
    }
}

impl VmObject for Aarch64VmObject {
    fn irq_events(&self) -> &Arc<crate::hypervisor::irq::InterruptEvents> {
        &self.irq_events
    }
    fn id(&self) -> VmId {
        self.id
    }

    fn owner_mm(&self) -> &VirtualMemoryManager {
        &self.owner_mm
    }

    fn create_vcpu(self: &Arc<Self>, vcpu_id: VcpuId) -> Result<Arc<dyn VcpuObject>, &'static str> {
        if !super::super::is_hv_available() {
            return Err("EL2 is not available");
        }
        let vcpu: Arc<dyn VcpuObject> = Aarch64VcpuObject::new(vcpu_id, self);
        {
            let mut state = self.state.lock();
            state.vcpus.retain(|(_, vcpu)| vcpu.strong_count() != 0);
            if state.vcpus.iter().any(|(id, _)| *id == vcpu_id) {
                return Err("vCPU ID already exists");
            }
            state.vcpus.push((vcpu_id, Arc::downgrade(&vcpu)));
        }
        self.irq_events.replay_levels(vcpu_id);
        Ok(vcpu)
    }

    fn set_memory_region(
        &self,
        slot_id: u32,
        guest_phys_addr: u64,
        memory_size: u64,
        host_userspace_addr: u64,
        flags: MemorySlotFlags,
    ) -> Result<(), &'static str> {
        self.set_memory_region_impl(
            slot_id,
            guest_phys_addr,
            memory_size,
            host_userspace_addr,
            flags,
        )
    }
}

impl ControlOps for Aarch64VmObject {
    fn control(&self, command: u32, arg: usize) -> Result<i32, &'static str> {
        match command {
            scarlet_abi::hypervisor::VM_CREATE_IRQ_EVENT
            | scarlet_abi::hypervisor::VM_REMOVE_IRQ_EVENT => {
                crate::hypervisor::irq::native_control(self.id, command, arg)
            }
            vm_ctl::SET_MEMORY_REGION => {
                let target_ptr = self
                    .owner_mm
                    .translate_to_kva(arg)
                    .ok_or("Invalid user pointer")?;
                // SAFETY: caller guarantees arg points to a valid ScarletVmMemoryRegion
                // in the VM's owner address space.
                let region = unsafe { core::ptr::read(target_ptr as *const ScarletVmMemoryRegion) };
                let flags = MemorySlotFlags {
                    readonly: (region.flags & 1) != 0,
                };
                self.set_memory_region_impl(
                    region.slot_id,
                    region.guest_phys_addr,
                    region.memory_size,
                    region.host_phys_addr,
                    flags,
                )?;
                Ok(0)
            }
            vm_ctl::GET_VCPU_COUNT => Ok(self.vcpu_count() as i32),
            vm_ctl::SET_FAST_PATH => {
                self.state.lock().fast_path_flags = arg as u32;
                Ok(0)
            }
            _ => Err("Unsupported VM control command"),
        }
    }

    fn supported_control_commands(&self) -> Vec<(u32, &'static str)> {
        alloc::vec![
            (
                scarlet_abi::hypervisor::VM_CREATE_IRQ_EVENT,
                "Create virtual interrupt event"
            ),
            (
                scarlet_abi::hypervisor::VM_REMOVE_IRQ_EVENT,
                "Disconnect virtual interrupt event"
            ),
            (vm_ctl::SET_MEMORY_REGION, "Set memory region"),
            (vm_ctl::GET_VCPU_COUNT, "Get vCPU count"),
            (vm_ctl::SET_FAST_PATH, "Set fast path flags"),
        ]
    }
}

fn translate_user_ptr(arg: usize) -> Result<usize, &'static str> {
    if arg == 0 {
        return Err("Invalid argument pointer");
    }
    mytask()
        .ok_or("No current task")?
        .vm_manager
        .translate_to_kva(arg)
        .ok_or("Invalid user pointer")
}

use crate::hypervisor::vcpu::{VcpuOneReg, vcpu_ctl};

impl ControlOps for Aarch64VcpuObject {
    fn control(&self, command: u32, arg: usize) -> Result<i32, &'static str> {
        match command {
            vcpu_ctl::RUN => Err("Use sys_shv_vcpu_run"),
            vcpu_ctl::GET_ONE_REG => {
                let target_ptr = translate_user_ptr(arg)?;
                // SAFETY: translate_user_ptr validated the address; caller
                // guarantees it points to a writable VcpuOneReg.
                let one_reg = unsafe { &mut *(target_ptr as *mut VcpuOneReg) };
                one_reg.value = self.get_reg(one_reg.index as usize)?;
                Ok(0)
            }
            vcpu_ctl::SET_ONE_REG => {
                let target_ptr = translate_user_ptr(arg)?;
                // SAFETY: translate_user_ptr validated the address; caller
                // guarantees it points to a valid VcpuOneReg.
                let one_reg = unsafe { core::ptr::read(target_ptr as *const VcpuOneReg) };
                self.set_reg(one_reg.index as usize, one_reg.value)?;
                Ok(0)
            }
            vcpu_ctl::INJECT_INTERRUPT => {
                let irq_type = match arg {
                    0 => InterruptType::Software,
                    1 => InterruptType::Timer,
                    2 => InterruptType::External,
                    _ => return Err("Invalid interrupt type"),
                };
                self.inject_interrupt(irq_type);
                Ok(0)
            }
            vcpu_ctl::CLEAR_INTERRUPT => {
                let irq_type = match arg {
                    0 => InterruptType::Software,
                    1 => InterruptType::Timer,
                    2 => InterruptType::External,
                    _ => return Err("Invalid interrupt type"),
                };
                self.clear_interrupt(irq_type);
                Ok(0)
            }
            _ => Err("Unsupported vCPU control command"),
        }
    }

    fn supported_control_commands(&self) -> Vec<(u32, &'static str)> {
        alloc::vec![
            (vcpu_ctl::RUN, "Run vCPU"),
            (vcpu_ctl::GET_ONE_REG, "Get one register"),
            (vcpu_ctl::SET_ONE_REG, "Set one register"),
            (vcpu_ctl::INJECT_INTERRUPT, "Inject interrupt"),
            (vcpu_ctl::CLEAR_INTERRUPT, "Clear interrupt"),
        ]
    }
}
