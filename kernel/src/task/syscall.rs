//! Task-related system call implementations.
//!
//! This module implements system calls that interact with task management,
//! filesystem operations, and process control. Many operations leverage
//! the VfsManager for filesystem access when tasks have isolated namespaces.
//!
//! # VfsManager Integration
//!
//! System calls automatically use the task's VfsManager when available:
//! - Tasks with `vfs: Some(Arc<VfsManager>)` use their isolated filesystem namespace
//! - Tasks with `vfs: None` fall back to global filesystem operations
//! - Bind mount operations enable controlled sharing between isolated namespaces
//! - All filesystem operations are thread-safe and handle concurrent access properly

use core::usize;

use alloc::vec::Vec;

use crate::abi::MAX_ABI_LENGTH;
use crate::arch::Trapframe;
use crate::device::manager::DeviceManager;
use crate::executor::executor::TransparentExecutor;
use crate::fs::MAX_PATH_LENGTH;
use crate::library::std::string::{
    parse_c_string_from_userspace, parse_string_array_from_userspace,
};
use crate::library::std::usercopy::{copy_from_user, copy_to_user};
use crate::sched::scheduler::{
    SchedulerAffinity, SchedulerAttr, SchedulerControlResult, SchedulerPolicy, cleanup_zombie,
    cpu_usage_snapshot, current_task_deadline, current_task_scheduler_attr,
    current_task_scheduler_state, disable_current_task_deadline, enable_current_task_deadline,
    enqueue_task, get_task_by_id, get_task_pool, remove_task_from_queues, schedule,
    set_current_task_scheduler_affinity, set_current_task_scheduler_attr,
    update_current_task_scheduler_fair_fields,
};
use crate::task::{
    CloneFlags, CloneFlagsDef, SCHED_NICE_MAX, SCHED_NICE_MIN, SCHED_UTIL_SCALE,
    TaskDeadlineParams, TaskState, WaitError, get_parent_waitpid_waker,
    get_thread_group_wait_owner, get_waitable_process_children, get_waitpid_waker,
};

const MAX_ARG_COUNT: usize = 256; // Maximum number of arguments for execve
const SCHEDULER_CONTROL_VERSION_V1: u32 = 1;
const RAW_SCHEDULER_ATTR_V1_SIZE: usize = 128;
const RAW_SCHEDULER_STATE_V1_SIZE: usize = 160;
const SCHED_POLICY_FAIR: u32 = 0;
const SCHED_POLICY_DEADLINE: u32 = 1;
const SCHED_POLICY_FIFO: u32 = 2;
const SCHED_AFFINITY_ANY: u32 = 0;
const SCHED_AFFINITY_SINGLE: u32 = 1;
const SCHED_AFFINITY_MASK: u32 = 2;
const SCHED_CPU_ID_NONE: u32 = u32::MAX;

fn decode_native_u64(bytes: &[u8], offset: usize) -> u64 {
    let mut word = [0u8; core::mem::size_of::<u64>()];
    let end = offset + word.len();
    word.copy_from_slice(&bytes[offset..end]);
    u64::from_ne_bytes(word)
}

fn decode_native_u32(bytes: &[u8], offset: usize) -> u32 {
    let mut word = [0u8; core::mem::size_of::<u32>()];
    let end = offset + word.len();
    word.copy_from_slice(&bytes[offset..end]);
    u32::from_ne_bytes(word)
}

fn decode_native_i32(bytes: &[u8], offset: usize) -> i32 {
    i32::from_ne_bytes(decode_native_u32(bytes, offset).to_ne_bytes())
}

fn encode_native_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + core::mem::size_of::<u32>()].copy_from_slice(&value.to_ne_bytes());
}

fn encode_native_i32(bytes: &mut [u8], offset: usize, value: i32) {
    bytes[offset..offset + core::mem::size_of::<i32>()].copy_from_slice(&value.to_ne_bytes());
}

fn encode_native_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + core::mem::size_of::<u64>()].copy_from_slice(&value.to_ne_bytes());
}

fn validate_scheduler_attr_header(bytes: &[u8]) -> Result<(), SchedulerControlResult> {
    if decode_native_u32(bytes, 0) as usize != RAW_SCHEDULER_ATTR_V1_SIZE {
        return Err(SchedulerControlResult::BadSize);
    }
    if decode_native_u32(bytes, 4) != SCHEDULER_CONTROL_VERSION_V1 {
        return Err(SchedulerControlResult::UnsupportedVersion);
    }
    if decode_native_u32(bytes, 12) != 0 {
        return Err(SchedulerControlResult::InvalidFlags);
    }
    if (decode_native_u32(bytes, 8) != SCHED_POLICY_FIFO && decode_native_u32(bytes, 76) != 0)
        || (0..6).any(|index| decode_native_u64(bytes, 80 + index * 8) != 0)
    {
        return Err(SchedulerControlResult::InvalidArgument);
    }
    Ok(())
}

fn decode_scheduler_attr(
    task: &crate::task::Task,
    bytes: &[u8],
) -> Result<SchedulerAttr, SchedulerControlResult> {
    validate_scheduler_attr_header(bytes)?;
    let affinity = match decode_native_u32(bytes, 16) {
        SCHED_AFFINITY_ANY => {
            if decode_native_u32(bytes, 20) != SCHED_CPU_ID_NONE
                || decode_native_u64(bytes, 32) != 0
                || decode_native_u32(bytes, 40) != 0
                || decode_native_u32(bytes, 44) != 0
            {
                return Err(SchedulerControlResult::InvalidArgument);
            }
            SchedulerAffinity::Any
        }
        SCHED_AFFINITY_SINGLE => {
            if decode_native_u32(bytes, 20) == SCHED_CPU_ID_NONE
                || decode_native_u64(bytes, 32) != 0
                || decode_native_u32(bytes, 40) != 0
                || decode_native_u32(bytes, 44) != 0
            {
                return Err(SchedulerControlResult::InvalidArgument);
            }
            SchedulerAffinity::Single(decode_native_u32(bytes, 20) as usize)
        }
        SCHED_AFFINITY_MASK => {
            let mask_ptr = scarlet_abi::data_model::AbiDataModel::NATIVE
                .user_address(decode_native_u64(bytes, 32))
                .and_then(|address| address.to_usize())
                .map_err(|_| SchedulerControlResult::BadAddress)?;
            let mask_bytes = decode_native_u32(bytes, 40) as usize;
            let nbits = decode_native_u32(bytes, 44) as usize;
            if decode_native_u32(bytes, 20) != SCHED_CPU_ID_NONE
                || mask_ptr == 0
                || nbits == 0
                || nbits > crate::environment::MAX_NUM_CPUS
            {
                return Err(SchedulerControlResult::InvalidArgument);
            }
            let required_bytes = nbits.div_ceil(8);
            if mask_bytes < required_bytes {
                return Err(SchedulerControlResult::BufferTooSmall);
            }
            let mut raw_mask = [0u8; (crate::environment::MAX_NUM_CPUS + 7) / 8];
            if copy_from_user(task, mask_ptr, &mut raw_mask[..required_bytes]).is_err() {
                return Err(SchedulerControlResult::BadAddress);
            }
            if nbits % 8 != 0 && raw_mask[required_bytes - 1] >> (nbits % 8) != 0 {
                return Err(SchedulerControlResult::InvalidArgument);
            }
            let mask = raw_mask
                .iter()
                .enumerate()
                .fold(0usize, |mask, (index, byte)| {
                    mask | ((*byte as usize) << (index * 8))
                });
            SchedulerAffinity::Mask(mask)
        }
        _ => return Err(SchedulerControlResult::InvalidArgument),
    };

    let policy = match decode_native_u32(bytes, 8) {
        SCHED_POLICY_FAIR => {
            if decode_native_u64(bytes, 48) != 0
                || decode_native_u64(bytes, 56) != 0
                || decode_native_u64(bytes, 64) != 0
                || decode_native_u32(bytes, 72) != SCHED_CPU_ID_NONE
            {
                return Err(SchedulerControlResult::InvalidArgument);
            }
            SchedulerPolicy::Fair
        }
        SCHED_POLICY_FIFO => {
            if decode_native_u64(bytes, 48) != 0
                || decode_native_u64(bytes, 56) != 0
                || decode_native_u64(bytes, 64) != 0
                || decode_native_u32(bytes, 72) != SCHED_CPU_ID_NONE
            {
                return Err(SchedulerControlResult::InvalidArgument);
            }
            let priority = u8::try_from(decode_native_u32(bytes, 76))
                .ok()
                .filter(|priority| *priority != 0)
                .ok_or(SchedulerControlResult::InvalidArgument)?;
            SchedulerPolicy::Fifo { priority }
        }
        SCHED_POLICY_DEADLINE => SchedulerPolicy::Deadline {
            params: TaskDeadlineParams {
                runtime_ns: decode_native_u64(bytes, 48),
                deadline_ns: decode_native_u64(bytes, 56),
                period_ns: decode_native_u64(bytes, 64),
            },
            cpu_id: decode_native_u32(bytes, 72) as usize,
        },
        _ => return Err(SchedulerControlResult::InvalidPolicy),
    };

    Ok(SchedulerAttr {
        policy,
        affinity,
        nice: decode_native_i32(bytes, 24),
        util_min: decode_native_u32(bytes, 28),
    })
}

fn validate_scheduler_state_header(bytes: &[u8]) -> Result<(), SchedulerControlResult> {
    if decode_native_u32(bytes, 0) as usize != RAW_SCHEDULER_STATE_V1_SIZE {
        return Err(SchedulerControlResult::BadSize);
    }
    if decode_native_u32(bytes, 4) != SCHEDULER_CONTROL_VERSION_V1 {
        return Err(SchedulerControlResult::UnsupportedVersion);
    }
    if decode_native_u32(bytes, 16) != 0
        || decode_native_u32(bytes, 44) != 0
        || decode_native_u32(bytes, 100) != 0
        || (0..5).any(|index| decode_native_u64(bytes, 120 + index * 8) != 0)
    {
        return Err(SchedulerControlResult::InvalidArgument);
    }
    Ok(())
}

fn raw_affinity(affinity: SchedulerAffinity) -> (u32, u32, usize) {
    match affinity {
        SchedulerAffinity::Any => (SCHED_AFFINITY_ANY, SCHED_CPU_ID_NONE, 0),
        SchedulerAffinity::Single(cpu_id) => (SCHED_AFFINITY_SINGLE, cpu_id as u32, 0),
        SchedulerAffinity::Mask(mask) => (SCHED_AFFINITY_MASK, SCHED_CPU_ID_NONE, mask),
    }
}

fn write_scheduler_attr(
    bytes: &mut [u8],
    attributes: crate::sched::scheduler::SchedulerAttrSnapshot,
) {
    let (policy, runtime_ns, deadline_ns, period_ns, deadline_cpu_id) = match attributes.policy {
        SchedulerPolicy::Fair => (SCHED_POLICY_FAIR, 0, 0, 0, SCHED_CPU_ID_NONE),
        SchedulerPolicy::Fifo { .. } => (SCHED_POLICY_FIFO, 0, 0, 0, SCHED_CPU_ID_NONE),
        SchedulerPolicy::Deadline { params, cpu_id } => (
            SCHED_POLICY_DEADLINE,
            params.runtime_ns,
            params.deadline_ns,
            params.period_ns,
            cpu_id as u32,
        ),
    };
    let (affinity_kind, cpu_id, _) = raw_affinity(attributes.affinity);
    encode_native_u32(bytes, 0, RAW_SCHEDULER_ATTR_V1_SIZE as u32);
    encode_native_u32(bytes, 4, SCHEDULER_CONTROL_VERSION_V1);
    encode_native_u32(bytes, 8, policy);
    encode_native_u32(bytes, 12, 0);
    encode_native_u32(bytes, 16, affinity_kind);
    encode_native_u32(bytes, 20, cpu_id);
    encode_native_i32(bytes, 24, attributes.nice);
    encode_native_u32(bytes, 28, attributes.util_min);
    encode_native_u64(bytes, 48, runtime_ns);
    encode_native_u64(bytes, 56, deadline_ns);
    encode_native_u64(bytes, 64, period_ns);
    encode_native_u32(bytes, 72, deadline_cpu_id);
    encode_native_u32(
        bytes,
        76,
        if let SchedulerPolicy::Fifo { priority } = attributes.policy {
            priority as u32
        } else {
            0
        },
    );
}

