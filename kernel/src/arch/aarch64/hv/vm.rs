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
use super::reg_index::reg;
use super::switch::{HostHvContext, arch_run_guest_loop, save_current_host_hv_context};
use super::sysreg::GuestSystemRegs;
use super::trap::arch_guest_trap_handler;
use super::vgic::{VIRTUAL_TIMER_PPI, VcpuSignal, Vgic, VgicCpu, affinity};
use super::vgic_mmio::{Accessor, Frame, GicMap};
use crate::arch::{Mode, Trapframe};
use crate::environment::MAX_NUM_CPUS;
use crate::hypervisor::irq::IrqRoute;
use crate::hypervisor::memory::{MemorySlot, MemorySlotFlags, MemorySlotManager};
use crate::hypervisor::mmio::VirtualMmioDeviceRef;
use crate::hypervisor::types::{FirmwareCall, InterruptType, VmExit};
use crate::hypervisor::vcpu::{VcpuId, VcpuObject, is_interrupted};
use crate::hypervisor::vm::{ScarletVmMemoryRegion, VmId, VmObject, read_record, vm_ctl};
use crate::object::capability::ControlOps;
use crate::task::mytask;
use crate::vm::manager::{MappingBusy, UserPage, VirtualMemoryManager};
use crate::vm::observer::HostMappingObserver;

// Maintenance PPI of the GICv3 platform used by Scarlet's AArch64 VMM.
const VGIC_MAINTENANCE_PPI: u32 = 25;
/// What `InterruptType` stands for if the VMM emulates the GIC.
const SOFTWARE_INTID: u32 = 3;
const EXTERNAL_INTID: u32 = 32;
const TIMER_CTL_ENABLE: u64 = 1 << 0;
const TIMER_CTL_IMASK: u64 = 1 << 1;
const TIMER_CTL_ISTATUS: u64 = 1 << 2;
const DEFAULT_PSCI_VERSION: u32 = 0x1_0001;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{Task, TaskType};

    #[test_case]
    fn guest_timer_timeout_saturates() {
        assert_eq!(cycles_to_timeout_ns(1, 1), 1_000_000_000);
        assert_eq!(cycles_to_timeout_ns(u64::MAX, 1), u64::MAX);
    }

    /// A VM with vCPUs 0 and 1 whose guest has enabled SPI 40 for the second.
    fn guest_with_an_spi() -> [Arc<Vcpu>; 2] {
        const GICD_CTLR: u64 = 0;
        const GICD_IGROUPR1: u64 = 0x84;
        const GICD_ISENABLER1: u64 = 0x104;
        const GICD_IROUTER40: u64 = 0x6000 + 8 * 40;
        let task = Task::new("vgic-test".into(), 1, TaskType::Kernel);
        let vm = Arc::new(Vm::new(0, task.vm_manager.clone()).unwrap());
        let vcpus = [0, 1].map(|id| Vcpu::new(id, &vm).unwrap());
        vm.init_gic(64).unwrap();
        for (register, value) in [
            (GICD_CTLR, 3),
            (GICD_IGROUPR1, 1 << 8),
            (GICD_ISENABLER1, 1 << 8),
            (GICD_IROUTER40, 1),
        ] {
            vm.set_gic_register(None, register, value);
        }
        vcpus
    }

    #[test_case]
    fn an_spi_enters_the_guest_that_it_is_routed_to() {
        let vcpus = guest_with_an_spi();
        assert!(vcpus[0].vm.set_irq_line(0, 40, true));
        let held = vcpus.each_ref().map(|vcpu| {
            let mut state = vcpu.state.lock();
            vcpu.load_interrupts(&mut state.vgic);
            let held = state.vgic.holds(40);
            vcpu.store_interrupts(&mut state.vgic);
            held
        });
        assert_eq!(held, [false, true]);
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

pub(super) fn guest_virtual_count(sysregs: &GuestSystemRegs) -> u64 {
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

    match crate::arch::interrupt::set_ppi_enabled(VIRTUAL_TIMER_PPI, true) {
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
    let mdscr_el1: u64;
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
            "mrs {mdscr_el1}, mdscr_el1",
            "mrs {tpidr_el1}, tpidr_el1",
            "mrs {cnthctl_el2}, cnthctl_el2",
            "mrs {cntv_ctl_el0}, cntv_ctl_el0",
            "mrs {cntv_cval_el0}, cntv_cval_el0",
            "mrs {cntvoff_el2}, cntvoff_el2",
            hcr = out(reg) hcr,
            vbar_el2 = out(reg) vbar_el2,
            vbar_el1 = out(reg) vbar_el1,
            mdscr_el1 = out(reg) mdscr_el1,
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
        mdscr_el1,
        ..HostHvContext::zero()
    });
}

