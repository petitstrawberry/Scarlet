//! Address spaces as kernel objects: mappings that belong to no task, in which a
//! task runs code with a synchronous call.
//!
//! `AddressSpaceEnter` continues the calling task at user level in the address
//! space, and the exception that ends its stay is the result of the call. The
//! object holds mappings only. Execution is the calling task's, and the registers
//! are in its memory. `docs/kernel/address-spaces.md` describes the system calls.
//!
//! Entering makes no new thread and no kernel frames of its own.
//! `AddressSpaceEnter` puts the caller's registers aside, puts the given ones
//! into the task's trapframe and FP state, and makes the entered space the one
//! the task returns to user mode in. Scheduling, interrupts and lazy FP work as
//! for any task. Leaving reverses the exchange, which ends the system call the
//! caller is still waiting in: at a trap the kernel does not resolve by itself,
//! or on request. While a task is inside, `task.vm_manager` stays its own, so
//! the kernel's accesses to the task's memory never see the entered space;
//! [`active_asid`] and [`active_vm`] give what user mode runs in.

use crate::{
    arch::{Trapframe, fpu::FpuContext},
    environment::{PAGE_SIZE, USER_LOWER_CANONICAL_END},
    library::std::usercopy::{copy_from_user, copy_to_user},
    object::{
        KernelObject,
        capability::memory_mapping::{AccessKind, AccessOp, MappingRequest},
        handle::HandleMetadata,
    },
    sched::scheduler::interrupt_running_task,
    sync::{IrqSpinLock, irq_guard::IrqGuard},
    task::{Task, get_task_by_id, mytask},
    vm::{
        manager::VirtualMemoryManager,
        vmem::{MappingOrigin, MemoryArea, VirtualMemoryMap, VirtualMemoryPermission as Perm},
    },
};
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering};
use scarlet_abi::address_space::{AddressSpaceMapping, LEAVE_REQUESTED, LEAVE_TRAP, ThreadState};

const ERROR: usize = usize::MAX;
/// PSTATE.{N,Z,C,V}.
const CONDITION_FLAGS: u64 = 0xf000_0000;
/// The most mappings one `AddressSpaceMap` takes.
const MAP_BATCH: usize = 1024;

/// An address space that belongs to no task. Tasks enter it.
pub struct AddressSpace {
    vm: VirtualMemoryManager,
}

impl AddressSpace {
    fn new() -> Arc<Self> {
        let vm = VirtualMemoryManager::new();
        // What a task reaches inside is what was mapped, and nothing else.
        vm.fix_extents();
        vm.set_asid(crate::arch::vm::alloc_virtual_address_space());
        crate::arch::vm::setup_trampoline_for_user(&vm);
        Arc::new(Self { vm })
    }

    fn map(
        &self,
        memory: &KernelObject,
        request: &AddressSpaceMapping,
    ) -> Result<(), &'static str> {
        let (address, length) = checked_range(request.address, request.length)?;
        let KernelObject::SharedMemory(_) = memory else {
            return Err("These mappings need a shared memory object");
        };
        let object = memory
            .as_memory_mappable()
            .ok_or("Shared memory cannot be mapped")?;
        let permissions = request.permissions as usize;
        if permissions & !7 != 0 || !Perm::supports_user_protection(permissions) {
            return Err("Unsupported protection");
        }
        let offset = usize::try_from(request.offset).map_err(|_| "Offset too large")?;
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
}

fn checked_range(address: u64, length: u64) -> Result<(usize, usize), &'static str> {
    let end = address.checked_add(length).ok_or("Range overflow")?;
    if length == 0
        || address % PAGE_SIZE as u64 != 0
        || length % PAGE_SIZE as u64 != 0
        || end > USER_LOWER_CANONICAL_END as u64
    {
        return Err("Invalid range");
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

/// What a task that is in `space` goes back to.
struct Entered {
    space: Arc<AddressSpace>,
    /// Where the caller wants the [`ThreadState`].
    state: usize,
    caller: Trapframe,
    caller_fpu: FpuContext,
}

/// A task's stay in another address space.
#[derive(Default)]
pub(crate) struct Stay {
    /// Mirrors whether `entered` is set, for the paths every trap takes.
    active: AtomicBool,
    entered: IrqSpinLock<Option<Box<Entered>>>,
    /// A request to leave, kept until it ends a stay: it can come before the
    /// task has entered.
    leave: AtomicBool,
}

impl core::fmt::Debug for Stay {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Stay")
            .field("active", &self.active)
            .field("leave", &self.leave)
            .finish()
    }
}

