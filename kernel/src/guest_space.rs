//! Guest address spaces: a task runs user code in an address space other than
//! its own and gets that code's traps back.
//!
//! This is what a kernel hosted on Scarlet runs its user tasks with. It needs
//! no virtualization hardware and no change to the guest's code, and a hosted
//! kernel offers the same object, so hosted kernels nest.
//!
//! A run has no kernel frames of its own. `GuestSpaceRun` puts the caller's
//! registers aside, puts the guest's into the task's trapframe and FP state,
//! and makes the guest space the one the task returns to user mode in. The
//! task is then *in the guest*: scheduling, interrupts and lazy FP work as for
//! any task. A trap the kernel does not resolve by itself, or a request to
//! stop, reverses the exchange, which ends the system call the caller is still
//! waiting in. While a task is in the guest, `task.vm_manager` stays the
//! caller's, so the kernel's own accesses to the task's memory never see the
//! guest's; [`active_asid`] and [`active_vm`] give what user mode runs in.

use crate::{
    arch::{Trapframe, fpu::FpuContext},
    environment::{PAGE_SIZE, USER_LOWER_CANONICAL_END},
    library::std::usercopy::{copy_from_user, copy_to_user},
    object::{
        KernelObject,
        capability::memory_mapping::{AccessKind, AccessOp, MappingRequest},
        handle::HandleMetadata,
    },
    sync::{IrqSpinLock, irq_guard::IrqGuard},
    task::{Task, mytask},
    vm::{
        manager::VirtualMemoryManager,
        vmem::{MappingOrigin, MemoryArea, VirtualMemoryMap, VirtualMemoryPermission as Perm},
    },
};
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
use scarlet_abi::guest_space::{
    GUEST_EXIT_INTERRUPTED, GUEST_EXIT_TRAP, GUEST_SPACE_SLOTS, GuestMapping, GuestState,
};

const ERROR: usize = usize::MAX;
/// PSTATE.{N,Z,C,V}.
const CONDITION_FLAGS: u64 = 0xf000_0000;
/// The most mappings one `GuestSpaceMap` takes.
const MAP_BATCH: usize = 1024;

/// An address space for guest code, and the threads in it.
pub struct GuestSpace {
    vm: VirtualMemoryManager,
    slots: [Slot; GUEST_SPACE_SLOTS],
}

/// Names one thread in the space, for stopping it.
struct Slot {
    occupied: AtomicBool,
    /// A request to stop, kept until a run ends for it: it can come before the
    /// guest is entered.
    interrupted: AtomicBool,
    /// The CPU that is about to enter or runs the guest. The runner stores it
    /// before it looks at `interrupted`, and a request is recorded before this
    /// is looked at, so one of the two sees the other.
    cpu: AtomicUsize,
}

const NO_CPU: usize = usize::MAX;

impl GuestSpace {
    fn new() -> Arc<Self> {
        let vm = VirtualMemoryManager::new();
        // What a guest reaches is what its caller mapped, and nothing else.
        vm.fix_extents();
        vm.set_asid(crate::arch::vm::alloc_virtual_address_space());
        crate::arch::vm::setup_trampoline_for_user(&vm);
        Arc::new(Self {
            vm,
            slots: [const {
                Slot {
                    occupied: AtomicBool::new(false),
                    interrupted: AtomicBool::new(false),
                    cpu: AtomicUsize::new(NO_CPU),
                }
            }; GUEST_SPACE_SLOTS],
        })
    }

