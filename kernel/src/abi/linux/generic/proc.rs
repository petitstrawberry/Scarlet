use alloc::{string::String, sync::Arc, vec, vec::Vec};

use crate::task::INIT_TASK_ID;
use crate::{
    abi::linux::generic::{LinuxAbi, errno, signal::LinuxSignal},
    arch::Trapframe,
    library::std::usercopy::{copy_from_user, copy_to_user},
    sched::scheduler::{
        get_all_task_ids, get_task_by_id, online_cpu_mask, schedule, update_task_nice,
    },
    task::{CloneFlags, ExitStatusPolicy, SCHED_NICE_MAX, SCHED_NICE_MIN, Task, mytask},
};

// /// VFS v2 helper function for path absolutization
// /// TODO: Move this to a shared helper module when VFS v2 provides public API
// fn to_absolute_path_v2(task: &crate::task::Task, path: &str) -> Result<String, ()> {
//     if path.starts_with('/') {
//         Ok(path.to_string())
//     } else {
//         let cwd = task.cwd.clone().ok_or(())?;
//         let mut absolute_path = cwd;
//         if !absolute_path.ends_with('/') {
//             absolute_path.push('/');
//         }
//         absolute_path.push_str(path);
//         // Simple normalization (removes "//", ".", etc.)
//         let mut components = alloc::vec::Vec::new();
//         for comp in absolute_path.split('/') {
//             match comp {
//                 "" | "." => {},
//                 ".." => { components.pop(); },
//                 _ => components.push(comp),
//             }
//         }
//         Ok("/".to_string() + &components.join("/"))
//     }
// }

// /// Helper function to replace the missing get_path_str function
// /// TODO: This should be moved to a shared helper when VFS v2 provides public API
// fn get_path_str_v2(ptr: *const u8) -> Result<String, ()> {
//     const MAX_PATH_LENGTH: usize = 128;
//     cstring_to_string(ptr, MAX_PATH_LENGTH).map(|(s, _)| s).map_err(|_| ())
// }

// pub fn sys_fork(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
//     let parent_task = mytask().unwrap();

//     trapframe.increment_pc_next(parent_task); /* Increment the program counter */
//     /* Save the trapframe to the task before cloning */
//     parent_task.vcpu.lock().store(trapframe);

//     /* Clone the task */
//     match parent_task.clone_task(CloneFlags::default()) {
//         Ok(mut child_task) => {
//             let child_id = child_task.get_id();
//             child_task.vcpu.regs.reg[10] = 0; /* Set the return value (a0) to 0 in the child proc */
//             get_scheduler().add_task(child_task, get_cpu().get_cpuid());
//             /* Return the child task ID as pid to the parent proc */
//             child_id
//         },
//         Err(_) => {
//             usize::MAX /* Return -1 on error */
//         }
//     }
// }

pub fn sys_set_tid_address(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let tid_ptr = trapframe.get_arg(0);

    let tid_opt = (tid_ptr != 0).then_some(tid_ptr);
    abi.thread_state_mut().clear_child_tid_ptr = tid_opt;
    task.set_linux_clear_child_tid(tid_opt);

    trapframe.increment_pc_next(&task);

    // Return current task namespace ID (Linux TID visible to user space)
    task.get_namespace_id()
}

/// Record a thread exit request for the normal scheduler/trap path.
pub(crate) fn request_exit(task: &Task, status: i32) {
    task.request_deferred_exit(status);
}

/// Record a thread-group exit request for the normal scheduler/trap path.
pub(crate) fn request_exit_group(task: &Task, status: i32) {
    task.request_deferred_exit_group(status);
}

pub fn sys_exit(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    task.vcpu.lock().store(trapframe);
    let exit_code = trapframe.get_arg(0) as i32;

    request_exit(&task, exit_code);
    usize::MAX
}

pub fn sys_exit_group(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    task.vcpu.lock().store(trapframe);
    let exit_code = trapframe.get_arg(0) as i32;
    request_exit_group(&task, exit_code);
    usize::MAX
}

pub fn sys_set_robust_list(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let head = trapframe.get_arg(0);
    let len = trapframe.get_arg(1);

    let head_opt = (head != 0).then_some(head);
    let state = abi.thread_state_mut();
    state.robust_list_head = head_opt;
    state.robust_list_len = len as usize;

    trapframe.increment_pc_next(&task);

    0
}

pub fn sys_unshare(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let flags = trapframe.get_arg(0);

    trapframe.increment_pc_next(&task);

    unshare(&task, flags).map_or_else(errno::to_result, |_| 0)
}

/// Apply the supported `unshare(2)` flags to `task`.
///
/// `CLONE_NEWNET` gives the task a fresh network domain holding only
/// loopback. Every flag is checked before any namespace changes.
pub(crate) fn unshare(task: &Task, flags: usize) -> Result<(), usize> {
    const CLONE_NEWNET: usize = 0x4000_0000;
    let filesystem = flags & !CLONE_NEWNET;
    if flags & CLONE_NEWNET != 0 {
        #[cfg(not(feature = "network"))]
        {
            let _ = (task, filesystem);
            return Err(errno::EOPNOTSUPP);
        }
        #[cfg(feature = "network")]
        {
            validate_filesystem_unshare(task, filesystem)?;
            if !crate::shield::authorization::permits_management(
                task,
                crate::shield::authorization::Management::Network,
            ) {
                return Err(errno::EPERM);
            }
        }
    }
    unshare_filesystem(task, filesystem)?;
    #[cfg(feature = "network")]
    if flags & CLONE_NEWNET != 0 {
        task.set_network(crate::network::NetworkManager::new_domain());
    }
    Ok(())
}

fn validate_filesystem_unshare(task: &Task, flags: usize) -> Result<(), usize> {
    const CLONE_FS: usize = 0x200;
    const CLONE_NEWNS: usize = 0x20000;
    if flags & !(CLONE_FS | CLONE_NEWNS) != 0 {
        return Err(errno::EOPNOTSUPP);
    }
    if flags & CLONE_NEWNS != 0
        && !task
            .credentials
            .read()
            .permits(crate::shield::identity::MANAGE_MOUNTS)
    {
        return Err(errno::EPERM);
    }
    Ok(())
}

pub(crate) fn unshare_filesystem(task: &Task, flags: usize) -> Result<(), usize> {
    const CLONE_FS: usize = 0x200;
    const CLONE_NEWNS: usize = 0x20000;
    validate_filesystem_unshare(task, flags)?;
    if flags & CLONE_NEWNS != 0 {
        let (namespace, fs) = task.prepare_mount_namespace().map_err(|_| errno::ENOMEM)?;
        task.install_mount_namespace(namespace, fs);
    } else if flags & CLONE_FS != 0 {
        let fs = task.get_vfs().ok_or(errno::EIO)?;
        task.set_vfs(crate::fs::VfsManager::clone_with_shared_mount_namespace(
            &fs,
        ));
    }
    Ok(())
}

const LINUX_CPU_MASK_SIZE: usize = core::mem::size_of::<usize>();
const PRIO_PROCESS: usize = 0;
const PRIO_PGRP: usize = 1;
const PRIO_USER: usize = 2;

fn cpu_mask_from_bytes(bytes: [u8; LINUX_CPU_MASK_SIZE]) -> usize {
    usize::from_ne_bytes(bytes)
}

fn linux_raw_priority(nice: i32) -> usize {
    (20 - nice) as usize
}

fn is_linux_scheduler_target(task: &Task) -> bool {
    task.is_application()
}

fn resolve_task_pid(caller: &Task, pid: usize) -> Result<Arc<Task>, usize> {
    let global_id = if pid == 0 {
        caller.get_id()
    } else {
        caller
            .get_namespace()
            .resolve_global_id(pid)
            .ok_or(errno::ESRCH)?
    };
    get_task_by_id(global_id)
        .filter(|task| is_linux_scheduler_target(task))
        .ok_or(errno::ESRCH)
}

fn priority_targets(caller: &Task, which: usize, who: usize) -> Result<Vec<Arc<Task>>, usize> {
    if which == PRIO_PROCESS {
        return resolve_task_pid(caller, who).map(|task| alloc::vec![task]);
    }

    let namespace = caller.get_namespace();
    let process_group_id = if which == PRIO_PGRP {
        Some(if who == 0 {
            caller.get_process_group_id()
        } else {
            namespace.resolve_global_id(who).ok_or(errno::ESRCH)?
        })
    } else if which == PRIO_USER {
        if who != 0 {
            return Err(errno::ESRCH);
        }
        None
    } else {
        return Err(errno::EINVAL);
    };

    let targets: Vec<_> = get_all_task_ids()
        .into_iter()
        .filter_map(get_task_by_id)
        .filter(|task| is_linux_scheduler_target(task))
        .filter(|task| namespace.resolve_local_id(task.get_id()).is_some())
        .filter(|task| {
            process_group_id.is_none_or(|group_id| task.get_process_group_id() == group_id)
        })
        .collect();
    if targets.is_empty() {
        Err(errno::ESRCH)
    } else {
        Ok(targets)
    }
}

/// Set a Linux thread's allowed CPU mask.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - Namespace-local thread ID, or zero for the caller.
/// * `trapframe.arg(1)` - Number of bytes supplied at the mask pointer.
/// * `trapframe.arg(2)` - Userspace pointer to the CPU mask.
///
/// # Returns
///
/// Zero on success or a negated Linux errno.
pub fn sys_sched_setaffinity(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let caller = mytask().unwrap();
    let pid = trapframe.get_arg(0);
    let cpusetsize = trapframe.get_arg(1);
    let mask_ptr = trapframe.get_arg(2);
    trapframe.increment_pc_next(&caller);

    if cpusetsize == 0 {
        return errno::to_result(errno::EINVAL);
    }
    let target = match resolve_task_pid(&caller, pid) {
        Ok(target) => target,
        Err(error) => return errno::to_result(error),
    };
    if target.deadline_enabled() {
        return errno::to_result(errno::EBUSY);
    }
    let mut mask_bytes = [0u8; LINUX_CPU_MASK_SIZE];
    let bytes_to_copy = cpusetsize.min(LINUX_CPU_MASK_SIZE);
    if copy_from_user(&caller, mask_ptr, &mut mask_bytes[..bytes_to_copy]).is_err() {
        return errno::to_result(errno::EFAULT);
    }

    let mask = cpu_mask_from_bytes(mask_bytes) & online_cpu_mask() as usize;
    if mask == 0 {
        return errno::to_result(errno::EINVAL);
    }
    if caller.credentials.read().identity().principal
        != target.credentials.read().identity().principal
        && !caller
            .credentials
            .read()
            .permits(crate::shield::identity::MANAGE_RESOURCES)
    {
        return errno::to_result(errno::EPERM);
    }
    if crate::task::resource_group::set_task_affinity(&target, mask).is_err() {
        return errno::to_result(errno::EINVAL);
    }
    if target.get_id() == caller.get_id() {
        schedule(trapframe);
    }
    0
}

/// Return a Linux thread's effective allowed CPU mask.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - Namespace-local thread ID, or zero for the caller.
/// * `trapframe.arg(1)` - Size of the destination CPU mask in bytes.
/// * `trapframe.arg(2)` - Userspace destination pointer.
///
/// # Returns
///
/// The number of mask bytes written or a negated Linux errno.
pub fn sys_sched_getaffinity(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let caller = mytask().unwrap();
    let pid = trapframe.get_arg(0);
    let cpusetsize = trapframe.get_arg(1);
    let mask_ptr = trapframe.get_arg(2);
    trapframe.increment_pc_next(&caller);

    if cpusetsize < LINUX_CPU_MASK_SIZE {
        return errno::to_result(errno::EINVAL);
    }
    let target = match resolve_task_pid(&caller, pid) {
        Ok(target) => target,
        Err(error) => return errno::to_result(error),
    };
    let mask = target.cpu_affinity_mask() & online_cpu_mask() as usize;
    if copy_to_user(&caller, mask_ptr, &mask.to_ne_bytes()).is_err() {
        return errno::to_result(errno::EFAULT);
    }

    LINUX_CPU_MASK_SIZE
}

