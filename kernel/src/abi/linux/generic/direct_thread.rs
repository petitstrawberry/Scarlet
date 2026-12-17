//! Threads of a linked application.
//!
//! A thread is a kernel task that shares the application's address space,
//! descriptors and thread group. It runs on the stack the caller gives it, and
//! moves to its own kernel stack to exit, because exiting releases the other.
//!
//! The raw `clone` entry returns a second time on the new stack, which a
//! function call cannot do. This entry starts a function instead.

use core::sync::atomic::{AtomicUsize, Ordering};

use super::{
    direct::{self, DirectState},
    errno,
};
use crate::{
    abi::linux::generic::LinuxAbi,
    arch::Trapframe,
    environment::{PAGE_SIZE, TASK_KERNEL_STACK_SIZE},
    object::capability::memory_mapping::{AccessKind, AccessOp},
    sched::scheduler,
    task::{CloneFlags, CloneFlagsDef, ExitStatusPolicy, Task, mytask},
};

/// Application threads that have not exited, the initial one included.
static LIVE: AtomicUsize = AtomicUsize::new(1);

/// What a new thread runs.
#[derive(Clone, Copy)]
pub(crate) struct ThreadStart {
    function: usize,
    argument: usize,
    /// Top of the stack.
    stack: usize,
    thread_pointer: usize,
}

/// Start a thread of the calling application. See [`clone_thread`] for the
/// parameters.
pub(super) fn clone(
    start: ThreadStart,
    stack_size: usize,
    parent_tid: usize,
    clear_tid: usize,
) -> isize {
    direct::invoke(|abi, parent| {
        match spawn(abi, parent, start, stack_size, parent_tid, clear_tid) {
            Ok(tid) => tid,
            Err(error) => errno::to_result(error),
        }
    })
}

fn spawn(
    abi: &LinuxAbi,
    parent: &Task,
    start: ThreadStart,
    stack_size: usize,
    parent_tid: usize,
    clear_tid: usize,
) -> Result<usize, usize> {
    // The kernel's handlers run on this stack too.
    if stack_size < TASK_KERNEL_STACK_SIZE || start.stack < stack_size || start.stack % 16 != 0 {
        return Err(errno::EINVAL);
    }
    populate(parent, start.stack - stack_size, start.stack)?;

    let mut flags = CloneFlags::new();
    for flag in [
        CloneFlagsDef::Vm,
        CloneFlagsDef::Fs,
        CloneFlagsDef::Files,
        CloneFlagsDef::Thread,
    ] {
        flags.set(flag);
    }
    let child = parent.clone_task(flags).map_err(|_| errno::EAGAIN)?;
    // pthread_join waits for `clear_tid`, so nobody collects the status.
    child.set_exit_status_policy(ExitStatusPolicy::Discard);
    child.vcpu.lock().set_pc(run as fn() as usize as u64);
    let child_abi = abi.for_application_thread(parent, &child);
    child.set_linux_clear_child_tid((clear_tid != 0).then_some(clear_tid));
    // SAFETY: The child is not registered yet, so nothing else can reach its
    // task-local state.
    unsafe {
        *child.direct_abi_state.get_mut() = Some(alloc::boxed::Box::new(DirectState {
            abi: child_abi,
            thread_start: Some(start),
        }));
    }

    let cpu = scheduler::select_cpu_for_task(&child);
    let id = scheduler::try_register_task(child).map_err(|_| errno::EAGAIN)?;
    let child = crate::task::get_task_by_id(id).ok_or(errno::EAGAIN)?;
    let _ = parent.adopt_registered_child(&child);
    let tid = child.get_namespace_id();
    if parent_tid != 0 {
        let _ = crate::library::std::usercopy::copy_to_user(
            parent,
            parent_tid,
            &(tid as i32).to_ne_bytes(),
        );
    }
    LIVE.fetch_add(1, Ordering::Relaxed);
    scheduler::enqueue_task(id, cpu);
    Ok(tid)
}

