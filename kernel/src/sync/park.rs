//! Blocking the calling execution context until another context wakes it.
//!
//! This is everything the waiting primitives (sleeping locks, `Waker`) need
//! from whatever runs kernel code: name the caller, find a task by id, block
//! it, and wake a named waiter. With a scheduler these are task-state changes
//! and [`crate::sched::scheduler::schedule`]. A unikernel built without a
//! scheduler has a single execution context. It can wait for interrupts, such
//! as a timer or a device, by stopping the CPU until one is pending and
//! servicing it. It cannot wait for a lock: only it could release one.
//!
//! Only this module names the scheduler, so a kernel without one links none
//! of it through the waiting primitives.

/// Identifies a blocked context to [`wake`].
pub(crate) type WaiterId = usize;

/// What happened when the caller asked to block.
// A single execution context never blocks on a lock, so only the scheduler
// makes these.
#[cfg_attr(not(scheduler), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Blocking {
    /// The caller is marked blocked and must enqueue its [`WaiterId`].
    Blocked,
    /// The caller is exiting. It must not enqueue itself, but still calls
    /// [`Waiter::block`] to leave the CPU.
    Exiting,
}

/// The caller cannot block. Report it with [`CannotBlock::report`] after
/// releasing the lock's internal spin lock, so the panic path does not find
/// it held.
#[derive(Debug)]
pub(crate) struct CannotBlock(Reason);

#[derive(Debug)]
enum Reason {
    #[cfg(scheduler)]
    NotRunning {
        id: WaiterId,
        state: crate::task::TaskState,
    },
    #[cfg(not(scheduler))]
    OnlyContext,
}

impl CannotBlock {
    #[track_caller]
    pub(crate) fn report(self, lock: &'static str) -> ! {
        match self.0 {
            #[cfg(scheduler)]
            Reason::NotRunning { id, state } => {
                panic!("{lock} waiter task {id} is not running (state={state:?})")
            }
            #[cfg(not(scheduler))]
            Reason::OnlyContext => panic!("{lock} is held by the only execution context"),
        }
    }
}

#[cfg(scheduler)]
pub(crate) use scheduled::{
    Waiter, block_current, current_id, dequeue, find_task, mark_blocked, unmark_blocked, wake,
    wake_on, yield_now,
};
#[cfg(not(scheduler))]
pub(crate) use single::{
    Waiter, block_current, current_id, dequeue, find_task, mark_blocked, poll_interrupts,
    unmark_blocked, use_deferred_work, use_interrupts, wake, wake_on, yield_now,
};

#[cfg(scheduler)]
mod scheduled {
    use super::{Blocking, CannotBlock, Reason, WaiterId};
    use crate::sched::scheduler;
    use crate::task::{AtomicTaskState, BlockedType, CurrentTaskRef, Task, TaskState};
    use alloc::sync::Arc;
    use core::sync::atomic::Ordering;

    pub(crate) use crate::task::get_task_by_id as find_task;
    pub(crate) use scheduler::{
        mark_blocked, remove_from_ready_queues as dequeue, unmark_blocked, wake_task as wake,
        wake_task_on as wake_on,
    };

    /// The task running on `cpu`.
    pub(crate) fn current_id(cpu: usize) -> Option<WaiterId> {
        scheduler::current_task_id(cpu)
    }

    // Keep the re-exported signatures what the single-context ones promise.
    const _: fn(usize) -> Option<Arc<Task>> = find_task;

    /// The calling task.
    pub(crate) struct Waiter {
        task: CurrentTaskRef,
    }

    impl Waiter {
        /// The calling task, which `lock` names in its panic message.
        #[track_caller]
        pub(crate) fn current(lock: &'static str) -> Self {
            let Some(task) = crate::task::mytask() else {
                panic!("contended {lock} requires a current schedulable task");
            };
            Self { task }
        }

        pub(crate) fn id(&self) -> WaiterId {
            self.task.get_id()
        }

        /// Mark the caller blocked while the lock's waiter list is still
        /// held, so a release either sees the waiter or the retry sees the
        /// release.
        pub(crate) fn prepare(&self) -> Result<Blocking, CannotBlock> {
            match transition_to_blocked(&self.task.state) {
                Ok(true) => {
                    mark_blocked(self.id());
                    Ok(Blocking::Blocked)
                }
                Ok(false) => Ok(Blocking::Exiting),
                Err(state) => Err(CannotBlock(Reason::NotRunning {
                    id: self.id(),
                    state,
                })),
            }
        }

        /// Switch away until woken. Call it after dropping every spin lock;
        /// the scheduler handles a wake that arrived before this call.
        pub(crate) fn block(&self) {
            scheduler::schedule(self.task.get_trapframe());
        }
    }

    /// Switch away from the calling task, which has already registered with
    /// whatever will wake it. `frame` is the caller's syscall frame.
    pub(crate) fn block_current(frame: &mut crate::arch::Trapframe) {
        scheduler::schedule(frame);
    }