/// Return the currently executing CPU and Scarlet's single NUMA node.
/// Each output pointer is optional; Linux ignores the historical cache argument.
pub fn sys_getcpu(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let cpu_ptr = trapframe.get_arg(0);
    let node_ptr = trapframe.get_arg(1);
    let cpu = crate::arch::get_cpu().get_cpuid() as u32;
    trapframe.increment_pc_next(&task);
    if cpu_ptr != 0 && copy_to_user(&task, cpu_ptr, &cpu.to_ne_bytes()).is_err() {
        return errno::to_result(errno::EFAULT);
    }
    if node_ptr != 0 && copy_to_user(&task, node_ptr, &0u32.to_ne_bytes()).is_err() {
        return errno::to_result(errno::EFAULT);
    }
    0
}

/// Set the nice value for Linux priority-selected tasks.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - `PRIO_PROCESS`, `PRIO_PGRP`, or `PRIO_USER`.
/// * `trapframe.arg(1)` - Selector ID, or zero for the caller's corresponding ID.
/// * `trapframe.arg(2)` - Signed nice value; values outside the range are clamped.
///
/// # Returns
///
/// Zero on success or a negated Linux errno.
pub fn sys_setpriority(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let caller = mytask().unwrap();
    let which = trapframe.get_arg(0);
    let who = trapframe.get_arg(1);
    let nice = (trapframe.get_arg(2) as isize as i32).clamp(SCHED_NICE_MIN, SCHED_NICE_MAX);
    trapframe.increment_pc_next(&caller);

    let targets = match priority_targets(&caller, which, who) {
        Ok(targets) => targets,
        Err(error) => return errno::to_result(error),
    };
    let (principal, authorized) = {
        let credentials = caller.credentials.read();
        (
            credentials.identity().principal,
            credentials.permits(crate::shield::identity::MANAGE_SCHEDULING),
        )
    };
    for target in targets.iter().filter(|_| !authorized) {
        let owner = target.credentials.read().principals();
        if principal != owner.base && principal != owner.active {
            return errno::to_result(errno::EPERM);
        }
        // Only an authorized caller may raise a priority.
        if nice < target.nice() {
            return errno::to_result(errno::EACCES);
        }
    }
    let reschedule_caller = targets
        .iter()
        .any(|target| target.get_id() == caller.get_id());
    for target in targets {
        update_task_nice(&target, nice);
    }
    if reschedule_caller {
        schedule(trapframe);
    }
    0
}

/// Return the highest priority among Linux priority-selected tasks.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - `PRIO_PROCESS`, `PRIO_PGRP`, or `PRIO_USER`.
/// * `trapframe.arg(1)` - Selector ID, or zero for the caller's corresponding ID.
///
/// # Returns
///
/// Linux's raw `20 - nice` encoding or a negated Linux errno.
pub fn sys_getpriority(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let caller = mytask().unwrap();
    let which = trapframe.get_arg(0);
    let who = trapframe.get_arg(1);
    trapframe.increment_pc_next(&caller);

    let targets = match priority_targets(&caller, which, who) {
        Ok(targets) => targets,
        Err(error) => return errno::to_result(error),
    };
    let nice = targets
        .iter()
        .map(|target| target.nice())
        .min()
        .unwrap_or(SCHED_NICE_MAX);
    linux_raw_priority(nice)
}

fn set_fifo_policy(
    caller: &Task,
    target: &Task,
    policy: usize,
    priority: i32,
) -> Result<(), usize> {
    let value = match policy {
        0 if priority == 0 => 0,
        1 if (1..=99).contains(&priority) => priority as u8,
        0 | 1 => return Err(errno::EINVAL),
        _ => return Err(errno::EOPNOTSUPP),
    };
    let authorized = caller
        .credentials
        .read()
        .permits(crate::shield::identity::MANAGE_SCHEDULING);
    if (!authorized
        && caller.credentials.read().identity().principal
            != target.credentials.read().identity().principal)
        || (!authorized && value > target.fixed_priority.base())
    {
        return Err(errno::EPERM);
    }
    let _transaction = crate::task::resource_group::transaction().map_err(|_| errno::EBUSY)?;
    crate::sched::scheduler::set_task_fifo_priority(target, value).map_err(|_| errno::EBUSY)
}

fn sched_set(abi: &mut LinuxAbi, frame: &mut Trapframe, parameter_only: bool) -> usize {
    let _ = abi;
    let caller = mytask().unwrap();
    let pid = frame.get_arg(0);
    let policy = frame.get_arg(1);
    let pointer = frame.get_arg(if parameter_only { 1 } else { 2 });
    frame.increment_pc_next(&caller);
    let target = match resolve_task_pid(&caller, pid) {
        Ok(task) => task,
        Err(error) => return errno::to_result(error),
    };
    let mut bytes = [0u8; 4];
    if copy_from_user(&caller, pointer, &mut bytes).is_err() {
        return errno::to_result(errno::EFAULT);
    }
    let priority = i32::from_ne_bytes(bytes);
    let policy = if parameter_only {
        usize::from(target.fixed_priority.base() != 0)
    } else {
        policy
    };
    set_fifo_policy(&caller, &target, policy, priority).map_or_else(errno::to_result, |_| 0)
}
pub fn sys_sched_setscheduler(abi: &mut LinuxAbi, frame: &mut Trapframe) -> usize {
    sched_set(abi, frame, false)
}
pub fn sys_sched_setparam(abi: &mut LinuxAbi, frame: &mut Trapframe) -> usize {
    sched_set(abi, frame, true)
}
pub fn sys_sched_getscheduler(_abi: &mut LinuxAbi, frame: &mut Trapframe) -> usize {
    let caller = mytask().unwrap();
    let pid = frame.get_arg(0);
    frame.increment_pc_next(&caller);
    match resolve_task_pid(&caller, pid) {
        Ok(task) => {
            if task.deadline_enabled() {
                6
            } else {
                // RPC priority inheritance affects dispatch, not the
                // configured policy that userspace can inherit or restore.
                usize::from(task.fixed_priority.base() != 0)
            }
        }
        Err(error) => errno::to_result(error),
    }
}
pub fn sys_sched_getparam(_abi: &mut LinuxAbi, frame: &mut Trapframe) -> usize {
    let caller = mytask().unwrap();
    let pid = frame.get_arg(0);
    let pointer = frame.get_arg(1);
    frame.increment_pc_next(&caller);
    let task = match resolve_task_pid(&caller, pid) {
        Ok(task) => task,
        Err(error) => return errno::to_result(error),
    };
    let priority = task.fixed_priority.base();
    if priority > 99 {
        return errno::to_result(errno::EOVERFLOW);
    }
    copy_to_user(&caller, pointer, &(priority as i32).to_ne_bytes())
        .map_or_else(|_| errno::to_result(errno::EFAULT), |_| 0)
}
fn sched_priority_limit(frame: &mut Trapframe, maximum: bool) -> usize {
    let caller = mytask().unwrap();
    let policy = frame.get_arg(0);
    frame.increment_pc_next(&caller);
    match policy {
        0 => 0,
        1 => {
            if maximum {
                99
            } else {
                1
            }
        }
        _ => errno::to_result(errno::EINVAL),
    }
}
pub fn sys_sched_get_priority_max(_abi: &mut LinuxAbi, frame: &mut Trapframe) -> usize {
    sched_priority_limit(frame, true)
}
pub fn sys_sched_get_priority_min(_abi: &mut LinuxAbi, frame: &mut Trapframe) -> usize {
    sched_priority_limit(frame, false)
}

pub fn sys_sched_yield(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    task.fixed_priority.request_yield();

    trapframe.increment_pc_next(&task);
    crate::sync::park::yield_now(trapframe);

    0
}

pub fn sys_pidfd_open(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();

    trapframe.increment_pc_next(&task);

    errno::to_result(errno::ENOSYS)
}

// pub fn sys_wait(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
//     let task = mytask().unwrap();
//     let status_ptr = trapframe.get_arg(0) as *mut i32;

//     for pid in task.get_children().clone() {
//         match task.wait(pid) {
//             Ok(status) => {
//                 // If the child proc is exited, we can return the status
//                 if status_ptr != core::ptr::null_mut() {
//                     let status_ptr = task.vm_manager.translate_vaddr(status_ptr as usize).unwrap() as *mut i32;
//                     unsafe {
//                         *status_ptr = status;
//                     }
//                 }
//                 trapframe.increment_pc_next(task);
//                 return pid;
//             },
//             Err(error) => {
//                 match error {
//                     WaitError::ChildNotExited(_) => continue,
//                     _ => {
//                         return trapframe.get_return_value();
//                     },
//                 }
//             }
//         }
//     }

//     // No child has exited yet, block until one does
//     // xv6's wait() is equivalent to waitpid(-1), so we use the parent waker
//     let parent_waker = get_parent_waker(task.get_id());
//     parent_waker.wait(task, trapframe);
// }

fn waitable_children_for_thread_group(task: &crate::task::Task) -> alloc::vec::Vec<usize> {
    crate::task::get_waitable_process_children(task)
}

fn wait_owner_for_child(
    task: &crate::task::Task,
    child_pid: usize,
) -> Option<Arc<crate::task::Task>> {
    let child = get_task_by_id(child_pid)?;
    let parent_id = child.get_parent_id()?;
    let parent = get_task_by_id(parent_id)?;
    (parent.get_thread_group_id() == task.get_thread_group_id()).then_some(parent)
}

/// Resolve the thread-group leader for a Linux PID (namespace ID).
///
/// Linux `kill()` accepts any TID of a process and targets that process's
/// whole thread group, so the matched task is mapped to its group leader.
///
/// # Arguments
///
/// * `current` - Calling task whose PID namespace defines `pid`
/// * `pid` - Linux PID (or TID) seen by the caller
///
/// # Returns
///
/// The group leader task, or `None` when no user task owns the PID.
fn linux_group_leader_by_pid(current: &Task, pid: i32) -> Option<Arc<Task>> {
    if pid <= 0 {
        return None;
    }
    let global_id = current.get_namespace().resolve_global_id(pid as usize)?;
    let member = get_task_by_id(global_id).filter(|task| task.is_application())?;
    get_task_by_id(member.get_thread_group_id()).or(Some(member))
}

/// Collect the group leaders of every user task except init.
///
/// # Arguments
///
/// * `current` - Calling task whose namespace limits the returned processes
///
/// # Returns
///
/// Vector of distinct thread-group leader tasks visible to Linux `kill()`.
fn all_linux_group_leaders(current: &Task) -> Vec<Arc<Task>> {
    let mut leaders: Vec<usize> = Vec::new();
    for task_id in get_all_task_ids() {
        if current.get_namespace().resolve_local_id(task_id).is_none() {
            continue;
        }
        let Some(task) = get_task_by_id(task_id) else {
            continue;
        };
        if !task.is_application() {
            continue;
        }
        let leader_id = task.get_thread_group_id();
        if leader_id == INIT_TASK_ID || leaders.contains(&leader_id) {
            continue;
        }
        leaders.push(leader_id);
    }
    leaders.into_iter().filter_map(get_task_by_id).collect()
}

/// Send a signal to a process or process group.
///
/// `kill()` delivers `sig` to the thread group identified by `pid`:
///
/// * `pid > 0` - the process (or thread) with that Linux PID
/// * `pid == 0` - the caller's own process group (currently the caller)
/// * `pid == -1` - every user process except init
/// * `pid < -1` - the process group named by `-pid`
///
/// # Arguments
///
/// * `abi` - Linux ABI context used for the caller's signal state.
/// * `trapframe` - Trapframe containing the target PID and signal number.
///
/// # Returns
///
/// `0` on success, or a negative Linux errno encoded in `usize` on failure.
pub fn sys_kill(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return usize::MAX,
    };

    let pid = trapframe.get_arg(0) as i32;
    let sig = trapframe.get_arg(1) as i32;

    trapframe.increment_pc_next(&task);

    if !(0..=64).contains(&sig) {
        return errno::to_result(errno::EINVAL);
    }

    let targets: Vec<Arc<Task>> = if pid > 0 {
        match linux_group_leader_by_pid(&task, pid) {
            Some(leader) => vec![leader],
            None => return errno::to_result(errno::ESRCH),
        }
    } else if pid == 0 {
        match get_task_by_id(task.get_thread_group_id()).or_else(|| get_task_by_id(task.get_id())) {
            Some(leader) => vec![leader],
            None => return errno::to_result(errno::ESRCH),
        }
    } else if pid == -1 {
        all_linux_group_leaders(&task)
            .into_iter()
            .filter(|leader| {
                let group = leader.get_thread_group_id();
                group != task.get_thread_group_id()
                    && task.get_namespace().resolve_local_id(group) != Some(1)
            })
            .collect()
    } else {
        match linux_group_leader_by_pid(&task, -pid) {
            Some(leader) => vec![leader],
            None => return errno::to_result(errno::ESRCH),
        }
    };

    if targets.is_empty() {
        return errno::to_result(errno::ESRCH);
    }

    let signal = LinuxSignal::from_u32(sig as u32);
    // A group is signalled if any of its members may be.
    let targets: Vec<Arc<Task>> = targets
        .into_iter()
        .filter(|target| super::signal::check_permission(&task, target, signal).is_ok())
        .collect();
    if targets.is_empty() {
        return errno::to_result(errno::EPERM);
    }

    // Signal 0 only probes target existence and permission.
    if sig == 0 {
        return 0;
    }

    let Some(signal) = signal else {
        return errno::to_result(errno::EINVAL);
    };

    for target in targets {
        if super::signal::init_ignores(&task, &target, signal) {
            continue;
        }
        let result = super::signal::deliver_process_signal(abi, &task, &target, signal);
        if result != 0 {
            return result;
        }
    }

    0
}

