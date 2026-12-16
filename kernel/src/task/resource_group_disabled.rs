//! Resource groups without the scheduler component.
//!
//! Resource groups partition tasks and constrain where they run. A kernel
//! without the scheduler has one task on one CPU, so there is nothing to
//! partition: the task belongs to no group and may run on every CPU. The
//! group syscalls fail the way they do for a missing group.

use crate::sync::{Mutex, MutexGuard};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

static TRANSACTION: Mutex<()> = Mutex::new(());

/// Serializes affinity changes, as with the scheduler.
pub(crate) fn transaction() -> Result<MutexGuard<'static, ()>, &'static str> {
    TRANSACTION
        .try_lock()
        .ok_or("resource group transaction busy")
}

/// No group can exist, so a handle to one cannot either.
pub enum ResourceGroup {}

/// The task's CPU affinity. There is no group to constrain it.
pub struct Membership {
    affinity: AtomicUsize,
}

impl Membership {
    pub(crate) fn initial(_active: bool) -> Self {
        Self {
            affinity: AtomicUsize::new(usize::MAX),
        }
    }
    pub fn thread_count(&self) -> usize {
        1
    }
    pub fn is_live(&self) -> bool {
        true
    }
    pub fn allowed_cpus(&self) -> usize {
        usize::MAX
    }
    pub(crate) fn record_affinity(&self, mask: usize) {
        self.affinity.store(mask, Ordering::Release);
    }
    pub(crate) fn effective_affinity(&self) -> usize {
        self.affinity.load(Ordering::Acquire)
    }
    pub(crate) fn record_deadline_cpu(&self, _cpu: Option<usize>) {}
    /// A second task needs the scheduler.
    pub(crate) fn fork_with_affinity(&self, _mask: usize) -> Result<Self, &'static str> {
        Err("more than one task requires the scheduler component")
    }
    pub(crate) fn thread_with_affinity(&self, _mask: usize) -> Result<Self, &'static str> {
        Err("more than one task requires the scheduler component")
    }
    pub fn migrate_single_thread(&self, group: Arc<ResourceGroup>) -> Result<(), &'static str> {
        match *group {}
    }
    pub(crate) fn retire(&self) {}
}

/// Nothing can move the task, so the mask must keep the CPU it runs on.
pub fn set_task_affinity(task: &crate::task::Task, mask: usize) -> Result<(), &'static str> {
    let _transaction = transaction()?;
    if mask & (1usize << crate::arch::get_cpu().get_cpuid()) == 0 {
        return Err("affinity excludes the only CPU the task can run on");
    }
    task.set_cpu_affinity_mask(mask);
    Ok(())
}

pub mod syscall {
    use crate::arch::Trapframe;

    /// The failure value of every group call.
    fn enosys(tf: &mut Trapframe) -> usize {
        if let Some(task) = crate::task::mytask() {
            tf.increment_pc_next(&task);
        }
        usize::MAX
    }
    pub fn sys_resource_group_create(tf: &mut Trapframe) -> usize {
        enosys(tf)
    }
    pub fn sys_resource_group_current(tf: &mut Trapframe) -> usize {
        enosys(tf)
    }
    pub fn sys_resource_group_enter(tf: &mut Trapframe) -> usize {
        enosys(tf)
    }
    pub fn sys_resource_group_status(tf: &mut Trapframe) -> usize {
        enosys(tf)
    }
    pub fn sys_resource_group_cpus(tf: &mut Trapframe) -> usize {
        enosys(tf)
    }
    pub fn sys_resource_group_leave(tf: &mut Trapframe) -> usize {
        enosys(tf)
    }
    pub fn sys_resource_group_remove(tf: &mut Trapframe) -> usize {
        enosys(tf)
    }
}
