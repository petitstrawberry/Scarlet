extern crate alloc;

use crate::sync::IrqSpinLock;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::cell::Cell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::csr;
use super::guest_vcpu::GuestVcpu;
use super::mmu::{
    OWN_TABLE, TranslationOwner, alloc_vmid, fence_all_harts, fence_i, free_stage2,
    get_stage2_root, init_stage2, look_up_stage2, map_stage2_page_at_level, unmap_stage2_range,
    verify_hgatp_stage2,
};
use super::nacl_client;
use super::nested::{self, HartConfig};
use super::reg_index::reg;
use super::shadow::{self, Access, NestedPage, Shadows, Translation};
use super::switch::run_guest;
use super::trap::arch_guest_trap_handler;
use crate::arch::{
    Arch, Mode, Trapframe, get_kernel_trapvector_paddr, set_next_mode, set_trapvector,
};
use crate::hypervisor::memory::{MemorySlot, MemorySlotFlags, MemorySlotManager};
use crate::hypervisor::types::{FirmwareCall, InterruptType, VmExit};
use crate::hypervisor::vcpu::{RunningCpu, VcpuId, VcpuObject, is_interrupted};
use crate::hypervisor::vm::{ScarletVmMemoryRegion, VmId, VmObject, read_record, vm_ctl};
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

/// Where a hart starts.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Boot {
    pub pc: u64,
    /// The value of a1.
    pub opaque: u64,
}

/// Whether a hart may enter the guest. Others change this while it runs, which
/// it notices before its next entry.
struct Power {
    on: bool,
    /// Where to start at the next entry.
    boot: Option<Boot>,
}

pub struct Riscv64VcpuObject {
    id: VcpuId,
    /// Keeps the VM alive as long as the vCPU; the VM refers back weakly.
    vm: Arc<Riscv64VmObject>,
    state: IrqSpinLock<VcpuInternalState>,
    irqs: VirtualInterrupts,
    wfi_waker: Waker,
    running_cpu: RunningCpu,
    power: IrqSpinLock<Power>,
    /// Another hart asks for FENCE.I and SFENCE.VMA before the next entry.
    fence: AtomicBool,
}

/// Have harts see what the caller stored to their instruction memory and page
/// tables. The caller must not be in a guest or hold a vCPU's state.
pub(super) fn fence_harts(harts: &[Arc<Riscv64VcpuObject>]) {
    for hart in harts {
        hart.fence.store(true, Ordering::SeqCst);
        hart.running_cpu.kick();
    }
    // One that is not in the guest cannot use an old translation before its next
    // entry, which takes the request.
    for hart in harts {
        while hart.fence.load(Ordering::Acquire) && hart.running_cpu.is_running() {
            core::hint::spin_loop();
        }
    }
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
    /// What the hart has, while the vCPU runs.
    config: Option<HartConfig>,
}

impl Riscv64VcpuObject {
    pub fn new(id: VcpuId, vm: &Arc<Riscv64VmObject>) -> Arc<Self> {
        Arc::new(Self {
            id,
            vm: Arc::clone(vm),
            state: IrqSpinLock::new(VcpuInternalState {
                guest: GuestVcpu::new(vm.id(), id),
                translations: TranslationOwner::new(),
                config: None,
            }),
            irqs: VirtualInterrupts::new(),
            wfi_waker: Waker::new_interruptible("riscv64-vcpu-wfi"),
            running_cpu: RunningCpu::new(),
            power: IrqSpinLock::new(Power {
                on: true,
                boot: None,
            }),
            fence: AtomicBool::new(false),
        })
    }

    pub(crate) fn vm(&self) -> &Arc<Riscv64VmObject> {
        &self.vm
    }

    pub(crate) fn is_on(&self) -> bool {
        self.power.lock().on
    }