#[allow(dead_code)]
pub fn sys_sbrk(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let increment = trapframe.get_arg(0) as isize; // Treat as signed increment
    trapframe.increment_pc_next(&task);

    match task.adjust_brk(increment) {
        Ok((old_brk, _new_brk)) => old_brk,
        Err(_) => {
            use super::errno;
            errno::to_result(errno::ENOMEM)
        }
    }
}

pub fn sys_brk(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let new_brk = trapframe.get_arg(0);
    trapframe.increment_pc_next(&task);

    // If new_brk is 0, just return current brk (query current brk)
    if new_brk == 0 {
        return task.get_brk();
    }

    // A linked application's break shares the kernel page table, so it must
    // not shrink past its start into unrelated mappings.
    #[cfg(feature = "unikernel")]
    if new_brk < super::direct::BRK_BASE {
        return task.get_brk();
    }

    let _old = task.get_brk();
    match task.set_brk(new_brk) {
        Ok(_) => {
            let actual = task.get_brk();
            // crate::println!("[brk] brk req={:#x} old={:#x} -> {:#x}", new_brk, old, actual);
            actual
        }
        Err(_) => {
            let cur = task.get_brk();
            // crate::println!("[brk] brk fail req={:#x} keep={:#x}", new_brk, cur);
            cur
        }
    }
}

// pub fn sys_chdir(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
//     let task = mytask().unwrap();
//     trapframe.increment_pc_next(task);

//     let path_ptr = task.vm_manager.translate_vaddr(trapframe.get_arg(0) as usize).unwrap() as *const u8;
//     let path = match get_path_str_v2(path_ptr) {
//         Ok(p) => match to_absolute_path_v2(&task, &p) {
//             Ok(abs_path) => abs_path,
//             Err(_) => return usize::MAX,
//         },
//         Err(_) => return usize::MAX, /* -1 */
//     };

//     // Try to open the file
//     let file = match task.vfs.read().clone() {
//         Some(vfs) => vfs.open(&path, 0),
//         None => return usize::MAX, // VFS not initialized
//     };
//     if file.is_err() {
//         return usize::MAX; // -1
//     }
//     let kernel_obj = file.unwrap();
//     let file_handle = kernel_obj.as_file().unwrap();
//     // Check if the file is a directory
//     if file_handle.metadata().unwrap().file_type != FileType::Directory {
//         return usize::MAX; // -1
//     }

//     task.cwd = Some(path); // Update the current working directory

//     0
// }

pub fn sys_getpid(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);
    _abi.visible_thread_group_id(&task)
}

pub fn sys_getppid(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);
    // Linux reports the parent of the process (thread-group leader), not the
    // task that happened to adopt this individual thread.
    let parent_id = match get_task_by_id(task.get_thread_group_id()) {
        Some(leader) => leader.get_parent_id(),
        None => task.get_parent_id(),
    };
    let Some(parent_id) = parent_id else {
        return 0;
    };
    let parent_process_id = get_task_by_id(parent_id)
        .map(|parent| parent.get_thread_group_id())
        .unwrap_or(parent_id);
    task.get_namespace()
        .resolve_local_id(parent_process_id)
        .unwrap_or(0)
}

/// Linux gettid system call implementation.
///
/// Returns the calling thread's namespace-local task ID.
pub fn sys_gettid(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);
    task.get_namespace_id()
}

const PR_SET_NAME: i32 = 15;
const PR_GET_NAME: i32 = 16;
const PR_SET_TAGGED_ADDR_CTRL: i32 = 55;
const PR_GET_TAGGED_ADDR_CTRL: i32 = 56;
const TASK_COMM_LEN: usize = 16;

fn prctl_task_name(bytes: &[u8; TASK_COMM_LEN]) -> String {
    let length = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(TASK_COMM_LEN)
        .min(TASK_COMM_LEN - 1);
    String::from_utf8_lossy(&bytes[..length]).into_owned()
}

/// Linux prctl system call (syscall 167).
///
/// Implements thread-name access and rejects unsupported tagged-address modes.
/// Other operations currently remain compatibility no-ops.
///
/// # Arguments
///
/// * `_abi` - Linux ABI state (unused by the supported operations).
/// * `trapframe` - Register state containing the `prctl` option and arguments.
///
/// # Returns
///
/// Zero on success or a negative Linux errno encoded as `usize`.
pub fn sys_prctl(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EIO),
    };
    let option = trapframe.get_arg(0) as i32;
    let arg2 = trapframe.get_arg(1);
    let _arg3 = trapframe.get_arg(2);
    let _arg4 = trapframe.get_arg(3);
    let _arg5 = trapframe.get_arg(4);

    trapframe.increment_pc_next(&task);

    match option {
        // AArch64 TBI permits userspace-only tagged accesses, but Scarlet does
        // not accept tagged syscall pointers or implement MTE. Pretending SET
        // succeeded makes Bionic pass tags into that unsupported syscall ABI.
        PR_SET_TAGGED_ADDR_CTRL | PR_GET_TAGGED_ADDR_CTRL => errno::to_result(errno::EINVAL),
        47 => {
            if trapframe.get_arg(3) != 0 || trapframe.get_arg(4) != 0 {
                return errno::to_result(errno::EINVAL);
            }
            super::credentials::ambient(&task, arg2, trapframe.get_arg(2))
        }
        7 => usize::from(abi.keep_caps), // PR_GET_KEEPCAPS
        8 => {
            // PR_SET_KEEPCAPS: preserved across fork, reset on exec.
            if abi.keep_caps_locked {
                errno::to_result(errno::EPERM)
            } else if trapframe.get_arg(1) > 1 {
                errno::to_result(errno::EINVAL)
            } else {
                abi.keep_caps = trapframe.get_arg(1) == 1;
                0
            }
        }
        27 | 28 => super::credentials::securebits(abi, &task, option, arg2),
        23 | 24 => super::credentials::bounding(&task, option, arg2),
        // Scarlet has no core-dump or ambient ptrace backend. Report the actual
        // disabled state; only the idempotent disable is supported.
        3 => 0, // PR_GET_DUMPABLE
        4 => match arg2 {
            0 => 0,
            1 => errno::to_result(errno::EOPNOTSUPP),
            _ => errno::to_result(errno::EINVAL),
        },
        21 => super::seccomp::mode(&task), // PR_GET_SECCOMP
        22 => super::seccomp::set_mode(&task, arg2, trapframe.get_arg(2)),
        38 => {
            // PR_SET_NO_NEW_PRIVS: irreversible, inherited by all exec paths.
            if arg2 != 1 || (2..5).any(|i| trapframe.get_arg(i) != 0) {
                errno::to_result(errno::EINVAL)
            } else {
                task.execution_restrictions.write().seal_authority();
                0
            }
        }
        39 => {
            if (1..5).any(|i| trapframe.get_arg(i) != 0) {
                errno::to_result(errno::EINVAL)
            } else {
                usize::from(task.execution_restrictions.read().no_new_authority())
            }
        }
        PR_SET_NAME => {
            let mut name = [0u8; TASK_COMM_LEN];
            if copy_from_user(&task, arg2, &mut name).is_err() {
                return errno::to_result(errno::EFAULT);
            }
            *task.name.write() = prctl_task_name(&name);
            0
        }
        PR_GET_NAME => {
            let mut name = [0u8; TASK_COMM_LEN];
            {
                let task_name = task.name.read();
                let copied = task_name.as_bytes().len().min(TASK_COMM_LEN - 1);
                name[..copied].copy_from_slice(&task_name.as_bytes()[..copied]);
            }
            if copy_to_user(&task, arg2, &name).is_err() {
                errno::to_result(errno::EFAULT)
            } else {
                0
            }
        }
        // Never acknowledge an unimplemented process-security operation.
        _ => errno::to_result(errno::EINVAL),
    }
}

pub fn sys_setpgid(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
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
            None => return errno::to_result(errno::ESRCH),
        }
    };

    let Some(target) = get_task_by_id(target_global_id) else {
        return errno::to_result(errno::ESRCH);
    };

    // This first cut supports the Linux-permitted cases needed by shells:
    // the caller may change itself or one of its direct children before exec.
    if target.get_id() != caller.get_id() && target.get_parent_id() != Some(caller.get_id()) {
        return errno::to_result(errno::EPERM);
    }
    if target.get_session_id() != caller.get_session_id() || target.is_session_leader() {
        return errno::to_result(errno::EPERM);
    }

    let new_pgid = if pgid == 0 {
        target.get_id()
    } else {
        match namespace.resolve_global_id(pgid) {
            Some(id) => id,
            None => return errno::to_result(errno::ESRCH),
        }
    };

    if new_pgid != target.get_id() {
        let Some(group_leader) = get_task_by_id(new_pgid) else {
            return errno::to_result(errno::EPERM);
        };
        if group_leader.get_process_group_id() != new_pgid
            || group_leader.get_session_id() != target.get_session_id()
        {
            return errno::to_result(errno::EPERM);
        }
    }

    target.set_process_group_id(new_pgid);
    0
}

pub fn sys_getpgid(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let caller = mytask().unwrap();
    let pid = trapframe.get_arg(0);
    trapframe.increment_pc_next(&caller);

    let namespace = caller.get_namespace();
    let target_global_id = if pid == 0 {
        caller.get_id()
    } else {
        match namespace.resolve_global_id(pid) {
            Some(id) => id,
            None => return errno::to_result(errno::ESRCH),
        }
    };

    let Some(target) = get_task_by_id(target_global_id) else {
        return errno::to_result(errno::ESRCH);
    };

    namespace
        .resolve_local_id(target.get_process_group_id())
        .unwrap_or(target.get_process_group_id())
}

pub fn sys_getsid(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let caller = mytask().unwrap();
    let pid = trapframe.get_arg(0);
    trapframe.increment_pc_next(&caller);

    let namespace = caller.get_namespace();
    let target_global_id = if pid == 0 {
        caller.get_id()
    } else {
        match namespace.resolve_global_id(pid) {
            Some(id) => id,
            None => return errno::to_result(errno::ESRCH),
        }
    };

    let Some(target) = get_task_by_id(target_global_id) else {
        return errno::to_result(errno::ESRCH);
    };

    namespace
        .resolve_local_id(target.get_session_id())
        .unwrap_or(target.get_session_id())
}

pub fn sys_setsid(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);

    match task.create_session() {
        Ok(session_id) => task
            .get_namespace()
            .resolve_local_id(session_id)
            .unwrap_or(session_id),
        Err(_) => errno::to_result(errno::EPERM),
    }
}

/// Read only limits backed by Scarlet's current fixed-capacity resources.
/// Mutable Linux resource limits and automatic stack growth are not implemented.
pub(super) fn resource_limit(task: &Task, resource: usize) -> Result<u64, usize> {
    match resource {
        3 => task
            .vm_manager
            .process_entry_stack()
            .map(|stack| (stack.top - stack.base) as u64)
            .ok_or(errno::EOPNOTSUPP),
        7 => Ok(super::MAX_FDS as u64),
        0..=15 => Err(errno::EOPNOTSUPP),
        _ => Err(errno::EINVAL),
    }
}

fn copy_resource_limit(task: &Task, resource: usize, output: usize) -> usize {
    let limit = match resource_limit(task, resource) {
        Ok(limit) => limit,
        Err(error) => return errno::to_result(error),
    };
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&limit.to_ne_bytes());
    bytes[8..].copy_from_slice(&limit.to_ne_bytes());
    if copy_to_user(task, output, &bytes).is_err() {
        errno::to_result(errno::EFAULT)
    } else {
        0
    }
}

