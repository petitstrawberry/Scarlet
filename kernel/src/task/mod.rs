//! Task module.
//!
//! The task module defines the structure and behavior of tasks in the system.

pub mod elf_loader;
mod group_exit;
pub mod namespace;
pub mod process_scope;
pub(crate) use group_exit::{KernelTransaction, kernel_transaction};
pub mod reclaim_preference;
#[cfg(scheduler)]
pub mod resource_group;
#[cfg(not(scheduler))]
#[path = "resource_group_disabled.rs"]
pub mod resource_group;
pub mod syscall;

extern crate alloc;

mod accounting;
pub mod fixed_priority;
mod scheduling;
use accounting::{CpuAccounting, CpuHog, SchedUtil};
use scheduling::{ExecutionClock, FairRequest, PlacementHistory, SchedulingQuantum};

use crate::sync::{IrqRwSpinLock, IrqSpinLock, Mutex};
use alloc::{
    boxed::Box,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{cell::UnsafeCell, marker::PhantomData, ops::Deref, ptr::NonNull, sync::atomic};

#[cfg(feature = "unikernel")]
use crate::abi::{AbiModule, EventProcessOutcome};
#[cfg(not(feature = "unikernel"))]
use crate::abi::{AbiModule, EventProcessOutcome, scarlet::ScarletAbi};
use crate::device::char::tty::TtyDevice;
use crate::sync::Once;
use crate::sync::waker::Waker;
use crate::{
    arch::{
        Trapframe, context::KernelContext, get_cpu, task_context, vcpu::Vcpu,
        vm::alloc_virtual_address_space,
    },
    environment::{
        DEAFAULT_MAX_TASK_DATA_SIZE, DEAFAULT_MAX_TASK_STACK_SIZE, DEAFAULT_MAX_TASK_TEXT_SIZE,
        DEFAULT_TIME_SLICE, PAGE_SIZE, USER_STACK_END,
    },
    fs::VfsManager,
    ipc::{EventContent, event::ProcessControlType},
    mem::page::ContiguousPages,
    object::{
        capability::memory_mapping::syscall::reclaim_private_removed_mappings, handle::HandleTable,
    },
    sched::scheduler::{
        cleanup_zombie, complete_non_current_task_exit, finalize_zombie, get_all_task_ids,
        get_task_pool, release_task_deadline, remove_from_ready_queues, schedule, unmark_blocked,
    },
    timer::{TimerHandle, TimerHandler, add_timer, get_time_ns, ms_to_ns},
    vm::{
        addr::{phys_to_virt, virt_to_phys},
        manager::VirtualMemoryManager,
        user_kernel_vm_init, user_vm_init,
        vmem::{MemoryArea, VirtualMemoryMap, VirtualMemoryRegion},
    },
};
use alloc::collections::BTreeMap;
use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicUsize, Ordering};

pub(crate) const INIT_TASK_ID: usize = 1;
const LOG_EXIT_GROUP_SIBLINGS: bool = false;
// Keep process heaps virtually contiguous without requiring one equally large
// physically contiguous PMM allocation. Large image and video buffers can
// otherwise fail after physical memory becomes fragmented.
const BRK_PHYSICAL_CHUNK_PAGES: usize = 256;
/// Scheduler utilization scale used for task placement hints.
pub const SCHED_UTIL_SCALE: u32 = 1024;
const SCHED_UTIL_DECAY_INTERVAL_NS: u64 = 10_000_000;
const SCHED_UTIL_DECAY_NUM: u32 = 7;
const SCHED_UTIL_DECAY_DEN: u32 = 8;
const TASK_CPU_HOG_WINDOW_NS: u64 = 1_000_000_000;
const TASK_CPU_HOG_THRESHOLD_PER_MILLE: u32 = 990;

/// Load weight for a task at nice 0 (CFS/EEVDF proportional-share base unit).
///
/// Combined with [`SCHED_PRIO_TO_WEIGHT`], this drives the EEVDF fair
/// scheduler's weighted proportional-share invariant: a task at nice `n`
/// receives `SCHED_PRIO_TO_WEIGHT[(n + 20) as usize] / NICE_0_LOAD` times
/// the CPU time of a nice-0 peer under equal contention.
///
/// The value 1024 is a convention shared with CFS-class schedulers, chosen so
/// that the smallest weight (nice +19, weight 14) is well above 1 and the
/// weight ratios are representable with small-integer arithmetic.
pub const NICE_0_LOAD: u32 = 1024;

/// Nice bounds (inclusive) honoured by [`Task::set_nice`] and the scheduler.
pub const SCHED_NICE_MIN: i32 = -20;
pub const SCHED_NICE_MAX: i32 = 19;
pub(crate) const SCHED_AFFINITY_KIND_ANY: u8 = 0;
pub(crate) const SCHED_AFFINITY_KIND_SINGLE: u8 = 1;
pub(crate) const SCHED_AFFINITY_KIND_MASK: u8 = 2;

/// Load weight table indexed by `nice + 20` (i.e. `0..=39`).
///
/// Independently derived from the EEVDF/CFS proportional-share principle:
/// each nice level changes the weight by a factor of approximately 1.25,
/// giving approximately a `1.25^39` spread between nice −20 and nice +19 before
/// integer rounding. The values are computed at compile time via
/// `compute_weight_table`; they are
/// **not** copied from any other operating system source.
pub const SCHED_PRIO_TO_WEIGHT: [u32; 40] = compute_weight_table();

/// Independently compute the nice-to-weight mapping from the recurrence:
///
/// ```text
/// weight[nice + 1] = (weight[nice] × 4 + 2) / 5    (toward +19)
/// weight[nice − 1] = (weight[nice] × 5 + 2) / 4    (toward −20)
/// ```
///
/// starting from `weight[nice = 0] = NICE_0_LOAD = 1024`. The rounding
/// constant +2 yields round-to-nearest for positive integers.
///
/// The recurrence realises the well-known CFS design principle that each
/// nice priority step corresponds to approximately 25 % change in CPU
/// entitlement (1.25 = 5/4). No external source code was consulted or
/// copied in constructing this table.
const fn compute_weight_table() -> [u32; 40] {
    let mut table = [0u32; 40];
    // nice 0 → index 20.
    table[20] = NICE_0_LOAD;

    // Ascend toward nicer (-1 … -20): multiply by ≈5/4 each step.
    // Indices 19 … 0.
    let mut i = 20;
    while i > 0 {
        let prev = table[i] as u64;
        table[i - 1] = ((prev * 5 + 2) / 4) as u32;
        i -= 1;
    }

    // Descend toward less nice (+1 … +19): multiply by ≈4/5 each step.
    // Indices 21 … 39.
    let mut i = 20;
    while i < 39 {
        let prev = table[i] as u64;
        table[i + 1] = ((prev * 4 + 2) / 5) as u32;
        i += 1;
    }

    table
}

/// Map a nice value in `[SCHED_NICE_MIN..=SCHED_NICE_MAX]` to its load weight.
///
/// Values outside the supported range are clamped to the nearest bound, which
/// matches Linux's behaviour for out-of-range `setpriority` arguments.
pub const fn nice_to_weight(nice: i32) -> u32 {
    let idx = if nice < SCHED_NICE_MIN {
        0
    } else if nice > SCHED_NICE_MAX {
        SCHED_PRIO_TO_WEIGHT.len() - 1
    } else {
        (nice + SCHED_NICE_MAX + 1) as usize
    };
    SCHED_PRIO_TO_WEIGHT[idx]
}

/// IRQ-masking spin lock type used for the architecture kernel context.
///
/// The scheduler needs a stable raw pointer to this context while performing
/// low-level context switches. `IrqSpinLock` exposes an unsafe `as_mut_ptr()`
/// for that scheduler-only path, while normal setup code still uses `lock()`.
pub type KernelContextIrqSpinLock = IrqSpinLock<KernelContext>;

/// Snapshot of task state exposed to user space via the `GetTaskInfo` syscall.
///
/// This is a fixed-size, `#[repr(C)]` structure so that the kernel and user
/// library can agree on the layout without sharing a header.
///
/// Kernel and user space must agree on this layout because
/// `GetTaskInfoList` does not take a per-entry size argument. Append fields
/// only as part of a coordinated kernel/user ABI update.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct TaskInfo {
    /// Namespace-local PID visible to user space.
    pub pid: usize,
    /// Namespace-local parent PID (0 if none).
    pub ppid: usize,
    /// Task state as a discriminant (see `TaskState::to_u8`):
    ///   0 = NotInitialized, 1 = Ready, 2 = Running,
    ///   3 = Blocked(Interruptible), 4 = Blocked(Uninterruptible),
    ///   5 = Zombie, 6 = Terminated.
    pub state: u8,
    /// Task type: 0 = Kernel, 1 = User.
    pub task_type: u8,
    /// Scheduler CPU where the task is running or queued.
    ///
    /// For sleeping tasks, this remains the last scheduler CPU associated with
    /// the task. `u8::MAX` means no CPU is currently known.
    pub cpu_id: u8,
    /// Reserved for future use.
    pub _reserved: u8,
    /// Exit status (meaningful only when `state == Zombie`).
    pub exit_status: i32,
    /// Thread-group ID (process ID for multi-threaded tasks).
    pub tgid: usize,
    /// Null-terminated task name (truncated to fit).
    pub name: [u8; 64],
    /// Cumulative CPU time consumed by this task, in nanoseconds.
    pub cpu_time_ns: u64,
    /// Measured scheduler utilization in capacity units.
    pub sched_util_avg: u32,
    /// Minimum scheduler utilization requested by this task.
    pub sched_util_min: u32,
    /// Effective CPU capacity required for placement.
    pub sched_required_capacity: u32,
    /// Scheduler core preference hint as a `TaskCorePreference` discriminant.
    pub core_preference: u8,
    /// Reserved for future use.
    pub _reserved2: [u8; 3],
    /// Number of scheduler-directed migrations for this task.
    pub sched_migration_count: u64,
    /// EEVDF nice value in the range -20 through +19.
    pub sched_nice: i32,
    /// EEVDF load weight derived from `sched_nice`.
    pub sched_weight: u32,
    /// Current EEVDF virtual runtime.
    pub sched_vruntime: u64,
    /// Current EEVDF virtual deadline.
    pub sched_deadline: u64,
}

impl TaskInfo {
    /// Maximum task name length (excluding null terminator).
    pub const NAME_CAP: usize = 63;
}

// Keep the fixed-width diagnostic wire records identical on both sides of the
// syscall boundary. Runtime task identifiers remain native Rust values.
pub use scarlet_abi::{
    CPU_DEBUG_FLAG_CURRENT_TASK_VALID, CPU_DEBUG_FLAG_IDLE, CPU_DEBUG_FLAG_PENDING_RESCHEDULE,
    CPU_DEBUG_FLAG_TIMER_ARMED, CPU_DEBUG_INFO_VERSION_V1, RawCpuDebugInfoV1 as CpuDebugInfo,
    RawTaskDebugInfoV1 as TaskDebugInfo, TASK_DEBUG_FLAG_DEADLINE,
    TASK_DEBUG_FLAG_DEADLINE_THROTTLED, TASK_DEBUG_FLAG_DEADLINE_UNAVAILABLE,
    TASK_DEBUG_FLAG_PC_PRIVILEGED, TASK_DEBUG_FLAG_PC_VALID, TASK_DEBUG_FLAG_SOFTWARE_TIMER_ARMED,
    TASK_DEBUG_FLAG_SYSCALL_ACTIVE, TASK_DEBUG_FLAG_SYSCALL_VALID, TASK_DEBUG_INFO_VERSION_V1,
};

/// Snapshot of system-wide CPU usage exposed to user space.
///
/// All time fields are cumulative nanoseconds since scheduler accounting
/// started. `busy_time_ns + idle_time_ns` is the accounted CPU capacity across
/// all online CPUs.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct CpuUsageInfo {
    /// Number of CPUs currently known to the scheduler.
    pub online_cpus: usize,
    /// Cumulative non-idle CPU time in nanoseconds.
    pub busy_time_ns: u64,
    /// Cumulative idle task CPU time in nanoseconds.
    pub idle_time_ns: u64,
    /// Total accounted CPU time in nanoseconds.
    pub total_time_ns: u64,
    /// Busy percentage in permille (1000 = 100.0%).
    pub usage_per_mille: u32,
    /// Reserved for future use.
    pub _reserved: u32,
}

/// Global registry of task-specific wakers for waitpid
static WAITPID_WAKERS: Once<IrqSpinLock<BTreeMap<usize, Arc<Waker>>>> = Once::new();

/// Note: task ID counters live in `TaskPool` for better ID management,
/// with stable, never-reused global task IDs.
///
/// Global registry of parent task wakers for waitpid(-1) operations
/// Each parent task has a waker that gets triggered when any of its children exit
static PARENT_WAITPID_WAKERS: Once<IrqSpinLock<BTreeMap<usize, Arc<Waker>>>> = Once::new();

/// Initialize the waitpid wakers registry
fn init_waitpid_wakers() -> IrqSpinLock<BTreeMap<usize, Arc<Waker>>> {
    IrqSpinLock::new(BTreeMap::new())
}

/// Initialize the parent waitpid waker registry
fn init_parent_waitpid_wakers() -> IrqSpinLock<BTreeMap<usize, Arc<Waker>>> {
    IrqSpinLock::new(BTreeMap::new())
}

/// Get or create a waker for waitpid/wait operations for a specific task
///
/// This function returns a reference to the waker associated with the given task ID,
/// used exclusively for waitpid/wait (child termination wait) synchronization.
/// If no waker exists for the task, a new one is created.
///
/// # Arguments
///
/// * `task_id` - The ID of the task to get a waitpid/wait waker for
///
/// # Returns
///
/// An owned reference to the waker for the specified task
pub fn get_waitpid_waker(task_id: usize) -> Arc<Waker> {
    let wakers_mutex = WAITPID_WAKERS.call_once(init_waitpid_wakers);
    let mut wakers = wakers_mutex.lock();
    Arc::clone(
        wakers
            .entry(task_id)
            .or_insert_with(|| Arc::new(Waker::new_interruptible("waitpid-task"))),
    )
}

// pub fn get_select_waker(...) was removed; use object-level Selectable::wait_until_ready

/// Get or create a parent waker for waitpid(-1) operations
///
/// This waker is used when a parent process calls waitpid(-1) to wait for any child to exit.
/// It is separate from the task-specific waitpid wakers to avoid conflicts, and is used
/// exclusively for waitpid(-1) (any child termination wait) synchronization.
///
/// # Arguments
///
/// * `parent_id` - The ID of the parent task
///
/// # Returns
///
/// An owned reference to the parent waker
pub fn get_parent_waitpid_waker(parent_id: usize) -> Arc<Waker> {
    let wakers_mutex = PARENT_WAITPID_WAKERS.call_once(init_parent_waitpid_wakers);
    let mut wakers = wakers_mutex.lock();
    Arc::clone(
        wakers
            .entry(parent_id)
            .or_insert_with(|| Arc::new(Waker::new_interruptible("waitpid-parent"))),
    )
}

/// Resolve the actual parent task which owns a child visible to this process.
///
/// Process children are normally attached to the thread-group leader, while
/// native joinable threads remain attached to the thread which spawned them. A
/// specific `waitpid` from any sibling therefore has to resolve the real owner
/// instead of assuming either the caller or leader owns every child.
pub(crate) fn get_thread_group_wait_owner(caller: &Task, child_id: usize) -> Option<Arc<Task>> {
    let child = get_task_by_id(child_id)?;
    let parent = get_task_by_id(child.get_parent_id()?)?;
    (parent.get_thread_group_id() == caller.get_thread_group_id()).then_some(parent)
}

/// List process children waitable by any thread in the caller's process.
///
/// Native thread children are intentionally excluded from wait-any: their
/// JoinHandle uses a specific PID and must not be consumed by an unrelated
/// process reaper. Linux threads join through clear-child-tid and do not remain
/// native waitable children.
pub(crate) fn get_waitable_process_children(caller: &Task) -> Vec<usize> {
    // A child can temporarily be absent from every scheduler queue while
    // another CPU dispatches or migrates it. Ownership is a property of the
    // task registry, so a queue snapshot must not turn that gap into ECHILD.
    crate::sched::scheduler::get_task_pool()
        .task_ids_snapshot()
        .into_iter()
        .filter(|child_id| {
            let Some(child) = get_task_by_id(*child_id) else {
                return false;
            };
            child.get_thread_group_id() == child.get_id()
                && get_thread_group_wait_owner(caller, *child_id).is_some()
        })
        .collect()
}

/// Wake up any processes waiting for a specific task
///
/// This function should be called when a task exits to wake up
/// any parent processes that are waiting for this specific task.
///
/// # Arguments
///
/// * `task_id` - The ID of the task that has exited
pub fn wake_task_waiters(task_id: usize) {
    get_waitpid_waker(task_id).wake_all();
}

/// Wake up a parent process waiting for any child (waitpid(-1))
///
/// This function should be called when any child of a parent exits.
///
/// # Arguments
///
/// * `parent_id` - The ID of the parent task
pub fn wake_parent_waiters(parent_id: usize) {
    get_parent_waitpid_waker(parent_id).wake_all();
}

/// Clean up the waker for a specific task
///
/// This function should be called when a task is completely cleaned up
/// to remove its waker from the global registry.
///
/// # Arguments
///
/// * `task_id` - The ID of the task to clean up
pub fn cleanup_task_waker(task_id: usize) {
    let wakers_mutex = WAITPID_WAKERS.call_once(init_waitpid_wakers);
    let mut wakers = wakers_mutex.lock();
    wakers.remove(&task_id);
}

/// Clean up the parent waker for a specific task
///
/// This function should be called when a parent task is completely cleaned up.
///
/// # Arguments
///
/// * `parent_id` - The ID of the parent task to clean up
pub fn cleanup_parent_waker(parent_id: usize) {
    let wakers_mutex = PARENT_WAITPID_WAKERS.call_once(init_parent_waitpid_wakers);
    let mut wakers = wakers_mutex.lock();
    wakers.remove(&parent_id);
}

// pub fn cleanup_select_waker(...) was removed along with task-level select waker

/// Types of blocked states for tasks
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum BlockedType {
    /// Interruptible blocking - can be interrupted by signals
    Interruptible,
    /// Uninterruptible blocking - cannot be interrupted, must wait for completion
    Uninterruptible,
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum TaskState {
    NotInitialized,
    Ready,
    Running,
    Blocked(BlockedType),
    Zombie,
    Terminated,
}

impl TaskState {
    /// Convert TaskState to u8 for atomic storage
    pub const fn to_u8(self) -> u8 {
        match self {
            TaskState::NotInitialized => 0,
            TaskState::Ready => 1,
            TaskState::Running => 2,
            TaskState::Blocked(bt) => match bt {
                BlockedType::Interruptible => 3,
                BlockedType::Uninterruptible => 4,
            },
            TaskState::Zombie => 5,
            TaskState::Terminated => 6,
        }
    }

    /// Convert u8 to TaskState
    pub const fn from_u8(val: u8) -> Option<Self> {
        match val {
            0 => Some(TaskState::NotInitialized),
            1 => Some(TaskState::Ready),
            2 => Some(TaskState::Running),
            3 => Some(TaskState::Blocked(BlockedType::Interruptible)),
            4 => Some(TaskState::Blocked(BlockedType::Uninterruptible)),
            5 => Some(TaskState::Zombie),
            6 => Some(TaskState::Terminated),
            _ => None,
        }
    }
}

/// Atomic task state for thread-safe state management
pub struct AtomicTaskState {
    inner: AtomicU8,
}

impl AtomicTaskState {
    pub const fn new(state: TaskState) -> Self {
        Self {
            inner: AtomicU8::new(state.to_u8()),
        }
    }

    pub fn load(&self, ordering: Ordering) -> TaskState {
        TaskState::from_u8(self.inner.load(ordering)).unwrap_or(TaskState::NotInitialized)
    }

    pub fn store(&self, state: TaskState, ordering: Ordering) {
        self.inner.store(state.to_u8(), ordering);
    }

    pub fn compare_exchange(
        &self,
        current: TaskState,
        new: TaskState,
        success: Ordering,
        failure: Ordering,
    ) -> Result<TaskState, TaskState> {
        match self
            .inner
            .compare_exchange(current.to_u8(), new.to_u8(), success, failure)
        {
            Ok(_) => Ok(new),
            Err(actual) => Err(TaskState::from_u8(actual).unwrap_or(TaskState::NotInitialized)),
        }
    }
}

/// The privilege a task runs with. Whether a task is an application is
/// [`Task::is_application`]: a unikernel application is a `Kernel` task.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum TaskType {
    Kernel,
    User,
}

/// What a waiter learns about a child: an exit with its status, an end by a
/// signal, or a stop. Signals are POSIX numbers whichever ABI caused them;
/// each ABI encodes the outcome for its own waiters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    Exited(i32),
    Signaled(u8),
    Stopped(u8),
}

impl WaitOutcome {
    /// The outcome of a child that ended with `status`, killed by `signal` if
    /// one ended it. A child may exit with 128 plus a signal number without
    /// being killed, so the status alone never decides.
    pub fn ended(status: i32, signal: Option<u8>) -> Self {
        match signal {
            Some(signal) => Self::Signaled(signal),
            None => Self::Exited(status),
        }
    }
}

/// How a task's exit status is exposed after the task stops executing.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[repr(u8)]
pub(crate) enum ExitStatusPolicy {
    /// Keep the task waitable until its owner collects the status.
    Retain = 0,
    /// Terminate immediately; no owner can collect an exit status.
    Discard = 1,
}

impl ExitStatusPolicy {
    const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Discard,
            _ => Self::Retain,
        }
    }
}

/// Scheduler hint for heterogeneous CPU placement.
#[derive(Debug, PartialEq, Clone, Copy)]
#[repr(u8)]
pub enum TaskCorePreference {
    /// No explicit core-class preference.
    Any = 0,
    /// Prefer energy-efficient cores when load permits.
    Efficiency = 1,
    /// Prefer higher-capacity cores.
    Performance = 2,
}

impl TaskCorePreference {
    pub(crate) const fn to_u8(self) -> u8 {
        self as u8
    }

    pub(crate) const fn from_u8(value: u8) -> Self {
        match value {
            1 => TaskCorePreference::Efficiency,
            2 => TaskCorePreference::Performance,
            _ => TaskCorePreference::Any,
        }
    }
}

/// ABI Zone structure holding a memory range with an owned ABI module.
pub struct AbiZone {
    pub range: Range<usize>,
    pub abi: Box<dyn AbiModule + Send + Sync>,
}

/// Exit work requested by an ABI syscall while its ABI state is mutably borrowed.
///
/// The request stays owned by the task until the syscall dispatcher releases the
/// ABI borrow, at which point task exit may safely invoke ABI exit hooks again.
#[derive(Debug)]
enum DeferredExitRequest {
    Exit {
        status: i32,
    },
    ThreadExitCleanup {
        status: i32,
        stack_mapping_base: usize,
        stack_mapping_len: usize,
        tls_mapping_base: usize,
        tls_mapping_len: usize,
    },
    ExitGroup {
        status: i32,
    },
}

/// A cell type for task-local data that is only accessed by the hart currently
/// executing the task.
///
/// # Safety
///
/// This type uses `UnsafeCell` internally and is `Sync` so it can live inside
/// `Task` (which is `Send + Sync`).  The safety invariant is:
///
/// * **Only the hart that is currently running this task may access the
///   contents.**  Because a task is scheduled on exactly one hart at a time,
///   there is no concurrent access and no lock is needed.
/// * During `clone_task`, the **parent** accesses its own `TaskLocal` fields
///   (safe – it is the running hart) and writes to the **child's** `TaskLocal`
///   fields (safe – the child has not been added to the scheduler yet, so no
///   other hart can touch it).
pub struct TaskLocal<T> {
    inner: UnsafeCell<T>,
}

// SAFETY: Access is restricted to the hart executing the owning task.
// See the doc comment on `TaskLocal` for the full safety argument.
unsafe impl<T> Sync for TaskLocal<T> {}

impl<T> TaskLocal<T> {
    /// Create a new `TaskLocal` with the given value.
    pub fn new(value: T) -> Self {
        Self {
            inner: UnsafeCell::new(value),
        }
    }

    /// Get an immutable reference to the contained value.
    ///
    /// # Safety
    ///
    /// The caller must be the hart currently executing the owning task,
    /// or the task must not yet be visible to the scheduler.
    #[inline]
    pub unsafe fn get(&self) -> &T {
        // SAFETY: Upheld by caller (single-hart-per-task invariant).
        unsafe { &*self.inner.get() }
    }

    /// Get a mutable reference to the contained value.
    ///
    /// # Safety
    ///
    /// The caller must be the hart currently executing the owning task,
    /// or the task must not yet be visible to the scheduler.
    #[inline]
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn get_mut(&self) -> &mut T {
        // SAFETY: Upheld by caller (single-hart-per-task invariant).
        unsafe { &mut *self.inner.get() }
    }
}

struct SoftwareTimerRegistration {
    handle: crate::timer::TimerHandle,
    handler: Arc<dyn TimerHandler>,
}

/// Parameters for a periodic deadline reservation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskDeadlineParams {
    /// CPU runtime available during each period, in nanoseconds.
    pub runtime_ns: u64,
    /// Relative completion deadline, in nanoseconds.
    pub deadline_ns: u64,
    /// Reservation period, in nanoseconds.
    pub period_ns: u64,
}

/// Observable state of a task's deadline reservation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskDeadlineSnapshot {
    /// Configured reservation parameters.
    pub params: TaskDeadlineParams,
    /// Runtime remaining in the current period, in nanoseconds.
    pub remaining_ns: u64,
    /// Current absolute deadline on the monotonic clock.
    pub absolute_deadline_ns: u64,
    /// Start of the next reservation period on the monotonic clock.
    pub next_replenishment_ns: u64,
    /// CPU that owns this partitioned reservation.
    pub cpu_id: usize,
    /// Whether execution is suspended until replenishment.
    pub throttled: bool,
    /// Number of periods observed after their absolute deadline.
    pub deadline_misses: u64,
    /// Number of times the task exhausted its runtime budget.
    pub budget_overruns: u64,
    /// Deadline bandwidth admission reserved for this task.
    pub admission_units: u32,
}

pub(crate) struct TaskDeadlineState {
    pub(crate) params: Option<TaskDeadlineParams>,
    pub(crate) remaining_ns: u64,
    pub(crate) absolute_deadline_ns: u64,
    pub(crate) next_replenishment_ns: u64,
    pub(crate) cpu_id: usize,
    pub(crate) throttled: bool,
    pub(crate) deadline_misses: u64,
    pub(crate) budget_overruns: u64,
    pub(crate) admission_units: u32,
    pub(crate) generation: u64,
    pub(crate) replenishment_timer: Option<TimerHandle>,
    pub(crate) replenishment_handler: Option<Arc<crate::sched::scheduler::DeadlineTimerHandler>>,
}