fn write_scheduler_mask_metadata(
    bytes: &mut [u8],
    mask_ptr: usize,
    mask_bytes: usize,
    mask_nbits: usize,
) {
    encode_native_u64(bytes, 32, mask_ptr as u64);
    encode_native_u32(bytes, 40, mask_bytes as u32);
    encode_native_u32(bytes, 44, mask_nbits as u32);
}

// Flags for execve system calls

use super::mytask;

pub fn sys_brk(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let brk = trapframe.get_arg(0);
    trapframe.increment_pc_next(&task);
    match task.set_brk(brk) {
        Ok(_) => task.get_brk(),
        Err(_) => usize::MAX, /* -1 */
    }
}

pub fn sys_sbrk(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let increment = trapframe.get_arg(0) as isize;
    trapframe.increment_pc_next(&task);
    match task.adjust_brk(increment) {
        Ok((old_brk, _new_brk)) => old_brk,
        Err(_) => usize::MAX, /* -1 */
    }
}

pub fn sys_putchar(trapframe: &mut Trapframe) -> usize {
    let c = trapframe.get_arg(0) as u32;
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);
    if let Some(ch) = char::from_u32(c) {
        let manager = DeviceManager::get_manager();

        if let Some(device) = manager.get_device_by_name("tty0")
            && let Some(char_device) = device.as_char_device()
            && char_device.can_write()
            && char_device.write_byte(ch as u8).is_ok()
        {
            return 0;
        }

        // tty0 already mirrors successful writes to the boot framebuffer.
        // Use the framebuffer directly only when that console is unavailable.
        if crate::earlyfb::is_redirection_enabled() && crate::earlyfb::is_initialized() {
            crate::earlyfb::putc(ch as u8);
            return 0;
        }

        for (_name, device) in manager.get_named_devices() {
            if let Some(char_device) = device.as_char_device()
                && char_device.can_write()
                && char_device.write_byte(ch as u8).is_ok()
            {
                return 0;
            }
        }
    }
    return usize::MAX; // -1
}

pub fn sys_getchar(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);

    // Find TTY device for blocking input
    let manager = DeviceManager::get_manager();
    if let Some(borrowed_device) = manager.get_device_by_name("tty0") {
        if let Some(char_device) = borrowed_device.as_char_device() {
            // Check if data is available
            if let Some(byte) = char_device.read_byte() {
                return byte as usize;
            }
        }
    }

    0 // Return 0 if no device found (should not happen)
}

pub fn sys_exit(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    task.vcpu.lock().store(trapframe);
    let exit_code = trapframe.get_arg(0) as i32;
    task.request_deferred_exit(exit_code);
    usize::MAX // -1 (If exit is successful, this will not be reached)
}

/// Exit the current thread and release libc-owned thread mappings.
///
/// This is the Scarlet equivalent of libc's final thread-exit path: the kernel
/// is already running on the task's kernel stack, so it can safely unmap the
/// user stack/TLS mappings that the exiting thread was using.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - Thread exit status.
/// * `trapframe.arg(1)` - Stack mapping base.
/// * `trapframe.arg(2)` - Stack mapping length.
/// * `trapframe.arg(3)` - TLS mapping base.
/// * `trapframe.arg(4)` - TLS mapping length.
///
/// # Returns
///
/// This syscall does not return on success.
pub fn sys_thread_exit_cleanup(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    task.vcpu.lock().store(trapframe);

    let exit_code = trapframe.get_arg(0) as i32;
    let stack_mapping_base = trapframe.get_arg(1);
    let stack_mapping_len = trapframe.get_arg(2);
    let tls_mapping_base = trapframe.get_arg(3);
    let tls_mapping_len = trapframe.get_arg(4);

    task.request_deferred_thread_exit_cleanup(
        exit_code,
        stack_mapping_base,
        stack_mapping_len,
        tls_mapping_base,
        tls_mapping_len,
    );
    usize::MAX
}

pub fn sys_clone(trapframe: &mut Trapframe) -> usize {
    let parent_task = mytask().unwrap();
    trapframe.increment_pc_next(&parent_task); /* Increment the program counter */
    let clone_flags = CloneFlags::from_raw(trapframe.get_arg(0) as u64);
    /* Save the trapframe to the task before cloning */
    parent_task.vcpu.lock().store(trapframe);
    let child_stack = trapframe.get_arg(1); // Second argument: child stack pointer
    let child_fn = trapframe.get_arg(2); // Third argument: function pointer (trampoline)
    let child_arg = trapframe.get_arg(3); // Fourth argument: argument to pass to function (closure pointer)
    let tls_ptr = trapframe.get_arg(4); // Fifth argument: TLS pointer
    let is_process_fork =
        !clone_flags.is_set(CloneFlagsDef::Vm) && !clone_flags.is_set(CloneFlagsDef::Thread);
    let is_process_child = !clone_flags.is_set(CloneFlagsDef::Thread);

    // if is_process_fork {
    //     crate::println!(
    //         "[fork-trace] enter parent_task_id={} cpu={} flags={:#x}",
    //         parent_task.get_id(),
    //         crate::arch::get_cpu().get_cpuid(),
    //         clone_flags.get_raw()
    //     );
    // }

    // crate::println!("[CLONE] Parent task {} cloning with flags: 0x{:x}", parent_task.get_id(), clone_flags.get_raw());

    /* Clone the task */
    match parent_task.clone_task(clone_flags) {
        Ok(mut child_task) => {
            if is_process_fork {
                // crate::println!("[fork-trace] address-space clone complete");
                crate::sched::scheduler::apply_fork_child_diagnostic_affinity(
                    &mut child_task,
                    crate::arch::get_cpu().get_cpuid(),
                );
            }
            // crate::println!("[CLONE] Successfully created child task {}, state: {:?}, PC: 0x{:x}",
            //     child_id, child_task.get_state(), child_task.vcpu.get_pc());
            child_task.vcpu.lock().iregs.set_return_value(0); /* Set the return value to 0 in the child task */

            // If child_stack is provided, set child's user SP
            if child_stack != 0 {
                child_task.vcpu.lock().set_sp(child_stack);
            }

            // If child_fn is provided, set it as PC (thread entry point)
            if child_fn != 0 {
                child_task.vcpu.lock().set_pc(child_fn as u64);
            }

            // If child_arg is provided, pass it as first argument (a0/x0)
            if child_arg != 0 {
                child_task.vcpu.lock().iregs.set_arg(0, child_arg);
            }

            let parent_id = parent_task.get_id();

            // Handle SetTls flag: set TLS pointer and tp register
            if clone_flags.is_set(CloneFlagsDef::SetTls) {
                if child_task
                    .with_default_abi(|abi| abi.initialize_tls_mapping(&child_task, tls_ptr))
                    .is_err()
                {
                    return usize::MAX;
                }
                // Set TLS pointer in task's ABI state
                // SAFETY: Child task is not yet visible to scheduler
                unsafe {
                    if let Some(abi) = child_task.default_abi.get_mut().as_mut() {
                        abi.set_tls_pointer(tls_ptr);
                    }
                }

                // Set TLS pointer using architecture-specific VCPU method
                child_task.vcpu.lock().set_tls_pointer(tls_ptr);
            }

            // Register the child first, finish parent/child metadata, then enqueue it.
            // On SMP, enqueueing before the metadata is complete lets a remote CPU
            // start the child immediately from the reschedule IPI.
            let cpu_id = crate::sched::scheduler::select_cpu_for_task(&child_task);
            let child_id = match crate::sched::scheduler::try_register_task(child_task) {
                Ok(child_id) => child_id,
                Err(err) => {
                    crate::println!(
                        "[clone] registration failed: parent={} name={} flags={:#x} reason={}",
                        parent_id,
                        parent_task.name.read().as_str(),
                        clone_flags.get_raw(),
                        err
                    );
                    return usize::MAX;
                }
            };
            if is_process_fork && crate::sched::scheduler::DEBUG_FORK_TRACE_LOGGING {
                crate::sched::scheduler::mark_fork_trace_task(child_id);
                crate::println!(
                    "[fork-trace] child_task_id={} registered target_cpu={}",
                    child_id,
                    cpu_id
                );
            }
            // crate::println!("[CLONE] Child task {} added to scheduler", child_id);

            // Establish parent-child ownership before enqueueing. The adoption
            // protocol rejects a parent that has already begun exit and retries
            // init without exposing a half-updated parent_id.
            if let Some(child) = get_task_by_id(child_id) {
                if is_process_child {
                    let _ = parent_task.adopt_registered_process_child(&child);
                } else {
                    let _ = parent_task.adopt_registered_child(&child);
                }
            }

            // Get the child's namespace-local PID (after add_task has set the IDs)
            let child_ns_pid = get_task_by_id(child_id)
                .map(|t| t.get_namespace_id())
                .unwrap_or(0);

            if is_process_fork && crate::sched::scheduler::DEBUG_FORK_TRACE_LOGGING {
                crate::println!("[fork-trace] enqueue child_task_id={}", child_id);
            }
            enqueue_task(child_id, cpu_id);
            if is_process_fork && crate::sched::scheduler::DEBUG_FORK_TRACE_LOGGING {
                crate::println!("[fork-trace] return child_ns_pid={}", child_ns_pid);
            }

            crate::breadcrumb::drop(
                crate::breadcrumb::FORK_RETURN,
                child_id as u64,
                crate::arch::get_cpu().get_cpuid() as u64,
            );

            /* Return the child task PID (namespace-local) to the parent task */
            child_ns_pid
        }
        Err(err) => {
            crate::println!(
                "[clone] failed: parent={} name={} flags={:#x} reason={}",
                parent_task.get_id(),
                parent_task.name.read().as_str(),
                clone_flags.get_raw(),
                err
            );
            usize::MAX /* Return -1 on error */
        }
    }
}

/// Detach a child thread from the caller's wait set.
///
/// Dropping a user-space JoinHandle calls this syscall. Detached threads must
/// not remain as zombies owned by the spawning thread; if the thread already
/// exited, it is reaped immediately.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - Namespace-local thread ID to detach.
///
/// # Returns
///
/// 0 on success, or `usize::MAX` on failure.
pub fn sys_thread_detach(trapframe: &mut Trapframe) -> usize {
    let caller = mytask().unwrap();
    let local_thread_id = trapframe.get_arg(0);
    trapframe.increment_pc_next(&caller);

    let target_id = match caller.get_namespace().resolve_global_id(local_thread_id) {
        Some(id) => id,
        None => return usize::MAX,
    };

    if target_id == caller.get_id() {
        return usize::MAX;
    }

    let Some(target) = get_task_by_id(target_id) else {
        return usize::MAX;
    };

    // Only allow detaching threads in the caller's thread group. This keeps the
    // syscall scoped to std::thread JoinHandle semantics, not arbitrary waitpid.
    if target.get_thread_group_id() != caller.get_thread_group_id() {
        return usize::MAX;
    }

    let Some(parent_id) = target.get_parent_id() else {
        if target.get_state() == TaskState::Zombie {
            target.set_state(TaskState::Terminated);
            remove_task_from_queues(target_id);
            cleanup_zombie(target_id);
        }
        return 0;
    };

    let Some(parent) = get_task_by_id(parent_id) else {
        target.clear_parent_id();
        if target.get_state() == TaskState::Zombie {
            target.set_state(TaskState::Terminated);
            remove_task_from_queues(target_id);
            cleanup_zombie(target_id);
        }
        return 0;
    };

    if parent_id != caller.get_id() && parent.get_thread_group_id() != caller.get_thread_group_id()
    {
        return usize::MAX;
    }

    parent.remove_child(target_id);
    target.clear_parent_id();

    if target.get_state() == TaskState::Zombie {
        target.set_state(TaskState::Terminated);
        remove_task_from_queues(target_id);
        cleanup_zombie(target_id);
    }

    0
}