pub fn sys_getrlimit(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let resource = trapframe.get_arg(0);
    let output = trapframe.get_arg(1);
    trapframe.increment_pc_next(&task);
    copy_resource_limit(&task, resource, output)
}

pub fn sys_prlimit64(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let pid = trapframe.get_arg(0) as i32;
    let resource = trapframe.get_arg(1);
    let new_limit = trapframe.get_arg(2);
    let output = trapframe.get_arg(3);
    trapframe.increment_pc_next(&task);

    if pid < 0 || resource > 15 {
        return errno::to_result(errno::EINVAL);
    }
    let pid = pid as usize;
    let local_pid = task
        .get_namespace()
        .resolve_local_id(task.get_thread_group_id());
    if pid != 0 && Some(pid) != local_pid && Some(pid) != task.try_get_namespace_id() {
        return errno::to_result(if task.get_namespace().resolve_global_id(pid).is_some() {
            errno::EOPNOTSUPP
        } else {
            errno::ESRCH
        });
    }
    // Never report a successful limit update without changing enforcement.
    if new_limit != 0 {
        return errno::to_result(errno::EOPNOTSUPP);
    }
    if output == 0 {
        return resource_limit(&task, resource).map_or_else(errno::to_result, |_| 0);
    }
    copy_resource_limit(&task, resource, output)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct LinuxSysinfo {
    uptime: isize,
    loads: [usize; 3],
    totalram: usize,
    freeram: usize,
    sharedram: usize,
    bufferram: usize,
    totalswap: usize,
    freeswap: usize,
    procs: u16,
    pad: u16,
    totalhigh: usize,
    freehigh: usize,
    mem_unit: u32,
    _f: [u8; 0],
}

pub fn sys_sysinfo(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let info_ptr = trapframe.get_arg(0);

    trapframe.increment_pc_next(&task);

    if info_ptr == 0 {
        return errno::to_result(errno::EFAULT);
    }

    let (total_pages, free_pages) = crate::mem::pmm::stats();
    // Serialize into zeroed storage so C layout padding cannot expose kernel
    // bytes. Checked usercopy also handles page boundaries and read-only memory.
    let mut info = [0u8; core::mem::size_of::<LinuxSysinfo>()];
    macro_rules! field {
        ($name:ident, $value:expr) => {{
            let offset = core::mem::offset_of!(LinuxSysinfo, $name);
            let bytes = $value.to_ne_bytes();
            info[offset..offset + bytes.len()].copy_from_slice(&bytes);
        }};
    }
    field!(
        uptime,
        (crate::timer::get_time_ns() / 1_000_000_000) as isize
    );
    // Page units avoid overflowing the Linux unsigned-long fields on 32-bit
    // targets. glibc applies mem_unit when computing _SC_PHYS_PAGES.
    field!(totalram, total_pages);
    field!(freeram, free_pages);
    field!(mem_unit, crate::environment::PAGE_SIZE as u32);
    field!(
        procs,
        get_all_task_ids().len().min(u16::MAX as usize) as u16
    );
    if copy_to_user(&task, info_ptr, &info).is_err() {
        return errno::to_result(errno::EFAULT);
    }

    0
}

/// Linux utsname structure for uname system call
/// This structure must match Linux's struct utsname layout
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct UtsName {
    /// System name (e.g., "Linux")
    pub sysname: [u8; 65],
    /// Node name (hostname)
    pub nodename: [u8; 65],
    /// Release (kernel version)
    pub release: [u8; 65],
    /// Version (kernel build info)
    pub version: [u8; 65],
    /// Machine (hardware architecture)
    pub machine: [u8; 65],
    /// Domain name (GNU extension)
    pub domainname: [u8; 65],
}

// Keep uname and /proc/version consistent within the Linux ABI.
pub(super) const LINUX_ABI_RELEASE: &str = "6.1.0-scarlet_linux_abi_module";
pub(super) const LINUX_ABI_VERSION: &str = "#1 SMP Scarlet";

pub(super) fn linux_version_text() -> alloc::string::String {
    alloc::format!("Linux version {LINUX_ABI_RELEASE} ({LINUX_ABI_VERSION}) (scarlet@build) #1\n")
}

impl UtsName {
    /// Create a new UtsName with Scarlet system information
    pub fn new() -> Self {
        let mut uts = UtsName {
            sysname: [0; 65],
            nodename: [0; 65],
            release: [0; 65],
            version: [0; 65],
            machine: [0; 65],
            domainname: [0; 65],
        };

        // System name - identify as Linux for compatibility
        let sysname = b"Linux";
        uts.sysname[..sysname.len()].copy_from_slice(sysname);

        // Node name (hostname)
        let nodename = b"scarlet";
        uts.nodename[..nodename.len()].copy_from_slice(nodename);

        // Release (kernel version)
        let release = LINUX_ABI_RELEASE.as_bytes();
        uts.release[..release.len()].copy_from_slice(release);

        // Version (build info)
        let version = LINUX_ABI_VERSION.as_bytes();
        uts.version[..version.len()].copy_from_slice(version);

        let machine = if cfg!(target_arch = "riscv64") {
            b"riscv64"
        } else if cfg!(target_arch = "aarch64") {
            b"aarch64"
        } else {
            b"unknown"
        };
        uts.machine[..machine.len()].copy_from_slice(machine);

        // Domain name
        let domainname = b"(none)";
        uts.domainname[..domainname.len()].copy_from_slice(domainname);

        uts
    }
}

/// Linux uname system call implementation
///
/// Returns system information including system name, hostname, kernel version,
/// and hardware architecture. This provides compatibility with Linux applications
/// that query system information.
///
/// # Arguments
/// - buf: Pointer to utsname structure to fill
///
/// # Returns
/// - 0 on success
/// - usize::MAX on error (-1 in Linux)
pub fn sys_uname(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let buf_ptr = trapframe.get_arg(0);

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);

    // Create and copy system information
    let uts = UtsName::new();
    // SAFETY: UtsName is plain repr(C) data.
    let bytes = unsafe {
        core::slice::from_raw_parts(
            &uts as *const UtsName as *const u8,
            core::mem::size_of::<UtsName>(),
        )
    };
    match copy_to_user(&task, buf_ptr, bytes) {
        Ok(()) => 0,
        Err(_) => errno::to_result(errno::EFAULT),
    }
}

/// Linux sys_clone implementation
///
/// clone argument order (Linux ABI):
/// long clone(unsigned long flags, void *stack, int *parent_tid, unsigned long tls, int *child_tid);
///
/// Arguments:
/// - flags: clone flags (CLONE_VM, CLONE_FS, etc.)
/// - stack: child stack pointer (NULL to duplicate parent stack)
/// - parent_tid: pointer to store parent TID (for CLONE_PARENT_SETTID)
/// - child_tid: pointer to store child TID (for CLONE_CHILD_SETTID/CLONE_CHILD_CLEARTID)
/// - tls: TLS (Thread Local Storage) pointer
pub fn sys_clone(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let parent_task = match mytask() {
        Some(t) => t,
        None => return usize::MAX,
    };

    let flags = trapframe.get_arg(0);
    if !matches!(flags & 0xff, 0 | 17) {
        trapframe.increment_pc_next(&parent_task);
        return errno::to_result(errno::EOPNOTSUPP);
    }
    let child_stack = trapframe.get_arg(1);
    let parent_tid_ptr = trapframe.get_arg(2) as *mut i32; // a2
    let tls = trapframe.get_arg(3); //a3 (TLS)
    let child_tid_ptr = trapframe.get_arg(4) as *mut i32; // a4

    if ((flags & CLONE_SIGHAND) != 0 && (flags & CLONE_VM) == 0)
        || ((flags & CLONE_THREAD) != 0 && (flags & CLONE_SIGHAND) == 0)
    {
        trapframe.increment_pc_next(&parent_task);
        return errno::to_result(errno::EINVAL);
    }
    // A child in a new network domain needs the same authority as unshare.
    const CLONE_NEWNET: usize = 0x4000_0000;
    if flags & CLONE_NEWNET != 0 {
        #[cfg(not(feature = "network"))]
        {
            trapframe.increment_pc_next(&parent_task);
            return errno::to_result(errno::EOPNOTSUPP);
        }
        #[cfg(feature = "network")]
        {
            if !crate::shield::authorization::permits_management(
                &parent_task,
                crate::shield::authorization::Management::Network,
            ) {
                trapframe.increment_pc_next(&parent_task);
                return errno::to_result(errno::EPERM);
            }
        }
    }

    let parent_tid_opt = (!parent_tid_ptr.is_null()).then_some(parent_tid_ptr as usize);
    let child_tid_opt = (!child_tid_ptr.is_null()).then_some(child_tid_ptr as usize);
    let previous_clear_child_tid = abi.thread_state().clear_child_tid_ptr;
    {
        let state = abi.thread_state_mut();
        state.parent_tid_ptr = parent_tid_opt;
        state.child_tid_ptr = child_tid_opt;
        if (flags & CLONE_CHILD_CLEARTID) != 0 {
            state.clear_child_tid_ptr = child_tid_opt;
        }
        if (flags & CLONE_SETTLS) != 0 {
            state.tls_pointer = Some(tls);
        }
    }

    // Linux clone flags
    const CLONE_VM: usize = 0x00000100;
    const CLONE_FS: usize = 0x00000200;
    const CLONE_FILES: usize = 0x00000400;
    const CLONE_VFORK: usize = 0x00004000;
    const CLONE_SIGHAND: usize = 0x00000800;
    const CLONE_THREAD: usize = 0x00010000;
    #[allow(dead_code)]
    const CLONE_SETTLS: usize = 0x00080000;
    /// Set child's TID at child_tid_ptr in child's memory
    #[allow(dead_code)]
    const CLONE_CHILD_SETTID: usize = 0x01000000;
    #[allow(dead_code)]
    const CLONE_PARENT_SETTID: usize = 0x00100000;
    #[allow(dead_code)]
    const CLONE_CHILD_CLEARTID: usize = 0x00200000;

    // Carry Linux sharing semantics through the architecture clone hook.
    {
        let state = abi.thread_state_mut();
        state.pending_clone_is_thread = (flags & CLONE_THREAD) != 0;
        state.pending_clone_share_sighand = (flags & CLONE_SIGHAND) != 0;
    }

    trapframe.increment_pc_next(&parent_task);
    parent_task.vcpu.lock().store(trapframe);

    // Map Linux clone flags to Scarlet CloneFlags
    let mut cflags = CloneFlags::new();
    // vfork children exec quickly and must not tear down the parent's address
    // space during exec. Until Scarlet has Linux-like temporary mm sharing,
    // treat CLONE_VFORK|CLONE_VM as a fork-style VM copy plus parent blocking.
    if (flags & CLONE_VM) != 0 && (flags & CLONE_VFORK) == 0 {
        cflags.set(crate::task::CloneFlagsDef::Vm);
    }
    if (flags & CLONE_FS) != 0 {
        cflags.set(crate::task::CloneFlagsDef::Fs);
    }
    if (flags & CLONE_FILES) != 0 {
        cflags.set(crate::task::CloneFlagsDef::Files);
    }
    if (flags & CLONE_THREAD) != 0 {
        cflags.set(crate::task::CloneFlagsDef::Thread);
    }
    if (flags & CLONE_CHILD_CLEARTID) != 0 {
        cflags.set(crate::task::CloneFlagsDef::ClearChildTid);
    }

    let ret = match parent_task.clone_task(cflags) {
        Ok(mut child_task) => {
            #[cfg(feature = "network")]
            if flags & CLONE_NEWNET != 0 {
                child_task.set_network(crate::network::NetworkManager::new_domain());
            }
            child_task
                .parent_exit_event
                .store(flags & 0xff == 17, core::sync::atomic::Ordering::Release);
            child_task.vcpu.lock().set_return_value(0);
            // If child_stack is provided, set child's user SP
            if child_stack != 0 {
                child_task.vcpu.lock().set_sp(child_stack);
            }
            // If CLONE_SETTLS requested, set the architecture-specific TLS pointer.
            #[allow(non_snake_case)]
            const CLONE_SETTLS: usize = 0x00080000;
            if (flags & CLONE_SETTLS) != 0 {
                child_task.vcpu.lock().set_tls_pointer(tls);
            }

            let is_process_fork = !cflags.is_set(crate::task::CloneFlagsDef::Vm)
                && !cflags.is_set(crate::task::CloneFlagsDef::Thread);
            let is_process_child = !cflags.is_set(crate::task::CloneFlagsDef::Thread);
            if is_process_fork {
                crate::sched::scheduler::apply_fork_child_diagnostic_affinity(
                    &mut child_task,
                    crate::arch::get_cpu().get_cpuid(),
                );
            }

            // Linux join is completed by CLONE_CHILD_CLEARTID and userspace
            // futex wakeup. The native pool must therefore retire an exited
            // thread directly instead of retaining an uncollectable zombie.
            if is_process_child {
                child_task.set_exit_status_policy(ExitStatusPolicy::Retain);
            } else {
                child_task.set_exit_status_policy(ExitStatusPolicy::Discard);
            }

            let cpu_id = crate::sched::scheduler::select_cpu_for_task(&child_task);
            let parent_id = parent_task.get_id();

            // Register first, complete clone metadata/TID writes, then enqueue.
            // A remote CPU may run the child immediately after enqueue via IPI.
            // A concurrent group exit may retire a thread after publication
            // and before we read its namespace-local TID.
            let registered =
                crate::sched::scheduler::try_register_task(child_task).and_then(|child_id| {
                    get_task_by_id(child_id)
                        .and_then(|child| child.try_get_namespace_id())
                        .map(|tid| (child_id, tid))
                        .ok_or("Clone child is no longer registered")
                });
            let (child_id, child_linux_tid) = match registered {
                Ok(child) => child,
                Err(error) => {
                    crate::println!(
                        "[linux clone] registration failed: parent={} flags={:#x} reason={}",
                        parent_id,
                        flags,
                        error
                    );
                    abi.thread_state_mut().pending_clone_is_thread = false;
                    abi.thread_state_mut().pending_clone_share_sighand = false;
                    abi.thread_state_mut().clear_child_tid_ptr = previous_clear_child_tid;
                    return errno::to_result(errno::EAGAIN);
                }
            };
            // Establish parent-child ownership before enqueueing. The adoption
            // protocol rejects an exiting parent and retries init atomically.
            if let Some(child) = get_task_by_id(child_id) {
                if is_process_child {
                    let _ = parent_task.adopt_registered_process_child(&child);
                } else {
                    let _ = parent_task.adopt_registered_child(&child);
                }
            }

            // Do not modify user pthread list; musl manages linkage. No safety-net writes.
            // Handle parent TID store when CLONE_PARENT_SETTID is requested
            if (flags & CLONE_PARENT_SETTID) != 0 && !parent_tid_ptr.is_null() {
                let _ = copy_to_user(
                    &parent_task,
                    parent_tid_ptr as usize,
                    &(child_linux_tid as i32).to_ne_bytes(),
                );
            }
            // IMPORTANT: Only write child TID when CLONE_CHILD_SETTID is set.
            // For CLONE_CHILD_CLEARTID, the pointer is a futex lock to clear on exit.
            if (flags & CLONE_CHILD_SETTID) != 0 && !child_tid_ptr.is_null() {
                // The value must be the Linux-visible TID (namespace ID), not
                // the kernel task ID, or tkill/tgkill from user space cannot
                // resolve the target thread.
                if let Some(child) = get_task_by_id(child_id) {
                    let _ = copy_to_user(
                        &child,
                        child_tid_ptr as usize,
                        &(child_linux_tid as i32).to_ne_bytes(),
                    );
                }
            }
            let vfork_waker = if (flags & CLONE_VFORK) != 0 {
                Some(crate::task::get_waitpid_waker(child_id))
            } else {
                None
            };

            crate::sched::scheduler::enqueue_task(child_id, cpu_id);

            if let Some(waker) = vfork_waker {
                waker.wait_owned(parent_id, trapframe);
            }

            child_linux_tid
        }
        Err(error) => {
            crate::println!(
                "[linux clone] creation failed: parent={} flags={:#x} reason={}",
                parent_task.get_id(),
                flags,
                error
            );
            errno::to_result(clone_failure_errno(error))
        }
    };

    // Clear pending flag in parent after clone completes
    abi.thread_state_mut().pending_clone_is_thread = false;
    abi.thread_state_mut().pending_clone_share_sighand = false;
    abi.thread_state_mut().clear_child_tid_ptr = previous_clear_child_tid;
    ret
}

