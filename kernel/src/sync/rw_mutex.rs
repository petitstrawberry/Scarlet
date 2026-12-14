//! Native sleepable reader-writer lock.
//!
//! [`RwMutex`] lets any number of readers or one writer hold it, sleeping on a
//! scheduler wait queue while contended, like [`crate::sync::Mutex`]. Writers
//! take precedence: once a writer waits, new readers wait behind it, so a
//! stream of readers cannot starve writers. It is not reentrant: a reader that
//! reads again while a writer waits deadlocks.

extern crate alloc;

use alloc::collections::VecDeque;
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::sync::IrqSpinLock;
use crate::task::{AtomicTaskState, BlockedType, TaskState};

/// The state's writer bit; the rest counts readers.
const WRITER: usize = 1 << (usize::BITS - 1);

/// A task-context reader-writer lock that sleeps while contended.
///
/// Holding it does not change the CPU's preemption count. `read()` and
/// `write()` must be called from preemptible task context; `try_read()` and
/// `try_write()` never sleep.
pub struct RwMutex<T> {
    state: AtomicUsize,
    writers_waiting: AtomicUsize,
    waiters: IrqSpinLock<VecDeque<usize>>,
    data: UnsafeCell<T>,
}

// SAFETY: readers share `&T` across CPUs, writers own it exclusively.
unsafe impl<T: Send + Sync> Send for RwMutex<T> {}
unsafe impl<T: Send + Sync> Sync for RwMutex<T> {}

impl<T> RwMutex<T> {
    pub const fn new(value: T) -> Self {
        Self {
            state: AtomicUsize::new(0),
            writers_waiting: AtomicUsize::new(0),
            waiters: IrqSpinLock::new(VecDeque::new()),
            data: UnsafeCell::new(value),
        }
    }