impl TaskDeadlineState {
    const fn new() -> Self {
        Self {
            params: None,
            remaining_ns: 0,
            absolute_deadline_ns: 0,
            next_replenishment_ns: 0,
            cpu_id: usize::MAX,
            throttled: false,
            deadline_misses: 0,
            budget_overruns: 0,
            admission_units: 0,
            generation: 0,
            replenishment_timer: None,
            replenishment_handler: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// Lock-free task CPU-hog observation completed by the periodic watchdog.
pub(crate) struct TaskCpuHogSnapshot {
    /// Task CPU consumption in permille of the elapsed wall-clock window.
    pub usage_per_mille: u32,
    /// Elapsed wall-clock time covered by this sample.
    pub window_ns: u64,
    /// Task CPU runtime consumed during this sample.
    pub runtime_ns: u64,
    /// Instruction address observed at the beginning of this sample.
    pub start_pc: u64,
    /// Whether `start_pc` was sampled from privileged execution.
    pub start_pc_privileged: bool,
    /// Most recently observed instruction address.
    pub current_pc: u64,
    /// Whether `current_pc` was sampled from privileged execution.
    pub current_pc_privileged: bool,
    /// Most recent system-call number entered by this task.
    pub last_syscall_number: u64,
    /// User instruction address that entered `last_syscall_number`.
    pub last_syscall_pc: u64,
    /// Whether the task was still inside that system call when sampled.
    pub syscall_active: bool,
}

/// CPU time a process gathered from tasks that ended, in nanoseconds.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct ProcessUsage {
    pub exited_threads_ns: u64,
    pub reaped_children_ns: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// Lock-free task execution state used by the task-debug syscall.
pub(crate) struct TaskExecutionDebugSnapshot {
    /// Most recently sampled instruction address.
    pub observed_pc: u64,
    /// Whether `observed_pc` was sampled from privileged execution.
    pub observed_pc_privileged: bool,
    /// Most recently entered system-call number.
    pub syscall_number: u64,
    /// User instruction address that entered `syscall_number`.
    pub syscall_pc: u64,
    /// Whether the task is still executing that system call.
    pub syscall_active: bool,
}

pub struct Task {
    // === Read-only fields (set at creation) ===
    id: usize,
    /// Task ID within the task's namespace (may differ from global ID)
    namespace_id: atomic::AtomicUsize,
    /// Task namespace for ID management
    namespace: IrqRwSpinLock<Arc<namespace::TaskNamespace>>,
    pub task_type: TaskType,
    pub entry: usize,
    parent_id: AtomicUsize,
    /// Thread group of the task that most recently adopted this task.
    ///
    /// This survives direct-parent removal so zombie finalization can wake a
    /// waitpid sibling in the same process.
    parent_thread_group_id: AtomicUsize,
    /// Thread Group ID (TGID) - identifies tasks in the same thread group
    thread_group_id: usize,
    /// A single caller owns thread-group teardown and the process exit status.
    group_exit: Arc<group_exit::GroupExit>,
    /// Legacy task group ID mirror.
    ///
    /// New job-control code should use `process_group_id`; this field is kept
    /// during the migration so older Scarlet-private controls continue to see
    /// the same value.
    task_group_id: AtomicUsize,
    /// POSIX session ID (SID), stored as a global task ID.
    session_id: AtomicUsize,
    /// POSIX process group ID (PGID), stored as a global task ID.
    process_group_id: AtomicUsize,
    /// Controlling terminal for this task, if any.
    controlling_tty: IrqRwSpinLock<Option<Weak<TtyDevice>>>,
    /// Whether this task is the leader of its POSIX session.
    is_session_leader: AtomicBool,
    pub max_stack_size: usize,
    pub max_data_size: usize,
    pub max_text_size: usize,

    // === Concurrent task and scheduler state ===
    /// Task state with atomic transitions
    pub state: AtomicTaskState,
    /// Task priority
    pub priority: AtomicU32,
    /// Scheduler hint for heterogeneous CPU placement.
    core_preference: AtomicU8,
    /// Minimum scheduler utilization required by this task.
    sched_util_min: AtomicU32,
    /// Measured utilization and its coherent runtime window.
    sched_util: SchedUtil,
    /// Placement timestamps and the cumulative migration measurement.
    placement: PlacementHistory,
    /// Default wall-time quantum; the public API uses nanoseconds on every target.
    quantum: SchedulingQuantum,
    /// Nice value used by the EEVDF fair scheduler (Linux parity, -20..+19).
    ///
    /// 0 is the default. Higher values lower the task's load weight and the
    /// proportion of CPU it receives under contention. Mutated only via
    /// [`Task::set_nice`], which keeps `sched_weight` in sync.
    pub sched_nice: AtomicI32,
    /// Load weight derived from [`Task::sched_nice`] via [`nice_to_weight`].
    pub(crate) sched_weight: AtomicU32,
    /// Coherent virtual runtime, deadline and quantum. Queue ownership is
    /// still required when changing an entity's ordering key.
    pub(crate) fair_request: FairRequest,
    /// True while the task is currently inserted in a per-CPU fair run queue.
    pub(crate) sched_on_rq: AtomicBool,
    /// True while the task is inserted in its partitioned deadline run queue.
    pub(crate) deadline_on_rq: AtomicBool,
    /// Monotonic timestamp from which the current EEVDF execution interval is charged.
    pub(crate) exec_clock: ExecutionClock,
    /// Committed time and the active interval are one coherent accounting state.
    cpu_accounting: CpuAccounting,
    /// Most recent instruction address sampled while this task was running.
    last_observed_pc: AtomicUsize,
    /// Whether `last_observed_pc` was sampled from privileged execution.
    last_observed_pc_privileged: AtomicBool,
    /// Most recent system-call number entered by this task.
    last_syscall_number: AtomicUsize,
    /// Whether a syscall number has been published, including usize::MAX.
    syscall_recorded: AtomicBool,
    /// User instruction address that entered `last_syscall_number`.
    last_syscall_pc: AtomicUsize,
    /// Whether this task is currently executing its system-call dispatcher.
    syscall_active: AtomicBool,
    /// Best-effort CPU-hog window, independent from correctness-critical time.
    cpu_hog: CpuHog,
    /// Stack size in bytes
    pub stack_size: AtomicUsize,
    /// Data segment size in bytes
    pub data_size: Arc<AtomicUsize>,
    /// Text segment size in bytes
    pub text_size: AtomicUsize,
    /// Exit status (i32::MIN represents None)
    pub exit_status: AtomicI32,
    /// Whether an exiting task remains waitable or is retired immediately.
    exit_status_policy: AtomicU8,
    pub(crate) parent_exit_event: AtomicBool,
    pub(crate) exit_event_parent: AtomicUsize,
    /// Actual terminating signal, separate from a normal exit(128 + signal).
    termination_signal: AtomicUsize,
    /// Published before an exit snapshots `children`.
    exiting: AtomicBool,
    /// The POSIX signal that stopped this task, whichever ABI stopped it, or
    /// zero while it runs. A waiter reports each stop once.
    stop_signal: AtomicU8,
    /// Set after the current stop has been reported once.
    stop_reported: AtomicBool,
    /// Program break shared by every task using this address space.
    pub brk: Arc<AtomicUsize>,
    /// Serializes compound brk updates, including page map/unmap changes.
    brk_transaction: Arc<Mutex<()>>,

    // === IRQ reader-writer spin lock fields (frequent reads) ===
    /// Task name
    pub name: IrqRwSpinLock<String>,
    /// Executable path reported through process-introspection interfaces.
    ///
    /// Unlike `name`, this value is not changed by `prctl(PR_SET_NAME)` and is
    /// inherited by forked processes and threads until a successful exec.
    executable_path: IrqRwSpinLock<Option<String>>,
    /// List of child task IDs
    pub children: IrqRwSpinLock<Vec<usize>>,
    /// Contiguous page allocations (PMM-backed, auto-freed on drop).
    ///
    /// Each entry is a `ContiguousPages` RAII wrapper that returns its pages to the
    /// buddy-system PMM when dropped. Used for ELF segment and anonymous mappings
    /// that require physically contiguous memory.
    pub page_allocations: Arc<IrqRwSpinLock<Vec<ContiguousPages>>>,
    /// Non-contiguous individual page allocations (PMM-backed, auto-freed on drop).
    ///
    /// Each entry is a `TaskPages` RAII wrapper holding a list of individual
    /// physical page addresses. Used for anonymous private mappings where
    /// physical contiguity is not required and partial reclaim on unmap is needed.
    pub task_pages: Arc<IrqRwSpinLock<Vec<crate::mem::page::TaskPages>>>,
    /// Virtual File System Manager
    ///
    /// # Usage Patterns
    ///
    /// - `None`: Task uses global filesystem namespace (traditional Unix-like behavior)
    /// - `Some(Arc<VfsManager>)`: Task has isolated filesystem namespace (container-like behavior)
    ///
    /// # Thread Safety
    ///
    /// VfsManager is thread-safe and can be shared between tasks using Arc.
    /// All internal operations use `IrqRwSpinLock` for concurrent access protection.
    pub vfs: IrqRwSpinLock<Option<Arc<VfsManager>>>,
    /// Namespace-local copies of views; Environment and Binder identity persist.
    pub(crate) mount_namespace: IrqRwSpinLock<Arc<crate::fs::vfs_v2::namespace::MountNamespace>>,
    /// Network domain the task's new sockets and network management act in.
    /// Init is given the root network and every other task inherits its
    /// creator's across clone, spawn and exec. `None` is no network, so a
    /// creation path that forgets to pass the domain on fails closed.
    #[cfg(feature = "network")]
    pub(crate) network: IrqRwSpinLock<Option<Arc<crate::network::NetworkManager>>>,
    /// Ordinary processes belong to a sealed execution environment.
    pub execution_environment:
        IrqRwSpinLock<Option<Arc<crate::executor::environment::Environment>>>,
    /// Granted only to the initial bootstrap process; never inherited by clone.
    pub bootstrap_environment: AtomicBool,
    /// ABI-neutral identity, inherited across clone/spawn/exec; assignment requires authority.
    pub(crate) process_scope: IrqRwSpinLock<Option<Arc<process_scope::ProcessScope>>>,
    /// CPU time this process inherited from what ended: its exited threads
    /// (on the thread-group leader) and the children it reaped. Kept under
    /// a lock, as RV32 has no 64-bit atomics.
    usage: IrqSpinLock<ProcessUsage>,
    pub(crate) resource_membership: resource_group::Membership,
    pub(crate) socket_creation_label: IrqRwSpinLock<Option<crate::shield::socket::CreationLabel>>,
    pub(crate) creation_label: IrqRwSpinLock<Option<crate::shield::file::CreationLabel>>,
    pub(crate) security_subject: IrqRwSpinLock<Option<crate::shield::Subject>>,
    pub(crate) pending_exec_transition:
        IrqRwSpinLock<Option<crate::shield::exec_transition::PendingExecTransition>>,
    pub(crate) credentials: IrqRwSpinLock<crate::shield::identity::Credentials>,
    /// Process-shared memory-reclaim protection. Threads share this handle;
    /// fork and exec install independent snapshots.
    pub(crate) reclaim_preference: Arc<IrqRwSpinLock<reclaim_preference::ReclaimPreference>>,
    pub(crate) execution_restrictions: IrqRwSpinLock<crate::shield::execution::Restrictions>,
    /// Keep the dispatched ABI alive until its syscall handler has returned.
    retired_exec_abi: TaskLocal<Option<Box<dyn AbiModule + Send + Sync>>>,
    /// Pending task-owned timer callbacks and handles, cancelled together when
    /// the task wakes or is dropped.
    software_timers: IrqSpinLock<Vec<SoftwareTimerRegistration>>,
    /// Lock-free mirror of `software_timers.len()` for diagnostics.
    software_timer_count: AtomicUsize,
    /// Periodic deadline reservation state.
    pub(crate) deadline: IrqSpinLock<TaskDeadlineState>,
    pub(crate) fixed_priority: Arc<fixed_priority::FixedPriorityState>,

    // === IRQ spin lock fields (complex operations) ===
    /// VCPU state for context switching
    #[cfg(all(feature = "hosted", any(target_os = "linux", target_os = "macos")))]
    pub(crate) hosted_thread: crate::hosted::execution::TaskThread,
    pub vcpu: IrqSpinLock<Vcpu>,
    /// The guest address space this task runs in at user level, if any.
    #[cfg(guest_spaces)]
    pub(crate) guest: crate::guest_space::TaskGuest,
    /// Kernel context for context switching
    pub kernel_context: KernelContextIrqSpinLock,
    /// Virtual memory manager (already thread-safe internally)
    pub vm_manager: VirtualMemoryManager,
    /// Whether syscall buffer pointers are raw kernel virtual addresses in the
    /// single-address-space unikernel direct-call mode instead of user
    /// addresses translated through `vm_manager`.
    #[cfg(feature = "unikernel")]
    direct_kernel_buffers: AtomicBool,
    /// State of the ABI that a linked application task calls directly. That
    /// ABI owns its type: the task only keeps it, as it keeps `default_abi`.
    #[cfg(feature = "unikernel")]
    pub(crate) direct_abi_state: TaskLocal<Option<Box<dyn core::any::Any + Send>>>,
    /// Default ABI module (task-local: only accessed by the executing hart)
    pub default_abi: TaskLocal<Option<Box<dyn AbiModule + Send + Sync>>>,
    /// ABI zones map (task-local: only accessed by the executing hart)
    pub abi_zones: TaskLocal<BTreeMap<usize, AbiZone>>,
    /// Exit request deferred until the active ABI mutable borrow is released.
    deferred_exit_request: IrqSpinLock<Option<DeferredExitRequest>>,
    /// Linux CLONE_CHILD_CLEARTID state kept outside task-local ABI storage.
    clear_child_tid: IrqSpinLock<Option<usize>>,
    /// Published Linux signal state, accessible without borrowing the active ABI.
    /// File operations resolve the reader's state here (including inherited FDs).
    #[cfg(feature = "abi-linux")]
    pub(crate) linux_signal_state: IrqSpinLock<
        Option<alloc::sync::Weak<IrqSpinLock<crate::abi::linux::generic::signal::SignalState>>>,
    >,
    /// Handle table for kernel objects (already thread-safe internally)
    pub handle_table: HandleTable,
    /// Kernel stack window base (slot_index, base_vaddr)
    pub kernel_stack_window_base: IrqSpinLock<Option<(usize, usize)>>,
    /// CPUs on which this task may run. Each set bit is one scheduler CPU.
    cpu_affinity_mask: AtomicUsize,
    /// Encoding used to configure [`Task::cpu_affinity_mask`].
    scheduler_affinity_kind: AtomicU8,
    pub last_cpu: atomic::AtomicUsize,
    /// CPU that currently "owns" this task (has saved its context or is
    /// actively running it). `usize::MAX` means unowned / available.
    /// Used as a CAS claim token to prevent double-scheduling on SMP.
    pub running_cpu: atomic::AtomicUsize,

    // === Already protected fields ===
    /// Task-local event queue with priority ordering
    pub event_queue: IrqSpinLock<crate::ipc::event::TaskEventQueue>,
    /// Event processing enabled flag
    pub events_enabled: IrqSpinLock<bool>,
}

/// A non-owning reference to the task executing on the current CPU.
///
/// Unlike an [`Arc<Task>`], this guard does not increase the task's strong
/// count. It is therefore safe to leave on a suspended kernel stack: when an
/// exiting task never resumes that stack, the guard cannot keep the task or its
/// kernel stack window alive.
///
/// The scheduler constructs this guard only for the CPU executing the task and
/// only after checking that `Task::running_cpu` belongs to that CPU. A task
/// with a running-CPU owner cannot be removed from `TaskPool`; removal requires
/// both `TaskState::Terminated` and `running_cpu == NO_CPU`. Consequently the
/// pool's registered owner keeps the pointed-to `Task` alive while this CPU is
/// executing it. The guard is deliberately neither `Clone` nor `Copy`, and is
/// not `Send` or `Sync`, so it cannot be promoted into a general-purpose task
/// handle. Use `get_task_by_id()` for an owned handle to an arbitrary task.
#[must_use = "current-task guards must be kept while accessing the current task"]
pub struct CurrentTaskRef {
    task: NonNull<Task>,
    _not_send_or_sync: PhantomData<*mut ()>,
}

impl CurrentTaskRef {
    /// Create a current-task guard after the scheduler has checked local CPU
    /// ownership.
    pub(crate) fn from_running_task(task: &Task, cpu_id: usize) -> Option<Self> {
        if get_cpu().get_cpuid() != cpu_id || task.running_cpu.load(Ordering::SeqCst) != cpu_id {
            return None;
        }

        Some(Self {
            task: NonNull::from(task),
            _not_send_or_sync: PhantomData,
        })
    }

    #[cfg(test)]
    fn from_mock_task(task: &Task) -> Self {
        Self {
            task: NonNull::from(task),
            _not_send_or_sync: PhantomData,
        }
    }

    /// The only task of a kernel without a scheduler, which is never removed.
    #[cfg(not(scheduler))]
    fn from_sole_task(task: &'static Task) -> Self {
        Self {
            task: NonNull::from(task),
            _not_send_or_sync: PhantomData,
        }
    }
}

impl Deref for CurrentTaskRef {
    type Target = Task;

    fn deref(&self) -> &Self::Target {
        // SAFETY: The scheduler creates this guard only for the task owned by
        // the executing CPU. Its `running_cpu` token prevents TaskPool removal,
        // which additionally requires `Terminated && running_cpu == NO_CPU`.
        // Test guards point into MOCK_CURRENT_TASK, which keeps an owning Arc
        // alive for the guard's use. The raw pointer is private and the guard
        // cannot be cloned or sent to another CPU.
        unsafe { self.task.as_ref() }
    }
}

pub enum CloneFlagsDef {
    Vm = 0b00000001,             // Clone the VM
    Fs = 0b00000010,             // Clone the filesystem
    Files = 0b00000100,          // Clone the file descriptors
    Thread = 0b00001000,         // Join thread group (share TGID) - Linux CLONE_THREAD semantics
    SetTls = 0b000010000,        // Set TLS pointer for cloned task
    ClearChildTid = 0b000100000, // Clear and futex-wake child TID on exit
}

#[derive(Debug, Clone, Copy)]
pub struct CloneFlags {
    raw: u64,
}

impl CloneFlags {
    pub fn new() -> Self {
        CloneFlags { raw: 0 }
    }

    pub fn from_raw(raw: u64) -> Self {
        CloneFlags { raw }
    }

    pub fn set(&mut self, flag: CloneFlagsDef) {
        self.raw |= flag as u64;
    }

    pub fn clear(&mut self, flag: CloneFlagsDef) {
        self.raw &= !(flag as u64);
    }

    pub fn is_set(&self, flag: CloneFlagsDef) -> bool {
        (self.raw & (flag as u64)) != 0
    }

    pub fn get_raw(&self) -> u64 {
        self.raw
    }
}

impl Default for CloneFlags {
    fn default() -> Self {
        let raw = 0;
        CloneFlags { raw }
    }
}

impl Task {
    /// Create a new task with the root namespace.
    ///
    /// # Arguments
    /// * `name` - Task name
    /// * `priority` - Task priority
    /// * `task_type` - Task type (Kernel or User)
    ///
    /// # Returns
    /// A new task in the root namespace
    pub fn new(name: String, priority: u32, task_type: TaskType) -> Self {
        Self::new_with_namespace(
            name,
            priority,
            task_type,
            namespace::get_root_namespace().clone(),
        )
    }

    /// Create a new task with a specific namespace.
    ///
    /// # Arguments
    /// * `name` - Task name
    /// * `priority` - Task priority
    /// * `task_type` - Task type (Kernel or User)
    /// * `ns` - Task namespace
    ///
    /// # Returns
    /// A new task in the specified namespace
    pub fn new_with_namespace(
        name: String,
        priority: u32,
        task_type: TaskType,
        ns: Arc<namespace::TaskNamespace>,
    ) -> Self {
        let vm_manager = match task_type {
            TaskType::Kernel => VirtualMemoryManager::new_kernel(),
            TaskType::User => VirtualMemoryManager::new(),
        };
        Task {
            // Read-only fields
            id: 0,
            namespace_id: AtomicUsize::new(0),
            namespace: IrqRwSpinLock::new(ns),
            task_type,
            entry: 0,
            parent_id: AtomicUsize::new(0),
            parent_thread_group_id: AtomicUsize::new(0),
            thread_group_id: 0,
            group_exit: Arc::new(group_exit::GroupExit::new()),
            task_group_id: AtomicUsize::new(0),
            session_id: AtomicUsize::new(0),
            process_group_id: AtomicUsize::new(0),
            controlling_tty: IrqRwSpinLock::new(None),
            is_session_leader: AtomicBool::new(false),
            max_stack_size: DEAFAULT_MAX_TASK_STACK_SIZE,
            max_data_size: DEAFAULT_MAX_TASK_DATA_SIZE,
            max_text_size: DEAFAULT_MAX_TASK_TEXT_SIZE,
            // Atomic fields
            state: AtomicTaskState::new(TaskState::NotInitialized),
            priority: AtomicU32::new(priority),
            core_preference: AtomicU8::new(TaskCorePreference::Any.to_u8()),
            sched_util_min: AtomicU32::new(0),
            sched_util: SchedUtil::new(),
            placement: PlacementHistory::new(),
            quantum: SchedulingQuantum::new(
                (DEFAULT_TIME_SLICE as u64).saturating_mul(ms_to_ns(10)),
            ),
            sched_nice: AtomicI32::new(0),
            sched_weight: AtomicU32::new(NICE_0_LOAD),
            fair_request: FairRequest::new(),
            sched_on_rq: AtomicBool::new(false),
            deadline_on_rq: AtomicBool::new(false),
            exec_clock: ExecutionClock::new(),
            cpu_accounting: CpuAccounting::new(),
            last_observed_pc: AtomicUsize::new(0),
            last_observed_pc_privileged: AtomicBool::new(false),
            last_syscall_number: AtomicUsize::new(0),
            syscall_recorded: AtomicBool::new(false),
            last_syscall_pc: AtomicUsize::new(0),
            syscall_active: AtomicBool::new(false),
            cpu_hog: CpuHog::new(),
            stack_size: AtomicUsize::new(0),
            data_size: vm_manager.data_size_handle(),
            text_size: AtomicUsize::new(0),
            exit_status: AtomicI32::new(i32::MIN),
            exit_status_policy: AtomicU8::new(ExitStatusPolicy::Retain as u8),
            parent_exit_event: AtomicBool::new(true),
            exit_event_parent: AtomicUsize::new(0),
            termination_signal: AtomicUsize::new(0),
            exiting: AtomicBool::new(false),
            stop_signal: AtomicU8::new(0),
            stop_reported: AtomicBool::new(false),
            brk: vm_manager.brk_handle(),
            brk_transaction: vm_manager.brk_transaction_handle(),
            // IRQ reader-writer spin lock fields
            name: IrqRwSpinLock::new(name),
            executable_path: IrqRwSpinLock::new(None),
            children: IrqRwSpinLock::new(Vec::new()),
            page_allocations: vm_manager.page_allocations_handle(),
            task_pages: vm_manager.task_pages_handle(),
            vfs: IrqRwSpinLock::new(None),
            mount_namespace: IrqRwSpinLock::new(crate::fs::vfs_v2::namespace::MountNamespace::new()),
            #[cfg(feature = "network")]
            network: IrqRwSpinLock::new(None),
            execution_environment: IrqRwSpinLock::new(None),
            bootstrap_environment: AtomicBool::new(false),
            process_scope: IrqRwSpinLock::new(None),
            usage: IrqSpinLock::new(ProcessUsage::default()),
            resource_membership: resource_group::Membership::initial(task_type == TaskType::User),
            socket_creation_label: IrqRwSpinLock::new(None),
            creation_label: IrqRwSpinLock::new(None),
            security_subject: IrqRwSpinLock::new(None),
            pending_exec_transition: IrqRwSpinLock::new(None),
            credentials: IrqRwSpinLock::new(crate::shield::identity::Credentials::bootstrap()),
            reclaim_preference: Arc::new(IrqRwSpinLock::new(
                reclaim_preference::ReclaimPreference::default(),
            )),
            execution_restrictions: IrqRwSpinLock::new(
                crate::shield::execution::Restrictions::default(),
            ),
            retired_exec_abi: TaskLocal::new(None),
            software_timers: IrqSpinLock::new(Vec::new()),
            software_timer_count: AtomicUsize::new(0),
            deadline: IrqSpinLock::new(TaskDeadlineState::new()),
            fixed_priority: fixed_priority::FixedPriorityState::new(),
            // IRQ spin lock fields
            #[cfg(all(feature = "hosted", any(target_os = "linux", target_os = "macos")))]
            hosted_thread: Default::default(),
            vcpu: IrqSpinLock::new(Vcpu::new(match task_type {
                TaskType::Kernel => crate::arch::Mode::Kernel,
                TaskType::User => crate::arch::Mode::User,
            })),
            #[cfg(guest_spaces)]
            guest: Default::default(),
            kernel_context: KernelContextIrqSpinLock::new(KernelContext::new()),
            vm_manager,
            #[cfg(feature = "unikernel")]
            direct_kernel_buffers: AtomicBool::new(false),
            #[cfg(feature = "unikernel")]
            direct_abi_state: TaskLocal::new(None),
            // The unikernel baseline does not dispatch trap syscalls, so it
            // must not instantiate the native ABI trait object (whose vtable
            // pulls the whole native syscall table into the link).
            #[cfg(not(feature = "unikernel"))]
            default_abi: TaskLocal::new(Some(Box::new(ScarletAbi::default()))),
            #[cfg(feature = "unikernel")]
            default_abi: TaskLocal::new(None),
            abi_zones: TaskLocal::new(BTreeMap::new()),
            deferred_exit_request: IrqSpinLock::new(None),
            clear_child_tid: IrqSpinLock::new(None),
            #[cfg(feature = "abi-linux")]
            linux_signal_state: IrqSpinLock::new(None),
            handle_table: HandleTable::new(),
            kernel_stack_window_base: IrqSpinLock::new(None),
            cpu_affinity_mask: AtomicUsize::new(usize::MAX),
            scheduler_affinity_kind: AtomicU8::new(SCHED_AFFINITY_KIND_ANY),
            last_cpu: atomic::AtomicUsize::new(0),
            running_cpu: atomic::AtomicUsize::new(usize::MAX),
            // Already protected
            event_queue: IrqSpinLock::new(crate::ipc::event::TaskEventQueue::new()),
            events_enabled: IrqSpinLock::new(true),
        }
    }

    /// Switch syscall buffer access to raw kernel virtual addresses for the
    /// single-address-space unikernel direct-call path.
    #[cfg(feature = "unikernel")]
    pub(crate) fn enable_direct_kernel_buffers(&self) {
        self.direct_kernel_buffers.store(true, Ordering::Release);
    }

    /// Prepare this unregistered kernel task to run a linked application.
    ///
    /// The application executes on the kernel page table, so its VM manager
    /// edits that table directly. Its demand faults and protection changes
    /// then take effect without a separate address-space switch.
    ///
    /// Dropping the last task that shares the VM manager would free the kernel
    /// page table with it. The last thread's exit stops the whole image instead.
    #[cfg(feature = "unikernel")]
    pub(crate) fn init_linked_application(&mut self) {
        // A scheduled task needs its own kernel stack and entry context.
        // Without a scheduler the application runs on the boot stack.
        #[cfg(scheduler)]
        {
            self.init();
            // Unlike kernel work, the application is a process whose threads
            // belong to a resource group.
            self.resource_membership = resource_group::Membership::initial(true);
        }
        #[cfg(not(scheduler))]
        self.state.store(TaskState::Running, Ordering::SeqCst);
        self.vm_manager
            .set_asid(crate::vm::get_kernel_vm_manager().get_asid());
        // The kernel page table already maps these. `init` records them for a
        // scheduled task.
        #[cfg(not(scheduler))]
        crate::vm::add_kernel_memory_maps(self);
        self.enable_direct_kernel_buffers();
    }

    /// Whether this task uses raw kernel virtual addresses for syscall buffers.
    #[cfg(feature = "unikernel")]
    pub(crate) fn uses_direct_kernel_buffers(&self) -> bool {
        self.direct_kernel_buffers.load(Ordering::Acquire)
    }

    pub fn init(&self) {
        // Initialize kernel context with the task's entry point
        // The kernel stack is allocated within the KernelContext
        *self.kernel_context.lock() = KernelContext::new();

        match self.task_type {
            TaskType::Kernel => {
                user_kernel_vm_init(self);
                /* Set sp to the top of the kernel stack */
                let kernel_sp = task_context::initial_kernel_sp(self);
                self.vcpu.lock().set_sp(kernel_sp);
                /* Set pc to the task's entry point */
                self.vcpu.lock().set_pc(self.entry as u64);
            }
            TaskType::User => {
                user_vm_init(self);
                /* Set sp to the top of the user stack */
                self.vcpu.lock().set_sp(USER_STACK_END);
                /* PC will be set when loading the ELF binary */
            }
        }

        /* Set the task state to Ready */
        self.state.store(TaskState::Ready, Ordering::SeqCst);
    }

    /// Return the scheduler core preference hint.
    ///
    /// # Returns
    ///
    /// The current heterogeneous CPU placement preference.
    pub fn core_preference(&self) -> TaskCorePreference {
        TaskCorePreference::from_u8(self.core_preference.load(Ordering::SeqCst))
    }

    /// Set the scheduler core preference hint.
    ///
    /// # Arguments
    ///
    /// * `preference` - Core class preference used for future CPU placement.
    pub fn set_core_preference(&self, preference: TaskCorePreference) {
        self.core_preference
            .store(preference.to_u8(), Ordering::SeqCst);
    }

    /// Return the CPU to which this task is pinned.
    ///
    /// # Returns
    ///
    /// The pinned CPU ID, or `None` when the task may run on any online CPU.
    pub fn pinned_cpu(&self) -> Option<usize> {
        let mask = self.cpu_affinity_mask();
        mask.is_power_of_two()
            .then_some(mask.trailing_zeros() as usize)
    }

    /// Set or clear this task's single-CPU affinity pin.
    ///
    /// # Arguments
    ///
    /// * `cpu_id` - Destination CPU ID, or `None` to allow any online CPU.
    pub fn set_pinned_cpu(&self, cpu_id: Option<usize>) {
        let mask = cpu_id
            .and_then(|cpu_id| 1usize.checked_shl(cpu_id as u32))
            .unwrap_or_else(|| if cpu_id.is_none() { usize::MAX } else { 0 });
        let kind = if cpu_id.is_some() {
            SCHED_AFFINITY_KIND_SINGLE
        } else {
            SCHED_AFFINITY_KIND_ANY
        };
        self.set_scheduler_affinity_config(kind, mask);
    }

    /// Return the task's allowed CPU mask.
    ///
    /// # Returns
    ///
    /// A bit mask in which bit `n` permits execution on scheduler CPU `n`.
    pub fn cpu_affinity_mask(&self) -> usize {
        self.resource_membership.effective_affinity()
    }

    pub(crate) fn requested_cpu_affinity_mask(&self) -> usize {
        self.cpu_affinity_mask.load(Ordering::SeqCst)
    }

    /// Replace the task's allowed CPU mask.
    ///
    /// Callers must ensure the mask contains at least one online CPU before
    /// publishing it for a runnable task.
    ///
    /// # Arguments
    ///
    /// * `mask` - Bit mask in which bit `n` permits scheduler CPU `n`.
    pub fn set_cpu_affinity_mask(&self, mask: usize) {
        self.set_scheduler_affinity_config(SCHED_AFFINITY_KIND_MASK, mask);
    }

    /// Return the encoding used to configure this task's CPU affinity.
    pub(crate) fn scheduler_affinity_kind(&self) -> u8 {
        self.scheduler_affinity_kind.load(Ordering::SeqCst)
    }

    /// Publish a scheduler affinity encoding and its CPU mask together.
    pub(crate) fn set_scheduler_affinity_config(&self, kind: u8, mask: usize) {
        self.resource_membership.record_affinity(mask);
        self.cpu_affinity_mask.store(mask, Ordering::SeqCst);
        self.scheduler_affinity_kind.store(kind, Ordering::SeqCst);
    }

    /// Return whether this task has an active deadline reservation.
    ///
    /// # Returns
    ///
    /// `true` when the deadline scheduler class is enabled for this task.
    pub fn deadline_enabled(&self) -> bool {
        self.deadline.lock().params.is_some()
    }

    /// Return the task's deadline reservation state.
    ///
    /// # Returns
    ///
    /// A consistent snapshot, or `None` when deadline scheduling is disabled.
    pub fn deadline_snapshot(&self) -> Option<TaskDeadlineSnapshot> {
        let state = self.deadline.lock();
        let params = state.params?;
        Some(TaskDeadlineSnapshot {
            params,
            remaining_ns: state.remaining_ns,
            absolute_deadline_ns: state.absolute_deadline_ns,
            next_replenishment_ns: state.next_replenishment_ns,
            cpu_id: state.cpu_id,
            throttled: state.throttled,
            deadline_misses: state.deadline_misses,
            budget_overruns: state.budget_overruns,
            admission_units: state.admission_units,
        })
    }

    /// Try to sample deadline enablement and throttling without spinning.
    ///
    /// # Returns
    ///
    /// `Some((enabled, throttled))` when the deadline lock was immediately
    /// available, or `None` when diagnostic code must not wait for it.
    pub(crate) fn try_deadline_debug_state(&self) -> Option<(bool, bool)> {
        let state = self.deadline.try_lock()?;
        Some((state.params.is_some(), state.throttled))
    }

    /// Return whether this task may execute on a scheduler CPU.
    ///
    /// # Arguments
    ///
    /// * `cpu_id` - Scheduler CPU ID to test.
    ///
    /// # Returns
    ///
    /// `true` when the CPU's bit is set in the task's affinity mask.
    pub fn cpu_allowed(&self, cpu_id: usize) -> bool {
        1usize
            .checked_shl(cpu_id as u32)
            .is_some_and(|bit| self.cpu_affinity_mask() & bit != 0)
    }

    /// Return the minimum scheduler utilization requested by this task.
    ///
    /// # Returns
    ///
    /// Minimum utilization in scheduler capacity units, where
    /// [`SCHED_UTIL_SCALE`] represents a full-capacity CPU.
    pub fn sched_util_min(&self) -> u32 {
        self.sched_util_min.load(Ordering::SeqCst)
    }

    /// Set the minimum scheduler utilization requested by this task.
    ///
    /// # Arguments
    ///
    /// * `util_min` - Minimum utilization in scheduler capacity units.
    ///
    /// # Returns
    ///
    /// `Ok(())` on success, or an error if `util_min` is outside the supported
    /// range.
    pub fn set_sched_util_min(&self, util_min: u32) -> Result<(), &'static str> {
        if util_min > SCHED_UTIL_SCALE {
            return Err("scheduler util_min out of range");
        }
        self.sched_util_min.store(util_min, Ordering::SeqCst);
        Ok(())
    }

    /// Return the measured scheduler utilization for this task.
    ///
    /// # Returns
    ///
    /// Measured utilization in scheduler capacity units, where
    /// [`SCHED_UTIL_SCALE`] represents a full-capacity CPU.
    pub fn sched_util_avg(&self) -> u32 {
        self.sched_util.average()
    }

    /// Return a decayed measured scheduler utilization snapshot.
    ///
    /// # Arguments
    ///
    /// * `now_ns` - Current monotonic timestamp in nanoseconds.
    ///
    /// # Returns
    ///
    /// Measured utilization in scheduler capacity units after applying sleep
    /// decay since the last update.
    pub fn sched_util_avg_snapshot(&self, now_ns: u64) -> u32 {
        self.sched_util.decayed_average(now_ns)
    }

    /// Account scheduler utilization runtime while this task is running.
    ///
    /// Utilization is based on CPU runtime accumulated over a sampling window,
    /// not merely on whether the task ran at least once. This keeps short
    /// wakeups from looking like full-capacity CPU-bound work.
    ///
    /// # Arguments
    ///
    /// * `now_ns` - Current monotonic timestamp in nanoseconds.
    ///
    /// # Returns
    ///
    /// Updated measured utilization in scheduler capacity units.
    pub fn account_sched_util_running(&self, now_ns: u64) -> u32 {
        self.sched_util.account(now_ns)
    }

    /// Return the last scheduler migration timestamp for this task.
    ///
    /// # Returns
    ///
    /// Monotonic timestamp in nanoseconds, or `0` if this task has not been
    /// migrated by the scheduler.
    pub fn sched_last_migration_ns(&self) -> u64 {
        self.placement.last_migration_ns()
    }

    /// Return the task's current nice value (`-20..=19`).
    pub fn nice(&self) -> i32 {
        self.sched_nice.load(Ordering::SeqCst)
    }

    /// Return the task's current load weight derived from [`Task::nice`].
    pub fn sched_weight(&self) -> u32 {
        self.sched_weight.load(Ordering::SeqCst)
    }

    /// Return the task's current fair-scheduler virtual runtime.
    pub fn sched_vruntime(&self) -> u64 {
        self.fair_request.snapshot().vruntime
    }

    /// Return the task's current fair-scheduler virtual deadline.
    pub fn sched_deadline(&self) -> u64 {
        self.fair_request.snapshot().deadline
    }

    /// Return the task's current fair-scheduler quantum in nanoseconds.
    pub fn sched_slice_ns(&self) -> u64 {
        self.fair_request.snapshot().slice_ns
    }

    /// Invalidate the active EEVDF request after its weight changes.
    ///
    /// The scheduler will derive a new slice and virtual deadline when the task
    /// is next placed on a fair queue.
    pub(crate) fn reset_sched_request(&self) {
        self.fair_request.reset_request();
    }

    /// Return whether the task is currently inserted in a fair run queue.
    pub fn sched_on_rq(&self) -> bool {
        self.sched_on_rq.load(Ordering::SeqCst)
    }

    /// Set the task's nice value, clamping to `[SCHED_NICE_MIN..=SCHED_NICE_MAX]`
    /// and recomputing the corresponding load weight.
    ///
    /// `weight` is published before `nice` so a concurrent reader never observes
    /// a stale weight paired with the new nice value.
    ///
    /// # Arguments
    ///
    /// * `nice` - Requested nice value; clamped if outside the supported range.
    pub fn set_nice(&self, nice: i32) {
        let clamped = nice.clamp(SCHED_NICE_MIN, SCHED_NICE_MAX);
        let weight = nice_to_weight(clamped);
        self.sched_weight.store(weight, Ordering::SeqCst);
        self.sched_nice.store(clamped, Ordering::SeqCst);
    }

    /// Return the number of scheduler-directed migrations for this task.
    ///
    /// # Returns
    ///
    /// Count of scheduler placement moves, including work steals.
    pub fn sched_migration_count(&self) -> u64 {
        self.placement.migration_count()
    }

    /// Record that the scheduler migrated this task.
    ///
    /// # Arguments
    ///
    /// * `now_ns` - Current monotonic timestamp in nanoseconds.
    pub fn mark_sched_migrated(&self, now_ns: u64) {
        self.placement.migrated(now_ns);
    }

    /// Return the timestamp at which this task first looked eligible for demotion.
    ///
    /// # Returns
    ///
    /// Monotonic timestamp in nanoseconds, or `0` if no low-utilization window
    /// is currently being tracked.
    pub fn sched_low_util_since_ns(&self) -> u64 {
        self.placement.low_since_ns()
    }

    /// Record that this task is still below its current CPU capacity.
    ///
    /// # Arguments
    ///
    /// * `now_ns` - Current monotonic timestamp in nanoseconds.
    ///
    /// # Returns
    ///
    /// The first timestamp in the current low-utilization window.
    pub fn note_sched_low_util(&self, now_ns: u64) -> u64 {
        self.placement.observe_low_utilization(now_ns)
    }

    /// Clear the tracked low-utilization demotion window for this task.
    pub fn clear_sched_low_util(&self) {
        self.placement.clear_low_utilization();
    }

    /// Read the task's default wall-time quantum in nanoseconds.
    pub fn time_slice_duration_ns(&self) -> u64 {
        self.quantum.duration_ns()
    }

    /// Set the default wall-time quantum without changing its scheduler request.
    pub fn set_time_slice_duration_ns(&self, duration_ns: u64) {
        self.quantum.set_duration_ns(duration_ns);
    }

    /// Mark the task as running for CPU accounting.
    ///
    /// # Arguments
    ///
    /// * `now_ns` - Current monotonic timestamp in nanoseconds.
    pub fn start_cpu_accounting(&self, now_ns: u64) {
        if !self.cpu_accounting.begin(now_ns) {
            return;
        }
        self.exec_clock.start(now_ns);
        self.sched_util.begin(now_ns);
    }

    /// Stop charging CPU time to this task and return the elapsed delta.
    ///
    /// # Arguments
    ///
    /// * `now_ns` - Current monotonic timestamp in nanoseconds.
    ///
    /// # Returns
    ///
    /// The nanoseconds charged by this stop operation.
    pub fn stop_cpu_accounting(&self, now_ns: u64) -> u64 {
        self.sched_util.finish(now_ns);
        self.exec_clock.stop();
        self.cpu_accounting.finish(now_ns)
    }

    /// Return the current CPU time snapshot for this task.
    ///
    /// # Arguments
    ///
    /// * `now_ns` - Current monotonic timestamp in nanoseconds.
    ///
    /// # Returns
    ///
    /// Cumulative CPU time, including the current running interval if any.
    pub fn cpu_time_snapshot_ns(&self, now_ns: u64) -> u64 {
        self.cpu_accounting.total_ns(now_ns)
    }

    /// CPU time of this process once all its threads have ended, including
    /// the children it reaped: what its parent's rusage counts for it.
    pub(crate) fn ended_process_cpu_ns(&self) -> u64 {
        let usage = *self.usage.lock();
        self.cpu_time_snapshot_ns(crate::timer::get_time_ns())
            .saturating_add(usage.exited_threads_ns)
            .saturating_add(usage.reaped_children_ns)
    }

    /// This process's own CPU time: every live thread's, and the exited
    /// threads' its leader kept. Call it on any thread of the process.
    pub(crate) fn process_cpu_ns(&self) -> u64 {
        let now = crate::timer::get_time_ns();
        let group = self.thread_group_id;
        let exited =
            get_task_by_id(group).map_or(0, |leader| leader.usage.lock().exited_threads_ns);
        crate::sched::scheduler::get_all_task_ids()
            .into_iter()
            .filter_map(get_task_by_id)
            .filter(|task| task.thread_group_id == group)
            .fold(exited, |total, task| {
                total.saturating_add(task.cpu_time_snapshot_ns(now))
            })
    }

    /// CPU time of the children this process has reaped.
    pub(crate) fn reaped_children_cpu_ns(&self) -> u64 {
        let leader = get_task_by_id(self.thread_group_id);
        leader
            .as_deref()
            .unwrap_or(self)
            .usage
            .lock()
            .reaped_children_ns
    }

    /// Record the most recent instruction address observed for this task.
    ///
    /// This is lock-free because it is called from local timer-interrupt
    /// context, including when the interrupted kernel path may already hold
    /// unrelated scheduler or task-pool locks.
    ///
    /// # Arguments
    ///
    /// * `pc` - Saved instruction address from the interrupt trapframe.
    /// * `privileged` - Whether the interrupted context was privileged.
    pub(crate) fn record_observed_pc(&self, pc: u64, privileged: bool) {
        self.last_observed_pc.store(
            usize::try_from(pc).expect("sampled PC must fit the native address width"),
            Ordering::Relaxed,
        );
        self.last_observed_pc_privileged
            .store(privileged, Ordering::Relaxed);
    }

    /// Record entry into a system call for CPU-hog diagnostics.
    ///
    /// This retains the originating userspace PC even when a later timer
    /// interrupt samples the task while it is executing inside the kernel.
    ///
    /// # Arguments
    ///
    /// * `syscall_number` - ABI-specific system-call number.
    /// * `user_pc` - User instruction address that entered the kernel.
    pub(crate) fn record_syscall_entry(&self, syscall_number: usize, user_pc: usize) {
        self.last_syscall_pc.store(user_pc, Ordering::Relaxed);
        self.last_syscall_number
            .store(syscall_number, Ordering::Release);
        self.syscall_recorded.store(true, Ordering::Release);
        self.syscall_active.store(true, Ordering::Release);
    }

    /// Mark completion of the current system call for diagnostics.
    pub(crate) fn record_syscall_exit(&self) {
        self.syscall_active.store(false, Ordering::Release);
    }

    /// Read the task's lock-free execution diagnostics.
    ///
    /// # Returns
    ///
    /// The most recent timer PC sample and system-call state. A zero PC or a
    /// `u64::MAX` system-call number indicates that no corresponding sample has
    /// been recorded yet.
    pub(crate) fn execution_debug_snapshot(&self) -> TaskExecutionDebugSnapshot {
        TaskExecutionDebugSnapshot {
            observed_pc: self.last_observed_pc.load(Ordering::Relaxed) as u64,
            observed_pc_privileged: self.last_observed_pc_privileged.load(Ordering::Relaxed),
            syscall_number: self.debug_syscall_number(),
            syscall_pc: self.last_syscall_pc.load(Ordering::Relaxed) as u64,
            syscall_active: self.syscall_active.load(Ordering::Acquire),
        }
    }

    // The wire sentinel is u64::MAX. Keep validity separate from the native
    // word so an actual RV32 syscall number of 0xffff_ffff remains representable.
    fn debug_syscall_number(&self) -> u64 {
        if self.syscall_recorded.load(Ordering::Acquire) {
            self.last_syscall_number.load(Ordering::Acquire) as u64
        } else {
            u64::MAX
        }
    }

    /// Complete a CPU-hog sampling window when enough wall time has elapsed.
    ///
    /// # Arguments
    ///
    /// * `now_ns` - Current monotonic timestamp in nanoseconds.
    ///
    /// # Returns
    ///
    /// A diagnostic snapshot when this task consumed at least 99 percent of
    /// one sampling window, or `None` otherwise.
    pub(crate) fn sample_cpu_hog(&self, now_ns: u64) -> Option<TaskCpuHogSnapshot> {
        let runtime_ns = self.cpu_accounting.try_total_ns(now_ns)?;
        let current_pc = self.last_observed_pc.load(Ordering::Relaxed);
        let current_pc_privileged = self.last_observed_pc_privileged.load(Ordering::Relaxed);
        let last_syscall_number = self.debug_syscall_number();
        let last_syscall_pc = self.last_syscall_pc.load(Ordering::Relaxed) as u64;
        let syscall_active = self.syscall_active.load(Ordering::Acquire);
        let sample = self
            .cpu_hog
            .sample(now_ns, runtime_ns, current_pc, current_pc_privileged)?;
        Some(TaskCpuHogSnapshot {
            usage_per_mille: sample.usage_per_mille,
            window_ns: sample.window_ns,
            runtime_ns: sample.runtime_ns,
            start_pc: sample.start_pc as u64,
            start_pc_privileged: sample.start_privileged,
            current_pc: current_pc as u64,
            current_pc_privileged,
            last_syscall_number,
            last_syscall_pc,
            syscall_active,
        })
    }

    /// Return the current uncommitted running interval for this task.
    ///
    /// # Arguments
    ///
    /// * `now_ns` - Current monotonic timestamp in nanoseconds.
    ///
    /// # Returns
    ///
    /// Nanoseconds elapsed since the task was last scheduled in.
    pub fn current_cpu_delta_ns(&self, now_ns: u64) -> u64 {
        self.cpu_accounting.active_ns(now_ns)
    }

    pub fn get_id(&self) -> usize {
        assert!(
            self.id != 0,
            "Task ID is 0 - task may not have been added to scheduler yet"
        );
        self.id
    }

    /// Record the executable path installed by a successful exec operation.
    ///
    /// # Arguments
    ///
    /// * `path` - Path that should be exposed as the task's executable image.
    pub(crate) fn set_executable_path(&self, path: &str) {
        *self.executable_path.write() = Some(path.to_string());
    }

    pub(crate) fn exchange_executable_path(&self, image: &Task) {
        core::mem::swap(
            &mut *self.executable_path.write(),
            &mut *image.executable_path.write(),
        );
    }

    /// Return the executable path installed by the most recent successful exec.
    ///
    /// # Returns
    ///
    /// The executable path, or `None` before the task has executed an image.
    pub(crate) fn executable_path(&self) -> Option<String> {
        self.executable_path.read().clone()
    }

    /// Return the task ID if this task has been registered with the scheduler.
    ///
    /// # Returns
    ///
    /// `Some(task_id)` for scheduler-visible tasks, or `None` for freshly
    /// constructed tasks that have not been inserted into the task pool yet.
    pub(crate) fn registered_id(&self) -> Option<usize> {
        (self.id != 0).then_some(self.id)
    }

    /// Set the task ID (used by TaskPool during task addition)
    pub fn set_id(&mut self, id: usize) {
        self.id = id;
        if self.thread_group_id == 0 {
            self.thread_group_id = id;
        }
        if self.task_group_id.load(Ordering::SeqCst) == 0 {
            self.task_group_id.store(id, Ordering::SeqCst);
        }
        if self.process_group_id.load(Ordering::SeqCst) == 0 {
            self.process_group_id.store(id, Ordering::SeqCst);
        }
        if self.session_id.load(Ordering::SeqCst) == 0 {
            self.session_id.store(id, Ordering::SeqCst);
            self.is_session_leader.store(true, Ordering::SeqCst);
        }
    }

    pub fn get_task_group_id(&self) -> usize {
        self.get_process_group_id()
    }

    pub fn set_task_group_id(&self, task_group_id: usize) {
        self.set_process_group_id(task_group_id);
    }

    /// Get the POSIX process group ID (PGID).
    ///
    /// # Returns
    /// The global task ID that names this task's process group.
    pub fn get_process_group_id(&self) -> usize {
        let pgid = self.process_group_id.load(Ordering::SeqCst);
        if pgid == 0 {
            self.task_group_id.load(Ordering::SeqCst)
        } else {
            pgid
        }
    }

    /// Set the POSIX process group ID (PGID).
    ///
    /// # Arguments
    /// * `task_group_id` - Global task ID that names the target process group.
    pub fn set_process_group_id(&self, task_group_id: usize) {
        self.process_group_id.store(task_group_id, Ordering::SeqCst);
        self.task_group_id.store(task_group_id, Ordering::SeqCst);
    }

    /// Get the POSIX session ID (SID).
    ///
    /// # Returns
    /// The global task ID that names this task's session.
    pub fn get_session_id(&self) -> usize {
        self.session_id.load(Ordering::SeqCst)
    }

    /// Set the POSIX session ID (SID).
    ///
    /// # Arguments
    /// * `session_id` - Global task ID that names the session.
    pub fn set_session_id(&self, session_id: usize) {
        self.session_id.store(session_id, Ordering::SeqCst);
        self.is_session_leader
            .store(session_id == self.id && self.id != 0, Ordering::SeqCst);
    }

    /// Returns true if this task is a POSIX session leader.
    pub fn is_session_leader(&self) -> bool {
        self.is_session_leader.load(Ordering::SeqCst)
    }

    /// Create a new POSIX session led by this task.
    ///
    /// This implements the kernel-side part of `setsid(2)`: the caller must
    /// not already be a process group leader, and on success SID and PGID both
    /// become the caller's task ID while the controlling terminal is dropped.
    ///
    /// # Returns
    /// The new global SID on success.
    pub fn create_session(&self) -> Result<usize, &'static str> {
        let id = self.get_id();
        if self.get_process_group_id() == id {
            return Err("process group leader cannot create a new session");
        }

        self.session_id.store(id, Ordering::SeqCst);
        self.set_process_group_id(id);
        *self.controlling_tty.write() = None;
        self.is_session_leader.store(true, Ordering::SeqCst);
        Ok(id)
    }

    /// Set the task's controlling terminal.
    ///
    /// # Arguments
    /// * `tty` - Weak reference to the controlling terminal, or `None` to
    ///   detach from any controlling terminal.
    pub fn set_controlling_tty(&self, tty: Option<Weak<TtyDevice>>) {
        *self.controlling_tty.write() = tty;
    }

    /// Get the task's controlling terminal, if it is still alive.
    ///
    /// # Returns
    /// Strong reference to the controlling TTY, or `None`.
    pub fn get_controlling_tty(&self) -> Option<Arc<TtyDevice>> {
        self.controlling_tty.read().as_ref().and_then(Weak::upgrade)
    }

    /// Detach the task from its controlling terminal.
    pub fn clear_controlling_tty(&self) {
        *self.controlling_tty.write() = None;
    }

    /// Set the namespace ID (used by TaskPool during task addition)
    pub fn set_namespace_id(&self, namespace_id: usize) {
        self.namespace_id
            .store(namespace_id, atomic::Ordering::SeqCst);
    }

    /// Get the task ID within its namespace.
    ///
    /// This ID is local to the task's namespace and may differ from the global ID.
    /// This is the ID that should be exposed to user space and ABI syscalls.
    ///
    /// # Returns
    /// The namespace-local task ID
    pub fn get_namespace_id(&self) -> usize {
        let namespace_id = self.namespace_id.load(atomic::Ordering::SeqCst);
        assert!(
            namespace_id != 0,
            "Task namespace_id is 0 - task may not have been added to scheduler yet"
        );
        namespace_id
    }

    /// Return the task's namespace ID if it has been registered yet.
    ///
    /// Unlike `get_namespace_id()`, this never panics for tasks that have
    /// not joined a namespace yet (for example kernel service tasks).
    ///
    /// # Returns
    ///
    /// The namespace ID, or `None` when the task is not registered with a
    /// namespace.
    pub fn try_get_namespace_id(&self) -> Option<usize> {
        let namespace_id = self.namespace_id.load(atomic::Ordering::SeqCst);
        (namespace_id != 0).then_some(namespace_id)
    }

    pub(crate) fn lifecycle_scope(&self) -> Option<Arc<process_scope::ProcessScope>> {
        self.process_scope.read().clone()
    }

    /// Get the task's namespace.
    ///
    /// # Returns
    /// Reference to the task's namespace
    pub fn get_namespace(&self) -> Arc<namespace::TaskNamespace> {
        self.namespace.read().clone()
    }

    /// Change the task's namespace while preserving IDs in shared ancestors.
    ///
    /// A live userspace caller must be an exclusive, single-threaded process;
    /// syscall validation enforces this before changing its identity space.
    pub fn set_namespace(&self, ns: Arc<namespace::TaskNamespace>) {
        let mut current = self.namespace.write();
        if Arc::ptr_eq(&current, &ns) {
            return;
        }
        if self.id != 0 {
            let local_id = ns.allocate_task_id_for(self.id);
            current.unregister_mappings_except(self.id, &ns);
            self.namespace_id.store(local_id, atomic::Ordering::SeqCst);
        }
        *current = ns;
    }

    /// Get the Thread Group ID (TGID)
    ///
    /// The TGID identifies the thread group (process). For tasks created with
    /// CLONE_VM (threads), all threads in the group share the same TGID.
    /// For standalone tasks (no CLONE_VM), TGID equals the task ID.
    ///
    /// # Returns
    pub fn get_thread_group_id(&self) -> usize {
        self.thread_group_id
    }

    pub(crate) fn thread_group_exit_started(&self) -> bool {
        self.group_exit.started()
    }

    pub fn set_thread_group_id(&mut self, thread_group_id: usize) {
        self.thread_group_id = thread_group_id;
    }

    /// Set the task state
    ///
    /// # Arguments
    /// * `state` - The new task state
    ///
    pub fn set_state(&self, state: TaskState) {
        if matches!(state, TaskState::Zombie | TaskState::Terminated) {
            self.resource_membership.retire();
        }
        self.state.store(state, Ordering::SeqCst);
    }

    /// Get the task state
    ///
    /// # Returns
    /// The task state
    ///
    pub fn get_state(&self) -> TaskState {
        self.state.load(Ordering::SeqCst)
    }

    /// Mark this task as stopped by `signal`, the POSIX number of the stop
    /// (SIGSTOP, SIGTSTP, SIGTTIN or SIGTTOU), whichever ABI stopped it.
    pub fn mark_stopped(&self, signal: u8) {
        debug_assert_ne!(signal, 0);
        self.stop_signal.store(signal, Ordering::SeqCst);
        self.stop_reported.store(false, Ordering::SeqCst);
    }

    /// Clear the stopped state after a continue or an exit.
    pub fn clear_stopped(&self) {
        self.stop_signal.store(0, Ordering::SeqCst);
        self.stop_reported.store(false, Ordering::SeqCst);
    }

    /// Whether a stop is waiting to be reported, without reporting it.
    pub fn has_unreported_stop(&self) -> bool {
        self.stop_signal.load(Ordering::SeqCst) != 0 && !self.stop_reported.load(Ordering::SeqCst)
    }

    /// The signal of a stop no waiter has reported yet, reporting it.
    pub fn take_stop_report(&self) -> Option<u8> {
        let signal = self.stop_signal.load(Ordering::SeqCst);
        if signal == 0 {
            return None;
        }
        self.stop_reported
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
            .then_some(signal)
    }

    /// Get the size of the task.
    ///
    /// # Returns
    /// The size of the task in bytes.
    pub fn get_size(&self) -> usize {
        self.stack_size.load(Ordering::SeqCst)
            + self.text_size_bytes()
            + self.data_size.load(Ordering::SeqCst)
    }

    pub(crate) fn text_size_bytes(&self) -> usize {
        #[cfg(all(feature = "hosted", target_os = "ios"))]
        if let Some(bytes) = self.vm_manager.hosted_image().signed_text_size() {
            return bytes;
        }
        self.text_size.load(Ordering::SeqCst)
    }

    /// Get the program break (NOT work in Kernel task)
    ///
    /// # Returns
    /// The program break address
    pub fn get_brk(&self) -> usize {
        // Return brk if set (represents program end address)
        // Otherwise fallback to legacy size-based calculation for compatibility
        let brk = self.brk.load(Ordering::SeqCst);
        if brk == usize::MAX {
            self.text_size_bytes() + self.data_size.load(Ordering::SeqCst)
        } else {
            brk
        }
    }

    /// Set the program break (NOT work in Kernel task)
    ///
    /// # Arguments
    /// * `brk` - The new program break address
    ///
    /// # Returns
    /// If successful, returns Ok(()), otherwise returns an error.
    pub fn set_brk(&self, brk: usize) -> Result<(), &'static str> {
        let _transaction = self.brk_transaction.lock();
        self.set_brk_locked(brk)
    }

