//! Coordinate group exit with synchronous kernel transactions whose stacks
//! own kernel or driver guards. Admission and closing share a single atomic so
//! a new transaction cannot slip between the exit check and the drain.
//!
//! The other threads then leave the kernel as if a signal had arrived, because
//! a system call refers to kernel objects from its stack. A stack that is thrown
//! away with such references on it keeps the objects forever.

use core::sync::atomic::{AtomicUsize, Ordering};

use alloc::vec::Vec;

use crate::sync::{IrqSpinLock, Waker};
use crate::task::{BlockedType, Task, TaskState, get_task_by_id};

const CLOSING: usize = 1 << (usize::BITS - 1);
/// How long threads have to leave the kernel. One that does not, because it
/// waits for something that a signal must not interrupt, loses its stack along
/// with the references on it.
const LEAVE_TIMEOUT_NS: u64 = 200_000_000;
/// A thread can also end by itself, which wakes nobody.
const LEAVE_RECHECK_NS: u64 = 10_000_000;

pub(super) struct GroupExit {
    state: AtomicUsize,
    drained: Waker,
    /// The thread that the others make way for, once they have to.
    owner: AtomicUsize,
    /// Threads that wait at the user-return boundary, with nothing on their
    /// kernel stacks.
    parked: IrqSpinLock<Vec<usize>>,
    left: Waker,
}

impl GroupExit {
    pub(super) fn new() -> Self {
        Self {
            state: AtomicUsize::new(0),
            drained: Waker::new_uninterruptible("thread_group_transaction_drain"),
            owner: AtomicUsize::new(0),
            parked: IrqSpinLock::new(Vec::new()),
            left: Waker::new_uninterruptible("thread_group_leave"),
        }
    }

    pub(super) fn started(&self) -> bool {
        self.state.load(Ordering::Acquire) & CLOSING != 0
    }

    /// Elect the teardown owner and stop admitting new transactions.
    pub(super) fn start(&self) -> bool {
        self.state.fetch_or(CLOSING, Ordering::AcqRel) & CLOSING == 0
    }

    pub(super) fn wait_for_transactions(&self) {
        while self.state.load(Ordering::Acquire) != CLOSING {
            let task = super::mytask().expect("draining kernel transactions requires a task");
            self.drained
                .wait_with_condition(task.get_id(), task.get_trapframe(), None, 0, || {
                    self.state.load(Ordering::Acquire) == CLOSING
                });
        }
    }

    /// Whether the thread `id` has to leave the kernel, for another one to end
    /// the group.
    pub(super) fn is_retiring(&self, id: usize) -> bool {
        let owner = self.owner.load(Ordering::SeqCst);
        owner != 0 && owner != id
    }

    /// Record that the thread `id` has left the kernel for good.
    pub(super) fn park(&self, id: usize) {
        self.parked.lock().push(id);
        self.left.wake_all();
    }

    /// Have the other threads of the group leave the kernel, so that each drops
    /// what its system call refers to before its stack goes away. `owner` is
    /// the current task, which ends the group.
    pub(super) fn retire_others(&self, owner: &Task) {
        let mut others: Vec<usize> = super::get_task_pool()
            .task_ids_snapshot()
            .into_iter()
            .filter(|&id| id != owner.get_id())
            .filter(|&id| {
                get_task_by_id(id)
                    .is_some_and(|task| task.get_thread_group_id() == owner.get_thread_group_id())
            })
            .collect();
        if others.is_empty() {
            return;
        }
        self.owner.store(owner.get_id(), Ordering::SeqCst);
        for &id in &others {
            let Some(task) = get_task_by_id(id) else {
                continue;
            };
            // As for a signal: a thread that begins to wait looks at the owner
            // and publishes its state under this lock.
            let events = task.event_queue.lock();
            let waits = task.get_state() == TaskState::Blocked(BlockedType::Interruptible);
            drop(events);
            if waits {
                crate::sched::scheduler::wake_task(id);
            }
        }

        let deadline = crate::timer::get_time_ns().saturating_add(LEAVE_TIMEOUT_NS);
        let mut all_left = || {
            let parked = self.parked.lock();
            others.retain(|id| {
                !parked.contains(id)
                    && get_task_by_id(*id).is_some_and(|task| {
                        !matches!(task.get_state(), TaskState::Zombie | TaskState::Terminated)
                    })
            });
            others.is_empty()
        };
        while !all_left() && crate::timer::get_time_ns() < deadline {
            self.left.wait_with_condition(
                owner.get_id(),
                owner.get_trapframe(),
                Some(LEAVE_RECHECK_NS),
                0,
                &mut all_left,
            );
        }
    }

    fn admit(&self) -> Result<(), &'static str> {
        self.state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state < CLOSING - 1).then(|| state + 1)
            })
            .map_err(|_| "process is exiting")?;
        Ok(())
    }

    fn finish(&self) {
        if self.state.fetch_sub(1, Ordering::AcqRel) == CLOSING + 1 {
            self.drained.wake_all();
        }
    }
}

#[must_use]
pub(crate) struct KernelTransaction(super::CurrentTaskRef);

impl Drop for KernelTransaction {
    fn drop(&mut self) {
        self.0.group_exit.finish();
    }
}

/// Keep a userspace caller alive until a bounded synchronous kernel operation
/// releases its guards. Kernel workers already own their lifetime.
/// Do not use around waits for other userspace tasks or async completion tickets.
pub(crate) fn kernel_transaction() -> Result<Option<KernelTransaction>, &'static str> {
    let Some(task) = super::mytask().filter(|task| task.task_type == super::TaskType::User) else {
        return Ok(None);
    };
    task.group_exit.admit()?;
    Ok(Some(KernelTransaction(task)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn closing_a_group_drains_admitted_transactions_and_rejects_new_ones() {
        let group = GroupExit::new();
        group.admit().unwrap();
        group.admit().unwrap();
        assert!(group.start());
        assert!(!group.start());
        assert!(group.admit().is_err());
        group.finish();
        assert_eq!(group.state.load(Ordering::Acquire), CLOSING + 1);
        group.finish();
        group.wait_for_transactions();
        assert!(group.admit().is_err());
    }

    #[test_case]
    fn only_the_owner_of_a_group_exit_may_still_wait() {
        let group = GroupExit::new();
        assert!(!group.is_retiring(7));
        assert!(group.start());
        // Transactions that were admitted before still finish undisturbed.
        assert!(!group.is_retiring(7));
        group.owner.store(5, Ordering::SeqCst);
        assert!(group.is_retiring(7));
        assert!(!group.is_retiring(5));
    }
}