    /// Share the lock, sleeping while a writer holds it or waits for it.
    #[track_caller]
    pub fn read(&self) -> RwMutexReadGuard<'_, T> {
        assert!(
            crate::sync::preemptible(),
            "RwMutex::read called while preemption is disabled"
        );
        if !self.try_acquire_read() {
            self.contended(false);
        }
        RwMutexReadGuard::new(self)
    }

    /// Hold the lock alone, sleeping while anyone else holds it.
    #[track_caller]
    pub fn write(&self) -> RwMutexWriteGuard<'_, T> {
        assert!(
            crate::sync::preemptible(),
            "RwMutex::write called while preemption is disabled"
        );
        if !self.try_acquire_write() {
            self.writers_waiting.fetch_add(1, Ordering::AcqRel);
            self.contended(true);
            self.writers_waiting.fetch_sub(1, Ordering::AcqRel);
        }
        RwMutexWriteGuard::new(self)
    }

    pub fn try_read(&self) -> Option<RwMutexReadGuard<'_, T>> {
        self.try_acquire_read().then(|| RwMutexReadGuard::new(self))
    }

    pub fn try_write(&self) -> Option<RwMutexWriteGuard<'_, T>> {
        self.try_acquire_write()
            .then(|| RwMutexWriteGuard::new(self))
    }

    fn try_acquire_read(&self) -> bool {
        let mut state = self.state.load(Ordering::Relaxed);
        loop {
            if state & WRITER != 0 || self.writers_waiting.load(Ordering::Acquire) != 0 {
                return false;
            }
            match self.state.compare_exchange_weak(
                state,
                state + 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => state = actual,
            }
        }
    }

    fn try_acquire_write(&self) -> bool {
        self.state
            .compare_exchange(0, WRITER, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    #[cold]
    #[track_caller]
    fn contended(&self, writer: bool) {
        let task =
            crate::task::mytask().expect("contended RwMutex requires a current schedulable task");
        let task_id = task.get_id();
        loop {
            {
                // Retrying under the waiter lock closes the release/enqueue
                // race: a release either sees this waiter, or this retry sees
                // the release.
                let mut waiters = self.waiters.lock();
                let acquired = if writer {
                    self.try_acquire_write()
                } else {
                    self.try_acquire_read()
                };
                if acquired {
                    return;
                }
                match transition_waiter_to_blocked(&task.state) {
                    Ok(true) => {
                        crate::sched::scheduler::mark_blocked(task_id);
                        if !waiters.contains(&task_id) {
                            waiters.push_back(task_id);
                        }
                    }
                    Ok(false) => {
                        // A terminal task leaves for good: it must not keep
                        // readers waiting behind its writer intent.
                        if writer {
                            self.writers_waiting.fetch_sub(1, Ordering::AcqRel);
                            drop(waiters);
                            self.wake_all();
                        }
                    }
                    Err(actual) => {
                        drop(waiters);
                        panic!(
                            "RwMutex waiter task {} is not running (state={:?})",
                            task_id, actual
                        );
                    }
                }
            }
            crate::sched::scheduler::schedule(task.get_trapframe());
        }
    }

    fn release_read(&self) {
        if self.state.fetch_sub(1, Ordering::Release) == 1 {
            self.wake_all();
        }
    }

    fn release_write(&self) {
        self.state.fetch_and(!WRITER, Ordering::Release);
        self.wake_all();
    }

    /// Wake every waiter to retry: readers may all proceed, and a writer
    /// that loses the race sleeps again.
    fn wake_all(&self) {
        let waiting: VecDeque<usize> = core::mem::take(&mut *self.waiters.lock());
        for task_id in waiting {
            crate::sched::scheduler::wake_task(task_id);
        }
    }
}

fn transition_waiter_to_blocked(state: &AtomicTaskState) -> Result<bool, TaskState> {
    let blocked = TaskState::Blocked(BlockedType::Uninterruptible);
    match state.compare_exchange(
        TaskState::Running,
        blocked,
        Ordering::SeqCst,
        Ordering::SeqCst,
    ) {
        Ok(_) => Ok(true),
        Err(TaskState::Zombie | TaskState::Terminated) => Ok(false),
        Err(actual) => Err(actual),
    }
}

impl<T: Default> Default for RwMutex<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> core::fmt::Debug for RwMutex<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let state = self.state.load(Ordering::Relaxed);
        f.debug_struct("RwMutex")
            .field("writer", &(state & WRITER != 0))
            .field("readers", &(state & !WRITER))
            .field(
                "writers_waiting",
                &self.writers_waiting.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

/// Shared access to an [`RwMutex`]'s data.
pub struct RwMutexReadGuard<'a, T> {
    lock: &'a RwMutex<T>,
    _not_send: PhantomData<*mut ()>,
}

impl<'a, T> RwMutexReadGuard<'a, T> {
    fn new(lock: &'a RwMutex<T>) -> Self {
        Self {
            lock,
            _not_send: PhantomData,
        }
    }
}

impl<T> core::ops::Deref for RwMutexReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: readers only share the data.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> Drop for RwMutexReadGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.release_read();
    }
}

/// Exclusive access to an [`RwMutex`]'s data.
pub struct RwMutexWriteGuard<'a, T> {
    lock: &'a RwMutex<T>,
    _not_send: PhantomData<*mut ()>,
}

impl<'a, T> RwMutexWriteGuard<'a, T> {
    fn new(lock: &'a RwMutex<T>) -> Self {
        Self {
            lock,
            _not_send: PhantomData,
        }
    }
}

impl<T> core::ops::Deref for RwMutexWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the writer holds the lock alone.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> core::ops::DerefMut for RwMutexWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for RwMutexWriteGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.release_write();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::preempt_count;

    #[test_case]
    fn readers_share_and_writers_exclude() {
        let lock = RwMutex::new(1u32);
        let first = lock.read();
        let second = lock.try_read().expect("readers share");
        assert!(lock.try_write().is_none());
        assert_eq!(*first + *second, 2);
        drop(first);
        assert!(lock.try_write().is_none());
        drop(second);
        {
            let mut writer = lock.try_write().expect("unheld");
            *writer = 5;
            assert!(lock.try_read().is_none());
            assert!(lock.try_write().is_none());
        }
        assert_eq!(*lock.read(), 5);
        assert_eq!(preempt_count(), 0);
    }

    #[test_case]
    fn a_waiting_writer_holds_off_new_readers() {
        let lock = RwMutex::new(());
        let reader = lock.read();
        lock.writers_waiting.fetch_add(1, Ordering::AcqRel);
        assert!(lock.try_read().is_none());
        lock.writers_waiting.fetch_sub(1, Ordering::AcqRel);
        assert!(lock.try_read().is_some());
        drop(reader);
        assert!(lock.try_write().is_some());
    }
}