    fn map(&self, memory: &KernelObject, request: &GuestMapping) -> Result<(), &'static str> {
        let (address, length) = checked_range(request.address, request.length)?;
        let KernelObject::SharedMemory(_) = memory else {
            return Err("Guest mappings need a shared memory object");
        };
        let object = memory
            .as_memory_mappable()
            .ok_or("Shared memory cannot be mapped")?;
        let permissions = request.permissions as usize;
        if permissions & !7 != 0 || !Perm::supports_user_protection(permissions) {
            return Err("Unsupported guest protection");
        }
        let offset = usize::try_from(request.offset).map_err(|_| "Guest offset too large")?;
        let prepared = object
            .prepare_mapping(MappingRequest {
                offset,
                length,
                is_shared: true,
                permissions,
                private_demand: false,
                allow_shorter: false,
            })
            .map_err(|_| "Cannot map this part of the object")?;
        let info = prepared.info.ok_or("Shared memory has no backing")?;
        if permissions & !info.permissions != 0 {
            return Err("The object does not allow these permissions");
        }
        let pmarea = crate::object::capability::memory_mapping::syscall::physical_area_for_mapping(
            info.paddr, length,
        )
        .ok_or("Physical range overflow")?;
        let removed = self.vm.add_memory_map_fixed(VirtualMemoryMap {
            pmarea,
            vmarea: MemoryArea::new(address, address + length - 1),
            vm_start: address,
            mapping_origin: MappingOrigin::new(),
            maximum_permissions: prepared.maximum_permissions,
            permissions: permissions | Perm::User as usize,
            is_shared: true,
            memory_attribute: info.memory_attribute,
            owner: prepared.owner,
        })?;
        if let Some(object) = &prepared.notification {
            object.on_mapped(address, info.paddr, length, offset);
        }
        notify_unmapped(&removed);
        Ok(())
    }

    fn unmap(&self, address: usize, length: usize) -> Result<(), &'static str> {
        let (address, length) = checked_range(address as u64, length as u64)?;
        notify_unmapped(&self.vm.remove_memory_map_range(address, length));
        Ok(())
    }

    /// Stop the thread in `slot`, or the next one to enter there.
    fn interrupt(&self, slot: usize) -> Result<(), &'static str> {
        let slot = self.slots.get(slot).ok_or("No such guest slot")?;
        slot.interrupted.store(true, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        let cpu = slot.cpu.load(Ordering::SeqCst);
        if cpu != NO_CPU {
            crate::sched::scheduler::kick_guest_cpu(cpu);
        }
        Ok(())
    }
}

fn checked_range(address: u64, length: u64) -> Result<(usize, usize), &'static str> {
    let end = address.checked_add(length).ok_or("Guest range overflow")?;
    if length == 0
        || address % PAGE_SIZE as u64 != 0
        || length % PAGE_SIZE as u64 != 0
        || end > USER_LOWER_CANONICAL_END as u64
    {
        return Err("Invalid guest range");
    }
    Ok((address as usize, length as usize))
}

fn notify_unmapped(removed: &[VirtualMemoryMap]) {
    for map in removed {
        if let Some(owner) = &map.owner {
            owner.on_unmapped(map.vmarea.start, map.vmarea.size());
        }
    }
}

/// What a task in a guest space goes back to.
struct Entered {
    space: Arc<GuestSpace>,
    slot: usize,
    /// Where the caller wants the guest's state.
    state: usize,
    caller: Trapframe,
    caller_fpu: FpuContext,
}

impl Drop for Entered {
    fn drop(&mut self) {
        let slot = &self.space.slots[self.slot];
        slot.cpu.store(NO_CPU, Ordering::SeqCst);
        slot.occupied.store(false, Ordering::Release);
    }
}

/// A task's guest run, if it is in one.
#[derive(Default)]
pub(crate) struct TaskGuest {
    /// Mirrors whether `entered` is set, for the paths every trap takes.
    active: AtomicBool,
    entered: IrqSpinLock<Option<Box<Entered>>>,
}

impl core::fmt::Debug for TaskGuest {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TaskGuest")
            .field("active", &self.active)
            .finish()
    }
}

impl TaskGuest {
    #[inline]
    fn is_active(&self) -> bool {
        // Only the task itself changes it; the scheduler orders CPUs.
        self.active.load(Ordering::Relaxed)
    }

    fn space(&self) -> Option<(Arc<GuestSpace>, usize)> {
        self.entered
            .lock()
            .as_ref()
            .map(|entered| (entered.space.clone(), entered.slot))
    }
}

/// The address space `task` runs in at user level.
#[inline]
pub(crate) fn active_asid(task: &Task) -> u16 {
    if task.guest.is_active()
        && let Some(entered) = task.guest.entered.lock().as_ref()
    {
        return entered.space.vm.get_asid();
    }
    task.vm_manager.get_asid()
}