    /// Let another ready task run. `frame` is the caller's syscall frame.
    pub(crate) fn yield_now(frame: &mut crate::arch::Trapframe) {
        scheduler::schedule(frame);
    }

    /// A remote exit can publish a terminal state while the task still owns
    /// its CPU. Keep that state: the task leaves without waiting.
    pub(super) fn transition_to_blocked(state: &AtomicTaskState) -> Result<bool, TaskState> {
        match state.compare_exchange(
            TaskState::Running,
            TaskState::Blocked(BlockedType::Uninterruptible),
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => Ok(true),
            Err(TaskState::Zombie | TaskState::Terminated) => Ok(false),
            Err(actual) => Err(actual),
        }
    }
}

#[cfg(not(scheduler))]
mod single {
    use super::{Blocking, CannotBlock, Reason, WaiterId};
    use crate::arch::trap::interrupt::{service_pending_interrupts, wait_for_interrupt};
    use crate::sync::Once;
    use crate::task::TaskState;
    use core::sync::atomic::Ordering;

    /// The only execution context.
    pub(crate) struct Waiter;

    impl Waiter {
        pub(crate) fn current(_lock: &'static str) -> Self {
            Self
        }

        pub(crate) fn id(&self) -> WaiterId {
            0
        }

        /// Nothing else can release the lock, so waiting would never end.
        pub(crate) fn prepare(&self) -> Result<Blocking, CannotBlock> {
            Err(CannotBlock(Reason::OnlyContext))
        }

        pub(crate) fn block(&self) {
            unreachable!("a single execution context never blocks on a lock");
        }
    }

    pub(crate) use crate::task::get_task_by_id as find_task;

    pub(crate) fn current_id(_cpu: usize) -> Option<WaiterId> {
        crate::task::sole_task().map(|task| task.get_id())
    }

    // There is no run queue: the state change is all there is to blocking.
    pub(crate) fn mark_blocked(_id: WaiterId) {}
    pub(crate) fn unmark_blocked(_id: WaiterId) {}
    pub(crate) fn dequeue(_id: WaiterId) {}

    /// End the wait of the only context. Interrupt service calls this from
    /// within [`block_current`], or before the wait began to block.
    pub(crate) fn wake(id: WaiterId) -> bool {
        let Some(task) = find_task(id) else {
            return false;
        };
        let state = task.state.load(Ordering::SeqCst);
        matches!(state, TaskState::Blocked(_))
            && task
                .state
                .compare_exchange(
                    state,
                    TaskState::Running,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
    }

    pub(crate) fn wake_on(id: WaiterId, _cpu: usize) -> bool {
        wake(id)
    }

    /// Stop the CPU until an interrupt wakes the caller, which has already
    /// registered with whatever will wake it. Interrupts stay masked: the
    /// pending ones are serviced here, by ordinary calls.
    pub(crate) fn block_current(_frame: &mut crate::arch::Trapframe) {
        let task = crate::task::sole_task().expect("waiting before the application started");
        while matches!(task.state.load(Ordering::SeqCst), TaskState::Blocked(_)) {
            wait_for_interrupt();
            service_pending_interrupts();
            run_deferred_work();
        }
    }

    /// There is no other context to run.
    pub(crate) fn yield_now(_frame: &mut crate::arch::Trapframe) {}

    /// Set once something depends on interrupts. A pointer, so that only an
    /// image that calls [`use_interrupts`] links their service.
    static SERVICE: Once<fn()> = Once::new();

    /// Service pending interrupts at every system call from now on, so that
    /// what they announce is seen by a caller that polls instead of waiting.
    pub(crate) fn use_interrupts() {
        SERVICE.call_once(|| {
            // The source is enabled, but interrupts stay masked.
            crate::arch::interrupt::enable_external_interrupts();
            service_pending_interrupts
        });
    }

    /// Service pending interrupts if anything depends on them.
    pub(crate) fn poll_interrupts() {
        if let Some(service) = SERVICE.get() {
            service();
        }
        run_deferred_work();
    }

    /// What an interrupt handler leaves for a task to finish, such as
    /// delivering received packets. With a scheduler a kernel task does it.
    static DEFERRED: Once<fn()> = Once::new();

    /// Run `work` whenever interrupts have been serviced, from now on. Only
    /// the first caller's work is kept.
    #[allow(dead_code)] // Only a component with such work calls it.
    pub(crate) fn use_deferred_work(work: fn()) {
        DEFERRED.call_once(|| work);
    }

    fn run_deferred_work() {
        if let Some(work) = DEFERRED.get() {
            work();
        }
    }
}

#[cfg(all(test, scheduler))]
mod tests {
    use super::scheduled::transition_to_blocked;
    use crate::task::{AtomicTaskState, TaskState};
    use core::sync::atomic::Ordering;

    #[test_case]
    fn waiter_transition_preserves_terminal_states() {
        for terminal in [TaskState::Zombie, TaskState::Terminated] {
            let state = AtomicTaskState::new(terminal);
            assert_eq!(transition_to_blocked(&state), Ok(false));
            assert_eq!(state.load(Ordering::SeqCst), terminal);
        }
    }
}