/// Translate Scarlet task-creation failures into the Linux clone errno that
/// libc can report without relying on a stale value from an earlier syscall.
fn clone_failure_errno(error: &str) -> usize {
    if error.starts_with("Failed to allocate pages")
        || error.contains("kernel stack memory")
        || error.contains("kernel stack mmap")
        || error.contains("map kernel stack")
        || error.contains("Kernel root page table")
    {
        errno::ENOMEM
    } else {
        // Task-pool exhaustion, kernel-stack slot exhaustion and transient
        // resource-admission contention are all retryable by pthread users.
        errno::EAGAIN
    }
}

/// Wait for process to change state (wait4 system call).
///
/// This is a Linux-compatible implementation that waits for child processes
/// to exit and returns their process ID and exit status.
///
/// # Arguments
/// - pid: process ID to wait for
///   * -1: wait for any child process
///   * >0: wait for specific child process
///   * 0 or <-1: wait for process group (not implemented)
/// - wstatus: pointer to store status information (can be null)
/// - options: WNOHANG and WUNTRACED (WCONTINUED is not reported)
/// - rusage: pointer to resource usage structure (can be null, currently ignored)
///
/// # Returns
/// - On success: process ID of child that changed state
/// - On error: negated Linux errno
///
/// # Errors
/// - ECHILD: no child processes or specified child is not our child
/// - EFAULT: invalid address for wstatus pointer
/// - EINTR: interrupted while waiting for a child
/// - ENOSYS: unsupported operation (process groups)
/// - EPERM: no current task context
pub fn sys_wait4(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return errno::to_result(errno::EPERM),
    };

    // Linux pid_t is a signed 32-bit argument. AArch64 callers may leave the
    // upper register bits zero even for -1; the syscall must sign-extend it.
    let pid = trapframe.get_arg(0) as u32 as i32 as isize;
    let wstatus = trapframe.get_arg(1) as *mut i32;
    let options = trapframe.get_arg(2);
    let rusage = trapframe.get_arg(3);

    let before = task.reaped_children_cpu_ns();
    let result = wait4_for_task(&task, trapframe, pid, wstatus, options);
    trapframe.increment_pc_next(&task);
    // The reaped child's time, counted when it was reaped.
    if (result as isize) >= 0 {
        let reaped = task.reaped_children_cpu_ns().saturating_sub(before);
        if write_linux_rusage(&task, rusage, reaped).is_err() {
            return errno::to_result(errno::EFAULT);
        }
    }
    result
}

/// Write a Linux `struct rusage` holding `cpu_ns` as user time: Scarlet
/// does not yet split user from system time, nor count the other fields.
fn write_linux_rusage(task: &crate::task::Task, address: usize, cpu_ns: u64) -> Result<(), ()> {
    if address == 0 {
        return Ok(());
    }
    // Two timevals (seconds, microseconds) and fourteen longs, all words.
    let word = core::mem::size_of::<usize>();
    let mut bytes = alloc::vec![0u8; word * (4 + 14)];
    let seconds = (cpu_ns / 1_000_000_000) as usize;
    let microseconds = (cpu_ns % 1_000_000_000 / 1_000) as usize;
    bytes[..word].copy_from_slice(&seconds.to_ne_bytes());
    bytes[word..2 * word].copy_from_slice(&microseconds.to_ne_bytes());
    copy_to_user(task, address, &bytes).map_err(|_| ())
}

/// Linux getrusage: CPU time of the calling process, its reaped children,
/// or the calling thread.
pub fn sys_getrusage(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    const RUSAGE_SELF: isize = 0;
    const RUSAGE_CHILDREN: isize = -1;
    const RUSAGE_THREAD: isize = 1;
    let Some(task) = mytask() else {
        return errno::to_result(errno::EPERM);
    };
    let who = trapframe.get_arg(0) as u32 as i32 as isize;
    let address = trapframe.get_arg(1);
    trapframe.increment_pc_next(&task);
    let cpu_ns = match who {
        RUSAGE_SELF => task.process_cpu_ns(),
        RUSAGE_CHILDREN => task.reaped_children_cpu_ns(),
        RUSAGE_THREAD => task.cpu_time_snapshot_ns(crate::timer::get_time_ns()),
        _ => return errno::to_result(errno::EINVAL),
    };
    if address == 0 {
        return errno::to_result(errno::EFAULT);
    }
    match write_linux_rusage(&task, address, cpu_ns) {
        Ok(()) => 0,
        Err(()) => errno::to_result(errno::EFAULT),
    }
}

/// Linux wait4's packed status is not Scarlet's shell-style exit status.
fn linux_wait_status(status: i32, signal: Option<u8>) -> i32 {
    use crate::task::WaitOutcome;
    match WaitOutcome::ended(status, signal) {
        WaitOutcome::Signaled(signal) => i32::from(signal) & 0x7f,
        WaitOutcome::Exited(status) => (status & 0xff) << 8,
        WaitOutcome::Stopped(signal) => i32::from(signal) << 8 | 0x7f,
    }
}

fn linux_waitid_status(status: i32, signal: Option<u8>) -> (i32, i32) {
    use crate::task::WaitOutcome;
    match WaitOutcome::ended(status, signal) {
        // CLD_KILLED; no core was written.
        WaitOutcome::Signaled(signal) => (2, i32::from(signal)),
        WaitOutcome::Exited(status) => (1, status & 0xff), // CLD_EXITED
        WaitOutcome::Stopped(signal) => (5, i32::from(signal)), // CLD_STOPPED
    }
}

// These checks do not reap. They run after wait-queue registration to cover
// an exit notification consumed by another waiter, or a child already reaped
// (and its old waker removed) between the first check and registration.
fn child_wait_can_complete(task: &Task, child_id: usize, stops: bool) -> bool {
    let Some(child) = get_task_by_id(child_id) else {
        return true;
    };
    wait_owner_for_child(task, child_id).is_none()
        || matches!(
            child.get_state(),
            crate::task::TaskState::Zombie | crate::task::TaskState::Terminated
        )
        || (stops && child.has_unreported_stop())
}

fn any_child_wait_can_complete(task: &Task, stops: bool) -> bool {
    let children = waitable_children_for_thread_group(task);
    children.is_empty()
        || children
            .into_iter()
            .any(|id| child_wait_can_complete(task, id, stops))
}

const WUNTRACED: usize = 2;

/// With WUNTRACED, a stop of `child_id` no waiter has reported, reported
/// now: the stopped status written, the child's Linux PID returned.
fn report_stop(
    task: &Task,
    child_id: usize,
    linux_pid: usize,
    wstatus: *mut i32,
    options: usize,
) -> Option<usize> {
    if options & WUNTRACED == 0 {
        return None;
    }
    let child = get_task_by_id(child_id)?;
    if child.get_state() == crate::task::TaskState::Zombie {
        return None;
    }
    let signal = child.take_stop_report()?;
    let status = i32::from(signal) << 8 | 0x7f;
    if !wstatus.is_null() && copy_to_user(task, wstatus as usize, &status.to_ne_bytes()).is_err() {
        return Some(errno::to_result(errno::EFAULT));
    }
    Some(linux_pid)
}

