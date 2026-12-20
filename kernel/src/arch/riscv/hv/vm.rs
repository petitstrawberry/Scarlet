extern crate alloc;

use crate::sync::IrqSpinLock;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use super::csr;
use super::guest_vcpu::GuestVcpu;
use super::mmu::{
    TranslationOwner, alloc_vmid, free_stage2, get_stage2_root, init_stage2,
    load_guest_root_stage2, map_stage2_page_at_level, unmap_stage2_range, verify_hgatp_stage2,
};
use super::reg_index::reg;
use super::switch::arch_run_guest_loop;
use super::trap::arch_guest_trap_handler;
use crate::arch::{Arch, Trapframe, get_kernel_trapvector_paddr, set_next_mode, set_trapvector};
use crate::hypervisor::memory::{MemorySlot, MemorySlotFlags, MemorySlotManager};
use crate::hypervisor::types::{InterruptType, VmExit};
use crate::hypervisor::vcpu::{RunningCpu, VcpuId, VcpuObject};
use crate::hypervisor::vm::{ScarletVmMemoryRegion, VmId, VmObject, vm_ctl};
use crate::object::capability::ControlOps;
use crate::sync::Waker;
use crate::task::mytask;
use crate::vm::get_guest_trapvector_trampoline;
use crate::vm::manager::{MappingBusy, UserPage, VirtualMemoryManager};
use crate::vm::observer::HostMappingObserver;

const VSSIP: u64 = 1 << 2;
const VSTIP: u64 = 1 << 6;
const VSEIP: u64 = 1 << 10;

/// The virtual interrupts pending for a vCPU, in the bit positions of `hvip`.
///
/// `hvip` belongs to a hart, so a vCPU keeps its interrupts here and loads them
/// for each guest entry. The upper half marks the bits that changed since the
/// last entry. Keeping both halves in one word lets a change of the guest and
/// one of the host, which may come from another hart, be ordered.
struct VirtualInterrupts(AtomicU64);

impl VirtualInterrupts {
    const BITS: u64 = VSSIP | VSTIP | VSEIP;
    const CHANGED_SHIFT: u32 = 32;

    const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    const fn bit(irq_type: InterruptType) -> u64 {
        match irq_type {
            InterruptType::Software => VSSIP,
            InterruptType::Timer => VSTIP,
            InterruptType::External => VSEIP,
        }
    }

    fn update(&self, bits: u64, pending: bool) {
        let _ = self
            .0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
                let word = if pending { word | bits } else { word & !bits };
                Some(word | bits << Self::CHANGED_SHIFT)
            });
    }

    fn raise(&self, irq_type: InterruptType) {
        self.update(Self::bit(irq_type), true);
    }

    fn clear(&self, irq_type: InterruptType) {
        self.update(Self::bit(irq_type), false);
    }

    fn pending(&self) -> u64 {
        self.0.load(Ordering::Acquire) & Self::BITS
    }

    /// The `hvip` value for a guest entry.
    fn enter(&self) -> u64 {
        self.0.fetch_and(Self::BITS, Ordering::AcqRel) & Self::BITS
    }

    /// Takes over what the guest did to `hvip`, given the value it entered with
    /// and the one it left. Only VSSIP is writable for a guest, through
    /// `sip.SSIP`. A change the host made meanwhile came later and wins.
    fn exit(&self, entered: u64, left: u64) {
        if (entered ^ left) & VSSIP == 0 {
            return;
        }
        let _ = self
            .0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
                (word & VSSIP << Self::CHANGED_SHIFT == 0)
                    .then_some((word & !VSSIP) | (left & VSSIP))
            });
    }

    /// The interrupts as the guest reads them in `sip`, one bit lower.
    fn sip(&self) -> u64 {
        self.pending() >> 1
    }

    fn set_sip(&self, sip: u64) {
        let pending = sip << 1 & Self::BITS;
        self.0.store(
            pending | Self::BITS << Self::CHANGED_SHIFT,
            Ordering::Release,
        );
    }
}

pub struct Riscv64VcpuObject {
    id: VcpuId,
    /// Keeps the VM alive as long as the vCPU; the VM refers back weakly.
    vm: Arc<Riscv64VmObject>,
    state: IrqSpinLock<VcpuInternalState>,
    irqs: VirtualInterrupts,
    wfi_waker: Waker,
    running_cpu: RunningCpu,
}