    /// Start the hart. `false` if it runs already.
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
        self.notify_interrupt();
        true
    }

    /// Let the hart continue where it is, or keep it out of the guest.
    pub(crate) fn set_on(&self, on: bool) {
        self.power.lock().on = on;
        self.notify_interrupt();
    }

    /// Look at the power state before a guest entry. `false` if the hart is off.
    fn apply_power(&self, guest: &mut GuestVcpu) -> bool {
        let mut power = self.power.lock();
        let on = power.on;
        let boot = if on { power.boot.take() } else { None };
        drop(power);
        if let Some(Boot { pc, opaque }) = boot {
            guest.reset();
            self.vm.fence_own_shadows(self.id, None, None);
            guest.set_pc(pc);
            guest.set_gpr(reg::A0, self.id.into());
            guest.set_gpr(reg::A1, opaque);
            self.irqs.clear(InterruptType::Software);
            self.irqs.clear(InterruptType::Timer);
        }
        on
    }

    /// Whether the guest is in supervisor mode, as opposed to user mode.
    pub(crate) fn is_supervisor(&self) -> bool {
        self.state.lock().guest.get_mode() == Mode::GuestKernel
    }

    pub(crate) fn set_supervisor(&self, supervisor: bool) {
        self.state.lock().guest.set_mode(if supervisor {
            Mode::GuestKernel
        } else {
            Mode::GuestUser
        });
    }

    /// The guest's time, and when its timer expires, if it does.
    pub(crate) fn time(&self) -> (u64, Option<u64>) {
        let next = self.state.lock().guest.sbi_timer_next_event();
        let now = super::trap::guest_time_now(self.vm.time_delta());
        (now, (next != u64::MAX).then_some(next))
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
        let expired = super::trap::take_expired_sbi_timer(guest, self.vm.time_delta());
        if expired {
            self.irqs.raise(InterruptType::Timer);
        }
        expired
    }

    /// Runs the guest until its next exit, with its pending interrupts in this
    /// hart's `hvip`, and saves its state. `Err` is the exit to make instead.
    fn enter_guest(
        &self,
        task: &crate::task::Task,
        state: &mut VcpuInternalState,
        guest_tf: &mut Trapframe,
        arch: &Arch,
    ) -> Result<(), VmExit> {
        let VcpuInternalState {
            guest,
            translations,
            config,
        } = state;
        self.poll_timer(guest);
        nested::deliver_interrupt(&self.vm, guest, self.irqs.sip());
        let hgatp = guest.nested.active_hgatp();
        self.vm.load_translations(self.id, hgatp, translations)?;
        if self.fence.swap(false, Ordering::AcqRel) {
            fence_i();
            translations.discard_guest_translations();
        }
        let is_virt = guest.nested.virt;
        let hvip = guest
            .nested
            .hvip_for_entry(if is_virt { 0 } else { self.irqs.enter() });
        csr::write_hvip(hvip);
        let new_config = guest.nested.hart_config(self.vm.time_delta());
        new_config.load(config.replace(new_config));
        self.setup_for_guest(task, guest);
        guest.swap_shared_csrs();
        let disabled_units = guest.nested.disabled_units();
        let disabled_units = csr::clear_sstatus(disabled_units) & disabled_units;
        // SAFETY: run_guest switches to guest mode and back;
        // it restores host state before returning. guest_tf is a stack-
        // allocated Trapframe that survives the guest entry/exit cycle.
        unsafe { run_guest(guest_tf, guest, arch) };
        csr::set_sstatus(disabled_units);
        guest.swap_shared_csrs();
        let left = csr::read_hvip();
        if is_virt {
            guest.nested.save_guest_hvip(left);
        } else {
            self.irqs.exit(hvip, left);
            guest.nested.save_own_hvip(left);
        }
        guest.save(guest_tf);
        Ok(())
    }

    /// Whether the guest can be a hypervisor.
    pub(crate) fn has_hypervisor_extension(&self) -> bool {
        self.state.lock().guest.nested.enabled
    }

    /// Let the guest be a hypervisor or not. The VMM decides it before the guest
    /// runs.
    pub(crate) fn set_hypervisor_extension(&self, enabled: bool) {
        self.state.lock().guest.set_hypervisor_extension(enabled);
    }

    /// Whether the hart has a reason to leave
    /// [`VcpuObject::wait_for_interrupt`].
    fn is_awake(&self) -> bool {
        self.power.lock().on && self.has_pending_wfi_interrupt()
    }

    /// Whether an interrupt is pending that completes the guest's WFI. A start
    /// does as well.
    fn has_pending_wfi_interrupt(&self) -> bool {
        if self.power.lock().boot.is_some() {
            return true;
        }
        let mut state = self.state.lock();
        self.poll_timer(&mut state.guest);
        state.guest.is_woken_by(self.irqs.sip())
    }

    /// Have the vCPU notice an interrupt that was just recorded, whether it
    /// sleeps in WFI or runs.
    fn notify_interrupt(&self) {
        self.wfi_waker.wake_all();
        self.running_cpu.kick();
    }

    /// Puts the hart back into the state in which the current task is inside a
    /// system call that returns to user mode.
    fn prepare_normal_task(&self, task: &crate::task::Task, state: &mut VcpuInternalState) {
        csr::write_hgatp(0);
        // Other guests expect what every guest has at first.
        HartConfig::plain(self.vm.time_delta()).load(state.config.take());
        // A pending interrupt that the guest enabled would end every WFI of the
        // host on this hart.
        csr::write_hvip(0);
        nacl_client::sync_interrupts();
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
        self.vm.state.lock().shadows.forget(self.id);
    }
}