fn wait4_for_task(
    task: &Task,
    trapframe: &mut Trapframe,
    pid: isize,
    wstatus: *mut i32,
    options: usize,
) -> usize {
    use crate::sync::waker::WaitResult;
    use crate::task::{WaitError, get_parent_waitpid_waker};

    let nohang = options & 1 != 0;

    loop {
        if waitable_children_for_thread_group(task).is_empty() {
            return errno::to_result(errno::ECHILD);
        }
        if pid == -1 {
            // Wait for any child process
            for child_pid in waitable_children_for_thread_group(task) {
                let Some(child_linux_pid) = task.get_namespace().resolve_local_id(child_pid) else {
                    continue;
                };
                let Some(owner) = wait_owner_for_child(task, child_pid) else {
                    continue;
                };
                if let Some(result) =
                    report_stop(task, child_pid, child_linux_pid, wstatus, options)
                {
                    return result;
                }
                let child = get_task_by_id(child_pid);
                match owner.wait(child_pid) {
                    Ok(status) => {
                        // Child has exited, return the Linux-encoded status
                        let status = linux_wait_status(
                            status,
                            child.as_ref().and_then(|child| child.termination_signal()),
                        );
                        if wstatus != core::ptr::null_mut() {
                            if copy_to_user(task, wstatus as usize, &status.to_ne_bytes()).is_err()
                            {
                                return errno::to_result(errno::EFAULT);
                            }
                        }

                        return child_linux_pid;
                    }
                    Err(error) => {
                        match error {
                            WaitError::NoSuchChild(_) => {
                                // This child is not our child
                                continue;
                            }
                            WaitError::ChildTaskNotFound(_) => {
                                // Child task not found in scheduler, continue with other children
                                continue;
                            }
                            WaitError::ChildNotExited(_) => {
                                // Child not exited yet, continue with other children
                                continue;
                            }
                        }
                    }
                }
            }

            if waitable_children_for_thread_group(task).is_empty() {
                return errno::to_result(errno::ECHILD);
            }
            if nohang {
                return 0;
            }

            // No child has exited yet, block until one does
            // Use parent waker for waitpid(-1) semantics
            let parent_waker = get_parent_waitpid_waker(task.get_id());
            if parent_waker.wait_result_until_owned(task.get_id(), trapframe, || {
                any_child_wait_can_complete(task, options & WUNTRACED != 0)
            }) == WaitResult::Interrupted
            {
                return errno::to_result(errno::EINTR);
            }
            // Woken by child exit; re-check children.
            // Continue the loop to re-check after waking up
            continue;
        } else if pid > 0 {
            // Wait for specific child process
            let child_linux_pid = pid as usize;
            let Some(child_pid) = task.get_namespace().resolve_global_id(child_linux_pid) else {
                return errno::to_result(errno::ECHILD);
            };

            // Check if this is actually our child
            let Some(owner) = wait_owner_for_child(task, child_pid) else {
                return errno::to_result(errno::ECHILD); // -ECHILD (not our child)
            };
            if let Some(result) = report_stop(task, child_pid, child_linux_pid, wstatus, options) {
                return result;
            }

            let child = get_task_by_id(child_pid);
            match owner.wait(child_pid) {
                Ok(status) => {
                    // Child has exited, return the Linux-encoded status
                    let status = linux_wait_status(
                        status,
                        child.as_ref().and_then(|child| child.termination_signal()),
                    );
                    if wstatus != core::ptr::null_mut() {
                        if copy_to_user(task, wstatus as usize, &status.to_ne_bytes()).is_err() {
                            return errno::to_result(errno::EFAULT);
                        }
                    }

                    return child_linux_pid;
                }
                Err(error) => {
                    match error {
                        WaitError::NoSuchChild(_) => {
                            return errno::to_result(errno::ECHILD); // -ECHILD
                        }
                        WaitError::ChildTaskNotFound(_) => {
                            return errno::to_result(errno::ECHILD); // -ECHILD
                        }
                        WaitError::ChildNotExited(_) => {
                            if nohang {
                                return 0;
                            }
                            // Child not exited yet, wait for it. A sleeping
                            // thread's stack is discarded, not unwound, when
                            // its process exits: hold no task across the wait.
                            drop(child);
                            drop(owner);
                            use crate::task::get_waitpid_waker;
                            let child_waker = get_waitpid_waker(child_pid);
                            if child_waker.wait_result_until_owned(task.get_id(), trapframe, || {
                                child_wait_can_complete(task, child_pid, options & WUNTRACED != 0)
                            }) == WaitResult::Interrupted
                            {
                                return errno::to_result(errno::EINTR);
                            }
                            // Woken by specific child exit; re-check.
                            // Continue the loop to re-check after waking up
                            continue;
                        }
                    }
                }
            }
        } else {
            // pid <= 0 && pid != -1: wait for process group (not implemented)

            return errno::to_result(errno::ENOSYS); // -ENOSYS (function not implemented)
        }
    }
}

fn write_waitid_siginfo(
    task: &crate::task::Task,
    infop: usize,
    pid: usize,
    status: i32,
    signal: Option<u8>,
) -> Result<(), usize> {
    if infop == 0 {
        return Ok(());
    }

    // Linux siginfo_t is 128 bytes. For SIGCHLD, aarch64 uses:
    // si_signo @ 0, si_errno @ 4, si_code @ 8, si_pid @ 16,
    // si_uid @ 20, si_status @ 24.
    let mut siginfo = [0u8; 128];
    siginfo[0..4].copy_from_slice(&17i32.to_ne_bytes()); // SIGCHLD
    let (code, status) = linux_waitid_status(status, signal);
    siginfo[8..12].copy_from_slice(&code.to_ne_bytes());
    siginfo[16..20].copy_from_slice(&(pid as i32).to_ne_bytes());
    siginfo[24..28].copy_from_slice(&status.to_ne_bytes());
    copy_to_user(task, infop, &siginfo).map_err(|_| errno::to_result(errno::EFAULT))
}

fn clear_waitid_siginfo(task: &crate::task::Task, infop: usize) -> Result<(), usize> {
    if infop == 0 {
        return Ok(());
    }
    copy_to_user(task, infop, &[0u8; 128]).map_err(|_| errno::to_result(errno::EFAULT))
}

/// Linux waitid syscall.
///
/// This covers the process-waiting subset used by Go's os/exec path. It
/// supports P_ALL and P_PID with WEXITED/WNOHANG/WNOWAIT. Other id types are
/// left unsupported until Scarlet has pidfd/process-group objects.
pub fn sys_waitid(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let rusage = trapframe.get_arg(4);
    let Some(task) = mytask() else {
        return waitid_inner(abi, trapframe);
    };
    let before = task.reaped_children_cpu_ns();
    let result = waitid_inner(abi, trapframe);
    if result == 0 {
        let reaped = task.reaped_children_cpu_ns().saturating_sub(before);
        if write_linux_rusage(&task, rusage, reaped).is_err() {
            return errno::to_result(errno::EFAULT);
        }
    }
    result
}

fn waitid_inner(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    use crate::task::{TaskState, get_parent_waitpid_waker, get_waitpid_waker};

    const P_ALL: usize = 0;
    const P_PID: usize = 1;
    const WNOHANG: usize = 0x00000001;
    const WEXITED: usize = 0x00000004;
    const WNOWAIT: usize = 0x01000000;

    let task = match mytask() {
        Some(t) => t,
        None => return errno::to_result(errno::EPERM),
    };

    let idtype = trapframe.get_arg(0);
    let id = trapframe.get_arg(1);
    let infop = trapframe.get_arg(2);
    let options = trapframe.get_arg(3);

    if options & WEXITED == 0 {
        trapframe.increment_pc_next(&task);
        return errno::to_result(errno::EINVAL);
    }

    let nohang = options & WNOHANG != 0;
    let nowait = options & WNOWAIT != 0;

    loop {
        match idtype {
            P_ALL => {
                let children = waitable_children_for_thread_group(&task);
                if children.is_empty() {
                    trapframe.increment_pc_next(&task);
                    return errno::to_result(errno::ECHILD);
                }

                for child_pid in children {
                    let Some(child_task) = get_task_by_id(child_pid) else {
                        continue;
                    };
                    if child_task.get_state() != TaskState::Zombie {
                        continue;
                    }
                    let Some(child_linux_pid) = task.get_namespace().resolve_local_id(child_pid)
                    else {
                        continue;
                    };

                    let status = child_task.get_exit_status().unwrap_or(-1);
                    if let Err(err) = write_waitid_siginfo(
                        &task,
                        infop,
                        child_linux_pid,
                        status,
                        child_task.termination_signal(),
                    ) {
                        trapframe.increment_pc_next(&task);
                        return err;
                    }
                    if !nowait {
                        if let Some(owner) = wait_owner_for_child(&task, child_pid) {
                            let _ = owner.wait(child_pid);
                        }
                    }
                    trapframe.increment_pc_next(&task);
                    return 0;
                }

                if nohang {
                    if let Err(err) = clear_waitid_siginfo(&task, infop) {
                        trapframe.increment_pc_next(&task);
                        return err;
                    }
                    trapframe.increment_pc_next(&task);
                    return 0;
                }

                if get_parent_waitpid_waker(task.get_id()).wait_result_until_owned(
                    task.get_id(),
                    trapframe,
                    || any_child_wait_can_complete(&task, false),
                ) == crate::sync::waker::WaitResult::Interrupted
                {
                    trapframe.increment_pc_next(&task);
                    return errno::to_result(errno::EINTR);
                }
            }
            P_PID => {
                if id == 0 {
                    trapframe.increment_pc_next(&task);
                    return errno::to_result(errno::EINVAL);
                }
                let Some(child_pid) = task.get_namespace().resolve_global_id(id) else {
                    trapframe.increment_pc_next(&task);
                    return errno::to_result(errno::ECHILD);
                };
                let Some(owner) = wait_owner_for_child(&task, child_pid) else {
                    trapframe.increment_pc_next(&task);
                    return errno::to_result(errno::ECHILD);
                };

                let Some(child_task) = get_task_by_id(child_pid) else {
                    trapframe.increment_pc_next(&task);
                    return errno::to_result(errno::ECHILD);
                };

                if child_task.get_state() == TaskState::Zombie {
                    let status = child_task.get_exit_status().unwrap_or(-1);
                    if let Err(err) = write_waitid_siginfo(
                        &task,
                        infop,
                        id,
                        status,
                        child_task.termination_signal(),
                    ) {
                        trapframe.increment_pc_next(&task);
                        return err;
                    }
                    if !nowait {
                        let _ = owner.wait(child_pid);
                    }
                    trapframe.increment_pc_next(&task);
                    return 0;
                }

                if nohang {
                    if let Err(err) = clear_waitid_siginfo(&task, infop) {
                        trapframe.increment_pc_next(&task);
                        return err;
                    }
                    trapframe.increment_pc_next(&task);
                    return 0;
                }

                // A sleeping thread's stack is discarded, not unwound, when
                // its process exits: hold no task across the wait.
                drop(child_task);
                drop(owner);
                if get_waitpid_waker(child_pid).wait_result_until_owned(
                    task.get_id(),
                    trapframe,
                    || child_wait_can_complete(&task, child_pid, false),
                ) == crate::sync::waker::WaitResult::Interrupted
                {
                    trapframe.increment_pc_next(&task);
                    return errno::to_result(errno::EINTR);
                }
            }
            _ => {
                trapframe.increment_pc_next(&task);
                return errno::to_result(errno::ENOSYS);
            }
        }
    }
}

/// Linux sys_membarrier implementation (syscall 283)
///
/// Memory barrier system call for ensuring memory ordering between threads.
/// This is a stub implementation that always succeeds.
///
/// Arguments:
/// - cmd: membarrier command (various MEMBARRIER_CMD_* constants)
/// - flags: flags for the command (usually 0)
/// - cpu_id: CPU ID for per-CPU barriers (usually unused)
///
/// Returns:
/// - 0 on success
/// - Negative error code on failure
///
/// Note: This is a no-op stub. On a real system with multiple cores,
/// this would issue appropriate memory barrier instructions to ensure
/// memory ordering visibility across CPUs. For single-core or simple
/// multi-core systems without complex memory reordering, this stub
/// should be sufficient for most applications.
pub fn sys_membarrier(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return usize::MAX - 1, // -EPERM
    };

    let _cmd = trapframe.get_arg(0);
    let _flags = trapframe.get_arg(1);
    let _cpu_id = trapframe.get_arg(2);

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);

    // Issue a memory fence to ensure all memory operations are visible
    // This is a basic implementation - real membarrier has multiple modes
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);

    // Always succeed - stub implementation
    0
}

