//! Futexes, private to a process and known by their address.

use super::status::{Result, Status};
use crate::{
    sync::{Mutex, Waker},
    task::Task,
};
use alloc::{collections::BTreeMap, sync::Arc};
use core::sync::atomic::{AtomicU32, Ordering};

/// A futex that threads wait for.
struct Futex {
    waker: Arc<Waker>,
    /// Counts the wakes.
    wakes: AtomicU32,
}

/// The futexes of a process that threads wait for.
#[derive(Default)]
pub(super) struct Futexes(Mutex<BTreeMap<usize, Arc<Futex>>>);

/// A thread's wait for a futex, which ends when this is dropped.
pub(super) struct Waiting<'a> {
    futexes: &'a Futexes,
    address: usize,
    futex: Option<Arc<Futex>>,
    /// The count of wakes at the start.
    wakes: u32,
}

impl Waiting<'_> {
    pub(super) fn waker(&self) -> Arc<Waker> {
        self.futex().waker.clone()
    }

    /// Whether the futex was woken since the wait began.
    pub(super) fn is_over(&self) -> bool {
        self.futex().wakes.load(Ordering::Acquire) != self.wakes
    }

    fn futex(&self) -> &Futex {
        self.futex.as_ref().expect("taken only by drop")
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut futexes = self.futexes.0.lock();
        self.futex = None;
        // The map has the last reference if nobody else waits.
        if futexes
            .get(&self.address)
            .is_some_and(|futex| Arc::strong_count(futex) == 1)
        {
            futexes.remove(&self.address);
        }
    }
}

impl Futexes {
    /// Begin to wait for the futex at `address`. The caller checks its value
    /// next: every later change is followed by a wake that this wait notices.
    pub(super) fn wait(&self, address: usize) -> Result<Waiting<'_>> {
        check(address)?;
        let futex = self
            .0
            .lock()
            .entry(address)
            .or_insert_with(|| {
                Arc::new(Futex {
                    waker: Arc::new(Waker::new_interruptible("zircon_futex")),
                    wakes: AtomicU32::new(0),
                })
            })
            .clone();
        Ok(Waiting {
            futexes: self,
            address,
            wakes: futex.wakes.load(Ordering::Acquire),
            futex: Some(futex),
        })
    }

    /// Wake up to `count` of the threads that wait for the futex at `address`,
    /// and those that have not gone to sleep yet.
    pub(super) fn wake(&self, address: usize, count: u32) -> Result<()> {
        check(address)?;
        let futexes = self.0.lock();
        let Some(futex) = futexes.get(&address) else {
            return Ok(());
        };
        if count == 0 {
            return Ok(());
        }
        futex.wakes.fetch_add(1, Ordering::AcqRel);
        if count == u32::MAX {
            futex.waker.wake_all();
            return Ok(());
        }
        for _ in 0..count {
            if !futex.waker.wake_one() {
                break;
            }
        }
        Ok(())
    }
}

fn check(address: usize) -> Result<()> {
    if address == 0 || !address.is_multiple_of(4) {
        return Err(Status::InvalidArgs);
    }
    Ok(())
}

/// Read the futex at `address`.
pub(super) fn load(task: &Task, address: usize) -> Result<u32> {
    check(address)?;
    let word = task
        .vm_manager
        .translate_user_to_kva_for_read(address)
        .ok_or(Status::InvalidArgs)? as *const AtomicU32;
    // SAFETY: an aligned word of the program's memory, which stays mapped in
    // the kernel.
    Ok(unsafe { &*word }.load(Ordering::Acquire))
}

/// Change the futex at `address`.
pub(super) fn store(task: &Task, address: usize, value: u32) -> Result<()> {
    check(address)?;
    let word = task
        .vm_manager
        .translate_to_kva_for_write(address)
        .ok_or(Status::InvalidArgs)? as *const AtomicU32;
    // SAFETY: as in `load`, and the program may write it.
    unsafe { &*word }.store(value, Ordering::Release);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn a_wake_before_the_sleep_is_not_lost() {
        let futexes = Futexes::default();
        assert!(futexes.wait(0x1001).is_err());
        futexes.wake(0x1000, 1).unwrap();
        let first = futexes.wait(0x1000).unwrap();
        let second = futexes.wait(0x1000).unwrap();
        assert!(!first.is_over());
        futexes.wake(0x2000, 1).unwrap();
        futexes.wake(0x1000, 0).unwrap();
        assert!(!first.is_over());
        futexes.wake(0x1000, 1).unwrap();
        assert!(first.is_over() && second.is_over());
        assert!(!futexes.wait(0x1000).unwrap().is_over());
        drop(first);
        assert_eq!(futexes.0.lock().len(), 1);
        drop(second);
        assert_eq!(futexes.0.lock().len(), 0);
    }
}