impl VcpuObject for Riscv64VcpuObject {
    fn id(&self) -> VcpuId {
        self.id
    }

    fn as_arch(&self) -> Option<&Self> {
        Some(self)
    }

    fn handle_firmware_call(&self) -> FirmwareCall {
        if self.vm.has_kernel_firmware() {
            // Only the consoles are left to the VMM.
            super::sbi::handle(self, |extension| extension != super::sbi::extension::SUSP)
        } else {
            FirmwareCall::Forward
        }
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
        if self.is_awake() {
            return;
        }
        let Some(task) = mytask() else {
            return;
        };
        // A hart that is off has no timer either.
        let timeout_ns = self.is_on().then(|| {
            super::trap::sbi_timer_timeout_ns(&self.state.lock().guest, self.vm.time_delta())
        });
        self.wfi_waker.wait_with_timeout_precision_until(
            task.get_id(),
            trapframe,
            timeout_ns.flatten(),
            crate::timer::TimerPrecision::Exact,
            || self.is_awake(),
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

        self.running_cpu.enter(arch.get_cpuid());
        if is_interrupted(&task) {
            self.running_cpu.leave();
            return Ok(VmExit::HostInterrupt);
        }
        if !self.apply_power(&mut vcpu.guest) {
            self.running_cpu.leave();
            return Ok(VmExit::Wfi);
        }

        let mut guest_tf = Trapframe::new();

        save_host_user_fp(&task, arch.get_cpuid());
        vcpu.guest.load_fp();
        // What this loads stays loaded across exits that are handled here: no
        // other guest runs on this hart before run() returns.
        vcpu.translations.enter(arch.get_cpuid());
        loop {
            let exit = match self.enter_guest(&task, &mut vcpu, &mut guest_tf, arch) {
                Ok(()) => {
                    let VcpuInternalState {
                        guest,
                        translations,
                        ..
                    } = &mut *vcpu;
                    let exit = arch_guest_trap_handler(&mut guest_tf, vm, guest, translations);
                    guest.save_trapframe(&guest_tf);
                    exit
                }
                Err(exit) => Some(exit),
            };
            if let Some(exit) = exit {
                self.running_cpu.leave();
                vcpu.guest.save_fp();
                restore_host_user_fp(&task);
                self.prepare_normal_task(&task, &mut vcpu);
                return Ok(exit);
            }
        }
    }
}

struct VmInternalState {
    vcpus: Vec<(VcpuId, Weak<Riscv64VcpuObject>)>,
    memory_slots: MemorySlotManager,
    vmid: u16,
    /// The tables for guests of the guest.
    shadows: Shadows,
}

/// Returns what reads an entry of the guest's tables at an address that the guest
/// has in its own table, `root`. The VM's lock must be held while it is in use.
fn guest_entry_reader(
    root: &super::mmu::Stage2PageTable,
) -> impl Fn(u64) -> Option<u64> + Clone + '_ {
    // Entries that are read one after the other are mostly in one page.
    let last = Cell::new(None);
    move |gpa| {
        let page = match last.get() {
            Some((of, page)) if of == gpa >> 12 => page,
            _ => {
                let (page, _) = look_up_stage2(root, gpa)?;
                last.set(Some((gpa >> 12, page)));
                page
            }
        };
        let entry = crate::vm::addr::phys_to_virt(page) + (gpa as usize & 0xff8);
        // SAFETY: the page stays the guest's while the lock is held.
        Some(unsafe { core::ptr::read_volatile(entry as *const u64) })
    }
}