/// Set the TLS pointer for the current task
pub fn sys_set_tls(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let tls_ptr = trapframe.get_arg(0);

    if task
        .with_default_abi(|abi| abi.initialize_tls_mapping(&task, tls_ptr))
        .is_err()
    {
        trapframe.increment_pc_next(&task);
        return usize::MAX;
    }

    // Update ABI state
    // SAFETY: This is the currently executing task on this hart
    unsafe {
        if let Some(abi) = task.default_abi.get_mut().as_mut() {
            abi.set_tls_pointer(tls_ptr);
        }
    }

    // The current task's live register state is the syscall trapframe. The VCPU
    // save area is updated from the trapframe only when the scheduler stores it.
    trapframe.set_tls_pointer(tls_ptr);

    trapframe.increment_pc_next(&task);
    0 // Success
}

/// Get the TLS pointer for the current task
pub fn sys_get_tls(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();

    // Get TLS pointer from ABI state
    // SAFETY: This is the currently executing task on this hart
    let tls_ptr = unsafe {
        task.default_abi
            .get()
            .as_ref()
            .and_then(|abi| abi.get_tls_pointer())
            .unwrap_or(0)
    };

    trapframe.increment_pc_next(&task);
    tls_ptr // Return TLS pointer
}

/// Set the clear_child_tid pointer for thread exit notification
pub fn sys_set_tid_address(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let tid_ptr = trapframe.get_arg(0);

    // Update ABI state
    // SAFETY: This is the currently executing task on this hart
    unsafe {
        if let Some(abi) = task.default_abi.get_mut().as_mut() {
            abi.set_clear_child_tid(tid_ptr);
        }
    }
    trapframe.increment_pc_next(&task);
    task.get_namespace_id() // Return current TID (Linux-compatible)
}

pub fn sys_execve(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();

    // crate::println!("[EXECVE] Task {} starting execve", task.get_id());

    // Increment PC to avoid infinite loop if execve fails
    trapframe.increment_pc_next(&task);

    // Get arguments from trapframe
    let path_ptr = trapframe.get_arg(0);
    let argv_ptr = trapframe.get_arg(1);
    let envp_ptr = trapframe.get_arg(2);
    let flags = trapframe.get_arg(3); // New flags argument

    // Parse path
    let path_str = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        Ok(path) => {
            // crate::println!("[EXECVE] Task {}: Executing path: {}", task.get_id(), path);
            path
        }
        Err(_) => {
            // crate::println!("[EXECVE] Task {}: Path parsing error", task.get_id());
            return usize::MAX; // Path parsing error
        }
    };

    // Parse argv and envp
    let argv_strings =
        match parse_string_array_from_userspace(&task, argv_ptr, MAX_ARG_COUNT, MAX_PATH_LENGTH) {
            Ok(args) => {
                // crate::println!("[EXECVE] Task {}: argv count: {}", task.get_id(), args.len());
                args
            }
            Err(_) => {
                // crate::println!("[EXECVE] Task {}: argv parsing error", task.get_id());
                return usize::MAX; // argv parsing error
            }
        };

    let envp_strings =
        match parse_string_array_from_userspace(&task, envp_ptr, MAX_ARG_COUNT, MAX_PATH_LENGTH) {
            Ok(env) => {
                // crate::println!("[EXECVE] Task {}: envp count: {}", task.get_id(), env.len());
                env
            }
            Err(_) => {
                // crate::println!("[EXECVE] Task {}: envp parsing error", task.get_id());
                return usize::MAX; // envp parsing error
            }
        };

    // Convert Vec<String> to Vec<&str> for TransparentExecutor
    let argv_refs: Vec<&str> = argv_strings.iter().map(|s| s.as_str()).collect();
    let envp_refs: Vec<&str> = envp_strings.iter().map(|s| s.as_str()).collect();

    if flags != 0 {
        return usize::MAX;
    }

    // crate::println!("[EXECVE] Task {}: Starting TransparentExecutor::execute_binary", task.get_id());

    // Use TransparentExecutor for cross-ABI execution
    match TransparentExecutor::execute_binary(&path_str, &argv_refs, &envp_refs, &task, trapframe) {
        Ok(_) => {
            // crate::println!("[EXECVE] Task {}: execute_binary succeeded", task.get_id());
            // execve normally should not return on success - the process is replaced
            // However, if ABI module sets trapframe return value and returns here,
            // we should respect that value instead of hardcoding 0
            trapframe.get_return_value()
        }
        Err(e) => {
            crate::println!(
                "[EXECVE] Task {}: execute_binary failed for path='{}': {}",
                task.get_id(),
                path_str,
                e
            );
            // Execution failed - return error code
            // The trap handler will automatically set trapframe return value from our return
            usize::MAX // Error return value
        }
    }
}

pub fn sys_execve_abi(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();

    // Increment PC to avoid infinite loop if execve fails
    trapframe.increment_pc_next(&task);

    // Get arguments from trapframe
    let path_ptr = trapframe.get_arg(0);
    let argv_ptr = trapframe.get_arg(1);
    let envp_ptr = trapframe.get_arg(2);
    let abi_str_ptr = trapframe.get_arg(3);
    let flags = trapframe.get_arg(4); // New flags argument

    // Parse path
    let path_str = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(_) => return usize::MAX, // Path parsing error
    };

    // Parse ABI string
    let abi_str = match parse_c_string_from_userspace(&task, abi_str_ptr, MAX_ABI_LENGTH) {
        Ok(abi) => abi,
        Err(_) => return usize::MAX, // ABI parsing error
    };

    // Parse argv and envp
    let argv_strings =
        match parse_string_array_from_userspace(&task, argv_ptr, 256, MAX_PATH_LENGTH) {
            Ok(args) => args,
            Err(_) => return usize::MAX, // argv parsing error
        };

    let envp_strings =
        match parse_string_array_from_userspace(&task, envp_ptr, 256, MAX_PATH_LENGTH) {
            Ok(env) => env,
            Err(_) => return usize::MAX, // envp parsing error
        };

    // Convert Vec<String> to Vec<&str> for TransparentExecutor
    let argv_refs: Vec<&str> = argv_strings.iter().map(|s| s.as_str()).collect();
    let envp_refs: Vec<&str> = envp_strings.iter().map(|s| s.as_str()).collect();

    if flags != 0 {
        return usize::MAX;
    }

    // Use TransparentExecutor for ABI-aware execution
    match TransparentExecutor::execute_with_abi(
        &path_str, &argv_refs, &envp_refs, &abi_str, &task, trapframe,
    ) {
        Ok(()) => {
            // execve normally should not return on success - the process is replaced
            // However, if ABI module sets trapframe return value and returns here,
            // we should respect that value instead of hardcoding 0
            trapframe.get_return_value()
        }
        Err(_) => {
            // Execution failed - return error code
            // The trap handler will automatically set trapframe return value from our return
            usize::MAX // Error return value
        }
    }
}

/// The status formats native waits write.
#[derive(Clone, Copy)]
enum StatusFormat {
    /// `Waitpid` (5): the bare exit status, or 0x7f for a stop. A stop cannot
    /// be told from exit status 127, nor a signal from an exit with 128 plus
    /// its number. The Scarlet Rust standard library reads this format.
    Legacy,
    /// `WaitChild` (9): `scarlet_abi::wait::WaitStatus`.
    Record,
}

/// The status `Waitpid` reports for a stop.
const LEGACY_STOP_STATUS: i32 = 0x7f;

/// Write what a waiter learns to `address` in `format`. `legacy` is the
/// status syscall 5 has always written for this outcome.
fn write_wait_status(
    task: &crate::task::Task,
    address: usize,
    format: StatusFormat,
    outcome: crate::task::WaitOutcome,
    legacy: i32,
) -> bool {
    use crate::task::WaitOutcome;
    use scarlet_abi::wait::WaitStatus;
    if address == 0 {
        return true;
    }
    match format {
        StatusFormat::Legacy => copy_to_user(task, address, &legacy.to_ne_bytes()).is_ok(),
        StatusFormat::Record => {
            let status = match outcome {
                WaitOutcome::Exited(status) => WaitStatus::Exited(status),
                WaitOutcome::Signaled(signal) => WaitStatus::Signaled(signal),
                WaitOutcome::Stopped(signal) => WaitStatus::Stopped(signal),
            };
            copy_to_user(task, address, &status.encode()).is_ok()
        }
    }
}

pub fn sys_waitpid(trapframe: &mut Trapframe) -> usize {
    wait_child(trapframe, StatusFormat::Legacy)
}

/// Wait for a child as `Waitpid` does, writing a `WaitStatus` record that
/// tells exits, signals and stops apart.
pub fn sys_wait_child(trapframe: &mut Trapframe) -> usize {
    wait_child(trapframe, StatusFormat::Record)
}