impl Stay {
    #[inline]
    fn is_active(&self) -> bool {
        // Only the task itself changes it; the scheduler orders CPUs.
        self.active.load(Ordering::Relaxed)
    }

    fn space(&self) -> Option<Arc<AddressSpace>> {
        self.entered
            .lock()
            .as_ref()
            .map(|entered| entered.space.clone())
    }
}

/// The address space `task` runs in at user level.
#[inline]
pub(crate) fn active_asid(task: &Task) -> u16 {
    if task.stay.is_active()
        && let Some(entered) = task.stay.entered.lock().as_ref()
    {
        return entered.space.vm.get_asid();
    }
    task.vm_manager.get_asid()
}

/// As [`active_asid`], for a hosted kernel's guest entry.
#[cfg(feature = "hosted")]
pub(crate) fn active_vm(task: &Task) -> VirtualMemoryManager {
    if task.stay.is_active()
        && let Some(entered) = task.stay.entered.lock().as_ref()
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

/// Put `task` into `space`, with the registers of `state`.
fn enter(
    task: &Task,
    tf: &mut Trapframe,
    space: Arc<AddressSpace>,
    address: usize,
    state: &ThreadState,
) {
    let mut fpu = FpuContext::new();
    for (register, value) in fpu.v.iter_mut().zip(state.q) {
        *register = [value as u64, (value >> 64) as u64];
    }
    fpu.fpcr = state.fpcr;
    fpu.fpsr = state.fpsr;
    let mut entered = Box::new(Entered {
        space,
        state: address,
        caller: tf.clone(),
        caller_fpu: FpuContext::new(),
    });

    // From here on, being preempted must resume in the entered space.
    let _irq = IrqGuard::new();
    entered.caller_fpu = exchange_fpu(task, &fpu);
    let asid = entered.space.vm.get_asid();
    *task.stay.entered.lock() = Some(entered);
    task.stay.active.store(true, Ordering::Relaxed);
    crate::arch::get_cpu().set_next_address_space(asid);

    tf.regs.reg = state.x.map(|value| value as usize);
    tf.sp = state.sp;
    tf.elr = state.pc;
    tf.spsr = tf.spsr & !CONDITION_FLAGS | state.pstate & CONDITION_FLAGS;
    tf.tpidr_el0 = state.tls;
}

/// Take `task` back to its own address space: `tf` becomes the caller's again,
/// returning from its system call, and the registers go to the caller's memory.
fn leave(task: &Task, tf: &mut Trapframe, reason: u64) {
    let mut state = ThreadState::new();
    state.x = tf.regs.reg.map(|value| value as u64);
    state.sp = tf.sp;
    state.pc = tf.elr;
    state.pstate = tf.spsr & CONDITION_FLAGS;
    state.tls = tf.tpidr_el0;
    state.reason = reason;
    if reason == LEAVE_TRAP {
        state.syndrome = tf.esr_el1;
        state.address = tf.far_el1;
    }
    let entered = {
        let _irq = IrqGuard::new();
        let entered = task
            .stay
            .entered
            .lock()
            .take()
            .expect("A task in another address space has a caller state");
        let fpu = exchange_fpu(task, &entered.caller_fpu);
        for (value, [low, high]) in state.q.iter_mut().zip(fpu.v) {
            *value = u128::from(low) | u128::from(high) << 64;
        }
        state.fpcr = fpu.fpcr;
        state.fpsr = fpu.fpsr;
        task.stay.active.store(false, Ordering::Relaxed);
        crate::arch::get_cpu().set_next_address_space(task.vm_manager.get_asid());
        *tf = entered.caller.clone();
        entered
    };
    if reason == LEAVE_REQUESTED {
        task.stay.leave.store(false, Ordering::SeqCst);
    }
    let address = entered.state;
    drop(entered);
    // SAFETY: ThreadState is plain data without padding.
    let bytes = unsafe {
        core::slice::from_raw_parts((&raw const state).cast::<u8>(), size_of::<ThreadState>())
    };
    let written = copy_to_user(task, address, bytes).is_ok();
    tf.set_return_value(if written { 0 } else { ERROR });
}

/// Handle a synchronous exception of a task in an entered space: resolve a fault
/// the mappings allow, or leave with the trap. Returns false when the trap is the
/// kernel's own business as for any task: interrupts, and FP access.
pub(crate) fn handle_trap(tf: &mut Trapframe, kind: usize) -> bool {
    let Some(task) = mytask() else {
        return false;
    };
    if !task.stay.is_active() {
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
        let space = task.stay.space().expect("active");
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
    leave(&task, tf, LEAVE_TRAP);
    true
}

/// Whether something waits that `task` can only handle in its own space.
fn must_leave(task: &Task) -> bool {
    task.stay.leave.load(Ordering::SeqCst)
        || task.has_pending_process_control()
        || task.termination_signal().is_some()
        || task.events_enabled() && !task.event_queue.lock().is_empty()
}

/// Before `task` returns to user level: leave the entered space if that was
/// requested or an event is to be delivered. Returns whether the task stays
/// inside, where events cannot be delivered.
pub(crate) fn stays_inside(task: &Task, tf: &mut Trapframe) -> bool {
    if !task.stay.is_active() {
        return false;
    }
    if must_leave(task) {
        leave(task, tf, LEAVE_REQUESTED);
        return false;
    }
    true
}

/// The last look before user level, with interrupts masked. Returns false if a
/// request to leave came since [`stays_inside`]; the caller has to go back
/// there. A later one interrupts this CPU, which has been in `task.running_cpu`
/// since the task was scheduled.
pub(crate) fn may_return_to_user(task: &Task) -> bool {
    !task.stay.is_active() || !must_leave(task)
}

fn space_of(task: &Task, handle: usize) -> Option<Arc<AddressSpace>> {
    match task.handle_table.get(u32::try_from(handle).ok()?)? {
        KernelObject::AddressSpace(space) => Some(space),
        _ => None,
    }
}

/// `AddressSpaceCreate()`: a handle to an empty address space.
pub fn sys_address_space_create(tf: &mut Trapframe) -> usize {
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
            KernelObject::AddressSpace(AddressSpace::new()),
            HandleMetadata::default(),
        )
        .map_or(ERROR, |handle| handle as usize)
}

/// `AddressSpaceMap(space, mappings, count)`: 0, or an error after which any of
/// the mappings can be in place.
pub fn sys_address_space_map(tf: &mut Trapframe) -> usize {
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
        let mut bytes = [0u8; size_of::<AddressSpaceMapping>()];
        let Some(address) = address.checked_add(index * bytes.len()) else {
            return ERROR;
        };
        if copy_from_user(&task, address, &mut bytes).is_err() {
            return ERROR;
        }
        // SAFETY: every bit pattern is a AddressSpaceMapping.
        let mapping = unsafe {
            bytes
                .as_ptr()
                .cast::<AddressSpaceMapping>()
                .read_unaligned()
        };
        let Some(memory) = task.handle_table.get(mapping.memory) else {
            return ERROR;
        };
        if space.map(&memory, &mapping).is_err() {
            return ERROR;
        }
    }
    0
}