/// Linux sys_memfd_create - Create an anonymous file descriptor for memory mapping
///
/// Creates a new anonymous file descriptor that can be used for memory mapping.
/// This is primarily used by Wayland clients for shared memory.
///
/// Arguments:
/// - abi: LinuxAbi context
/// - trapframe: Trapframe containing syscall arguments
///   - arg0: uname (name for the memfd - can be NULL)
///   - arg1: flags (MFD_CLOEXEC, MFD_ALLOW_SEALING, etc.)
///
/// Returns:
/// - New file descriptor on success
/// - usize::MAX (Linux -1) on error
pub fn sys_memfd_create(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    use crate::object::KernelObject;

    let task = match mytask() {
        Some(t) => t,
        None => return usize::MAX,
    };

    let _uname_ptr = trapframe.get_arg(0);
    let flags = trapframe.get_arg(1) as u32;

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);

    // Parse flags (Linux memfd_create flags)
    const MFD_CLOEXEC: u32 = 0x0001;
    const MFD_ALLOW_SEALING: u32 = 0x0002;
    // Reject unknown flags before creating an object. Chromium probes with
    // memfd_create("", ~0) and requires EINVAL to detect support.
    if flags & !(MFD_CLOEXEC | MFD_ALLOW_SEALING) != 0 {
        return errno::to_result(errno::EINVAL);
    }

    let file = match super::memfd::MemfdFile::new(flags & MFD_ALLOW_SEALING != 0) {
        Ok(file) => file,
        Err(e) => {
            crate::println!("[sys_memfd_create] Failed to create memfd: {:?}", e);
            return errno::to_result(errno::ENOMEM);
        }
    };

    // Insert into handle table
    let handle = match task
        .handle_table
        .insert(KernelObject::File(alloc::sync::Arc::new(file)))
    {
        Ok(h) => h,
        Err(_) => {
            crate::println!("[sys_memfd_create] Failed to insert handle into table");
            return errno::to_result(errno::ENFILE);
        }
    };

    // Allocate fd for the shared memory
    let fd = match abi.allocate_fd(handle) {
        Ok(fd) => fd,
        Err(_) => {
            // Clean up on error
            let _ = task.handle_table.remove(handle);
            crate::println!("[sys_memfd_create] Failed to allocate fd");
            return errno::to_result(errno::EMFILE);
        }
    };

    // A memfd is an O_RDWR file description; Chromium validates this through
    // fcntl(F_GETFL) before accepting it as a shared-memory handle.
    let _ = abi.set_file_status_flags(fd, 2);
    if flags & MFD_CLOEXEC != 0 {
        let _ = abi.set_fd_flags(fd, crate::abi::linux::generic::fs::FD_CLOEXEC);
    }

    // crate::println!(
    //     "sys_memfd_create: fd={} handle={} flags={:#x}",
    //     fd,
    //     handle,
    //     flags
    // );

    fd
}