impl VmInternalState {
    /// Map more pages near `address` in the shadow of `hgatp`, as far as the guest
    /// has them at hand. A hypervisor drops all translations each time that its
    /// guest changes the hart, and a fault for each page would take long.
    fn map_neighbors(&mut self, vcpu: VcpuId, hgatp: u64, address: u64, translation: &Translation) {
        let Some(root) = get_stage2_root(self.vmid) else {
            return;
        };
        // SAFETY: same as map_stage2_page; the lock is held.
        let root = unsafe { &*root };
        let pages = translation.neighbors(address, guest_entry_reader(root));
        let pages = pages.filter_map(|(address, translation)| {
            let (page, writable) = look_up_stage2(root, translation.address)?;
            Some((address, translation, page, writable))
        });
        self.shadows.map_ahead(vcpu, hgatp, pages);
    }

    /// Take pages of the guest, given by address and size, away from it and its
    /// guests. `root` is the guest's table.
    fn unmap(&mut self, root: &mut super::mmu::Stage2PageTable, ranges: &[(u64, u64)]) {
        let mut is_changed = false;
        for &(gpa, size) in ranges {
            is_changed |= unmap_stage2_range(root, gpa, size);
            is_changed |= self.shadows.memory_changed(gpa, size);
        }
        if is_changed {
            fence_all_harts();
        }
    }
}

pub type Vm = Riscv64VmObject;
pub type Vcpu = Riscv64VcpuObject;