/// Keep the guest timer's interrupt line off at this CPU's GIC while `masked`.
///
/// The guest programs the timer itself, and the line stays high until it handles
/// the interrupt. An enabled line would end every entry at
/// once. The guest cannot see this mask, unlike one in `CNTV_CTL_EL0`.
fn mask_guest_timer_line(masked: bool) {
    static MASKED_CPUS: AtomicU64 = AtomicU64::new(0);
    let cpu_mask = 1u64 << crate::arch::get_cpu().get_cpuid();
    if (MASKED_CPUS.load(Ordering::Relaxed) & cpu_mask != 0) == masked {
        return;
    }
    MASKED_CPUS.fetch_xor(cpu_mask, Ordering::Relaxed);
    let result = crate::arch::interrupt::set_ppi_enabled(VIRTUAL_TIMER_PPI, !masked);
    if let Err(error) = result {
        crate::println!("[AARCH64-HV] guest timer PPI: {}", error);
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

/// Where a vCPU starts when another one turns it on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Boot {
    pub pc: u64,
    /// The value of x0.
    pub context: u64,
}

/// Whether a vCPU may enter the guest. Others change this while it runs, which
/// it notices before its next entry.
struct Power {
    on: bool,
    /// Start from here, out of reset, at the next entry.
    boot: Option<Boot>,
}

struct VcpuInternalState {
    guest: GuestVcpu,
    vgic: VgicCpu,
}

pub type Vcpu = Aarch64VcpuObject;

pub struct Aarch64VcpuObject {
    id: VcpuId,
    /// Keeps the VM alive as long as the vCPU; the VM refers back weakly.
    vm: Arc<Aarch64VmObject>,
    /// What the VM's GIC calls this vCPU.
    gic_index: usize,
    state: IrqSpinLock<VcpuInternalState>,
    power: IrqSpinLock<Power>,
    signal: Arc<VcpuSignal>,
}

impl Aarch64VcpuObject {
    pub fn new(id: VcpuId, vm: &Arc<Aarch64VmObject>) -> Result<Arc<Self>, &'static str> {
        let signal = VcpuSignal::new();
        let gic_index = vm.vgic.add_cpu(id, Arc::clone(&signal))?;
        let mut vgic = VgicCpu::new();
        if vm.vgic.is_initialized() {
            vgic.reset();
        }
        Ok(Arc::new(Self {
            id,
            vm: Arc::clone(vm),
            gic_index,
            state: IrqSpinLock::new(VcpuInternalState {
                guest: GuestVcpu::new(vm.id(), id),
                vgic,
            }),
            power: IrqSpinLock::new(Power {
                on: true,
                boot: None,
            }),
            signal,
        }))
    }

    pub fn vm_id(&self) -> VmId {
        self.vm.id()
    }

    pub(crate) fn vm(&self) -> &Arc<Aarch64VmObject> {
        &self.vm
    }

    /// Put the vCPU into the state out of reset.
    pub(crate) fn reset(&self, on: bool) {
        let mut state = self.state.lock();
        *self.power.lock() = Power { on, boot: None };
        self.reset_state(&mut state);
    }

    fn reset_state(&self, state: &mut VcpuInternalState) {
        state.guest.reset();
        if self.vm.vgic.is_initialized() {
            state.vgic.reset();
        }
    }

    pub(crate) fn is_on(&self) -> bool {
        self.power.lock().on
    }

    /// Have the vCPU start at `boot`. `false` if it is on already.
    pub(crate) fn power_on(&self, boot: Boot) -> bool {
        let mut power = self.power.lock();
        if power.on {
            return false;
        }
        *power = Power {
            on: true,
            boot: Some(boot),
        };
        drop(power);
        self.signal.notify();
        true
    }

    /// Keep the vCPU out of the guest, or have it continue where it was.
    pub(crate) fn set_on(&self, on: bool) {
        self.power.lock().on = on;
        self.signal.notify();
    }

    pub(crate) fn power_off(&self) {
        self.set_on(false);
    }

    /// Look at the power state before a guest entry. `false` if the vCPU is off.
    fn apply_power(&self, state: &mut VcpuInternalState) -> bool {
        let mut power = self.power.lock();
        let boot = if power.on { power.boot.take() } else { None };
        let on = power.on;
        drop(power);
        if let Some(boot) = boot {
            self.reset_state(state);
            // These indexes exist.
            let _ = state.guest.set_reg(reg::PC, boot.pc);
            let _ = state.guest.set_reg(reg::X0, boot.context);
        }
        on
    }

    /// A register of the GIC's CPU interface, by its (CRn, CRm, op2).
    pub(crate) fn gic_register(&self, register: (u32, u32, u32)) -> Option<u64> {
        self.state.lock().vgic.read_register(register)
    }

    pub(crate) fn set_gic_register(&self, register: (u32, u32, u32), value: u64) -> Option<()> {
        self.state.lock().vgic.write_register(register, value)
    }

    pub(crate) fn feature_register(&self, register: u32) -> Option<u64> {
        super::id_regs::read(register, self.vm.vgic.is_initialized())
    }

    /// Whether a VMM may write `value` to a feature register.
    pub(crate) fn accepts_feature_register(register: u32, value: u64) -> bool {
        super::id_regs::accepts(register, value)
    }

    pub(crate) fn mpidr(&self) -> u64 {
        super::vgic::mpidr(self.id)
    }

    /// Prepare this CPU to run the guest from now on.
    fn install(&self, task: &crate::task::Task, guest: &GuestVcpu) {
        enable_guest_timer_ppi_for_current_cpu();
        if !super::super::has_el2_monitor() {
            save_vhe_host_context();
        }
        self.vm.set_guest_root_pagetable(self.id);
        task.vcpu.lock().set_mode(guest.get_mode());
    }

    /// Set the guest's timer interrupt to what its registers say.
    fn update_virtual_timer(&self, guest: &mut GuestVcpu) -> bool {
        guest.sysregs.take_pending_into();
        guest.sysregs.cntvoff_el2 = self.vm.counter_offset.load(Ordering::Relaxed);

        let sysregs = &mut guest.sysregs;
        let enabled = (sysregs.cntv_ctl_el0 & TIMER_CTL_ENABLE) != 0;
        let masked = (sysregs.cntv_ctl_el0 & TIMER_CTL_IMASK) != 0;
        let expired = enabled && guest_virtual_count(sysregs) >= sysregs.cntv_cval_el0;
        if expired {
            sysregs.cntv_ctl_el0 |= TIMER_CTL_ISTATUS;
        } else {
            sysregs.cntv_ctl_el0 &= !TIMER_CTL_ISTATUS;
        }
        let line = expired && !masked;
        self.vm
            .vgic
            .set_own_line(self.gic_index, VIRTUAL_TIMER_PPI, line);
        line
    }

    /// Run the guest until its next exit.
    fn enter_guest(
        &self,
        state: &mut VcpuInternalState,
        trapframe: &mut Trapframe,
        arch: &crate::arch::Arch,
    ) {
        let timer_line = self.update_virtual_timer(&mut state.guest);
        // The hardware must not report what the guest has been told already.
        mask_guest_timer_line(timer_line);
        self.load_interrupts(&mut state.vgic);
        super::vgic::restore_guest_state(&state.vgic);

        // Ensure all the above setup is visible before guest entry. The final
        // HCR_EL2 switch and EL12 sysreg restore are performed in the naked
        // entry path immediately before eret. Keeping Rust execution under the
        // host HCR avoids trapping host sysreg and memory accesses.
        fence(Ordering::SeqCst);
        if super::super::has_el2_monitor() {
            super::nvhe::run(trapframe, &state.guest);
        } else {
            // SAFETY: the guest world switch restores host EL2 state before
            // returning.
            unsafe { arch_run_guest_loop(trapframe, &state.guest, arch) };
        }

        super::vgic::save_guest_state(&mut state.vgic);
        // Report completions before a WFI reaches userspace, otherwise the
        // device waiting on resample could never wake the guest again.
        self.store_interrupts(&mut state.vgic);
    }

    fn load_interrupts(&self, interface: &mut VgicCpu) {
        // This looks at the GIC, which is locked once it asks for generations.
        let route = self.event_routes();
        let vm = &*self.vm;
        vm.irq_events.with_deliveries(|generation| {
            vm.vgic.load(self.gic_index, interface, |interrupt| {
                generation(route(interrupt))
            });
        });
    }

    fn store_interrupts(&self, interface: &mut VgicCpu) {
        for (interrupt, generation) in self.vm.vgic.store(self.gic_index, interface) {
            if generation != 0 {
                let route = self.event_routes()(interrupt);
                self.vm.irq_events.complete(route, generation);
            }
        }
    }

    /// What `irq_events` calls the interrupts that this vCPU handles. Events are
    /// bound for vCPU 0, but the guest may have an SPI go to any.
    fn event_routes(&self) -> impl Fn(u32) -> IrqRoute + use<> {
        let vcpu = self.id;
        let shares_spis = self.vm.has_gic();
        move |interrupt| IrqRoute {
            vcpu: if interrupt >= 32 && shares_spis {
                0
            } else {
                vcpu
            },
            interrupt,
        }
    }

    /// Whether the vCPU has a reason to leave [`VcpuObject::wait_for_interrupt`].
    fn is_awake(&self) -> bool {
        if !self.is_on() {
            return false;
        }
        let mut state = self.state.lock();
        self.update_virtual_timer(&mut state.guest);
        self.vm.vgic.is_due(self.gic_index, &state.vgic)
    }

    fn guest_timer_timeout_ns(&self) -> Option<u64> {
        if !self.is_on() {
            return None;
        }
        let state = self.state.lock();
        let sysregs = &state.guest.sysregs;
        let enabled = (sysregs.cntv_ctl_el0 & TIMER_CTL_ENABLE) != 0;
        let masked = (sysregs.cntv_ctl_el0 & TIMER_CTL_IMASK) != 0;
        if !enabled || masked {
            return None;
        }

        let count = guest_virtual_count(sysregs);
        if count >= sysregs.cntv_cval_el0 {
            // Its interrupt is off at the GIC, or the vCPU would be awake.
            return None;
        }

        let freq = read_cntfrq_el0();
        if freq == 0 {
            return Some(1);
        }

        Some(cycles_to_timeout_ns(sysregs.cntv_cval_el0 - count, freq))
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

    fn as_arch(&self) -> Option<&Vcpu> {
        Some(self)
    }

    fn handle_firmware_call(&self) -> FirmwareCall {
        if self.vm.has_kernel_firmware() {
            super::psci::handle(self)
        } else {
            FirmwareCall::Forward
        }
    }

    fn inject_interrupt(&self, irq_type: InterruptType) {
        let vgic = &self.vm.vgic;
        match irq_type {
            InterruptType::Software => vgic.set_latch(self.gic_index, SOFTWARE_INTID, true),
            InterruptType::External => vgic.set_line(self.gic_index, EXTERNAL_INTID, true),
            // The timer's registers alone decide about its interrupt.
            InterruptType::Timer => self.signal.notify(),
        }
    }

    fn clear_interrupt(&self, irq_type: InterruptType) {
        let vgic = &self.vm.vgic;
        match irq_type {
            InterruptType::Software => vgic.set_latch(self.gic_index, SOFTWARE_INTID, false),
            InterruptType::External => vgic.set_line(self.gic_index, EXTERNAL_INTID, false),
            InterruptType::Timer => {}
        }
    }

    fn set_irq_line(&self, irq: u32, level: bool) {
        self.vm.vgic.set_line(self.gic_index, irq, level);
    }

    fn trigger_irq(&self, irq: u32) {
        self.vm.vgic.set_latch(self.gic_index, irq, true);
    }

    fn wait_for_interrupt(&self, trapframe: &mut Trapframe) {
        if self.is_awake() {
            return;
        }
        let Some(task) = mytask() else {
            return;
        };
        self.signal.waker.wait_with_timeout_precision_until(
            task.get_id(),
            trapframe,
            self.guest_timer_timeout_ns(),
            crate::timer::TimerPrecision::Exact,
            || self.is_awake(),
        );
    }

    fn get_reg(&self, index: usize) -> Result<u64, &'static str> {
        let offset = self.vm.counter_offset.load(Ordering::Relaxed);
        match index {
            reg::CNTVOFF_EL2 => Ok(offset),
            reg::CNTVCT_EL0 => Ok(read_cntpct_el0().wrapping_sub(offset)),
            _ => self.state.lock().guest.get_reg(index),
        }
    }

    fn set_reg(&self, index: usize, value: u64) -> Result<(), &'static str> {
        let offset = &self.vm.counter_offset;
        match index {
            reg::CNTVOFF_EL2 => offset.store(value, Ordering::Relaxed),
            reg::CNTVCT_EL0 => {
                offset.store(read_cntpct_el0().wrapping_sub(value), Ordering::Relaxed);
            }
            _ => return self.state.lock().guest.set_reg(index, value),
        }
        Ok(())
    }

    fn run(&self) -> Result<VmExit, &'static str> {
        let mut state = self.state.lock();
        let state = &mut *state;
        let arch = crate::arch::get_cpu();
        let task = mytask().ok_or("No current task")?;

        // From here on a change to the power state or an interrupt makes the
        // guest exit, unless it is seen below.
        self.signal.running.enter(arch.get_cpuid());
        if is_interrupted(&task) {
            self.signal.running.leave();
            return Ok(VmExit::HostInterrupt);
        }
        if !self.apply_power(state) {
            self.signal.running.leave();
            return Ok(VmExit::Wfi);
        }

        save_host_user_fpu(&task);
        self.install(&task, &state.guest);
        state.guest.restore_fpu();
        let mut trapframe = Trapframe::new();
        let exit = loop {
            self.enter_guest(state, &mut trapframe, arch);
            let exit =
                arch_guest_trap_handler(&mut trapframe, &self.vm, self.gic_index, &mut state.guest);
            state.guest.save(&trapframe);
            if let Some(exit) = exit {
                break exit;
            }
            if !self.apply_power(state) {
                break VmExit::Wfi;
            }
        };

        self.signal.running.leave();
        // Internal re-entry retains VTTBR while HCR disables stage-2 for host
        // Rust code. Retire it before releasing the IRQ lock and returning to a
        // caller that can schedule or run another VM.
        super::trap::clear_guest_mode();
        // The kernel is built without FP/SIMD, so the guest's registers stay
        // live until something else may run.
        state.guest.save_fpu();
        task.vcpu.lock().set_mode(Mode::User);
        restore_host_user_fpu(&task);
        Ok(exit)
    }
}