/// Saves the FP and vector registers of the VMM thread before a guest's are
/// loaded.
fn save_host_user_fp(_task: &crate::task::Task, _cpu_id: usize) {
    #[cfg(feature = "user-fpu")]
    crate::arch::fpu::kernel_switch_out_user_fpu(&mut _task.vcpu.lock());
    #[cfg(feature = "user-vector")]
    crate::arch::fpu::kernel_switch_out_user_vector(
        _cpu_id,
        _task.get_id(),
        &mut _task.vcpu.lock(),
    );
}

/// Restores the FP registers of the VMM thread. Its vector registers, and the
/// FP registers of a thread that never used them, are loaded when it returns to
/// user mode or first uses them; both units are off until then.
fn restore_host_user_fp(_task: &crate::task::Task) {
    #[cfg(feature = "user-fpu")]
    crate::arch::fpu::kernel_switch_in_user_fpu(&mut _task.vcpu.lock());
}

struct VcpuInternalState {
    guest: GuestVcpu,
    translations: TranslationOwner,
}

impl Riscv64VcpuObject {
    pub fn new(id: VcpuId, vm: &Arc<Riscv64VmObject>) -> Arc<Self> {
        Arc::new(Self {
            id,
            vm: Arc::clone(vm),
            state: IrqSpinLock::new(VcpuInternalState {
                guest: GuestVcpu::new(vm.id(), id),
                translations: TranslationOwner::new(),
            }),
            irqs: VirtualInterrupts::new(),
            wfi_waker: Waker::new_interruptible("riscv64-vcpu-wfi"),
            running_cpu: RunningCpu::new(),
        })
    }

    pub fn vm_id(&self) -> VmId {
        self.vm.id()
    }

    fn setup_for_guest(&self, task: &crate::task::Task, vcpu: &mut GuestVcpu) {
        let mode = vcpu.get_mode();
        set_next_mode(mode);

        let guest_tv = get_guest_trapvector_trampoline();
        set_trapvector(guest_tv);
        task.vcpu.lock().set_mode(mode);
    }

    /// Raises the timer interrupt if the guest's timer has expired.
    fn poll_timer(&self, guest: &mut GuestVcpu) -> bool {
        let expired = super::trap::take_expired_sbi_timer(guest);
        if expired {
            self.irqs.raise(InterruptType::Timer);
        }
        expired
    }

    /// Runs the guest until its next exit, with its pending interrupts in this
    /// hart's `hvip`, and saves its state.
    fn enter_guest(
        &self,
        task: &crate::task::Task,
        guest: &mut GuestVcpu,
        guest_tf: &mut Trapframe,
        arch: &Arch,
    ) {
        self.poll_timer(guest);
        let hvip = self.irqs.enter();
        csr::write_hvip(hvip);
        self.setup_for_guest(task, guest);
        // SAFETY: arch_run_guest_loop switches to guest mode and back;
        // it restores host state before returning. guest_tf is a stack-
        // allocated Trapframe that survives the guest entry/exit cycle.
        unsafe { arch_run_guest_loop(guest_tf, guest, arch) };
        self.irqs.exit(hvip, csr::read_hvip());
        guest.save(guest_tf);
    }

    /// Whether an interrupt is pending that completes the guest's WFI.
    fn has_pending_wfi_interrupt(&self) -> bool {
        let mut state = self.state.lock();
        self.poll_timer(&mut state.guest);
        self.irqs.sip() & state.guest.sie() != 0
    }

    /// Have the vCPU notice an interrupt that was just recorded, whether it
    /// sleeps in WFI or runs.
    fn notify_interrupt(&self) {
        self.wfi_waker.wake_all();
        self.running_cpu.kick();
    }

    /// Puts the hart back into the state in which the current task is inside a
    /// system call that returns to user mode.
    fn prepare_normal_task(&self, task: &crate::task::Task) {
        csr::write_hgatp(0);
        // A pending interrupt that the guest enabled would end every WFI of the
        // host on this hart.
        csr::write_hvip(0);
        let mut task_vcpu = task.vcpu.lock();
        task_vcpu.set_mode(crate::arch::Mode::User);
        set_next_mode(task_vcpu.get_mode());
        // The task may sleep before it returns, and the hart then takes
        // interrupts in the kernel. Returning installs the vector for user mode.
        set_trapvector(get_kernel_trapvector_paddr());
    }
}