#[cfg(test)]
mod tests {
    #[test_case]
    fn clone_failures_report_stable_resource_errors() {
        assert_eq!(
            clone_failure_errno("Failed to allocate pages"),
            errno::ENOMEM
        );
        assert_eq!(
            clone_failure_errno("kernel stack mmap failed"),
            errno::ENOMEM
        );
        assert_eq!(
            clone_failure_errno("No free kernel stack window slots"),
            errno::EAGAIN
        );
        assert_eq!(clone_failure_errno("task pool is full"), errno::EAGAIN);
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    #[test_case]
    fn linux_thread_exit_clears_tid_and_releases_pool_and_kernel_stack() {
        #[cfg(target_arch = "aarch64")]
        use crate::abi::linux::aarch64::LinuxAarch64Abi as LinuxArchAbi;
        #[cfg(target_arch = "riscv64")]
        use crate::abi::linux::riscv64::LinuxRiscv64Abi as LinuxArchAbi;
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::sched::scheduler::{add_task, get_task_pool, register_online_cpu, reset};
        use crate::task::{
            CloneFlags, CloneFlagsDef, ExitStatusPolicy, TaskState, clear_mock_current_task,
        };
        use alloc::boxed::Box;

        reset();
        clear_mock_current_task();
        let cpu = crate::arch::get_cpu().get_cpuid();
        register_online_cpu(cpu);

        let leader = Task::new("linux-thread-leader".into(), 0, TaskType::User);
        leader.init();
        let tid_address = USER_STACK_END - PAGE_SIZE;
        let initial_tid = 0x1234_5678u32;
        copy_to_user(&leader, tid_address, &initial_tid.to_ne_bytes()).unwrap();
        let mut linux_abi = LinuxArchAbi::default();
        linux_abi.0.thread_state.pending_clone_is_thread = true;
        linux_abi.0.thread_state.clear_child_tid_ptr = Some(tid_address);
        leader.install_exec_abi(Box::new(linux_abi));
        leader.finish_exec_dispatch();
        let leader_id = add_task(leader, cpu);
        let leader = get_task_by_id(leader_id).unwrap();

        let mut thread_flags = CloneFlags::default();
        thread_flags.set(CloneFlagsDef::Thread);
        thread_flags.set(CloneFlagsDef::Vm);
        thread_flags.set(CloneFlagsDef::Files);
        thread_flags.set(CloneFlagsDef::ClearChildTid);
        let thread = leader.clone_task(thread_flags).unwrap();
        thread.set_exit_status_policy(ExitStatusPolicy::Discard);
        let kernel_stack_base = thread.get_kernel_stack_window_base().unwrap().1;
        let thread_id = add_task(thread, cpu);
        let thread = get_task_by_id(thread_id).unwrap();
        assert!(leader.adopt_registered_child(&thread));
        assert!(leader.get_children().contains(&thread_id));

        thread.exit(7);
        assert_eq!(thread.get_state(), TaskState::Terminated);
        assert_eq!(thread.get_parent_id(), Some(leader_id));
        assert_eq!(thread.get_exit_status(), None);
        assert!(get_task_by_id(thread_id).is_none());
        let mut tid_bytes = [0u8; 4];
        copy_from_user(&leader, tid_address, &mut tid_bytes).unwrap();
        assert_eq!(u32::from_ne_bytes(tid_bytes), 0);

        drop(thread);
        assert_eq!(get_task_pool().reclaim_retired_tasks_now(), 1);
        assert!(!leader.get_children().contains(&thread_id));

        // Reuse of the exact slot proves Task::drop returned it to the shared
        // kernel-stack allocator rather than retaining a zombie's window.
        let replacement = Task::new("linux-thread-kstack-reuse".into(), 0, TaskType::User);
        replacement.init();
        assert_eq!(
            replacement.get_kernel_stack_window_base().unwrap().1,
            kernel_stack_base
        );

        drop(replacement);
        drop(leader);
        reset();
    }

    #[test_case]
    fn linux_getppid_uses_thread_group_leader_parent() {
        use crate::sched::scheduler::{add_task, register_online_cpu, reset};
        use crate::task::{
            CloneFlags, CloneFlagsDef, clear_mock_current_task, set_mock_current_task,
        };

        reset();
        clear_mock_current_task();
        let cpu = crate::arch::get_cpu().get_cpuid();
        register_online_cpu(cpu);

        let parent = Task::new("getppid-parent".into(), 0, TaskType::User);
        parent.init();
        let parent_id = add_task(parent, cpu);
        let parent = get_task_by_id(parent_id).unwrap();

        let leader = parent.clone_task(CloneFlags::default()).unwrap();
        let leader_id = add_task(leader, cpu);
        let leader = get_task_by_id(leader_id).unwrap();
        assert!(parent.adopt_registered_process_child(&leader));

        let mut thread_flags = CloneFlags::default();
        thread_flags.set(CloneFlagsDef::Thread);
        let thread = leader.clone_task(thread_flags).unwrap();
        let thread_id = add_task(thread, cpu);
        let thread = get_task_by_id(thread_id).unwrap();
        assert!(leader.adopt_registered_child(&thread));

        set_mock_current_task(thread.clone());
        let mut abi = LinuxAbi::default();
        let mut frame = crate::abi::linux::generic::test_support::syscall_frame(&thread);
        assert_eq!(sys_getppid(&mut abi, &mut frame), parent.get_namespace_id());
        assert_ne!(sys_getppid(&mut abi, &mut frame), thread.get_namespace_id());
        clear_mock_current_task();

        drop(thread);
        drop(leader);
        drop(parent);
        reset();
    }

    #[test_case]
    fn resource_queries_use_entry_reservation_and_validate_output() {
        use crate::environment::{PAGE_SIZE, USER_LOWER_CANONICAL_END};
        // Linux mprotect accepts the lower user range; the RV64 native stack
        // uses a separate high-VA layout.
        let task = crate::task::new_user_task("resource-query".into(), 0);
        task.vm_manager
            .set_asid(crate::arch::vm::alloc_virtual_address_space());
        assert_eq!(resource_limit(&task, 3), Err(errno::EOPNOTSUPP));
        let base = USER_LOWER_CANONICAL_END - 4 * PAGE_SIZE;
        task.allocate_stack_pages(base, 4).unwrap();
        task.vm_manager
            .record_process_entry_stack(USER_LOWER_CANONICAL_END - 128)
            .unwrap();
        assert_eq!(resource_limit(&task, 3), Ok((4 * PAGE_SIZE) as u64));
        assert_eq!(resource_limit(&task, 7), Ok(super::super::MAX_FDS as u64));
        assert_eq!(resource_limit(&task, 16), Err(errno::EINVAL));
        assert_eq!(resource_limit(&task, 2), Err(errno::EOPNOTSUPP));
        assert_eq!(copy_resource_limit(&task, 3, base), 0);
        let mut bytes = [0; 16];
        copy_from_user(&task, base, &mut bytes).unwrap();
        assert_eq!(
            u64::from_ne_bytes(bytes[..8].try_into().unwrap()),
            (4 * PAGE_SIZE) as u64
        );
        assert_eq!(&bytes[..8], &bytes[8..]);
        task.vm_manager
            .protect_linux_memory_map_range(
                crate::vm::vmem::MemoryArea::new(base, base + PAGE_SIZE - 1),
                1,
            )
            .unwrap();
        assert_eq!(
            copy_resource_limit(&task, 3, base),
            errno::to_result(errno::EFAULT)
        );
        assert_eq!(
            copy_resource_limit(&task, 3, 0),
            errno::to_result(errno::EFAULT)
        );
        assert_eq!(resource_limit(&task, 3), Ok((4 * PAGE_SIZE) as u64));
    }

    #[test_case]
    fn entry_stack_survives_clone_and_changes_only_on_committed_exec() {
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::task::{CloneFlags, CloneFlagsDef};
        let parent = crate::task::new_user_task("entry-stack".into(), 0);
        parent
            .vm_manager
            .set_asid(crate::arch::vm::alloc_virtual_address_space());
        parent
            .allocate_stack_pages(USER_STACK_END - 4 * PAGE_SIZE, 4)
            .unwrap();
        parent
            .vm_manager
            .record_process_entry_stack(USER_STACK_END - 128)
            .unwrap();
        let initial = parent.vm_manager.process_entry_stack().unwrap();
        let fork = parent.clone_task(CloneFlags::default()).unwrap();
        let mut flags = CloneFlags::default();
        flags.set(CloneFlagsDef::Vm);
        let sibling = parent.clone_task(flags).unwrap();
        assert_eq!(fork.vm_manager.process_entry_stack(), Some(initial));
        assert_eq!(sibling.vm_manager.process_entry_stack(), Some(initial));
        let image = parent.new_exec_image();
        assert!(image.vm_manager.process_entry_stack().is_none());
        image
            .allocate_stack_pages(USER_STACK_END - 8 * PAGE_SIZE, 8)
            .unwrap();
        image
            .vm_manager
            .record_process_entry_stack(USER_STACK_END - 256)
            .unwrap();
        let replacement = image.vm_manager.process_entry_stack();
        assert_eq!(parent.vm_manager.process_entry_stack(), Some(initial));
        drop(sibling);
        parent
            .vm_manager
            .mapping_transaction()
            .exchange_exec_image(&image.vm_manager);
        assert_eq!(parent.vm_manager.process_entry_stack(), replacement);
        assert_eq!(fork.vm_manager.process_entry_stack(), Some(initial));
        assert_eq!(image.vm_manager.process_entry_stack(), Some(initial));
    }

    #[test_case]
    fn linux_wait_encoding_distinguishes_exit_codes_from_signals() {
        assert_eq!(super::linux_wait_status(1, None), 0x100);
        assert_eq!(super::linux_wait_status(137, None), 0x8900);
        assert_eq!(super::linux_wait_status(137, Some(9)), 9);
        assert_eq!(super::linux_wait_status(139, Some(11)), 11);
        assert_eq!(super::linux_waitid_status(137, None), (1, 137));
        assert_eq!(super::linux_waitid_status(137, Some(9)), (2, 9));
    }

    use super::*;
    use crate::task::TaskType;

    #[test_case]
    fn prctl_rejects_unimplemented_tagged_pointer_and_security_operations() {
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::task::{clear_mock_current_task, set_mock_current_task};
        let task = Arc::new(Task::new("tagged-address-prctl".into(), 1, TaskType::User));
        let code = USER_STACK_END - PAGE_SIZE;
        task.allocate_stack_pages(code, 1).unwrap();
        for index in 0..8 {
            copy_to_user(&task, code + index * 4, &0x73u32.to_ne_bytes()).unwrap();
        }
        set_mock_current_task(task);
        let mut abi = LinuxAbi::default();
        let mut frame = Trapframe::new();
        frame.set_pc(code as u64);
        for (operation, value) in [
            (PR_SET_TAGGED_ADDR_CTRL, 1), // Bionic's tagged-heap feature probe.
            (PR_SET_TAGGED_ADDR_CTRL, 0),
            (PR_GET_TAGGED_ADDR_CTRL, 0),
            (23, 64), // PR_CAPBSET_READ must terminate unsupported queries.
            (38, 0),  // PR_SET_NO_NEW_PRIVS cannot be cleared.
            (22, 99), // Unsupported seccomp mode.
            (i32::MAX, 0),
        ] {
            frame.set_arg(0, operation as usize);
            frame.set_arg(1, value);
            assert_eq!(
                sys_prctl(&mut abi, &mut frame),
                errno::to_result(errno::EINVAL)
            );
        }
        for (operation, value, expected) in [
            (3, 0, 0),
            (4, 0, 0),
            (4, 1, errno::to_result(errno::EOPNOTSUPP)),
            (4, 2, errno::to_result(errno::EINVAL)),
        ] {
            frame.set_arg(0, operation);
            frame.set_arg(1, value);
            assert_eq!(sys_prctl(&mut abi, &mut frame), expected);
        }
        clear_mock_current_task();
    }

    #[test_case]
    fn wait4_decodes_zero_extended_negative_pid_at_the_syscall_boundary() {
        use crate::sched::scheduler::{register_task, reset};
        use crate::task::{clear_mock_current_task, set_mock_current_task};
        reset();
        let parent = Task::new("wait4-pid-width".into(), 0, TaskType::User);
        parent.init();
        let parent = get_task_by_id(register_task(parent)).unwrap();
        let child = Task::new("wait4-live-child".into(), 0, TaskType::User);
        child.init();
        let child = get_task_by_id(register_task(child)).unwrap();
        assert!(parent.adopt_registered_child(&child));
        let code = 0x2000_0000;
        parent.allocate_stack_pages(code, 1).unwrap();
        copy_to_user(&parent, code, &0x73u32.to_ne_bytes()).unwrap();
        set_mock_current_task(parent.clone());
        let mut abi = LinuxAbi::default();
        for encoded in [u32::MAX as usize, usize::MAX] {
            let mut frame = Trapframe::new();
            frame.set_pc(code as u64);
            frame.set_arg(0, encoded);
            frame.set_arg(1, 0);
            frame.set_arg(2, 1); // WNOHANG, with one live process child.
            assert_eq!(sys_wait4(&mut abi, &mut frame), 0);
        }
        clear_mock_current_task();
    }

    #[test_case]
    fn wait4_honors_nohang_and_returns_to_pending_signal_handlers() {
        use crate::sched::scheduler::{
            add_task, register_online_cpu, remove_from_ready_queues, reset,
            set_current_task_for_test,
        };
        use crate::task::TaskState;
        use core::sync::atomic::Ordering;

        reset();
        let cpu = crate::arch::get_cpu().get_cpuid();
        register_online_cpu(cpu);
        let parent = Task::new(String::from("wait4-parent"), 1, TaskType::Kernel);
        parent.init();
        let parent_id = add_task(parent, cpu);
        let parent = get_task_by_id(parent_id).unwrap();
        parent.set_state(TaskState::Running);
        parent.running_cpu.store(cpu, Ordering::SeqCst);
        set_current_task_for_test(cpu, Some(parent_id));
        remove_from_ready_queues(parent_id);

        let child = Task::new(String::from("wait4-child"), 1, TaskType::Kernel);
        child.init();
        let child_id = add_task(child, cpu);
        let child = get_task_by_id(child_id).unwrap();
        remove_from_ready_queues(child_id);
        assert!(parent.adopt_registered_child(&child));
        let child_pid = parent.get_namespace().resolve_local_id(child_id).unwrap();
        let status = core::ptr::null_mut();

        for pid in [-1, child_pid as isize] {
            assert_eq!(
                wait4_for_task(&parent, parent.get_trapframe(), pid, status, 1),
                0
            );
            assert_eq!(parent.get_state(), TaskState::Running);
        }

        parent
            .event_queue
            .lock()
            .enqueue(crate::ipc::event::Event::immediate_process_control(
                parent_id as u32,
                crate::ipc::event::ProcessControlType::Interrupt,
            ));
        for pid in [-1, child_pid as isize] {
            assert_eq!(
                wait4_for_task(&parent, parent.get_trapframe(), pid, status, 0),
                errno::to_result(errno::EINTR)
            );
            assert_eq!(parent.get_state(), TaskState::Running);
        }

        parent.event_queue.lock().dequeue();
        child.set_exit_status(0);
        child.set_state(TaskState::Zombie);
        // A second observer may already have consumed the coalesced exit
        // notification. The child's state must still prevent a new wait.
        let child_waker = crate::task::get_waitpid_waker(child_id);
        child_waker.wake_all();
        assert_eq!(
            child_waker
                .clone()
                .wait_result_owned(parent_id, parent.get_trapframe()),
            crate::sync::waker::WaitResult::Woken
        );
        assert_eq!(
            child_waker
                .clone()
                .wait_result_until_owned(parent_id, parent.get_trapframe(), || {
                    child_wait_can_complete(&parent, child_id, false)
                }),
            crate::sync::waker::WaitResult::Woken
        );
        assert_eq!(child_waker.waiting_count(), 0);
        assert_eq!(
            wait4_for_task(&parent, parent.get_trapframe(), -1, status, 1),
            child_pid
        );
        // Reaping can remove the old waker before another waiter registers.
        // A fresh queue has no wake credit, but the missing child is decisive.
        crate::task::cleanup_task_waker(child_id);
        let fresh = crate::task::get_waitpid_waker(child_id);
        assert_eq!(
            fresh
                .clone()
                .wait_result_until_owned(parent_id, parent.get_trapframe(), || {
                    child_wait_can_complete(&parent, child_id, false)
                }),
            crate::sync::waker::WaitResult::Woken
        );
        assert_eq!(fresh.waiting_count(), 0);
        let any = crate::task::get_parent_waitpid_waker(parent_id);
        assert_eq!(
            any.clone()
                .wait_result_until_owned(parent_id, parent.get_trapframe(), || {
                    any_child_wait_can_complete(&parent, false)
                }),
            crate::sync::waker::WaitResult::Woken
        );
        assert_eq!(any.waiting_count(), 0);
        assert_eq!(
            wait4_for_task(&parent, parent.get_trapframe(), -1, status, 1),
            errno::to_result(errno::ECHILD)
        );

        set_current_task_for_test(cpu, None);
        parent.running_cpu.store(usize::MAX, Ordering::SeqCst);
        drop(child);
        drop(parent);
        reset();
    }

    #[test_case]
    fn wait4_reports_a_stop_once_with_wuntraced() {
        use crate::sched::scheduler::{
            add_task, register_online_cpu, remove_from_ready_queues, reset,
            set_current_task_for_test,
        };
        use crate::task::TaskState;
        use core::sync::atomic::Ordering;

        reset();
        let cpu = crate::arch::get_cpu().get_cpuid();
        register_online_cpu(cpu);
        let parent = Task::new(String::from("wuntraced-parent"), 1, TaskType::Kernel);
        parent.init();
        let parent_id = add_task(parent, cpu);
        let parent = get_task_by_id(parent_id).unwrap();
        parent.set_state(TaskState::Running);
        parent.running_cpu.store(cpu, Ordering::SeqCst);
        set_current_task_for_test(cpu, Some(parent_id));
        remove_from_ready_queues(parent_id);
        let child = Task::new(String::from("wuntraced-child"), 1, TaskType::Kernel);
        child.init();
        let child_id = add_task(child, cpu);
        let child = get_task_by_id(child_id).unwrap();
        remove_from_ready_queues(child_id);
        assert!(parent.adopt_registered_child(&child));
        let child_pid = parent.get_namespace().resolve_local_id(child_id).unwrap();
        let status = core::ptr::null_mut();
        const WNOHANG: usize = 1;

        // SIGTSTP stops the child. Without WUNTRACED nothing is reported.
        child.mark_stopped(20);
        assert!(child_wait_can_complete(&parent, child_id, true));
        assert!(!child_wait_can_complete(&parent, child_id, false));
        assert_eq!(
            wait4_for_task(&parent, parent.get_trapframe(), -1, status, WNOHANG),
            0
        );
        // With it, the stop is reported once, to either form of wait.
        assert_eq!(
            wait4_for_task(
                &parent,
                parent.get_trapframe(),
                -1,
                status,
                WNOHANG | WUNTRACED
            ),
            child_pid
        );
        assert_eq!(
            wait4_for_task(
                &parent,
                parent.get_trapframe(),
                child_pid as isize,
                status,
                WNOHANG | WUNTRACED
            ),
            0
        );
        assert!(!any_child_wait_can_complete(&parent, true));
        child.mark_stopped(19);
        assert_eq!(
            wait4_for_task(
                &parent,
                parent.get_trapframe(),
                child_pid as isize,
                status,
                WNOHANG | WUNTRACED
            ),
            child_pid
        );

        set_current_task_for_test(cpu, None);
        parent.running_cpu.store(usize::MAX, Ordering::SeqCst);
        drop(child);
        drop(parent);
        reset();
    }

    #[test_case]
    fn linux_cpu_mask_uses_native_word_layout() {
        let mask = (1usize << 1) | (1usize << 3);
        assert_eq!(cpu_mask_from_bytes(mask.to_ne_bytes()), mask);
    }

    #[test_case]
    fn linux_getpriority_raw_encoding_covers_nice_range() {
        assert_eq!(linux_raw_priority(SCHED_NICE_MIN), 40);
        assert_eq!(linux_raw_priority(0), 20);
        assert_eq!(linux_raw_priority(SCHED_NICE_MAX), 1);
    }

    #[test_case]
    fn scheduler_queries_keep_rpc_donations_out_of_userspace_policy() {
        use crate::sched::scheduler::{register_task, reset};
        use crate::task::{clear_mock_current_task, set_mock_current_task};
        reset();
        let task = Task::new("sched-query-donation".into(), 0, TaskType::User);
        task.init();
        let task = get_task_by_id(register_task(task)).unwrap();
        let address = 0x2000_0000;
        task.allocate_stack_pages(address, 1).unwrap();
        copy_to_user(&task, address, &0x73u32.to_ne_bytes()).unwrap();
        set_mock_current_task(task.clone());
        let mut abi = LinuxAbi::default();
        let donation = crate::task::fixed_priority::PriorityLease::enter(&task, 8).unwrap();
        for base in [0, 3] {
            task.fixed_priority.configure(base);
            let mut frame = Trapframe::new();
            frame.set_pc(address as u64);
            frame.set_arg(0, 0);
            assert_eq!(
                sys_sched_getscheduler(&mut abi, &mut frame),
                usize::from(base != 0)
            );
            frame.set_pc(address as u64);
            frame.set_arg(1, address + 16);
            assert_eq!(sys_sched_getparam(&mut abi, &mut frame), 0);
            let mut bytes = [0; 4];
            copy_from_user(&task, address + 16, &mut bytes).unwrap();
            assert_eq!(i32::from_ne_bytes(bytes), i32::from(base));
            assert_eq!(task.fixed_priority.effective(), 8);
        }
        drop(donation);
        clear_mock_current_task();
        drop(task);
        reset();
    }

    #[test_case]
    fn linux_scheduler_controls_reject_kernel_tasks() {
        let kernel_task = Task::new(alloc::string::String::from("Kernel"), 0, TaskType::Kernel);
        let user_task = Task::new(alloc::string::String::from("User"), 0, TaskType::User);

        assert!(!is_linux_scheduler_target(&kernel_task));
        assert!(is_linux_scheduler_target(&user_task));
    }

    #[test_case]
    fn prctl_task_name_stops_at_nul_and_linux_limit() {
        let mut nul_terminated = [b'x'; TASK_COMM_LEN];
        nul_terminated[..5].copy_from_slice(b"hello");
        nul_terminated[5] = 0;
        assert_eq!(prctl_task_name(&nul_terminated), "hello");

        let full = [b'a'; TASK_COMM_LEN];
        assert_eq!(prctl_task_name(&full), "aaaaaaaaaaaaaaa");
    }
}