/// As [`active_asid`], for a hosted kernel's guest entry.
#[cfg(feature = "hosted")]
pub(crate) fn active_vm(task: &Task) -> VirtualMemoryManager {
    if task.guest.is_active()
        && let Some(entered) = task.guest.entered.lock().as_ref()
    {
        return entered.space.vm.clone();
    }
    task.vm_manager.clone()
}

/// Exchange the FP state `task` has at user level. A hosted kernel keeps it in
/// memory between runs; on hardware it can still be in the registers.
fn exchange_fpu(task: &Task, next: &FpuContext) -> FpuContext {
    let mut vcpu = task.vcpu.lock();
    #[cfg(all(not(feature = "hosted"), feature = "user-fpu"))]
    let live = crate::arch::user_fpu_enabled();
    #[cfg(all(not(feature = "hosted"), feature = "user-fpu"))]
    if live && vcpu.fpu_used {
        crate::arch::fpu::set_user_fpu_enabled(true);
        // SAFETY: FP access is enabled, and the lock keeps this task here.
        unsafe { vcpu.fpu.save() };
    }
    let previous = core::mem::replace(&mut vcpu.fpu, next.clone());
    vcpu.fpu_used = true;
    #[cfg(all(not(feature = "hosted"), feature = "user-fpu"))]
    if live {
        crate::arch::fpu::set_user_fpu_enabled(true);
        // SAFETY: as above.
        unsafe { vcpu.fpu.restore() };
    }
    previous
}

/// Put `task` into the guest that `state` describes.
fn enter(
    task: &Task,
    tf: &mut Trapframe,
    space: Arc<GuestSpace>,
    slot: usize,
    address: usize,
    state: &GuestState,
) {
    let mut fpu = FpuContext::new();
    for (register, value) in fpu.v.iter_mut().zip(state.q) {
        *register = [value as u64, (value >> 64) as u64];
    }
    fpu.fpcr = state.fpcr;
    fpu.fpsr = state.fpsr;
    let mut entered = Box::new(Entered {
        space,
        slot,
        state: address,
        caller: tf.clone(),
        caller_fpu: FpuContext::new(),
    });

    // From here on, being preempted must resume in the guest space.
    let _irq = IrqGuard::new();
    entered.caller_fpu = exchange_fpu(task, &fpu);
    let asid = entered.space.vm.get_asid();
    *task.guest.entered.lock() = Some(entered);
    task.guest.active.store(true, Ordering::Relaxed);
    crate::arch::get_cpu().set_next_address_space(asid);

    tf.regs.reg = state.x.map(|value| value as usize);
    tf.sp = state.sp;
    tf.elr = state.pc;
    tf.spsr = tf.spsr & !CONDITION_FLAGS | state.pstate & CONDITION_FLAGS;
    tf.tpidr_el0 = state.tls;
}

/// Take `task` out of the guest: `tf` becomes the caller's again, returning
/// from its system call, and the guest's state goes to the caller's memory.
fn leave(task: &Task, tf: &mut Trapframe, exit: u64) {
    let mut state = GuestState::new();
    state.x = tf.regs.reg.map(|value| value as u64);
    state.sp = tf.sp;
    state.pc = tf.elr;
    state.pstate = tf.spsr & CONDITION_FLAGS;
    state.tls = tf.tpidr_el0;
    state.exit = exit;
    if exit == GUEST_EXIT_TRAP {
        state.syndrome = tf.esr_el1;
        state.address = tf.far_el1;
    }
    let entered = {
        let _irq = IrqGuard::new();
        let entered = task
            .guest
            .entered
            .lock()
            .take()
            .expect("A task in a guest space has a caller state");
        let fpu = exchange_fpu(task, &entered.caller_fpu);
        for (value, [low, high]) in state.q.iter_mut().zip(fpu.v) {
            *value = u128::from(low) | u128::from(high) << 64;
        }
        state.fpcr = fpu.fpcr;
        state.fpsr = fpu.fpsr;
        task.guest.active.store(false, Ordering::Relaxed);
        crate::arch::get_cpu().set_next_address_space(task.vm_manager.get_asid());
        *tf = entered.caller.clone();
        entered
    };
    if exit == GUEST_EXIT_INTERRUPTED {
        entered.space.slots[entered.slot]
            .interrupted
            .store(false, Ordering::SeqCst);
    }
    let address = entered.state;
    drop(entered);
    // SAFETY: GuestState is plain data without padding.
    let bytes = unsafe {
        core::slice::from_raw_parts((&raw const state).cast::<u8>(), size_of::<GuestState>())
    };
    let written = copy_to_user(task, address, bytes).is_ok();
    tf.set_return_value(if written { 0 } else { ERROR });
}