impl Drop for Riscv64VcpuObject {
    fn drop(&mut self) {
        #[cfg(feature = "abi-linux")]
        crate::abi::linux::device::kvm::free_vcpu_run_page(self);
    }
}

impl VcpuObject for Riscv64VcpuObject {
    fn id(&self) -> VcpuId {
        self.id
    }

    fn inject_interrupt(&self, irq_type: InterruptType) {
        self.irqs.raise(irq_type);
        self.notify_interrupt();
    }

    fn clear_interrupt(&self, irq_type: InterruptType) {
        self.irqs.clear(irq_type);
    }

    fn trigger_irq(&self, _irq: u32) {
        self.inject_interrupt(InterruptType::External);
    }

    fn wait_for_interrupt(&self, trapframe: &mut Trapframe) {
        if self.has_pending_wfi_interrupt() {
            return;
        }

        let timeout_ns = {
            let state = self.state.lock();
            super::trap::sbi_timer_timeout_ns(&state.guest)
        };
        if matches!(timeout_ns, Some(0)) {
            self.poll_timer(&mut self.state.lock().guest);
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

        self.poll_timer(&mut self.state.lock().guest);
    }

    fn get_reg(&self, index: usize) -> Result<u64, &'static str> {
        if index == reg::SIP {
            return Ok(self.irqs.sip());
        }
        self.state.lock().guest.get_reg(index)
    }

    fn set_reg(&self, index: usize, value: u64) -> Result<(), &'static str> {
        if index == reg::SIP {
            self.irqs.set_sip(value);
            return Ok(());
        }
        self.state.lock().guest.set_reg(index, value)
    }

    fn set_virtual_timer_next_event(&self, next_event: u64) -> Result<(), &'static str> {
        let expired = {
            let mut state = self.state.lock();
            state.guest.set_sbi_timer_next_event(next_event);
            self.irqs.clear(InterruptType::Timer);
            self.poll_timer(&mut state.guest)
        };
        if expired {
            self.notify_interrupt();
        }
        Ok(())
    }

    fn run(&self) -> Result<VmExit, &'static str> {
        let vm = &self.vm;
        let mut vcpu = self.state.lock();

        let arch = crate::arch::get_cpu();
        let task = mytask().ok_or("No current task")?;

        let mut guest_tf = Trapframe::new();

        save_host_user_fp(&task, arch.get_cpuid());
        vcpu.guest.load_fp();
        self.running_cpu.enter(arch.get_cpuid());
        // Stays loaded across exits that are handled here: no other guest runs
        // on this hart before run() returns.
        vm.load_stage2(&mut vcpu.translations, arch.get_cpuid());
        loop {
            self.enter_guest(&task, &mut vcpu.guest, &mut guest_tf, arch);
            let exit = arch_guest_trap_handler(&mut guest_tf, vm);
            vcpu.guest.save_trapframe(&guest_tf);
            if let Some(exit) = exit {
                self.running_cpu.leave();
                vcpu.guest.save_fp();
                restore_host_user_fp(&task);
                self.prepare_normal_task(&task);
                return Ok(exit);
            }
        }
    }
}

struct VmInternalState {
    vcpus: Vec<(VcpuId, Weak<dyn VcpuObject>)>,
    memory_slots: MemorySlotManager,
    vmid: u16,
    fast_path_flags: u32,
}

pub type Vm = Riscv64VmObject;

pub struct Riscv64VmObject {
    id: VmId,
    /// Owner address space captured from the creating task. Immutable after
    /// construction — stored outside the mutex so `owner_mm()` can return
    /// a reference without locking.
    owner_mm: VirtualMemoryManager,
    state: IrqSpinLock<VmInternalState>,
    irq_events: Arc<crate::hypervisor::irq::InterruptEvents>,
}