fn wait_child(trapframe: &mut Trapframe, format: StatusFormat) -> usize {
    use crate::task::WaitOutcome;
    let task = mytask().unwrap();
    // pid is namespace-local PID as seen by the calling task.
    let pid = trapframe.get_arg(0) as i32;
    let status_addr = trapframe.get_arg(1);
    let options = trapframe.get_arg(2) as i32;

    // WNOHANG flag (0x1): Return immediately if no child has exited
    let wnohang = (options & 0x1) != 0;
    // WUNTRACED-like native flag (0x2): report process-control stops.
    let report_stopped = (options & 0x2) != 0;

    // Loop until a child exits or an error occurs
    loop {
        if pid == -1 {
            // Wait for any process child owned by a thread in this process.
            // Joinable thread children are reaped only by specific-PID joins.
            for child_pid in get_waitable_process_children(&task) {
                let Some(child_local_pid) = task.get_namespace().resolve_local_id(child_pid) else {
                    continue;
                };
                let Some(wait_owner) = get_thread_group_wait_owner(&task, child_pid) else {
                    continue;
                };
                if report_stopped
                    && let Some(child_task) = crate::sched::scheduler::get_task_by_id(child_pid)
                    && child_task.get_state() != TaskState::Zombie
                    && let Some(signal) = child_task.take_stop_report()
                {
                    if !write_wait_status(
                        &task,
                        status_addr,
                        format,
                        WaitOutcome::Stopped(signal),
                        LEGACY_STOP_STATUS,
                    ) {
                        trapframe.increment_pc_next(&task);
                        return usize::MAX;
                    }
                    trapframe.increment_pc_next(&task);
                    if let Some(local) = task.get_namespace().resolve_local_id(child_pid) {
                        return local;
                    }
                    continue;
                }

                // Reaping can remove the task, so hold it for its cause of exit.
                let child = get_task_by_id(child_pid);
                match wait_owner.wait(child_pid) {
                    Ok(status) => {
                        // Child has exited, return the status
                        let outcome = child.as_ref().map_or(WaitOutcome::Exited(status), |child| {
                            child.exit_outcome(status)
                        });
                        if !write_wait_status(&task, status_addr, format, outcome, status) {
                            trapframe.increment_pc_next(&task);
                            return usize::MAX;
                        }
                        trapframe.increment_pc_next(&task);
                        // The task reaper can remove namespace mappings after
                        // wait() succeeds. Return the ID captured before reaping.
                        return child_local_pid;
                    }
                    Err(error) => match error {
                        WaitError::ChildNotExited(_) | WaitError::NoSuchChild(_) => continue,
                        WaitError::ChildTaskNotFound(_) => {
                            // Another process thread may have reaped the child
                            // after this wait-any snapshot. Prune a genuinely
                            // stale id rather than surfacing a transient error
                            // that can drive a userspace reaper into a spin.
                            wait_owner.remove_child(child_pid);
                            continue;
                        }
                    },
                }
            }

            // No child has exited yet
            if wnohang {
                // WNOHANG: Return immediately without blocking
                trapframe.increment_pc_next(&task);
                return 0; // Return 0 to indicate no child has exited
            }

            // Block until a child exits
            // Child finalization wakes every parent-thread waker in the
            // process, so wait on the caller's key rather than one particular
            // child's current owner.
            let parent_waker = get_parent_waitpid_waker(task.get_id());
            if parent_waker.wait_result_owned(task.get_id(), trapframe)
                == crate::sync::waker::WaitResult::Interrupted
            {
                // Return through the ABI's event-delivery hook. Re-waiting
                // with a pending signal would spin in the kernel forever.
                trapframe.increment_pc_next(&task);
                return usize::MAX;
            }
            // Continue the loop to re-check after waking up
            continue;
        }

        // Wait for specific child process
        if pid <= 0 {
            trapframe.increment_pc_next(&task);
            return usize::MAX;
        }

        let target_global = match task.get_namespace().resolve_global_id(pid as usize) {
            Some(g) => g,
            None => {
                trapframe.increment_pc_next(&task);
                return usize::MAX;
            }
        };

        let Some(wait_owner) = get_thread_group_wait_owner(&task, target_global) else {
            trapframe.increment_pc_next(&task);
            return usize::MAX;
        };

        if report_stopped
            && wait_owner.get_children().contains(&target_global)
            && let Some(child_task) = crate::sched::scheduler::get_task_by_id(target_global)
            && child_task.get_state() != TaskState::Zombie
            && let Some(signal) = child_task.take_stop_report()
        {
            if !write_wait_status(
                &task,
                status_addr,
                format,
                WaitOutcome::Stopped(signal),
                LEGACY_STOP_STATUS,
            ) {
                trapframe.increment_pc_next(&task);
                return usize::MAX;
            }
            trapframe.increment_pc_next(&task);
            return pid as usize;
        }

        // Native Rust Thread::join cannot report EINTR. A wait for a thread in
        // our own group must resume after a handled event; process waits keep
        // their existing interruptible semantics.
        let is_thread_join = get_task_by_id(target_global)
            .is_some_and(|target| target.get_thread_group_id() == task.get_thread_group_id());

        // Reaping can remove the task, so hold it for its cause of exit.
        let child = get_task_by_id(target_global);
        match wait_owner.wait(target_global) {
            Ok(status) => {
                // Child has exited, return the status
                let outcome = child.as_ref().map_or(WaitOutcome::Exited(status), |child| {
                    child.exit_outcome(status)
                });
                if !write_wait_status(&task, status_addr, format, outcome, status) {
                    trapframe.increment_pc_next(&task);
                    return usize::MAX;
                }
                trapframe.increment_pc_next(&task);
                return pid as usize;
            }
            Err(error) => {
                match error {
                    WaitError::NoSuchChild(_) => {
                        trapframe.increment_pc_next(&task);
                        return usize::MAX;
                    }
                    WaitError::ChildTaskNotFound(_) => {
                        trapframe.increment_pc_next(&task);
                        crate::print!("Child task with PID {} not found", pid);
                        return usize::MAX;
                    }
                    WaitError::ChildNotExited(_) => {
                        // Child has not exited yet
                        if wnohang {
                            // WNOHANG: Return immediately without blocking
                            trapframe.increment_pc_next(&task);
                            return 0; // Return 0 to indicate child has not exited
                        }

                        // Block until child exits. A sleeping thread's stack
                        // is discarded, not unwound, when its process exits:
                        // hold no task across the wait.
                        drop(child);
                        drop(wait_owner);
                        let child_waker = get_waitpid_waker(target_global);
                        if child_waker.wait_result_owned(task.get_id(), trapframe)
                            == crate::sync::waker::WaitResult::Interrupted
                        {
                            if is_thread_join {
                                // Event return retries this wait with the
                                // original argument 0. AArch64 ELR points after
                                // SVC; RISC-V EPC still points at ECALL here.
                                // Nothing was reaped by the interrupted wait.
                                #[cfg(target_arch = "aarch64")]
                                {
                                    trapframe.elr -= 4;
                                }
                                return pid as usize;
                            }
                            trapframe.increment_pc_next(&task);
                            return usize::MAX;
                        }
                        assert_eq!(mytask().unwrap().get_id(), task.get_id());
                        // Continue the loop to re-check after waking up
                        continue;
                    }
                }
            }
        }
    }
}

pub fn sys_getpid(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);
    // Expose namespace-local task ID to user space.
    // This allows task namespaces (PID namespaces) to provide independent PID spaces.
    task.get_namespace_id() as usize
}

pub fn sys_getppid(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);
    // Return parent's PID as seen from the caller's namespace.
    // If the parent is not mapped/visible in this namespace, return 0.
    match task.get_parent_id() {
        Some(parent_global) => task
            .get_namespace()
            .resolve_local_id(parent_global)
            .unwrap_or(0),
        None => 0,
    }
}

fn process_control_for_signal(signal: usize) -> Option<crate::ipc::event::ProcessControlType> {
    use crate::ipc::event::ProcessControlType;

    match signal {
        1 => Some(ProcessControlType::Hangup),
        2 => Some(ProcessControlType::Interrupt),
        3 => Some(ProcessControlType::Quit),
        9 => Some(ProcessControlType::Kill),
        15 => Some(ProcessControlType::Terminate),
        18 => Some(ProcessControlType::Continue),
        19 => Some(ProcessControlType::Stop),
        20 => Some(ProcessControlType::TerminalStop),
        21 => Some(ProcessControlType::TerminalInput),
        22 => Some(ProcessControlType::TerminalOutput),
        28 => Some(ProcessControlType::WindowChange),
        _ => None,
    }
}

/// Send a process-control signal to a namespace-local task.
///
/// Signal delivery targets one thread, while fatal Scarlet and Linux ABI
/// handlers terminate its complete thread group. Signal zero performs only
/// existence validation. PID 1 and kernel tasks are deliberately protected.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Positive namespace-local PID or TID.
/// * `trapframe.get_arg(1)` - Signal number.
///
/// # Returns
///
/// Zero when the target exists and the signal was queued, or `usize::MAX` for
/// an invalid target, protected task, unsupported signal, or delivery failure.
pub fn sys_kill(trapframe: &mut Trapframe) -> usize {
    use crate::ipc::event::{Event, EventManager, EventPriority};

    let caller = mytask().unwrap();
    let local_pid = trapframe.get_arg(0);
    let signal = trapframe.get_arg(1);
    trapframe.increment_pc_next(&caller);

    if local_pid == 0 {
        return usize::MAX;
    }
    let Some(global_id) = caller.get_namespace().resolve_global_id(local_pid) else {
        return usize::MAX;
    };
    let Some(target) = get_task_by_id(global_id) else {
        return usize::MAX;
    };
    if global_id == 1 || target.task_type != super::TaskType::User {
        return usize::MAX;
    }
    if signal == 0 {
        return 0;
    }
    let Some(control) = process_control_for_signal(signal) else {
        return usize::MAX;
    };
    let Ok(event_target) = u32::try_from(global_id) else {
        return usize::MAX;
    };

    #[cfg(feature = "sync-debug")]
    if caller.get_thread_group_id() == 1 {
        crate::emergency_println!(
            "[power-trace] init kill pid={} signal={} enter",
            local_pid,
            signal
        );
    }
    let event = Event::direct_process_control(event_target, control, EventPriority::Critical, true);
    let result = match EventManager::get_manager().send_event(event) {
        Ok(()) => 0,
        Err(_) => usize::MAX,
    };
    #[cfg(feature = "sync-debug")]
    if caller.get_thread_group_id() == 1 {
        crate::emergency_println!(
            "[power-trace] init kill pid={} signal={} result={}",
            local_pid,
            signal,
            result
        );
    }
    result
}

/// Create a new session for the current task.
///
/// # Arguments
///
/// None.
///
/// # Returns
///
/// Namespace-local session ID on success, or `usize::MAX` on failure.
pub fn sys_create_session(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);

    match task.create_session() {
        Ok(session_id) => task
            .get_namespace()
            .resolve_local_id(session_id)
            .unwrap_or(session_id),
        Err(_) => usize::MAX,
    }
}

/// Return a task's session ID.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Namespace-local task ID, or 0 for current task.
///
/// # Returns
///
/// Namespace-local session ID on success, or `usize::MAX` on failure.
pub fn sys_get_session_id(trapframe: &mut Trapframe) -> usize {
    let caller = mytask().unwrap();
    let pid = trapframe.get_arg(0);
    trapframe.increment_pc_next(&caller);

    let namespace = caller.get_namespace();
    let target_global_id = if pid == 0 {
        caller.get_id()
    } else {
        match namespace.resolve_global_id(pid) {
            Some(id) => id,
            None => return usize::MAX,
        }
    };

    let Some(target) = get_task_by_id(target_global_id) else {
        return usize::MAX;
    };

    namespace
        .resolve_local_id(target.get_session_id())
        .unwrap_or(target.get_session_id())
}

/// Return a task's process group ID.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Namespace-local task ID, or 0 for current task.
///
/// # Returns
///
/// Namespace-local process group ID on success, or `usize::MAX` on failure.
pub fn sys_get_process_group_id(trapframe: &mut Trapframe) -> usize {
    let caller = mytask().unwrap();
    let pid = trapframe.get_arg(0);
    trapframe.increment_pc_next(&caller);

    let namespace = caller.get_namespace();
    let target_global_id = if pid == 0 {
        caller.get_id()
    } else {
        match namespace.resolve_global_id(pid) {
            Some(id) => id,
            None => return usize::MAX,
        }
    };

    let Some(target) = get_task_by_id(target_global_id) else {
        return usize::MAX;
    };

    namespace
        .resolve_local_id(target.get_process_group_id())
        .unwrap_or(target.get_process_group_id())
}

/// Set a task's process group.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Namespace-local task ID, or 0 for current task.
/// * `trapframe.get_arg(1)` - Namespace-local process group ID, or 0 to use
///   the target task ID as its process group.
///
/// # Returns
///
/// 0 on success, or `usize::MAX` on failure.
pub fn sys_set_process_group(trapframe: &mut Trapframe) -> usize {
    let caller = mytask().unwrap();
    let pid = trapframe.get_arg(0);
    let pgid = trapframe.get_arg(1);
    trapframe.increment_pc_next(&caller);

    let namespace = caller.get_namespace();
    let target_global_id = if pid == 0 {
        caller.get_id()
    } else {
        match namespace.resolve_global_id(pid) {
            Some(id) => id,
            None => return usize::MAX,
        }
    };

    let Some(target) = get_task_by_id(target_global_id) else {
        return usize::MAX;
    };

    if target.get_id() != caller.get_id() && target.get_parent_id() != Some(caller.get_id()) {
        return usize::MAX;
    }
    if target.get_session_id() != caller.get_session_id() || target.is_session_leader() {
        return usize::MAX;
    }

    let new_pgid = if pgid == 0 {
        target.get_id()
    } else {
        match namespace.resolve_global_id(pgid) {
            Some(id) => id,
            None => return usize::MAX,
        }
    };

    if new_pgid != target.get_id() {
        let Some(group_leader) = get_task_by_id(new_pgid) else {
            return usize::MAX;
        };
        if group_leader.get_process_group_id() != new_pgid
            || group_leader.get_session_id() != target.get_session_id()
        {
            return usize::MAX;
        }
    }

    target.set_process_group_id(new_pgid);
    0
}

/// Set the current task's minimum scheduler utilization clamp.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - Minimum utilization in scheduler capacity units,
///   where [`SCHED_UTIL_SCALE`] is a full-capacity CPU.
///
/// # Returns
///
/// `0` on success, or `usize::MAX` if the utilization value is invalid.
pub fn sys_set_task_util_min(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let util_min = trapframe.get_arg(0);
    trapframe.increment_pc_next(&task);

    if util_min > SCHED_UTIL_SCALE as usize {
        return usize::MAX;
    }
    match update_current_task_scheduler_fair_fields(None, Some(util_min as u32)) {
        SchedulerControlResult::Ok => 0,
        _ => usize::MAX,
    }
}

/// Return the current task's minimum scheduler utilization clamp.
///
/// # Arguments
///
/// None.
///
/// # Returns
///
/// Current minimum utilization in scheduler capacity units.
pub fn sys_get_task_util_min(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);
    task.sched_util_min() as usize
}