/// `AddressSpaceUnmap(space, address, length)`: once it returns, no thread
/// inside can use what the range mapped.
pub fn sys_address_space_unmap(tf: &mut Trapframe) -> usize {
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

/// `AddressSpaceEnter(space, state)`: go on in the address space with the
/// registers of the [`ThreadState`]. Returns once the thread has left, with the
/// state updated.
pub fn sys_address_space_enter(tf: &mut Trapframe) -> usize {
    let Some(task) = mytask() else {
        return ERROR;
    };
    let (handle, address) = (tf.get_arg(0), tf.get_arg(1));
    tf.increment_pc_next(&task);
    let Some(space) = space_of(&task, handle) else {
        return ERROR;
    };
    let mut state = ThreadState::new();
    // SAFETY: ThreadState is plain data, valid for any bytes.
    let bytes = unsafe {
        core::slice::from_raw_parts_mut((&raw mut state).cast::<u8>(), size_of::<ThreadState>())
    };
    if copy_from_user(&task, address, bytes).is_err() {
        return ERROR;
    }
    enter(&task, tf, space, address, &state);
    // The dispatcher stores this in x0, which already is the entered code's.
    state.x[0] as usize
}

/// `AddressSpaceLeave(thread)`: have a thread of the calling process leave the
/// address space it is in, or the next one it enters.
pub fn sys_address_space_leave(tf: &mut Trapframe) -> usize {
    let Some(task) = mytask() else {
        return ERROR;
    };
    let thread = tf.get_arg(0);
    tf.increment_pc_next(&task);
    let Some(thread) = task
        .get_namespace()
        .resolve_global_id(thread)
        .and_then(get_task_by_id)
        .filter(|thread| thread.get_thread_group_id() == task.get_thread_group_id())
    else {
        return ERROR;
    };
    // The thread looks at the request after the scheduler has stored its CPU,
    // and the CPU is looked at after the request is stored: one sees the other.
    thread.stay.leave.store(true, Ordering::SeqCst);
    interrupt_running_task(&thread);
    0
}