/// Handle a synchronous exception of a task in a guest: resolve a fault its
/// mappings allow, or hand the trap to the caller. Returns false when the trap
/// is the kernel's own business as for any task: interrupts, and FP access.
pub(crate) fn handle_trap(tf: &mut Trapframe, kind: usize) -> bool {
    let Some(task) = mytask() else {
        return false;
    };
    if !task.guest.is_active() {
        return false;
    }
    const FP_ACCESS: u64 = 0x07;
    const INSTRUCTION_ABORT: u64 = 0x20;
    const DATA_ABORT: u64 = 0x24;
    let class = tf.esr_el1 >> 26 & 0x3f;
    if kind != 0 || class == FP_ACCESS {
        return false;
    }
    let access = match class {
        INSTRUCTION_ABORT => Some((AccessOp::Instruction, tf.elr)),
        DATA_ABORT if crate::arch::trap::exception::user_data_abort_is_write(tf.esr_el1) => {
            Some((AccessOp::Store, tf.far_el1))
        }
        DATA_ABORT => Some((AccessOp::Load, tf.far_el1)),
        _ => None,
    };
    if let Some((op, address)) = access {
        let vaddr = crate::arch::trap::exception::user_data_fault_address(address);
        // Only what a missing or outdated entry explains: an alignment or
        // external abort would come back unchanged.
        let missing = matches!(tf.esr_el1 & 0x3c, 0x04 | 0x08 | 0x0c);
        let (space, _) = task.guest.space().expect("active");
        if missing
            && space
                .vm
                .resolve_user_memory_fault(AccessKind {
                    op,
                    vaddr,
                    size: None,
                })
                .is_ok()
        {
            return true;
        }
    }
    leave(&task, tf, GUEST_EXIT_TRAP);
    true
}

/// Whether something waits that `task` can only handle outside the guest.
fn must_leave(task: &Task, space: &GuestSpace, slot: usize) -> bool {
    space.slots[slot].interrupted.load(Ordering::SeqCst)
        || task.has_pending_process_control()
        || task.termination_signal().is_some()
        || task.events_enabled() && !task.event_queue.lock().is_empty()
}

/// Before `task` returns to user level: leave the guest if a stop was requested
/// or an event is to be delivered. Returns whether it stays in the guest, where
/// events cannot be delivered.
pub(crate) fn stays_in_guest(task: &Task, tf: &mut Trapframe) -> bool {
    if !task.guest.is_active() {
        return false;
    }
    let (space, slot) = task.guest.space().expect("active");
    if must_leave(task, &space, slot) {
        leave(task, tf, GUEST_EXIT_INTERRUPTED);
        return false;
    }
    true
}

/// The last step before user level, with interrupts masked: publish the CPU
/// for [`GuestSpace::interrupt`]. Returns false if a request came since
/// [`stays_in_guest`] looked; the caller has to go back there.
pub(crate) fn publish_entry(task: &Task) -> bool {
    if !task.guest.is_active() {
        return true;
    }
    let (space, slot) = task.guest.space().expect("active");
    space.slots[slot]
        .cpu
        .store(crate::arch::get_cpu().get_cpuid(), Ordering::SeqCst);
    fence(Ordering::SeqCst);
    !must_leave(task, &space, slot)
}

fn space_of(task: &Task, handle: usize) -> Option<Arc<GuestSpace>> {
    match task.handle_table.get(u32::try_from(handle).ok()?)? {
        KernelObject::GuestSpace(space) => Some(space),
        _ => None,
    }
}