/// Set the current task's EEVDF nice value.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - Signed nice value encoded in the native register width.
///
/// # Returns
///
/// `0` on success, or `usize::MAX` if the value is outside the supported range.
pub fn sys_set_task_nice(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let nice = trapframe.get_arg(0) as isize as i32;
    trapframe.increment_pc_next(&task);

    if !(SCHED_NICE_MIN..=SCHED_NICE_MAX).contains(&nice) {
        return usize::MAX;
    }
    match update_current_task_scheduler_fair_fields(Some(nice), None) {
        SchedulerControlResult::Ok => {
            schedule(trapframe);
            0
        }
        _ => usize::MAX,
    }
}

/// Return the current task's EEVDF nice value.
///
/// # Arguments
///
/// None.
///
/// # Returns
///
/// Signed nice value encoded in the native register width.
pub fn sys_get_task_nice(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);
    task.nice() as isize as usize
}

/// Set or clear the current task's single-CPU affinity pin.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - Online CPU ID, or `usize::MAX` to clear the pin.
///
/// # Returns
///
/// `0` on success, or `usize::MAX` if the requested CPU is not online.
pub fn sys_set_task_cpu_affinity(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let cpu_id = trapframe.get_arg(0);
    trapframe.increment_pc_next(&task);

    let affinity = if cpu_id == usize::MAX {
        SchedulerAffinity::Any
    } else {
        SchedulerAffinity::Single(cpu_id)
    };
    match set_current_task_scheduler_affinity(affinity) {
        SchedulerControlResult::Ok => {
            schedule(trapframe);
            0
        }
        _ => usize::MAX,
    }
}

/// Return the current task's single-CPU affinity pin.
///
/// # Arguments
///
/// None.
///
/// # Returns
///
/// Pinned CPU ID, or `usize::MAX` when the task may run on any online CPU.
pub fn sys_get_task_cpu_affinity(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);
    task.pinned_cpu().unwrap_or(usize::MAX)
}

/// Configure or disable the current task's periodic deadline reservation.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - Pointer to three native-endian `u64` values containing
///   runtime, relative deadline, and period in nanoseconds. Three zero values
///   disable the current reservation.
///
/// # Returns
///
/// `0` on success, or `usize::MAX` for an invalid pointer, invalid parameters,
/// missing reservation on disable, or failed admission control.
pub fn sys_set_task_deadline(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let params_ptr = trapframe.get_arg(0);
    trapframe.increment_pc_next(&task);

    let mut bytes = [0u8; 24];
    if copy_from_user(&task, params_ptr, &mut bytes).is_err() {
        return usize::MAX;
    }
    let params = TaskDeadlineParams {
        runtime_ns: decode_native_u64(&bytes, 0),
        deadline_ns: decode_native_u64(&bytes, 8),
        period_ns: decode_native_u64(&bytes, 16),
    };
    let result = if params.runtime_ns == 0 && params.deadline_ns == 0 && params.period_ns == 0 {
        disable_current_task_deadline()
    } else {
        enable_current_task_deadline(params)
    };
    if result.is_err() {
        return usize::MAX;
    }
    schedule(trapframe);
    0
}

/// Return the current task's periodic deadline reservation parameters.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - Destination pointer for three native-endian `u64`
///   values containing runtime, relative deadline, and period in nanoseconds.
///
/// # Returns
///
/// `0` on success, or `usize::MAX` when deadline scheduling is disabled or the
/// destination pointer is invalid.
pub fn sys_get_task_deadline(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let params_ptr = trapframe.get_arg(0);
    trapframe.increment_pc_next(&task);

    let Some(snapshot) = current_task_deadline() else {
        return usize::MAX;
    };
    let mut bytes = [0u8; 24];
    bytes[0..8].copy_from_slice(&snapshot.params.runtime_ns.to_ne_bytes());
    bytes[8..16].copy_from_slice(&snapshot.params.deadline_ns.to_ne_bytes());
    bytes[16..24].copy_from_slice(&snapshot.params.period_ns.to_ne_bytes());
    if copy_to_user(&task, params_ptr, &bytes).is_err() {
        usize::MAX
    } else {
        0
    }
}

/// Atomically replace the current task's versioned scheduler attributes.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - Pointer to a 128-byte native-endian v1 scheduler
///   attribute block.
///
/// # Returns
///
/// A raw `RawSchedulerResult` value in the inclusive range `0..=11`.
pub fn sys_set_scheduler_attr(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let attributes_ptr = trapframe.get_arg(0);
    trapframe.increment_pc_next(&task);

    let mut bytes = [0u8; RAW_SCHEDULER_ATTR_V1_SIZE];
    if copy_from_user(&task, attributes_ptr, &mut bytes).is_err() {
        return SchedulerControlResult::BadAddress.as_raw();
    }
    let attributes = match decode_scheduler_attr(&task, &bytes) {
        Ok(attributes) => attributes,
        Err(result) => return result.as_raw(),
    };
    let result = set_current_task_scheduler_attr(attributes);
    if result == SchedulerControlResult::Ok {
        schedule(trapframe);
    }
    result.as_raw()
}

/// Return the current task's versioned scheduler attributes.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - Pointer to a 128-byte v1 scheduler attribute block.
///   For mask affinity, its `cpu_mask_ptr` and `cpu_mask_bytes` describe the
///   caller-provided destination buffer.
///
/// # Returns
///
/// A raw `RawSchedulerResult` value in the inclusive range `0..=11`.
pub fn sys_get_scheduler_attr(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let attributes_ptr = trapframe.get_arg(0);
    trapframe.increment_pc_next(&task);

    let mut input = [0u8; RAW_SCHEDULER_ATTR_V1_SIZE];
    if copy_from_user(&task, attributes_ptr, &mut input).is_err() {
        return SchedulerControlResult::BadAddress.as_raw();
    }
    if let Err(result) = validate_scheduler_attr_header(&input) {
        return result.as_raw();
    }

    let Some(attributes) = current_task_scheduler_attr() else {
        return SchedulerControlResult::Busy.as_raw();
    };
    let mut output = [0u8; RAW_SCHEDULER_ATTR_V1_SIZE];
    write_scheduler_attr(&mut output, attributes);
    if let SchedulerAffinity::Mask(mask) = attributes.affinity {
        let mask_ptr = decode_native_u64(&input, 32) as usize;
        let mask_capacity = decode_native_u32(&input, 40) as usize;
        let mask_nbits = crate::environment::MAX_NUM_CPUS;
        let mask_bytes = mask_nbits.div_ceil(8);
        if mask_capacity < mask_bytes {
            write_scheduler_mask_metadata(&mut output, mask_ptr, mask_bytes, mask_nbits);
            return if copy_to_user(&task, attributes_ptr, &output).is_err() {
                SchedulerControlResult::BadAddress.as_raw()
            } else {
                SchedulerControlResult::BufferTooSmall.as_raw()
            };
        }
        let mut raw_mask = [0u8; (crate::environment::MAX_NUM_CPUS + 7) / 8];
        for (index, byte) in raw_mask.iter_mut().enumerate() {
            *byte = (mask >> (index * 8)) as u8;
        }
        if copy_to_user(&task, mask_ptr, &raw_mask[..mask_bytes]).is_err() {
            return SchedulerControlResult::BadAddress.as_raw();
        }
        write_scheduler_mask_metadata(&mut output, mask_ptr, mask_bytes, mask_nbits);
    }
    if copy_to_user(&task, attributes_ptr, &output).is_err() {
        SchedulerControlResult::BadAddress.as_raw()
    } else {
        SchedulerControlResult::Ok.as_raw()
    }
}

/// Return the current task's versioned runtime scheduler state.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - Pointer to a 160-byte v1 scheduler state block.
///
/// # Returns
///
/// A raw `RawSchedulerResult` value in the inclusive range `0..=11`.
pub fn sys_get_scheduler_state(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let state_ptr = trapframe.get_arg(0);
    trapframe.increment_pc_next(&task);

    let mut input = [0u8; RAW_SCHEDULER_STATE_V1_SIZE];
    if copy_from_user(&task, state_ptr, &mut input).is_err() {
        return SchedulerControlResult::BadAddress.as_raw();
    }
    if let Err(result) = validate_scheduler_state_header(&input) {
        return result.as_raw();
    }
    let Some(state) = current_task_scheduler_state() else {
        return SchedulerControlResult::Busy.as_raw();
    };

    let mut output = [0u8; RAW_SCHEDULER_STATE_V1_SIZE];
    let policy = match state.attributes.policy {
        SchedulerPolicy::Fair => SCHED_POLICY_FAIR,
        SchedulerPolicy::Fifo { .. } => SCHED_POLICY_FIFO,
        SchedulerPolicy::Deadline { .. } => SCHED_POLICY_DEADLINE,
    };
    let (affinity_kind, configured_cpu_id, _) = raw_affinity(state.active_affinity);
    encode_native_u32(&mut output, 0, RAW_SCHEDULER_STATE_V1_SIZE as u32);
    encode_native_u32(&mut output, 4, SCHEDULER_CONTROL_VERSION_V1);
    encode_native_u32(&mut output, 8, state.status);
    encode_native_u32(&mut output, 12, policy);
    encode_native_u32(
        &mut output,
        44,
        if let SchedulerPolicy::Fifo { priority } = state.attributes.policy {
            priority as u32
        } else {
            0
        },
    );
    encode_native_u32(&mut output, 16, 0);
    encode_native_u32(&mut output, 20, affinity_kind);
    encode_native_u32(&mut output, 24, configured_cpu_id);
    encode_native_u32(
        &mut output,
        28,
        state
            .current_cpu
            .map_or(SCHED_CPU_ID_NONE, |cpu_id| cpu_id as u32),
    );
    encode_native_u32(
        &mut output,
        32,
        state
            .queued_cpu
            .map_or(SCHED_CPU_ID_NONE, |cpu_id| cpu_id as u32),
    );
    encode_native_i32(&mut output, 36, state.attributes.nice);
    encode_native_u32(&mut output, 40, state.attributes.util_min);
    encode_native_u64(&mut output, 48, state.fair_vruntime_ns);
    encode_native_u64(&mut output, 56, state.fair_vdeadline_ns);
    encode_native_u64(&mut output, 64, state.fair_slice_remaining_ns);
    encode_native_u64(&mut output, 72, state.deadline_runtime_remaining_ns);
    encode_native_u64(&mut output, 80, state.deadline_absolute_ns);
    encode_native_u64(&mut output, 88, state.deadline_replenishment_ns);
    encode_native_u32(&mut output, 96, state.deadline_admission_units);
    encode_native_u64(&mut output, 104, state.deadline_miss_count);
    encode_native_u64(&mut output, 112, state.deadline_overrun_count);
    if copy_to_user(&task, state_ptr, &output).is_err() {
        SchedulerControlResult::BadAddress.as_raw()
    } else {
        SchedulerControlResult::Ok.as_raw()
    }
}

#[cfg(test)]
mod scheduler_control_tests {
    use super::*;
    use crate::sched::scheduler::SchedulerAttrSnapshot;

    #[test_case]
    fn scheduler_attr_codec_uses_revised_deadline_cpu_offset() {
        let params = TaskDeadlineParams {
            runtime_ns: 4,
            deadline_ns: 10,
            period_ns: 10,
        };
        let mut bytes = [0u8; RAW_SCHEDULER_ATTR_V1_SIZE];
        write_scheduler_attr(
            &mut bytes,
            SchedulerAttrSnapshot {
                policy: SchedulerPolicy::Deadline { params, cpu_id: 3 },
                affinity: SchedulerAffinity::Mask(0b101),
                nice: -4,
                util_min: 512,
            },
        );

        assert_eq!(decode_native_u32(&bytes, 72), 3);
        assert_eq!(decode_native_u32(&bytes, 76), 0);
        assert!(bytes[80..128].iter().all(|byte| *byte == 0));
    }

    #[test_case]
    fn scheduler_mask_probe_metadata_preserves_pointer_and_reports_requirement() {
        let mut bytes = [0u8; RAW_SCHEDULER_ATTR_V1_SIZE];
        write_scheduler_mask_metadata(&mut bytes, 0x1234, 2, 16);

        assert_eq!(decode_native_u64(&bytes, 32), 0x1234);
        assert_eq!(decode_native_u32(&bytes, 40), 2);
        assert_eq!(decode_native_u32(&bytes, 44), 16);
    }
}