struct VmInternalState {
    vcpus: Vec<(VcpuId, Weak<Aarch64VcpuObject>)>,
    memory_slots: MemorySlotManager,
    vmid: u16,
    mmio_devices: Vec<VirtualMmioDeviceRef>,
}

pub type Vm = Aarch64VmObject;

pub struct Aarch64VmObject {
    id: VmId,
    owner_mm: VirtualMemoryManager,
    state: IrqSpinLock<VmInternalState>,
    vcpu_creation: crate::sync::Mutex<()>,
    irq_events: Arc<crate::hypervisor::irq::InterruptEvents>,
    /// What a native VMM leaves to the kernel.
    fast_path_flags: AtomicU32,
    vgic: Vgic,
    gic_map: GicMap,
    /// How far the guest's counter is behind the CPU's.
    counter_offset: AtomicU64,
    psci_version: AtomicU32,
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
            fast_path_flags: AtomicU32::new(0),
            vgic: Vgic::new(),
            gic_map: GicMap::new(),
            counter_offset: AtomicU64::new(read_cntpct_el0()),
            psci_version: AtomicU32::new(DEFAULT_PSCI_VERSION),
            hardware_vmid: AtomicU64::new(0),
            last_vcpu: [const { AtomicU32::new(VcpuId::MAX) }; MAX_NUM_CPUS],
            vcpu_creation: crate::sync::Mutex::new(()),
            state: IrqSpinLock::new(VmInternalState {
                vcpus: Vec::new(),
                memory_slots: MemorySlotManager::new(),
                vmid,
                mmio_devices: Vec::new(),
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

    /// Have the kernel emulate the guest's GICv3, with `irqs` interrupts. It
    /// answers at the addresses the VMM sets with [`Self::set_gic_base`].
    pub(crate) fn init_gic(&self, irqs: usize) -> Result<(), &'static str> {
        self.vgic.init(irqs)?;
        for vcpu in self.live_vcpus() {
            vcpu.state.lock().vgic.reset();
        }
        Ok(())
    }

    pub(crate) fn has_gic(&self) -> bool {
        self.vgic.is_initialized()
    }

    /// Where the guest finds the distributor and the first redistributor.
    pub(crate) fn gic_bases(&self) -> (Option<u64>, Option<u64>) {
        (self.gic_map.distributor(), self.gic_map.redistributors())
    }

    pub(crate) fn set_gic_distributor(&self, base: u64) {
        self.gic_map.set_distributor(base);
    }

    pub(crate) fn set_gic_redistributors(&self, base: u64) {
        self.gic_map.set_redistributors(base);
    }

    /// The registers of the GIC that `ipa` belongs to, and the offset in them.
    pub(super) fn gic_frame(&self, ipa: u64) -> Option<(Frame, u64)> {
        self.vgic.decode(&self.gic_map, ipa)
    }

    pub(super) fn vgic(&self) -> &Vgic {
        &self.vgic
    }

    /// Read a 32-bit register of the distributor or, with a `vcpu`, of its
    /// redistributor, to save it.
    pub(crate) fn gic_register(&self, vcpu: Option<&Vcpu>, offset: u64) -> u32 {
        let frame = Self::frame_of(vcpu);
        self.vgic.read(Accessor::Vmm, frame, offset, 4) as u32
    }

    /// Restore a register that [`Self::gic_register`] has read.
    pub(crate) fn set_gic_register(&self, vcpu: Option<&Vcpu>, offset: u64, value: u32) {
        let frame = Self::frame_of(vcpu);
        self.vgic
            .write(Accessor::Vmm, frame, offset, 4, value.into());
    }

    fn frame_of(vcpu: Option<&Vcpu>) -> Frame {
        vcpu.map_or(Frame::Distributor, |vcpu| {
            Frame::Redistributor(vcpu.gic_index)
        })
    }

    /// The lines of the 32 interrupts from `first` on.
    pub(crate) fn gic_lines(&self, vcpu: &Vcpu, first: usize) -> u32 {
        self.vgic.read_lines(vcpu.gic_index, first)
    }

    pub(crate) fn set_gic_lines(&self, vcpu: &Vcpu, first: usize, lines: u32) {
        self.vgic.write_lines(vcpu.gic_index, first, lines);
    }

    pub(super) fn has_kernel_firmware(&self) -> bool {
        self.fast_path_flags.load(Ordering::Relaxed) & FAST_PATH_FIRMWARE != 0
    }

    /// Set the line of an interrupt, for the vCPU `vcpu` if each has its own.
    pub(crate) fn set_irq_line(&self, vcpu: VcpuId, irq: u32, level: bool) -> bool {
        self.raise(vcpu, irq, |cpu| self.vgic.set_line(cpu, irq, level))
    }

    /// Make an interrupt pending once.
    pub(crate) fn trigger_irq(&self, vcpu: VcpuId, irq: u32) -> bool {
        self.raise(vcpu, irq, |cpu| self.vgic.set_latch(cpu, irq, true))
    }

    /// `false` if there is no such interrupt or vCPU.
    fn raise(&self, vcpu: VcpuId, irq: u32, change: impl FnOnce(usize)) -> bool {
        let shared = irq >= 32 && self.has_gic();
        let cpu = self.vgic.state.lock().cpu_by_id(vcpu);
        let known = self.vgic.has_irq(irq) && (cpu.is_some() || shared);
        if known {
            change(cpu.unwrap_or(0));
        }
        known
    }

    pub(crate) fn psci_version(&self) -> u32 {
        self.psci_version.load(Ordering::Relaxed)
    }

    pub(crate) fn set_psci_version(&self, version: u32) {
        self.psci_version.store(version, Ordering::Relaxed);
    }

    fn live_vcpus(&self) -> Vec<Arc<Vcpu>> {
        let state = self.state.lock();
        let vcpus = state.vcpus.iter();
        vcpus.filter_map(|(_, vcpu)| vcpu.upgrade()).collect()
    }

    pub(crate) fn find_vcpu(&self, vcpu_id: VcpuId) -> Option<Arc<Vcpu>> {
        let state = self.state.lock();
        let (_, vcpu) = state.vcpus.iter().find(|(id, _)| *id == vcpu_id)?;
        vcpu.upgrade()
    }

    /// The vCPU with these affinity fields, as in `MPIDR_EL1`.
    pub(crate) fn vcpu_by_affinity(&self, fields: u64) -> Option<Arc<Vcpu>> {
        let mut vcpus = self.live_vcpus().into_iter();
        vcpus.find(|vcpu| u64::from(affinity(vcpu.id)) == fields)
    }

    /// Whether a vCPU is on among those whose affinity is `fields` under
    /// `mask`. `None` if there are none.
    pub(crate) fn is_any_on(&self, fields: u64, mask: u64) -> Option<bool> {
        self.live_vcpus()
            .iter()
            .filter(|vcpu| u64::from(affinity(vcpu.id)) & mask == fields)
            .map(|vcpu| vcpu.is_on())
            .reduce(|any, on| any || on)
    }

    pub(crate) fn power_off_all(&self) {
        self.live_vcpus().iter().for_each(|vcpu| vcpu.power_off());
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
        let alive = |vcpu: &&(VcpuId, Weak<Vcpu>)| vcpu.1.strong_count() != 0;
        state.vcpus.iter().filter(alive).count()
    }

    pub fn get_vcpu(&self, vcpu_id: VcpuId) -> Option<Arc<dyn VcpuObject>> {
        self.find_vcpu(vcpu_id).map(|vcpu| vcpu as _)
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

use scarlet_abi::hypervisor::*;

/// The interrupts of a GIC for a native VMM, enough for 224 devices.
const NATIVE_GIC_IRQS: usize = 256;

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
        // Serialize creations: a vCPU takes the place of a former one with the
        // same ID in the GIC.
        let _creation = self.vcpu_creation.lock();
        {
            let mut state = self.state.lock();
            state.vcpus.retain(|(_, vcpu)| vcpu.strong_count() != 0);
            if state.vcpus.iter().any(|(id, _)| *id == vcpu_id) {
                return Err("vCPU ID already exists");
            }
        }
        let vcpu = Aarch64VcpuObject::new(vcpu_id, self)?;
        let mut state = self.state.lock();
        let is_first = state.vcpus.is_empty();
        state.vcpus.push((vcpu_id, Arc::downgrade(&vcpu)));
        drop(state);
        if self.has_kernel_firmware() && !is_first {
            vcpu.set_on(false);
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
            VM_CREATE_IRQ_EVENT | VM_REMOVE_IRQ_EVENT => {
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
            VM_SET_FAST_PATH => {
                self.fast_path_flags.store(arg as u32, Ordering::Relaxed);
                Ok(0)
            }
            VM_GET_TIMER_FREQUENCY => {
                i32::try_from(read_cntfrq_el0()).map_err(|_| "Timer frequency out of range")
            }
            VM_SET_IRQ_LINE => {
                // SAFETY: the record consists of integers.
                let line: VmIrqLine = unsafe { read_record(arg) }?;
                if line.reserved != 0
                    || !self.set_irq_line(line.vcpu, line.interrupt, line.level != 0)
                {
                    return Err("No such interrupt");
                }
                Ok(0)
            }
            VM_CREATE_INTERRUPT_CONTROLLER => {
                // SAFETY: the record consists of integers.
                let gic: VmInterruptController = unsafe { read_record(arg) }?;
                const DISTRIBUTOR_ALIGNMENT: u64 = 0x1_0000;
                if (gic.distributor | gic.redistributors) % DISTRIBUTOR_ALIGNMENT != 0 {
                    return Err("Misaligned interrupt controller");
                }
                self.init_gic(NATIVE_GIC_IRQS)?;
                self.set_gic_distributor(gic.distributor);
                self.set_gic_redistributors(gic.redistributors);
                Ok(0)
            }
            _ => Err("Unsupported VM control command"),
        }
    }

    fn supported_control_commands(&self) -> Vec<(u32, &'static str)> {
        alloc::vec![
            (VM_CREATE_IRQ_EVENT, "Create virtual interrupt event"),
            (VM_REMOVE_IRQ_EVENT, "Disconnect virtual interrupt event"),
            (vm_ctl::SET_MEMORY_REGION, "Set memory region"),
            (vm_ctl::GET_VCPU_COUNT, "Get vCPU count"),
            (VM_SET_FAST_PATH, "Set fast path flags"),
            (VM_SET_IRQ_LINE, "Set an interrupt line"),
            (VM_GET_TIMER_FREQUENCY, "Get the guest timer frequency"),
            (
                VM_CREATE_INTERRUPT_CONTROLLER,
                "Create an interrupt controller"
            ),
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