/// `GuestSpaceCreate()`: a handle to an empty guest address space.
pub fn sys_guest_space_create(tf: &mut Trapframe) -> usize {
    let Some(task) = mytask() else {
        return ERROR;
    };
    tf.increment_pc_next(&task);
    // The worker and in-process backends run a task in its own address space
    // only.
    #[cfg(all(feature = "hosted", target_os = "macos"))]
    if crate::hosted::chosen_execution_backend() != Some(crate::hosted::ExecutionBackend::Hvf) {
        return ERROR;
    }
    task.handle_table
        .insert_with_metadata(
            KernelObject::GuestSpace(GuestSpace::new()),
            HandleMetadata::default(),
        )
        .map_or(ERROR, |handle| handle as usize)
}

/// `GuestSpaceMap(space, mappings, count)`: 0, or an error after which any of
/// the mappings can be in place.
pub fn sys_guest_space_map(tf: &mut Trapframe) -> usize {
    let Some(task) = mytask() else {
        return ERROR;
    };
    let (handle, address, count) = (tf.get_arg(0), tf.get_arg(1), tf.get_arg(2));
    tf.increment_pc_next(&task);
    let Some(space) = space_of(&task, handle) else {
        return ERROR;
    };
    if count > MAP_BATCH {
        return ERROR;
    }
    for index in 0..count {
        let mut bytes = [0u8; size_of::<GuestMapping>()];
        let Some(address) = address.checked_add(index * bytes.len()) else {
            return ERROR;
        };
        if copy_from_user(&task, address, &mut bytes).is_err() {
            return ERROR;
        }
        // SAFETY: every bit pattern is a GuestMapping.
        let mapping = unsafe { bytes.as_ptr().cast::<GuestMapping>().read_unaligned() };
        let Some(memory) = task.handle_table.get(mapping.memory) else {
            return ERROR;
        };
        if space.map(&memory, &mapping).is_err() {
            return ERROR;
        }
    }
    0
}

/// `GuestSpaceUnmap(space, address, length)`: once it returns, no thread in the
/// guest can use what the range mapped.
pub fn sys_guest_space_unmap(tf: &mut Trapframe) -> usize {
    let Some(task) = mytask() else {
        return ERROR;
    };
    let (handle, address, length) = (tf.get_arg(0), tf.get_arg(1), tf.get_arg(2));
    tf.increment_pc_next(&task);
    match space_of(&task, handle).map(|space| space.unmap(address, length)) {
        Some(Ok(())) => 0,
        _ => ERROR,
    }
}

/// `GuestSpaceRun(space, slot, state)`: run the guest that the
/// [`GuestState`] describes until it traps or is stopped, and update it.
pub fn sys_guest_space_run(tf: &mut Trapframe) -> usize {
    let Some(task) = mytask() else {
        return ERROR;
    };
    let (handle, slot, address) = (tf.get_arg(0), tf.get_arg(1), tf.get_arg(2));
    tf.increment_pc_next(&task);
    let Some(space) = space_of(&task, handle) else {
        return ERROR;
    };
    let mut state = GuestState::new();
    // SAFETY: GuestState is plain data, valid for any bytes.
    let bytes = unsafe {
        core::slice::from_raw_parts_mut((&raw mut state).cast::<u8>(), size_of::<GuestState>())
    };
    if copy_from_user(&task, address, bytes).is_err()
        || slot >= GUEST_SPACE_SLOTS
        || space.slots[slot].occupied.swap(true, Ordering::Acquire)
    {
        return ERROR;
    }
    enter(&task, tf, space, slot, address, &state);
    // The dispatcher stores this in x0, which is the guest's now.
    state.x[0] as usize
}

/// `GuestSpaceInterrupt(space, slot)`: end the run in `slot`, or the next one
/// that begins there.
pub fn sys_guest_space_interrupt(tf: &mut Trapframe) -> usize {
    let Some(task) = mytask() else {
        return ERROR;
    };
    let (handle, slot) = (tf.get_arg(0), tf.get_arg(1));
    tf.increment_pc_next(&task);
    match space_of(&task, handle).map(|space| space.interrupt(slot)) {
        Some(Ok(())) => 0,
        _ => ERROR,
    }
}