// No hart runs this VM: a vCPU holds it, and run() retires hgatp before it
// returns. What TLBs still hold for the VM belongs to its vCPUs, and a hart
// discards it before another vCPU enters.
impl Drop for Riscv64VmObject {
    fn drop(&mut self) {
        #[cfg(feature = "abi-linux")]
        crate::abi::linux::device::kvm::free_vm_state(self);
        let vmid = self.state.lock().vmid;
        free_stage2(vmid);
    }
}

impl Riscv64VmObject {
    pub fn new(id: VmId, owner_mm: VirtualMemoryManager) -> Result<Self, &'static str> {
        let vmid = alloc_vmid();
        init_stage2(vmid)?;

        Ok(Self {
            id,
            owner_mm,
            irq_events: crate::hypervisor::irq::InterruptEvents::new(),
            state: IrqSpinLock::new(VmInternalState {
                vcpus: Vec::new(),
                memory_slots: MemorySlotManager::new(),
                vmid,
                fast_path_flags: 0,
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

    fn load_stage2(&self, owner: &mut TranslationOwner, hart: usize) {
        let state = self.state.lock();
        if let Some(root) = get_stage2_root(state.vmid) {
            // SAFETY: same as map_stage2_page — root is a valid stage2 page table pointer.
            let root = unsafe { &*root };
            load_guest_root_stage2(root, state.vmid, owner, hart);
        }
    }

    pub fn verify_guest_root_pagetable(&self) {
        let state = self.state.lock();
        if let Some(root) = get_stage2_root(state.vmid) {
            // SAFETY: same as map_stage2_page — root is a valid stage2 page table pointer.
            let root = unsafe { &*root };
            verify_hgatp_stage2(root, state.vmid);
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
impl HostMappingObserver for Riscv64VmObject {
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

impl VmObject for Riscv64VmObject {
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
        let vcpu: Arc<dyn VcpuObject> = Riscv64VcpuObject::new(vcpu_id, self);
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

impl ControlOps for Riscv64VmObject {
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

impl ControlOps for Riscv64VcpuObject {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn test_virtual_interrupts_do_not_depend_on_the_hart() {
        let irqs = VirtualInterrupts::new();
        irqs.raise(InterruptType::External);
        irqs.raise(InterruptType::Timer);
        for _ in 0..2 {
            let hvip = irqs.enter();
            assert_eq!(hvip, VSEIP | VSTIP);
            irqs.exit(hvip, hvip);
        }
        irqs.clear(InterruptType::Timer);
        assert_eq!(irqs.enter(), VSEIP);
    }

    #[test_case]
    fn test_virtual_interrupts_take_over_guest_software_interrupt() {
        let irqs = VirtualInterrupts::new();
        let hvip = irqs.enter();
        irqs.exit(hvip, VSSIP);
        assert_eq!(irqs.enter(), VSSIP);
        irqs.exit(VSSIP, 0);
        assert_eq!(irqs.enter(), 0);
    }

    #[test_case]
    fn test_virtual_interrupt_raised_after_entry_survives_guest_clear() {
        let irqs = VirtualInterrupts::new();
        irqs.raise(InterruptType::Software);
        let hvip = irqs.enter();
        irqs.raise(InterruptType::Software);
        irqs.exit(hvip, 0);
        assert_eq!(irqs.enter(), VSSIP);
    }

    #[test_case]
    fn test_kernel_timer_raises_and_clears_the_timer_interrupt() {
        let vm = Riscv64VmObject::new(1, VirtualMemoryManager::new()).unwrap();
        let vcpu = Riscv64VcpuObject::new(0, &Arc::new(vm));
        assert_eq!(vcpu.get_reg(reg::SIP), Ok(0));
        vcpu.set_virtual_timer_next_event(0).unwrap();
        assert_eq!(vcpu.get_reg(reg::SIP), Ok(1 << 5));
        vcpu.set_virtual_timer_next_event(u64::MAX).unwrap();
        assert_eq!(vcpu.get_reg(reg::SIP), Ok(0));
    }

    #[test_case]
    fn test_virtual_interrupts_as_guest_sip() {
        let irqs = VirtualInterrupts::new();
        irqs.raise(InterruptType::External);
        assert_eq!(irqs.sip(), 1 << 9);
        irqs.set_sip(1 << 5 | 1 << 3);
        assert_eq!(irqs.sip(), 1 << 5);
        assert_eq!(irqs.enter(), VSTIP);
    }
}
