//! Per-CPU data with exclusive borrows checked at run time.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch::get_cpu;
use crate::environment::MAX_NUM_CPUS;
use crate::sync::PreemptGuard;

/// Data that a [`CpuRefCell`] can hold.
///
/// The type itself does not have to be `Send`. `#[derive(CpuBound)]` makes a
/// struct neither `Send` nor `Sync`, so that a borrow of it cannot reach another
/// CPU, and checks that its fields are `Send`.
///
/// # Safety
///
/// Different tasks on the same CPU must be able to use the value in turn.
/// Anything that safe code can move or copy out of it must be `Send`, because
/// the task that took it may continue on another CPU.
pub unsafe trait CpuBound {}

/// A `RefCell` for each CPU.
///
/// A borrow reaches only the data of the CPU it is made on, and keeps
/// preemption disabled so that the borrower stays there. Interrupts remain
/// enabled. A borrow from an interrupt handler fails while the interrupted code
/// holds one.
///
/// Nothing waits for a borrow to end: the borrower is on the same CPU as the
/// caller, so it could not finish while the caller waits.
pub struct CpuRefCell<T> {
    borrowed: [AtomicBool; MAX_NUM_CPUS],
    data: UnsafeCell<[T; MAX_NUM_CPUS]>,
}

// SAFETY: `borrowed` gives each element at most one borrower, which stays on the
// element's CPU. `T: CpuBound` lets successive borrowers be different tasks.
unsafe impl<T: CpuBound> Sync for CpuRefCell<T> {}

impl<T> CpuRefCell<T> {
    /// Create a cell from the data of each CPU, indexed by CPU ID.
    pub const fn new(data: [T; MAX_NUM_CPUS]) -> Self {
        Self {
            borrowed: [const { AtomicBool::new(false) }; MAX_NUM_CPUS],
            data: UnsafeCell::new(data),
        }
    }

    /// Borrow the current CPU's data.
    ///
    /// # Returns
    ///
    /// A guard for the data, or `None` if it is already borrowed.
    pub fn try_borrow_mut(&self) -> Option<CpuRefMut<'_, T>> {
        let preempt = PreemptGuard::new();
        let cpu = get_cpu().get_cpuid();
        if self.borrowed[cpu].swap(true, Ordering::Acquire) {
            return None;
        }
        Some(CpuRefMut {
            cell: self,
            cpu,
            _preempt: preempt,
        })
    }

    /// A pointer to one CPU's data. It does not borrow the other elements,
    /// which their CPUs may be using.
    fn element(&self, cpu: usize) -> *mut T {
        debug_assert!(cpu < MAX_NUM_CPUS);
        self.data.get().cast::<T>().wrapping_add(cpu)
    }
}

/// An exclusive borrow of the current CPU's data in a [`CpuRefCell`].
///
/// Preemption is disabled while it exists.
pub struct CpuRefMut<'a, T> {
    cell: &'a CpuRefCell<T>,
    cpu: usize,
    // Dropped after `Drop::drop` has ended the borrow.
    _preempt: PreemptGuard,
}

impl<T> Deref for CpuRefMut<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: this guard is the only borrower of the element.
        unsafe { &*self.cell.element(self.cpu) }
    }
}

impl<T> DerefMut for CpuRefMut<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: this guard is the only borrower of the element.
        unsafe { &mut *self.cell.element(self.cpu) }
    }
}

impl<T> Drop for CpuRefMut<'_, T> {
    fn drop(&mut self) {
        self.cell.borrowed[self.cpu].store(false, Ordering::Release);
    }
}