/// Back `start..end` with memory now. A trap saves its frame on the stack it
/// interrupts, so a stack cannot be faulted in on demand.
fn populate(task: &Task, start: usize, end: usize) -> Result<(), usize> {
    for vaddr in (start & !(PAGE_SIZE - 1)..end).step_by(PAGE_SIZE) {
        let mapped = task
            .vm_manager
            .get_root_page_table()
            .is_some_and(|mut table| table.translate(vaddr).is_some());
        if !mapped {
            task.vm_manager
                .lazy_map_page_with(AccessKind {
                    op: AccessOp::Store,
                    vaddr,
                    size: None,
                })
                .map_err(|_| errno::EFAULT)?;
        }
    }
    Ok(())
}

/// First code of a new thread, on its kernel stack.
fn run() {
    let task = mytask().expect("a thread runs as a task");
    // SAFETY: This is the task's own state, set before it was registered.
    let start = unsafe { DirectState::of(&task) }
        .and_then(|state| state.thread_start.take())
        .expect("a thread has a start function");
    crate::arch::app_thread::set_thread_pointer(start.thread_pointer);
    // SAFETY: `spawn` backed this stack, and its caller gave it to the thread.
    unsafe { crate::arch::app_thread::enter(start.function, start.argument, start.stack, exited) }
}

extern "C" fn exited(status: i32) -> ! {
    exit(status, 0, 0)
}

/// End the calling thread, releasing `length` bytes mapped at `address` (its
/// stack, or nothing). The last thread ends the image.
pub(super) fn exit(status: i32, address: usize, length: usize) -> ! {
    crate::arch::interrupt::disable_interrupts();
    if LIVE.fetch_sub(1, Ordering::Relaxed) == 1 {
        direct::halt_with_status(status, "exit");
    }
    let task = mytask().expect("a thread runs as a task");
    // The top of the kernel stack holds the task's trap frame.
    let top = (task.get_kernel_stack_top() - core::mem::size_of::<Trapframe>()) & !15;
    drop(task);
    // SAFETY: Nothing on the kernel stack is used again: the thread started
    // there and never returns there.
    unsafe { crate::arch::app_thread::leave(address, length, top, finish) }
}

extern "C" fn finish(address: usize, length: usize) -> ! {
    {
        let task = mytask().expect("a thread runs as a task");
        // SAFETY: This is the task's own state and no handler is running.
        unsafe { *task.direct_abi_state.get_mut() = None };
        task.exit_with_cleanup(0, |task| {
            task.unmap_thread_cleanup_range(address, length);
            // Whoever waits for this may release the thread's stack.
            task.clear_linux_child_tid_on_exit();
        });
    }
    unreachable!("an exited thread was scheduled");
}

/// Start `function(argument)` on a new thread.
///
/// * `stack` - top of the stack, 16-byte aligned; at least as large as a kernel
///   stack, because the kernel's handlers run on it.
/// * `stack_size` - bytes below `stack` the thread may use.
/// * `parent_tid` - where to store the thread's ID before it starts, or 0.
/// * `thread_pointer` - the thread's initial thread pointer.
/// * `clear_tid` - an `int` to clear, with a futex wake, when the thread no
///   longer uses its stack, or 0.
///
/// Returns the thread's ID or a negative error number.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn scarlet_unikernel_linux_clone_thread(
    function: usize,
    argument: usize,
    stack: usize,
    stack_size: usize,
    parent_tid: usize,
    thread_pointer: usize,
    clear_tid: usize,
) -> isize {
    let start = ThreadStart {
        function,
        argument,
        stack,
        thread_pointer,
    };
    clone(start, stack_size, parent_tid, clear_tid)
}

/// Unmap `length` bytes at `address`, which may hold the calling thread's
/// stack, and end the thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn scarlet_unikernel_linux_exit_unmap(address: usize, length: usize) -> ! {
    exit(0, address, length)
}