pub fn sys_sleep(trapframe: &mut Trapframe) -> usize {
    let nanosecs = crate::syscall::u64_arg(trapframe, 0);
    let task = mytask().unwrap();

    // Increment PC before sleeping to avoid infinite loop
    trapframe.increment_pc_next(&task);

    if task.sleep_interruptible_with_precision(
        trapframe,
        nanosecs,
        crate::timer::TimerPrecision::Normal,
    ) {
        0
    } else {
        usize::MAX
    }
}

/// Read the kernel monotonic clock.
///
/// Returns boot-relative monotonic time in nanoseconds. The value is derived
/// from the platform architected timer and is suitable for elapsed-time
/// measurement across scheduler migration on supported SMP platforms.
///
/// # Returns
///
/// Current monotonic time in nanoseconds since boot.
pub fn sys_monotonic_time(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);
    crate::syscall::u64_result(trapframe, crate::time::current_time_ns())
}

/// Read the kernel wall-clock (real) time.
///
/// Returns wall-clock nanoseconds since the Unix epoch. If neither an RTC
/// source nor userspace initialized it, returns the full `u64::MAX` sentinel.
///
/// # Returns
///
/// Wall-clock nanoseconds since the Unix epoch, or `u64::MAX` if unavailable.
pub fn sys_system_time(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);
    crate::syscall::u64_result(trapframe, crate::time::system_time_ns().unwrap_or(u64::MAX))
}

/// Apply an init-owned wall-clock update from a fixed-width Native ABI record.
pub fn sys_set_system_time(trapframe: &mut Trapframe) -> usize {
    use crate::library::std::usercopy::copy_from_user;
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);
    if task.get_thread_group_id() != 1 || trapframe.get_arg(1) != 24 {
        return SYSCALL_ERROR;
    }
    let mut bytes = [0u8; 24];
    if copy_from_user(&task, trapframe.get_arg(0), &mut bytes).is_err() {
        return SYSCALL_ERROR;
    }
    let version = u32::from_ne_bytes(bytes[0..4].try_into().unwrap());
    let reserved = u32::from_ne_bytes(bytes[4..8].try_into().unwrap());
    if version != 1 || reserved != 0 {
        return SYSCALL_ERROR;
    }
    let unix_ns = u64::from_ne_bytes(bytes[8..16].try_into().unwrap());
    let monotonic_ns = u64::from_ne_bytes(bytes[16..24].try_into().unwrap());
    match crate::time::set_system_time_at(unix_ns, monotonic_ns) {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERROR,
    }
}

/// Read cumulative system-wide CPU usage accounting.
///
/// # Arguments
/// * `trapframe.get_arg(0)` - pointer to a writable `CpuUsageInfo` buffer.
///
/// # Returns
/// `0` on success, or `usize::MAX` on copy failure.
pub fn sys_get_cpu_usage_info(trapframe: &mut Trapframe) -> usize {
    use crate::library::std::usercopy::copy_to_user;
    use crate::task::CpuUsageInfo;

    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);

    let snapshot = cpu_usage_snapshot();
    let total_time_ns = snapshot.busy_time_ns.saturating_add(snapshot.idle_time_ns);
    let usage_per_mille = if total_time_ns == 0 {
        0
    } else {
        ((snapshot.busy_time_ns as u128 * 1000) / total_time_ns as u128) as u32
    };
    let info = CpuUsageInfo {
        online_cpus: snapshot.online_cpus,
        busy_time_ns: snapshot.busy_time_ns,
        idle_time_ns: snapshot.idle_time_ns,
        total_time_ns,
        usage_per_mille,
        _reserved: 0,
    };

    let info_bytes = unsafe {
        core::slice::from_raw_parts(
            &info as *const CpuUsageInfo as *const u8,
            core::mem::size_of::<CpuUsageInfo>(),
        )
    };
    match copy_to_user(&task, trapframe.get_arg(0), info_bytes) {
        Ok(()) => 0,
        Err(_) => usize::MAX,
    }
}

/// Yield execution to the scheduler
///
/// This is a cooperative scheduling primitive similar to `sched_yield(2)`.
/// The calling task remains runnable, but allows another ready task to run.
///
/// # Returns
/// * `0` on success
pub fn sys_yield(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();

    // Increment PC before yielding to avoid re-executing the syscall on resume
    trapframe.increment_pc_next(&task);

    // FIFO yield rotates only among runnable peers at the same priority.
    task.fixed_priority.request_yield();
    schedule(trapframe);

    0
}

/// Exit all tasks in the thread group
///
/// This system call terminates all tasks with the same TGID (thread group).
/// It is similar to Linux's exit_group system call and is the proper way
/// for multi-threaded processes to exit.
///
/// # Arguments
/// * `trapframe.arg(0)` - Exit status code
///
/// # Returns
/// This function does not return on success (all tasks are terminated).
/// Returns `usize::MAX` (-1) on error.
///
/// # Behavior
/// - Terminates all tasks with the same TGID as the caller
/// - The calling task is set to Zombie/Terminated
/// - Other tasks in the group are forcefully terminated
pub fn sys_exit_group(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    task.vcpu.lock().store(trapframe);
    let exit_code = trapframe.get_arg(0) as i32;
    // The native C/Rust runtime reports abort as exit status 134. Preserve
    // its call site before deferred group teardown discards the user context.
    #[cfg(target_arch = "aarch64")]
    if exit_code == 134 {
        crate::println!(
            "[task-abort] task={} status=134 pc={:#x} lr={:#x} fp={:#x} sp={:#x}",
            task.get_id(),
            trapframe.elr,
            trapframe.regs.reg[30],
            trapframe.regs.reg[29],
            trapframe.sp,
        );
        let mut stack = [0u8; 256];
        if copy_from_user(&task, trapframe.sp as usize, &mut stack).is_ok() {
            for (index, word) in stack.chunks_exact(8).enumerate() {
                let value = u64::from_ne_bytes(word.try_into().unwrap());
                crate::println!("[task-abort] stack+{:#x}={:#x}", index * 8, value);
            }
        }
    }
    task.request_deferred_exit_group(exit_code);
    usize::MAX // -1 (If exit_group is successful, this will not be reached)
}

/// Register an ABI zone for a specific memory range
///
/// # Arguments
/// * `start` - Start address of the memory range
/// * `len` - Length of the memory range in bytes
/// * `abi_name_ptr` - Pointer to null-terminated ABI name string in user space
///
/// # Returns
/// * `0` on success
/// * `usize::MAX` (-1) on failure
pub fn sys_register_abi_zone(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let start = trapframe.get_arg(0);
    let len = trapframe.get_arg(1);
    let abi_name_ptr = trapframe.get_arg(2);

    trapframe.increment_pc_next(&task);

    // Parse the ABI name from user space
    let abi_name = match parse_c_string_from_userspace(&task, abi_name_ptr, MAX_ABI_LENGTH) {
        Ok(name) => name,
        Err(_) => {
            crate::println!("[syscall] Failed to parse ABI name from user space");
            return usize::MAX; // -1
        }
    };

    crate::println!(
        "[syscall] Registering ABI zone: start={:#x}, len={:#x}, abi={}",
        start,
        len,
        abi_name
    );

    // Instantiate the ABI module
    let abi = match crate::abi::AbiRegistry::instantiate(&abi_name) {
        Some(abi) => abi,
        None => {
            crate::println!("[syscall] ABI '{}' not found in registry", abi_name);
            return usize::MAX; // -1
        }
    };

    // Create the ABI zone
    let zone = crate::task::AbiZone {
        range: start..(start + len),
        abi,
    };

    // Insert into the task's ABI zones map
    // SAFETY: This is the currently executing task on this hart
    unsafe {
        task.abi_zones.get_mut().insert(start, zone);
    }

    crate::println!("[syscall] Successfully registered ABI zone");
    0
}

/// Unregister an ABI zone
///
/// # Arguments
/// * `start` - Start address of the memory range to unregister
///
/// # Returns
/// * `0` on success
/// * `usize::MAX` (-1) on failure (zone not found)
pub fn sys_unregister_abi_zone(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let start = trapframe.get_arg(0);

    trapframe.increment_pc_next(&task);

    crate::println!("[syscall] Unregistering ABI zone at start={:#x}", start);

    // Remove the ABI zone from the map
    // SAFETY: This is the currently executing task on this hart
    let result = unsafe { task.abi_zones.get_mut().remove(&start) };
    match result {
        Some(_) => {
            crate::println!("[syscall] Successfully unregistered ABI zone");
            0
        }
        None => {
            crate::println!("[syscall] ABI zone not found at start={:#x}", start);
            usize::MAX // -1
        }
    }
}

// Namespace creation flags (bit flags for smart control)
pub const NS_CREATE_TASK: usize = 0x01; // Create separate task namespace
pub const NS_CREATE_VFS: usize = 0x02; // Create separate VFS namespace
pub const NS_CREATE_NET: usize = 0x04; // Not supported; requests are rejected
pub const NS_CREATE_IPC: usize = 0x08; // Not supported; requests are rejected

// Syscall error return value
const SYSCALL_ERROR: usize = usize::MAX;

/// Create a new namespace for the current task (Scarlet-style smart syscall)
///
/// # Arguments
/// * `flags` - Bitfield specifying which namespaces to create (NS_CREATE_*)
/// * `name_ptr` - Pointer to C string with namespace name (optional, can be null)
///
/// # Returns
/// * `0` on success
/// * `SYSCALL_ERROR` (-1) on failure, including unsupported namespace flags
///
/// # Example
/// ```rust
/// // Create separate task and VFS namespaces
/// sys_create_namespace(NS_CREATE_TASK | NS_CREATE_VFS, "container1");
/// ```
pub fn sys_create_namespace(trapframe: &mut Trapframe) -> usize {
    use crate::task::namespace::TaskNamespace;

    let task = mytask().unwrap();
    let flags = trapframe.get_arg(0);
    let name_ptr = trapframe.get_arg(1);

    trapframe.increment_pc_next(&task);

    // Never claim isolation for namespace types that are not implemented.
    // Validate before creating any of the requested namespaces.
    if flags & !(NS_CREATE_TASK | NS_CREATE_VFS) != 0 {
        return SYSCALL_ERROR;
    }

    // A running thread group cannot be split into inconsistent PID spaces.
    if flags & NS_CREATE_TASK != 0 && !task.can_replace_exec_image() {
        return SYSCALL_ERROR;
    }

    // Parse namespace name (optional)
    let name = if name_ptr == 0 {
        alloc::format!("ns_{}", task.get_id())
    } else {
        match parse_c_string_from_userspace(&task, name_ptr, 64) {
            Ok(s) => s,
            Err(_) => {
                crate::println!("[syscall] Failed to parse namespace name");
                return SYSCALL_ERROR;
            }
        }
    };

    let prepared_fs = if flags & NS_CREATE_VFS != 0 {
        match task.prepare_mount_namespace() {
            Ok(prepared) => Some(prepared),
            Err(_) => return SYSCALL_ERROR,
        }
    } else {
        None
    };

    if flags & NS_CREATE_TASK != 0 {
        let new_task_ns = TaskNamespace::new_child(task.get_namespace().clone(), name);
        task.set_namespace(new_task_ns);
    }
    if let Some((namespace, fs)) = prepared_fs {
        task.install_mount_namespace(namespace, fs);
    }

    0
}