    /// Atomically adjust the program break and return `(old_brk, new_brk)`.
    ///
    /// The transaction lock covers the current-value read, checked arithmetic,
    /// page-table changes, ownership tracking, and final brk publication.  A
    /// plain atomic brk value is insufficient because CLONE_VM callers can
    /// otherwise calculate two updates from the same stale value.
    pub fn adjust_brk(&self, increment: isize) -> Result<(usize, usize), &'static str> {
        let _transaction = self.brk_transaction.lock();
        let prev_brk = self.get_brk();
        if increment == 0 {
            return Ok((prev_brk, prev_brk));
        }

        let brk = if increment > 0 {
            prev_brk.checked_add(increment as usize)
        } else {
            increment
                .checked_abs()
                .and_then(|magnitude| prev_brk.checked_sub(magnitude as usize))
        }
        .ok_or("Program break adjustment overflows")?;

        self.set_brk_locked(brk)?;
        Ok((prev_brk, brk))
    }

    fn set_brk_locked(&self, brk: usize) -> Result<(), &'static str> {
        #[cfg(all(feature = "hosted", target_os = "ios"))]
        if let Some(data_size) = self.vm_manager.resize_signed_heap(brk, self.max_data_size) {
            self.data_size.store(data_size?, Ordering::Relaxed);
            self.brk.store(brk, Ordering::SeqCst);
            return Ok(());
        }
        let prev_brk = self.get_brk();
        // The byte-granular program break is independent of the granule at
        // which the execution platform can install and retire heap backing.
        let granule = crate::vm::execution_page_size();
        let prev_addr = prev_brk
            .checked_next_multiple_of(granule)
            .ok_or("Program break alignment overflows")?;
        let addr = brk
            .checked_next_multiple_of(granule)
            .ok_or("Program break alignment overflows")?;
        if addr < prev_addr {
            self.free_data_pages(addr, (prev_addr - addr) / PAGE_SIZE);
        } else if addr > prev_addr && self.vm_manager.search_memory_map(prev_addr).is_none() {
            self.allocate_brk_pages(prev_addr, (addr - prev_addr) / PAGE_SIZE)?;
        }
        self.brk.store(brk, Ordering::SeqCst);
        Ok(())
    }

    fn allocate_brk_pages(&self, vaddr: usize, num_of_pages: usize) -> Result<(), &'static str> {
        let group = crate::vm::execution_page_size() / PAGE_SIZE;
        let mut allocated_pages = 0usize;

        while allocated_pages < num_of_pages {
            let remaining_pages = num_of_pages - allocated_pages;
            let mut chunk_pages = remaining_pages.min(BRK_PHYSICAL_CHUNK_PAGES);

            loop {
                let offset = allocated_pages
                    .checked_mul(PAGE_SIZE)
                    .ok_or("Program break allocation offset overflows")?;
                let chunk_vaddr = vaddr
                    .checked_add(offset)
                    .ok_or("Program break allocation address overflows")?;

                match self.allocate_data_pages(chunk_vaddr, chunk_pages) {
                    Ok(_) => {
                        allocated_pages += chunk_pages;
                        break;
                    }
                    Err(_) if chunk_pages > group => {
                        chunk_pages = ((chunk_pages / group) / 2).max(1) * group;
                    }
                    Err(error) => {
                        if allocated_pages > 0 {
                            self.free_data_pages(vaddr, allocated_pages);
                        }
                        return Err(error);
                    }
                }
            }
        }

        Ok(())
    }

    /// Allocate pages for the task.
    ///
    /// # Arguments
    /// * `vaddr` - The virtual address to allocate pages (NOTE: The address must be page aligned)
    /// * `num_of_pages` - The number of pages to allocate
    /// * `segment` - The segment type to allocate pages
    ///
    /// # Returns
    /// The memory map of the allocated pages, if successful.
    ///
    /// # Errors
    /// If the address is not page aligned, or if the pages cannot be allocated.
    ///
    /// # Note
    /// This function don't increment the size of the task.
    /// You must increment the size of the task manually.
    ///
    pub fn allocate_pages(
        &self,
        vaddr: usize,
        num_of_pages: usize,
        permissions: usize,
    ) -> Result<VirtualMemoryMap, &'static str> {
        if vaddr % PAGE_SIZE != 0 {
            return Err("Address is not page aligned");
        }

        let page_alloc = ContiguousPages::new_for_user_range(num_of_pages, vaddr)
            .ok_or("Failed to allocate pages")?;
        let size = num_of_pages * PAGE_SIZE;
        let paddr = virt_to_phys(page_alloc.as_ptr() as usize);
        let mmap = VirtualMemoryMap {
            pmarea: crate::vm::vmem::PhysicalMemoryArea {
                start: paddr,
                end: paddr + size as u64 - 1,
            },
            vmarea: MemoryArea {
                start: vaddr,
                end: vaddr + size - 1,
            },
            vm_start: vaddr,
            mapping_origin: crate::vm::vmem::MappingOrigin::new(),
            maximum_permissions: usize::MAX,
            permissions,
            is_shared: false,
            memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
            owner: None,
        };
        self.vm_manager
            .add_owned_memory_map(mmap.clone(), page_alloc)?;

        Ok(mmap)
    }

    /// Free pages for the task.
    ///
    /// # Arguments
    /// * `vaddr` - The virtual address to free pages (NOTE: The address must be page aligned)
    /// * `num_of_pages` - The number of pages to free
    pub fn free_pages(&self, vaddr: usize, num_of_pages: usize) {
        let Some(length) = num_of_pages.checked_mul(PAGE_SIZE) else {
            return;
        };
        if length == 0 || vaddr.checked_add(length).is_none() {
            return;
        }

        let removed_maps = self.vm_manager.remove_memory_map_range(vaddr, length);
        for removed_map in &removed_maps {
            if let Some(owner) = &removed_map.owner {
                owner.on_unmapped(removed_map.vmarea.start, removed_map.vmarea.size());
            }
        }
        reclaim_private_removed_mappings(self, &removed_maps);
    }

    /// Allocate text pages for the task. And increment the size of the task.
    ///
    /// # Arguments
    /// * `vaddr` - The virtual address to allocate pages (NOTE: The address must be page aligned)
    /// * `num_of_pages` - The number of pages to allocate
    ///
    /// # Returns
    /// The memory map of the allocated pages, if successful.
    ///
    /// # Errors
    /// If the address is not page aligned, or if the pages cannot be allocated.
    ///
    pub fn allocate_text_pages(
        &self,
        vaddr: usize,
        num_of_pages: usize,
    ) -> Result<VirtualMemoryMap, &'static str> {
        let permissions = VirtualMemoryRegion::Text.default_permissions();
        let res = self.allocate_pages(vaddr, num_of_pages, permissions);
        if res.is_ok() {
            self.text_size
                .fetch_add(num_of_pages * PAGE_SIZE, Ordering::SeqCst);
        }
        res
    }

    /// Free text pages for the task. And decrement the size of the task.
    ///
    /// # Arguments
    /// * `vaddr` - The virtual address to free pages (NOTE: The address must be page aligned)
    /// * `num_of_pages` - The number of pages to free
    ///
    pub fn free_text_pages(&self, vaddr: usize, num_of_pages: usize) {
        self.free_pages(vaddr, num_of_pages);
        self.text_size
            .fetch_sub(num_of_pages * PAGE_SIZE, Ordering::SeqCst);
    }

    /// Allocate stack pages for the task. And increment the size of the task.
    ///
    /// # Arguments
    /// * `vaddr` - The virtual address to allocate pages (NOTE: The address must be page aligned)
    /// * `num_of_pages` - The number of pages to allocate
    ///
    /// # Returns
    /// The memory map of the allocated pages, if successful.
    ///
    /// # Errors
    /// If the address is not page aligned, or if the pages cannot be allocated.
    ///
    pub fn allocate_stack_pages(
        &self,
        vaddr: usize,
        num_of_pages: usize,
    ) -> Result<VirtualMemoryMap, &'static str> {
        let permissions = VirtualMemoryRegion::Stack.default_permissions();
        let res = self.allocate_pages(vaddr, num_of_pages, permissions)?;
        self.stack_size
            .fetch_add(num_of_pages * PAGE_SIZE, Ordering::SeqCst);
        Ok(res)
    }

    /// Free stack pages for the task. And decrement the size of the task.
    ///
    /// # Arguments
    /// * `vaddr` - The virtual address to free pages (NOTE: The address must be page aligned)
    /// * `num_of_pages` - The number of pages to free
    ///
    pub fn free_stack_pages(&self, vaddr: usize, num_of_pages: usize) {
        self.free_pages(vaddr, num_of_pages);
        self.stack_size
            .fetch_sub(num_of_pages * PAGE_SIZE, Ordering::SeqCst);
    }

    /// Allocate data pages for the task. And increment the size of the task.
    ///
    /// # Arguments
    /// * `vaddr` - The virtual address to allocate pages (NOTE: The address must be page aligned)
    /// * `num_of_pages` - The number of pages to allocate
    ///
    /// # Returns
    /// The memory map of the allocated pages, if successful.
    ///
    /// # Errors
    /// If the address is not page aligned, or if the pages cannot be allocated.
    ///
    pub fn allocate_data_pages(
        &self,
        vaddr: usize,
        num_of_pages: usize,
    ) -> Result<VirtualMemoryMap, &'static str> {
        let permissions = VirtualMemoryRegion::Data.default_permissions();
        let res = self.allocate_pages(vaddr, num_of_pages, permissions)?;
        self.data_size
            .fetch_add(num_of_pages * PAGE_SIZE, Ordering::SeqCst);
        Ok(res)
    }

    /// Free data pages for the task. And decrement the size of the task.
    ///
    /// # Arguments
    /// * `vaddr` - The virtual address to free pages (NOTE: The address must be page aligned)
    /// * `num_of_pages` - The number of pages to free
    ///
    pub fn free_data_pages(&self, vaddr: usize, num_of_pages: usize) {
        self.free_pages(vaddr, num_of_pages);
        self.data_size
            .fetch_sub(num_of_pages * PAGE_SIZE, Ordering::SeqCst);
    }

    /// Allocate guard pages for the task.
    ///
    /// # Arguments
    /// * `vaddr` - The virtual address to allocate pages (NOTE: The address must be page aligned)
    /// * `num_of_pages` - The number of pages to allocate
    ///
    /// # Returns
    /// The memory map of the allocated pages, if successful.
    ///
    /// # Errors
    /// If the address is not page aligned, or if the pages cannot be allocated.
    ///
    /// # Note
    /// Gurad pages are not allocated in the physical memory space.
    /// This function only maps the pages to the virtual memory space.
    ///
    pub fn allocate_guard_pages(
        &self,
        vaddr: usize,
        num_of_pages: usize,
    ) -> Result<VirtualMemoryMap, &'static str> {
        let permissions = VirtualMemoryRegion::Guard.default_permissions();
        let mmap = VirtualMemoryMap {
            pmarea: crate::vm::vmem::PhysicalMemoryArea { start: 0, end: 0 },
            vmarea: MemoryArea {
                start: vaddr,
                end: vaddr + num_of_pages * PAGE_SIZE - 1,
            },
            vm_start: vaddr,
            mapping_origin: crate::vm::vmem::MappingOrigin::new(),
            maximum_permissions: usize::MAX,
            permissions,
            is_shared: VirtualMemoryRegion::Guard.is_shareable(), // Guard pages can be shared
            memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
            owner: None,
        };
        Ok(mmap)
    }

    // Set the entry point
    pub fn set_entry_point(&self, entry: usize) {
        self.vcpu.lock().set_pc(entry as u64);
    }

    /// Get the parent ID
    ///
    /// # Returns
    /// The parent task ID, or None if there is no parent
    pub fn get_parent_id(&self) -> Option<usize> {
        match self.parent_id.load(Ordering::SeqCst) {
            0 => None,
            id => Some(id),
        }
    }

    /// Clear the parent task relationship.
    ///
    /// # Returns
    ///
    /// This function does not return a value.
    pub fn clear_parent_id(&self) {
        self.parent_id.store(0, Ordering::SeqCst);
        self.parent_thread_group_id.store(0, Ordering::SeqCst);
    }

    /// Return the thread group which owns this task's parent relationship.
    ///
    /// # Returns
    ///
    /// The parent thread-group ID, or `None` when this task has no parent.
    pub(crate) fn get_parent_thread_group_id(&self) -> Option<usize> {
        match self.parent_thread_group_id.load(Ordering::SeqCst) {
            0 => None,
            id => Some(id),
        }
    }

    fn begin_exit(&self) {
        let first = {
            let _children = self.children.write();
            !self.exiting.swap(true, Ordering::AcqRel)
        };
        // A thread's CPU time stays with its process once the thread ends.
        if first
            && self.id != self.thread_group_id
            && let Some(leader) = get_task_by_id(self.thread_group_id)
        {
            let spent = self.cpu_time_snapshot_ns(crate::timer::get_time_ns());
            let mut usage = leader.usage.lock();
            usage.exited_threads_ns = usage.exited_threads_ns.saturating_add(spent);
        }
        self.cancel_software_timers();
        crate::sync::futex::remove_task_waiter(self.id, self.thread_group_id);
        #[cfg(feature = "abi-linux")]
        crate::abi::linux::generic::futex::remove_task_waiter(self.id);
        release_task_deadline(self);
    }

    fn try_adopt_child(&self, child: &Task, expected_parent_id: Option<usize>) -> bool {
        let mut children = self.children.write();
        if self.exiting.load(Ordering::Acquire) || child.get_parent_id() != expected_parent_id {
            return false;
        }

        if !children.contains(&child.id) {
            children.push(child.id);
        }
        child
            .parent_thread_group_id
            .store(self.thread_group_id, Ordering::SeqCst);
        child.parent_id.store(self.id, Ordering::SeqCst);
        true
    }

    /// Adopt a registered child or leave it parentless if no stable reaper exists.
    ///
    /// The preferred parent is checked under its child-list lock. If it has
    /// begun exit, init is tried under the same protocol instead.
    pub(crate) fn adopt_registered_child(&self, child: &Task) -> bool {
        if self.try_adopt_child(child, None) {
            return true;
        }

        if let Some(reaper) = child
            .lifecycle_scope()
            .and_then(|scope| scope.reaper_for(child))
            && reaper.id != self.id
            && reaper.try_adopt_child(child, None)
        {
            return true;
        }

        if self.id != INIT_TASK_ID
            && let Some(init) = get_task_by_id(INIT_TASK_ID)
        {
            return init.try_adopt_child(child, None);
        }

        false
    }

    /// Adopt a process child through this task's thread-group leader.
    ///
    /// A process may call `fork` from any of its threads, but process children
    /// belong to the process-wide wait set. Keeping those children on the
    /// thread-group leader makes them visible to the process reaper even when
    /// the worker thread which issued `fork` exits or never calls `waitpid`.
    pub(crate) fn adopt_registered_process_child(&self, child: &Task) -> bool {
        if self.thread_group_id != self.id {
            if let Some(leader) = get_task_by_id(self.thread_group_id)
                && leader.try_adopt_child(child, None)
            {
                return true;
            }

            // A process can outlive its original leader. Keep a fork made by
            // a surviving worker in that process's wait set instead of letting
            // the leader's generic fallback immediately reparent it to init.
            if self.try_adopt_child(child, None) {
                return true;
            }

            return self.adopt_registered_child(child);
        }

        self.adopt_registered_child(child)
    }

    fn orphan_reaper(&self) -> Option<Arc<Task>> {
        if self.thread_group_id != self.id
            && let Some(leader) = get_task_by_id(self.thread_group_id)
            && !matches!(
                leader.get_state(),
                TaskState::Zombie | TaskState::Terminated
            )
            && !leader.exiting.load(Ordering::Acquire)
        {
            return Some(leader);
        }

        if self.id != INIT_TASK_ID {
            get_task_by_id(INIT_TASK_ID)
        } else {
            None
        }
    }

    fn reparent_children(&self) {
        let child_ids = {
            let mut children = self.children.write();
            self.exiting.store(true, Ordering::Release);
            core::mem::take(&mut *children)
        };

        let reaper = self.orphan_reaper();

        for child_id in child_ids {
            let Some(child) = get_task_by_id(child_id) else {
                continue;
            };
            if child.get_parent_id() != Some(self.id) {
                continue;
            }

            let scoped_reaper = child
                .lifecycle_scope()
                .and_then(|scope| scope.reaper_for(&child));
            let leader = reaper
                .as_ref()
                .filter(|r| self.thread_group_id != self.id && r.id == self.thread_group_id)
                .cloned();
            let host_init = if self.id != INIT_TASK_ID {
                get_task_by_id(INIT_TASK_ID)
            } else {
                None
            };
            let mut new_parent_id = None;
            // A leader racing exit may reject adoption; still try the explicit
            // scope reaper before the legacy host fallback.
            for candidate in [leader, scoped_reaper, host_init].into_iter().flatten() {
                if candidate.try_adopt_child(&child, Some(self.id)) {
                    new_parent_id = Some(candidate.get_id());
                    break;
                }
            }

            if let Some(reaper_id) = new_parent_id {
                if child.get_state() == TaskState::Zombie {
                    finalize_zombie(child_id, Some(reaper_id));
                }
            } else if child.get_parent_id() == Some(self.id) {
                child.clear_parent_id();
                if child.get_state() == TaskState::Zombie {
                    child.set_state(TaskState::Terminated);
                    cleanup_zombie(child_id);
                }
            }
        }
    }

    /// Remove a child task
    ///
    /// # Arguments
    /// * `child_id` - The ID of the child task to remove
    ///
    /// # Returns
    /// true if the removal was successful, false if the child task was not found
    pub fn remove_child(&self, child_id: usize) -> bool {
        let mut children = self.children.write();
        if let Some(pos) = children.iter().position(|&id| id == child_id) {
            children.remove(pos);
            true
        } else {
            false
        }
    }

    /// Get the list of child tasks
    ///
    /// # Returns
    /// A vector of child task IDs
    pub fn get_children(&self) -> Vec<usize> {
        self.children.read().clone()
    }

    /// Set the exit status
    ///
    /// # Arguments
    /// * `status` - The exit status
    pub fn set_exit_status(&self, status: i32) {
        self.exit_status.store(status, Ordering::SeqCst);
    }

    /// Get the exit status
    ///
    /// # Returns
    /// The exit status, or None if not set
    pub fn get_exit_status(&self) -> Option<i32> {
        let status = self.exit_status.load(Ordering::SeqCst);
        if status == i32::MIN {
            None
        } else {
            Some(status)
        }
    }

    /// Select whether exit retains a collectible status or terminates directly.
    ///
    /// The default is [`ExitStatusPolicy::Retain`]. ABI clone paths which create
    /// non-waitable threads must select discard before publishing the child.
    pub(crate) fn set_exit_status_policy(&self, policy: ExitStatusPolicy) {
        self.exit_status_policy
            .store(policy as u8, Ordering::SeqCst);
    }

    /// Return the exit-status retention policy for this task.
    pub(crate) fn exit_status_policy(&self) -> ExitStatusPolicy {
        ExitStatusPolicy::from_u8(self.exit_status_policy.load(Ordering::SeqCst))
    }

    /// Record the cause before publishing an exit or deferred exit request.
    /// Native wait keeps the historical shell-style status; Linux wait can
    /// distinguish exit(137) from SIGKILL without guessing from that value.
    pub(crate) fn mark_signal_termination(&self, signal: u8) {
        self.termination_signal
            .store(usize::from(signal), Ordering::SeqCst);
    }

    pub(crate) fn termination_signal(&self) -> Option<u8> {
        let signal = self.termination_signal.load(Ordering::SeqCst);
        (signal != 0).then_some(signal as u8)
    }

    /// How this task ended, from its exit status and the signal, if any,
    /// that ended it. Each ABI encodes this for its waiters.
    pub(crate) fn exit_outcome(&self, status: i32) -> WaitOutcome {
        WaitOutcome::ended(status, self.termination_signal())
    }

    /// Request exit after the current ABI mutable borrow has been released.
    ///
    /// # Arguments
    ///
    /// * `status` - Exit status to report for this task.
    ///
    /// # Returns
    ///
    /// This method does not return a value. The syscall dispatcher consumes the
    /// request after the ABI syscall handler returns.
    pub(crate) fn request_deferred_exit(&self, status: i32) {
        *self.deferred_exit_request.lock() = Some(DeferredExitRequest::Exit { status });
    }

    /// Request thread exit with user stack and TLS mapping cleanup after the ABI borrow.
    ///
    /// # Arguments
    ///
    /// * `status` - Exit status to report for this thread.
    /// * `stack_mapping_base` - Base address of the thread stack mapping.
    /// * `stack_mapping_len` - Length of the thread stack mapping in bytes.
    /// * `tls_mapping_base` - Base address of the thread TLS mapping.
    /// * `tls_mapping_len` - Length of the thread TLS mapping in bytes.
    ///
    /// # Returns
    ///
    /// This method does not return a value. The syscall dispatcher releases the
    /// active ABI borrow before performing the requested cleanup and exit.
    pub(crate) fn request_deferred_thread_exit_cleanup(
        &self,
        status: i32,
        stack_mapping_base: usize,
        stack_mapping_len: usize,
        tls_mapping_base: usize,
        tls_mapping_len: usize,
    ) {
        *self.deferred_exit_request.lock() = Some(DeferredExitRequest::ThreadExitCleanup {
            status,
            stack_mapping_base,
            stack_mapping_len,
            tls_mapping_base,
            tls_mapping_len,
        });
    }

    /// Request thread-group exit after the current ABI mutable borrow is released.
    ///
    /// # Arguments
    ///
    /// * `status` - Exit status to apply to the thread group.
    ///
    /// # Returns
    ///
    /// This method does not return a value. The syscall dispatcher consumes the
    /// request after the ABI syscall handler returns.
    pub(crate) fn request_deferred_exit_group(&self, status: i32) {
        *self.deferred_exit_request.lock() = Some(DeferredExitRequest::ExitGroup { status });
    }

    /// Commit a remote fatal signal only before exit cleanup has started.
    /// Serialize with begin_exit so a delayed kill cannot overwrite the cause
    /// of death while file/VM cleanup runs, before Zombie is published.
    pub(crate) fn request_fatal_signal_exit_group(&self, signal: u8, status: i32) -> bool {
        let _children = self.children.write();
        if self.exiting.load(Ordering::Acquire)
            || matches!(self.get_state(), TaskState::Zombie | TaskState::Terminated)
        {
            return false;
        }
        self.mark_signal_termination(signal);
        self.request_deferred_exit_group(status);
        true
    }

    /// Record the Linux clear-child-tid address for one exit cleanup.
    ///
    /// # Arguments
    ///
    /// * `ptr` - The optional user address to clear and wake during exit.
    pub(crate) fn set_linux_clear_child_tid(&self, ptr: Option<usize>) {
        *self.clear_child_tid.lock() = ptr;
    }

    fn take_linux_clear_child_tid(&self) -> Option<usize> {
        self.clear_child_tid.lock().take()
    }

    /// Perform Linux clear-child-tid cleanup without touching task-local ABI state.
    ///
    /// The address is consumed before access, so both a current-task ABI hook
    /// and a remote exit-group path can invoke this safely without double wakeups.
    pub(crate) fn clear_linux_child_tid_on_exit(&self) {
        let Some(ptr) = self.take_linux_clear_child_tid() else {
            return;
        };
        let cleared = 0i32.to_ne_bytes();
        if crate::library::std::usercopy::copy_to_user(self, ptr, &cleared).is_err() {
            return;
        }
        #[cfg(feature = "abi-linux")]
        let _ = crate::abi::linux::generic::futex::wake_task_address(self, ptr, 1);
    }

    fn take_deferred_exit_request(&self) -> Option<DeferredExitRequest> {
        self.deferred_exit_request.lock().take()
    }

    /// Perform one deferred ABI exit request after its ABI mutable borrow has ended.
    ///
    /// # Returns
    ///
    /// This method does not return a value. It does nothing when no deferred exit
    /// request is pending.
    pub(crate) fn process_deferred_exit_request(&self) {
        let Some(request) = self.take_deferred_exit_request() else {
            return;
        };

        match request {
            DeferredExitRequest::Exit { status } => self.exit(status),
            DeferredExitRequest::ThreadExitCleanup {
                status,
                stack_mapping_base,
                stack_mapping_len,
                tls_mapping_base,
                tls_mapping_len,
            } => self.exit_with_thread_cleanup(
                status,
                stack_mapping_base,
                stack_mapping_len,
                tls_mapping_base,
                tls_mapping_len,
            ),
            DeferredExitRequest::ExitGroup { status } => self.exit_group(status),
        }
    }

    /// Resolve the ABI to use for the given address
    ///
    /// This method calls a closure with the ABI module that should be used
    /// for a system call issued from the given address. It searches the ABI zones map
    /// and returns the appropriate ABI, falling back to the default ABI if no zone matches.
    ///
    /// # Arguments
    /// * `addr` - The program counter address where the system call was issued
    /// * `f` - Closure to call with the ABI module
    ///
    /// # Returns
    /// The result of the closure
    pub fn with_resolve_abi_mut<R, F>(&self, addr: usize, f: F) -> R
    where
        F: FnOnce(&mut (dyn AbiModule + Send + Sync)) -> R,
    {
        // Search for the zone containing addr using efficient BTreeMap range query
        // SAFETY: This is the currently executing task on this hart
        let abi_zones = unsafe { self.abi_zones.get_mut() };
        if let Some((_start, zone)) = abi_zones.range_mut(..=addr).next_back() {
            if zone.range.contains(&addr) {
                return f(zone.abi.as_mut());
            }
        }
        // No zone found, use default ABI
        // SAFETY: This is the currently executing task on this hart
        let abi = unsafe { self.default_abi.get_mut() };
        f(abi.as_deref_mut().expect("default_abi not set"))
    }

    /// Execute a closure with the default ABI
    ///
    /// # Arguments
    /// * `f` - Closure to call with the default ABI
    ///
    /// # Returns
    /// The result of the closure
    pub fn with_default_abi<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&(dyn AbiModule + Send + Sync)) -> R,
    {
        // SAFETY: This is the currently executing task on this hart
        let abi = unsafe { self.default_abi.get() };
        f(abi.as_deref().expect("default_abi not set"))
    }

    /// Run a closure with mutable access to the default ABI and a reference to the task
    ///
    /// Since `default_abi` is task-local (no lock), we can safely provide both
    /// `&mut AbiModule` and `&Task` without any take/restore dance.
    pub fn with_default_abi_mut<R, F>(&self, f: F) -> R
    where
        F: FnOnce(&mut (dyn AbiModule + Send + Sync), &Task) -> R,
    {
        // SAFETY: This is the currently executing task on this hart
        let abi = unsafe { self.default_abi.get_mut() };
        let abi_ref = abi.as_deref_mut().expect("default_abi not set");
        f(abi_ref, self)
    }

    /// Get the file descriptor table
    ///
    /// # Returns
    /// A reference to the file descriptor table
    ///
    /// Clone this task, creating a near-identical copy
    ///
    /// # Arguments
    ///
    /// # Returns
    /// The cloned task
    ///
    /// # Errors
    /// If the task cannot be cloned, an error is returned.
    ///
    pub fn clone_task(&self, flags: CloneFlags) -> Result<Task, &'static str> {
        self.clone_task_with_vm_snapshot_hook(flags, || {})
    }

    /// Share `parent`'s address space (CLONE_VM): the VM manager and everything
    /// that describes its contents.
    fn share_address_space(&mut self, parent: &Task) {
        self.vm_manager = parent.vm_manager.clone();
        self.page_allocations = parent.page_allocations.clone();
        self.task_pages = parent.task_pages.clone();
        self.brk = parent.brk.clone();
        self.data_size = parent.data_size.clone();
        self.brk_transaction = parent.brk_transaction.clone();
    }

    fn clone_task_with_vm_snapshot_hook(
        &self,
        flags: CloneFlags,
        after_snapshot: impl FnOnce(),
    ) -> Result<Task, &'static str> {
        crate::breadcrumb::drop(
            crate::breadcrumb::CLONE_ENTER,
            self.registered_id().unwrap_or(0) as u64,
            flags.get_raw() as u64,
        );
        // Create a new task in the same namespace as the parent
        let mut child = Task::new_with_namespace(
            self.name.read().clone(),
            self.priority.load(Ordering::SeqCst),
            self.task_type,
            self.namespace.read().clone(),
        );
        // Clone policy is deliberately fresh: native processes and native
        // joinable threads retain status. Linux clone paths override only
        // CLONE_THREAD children before publishing them.
        child.set_exit_status_policy(ExitStatusPolicy::Retain);

        // First, set up the virtual memory manager with the same ASID allocation
        match self.task_type {
            #[cfg(feature = "unikernel")]
            TaskType::Kernel if self.uses_direct_kernel_buffers() => {
                // The linked application has one address space: the kernel's.
                if !flags.is_set(CloneFlagsDef::Vm) {
                    return Err("A linked application cannot be copied");
                }
                child.share_address_space(self);
                child.enable_direct_kernel_buffers();
            }
            TaskType::Kernel => {
                // For kernel tasks, we need to call init to set up the kernel VM
                child.init();
            }
            TaskType::User => {
                if !flags.is_set(CloneFlagsDef::Vm) {
                    // For user tasks, manually set up VM without calling init()
                    // to avoid creating new stack that would overwrite parent's stack content
                    let asid = alloc_virtual_address_space();
                    child.vm_manager.set_asid(asid);
                    child.vm_manager.inherit_layout(&self.vm_manager);
                } else {
                    child.share_address_space(self);
                }
            }
        }

        if !flags.is_set(CloneFlagsDef::Vm) {
            // Copy or share memory maps from parent to child without cloning lists
            let memmaps = self.vm_manager.fork_snapshot(&child.vm_manager)?;
            after_snapshot();
            for mmap in memmaps {
                if mmap
                    .owner
                    .as_ref()
                    .is_some_and(|owner| !owner.inherit_on_fork())
                {
                    continue;
                }
                let num_pages =
                    (mmap.vmarea.end - mmap.vmarea.start + 1 + PAGE_SIZE - 1) / PAGE_SIZE;
                if num_pages == 0 {
                    continue;
                }

                let vaddr = mmap.vmarea.start;
                if mmap.is_shared {
                    // Shared memory regions: just reference the same physical pages
                    let shared_mmap = VirtualMemoryMap {
                        pmarea: mmap.pmarea,
                        vmarea: mmap.vmarea,
                        vm_start: mmap.vm_start,
                        mapping_origin: mmap.mapping_origin,
                        maximum_permissions: mmap.maximum_permissions,
                        permissions: mmap.permissions,
                        is_shared: true,
                        memory_attribute: mmap.memory_attribute,
                        owner: mmap.owner.clone(),
                    };
                    child
                        .vm_manager
                        .add_memory_map(shared_mmap.clone())
                        .map_err(|_| "Failed to add shared memory map to child task")?;
                    if let Some(owner) = &shared_mmap.owner {
                        owner.on_mapping_inherited(
                            shared_mmap.vmarea.start,
                            shared_mmap.pmarea.start,
                            shared_mmap.vmarea.size(),
                            shared_mmap.vm_start,
                        );
                    }

                    // Architecture trampoline mappings end at the native high-VA
                    // anchor and can span more than one page.
                    if mmap.vmarea.end == crate::environment::TRAMPOLINE_VA_END {
                        if let Some(mut root_pagetable) = child.vm_manager.get_root_page_table() {
                            root_pagetable
                                .map_memory_area(shared_mmap, true, true)
                                .map_err(|_| "Failed to map trampoline page")?;
                        }
                    }
                } else if let Some(owner) = &mmap.owner {
                    if let Some(cloned_owner) = owner.fork_clone() {
                        let new_mmap = VirtualMemoryMap {
                            pmarea: crate::vm::vmem::PhysicalMemoryArea { start: 0, end: 0 },
                            vmarea: mmap.vmarea,
                            vm_start: mmap.vm_start,
                            mapping_origin: mmap.mapping_origin,
                            maximum_permissions: mmap.maximum_permissions,
                            permissions: mmap.permissions,
                            is_shared: false,
                            memory_attribute: mmap.memory_attribute,
                            owner: Some(cloned_owner),
                        };
                        child
                            .vm_manager
                            .add_memory_map(new_mmap)
                            .map_err(|_| "Failed to add owner-based map to child task")?;
                    } else {
                        if mmap.pmarea.start == 0 {
                            // Lazy: clone Arc, child COWs independently on fault
                            let new_mmap = VirtualMemoryMap {
                                pmarea: crate::vm::vmem::PhysicalMemoryArea { start: 0, end: 0 },
                                vmarea: mmap.vmarea,
                                vm_start: mmap.vm_start,
                                mapping_origin: mmap.mapping_origin,
                                maximum_permissions: mmap.maximum_permissions,
                                permissions: mmap.permissions,
                                is_shared: false,
                                memory_attribute: mmap.memory_attribute,
                                owner: Some(Arc::clone(owner)),
                            };
                            child
                                .vm_manager
                                .add_memory_map(new_mmap)
                                .map_err(|_| "Failed to add owner-based map to child task")?;
                        } else {
                            // Eager: copy physical pages
                            let permissions = mmap.permissions;
                            let page_alloc = ContiguousPages::new_for_user_range(num_pages, vaddr)
                                .ok_or("Failed to allocate pages for clone")?;
                            let size = num_pages * PAGE_SIZE;
                            let paddr = virt_to_phys(page_alloc.as_ptr() as usize);
                            let new_mmap = VirtualMemoryMap {
                                pmarea: crate::vm::vmem::PhysicalMemoryArea {
                                    start: paddr,
                                    end: paddr + (size - 1) as u64,
                                },
                                vmarea: MemoryArea {
                                    start: vaddr,
                                    end: vaddr + (size - 1),
                                },
                                vm_start: mmap.vm_start,
                                mapping_origin: mmap.mapping_origin,
                                maximum_permissions: mmap.maximum_permissions,
                                permissions,
                                is_shared: false,
                                memory_attribute: mmap.memory_attribute,
                                owner: None,
                            };
                            // SAFETY: src/dst are valid page-aligned ranges of `size` bytes.
                            unsafe {
                                let src_start = phys_to_virt(mmap.pmarea.start);
                                let dst_start = phys_to_virt(paddr);
                                core::ptr::copy_nonoverlapping(
                                    src_start as *const u8,
                                    dst_start as *mut u8,
                                    size,
                                );
                            }
                            child.page_allocations.write().push(page_alloc);
                            child
                                .vm_manager
                                .add_memory_map(new_mmap)
                                .map_err(|_| "Failed to add memory map to child task")?;
                        }
                    }
                } else if mmap.pmarea.start != 0 {
                    // Private memory regions: allocate new pages and copy contents
                    let permissions = mmap.permissions;
                    let page_alloc = ContiguousPages::new_for_user_range(num_pages, vaddr)
                        .ok_or("Failed to allocate pages for clone")?;
                    let size = num_pages * PAGE_SIZE;
                    let paddr = virt_to_phys(page_alloc.as_ptr() as usize);
                    let new_mmap = VirtualMemoryMap {
                        pmarea: crate::vm::vmem::PhysicalMemoryArea {
                            start: paddr,
                            end: paddr + (size - 1) as u64,
                        },
                        vmarea: MemoryArea {
                            start: vaddr,
                            end: vaddr + (size - 1),
                        },
                        vm_start: mmap.vm_start,
                        mapping_origin: mmap.mapping_origin,
                        maximum_permissions: mmap.maximum_permissions,
                        permissions,
                        is_shared: false,
                        memory_attribute: mmap.memory_attribute,
                        owner: None,
                    };

                    // Copy original contents
                    unsafe {
                        let src_start = phys_to_virt(mmap.pmarea.start);
                        let dst_start = phys_to_virt(paddr);
                        core::ptr::copy_nonoverlapping(
                            src_start as *const u8,
                            dst_start as *mut u8,
                            size,
                        );
                    }

                    child.page_allocations.write().push(page_alloc);

                    child
                        .vm_manager
                        .add_memory_map(new_mmap)
                        .map_err(|_| "Failed to add memory map to child task")?;
                } else {
                    let new_mmap = VirtualMemoryMap {
                        pmarea: mmap.pmarea,
                        vmarea: mmap.vmarea,
                        vm_start: mmap.vm_start,
                        mapping_origin: mmap.mapping_origin,
                        maximum_permissions: mmap.maximum_permissions,
                        permissions: mmap.permissions,
                        is_shared: false,
                        memory_attribute: mmap.memory_attribute,
                        owner: None,
                    };
                    child
                        .vm_manager
                        .add_memory_map(new_mmap)
                        .map_err(|_| "Failed to add unbacked memory map to child task")?;
                }
            }
        }

        // The parent's live FP/SIMD registers can be newer than its saved
        // context, which a context switch alone writes back: save them first,
        // or the child starts with the values of the last switch. Only the
        // task this CPU is running owns its registers.
        #[cfg(not(feature = "hosted"))]
        {
            let cpu_id = crate::arch::get_cpu().get_cpuid();
            if crate::sched::scheduler::current_task_id(cpu_id) == Some(self.id) {
                crate::arch::task_context::save_kernel_context(cpu_id, self.get_id(), self);
            }
        }

        // Copy register states (architecture-specific VCPU state)
        self.vcpu.lock().clone_to(&mut child.vcpu.lock());

        // Clone the default ABI and ABI zones
        // SAFETY: Child task is not yet visible to scheduler, parent is currently executing
        unsafe {
            let default_abi = self.default_abi.get().as_ref().map(|abi| abi.clone_boxed());
            assert!(
                default_abi.is_some() || self.is_linked_application(),
                "default_abi not set"
            );
            *child.default_abi.get_mut() = default_abi;
            // Clone ABI zones (each zone contains a boxed ABI that needs to be cloned)
            for (start, zone) in self.abi_zones.get().iter() {
                let new_zone = AbiZone {
                    range: zone.range.clone(),
                    abi: zone.abi.clone_boxed(),
                };
                child.abi_zones.get_mut().insert(*start, new_zone);
            }
            // Notify child's default ABI instance that cloning has completed
            // Child is not yet in the scheduler, so direct access is safe.
            if let Some(abi_boxed) = child.default_abi.get_mut().as_mut() {
                let _ = abi_boxed.on_task_cloned(self, &child, flags);
            }
        }

        // Copy state such as data size
        child
            .stack_size
            .store(self.stack_size.load(Ordering::SeqCst), Ordering::SeqCst);
        child
            .data_size
            .store(self.data_size.load(Ordering::SeqCst), Ordering::SeqCst);
        #[cfg(all(feature = "hosted", target_os = "ios"))]
        let text_size = child
            .vm_manager
            .hosted_image()
            .signed_text_size()
            .unwrap_or_else(|| self.text_size.load(Ordering::SeqCst));
        #[cfg(not(all(feature = "hosted", target_os = "ios")))]
        let text_size = self.text_size.load(Ordering::SeqCst);
        child.text_size.store(text_size, Ordering::SeqCst);
        child.max_stack_size = self.max_stack_size;
        child.max_data_size = self.max_data_size;
        child.max_text_size = self.max_text_size;
        *child.executable_path.write() = self.executable_path.read().clone();
        // A fork-style child owns a fresh VMM resource set initialized to the
        // parent's current break. CLONE_VM already shared the complete set
        // above, including backing-page ownership and the brk transaction lock.
        if !flags.is_set(CloneFlagsDef::Vm) {
            let parent_brk = self.brk.load(Ordering::SeqCst);
            child.brk.store(parent_brk, Ordering::SeqCst);
            child
                .vm_manager
                .inherit_process_entry_stack(&self.vm_manager);
        }

        // POSIX job-control identity.  A fork/clone inherits SID, PGID, and
        // controlling TTY.  Session leadership itself is not inherited because
        // the child will receive a distinct task ID when it is registered.
        child
            .session_id
            .store(self.get_session_id(), Ordering::SeqCst);
        child.set_process_group_id(self.get_process_group_id());
        *child.controlling_tty.write() = self.controlling_tty.read().clone();
        child.is_session_leader.store(false, Ordering::SeqCst);

        // Copy scheduling and event handling state. Temporary RPC donations
        // never become a child's configured policy.
        child.fixed_priority.configure(self.fixed_priority.base());
        child.set_time_slice_duration_ns(self.time_slice_duration_ns());
        // Fair-scheduler state: nice/weight are inherited, but vruntime and
        // deadline must start fresh. The child will be `place`-d against the
        // destination CPU's avg_vruntime when it is first enqueued.
        let nice = self.sched_nice.load(Ordering::SeqCst);
        child.sched_nice.store(nice, Ordering::SeqCst);
        child
            .sched_weight
            .store(nice_to_weight(nice), Ordering::SeqCst);
        child.set_core_preference(self.core_preference());
        child.set_scheduler_affinity_config(
            self.scheduler_affinity_kind(),
            self.requested_cpu_affinity_mask(),
        );
        child
            .sched_util_min
            .store(self.sched_util_min(), Ordering::SeqCst);
        // Note: software_timers and event_queue are NOT copied
        // as they are task-specific runtime state that should start fresh

        // Set the same entry point
        child.entry = self.entry;

        if flags.is_set(CloneFlagsDef::Files) {
            // Share the handle table (CLONE_FILES behavior)
            // clone() creates a shallow copy that shares the same underlying data
            child.handle_table = self.handle_table.clone();
        } else {
            // Create an independent copy of the handle table (fork-like behavior)
            child.handle_table = self.handle_table.deep_clone();
        }

        if flags.is_set(CloneFlagsDef::Fs) {
            if let Some(vfs) = self.vfs.read().clone() {
                *child.vfs.write() = Some(vfs);
            } else {
                *child.vfs.write() = None;
            }
        } else if let Some(vfs) = self.vfs.read().clone() {
            *child.vfs.write() = Some(VfsManager::clone_with_shared_mount_namespace(&vfs));
        }
        *child.execution_environment.write() = self.execution_environment.read().clone();
        #[cfg(feature = "network")]
        {
            *child.network.write() = self.network.read().clone();
        }
        *child.mount_namespace.write() = self.mount_namespace.read().clone();
        *child.process_scope.write() = self.process_scope.read().clone();
        child.resource_membership = if flags.is_set(CloneFlagsDef::Thread) {
            self.resource_membership
                .thread_with_affinity(child.requested_cpu_affinity_mask())?
        } else {
            self.resource_membership
                .fork_with_affinity(child.requested_cpu_affinity_mask())?
        };
        *child.creation_label.write() = self.creation_label.read().clone();
        *child.socket_creation_label.write() = self.socket_creation_label.read().clone();
        *child.security_subject.write() = self.security_subject.read().clone();
        *child.pending_exec_transition.write() = self.pending_exec_transition.read().clone();
        *child.credentials.write() = self.credentials.read().clone();
        if flags.is_set(CloneFlagsDef::Thread) {
            child.reclaim_preference = self.reclaim_preference.clone();
        } else {
            *child.reclaim_preference.write() = *self.reclaim_preference.read();
        }
        *child.execution_restrictions.write() = self.execution_restrictions.read().clone();

        // Ensure the cloned task has its own high-VA kernel stack window.
        // Task::new() already allocates a per-task kernel stack (KernelContext), but clone paths
        // intentionally avoid Task::init() (especially for user tasks). That means the trampoline-
        // managed kstack window mapping must be set up here.
        if child.get_kernel_stack_window_base().is_none() {
            crate::vm::setup_trampoline_for_task_kstack_window(&mut child)?;
        }
        crate::breadcrumb::drop(crate::breadcrumb::CLONE_KSTACK_DONE, 0, 0);
        // Cloned task starts as Ready regardless of parent's current state
        child.state.store(TaskState::Ready, Ordering::SeqCst);

        // NOTE: Parent-child relationship is established after registration,
        // once the child has a valid ID. Callers must use the appropriate
        // registered-child adoption helper before enqueueing it.

        // Set TGID: if CLONE_THREAD, share parent's TGID (join thread group)
        // Otherwise, child becomes a new thread group leader (TGID will be set to its own ID)
        // This matches Linux CLONE_THREAD semantics
        if flags.is_set(CloneFlagsDef::Thread) {
            // Thread: share parent's thread group ID
            child.thread_group_id = self.thread_group_id;
            child.group_exit = self.group_exit.clone();
        } else {
            child.thread_group_id = 0;
        }

        crate::breadcrumb::drop(crate::breadcrumb::CLONE_RETURN, 0, 0);
        Ok(child)
    }

    /// Exit the task
    ///
    /// # Arguments
    /// * `status` - The exit status
    ///
    pub fn exit(&self, status: i32) {
        self.exit_with_cleanup(status, |_| {});
    }

    pub(crate) fn unmap_thread_cleanup_range(&self, vaddr: usize, length: usize) {
        if length == 0 || vaddr % PAGE_SIZE != 0 {
            return;
        }

        let removed_maps = self.vm_manager.remove_memory_map_range(vaddr, length);
        for removed_map in &removed_maps {
            if let Some(owner) = &removed_map.owner {
                owner.on_unmapped(removed_map.vmarea.start, removed_map.vmarea.size());
            }
        }
        reclaim_private_removed_mappings(self, &removed_maps);
    }

    fn exit_with_thread_cleanup(
        &self,
        status: i32,
        stack_mapping_base: usize,
        stack_mapping_len: usize,
        tls_mapping_base: usize,
        tls_mapping_len: usize,
    ) {
        self.exit_with_cleanup(status, |task| {
            task.unmap_thread_cleanup_range(stack_mapping_base, stack_mapping_len);
            task.unmap_thread_cleanup_range(tls_mapping_base, tls_mapping_len);
        });
    }

    /// Release mappings after exit. The caller must be the sole exiting VM
    /// owner, or the task reaper after every shared-VM task has stopped running.
    pub(crate) fn release_all_memory_maps_for_exit(&self) {
        let map_count = self.vm_manager.memmap_len();
        self.trace_fork_exit_phase("exit-vm-begin", map_count);
        crate::breadcrumb::drop(
            crate::breadcrumb::EXIT_VM_BEGIN,
            self.id as u64,
            map_count as u64,
        );
        let removed_maps: Vec<_> = self.vm_manager.remove_all_memory_maps().collect();
        self.trace_fork_exit_phase("exit-vm-unmapped", removed_maps.len());
        crate::breadcrumb::drop(
            crate::breadcrumb::EXIT_VM_UNMAPPED,
            self.id as u64,
            removed_maps.len() as u64,
        );
        for removed_map in &removed_maps {
            if let Some(owner) = &removed_map.owner {
                owner.on_unmapped(removed_map.vmarea.start, removed_map.vmarea.size());
            }
        }
        reclaim_private_removed_mappings(self, &removed_maps);
        crate::breadcrumb::drop(crate::breadcrumb::EXIT_VM_DONE, self.id as u64, 0);
        self.trace_fork_exit_phase("exit-vm-done", removed_maps.len());
    }

    fn release_process_memory_maps_if_sole_owner(&self) {
        if self.vm_manager.is_sole_owner() {
            self.release_all_memory_maps_for_exit();
        }
    }

    fn trace_fork_exit_phase(&self, phase: &'static str, detail: usize) {
        if crate::sched::scheduler::DEBUG_FORK_TRACE_LOGGING
            && crate::sched::scheduler::is_fork_trace_task(self.id)
        {
            crate::println!(
                "[fork-trace] child_task_id={} {} cpu={} detail={}",
                self.id,
                phase,
                get_cpu().get_cpuid(),
                detail,
            );
        }
    }

    pub(crate) fn exit_with_cleanup<F>(&self, status: i32, cleanup: F)
    where
        F: FnOnce(&Task),
    {
        crate::breadcrumb::drop(
            crate::breadcrumb::EXIT_ENTER,
            self.id as u64,
            status as u32 as u64,
        );
        self.trace_fork_exit_phase("exit-enter", status as u32 as usize);
        self.begin_exit();
        // Close all open handles only if this task is the sole owner of the
        // handle table.  When CLONE_FILES is used (thread::spawn), multiple
        // tasks share the same Arc<HandleTableInner>.  Closing all handles
        // here would destroy handles that sibling/parent threads still need.
        if self.handle_table.is_sole_owner() {
            self.handle_table.close_all();
        }
        crate::breadcrumb::drop(crate::breadcrumb::EXIT_HANDLES_DONE, self.id as u64, 0);
        self.trace_fork_exit_phase("exit-handles-done", 0);
        self.clear_stopped();
        // Let current ABI perform exit-time cleanup (Linux: clear_child_tid, robust list, etc.)
        // Use take/restore to avoid aliasing &mut self and &mut field
        // A linked application has no trap ABI. Its thread exit does this.
        if !self.is_linked_application() {
            self.with_default_abi_mut(|abi, task| abi.on_task_exit(task));
        }
        crate::breadcrumb::drop(crate::breadcrumb::EXIT_ABI_DONE, self.id as u64, 0);
        self.trace_fork_exit_phase("exit-abi-done", 0);
        self.release_process_memory_maps_if_sole_owner();
        cleanup(self);
        self.reparent_children();
        crate::breadcrumb::drop(crate::breadcrumb::EXIT_REPARENT_DONE, self.id as u64, 0);
        self.trace_fork_exit_phase("exit-reparent-done", 0);

        let retain_status = self.exit_status_policy() == ExitStatusPolicy::Retain;
        match self.get_parent_id() {
            Some(parent_id) if retain_status && get_task_by_id(parent_id).is_some() => {
                self.set_exit_status(status);
                self.set_state(TaskState::Zombie);
                crate::breadcrumb::drop(crate::breadcrumb::EXIT_STATE_DONE, self.id as u64, 5);
                self.trace_fork_exit_phase("exit-state", 5);
            }
            _ => {
                // No owner can collect this status. The task leaves the pool
                // immediately through the normal cleanup and reaper path.
                self.set_state(TaskState::Terminated);
                crate::breadcrumb::drop(crate::breadcrumb::EXIT_STATE_DONE, self.id as u64, 6);
                self.trace_fork_exit_phase("exit-state", 6);
            }
        }

        // Task cleanup completed - ABI module handles event cleanup

        if !mytask().is_some_and(|task| task.get_id() == self.id) {
            // A non-current task can publish either Zombie or Terminated when
            // its parent disappears during exit. Complete both states through
            // the scheduler's running-CPU ownership protocol.
            complete_non_current_task_exit(self.id);
            return;
        }

        // The scheduler will handle saving the current task state internally
        if let Some(current_task) = mytask() {
            crate::breadcrumb::drop(crate::breadcrumb::EXIT_SCHEDULE, self.id as u64, 0);
            self.trace_fork_exit_phase("exit-schedule", 0);
            schedule(current_task.get_trapframe());
        }
    }

    fn exit_non_current_thread_group_member(&self, status: i32, waitable: bool) {
        self.begin_exit();
        self.handle_table.close_all();
        self.clear_stopped();
        self.clear_linux_child_tid_on_exit();
        self.reparent_children();
        if self.exit_status_policy() == ExitStatusPolicy::Retain {
            self.set_exit_status(status);
        }

        let has_parent = self
            .get_parent_id()
            .is_some_and(|parent_id| get_task_by_id(parent_id).is_some());
        let state =
            if waitable && self.exit_status_policy() == ExitStatusPolicy::Retain && has_parent {
                TaskState::Zombie
            } else {
                TaskState::Terminated
            };
        self.set_state(state);
        complete_non_current_task_exit(self.id);
    }

    /// Suspend a sibling at a user-return boundary until the group exit owner
    /// retires it. A remote CPU may already have published its terminal state.
    pub(crate) fn park_for_group_exit(&self, trapframe: &mut Trapframe) -> ! {
        self.group_exit.park(self.id);
        loop {
            let _ = self.state.compare_exchange(
                TaskState::Running,
                TaskState::Blocked(BlockedType::Uninterruptible),
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
            schedule(trapframe);
        }
    }

    /// Exit all tasks in the thread group
    ///
    /// This terminates all tasks with the same TGID (thread group).
    /// This is similar to Linux's exit_group system call.
    ///
    /// # Arguments
    /// * `status` - The exit status for all tasks in the group
    ///
    /// # Behavior
    /// - Terminates all tasks with the same thread group ID
    /// - The calling task is set to Zombie/Terminated
    /// - Other tasks in the group are forcefully terminated
    pub fn exit_group(&self, status: i32) {
        if !self.group_exit.start() {
            // A sibling can fault while the winning caller closes shared
            // handles. Wait for that caller to retire this thread without
            // publishing a second process exit.
            if let Some(current) = mytask().filter(|task| task.get_id() == self.id) {
                self.park_for_group_exit(current.get_trapframe());
            }
            return;
        }
        // A sibling can be asleep with a kernel or driver guard on its stack.
        // Let it retire the transaction before
        // closing shared handles or discarding that stack.
        self.group_exit.wait_for_transactions();
        self.begin_exit();
        let thread_group_id = self.thread_group_id;
        let my_id = self.id;
        let leader_id = thread_group_id;
        let is_current = mytask().is_some_and(|task| task.get_id() == my_id);

        if is_current {
            self.with_default_abi_mut(|abi, task| abi.on_process_exit(task));
            self.group_exit.retire_others(self);
        }

        // The process is exiting, so shared file tables must be closed even
        // while sibling Task objects still hold HandleTable Arc references.
        self.handle_table.close_all();

        let all_task_ids = get_task_pool().task_ids_snapshot();
        let mut leader_finalized = false;

        // Terminate all tasks with the same thread group ID (except self).
        // The thread-group leader is the process wait target, so keep it as
        // the observable zombie even when another thread initiates exit_group.
        for task_id in all_task_ids {
            if task_id == my_id {
                continue;
            }

            if let Some(task) = get_task_by_id(task_id) {
                if task.get_thread_group_id() == thread_group_id {
                    if let Some(signal) = self.termination_signal() {
                        task.mark_signal_termination(signal);
                    }
                    if task_id == leader_id {
                        leader_finalized = true;
                        task.exit_non_current_thread_group_member(status, true);
                        continue;
                    }

                    if LOG_EXIT_GROUP_SIBLINGS {
                        crate::println!(
                            "[exit_group] Task {} terminating sibling task {} (thread_group_id={})",
                            my_id,
                            task_id,
                            thread_group_id
                        );
                    }
                    task.exit_non_current_thread_group_member(status, false);
                }
            }
        }

        if my_id == leader_id {
            if is_current {
                // Sibling threads can still be executing on remote CPUs after
                // complete_non_current_task_exit() requests their reschedule.
                // Keep their shared address space mapped until the final VMM
                // owner exits instead of invalidating code beneath them.
                self.exit_with_cleanup(status, |_| {});
            } else {
                self.exit_non_current_thread_group_member(status, true);
            }
            return;
        }

        if !leader_finalized
            && let Some(leader) = get_task_by_id(leader_id)
            && leader.get_thread_group_id() == thread_group_id
            && !matches!(
                leader.get_state(),
                TaskState::Zombie | TaskState::Terminated
            )
        {
            if let Some(signal) = self.termination_signal() {
                leader.mark_signal_termination(signal);
            }
            leader.exit_non_current_thread_group_member(status, true);
        }

        if !is_current {
            self.exit_non_current_thread_group_member(status, false);
            return;
        }

        self.clear_stopped();
        self.with_default_abi_mut(|abi, task| abi.on_task_exit(task));
        self.release_process_memory_maps_if_sole_owner();
        self.reparent_children();
        self.set_exit_status(status);
        self.set_state(TaskState::Terminated);
        remove_from_ready_queues(my_id);
        unmark_blocked(my_id);

        if let Some(current_task) = mytask() {
            schedule(current_task.get_trapframe());
        }
    }

    /// Wait for a child task to exit and collect its status
    ///
    /// # Arguments
    /// * `child_id` - The ID of the child task to wait for
    ///
    /// # Returns
    /// The exit status of the child task, or an error if the child is not found or not in Zombie state
    pub fn wait(&self, child_id: usize) -> Result<i32, WaitError> {
        // Take a stable task reference before the parent lock. A successful
        // reap still requires membership under that lock, so another waiter
        // cannot claim the same child through this Arc.
        let child_task = get_task_by_id(child_id);
        // Serialize membership validation, zombie claiming, and removal under
        // one parent lock. Process-wide wait permits multiple sibling threads
        // to reap concurrently; splitting these steps lets two waiters both
        // observe the same Zombie child and clean it up twice.
        let mut children = self.children.write();
        let Some(child_index) = children.iter().position(|&id| id == child_id) else {
            drop(children);
            crate::println!("[Task {}] wait: No such child task: {}", self.id, child_id);
            return Err(WaitError::NoSuchChild("No such child task".to_string()));
        };

        if let Some(child_task) = child_task {
            if child_task.get_state() == TaskState::Zombie {
                let status = child_task.get_exit_status().unwrap_or(-1);
                child_task.set_state(TaskState::Terminated);
                children.remove(child_index);
                drop(children);
                // The reaped process's time, and its children's, now count
                // as this process's children's.
                let spent = child_task.ended_process_cpu_ns();
                let process = if self.id == self.thread_group_id {
                    None
                } else {
                    get_task_by_id(self.thread_group_id)
                };
                let mut usage = process.as_deref().unwrap_or(self).usage.lock();
                usage.reaped_children_ns = usage.reaped_children_ns.saturating_add(spent);
                drop(usage);
                crate::sched::scheduler::cleanup_zombie(child_id);
                Ok(status)
            } else {
                drop(children);
                Err(WaitError::ChildNotExited(
                    "Child has not exited or is not a zombie".to_string(),
                ))
            }
        } else {
            // Do not leave an impossible child id in the process-wide wait set.
            children.remove(child_index);
            drop(children);
            Err(WaitError::ChildTaskNotFound(
                "Child task not found".to_string(),
            ))
        }
    }

    /// Sleep the current task for the specified duration.
    /// This blocks the task and registers a timer to wake it up.
    ///
    /// # Arguments
    /// * `trapframe` - The trapframe of the current CPU state
    /// * `duration_ns` - Relative sleep duration in nanoseconds.
    ///
    pub fn sleep(&self, trapframe: &mut Trapframe, duration_ns: u64) {
        self.sleep_with_precision(trapframe, duration_ns, crate::timer::TimerPrecision::Normal);
    }

    /// Sleep the current task for the specified duration with explicit timer precision.
    /// This blocks the task and registers a timer to wake it up.
    ///
    /// # Arguments
    ///
    /// * `trapframe` - The trapframe of the current CPU state.
    /// * `duration_ns` - Relative sleep duration in nanoseconds.
    /// * `precision` - Permitted delivery range for the wake timer.
    ///
    /// # Returns
    ///
    /// This function does not return a value.
    pub fn sleep_with_precision(
        &self,
        trapframe: &mut Trapframe,
        duration_ns: u64,
        precision: crate::timer::TimerPrecision,
    ) {
        let _ = self.sleep_with_precision_inner(trapframe, duration_ns, precision, false);
    }

    /// Sleep to the monotonic deadline, returning false on process control.
    /// Syscall callers must then return to ABI event delivery. Device delays
    /// use sleep_with_precision instead and retain their minimum duration.
    pub fn sleep_interruptible_with_precision(
        &self,
        trapframe: &mut Trapframe,
        duration_ns: u64,
        precision: crate::timer::TimerPrecision,
    ) -> bool {
        self.sleep_with_precision_inner(trapframe, duration_ns, precision, true)
    }

    fn sleep_with_precision_inner(
        &self,
        trapframe: &mut Trapframe,
        duration_ns: u64,
        precision: crate::timer::TimerPrecision,
        interruptible: bool,
    ) -> bool {
        if duration_ns == 0 {
            return true;
        }

        struct SleepWakerHandler {
            task_id: usize,
            timer_handle: IrqSpinLock<Option<crate::timer::TimerHandle>>,
            waker: Arc<Waker>,
        }

        impl TimerHandler for SleepWakerHandler {
            fn on_timer_expired(self: Arc<Self>, _context: usize) {
                if let Some(task) = get_task_by_id(self.task_id) {
                    if let Some(timer_handle) = self.timer_handle.lock().take() {
                        task.finish_software_timer(timer_handle);
                    }
                    // Memory barrier to ensure state change is visible
                    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
                    self.waker.wake_all();
                }
            }
        }

        let wake_deadline_ns = get_time_ns().saturating_add(duration_ns);
        loop {
            if get_time_ns() >= wake_deadline_ns {
                return true;
            }

            // A sleep notification belongs to exactly one timer instance.
            // Reusing a task-wide Waker allows a late callback or interrupted
            // sleep to leave a pending notification that makes a later,
            // unrelated sleep return immediately.
            let sleep_waker = Arc::new(if interruptible {
                Waker::new_interruptible("task_sleep_waker")
            } else {
                Waker::new_uninterruptible("task_sleep_waker")
            });
            let handler = Arc::new(SleepWakerHandler {
                task_id: self.id,
                timer_handle: IrqSpinLock::new(None),
                waker: sleep_waker.clone(),
            });
            let handler_ref: Arc<dyn crate::timer::TimerHandler> = handler.clone();

            // Keep a strong reference visible to the callback before arming
            // it. A wake that races the first wait is retained by
            // Waker::pending_wakes.
            #[cfg(feature = "sync-debug")]
            crate::breadcrumb::drop(
                crate::breadcrumb::SLEEP_ARM,
                self.id as u64,
                wake_deadline_ns,
            );
            let timer_handle = add_timer(wake_deadline_ns, precision, &handler_ref, 0);
            *handler.timer_handle.lock() = Some(timer_handle);
            self.register_software_timer(timer_handle, handler_ref.clone());
            drop(handler_ref);
            drop(handler);
            let outcome = sleep_waker.wait_result_owned(self.get_id(), trapframe);
            #[cfg(feature = "sync-debug")]
            crate::breadcrumb::drop(
                crate::breadcrumb::SLEEP_RESUME,
                self.id as u64,
                get_time_ns(),
            );
            self.finish_software_timer(timer_handle);

            if interruptible && outcome == crate::sync::waker::WaitResult::Interrupted {
                return false;
            }
            // A stale notification must not report ordinary completion before
            // the deadline. Only explicit process control may end it early.
        }
    }

    // VFS Helper Methods

    /// Set the VFS manager
    ///
    /// # Arguments
    /// * `vfs` - The VfsManager to set as the VFS
    pub fn set_vfs(&self, vfs: Arc<VfsManager>) {
        *self.vfs.write() = Some(vfs);
    }

    /// Get a reference to the VFS
    pub fn get_vfs(&self) -> Option<Arc<VfsManager>> {
        self.vfs.read().clone()
    }

    /// The network domain this task acts in, or `None` if it has no network.
    #[cfg(feature = "network")]
    pub fn network(&self) -> Option<Arc<crate::network::NetworkManager>> {
        self.network.read().clone()
    }

    /// Move this task into `network` for its future sockets and network
    /// management. Sockets it already holds stay in their own domain.
    #[cfg(feature = "network")]
    pub(crate) fn set_network(&self, network: Arc<crate::network::NetworkManager>) {
        *self.network.write() = Some(network);
    }

    /// Allocate an unpublished image with this process's identity, but no
    /// shared address space, handles, filesystem context or scheduler state.
    pub(crate) fn new_exec_image(&self) -> Self {
        let mut image = Self::new_with_namespace(
            self.name.read().clone(),
            0,
            TaskType::User,
            self.get_namespace().clone(),
        );
        image.id = self.id;
        image
            .namespace_id
            .store(self.try_get_namespace_id().unwrap_or(0), Ordering::Relaxed);
        image.thread_group_id = self.thread_group_id;
        image.group_exit = self.group_exit.clone();
        image.resource_membership.retire();
        *image.process_scope.write() = self.process_scope.read().clone();
        #[cfg(feature = "network")]
        {
            *image.network.write() = self.network.read().clone();
        }
        *image.security_subject.write() = self.security_subject.read().clone();
        *image.credentials.write() = self.credentials.read().clone();
        // Exec preserves the process preference and inherited permission ceiling.
        *image.reclaim_preference.write() = *self.reclaim_preference.read();
        *image.execution_restrictions.write() = self.execution_restrictions.read().clone();
        image.max_stack_size = self.max_stack_size;
        image.max_data_size = self.max_data_size;
        image.max_text_size = self.max_text_size;
        image.vm_manager.set_asid(alloc_virtual_address_space());
        image.vm_manager.set_owner_task_id_if_unset(self.id);
        image
    }

    pub(crate) fn can_replace_exec_image(&self) -> bool {
        if !self.vm_manager.is_exclusive() || !self.handle_table.is_sole_owner() {
            return false;
        }
        if self.id != 0
            && get_all_task_ids().into_iter().any(|id| {
                id != self.id
                    && get_task_by_id(id).is_some_and(|other| {
                        other.get_thread_group_id() == self.get_thread_group_id()
                            && !matches!(
                                other.state.load(Ordering::Acquire),
                                TaskState::Zombie | TaskState::Terminated
                            )
                    })
            })
        {
            return false;
        }
        // SAFETY: Only the executing task inspects its ABI zones here.
        unsafe { self.abi_zones.get().is_empty() }
    }

    pub(crate) fn install_exec_abi(&self, abi: Box<dyn AbiModule + Send + Sync>) {
        // SAFETY: Called only by this task's exec commit. Retaining the old box
        // keeps an in-flight syscall's ABI borrow alive until dispatch returns.
        unsafe {
            *self.retired_exec_abi.get_mut() = self.default_abi.get_mut().replace(abi);
        }
    }

    pub(crate) fn finish_exec_dispatch(&self) {
        // SAFETY: Called after with_resolve_abi_mut has returned.
        let retired = unsafe { self.retired_exec_abi.get_mut().take() };
        drop(retired);
    }

    /// Register an armed task-owned timer with its callback.
    ///
    /// # Arguments
    ///
    /// * `timer_handle` - Handle for the armed timer.
    /// * `timer` - Strong callback reference retained until cleanup.
    ///
    /// # Returns
    ///
    /// This function does not return a value.
    pub(crate) fn register_software_timer(
        &self,
        timer_handle: crate::timer::TimerHandle,
        timer: Arc<dyn TimerHandler>,
    ) {
        let mut timers = self.software_timers.lock();
        timers.push(SoftwareTimerRegistration {
            handle: timer_handle,
            handler: timer,
        });
        self.software_timer_count
            .store(timers.len(), Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn has_software_timer(&self, timer_handle: crate::timer::TimerHandle) -> bool {
        self.software_timers
            .lock()
            .iter()
            .any(|registration| registration.handle == timer_handle)
    }

    /// Return whether this task currently owns any registered software timer.
    ///
    /// # Returns
    ///
    /// `true` when at least one timer is pending or running.
    pub(crate) fn has_software_timers(&self) -> bool {
        self.software_timer_count.load(Ordering::Acquire) != 0
    }

    /// Complete cleanup for a task-owned timer from its callback or caller.
    ///
    /// # Arguments
    ///
    /// * `timer_handle` - Handle for the timer registration to remove.
    ///
    /// # Returns
    ///
    /// `true` when cancellation changed a pending timer to cancelled, which
    /// means an event wake beat timer expiration. `false` means the timer had
    /// already expired, was not registered, or could not be cancelled.
    pub(crate) fn finish_software_timer(&self, timer_handle: crate::timer::TimerHandle) -> bool {
        let registration = {
            let mut timers = self.software_timers.lock();
            let position = timers
                .iter()
                .position(|registration| registration.handle == timer_handle);
            let registration = position.map(|position| timers.swap_remove(position));
            self.software_timer_count
                .store(timers.len(), Ordering::Release);
            registration
        };

        let Some(registration) = registration else {
            return false;
        };
        let cancelled = crate::timer::cancel_timer(registration.handle);
        drop(registration.handler);
        cancelled
    }

    fn cancel_software_timers(&self) {
        let timers = {
            let mut registrations = self.software_timers.lock();
            let timers = core::mem::take(&mut *registrations);
            self.software_timer_count.store(0, Ordering::Release);
            timers
        };
        for registration in timers {
            let _ = crate::timer::cancel_timer(registration.handle);
            drop(registration.handler);
        }
    }

    /// Enable event processing for this task (similar to enabling interrupts)
    pub fn enable_events(&self) {
        let mut enabled = self.events_enabled.lock();
        *enabled = true;
    }

    /// Disable event processing for this task (similar to disabling interrupts)
    pub fn disable_events(&self) {
        let mut enabled = self.events_enabled.lock();
        *enabled = false;
    }

    /// The address space this task runs in at user level: its own, unless it is
    /// in a guest space.
    pub(crate) fn user_asid(&self) -> u16 {
        #[cfg(guest_spaces)]
        return crate::guest_space::active_asid(self);
        #[cfg(not(guest_spaces))]
        self.vm_manager.get_asid()
    }

    /// Check if events are enabled for this task
    pub fn events_enabled(&self) -> bool {
        *self.events_enabled.lock()
    }

    /// Check whether any process-control event (Kill, Terminate, Interrupt,
    /// etc.) is queued for this task.
    ///
    /// Kernel-space blocking loops (poll, select, futex, etc.) must check
    /// this before re-entering a wait. Process-control events are only
    /// consumed at the user-space return boundary
    /// (`process_pending_events_before_user_return`), so a task that spins
    /// in a kernel loop without yielding to user space would otherwise starve
    /// signal delivery indefinitely.
    /// Whether this task's ABI would discard `control` without delivering
    /// anything, so that a sender need neither queue it nor wake the task.
    pub fn discards_process_control(&self, control: crate::ipc::event::ProcessControlType) -> bool {
        #[cfg(feature = "abi-linux")]
        {
            self.linux_signal_state
                .lock()
                .as_ref()
                .and_then(alloc::sync::Weak::upgrade)
                .is_some_and(|state| {
                    crate::abi::linux::generic::signal::discards_process_control(
                        &state.lock(),
                        control,
                    )
                })
        }
        #[cfg(not(feature = "abi-linux"))]
        {
            let _ = control;
            false
        }
    }

    /// Whether the task has to return to its ABI, for a signal or because its
    /// thread group ends.
    pub fn has_pending_process_control(&self) -> bool {
        self.must_leave_kernel(&self.event_queue.lock())
    }

    /// [`Task::has_pending_process_control`] for a caller that holds the lock of
    /// the event queue `events`, and with it keeps such a wake from getting lost.
    pub(crate) fn must_leave_kernel(&self, events: &crate::ipc::event::TaskEventQueue) -> bool {
        events.has_pending_process_control() || self.group_exit.is_retiring(self.id)
    }

    /// Process pending events if events are enabled
    /// This should be called by the scheduler before resuming the task
    ///
    /// Following signal-like semantics:
    /// - Process a limited number of events per scheduler cycle to avoid starvation
    /// - Critical events (like KILL) are processed immediately
    /// - Normal events are batched and processed in priority order
    pub fn process_pending_events(&self) -> Result<EventProcessOutcome, &'static str> {
        // Check if events are enabled
        if !self.events_enabled() {
            return Ok(EventProcessOutcome::Continue); // Events disabled, skip processing
        }

        // Delegate to ABI module for event processing
        let outcome = self.with_default_abi_mut(|abi, _| {
            const MAX_EVENTS_PER_CYCLE: usize = 8; // Prevent scheduler starvation
            let mut processed_count = 0;

            // Process events with limits to prevent infinite loops
            while processed_count < MAX_EVENTS_PER_CYCLE {
                let event = {
                    let mut queue = self.event_queue.lock();
                    queue.dequeue()
                };

                match event {
                    Some(event) => {
                        processed_count += 1;

                        // Check if this is a critical event that requires immediate attention
                        let is_critical = self.is_critical_event(&event);

                        // Let ABI handle the event
                        let outcome = abi.handle_event(event, self.id)?;
                        match outcome {
                            EventProcessOutcome::Continue | EventProcessOutcome::Pending => {}
                            EventProcessOutcome::UserHandlerArmed
                            | EventProcessOutcome::NeedReschedule
                            | EventProcessOutcome::Exited(_) => return Ok(outcome),
                        }

                        // Check if events were disabled during handling
                        if !self.events_enabled() {
                            break;
                        }

                        // If we processed a critical event, we can stop here
                        // to allow the ABI module to take appropriate action
                        if is_critical {
                            break;
                        }
                    }
                    None => break, // No more events
                }
            }

            // If we hit the limit and there are still events, the scheduler
            // will call us again on the next cycle
            if processed_count == MAX_EVENTS_PER_CYCLE {
                let queue = self.event_queue.lock();
                if !queue.is_empty() {
                    // Log that we're deferring events to next cycle
                    // crate::println!("Task {}: Deferring {} events to next scheduler cycle",
                    //                      self.id, queue.len());
                }
            }

            Ok(EventProcessOutcome::Continue)
        })?;

        if let EventProcessOutcome::Exited(status) = outcome {
            // `with_default_abi_mut` has returned, so `exit_group` can safely
            // re-enter ABI exit hooks without recursive mutable borrowing.
            self.exit_group(status);
        }

        Ok(outcome)
    }

    /// Check if an event is critical and should be processed immediately
    /// Critical events typically cannot be ignored and affect task state directly
    fn is_critical_event(&self, event: &crate::ipc::event::Event) -> bool {
        use crate::ipc::event::EventPriority;

        // High/Critical priority events are always considered critical
        match event.metadata.priority {
            EventPriority::Critical => return true,
            EventPriority::High => {
                // Some high priority events are critical depending on content
                match &event.content {
                    EventContent::ProcessControl(ProcessControlType::Kill) => true,
                    EventContent::Custom { event_id, .. } => {
                        // Could map specific event IDs to critical signals
                        *event_id == 9 // SIGKILL-like event
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    // /// Get a mutable reference to the kernel context for context switching
    // pub fn get_kernel_context_mut(&mut self) -> &mut KernelContext {
    //     self.kernel_context.lock().deref_mut()
    // }

    // /// Get a reference to the kernel context
    // pub fn get_kernel_context(&self) -> &KernelContext {
    //     self.kernel_context.lock().deref()
    // }

    pub fn with_kernel_context<R>(&self, f: impl FnOnce(&mut KernelContext) -> R) -> R {
        let mut kctx = self.kernel_context.lock();
        f(&mut kctx)
    }

    /// Get the kernel stack bottom address for this task
    ///
    /// # Returns
    /// The kernel stack bottom address as u64, or 0 if no kernel stack is allocated
    pub fn get_kernel_stack_top(&self) -> usize {
        self.kernel_context.lock().get_kernel_stack_top()
    }

    /// Get the kernel stack memory area for this task
    ///
    /// # Returns
    /// The kernel stack memory area as a MemoryArea
    ///
    #[cfg(not(feature = "hosted"))]
    pub fn get_kernel_stack_memory_area_paddr(&self) -> crate::vm::vmem::PhysicalMemoryArea {
        self.kernel_context
            .lock()
            .get_kernel_stack_memory_area_paddr()
    }

    /// Get a mutable reference to the trapframe for this task
    ///
    /// The trapframe contains user register state during system calls,
    /// interrupts, and context switches. The platform owns its storage.
    #[cfg(scheduler)]
    pub fn get_trapframe(&self) -> &mut Trapframe {
        task_context::trapframe(self)
    }

    /// The trapframe of the only execution context.
    ///
    /// Nothing switches away from it, so it has no kernel stack that holds a
    /// frame and nothing ever reads one back. Code that waits without the
    /// frame of a system call asks for this one only to hand it to
    /// [`crate::sync::park::block_current`], which ignores it.
    #[cfg(not(scheduler))]
    pub fn get_trapframe(&self) -> &mut Trapframe {
        struct Frame(core::cell::UnsafeCell<core::mem::MaybeUninit<Trapframe>>);
        // SAFETY: There is one execution context.
        unsafe impl Sync for Frame {}
        static FRAME: Frame = Frame(core::cell::UnsafeCell::new(core::mem::MaybeUninit::zeroed()));
        // SAFETY: A trapframe is plain register values, for which zero is
        // valid, and the only execution context is the only user.
        unsafe { (*FRAME.0.get()).assume_init_mut() }
    }

    /// Internal: set kernel stack window base (slot index and base vaddr)
    pub fn set_kernel_stack_window_base(&self, base: Option<(usize, usize)>) {
        *self.kernel_stack_window_base.lock() = base;
    }

    /// Get kernel stack window base (slot index and base vaddr)
    pub fn get_kernel_stack_window_base(&self) -> Option<(usize, usize)> {
        *self.kernel_stack_window_base.lock()
    }
}

#[derive(Debug)]
pub enum WaitError {
    NoSuchChild(String),
    ChildNotExited(String),
    ChildTaskNotFound(String),
}

impl WaitError {
    pub fn message(&self) -> &str {
        match self {
            WaitError::NoSuchChild(msg) => msg,
            WaitError::ChildNotExited(msg) => msg,
            WaitError::ChildTaskNotFound(msg) => msg,
        }
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.cancel_software_timers();
        #[cfg(scheduler)]
        self.leave_scheduler();
        crate::vm::teardown_trampoline_for_task_kstack_window(self);
    }
}

impl Task {
    /// Whether this task runs an application rather than kernel work. Only
    /// applications are processes to the ABI layers: they have pids that
    /// calls can name, receive signals, and join process scopes and groups.
    pub fn is_application(&self) -> bool {
        self.task_type == TaskType::User || self.is_linked_application()
    }

    /// Whether this task is a thread of the linked application, which enters
    /// the kernel by calls instead of traps. Only such a task, and the threads
    /// it creates, address their buffers directly.
    #[cfg(feature = "unikernel")]
    fn is_linked_application(&self) -> bool {
        self.uses_direct_kernel_buffers()
    }

    #[cfg(not(feature = "unikernel"))]
    fn is_linked_application(&self) -> bool {
        false
    }

    /// Drop the scheduler's bookkeeping for this task and detach it from its
    /// parent. Without the scheduler there is one task and nothing to leave.
    #[cfg(scheduler)]
    fn leave_scheduler(&mut self) {
        release_task_deadline(self);
        if matches!(self.get_state(), TaskState::Zombie | TaskState::Terminated)
            && let Some(parent) = self.get_parent_id().and_then(get_task_by_id)
        {
            parent.remove_child(self.id);
        }
    }
}

/// Create a new kernel task.
///
/// # Arguments
/// * `name` - The name of the task
/// * `priority` - The priority of the task
/// * `func` - The function to run in the task
///
/// # Returns
/// The new task.
pub fn new_kernel_task(name: String, priority: u32, func: fn()) -> Task {
    let mut task = Task::new(name, priority, TaskType::Kernel);
    task.entry = func as usize;
    task
}

/// Create a new user task.
///
/// # Arguments
/// * `name` - The name of the task
/// * `priority` - The priority of the task
///
/// # Returns
/// The new task.
pub fn new_user_task(name: String, priority: u32) -> Task {
    Task::new(name, priority, TaskType::User)
}

#[cfg(test)]
static MOCK_CURRENT_TASK: IrqSpinLock<Option<Arc<Task>>> = IrqSpinLock::new(None);

#[cfg(test)]
/// Set a mock current task for testing purposes
///
/// This function allows tests to override the return value of mytask()
/// for controlled testing scenarios.
///
/// # Arguments
/// * `task` - The task to return from mytask()
///
/// This function is only safe to call in single-threaded test environments.
pub fn set_mock_current_task(task: Arc<Task>) {
    *MOCK_CURRENT_TASK.lock() = Some(task);
}

#[cfg(test)]
/// Clear the mock current task, reverting to normal scheduler behavior
///
/// This function is only safe to call in single-threaded test environments.
pub fn clear_mock_current_task() {
    *MOCK_CURRENT_TASK.lock() = None;
}

/// Get a non-owning guard for the current task.
///
/// # Returns
/// The current task if it exists.
pub fn mytask() -> Option<CurrentTaskRef> {
    #[cfg(test)]
    {
        if let Some(task) = MOCK_CURRENT_TASK.lock().as_ref() {
            // MOCK_CURRENT_TASK retains the owning Arc for the entire guard
            // lifetime in tests, matching the scheduler pool ownership used in
            // normal kernel execution without cloning the Arc here.
            return Some(CurrentTaskRef::from_mock_task(task));
        }
    }

    #[cfg(scheduler)]
    {
        let cpu = get_cpu();
        crate::sched::scheduler::current_task(cpu.get_cpuid())
    }
    #[cfg(not(scheduler))]
    sole_task().map(|task| CurrentTaskRef::from_sole_task(task))
}

/// The only task of a kernel built without a scheduler.
#[cfg(not(scheduler))]
static SOLE_TASK: Once<Arc<Task>> = Once::new();

/// Make `task` the current task for the rest of the image's life.
#[cfg(not(scheduler))]
pub(crate) fn install_sole_task(task: Task) -> &'static Arc<Task> {
    SOLE_TASK.call_once(|| Arc::new(task))
}

/// Find a live task by its id.
#[cfg(scheduler)]
pub fn get_task_by_id(task_id: usize) -> Option<Arc<Task>> {
    crate::sched::scheduler::TaskPool::get_task(task_id)
}

/// Find a live task by its id: without a scheduler, only the sole task.
#[cfg(not(scheduler))]
pub fn get_task_by_id(task_id: usize) -> Option<Arc<Task>> {
    sole_task().filter(|task| task.get_id() == task_id).cloned()
}

/// The task [`install_sole_task`] installed, once it has.
#[cfg(not(scheduler))]
pub(crate) fn sole_task() -> Option<&'static Arc<Task>> {
    SOLE_TASK.get()
}

/// Set the current working directory for the current task via VfsManager
///
/// This function sets the current working directory of the calling task
/// using the VfsManager's path-based API.
///
/// # Arguments
/// * `path` - The new working directory path
///
/// # Returns
/// * `true` if successful, `false` if no current task or VfsManager
pub fn set_current_task_cwd(path: String) -> bool {
    if let Some(task) = mytask() {
        if let Some(vfs) = task.vfs.read().as_ref() {
            // Use VfsManager to set current working directory
            vfs.set_cwd_by_path(&path).is_ok()
        } else {
            false // No VfsManager available
        }
    } else {
        false
    }
}

/// Whether an interrupt taken in kernel mode interrupted a thread of a linked
/// application, which can be switched away like one in user mode. Handlers it
/// calls run with interrupts masked, so it was running its own code.
#[cfg(scheduler)]
pub(crate) fn interrupted_application() -> bool {
    #[cfg(feature = "unikernel")]
    {
        mytask().is_some_and(|task| task.uses_direct_kernel_buffers())
    }
    #[cfg(not(feature = "unikernel"))]
    {
        false
    }
}

/// Where a new task's kernel context starts. Only the scheduler switches to
/// a new task; a kernel without one never enters a task context.
#[cfg(not(scheduler))]
pub fn task_initial_kernel_entrypoint() -> ! {
    unreachable!("no scheduler switches to a new task")
}

/// Internal function to perform kernel context switch between tasks
/// This function is called when a task is first scheduled.
#[cfg(scheduler)]
pub fn task_initial_kernel_entrypoint() -> ! {
    use crate::arch::trap::user::arch_switch_to_user;
    use crate::sched::scheduler::{current_task, setup_task_execution};

    let cpu = get_cpu();
    crate::sched::scheduler::complete_deferred_context_switch(cpu.get_cpuid());
    if let Some(current_task) = current_task(cpu.get_cpuid()) {
        if crate::sched::scheduler::DEBUG_FORK_TRACE_LOGGING
            && crate::sched::scheduler::is_fork_trace_task(current_task.get_id())
        {
            crate::println!(
                "[fork-trace] child_task_id={} kernel-entry cpu={}",
                current_task.get_id(),
                cpu.get_cpuid()
            );
        }
        if crate::sched::scheduler::DEBUG_SMP_TASK_FLOW {
            let vcpu = current_task.vcpu.lock();
            crate::println!(
                "[SMPDBG task-entry] cpu={} task={} name={} type={:?} state={:?} running_cpu={} last_cpu={} pc={:#x} mode={:?}",
                cpu.get_cpuid(),
                current_task.get_id(),
                current_task.name.read().as_str(),
                current_task.task_type,
                current_task.state.load(Ordering::SeqCst),
                current_task.running_cpu.load(Ordering::SeqCst),
                current_task.last_cpu.load(Ordering::SeqCst),
                vcpu.get_pc(),
                vcpu.get_mode(),
            );
        }
        if current_task.task_type == TaskType::Kernel {
            let entry = current_task.vcpu.lock().get_pc();
            // SAFETY: `new_kernel_task` stores a valid `fn()` entry pointer in
            // the kernel-mode VCPU PC before the task is made runnable.
            let entry: fn() = unsafe { core::mem::transmute(entry as usize) };
            if crate::sched::scheduler::DEBUG_SMP_TASK_FLOW {
                crate::println!(
                    "[SMPDBG task-entry-kernel-jump] cpu={} task={} entry={:#x}",
                    cpu.get_cpuid(),
                    current_task.get_id(),
                    entry as usize,
                );
            }
            // The low-level kernel context switch runs with CPU-global
            // interrupts masked. A newly-created kernel task has no suspended
            // schedule() frame that could restore its own prior state, so its
            // normal execution contract begins with interrupts enabled here,
            // after deferred scheduler cleanup is complete.
            crate::arch::interrupt::enable_interrupts();
            entry();
            current_task.exit(0);
            loop {
                crate::arch::instruction::idle();
            }
        }

        if crate::sched::scheduler::DEBUG_SMP_TASK_FLOW {
            crate::println!(
                "[SMPDBG task-entry-user-jump] cpu={} task={} name={}",
                cpu.get_cpuid(),
                current_task.get_id(),
                current_task.name.read().as_str(),
            );
        }
        setup_task_execution(cpu, &current_task);
        if crate::sched::scheduler::DEBUG_FORK_TRACE_LOGGING
            && crate::sched::scheduler::is_fork_trace_task(current_task.get_id())
        {
            crate::println!(
                "[fork-trace] child_task_id={} user-return cpu={}",
                current_task.get_id(),
                cpu.get_cpuid()
            );
        }
        arch_switch_to_user(current_task.get_trapframe());
    }

    loop {
        crate::arch::instruction::idle();
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        DeferredExitRequest, ExitStatusPolicy, INIT_TASK_ID, Task, TaskType,
        clear_mock_current_task, get_thread_group_wait_owner, get_waitable_process_children,
        mytask, set_mock_current_task,
    };
    use crate::object::capability::memory_mapping::{
        AccessOp, MemoryMappingInfo, MemoryMappingOps,
    };
    use crate::sched::scheduler::{
        add_task, finalize_zombie, get_task_by_id, register_online_cpu, reset,
    };
    use crate::task::{CloneFlags, CloneFlagsDef, TaskDeadlineParams, TaskState};
    use crate::timer::{TimerHandle, TimerHandler};
    use crate::vm::addr::{phys_to_virt, virt_to_phys};

    struct MappingCountOwner {
        mappings: AtomicUsize,
    }

    struct TestTimerHandler;

    impl TimerHandler for TestTimerHandler {
        fn on_timer_expired(self: Arc<Self>, _context: usize) {}
    }

    impl MemoryMappingOps for MappingCountOwner {
        fn get_mapping_info(
            &self,
            _offset: usize,
            _length: usize,
        ) -> Result<MemoryMappingInfo, &'static str> {
            Err("mapping info is not used by this test")
        }

        fn on_mapped(&self, _vaddr: usize, _paddr: u64, _length: usize, _offset: usize) {
            self.mappings.fetch_add(1, Ordering::SeqCst);
        }

        fn on_mapping_inherited(
            &self,
            _vaddr: usize,
            _paddr: u64,
            _length: usize,
            _vm_start: usize,
        ) {
            self.mappings.fetch_add(1, Ordering::SeqCst);
        }

        fn on_unmapped(&self, _vaddr: usize, _length: usize) {
            self.mappings.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[test_case]
    fn test_mytask_guard_does_not_clone_mock_arc() {
        clear_mock_current_task();
        let task = Arc::new(Task::new(
            "CurrentTaskRefMock".to_string(),
            1,
            TaskType::Kernel,
        ));
        set_mock_current_task(task.clone());
        let strong_count = Arc::strong_count(&task);

        let current_task = mytask().expect("mock current task must be available");
        assert!(core::ptr::eq::<Task>(&*current_task, &*task));
        assert_eq!(Arc::strong_count(&task), strong_count);

        drop(current_task);
        assert_eq!(Arc::strong_count(&task), strong_count);
        clear_mock_current_task();
        assert_eq!(Arc::strong_count(&task), 1);
    }

    #[test_case]
    fn task_timer_cleanup_releases_retained_callback() {
        let task = Task::new("TimerOwner".to_string(), 1, TaskType::Kernel);
        let handler: Arc<dyn TimerHandler> = Arc::new(TestTimerHandler);
        let weak_handler = Arc::downgrade(&handler);
        let timer_handle = TimerHandle {
            owner_cpu: crate::environment::MAX_NUM_CPUS,
            id: 1,
        };

        task.register_software_timer(timer_handle, handler.clone());
        drop(handler);
        assert!(weak_handler.upgrade().is_some());
        assert!(task.has_software_timer(timer_handle));

        assert!(!task.finish_software_timer(timer_handle));
        assert!(!task.has_software_timer(timer_handle));
        assert!(weak_handler.upgrade().is_none());
    }

    #[test_case]
    fn task_drop_releases_paired_timer_registration() {
        let weak_handler = {
            let task = Task::new("TimerDropOwner".to_string(), 1, TaskType::Kernel);
            let handler: Arc<dyn TimerHandler> = Arc::new(TestTimerHandler);
            let weak_handler = Arc::downgrade(&handler);
            task.register_software_timer(
                TimerHandle {
                    owner_cpu: crate::environment::MAX_NUM_CPUS,
                    id: 2,
                },
                handler.clone(),
            );
            drop(handler);
            assert!(weak_handler.upgrade().is_some());
            weak_handler
        };

        assert!(weak_handler.upgrade().is_none());
    }

    #[test_case]
    fn begin_exit_cancels_task_owned_timer_registrations_idempotently() {
        let task = Task::new("ExitTimerOwner".to_string(), 1, TaskType::Kernel);
        let handler: Arc<dyn TimerHandler> = Arc::new(TestTimerHandler);
        let weak_handler = Arc::downgrade(&handler);
        let timer_handle = TimerHandle {
            owner_cpu: crate::environment::MAX_NUM_CPUS,
            id: 3,
        };

        task.register_software_timer(timer_handle, handler.clone());
        drop(handler);
        task.begin_exit();
        assert!(!task.has_software_timer(timer_handle));
        assert!(weak_handler.upgrade().is_none());

        task.begin_exit();
        assert!(!task.has_software_timer(timer_handle));
    }

    #[test_case]
    fn test_deferred_exit_request_is_consumed_once() {
        let task = Task::new("DeferredExit".to_string(), 1, TaskType::Kernel);

        task.request_deferred_thread_exit_cleanup(7, 0x1000, 0x2000, 0x4000, 0x1000);
        assert!(matches!(
            task.take_deferred_exit_request(),
            Some(DeferredExitRequest::ThreadExitCleanup {
                status: 7,
                stack_mapping_base: 0x1000,
                stack_mapping_len: 0x2000,
                tls_mapping_base: 0x4000,
                tls_mapping_len: 0x1000,
            })
        ));
        assert!(task.take_deferred_exit_request().is_none());

        task.request_deferred_exit(3);
        assert!(matches!(
            task.take_deferred_exit_request(),
            Some(DeferredExitRequest::Exit { status: 3 })
        ));

        task.request_deferred_exit_group(11);
        assert!(matches!(
            task.take_deferred_exit_request(),
            Some(DeferredExitRequest::ExitGroup { status: 11 })
        ));
    }

    #[test_case]
    fn fatal_signal_during_exit_cleanup_preserves_exit_cause() {
        let mut task = Task::new("ExitSignalRace".to_string(), 0, TaskType::User);
        task.set_id(usize::MAX - 2);
        task.set_exit_status(7);
        task.begin_exit();
        // Exit cleanup starts before the task's state becomes Zombie.
        assert!(!matches!(
            task.get_state(),
            TaskState::Zombie | TaskState::Terminated
        ));
        assert!(!task.request_fatal_signal_exit_group(9, 137));
        assert_eq!(task.termination_signal(), None);
        assert_eq!(task.get_exit_status(), Some(7));
        assert!(task.take_deferred_exit_request().is_none());

        let mut live = Task::new("LiveSignalTarget".to_string(), 0, TaskType::User);
        live.set_id(usize::MAX - 3);
        assert!(live.request_fatal_signal_exit_group(9, 137));
        assert_eq!(live.termination_signal(), Some(9));
        assert!(matches!(
            live.take_deferred_exit_request(),
            Some(DeferredExitRequest::ExitGroup { status: 137 })
        ));
    }

    #[test_case]
    fn test_linux_clear_child_tid_record_is_consumed_once() {
        let task = Task::new("ClearChildTid".to_string(), 1, TaskType::Kernel);

        task.set_linux_clear_child_tid(Some(0x4000));
        assert_eq!(task.take_linux_clear_child_tid(), Some(0x4000));
        assert_eq!(task.take_linux_clear_child_tid(), None);
    }

    #[test_case]
    fn clear_child_tid_cows_before_a_forked_child_shares_the_page() {
        use crate::library::std::usercopy::{copy_from_user, copy_to_user};

        let parent = super::new_user_task("ClearChildTidCow".to_string(), 1);
        parent.init();
        let address = 0xa700_0000;
        parent.allocate_data_pages(address, 1).unwrap();
        copy_to_user(&parent, address, b"class!").unwrap();
        parent.set_linux_clear_child_tid(Some(address));

        let child = parent.clone_task(CloneFlags::default()).unwrap();
        parent.clear_linux_child_tid_on_exit();

        let mut parent_bytes = [0xff; 6];
        let mut child_bytes = [0xff; 6];
        copy_from_user(&parent, address, &mut parent_bytes).unwrap();
        copy_from_user(&child, address, &mut child_bytes).unwrap();
        assert_eq!(&parent_bytes[..4], &[0; 4]);
        assert_eq!(&parent_bytes[4..], b"s!");
        assert_eq!(child_bytes, *b"class!");
    }

    #[test_case]
    fn test_free_pages_reclaims_full_contiguous_allocation() {
        reset();
        let task = super::new_user_task("FullPageReclaim".to_string(), 1);
        task.init();
        let vaddr = 0x40_0000;
        let mapping = task.allocate_data_pages(vaddr, 2).unwrap();
        let paddr = mapping.pmarea.start;

        task.free_data_pages(vaddr, 2);

        assert!(task.vm_manager.search_memory_map(vaddr).is_none());
        assert!(
            !task
                .page_allocations
                .read()
                .iter()
                .any(|allocation| allocation.as_paddr() == paddr)
        );
    }

    #[test_case]
    fn test_free_pages_retains_partially_unmapped_contiguous_allocation() {
        reset();
        let task = super::new_user_task("PartialPageReclaim".to_string(), 1);
        task.init();
        let vaddr = 0x50_0000;
        let mapping = task.allocate_data_pages(vaddr, 2).unwrap();
        let paddr = mapping.pmarea.start;

        task.free_pages(vaddr, 1);

        assert!(task.vm_manager.search_memory_map(vaddr).is_none());
        assert!(
            task.vm_manager
                .search_memory_map(vaddr + crate::environment::PAGE_SIZE)
                .is_some()
        );
        assert!(
            task.page_allocations
                .read()
                .iter()
                .any(|allocation| allocation.as_paddr() == paddr && allocation.len() == 2)
        );
    }

    #[test_case]
    fn fork_snapshot_retains_parent_tail_after_concurrent_prefix_unmap() {
        fork_snapshot_partial_unmap(0);
    }

    #[test_case]
    fn fork_snapshot_preserves_offsets_of_previously_split_allocation() {
        use crate::environment::PAGE_SIZE;
        use crate::library::std::usercopy::{copy_from_user, copy_to_user};
        let parent = super::new_user_task("ForkSplit".into(), 0);
        parent.init();
        let base = 0x7400_0000;
        parent.allocate_data_pages(base, 3).unwrap();
        for page in 0..3 {
            copy_to_user(&parent, base + page * PAGE_SIZE, &[0xa0 + page as u8]).unwrap();
        }
        parent.free_pages(base + PAGE_SIZE, 1);
        let child = parent.clone_task(CloneFlags::default()).unwrap();
        assert!(
            child
                .vm_manager
                .search_memory_map(base + PAGE_SIZE)
                .is_none()
        );
        let mut value = [0];
        for page in [0, 2] {
            copy_from_user(&child, base + page * PAGE_SIZE, &mut value).unwrap();
            assert_eq!(value, [0xa0 + page as u8]);
        }
        copy_to_user(&child, base + 2 * PAGE_SIZE, &[0xb2]).unwrap();
        copy_from_user(&parent, base + 2 * PAGE_SIZE, &mut value).unwrap();
        assert_eq!(value, [0xa2]);
        drop(child);
        copy_from_user(&parent, base, &mut value).unwrap();
        assert_eq!(value, [0xa0]);
        copy_to_user(&parent, base + 2 * PAGE_SIZE, &[0xc2]).unwrap();
        copy_from_user(&parent, base + 2 * PAGE_SIZE, &mut value).unwrap();
        assert_eq!(value, [0xc2]);
    }

    #[test_case]
    fn fork_snapshot_retains_shared_backing_and_permission_changes() {
        use crate::environment::PAGE_SIZE;
        use crate::library::std::usercopy::{copy_from_user, copy_to_user};
        let parent = super::new_user_task("ForkShared".into(), 0);
        parent.init();
        let base = 0x7400_0000;
        parent.allocate_data_pages(base, 1).unwrap();
        parent.vm_manager.with_memmaps_mut(|maps| {
            let map = maps.get_mut(&base).unwrap();
            map.is_shared = true;
            map.permissions &= !0x2;
        });
        let child = parent.clone_task(CloneFlags::default()).unwrap();
        child
            .vm_manager
            .protect_memory_map_range(super::MemoryArea::new(base, base + PAGE_SIZE - 1), 3)
            .unwrap();
        copy_to_user(&child, base, &[0xa5]).unwrap();
        let mut value = [0];
        copy_from_user(&parent, base, &mut value).unwrap();
        assert_eq!(value, [0xa5]);
        drop(parent);
        copy_from_user(&child, base, &mut value).unwrap();
        assert_eq!(value, [0xa5]);
    }

    #[test_case]
    fn fork_snapshot_does_not_restore_concurrently_unmapped_middle_page() {
        fork_snapshot_partial_unmap(1);
    }

    fn fork_snapshot_partial_unmap(removed_page: usize) {
        use crate::environment::PAGE_SIZE;
        let parent = super::new_user_task("ForkUnmap".into(), 0);
        parent.init();
        let base = 0x7400_0000;
        let mapping = parent.allocate_data_pages(base, 3).unwrap();
        for page in 0..3 {
            unsafe {
                core::ptr::write_bytes(
                    phys_to_virt(mapping.pmarea.start + (page * PAGE_SIZE) as u64) as *mut u8,
                    0xa0 + page as u8,
                    PAGE_SIZE,
                );
            }
        }
        // This seam models a CLONE_VM sibling unmapping after the fork has
        // sampled its VMAs, without relying on scheduler timing.
        let child = parent
            .clone_task_with_vm_snapshot_hook(CloneFlags::default(), || {
                parent.free_pages(base + removed_page * PAGE_SIZE, 1);
            })
            .unwrap();
        assert!(
            parent
                .vm_manager
                .search_memory_map(base + removed_page * PAGE_SIZE)
                .is_none()
        );
        let tail = parent
            .vm_manager
            .search_memory_map(base + 2 * PAGE_SIZE)
            .unwrap();
        assert!(
            tail.owner.is_some()
                || parent.page_allocations.read().iter().any(|allocation| {
                    allocation.as_paddr() <= tail.pmarea.start
                        && tail.pmarea.end
                            < allocation.as_paddr() + (allocation.len() * PAGE_SIZE) as u64
                }),
            "surviving parent mapping lost its physical owner"
        );
        parent.vm_manager.with_memmaps(|maps| {
            let mut end = None;
            for map in maps.values() {
                assert!(end.is_none_or(|previous| previous < map.vmarea.start));
                end = Some(map.vmarea.end);
            }
        });
        for page in 0..3 {
            let address = child
                .vm_manager
                .translate_to_kva(base + page * PAGE_SIZE)
                .unwrap();
            assert_eq!(unsafe { *(address as *const u8) }, 0xa0 + page as u8);
        }
        drop(child);
        let address = parent
            .vm_manager
            .translate_to_kva(base + 2 * PAGE_SIZE)
            .unwrap();
        assert_eq!(unsafe { *(address as *const u8) }, 0xa2);
    }

    #[test_case]
    fn test_overlapping_page_allocation_returns_error_without_replacing_mapping() {
        reset();
        let task = super::new_user_task("OverlappingPageAllocation".to_string(), 1);
        task.init();
        let vaddr = 0x60_0000;
        let mapping = task.allocate_data_pages(vaddr, 1).unwrap();
        let initial_allocations = task.page_allocations.read().len();

        assert!(task.allocate_data_pages(vaddr, 1).is_err());

        let retained_mapping = task
            .vm_manager
            .search_memory_map(vaddr)
            .expect("the original mapping must remain installed");
        assert_eq!(retained_mapping.pmarea.start, mapping.pmarea.start);
        assert_eq!(task.page_allocations.read().len(), initial_allocations);
    }

    #[test_case]
    fn test_waitpid_waker_latches_early_wake_and_releases_registry_arc() {
        let task_id = usize::MAX - 1024;
        super::cleanup_task_waker(task_id);

        super::wake_task_waiters(task_id);
        let waker = super::get_waitpid_waker(task_id);
        assert_eq!(waker.pending_wake_count_for_test(), 1);
        assert_eq!(Arc::strong_count(&waker), 2);

        super::cleanup_task_waker(task_id);
        assert_eq!(Arc::strong_count(&waker), 1);
    }

    #[test_case]
    fn test_parent_waitpid_waker_latches_early_wake_and_releases_registry_arc() {
        let parent_id = usize::MAX - 1025;
        super::cleanup_parent_waker(parent_id);

        super::wake_parent_waiters(parent_id);
        let waker = super::get_parent_waitpid_waker(parent_id);
        assert_eq!(waker.pending_wake_count_for_test(), 1);
        assert_eq!(Arc::strong_count(&waker), 2);

        super::cleanup_parent_waker(parent_id);
        assert_eq!(Arc::strong_count(&waker), 1);
    }

    #[test_case]
    fn test_set_brk() {
        let mut task = super::new_user_task("Task0".to_string(), 0);
        task.init();
        assert_eq!(task.get_brk(), 0);
        task.set_brk(0x1000).unwrap();
        assert_eq!(task.get_brk(), 0x1000);
        task.set_brk(0x2000).unwrap();
        assert_eq!(task.get_brk(), 0x2000);
        task.set_brk(0x1008).unwrap();
        assert_eq!(task.get_brk(), 0x1008);
        task.set_brk(0x1000).unwrap();
        assert_eq!(task.get_brk(), 0x1000);
        assert_eq!(task.adjust_brk(0).unwrap(), (0x1000, 0x1000));
        assert_eq!(task.adjust_brk(0x100).unwrap(), (0x1000, 0x1100));
        assert_eq!(task.adjust_brk(-0x80).unwrap(), (0x1100, 0x1080));
        assert!(task.set_brk(usize::MAX).is_err());
        assert_eq!(task.get_brk(), 0x1080);
    }

    #[test_case]
    fn test_large_brk_growth_uses_bounded_physical_chunks() {
        reset();
        let task = super::new_user_task("ChunkedBrk".to_string(), 0);
        task.init();
        let initial_allocations = task.page_allocations.read().len();
        let page_count = super::BRK_PHYSICAL_CHUNK_PAGES + 1;

        task.set_brk(page_count * crate::environment::PAGE_SIZE)
            .unwrap();

        let allocations = task.page_allocations.read();
        let heap_allocations = &allocations[initial_allocations..];
        assert!(heap_allocations.len() >= 2);
        assert_eq!(
            heap_allocations
                .iter()
                .map(|allocation| allocation.len())
                .sum::<usize>(),
            page_count
        );
        assert!(
            heap_allocations
                .iter()
                .all(|allocation| allocation.len() <= super::BRK_PHYSICAL_CHUNK_PAGES)
        );
    }

    #[test_case]
    fn test_sched_util_short_bursts_track_runtime_fraction() {
        let task = super::Task::new("BurstyTask".to_string(), 1, super::TaskType::Kernel);
        const MS: u64 = 1_000_000;

        task.start_cpu_accounting(1 * MS);
        assert_eq!(task.account_sched_util_running(2 * MS), 0);
        task.stop_cpu_accounting(2 * MS);

        task.start_cpu_accounting(101 * MS);
        let util = task.account_sched_util_running(102 * MS);
        assert!(util < 64, "short burst util should stay low: {}", util);
    }

    #[test_case]
    fn test_sched_util_sustained_runtime_rises() {
        let task = super::Task::new("CpuTask".to_string(), 1, super::TaskType::Kernel);
        const MS: u64 = 1_000_000;

        task.start_cpu_accounting(1 * MS);
        assert_eq!(
            task.account_sched_util_running(1 * MS + super::SCHED_UTIL_DECAY_INTERVAL_NS),
            0
        );
        let util =
            task.account_sched_util_running(1 * MS + super::SCHED_UTIL_DECAY_INTERVAL_NS * 2);
        assert!(
            util >= super::SCHED_UTIL_SCALE / 2,
            "sustained util={}",
            util
        );
    }

    #[test_case]
    fn test_native_diagnostic_words_preserve_fixed_width_wire_values() {
        let task = Task::new("DebugWords".to_string(), 1, TaskType::User);
        assert_eq!(task.execution_debug_snapshot().syscall_number, u64::MAX);
        let pc = usize::MAX - 0xfff;
        task.record_observed_pc(pc as u64, true);
        task.record_syscall_entry(u32::MAX as usize, pc);
        task.record_syscall_exit();
        let snapshot = task.execution_debug_snapshot();
        assert_eq!(snapshot.observed_pc, pc as u64);
        assert_eq!(snapshot.syscall_pc, pc as u64);
        assert_eq!(snapshot.syscall_number, u32::MAX as u64);
        assert!(!snapshot.syscall_active);
    }

    #[test_case]
    fn test_cpu_hog_sampling_reports_only_near_full_runtime_windows() {
        const MS: u64 = 1_000_000;
        let task = Task::new("CpuHog".to_string(), 1, TaskType::User);

        task.record_observed_pc(0x1000, false);
        task.record_syscall_entry(20, 0x0ffc);
        assert!(task.sample_cpu_hog(1).is_none());

        task.start_cpu_accounting(1);
        task.stop_cpu_accounting(995 * MS + 1);
        task.record_observed_pc(0x1010, false);
        let sample = task
            .sample_cpu_hog(1_000 * MS + 1)
            .expect("99.5 percent runtime must trigger the CPU-hog diagnostic");
        assert_eq!(sample.usage_per_mille, 995);
        assert_eq!(sample.runtime_ns, 995 * MS);
        assert_eq!(sample.window_ns, 1_000 * MS);
        assert_eq!(sample.start_pc, 0x1000);
        assert_eq!(sample.current_pc, 0x1010);
        assert!(!sample.start_pc_privileged);
        assert!(!sample.current_pc_privileged);
        assert_eq!(sample.last_syscall_number, 20);
        assert_eq!(sample.last_syscall_pc, 0x0ffc);
        assert!(sample.syscall_active);
        assert_eq!(
            task.execution_debug_snapshot(),
            super::TaskExecutionDebugSnapshot {
                observed_pc: 0x1010,
                observed_pc_privileged: false,
                syscall_number: 20,
                syscall_pc: 0x0ffc,
                syscall_active: true,
            }
        );

        task.start_cpu_accounting(1_000 * MS + 1);
        task.stop_cpu_accounting(1_500 * MS + 1);
        task.record_syscall_exit();
        task.record_observed_pc((usize::MAX - 0xfff) as u64, true);
        assert!(task.sample_cpu_hog(2_000 * MS + 1).is_none());
    }

    #[test_case]
    fn test_task_parent_child_relationship() {
        // Reset scheduler state before test
        reset();

        let mut parent_task = super::new_user_task("ParentTask".to_string(), 0);
        parent_task.init();

        let mut child_task = super::new_user_task("ChildTask".to_string(), 0);
        child_task.init();

        // Add tasks to scheduler to allocate IDs
        let parent_id = add_task(parent_task, 0);
        let child_id = add_task(child_task, 0);

        // Adoption updates the child and the parent's list under one protocol.
        let child_task = get_task_by_id(child_id).unwrap();
        let parent_task = get_task_by_id(parent_id).unwrap();
        assert!(parent_task.try_adopt_child(&child_task, None));

        // Verify parent-child relationship
        {
            let child_task = get_task_by_id(child_id).unwrap();
            assert_eq!(child_task.get_parent_id(), Some(parent_id));
        }
        {
            let parent_task = get_task_by_id(parent_id).unwrap();
            assert!(parent_task.get_children().contains(&child_id));
        }

        // Remove child and verify
        {
            let parent_task = get_task_by_id(parent_id).unwrap();
            assert!(parent_task.remove_child(child_id));
            assert!(!parent_task.get_children().contains(&child_id));
        }
    }

    #[test_case]
    fn test_task_reparents_children_to_init_on_exit() {
        reset();

        let mut init_task = super::new_user_task("InitTask".to_string(), 0);
        init_task.init();
        let init_id = add_task(init_task, 0);
        assert_eq!(init_id, INIT_TASK_ID);

        let mut parent_task = super::new_user_task("ParentTask".to_string(), 0);
        parent_task.init();
        let parent_id = add_task(parent_task, 0);

        let mut child_task = super::new_user_task("ChildTask".to_string(), 0);
        child_task.init();
        let child_id = add_task(child_task, 0);

        let parent = get_task_by_id(parent_id).unwrap();
        let child = get_task_by_id(child_id).unwrap();
        assert!(parent.try_adopt_child(&child, None));

        parent.exit(0);

        let init = get_task_by_id(init_id).unwrap();
        let child = get_task_by_id(child_id).unwrap();
        assert_eq!(child.get_parent_id(), Some(init_id));
        assert!(init.get_children().contains(&child_id));
        assert!(!parent.get_children().contains(&child_id));
    }

    #[test_case]
    fn test_exit_snapshot_rejects_late_child_adoption() {
        reset();

        let mut init_task = super::new_user_task("InitTask".to_string(), 0);
        init_task.init();
        let init_id = add_task(init_task, 0);
        assert_eq!(init_id, INIT_TASK_ID);

        let mut parent_task = super::new_user_task("ExitingParent".to_string(), 0);
        parent_task.init();
        let parent_id = add_task(parent_task, 0);

        let mut existing_child = super::new_user_task("ExistingChild".to_string(), 0);
        existing_child.init();
        let existing_child_id = add_task(existing_child, 0);

        let mut late_child = super::new_user_task("LateChild".to_string(), 0);
        late_child.init();
        let late_child_id = add_task(late_child, 0);

        let parent = get_task_by_id(parent_id).unwrap();
        let existing_child = get_task_by_id(existing_child_id).unwrap();
        let late_child = get_task_by_id(late_child_id).unwrap();
        assert!(parent.try_adopt_child(&existing_child, None));

        parent.reparent_children();

        assert_eq!(existing_child.get_parent_id(), Some(init_id));
        assert!(!parent.try_adopt_child(&late_child, None));
        assert_eq!(late_child.get_parent_id(), None);
        assert!(!parent.get_children().contains(&late_child_id));
    }

    #[test_case]
    fn test_reparent_retries_init_when_thread_group_leader_is_exiting() {
        reset();

        let mut init_task = super::new_user_task("InitTask".to_string(), 0);
        init_task.init();
        let init_id = add_task(init_task, 0);

        let mut leader_task = super::new_user_task("Leader".to_string(), 0);
        leader_task.init();
        let leader_id = add_task(leader_task, 0);

        let mut worker_task = super::new_user_task("Worker".to_string(), 0);
        worker_task.init();
        worker_task.set_thread_group_id(leader_id);
        let worker_id = add_task(worker_task, 0);

        let mut child_task = super::new_user_task("Orphan".to_string(), 0);
        child_task.init();
        let child_id = add_task(child_task, 0);

        let leader = get_task_by_id(leader_id).unwrap();
        let worker = get_task_by_id(worker_id).unwrap();
        let child = get_task_by_id(child_id).unwrap();
        assert!(worker.try_adopt_child(&child, None));

        leader.reparent_children();
        assert!(!leader.try_adopt_child(&child, Some(worker_id)));

        worker.reparent_children();

        let init = get_task_by_id(init_id).unwrap();
        assert_eq!(child.get_parent_id(), Some(init_id));
        assert!(init.get_children().contains(&child_id));
        assert!(!leader.get_children().contains(&child_id));
    }

    #[test_case]
    fn test_task_reparents_zombie_children_to_init_on_exit() {
        reset();

        let mut init_task = super::new_user_task("InitTask".to_string(), 0);
        init_task.init();
        let init_id = add_task(init_task, 0);
        assert_eq!(init_id, INIT_TASK_ID);

        let mut parent_task = super::new_user_task("ParentTask".to_string(), 0);
        parent_task.init();
        let parent_id = add_task(parent_task, 0);

        let mut child_task = super::new_user_task("ChildTask".to_string(), 0);
        child_task.init();
        let child_id = add_task(child_task, 0);

        let parent = get_task_by_id(parent_id).unwrap();
        let child = get_task_by_id(child_id).unwrap();
        assert!(parent.try_adopt_child(&child, None));
        child.set_exit_status(7);
        child.set_state(TaskState::Zombie);
        finalize_zombie(child_id, Some(parent_id));

        parent.exit(0);

        let init = get_task_by_id(init_id).unwrap();
        let child = get_task_by_id(child_id).unwrap();
        assert_eq!(child.get_parent_id(), Some(init_id));
        assert_eq!(child.get_state(), TaskState::Zombie);
        assert!(init.get_children().contains(&child_id));

        match init.wait(child_id) {
            Ok(status) => assert_eq!(status, 7),
            Err(error) => panic!("wait failed: {:?}", error),
        }
        assert!(get_task_by_id(child_id).is_none());
    }

    #[test_case]
    fn test_task_session_and_process_group_defaults() {
        reset();

        let mut task = super::new_user_task("SessionDefaults".to_string(), 0);
        task.init();
        let task_id = add_task(task, 0);

        let task = get_task_by_id(task_id).unwrap();
        assert_eq!(task.get_session_id(), task_id);
        assert_eq!(task.get_process_group_id(), task_id);
        assert_eq!(task.get_task_group_id(), task_id);
        assert!(task.is_session_leader());
        assert!(task.get_controlling_tty().is_none());
    }

    #[test_case]
    fn test_clone_inherits_session_and_process_group() {
        reset();

        let mut parent = super::new_user_task("SessionParent".to_string(), 0);
        parent.init();
        let parent_id = add_task(parent, 0);

        let parent = get_task_by_id(parent_id).unwrap();
        let child = parent.clone_task(CloneFlags::default()).unwrap();
        let child_id = add_task(child, 0);

        let child = get_task_by_id(child_id).unwrap();
        assert_eq!(child.get_session_id(), parent.get_session_id());
        assert_eq!(child.get_process_group_id(), parent.get_process_group_id());
        assert_eq!(child.get_task_group_id(), parent.get_process_group_id());
        assert!(!child.is_session_leader());
        assert!(child.get_controlling_tty().is_none());
    }

    #[test_case]
    fn test_clone_does_not_inherit_deadline_reservation() {
        reset();

        let parent = super::new_user_task("DeadlineParent".to_string(), 0);
        parent.init();
        let parent_id = add_task(parent, 0);
        let parent = get_task_by_id(parent_id).unwrap();
        {
            let mut state = parent.deadline.lock();
            state.params = Some(TaskDeadlineParams {
                runtime_ns: 5,
                deadline_ns: 20,
                period_ns: 20,
            });
            state.remaining_ns = 5;
            state.absolute_deadline_ns = 20;
            state.next_replenishment_ns = 20;
            state.cpu_id = 0;
        }

        let child = parent.clone_task(CloneFlags::default()).unwrap();
        assert!(!child.deadline_enabled());
        assert!(child.deadline_snapshot().is_none());

        crate::sched::scheduler::release_task_deadline(&parent);
    }

    #[test_case]
    fn test_fork_clone_becomes_new_thread_group_leader() {
        reset();

        let mut parent = super::new_user_task("ThreadGroupParent".to_string(), 0);
        parent.init();
        let parent_id = add_task(parent, 0);

        let parent = get_task_by_id(parent_id).unwrap();
        parent.set_exit_status_policy(ExitStatusPolicy::Discard);
        let child = parent.clone_task(CloneFlags::default()).unwrap();
        assert_eq!(child.thread_group_id, 0);
        assert_eq!(child.exit_status_policy(), ExitStatusPolicy::Retain);

        let child_id = add_task(child, 0);
        let child = get_task_by_id(child_id).unwrap();
        assert_eq!(child.get_thread_group_id(), child_id);
    }

    #[test_case]
    fn test_thread_clone_inherits_thread_group() {
        reset();

        let mut parent = super::new_user_task("ThreadGroupParent".to_string(), 0);
        parent.init();
        let parent_id = add_task(parent, 0);

        let parent = get_task_by_id(parent_id).unwrap();
        let mut flags = CloneFlags::default();
        flags.set(CloneFlagsDef::Thread);
        let child = parent.clone_task(flags).unwrap();
        assert_eq!(child.get_thread_group_id(), parent.get_thread_group_id());

        let child_id = add_task(child, 0);
        let child = get_task_by_id(child_id).unwrap();
        assert_eq!(child.get_thread_group_id(), parent.get_thread_group_id());
    }

    #[test_case]
    fn reclaim_preference_is_shared_by_threads_and_snapshotted_by_fork_and_exec() {
        use crate::shield::identity::{Identities, Principal};

        reset();
        let mut parent = super::new_user_task("ReclaimParent".to_string(), 0);
        parent.init();
        let parent_id = add_task(parent, 0);
        let parent = get_task_by_id(parent_id).unwrap();
        {
            let mut credentials = parent.credentials.write();
            credentials
                .set_principals(Identities::all(Principal(1000)))
                .unwrap();
            credentials.set_authority(0, 0).unwrap();
            parent
                .reclaim_preference
                .write()
                .update(
                    crate::task::reclaim_preference::DEFAULT_PROTECTION - 250,
                    &credentials,
                    Principal(1000),
                )
                .unwrap();
        }

        let fork = parent.clone_task(CloneFlags::default()).unwrap();
        assert!(!Arc::ptr_eq(
            &parent.reclaim_preference,
            &fork.reclaim_preference
        ));
        assert_eq!(
            fork.reclaim_preference.read().protection(),
            crate::task::reclaim_preference::DEFAULT_PROTECTION - 250
        );

        let mut flags = CloneFlags::default();
        flags.set(CloneFlagsDef::Thread);
        let thread = parent.clone_task(flags).unwrap();
        assert!(Arc::ptr_eq(
            &parent.reclaim_preference,
            &thread.reclaim_preference
        ));
        {
            let credentials = parent.credentials.read();
            thread
                .reclaim_preference
                .write()
                .update(
                    crate::task::reclaim_preference::DEFAULT_PROTECTION - 400,
                    &credentials,
                    Principal(1000),
                )
                .unwrap();
        }
        assert_eq!(
            parent.reclaim_preference.read().protection(),
            crate::task::reclaim_preference::DEFAULT_PROTECTION - 400
        );
        assert_eq!(
            fork.reclaim_preference.read().protection(),
            crate::task::reclaim_preference::DEFAULT_PROTECTION - 250
        );

        let image = parent.new_exec_image();
        assert!(!Arc::ptr_eq(
            &parent.reclaim_preference,
            &image.reclaim_preference
        ));
        assert_eq!(
            image.reclaim_preference.read().protection(),
            crate::task::reclaim_preference::DEFAULT_PROTECTION - 400
        );
        assert_eq!(
            image.reclaim_preference.read().protection_ceiling(),
            parent.reclaim_preference.read().protection_ceiling()
        );
        drop(image);
        drop(thread);
        drop(fork);
        drop(parent);
        reset();
    }

    #[test_case]
    fn test_waitable_child_does_not_depend_on_scheduler_queue() {
        use crate::sched::scheduler::register_task;

        reset();
        register_online_cpu(0);
        let parent_id = register_task(super::new_user_task("WaitParent".to_string(), 0));
        let parent = get_task_by_id(parent_id).unwrap();
        let child_id = register_task(parent.clone_task(CloneFlags::default()).unwrap());
        let child = get_task_by_id(child_id).unwrap();
        assert!(parent.adopt_registered_process_child(&child));

        // Model the dispatch gap: the child is registered and owned, but has
        // not been put on a ready/blocked/zombie queue or current-CPU slot.
        assert!(!crate::sched::scheduler::get_all_task_ids().contains(&child_id));
        assert!(get_waitable_process_children(&parent).contains(&child_id));
        assert_eq!(
            get_thread_group_wait_owner(&parent, child_id)
                .unwrap()
                .get_id(),
            parent_id
        );
        child.set_exit_status(0);
        child.set_state(TaskState::Zombie);
        assert!(matches!(parent.wait(child_id), Ok(0)));
    }

    #[test_case]
    fn test_process_child_created_by_worker_is_waitable_by_group_leader() {
        reset();

        let mut init = super::new_user_task("Init".to_string(), 0);
        init.init();
        assert_eq!(add_task(init, 0), INIT_TASK_ID);

        let mut leader = super::new_user_task("ProcessLeader".to_string(), 0);
        leader.init();
        let leader_id = add_task(leader, 0);
        let leader = get_task_by_id(leader_id).unwrap();

        let mut thread_flags = CloneFlags::default();
        thread_flags.set(CloneFlagsDef::Thread);
        let worker = leader.clone_task(thread_flags).unwrap();
        let worker_id = add_task(worker, 0);
        let worker = get_task_by_id(worker_id).unwrap();
        assert!(leader.adopt_registered_child(&worker));

        let child = worker.clone_task(CloneFlags::default()).unwrap();
        let child_id = add_task(child, 0);
        let child = get_task_by_id(child_id).unwrap();

        assert!(worker.adopt_registered_process_child(&child));
        assert_eq!(child.get_parent_id(), Some(leader_id));
        assert_eq!(child.get_parent_thread_group_id(), Some(leader_id));
        assert!(leader.get_children().contains(&child_id));
        assert!(!worker.get_children().contains(&child_id));

        child.set_exit_status(0);
        child.set_state(TaskState::Zombie);
        finalize_zombie(child_id, Some(leader_id));
        match leader.wait(child_id) {
            Ok(status) => assert_eq!(status, 0),
            Err(error) => panic!("wait failed: {:?}", error),
        }
        assert!(get_task_by_id(child_id).is_none());
    }

    #[test_case]
    fn test_vm_sharing_process_child_uses_group_wait_set() {
        reset();
        register_online_cpu(0);

        let mut init = super::new_user_task("Init".to_string(), 0);
        init.init();
        assert_eq!(add_task(init, 0), INIT_TASK_ID);

        let mut leader = super::new_user_task("VmProcessLeader".to_string(), 0);
        leader.init();
        let leader_id = add_task(leader, 0);
        let leader = get_task_by_id(leader_id).unwrap();

        let mut thread_flags = CloneFlags::default();
        thread_flags.set(CloneFlagsDef::Thread);
        let worker = leader.clone_task(thread_flags).unwrap();
        let worker_id = add_task(worker, 0);
        let worker = get_task_by_id(worker_id).unwrap();
        assert!(leader.adopt_registered_child(&worker));

        let mut process_flags = CloneFlags::default();
        process_flags.set(CloneFlagsDef::Vm);
        let child = worker.clone_task(process_flags).unwrap();
        let child_id = add_task(child, 0);
        let child = get_task_by_id(child_id).unwrap();
        assert_eq!(child.get_thread_group_id(), child_id);
        assert!(worker.adopt_registered_process_child(&child));
        assert_eq!(child.get_parent_id(), Some(leader_id));
        assert!(get_waitable_process_children(&worker).contains(&child_id));
    }

    #[test_case]
    fn test_worker_waitpid_uses_thread_group_leader_wait_set() {
        reset();
        register_online_cpu(0);

        let mut init = super::new_user_task("Init".to_string(), 0);
        init.init();
        assert_eq!(add_task(init, 0), INIT_TASK_ID);

        let mut leader = super::new_user_task("WaitLeader".to_string(), 0);
        leader.init();
        let leader_id = add_task(leader, 0);
        let leader = get_task_by_id(leader_id).unwrap();

        let mut thread_flags = CloneFlags::default();
        thread_flags.set(CloneFlagsDef::Thread);
        let worker = leader.clone_task(thread_flags).unwrap();
        let worker_id = add_task(worker, 0);
        let worker = get_task_by_id(worker_id).unwrap();
        assert!(leader.adopt_registered_child(&worker));

        let mut child = super::new_user_task("WorkerProcessChild".to_string(), 0);
        child.init();
        let child_id = add_task(child, 0);
        let child = get_task_by_id(child_id).unwrap();
        assert!(worker.adopt_registered_process_child(&child));

        let wait_owner = get_thread_group_wait_owner(&worker, child_id).unwrap();
        assert_eq!(wait_owner.get_id(), leader_id);
        assert!(wait_owner.get_children().contains(&child_id));
        assert!(!worker.get_children().contains(&child_id));
        assert!(get_waitable_process_children(&worker).contains(&child_id));

        child.set_exit_status(23);
        child.set_state(TaskState::Zombie);
        finalize_zombie(child_id, Some(leader_id));
        match wait_owner.wait(child_id) {
            Ok(status) => assert_eq!(status, 23),
            Err(error) => panic!("wait failed: {:?}", error),
        }
        assert!(get_task_by_id(child_id).is_none());
    }

    #[test_case]
    fn test_thread_child_remains_joinable_by_specific_pid() {
        reset();
        register_online_cpu(0);

        let mut init = super::new_user_task("Init".to_string(), 0);
        init.init();
        assert_eq!(add_task(init, 0), INIT_TASK_ID);

        let mut leader = super::new_user_task("ThreadJoinLeader".to_string(), 0);
        leader.init();
        let leader_id = add_task(leader, 0);
        let leader = get_task_by_id(leader_id).unwrap();

        let mut thread_flags = CloneFlags::default();
        thread_flags.set(CloneFlagsDef::Thread);
        let worker = leader.clone_task(thread_flags).unwrap();
        let worker_id = add_task(worker, 0);
        let worker = get_task_by_id(worker_id).unwrap();
        assert!(leader.adopt_registered_child(&worker));

        let thread_child = worker.clone_task(thread_flags).unwrap();
        let thread_child_id = add_task(thread_child, 0);
        let thread_child = get_task_by_id(thread_child_id).unwrap();
        assert!(worker.adopt_registered_child(&thread_child));
        assert_eq!(thread_child.get_parent_id(), Some(worker_id));

        let wait_owner = get_thread_group_wait_owner(&leader, thread_child_id).unwrap();
        assert_eq!(wait_owner.get_id(), worker_id);
        assert!(!get_waitable_process_children(&leader).contains(&thread_child_id));
        assert_eq!(thread_child.exit_status_policy(), ExitStatusPolicy::Retain);

        thread_child.exit(17);
        assert_eq!(thread_child.get_state(), TaskState::Zombie);
        assert_eq!(thread_child.get_exit_status(), Some(17));
        match wait_owner.wait(thread_child_id) {
            Ok(status) => assert_eq!(status, 17),
            Err(error) => panic!("thread join failed: {:?}", error),
        }
        assert!(get_task_by_id(thread_child_id).is_none());
    }

    #[test_case]
    fn test_exit_group_from_non_leader_makes_leader_waitable() {
        reset();
        register_online_cpu(0);

        let mut parent = super::new_user_task("WaitParent".to_string(), 0);
        parent.init();
        let parent_id = add_task(parent, 0);

        let mut leader = super::new_user_task("ProcessLeader".to_string(), 0);
        leader.init();
        let leader_id = add_task(leader, 0);

        let parent = get_task_by_id(parent_id).unwrap();
        let leader = get_task_by_id(leader_id).unwrap();
        assert!(parent.try_adopt_child(&leader, None));

        let mut flags = CloneFlags::default();
        flags.set(CloneFlagsDef::Thread);
        let worker = leader.clone_task(flags).unwrap();
        let late_worker = leader.clone_task(flags).unwrap();
        let worker_id = add_task(worker, 0);

        let worker = get_task_by_id(worker_id).unwrap();
        worker.mark_signal_termination(2);
        worker.exit_group(130);

        let leader = get_task_by_id(leader_id).unwrap();
        assert!(crate::sched::scheduler::try_register_task(late_worker).is_err());
        leader.exit_group(132);
        assert_eq!(leader.termination_signal(), Some(2));
        assert_eq!(leader.get_state(), TaskState::Zombie);
        assert_eq!(worker.get_state(), TaskState::Terminated);
        assert!(get_task_by_id(worker_id).is_none());

        match parent.wait(leader_id) {
            Ok(status) => assert_eq!(status, 130),
            Err(error) => panic!("wait failed: {:?}", error),
        }
        assert!(get_task_by_id(leader_id).is_none());
    }

    #[test_case]
    fn test_create_session_requires_non_process_group_leader() {
        reset();

        let mut task = super::new_user_task("SetsidTask".to_string(), 0);
        task.init();
        let task_id = add_task(task, 0);

        let task = get_task_by_id(task_id).unwrap();
        assert!(task.create_session().is_err());

        task.set_process_group_id(task_id + 1);
        assert_eq!(task.create_session(), Ok(task_id));
        assert_eq!(task.get_session_id(), task_id);
        assert_eq!(task.get_process_group_id(), task_id);
        assert!(task.is_session_leader());
        assert!(task.get_controlling_tty().is_none());
    }

    #[test_case]
    fn test_stop_report_latches_once_with_its_signal() {
        let mut task = super::new_user_task("StopReportTask".to_string(), 0);
        task.init();

        assert_eq!(task.take_stop_report(), None);

        task.mark_stopped(20);
        assert_eq!(task.take_stop_report(), Some(20));
        assert_eq!(task.take_stop_report(), None);

        // A later stop is reported again, with its own signal.
        task.mark_stopped(19);
        assert_eq!(task.take_stop_report(), Some(19));

        task.clear_stopped();
        assert_eq!(task.take_stop_report(), None);
    }

    #[test_case]
    fn test_exit_outcome_separates_status_from_signal() {
        let task = super::new_user_task("ExitOutcomeTask".to_string(), 0);
        assert_eq!(task.exit_outcome(127), super::WaitOutcome::Exited(127));
        assert_eq!(task.exit_outcome(137), super::WaitOutcome::Exited(137));
        task.mark_signal_termination(9);
        assert_eq!(task.exit_outcome(137), super::WaitOutcome::Signaled(9));
    }

    #[test_case]
    fn test_task_exit_status() {
        let mut task = super::new_user_task("TaskWithExitStatus".to_string(), 0);
        task.init();

        // Verify initial exit status is None
        assert_eq!(task.get_exit_status(), None);

        // Set and verify exit status
        task.set_exit_status(0);
        assert_eq!(task.get_exit_status(), Some(0));

        task.set_exit_status(1);
        assert_eq!(task.get_exit_status(), Some(1));
    }

    #[test_case]
    fn test_clone_task_memory_copy() {
        // Reset scheduler state before test
        reset();

        let mut parent_task = super::new_user_task("ParentTask".to_string(), 0);
        parent_task.init();

        // Allocate some memory pages for the parent task
        let vaddr = 0x1000;
        let num_pages = 2;
        let mmap = parent_task.allocate_data_pages(vaddr, num_pages).unwrap();

        // Save the physical address and permissions before adding to scheduler
        let parent_paddr = mmap.pmarea.start;
        let parent_vaddr_start = mmap.vmarea.start;
        let parent_vaddr_end = mmap.vmarea.end;
        let parent_perms = mmap.permissions;

        // Write test data to parent's memory
        let test_data: [u8; 8] = [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0];
        unsafe {
            let dst_ptr = phys_to_virt(mmap.pmarea.start) as *mut u8;
            core::ptr::copy_nonoverlapping(test_data.as_ptr(), dst_ptr, test_data.len());
        }

        // Get parent memory map count before cloning
        let parent_memmap_count = parent_task.vm_manager.memmap_len();

        // Cloning an unpublished task must not require a scheduler ID.
        assert_eq!(parent_task.registered_id(), None);
        let child_task = parent_task.clone_task(CloneFlags::default()).unwrap();
        assert_eq!(child_task.registered_id(), None);

        // For fork-like clones (no CLONE_VM), brk must NOT be shared.
        assert!(
            !Arc::ptr_eq(&child_task.brk, &parent_task.brk),
            "Child should not share brk with parent unless CLONE_VM is set"
        );
        assert!(
            !Arc::ptr_eq(&child_task.brk_transaction, &parent_task.brk_transaction),
            "Fork-style children must own an independent brk transaction lock"
        );
        assert!(
            !Arc::ptr_eq(&child_task.data_size, &parent_task.data_size),
            "Fork-style children must own independent data-size accounting"
        );
        assert!(
            !Arc::ptr_eq(&child_task.page_allocations, &parent_task.page_allocations),
            "Fork-style children must own independent contiguous backing"
        );
        assert!(
            !Arc::ptr_eq(&child_task.task_pages, &parent_task.task_pages),
            "Fork-style children must own independent non-contiguous backing"
        );

        // Get child memory map count after cloning
        let child_memmap_count = child_task.vm_manager.memmap_len();

        // Verify that the number of memory maps are identical
        assert_eq!(
            child_memmap_count, parent_memmap_count,
            "Child should have the same number of memory maps as parent: child={}, parent={}",
            child_memmap_count, parent_memmap_count
        );

        // Save values that will be needed after add_task
        let parent_pc = parent_task.vcpu.lock().get_pc();
        let parent_entry = parent_task.entry;
        let parent_state = parent_task.state.load(Ordering::SeqCst);
        let child_pc = child_task.vcpu.lock().get_pc();
        let child_entry = child_task.entry;
        let child_state = child_task.state.load(Ordering::SeqCst);

        // Add both tasks to scheduler to establish parent-child relationship
        let parent_id = add_task(parent_task, 0);
        let child_id = add_task(child_task, 0);

        // Establish parent-child relationship through the synchronized protocol.
        let child = get_task_by_id(child_id).unwrap();
        let parent = get_task_by_id(parent_id).unwrap();
        assert!(parent.try_adopt_child(&child, None));

        // Verify parent-child relationship was established (in separate scopes)
        {
            let child = get_task_by_id(child_id).unwrap();
            assert_eq!(child.get_parent_id(), Some(parent_id));
        }
        {
            let parent = get_task_by_id(parent_id).unwrap();
            assert!(parent.get_children().contains(&child_id));
        }

        // Get references for further verification (in separate scopes)
        let child_stack_size = {
            let child = get_task_by_id(child_id).unwrap();
            child.stack_size.load(Ordering::SeqCst)
        };
        let child_data_size = {
            let child = get_task_by_id(child_id).unwrap();
            child.data_size.load(Ordering::SeqCst)
        };
        let child_text_size = {
            let child = get_task_by_id(child_id).unwrap();
            child.text_size.load(Ordering::SeqCst)
        };
        let parent_stack_size = {
            let parent = get_task_by_id(parent_id).unwrap();
            parent.stack_size.load(Ordering::SeqCst)
        };
        let parent_data_size = {
            let parent = get_task_by_id(parent_id).unwrap();
            parent.data_size.load(Ordering::SeqCst)
        };
        let parent_text_size = {
            let parent = get_task_by_id(parent_id).unwrap();
            parent.text_size.load(Ordering::SeqCst)
        };

        // Verify memory sizes were copied
        assert_eq!(child_stack_size, parent_stack_size);
        assert_eq!(child_data_size, parent_data_size);
        assert_eq!(child_text_size, parent_text_size);

        // Find the corresponding memory maps that match our test allocation.
        let parent_mmap_after_fork = {
            let mut found = None;
            let parent = get_task_by_id(parent_id).unwrap();
            parent.vm_manager.with_memmaps(|mm| {
                for m in mm.values() {
                    if m.vmarea.start == vaddr
                        && m.vmarea.end == vaddr + num_pages * crate::environment::PAGE_SIZE - 1
                    {
                        found = Some(m.clone());
                        break;
                    }
                }
            });
            found.expect("Test memory map not found in parent task")
        };
        let child_mmap = {
            let mut found = None;
            let child = get_task_by_id(child_id).unwrap();
            child.vm_manager.with_memmaps(|mm| {
                for m in mm.values() {
                    if m.vmarea.start == vaddr
                        && m.vmarea.end == vaddr + num_pages * crate::environment::PAGE_SIZE - 1
                    {
                        found = Some(m.clone());
                        break;
                    }
                }
            });
            found.expect("Test memory map not found in child task")
        };

        // Verify the virtual memory ranges match
        assert_eq!(child_mmap.vmarea.start, parent_vaddr_start);
        assert_eq!(child_mmap.vmarea.end, parent_vaddr_end);
        assert_eq!(child_mmap.permissions, parent_perms);
        assert_eq!(parent_mmap_after_fork.pmarea.start, 0);
        assert!(parent_mmap_after_fork.owner.is_some());
        assert_eq!(child_mmap.pmarea.start, 0);
        assert!(child_mmap.owner.is_some());

        use crate::object::capability::memory_mapping::{AccessKind, AccessOp};
        let parent = get_task_by_id(parent_id).unwrap();
        let child = get_task_by_id(child_id).unwrap();
        parent
            .vm_manager
            .lazy_map_page_with(AccessKind {
                op: AccessOp::Load,
                vaddr,
                size: None,
            })
            .unwrap();
        child
            .vm_manager
            .lazy_map_page_with(AccessKind {
                op: AccessOp::Load,
                vaddr,
                size: None,
            })
            .unwrap();

        assert_eq!(
            parent.vm_manager.translate_to_phys(vaddr),
            Some(parent_paddr)
        );
        assert_eq!(
            child.vm_manager.translate_to_phys(vaddr),
            Some(parent_paddr)
        );

        child
            .vm_manager
            .lazy_map_page_with(AccessKind {
                op: AccessOp::Store,
                vaddr,
                size: None,
            })
            .unwrap();
        let child_private_paddr = child.vm_manager.translate_to_phys(vaddr).unwrap();
        assert_ne!(
            child_private_paddr, parent_paddr,
            "Child store fault should allocate a private page"
        );

        // Verify that modifying child's private page doesn't affect parent's COW backing.
        unsafe {
            let parent_ptr = phys_to_virt(mmap.pmarea.start) as *mut u8;
            let original_value = *parent_ptr;

            let child_ptr = phys_to_virt(child_private_paddr) as *mut u8;
            *child_ptr = 0xFF;

            let parent_first_byte = *parent_ptr;
            assert_eq!(
                parent_first_byte, original_value,
                "Child private write should not modify parent backing"
            );
        }

        // Verify register states were copied
        assert_eq!(child_pc, parent_pc);

        // Verify entry point was copied
        assert_eq!(child_entry, parent_entry);

        // Verify state was copied
        assert_eq!(child_state, parent_state);

        let child_private_mmap = child.vm_manager.search_memory_map(vaddr).unwrap();
        assert_eq!(child_private_mmap.pmarea.start, child_private_paddr);
        assert!(child_private_mmap.owner.is_none());
        assert!(
            child
                .page_allocations
                .read()
                .iter()
                .any(|alloc| { alloc.as_paddr() == child_private_paddr && alloc.len() == 1 }),
            "Child COW private page should be tracked for reclaim"
        );
    }

    #[test_case]
    fn test_clone_task_stack_copy() {
        // Reset scheduler state before test
        reset();

        let mut parent_task = super::new_user_task("ParentWithStack".to_string(), 0);
        parent_task.init();

        // Find the stack memory map in parent
        let stack_mmap = {
            let mut found = None;
            parent_task.vm_manager.with_memmaps(|mm| {
                for mmap in mm.values() {
                    // Stack should be near USER_STACK_END and have stack permissions
                    use crate::vm::vmem::VirtualMemoryRegion;
                    if mmap.vmarea.end == crate::environment::USER_STACK_END - 1
                        && mmap.permissions == VirtualMemoryRegion::Stack.default_permissions()
                    {
                        found = Some(mmap.clone());
                        break;
                    }
                }
            });
            found.expect("Stack memory map not found in parent task")
        };

        let stack_data_vaddr = stack_mmap.vmarea.start + crate::environment::PAGE_SIZE;

        // Write test data to parent's stack before clone. At this point the
        // parent owns the physical stack allocation directly.
        let stack_test_data: [u8; 16] = [
            0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
            0x99, 0x00,
        ];
        unsafe {
            let stack_ptr =
                phys_to_virt(stack_mmap.pmarea.start + crate::environment::PAGE_SIZE as u64)
                    as *mut u8;
            core::ptr::copy_nonoverlapping(
                stack_test_data.as_ptr(),
                stack_ptr,
                stack_test_data.len(),
            );
        }

        // Clone the parent task
        let child_task = parent_task.clone_task(CloneFlags::default()).unwrap();

        // Find the corresponding stack memory map in child
        let child_stack_mmap = {
            let mut found = None;
            child_task.vm_manager.with_memmaps(|mm| {
                for mmap in mm.values() {
                    use crate::vm::vmem::VirtualMemoryRegion;
                    if mmap.vmarea.start == stack_mmap.vmarea.start
                        && mmap.vmarea.end == stack_mmap.vmarea.end
                        && mmap.permissions == VirtualMemoryRegion::Stack.default_permissions()
                    {
                        found = Some(mmap.clone());
                        break;
                    }
                }
            });
            found.expect("Stack memory map not found in child task")
        };

        // Fork converts private stack pages to a COW owner. Reads in parent and
        // child should resolve to the same backing page until one side stores.
        let parent_shared_paddr = parent_task
            .vm_manager
            .translate_to_phys(stack_data_vaddr)
            .expect("Parent stack COW backing not resolved");
        let child_shared_paddr = child_task
            .vm_manager
            .translate_to_phys(stack_data_vaddr)
            .expect("Child stack COW backing not resolved");
        assert_eq!(
            parent_shared_paddr, child_shared_paddr,
            "Parent and child should share stack backing before a COW store"
        );
        assert_eq!(
            child_stack_mmap.pmarea.start, 0,
            "Child COW stack map should not expose a direct physical range"
        );
        assert!(
            child_stack_mmap.owner.is_some(),
            "Child COW stack map should keep an owner for fault resolution"
        );

        // Verify that stack content is visible through the COW backing.
        unsafe {
            let parent_stack_ptr = phys_to_virt(parent_shared_paddr) as *const u8;
            let child_stack_ptr = phys_to_virt(child_shared_paddr) as *const u8;

            // Check that the stack data content is identical
            for i in 0..stack_test_data.len() {
                let parent_byte = *parent_stack_ptr.offset(i as isize);
                let child_byte = *child_stack_ptr.offset(i as isize);
                assert_eq!(
                    parent_byte, child_byte,
                    "Stack data mismatch at offset {}: parent={:#x}, child={:#x}",
                    i, parent_byte, child_byte
                );
            }
        }

        // Verify that modifying parent's stack triggers COW and doesn't affect child's stack.
        let parent_private_paddr = parent_task
            .vm_manager
            .translate_to_phys_with_access(stack_data_vaddr, AccessOp::Store)
            .expect("Parent stack store COW did not allocate a private page");
        assert_ne!(
            parent_private_paddr, child_shared_paddr,
            "Parent store should allocate a private stack page"
        );

        unsafe {
            let parent_stack_ptr = phys_to_virt(parent_private_paddr) as *mut u8;
            let original_value = *parent_stack_ptr;
            *parent_stack_ptr = 0xFE; // Modify first byte in parent stack

            let child_stack_paddr = child_task
                .vm_manager
                .translate_to_phys(stack_data_vaddr)
                .expect("Child stack backing disappeared after parent COW");
            let child_stack_ptr = phys_to_virt(child_stack_paddr) as *const u8;
            let child_first_byte = *child_stack_ptr;

            // Child's first byte should still be the original value
            assert_eq!(
                child_first_byte, original_value,
                "Child stack should be independent from parent stack"
            );
        }

        // Verify stack sizes match
        assert_eq!(
            child_task.stack_size.load(Ordering::SeqCst),
            parent_task.stack_size.load(Ordering::SeqCst),
            "Child and parent should have the same stack size"
        );
    }

    #[test_case]
    fn test_clone_task_shared_memory() {
        // Reset scheduler state before test
        reset();

        use crate::environment::PAGE_SIZE;
        use crate::mem::page::allocate_raw_pages;
        use crate::vm::vmem::{MemoryArea, VirtualMemoryMap, VirtualMemoryPermission};

        let mut parent_task = super::new_user_task("ParentWithShared".to_string(), 0);
        parent_task.init();

        // Manually add a shared memory region to test sharing behavior
        let shared_vaddr = 0x5000;
        let num_pages = 1;
        let pages = allocate_raw_pages(num_pages);
        let paddr = virt_to_phys(pages as usize);

        let shared_mmap = VirtualMemoryMap {
            pmarea: crate::vm::vmem::PhysicalMemoryArea {
                start: paddr,
                end: paddr + PAGE_SIZE as u64 - 1,
            },
            vmarea: MemoryArea {
                start: shared_vaddr,
                end: shared_vaddr + PAGE_SIZE - 1,
            },
            vm_start: shared_vaddr,
            mapping_origin: crate::vm::vmem::MappingOrigin::new(),
            maximum_permissions: usize::MAX,
            permissions: VirtualMemoryPermission::Read as usize
                | VirtualMemoryPermission::Write as usize,
            is_shared: true, // This should be shared between parent and child
            memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
            owner: None,
        };

        // Add shared memory map to parent
        parent_task
            .vm_manager
            .add_memory_map(shared_mmap.clone())
            .unwrap();

        // Write test data to shared memory
        let test_data: [u8; 8] = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x11, 0x22];
        unsafe {
            let shared_ptr = phys_to_virt(paddr) as *mut u8;
            core::ptr::copy_nonoverlapping(test_data.as_ptr(), shared_ptr, test_data.len());
        }

        // Clone the parent task
        let child_task = parent_task.clone_task(CloneFlags::default()).unwrap();

        // Find the shared memory map in child
        let child_shared_mmap = {
            let mut found = None;
            child_task.vm_manager.with_memmaps(|mm| {
                for mmap in mm.values() {
                    if mmap.vmarea.start == shared_vaddr && mmap.is_shared {
                        found = Some(mmap.clone());
                        break;
                    }
                }
            });
            found.expect("Shared memory map not found in child task")
        };

        // Verify that the physical addresses are the same (shared memory)
        assert_eq!(
            child_shared_mmap.pmarea.start, shared_mmap.pmarea.start,
            "Shared memory should have the same physical address in parent and child"
        );

        // Verify that the virtual addresses are the same
        assert_eq!(child_shared_mmap.vmarea.start, shared_mmap.vmarea.start);
        assert_eq!(child_shared_mmap.vmarea.end, shared_mmap.vmarea.end);

        // Verify that is_shared flag is preserved
        assert!(
            child_shared_mmap.is_shared,
            "Shared memory should remain marked as shared"
        );

        // Verify that modifying shared memory from child affects parent
        unsafe {
            let child_shared_ptr = phys_to_virt(child_shared_mmap.pmarea.start) as *mut u8;
            let original_value = *child_shared_ptr;
            *child_shared_ptr = 0xFF; // Modify first byte through child reference

            let parent_shared_ptr = phys_to_virt(shared_mmap.pmarea.start) as *const u8;
            let parent_first_byte = *parent_shared_ptr;

            // Parent should see the change made by child (shared memory)
            assert_eq!(
                parent_first_byte, 0xFF,
                "Parent should see changes made through child's shared memory reference"
            );

            // Restore original value
            *child_shared_ptr = original_value;
        }

        // Verify that the shared data content is accessible from both
        unsafe {
            let child_ptr = phys_to_virt(child_shared_mmap.pmarea.start) as *const u8;
            let parent_ptr = phys_to_virt(shared_mmap.pmarea.start) as *const u8;

            // Check that the data content is identical and accessible from both
            for i in 0..test_data.len() {
                let parent_byte = *parent_ptr.offset(i as isize);
                let child_byte = *child_ptr.offset(i as isize);
                assert_eq!(
                    parent_byte, child_byte,
                    "Shared memory data should be identical from both parent and child views"
                );
            }
        }
    }

    #[test_case]
    fn test_clone_task_notifies_shared_mapping_owner() {
        reset();

        use crate::environment::PAGE_SIZE;
        use crate::vm::vmem::{MemoryArea, VirtualMemoryMap, VirtualMemoryPermission};

        let mut parent = super::new_user_task("ParentWithOwnedShared".to_string(), 0);
        parent.init();

        let owner = Arc::new(MappingCountOwner {
            mappings: AtomicUsize::new(1),
        });
        let owner_ops: Arc<dyn MemoryMappingOps> = owner.clone();
        let shared_vaddr = 0x9000;
        parent
            .vm_manager
            .add_memory_map(VirtualMemoryMap {
                pmarea: crate::vm::vmem::PhysicalMemoryArea {
                    start: 0x8000_0000,
                    end: 0x8000_0000 + PAGE_SIZE as u64 - 1,
                },
                vmarea: MemoryArea {
                    start: shared_vaddr,
                    end: shared_vaddr + PAGE_SIZE - 1,
                },
                vm_start: shared_vaddr,
                mapping_origin: crate::vm::vmem::MappingOrigin::new(),
                maximum_permissions: usize::MAX,
                permissions: VirtualMemoryPermission::Read as usize,
                is_shared: true,
                memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
                owner: Some(owner_ops),
            })
            .unwrap();

        let child = parent.clone_task(CloneFlags::default()).unwrap();
        assert_eq!(
            owner.mappings.load(Ordering::SeqCst),
            2,
            "fork must notify the owner about the child's shared mapping"
        );

        drop(child);
        assert_eq!(
            owner.mappings.load(Ordering::SeqCst),
            1,
            "dropping the child must retain the parent's mapping"
        );
    }

    #[test_case]
    fn test_clone_task_with_clone_vm_shares_address_space() {
        // Reset scheduler state before test
        reset();

        use crate::environment::PAGE_SIZE;

        let mut parent = super::new_user_task("ParentCloneVm".to_string(), 0);
        parent.init();

        // Allocate one page initially in the parent
        let base_vaddr = 0x4000;
        parent.allocate_data_pages(base_vaddr, 1).unwrap();
        let parent_len_before = parent.vm_manager.memmap_len();

        // Clone with CLONE_VM flag (share the address space only)
        let mut flags = super::CloneFlags::new();
        flags.set(super::CloneFlagsDef::Vm);
        let child = parent.clone_task(flags).unwrap();

        // CLONE_VM: brk must be shared because heap lives in the shared address space.
        assert!(
            Arc::ptr_eq(&child.brk, &parent.brk),
            "CLONE_VM tasks must share brk"
        );
        assert!(
            Arc::ptr_eq(&child.brk_transaction, &parent.brk_transaction),
            "CLONE_VM tasks must serialize compound brk updates"
        );
        assert!(
            Arc::ptr_eq(&child.data_size, &parent.data_size),
            "CLONE_VM tasks must share data-size accounting"
        );
        assert!(
            Arc::ptr_eq(&child.page_allocations, &parent.page_allocations),
            "CLONE_VM tasks must share contiguous backing ownership"
        );
        assert!(
            Arc::ptr_eq(&child.task_pages, &parent.task_pages),
            "CLONE_VM tasks must share non-contiguous backing ownership"
        );

        // Indirectly verify that both share the same ASID/address space
        assert_eq!(child.vm_manager.get_asid(), parent.vm_manager.get_asid());
        assert_eq!(child.vm_manager.memmap_len(), parent_len_before);

        // A page allocated by the child belongs to the shared address space,
        // and must remain owned after the child Task is reaped.
        let child_mapping = child
            .allocate_data_pages(base_vaddr + PAGE_SIZE, 1)
            .unwrap();
        let child_paddr = child_mapping.pmarea.start;
        assert_eq!(
            child.vm_manager.memmap_len(),
            parent.vm_manager.memmap_len()
        );
        drop(child);

        assert!(
            parent
                .page_allocations
                .read()
                .iter()
                .any(|allocation| allocation.as_paddr() == child_paddr),
            "reaping a CLONE_VM worker must not free shared address-space backing"
        );
        assert!(
            parent
                .vm_manager
                .search_memory_map(base_vaddr + PAGE_SIZE)
                .is_some(),
            "reaping a CLONE_VM worker must retain its shared mapping"
        );
    }

    #[test_case]
    fn test_process_memory_release_waits_for_last_clone_vm_owner() {
        reset();

        let mut leader = super::new_user_task("ExitGroupLeader".to_string(), 0);
        leader.init();
        leader.allocate_data_pages(0x4000, 1).unwrap();

        let mut flags = super::CloneFlags::new();
        flags.set(super::CloneFlagsDef::Vm);
        flags.set(super::CloneFlagsDef::Thread);
        let worker = leader.clone_task(flags).unwrap();
        let map_count = leader.vm_manager.memmap_len();

        leader.release_process_memory_maps_if_sole_owner();
        assert_eq!(leader.vm_manager.memmap_len(), map_count);

        drop(worker);
        leader.release_process_memory_maps_if_sole_owner();
        assert_eq!(leader.vm_manager.memmap_len(), 0);
    }

    #[test_case]
    fn test_task_namespace_creation() {
        // Reset scheduler state before test
        reset();

        // Create task in root namespace
        let task = super::new_user_task("TestTask".to_string(), 0);
        assert_eq!(task.get_namespace().get_name(), "root");
        assert!(task.get_namespace().is_root());

        // Add task to scheduler to allocate namespace ID
        let task_id = add_task(task, 0);

        // Verify namespace-local ID was allocated
        let ns_id = get_task_by_id(task_id).unwrap().get_namespace_id();
        assert!(ns_id >= 1); // Should start from 1
    }

    #[test_case]
    fn test_task_namespace_inheritance() {
        // Reset scheduler state before test
        reset();

        let mut parent = super::new_user_task("Parent".to_string(), 0);
        parent.init();

        // Clone should inherit parent's namespace
        let child = parent.clone_task(CloneFlags::default()).unwrap();

        // Both should be in same namespace
        assert_eq!(
            parent.get_namespace().get_id(),
            child.get_namespace().get_id()
        );

        // Add both to scheduler to allocate namespace IDs
        let parent_id = add_task(parent, 0);
        let child_id = add_task(child, 0);

        // But should have different namespace-local IDs
        let parent_ns_id = get_task_by_id(parent_id).unwrap().get_namespace_id();
        let child_ns_id = get_task_by_id(child_id).unwrap().get_namespace_id();
        assert_ne!(parent_ns_id, child_ns_id);
    }

    #[test_case]
    fn test_task_namespace_id_allocation() {
        // Reset scheduler state before test
        reset();

        use super::namespace;

        // Create custom namespace
        let custom_ns = namespace::TaskNamespace::new_child(
            namespace::get_root_namespace().clone(),
            "test_ns".to_string(),
        );

        // Create multiple tasks in the same namespace
        let mut task1 = super::Task::new_with_namespace(
            "Task1".to_string(),
            0,
            super::TaskType::User,
            custom_ns.clone(),
        );
        let mut task2 = super::Task::new_with_namespace(
            "Task2".to_string(),
            0,
            super::TaskType::User,
            custom_ns.clone(),
        );
        let mut task3 = super::Task::new_with_namespace(
            "Task3".to_string(),
            0,
            super::TaskType::User,
            custom_ns.clone(),
        );

        // Initialize tasks before adding to scheduler
        task1.init();
        task2.init();
        task3.init();

        // Add tasks to scheduler to allocate IDs
        let id1 = add_task(task1, 0);
        let id2 = add_task(task2, 0);
        let id3 = add_task(task3, 0);

        // All should have sequential namespace-local IDs
        let ns_id1 = get_task_by_id(id1).unwrap().get_namespace_id();
        let ns_id2 = get_task_by_id(id2).unwrap().get_namespace_id();
        let ns_id3 = get_task_by_id(id3).unwrap().get_namespace_id();
        assert_eq!(ns_id1, 1);
        assert_eq!(ns_id2, 2);
        assert_eq!(ns_id3, 3);

        // All should have different global IDs
        assert_ne!(id1, id2);
        assert_ne!(id2, id3);
        assert_ne!(id1, id3);
    }

    #[test_case]
    fn entering_child_namespace_preserves_supervisor_pid_across_exec() {
        reset();
        let mut outer = super::new_user_task("OuterSupervisor".into(), 0);
        outer.init();
        let outer_id = add_task(outer, 0);
        let mut inner = super::new_user_task("InnerInit".into(), 0);
        inner.init();
        let inner_id = add_task(inner, 0);
        let outer = get_task_by_id(outer_id).unwrap();
        let inner = get_task_by_id(inner_id).unwrap();
        assert!(outer.adopt_registered_child(&inner));
        let outer_namespace = outer.get_namespace();
        let supervisor_pid = outer_namespace.resolve_local_id(inner_id).unwrap();
        let child_namespace =
            super::namespace::TaskNamespace::new_child(outer_namespace.clone(), "android".into());
        inner.set_namespace(child_namespace.clone());
        assert_eq!(inner.get_namespace_id(), 1);
        assert_eq!(
            outer_namespace.resolve_local_id(inner_id),
            Some(supervisor_pid)
        );
        assert_eq!(
            outer_namespace.resolve_global_id(supervisor_pid),
            Some(inner_id)
        );
        assert_eq!(child_namespace.resolve_local_id(outer_id), None);
        inner.set_namespace(child_namespace.clone());
        assert_eq!(inner.get_namespace_id(), 1);
        let image = inner.new_exec_image();
        assert!(Arc::ptr_eq(&image.get_namespace(), &child_namespace));
        assert_eq!(image.get_namespace_id(), 1);
        inner.exit(0);
        assert_eq!(outer.wait(inner_id).unwrap(), 0);
    }

    #[test_case]
    fn test_namespace_hierarchy() {
        use super::namespace;

        let root = namespace::get_root_namespace();
        let child_ns = namespace::TaskNamespace::new_child(root.clone(), "child".to_string());
        let grandchild_ns =
            namespace::TaskNamespace::new_child(child_ns.clone(), "grandchild".to_string());

        // Verify hierarchy
        assert!(root.is_root());
        assert!(!child_ns.is_root());
        assert!(!grandchild_ns.is_root());

        // Verify parent relationships
        assert!(child_ns.get_parent().is_some());
        assert_eq!(child_ns.get_parent().unwrap().get_id(), root.get_id());
        assert_eq!(
            grandchild_ns.get_parent().unwrap().get_id(),
            child_ns.get_id()
        );
    }

    #[test_case]
    fn test_all_abis_share_root_namespace_by_default() {
        // Reset scheduler state before test
        reset();

        // Create tasks using default Task::new (which uses root namespace)
        let mut task1 = super::new_user_task("Task1".to_string(), 0);
        let mut task2 = super::new_user_task("Task2".to_string(), 0);
        let mut task3 = super::new_user_task("Task3".to_string(), 0);

        // Initialize tasks before adding to scheduler
        task1.init();
        task2.init();
        task3.init();

        // Add tasks to scheduler to allocate namespace IDs
        let id1 = add_task(task1, 0);
        let id2 = add_task(task2, 0);
        let id3 = add_task(task3, 0);

        // Verify all tasks have valid IDs after being added to scheduler
        assert_ne!(id1, 0, "Task ID should be non-zero after add_task");
        assert_ne!(id2, 0, "Task ID should be non-zero after add_task");
        assert_ne!(id3, 0, "Task ID should be non-zero after add_task");

        // Get namespace IDs to verify (in separate scopes to avoid borrow issues)
        let ns_id1 = get_task_by_id(id1).unwrap().get_namespace_id();
        assert_ne!(ns_id1, 0, "Namespace ID should be non-zero after add_task");

        let ns_id2 = get_task_by_id(id2).unwrap().get_namespace_id();
        assert_ne!(ns_id2, 0, "Namespace ID should be non-zero after add_task");

        let ns_id3 = get_task_by_id(id3).unwrap().get_namespace_id();
        assert_ne!(ns_id3, 0, "Namespace ID should be non-zero after add_task");

        // Verify namespace IDs are unique
        assert_ne!(ns_id1, ns_id2, "Namespace IDs should be unique");
        assert_ne!(ns_id2, ns_id3, "Namespace IDs should be unique");

        // Verify all tasks are in root namespace (in separate scopes)
        {
            let task1 = get_task_by_id(id1).unwrap();
            assert_eq!(task1.get_namespace().get_name(), "root");
        }
        {
            let task2 = get_task_by_id(id2).unwrap();
            assert_eq!(task2.get_namespace().get_name(), "root");
        }
        {
            let task3 = get_task_by_id(id3).unwrap();
            assert_eq!(task3.get_namespace().get_name(), "root");
        }

        // Verify all tasks share the same namespace instance
        let ns1_id = get_task_by_id(id1).unwrap().get_namespace().get_id();
        let ns2_id = get_task_by_id(id2).unwrap().get_namespace().get_id();
        let ns3_id = get_task_by_id(id3).unwrap().get_namespace().get_id();
        assert_eq!(ns1_id, ns2_id, "All tasks should share root namespace");
        assert_eq!(ns2_id, ns3_id, "All tasks should share root namespace");
    }

    #[test_case]
    fn test_task_cpu_affinity_round_trip() {
        let task = Task::new("AffinityTask".to_string(), 0, TaskType::Kernel);

        assert_eq!(task.pinned_cpu(), None);
        assert!(task.cpu_allowed(0));
        task.set_pinned_cpu(Some(3));
        assert_eq!(task.pinned_cpu(), Some(3));
        assert_eq!(task.cpu_affinity_mask(), 1 << 3);
        assert!(task.cpu_allowed(3));
        assert!(!task.cpu_allowed(2));
        task.set_cpu_affinity_mask((1 << 1) | (1 << 3));
        assert_eq!(task.pinned_cpu(), None);
        assert!(task.cpu_allowed(1));
        assert!(task.cpu_allowed(3));
        assert!(!task.cpu_allowed(0));
        task.set_pinned_cpu(None);
        assert_eq!(task.pinned_cpu(), None);
        assert_eq!(task.cpu_affinity_mask(), usize::MAX);
    }

    #[test_case]
    fn test_task_nice_updates_weight_and_clamps() {
        let task = Task::new("NiceTask".to_string(), 0, TaskType::Kernel);

        task.set_nice(-5);
        assert_eq!(task.nice(), -5);
        assert_eq!(task.sched_weight(), super::nice_to_weight(-5));

        task.set_nice(super::SCHED_NICE_MAX + 1);
        assert_eq!(task.nice(), super::SCHED_NICE_MAX);
        assert_eq!(
            task.sched_weight(),
            super::nice_to_weight(super::SCHED_NICE_MAX)
        );

        task.fair_request.update(|request| {
            request.slice_ns = 1_000;
            request.deadline = 2_000;
        });
        task.reset_sched_request();
        assert_eq!(task.sched_slice_ns(), 0);
        assert_eq!(task.sched_deadline(), 0);
    }
}