pub struct Riscv64VmObject {
    id: VmId,
    /// Owner address space captured from the creating task. Immutable after
    /// construction — stored outside the mutex so `owner_mm()` can return
    /// a reference without locking.
    owner_mm: VirtualMemoryManager,
    state: IrqSpinLock<VmInternalState>,
    /// Counts the fences that one vCPU asked for on others. A page found before one
    /// may not be put into a shadow after it.
    shadow_fences: AtomicU64,
    /// How far the guest's clock is ahead of the host's.
    time_delta: AtomicU64,
    irq_events: Arc<crate::hypervisor::irq::InterruptEvents>,
    /// What a native VMM leaves to the kernel.
    fast_path_flags: AtomicU32,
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
            shadow_fences: AtomicU64::new(0),
            time_delta: AtomicU64::new(0),
            irq_events: crate::hypervisor::irq::InterruptEvents::new(),
            fast_path_flags: AtomicU32::new(0),
            state: IrqSpinLock::new(VmInternalState {
                vcpus: Vec::new(),
                memory_slots: MemorySlotManager::new(),
                vmid,
                shadows: Shadows::new(),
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

    /// Load the table for the guest into the current hart, or the shadow for the
    /// one that it has in its `hgatp`. `Err` is the exit to make if that fails.
    pub(super) fn load_translations(
        &self,
        vcpu: VcpuId,
        hgatp: Option<u64>,
        owner: &mut TranslationOwner,
    ) -> Result<(), VmExit> {
        if hgatp.is_none() && owner.has_loaded(OWN_TABLE) {
            return Ok(());
        }
        let mut state = self.state.lock();
        if let Some(hgatp) = hgatp {
            return state
                .shadows
                .load(vcpu, hgatp, owner)
                .map_err(|_| VmExit::InternalError);
        }
        let root = get_stage2_root(state.vmid).ok_or(VmExit::InternalError)?;
        // SAFETY: same as map_stage2_page — root is a valid stage2 page table pointer.
        owner.load(unsafe { &*root }, state.vmid, OWN_TABLE);
        Ok(())
    }

    /// Have the page of `gpa` in the guest's own table, if there is memory that
    /// allows the access, and call `f` with the host page and whether it is
    /// writable. The VM's lock is held meanwhile, so the page stays.
    ///
    /// `Ok(None)` if there is no such memory. `Err` is the exit to make before
    /// trying again.
    fn with_page<R>(
        &self,
        gpa: u64,
        write: bool,
        f: impl FnOnce(&mut VmInternalState, u64, bool) -> R,
    ) -> Result<Option<R>, VmExit> {
        // The page may go away before it is found in the table.
        const ATTEMPTS: usize = 4;
        for _ in 0..ATTEMPTS {
            let mut state = self.state.lock();
            let root = get_stage2_root(state.vmid).ok_or(VmExit::InternalError)?;
            // SAFETY: same as map_stage2_page; the lock is held.
            if let Some((page, writable)) = look_up_stage2(unsafe { &*root }, gpa)
                && (writable || !write)
            {
                return Ok(Some(f(&mut state, page, writable)));
            }
            drop(state);
            let Some((slot, generation)) = self.memory_slot_for_mapping(gpa) else {
                return Ok(None);
            };
            if write && slot.flags.readonly {
                return Ok(None);
            }
            let page = self.resolve_slot_page(&slot, gpa, write, generation)?;
            self.map_stage2_page(gpa, page, generation)
                .map_err(|_| VmExit::InternalError)?;
        }
        Err(VmExit::HostInterrupt)
    }

    /// Call `f` with the page of `gpa`, which it must not access beyond its end.
    /// Returns what `with_page` does.
    pub(super) fn with_guest_page<R>(
        &self,
        gpa: u64,
        write: bool,
        f: impl FnOnce(*mut u8) -> R,
    ) -> Result<Option<R>, VmExit> {
        self.with_page(gpa, write, |_, page, _| {
            f(crate::vm::addr::phys_to_virt(page) as *mut u8)
        })
    }

    /// Map a page into the shadow of `hgatp`, for an access of the guest's guest to
    /// `address`. The current hart runs `vcpu`.
    pub(super) fn resolve_nested_page(
        &self,
        vcpu: VcpuId,
        hgatp: u64,
        address: u64,
        access: Access,
    ) -> NestedPage {
        let fences = self.shadow_fences.load(Ordering::Acquire);
        let read_entry = |gpa: u64| {
            let offset = gpa as usize & 0xff8;
            // SAFETY: the offset is within the page, and aligned.
            let read =
                |page: *mut u8| unsafe { core::ptr::read_volatile(page.add(offset).cast::<u64>()) };
            match self.with_guest_page(gpa, false, read) {
                Ok(entry) => entry.ok_or(NestedPage::Unreachable),
                Err(exit) => Err(NestedPage::Exit(exit)),
            }
        };
        let translation = match shadow::translate(hgatp, address, read_entry) {
            Ok(Some(translation)) if translation.allows(access) => translation,
            Ok(_) => return NestedPage::Denied,
            Err(page) => return page,
        };
        let write = access == Access::Write;
        let mapped = self.with_page(translation.address, write, |state, page, writable| {
            if self.shadow_fences.load(Ordering::Acquire) != fences {
                // The guest faults again.
                return Ok::<_, &'static str>(());
            }
            state
                .shadows
                .map(vcpu, hgatp, address, &translation, page, writable)?;
            state.map_neighbors(vcpu, hgatp, address, &translation);
            Ok(())
        });
        match mapped {
            Ok(Some(Ok(()))) => NestedPage::Mapped,
            Ok(Some(Err(_))) => NestedPage::Exit(VmExit::InternalError),
            Ok(None) => NestedPage::Device(translation.address),
            Err(exit) => NestedPage::Exit(exit),
        }
    }

    /// Do an HFENCE.GVMA for `vcpu`, which the current hart runs.
    pub(super) fn fence_own_shadows(
        &self,
        vcpu: VcpuId,
        vmid: Option<u64>,
        range: Option<(u64, u64)>,
    ) {
        let mut state = self.state.lock();
        let Some(root) = get_stage2_root(state.vmid) else {
            return;
        };
        // SAFETY: same as map_stage2_page; the lock is held.
        let read = guest_entry_reader(unsafe { &*root });
        state.shadows.fence_own(vcpu, vmid, range, read);
    }

    /// Do an HFENCE.GVMA for `[start, end)` on `harts`.
    pub(super) fn fence_shadows(
        &self,
        harts: &[Arc<Riscv64VcpuObject>],
        vmid: Option<u64>,
        range: (u64, u64),
    ) {
        let vcpus: Vec<VcpuId> = harts.iter().map(|hart| hart.id).collect();
        self.shadow_fences.fetch_add(1, Ordering::AcqRel);
        if self.state.lock().shadows.clear(&vcpus, vmid, range) {
            fence_all_harts();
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
        let alive = |vcpu: &&(VcpuId, Weak<Riscv64VcpuObject>)| vcpu.1.strong_count() != 0;
        state.vcpus.iter().filter(alive).count()
    }

    pub fn get_vcpu(&self, vcpu_id: VcpuId) -> Option<Arc<dyn VcpuObject>> {
        Some(self.find_vcpu(vcpu_id)?)
    }

    pub(crate) fn find_vcpu(&self, vcpu_id: VcpuId) -> Option<Arc<Riscv64VcpuObject>> {
        let state = self.state.lock();
        let (_, vcpu) = state.vcpus.iter().find(|(id, _)| *id == vcpu_id)?;
        vcpu.upgrade()
    }

    pub(crate) fn live_vcpus(&self) -> Vec<Arc<Riscv64VcpuObject>> {
        let state = self.state.lock();
        let vcpus = state.vcpus.iter();
        vcpus.filter_map(|(_, vcpu)| vcpu.upgrade()).collect()
    }

    pub(crate) fn power_off_all(&self) {
        self.live_vcpus().iter().for_each(|vcpu| vcpu.set_on(false));
    }

    pub(super) fn time_delta(&self) -> u64 {
        self.time_delta.load(Ordering::Relaxed)
    }

    /// Set the guest's clock, which its harts share.
    pub(crate) fn set_time(&self, time: u64) {
        let delta = time.wrapping_sub(super::trap::guest_time_now(0));
        self.time_delta.store(delta, Ordering::Relaxed);
    }

    pub(super) fn has_kernel_firmware(&self) -> bool {
        self.fast_path_flags.load(Ordering::Relaxed) & FAST_PATH_FIRMWARE != 0
    }

    /// Set the external interrupt of a vCPU, the only one that a VMM drives.
    /// `false` if there is no such vCPU.
    pub(crate) fn set_irq_line(&self, vcpu: VcpuId, irq: u32, level: bool) -> bool {
        self.find_vcpu(vcpu)
            .inspect(|vcpu| vcpu.set_irq_line(irq, level))
            .is_some()
    }

    /// Raise the external interrupt of a vCPU. `false` as above.
    pub(crate) fn trigger_irq(&self, vcpu: VcpuId, irq: u32) -> bool {
        self.find_vcpu(vcpu)
            .inspect(|vcpu| vcpu.trigger_irq(irq))
            .is_some()
    }

    pub(crate) fn add_vcpu(
        self: &Arc<Self>,
        vcpu_id: VcpuId,
    ) -> Result<Arc<Riscv64VcpuObject>, &'static str> {
        let vcpu = Riscv64VcpuObject::new(vcpu_id, self);
        {
            let mut state = self.state.lock();
            state.vcpus.retain(|(_, vcpu)| vcpu.strong_count() != 0);
            if state.vcpus.iter().any(|(id, _)| *id == vcpu_id) {
                return Err("vCPU ID already exists");
            }
            let is_first = state.vcpus.is_empty();
            state.vcpus.push((vcpu_id, Arc::downgrade(&vcpu)));
            drop(state);
            if self.has_kernel_firmware() && !is_first {
                vcpu.set_on(false);
            }
        }
        self.irq_events.replay_levels(vcpu_id);
        Ok(vcpu)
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
            let root = unsafe { &mut *root };
            state.unmap(root, &[(old.guest_phys_addr, old.memory_size)]);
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
        // SAFETY: same as map_stage2_page; the lock is held.
        state.unmap(unsafe { &mut *root }, &ranges);
    }
}

use scarlet_abi::hypervisor::*;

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
        Ok(self.add_vcpu(vcpu_id)?)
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
            VM_GET_TIMER_FREQUENCY => i32::try_from(super::trap::time_frequency_hz())
                .map_err(|_| "Timer frequency out of range"),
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