/// Request final platform poweroff or reboot from the init thread group.
///
/// This is the final hardware request, not a filesystem durability barrier.
/// Peripheral and reaper workers must remain schedulable until the platform
/// callback completes (a PMIC may require I2C). Removing live tasks from run
/// queues neither terminates them nor closes their files, and can strand locks.
/// Userspace is responsible for coordinating process cleanup before this call.
/// Returns SYSCALL_ERROR for a non-init caller or an invalid operation.
pub fn sys_shutdown(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);
    if task.get_thread_group_id() != 1 {
        crate::println!("[SHUTDOWN] Rejected: tgid={}", task.get_thread_group_id());
        return SYSCALL_ERROR;
    }
    match trapframe.get_arg(0) {
        0 => {
            crate::println!("[SHUTDOWN] Powering off...");
            crate::system_power::transition(crate::system_power::Action::PowerOff)
        }
        1 => {
            crate::println!("[SHUTDOWN] Rebooting...");
            crate::system_power::transition(crate::system_power::Action::Restart)
        }
        // Power off with an exit status in the second argument.
        2 => match u8::try_from(trapframe.get_arg(1)) {
            Ok(status) => {
                crate::println!("[SHUTDOWN] Powering off with status {}...", status);
                crate::system_power::power_off_with_status(status)
            }
            Err(_) => SYSCALL_ERROR,
        },
        _ => SYSCALL_ERROR,
    }
}

fn task_info_ids() -> alloc::vec::Vec<usize> {
    get_task_pool().task_ids_snapshot()
}

/// Return the number of tasks currently visible to the caller.
///
/// # Arguments
/// None.
///
/// # Returns
/// The number of tasks in the system.
pub fn sys_get_task_info_count(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);
    #[cfg(feature = "sync-debug")]
    if task.get_thread_group_id() == 1 {
        crate::emergency_println!("[power-trace] init task-count enter");
    }
    let count = task_info_ids().len();
    #[cfg(feature = "sync-debug")]
    if task.get_thread_group_id() == 1 {
        crate::emergency_println!("[power-trace] init task-count result={}", count);
    }
    count
}

/// Populate a user-supplied buffer with [`crate::task::TaskInfo`] snapshots.
///
/// # Arguments
/// * `trapframe.get_arg(0)` — pointer to a user buffer of `TaskInfo` slots.
/// * `trapframe.get_arg(1)` — capacity of the buffer (number of slots).
///
/// # Returns
/// The number of `TaskInfo` entries actually written.  If the buffer is
/// smaller than the total number of tasks, only the first `capacity` entries
/// are written and the return value equals `capacity`.  The caller can
/// compare against `GetTaskInfoCount` to detect truncation.
pub fn sys_get_task_info_list(trapframe: &mut Trapframe) -> usize {
    use crate::library::std::usercopy::copy_to_user;
    use crate::task::TaskInfo;
    use core::sync::atomic::Ordering;

    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);

    let buf_ptr = trapframe.get_arg(0);
    let capacity = trapframe.get_arg(1);
    let caller_namespace = task.get_namespace();
    #[cfg(feature = "sync-debug")]
    if task.get_thread_group_id() == 1 {
        crate::emergency_println!("[power-trace] init task-list enter");
    }

    // Scheduler queues omit tasks that are blocked while waiting for a lock,
    // binder reply, futex or signal. The task-info ABI promises a snapshot of
    // every active task, so enumerate the task pool rather than run queues.
    let ids = task_info_ids();
    let count = core::cmp::min(capacity, ids.len());
    let now_ns = crate::time::current_time_ns();
    #[cfg(feature = "sync-debug")]
    let trace_active = {
        static LAST_TRACE: crate::sync::diagnostic::ReportInterval =
            crate::sync::diagnostic::ReportInterval::new();
        task.get_thread_group_id() == 1
            && now_ns >= 500_000_000
            && LAST_TRACE.try_claim(now_ns, 500_000_000)
    };
    let mut written = 0;

    for task_id in ids.iter().take(count) {
        let Some(target) = get_task_by_id(*task_id) else {
            continue;
        };

        // Resolve namespace-local PID/PPID.
        let pid = caller_namespace.resolve_local_id(*task_id).unwrap_or(0);
        let ppid = match target.get_parent_id() {
            Some(parent_global) => caller_namespace
                .resolve_local_id(parent_global)
                .unwrap_or(0),
            None => 0,
        };

        let state_u8 = target.state.load(Ordering::SeqCst).to_u8();
        let task_type_u8 = match target.task_type {
            super::TaskType::Kernel => 0,
            super::TaskType::User => 1,
        };
        let last_cpu = target.last_cpu.load(Ordering::SeqCst);
        let cpu_id = u8::try_from(last_cpu).unwrap_or(u8::MAX);

        let exit_status = target.exit_status.load(Ordering::SeqCst);

        let tgid = caller_namespace
            .resolve_local_id(target.get_thread_group_id())
            .unwrap_or(0);

        let mut name = [0u8; 64];
        {
            let task_name = target.name.read();
            let bytes = task_name.as_bytes();
            let len = core::cmp::min(bytes.len(), TaskInfo::NAME_CAP);
            name[..len].copy_from_slice(&bytes[..len]);
            // name[len] is already 0
        }

        let info = TaskInfo {
            pid,
            ppid,
            state: state_u8,
            task_type: task_type_u8,
            cpu_id,
            _reserved: 0,
            exit_status,
            tgid,
            name,
            cpu_time_ns: target.cpu_time_snapshot_ns(now_ns),
            sched_util_avg: target.sched_util_avg_snapshot(now_ns),
            sched_util_min: target.sched_util_min(),
            sched_required_capacity: crate::sched::scheduler::task_required_capacity_snapshot(
                &target, now_ns,
            ),
            core_preference: target.core_preference().to_u8(),
            _reserved2: [0; 3],
            sched_migration_count: target.sched_migration_count(),
            sched_nice: target.nice(),
            sched_weight: target.sched_weight(),
            sched_vruntime: target.sched_vruntime(),
            sched_deadline: target.sched_deadline(),
        };

        #[cfg(feature = "sync-debug")]
        if trace_active && task_type_u8 == 1 && tgid != 1 && !matches!(state_u8, 5 | 6) {
            let execution = target.execution_debug_snapshot();
            let length = name.iter().position(|&b| b == 0).unwrap_or(name.len());
            crate::emergency_println!(
                "[power-trace] live now={} pid={} tgid={} state={} cpu={} syscall={} active={} pc={:#x} pending={} name={}",
                now_ns,
                pid,
                tgid,
                state_u8,
                cpu_id,
                execution.syscall_number,
                execution.syscall_active,
                execution.observed_pc,
                target.has_pending_process_control(),
                core::str::from_utf8(&name[..length]).unwrap_or("?")
            );
        }

        let info_bytes = unsafe {
            core::slice::from_raw_parts(
                &info as *const TaskInfo as *const u8,
                core::mem::size_of::<TaskInfo>(),
            )
        };
        let dest = buf_ptr + written * core::mem::size_of::<TaskInfo>();
        // Best-effort: skip on copy error.
        if copy_to_user(&task, dest, info_bytes).is_ok() {
            written += 1;
        }
    }

    #[cfg(feature = "sync-debug")]
    if task.get_thread_group_id() == 1 {
        crate::emergency_println!("[power-trace] init task-list result={}", written);
    }
    written
}

/// Return lock-free execution diagnostics for every thread in a process.
///
/// The selector may name either a process leader or one of its threads. The
/// returned entries cover all members of the selected thread group visible in
/// the caller's task namespace. This syscall is available only with the
/// `sync-debug` kernel feature.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Namespace-local PID or TID selector.
/// * `trapframe.get_arg(1)` - Pointer to a `TaskDebugInfo` output array.
/// * `trapframe.get_arg(2)` - Number of entries available in the array.
/// * `trapframe.get_arg(3)` - Expected size of one `TaskDebugInfo` entry.
///
/// # Returns
///
/// With a zero capacity, the required entry count. Otherwise, the number of
/// entries written. Returns `usize::MAX` when unavailable or invalid.
pub fn sys_get_task_debug_info(trapframe: &mut Trapframe) -> usize {
    let caller = mytask().unwrap();
    let selector = trapframe.get_arg(0);
    let buf_ptr = trapframe.get_arg(1);
    let capacity = trapframe.get_arg(2);
    let entry_size = trapframe.get_arg(3);
    trapframe.increment_pc_next(&caller);

    #[cfg(not(feature = "sync-debug"))]
    {
        let _ = (selector, buf_ptr, capacity, entry_size);
        usize::MAX
    }

    #[cfg(feature = "sync-debug")]
    {
        use crate::task::{
            TASK_DEBUG_FLAG_DEADLINE, TASK_DEBUG_FLAG_DEADLINE_THROTTLED,
            TASK_DEBUG_FLAG_DEADLINE_UNAVAILABLE, TASK_DEBUG_FLAG_PC_PRIVILEGED,
            TASK_DEBUG_FLAG_PC_VALID, TASK_DEBUG_FLAG_SOFTWARE_TIMER_ARMED,
            TASK_DEBUG_FLAG_SYSCALL_ACTIVE, TASK_DEBUG_FLAG_SYSCALL_VALID,
            TASK_DEBUG_INFO_VERSION_V1, TaskDebugInfo, TaskType,
        };
        use core::sync::atomic::Ordering;

        if selector == 0 || entry_size != core::mem::size_of::<TaskDebugInfo>() {
            return usize::MAX;
        }
        let namespace = caller.get_namespace();
        let Some(selected_global_id) = namespace.resolve_global_id(selector) else {
            return usize::MAX;
        };
        let Some(selected) = get_task_by_id(selected_global_id) else {
            return usize::MAX;
        };
        let target_tgid = selected.get_thread_group_id();
        let local_tgid = namespace.resolve_local_id(target_tgid).unwrap_or(0);

        let targets: Vec<_> = task_info_ids()
            .into_iter()
            .filter_map(|global_id| {
                let local_pid = namespace.resolve_local_id(global_id)?;
                let target = get_task_by_id(global_id)?;
                (target.get_thread_group_id() == target_tgid).then_some((target, local_pid))
            })
            .collect();
        if capacity == 0 {
            return targets.len();
        }
        if buf_ptr == 0 {
            return usize::MAX;
        }

        let now_ns = crate::time::current_time_ns();
        let mut written = 0usize;
        for (target, local_pid) in targets.into_iter().take(capacity) {
            let execution = target.execution_debug_snapshot();
            let mut flags = 0u32;
            if execution.observed_pc != 0 {
                flags |= TASK_DEBUG_FLAG_PC_VALID;
            }
            if execution.observed_pc_privileged {
                flags |= TASK_DEBUG_FLAG_PC_PRIVILEGED;
            }
            if execution.syscall_number != u64::MAX {
                flags |= TASK_DEBUG_FLAG_SYSCALL_VALID;
            }
            if execution.syscall_active {
                flags |= TASK_DEBUG_FLAG_SYSCALL_ACTIVE;
            }
            match target.try_deadline_debug_state() {
                Some((enabled, throttled)) => {
                    if enabled {
                        flags |= TASK_DEBUG_FLAG_DEADLINE;
                    }
                    if throttled {
                        flags |= TASK_DEBUG_FLAG_DEADLINE_THROTTLED;
                    }
                }
                None => flags |= TASK_DEBUG_FLAG_DEADLINE_UNAVAILABLE,
            }
            if target.has_software_timers() {
                flags |= TASK_DEBUG_FLAG_SOFTWARE_TIMER_ARMED;
            }

            let mut info = TaskDebugInfo {
                size: core::mem::size_of::<TaskDebugInfo>() as u32,
                version: TASK_DEBUG_INFO_VERSION_V1,
                state: target.state.load(Ordering::Acquire).to_u8(),
                task_type: match target.task_type {
                    TaskType::Kernel => 0,
                    TaskType::User => 1,
                },
                flags,
                cpu_id: u32::try_from(target.last_cpu.load(Ordering::Relaxed)).unwrap_or(u32::MAX),
                pid: local_pid as u64,
                tgid: local_tgid as u64,
                observed_pc: execution.observed_pc,
                syscall_number: execution.syscall_number,
                syscall_pc: execution.syscall_pc,
                cpu_time_ns: target.cpu_time_snapshot_ns(now_ns),
            };
            if caller
                .execution_restrictions
                .read()
                .kernel_addresses_hidden()
            {
                crate::shield::information::redact_task(&mut info);
            }
            let Some(offset) = written.checked_mul(entry_size) else {
                return usize::MAX;
            };
            let Some(destination) = buf_ptr.checked_add(offset) else {
                return usize::MAX;
            };
            let bytes = unsafe {
                core::slice::from_raw_parts(
                    &info as *const TaskDebugInfo as *const u8,
                    core::mem::size_of::<TaskDebugInfo>(),
                )
            };
            if copy_to_user(&caller, destination, bytes).is_err() {
                return usize::MAX;
            }
            written += 1;
        }
        written
    }
}

/// Return a lock-free diagnostic snapshot for one logical CPU.
///
/// This syscall is available only with the `sync-debug` kernel feature. It
/// samples atomic scheduler, timer, and breadcrumb state without taking locks,
/// allowing a surviving CPU to inspect another CPU that has stopped making
/// progress.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Logical CPU ID to inspect.
/// * `trapframe.get_arg(1)` - Pointer to a `CpuDebugInfo` output entry.
/// * `trapframe.get_arg(2)` - Expected size of the `CpuDebugInfo` entry.
///
/// # Returns
///
/// Zero on success, or `usize::MAX` when unavailable or invalid.
pub fn sys_get_cpu_debug_info(trapframe: &mut Trapframe) -> usize {
    let caller = mytask().unwrap();
    let cpu_id = trapframe.get_arg(0);
    let buf_ptr = trapframe.get_arg(1);
    let entry_size = trapframe.get_arg(2);
    trapframe.increment_pc_next(&caller);

    #[cfg(not(feature = "sync-debug"))]
    {
        let _ = (cpu_id, buf_ptr, entry_size);
        usize::MAX
    }

    #[cfg(feature = "sync-debug")]
    {
        use crate::task::{
            CPU_DEBUG_FLAG_CURRENT_TASK_VALID, CPU_DEBUG_FLAG_IDLE,
            CPU_DEBUG_FLAG_PENDING_RESCHEDULE, CPU_DEBUG_FLAG_TIMER_ARMED,
            CPU_DEBUG_INFO_VERSION_V1, CpuDebugInfo,
        };

        if buf_ptr == 0 || entry_size != core::mem::size_of::<CpuDebugInfo>() {
            return usize::MAX;
        }
        let Ok(cpu_id_u32) = u32::try_from(cpu_id) else {
            return usize::MAX;
        };
        let Some(timer_irq_count) = crate::timer::timer_irq_count(cpu_id) else {
            return usize::MAX;
        };
        let Some(timer_deadline_ns) = crate::timer::timer_programmed_deadline_ns(cpu_id) else {
            return usize::MAX;
        };
        let Some(breadcrumb) = crate::breadcrumb::snapshot(cpu_id) else {
            return usize::MAX;
        };
        let Some(scheduler) = crate::sched::scheduler::diagnostic_snapshot(cpu_id) else {
            return usize::MAX;
        };

        let current_task_id = if scheduler.current_task_id == 0 {
            0
        } else {
            caller
                .get_namespace()
                .resolve_local_id(scheduler.current_task_id)
                .unwrap_or(0)
        };
        let mut flags = 0u16;
        if current_task_id != 0 {
            flags |= CPU_DEBUG_FLAG_CURRENT_TASK_VALID;
        }
        if scheduler.is_idle {
            flags |= CPU_DEBUG_FLAG_IDLE;
        }
        if scheduler.pending_reschedule {
            flags |= CPU_DEBUG_FLAG_PENDING_RESCHEDULE;
        }
        if timer_deadline_ns != 0 {
            flags |= CPU_DEBUG_FLAG_TIMER_ARMED;
        }

        let mut info = CpuDebugInfo {
            size: core::mem::size_of::<CpuDebugInfo>() as u32,
            version: CPU_DEBUG_INFO_VERSION_V1,
            flags,
            cpu_id: cpu_id_u32,
            reserved: breadcrumb.sequence as u32,
            current_task_id: current_task_id as u64,
            timer_irq_count,
            breadcrumb_phase: breadcrumb.phase,
            breadcrumb_aux: breadcrumb.aux,
            breadcrumb_aux2: breadcrumb.aux2,
            timer_deadline_ns,
        };
        if caller
            .execution_restrictions
            .read()
            .kernel_addresses_hidden()
        {
            crate::shield::information::redact_cpu(&mut info);
        }
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &info as *const CpuDebugInfo as *const u8,
                core::mem::size_of::<CpuDebugInfo>(),
            )
        };
        if copy_to_user(&caller, buf_ptr, bytes).is_err() {
            return usize::MAX;
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::{process_control_for_signal, task_info_ids};

    #[cfg(feature = "sync-debug")]
    #[test_case]
    fn task_debug_info_count_includes_blocked_threads_outside_run_queues() {
        use crate::arch::Trapframe;
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::library::std::usercopy::copy_to_user;
        use crate::sched::scheduler::{get_all_task_ids, get_task_by_id, register_task, reset};
        use crate::task::{BlockedType, Task, TaskDebugInfo, TaskState, TaskType};

        reset();
        let leader_id = register_task(Task::new("DebugLeader".into(), 0, TaskType::Kernel));
        let leader = get_task_by_id(leader_id).unwrap();
        let mut member = Task::new("DebugBlocked".into(), 0, TaskType::Kernel);
        member.set_thread_group_id(leader_id);
        member.set_state(TaskState::Blocked(BlockedType::Interruptible));
        let member_id = register_task(member);
        let member = get_task_by_id(member_id).unwrap();
        register_task(Task::new("OtherProcess".into(), 0, TaskType::Kernel));
        assert!(!get_all_task_ids().contains(&member_id));
        crate::task::set_mock_current_task(leader.clone());
        // RISC-V advances the syscall PC by fetching the calling instruction.
        let code = USER_STACK_END - PAGE_SIZE;
        leader.allocate_stack_pages(code, 1).unwrap();
        for index in 0..2 {
            copy_to_user(&leader, code + index * 4, &0x73u32.to_ne_bytes()).unwrap();
        }
        let mut frame = Trapframe::new();
        frame.set_pc(code as u64);
        frame.set_arg(2, 0);
        frame.set_arg(3, core::mem::size_of::<TaskDebugInfo>());
        // Selecting either member must return the full thread group.
        for selector in [leader.get_namespace_id(), member.get_namespace_id()] {
            frame.set_arg(0, selector);
            assert_eq!(super::sys_get_task_debug_info(&mut frame), 2);
        }
        crate::task::clear_mock_current_task();
        drop(member);
        drop(leader);
        reset();
    }

    #[test_case]
    fn task_info_snapshot_keeps_blocked_tasks_outside_run_queues() {
        use crate::sched::scheduler::{
            get_task_by_id, register_task, remove_task_from_queues, reset,
        };
        use crate::task::{BlockedType, Task, TaskState, TaskType};
        use alloc::string::ToString;
        use core::sync::atomic::Ordering;

        reset();
        let id = register_task(Task::new(
            "BlockedTaskInfo".to_string(),
            1,
            TaskType::Kernel,
        ));
        let target = get_task_by_id(id).unwrap();
        target.state.store(
            TaskState::Blocked(BlockedType::Interruptible),
            Ordering::SeqCst,
        );
        remove_task_from_queues(id);
        assert!(task_info_ids().contains(&id));
        drop(target);
        reset();
    }
    use crate::ipc::event::ProcessControlType;

    #[test_case]
    fn wait_child_tells_exits_signals_and_stops_apart_and_waitpid_is_unchanged() {
        use crate::arch::Trapframe;
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::library::std::usercopy::{copy_from_user, copy_to_user};
        use crate::sched::scheduler::{
            add_task, finalize_zombie, get_task_by_id, register_online_cpu, reset,
        };
        use crate::task::{INIT_TASK_ID, Task, TaskState, new_user_task};
        use alloc::string::ToString;
        use alloc::sync::Arc;
        use scarlet_abi::wait::WaitStatus;

        reset();
        register_online_cpu(0);
        let mut init = new_user_task("Init".to_string(), 0);
        init.init();
        assert_eq!(add_task(init, 0), INIT_TASK_ID);
        let mut parent = new_user_task("WaitParent".to_string(), 0);
        parent.init();
        let parent_id = add_task(parent, 0);
        let parent = get_task_by_id(parent_id).unwrap();
        // RISC-V advances the syscall PC by fetching the calling instruction.
        // The top page of the stack init() mapped holds it and the status.
        let code = USER_STACK_END - PAGE_SIZE;
        for index in 0..8 {
            copy_to_user(&parent, code + index * 4, &0x73u32.to_ne_bytes()).unwrap();
        }
        let status_at = code + PAGE_SIZE / 2;
        crate::task::set_mock_current_task(parent.clone());

        // Every child handle drops with this block, before the pool resets.
        {
            let child = |name: &str| -> (usize, Arc<Task>) {
                let mut child = new_user_task(name.to_string(), 0);
                child.init();
                let id = add_task(child, 0);
                let child = get_task_by_id(id).unwrap();
                assert!(parent.adopt_registered_child(&child));
                (id, child)
            };
            let exited = |id: usize, child: &Task, status: i32, signal: Option<u8>| {
                child.set_exit_status(status);
                if let Some(signal) = signal {
                    child.mark_signal_termination(signal);
                }
                child.set_state(TaskState::Zombie);
                finalize_zombie(id, Some(parent_id));
            };
            // Wait with `handler` and return its result and the eight bytes at
            // the status address, which start out as 0xaa.
            let wait = |handler: fn(&mut Trapframe) -> usize, id: usize, options: usize| {
                copy_to_user(&parent, status_at, &[0xaa; 8]).unwrap();
                let mut frame = Trapframe::new();
                frame.set_pc(code as u64);
                frame.set_arg(0, parent.get_namespace().resolve_local_id(id).unwrap());
                frame.set_arg(1, status_at);
                frame.set_arg(2, options);
                let result = handler(&mut frame);
                assert_eq!(result, parent.get_namespace().resolve_local_id(id).unwrap());
                let mut bytes = [0u8; 8];
                copy_from_user(&parent, status_at, &mut bytes).unwrap();
                bytes
            };
            let record = |bytes: [u8; 8]| WaitStatus::decode(&bytes);
            let legacy = |bytes: [u8; 8]| {
                // Syscall 5 writes four bytes and leaves the rest alone.
                assert_eq!(bytes[4..], [0xaa; 4]);
                i32::from_ne_bytes(bytes[..4].try_into().unwrap())
            };
            const NOHANG_AND_STOPS: usize = 0x3;

            let (id, task) = child("Stopped");
            task.mark_stopped(20);
            assert_eq!(
                record(wait(super::sys_wait_child, id, NOHANG_AND_STOPS)),
                Some(WaitStatus::Stopped(20))
            );
            let (id, task) = child("StoppedLegacy");
            task.mark_stopped(20);
            assert_eq!(legacy(wait(super::sys_waitpid, id, NOHANG_AND_STOPS)), 0x7f);

            let (id, task) = child("Exit127");
            exited(id, &task, 127, None);
            assert_eq!(
                record(wait(super::sys_wait_child, id, 0)),
                Some(WaitStatus::Exited(127))
            );
            let (id, task) = child("Exit127Legacy");
            exited(id, &task, 127, None);
            assert_eq!(legacy(wait(super::sys_waitpid, id, 0)), 127);

            let (id, task) = child("Killed");
            exited(id, &task, 137, Some(9));
            assert_eq!(
                record(wait(super::sys_wait_child, id, 0)),
                Some(WaitStatus::Signaled(9))
            );
            let (id, task) = child("KilledLegacy");
            exited(id, &task, 137, Some(9));
            assert_eq!(legacy(wait(super::sys_waitpid, id, 0)), 137);
        }
        crate::task::clear_mock_current_task();
        drop(parent);
        reset();
    }

    #[test_case]
    fn native_kill_signal_mapping_covers_force_and_job_control() {
        assert_eq!(
            process_control_for_signal(9),
            Some(ProcessControlType::Kill)
        );
        assert_eq!(
            process_control_for_signal(15),
            Some(ProcessControlType::Terminate)
        );
        assert_eq!(
            process_control_for_signal(19),
            Some(ProcessControlType::Stop)
        );
        assert_eq!(process_control_for_signal(99), None);
    }
}
