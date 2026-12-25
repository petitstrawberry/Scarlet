//! Scheduler module
//!
//! The scheduler module is responsible for scheduling tasks on the CPU.
//! Runnable tasks use a per-CPU EEVDF fair queue. Blocked and zombie tasks use
//! separate FIFO queues to keep them out of the scheduling hot path:
//!
//! - `fair_queue`: Runnable tasks ordered by eligibility and virtual deadline
//! - `blocked_queue`: Tasks waiting for I/O or other events
//! - `zombie_queue`: Finished tasks waiting to be cleaned up
//!
//! This separation avoids unnecessary iteration over blocked/zombie tasks
//! during normal scheduling operations.
//!
//! # TaskPool Ownership
//!
//! The global `TaskPool` stores active tasks in a map keyed by stable global
//! task IDs. User IDs increase from one while kernel IDs decrease from a
//! disjoint high range. IDs are never recycled, so stale bare IDs cannot alias
//! a later task.
//!
//! The pool owns one `Arc<Task>` for every registered task. Lookups clone that
//! handle while holding the pool lock, so callers retain ownership even after a
//! concurrent zombie cleanup removes the task from its slot. Removed handles
//! move to retirement until no lookup owns another `Arc`; only then does the
//! dedicated task-reaper worker drop the task. Stable IDs are never recycled.
//! This makes task lookup safe across CPUs without extending borrowed-reference
//! lifetimes or running `Task::drop` in a lookup context.
//!
//! **IMPORTANT**: Never access `TaskPool::tasks` directly. Always use the
//! provided methods so lookups retain task ownership.

extern crate alloc;

use super::accounting::{Activity, CpuClock};
use crate::sync::counter::SaturatingCounter;
use crate::sync::diagnostic::{DiagnosticRecord, ReportInterval};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicUsize, Ordering};

use alloc::{
    collections::{BTreeMap, BTreeSet, vec_deque::VecDeque},
    string::ToString,
    sync::Arc,
    vec::Vec,
};

use crate::abi::EventProcessOutcome;
use crate::arch::set_next_mode;
use crate::print;
use crate::println;
use crate::sync::{IrqSpinLock, Once};
use crate::{
    arch::{
        Arch, Trapframe, get_cpu, instruction::idle, task_context, trap::user::arch_switch_to_user,
    },
    environment::MAX_NUM_CPUS,
    sync::{CpuLocal, IrqGuard},
    task::{
        CurrentTaskRef, NICE_0_LOAD, SCHED_AFFINITY_KIND_ANY, SCHED_AFFINITY_KIND_MASK,
        SCHED_AFFINITY_KIND_SINGLE, SCHED_NICE_MAX, SCHED_NICE_MIN, SCHED_UTIL_SCALE, Task,
        TaskCorePreference, TaskDeadlineParams, TaskDeadlineSnapshot, TaskDeadlineState, TaskState,
        new_kernel_task, wake_parent_waiters, wake_task_waiters,
    },
    timer::{
        SCHEDULER_ACCOUNTING_QUANTUM_NS, TimerHandle, TimerHandler, TimerPrecision,
        add_scheduler_timer, add_timer, cancel_timer, get_time_ns,
    },
};

/// Global task pool storing all tasks
/// Using Once with Box-ed tasks array to avoid large stack usage.
static TASK_POOL: Once<TaskPool> = Once::new();
static TASK_REAPER_STARTED: AtomicBool = AtomicBool::new(false);
static TASK_REAPER_WAKER: crate::sync::Waker =
    crate::sync::Waker::new_uninterruptible("task-reaper");
static SLICE_STATES: Once<[IrqSpinLock<SliceState>; MAX_NUM_CPUS]> = Once::new();
static TASK_CPU_WATCHDOG_HANDLER: Once<Arc<TaskCpuWatchdogTimerHandler>> = Once::new();
static TASK_CPU_WATCHDOG_STARTED: [AtomicBool; MAX_NUM_CPUS] =
    [const { AtomicBool::new(false) }; MAX_NUM_CPUS];
static DEADLINE_SLICE_REPORTS: [ReportInterval; MAX_NUM_CPUS] =
    [const { ReportInterval::new() }; MAX_NUM_CPUS];

const DEADLINE_BANDWIDTH_SCALE: u32 = 1_000_000;
const DEADLINE_BANDWIDTH_CAP: u32 = 900_000;
const TASK_CPU_WATCHDOG_INTERVAL_NS: u64 = 250_000_000;
const DEADLINE_SLICE_LOG_INTERVAL_NS: u64 = 1_000_000_000;

/// Stable result of a native scheduler-control request.
#[repr(usize)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchedulerControlResult {
    /// The request completed successfully.
    Ok = 0,
    /// A user address could not be copied.
    BadAddress = 1,
    /// The request structure had an invalid size.
    BadSize = 2,
    /// The request selected an unsupported ABI version.
    UnsupportedVersion = 3,
    /// The request used reserved flags.
    InvalidFlags = 4,
    /// The request selected an unsupported policy.
    InvalidPolicy = 5,
    /// The request contained invalid parameters.
    InvalidArgument = 6,
    /// The requested CPU is offline.
    CpuOffline = 7,
    /// A CPU mask did not select an online CPU.
    EmptyCpuMask = 8,
    /// Deadline admission control rejected the reservation.
    AdmissionFailed = 9,
    /// The current task cannot safely complete the request.
    Busy = 10,
    /// An affinity output buffer is too small.
    BufferTooSmall = 11,
    /// The caller has no scheduling authority.
    PermissionDenied = 12,
}

impl SchedulerControlResult {
    /// Return the raw native ABI result code.
    ///
    /// # Returns
    ///
    /// The stable integer representation of this result.
    pub const fn as_raw(self) -> usize {
        self as usize
    }
}

/// Configured scheduler policy for a current-task transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchedulerPolicy {
    /// Weighted fair EEVDF scheduling.
    Fair,
    /// Preemptive fixed priority; equal-priority tasks run FIFO until blocking or yielding.
    Fifo { priority: u8 },
    /// Periodic implicit-deadline reservation scheduling on one CPU.
    Deadline {
        /// Reservation timing parameters.
        params: TaskDeadlineParams,
        /// Sole CPU that owns the reservation.
        cpu_id: usize,
    },
}

/// Configured CPU affinity for a current-task transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchedulerAffinity {
    /// Permit every online CPU.
    Any,
    /// Permit one online CPU.
    Single(usize),
    /// Permit the CPUs selected by this bit mask.
    Mask(usize),
}

/// Complete scheduler configuration used by the native scheduler-control ABI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SchedulerAttr {
    /// Target scheduling policy.
    pub policy: SchedulerPolicy,
    /// Retained Fair fallback CPU affinity.
    pub affinity: SchedulerAffinity,
    /// Retained Fair fallback nice value.
    pub nice: i32,
    /// Retained Fair fallback minimum utilization clamp.
    pub util_min: u32,
}

/// Configured scheduler attributes for the current task.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SchedulerAttrSnapshot {
    /// Active scheduler policy.
    pub policy: SchedulerPolicy,
    /// Stored CPU affinity encoding and selection.
    pub affinity: SchedulerAffinity,
    /// Stored fair-policy nice value.
    pub nice: i32,
    /// Stored fair-policy minimum utilization clamp.
    pub util_min: u32,
}

/// Runtime scheduler state for the current task.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SchedulerStateSnapshot {
    /// Runtime status: unknown, running, queued, blocked, or throttled.
    pub status: u32,
    /// Configured scheduler attributes.
    pub attributes: SchedulerAttrSnapshot,
    /// Active placement, which is the deadline partition CPU while Deadline is enabled.
    pub active_affinity: SchedulerAffinity,
    /// CPU currently running the task, if any.
    pub current_cpu: Option<usize>,
    /// CPU whose ready queue owns the task, if any.
    pub queued_cpu: Option<usize>,
    /// Fair virtual runtime.
    pub fair_vruntime_ns: u64,
    /// Fair virtual deadline.
    pub fair_vdeadline_ns: u64,
    /// Fair slice remaining in wall-clock nanoseconds.
    pub fair_slice_remaining_ns: u64,
    /// Deadline runtime remaining in the current period.
    pub deadline_runtime_remaining_ns: u64,
    /// Deadline absolute timestamp.
    pub deadline_absolute_ns: u64,
    /// Next deadline replenishment timestamp.
    pub deadline_replenishment_ns: u64,
    /// Reserved deadline admission capacity units.
    pub deadline_admission_units: u32,
    /// Observed deadline misses.
    pub deadline_miss_count: u64,
    /// Observed deadline budget overruns.
    pub deadline_overrun_count: u64,
}

enum SchedulerTransaction {
    Attributes(SchedulerAttr),
    FairFields {
        nice: Option<i32>,
        util_min: Option<u32>,
    },
    Affinity(SchedulerAffinity),
    LegacyDeadline(Option<TaskDeadlineParams>),
}

/// An individual replenishment registration owns its callback identity.
/// The timer queue retains a Weak reference; the task retains this Arc until
/// cancellation or expiry. Pointer identity remains valid while a callback runs.
pub(crate) struct DeadlineTimerHandler {
    task_id: usize,
    generation: u64,
}

impl TimerHandler for DeadlineTimerHandler {
    fn on_timer_expired(self: Arc<Self>, _context: usize) {
        let Some(task) = TaskPool::get_task(self.task_id) else {
            return;
        };
        let _ = advance_deadline_period(&task, get_time_ns(), Some(&self));
    }
}

struct ActiveSlice {
    handle: Option<TimerHandle>,
    handler: Arc<SliceTimerHandler>,
}

struct SliceState {
    active: Option<ActiveSlice>,
    generation: u64,
    task_id: Option<usize>,
    task_generation: Option<usize>,
    need_resched: bool,
}

const SLICE_DIAGNOSTIC_NONE: u64 = 0;
const SLICE_DIAGNOSTIC_INVALIDATED: u64 = 1;
const SLICE_DIAGNOSTIC_ARM_PREPARE: u64 = 2;
const SLICE_DIAGNOSTIC_ARMED: u64 = 3;
const SLICE_DIAGNOSTIC_ARM_RACED: u64 = 4;
const SLICE_DIAGNOSTIC_EXPIRED: u64 = 5;
const SLICE_DIAGNOSTIC_STALE_EXPIRE: u64 = 6;
const SLICE_DIAGNOSTIC_RESCHEDULE_TAKEN: u64 = 7;
const SLICE_DIAGNOSTIC_CANCELLED: u64 = 8;
const SLICE_DIAGNOSTIC_CANCEL_MISSED: u64 = 9;
const SLICE_DIAGNOSTIC_FLAG_DEADLINE: u64 = 1 << 0;
const SLICE_DIAGNOSTIC_FLAG_THROTTLED: u64 = 1 << 1;

/// Best-effort view of the last scheduler-slice operation on one CPU.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SliceDiagnosticSnapshot {
    /// Last completed slice operation.
    pub action: u64,
    /// Task owning the slice, or zero when no task is associated.
    pub task_id: u64,
    /// Identity of the retained callback object, for diagnostics only.
    pub token: u64,
    /// Software-timer handle ID, or zero before timer insertion.
    pub handle_id: u64,
    /// Slice-state generation.
    pub generation: u64,
    /// Requested wall-clock duration for the slice.
    pub duration_ns: u64,
    /// Absolute softtimer deadline used for the slice.
    pub timer_deadline_ns: u64,
    /// Fair scheduler virtual runtime sampled while arming.
    pub fair_vruntime_ns: u64,
    /// Fair scheduler virtual deadline sampled while arming.
    pub fair_vdeadline_ns: u64,
    /// Deadline-class runtime remaining while arming.
    pub deadline_remaining_ns: u64,
    /// Deadline-class absolute deadline while arming.
    pub deadline_absolute_ns: u64,
    /// Combination of `SLICE_DIAGNOSTIC_FLAG_*` values.
    pub flags: u64,
}

#[repr(align(128))]
struct SliceDiagnosticSlot(DiagnosticRecord<12>);

impl SliceDiagnosticSlot {
    const fn new() -> Self {
        Self(DiagnosticRecord::new([0; 12]))
    }

    #[inline(always)]
    fn publish(&self, snapshot: SliceDiagnosticSnapshot) {
        let _ = self.0.try_publish([
            snapshot.action,
            snapshot.task_id,
            snapshot.token,
            snapshot.handle_id,
            snapshot.generation,
            snapshot.duration_ns,
            snapshot.timer_deadline_ns,
            snapshot.fair_vruntime_ns,
            snapshot.fair_vdeadline_ns,
            snapshot.deadline_remaining_ns,
            snapshot.deadline_absolute_ns,
            snapshot.flags,
        ]);
    }

    #[inline(always)]
    fn snapshot(&self) -> Option<SliceDiagnosticSnapshot> {
        let record = self.0.snapshot()?;
        Some(SliceDiagnosticSnapshot {
            action: record.words[0],
            task_id: record.words[1],
            token: record.words[2],
            handle_id: record.words[3],
            generation: record.words[4],
            duration_ns: record.words[5],
            timer_deadline_ns: record.words[6],
            fair_vruntime_ns: record.words[7],
            fair_vdeadline_ns: record.words[8],
            deadline_remaining_ns: record.words[9],
            deadline_absolute_ns: record.words[10],
            flags: record.words[11],
        })
    }
}

static SLICE_DIAGNOSTICS: [SliceDiagnosticSlot; MAX_NUM_CPUS] =
    [const { SliceDiagnosticSlot::new() }; MAX_NUM_CPUS];

impl SliceState {
    fn new() -> Self {
        Self {
            active: None,
            generation: 0,
            task_id: None,
            task_generation: None,
            need_resched: false,
        }
    }
}

/// Each arm owns its callback context. The timer queue holds a Weak reference;
/// cancellation releases ownership, while an already claimed callback retains
/// its Arc until completion. Pointer identity cannot be reused while it lives.
struct SliceTimerHandler {
    cpu_id: usize,
    task_id: usize,
    task_generation: usize,
}

impl SliceTimerHandler {
    fn diagnostic_token(&self) -> u64 {
        self as *const Self as usize as u64
    }
}

impl TimerHandler for SliceTimerHandler {
    fn on_timer_expired(self: Arc<Self>, _context: usize) {
        let mut state = slice_states()[self.cpu_id].lock();
        let matched = state.task_id == Some(self.task_id)
            && state.task_generation == Some(self.task_generation)
            && state
                .active
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(&active.handler, &self));
        if matched {
            state.active = None;
            state.need_resched = true;
        }
        publish_slice_action(
            self.cpu_id,
            &state,
            if matched {
                SLICE_DIAGNOSTIC_EXPIRED
            } else {
                SLICE_DIAGNOSTIC_STALE_EXPIRE
            },
            Some(self.task_id),
            self.diagnostic_token(),
            0,
        );
    }
}

fn slice_states() -> &'static [IrqSpinLock<SliceState>; MAX_NUM_CPUS] {
    SLICE_STATES.call_once(|| core::array::from_fn(|_| IrqSpinLock::new(SliceState::new())))
}

#[inline(always)]
fn publish_slice_action(
    cpu_id: usize,
    state: &SliceState,
    action: u64,
    task_id: Option<usize>,
    token: u64,
    handle_id: u64,
) {
    let Some(mut snapshot) = SLICE_DIAGNOSTICS[cpu_id].snapshot() else {
        return;
    };
    snapshot.action = action;
    snapshot.task_id = task_id.unwrap_or(0) as u64;
    snapshot.token = token;
    snapshot.handle_id = handle_id;
    snapshot.generation = state.generation;
    SLICE_DIAGNOSTICS[cpu_id].publish(snapshot);
}

fn should_log_deadline_slice_anomaly(cpu_id: usize, now_ns: u64) -> bool {
    DEADLINE_SLICE_REPORTS[cpu_id].try_claim(now_ns, DEADLINE_SLICE_LOG_INTERVAL_NS)
}

/// Try to observe the last scheduler-slice operation without waiting.
///
/// # Arguments
///
/// * `cpu_id` - Scheduler CPU whose slice state should be sampled.
///
/// # Returns
///
/// The latest completed operation, or None for an invalid CPU or a busy publication.
pub(crate) fn slice_diagnostic_snapshot(cpu_id: usize) -> Option<SliceDiagnosticSnapshot> {
    SLICE_DIAGNOSTICS.get(cpu_id)?.snapshot()
}

/// Return a compact label for a scheduler-slice diagnostic action.
///
/// # Arguments
///
/// * `action` - Raw action value from [`SliceDiagnosticSnapshot`].
///
/// # Returns
///
/// A stable human-readable label for kernel diagnostic output.
pub(crate) const fn slice_diagnostic_action_name(action: u64) -> &'static str {
    match action {
        SLICE_DIAGNOSTIC_INVALIDATED => "invalidate",
        SLICE_DIAGNOSTIC_ARM_PREPARE => "arm-prepare",
        SLICE_DIAGNOSTIC_ARMED => "armed",
        SLICE_DIAGNOSTIC_ARM_RACED => "arm-raced",
        SLICE_DIAGNOSTIC_EXPIRED => "expired",
        SLICE_DIAGNOSTIC_STALE_EXPIRE => "stale-expire",
        SLICE_DIAGNOSTIC_RESCHEDULE_TAKEN => "resched-taken",
        SLICE_DIAGNOSTIC_CANCELLED => "cancelled",
        SLICE_DIAGNOSTIC_CANCEL_MISSED => "cancel-missed",
        _ => "none",
    }
}

struct TaskCpuWatchdogTimerHandler;

impl TimerHandler for TaskCpuWatchdogTimerHandler {
    fn on_timer_expired(self: Arc<Self>, context: usize) {
        let cpu_id = context;
        if cpu_id >= MAX_NUM_CPUS || get_cpu().get_cpuid() != cpu_id {
            return;
        }

        sample_current_task_cpu_hog(cpu_id);
        arm_task_cpu_watchdog(cpu_id);
    }
}

fn task_cpu_watchdog_handler() -> Arc<dyn TimerHandler> {
    TASK_CPU_WATCHDOG_HANDLER
        .call_once(|| Arc::new(TaskCpuWatchdogTimerHandler))
        .clone()
}

fn arm_task_cpu_watchdog(cpu_id: usize) {
    if cpu_id >= MAX_NUM_CPUS || get_cpu().get_cpuid() != cpu_id {
        return;
    }

    let deadline_ns = get_time_ns().saturating_add(TASK_CPU_WATCHDOG_INTERVAL_NS);
    let handler = task_cpu_watchdog_handler();
    let _ = add_timer(deadline_ns, TimerPrecision::Exact, &handler, cpu_id);
}

fn start_task_cpu_watchdog(cpu_id: usize) {
    if cpu_id >= MAX_NUM_CPUS || get_cpu().get_cpuid() != cpu_id {
        return;
    }
    if TASK_CPU_WATCHDOG_STARTED[cpu_id]
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        arm_task_cpu_watchdog(cpu_id);
    }
}
static FORK_TRACE_TASKS: Once<IrqSpinLock<BTreeSet<usize>>> = Once::new();
static FORK_TRACE_PICKED_TASKS: Once<IrqSpinLock<BTreeSet<usize>>> = Once::new();
const FORK_TRACE_ATOMIC_SLOTS: usize = 1024;
static FORK_TRACE_ATOMIC_TASKS: [AtomicUsize; FORK_TRACE_ATOMIC_SLOTS] =
    [const { AtomicUsize::new(0) }; FORK_TRACE_ATOMIC_SLOTS];
static FORK_TRACE_ATOMIC_CPU_MASKS: [AtomicUsize; FORK_TRACE_ATOMIC_SLOTS] =
    [const { AtomicUsize::new(0) }; FORK_TRACE_ATOMIC_SLOTS];

/// Get the global task pool (lazy initialization on first call)
pub fn get_task_pool() -> &'static TaskPool {
    TASK_POOL.call_once(|| TaskPool::new())
}

fn fork_trace_tasks() -> &'static IrqSpinLock<BTreeSet<usize>> {
    FORK_TRACE_TASKS.call_once(|| IrqSpinLock::new(BTreeSet::new()))
}

fn fork_trace_picked_tasks() -> &'static IrqSpinLock<BTreeSet<usize>> {
    FORK_TRACE_PICKED_TASKS.call_once(|| IrqSpinLock::new(BTreeSet::new()))
}

struct TaskEntry {
    generation: usize,
    task: Arc<Task>,
}

struct TaskPoolState {
    tasks: BTreeMap<usize, TaskEntry>,
    limits: super::task_capacity::TaskLimits,
    active_user_tasks: usize,
    active_kernel_tasks: usize,
    pending_user_tasks: usize,
    pending_kernel_tasks: usize,
    next_user_id: usize,
    next_kernel_id: usize,
}

/// Global task pool storing active tasks in a map.
///
/// # Ownership
///
/// Tasks are stored as `Arc<Task>` handles in a map. `get_task()` clones an
/// entry's handle while holding the pool lock, so the returned task
/// remains alive if another CPU concurrently removes the pool's handle during
/// zombie cleanup. Removed entry handles enter retirement and are dropped only
/// by the dedicated normal-context task reaper after no outstanding lookup
/// retains the task. A task ID is never recycled.
///
/// **IMPORTANT**: Do NOT directly access the `tasks` map. Always use:
/// - `TaskPool::get_task()` for owned task handles
/// - `get_task_by_id()` which is the preferred public API
///
/// Direct map access can bypass the ownership and synchronization guarantees.
///
/// # Memory Layout
///
/// The active-task map owns one `Arc<Task>` per entry:
/// - Every active entry owns an `Arc<Task>`
/// - Cloned handles keep the corresponding task allocation alive
struct RetiredTask {
    task_id: usize,
    task: Arc<Task>,
}

pub struct TaskPool {
    // Each map entry owns one handle while the task is registered.
    //
    // ⚠️ DO NOT ACCESS DIRECTLY - Use get_task() methods
    tasks: IrqSpinLock<TaskPoolState>,

    // Removed slot handles remain here until no outstanding lookup owns the
    // task. The task-reaper worker moves entries out of this lock before
    // dropping them.
    retired_tasks: IrqSpinLock<Vec<RetiredTask>>,
}

impl TaskPool {
    fn new() -> Self {
        TaskPool {
            tasks: IrqSpinLock::new(TaskPoolState {
                tasks: BTreeMap::new(),
                limits: super::task_capacity::default_limits(crate::mem::pmm::stats().0),
                active_user_tasks: 0,
                active_kernel_tasks: 0,
                pending_user_tasks: 0,
                pending_kernel_tasks: 0,
                next_user_id: 1,
                // Zero encodes no task, and usize::MAX is intentionally never assigned.
                next_kernel_id: usize::MAX - 1,
            }),
            retired_tasks: IrqSpinLock::new(Vec::new()),
        }
    }

    fn reserve_id(
        state: &mut TaskPoolState,
        task_type: crate::task::TaskType,
    ) -> Result<usize, &'static str> {
        match task_type {
            crate::task::TaskType::User => {
                if state.active_user_tasks + state.pending_user_tasks >= state.limits.max_user {
                    return Err("Maximum active user task count reached");
                }
                let id = state.next_user_id;
                if id == 0 || id >= state.next_kernel_id {
                    return Err("User task ID space exhausted");
                }
                state.next_user_id = id.checked_add(1).ok_or("User task ID overflow")?;
                state.pending_user_tasks += 1;
                Ok(id)
            }
            crate::task::TaskType::Kernel => {
                if state.active_kernel_tasks + state.pending_kernel_tasks >= state.limits.max_kernel
                {
                    return Err("Maximum active kernel task count reached");
                }
                let id = state.next_kernel_id;
                if id == 0 || id <= state.next_user_id {
                    return Err("Kernel task ID space exhausted");
                }
                state.next_kernel_id = id.checked_sub(1).ok_or("Kernel task ID overflow")?;
                state.pending_kernel_tasks += 1;
                Ok(id)
            }
        }
    }

    /// Add a task to the pool
    /// Allocates an ID, sets it on the task, and returns the ID
    fn add_task(&self, mut task: Task) -> Result<usize, &'static str> {
        let task_type = task.task_type;
        let task_id = {
            let mut tasks = self.tasks.lock();
            Self::reserve_id(&mut tasks, task_type)?
        };

        // Namespace allocation and VMM owner registration may take their own
        // locks, so do not hold the TaskPool lock across these operations.
        let namespace_id = task.get_namespace().allocate_task_id_for(task_id);
        task.set_id(task_id);
        task.set_namespace_id(namespace_id);
        task.vm_manager.set_owner_task_id_if_unset(task_id);
        let task = Arc::new(task);

        let scope = task.process_scope.read().clone();
        let publish = || {
            let mut tasks = self.tasks.lock();
            // ExitGroup takes its snapshot under this same lock after
            // claiming the group. A new thread must be visible to that
            // snapshot or fail registration.
            if task.thread_group_exit_started() {
                return Err("Thread group is exiting");
            }
            match task_type {
                crate::task::TaskType::User => {
                    tasks.pending_user_tasks -= 1;
                    tasks.active_user_tasks += 1;
                }
                crate::task::TaskType::Kernel => {
                    tasks.pending_kernel_tasks -= 1;
                    tasks.active_kernel_tasks += 1;
                }
            }
            tasks.tasks.insert(
                task_id,
                TaskEntry {
                    generation: task_id,
                    task: task.clone(),
                },
            );
            Ok(())
        };
        let published = if let Some(scope) = scope {
            scope.publish(&task, publish)
        } else {
            publish()
        };
        if let Err(error) = published {
            // No task was published. Undo reservation accounting and PID mappings.
            let mut tasks = self.tasks.lock();
            match task_type {
                crate::task::TaskType::User => tasks.pending_user_tasks -= 1,
                crate::task::TaskType::Kernel => tasks.pending_kernel_tasks -= 1,
            }
            drop(tasks);
            task.get_namespace().unregister_mapping_for_global(task_id);
            return Err(error);
        }
        Ok(task_id)
    }

    pub(crate) fn task_generation(&self, task_id: usize) -> Option<usize> {
        let tasks = self.tasks.lock();
        Some(tasks.tasks.get(&task_id)?.generation)
    }

    fn get_task_if_generation(&self, task_id: usize, generation: usize) -> Option<Arc<Task>> {
        if generation == 0 {
            return None;
        }

        let tasks = self.tasks.lock();
        let entry = tasks.tasks.get(&task_id)?;
        if entry.generation != generation {
            return None;
        }

        Some(entry.task.clone())
    }

    /// Get an owned task handle by ID.
    ///
    /// The returned `Arc<Task>` keeps the task alive even if zombie cleanup
    /// removes the pool's handle concurrently.
    ///
    /// # Returns
    ///
    /// An owned handle for the task currently registered at `task_id`, or `None`.
    pub fn get_task(task_id: usize) -> Option<Arc<Task>> {
        let pool = get_task_pool();
        let tasks = pool.tasks.lock();

        tasks.tasks.get(&task_id).map(|entry| entry.task.clone())
    }

    /// Retire a terminated task from the pool.
    ///
    /// This removes the pool's active entry handle and transfers it to retirement.
    /// Any handles previously returned by `get_task()` keep the task alive
    /// until their owners release them. The dedicated task-reaper worker drops
    /// the task only after retirement is the sole strong
    /// owner. The task must be terminated and not running when removed.
    ///
    /// # Returns
    ///
    /// `true` when the task was retired, or `false` when it is absent, running,
    /// or not yet terminated.
    pub(crate) fn remove_task(&self, task_id: usize) -> bool {
        let retired_task = {
            let mut tasks = self.tasks.lock();
            let Some(entry) = tasks.tasks.get(&task_id) else {
                return false;
            };
            if entry.task.running_cpu.load(Ordering::SeqCst) != NO_CPU
                || !matches!(
                    entry.task.state.load(Ordering::SeqCst),
                    TaskState::Terminated
                )
            {
                return false;
            }

            let entry = tasks
                .tasks
                .remove(&task_id)
                .expect("task entry was checked as occupied");
            match entry.task.task_type {
                crate::task::TaskType::User => tasks.active_user_tasks -= 1,
                crate::task::TaskType::Kernel => tasks.active_kernel_tasks -= 1,
            }
            RetiredTask {
                task_id,
                task: entry.task,
            }
        };

        {
            self.retired_tasks.lock().push(retired_task);
        }
        TASK_REAPER_WAKER.wake_one();
        true
    }

    /// Reap retired tasks no longer referenced by lookup owners.
    ///
    /// This is called only by the dedicated task-reaper worker in normal task
    /// context. Entries are removed from the retirement list before dropping so
    /// `Task::drop` never executes while either task-pool lock is held.
    ///
    /// # Returns
    ///
    /// The number of retired tasks reclaimed during this call.
    pub(crate) fn reap_retired_tasks(&self) -> usize {
        let mut reclaimable = Vec::new();
        {
            let mut retired_tasks = self.retired_tasks.lock();
            let mut index = 0;
            while index < retired_tasks.len() {
                if Arc::strong_count(&retired_tasks[index].task) == 1 {
                    reclaimable.push(retired_tasks.swap_remove(index));
                } else {
                    index += 1;
                }
            }
        }

        let reclaimed = reclaimable.len();
        for retired_task in reclaimable {
            let task_id = retired_task.task_id;
            let trace_fork_exit = DEBUG_FORK_TRACE_LOGGING && is_fork_trace_task(task_id);
            if let Some(scope) = retired_task.task.lifecycle_scope() {
                scope.retire(task_id);
            }
            retired_task
                .task
                .get_namespace()
                .unregister_mapping_for_global(task_id);
            crate::task::cleanup_task_waker(task_id);
            crate::task::cleanup_parent_waker(task_id);
            if DEBUG_FORK_TRACE_LOGGING {
                clear_fork_trace_task(task_id);
            }
            crate::breadcrumb::drop(crate::breadcrumb::REAPER_DROP_BEGIN, task_id as u64, 0);
            if trace_fork_exit {
                crate::println!(
                    "[fork-trace] child_task_id={} reaper-drop-enter cpu={}",
                    task_id,
                    get_cpu().get_cpuid(),
                );
            }
            drop(retired_task);
            crate::breadcrumb::drop(crate::breadcrumb::REAPER_DROP_DONE, task_id as u64, 0);
            if trace_fork_exit {
                crate::println!(
                    "[fork-trace] child_task_id={} reaper-drop-done cpu={}",
                    task_id,
                    get_cpu().get_cpuid(),
                );
            }
        }
        reclaimed
    }

    /// Release exited address spaces independently of wait/reaping the zombie.
    /// All known VM owners must be terminal and off-CPU. Include retirement
    /// entries and reject unknown manager owners (e.g. an unpublished clone).
    /// Mapping callbacks run only in reaper task context, outside pool locks.
    fn reap_exited_memory_maps(&self) -> bool {
        let mut owners: Vec<Arc<Task>> = self
            .tasks
            .lock()
            .tasks
            .values()
            .map(|entry| Arc::clone(&entry.task))
            .collect();
        {
            let retired = self.retired_tasks.lock();
            for entry in retired.iter() {
                // A concurrent wait may have moved an entry between snapshots.
                if !owners.iter().any(|owner| Arc::ptr_eq(owner, &entry.task)) {
                    owners.push(Arc::clone(&entry.task));
                }
            }
        }
        let mut retry = false;
        for task in &owners {
            if !matches!(task.get_state(), TaskState::Zombie | TaskState::Terminated)
                || task.vm_manager.memmap_len() == 0
            {
                continue;
            }
            let mut known = 0;
            let mut live = false;
            let mut running = false;
            for owner in &owners {
                if task.vm_manager.shares_address_space(&owner.vm_manager) {
                    known += 1;
                    live |= !matches!(owner.get_state(), TaskState::Zombie | TaskState::Terminated);
                    running |= owner.running_cpu.load(Ordering::SeqCst) != NO_CPU;
                }
            }
            if live {
                // A live CLONE_VM owner still needs these mappings. Its later
                // exit will wake this worker; no periodic polling is needed.
                continue;
            }
            if running || task.vm_manager.address_space_owner_count() != known {
                retry = true;
                continue;
            }
            task.release_all_memory_maps_for_exit();
        }
        retry
    }

    /// Drop reclaimable retired tasks immediately from normal task context.
    ///
    /// This is used by resource allocation slow paths that can recover by
    /// releasing tasks already retired by the scheduler. It preserves the
    /// reaper's ownership rule: only retirement's sole `Arc<Task>` is dropped.
    pub(crate) fn reclaim_retired_tasks_now(&self) -> usize {
        self.reap_retired_tasks()
    }

    fn has_retired_tasks(&self) -> bool {
        !self.retired_tasks.lock().is_empty()
    }

    #[cfg(test)]
    fn reap_retired_tasks_for_test(&self) -> usize {
        self.reap_retired_tasks()
    }

    #[allow(dead_code)]
    fn contains_task(&self, task_id: usize) -> bool {
        let tasks = self.tasks.lock();
        tasks.tasks.contains_key(&task_id)
    }

    /// Return a snapshot of active global task IDs for shutdown and diagnostics.
    pub fn task_ids_snapshot(&self) -> Vec<usize> {
        self.tasks.lock().tasks.keys().copied().collect()
    }

    /// Reset the task pool to initial state (test-only)
    ///
    /// Retires all tasks, reclaims them, and resets test-only ID allocation.
    /// This should ONLY be called in tests to clean up state between test
    /// cases when no task handles remain and no tasks are running. Test reset
    /// invokes reaping directly because the kernel worker is not scheduled by
    /// unit tests.
    #[cfg(test)]
    pub fn reset(&self) {
        let mut retired_tasks = Vec::new();
        {
            let mut tasks = self.tasks.lock();
            for (task_id, entry) in core::mem::take(&mut tasks.tasks) {
                retired_tasks.push(RetiredTask {
                    task_id,
                    task: entry.task,
                });
            }
            tasks.active_user_tasks = 0;
            tasks.active_kernel_tasks = 0;
            tasks.pending_user_tasks = 0;
            tasks.pending_kernel_tasks = 0;
            tasks.limits = super::task_capacity::default_limits(crate::mem::pmm::stats().0);
            tasks.next_user_id = 1;
            tasks.next_kernel_id = usize::MAX - 1;
        }
        {
            self.retired_tasks.lock().append(&mut retired_tasks);
        }
        self.reap_retired_tasks_for_test();
        assert!(
            self.retired_tasks.lock().is_empty(),
            "cannot reset task pool while task handles remain"
        );
        let limit =
            self.tasks.lock().limits.stack_bytes / crate::environment::TASK_KERNEL_STACK_SIZE;
        crate::vm::configure_kstack_capacity(limit, || Ok(())).unwrap();
    }
}

pub fn task_capacity_snapshot() -> super::task_capacity::CapacitySnapshot {
    crate::vm::with_kstack_capacity(|slots, used| {
        let state = get_task_pool().tasks.lock();
        super::task_capacity::CapacitySnapshot {
            limits: state.limits,
            active_user: state.active_user_tasks,
            active_kernel: state.active_kernel_tasks,
            pending_user: state.pending_user_tasks,
            pending_kernel: state.pending_kernel_tasks,
            stack_slots: slots,
            used_stack_slots: used,
        }
    })
}

pub fn configure_task_capacity(
    limits: super::task_capacity::TaskLimits,
) -> Result<(), &'static str> {
    let slots = super::task_capacity::validate(limits, crate::mem::pmm::stats().0)?;
    crate::vm::configure_kstack_capacity(slots, || {
        let mut state = get_task_pool().tasks.lock();
        if limits.max_user < state.active_user_tasks + state.pending_user_tasks
            || limits.max_kernel < state.active_kernel_tasks + state.pending_kernel_tasks
        {
            return Err("task capacity is below registered or reserved usage");
        }
        state.limits = limits;
        Ok(())
    })
}

const TASK_REAPER_RETRY_NS: u64 = SCHEDULER_ACCOUNTING_QUANTUM_NS;

fn task_reaper_worker_entry() {
    loop {
        let task_pool = get_task_pool();
        task_pool.reap_retired_tasks();
        let pending_exit_memory = task_pool.reap_exited_memory_maps();

        let Some(task) = crate::task::mytask() else {
            crate::arch::instruction::idle();
        };
        if task_pool.has_retired_tasks() || pending_exit_memory {
            TASK_REAPER_WAKER.wait_with_timeout(
                task.get_id(),
                task.get_trapframe(),
                Some(TASK_REAPER_RETRY_NS),
            );
        } else {
            TASK_REAPER_WAKER.wait(task.get_id(), task.get_trapframe());
        }
    }
}

fn start_task_reaper_worker() {
    if TASK_REAPER_STARTED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    let task = new_kernel_task("task-reaper".to_string(), 1, task_reaper_worker_entry);
    task.init();
    add_task(task, 0);
}

crate::late_initcall!(start_task_reaper_worker);

static CURRENT_TASK_IDS: [AtomicUsize; MAX_NUM_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_NUM_CPUS];
static CURRENT_TASK_PTRS: [AtomicPtr<Task>; MAX_NUM_CPUS] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_NUM_CPUS];
static SCHEDULER_READY: [AtomicBool; MAX_NUM_CPUS] =
    [const { AtomicBool::new(false) }; MAX_NUM_CPUS];
static BOOT_CPU_ID: AtomicUsize = AtomicUsize::new(0);
static FAIR_QUEUES: [IrqSpinLock<FairQueue>; MAX_NUM_CPUS] =
    [const { IrqSpinLock::new(FairQueue::new()) }; MAX_NUM_CPUS];
static FIXED_QUEUES: [IrqSpinLock<FixedQueue>; MAX_NUM_CPUS] =
    [const { IrqSpinLock::new(FixedQueue::new()) }; MAX_NUM_CPUS];
static DEADLINE_QUEUES: [IrqSpinLock<DeadlineQueue>; MAX_NUM_CPUS] =
    [const { IrqSpinLock::new(DeadlineQueue::new()) }; MAX_NUM_CPUS];
static DEADLINE_ADMISSION: [AtomicU32; MAX_NUM_CPUS] = [const { AtomicU32::new(0) }; MAX_NUM_CPUS];
static ZOMBIE_QUEUE: IrqSpinLock<VecDeque<usize>> = IrqSpinLock::new(VecDeque::new());
static BLOCKED_QUEUE: IrqSpinLock<VecDeque<usize>> = IrqSpinLock::new(VecDeque::new());
// CPU masks index the configured CPU array; they do not need a u64 counter.
const _: () = assert!(MAX_NUM_CPUS <= usize::BITS as usize);
static ONLINE_CPU_MASK: AtomicUsize = AtomicUsize::new(0);
static IDLE_TASK_IDS: [AtomicUsize; MAX_NUM_CPUS] = [const { AtomicUsize::new(0) }; MAX_NUM_CPUS];
static PENDING_IDLE_TO_USER_TRAP_TASK: [AtomicUsize; MAX_NUM_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_NUM_CPUS];
static PENDING_RESCHEDULE: [AtomicBool; MAX_NUM_CPUS] =
    [const { AtomicBool::new(false) }; MAX_NUM_CPUS];
// Tracks an outstanding hardware reschedule kick. This is deliberately
// separate from PENDING_RESCHEDULE, which records deferred scheduler work.
static PENDING_RESCHEDULE_IPI: [AtomicBool; MAX_NUM_CPUS] =
    [const { AtomicBool::new(false) }; MAX_NUM_CPUS];
static CPU_CLOCKS: Once<[CpuClock; MAX_NUM_CPUS]> = Once::new();

// Only reclaim-active scheduler operations write this shared tracking state.
// In particular, normal scheduling does not increment a global revision.
// Activation must also drain operations that entered on the inactive path:
// each online CPU acknowledges at a completed pick_next or task-context
// reclaim boundary. A preempted, unfinished non-idle scheduler caller remains
// visible as a current, deferred-previous, or ready ID. Idle-context queue work
// runs in IRQ callbacks, before the interrupt's scheduler safe point. Reclaim
// must not be entered from inside a scheduler mutation or the heap allocator.
// Keep the complete 64-bit protocol state coherent even without native u64
// atomics. The lock covers only scalar bookkeeping, never queue operations,
// task lookup or callbacks; inactive scheduler paths do not acquire it.
struct MemoryPressureTracking {
    state: IrqSpinLock<MemoryPressureTrackingState>,
}

struct MemoryPressureTrackingState {
    revision: u64,
    writers: usize,
    activation: u64,
    acknowledged: [u64; MAX_NUM_CPUS],
}

impl MemoryPressureTracking {
    const fn new() -> Self {
        Self {
            state: IrqSpinLock::new(MemoryPressureTrackingState {
                revision: 0,
                writers: 0,
                activation: 0,
                acknowledged: [0; MAX_NUM_CPUS],
            }),
        }
    }

    fn advance_revision(&self) -> u64 {
        let mut state = self.state.lock();
        state.revision = state.revision.saturating_add(1);
        state.revision
    }

    fn begin(&self) {
        let mut state = self.state.lock();
        state.writers += 1;
        state.revision = state.revision.saturating_add(1);
    }

    fn finish(&self) -> bool {
        let mut state = self.state.lock();
        state.revision = state.revision.saturating_add(1);
        state.writers -= 1;
        state.writers == 0
    }

    fn valid(&self, revision: u64) -> bool {
        let state = self.state.lock();
        revision != u64::MAX && state.writers == 0 && state.revision == revision
    }

    #[cfg(scheduler)]
    fn activate(&self) {
        let mut state = self.state.lock();
        state.activation = state.activation.saturating_add(1);
    }

    fn acknowledge(&self, cpu: usize) {
        let mut state = self.state.lock();
        state.acknowledged[cpu] = state.activation;
    }

    fn all_acknowledged(&self, online: u64) -> bool {
        let state = self.state.lock();
        state.activation != 0
            && state.activation != u64::MAX
            && online != 0
            && online_cpu_ids_from_mask(online)
                .all(|cpu| state.acknowledged[cpu] == state.activation)
    }
}

static MEMORY_PRESSURE_TRACKING: MemoryPressureTracking = MemoryPressureTracking::new();
// One publisher, with a dirty bit for reentrant wakeups and concurrent callers.
const PRESSURE_PUBLISHING: usize = 1;
const PRESSURE_DIRTY: usize = 2;
static MEMORY_PRESSURE_PUBLISHER: AtomicUsize = AtomicUsize::new(0);
static MEMORY_PRESSURE_INITIALIZED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
mod memory_pressure_tests {
    use super::*;

    #[test_case]
    fn inactive_scheduler_hooks_do_not_write_shared_tracking_state() {
        assert!(!crate::mem::pressure::reclaim_active_fast());
        let revision = MEMORY_PRESSURE_TRACKING.state.lock().revision;
        let writers = MEMORY_PRESSURE_TRACKING.state.lock().writers;
        let publication = MEMORY_PRESSURE_PUBLISHER.load(Ordering::SeqCst);
        drop(SchedulerPressureChange::begin());
        drop(MemoryPressureSafePoint);
        assert_eq!(MEMORY_PRESSURE_TRACKING.state.lock().revision, revision);
        assert_eq!(MEMORY_PRESSURE_TRACKING.state.lock().writers, writers);
        assert_eq!(
            MEMORY_PRESSURE_PUBLISHER.load(Ordering::SeqCst),
            publication
        );
    }

    #[test_case]
    fn full_snapshot_rejects_a_writer_started_after_sampling() {
        let tracking = MemoryPressureTracking::new();
        let sampled = tracking.advance_revision();
        assert!(tracking.valid(sampled));
        tracking.begin();
        assert!(!tracking.valid(sampled));
        assert!(tracking.finish());
        // The writer can complete before the old sample reaches the consumer.
        assert!(!tracking.valid(sampled));
        assert!(tracking.valid(tracking.advance_revision()));
    }

    #[test_case]
    fn full_snapshot_rejects_overlapping_smp_writers() {
        let tracking = MemoryPressureTracking::new();
        tracking.begin();
        tracking.begin();
        assert!(!tracking.finish());
        let revision = tracking.advance_revision();
        assert!(!tracking.valid(revision));
        assert!(tracking.finish());
        assert!(!tracking.valid(revision));
        assert!(tracking.valid(tracking.advance_revision()));
    }

    #[test_case]
    fn full_activation_requires_fresh_safe_points_on_all_online_cpus() {
        let tracking = MemoryPressureTracking::new();
        let online = 1 | (1 << (MAX_NUM_CPUS - 1));
        assert!(!tracking.all_acknowledged(online));
        tracking.activate();
        tracking.acknowledge(0);
        if MAX_NUM_CPUS > 1 {
            assert!(!tracking.all_acknowledged(online));
        }
        tracking.acknowledge(MAX_NUM_CPUS - 1);
        assert!(tracking.all_acknowledged(online));
        // An inactive pick can straddle activation. Earlier acknowledgments
        // must not let its empty-queue / old-current gap count as full.
        tracking.activate();
        assert!(!tracking.all_acknowledged(online));
        assert!(!tracking.all_acknowledged(0));
    }

    #[test_case]
    fn full_tracking_preserves_generations_above_32_bits() {
        let tracking = MemoryPressureTracking::new();
        {
            let mut state = tracking.state.lock();
            state.revision = u32::MAX as u64;
            state.activation = u32::MAX as u64;
        }
        let revision = tracking.advance_revision();
        assert_eq!(revision, 1u64 << 32);
        assert!(tracking.valid(revision));
        tracking.activate();
        tracking.acknowledge(0);
        assert!(tracking.all_acknowledged(1));
        tracking.activate();
        assert!(!tracking.all_acknowledged(1));
        tracking.begin();
        assert!(!tracking.valid(revision));
        assert!(tracking.finish());
    }

    #[test_case]
    fn full_revision_exhaustion_fails_closed() {
        let tracking = MemoryPressureTracking::new();
        tracking.state.lock().revision = u64::MAX - 1;
        assert_eq!(tracking.advance_revision(), u64::MAX);
        assert!(!tracking.valid(u64::MAX));
        assert_eq!(tracking.advance_revision(), u64::MAX);
        assert!(!tracking.valid(0));
    }

    #[test_case]
    fn full_sampler_uses_ready_ids_and_fails_closed_on_queue_contention() {
        reset();
        let cpu = get_cpu().get_cpuid();
        register_online_cpu(cpu);
        let tracking = MemoryPressureTracking::new();
        tracking.activate();
        tracking.acknowledge(cpu);
        // Deliberately absent from TaskPool: sampling must never look it up.
        let stalled_id = 41;
        let other_id = 42;
        CURRENT_TASK_IDS[cpu].store(stalled_id, Ordering::SeqCst);
        {
            let _pool = get_task_pool().tasks.lock();
            assert!(sample_memory_pressure_full(&tracking, &[stalled_id]));
            let _held = FAIR_QUEUES[cpu].lock();
            assert!(!sample_memory_pressure_full(&tracking, &[stalled_id]));
        }
        assert!(!sample_memory_pressure_full(&tracking, &[]));
        let fair_key = FairKey {
            deadline: 10,
            vruntime: 0,
            task_id: other_id,
        };
        FAIR_QUEUES[cpu]
            .lock()
            .insert(other_id, fair_key, 0, NICE_0_LOAD);
        assert!(!sample_memory_pressure_full(&tracking, &[stalled_id]));
        FAIR_QUEUES[cpu].lock().remove(other_id);
        FIXED_QUEUES[cpu]
            .lock()
            .insert((core::cmp::Reverse(1), 0, other_id));
        assert!(!sample_memory_pressure_full(&tracking, &[stalled_id]));
        FIXED_QUEUES[cpu].lock().remove(other_id);
        DEADLINE_QUEUES[cpu]
            .lock()
            .insert(DeadlineKey::new(10, other_id));
        assert!(!sample_memory_pressure_full(&tracking, &[stalled_id]));
        DEADLINE_QUEUES[cpu].lock().remove(other_id);
        // A previous runnable task remains conservative false until context
        // save has completed and release_deferred_prev has requeued it.
        SCHEDULE_PREV_TASK[cpu].store(other_id, Ordering::SeqCst);
        assert!(!sample_memory_pressure_full(&tracking, &[stalled_id]));
        SCHEDULE_PREV_TASK[cpu].store(0, Ordering::SeqCst);
        CURRENT_TASK_IDS[cpu].store(other_id, Ordering::SeqCst);
        assert!(!sample_memory_pressure_full(&tracking, &[stalled_id]));
        IDLE_TASK_IDS[cpu].store(other_id, Ordering::SeqCst);
        assert!(sample_memory_pressure_full(&tracking, &[stalled_id]));
        IDLE_TASK_IDS[cpu].store(0, Ordering::SeqCst);
        CURRENT_TASK_IDS[cpu].store(0, Ordering::SeqCst);
        reset();
    }
}

/// Validate a sampled scheduler revision under the pressure accounting lock.
/// Only the scalar tracking lock is needed, never a queue or task-pool lock.
pub(crate) fn memory_pressure_snapshot_valid(revision: u64) -> bool {
    MEMORY_PRESSURE_TRACKING.valid(revision)
}

/// Bracket a scheduler operation, including its queue-to-current or migration
/// gap. Declare before acquiring queue locks so Drop runs after their release.
/// Outside reclaim the only tracking operation is the fixed active-bit load.
struct SchedulerPressureChange {
    tracked: bool,
}

impl SchedulerPressureChange {
    #[inline]
    fn begin() -> Self {
        if !crate::mem::pressure::reclaim_active_fast() {
            return Self { tracked: false };
        }
        MEMORY_PRESSURE_TRACKING.begin();
        Self { tracked: true }
    }
}

impl Drop for SchedulerPressureChange {
    fn drop(&mut self) {
        if self.tracked && MEMORY_PRESSURE_TRACKING.finish() {
            publish_memory_pressure_state();
        }
    }
}

/// Forced writer token for pressure membership/active-bit changes.
///
/// Acquire BEFORE taking the pressure lock; drop AFTER releasing it. These
/// calls originate in task-context reclaim, outside scheduler operations.
/// Their CPU is a safe point for activation; a scheduler operation already in
/// flight on another CPU must finish before that CPU acknowledges activation.
// Only reclaim in a kernel with the scheduler reports state changes.
#[cfg(scheduler)]
pub(crate) struct MemoryPressureStateChange {
    _irq: IrqGuard,
    activating: bool,
}

#[cfg(scheduler)]
pub(crate) fn memory_pressure_state_change_begin() -> MemoryPressureStateChange {
    let irq = IrqGuard::new();
    MEMORY_PRESSURE_TRACKING.begin();
    let activating = !crate::mem::pressure::reclaim_active_fast();
    if activating {
        // A new activation never inherits an earlier CPU acknowledgment.
        MEMORY_PRESSURE_TRACKING.activate();
    }
    MemoryPressureStateChange {
        _irq: irq,
        activating,
    }
}

#[cfg(scheduler)]
impl Drop for MemoryPressureStateChange {
    fn drop(&mut self) {
        let active = crate::mem::pressure::reclaim_active_fast();
        if active {
            acknowledge_memory_pressure_activation();
        }
        let last = MEMORY_PRESSURE_TRACKING.finish();
        if last {
            publish_memory_pressure_state();
        }
        if self.activating && active {
            // An idle CPU needs an event to reach a post-activation safe point.
            // A busy CPU handles this at its next interrupt-safe pick_next.
            for_each_online_cpu(|cpu| {
                if scheduler_ready(cpu) {
                    request_remote_reschedule(cpu);
                }
            });
        }
    }
}

fn acknowledge_memory_pressure_activation() {
    let cpu = get_cpu().get_cpuid();
    MEMORY_PRESSURE_TRACKING.acknowledge(cpu);
}

// Created at the outer pick_next boundary, before its IRQ/queue guards. Even
// an operation that entered while pressure was inactive acknowledges only
// after completing its queue/current publication, closing the activation race.
struct MemoryPressureSafePoint;

impl Drop for MemoryPressureSafePoint {
    fn drop(&mut self) {
        if crate::mem::pressure::reclaim_active_fast() {
            let _irq = IrqGuard::new();
            MEMORY_PRESSURE_TRACKING.begin();
            acknowledge_memory_pressure_activation();
            if MEMORY_PRESSURE_TRACKING.finish() {
                publish_memory_pressure_state();
            }
        }
    }
}

fn memory_pressure_ready_id(task_id: usize, idle_id: usize, reclaim: &[usize]) -> bool {
    task_id != 0 && task_id != idle_id && !reclaim.contains(&task_id)
}

/// The fixed membership snapshot is taken once; no TaskPool lookup occurs
/// while any queue is locked. Unknown/contended state always means false.
fn sample_memory_pressure_full(tracking: &MemoryPressureTracking, reclaim: &[usize]) -> bool {
    if reclaim.is_empty() {
        return false;
    }
    let online = online_cpu_mask();
    if !tracking.all_acknowledged(online) {
        return false;
    }
    for cpu in 0..MAX_NUM_CPUS {
        let idle = IDLE_TASK_IDS[cpu].load(Ordering::SeqCst);
        if online & cpu_mask_bit(cpu) != 0 {
            let current = CURRENT_TASK_IDS[cpu].load(Ordering::SeqCst);
            let previous = SCHEDULE_PREV_TASK[cpu].load(Ordering::SeqCst);
            if memory_pressure_ready_id(current, idle, reclaim)
                || memory_pressure_ready_id(previous, idle, reclaim)
            {
                return false;
            }
        }
        let Some(fair) = FAIR_QUEUES[cpu].try_lock() else {
            return false;
        };
        if fair
            .task_ids()
            .any(|id| memory_pressure_ready_id(id, idle, reclaim))
        {
            return false;
        }
        drop(fair);
        let Some(fixed) = FIXED_QUEUES[cpu].try_lock() else {
            return false;
        };
        if fixed
            .entries
            .keys()
            .any(|&id| memory_pressure_ready_id(id, idle, reclaim))
        {
            return false;
        }
        drop(fixed);
        let Some(deadline) = DEADLINE_QUEUES[cpu].try_lock() else {
            return false;
        };
        if deadline
            .task_ids()
            .any(|id| memory_pressure_ready_id(id, idle, reclaim))
        {
            return false;
        }
    }
    true
}

/// Serialize callbacks without blocking on another publisher (including a
/// reentrant wake). A bounded retry handles a dirty snapshot; sustained churn
/// finishes with false rather than spinning or leaving an obsolete true.
fn publish_memory_pressure_state() {
    let _irq = IrqGuard::new();
    let old = MEMORY_PRESSURE_PUBLISHER.fetch_or(PRESSURE_DIRTY, Ordering::SeqCst);
    if old & PRESSURE_PUBLISHING != 0
        || MEMORY_PRESSURE_PUBLISHER
            .compare_exchange(
                PRESSURE_DIRTY,
                PRESSURE_PUBLISHING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_err()
    {
        return;
    }

    for _ in 0..2 {
        MEMORY_PRESSURE_PUBLISHER.store(PRESSURE_PUBLISHING, Ordering::SeqCst);
        // Reserve the publication revision BEFORE sampling any membership or
        // queue. A later writer invalidates it, never relabels stale data new.
        let revision = MEMORY_PRESSURE_TRACKING.advance_revision();
        let membership = crate::mem::pressure::try_reclaim_tasks_snapshot();
        let (epoch, full) = match membership {
            Some((epoch, tasks, count)) => (
                Some(epoch),
                memory_pressure_snapshot_valid(revision)
                    && sample_memory_pressure_full(&MEMORY_PRESSURE_TRACKING, &tasks[..count])
                    && memory_pressure_snapshot_valid(revision),
            ),
            None => (None, false),
        };
        crate::mem::pressure::scheduler_full_state_changed(revision, full, epoch);
        if MEMORY_PRESSURE_PUBLISHER
            .compare_exchange(PRESSURE_PUBLISHING, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return;
        }
    }
    let revision = MEMORY_PRESSURE_TRACKING.advance_revision();
    crate::mem::pressure::scheduler_full_state_changed(revision, false, None);
    MEMORY_PRESSURE_PUBLISHER.store(0, Ordering::SeqCst);
}

fn cpu_clocks() -> &'static [CpuClock; MAX_NUM_CPUS] {
    CPU_CLOCKS.call_once(|| core::array::from_fn(|_| CpuClock::new()))
}

static CPU_UTIL_AVG: [AtomicU32; MAX_NUM_CPUS] = [const { AtomicU32::new(0) }; MAX_NUM_CPUS];
static CPU_UTIL_MIN: [AtomicU32; MAX_NUM_CPUS] = [const { AtomicU32::new(0) }; MAX_NUM_CPUS];
static CPU_RUNNABLE_TASKS: [AtomicUsize; MAX_NUM_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_NUM_CPUS];

const DEFAULT_CPU_CAPACITY: u32 = 1024;
const MIN_CPU_CAPACITY: u32 = 128;
const EFFICIENCY_CPU_CAPACITY: u32 = 512;
const PERFORMANCE_CPU_CAPACITY: u32 = 1536;
const TASK_LOAD_SCALE: u64 = 1024;
const MAX_PRIORITY_LOAD_BONUS: u64 = 1024;
const SCHED_MIGRATION_COOLDOWN_NS: u64 = 100_000_000;
const SCHED_DEMOTION_MARGIN: u32 = 128;
const SCHED_DEMOTION_SUSTAIN_NS: u64 = 250_000_000;
const SCHED_STEAL_SCAN_LIMIT: usize = 8;
const SCHED_LATERAL_BALANCE_MARGIN: u64 = TASK_LOAD_SCALE / 4;

/// Target fair-scheduling period in nanoseconds. With few runners the queue
/// aims to cycle every task within this window.
const SCHED_LATENCY_NS: u64 = 5_000_000;
/// Per-task minimum quantum in nanoseconds. Below this a task cannot be
/// preempted mid-run, which bounds pick frequency under load.
const SCHED_MIN_GRANULARITY_NS: u64 = 750_000;

/// Compute the fair-scheduling period for a queue with `nr_running` entities.
///
/// Matches Linux's `__sched_period`: when the queue fits inside
/// [`SCHED_LATENCY_NS`], every entity gets a slice each period; otherwise the
/// period grows so each entity receives at least [`SCHED_MIN_GRANULARITY_NS`].
#[inline]
const fn sched_period(nr_running: usize) -> u64 {
    if nr_running * (SCHED_MIN_GRANULARITY_NS as usize) > SCHED_LATENCY_NS as usize {
        (nr_running as u64).saturating_mul(SCHED_MIN_GRANULARITY_NS)
    } else {
        SCHED_LATENCY_NS
    }
}

/// Translate a real-time delta into virtual time for an entity of `weight`.
///
/// Mirrors Linux's `calc_delta_fair`: heavier weights advance virtual time
/// more slowly, so they receive more real CPU per virtual unit. Uses u128
/// intermediates to avoid overflow at hour-scale uptimes.
#[inline]
fn calc_delta_fair(delta_ns: u64, weight: u32) -> u64 {
    if weight == 0 {
        return delta_ns;
    }
    let result = (delta_ns as u128).saturating_mul(NICE_0_LOAD as u128) / weight as u128;
    result.min(u64::MAX as u128) as u64
}

/// Compute the per-entity quantum for a queue whose total weight is
/// `total_weight` and whose scheduling period is `period_ns`.
///
/// `slice = period * weight / total_weight`, clamped to
/// [`SCHED_MIN_GRANULARITY_NS`] so a low-weight task cannot be starved of
/// runnable time.
#[inline]
fn sched_slice(period_ns: u64, weight: u32, total_weight: u64) -> u64 {
    if total_weight == 0 {
        return SCHED_MIN_GRANULARITY_NS;
    }
    let slice = ((period_ns as u128).saturating_mul(weight as u128) / total_weight as u128) as u64;
    slice.max(SCHED_MIN_GRANULARITY_NS)
}

/// Recompute an entity's virtual deadline.
///
/// `deadline = vruntime + calc_delta_fair(slice, weight)`. The fair scheduler
/// picks the eligible entity with the smallest deadline.
#[inline]
fn fair_deadline(vruntime: u64, slice_ns: u64, weight: u32) -> u64 {
    vruntime.saturating_add(calc_delta_fair(slice_ns, weight))
}

/// Convert an entity's remaining virtual request into the wall-time duration
/// for its next one-shot slice timer.
#[inline]
fn fair_slice_remaining_ns(vruntime: u64, deadline: u64, slice_ns: u64, weight: u32) -> u64 {
    if slice_ns == 0 || deadline <= vruntime {
        return slice_ns;
    }

    let remaining_virtual = deadline - vruntime;
    let numerator = (remaining_virtual as u128).saturating_mul(u128::from(weight.max(1)));
    let wall_ns = numerator.saturating_add(u128::from(NICE_0_LOAD - 1)) / u128::from(NICE_0_LOAD);
    let wall_ns = wall_ns.min(u128::from(u64::MAX)) as u64;
    wall_ns.clamp(1, slice_ns)
}

#[inline]
fn renew_deadline_if_consumed(vruntime: u64, deadline: u64, slice_ns: u64, weight: u32) -> u64 {
    if vruntime >= deadline {
        fair_deadline(vruntime, slice_ns, weight)
    } else {
        deadline
    }
}

/// Composite key ordering fair-queue entities.
///
/// Primary key is the virtual deadline (EEVDF picks the smallest eligible
/// deadline). Ties fall back to virtual runtime, then to task id, so two
/// entities with identical EEVDF coordinates still have a deterministic
/// `BTreeMap` order.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Debug)]
struct FairKey {
    deadline: u64,
    vruntime: u64,
    task_id: usize,
}

impl FairKey {
    const fn new(deadline: u64, vruntime: u64, task_id: usize) -> Self {
        Self {
            deadline,
            vruntime,
            task_id,
        }
    }
}

/// Ordering key for partitioned earliest-deadline-first scheduling.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Debug)]
struct DeadlineKey {
    absolute_deadline_ns: u64,
    task_id: usize,
}

impl DeadlineKey {
    const fn new(absolute_deadline_ns: u64, task_id: usize) -> Self {
        Self {
            absolute_deadline_ns,
            task_id,
        }
    }
}

/// Per-CPU runnable deadline tasks ordered by absolute deadline and task ID.
type FixedKey = (core::cmp::Reverse<u8>, u64, usize);
struct FixedQueue {
    tree: BTreeMap<FixedKey, usize>,
    entries: BTreeMap<usize, FixedKey>,
}
impl FixedQueue {
    const fn new() -> Self {
        Self {
            tree: BTreeMap::new(),
            entries: BTreeMap::new(),
        }
    }
    fn insert(&mut self, key: FixedKey) {
        if let Some(old) = self.entries.insert(key.2, key) {
            self.tree.remove(&old);
        }
        self.tree.insert(key, key.2);
    }
    fn remove(&mut self, id: usize) -> bool {
        self.entries
            .remove(&id)
            .is_some_and(|key| self.tree.remove(&key).is_some())
    }
    fn first(&self) -> Option<FixedKey> {
        self.tree.first_key_value().map(|(key, _)| *key)
    }
}

struct DeadlineQueue {
    tree: BTreeMap<DeadlineKey, usize>,
    entries: BTreeMap<usize, DeadlineKey>,
}

impl DeadlineQueue {
    const fn new() -> Self {
        Self {
            tree: BTreeMap::new(),
            entries: BTreeMap::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn insert(&mut self, key: DeadlineKey) {
        debug_assert!(!self.entries.contains_key(&key.task_id));
        self.tree.insert(key, key.task_id);
        self.entries.insert(key.task_id, key);
    }

    fn remove(&mut self, task_id: usize) -> Option<DeadlineKey> {
        let key = self.entries.remove(&task_id)?;
        self.tree.remove(&key);
        Some(key)
    }

    fn peek(&self) -> Option<DeadlineKey> {
        self.tree.first_key_value().map(|(key, _)| *key)
    }

    fn pop(&mut self) -> Option<DeadlineKey> {
        let key = self.peek()?;
        self.remove(key.task_id)
    }

    fn task_ids(&self) -> impl Iterator<Item = usize> + '_ {
        self.entries.keys().copied()
    }

    #[cfg(test)]
    fn clear(&mut self) {
        self.tree.clear();
        self.entries.clear();
    }
}

/// Per-CPU fair run queue.
///
/// Holds runnable task ids keyed by [`FairKey`] for O(log n) eligible
/// min-deadline picks. Authoritative per-entity state (`vruntime`,
/// `deadline`, `slice`, `weight`) lives on [`Task`]; the queue caches only
/// the aggregates needed to advance virtual time without re-scanning.
struct FairQueue {
    tree: BTreeMap<FairKey, usize>,
    entries: BTreeMap<usize, FairKey>,
    weights: BTreeMap<usize, u32>,
    min_vruntime: u64,
    sum_w_vruntime: i128,
    avg_load: u64,
    nr_running: usize,
}

impl FairQueue {
    const fn new() -> Self {
        Self {
            tree: BTreeMap::new(),
            entries: BTreeMap::new(),
            weights: BTreeMap::new(),
            min_vruntime: 0,
            sum_w_vruntime: 0,
            avg_load: 0,
            nr_running: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.nr_running == 0
    }

    fn len(&self) -> usize {
        self.nr_running
    }

    fn contains(&self, task_id: &usize) -> bool {
        self.entries.contains_key(task_id)
    }

    fn task_ids(&self) -> impl Iterator<Item = usize> + '_ {
        self.entries.keys().copied()
    }

    #[cfg(test)]
    fn clear(&mut self) {
        self.tree.clear();
        self.entries.clear();
        self.weights.clear();
        self.min_vruntime = 0;
        self.sum_w_vruntime = 0;
        self.avg_load = 0;
        self.nr_running = 0;
    }

    /// Weighted average virtual runtime over queued entities.
    ///
    /// EEVDF defines `lag_i = avg_vruntime - vruntime_i`; an entity is
    /// eligible iff its lag is non-negative. Returns [`FairQueue::min_vruntime`]
    /// when the queue is empty so the value stays monotonic and sensible.
    fn avg_vruntime(&self) -> u64 {
        if self.avg_load == 0 {
            return self.min_vruntime;
        }
        let avg = self.sum_w_vruntime / self.avg_load as i128;
        if avg < 0 {
            self.min_vruntime
        } else {
            avg as u64
        }
    }

    /// Return the entity key for `task_id`, if it is currently queued.
    #[cfg(test)]
    fn key_for(&self, task_id: usize) -> Option<FairKey> {
        self.entries.get(&task_id).copied()
    }

    /// Insert a freshly-placed entity into the queue.
    ///
    /// Caller is responsible for setting `vruntime`, `deadline`, and `on_rq`
    /// on the [`Task`] before calling this; the queue only indexes what is
    /// already authoritative.
    fn insert(&mut self, task_id: usize, key: FairKey, vruntime: u64, weight: u32) {
        debug_assert!(!self.entries.contains_key(&task_id), "double enqueue");
        self.tree.insert(key, task_id);
        self.entries.insert(task_id, key);
        self.weights.insert(task_id, weight);
        self.sum_w_vruntime = self
            .sum_w_vruntime
            .saturating_add((vruntime as i128).saturating_mul(weight as i128));
        self.avg_load = self.avg_load.saturating_add(weight as u64);
        self.nr_running = self.nr_running.saturating_add(1);
        self.bump_min_vruntime(vruntime);
    }

    /// Remove an entity from the queue using its insertion-time weight so the
    /// weighted-sum bookkeeping stays balanced if its nice value changed.
    fn remove(&mut self, task_id: usize) -> Option<FairKey> {
        let key = self.entries.remove(&task_id)?;
        let weight = self
            .weights
            .remove(&task_id)
            .expect("fair queue weight missing for entity");
        self.tree.remove(&key);
        self.sum_w_vruntime = self
            .sum_w_vruntime
            .saturating_sub((key.vruntime as i128).saturating_mul(weight as i128));
        self.avg_load = self.avg_load.saturating_sub(weight as u64);
        self.nr_running = self.nr_running.saturating_sub(1);
        self.bump_min_vruntime(key.vruntime);
        Some(key)
    }

    /// Re-insert under a new key after `vruntime` or `deadline` advanced,
    /// applying the resulting weighted-sum delta to `sum_w_vruntime`.
    #[cfg(test)]
    fn rekey(&mut self, task_id: usize, vruntime: u64, weight: u32, new_key: FairKey) {
        let prev = self
            .entries
            .remove(&task_id)
            .expect("rekey on missing entity");
        let removed = self.tree.remove(&prev);
        debug_assert!(removed.is_some(), "rekey missing tree entry");
        self.tree.insert(new_key, task_id);
        self.entries.insert(task_id, new_key);
        let prev_weight = self
            .weights
            .insert(task_id, weight)
            .expect("rekey weight missing for entity");
        self.sum_w_vruntime = self
            .sum_w_vruntime
            .saturating_sub((prev.vruntime as i128).saturating_mul(prev_weight as i128))
            .saturating_add((vruntime as i128).saturating_mul(weight as i128));
        self.avg_load = self
            .avg_load
            .saturating_sub(prev_weight as u64)
            .saturating_add(weight as u64);
        self.bump_min_vruntime(vruntime);
    }

    /// Advance the queue's monotonic floor.
    ///
    /// `min_vruntime` is the smaller of the candidate (typically the
    /// currently-running entity's vruntime) and the smallest queued
    /// vruntime. It never decreases. This is the same invariant Linux's
    /// `update_min_vruntime` maintains and is what lets migrating entities
    /// be re-placed without gaining virtual time.
    fn bump_min_vruntime(&mut self, candidate: u64) {
        let min_queued = self.tree.keys().map(|k| k.vruntime).min();
        let new_floor = match min_queued {
            Some(m) => candidate.min(m),
            None => candidate,
        };
        if new_floor > self.min_vruntime {
            self.min_vruntime = new_floor;
        }
    }

    /// Pick the eligible entity with the smallest virtual deadline.
    ///
    /// Returns `None` for an empty queue. If every queued entity is currently
    /// over-served (`lag < 0`), the queue snaps `avg_vruntime` forward to the
    /// smallest queued `vruntime` and re-evaluates, mirroring the
    /// "no eligible entity" rule from Zircon and the EEVDF paper.
    fn pick_eligible_min_deadline(&self) -> Option<FairKey> {
        let avg = self.avg_vruntime();
        // BTreeMap iterates in FairKey order (deadline, vruntime, task_id),
        // so the first queued entity whose vruntime is at or below avg is
        // already the smallest-deadline eligible pick.
        if let Some((&key, _)) = self.tree.iter().find(|(k, _)| k.vruntime <= avg) {
            return Some(key);
        }
        // Nobody eligible: snap avg forward to the smallest queued vruntime
        // and return the smallest-deadline entity at that point.
        let snap = self.tree.keys().map(|k| k.vruntime).min()?;
        self.tree
            .iter()
            .find(|(k, _)| k.vruntime == snap)
            .map(|(k, _)| *k)
    }
}

// DIAGNOSTIC: Set these constants to false after the Apple SMP fork/migration
// experiment. The normal placement and work-stealing code remains below.
const DIAGNOSTIC_PIN_FORK_CHILD_TO_PARENT_CPU: bool = false;
const DIAGNOSTIC_PIN_FORK_CHILD_TO_BSP: bool = false;
const DIAGNOSTIC_DISABLE_IDLE_WORK_STEALING: bool = false;
const DIAGNOSTIC_DISABLE_TASK_MIGRATION: bool = false;
const DIAGNOSTIC_RUN_UNPINNED_TASKS_ON_BSP: bool = false;
// Route selected user task classes to the BSP while leaving the normal
// placement code available for the complementary class.
const DIAGNOSTIC_RUN_ALL_USER_TASKS_ON_BSP: bool = false;
const DIAGNOSTIC_RUN_USER_PROCESS_LEADERS_ON_BSP: bool = false;
const DIAGNOSTIC_RUN_USER_THREADS_ON_BSP: bool = false;
const DIAGNOSTIC_RETAIN_TERMINATED_TASKS: bool = false;

static CPU_CORE_CLASSES: [AtomicU8; MAX_NUM_CPUS] =
    [const { AtomicU8::new(CpuCoreClass::Balanced as u8) }; MAX_NUM_CPUS];
static CPU_CAPACITIES: [AtomicU32; MAX_NUM_CPUS] =
    [const { AtomicU32::new(DEFAULT_CPU_CAPACITY) }; MAX_NUM_CPUS];
const INVALID_CPU_TOPOLOGY_DOMAIN: u32 = u32::MAX;
static CPU_TOPOLOGY_DOMAINS: [AtomicU32; MAX_NUM_CPUS] =
    [const { AtomicU32::new(INVALID_CPU_TOPOLOGY_DOMAIN) }; MAX_NUM_CPUS];
static SCHED_MIGRATIONS_TOTAL: SaturatingCounter = SaturatingCounter::new(0);
static SCHED_MIGRATION_PROMOTIONS: SaturatingCounter = SaturatingCounter::new(0);
static SCHED_MIGRATION_DEMOTIONS: SaturatingCounter = SaturatingCounter::new(0);
static SCHED_MIGRATION_COOLDOWN_SKIPS: SaturatingCounter = SaturatingCounter::new(0);
static SCHED_WORK_STEALS: SaturatingCounter = SaturatingCounter::new(0);

/// Coarse CPU core class used for heterogeneous scheduling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CpuCoreClass {
    /// Energy-efficient core.
    Efficiency = 0,
    /// Default homogeneous core.
    Balanced = 1,
    /// Higher-performance core.
    Performance = 2,
}

impl CpuCoreClass {
    /// Return a stable lowercase name for this core class.
    ///
    /// # Returns
    ///
    /// `"efficiency"`, `"balanced"`, or `"performance"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            CpuCoreClass::Efficiency => "efficiency",
            CpuCoreClass::Balanced => "balanced",
            CpuCoreClass::Performance => "performance",
        }
    }

    /// Return the default relative capacity for this core class.
    ///
    /// # Returns
    ///
    /// Capacity in scheduler units where `1024` is a normal homogeneous CPU.
    pub const fn default_capacity(self) -> u32 {
        match self {
            CpuCoreClass::Efficiency => EFFICIENCY_CPU_CAPACITY,
            CpuCoreClass::Balanced => DEFAULT_CPU_CAPACITY,
            CpuCoreClass::Performance => PERFORMANCE_CPU_CAPACITY,
        }
    }

    const fn from_u8(value: u8) -> Self {
        match value {
            0 => CpuCoreClass::Efficiency,
            2 => CpuCoreClass::Performance,
            _ => CpuCoreClass::Balanced,
        }
    }
}

/// Scheduler-visible CPU topology information.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTopology {
    /// Scheduler CPU ID.
    pub cpu_id: usize,
    /// Coarse CPU core class.
    pub core_class: CpuCoreClass,
    /// Relative compute capacity in scheduler units.
    pub capacity: u32,
    /// Optional scheduler topology domain ID.
    pub domain_id: Option<u32>,
    /// CPU mask for CPUs registered in the same topology domain.
    pub domain_cpus_mask: u64,
}

/// Scheduler CPU accounting snapshot.
#[derive(Debug, Clone, Copy)]
pub struct CpuUsageSnapshot {
    /// Number of CPUs currently known to the scheduler.
    pub online_cpus: usize,
    /// Cumulative non-idle CPU time in nanoseconds.
    pub busy_time_ns: u64,
    /// Cumulative idle task CPU time in nanoseconds.
    pub idle_time_ns: u64,
}

/// Cumulative CPU accounting snapshot for one logical CPU.
#[derive(Debug, Clone, Copy)]
pub struct CpuTimeSnapshot {
    /// Scheduler CPU ID.
    pub cpu_id: usize,
    /// Cumulative non-idle CPU time in nanoseconds.
    pub busy_time_ns: u64,
    /// Cumulative idle task CPU time in nanoseconds.
    pub idle_time_ns: u64,
}

/// Scheduler utilization snapshot for one CPU.
#[derive(Debug, Clone, Copy)]
pub struct CpuUtilSnapshot {
    /// Scheduler CPU ID.
    pub cpu_id: usize,
    /// Exponentially weighted utilization average in [`SCHED_UTIL_SCALE`] units.
    pub util_avg: u32,
    /// Maximum minimum-utilization clamp from runnable tasks on this CPU.
    pub util_min: u32,
    /// Relative CPU capacity in scheduler units.
    pub capacity: u32,
    /// Number of non-idle runnable tasks seen by this CPU.
    pub runnable_tasks: usize,
}

/// Scheduler migration accounting snapshot.
#[derive(Debug, Clone, Copy)]
pub struct SchedulerMigrationStats {
    /// Number of capacity-directed scheduler migrations.
    pub total: u64,
    /// Number of migrations to a higher-capacity CPU.
    pub promotions: u64,
    /// Number of migrations to a lower-capacity CPU.
    pub demotions: u64,
    /// Number of migration opportunities skipped by cooldown.
    pub cooldown_skips: u64,
    /// Number of ready tasks moved by idle-core work stealing.
    pub work_steals: u64,
}

pub fn note_idle_to_user_handoff(cpu_id: usize, task_id: usize) {
    if cpu_id < MAX_NUM_CPUS {
        PENDING_IDLE_TO_USER_TRAP_TASK[cpu_id].store(task_id, Ordering::SeqCst);
    }
}

pub fn take_idle_to_user_handoff(cpu_id: usize, current_task_id: usize) -> bool {
    if cpu_id >= MAX_NUM_CPUS {
        return false;
    }

    PENDING_IDLE_TO_USER_TRAP_TASK[cpu_id]
        .compare_exchange(current_task_id, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// Defer a reschedule request until the current CPU reaches a safe scheduling point.
///
/// # Arguments
///
/// * `cpu_id` - CPU that consumed the reschedule interrupt.
pub fn defer_reschedule(cpu_id: usize) {
    if cpu_id < MAX_NUM_CPUS {
        PENDING_RESCHEDULE[cpu_id].store(true, Ordering::Release);
    }
}

/// Take a deferred reschedule request for a CPU.
///
/// # Arguments
///
/// * `cpu_id` - CPU about to reach a safe scheduling point.
///
/// # Returns
///
/// `true` when a deferred request was pending.
pub fn take_deferred_reschedule(cpu_id: usize) -> bool {
    cpu_id < MAX_NUM_CPUS && PENDING_RESCHEDULE[cpu_id].swap(false, Ordering::AcqRel)
}

fn reserve_reschedule_ipi(cpu_id: usize) -> bool {
    cpu_id < MAX_NUM_CPUS
        && PENDING_RESCHEDULE_IPI[cpu_id]
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
}

/// Acknowledge a consumed hardware reschedule IPI on its target CPU.
///
/// The architecture interrupt handler must call this only after it has
/// acknowledged the hardware IPI source and before it processes or defers the
/// reschedule request. A request that races before this clear is covered by the
/// current handler; one that races after it sends a fresh hardware IPI.
///
/// # Arguments
///
/// * `cpu_id` - Target CPU that consumed the reschedule IPI.
pub fn acknowledge_reschedule_ipi(cpu_id: usize) {
    if cpu_id < MAX_NUM_CPUS {
        PENDING_RESCHEDULE_IPI[cpu_id].swap(false, Ordering::AcqRel);
    }
}

fn request_remote_reschedule(target_cpu: usize) {
    let source_cpu = get_cpu().get_cpuid();
    if target_cpu >= MAX_NUM_CPUS
        || !is_cpu_online(target_cpu)
        || target_cpu == source_cpu
        || !reserve_reschedule_ipi(target_cpu)
    {
        return;
    }

    if !crate::arch::send_reschedule_ipi(target_cpu) {
        panic!(
            "online CPU must accept reschedule IPI: source_cpu={} target_cpu={}",
            source_cpu, target_cpu
        );
    }
}

/// Interrupt `target_cpu`, if it is another CPU, so that it leaves a guest.
#[cfg(feature = "hypervisor")]
pub fn kick_guest_cpu(target_cpu: usize) {
    request_remote_reschedule(target_cpu);
}

/// Have a task that runs on another CPU, in a guest or at user level, return to
/// the kernel, after a signal or a request has been recorded for it.
#[cfg(any(feature = "hypervisor", address_spaces))]
pub fn interrupt_running_task(task: &Task) {
    let cpu = task.running_cpu.load(Ordering::SeqCst);
    if cpu != NO_CPU {
        request_remote_reschedule(cpu);
    }
}

/// Return whether a CPU has completed its initial scheduler task publication.
///
/// A CPU becomes ready only after `start_scheduler()` returns from its first
/// `pick_next()`, which publishes that CPU's current-task state. Interrupt
/// handlers must not enter scheduling before then.
///
/// # Arguments
///
/// * `cpu_id` - Scheduler CPU ID.
///
/// # Returns
///
/// `true` when interrupt-originated scheduling is safe on `cpu_id`.
pub fn scheduler_ready(cpu_id: usize) -> bool {
    cpu_id < MAX_NUM_CPUS && SCHEDULER_READY[cpu_id].load(Ordering::Acquire)
}

/// Return whether an interrupt handler may enter the scheduler on a CPU.
///
/// # Arguments
///
/// * `cpu_id` - Scheduler CPU ID handling the interrupt.
///
/// # Returns
///
/// `true` after the CPU has published its initial current task and the current
/// execution context holds no preemption-disabling guards.
pub fn may_schedule_from_interrupt(cpu_id: usize) -> bool {
    scheduler_ready(cpu_id) && crate::sync::preemptible()
}

#[inline]
fn set_scheduler_ready(cpu_id: usize, ready: bool) {
    assert_valid_cpu_id(cpu_id);
    SCHEDULER_READY[cpu_id].store(ready, Ordering::Release);
}

/// Apply the temporary fork-child affinity used by the SMP diagnostic mode.
///
/// # Arguments
///
/// * `child` - Fully initialized child task that has not been published yet.
/// * `parent_cpu` - CPU currently executing the parent task.
pub fn apply_fork_child_diagnostic_affinity(child: &mut Task, parent_cpu: usize) {
    if DIAGNOSTIC_PIN_FORK_CHILD_TO_BSP {
        child.set_pinned_cpu(Some(BOOT_CPU_ID.load(Ordering::Acquire)));
    } else if DIAGNOSTIC_PIN_FORK_CHILD_TO_PARENT_CPU {
        child.set_pinned_cpu(Some(parent_cpu));
    }
}

fn diagnostic_run_task_on_bsp(task: &Task) -> bool {
    if task.task_type != crate::task::TaskType::User {
        return false;
    }
    if DIAGNOSTIC_RUN_ALL_USER_TASKS_ON_BSP {
        return true;
    }

    task.registered_id().is_some_and(|task_id| {
        let is_process_leader = task_id == task.get_thread_group_id();
        (DIAGNOSTIC_RUN_USER_PROCESS_LEADERS_ON_BSP && is_process_leader)
            || (DIAGNOSTIC_RUN_USER_THREADS_ON_BSP && !is_process_leader)
    })
}

static NEXT_CPU: AtomicUsize = AtomicUsize::new(0);

pub const DEBUG_SMP_TASK_FLOW: bool = false;
/// Enable focused fork-child lifecycle logging and bookkeeping.
pub const DEBUG_FORK_TRACE_LOGGING: bool = false;

static DEBUG_ENQUEUE_SEQ: AtomicUsize = AtomicUsize::new(0);
static DEBUG_REMOTE_ENQUEUE_TASK: [AtomicUsize; MAX_NUM_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_NUM_CPUS];
static DEBUG_REMOTE_ENQUEUE_FROM_CPU: [AtomicUsize; MAX_NUM_CPUS] =
    [const { AtomicUsize::new(NO_CPU) }; MAX_NUM_CPUS];
static DEBUG_REMOTE_ENQUEUE_SEQ: [AtomicUsize; MAX_NUM_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_NUM_CPUS];

const NO_CPU: usize = usize::MAX;

static SCHEDULE_PREV_TASK: [AtomicUsize; MAX_NUM_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_NUM_CPUS];

/// Lock-free scheduler state sampled for a single CPU.
#[derive(Clone, Copy, Debug)]
pub struct SchedulerDiagnosticSnapshot {
    /// Current task ID, or zero when no task is published.
    pub current_task_id: usize,
    /// Whether the published current task is the CPU's idle task.
    pub is_idle: bool,
    /// Whether the CPU has a deferred reschedule request.
    pub pending_reschedule: bool,
}

fn debug_remote_enqueue_snapshot(cpu_id: usize) -> (Option<usize>, usize, usize) {
    let task_id = decode_task_id(DEBUG_REMOTE_ENQUEUE_TASK[cpu_id].load(Ordering::SeqCst));
    let from_cpu = DEBUG_REMOTE_ENQUEUE_FROM_CPU[cpu_id].load(Ordering::SeqCst);
    let seq = DEBUG_REMOTE_ENQUEUE_SEQ[cpu_id].load(Ordering::SeqCst);
    (task_id, from_cpu, seq)
}

fn debug_task_name(task_id: usize) -> alloc::string::String {
    TaskPool::get_task(task_id)
        .map(|task| task.name.read().clone())
        .unwrap_or_else(|| "<missing>".to_string())
}

pub fn debug_log_reschedule_ipi(cpu_id: usize, from_kernel: bool, can_schedule: bool) {
    if !DEBUG_SMP_TASK_FLOW {
        return;
    }

    let (expected_task, from_cpu, seq) = debug_remote_enqueue_snapshot(cpu_id);
    println!(
        "[SMPDBG ipi-recv] cpu={} from_kernel={} can_schedule={} current={:?} expected_task={:?} expected_name={} expected_from={} seq={} ready_len={}",
        cpu_id,
        from_kernel,
        can_schedule,
        current_task_id(cpu_id),
        expected_task,
        expected_task
            .map(debug_task_name)
            .unwrap_or_else(|| "<none>".to_string()),
        from_cpu,
        seq,
        fair_queue(cpu_id).lock().len(),
    );
}

fn release_deferred_prev(cpu_id: usize) {
    let _pressure_change = SchedulerPressureChange::begin();
    let prev_id = SCHEDULE_PREV_TASK[cpu_id].swap(0, Ordering::SeqCst);
    let Some(prev_id) = decode_task_id(prev_id) else {
        return;
    };
    crate::breadcrumb::drop(
        crate::breadcrumb::RELEASE_PREV_ENTER,
        prev_id as u64,
        cpu_id as u64,
    );
    // The lock-free breadcrumb above retains release diagnostics without
    // serializing every traced task switch through the early-console lock.
    // if is_fork_trace_task(prev_id) {
    //     crate::println!(
    //         "[fork-trace] child_task_id={} release-prev-enter cpu={}",
    //         prev_id,
    //         cpu_id,
    //     );
    // }
    let Some(task) = TaskPool::get_task(prev_id) else {
        return;
    };
    if task
        .running_cpu
        .compare_exchange(cpu_id, NO_CPU, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        // Idle tasks are never enqueued into the ready queue. They are
        // selected by the fallback in pick_next() when the queue is empty.
        let idle_id = IDLE_TASK_IDS[cpu_id].load(Ordering::SeqCst);
        if prev_id == idle_id {
            task.state.store(TaskState::Ready, Ordering::SeqCst);
            return;
        }
        let state = task.state.load(Ordering::SeqCst);
        match state {
            // Requeue the previous task after its context has been saved. At
            // this point `running_cpu` has been released, so another CPU may
            // safely claim the saved kernel context from its ready queue.
            TaskState::Ready => {
                if task.deadline_enabled() {
                    let _ = advance_deadline_period(&task, get_time_ns(), None);
                    if !task
                        .deadline_snapshot()
                        .is_some_and(|snapshot| snapshot.throttled)
                    {
                        let target_cpu = task
                            .deadline_snapshot()
                            .map(|snapshot| snapshot.cpu_id)
                            .unwrap_or(cpu_id);
                        if enqueue_deadline(&task) && target_cpu != cpu_id {
                            notify_remote_ready_task(target_cpu, prev_id, "deadline-migrate");
                        }
                    }
                    return;
                }
                let now_ns = get_time_ns();
                let target_cpu = runnable_requeue_target(&task, cpu_id, now_ns, true);
                if target_cpu != cpu_id {
                    record_scheduler_migration(&task, cpu_id, target_cpu, now_ns);
                }
                let mode = if target_cpu == cpu_id {
                    PlaceMode::LocalPreempt
                } else {
                    PlaceMode::Migrate
                };
                push_ready_task_with_mode(target_cpu, prev_id, mode);
                task.last_cpu.store(target_cpu, Ordering::SeqCst);
                if target_cpu != cpu_id {
                    notify_remote_ready_task(target_cpu, prev_id, "migrate-ipi-send");
                }
            }
            TaskState::Zombie => {
                finalize_zombie(prev_id, task.get_parent_id());
            }
            TaskState::Terminated => {
                cleanup_zombie(prev_id);
            }
            TaskState::Running | TaskState::Blocked(_) | TaskState::NotInitialized => {}
        }
        crate::breadcrumb::drop(
            crate::breadcrumb::RELEASE_PREV_DONE,
            prev_id as u64,
            match state {
                TaskState::NotInitialized => 0,
                TaskState::Ready => 1,
                TaskState::Running => 2,
                TaskState::Blocked(_) => 3,
                TaskState::Zombie => 5,
                TaskState::Terminated => 6,
            },
        );
        // if is_fork_trace_task(prev_id) {
        //     crate::println!(
        //         "[fork-trace] child_task_id={} release-prev-done cpu={} state={:?}",
        //         prev_id,
        //         cpu_id,
        //         state,
        //     );
        // }
    }
}

fn runnable_requeue_target(
    task: &Task,
    current_cpu: usize,
    now_ns: u64,
    record_skip: bool,
) -> usize {
    if let Some(snapshot) = task.deadline_snapshot() {
        return snapshot.cpu_id;
    }
    if !task.cpu_allowed(current_cpu) {
        let target_cpu = select_target_cpu_at(Some(task), now_ns);
        if is_cpu_online(target_cpu) && task.cpu_allowed(target_cpu) {
            return target_cpu;
        }
    }

    migration_target_for_task(task, current_cpu, now_ns, record_skip)
        .filter(|&target_cpu| is_cpu_online(target_cpu))
        .unwrap_or(current_cpu)
}

fn current_task_must_switch(task: &Task, current_cpu: usize, now_ns: u64) -> bool {
    if let Some(snapshot) = task.deadline_snapshot() {
        if snapshot.cpu_id != current_cpu || snapshot.throttled || snapshot.remaining_ns == 0 {
            return true;
        }
        return deadline_queue(current_cpu)
            .lock()
            .peek()
            .is_some_and(|key| key.absolute_deadline_ns < snapshot.absolute_deadline_ns);
    }
    if task.fixed_priority.effective() != 0 {
        return !task.cpu_allowed(current_cpu);
    }
    !task.cpu_allowed(current_cpu)
        || migration_target_for_task(task, current_cpu, now_ns, false).is_some()
}

fn task_util_min_by_id(task_id: usize) -> u32 {
    TaskPool::get_task(task_id)
        .map(|task| task.sched_util_min())
        .unwrap_or(0)
}

fn cpu_instant_util(cpu_id: usize) -> (u32, u32, usize) {
    let idle_id = IDLE_TASK_IDS[cpu_id].load(Ordering::SeqCst);
    let mut util = 0u32;
    let mut util_min = 0u32;
    let mut runnable_tasks = 0usize;

    if let Some(task_id) = current_task_id(cpu_id)
        && task_id != idle_id
    {
        runnable_tasks = runnable_tasks.saturating_add(1);
        util = SCHED_UTIL_SCALE;
        util_min = util_min.max(task_util_min_by_id(task_id));
    }

    let queue = fair_queue(cpu_id).lock();
    for task_id in queue.task_ids() {
        if task_id == idle_id {
            continue;
        }
        runnable_tasks = runnable_tasks.saturating_add(1);
        util_min = util_min.max(task_util_min_by_id(task_id));
    }
    drop(queue);

    for task_id in FIXED_QUEUES[cpu_id].lock().entries.keys().copied() {
        if task_id != idle_id {
            runnable_tasks = runnable_tasks.saturating_add(1);
            util_min = util_min.max(task_util_min_by_id(task_id));
        }
    }
    let deadline_queue = deadline_queue(cpu_id).lock();
    for task_id in deadline_queue.task_ids() {
        if task_id == idle_id {
            continue;
        }
        runnable_tasks = runnable_tasks.saturating_add(1);
        util_min = util_min.max(task_util_min_by_id(task_id));
    }
    drop(deadline_queue);

    (
        util.max(util_min).min(SCHED_UTIL_SCALE),
        util_min,
        runnable_tasks,
    )
}

fn update_cpu_util_avg(cpu_id: usize) {
    let (instant, util_min, runnable_tasks) = cpu_instant_util(cpu_id);
    let prev = CPU_UTIL_AVG[cpu_id].load(Ordering::SeqCst);
    let next = if instant > prev {
        prev.saturating_add(instant).div_ceil(2)
    } else {
        prev.saturating_mul(7).saturating_add(instant) / 8
    };
    CPU_UTIL_AVG[cpu_id].store(next.min(SCHED_UTIL_SCALE), Ordering::SeqCst);
    CPU_UTIL_MIN[cpu_id].store(util_min, Ordering::SeqCst);
    CPU_RUNNABLE_TASKS[cpu_id].store(runnable_tasks, Ordering::SeqCst);
}

fn update_scheduler_observers(cpu_id: usize) {
    if !scheduler_ready(cpu_id) {
        return;
    }
    update_cpu_util_avg(cpu_id);
    crate::device::cpufreq::on_scheduler_tick(cpu_id);
}

/// Return scheduler utilization for one CPU.
///
/// # Arguments
///
/// * `cpu_id` - Scheduler CPU ID.
///
/// # Returns
///
/// Current utilization snapshot, or `None` if the CPU ID is invalid.
pub fn cpu_util_snapshot(cpu_id: usize) -> Option<CpuUtilSnapshot> {
    if cpu_id >= MAX_NUM_CPUS {
        return None;
    }

    Some(CpuUtilSnapshot {
        cpu_id,
        util_avg: CPU_UTIL_AVG[cpu_id].load(Ordering::SeqCst),
        util_min: CPU_UTIL_MIN[cpu_id].load(Ordering::SeqCst),
        capacity: cpu_capacity(cpu_id),
        runnable_tasks: CPU_RUNNABLE_TASKS[cpu_id].load(Ordering::SeqCst),
    })
}

/// Return scheduler migration counters.
///
/// # Returns
///
/// Current scheduler migration accounting snapshot.
pub fn scheduler_migration_stats() -> SchedulerMigrationStats {
    SchedulerMigrationStats {
        total: SCHED_MIGRATIONS_TOTAL.snapshot(),
        promotions: SCHED_MIGRATION_PROMOTIONS.snapshot(),
        demotions: SCHED_MIGRATION_DEMOTIONS.snapshot(),
        cooldown_skips: SCHED_MIGRATION_COOLDOWN_SKIPS.snapshot(),
        work_steals: SCHED_WORK_STEALS.snapshot(),
    }
}

fn account_task_switch(cpu_id: usize, old_id: Option<usize>, next_id: Option<usize>) {
    if old_id == next_id {
        return;
    }

    let now_ns = get_time_ns();

    if let Some(old_id) = old_id {
        if let Some(task) = TaskPool::get_task(old_id) {
            let idle_id = IDLE_TASK_IDS[cpu_id].load(Ordering::SeqCst);
            if old_id != idle_id {
                if task.deadline_enabled() {
                    let _ = update_curr_deadline(&task, now_ns);
                } else if task.fixed_priority.effective() == 0 {
                    update_curr_fair(&task, &mut fair_queue(cpu_id).lock(), now_ns);
                } else {
                    task.exec_clock.advance(now_ns);
                }
            }
            task.stop_cpu_accounting(now_ns);
            if old_id != idle_id {
                task.account_sched_util_running(now_ns);
            }
        }
    }

    if let Some(next_id) = next_id {
        if let Some(task) = TaskPool::get_task(next_id) {
            task.start_cpu_accounting(now_ns);
        }
    }
    let idle_id = IDLE_TASK_IDS[cpu_id].load(Ordering::SeqCst);
    let next_activity = next_id.map(|id| {
        if id == idle_id {
            Activity::Idle
        } else {
            Activity::Busy
        }
    });
    cpu_clocks()[cpu_id].switch(now_ns, next_activity);
}

fn account_current_task_slice_boundary(cpu_id: usize) {
    let idle_id = IDLE_TASK_IDS[cpu_id].load(Ordering::SeqCst);
    let Some(task_id) = current_task_id(cpu_id) else {
        return;
    };
    if task_id == idle_id {
        return;
    }
    if let Some(task) = TaskPool::get_task(task_id) {
        let now_ns = get_time_ns();
        if task.deadline_enabled() {
            let _ = update_curr_deadline(&task, now_ns);
        } else if task.fixed_priority.effective() == 0 {
            update_curr_fair(&task, &mut fair_queue(cpu_id).lock(), now_ns);
        } else {
            task.exec_clock.advance(now_ns);
        }
        task.account_sched_util_running(now_ns);
    }
}

fn account_local_fair_clock(cpu_id: usize, now_ns: u64) {
    if get_cpu().get_cpuid() != cpu_id {
        return;
    }
    let idle_id = IDLE_TASK_IDS[cpu_id].load(Ordering::SeqCst);
    let Some(task_id) = current_task_id(cpu_id) else {
        return;
    };
    if task_id == idle_id {
        return;
    }
    if let Some(task) = TaskPool::get_task(task_id)
        && !task.deadline_enabled()
        && task.fixed_priority.effective() == 0
    {
        update_curr_fair(&task, &mut fair_queue(cpu_id).lock(), now_ns);
    }
}

/// Charge the current task's EEVDF runtime through the current timestamp.
///
/// Call this before changing a running task's scheduler weight so elapsed
/// runtime is charged using the weight that applied while it executed.
pub fn account_current_fair_runtime() {
    let cpu_id = get_cpu().get_cpuid();
    account_local_fair_clock(cpu_id, get_time_ns());
}

/// Change a task's nice value while preserving fair-scheduler accounting.
///
/// Running time already consumed is charged with the old weight. A queued task
/// is removed and reinserted so its EEVDF request is rebuilt with the new
/// weight.
///
/// # Arguments
///
/// * `task` - Task whose nice value should change.
/// * `nice` - New validated scheduler nice value.
pub fn update_task_nice(task: &Task, nice: i32) {
    if task.deadline_enabled() || task.fixed_priority.effective() != 0 {
        task.set_nice(nice);
        task.reset_sched_request();
        return;
    }

    let now_ns = get_time_ns();
    let running_cpu = task.running_cpu.load(Ordering::SeqCst);
    if running_cpu < MAX_NUM_CPUS {
        let mut queue = fair_queue(running_cpu).lock();
        if task.running_cpu.load(Ordering::SeqCst) == running_cpu {
            if task.deadline_enabled() {
                task.set_nice(nice);
                task.reset_sched_request();
                return;
            }
            update_curr_fair(task, &mut queue, now_ns);
            task.set_nice(nice);
            task.reset_sched_request();
            drop(queue);
            if running_cpu != get_cpu().get_cpuid() && is_cpu_online(running_cpu) {
                request_remote_reschedule(running_cpu);
            }
            return;
        }
    }

    let task_id = task.get_id();
    let mut queued_cpu = None;
    for_each_online_cpu(|cpu_id| {
        if queued_cpu.is_none() && remove_ready_task_from_cpu(cpu_id, task_id) {
            queued_cpu = Some(cpu_id);
        }
    });

    task.set_nice(nice);
    task.reset_sched_request();
    if let Some(previous_cpu) = queued_cpu {
        let target_cpu = select_enqueue_cpu_for_task(task, previous_cpu, now_ns);
        let mode = if target_cpu == previous_cpu {
            PlaceMode::LocalPreempt
        } else {
            PlaceMode::Migrate
        };
        push_ready_task_with_mode(target_cpu, task_id, mode);
        task.last_cpu.store(target_cpu, Ordering::SeqCst);
        notify_remote_ready_task(target_cpu, task_id, "nice");
    }
}

/// Return a system-wide CPU accounting snapshot.
///
/// # Returns
///
/// Cumulative busy and idle CPU time, including currently running task deltas.
pub fn cpu_usage_snapshot() -> CpuUsageSnapshot {
    let now_ns = get_time_ns();
    let mut busy_time_ns = 0u64;
    let mut idle_time_ns = 0u64;
    // Each CPU contributes one coherent sample. This is an aggregate, not a
    // simultaneous transaction across every online CPU.
    for_each_online_cpu(|cpu_id| {
        let (busy, idle) = cpu_clocks()[cpu_id].snapshot(now_ns);
        busy_time_ns = busy_time_ns.saturating_add(busy);
        idle_time_ns = idle_time_ns.saturating_add(idle);
    });
    CpuUsageSnapshot {
        online_cpus: num_online_cpus(),
        busy_time_ns,
        idle_time_ns,
    }
}

/// Return cumulative busy and idle time for one logical CPU.
///
/// The snapshot includes the elapsed time of the task currently running on the
/// CPU, even when that task has not switched out yet.
///
/// # Arguments
///
/// * `cpu_id` - Scheduler CPU ID.
///
/// # Returns
///
/// Per-CPU accounting, or `None` when the CPU ID is invalid or offline.
pub fn cpu_time_snapshot(cpu_id: usize) -> Option<CpuTimeSnapshot> {
    if cpu_id >= MAX_NUM_CPUS || !is_cpu_online(cpu_id) {
        return None;
    }

    let (busy_time_ns, idle_time_ns) = cpu_clocks()[cpu_id].snapshot(get_time_ns());

    Some(CpuTimeSnapshot {
        cpu_id,
        busy_time_ns,
        idle_time_ns,
    })
}

pub fn complete_deferred_context_switch(cpu_id: usize) {
    release_deferred_prev(cpu_id);
}

fn try_claim_ready_task(task: &Task, cpu_id: usize) -> bool {
    if task
        .running_cpu
        .compare_exchange(NO_CPU, cpu_id, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }
    if task
        .state
        .compare_exchange(
            TaskState::Ready,
            TaskState::Running,
            Ordering::SeqCst,
            Ordering::SeqCst,
        )
        .is_err()
    {
        task.running_cpu.store(NO_CPU, Ordering::SeqCst);
        match task.state.load(Ordering::SeqCst) {
            TaskState::Zombie => finalize_zombie(task.get_id(), task.get_parent_id()),
            TaskState::Terminated => cleanup_zombie(task.get_id()),
            TaskState::Running
            | TaskState::Ready
            | TaskState::Blocked(_)
            | TaskState::NotInitialized => {}
        }
        return false;
    }
    task.last_cpu.store(cpu_id, Ordering::SeqCst);
    true
}

fn reject_disallowed_claim(task: &Task, cpu_id: usize, now_ns: u64) -> bool {
    if task_can_run_on_cpu(task, cpu_id, now_ns) {
        return false;
    }
    if task
        .running_cpu
        .compare_exchange(cpu_id, NO_CPU, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return true;
    }

    match task.state.compare_exchange(
        TaskState::Running,
        TaskState::Ready,
        Ordering::SeqCst,
        Ordering::SeqCst,
    ) {
        Ok(_) | Err(TaskState::Ready) => {
            let target_cpu = select_target_cpu_at(Some(task), now_ns);
            push_ready_task_with_mode(target_cpu, task.get_id(), PlaceMode::Migrate);
            task.last_cpu.store(target_cpu, Ordering::SeqCst);
            notify_remote_ready_task(target_cpu, task.get_id(), "affinity-claim");
        }
        Err(TaskState::Zombie) => finalize_zombie(task.get_id(), task.get_parent_id()),
        Err(TaskState::Terminated) => cleanup_zombie(task.get_id()),
        Err(TaskState::NotInitialized | TaskState::Running | TaskState::Blocked(_)) => {}
    }
    true
}

fn invalidate_local_slice(cpu_id: usize) {
    let (active, task_id) = {
        let mut state = slice_states()[cpu_id].lock();
        let task_id = state.task_id;
        state.generation = state.generation.saturating_add(1);
        state.need_resched = false;
        state.task_id = None;
        state.task_generation = None;
        let active = state.active.take();
        publish_slice_action(
            cpu_id,
            &state,
            SLICE_DIAGNOSTIC_INVALIDATED,
            task_id,
            active
                .as_ref()
                .map_or(0, |active| active.handler.diagnostic_token()),
            active
                .as_ref()
                .and_then(|active| active.handle)
                .map_or(0, |handle| handle.id),
        );
        (active, task_id)
    };
    if let Some(active) = active {
        if let Some(handle) = active.handle {
            let cancelled = cancel_timer(handle);
            let state = slice_states()[cpu_id].lock();
            publish_slice_action(
                cpu_id,
                &state,
                if cancelled {
                    SLICE_DIAGNOSTIC_CANCELLED
                } else {
                    SLICE_DIAGNOSTIC_CANCEL_MISSED
                },
                task_id,
                active.handler.diagnostic_token(),
                handle.id,
            );
        }
    }
}

fn arm_local_slice(cpu_id: usize, task_id: usize) {
    let idle_id = IDLE_TASK_IDS[cpu_id].load(Ordering::SeqCst);
    if task_id == idle_id {
        return;
    }
    let Some(task) = TaskPool::get_task(task_id) else {
        return;
    };
    let Some(task_generation) = get_task_pool().task_generation(task_id) else {
        return;
    };
    let now_ns = get_time_ns();
    let deadline = deadline_snapshot_for_slice(&task, now_ns);
    if deadline.is_some_and(|snapshot| snapshot.throttled || snapshot.remaining_ns == 0) {
        // A deadline task with no budget is parked until its replenishment
        // timer fires. Arming a 1ns slice here would spin reschedules while
        // the task remains ineligible.
        defer_reschedule(cpu_id);
        return;
    }
    let fair = task.fair_request.snapshot();
    let fair_vruntime_ns = fair.vruntime;
    let fair_vdeadline_ns = fair.deadline;
    let fair_slice_ns = fair.slice_ns;
    let is_fixed = task.fixed_priority.effective() != 0;
    let duration_ns = if let Some(snapshot) = deadline {
        snapshot.remaining_ns
    } else if is_fixed {
        task.time_slice_duration_ns()
    } else {
        if fair_slice_ns == 0 {
            task.time_slice_duration_ns()
        } else {
            fair_slice_remaining_ns(
                fair_vruntime_ns,
                fair_vdeadline_ns,
                fair_slice_ns,
                task.sched_weight(),
            )
        }
    };
    let deadline_anomaly = deadline.is_some_and(|snapshot| {
        snapshot.throttled || snapshot.remaining_ns == 0 || snapshot.absolute_deadline_ns <= now_ns
    });
    let fair_anomaly = deadline.is_none()
        && !is_fixed
        && (duration_ns == 0 || (fair_slice_ns != 0 && fair_vdeadline_ns <= fair_vruntime_ns));
    drop(task);
    let handler = Arc::new(SliceTimerHandler {
        cpu_id,
        task_id,
        task_generation,
    });
    let token = handler.diagnostic_token();
    let (generation, replaced) = {
        let mut state = slice_states()[cpu_id].lock();
        state.generation = state.generation.saturating_add(1);
        state.need_resched = false;
        state.task_id = Some(task_id);
        state.task_generation = Some(task_generation);
        let replaced = state.active.replace(ActiveSlice {
            handle: None,
            handler: handler.clone(),
        });
        let mut diagnostic = SliceDiagnosticSnapshot {
            action: SLICE_DIAGNOSTIC_ARM_PREPARE,
            task_id: task_id as u64,
            token,
            handle_id: 0,
            generation: state.generation,
            duration_ns,
            timer_deadline_ns: now_ns.saturating_add(duration_ns),
            fair_vruntime_ns,
            fair_vdeadline_ns,
            deadline_remaining_ns: deadline.map_or(0, |snapshot| snapshot.remaining_ns),
            deadline_absolute_ns: deadline.map_or(0, |snapshot| snapshot.absolute_deadline_ns),
            flags: deadline.map_or(0, |snapshot| {
                SLICE_DIAGNOSTIC_FLAG_DEADLINE
                    | if snapshot.throttled {
                        SLICE_DIAGNOSTIC_FLAG_THROTTLED
                    } else {
                        0
                    }
            }),
        };
        diagnostic.generation = state.generation;
        SLICE_DIAGNOSTICS[cpu_id].publish(diagnostic);
        (state.generation, replaced)
    };
    // Cancel and release superseded callbacks outside the slice-state lock.
    if let Some(replaced) = replaced {
        if let Some(handle) = replaced.handle {
            let _ = cancel_timer(handle);
        }
    }
    if (deadline_anomaly || fair_anomaly) && should_log_deadline_slice_anomaly(cpu_id, now_ns) {
        let timer = crate::timer::timer_diagnostic_snapshot(cpu_id);
        let timer_available = timer.is_some();
        let timer = timer.unwrap_or_default();
        crate::emergency_println!(
            "[sched-timer-anomaly] cpu={} task={} class={} throttled={} remaining={} abs={} now={} duration={} vruntime={} vdeadline={} fair_slice={} timer_available={} queue_head={} queue_hard={} programmed_id={} programmed_deadline={}",
            cpu_id,
            task_id,
            if deadline.is_some() {
                "deadline"
            } else {
                "fair"
            },
            deadline.is_some_and(|snapshot| snapshot.throttled),
            deadline.map_or(0, |snapshot| snapshot.remaining_ns),
            deadline.map_or(0, |snapshot| snapshot.absolute_deadline_ns),
            now_ns,
            duration_ns,
            fair_vruntime_ns,
            fair_vdeadline_ns,
            fair_slice_ns,
            timer_available,
            timer.queue.head_id,
            timer.queue.head_hard_deadline_ns,
            timer.programmed_id,
            timer.programmed_deadline_ns,
        );
    }
    let timer_handler: Arc<dyn TimerHandler> = handler.clone();
    let deadline_ns = get_time_ns().saturating_add(duration_ns);
    let handle = if deadline.is_some() {
        add_scheduler_timer(deadline_ns, &timer_handler, 0)
    } else {
        add_timer(
            deadline_ns,
            crate::timer::TimerPrecision::Exact,
            &timer_handler,
            0,
        )
    };
    let keep_handle = {
        let mut state = slice_states()[cpu_id].lock();
        if state.generation == generation
            && state.task_id == Some(task_id)
            && state.task_generation == Some(task_generation)
            && state
                .active
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(&active.handler, &handler))
        {
            state
                .active
                .as_mut()
                .expect("matched active callback")
                .handle = Some(handle);
            publish_slice_action(
                cpu_id,
                &state,
                SLICE_DIAGNOSTIC_ARMED,
                Some(task_id),
                token,
                handle.id,
            );
            true
        } else {
            publish_slice_action(
                cpu_id,
                &state,
                SLICE_DIAGNOSTIC_ARM_RACED,
                Some(task_id),
                token,
                handle.id,
            );
            false
        }
    };
    if !keep_handle {
        let _ = cancel_timer(handle);
    }
}

/// Return the deadline state that is valid at the final slice-arm boundary.
///
/// Runnable enqueue and deadline selection normally advance an expired period,
/// but the period can end after selection and before the local timer is armed.
/// Refreshing here prevents a task that wakes near its period boundary from
/// running with a stale absolute deadline and preserves period catch-up/miss
/// accounting through the normal replenishment path.
fn deadline_snapshot_for_slice(task: &Task, now_ns: u64) -> Option<TaskDeadlineSnapshot> {
    let mut snapshot = task.deadline_snapshot();
    if snapshot.is_some_and(|snapshot| now_ns >= snapshot.next_replenishment_ns) {
        let _ = advance_deadline_period(task, now_ns, None);
        snapshot = task.deadline_snapshot();
    }
    snapshot
}

fn replace_local_slice(cpu_id: usize, next_task_id: Option<usize>) {
    invalidate_local_slice(cpu_id);
    if let Some(task_id) = next_task_id {
        arm_local_slice(cpu_id, task_id);
    }
}

fn take_local_slice_reschedule(cpu_id: usize) -> bool {
    if cpu_id >= MAX_NUM_CPUS {
        return false;
    }

    let mut state = slice_states()[cpu_id].lock();
    let requested = state.need_resched;
    state.need_resched = false;
    if requested {
        let task_id = state.task_id;
        let active = state.active.as_ref();
        publish_slice_action(
            cpu_id,
            &state,
            SLICE_DIAGNOSTIC_RESCHEDULE_TAKEN,
            task_id,
            active
                .as_ref()
                .map_or(0, |active| active.handler.diagnostic_token()),
            active
                .as_ref()
                .and_then(|active| active.handle)
                .map_or(0, |handle| handle.id),
        );
    }
    requested
}

/// Consume a scheduler slice-expiry request after local software timer callbacks.
///
/// Architecture interrupt layers retain the trapframe and pass whether entering
/// the scheduler is safe for this interrupt origin. A deferred request is never
/// lost when the interrupted context is kernel or guest state.
pub fn handle_timer_reschedule(
    cpu_id: usize,
    trapframe: &mut Trapframe,
    can_schedule: bool,
) -> bool {
    let requested = take_local_slice_reschedule(cpu_id);
    let deferred = take_deferred_reschedule(cpu_id);
    let needs_idle_handoff = current_task_is_idle(cpu_id) && has_ready_tasks(cpu_id);
    if !(requested || deferred || needs_idle_handoff) {
        return false;
    }
    if can_schedule && may_schedule_from_interrupt(cpu_id) {
        schedule(trapframe);
        true
    } else {
        defer_reschedule(cpu_id);
        false
    }
}

/// Consume a local slice expiry while the CPU is executing a guest.
///
/// Guest trapframes describe guest state and must never be passed to the host
/// scheduler. This helper consumes the local slice request, records deferred
/// host scheduler work, and reports whether guest execution must exit.
///
/// # Arguments
///
/// * `cpu_id` - CPU handling the guest-originated host timer IRQ.
///
/// # Returns
///
/// `true` when the guest must return to the host so the deferred schedule can
/// be consumed at a host-safe point.
pub fn consume_guest_timer_reschedule(cpu_id: usize) -> bool {
    if cpu_id >= MAX_NUM_CPUS {
        return false;
    }

    let requested = take_local_slice_reschedule(cpu_id);
    let deferred = take_deferred_reschedule(cpu_id);
    let needs_idle_handoff = current_task_is_idle(cpu_id) && has_ready_tasks(cpu_id);
    if requested || deferred || needs_idle_handoff {
        defer_reschedule(cpu_id);
        true
    } else {
        false
    }
}

/// Refresh the current non-idle task's local slice after its duration changes.
pub fn refresh_current_task_slice(cpu_id: usize) {
    if current_task_is_idle(cpu_id) {
        return;
    }
    replace_local_slice(cpu_id, current_task_id(cpu_id));
}

/// Register a CPU as available to the scheduler.
///
/// Architecture boot code must initialize the CPU's local interrupt controller
/// and reschedule-IPI transport before calling this function. Once registered,
/// remote scheduler operations may immediately send an IPI to the CPU.
///
/// # Arguments
///
/// * `cpu_id` - Logical CPU that has completed per-CPU interrupt setup.
///
/// # Returns
///
/// This function returns no value.
pub fn register_online_cpu(cpu_id: usize) {
    let _pressure_change = SchedulerPressureChange::begin();
    mark_cpu_online(cpu_id);
}

/// Record that `cpu_id` runs kernel code. [`register_online_cpu`] does this
/// for the scheduler, together with its memory-pressure bookkeeping.
pub fn mark_cpu_online(cpu_id: usize) {
    debug_assert!(cpu_id < MAX_NUM_CPUS);
    if cpu_id < MAX_NUM_CPUS {
        ONLINE_CPU_MASK.fetch_or(1usize << cpu_id, Ordering::Release);
    }
}

fn cpu_mask_bit(cpu_id: usize) -> u64 {
    if cpu_id >= u64::BITS as usize {
        0
    } else {
        1u64 << cpu_id
    }
}

/// Return a bitmask of scheduler-online CPUs.
///
/// # Returns
///
/// A CPU mask with bit `n` set when scheduler CPU `n` is online. The configured
/// CPU count must fit a native word; the diagnostic return type remains u64.
pub fn online_cpu_mask() -> u64 {
    ONLINE_CPU_MASK.load(Ordering::Acquire) as u64
}

#[inline]
fn online_cpu_ids_from_mask(mask: u64) -> impl Iterator<Item = usize> {
    (0..MAX_NUM_CPUS).filter(move |&cpu_id| mask & cpu_mask_bit(cpu_id) != 0)
}

#[inline]
fn online_cpu_ids() -> impl Iterator<Item = usize> {
    online_cpu_ids_from_mask(online_cpu_mask())
}

#[inline]
fn online_cpu_id_at(mask: u64, index: usize) -> usize {
    online_cpu_ids_from_mask(mask)
        .nth(index)
        .expect("online CPU index must be within the snapshot")
}

fn sanitize_cpu_capacity(core_class: CpuCoreClass, capacity: u32) -> u32 {
    let capacity = if capacity == 0 {
        core_class.default_capacity()
    } else {
        capacity
    };
    capacity.max(MIN_CPU_CAPACITY)
}

/// Register scheduler topology information for a CPU.
///
/// Architecture code can call this during boot after discovering CPU topology
/// from FDT, ACPI, firmware, or platform-specific tables. CPUs default to
/// [`CpuCoreClass::Balanced`] with capacity `1024` if no topology is registered.
///
/// # Arguments
///
/// * `cpu_id` - Scheduler CPU ID.
/// * `core_class` - Coarse core class used for placement tie-breaking.
/// * `capacity` - Relative compute capacity. Pass `0` to use the class default.
///
/// # Returns
///
/// `Ok(())` on success, or an error if `cpu_id` is outside the supported range.
pub fn register_cpu_topology(
    cpu_id: usize,
    core_class: CpuCoreClass,
    capacity: u32,
) -> Result<(), &'static str> {
    if cpu_id >= MAX_NUM_CPUS {
        return Err("CPU ID out of bounds");
    }

    CPU_CORE_CLASSES[cpu_id].store(core_class as u8, Ordering::SeqCst);
    CPU_CAPACITIES[cpu_id].store(
        sanitize_cpu_capacity(core_class, capacity),
        Ordering::SeqCst,
    );
    Ok(())
}

/// Register scheduler topology domain information for a CPU.
///
/// Architecture code should call this when firmware exposes a stable CPU
/// grouping, such as an Apple Silicon performance/DVFS domain. The scheduler
/// treats missing domain information as "unknown" rather than as a stable ABI.
///
/// # Arguments
///
/// * `cpu_id` - Scheduler CPU ID.
/// * `domain_id` - Platform topology domain identifier.
///
/// # Returns
///
/// `Ok(())` on success, or an error if the CPU ID or domain ID is invalid.
pub fn register_cpu_topology_domain(cpu_id: usize, domain_id: u32) -> Result<(), &'static str> {
    if cpu_id >= MAX_NUM_CPUS {
        return Err("CPU ID out of bounds");
    }
    if domain_id == INVALID_CPU_TOPOLOGY_DOMAIN {
        return Err("Invalid CPU topology domain");
    }

    CPU_TOPOLOGY_DOMAINS[cpu_id].store(domain_id, Ordering::SeqCst);
    Ok(())
}

/// Return the registered topology domain for a CPU.
///
/// # Arguments
///
/// * `cpu_id` - Scheduler CPU ID.
///
/// # Returns
///
/// The registered domain ID, or `None` if the CPU ID is invalid or the
/// platform did not provide domain information.
pub fn cpu_topology_domain(cpu_id: usize) -> Option<u32> {
    if cpu_id >= MAX_NUM_CPUS {
        return None;
    }

    let domain_id = CPU_TOPOLOGY_DOMAINS[cpu_id].load(Ordering::SeqCst);
    (domain_id != INVALID_CPU_TOPOLOGY_DOMAIN).then_some(domain_id)
}

fn cpu_topology_domain_mask(domain_id: u32) -> u64 {
    let mut mask = 0u64;
    for cpu_id in 0..MAX_NUM_CPUS {
        if cpu_topology_domain(cpu_id) == Some(domain_id) {
            mask |= cpu_mask_bit(cpu_id);
        }
    }
    mask
}

/// Return the online CPU mask for a scheduler topology domain.
///
/// # Arguments
///
/// * `domain_id` - Platform topology domain identifier.
///
/// # Returns
///
/// A CPU mask containing online CPUs in the requested domain. CPU IDs that do
/// not fit in a 64-bit mask are omitted.
pub fn cpu_topology_domain_online_mask(domain_id: u32) -> u64 {
    online_cpu_ids()
        .filter(|&cpu_id| cpu_topology_domain(cpu_id) == Some(domain_id))
        .fold(0u64, |mask, cpu_id| mask | cpu_mask_bit(cpu_id))
}

/// Return scheduler topology information for a CPU.
///
/// # Arguments
///
/// * `cpu_id` - Scheduler CPU ID.
///
/// # Returns
///
/// The registered topology information, or `None` if `cpu_id` is invalid.
pub fn cpu_topology(cpu_id: usize) -> Option<CpuTopology> {
    if cpu_id >= MAX_NUM_CPUS {
        return None;
    }

    let core_class = CpuCoreClass::from_u8(CPU_CORE_CLASSES[cpu_id].load(Ordering::SeqCst));
    let domain_id = cpu_topology_domain(cpu_id);
    Some(CpuTopology {
        cpu_id,
        core_class,
        capacity: sanitize_cpu_capacity(core_class, CPU_CAPACITIES[cpu_id].load(Ordering::SeqCst)),
        domain_id,
        domain_cpus_mask: domain_id.map(cpu_topology_domain_mask).unwrap_or(0),
    })
}

fn cpu_capacity(cpu_id: usize) -> u32 {
    cpu_topology(cpu_id)
        .map(|topology| topology.capacity)
        .unwrap_or(DEFAULT_CPU_CAPACITY)
}

fn task_load_weight(task: Option<&Task>) -> u64 {
    let Some(task) = task else {
        return TASK_LOAD_SCALE;
    };

    let priority = task.priority.load(Ordering::SeqCst) as u64;
    let bonus = core::cmp::min(priority, MAX_PRIORITY_LOAD_BONUS);
    TASK_LOAD_SCALE.saturating_add(bonus)
}

fn runnable_task_weight(task_id: usize) -> u64 {
    task_load_weight(TaskPool::get_task(task_id).as_deref())
}

fn task_load_score_on_cpu(task: &Task, cpu_id: usize) -> u64 {
    task_load_weight(Some(task)).saturating_mul(TASK_LOAD_SCALE) / cpu_capacity(cpu_id) as u64
}

fn task_present_on_cpu(cpu_id: usize, task_id: usize) -> bool {
    if task_id == 0 {
        return false;
    }

    if current_task_id(cpu_id) == Some(task_id) {
        return true;
    }

    fair_queue(cpu_id).lock().contains(&task_id)
        || FIXED_QUEUES[cpu_id].lock().entries.contains_key(&task_id)
}

fn cpu_runnable_weight(cpu_id: usize) -> u64 {
    let idle_id = IDLE_TASK_IDS[cpu_id].load(Ordering::SeqCst);
    let mut weight = 0u64;

    if let Some(task_id) = current_task_id(cpu_id) {
        if task_id != idle_id {
            weight = weight.saturating_add(runnable_task_weight(task_id));
        }
    }

    let queue = fair_queue(cpu_id).lock();
    for task_id in queue.task_ids() {
        if task_id != idle_id {
            weight = weight.saturating_add(runnable_task_weight(task_id));
        }
    }

    drop(queue);
    for task_id in FIXED_QUEUES[cpu_id].lock().entries.keys().copied() {
        if task_id != idle_id {
            weight = weight.saturating_add(runnable_task_weight(task_id));
        }
    }
    weight
}

fn cpu_load_score(cpu_id: usize) -> u64 {
    let capacity = cpu_capacity(cpu_id) as u64;
    cpu_runnable_weight(cpu_id).saturating_mul(TASK_LOAD_SCALE) / capacity
}

fn cpu_load_score_with_task(cpu_id: usize, task: &Task) -> u64 {
    let score = cpu_load_score(cpu_id);
    if task
        .registered_id()
        .is_some_and(|task_id| task_present_on_cpu(cpu_id, task_id))
    {
        score
    } else {
        score.saturating_add(task_load_score_on_cpu(task, cpu_id))
    }
}

fn cpu_load_score_without_task(cpu_id: usize, task: &Task) -> u64 {
    let score = cpu_load_score(cpu_id);
    if task
        .registered_id()
        .is_some_and(|task_id| task_present_on_cpu(cpu_id, task_id))
    {
        score.saturating_sub(task_load_score_on_cpu(task, cpu_id))
    } else {
        score
    }
}

fn task_effective_util(task: Option<&Task>, now_ns: u64) -> u32 {
    let Some(task) = task else {
        return 0;
    };

    core::cmp::max(task.sched_util_avg_snapshot(now_ns), task.sched_util_min())
        .min(SCHED_UTIL_SCALE)
}

fn task_min_cpu_capacity_at(task: Option<&Task>, now_ns: u64) -> u32 {
    let preference_min = match task.map(Task::core_preference) {
        Some(TaskCorePreference::Performance) => DEFAULT_CPU_CAPACITY,
        _ => MIN_CPU_CAPACITY,
    };
    core::cmp::max(preference_min, task_effective_util(task, now_ns))
}

/// Return the scheduler capacity required by a task at a point in time.
///
/// This combines measured utilization, the task's `util_min` clamp, and its
/// core preference hint. It is intended for diagnostics and should match the
/// placement policy's capacity floor.
///
/// # Arguments
///
/// * `task` - Task whose placement capacity should be reported.
/// * `now_ns` - Current monotonic timestamp in nanoseconds.
///
/// # Returns
///
/// Required CPU capacity in scheduler units.
pub fn task_required_capacity_snapshot(task: &Task, now_ns: u64) -> u32 {
    task_min_cpu_capacity_at(Some(task), now_ns)
}

fn cpu_better_for_preference(
    candidate_cpu: usize,
    best_cpu: usize,
    preference: TaskCorePreference,
) -> bool {
    let candidate_capacity = cpu_capacity(candidate_cpu);
    let best_capacity = cpu_capacity(best_cpu);

    match preference {
        TaskCorePreference::Efficiency => candidate_capacity < best_capacity,
        TaskCorePreference::Performance => candidate_capacity > best_capacity,
        TaskCorePreference::Any => candidate_capacity < best_capacity,
    }
}

fn select_target_cpu_at(task: Option<&Task>, now_ns: u64) -> usize {
    if let Some(snapshot) = task.and_then(Task::deadline_snapshot) {
        return snapshot.cpu_id;
    }
    let boot_cpu = BOOT_CPU_ID.load(Ordering::Acquire);
    if task.is_some_and(diagnostic_run_task_on_bsp)
        && task.is_none_or(|task| task.cpu_allowed(boot_cpu))
    {
        return boot_cpu;
    }
    if DIAGNOSTIC_RUN_UNPINNED_TASKS_ON_BSP
        && task.is_none_or(|task| task.pinned_cpu().is_none() && task.cpu_allowed(boot_cpu))
    {
        return boot_cpu;
    }

    let online_mask = online_cpu_mask();
    let online_count = online_mask.count_ones() as usize;
    if online_count == 0 {
        return 0;
    }

    let preference = task
        .map(Task::core_preference)
        .unwrap_or(TaskCorePreference::Any);
    let min_capacity = task_min_cpu_capacity_at(task, now_ns);
    let start = NEXT_CPU.fetch_add(1, Ordering::Relaxed);
    let mut fallback: Option<(usize, u64)> = None;
    let mut best: Option<(usize, u64)> = None;

    for offset in 0..online_count {
        let cpu_id = online_cpu_id_at(online_mask, (start + offset) % online_count);
        if task.is_some_and(|task| !task.cpu_allowed(cpu_id)) {
            continue;
        }
        let score = cpu_load_score(cpu_id);

        if fallback
            .map(|(best_cpu, best_score)| {
                score < best_score
                    || (score == best_score
                        && cpu_better_for_preference(cpu_id, best_cpu, preference))
            })
            .unwrap_or(true)
        {
            fallback = Some((cpu_id, score));
        }

        if cpu_capacity(cpu_id) < min_capacity {
            continue;
        }

        if best
            .map(|(best_cpu, best_score)| {
                score < best_score
                    || (score == best_score
                        && cpu_better_for_preference(cpu_id, best_cpu, preference))
            })
            .unwrap_or(true)
        {
            best = Some((cpu_id, score));
        }
    }

    best.or(fallback).map(|(cpu_id, _)| cpu_id).unwrap_or(0)
}

fn select_target_cpu(task: Option<&Task>) -> usize {
    select_target_cpu_at(task, get_time_ns())
}

fn select_enqueue_cpu_for_task(task: &Task, requested_cpu: usize, now_ns: u64) -> usize {
    if let Some(snapshot) = task.deadline_snapshot() {
        return snapshot.cpu_id;
    }
    let boot_cpu = BOOT_CPU_ID.load(Ordering::Acquire);
    if diagnostic_run_task_on_bsp(task) && task.cpu_allowed(boot_cpu) {
        return boot_cpu;
    }
    if let Some(pinned_cpu) = task.pinned_cpu() {
        return pinned_cpu;
    }
    if DIAGNOSTIC_RUN_UNPINNED_TASKS_ON_BSP {
        if task.cpu_allowed(boot_cpu) {
            return boot_cpu;
        }
    }

    let selected = select_target_cpu_at(Some(task), now_ns);
    let selected_score = cpu_load_score(selected);
    if is_cpu_online(requested_cpu)
        && task.cpu_allowed(requested_cpu)
        && cpu_capacity(requested_cpu) >= task_min_cpu_capacity_at(Some(task), now_ns)
        && cpu_load_score(requested_cpu) <= selected_score
    {
        requested_cpu
    } else {
        selected
    }
}

fn task_can_run_on_cpu(task: &Task, cpu_id: usize, _now_ns: u64) -> bool {
    if let Some(snapshot) = task.deadline_snapshot() {
        return snapshot.cpu_id == cpu_id && is_cpu_online(cpu_id);
    }
    if !is_cpu_online(cpu_id) {
        return false;
    }
    if diagnostic_run_task_on_bsp(task) && cpu_id != BOOT_CPU_ID.load(Ordering::Acquire) {
        return false;
    }
    if !task.cpu_allowed(cpu_id) {
        return false;
    }

    // CPU capacity is a placement preference, not a runnability constraint.
    // `select_target_cpu_at` already prefers a CPU that satisfies the task's
    // current utilization clamp. If no allowed online CPU can satisfy it, the
    // selector deliberately returns its least-loaded fallback. Rejecting that
    // same fallback here creates a permanent enqueue -> reject -> re-enqueue
    // loop on heterogeneous systems. Linux likewise lets affinity-valid tasks
    // run on a lower-capacity CPU when no better CPU is available, then uses
    // balancing to promote them when possible.
    true
}

fn steal_candidate_from_cpu(
    victim_cpu: usize,
    target_cpu: usize,
    now_ns: u64,
) -> Option<(usize, u64)> {
    let idle_id = IDLE_TASK_IDS[victim_cpu].load(Ordering::SeqCst);
    let queue = fair_queue(victim_cpu).lock();
    let mut weight = 0u64;
    let mut candidate = None;

    for task_id in queue.task_ids() {
        if task_id == idle_id {
            continue;
        }

        weight = weight.saturating_add(runnable_task_weight(task_id));
        if candidate.is_some() {
            continue;
        }

        let Some(task) = TaskPool::get_task(task_id) else {
            continue;
        };
        if task.running_cpu.load(Ordering::SeqCst) != NO_CPU {
            continue;
        }
        if !matches!(task.state.load(Ordering::SeqCst), TaskState::Ready) {
            continue;
        }
        if !task_can_run_on_cpu(&task, target_cpu, now_ns) {
            continue;
        }
        if migration_cooldown_active(&task, now_ns, false) {
            continue;
        }

        candidate = Some(task_id);
    }

    candidate.map(|task_id| (task_id, weight))
}

fn remove_ready_task_from_cpu(cpu_id: usize, task_id: usize) -> bool {
    let _pressure_change = SchedulerPressureChange::begin();
    let Some(task) = TaskPool::get_task(task_id) else {
        return false;
    };
    if remove_deadline_task_from_cpu(cpu_id, &task) {
        return true;
    }
    let removed = FIXED_QUEUES[cpu_id].lock().remove(task_id)
        || fair_queue(cpu_id).lock().remove(task_id).is_some();
    if removed {
        task.sched_on_rq.store(false, Ordering::SeqCst);
    }
    removed
}

fn steal_fixed_task(target_cpu: usize, now_ns: u64) -> Option<usize> {
    let _pressure_change = SchedulerPressureChange::begin();
    let mut best: Option<(FixedKey, usize)> = None;
    for_each_online_cpu(|cpu| {
        if cpu == target_cpu {
            return;
        }
        let queue = FIXED_QUEUES[cpu].lock();
        for key in queue.tree.keys().copied() {
            let Some(task) = TaskPool::get_task(key.2) else {
                continue;
            };
            if task.running_cpu.load(Ordering::SeqCst) != NO_CPU
                || task.state.load(Ordering::SeqCst) != TaskState::Ready
                || !task_can_run_on_cpu(&task, target_cpu, now_ns)
            {
                continue;
            }
            if best.is_none_or(|(selected, _)| key < selected) {
                best = Some((key, cpu));
            }
            break;
        }
    });
    let (key, cpu) = best?;
    if !remove_ready_task_from_cpu(cpu, key.2) {
        return None;
    }
    let task = TaskPool::get_task(key.2)?;
    if !try_claim_ready_task(&task, target_cpu) {
        if task.state.load(Ordering::SeqCst) == TaskState::Ready
            && task.running_cpu.load(Ordering::SeqCst) == NO_CPU
        {
            push_ready_task_with_mode(cpu, key.2, PlaceMode::LocalPreempt);
        }
        return None;
    }
    if reject_disallowed_claim(&task, target_cpu, now_ns) {
        return None;
    }
    record_work_steal(&task, now_ns);
    Some(key.2)
}

fn steal_ready_task_for_cpu(target_cpu: usize, now_ns: u64) -> Option<usize> {
    let _pressure_change = SchedulerPressureChange::begin();
    if let Some(task) = steal_fixed_task(target_cpu, now_ns) {
        return Some(task);
    }
    let online_mask = online_cpu_mask();
    let online_count = online_mask.count_ones() as usize;
    if online_count <= 1 || online_mask & cpu_mask_bit(target_cpu) == 0 {
        return None;
    }

    let start = NEXT_CPU.fetch_add(1, Ordering::Relaxed);
    let mut scanned = 0usize;
    let mut best: Option<(usize, usize, u64)> = None;

    for offset in 0..online_count {
        if scanned >= SCHED_STEAL_SCAN_LIMIT {
            break;
        }

        let victim_cpu = online_cpu_id_at(online_mask, (start + offset) % online_count);
        if victim_cpu == target_cpu {
            continue;
        }
        scanned = scanned.saturating_add(1);

        let Some((task_id, weight)) = steal_candidate_from_cpu(victim_cpu, target_cpu, now_ns)
        else {
            continue;
        };
        if weight == 0 {
            continue;
        }

        if best
            .map(|(_, _, best_weight)| weight > best_weight)
            .unwrap_or(true)
        {
            best = Some((victim_cpu, task_id, weight));
        }
    }
    let (victim_cpu, task_id, _) = best?;
    if !remove_ready_task_from_cpu(victim_cpu, task_id) {
        return None;
    }

    let Some(task) = TaskPool::get_task(task_id) else {
        return None;
    };
    {
        let queue = fair_queue(target_cpu).lock();
        place_entity(&task, &queue, PlaceMode::Migrate);
    }
    if !try_claim_ready_task(&task, target_cpu) {
        if matches!(task.state.load(Ordering::SeqCst), TaskState::Ready)
            && task.running_cpu.load(Ordering::SeqCst) == NO_CPU
        {
            push_ready_task_with_mode(victim_cpu, task_id, PlaceMode::LocalPreempt);
        }
        return None;
    }
    if reject_disallowed_claim(&task, target_cpu, now_ns) {
        return None;
    }

    record_work_steal(&task, now_ns);
    Some(task_id)
}

fn select_wake_cpu_for_task(task: &Task, now_ns: u64) -> usize {
    if let Some(snapshot) = task.deadline_snapshot() {
        return snapshot.cpu_id;
    }
    let boot_cpu = BOOT_CPU_ID.load(Ordering::Acquire);
    if diagnostic_run_task_on_bsp(task) && task.cpu_allowed(boot_cpu) {
        return boot_cpu;
    }
    if let Some(pinned_cpu) = task.pinned_cpu() {
        return pinned_cpu;
    }
    if DIAGNOSTIC_RUN_UNPINNED_TASKS_ON_BSP {
        if task.cpu_allowed(boot_cpu) {
            return boot_cpu;
        }
    }

    let min_capacity = task_min_cpu_capacity_at(Some(task), now_ns);
    let selected = select_target_cpu_at(Some(task), now_ns);
    let selected_score = cpu_load_score(selected);
    let last = task.last_cpu.load(Ordering::SeqCst);
    if is_cpu_online(last)
        && task.cpu_allowed(last)
        && cpu_capacity(last) >= min_capacity
        && cpu_load_score(last) <= selected_score
    {
        last
    } else {
        let current = get_cpu().get_cpuid();
        if is_cpu_online(current)
            && task.cpu_allowed(current)
            && cpu_capacity(current) >= min_capacity
            && cpu_load_score(current) <= selected_score
        {
            current
        } else {
            selected
        }
    }
}

/// Normalize an explicit wake target against the same placement policy used by
/// regular wakeups. Explicit callers must not enqueue a task on an offline CPU
/// or override affinity and diagnostic placement constraints.
fn normalize_wake_cpu_for_task(task: &Task, requested_cpu: usize, now_ns: u64) -> Option<usize> {
    if let Some(snapshot) = task.deadline_snapshot() {
        return (is_cpu_online(snapshot.cpu_id)
            && task_can_run_on_cpu(task, snapshot.cpu_id, now_ns))
        .then_some(snapshot.cpu_id);
    }
    if is_cpu_online(requested_cpu) && task_can_run_on_cpu(task, requested_cpu, now_ns) {
        return Some(requested_cpu);
    }

    let fallback_cpu = select_wake_cpu_for_task(task, now_ns);
    (is_cpu_online(fallback_cpu) && task_can_run_on_cpu(task, fallback_cpu, now_ns))
        .then_some(fallback_cpu)
}

fn select_lower_capacity_cpu(task: &Task, current_cpu: usize, min_capacity: u32) -> Option<usize> {
    let current_capacity = cpu_capacity(current_cpu);
    let preference = task.core_preference();
    let mut best: Option<(usize, u64)> = None;

    for cpu_id in online_cpu_ids() {
        if cpu_id == current_cpu {
            continue;
        }
        if !task.cpu_allowed(cpu_id) {
            continue;
        }

        let capacity = cpu_capacity(cpu_id);
        if capacity >= current_capacity || capacity < min_capacity {
            continue;
        }

        let score = cpu_load_score(cpu_id);
        if best
            .map(|(best_cpu, best_score)| {
                score < best_score
                    || (score == best_score
                        && (cpu_better_for_preference(cpu_id, best_cpu, preference)
                            || cpu_capacity(cpu_id) < cpu_capacity(best_cpu)))
            })
            .unwrap_or(true)
        {
            best = Some((cpu_id, score));
        }
    }

    best.map(|(cpu_id, _)| cpu_id)
}

fn same_balance_domain(current_cpu: usize, candidate_cpu: usize) -> bool {
    match (
        cpu_topology_domain(current_cpu),
        cpu_topology_domain(candidate_cpu),
    ) {
        (Some(current_domain), Some(candidate_domain)) => current_domain == candidate_domain,
        (None, None) => cpu_capacity(current_cpu) == cpu_capacity(candidate_cpu),
        _ => false,
    }
}

fn select_lateral_balance_cpu(
    task: &Task,
    current_cpu: usize,
    now_ns: u64,
    required_capacity: u32,
) -> Option<usize> {
    if num_online_cpus() <= 1 {
        return None;
    }

    let current_score = cpu_load_score_with_task(current_cpu, task);
    let current_after = cpu_load_score_without_task(current_cpu, task);
    let mut best: Option<(usize, u64)> = None;

    for cpu_id in online_cpu_ids() {
        if cpu_id == current_cpu {
            continue;
        }
        if !same_balance_domain(current_cpu, cpu_id) {
            continue;
        }
        if cpu_capacity(cpu_id) < required_capacity {
            continue;
        }
        if !task_can_run_on_cpu(task, cpu_id, now_ns) {
            continue;
        }

        let target_score = cpu_load_score(cpu_id);
        let target_after = target_score.saturating_add(task_load_score_on_cpu(task, cpu_id));
        let before_max = current_score.max(target_score);
        let after_max = current_after.max(target_after);
        if after_max.saturating_add(SCHED_LATERAL_BALANCE_MARGIN) >= before_max {
            continue;
        }

        if best
            .map(|(_, best_after)| target_after < best_after)
            .unwrap_or(true)
        {
            best = Some((cpu_id, target_after));
        }
    }

    best.map(|(cpu_id, _)| cpu_id)
}

fn migration_cooldown_active(task: &Task, now_ns: u64, record_skip: bool) -> bool {
    let last_migration_ns = task.sched_last_migration_ns();
    let active = last_migration_ns != 0
        && now_ns.saturating_sub(last_migration_ns) < SCHED_MIGRATION_COOLDOWN_NS;
    if active && record_skip {
        SCHED_MIGRATION_COOLDOWN_SKIPS.add(1);
    }
    active
}

fn demotion_low_util_sustained(task: &Task, now_ns: u64) -> bool {
    let low_util_since_ns = task.note_sched_low_util(now_ns);
    now_ns.saturating_sub(low_util_since_ns) >= SCHED_DEMOTION_SUSTAIN_NS
}

fn migration_target_for_task(
    task: &Task,
    current_cpu: usize,
    now_ns: u64,
    record_skip: bool,
) -> Option<usize> {
    if DIAGNOSTIC_DISABLE_TASK_MIGRATION {
        return None;
    }
    if !is_cpu_online(current_cpu) {
        return None;
    }

    let current_capacity = cpu_capacity(current_cpu);
    let required_capacity = task_min_cpu_capacity_at(Some(task), now_ns);

    if required_capacity > current_capacity {
        task.clear_sched_low_util();
        let target_cpu = select_target_cpu_at(Some(task), now_ns);
        let target_capacity = cpu_capacity(target_cpu);
        if target_cpu != current_cpu
            && target_capacity > current_capacity
            && target_capacity >= required_capacity
        {
            if migration_cooldown_active(&task, now_ns, record_skip) {
                return None;
            }
            return Some(target_cpu);
        }
        return None;
    }

    if current_capacity > required_capacity.saturating_add(SCHED_DEMOTION_MARGIN) {
        if let Some(target_cpu) = select_lower_capacity_cpu(task, current_cpu, required_capacity) {
            if demotion_low_util_sustained(task, now_ns) {
                if migration_cooldown_active(&task, now_ns, record_skip) {
                    return None;
                }
                return Some(target_cpu);
            }
        } else {
            task.clear_sched_low_util();
        }
    } else {
        task.clear_sched_low_util();
    }

    if let Some(target_cpu) =
        select_lateral_balance_cpu(task, current_cpu, now_ns, required_capacity)
    {
        if migration_cooldown_active(&task, now_ns, record_skip) {
            return None;
        }
        return Some(target_cpu);
    }

    None
}

fn record_work_steal(task: &Task, now_ns: u64) {
    SCHED_WORK_STEALS.add(1);
    task.mark_sched_migrated(now_ns);
}

fn record_scheduler_migration(task: &Task, from_cpu: usize, to_cpu: usize, now_ns: u64) {
    if from_cpu == to_cpu {
        return;
    }

    let from_capacity = cpu_capacity(from_cpu);
    let to_capacity = cpu_capacity(to_cpu);
    SCHED_MIGRATIONS_TOTAL.add(1);
    if to_capacity > from_capacity {
        SCHED_MIGRATION_PROMOTIONS.add(1);
    } else if to_capacity < from_capacity {
        SCHED_MIGRATION_DEMOTIONS.add(1);
    }
    task.mark_sched_migrated(now_ns);
}

fn notify_remote_ready_task(target_cpu: usize, task_id: usize, label: &'static str) {
    if !is_cpu_online(target_cpu) || target_cpu == get_cpu().get_cpuid() {
        return;
    }

    if DEBUG_SMP_TASK_FLOW {
        let seq = DEBUG_ENQUEUE_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        DEBUG_REMOTE_ENQUEUE_TASK[target_cpu]
            .store(encode_task_id(Some(task_id)), Ordering::SeqCst);
        DEBUG_REMOTE_ENQUEUE_FROM_CPU[target_cpu].store(get_cpu().get_cpuid(), Ordering::SeqCst);
        DEBUG_REMOTE_ENQUEUE_SEQ[target_cpu].store(seq, Ordering::SeqCst);
        println!(
            "[SMPDBG {}] seq={} from_cpu={} target_cpu={} task={} name={} ready_len={}",
            label,
            seq,
            get_cpu().get_cpuid(),
            target_cpu,
            task_id,
            debug_task_name(task_id),
            fair_queue(target_cpu).lock().len(),
        );
    }
    request_remote_reschedule(target_cpu);
}

pub fn for_each_online_cpu<F: FnMut(usize)>(mut f: F) {
    for cpu_id in online_cpu_ids() {
        f(cpu_id);
    }
}

pub fn num_online_cpus() -> usize {
    online_cpu_mask().count_ones() as usize
}

/// Reconcile a runnable task after its allowed CPU mask changes.
///
/// A queued task is moved immediately when its current queue is no longer
/// allowed. A task running on a newly disallowed CPU receives a reschedule IPI;
/// the normal switch path then requeues it on an allowed CPU.
///
/// # Arguments
///
/// * `task` - Task whose affinity mask was just replaced.
pub fn reconcile_task_affinity(task: &Task) {
    let _pressure_change = SchedulerPressureChange::begin();
    let running_cpu = task.running_cpu.load(Ordering::SeqCst);
    if running_cpu != NO_CPU {
        if !task.cpu_allowed(running_cpu) && is_cpu_online(running_cpu) {
            request_remote_reschedule(running_cpu);
        }
        return;
    }

    if !matches!(task.state.load(Ordering::SeqCst), TaskState::Ready) {
        return;
    }

    let task_id = task.get_id();
    let mut removed = false;
    for_each_online_cpu(|cpu_id| {
        if !removed && !task.cpu_allowed(cpu_id) {
            removed = remove_ready_task_from_cpu(cpu_id, task_id);
        }
    });
    if !removed {
        return;
    }

    let target_cpu = select_target_cpu_at(Some(task), get_time_ns());
    push_ready_task_with_mode(target_cpu, task_id, PlaceMode::Migrate);
    task.last_cpu.store(target_cpu, Ordering::SeqCst);
    notify_remote_ready_task(target_cpu, task_id, "affinity");
}

/// Register the logical CPU that entered the architecture-independent kernel.
///
/// # Arguments
///
/// * `cpu_id` - Logical scheduler CPU ID supplied in [`crate::BootInfo`].
pub fn register_boot_cpu(cpu_id: usize) {
    debug_assert!(cpu_id < MAX_NUM_CPUS);
    BOOT_CPU_ID.store(cpu_id, Ordering::Release);
}

/// Select a target CPU for a new task.
///
/// This uses registered CPU capacity and the task's heterogeneous scheduling
/// hint. If no CPU is online yet, CPU 0 is returned as the boot-time fallback.
///
/// # Arguments
///
/// * `task` - Task to place.
///
/// # Returns
///
/// Selected scheduler CPU ID.
pub fn select_cpu_for_task(task: &Task) -> usize {
    if let Some(pinned_cpu) = task.pinned_cpu() {
        return pinned_cpu;
    }

    select_target_cpu(Some(task))
}

/// Select a target CPU when no task-specific placement data is available.
///
/// # Returns
///
/// Selected scheduler CPU ID.
pub fn select_cpu() -> usize {
    select_target_cpu(None)
}

/// Return whether a scheduler CPU is online.
///
/// # Arguments
///
/// * `cpu_id` - Scheduler CPU ID.
///
/// # Returns
///
/// `true` if the CPU is registered as online.
pub fn is_cpu_online(cpu_id: usize) -> bool {
    cpu_id < MAX_NUM_CPUS && online_cpu_mask() & cpu_mask_bit(cpu_id) != 0
}

#[inline]
fn assert_valid_cpu_id(cpu_id: usize) {
    debug_assert!(cpu_id < CpuLocal::<usize>::cpu_count());
}

#[inline]
fn encode_task_id(task_id: Option<usize>) -> usize {
    task_id.unwrap_or(0)
}

#[inline]
fn decode_task_id(task_id: usize) -> Option<usize> {
    if task_id == 0 { None } else { Some(task_id) }
}

/// Return a lock-free diagnostic snapshot for a scheduler CPU.
///
/// # Arguments
///
/// * `cpu_id` - Scheduler CPU whose atomic state should be sampled.
///
/// # Returns
///
/// The published current task, idle state, and pending-reschedule state, or
/// `None` when `cpu_id` is outside the supported CPU range.
///
/// This accessor takes no scheduler locks and performs no task lookup, so it
/// may be used by interrupt-context diagnostics.
pub fn diagnostic_snapshot(cpu_id: usize) -> Option<SchedulerDiagnosticSnapshot> {
    if cpu_id >= MAX_NUM_CPUS {
        return None;
    }

    let current_task_id = CURRENT_TASK_IDS[cpu_id].load(Ordering::Relaxed);
    let idle_task_id = IDLE_TASK_IDS[cpu_id].load(Ordering::Relaxed);
    Some(SchedulerDiagnosticSnapshot {
        current_task_id,
        is_idle: idle_task_id != 0 && current_task_id == idle_task_id,
        pending_reschedule: PENDING_RESCHEDULE[cpu_id].load(Ordering::Relaxed),
    })
}

#[inline]
fn fair_queue(cpu_id: usize) -> &'static IrqSpinLock<FairQueue> {
    assert_valid_cpu_id(cpu_id);
    &FAIR_QUEUES[cpu_id]
}

#[inline]
fn deadline_queue(cpu_id: usize) -> &'static IrqSpinLock<DeadlineQueue> {
    assert_valid_cpu_id(cpu_id);
    &DEADLINE_QUEUES[cpu_id]
}

fn validate_deadline_params(params: TaskDeadlineParams) -> Result<(), &'static str> {
    if params.runtime_ns == 0
        || params.runtime_ns > params.deadline_ns
        || params.deadline_ns > params.period_ns
    {
        return Err("Invalid deadline reservation parameters");
    }
    if params.deadline_ns != params.period_ns {
        return Err("Constrained deadline reservations are not supported yet");
    }
    Ok(())
}

fn scheduler_affinity_snapshot(task: &Task) -> SchedulerAffinity {
    let mask = task.cpu_affinity_mask();
    match task.scheduler_affinity_kind() {
        SCHED_AFFINITY_KIND_ANY if task.resource_membership.allowed_cpus() == usize::MAX => {
            SchedulerAffinity::Any
        }
        SCHED_AFFINITY_KIND_SINGLE if mask.is_power_of_two() => {
            SchedulerAffinity::Single(mask.trailing_zeros() as usize)
        }
        SCHED_AFFINITY_KIND_MASK => SchedulerAffinity::Mask(mask),
        _ => SchedulerAffinity::Mask(mask),
    }
}

fn supported_cpu_mask() -> usize {
    if MAX_NUM_CPUS >= usize::BITS as usize {
        usize::MAX
    } else {
        (1usize << MAX_NUM_CPUS) - 1
    }
}

fn validate_scheduler_affinity(
    task: &Task,
    affinity: SchedulerAffinity,
) -> Result<(), SchedulerControlResult> {
    let mask = match affinity {
        SchedulerAffinity::Any => usize::MAX,
        SchedulerAffinity::Single(cpu) => 1usize.checked_shl(cpu as u32).unwrap_or(0),
        SchedulerAffinity::Mask(mask) => mask,
    };
    if mask & task.resource_membership.allowed_cpus() & online_cpu_mask() as usize == 0 {
        return Err(SchedulerControlResult::EmptyCpuMask);
    }
    match affinity {
        SchedulerAffinity::Any => Ok(()),
        SchedulerAffinity::Single(cpu_id) => {
            if cpu_id >= MAX_NUM_CPUS || !is_cpu_online(cpu_id) {
                Err(SchedulerControlResult::CpuOffline)
            } else {
                Ok(())
            }
        }
        SchedulerAffinity::Mask(mask) => {
            if mask & !supported_cpu_mask() != 0 {
                return Err(SchedulerControlResult::InvalidArgument);
            }
            if mask & online_cpu_mask() as usize == 0 {
                Err(SchedulerControlResult::EmptyCpuMask)
            } else {
                Ok(())
            }
        }
    }
}

fn publish_scheduler_affinity(task: &Task, affinity: SchedulerAffinity) {
    match affinity {
        SchedulerAffinity::Any => {
            task.set_scheduler_affinity_config(SCHED_AFFINITY_KIND_ANY, supported_cpu_mask())
        }
        SchedulerAffinity::Single(cpu_id) => {
            task.set_scheduler_affinity_config(SCHED_AFFINITY_KIND_SINGLE, 1usize << cpu_id)
        }
        SchedulerAffinity::Mask(mask) => {
            task.set_scheduler_affinity_config(SCHED_AFFINITY_KIND_MASK, mask)
        }
    }
}

fn cancel_replenishment(timer: Option<TimerHandle>, handler: Option<Arc<DeadlineTimerHandler>>) {
    if let Some(timer) = timer {
        let _ = cancel_timer(timer);
    }
    // Keep ownership until cancellation completes, and deallocate outside the
    // task's deadline-state guard.
    drop(handler);
}

fn initialize_deadline_state(
    task: &Task,
    params: TaskDeadlineParams,
    cpu_id: usize,
    units: u32,
    now_ns: u64,
) {
    let mut state = task.deadline.lock();
    debug_assert!(state.params.is_none());
    state.generation = state.generation.wrapping_add(1);
    task.resource_membership.record_deadline_cpu(Some(cpu_id));
    state.params = Some(params);
    state.remaining_ns = params.runtime_ns;
    state.absolute_deadline_ns = now_ns.saturating_add(params.deadline_ns);
    state.next_replenishment_ns = now_ns.saturating_add(params.period_ns);
    state.cpu_id = cpu_id;
    state.throttled = false;
    state.deadline_misses = 0;
    state.budget_overruns = 0;
    state.admission_units = units;
    state.replenishment_timer = None;
    state.replenishment_handler = None;
    task.exec_clock.start(now_ns);
}

fn reconfigure_deadline_state(
    task: &Task,
    params: TaskDeadlineParams,
    target_cpu: usize,
    units: u32,
) -> SchedulerControlResult {
    let (old_cpu, old_units) = {
        let state = task.deadline.lock();
        let Some(_) = state.params else {
            return SchedulerControlResult::InvalidArgument;
        };
        (state.cpu_id, state.admission_units)
    };

    if old_cpu == target_cpu {
        if units > old_units && reserve_deadline_bandwidth(target_cpu, units - old_units).is_err() {
            return SchedulerControlResult::AdmissionFailed;
        }
    } else if reserve_deadline_bandwidth(target_cpu, units).is_err() {
        return SchedulerControlResult::AdmissionFailed;
    }

    let now_ns = get_time_ns();
    let _ = update_curr_deadline(task, now_ns);
    let (timer, handler) = {
        let mut state = task.deadline.lock();
        if state.params.is_none() {
            if old_cpu == target_cpu && units > old_units {
                release_deadline_bandwidth(target_cpu, units - old_units);
            } else if old_cpu != target_cpu {
                release_deadline_bandwidth(target_cpu, units);
            }
            return SchedulerControlResult::Busy;
        }
        let timer = state.replenishment_timer.take();
        let handler = state.replenishment_handler.take();
        state.generation = state.generation.wrapping_add(1);
        state.params = Some(params);
        state.remaining_ns = params.runtime_ns;
        state.absolute_deadline_ns = now_ns.saturating_add(params.deadline_ns);
        state.next_replenishment_ns = now_ns.saturating_add(params.period_ns);
        task.resource_membership
            .record_deadline_cpu(Some(target_cpu));
        state.cpu_id = target_cpu;
        state.throttled = false;
        state.deadline_misses = 0;
        state.budget_overruns = 0;
        state.admission_units = units;
        task.exec_clock.start(now_ns);
        (timer, handler)
    };
    cancel_replenishment(timer, handler);

    if old_cpu == target_cpu {
        if old_units > units {
            release_deadline_bandwidth(old_cpu, old_units - units);
        }
    } else {
        release_deadline_bandwidth(old_cpu, old_units);
    }
    SchedulerControlResult::Ok
}

fn publish_fair_fallback(task: &Task, attributes: SchedulerAttr, reset_request: bool) {
    task.set_nice(attributes.nice);
    let _ = task.set_sched_util_min(attributes.util_min);
    publish_scheduler_affinity(task, attributes.affinity);
    if reset_request {
        task.reset_sched_request();
    }
}

fn apply_scheduler_attributes(task: &Task, attributes: SchedulerAttr) -> SchedulerControlResult {
    if !(SCHED_NICE_MIN..=SCHED_NICE_MAX).contains(&attributes.nice)
        || attributes.util_min > SCHED_UTIL_SCALE
    {
        return SchedulerControlResult::InvalidArgument;
    }
    if let Err(result) = validate_scheduler_affinity(task, attributes.affinity) {
        return result;
    }

    match attributes.policy {
        SchedulerPolicy::Fifo { priority } => {
            if priority == 0 {
                return SchedulerControlResult::InvalidArgument;
            }
            if !task
                .credentials
                .read()
                .permits(crate::shield::identity::MANAGE_SCHEDULING)
            {
                return SchedulerControlResult::PermissionDenied;
            }
            if task.deadline_enabled() {
                release_task_deadline(task);
            }
            publish_fair_fallback(task, attributes, true);
            if set_task_fifo_priority(task, priority).is_err() {
                return SchedulerControlResult::Busy;
            }
            SchedulerControlResult::Ok
        }
        SchedulerPolicy::Fair => {
            let previous = task.fixed_priority.effective();
            task.fixed_priority.configure(0);
            fixed_priority_changed(task, previous);
            if task.deadline_enabled() {
                let _ = update_curr_deadline(task, get_time_ns());
                release_task_deadline(task);
            } else if attributes.nice != task.nice() {
                account_current_fair_runtime();
            }
            publish_fair_fallback(task, attributes, true);
            SchedulerControlResult::Ok
        }
        SchedulerPolicy::Deadline { params, cpu_id } => {
            if validate_deadline_params(params).is_err() {
                return SchedulerControlResult::InvalidArgument;
            }
            if cpu_id >= MAX_NUM_CPUS || !is_cpu_online(cpu_id) {
                return SchedulerControlResult::CpuOffline;
            }
            if task.resource_membership.allowed_cpus() & (1usize << cpu_id) == 0 {
                return SchedulerControlResult::EmptyCpuMask;
            }
            let Ok(units) = deadline_bandwidth_units(params) else {
                return SchedulerControlResult::InvalidArgument;
            };

            if let Some(snapshot) = task.deadline_snapshot() {
                if snapshot.params == params && snapshot.cpu_id == cpu_id {
                    publish_fair_fallback(task, attributes, false);
                    return SchedulerControlResult::Ok;
                }
                let result = reconfigure_deadline_state(task, params, cpu_id, units);
                if result == SchedulerControlResult::Ok {
                    publish_fair_fallback(task, attributes, false);
                }
                return result;
            }

            if reserve_deadline_bandwidth(cpu_id, units).is_err() {
                return SchedulerControlResult::AdmissionFailed;
            }
            account_current_fair_runtime();
            let now_ns = get_time_ns();
            task.fixed_priority.configure(0);
            initialize_deadline_state(task, params, cpu_id, units, now_ns);
            publish_fair_fallback(task, attributes, false);
            SchedulerControlResult::Ok
        }
    }
}

fn apply_current_task_scheduler_transaction(
    task: &Task,
    transaction: SchedulerTransaction,
) -> SchedulerControlResult {
    let Ok(_placement_transaction) = crate::task::resource_group::transaction() else {
        return SchedulerControlResult::Busy;
    };
    match transaction {
        SchedulerTransaction::Attributes(attributes) => {
            apply_scheduler_attributes(task, attributes)
        }
        SchedulerTransaction::FairFields { nice, util_min } => {
            if nice.is_some_and(|nice| !(SCHED_NICE_MIN..=SCHED_NICE_MAX).contains(&nice))
                || util_min.is_some_and(|util_min| util_min > SCHED_UTIL_SCALE)
            {
                return SchedulerControlResult::InvalidArgument;
            }
            if !task.deadline_enabled() && nice.is_some_and(|nice| nice != task.nice()) {
                account_current_fair_runtime();
            }
            if let Some(nice) = nice {
                task.set_nice(nice);
                task.reset_sched_request();
            }
            if let Some(util_min) = util_min {
                let _ = task.set_sched_util_min(util_min);
            }
            SchedulerControlResult::Ok
        }
        SchedulerTransaction::Affinity(affinity) => {
            if task.deadline_enabled() {
                return SchedulerControlResult::InvalidArgument;
            }
            if let Err(result) = validate_scheduler_affinity(task, affinity) {
                return result;
            }
            publish_scheduler_affinity(task, affinity);
            SchedulerControlResult::Ok
        }
        SchedulerTransaction::LegacyDeadline(params) => match params {
            Some(params) => {
                if validate_deadline_params(params).is_err() || task.deadline_enabled() {
                    return SchedulerControlResult::InvalidArgument;
                }
                let cpu_id = get_cpu().get_cpuid();
                if !is_cpu_online(cpu_id) {
                    return SchedulerControlResult::CpuOffline;
                }
                if task.resource_membership.allowed_cpus() & (1usize << cpu_id) == 0 {
                    return SchedulerControlResult::EmptyCpuMask;
                }
                let Ok(units) = deadline_bandwidth_units(params) else {
                    return SchedulerControlResult::InvalidArgument;
                };
                if reserve_deadline_bandwidth(cpu_id, units).is_err() {
                    return SchedulerControlResult::AdmissionFailed;
                }
                account_current_fair_runtime();
                initialize_deadline_state(task, params, cpu_id, units, get_time_ns());
                SchedulerControlResult::Ok
            }
            None => {
                if !task.deadline_enabled() {
                    return SchedulerControlResult::InvalidArgument;
                }
                let _ = update_curr_deadline(task, get_time_ns());
                release_task_deadline(task);
                task.reset_sched_request();
                task.exec_clock.start(get_time_ns());
                SchedulerControlResult::Ok
            }
        },
    }
}

fn current_scheduler_task() -> Result<CurrentTaskRef, SchedulerControlResult> {
    let cpu_id = get_cpu().get_cpuid();
    current_task(cpu_id).ok_or(SchedulerControlResult::Busy)
}

/// Atomically replace the current task's scheduler configuration.
///
/// # Arguments
///
/// * `attributes` - Complete validated fair or deadline scheduler configuration.
///
/// # Returns
///
/// A stable scheduler-control result. The request never targets another task.
pub fn set_current_task_scheduler_attr(attributes: SchedulerAttr) -> SchedulerControlResult {
    let Ok(task) = current_scheduler_task() else {
        return SchedulerControlResult::Busy;
    };
    apply_current_task_scheduler_transaction(&task, SchedulerTransaction::Attributes(attributes))
}

/// Update latent fair scheduler fields for the current task.
///
/// # Arguments
///
/// * `nice` - Optional replacement nice value.
/// * `util_min` - Optional replacement utilization clamp.
///
/// # Returns
///
/// A stable scheduler-control result. Deadline tasks retain their reservation
/// while these values are stored for a later return to fair scheduling.
pub fn update_current_task_scheduler_fair_fields(
    nice: Option<i32>,
    util_min: Option<u32>,
) -> SchedulerControlResult {
    let Ok(task) = current_scheduler_task() else {
        return SchedulerControlResult::Busy;
    };
    apply_current_task_scheduler_transaction(
        &task,
        SchedulerTransaction::FairFields { nice, util_min },
    )
}

/// Replace the current fair task's CPU affinity.
///
/// # Arguments
///
/// * `affinity` - New online CPU selection.
///
/// # Returns
///
/// A stable scheduler-control result. Active deadline reservations are rejected
/// to preserve the legacy single-CPU deadline contract.
pub fn set_current_task_scheduler_affinity(affinity: SchedulerAffinity) -> SchedulerControlResult {
    let Ok(task) = current_scheduler_task() else {
        return SchedulerControlResult::Busy;
    };
    apply_current_task_scheduler_transaction(&task, SchedulerTransaction::Affinity(affinity))
}

fn deadline_bandwidth_units(params: TaskDeadlineParams) -> Result<u32, &'static str> {
    validate_deadline_params(params)?;
    let numerator = (params.runtime_ns as u128)
        .saturating_mul(DEADLINE_BANDWIDTH_SCALE as u128)
        .saturating_add(params.period_ns as u128 - 1);
    let units = numerator / params.period_ns as u128;
    u32::try_from(units).map_err(|_| "Deadline reservation bandwidth overflow")
}

fn replenish_deadline_state(state: &mut TaskDeadlineState, now_ns: u64) -> bool {
    let Some(params) = state.params else {
        return false;
    };
    if now_ns < state.next_replenishment_ns {
        return false;
    }
    let elapsed = now_ns.saturating_sub(state.next_replenishment_ns);
    let periods = elapsed / params.period_ns + 1;
    let release_ns = state
        .next_replenishment_ns
        .saturating_add(params.period_ns.saturating_mul(periods.saturating_sub(1)));
    if now_ns > state.absolute_deadline_ns {
        state.deadline_misses = state.deadline_misses.saturating_add(periods);
    }
    state.remaining_ns = params.runtime_ns;
    state.absolute_deadline_ns = release_ns.saturating_add(params.deadline_ns);
    state.next_replenishment_ns = release_ns.saturating_add(params.period_ns);
    state.throttled = false;
    true
}

/// Return whether reusing a waking task's residual budget would exceed its
/// admitted deadline density.
///
/// Scarlet currently accepts implicit-deadline reservations only, so the
/// original CBS wakeup rule can start a fresh instance whenever the residual
/// runtime over the residual deadline is greater than the configured density.
fn deadline_wakeup_overflows(state: &TaskDeadlineState, now_ns: u64) -> bool {
    let Some(params) = state.params else {
        return false;
    };
    if state.throttled || state.remaining_ns == 0 {
        return false;
    }
    if now_ns >= state.absolute_deadline_ns {
        return true;
    }

    let remaining_window_ns = state.absolute_deadline_ns - now_ns;
    (state.remaining_ns as u128) * (params.deadline_ns as u128)
        > (remaining_window_ns as u128) * (params.runtime_ns as u128)
}

/// Apply the original CBS wakeup rule before a deadline task enters its queue.
///
/// This function never inserts the task itself. Keeping the state transition
/// ahead of queue insertion ensures the queue key is built from the refreshed
/// absolute deadline.
fn prepare_deadline_wakeup(task: &Task, now_ns: u64) -> bool {
    let (timer, handler, refreshed) = {
        let mut state = task.deadline.lock();
        let Some(params) = state.params else {
            return false;
        };

        let refreshed = if state.throttled || state.remaining_ns == 0 {
            replenish_deadline_state(&mut state, now_ns)
        } else if deadline_wakeup_overflows(&state, now_ns) {
            if now_ns > state.absolute_deadline_ns {
                let missed_periods =
                    now_ns.saturating_sub(state.absolute_deadline_ns) / params.period_ns + 1;
                state.deadline_misses = state.deadline_misses.saturating_add(missed_periods);
            }
            state.remaining_ns = params.runtime_ns;
            state.absolute_deadline_ns = now_ns.saturating_add(params.deadline_ns);
            state.next_replenishment_ns = now_ns.saturating_add(params.period_ns);
            state.throttled = false;
            true
        } else {
            false
        };

        if !refreshed {
            return false;
        }
        (
            state.replenishment_timer.take(),
            state.replenishment_handler.take(),
            true,
        )
    };

    cancel_replenishment(timer, handler);
    refreshed
}

fn consume_deadline_budget(state: &mut TaskDeadlineState, delta_ns: u64) -> bool {
    if state.params.is_none() || state.throttled || delta_ns == 0 {
        return state.throttled;
    }
    if delta_ns >= state.remaining_ns {
        state.remaining_ns = 0;
        state.throttled = true;
        state.budget_overruns = state.budget_overruns.saturating_add(1);
        true
    } else {
        state.remaining_ns -= delta_ns;
        false
    }
}

fn reserve_deadline_bandwidth(cpu_id: usize, units: u32) -> Result<(), &'static str> {
    let admission = &DEADLINE_ADMISSION[cpu_id];
    let mut current = admission.load(Ordering::Acquire);
    loop {
        let Some(next) = current.checked_add(units) else {
            return Err("Deadline admission bandwidth overflow");
        };
        if next > DEADLINE_BANDWIDTH_CAP {
            return Err("Deadline admission capacity exceeded");
        }
        match admission.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Ok(()),
            Err(actual) => current = actual,
        }
    }
}

fn release_deadline_bandwidth(cpu_id: usize, units: u32) {
    if cpu_id >= MAX_NUM_CPUS || units == 0 {
        return;
    }
    let previous = DEADLINE_ADMISSION[cpu_id].fetch_sub(units, Ordering::AcqRel);
    debug_assert!(previous >= units, "deadline admission underflow");
}

fn enqueue_deadline(task: &Task) -> bool {
    let _pressure_change = SchedulerPressureChange::begin();
    let state = task.deadline.lock();
    let Some(_) = state.params else {
        return false;
    };
    if state.throttled
        || state.remaining_ns == 0
        || !matches!(task.state.load(Ordering::SeqCst), TaskState::Ready)
        || task.running_cpu.load(Ordering::SeqCst) != NO_CPU
    {
        return false;
    }
    if task
        .deadline_on_rq
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }
    let cpu_id = state.cpu_id;
    let key = DeadlineKey::new(state.absolute_deadline_ns, task.get_id());
    deadline_queue(cpu_id).lock().insert(key);
    task.last_cpu.store(cpu_id, Ordering::SeqCst);
    drop(state);
    true
}

fn remove_deadline_task_from_cpu(cpu_id: usize, task: &Task) -> bool {
    let _pressure_change = SchedulerPressureChange::begin();
    let removed = deadline_queue(cpu_id)
        .lock()
        .remove(task.get_id())
        .is_some();
    if removed {
        task.deadline_on_rq.store(false, Ordering::SeqCst);
    }
    removed
}

fn advance_deadline_period(
    task: &Task,
    now_ns: u64,
    expected_callback: Option<&Arc<DeadlineTimerHandler>>,
) -> bool {
    let _pressure_change = SchedulerPressureChange::begin();
    let (timer, handler, should_enqueue) = {
        let mut state = task.deadline.lock();
        let Some(params) = state.params else {
            return false;
        };
        if let Some(expected) = expected_callback {
            if expected.generation != state.generation
                || !state
                    .replenishment_handler
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, expected))
            {
                return false;
            }
        }
        if now_ns < state.next_replenishment_ns {
            return false;
        }

        debug_assert!(params.period_ns > 0);
        let _ = replenish_deadline_state(&mut state, now_ns);
        let timer = state.replenishment_timer.take();
        let handler = state.replenishment_handler.take();
        let should_enqueue = matches!(task.state.load(Ordering::SeqCst), TaskState::Ready)
            && task.running_cpu.load(Ordering::SeqCst) == NO_CPU
            && !task.deadline_on_rq.load(Ordering::SeqCst);
        (timer, handler, should_enqueue)
    };

    if expected_callback.is_none() {
        cancel_replenishment(timer, handler);
    } else {
        drop(handler);
    }
    if should_enqueue && enqueue_deadline(task) {
        let cpu_id = task
            .deadline_snapshot()
            .map(|snapshot| snapshot.cpu_id)
            .unwrap_or(get_cpu().get_cpuid());
        if cpu_id == get_cpu().get_cpuid() {
            defer_reschedule(cpu_id);
        } else {
            request_remote_reschedule(cpu_id);
        }
    }
    true
}

fn arm_deadline_replenishment(task: &Task) {
    let mut state = task.deadline.lock();
    if state.params.is_none() || !state.throttled || state.replenishment_timer.is_some() {
        return;
    }
    let handler = Arc::new(DeadlineTimerHandler {
        task_id: task.get_id(),
        generation: state.generation,
    });
    let timer_handler: Arc<dyn TimerHandler> = handler.clone();
    // This queue is local to the arming CPU. The deadline guard masks its
    // interrupts until both the timer handle and its strong owner are stored.
    let handle = add_scheduler_timer(state.next_replenishment_ns, &timer_handler, 0);
    state.replenishment_timer = Some(handle);
    state.replenishment_handler = Some(handler);
}

fn update_curr_deadline(task: &Task, now_ns: u64) -> bool {
    let Some(delta_ns) = task.exec_clock.advance(now_ns) else {
        return false;
    };
    if delta_ns == 0 {
        return task.deadline.lock().throttled;
    }

    let exhausted = consume_deadline_budget(&mut task.deadline.lock(), delta_ns);
    if exhausted {
        arm_deadline_replenishment(task);
    }
    exhausted
}

fn deadline_key_for_running(task: &Task, cpu_id: usize) -> Option<DeadlineKey> {
    let state = task.deadline.lock();
    (state.params.is_some() && state.cpu_id == cpu_id && !state.throttled && state.remaining_ns > 0)
        .then(|| DeadlineKey::new(state.absolute_deadline_ns, task.get_id()))
}

fn pick_deadline(cpu_id: usize) -> Option<usize> {
    let _pressure_change = SchedulerPressureChange::begin();
    loop {
        let key = deadline_queue(cpu_id).lock().pop()?;
        let Some(task) = TaskPool::get_task(key.task_id) else {
            continue;
        };
        task.deadline_on_rq.store(false, Ordering::SeqCst);
        let (valid, refreshed) = {
            let mut state = task.deadline.lock();
            let refreshed = replenish_deadline_state(&mut state, get_time_ns());
            let valid = state.params.is_some()
                && state.cpu_id == cpu_id
                && !state.throttled
                && state.remaining_ns > 0;
            (valid, refreshed)
        };
        if refreshed {
            let _ = enqueue_deadline(&task);
            continue;
        }
        if valid {
            return Some(key.task_id);
        }
    }
}

/// Enable a periodic deadline reservation for the current task.
///
/// The first implementation accepts implicit-deadline reservations only
/// (`deadline_ns == period_ns`) so utilization admission is sufficient for its
/// soft real-time contract.
///
/// # Arguments
///
/// * `params` - Runtime, relative deadline, and period in nanoseconds.
///
/// # Returns
///
/// `Ok(())` on success, or a static description of the validation/admission failure.
pub fn enable_current_task_deadline(params: TaskDeadlineParams) -> Result<(), &'static str> {
    let task = current_scheduler_task().map_err(|_| "No current task")?;
    match apply_current_task_scheduler_transaction(
        &task,
        SchedulerTransaction::LegacyDeadline(Some(params)),
    ) {
        SchedulerControlResult::Ok => Ok(()),
        SchedulerControlResult::AdmissionFailed => Err("Deadline admission capacity exceeded"),
        SchedulerControlResult::CpuOffline => Err("Current task is not owned by an online CPU"),
        SchedulerControlResult::InvalidArgument => Err("Invalid deadline reservation parameters"),
        SchedulerControlResult::Busy => Err("Current task is busy"),
        _ => Err("Failed to enable deadline scheduling"),
    }
}

/// Disable the current task's deadline reservation.
///
/// # Returns
///
/// `Ok(())` when a reservation was released, or an error when none was active.
pub fn disable_current_task_deadline() -> Result<(), &'static str> {
    let task = current_scheduler_task().map_err(|_| "No current task")?;
    match apply_current_task_scheduler_transaction(
        &task,
        SchedulerTransaction::LegacyDeadline(None),
    ) {
        SchedulerControlResult::Ok => Ok(()),
        SchedulerControlResult::InvalidArgument => Err("Deadline scheduling is not enabled"),
        SchedulerControlResult::Busy => Err("Current task is busy"),
        _ => Err("Failed to disable deadline scheduling"),
    }
}

/// Return the current task's deadline reservation snapshot.
///
/// # Returns
///
/// The active reservation state, or `None` when deadline scheduling is disabled.
pub fn current_task_deadline() -> Option<TaskDeadlineSnapshot> {
    current_task(get_cpu().get_cpuid())?.deadline_snapshot()
}

/// Return the current task's configured scheduler attributes.
///
/// # Returns
///
/// A consistent configuration snapshot, or `None` when no local current task is
/// available.
pub fn current_task_scheduler_attr() -> Option<SchedulerAttrSnapshot> {
    let task = current_task(get_cpu().get_cpuid())?;
    let policy = task
        .deadline_snapshot()
        .map(|snapshot| SchedulerPolicy::Deadline {
            params: snapshot.params,
            cpu_id: snapshot.cpu_id,
        })
        .unwrap_or_else(|| {
            if task.fixed_priority.base() == 0 {
                SchedulerPolicy::Fair
            } else {
                SchedulerPolicy::Fifo {
                    priority: task.fixed_priority.base(),
                }
            }
        });
    Some(SchedulerAttrSnapshot {
        policy,
        affinity: scheduler_affinity_snapshot(&task),
        nice: task.nice(),
        util_min: task.sched_util_min(),
    })
}

/// Return the current task's runtime scheduler state.
///
/// # Returns
///
/// A state snapshot, or `None` when no local current task is available.
pub fn current_task_scheduler_state() -> Option<SchedulerStateSnapshot> {
    let task = current_task(get_cpu().get_cpuid())?;
    let attributes = current_task_scheduler_attr()?;
    let deadline = task.deadline_snapshot();
    let task_state = task.state.load(Ordering::SeqCst);
    let status = if deadline.is_some_and(|snapshot| snapshot.throttled) {
        4
    } else {
        match task_state {
            TaskState::Running => 1,
            TaskState::Ready => 2,
            TaskState::Blocked(_) => 3,
            TaskState::NotInitialized | TaskState::Zombie | TaskState::Terminated => 0,
        }
    };
    let current_cpu = (task_state == TaskState::Running)
        .then_some(task.running_cpu.load(Ordering::SeqCst))
        .filter(|cpu_id| *cpu_id < MAX_NUM_CPUS);
    let queued_cpu = (task_state == TaskState::Ready
        && (task.sched_on_rq() || task.deadline_on_rq.load(Ordering::SeqCst)))
    .then_some(task.last_cpu.load(Ordering::SeqCst))
    .filter(|cpu_id| *cpu_id < MAX_NUM_CPUS);
    let now_ns = get_time_ns();
    let fair_slice_remaining_ns = if matches!(attributes.policy, SchedulerPolicy::Fair)
        && task.fixed_priority.effective() == 0
    {
        let elapsed = task
            .exec_clock
            .started_at()
            .map_or(0, |start| now_ns.saturating_sub(start));
        task.sched_slice_ns().saturating_sub(elapsed)
    } else {
        0
    };

    Some(SchedulerStateSnapshot {
        status,
        active_affinity: deadline
            .map(|snapshot| SchedulerAffinity::Single(snapshot.cpu_id))
            .unwrap_or(attributes.affinity),
        attributes,
        current_cpu,
        queued_cpu,
        fair_vruntime_ns: task.sched_vruntime(),
        fair_vdeadline_ns: task.sched_deadline(),
        fair_slice_remaining_ns,
        deadline_runtime_remaining_ns: deadline.map_or(0, |snapshot| snapshot.remaining_ns),
        deadline_absolute_ns: deadline.map_or(0, |snapshot| snapshot.absolute_deadline_ns),
        deadline_replenishment_ns: deadline.map_or(0, |snapshot| snapshot.next_replenishment_ns),
        deadline_admission_units: deadline.map_or(0, |snapshot| snapshot.admission_units),
        deadline_miss_count: deadline.map_or(0, |snapshot| snapshot.deadline_misses),
        deadline_overrun_count: deadline.map_or(0, |snapshot| snapshot.budget_overruns),
    })
}

/// Release all scheduler resources associated with a task's deadline policy.
///
/// This function is idempotent and is used by explicit disable, task exit, and
/// `Task::drop` as a final safety net.
///
/// # Arguments
///
/// * `task` - Task whose reservation should be released.
pub(crate) fn release_task_deadline(task: &Task) {
    let _pressure_change = SchedulerPressureChange::begin();
    let (cpu_id, units, timer, handler, was_enabled) = {
        let mut state = task.deadline.lock();
        let was_enabled = state.params.is_some();
        let cpu_id = state.cpu_id;
        if was_enabled
            && cpu_id < MAX_NUM_CPUS
            && let Some(task_id) = task.registered_id()
        {
            let _ = deadline_queue(cpu_id).lock().remove(task_id);
        }
        task.deadline_on_rq.store(false, Ordering::SeqCst);
        let units = state.admission_units;
        let timer = state.replenishment_timer.take();
        let handler = state.replenishment_handler.take();
        task.resource_membership.record_deadline_cpu(None);
        state.params = None;
        state.remaining_ns = 0;
        state.absolute_deadline_ns = 0;
        state.next_replenishment_ns = 0;
        state.cpu_id = NO_CPU;
        state.throttled = false;
        state.admission_units = 0;
        state.generation = state.generation.wrapping_add(1);
        (cpu_id, units, timer, handler, was_enabled)
    };
    cancel_replenishment(timer, handler);
    if was_enabled {
        release_deadline_bandwidth(cpu_id, units);
    }
}

/// How a task is being placed onto a fair queue.
#[derive(Clone, Copy, Eq, PartialEq)]
enum PlaceMode {
    /// First-time enqueue of a freshly created or newly woken task. Initialise
    /// `vruntime` against the queue's average so the task starts at fair share.
    New,
    /// Re-enqueue after running on this CPU (preempted but staying local).
    /// Keep `vruntime` as-is.
    LocalPreempt,
    /// Enqueue onto a different CPU than the one that last ran the task.
    /// Normalise `vruntime` up to the destination's `min_vruntime` so the
    /// migrant cannot consume backlog virtual time.
    Migrate,
}

/// Initialise or normalise a task's EEVDF state against `queue` and return
/// the [`FairKey`] the caller should use when inserting.
///
/// Updates the task's `vruntime`, `slice`, and `deadline` fields. Does not
/// touch the queue itself; pair with [`FairQueue::insert`] to make the
/// placement visible.
fn place_entity(task: &Task, queue: &FairQueue, mode: PlaceMode) -> FairKey {
    let task_id = task.get_id();
    let weight = task.sched_weight();
    let avg = queue.avg_vruntime();
    let min_vruntime = queue.min_vruntime;
    let period = sched_period(queue.nr_running.saturating_add(1));
    let total_weight = queue.avg_load.saturating_add(u64::from(weight));
    task.fair_request.update(|request| {
        request.vruntime = match mode {
            PlaceMode::New => avg,
            PlaceMode::LocalPreempt => request.vruntime,
            PlaceMode::Migrate => request.vruntime.max(min_vruntime),
        };
        let retain = mode == PlaceMode::LocalPreempt
            && request.slice_ns != 0
            && request.deadline > request.vruntime;
        if !retain {
            request.slice_ns = sched_slice(period, weight, total_weight);
            request.deadline = fair_deadline(request.vruntime, request.slice_ns, weight);
        }
        FairKey::new(request.deadline, request.vruntime, task_id)
    })
}

/// Advance a running task's `vruntime` and `deadline` by the wall-time delta
/// since its last update.
///
/// The task is not in the queue while it runs (it was popped by `pick_fair`),
/// so this only updates authoritative Task fields plus the queue's
/// `min_vruntime` floor; no `rekey` is needed.
fn update_curr_fair(task: &Task, queue: &mut FairQueue, now_ns: u64) {
    let Some(delta_ns) = task.exec_clock.advance(now_ns) else {
        return;
    };
    if delta_ns == 0 {
        return;
    }
    let weight = task.sched_weight();
    let delta_fair = calc_delta_fair(delta_ns, weight);
    let vruntime = task.fair_request.update(|request| {
        request.vruntime = request.vruntime.saturating_add(delta_fair);
        request.deadline = renew_deadline_if_consumed(
            request.vruntime,
            request.deadline,
            request.slice_ns,
            weight,
        );
        request.vruntime
    });
    queue.bump_min_vruntime(vruntime);
}

/// Place and insert a task into the destination CPU's fair queue.
fn enqueue_fair(cpu_id: usize, task: &Task, mode: PlaceMode) {
    let _pressure_change = SchedulerPressureChange::begin();
    if task
        .sched_on_rq
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let mut queue = fair_queue(cpu_id).lock();
    if task.fixed_priority.effective() != 0 {
        drop(queue);
        task.sched_on_rq.store(false, Ordering::SeqCst);
        enqueue_fixed(cpu_id, task, mode);
        return;
    }
    let key = place_entity(task, &queue, mode);
    queue.insert(task.get_id(), key, key.vruntime, task.sched_weight());
}

fn enqueue_fixed(cpu_id: usize, task: &Task, mode: PlaceMode) {
    let _pressure_change = SchedulerPressureChange::begin();
    if task
        .sched_on_rq
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let mut queue = FIXED_QUEUES[cpu_id].lock();
    let priority = task.fixed_priority.effective();
    if priority == 0 {
        drop(queue);
        task.sched_on_rq.store(false, Ordering::SeqCst);
        enqueue_fair(cpu_id, task, mode);
        return;
    }
    let ticket = task.fixed_priority.enqueue_ticket(mode == PlaceMode::New);
    queue.insert((core::cmp::Reverse(priority), ticket, task.get_id()));
}
fn pick_fixed(cpu_id: usize) -> Option<usize> {
    let _pressure_change = SchedulerPressureChange::begin();
    loop {
        let key = {
            let mut queue = FIXED_QUEUES[cpu_id].lock();
            let key = queue.first()?;
            queue.remove(key.2);
            key
        };
        let Some(task) = TaskPool::get_task(key.2) else {
            continue;
        };
        task.sched_on_rq.store(false, Ordering::SeqCst);
        if task.fixed_priority.effective() != key.0.0 {
            push_ready_task_with_mode(cpu_id, key.2, PlaceMode::LocalPreempt);
            continue;
        }
        return Some(key.2);
    }
}
fn keep_running_fixed(task: &Task, cpu_id: usize) -> bool {
    let priority = task.fixed_priority.effective();
    if priority == 0
        || task.running_cpu.load(Ordering::SeqCst) != cpu_id
        || !matches!(
            task.state.load(Ordering::SeqCst),
            TaskState::Running | TaskState::Ready
        )
        || !task.cpu_allowed(cpu_id)
        || task.deadline_enabled()
    {
        return false;
    }
    let yielded = task.fixed_priority.take_yield();
    // A class/priority update may have published before its queue rekey. Use
    // live priorities so a stale key cannot make FIFO yield to lower classes.
    let next = FIXED_QUEUES[cpu_id]
        .lock()
        .entries
        .keys()
        .filter_map(|id| TaskPool::get_task(*id))
        .filter(|queued| {
            queued.running_cpu.load(Ordering::SeqCst) == NO_CPU
                && matches!(
                    queued.state.load(Ordering::SeqCst),
                    TaskState::Ready | TaskState::Running
                )
        })
        .map(|queued| queued.fixed_priority.effective())
        .filter(|priority| *priority != 0)
        .max();
    next.is_none_or(|next| next < priority || next == priority && !yielded)
}

/// Reconcile a native priority change without keeping a task alive in a lease.
pub(crate) fn fixed_priority_changed(task: &Task, previous: u8) {
    let _pressure_change = SchedulerPressureChange::begin();
    let Some(_id) = task.registered_id() else {
        return;
    };
    let now = get_time_ns();
    let running = task.running_cpu.load(Ordering::SeqCst);
    if running < MAX_NUM_CPUS && !task.deadline_enabled() {
        if previous == 0 {
            update_curr_fair(task, &mut fair_queue(running).lock(), now);
        } else {
            task.exec_clock.advance(now);
        }
    }
    if task.deadline_enabled() {
        return;
    }
    let mut queued = None;
    for_each_online_cpu(|cpu| {
        if remove_ready_task_from_cpu(cpu, task.get_id()) {
            queued = Some(cpu);
        }
    });
    if let Some(cpu) = queued {
        push_ready_task_with_mode(cpu, task.get_id(), PlaceMode::LocalPreempt);
        notify_remote_ready_task(cpu, task.get_id(), "fixed-priority-change");
    }
    if running < MAX_NUM_CPUS {
        if running == get_cpu().get_cpuid() {
            refresh_current_task_slice(running);
            defer_reschedule(running);
        } else {
            request_remote_reschedule(running);
        }
    }
}

/// Configure native FIFO policy. Zero restores the weighted fair class.
pub fn set_task_fifo_priority(task: &Task, priority: u8) -> Result<(), ()> {
    let previous = task.fixed_priority.effective();
    if task.deadline_enabled() {
        return Err(());
    }
    task.fixed_priority.configure(priority);
    fixed_priority_changed(task, previous);
    Ok(())
}

/// Pop the eligible min-deadline entity from the local fair queue and return
/// its task id. Returns `None` when the queue is empty or no entity can be
/// claimed.
fn pick_fair(cpu_id: usize) -> Option<usize> {
    let _pressure_change = SchedulerPressureChange::begin();
    loop {
        let key = {
            let mut queue = fair_queue(cpu_id).lock();
            let key = queue.pick_eligible_min_deadline()?;
            queue.remove(key.task_id);
            key
        };
        let Some(task) = TaskPool::get_task(key.task_id) else {
            continue;
        };
        task.sched_on_rq.store(false, Ordering::SeqCst);
        return Some(key.task_id);
    }
}

#[inline]
fn set_current_task_id(cpu_id: usize, task_id: Option<usize>) {
    let _pressure_change = SchedulerPressureChange::begin();
    assert_valid_cpu_id(cpu_id);
    let task_ptr = task_id
        .and_then(TaskPool::get_task)
        .map(|task| Arc::as_ptr(&task) as *mut Task)
        .unwrap_or(core::ptr::null_mut());
    CURRENT_TASK_PTRS[cpu_id].store(task_ptr, Ordering::Release);
    CURRENT_TASK_IDS[cpu_id].store(encode_task_id(task_id), Ordering::SeqCst);
}

#[inline]
pub fn push_ready_task(cpu_id: usize, task_id: usize) {
    let mode = TaskPool::get_task(task_id).map(|task| {
        if task.sched_deadline() == 0 {
            PlaceMode::New
        } else if task.last_cpu.load(Ordering::SeqCst) != cpu_id {
            PlaceMode::Migrate
        } else {
            PlaceMode::LocalPreempt
        }
    });
    if let Some(mode) = mode {
        push_ready_task_with_mode(cpu_id, task_id, mode);
    }
}

fn push_ready_task_with_mode(cpu_id: usize, task_id: usize, mode: PlaceMode) {
    let _pressure_change = SchedulerPressureChange::begin();
    let Some(task) = TaskPool::get_task(task_id) else {
        return;
    };
    if task.deadline_enabled() {
        let now_ns = get_time_ns();
        if mode == PlaceMode::New {
            let _ = prepare_deadline_wakeup(&task, now_ns);
        } else {
            let _ = advance_deadline_period(&task, now_ns, None);
        }
        let _ = enqueue_deadline(&task);
        return;
    }
    let boot_cpu = BOOT_CPU_ID.load(Ordering::Acquire);
    let cpu_id = if diagnostic_run_task_on_bsp(&task) && task.cpu_allowed(boot_cpu) {
        boot_cpu
    } else {
        cpu_id
    };
    if task.fixed_priority.effective() != 0 {
        enqueue_fixed(cpu_id, &task, mode);
    } else {
        enqueue_fair(cpu_id, &task, mode);
    }
}

/// Mark a process-fork child for focused first-run tracing.
///
/// # Arguments
///
/// * `task_id` - Global task ID assigned to the child.
pub fn mark_fork_trace_task(task_id: usize) {
    let start = task_id % FORK_TRACE_ATOMIC_SLOTS;
    for offset in 0..FORK_TRACE_ATOMIC_SLOTS {
        let slot = (start + offset) % FORK_TRACE_ATOMIC_SLOTS;
        let registered = FORK_TRACE_ATOMIC_TASKS[slot].load(Ordering::Acquire);
        if registered == task_id {
            break;
        }
        if registered == 0
            && FORK_TRACE_ATOMIC_TASKS[slot]
                .compare_exchange(0, task_id, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            break;
        }
    }

    let mut traced = fork_trace_tasks().lock();
    let mut picked = fork_trace_picked_tasks().lock();
    picked.remove(&task_id);
    traced.insert(task_id);
}

/// Check whether a task is a process-fork child being traced.
///
/// # Arguments
///
/// * `task_id` - Global task ID to check.
///
/// # Returns
///
/// `true` when focused fork tracing is enabled for the task.
pub fn is_fork_trace_task(task_id: usize) -> bool {
    fork_trace_tasks().lock().contains(&task_id)
}

/// Return whether this is the first observed user trap for a traced fork child
/// on the executing CPU.
///
/// The fixed atomic table suppresses duplicate output without allocation or
/// lock acquisition. A child that migrates before another trap may be logged
/// once on each CPU, which is useful diagnostic information.
///
/// # Arguments
///
/// * `cpu_id` - CPU handling the user trap.
/// * `task_id` - Current task ID.
///
/// # Returns
///
/// `true` when the caller should emit the first-trap diagnostic.
pub fn take_fork_trace_first_user_trap(cpu_id: usize, task_id: usize) -> bool {
    if cpu_id >= MAX_NUM_CPUS {
        return false;
    }

    let start = task_id % FORK_TRACE_ATOMIC_SLOTS;
    for offset in 0..FORK_TRACE_ATOMIC_SLOTS {
        let slot = (start + offset) % FORK_TRACE_ATOMIC_SLOTS;
        if FORK_TRACE_ATOMIC_TASKS[slot].load(Ordering::Acquire) != task_id {
            continue;
        }

        let cpu_bit = 1usize << cpu_id;
        return FORK_TRACE_ATOMIC_CPU_MASKS[slot].fetch_or(cpu_bit, Ordering::AcqRel) & cpu_bit
            == 0;
    }

    false
}

#[allow(dead_code)]
fn take_fork_trace_first_pick(task_id: usize) -> bool {
    let traced = fork_trace_tasks().lock();
    if !traced.contains(&task_id) {
        return false;
    }
    fork_trace_picked_tasks().lock().insert(task_id)
}

fn clear_fork_trace_task(task_id: usize) {
    let start = task_id % FORK_TRACE_ATOMIC_SLOTS;
    for offset in 0..FORK_TRACE_ATOMIC_SLOTS {
        let slot = (start + offset) % FORK_TRACE_ATOMIC_SLOTS;
        if FORK_TRACE_ATOMIC_TASKS[slot].load(Ordering::Acquire) != task_id {
            continue;
        }

        FORK_TRACE_ATOMIC_CPU_MASKS[slot].store(0, Ordering::Release);
        let _ = FORK_TRACE_ATOMIC_TASKS[slot].compare_exchange(
            task_id,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        break;
    }

    let mut traced = fork_trace_tasks().lock();
    let mut picked = fork_trace_picked_tasks().lock();
    traced.remove(&task_id);
    picked.remove(&task_id);
}

pub fn mark_blocked(task_id: usize) {
    let mut queue = BLOCKED_QUEUE.lock();
    if !queue.contains(&task_id) {
        queue.push_back(task_id);
    }
}

pub fn unmark_blocked(task_id: usize) {
    let mut queue = BLOCKED_QUEUE.lock();
    if let Some(pos) = queue.iter().position(|&id| id == task_id) {
        queue.remove(pos);
    }
}

pub fn finalize_zombie(task_id: usize, parent_id: Option<usize>) {
    // A zombie remains waitable, but must not retain mmap device ownership
    // until its parent next calls wait. Teardown itself cannot run here:
    // finalize may execute on the scheduler's interrupt/transition path.
    TASK_REAPER_WAKER.wake_one();
    crate::breadcrumb::drop(
        crate::breadcrumb::ZOMBIE_FINALIZE,
        task_id as u64,
        parent_id.unwrap_or(0) as u64,
    );
    {
        let mut zombie_queue = ZOMBIE_QUEUE.lock();
        if !zombie_queue.contains(&task_id) {
            zombie_queue.push_back(task_id);
        }
    }
    wake_task_waiters(task_id);
    if let Some(parent_id) = parent_id {
        // Publish the native child-completion event, in addition to waitpid
        // wakeups. ABI translation runs on the parent's own return boundary.
        // Reparented zombies notify their new owner once as well.
        if let (Some(child), Some(parent)) = (get_task_by_id(task_id), get_task_by_id(parent_id)) {
            if child.get_state() == TaskState::Zombie
                && child.get_thread_group_id() == task_id
                && child.parent_exit_event.load(Ordering::Acquire)
                && child.exit_event_parent.swap(parent_id, Ordering::AcqRel) != parent_id
            {
                if let Ok(target) = u32::try_from(parent_id)
                    && !parent
                        .discards_process_control(crate::ipc::event::ProcessControlType::ChildExit)
                {
                    let event = crate::ipc::event::Event::immediate_process_control(
                        target,
                        crate::ipc::event::ProcessControlType::ChildExit,
                    );
                    parent.event_queue.lock().enqueue(event);
                    wake_task(parent_id);
                }
            }
        }
        wake_parent_waiters(parent_id);
        let parent_thread_group = get_task_by_id(parent_id)
            .map(|parent| parent.get_thread_group_id())
            .or_else(|| get_task_by_id(task_id).and_then(|task| task.get_parent_thread_group_id()));
        if let Some(parent_thread_group) = parent_thread_group {
            for thread_id in get_all_task_ids() {
                if thread_id == parent_id {
                    continue;
                }
                if let Some(thread) = get_task_by_id(thread_id) {
                    if thread.get_thread_group_id() == parent_thread_group {
                        wake_parent_waiters(thread_id);
                    }
                }
            }
        }
    }
}

fn pick_next(cpu: &Arch) -> (Option<usize>, Option<usize>) {
    let _pressure_safe_point = MemoryPressureSafePoint;
    let _pressure_change = SchedulerPressureChange::begin();
    crate::breadcrumb::drop(
        crate::breadcrumb::PICK_NEXT_ENTER,
        cpu.get_cpuid() as u64,
        0,
    );
    let _irq_guard = IrqGuard::new();
    let cpu_id = cpu.get_cpuid();
    crate::breadcrumb::drop(crate::breadcrumb::PICK_GUARD_DONE, cpu_id as u64, 0);
    release_deferred_prev(cpu_id);
    crate::breadcrumb::drop(crate::breadcrumb::PICK_RELEASE_DONE, cpu_id as u64, 0);

    let old_id = current_task_id(cpu_id);
    let old_task = old_id.and_then(TaskPool::get_task);
    let keep_current_deadline = old_task.as_deref().is_some_and(|task| {
        if task.running_cpu.load(Ordering::SeqCst) != cpu_id
            || !matches!(
                task.state.load(Ordering::SeqCst),
                TaskState::Running | TaskState::Ready
            )
            || !task.deadline_enabled()
        {
            return false;
        }
        let _ = update_curr_deadline(task, get_time_ns());
        let Some(current_key) = deadline_key_for_running(task, cpu_id) else {
            return false;
        };
        deadline_queue(cpu_id)
            .lock()
            .peek()
            .is_none_or(|queued_key| current_key <= queued_key)
    });
    crate::breadcrumb::drop(
        crate::breadcrumb::PICK_OLD_DONE,
        cpu_id as u64,
        old_id.unwrap_or(0) as u64,
    );

    let keep_current_fixed = old_task
        .as_deref()
        .is_some_and(|task| keep_running_fixed(task, cpu_id));
    let mut next_id: Option<usize> = None;
    'outer: loop {
        if keep_current_deadline {
            break 'outer;
        }
        let candidate = pick_deadline(cpu_id);
        if candidate.is_none() && keep_current_fixed {
            break 'outer;
        }
        let candidate = candidate
            .or_else(|| pick_fixed(cpu_id))
            .or_else(|| pick_fair(cpu_id));
        crate::breadcrumb::drop(
            crate::breadcrumb::PICK_QUEUE_DONE,
            cpu_id as u64,
            candidate.unwrap_or(0) as u64,
        );
        match candidate {
            Some(task_id) => {
                let Some(task) = TaskPool::get_task(task_id) else {
                    continue;
                };
                if !task_can_run_on_cpu(&task, cpu_id, get_time_ns()) {
                    let target_cpu = select_target_cpu_at(Some(&task), get_time_ns());
                    push_ready_task_with_mode(target_cpu, task_id, PlaceMode::Migrate);
                    notify_remote_ready_task(target_cpu, task_id, "affinity-pick");
                    continue;
                }
                match task.state.load(Ordering::SeqCst) {
                    TaskState::NotInitialized => {
                        panic!("Task must be initialized before scheduling")
                    }
                    TaskState::Zombie => {
                        finalize_zombie(task.get_id(), task.get_parent_id());
                        continue;
                    }
                    TaskState::Terminated => {
                        continue;
                    }
                    TaskState::Blocked(blocked) => {
                        let _ = blocked;
                        continue;
                    }
                    TaskState::Ready | TaskState::Running => {
                        if task.running_cpu.load(Ordering::SeqCst) != NO_CPU {
                            continue;
                        }
                        if try_claim_ready_task(&task, cpu_id) {
                            if reject_disallowed_claim(&task, cpu_id, get_time_ns()) {
                                continue;
                            }
                            // if take_fork_trace_first_pick(task_id) {
                            //     crate::println!(
                            //         "[fork-trace] child_task_id={} picked cpu={}",
                            //         task_id,
                            //         cpu_id
                            //     );
                            // }
                            if DEBUG_SMP_TASK_FLOW {
                                let (expected_task, _from_cpu, seq) =
                                    debug_remote_enqueue_snapshot(cpu_id);
                                if expected_task.is_some() {
                                    println!(
                                        "[SMPDBG pick-selected] cpu={} old={:?} next={} next_name={} expected_task={:?} expected_match={} seq={}",
                                        cpu_id,
                                        old_id,
                                        task_id,
                                        task.name.read().as_str(),
                                        expected_task,
                                        expected_task == Some(task_id),
                                        seq,
                                    );
                                }
                            }
                            next_id = Some(task_id);
                            break 'outer;
                        }
                        continue;
                    }
                }
            }
            None => {
                break 'outer;
            }
        }
    }

    if next_id.is_none() {
        let idle_id = IDLE_TASK_IDS[cpu_id].load(Ordering::SeqCst);
        let current_is_idle = old_id
            .map(|task_id| idle_id != 0 && task_id == idle_id)
            .unwrap_or(true);
        if current_is_idle && !DIAGNOSTIC_DISABLE_IDLE_WORK_STEALING {
            crate::breadcrumb::drop(crate::breadcrumb::PICK_STEAL_BEGIN, cpu_id as u64, 0);
            next_id = steal_ready_task_for_cpu(cpu_id, get_time_ns());
            crate::breadcrumb::drop(
                crate::breadcrumb::PICK_STEAL_DONE,
                cpu_id as u64,
                next_id.unwrap_or(0) as u64,
            );
        }
    }

    if next_id.is_none() {
        if let (Some(oid), Some(ot)) = (old_id, old_task.as_deref()) {
            if ot.running_cpu.load(Ordering::SeqCst) == cpu_id
                && matches!(
                    ot.state.load(Ordering::SeqCst),
                    TaskState::Running | TaskState::Ready
                )
            {
                let must_switch = current_task_must_switch(ot, cpu_id, get_time_ns());
                if must_switch {
                    let idle_id = IDLE_TASK_IDS[cpu_id].load(Ordering::SeqCst);
                    if idle_id != 0
                        && oid != idle_id
                        && let Some(idle_task) = TaskPool::get_task(idle_id)
                        && try_claim_ready_task(&idle_task, cpu_id)
                    {
                        next_id = Some(idle_id);
                    }
                }
                // Group exit on another CPU may have retired this task since
                // the eligibility check. Only promote Ready; never overwrite
                // a blocked or terminal state while keeping the current CPU.
                if next_id.is_none()
                    && !must_switch
                    && matches!(
                        ot.state.compare_exchange(
                            TaskState::Ready,
                            TaskState::Running,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ),
                        Ok(_) | Err(TaskState::Running)
                    )
                {
                    account_current_task_slice_boundary(cpu_id);
                    replace_local_slice(cpu_id, Some(oid));
                    set_current_task_id(cpu_id, Some(oid));
                    update_scheduler_observers(cpu_id);
                    return (old_id, Some(oid));
                }
                // Fall through to the normal context-switch path. The old task
                // will be released and migrated from release_deferred_prev().
            }
        }
    }

    if next_id.is_none() {
        let idle_id = IDLE_TASK_IDS[cpu_id].load(Ordering::SeqCst);
        if idle_id != 0 {
            if let Some(task) = TaskPool::get_task(idle_id) {
                if try_claim_ready_task(&task, cpu_id) {
                    next_id = Some(idle_id);
                }
            }
        }
    }

    let Some(next_id) = next_id else {
        invalidate_local_slice(cpu_id);
        account_task_switch(cpu_id, old_id, None);
        set_current_task_id(cpu_id, None);
        update_scheduler_observers(cpu_id);
        return (old_id, None);
    };

    if let (Some(oid), Some(ot), Some(nid)) = (old_id, old_task.as_deref(), Some(next_id)) {
        if oid != nid {
            // Invalidate before publishing a new running owner. A returning
            // kernel switch can be delayed indefinitely, so this cannot wait
            // for release_deferred_prev().
            invalidate_local_slice(cpu_id);
            // Publish every real switch-out before state-specific handling.
            // `release_deferred_prev()` runs only after the low-level context
            // switch and releases the ownership token for blocked, zombie, and
            // terminated tasks as well as runnable tasks.
            SCHEDULE_PREV_TASK[cpu_id].store(oid, Ordering::SeqCst);
            match ot.state.load(Ordering::SeqCst) {
                TaskState::Running | TaskState::Ready => {
                    let _ = ot.state.compare_exchange(
                        TaskState::Running,
                        TaskState::Ready,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    );
                }
                TaskState::Zombie => finalize_zombie(oid, ot.get_parent_id()),
                TaskState::Terminated | TaskState::Blocked(_) | TaskState::NotInitialized => {}
            }
        }
    }

    account_task_switch(cpu_id, old_id, Some(next_id));
    set_current_task_id(cpu_id, Some(next_id));
    update_scheduler_observers(cpu_id);
    if old_id != Some(next_id) {
        arm_local_slice(cpu_id, next_id);
    }
    if DEBUG_SMP_TASK_FLOW {
        let (expected_task, from_cpu, seq) = debug_remote_enqueue_snapshot(cpu_id);
        if expected_task.is_some() && expected_task != Some(next_id) {
            println!(
                "[SMPDBG pick-mismatch] cpu={} old={:?} next={} next_name={} expected_task={:?} expected_from={} seq={}",
                cpu_id,
                old_id,
                next_id,
                debug_task_name(next_id),
                expected_task,
                from_cpu,
                seq,
            );
        }
    }
    (old_id, Some(next_id))
}

pub fn add_task(task: Task, cpu_id: usize) -> usize {
    let _irq_guard = IrqGuard::new();
    let task_id = register_task(task);
    enqueue_task(task_id, cpu_id);
    task_id
}

/// Add a task to the global task pool without making it runnable yet.
///
/// This is useful for fork/clone paths that need the allocated task ID before
/// finalizing parent/child relationships or ABI-specific setup.  The caller
/// must eventually call [`enqueue_task`] to make the task visible to the
/// scheduler.
///
/// # Arguments
///
/// * `task` - The unpublished task to register.
///
/// # Returns
///
/// The stable global task ID, or an error if active capacity or ID space is exhausted.
pub fn try_register_task(task: Task) -> Result<usize, &'static str> {
    get_task_pool().add_task(task)
}

/// Add a task to the global task pool without making it runnable yet.
///
/// This infallible wrapper is for boot and other critical callers that cannot
/// recover from task-pool exhaustion. Recoverable userspace clone paths should
/// use [`try_register_task`] instead.
pub fn register_task(task: Task) -> usize {
    let task_id = match try_register_task(task) {
        Ok(id) => id,
        Err(e) => panic!("Failed to add task: {}", e),
    };
    task_id
}

/// Make a registered task runnable on the specified CPU.
pub fn enqueue_task(task_id: usize, cpu_id: usize) {
    let _pressure_change = SchedulerPressureChange::begin();
    let irq_guard = IrqGuard::new();
    let current_cpu = get_cpu().get_cpuid();
    let target_cpu = TaskPool::get_task(task_id)
        .map(|task| select_enqueue_cpu_for_task(&task, cpu_id, get_time_ns()))
        .unwrap_or(cpu_id);
    if let Some(task) = TaskPool::get_task(task_id) {
        task.last_cpu.store(target_cpu, Ordering::SeqCst);
    }
    push_ready_task_with_mode(target_cpu, task_id, PlaceMode::New);
    if DEBUG_SMP_TASK_FLOW {
        let seq = DEBUG_ENQUEUE_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        println!(
            "[SMPDBG enqueue] seq={} from_cpu={} target_cpu={} task={} name={} remote={} ready_len={}",
            seq,
            current_cpu,
            target_cpu,
            task_id,
            debug_task_name(task_id),
            target_cpu != current_cpu,
            fair_queue(target_cpu).lock().len(),
        );
    }
    let remote = is_cpu_online(target_cpu) && target_cpu != get_cpu().get_cpuid();
    if remote {
        if DEBUG_SMP_TASK_FLOW {
            let seq = DEBUG_ENQUEUE_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
            DEBUG_REMOTE_ENQUEUE_TASK[target_cpu]
                .store(encode_task_id(Some(task_id)), Ordering::SeqCst);
            DEBUG_REMOTE_ENQUEUE_FROM_CPU[target_cpu].store(current_cpu, Ordering::SeqCst);
            DEBUG_REMOTE_ENQUEUE_SEQ[target_cpu].store(seq, Ordering::SeqCst);
            println!(
                "[SMPDBG ipi-send] seq={} from_cpu={} target_cpu={} task={} name={} ready_len={}",
                seq,
                current_cpu,
                target_cpu,
                task_id,
                debug_task_name(task_id),
                fair_queue(target_cpu).lock().len(),
            );
        }
        request_remote_reschedule(target_cpu);
    }
    drop(irq_guard);
    if remote {
        crate::breadcrumb::drop(
            crate::breadcrumb::ENQUEUE_IRQ_RESTORED,
            task_id as u64,
            target_cpu as u64,
        );
    }
}

/// Schedule tasks on the CPU with kernel context switching.
pub fn schedule(trapframe: &mut Trapframe) {
    if !crate::sync::preemptible() {
        let preempt_count = crate::sync::preempt_count();
        crate::sync::dump_active_preempt_guards();
        panic!(
            "schedule called while preemption is disabled (preempt_count={})",
            preempt_count
        );
    }
    // Kernel contexts do not save the CPU-global interrupt mask. Preserve the
    // calling task's state on its own suspended stack and keep interrupts
    // masked throughout scheduler bookkeeping and the low-level switch. When
    // this task resumes, it restores the state it had before calling schedule.
    let saved_interrupt_state = crate::arch::interrupt::save_and_disable_interrupts();
    crate::breadcrumb::drop(
        crate::breadcrumb::SCHED_ENTER,
        get_cpu().get_cpuid() as u64,
        0,
    );
    let cpu = get_cpu();
    let cpu_id = cpu.get_cpuid();
    let (current_task_id, next_task_id) = pick_next(cpu);
    let idle_task_id = IDLE_TASK_IDS[cpu_id].load(Ordering::SeqCst);

    if let Some(next_task_id) = next_task_id {
        if current_task_id != Some(next_task_id) {
            if current_task_id == Some(idle_task_id) && next_task_id != idle_task_id {
                note_idle_to_user_handoff(cpu_id, next_task_id);
            }

            if let Some(current_task_id) = current_task_id {
                let current_task_generation = {
                    let Some(current_task) = TaskPool::get_task(current_task_id) else {
                        set_current_task_id(cpu_id, None);
                        switch_to_user_task(cpu, next_task_id);
                    };
                    current_task.last_cpu.store(cpu_id, Ordering::SeqCst);
                    current_task.vcpu.lock().store(trapframe);
                    let generation = get_task_pool()
                        .task_generation(current_task_id)
                        .expect("current task must remain registered before a context switch");

                    // Do not leave an owning Arc<Task> on the outgoing task's
                    // kernel stack. A terminated task never resumes that stack.
                    drop(current_task);
                    generation
                };

                kernel_context_switch(cpu_id, current_task_id, next_task_id);

                // A returning switch resumes this task after it may have been
                // migrated. Reacquire by generation so an ID reuse cannot
                // restore state into a different task.
                if let Some(current_task) =
                    get_task_pool().get_task_if_generation(current_task_id, current_task_generation)
                {
                    current_task.vcpu.lock().switch(trapframe);
                    set_next_mode(current_task.vcpu.lock().get_mode());
                    drop(current_task);
                }
            } else {
                switch_to_user_task(cpu, next_task_id);
            }
        }
    }

    crate::arch::interrupt::restore_interrupts(saved_interrupt_state);
}

/// Enter userspace for a task already claimed by this CPU.
///
/// This path intentionally extracts the trapframe pointer while an owned pool
/// lookup is in scope, then drops that lookup before the divergent transition.
/// The scheduler's `running_cpu` claim keeps the pool slot alive until this CPU
/// releases it, so the pointer remains valid without retaining an `Arc<Task>`
/// on the task's kernel stack.
fn switch_to_user_task(cpu: &mut Arch, task_id: usize) -> ! {
    let cpu_id = cpu.get_cpuid();
    let trapframe_ptr = {
        let task = TaskPool::get_task(task_id).expect("scheduled task must remain registered");
        assert_eq!(
            task.running_cpu.load(Ordering::SeqCst),
            cpu_id,
            "scheduled task must be owned by the executing CPU"
        );
        setup_task_execution(cpu, &task);
        core::ptr::from_mut(task.get_trapframe())
    };

    // SAFETY: `pick_next()` claimed `task_id` with `running_cpu == cpu_id` and
    // published it as this CPU's current task. TaskPool removal additionally
    // requires `Terminated && running_cpu == NO_CPU`, so the task and its
    // trapframe remain alive after the temporary lookup Arc above is dropped.
    unsafe { arch_switch_to_user(&mut *trapframe_ptr) }
}

/// Process events that must be delivered before returning to userspace.
pub fn process_pending_events_before_user_return(trapframe: &mut Trapframe) {
    let cpu_id = get_cpu().get_cpuid();
    let Some(current_task) = current_task(cpu_id) else {
        return;
    };

    // A remote exit_group can mark this task dead while it is unwinding a
    // blocking syscall on this CPU. Never return such a task to userspace: in
    // particular, Rust's thread-exit shim treats a returned exit syscall as an
    // impossible condition and executes __rust_abort.
    if task_state_requires_exit_reschedule(current_task.get_state()) {
        schedule(trapframe);
        return;
    }

    // Once teardown starts, a sibling finishing an I/O syscall must not
    // return to userspace with errors from the now-closing shared handle table.
    // This boundary is reached after driver guards have been dropped.
    if current_task.thread_group_exit_started() {
        current_task.park_for_group_exit(trapframe);
    }

    // An event acts on the task's own registers, not on those it has in an
    // address space it entered: it comes once the task has left.
    #[cfg(address_spaces)]
    let deliver = !crate::address_space::stays_inside(&current_task, trapframe);
    #[cfg(not(address_spaces))]
    let deliver = true;
    if deliver {
        match current_task.process_pending_events() {
            Ok(EventProcessOutcome::NeedReschedule | EventProcessOutcome::Exited(_)) => {
                schedule(trapframe);
                return;
            }
            Ok(
                EventProcessOutcome::Continue
                | EventProcessOutcome::Pending
                | EventProcessOutcome::UserHandlerArmed,
            ) => {}
            Err(_) => {}
        }
    }

    let placed = if let Some(reservation) = current_task.deadline_snapshot() {
        reservation.cpu_id == cpu_id
            && current_task.resource_membership.allowed_cpus() & (1usize << cpu_id) != 0
    } else {
        current_task.cpu_allowed(cpu_id)
    };
    if task_state_requires_exit_reschedule(current_task.get_state()) || !placed {
        schedule(trapframe);
    }
}

fn task_state_requires_exit_reschedule(state: TaskState) -> bool {
    matches!(state, TaskState::Zombie | TaskState::Terminated)
}

/// Start the scheduler and return the first runnable task ID (if any).
fn idle_loop() -> ! {
    loop {
        idle();
    }
}

fn idle_entry() {
    register_online_cpu(get_cpu().get_cpuid());
    idle_loop()
}

pub fn spawn_idle_task(cpu_id: usize) -> usize {
    let _pressure_change = SchedulerPressureChange::begin();
    let name = alloc::format!("idle{}", cpu_id);
    let task = new_kernel_task(name, 0, idle_entry);
    task.set_pinned_cpu(Some(cpu_id));
    task.init();
    // Idle task is used as a fallback in pick_next when no real tasks are available.
    let task_id = match get_task_pool().add_task(task) {
        Ok(id) => id,
        Err(e) => panic!("Failed to add idle task: {}", e),
    };
    IDLE_TASK_IDS[cpu_id].store(task_id, Ordering::SeqCst);
    task_id
}

pub fn start_scheduler() -> Option<usize> {
    // crate::println!("[sched] entry");
    let cpu = get_cpu();
    let cpu_id = cpu.get_cpuid();
    set_scheduler_ready(cpu_id, false);
    // if cpu_id == 0
    //     && (DIAGNOSTIC_PIN_FORK_CHILD_TO_PARENT_CPU
    //         || DIAGNOSTIC_PIN_FORK_CHILD_TO_BSP
    //         || DIAGNOSTIC_DISABLE_IDLE_WORK_STEALING
    //         || DIAGNOSTIC_DISABLE_TASK_MIGRATION
    //         || DIAGNOSTIC_RUN_UNPINNED_TASKS_ON_BSP
    //         || DIAGNOSTIC_RUN_ALL_USER_TASKS_ON_BSP
    //         || DIAGNOSTIC_RUN_USER_PROCESS_LEADERS_ON_BSP
    //         || DIAGNOSTIC_RUN_USER_THREADS_ON_BSP
    //         || DIAGNOSTIC_RETAIN_TERMINATED_TASKS)
    // {
    //     crate::println!(
    //         "[sched] diagnostic: pin_fork_child={} pin_fork_child_bsp={} disable_idle_work_stealing={} disable_task_migration={} unpinned_tasks_on_bsp={} all_user_tasks_on_bsp={} user_process_leaders_on_bsp={} user_threads_on_bsp={} retain_terminated_tasks={} bsp_cpu={}",
    //         DIAGNOSTIC_PIN_FORK_CHILD_TO_PARENT_CPU,
    //         DIAGNOSTIC_PIN_FORK_CHILD_TO_BSP,
    //         DIAGNOSTIC_DISABLE_IDLE_WORK_STEALING,
    //         DIAGNOSTIC_DISABLE_TASK_MIGRATION,
    //         DIAGNOSTIC_RUN_UNPINNED_TASKS_ON_BSP,
    //         DIAGNOSTIC_RUN_ALL_USER_TASKS_ON_BSP,
    //         DIAGNOSTIC_RUN_USER_PROCESS_LEADERS_ON_BSP,
    //         DIAGNOSTIC_RUN_USER_THREADS_ON_BSP,
    //         DIAGNOSTIC_RETAIN_TERMINATED_TASKS,
    //         BOOT_CPU_ID.load(Ordering::Acquire)
    //     );
    // }
    // crate::println!("[sched] cpu={} pick_next begin", cpu_id);
    let (_current_task_id, next_task_id) = pick_next(cpu);
    // crate::println!(
    //     "[sched] cpu={} pick_next complete current={:?} next={:?}",
    //     cpu_id,
    //     _current_task_id,
    //     next_task_id
    // );
    set_scheduler_ready(cpu_id, true);
    if !MEMORY_PRESSURE_INITIALIZED.swap(true, Ordering::SeqCst) {
        // Advertise full only after the real scheduler producer is installed.
        publish_memory_pressure_state();
    }
    start_task_cpu_watchdog(cpu_id);
    next_task_id
}

pub fn first_switch_to_kernel_task(task_id: usize) -> ! {
    let mut boot_context = crate::arch::context::KernelContext::new();
    let cpu_id = get_cpu().get_cpuid();
    let to_ctx_ptr = {
        let task = TaskPool::get_task(task_id).expect("first kernel task must remain registered");
        assert_eq!(
            task.running_cpu.load(Ordering::SeqCst),
            cpu_id,
            "first kernel task must be owned by the executing CPU"
        );
        // SAFETY: `running_cpu == cpu_id` above grants this CPU exclusive
        // access to the task's kernel context through the first switch.
        unsafe { task.kernel_context.as_mut_ptr() as *const crate::arch::context::KernelContext }
    };

    // SAFETY: `task_id` is the current runnable task selected by
    // `start_scheduler`, and `to_ctx_ptr` points to its initialized kernel
    // context. `running_cpu == cpu_id` prevents pool removal and concurrent
    // context mutation until this CPU releases the task, so the temporary pool
    // Arc above can be dropped before switching. `boot_context` remains valid
    // as the save area for the boot/AP context.
    unsafe {
        crate::arch::switch::switch_to(&mut boot_context as *mut _, to_ctx_ptr);
    }

    loop {
        idle();
    }
}

/// Get a non-owning guard for the task executing on `cpu_id`.
///
/// Current-task guards are valid only for the CPU that is executing this code.
/// Remote CPUs may change task state and release their `running_cpu` token, so
/// this function rejects remote CPU IDs rather than fabricating a borrowed task
/// reference. Use [`get_task_by_id`] for an owned handle to a remote task.
///
/// # Arguments
///
/// * `cpu_id` - The executing CPU's scheduler ID.
///
/// # Returns
///
/// A non-owning guard for the local current task, or `None` when the requested
/// CPU is remote, has no current task, or no longer owns that task.
pub fn current_task(cpu_id: usize) -> Option<CurrentTaskRef> {
    // Keep the local scheduler publication stable through ownership validation.
    // A local lookup already has a running-CPU owner; it need not acquire the
    // global pool lock or create a temporary owning handle.
    let _irq_guard = IrqGuard::new();
    if get_cpu().get_cpuid() != cpu_id {
        return None;
    }

    let task_id = current_task_id(cpu_id)?;
    let task_ptr = CURRENT_TASK_PTRS[cpu_id].load(Ordering::Acquire);
    if task_ptr.is_null() {
        return None;
    }
    // SAFETY: The local scheduler publishes this pointer while IRQs are masked.
    // It replaces or clears the pointer before releasing the old CPU owner. That owner
    // prevents pool retirement. The IRQ guard prevents a local switch or
    // migration between loading the pointer and constructing the borrowed guard.
    let task = unsafe { &*task_ptr };
    // The publication must be validated without asserting on an unregistered
    // task. A context can become stale while a task is retiring; returning
    // `None` lets the syscall boundary reject the stale owner instead of
    // entering the panic path with interrupts masked.
    if task.registered_id() != Some(task_id) {
        return None;
    }
    CurrentTaskRef::from_running_task(task, cpu_id)
}

fn local_current_task_for_diagnostics(cpu_id: usize) -> Option<&'static Task> {
    if cpu_id >= MAX_NUM_CPUS || get_cpu().get_cpuid() != cpu_id {
        return None;
    }
    let task_ptr = CURRENT_TASK_PTRS[cpu_id].load(Ordering::Acquire);
    if task_ptr.is_null() {
        return None;
    }

    // SAFETY: Only the local CPU consumes this pointer. `set_current_task_id`
    // publishes a pointer owned by TaskPool, and a task cannot be retired while
    // its `running_cpu` token names this CPU. Local interrupts cannot race a
    // local context switch, so the pointer remains valid for this observation.
    let task = unsafe { &*task_ptr };
    (task.running_cpu.load(Ordering::Relaxed) == cpu_id).then_some(task)
}

/// Record the interrupted instruction address of the current local task.
///
/// This path is lock-free so it remains safe when a timer interrupts kernel
/// code that already holds TaskPool or scheduler locks.
///
/// # Arguments
///
/// * `cpu_id` - Logical CPU that took the interrupt.
/// * `pc` - Saved instruction address from the architecture trapframe.
/// * `privileged` - Whether the interrupted context was privileged.
pub fn record_current_task_pc(cpu_id: usize, pc: u64, privileged: bool) {
    if let Some(task) = local_current_task_for_diagnostics(cpu_id) {
        task.record_observed_pc(pc, privileged);
    }
}

fn sample_current_task_cpu_hog(cpu_id: usize) {
    let Some(task) = local_current_task_for_diagnostics(cpu_id) else {
        return;
    };
    let global_task_id = task.get_id();
    if global_task_id == IDLE_TASK_IDS[cpu_id].load(Ordering::Relaxed) {
        return;
    }
    let Some(sample) = task.sample_cpu_hog(get_time_ns()) else {
        return;
    };

    let start_mode = if sample.start_pc_privileged {
        "kernel"
    } else {
        "user"
    };
    let current_mode = if sample.current_pc_privileged {
        "kernel"
    } else {
        "user"
    };
    crate::emergency_println!(
        "[task-cpu-watchdog] global_task={} pid={} global_tgid={} cpu={} type={:?} state={:?} usage={}.{}% pc={:#x} mode={} start_pc={:#x} start_mode={} same_pc={} syscall_active={} last_syscall_valid={} last_syscall={} last_syscall_pc={:#x} runtime_ns={} window_ns={}",
        global_task_id,
        task.get_namespace_id(),
        task.get_thread_group_id(),
        cpu_id,
        task.task_type,
        task.state.load(Ordering::Relaxed),
        sample.usage_per_mille / 10,
        sample.usage_per_mille % 10,
        sample.current_pc,
        current_mode,
        sample.start_pc,
        start_mode,
        sample.current_pc == sample.start_pc
            && sample.current_pc_privileged == sample.start_pc_privileged,
        sample.syscall_active,
        sample.last_syscall_number != u64::MAX,
        sample.last_syscall_number,
        sample.last_syscall_pc,
        sample.runtime_ns,
        sample.window_ns,
    );
}

pub fn current_task_id(cpu_id: usize) -> Option<usize> {
    assert_valid_cpu_id(cpu_id);
    decode_task_id(CURRENT_TASK_IDS[cpu_id].load(Ordering::SeqCst))
}

/// Whether an idle CPU must schedule before it sleeps: a reschedule was
/// deferred to it, or a task is queued on it. A wake raised on a CPU while it
/// switches to idle (as when the switch's cleanup reaps an exited child and
/// wakes its parent) queues locally and sends no IPI, so nothing else would
/// wake the CPU for it before its next timer interrupt.
pub fn idle_has_work(cpu_id: usize) -> bool {
    cpu_id < MAX_NUM_CPUS
        && (PENDING_RESCHEDULE[cpu_id].load(Ordering::Acquire)
            || (current_task_is_idle(cpu_id) && has_ready_tasks(cpu_id)))
}

/// Run the work this CPU queued for itself, from its idle task, before the
/// idle task waits for an interrupt: no IPI comes for such work, so a wait
/// would last until the next timer tick. Returns whether it scheduled.
#[cfg(not(feature = "hosted"))]
pub fn idle_run_local_work(cpu_id: usize) -> bool {
    if !PENDING_RESCHEDULE[cpu_id].load(Ordering::Acquire) {
        return false;
    }
    let Some(task) = crate::task::mytask() else {
        return false;
    };
    handle_timer_reschedule(cpu_id, task.get_trapframe(), true)
}

pub fn current_task_is_idle(cpu_id: usize) -> bool {
    let idle_id = IDLE_TASK_IDS[cpu_id].load(Ordering::SeqCst);
    idle_id != 0 && current_task_id(cpu_id) == Some(idle_id)
}

pub fn has_ready_tasks(cpu_id: usize) -> bool {
    assert_valid_cpu_id(cpu_id);
    !DEADLINE_QUEUES[cpu_id].lock().is_empty()
        || !FIXED_QUEUES[cpu_id].lock().entries.is_empty()
        || !FAIR_QUEUES[cpu_id].lock().is_empty()
}

/// Find a registered task. Callers name it through this path; the answer
/// comes from the task module, which also covers a kernel without a scheduler.
pub use crate::task::get_task_by_id;

pub fn wake_task(task_id: usize) -> bool {
    let target_cpu = {
        let Some(task) = TaskPool::get_task(task_id) else {
            return false;
        };
        select_wake_cpu_for_task(&task, get_time_ns())
    };
    wake_task_on(task_id, target_cpu)
}

fn context_safe_wake_cpu(task: &Task, requested_cpu: usize, now_ns: u64) -> usize {
    let owner = task.running_cpu.load(Ordering::SeqCst);
    if owner != NO_CPU && task_can_run_on_cpu(task, owner, now_ns) {
        owner
    } else {
        requested_cpu
    }
}

pub fn wake_task_on(task_id: usize, target_cpu: usize) -> bool {
    let _pressure_change = SchedulerPressureChange::begin();
    let _irq_guard = IrqGuard::new();
    let Some(task) = TaskPool::get_task(task_id) else {
        return false;
    };
    let now_ns = get_time_ns();
    // A blocked task can still be saving its context on its old CPU. Sending
    // its wake elsewhere lets that CPU consume the queue entry/IPI before the
    // context is claimable. Keep this wake on the owner: it will either cancel
    // the wait locally or observe the IPI after completing the switch to idle.
    let requested_cpu = context_safe_wake_cpu(&task, target_cpu, now_ns);
    let Some(target_cpu) = normalize_wake_cpu_for_task(&task, requested_cpu, now_ns) else {
        return false;
    };

    let mut state = task.state.load(Ordering::SeqCst);
    loop {
        match state {
            TaskState::Blocked(_) => {}
            _ => {
                return false;
            }
        }
        match task.state.compare_exchange(
            state,
            TaskState::Ready,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => break,
            Err(actual) => state = actual,
        }
    }

    unmark_blocked(task_id);
    account_local_fair_clock(target_cpu, now_ns);
    if DEBUG_SMP_TASK_FLOW {
        println!(
            "[SMPDBG wake-task-on] current_cpu={} target_cpu={} task={} name={} state=Ready enqueue",
            get_cpu().get_cpuid(),
            target_cpu,
            task_id,
            debug_task_name(task_id),
        );
    }
    push_ready_task_with_mode(target_cpu, task_id, PlaceMode::New);
    task.last_cpu.store(target_cpu, Ordering::SeqCst);

    if target_cpu != get_cpu().get_cpuid() {
        if DEBUG_SMP_TASK_FLOW {
            let seq = DEBUG_ENQUEUE_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
            DEBUG_REMOTE_ENQUEUE_TASK[target_cpu]
                .store(encode_task_id(Some(task_id)), Ordering::SeqCst);
            DEBUG_REMOTE_ENQUEUE_FROM_CPU[target_cpu]
                .store(get_cpu().get_cpuid(), Ordering::SeqCst);
            DEBUG_REMOTE_ENQUEUE_SEQ[target_cpu].store(seq, Ordering::SeqCst);
            println!(
                "[SMPDBG wake-ipi-send] seq={} from_cpu={} target_cpu={} task={} name={} ready_len={}",
                seq,
                get_cpu().get_cpuid(),
                target_cpu,
                task_id,
                debug_task_name(task_id),
                fair_queue(target_cpu).lock().len(),
            );
        }
        request_remote_reschedule(target_cpu);
    } else {
        defer_reschedule(target_cpu);
    }

    true
}

pub fn cleanup_zombie(task_id: usize) {
    crate::breadcrumb::drop(crate::breadcrumb::ZOMBIE_CLEANUP, task_id as u64, 0);
    {
        let mut zombie_queue = ZOMBIE_QUEUE.lock();
        if let Some(pos) = zombie_queue.iter().position(|&id| id == task_id) {
            zombie_queue.remove(pos);
        }
    }

    if DIAGNOSTIC_RETAIN_TERMINATED_TASKS {
        return;
    }

    let _ = get_task_pool().remove_task(task_id);
}

/// Complete termination of a task that is not executing on the calling CPU.
///
/// A task with no CPU owner can be finalized immediately. A task still owned
/// by another CPU must remain in the pool until that CPU switches away and
/// `release_deferred_prev` releases its `running_cpu` claim.
///
/// # Arguments
///
/// * `task_id` - Global ID of the zombie or terminated task.
pub fn complete_non_current_task_exit(task_id: usize) {
    remove_from_ready_queues(task_id);
    unmark_blocked(task_id);

    let Some(task) = TaskPool::get_task(task_id) else {
        return;
    };
    let running_cpu = task.running_cpu.load(Ordering::SeqCst);
    if running_cpu == NO_CPU {
        match task.state.load(Ordering::SeqCst) {
            TaskState::Zombie => finalize_zombie(task_id, task.get_parent_id()),
            TaskState::Terminated => cleanup_zombie(task_id),
            TaskState::Running
            | TaskState::Ready
            | TaskState::Blocked(_)
            | TaskState::NotInitialized => {}
        }
    } else if is_cpu_online(running_cpu) {
        request_remote_reschedule(running_cpu);
    }
}

pub fn remove_from_ready_queues(task_id: usize) {
    let _pressure_change = SchedulerPressureChange::begin();
    let _irq_guard = IrqGuard::new();

    let Some(task) = TaskPool::get_task(task_id) else {
        return;
    };

    for_each_online_cpu(|cpu_id| {
        if deadline_queue(cpu_id).lock().remove(task_id).is_some() {
            task.deadline_on_rq.store(false, Ordering::SeqCst);
        }
        if FIXED_QUEUES[cpu_id].lock().remove(task_id)
            || fair_queue(cpu_id).lock().remove(task_id).is_some()
        {
            task.sched_on_rq.store(false, Ordering::SeqCst);
        }
    });
}

pub fn remove_from_zombie_queue(task_id: usize) {
    let mut zombie_queue = ZOMBIE_QUEUE.lock();
    while let Some(pos) = zombie_queue.iter().position(|&id| id == task_id) {
        zombie_queue.remove(pos);
    }
}

pub fn remove_task_from_queues(task_id: usize) {
    remove_from_ready_queues(task_id);
    remove_from_zombie_queue(task_id);
    unmark_blocked(task_id);
}

/// Get IDs of all tasks across scheduler-visible queues/state.
pub fn get_all_task_ids() -> alloc::vec::Vec<usize> {
    let _irq_guard = IrqGuard::new();
    let mut ids = alloc::vec::Vec::new();

    for_each_online_cpu(|cpu_id| {
        if let Some(task_id) = current_task_id(cpu_id) {
            if !ids.contains(&task_id) {
                ids.push(task_id);
            }
        }

        for task_id in FIXED_QUEUES[cpu_id].lock().entries.keys().copied() {
            if !ids.contains(&task_id) {
                ids.push(task_id);
            }
        }
        let queue = fair_queue(cpu_id).lock();
        for task_id in queue.task_ids() {
            if !ids.contains(&task_id) {
                ids.push(task_id);
            }
        }
        drop(queue);

        let queue = deadline_queue(cpu_id).lock();
        for task_id in queue.task_ids() {
            if !ids.contains(&task_id) {
                ids.push(task_id);
            }
        }
    });

    let zombie_queue = ZOMBIE_QUEUE.lock();
    for &task_id in zombie_queue.iter() {
        if !ids.contains(&task_id) {
            ids.push(task_id);
        }
    }

    let blocked_queue = BLOCKED_QUEUE.lock();
    for &task_id in blocked_queue.iter() {
        if !ids.contains(&task_id) {
            ids.push(task_id);
        }
    }

    ids
}

/// Perform kernel context switch between tasks.
fn kernel_context_switch(cpu_id: usize, from_task_id: usize, to_task_id: usize) {
    if from_task_id != to_task_id {
        crate::breadcrumb::drop(
            crate::breadcrumb::KCTX_ENTER,
            from_task_id as u64,
            to_task_id as u64,
        );
        if DEBUG_SMP_TASK_FLOW {
            let (expected_task, from_cpu, seq) = debug_remote_enqueue_snapshot(cpu_id);
            if expected_task.is_some() {
                println!(
                    "[SMPDBG kctx-enter] cpu={} from={} from_name={} to={} to_name={} expected_task={:?} expected_from={} expected_match={} seq={}",
                    cpu_id,
                    from_task_id,
                    debug_task_name(from_task_id),
                    to_task_id,
                    debug_task_name(to_task_id),
                    expected_task,
                    from_cpu,
                    expected_task == Some(to_task_id),
                    seq,
                );
            }
        }
        let mut from_ctx_ptr: *mut crate::arch::context::KernelContext = core::ptr::null_mut();
        let mut to_ctx_ptr: *const crate::arch::context::KernelContext = core::ptr::null();

        if let Some(from_task) = TaskPool::get_task(from_task_id) {
            // The currently running task is owned by this CPU, and its kernel
            // context is the save target of the low-level switch code. Do not
            // take `kernel_context`'s spin mutex here: a task can be switched
            // out while code higher in its kernel stack still owns unrelated
            // locks, and blocking in the scheduler makes SMP remote wakeups
            // deadlock-prone. The `running_cpu` ownership token provides the
            // required exclusion for context switching.
            // SAFETY: `from_task` is the task currently owned and executed by
            // this CPU, so its `running_cpu` token excludes concurrent context
            // mutation while the scheduler saves it.
            from_ctx_ptr = unsafe { from_task.kernel_context.as_mut_ptr() };

            task_context::save_kernel_context(cpu_id, from_task_id, &from_task);
        }
        if let Some(to_task) = TaskPool::get_task(to_task_id) {
            // `pick_next()` successfully claimed `to_task.running_cpu` for this
            // CPU before reaching this point, so no other CPU may save/restore
            // this kernel context concurrently. Read it locklessly for the same
            // reason as `from_ctx_ptr` above.
            // SAFETY: `pick_next()` claimed `to_task.running_cpu` for this CPU,
            // excluding concurrent context mutation until ownership is
            // released after a later switch.
            to_ctx_ptr = unsafe { to_task.kernel_context.as_mut_ptr() as *const _ };
        }

        if !from_ctx_ptr.is_null() && !to_ctx_ptr.is_null() {
            #[cfg(feature = "hypervisor")]
            let guest_vcpu_switch_data = crate::arch::hv::switch::VcpuSwitchData::save();
            #[cfg(feature = "hypervisor")]
            let hypervisor_switch_data = crate::arch::hv::switch::HypervisorSwitchData::save();

            unsafe {
                if DEBUG_SMP_TASK_FLOW {
                    let (expected_task, _from_cpu, seq) = debug_remote_enqueue_snapshot(cpu_id);
                    if expected_task.is_some() {
                        println!(
                            "[SMPDBG kctx-switch-to] cpu={} from={} to={} to_name={} expected_task={:?} expected_match={} seq={}",
                            cpu_id,
                            from_task_id,
                            to_task_id,
                            debug_task_name(to_task_id),
                            expected_task,
                            expected_task == Some(to_task_id),
                            seq,
                        );
                    }
                }
                crate::breadcrumb::drop(
                    crate::breadcrumb::KCTX_SWITCH_TO,
                    from_task_id as u64,
                    to_task_id as u64,
                );
                // Application threads share the kernel's privilege level, so no
                // trap frame holds their thread pointer.
                #[cfg(all(feature = "unikernel", scheduler))]
                let thread_pointer = crate::arch::app_thread::thread_pointer();
                crate::arch::switch::switch_to(from_ctx_ptr, to_ctx_ptr);
                #[cfg(all(feature = "unikernel", scheduler))]
                crate::arch::app_thread::set_thread_pointer(thread_pointer);
            }

            let resumed_cpu_id = get_cpu().get_cpuid();
            crate::breadcrumb::drop(
                crate::breadcrumb::KCTX_RESUME,
                resumed_cpu_id as u64,
                from_task_id as u64,
            );

            if DEBUG_SMP_TASK_FLOW {
                let (expected_task, _from_cpu, seq) = debug_remote_enqueue_snapshot(resumed_cpu_id);
                if expected_task.is_some() {
                    println!(
                        "[SMPDBG kctx-resume] from_cpu={} resumed_cpu={} resumed={} resumed_name={} switched_from={} expected_task={:?} seq={}",
                        cpu_id,
                        resumed_cpu_id,
                        from_task_id,
                        debug_task_name(from_task_id),
                        to_task_id,
                        expected_task,
                        seq,
                    );
                }
            }

            // The saved kernel context may resume on a different CPU after
            // scheduler migration. Release the deferred previous task for the
            // CPU we are actually running on now, not for the CPU that saved
            // this stack frame before the switch.
            release_deferred_prev(resumed_cpu_id);
            crate::breadcrumb::drop(
                crate::breadcrumb::REL_PREV_DONE,
                resumed_cpu_id as u64,
                from_task_id as u64,
            );

            #[cfg(feature = "hypervisor")]
            {
                guest_vcpu_switch_data.restore();
                hypervisor_switch_data.restore();
            }

            if let Some(from_task) = TaskPool::get_task(from_task_id) {
                crate::breadcrumb::drop(
                    crate::breadcrumb::GETTASK_DONE,
                    resumed_cpu_id as u64,
                    from_task_id as u64,
                );
                task_context::configure_cpu(get_cpu(), &from_task);
                crate::breadcrumb::drop(
                    crate::breadcrumb::SETUP_DONE,
                    resumed_cpu_id as u64,
                    from_task_id as u64,
                );
                task_context::restore_kernel_context(resumed_cpu_id, from_task_id, &from_task);
            }
        }
    }
}

/// Setup task execution by configuring hardware and user context.
pub fn setup_task_execution(cpu: &mut Arch, task: &Task) {
    if DEBUG_SMP_TASK_FLOW {
        let cpu_id = cpu.get_cpuid();
        let (expected_task, _from_cpu, seq) = debug_remote_enqueue_snapshot(cpu_id);
        if expected_task.is_some() {
            let vcpu = task.vcpu.lock();
            println!(
                "[SMPDBG setup-task-exec] cpu={} task={} name={} mode={:?} pc={:#x} expected_task={:?} expected_match={} seq={}",
                cpu_id,
                task.get_id(),
                task.name.read().as_str(),
                vcpu.get_mode(),
                vcpu.get_pc(),
                expected_task,
                expected_task == Some(task.get_id()),
                seq,
            );
        }
    }

    task_context::configure_cpu(cpu, task);
    task_context::restore_user_fpu(task);
    let task_mode = task.vcpu.lock().get_mode();
    let trapframe = task.get_trapframe();
    task.vcpu.lock().switch(trapframe);

    task_context::prepare_task_entry(task_mode);
}

/// Reset the scheduler to initial state (test-only).
#[cfg(test)]
pub fn reset() {
    for cpu_id in 0..MAX_NUM_CPUS {
        fair_queue(cpu_id).lock().clear();
        *FIXED_QUEUES[cpu_id].lock() = FixedQueue::new();
        deadline_queue(cpu_id).lock().clear();
        DEADLINE_ADMISSION[cpu_id].store(0, Ordering::SeqCst);
        set_current_task_id(cpu_id, None);
        set_scheduler_ready(cpu_id, false);
        TASK_CPU_WATCHDOG_STARTED[cpu_id].store(false, Ordering::SeqCst);
        SCHEDULE_PREV_TASK[cpu_id].store(0, Ordering::SeqCst);
        IDLE_TASK_IDS[cpu_id].store(0, Ordering::SeqCst);
        PENDING_IDLE_TO_USER_TRAP_TASK[cpu_id].store(0, Ordering::SeqCst);
        PENDING_RESCHEDULE[cpu_id].store(false, Ordering::SeqCst);
        PENDING_RESCHEDULE_IPI[cpu_id].store(false, Ordering::SeqCst);
        CPU_CORE_CLASSES[cpu_id].store(CpuCoreClass::Balanced as u8, Ordering::SeqCst);
        CPU_CAPACITIES[cpu_id].store(DEFAULT_CPU_CAPACITY, Ordering::SeqCst);
        CPU_TOPOLOGY_DOMAINS[cpu_id].store(INVALID_CPU_TOPOLOGY_DOMAIN, Ordering::SeqCst);
        cpu_clocks()[cpu_id].reset_for_test();
        DEBUG_REMOTE_ENQUEUE_TASK[cpu_id].store(0, Ordering::SeqCst);
        DEBUG_REMOTE_ENQUEUE_FROM_CPU[cpu_id].store(NO_CPU, Ordering::SeqCst);
        DEBUG_REMOTE_ENQUEUE_SEQ[cpu_id].store(0, Ordering::SeqCst);
        *slice_states()[cpu_id].lock() = SliceState::new();
    }
    NEXT_CPU.store(0, Ordering::SeqCst);
    DEBUG_ENQUEUE_SEQ.store(0, Ordering::SeqCst);
    SCHED_MIGRATIONS_TOTAL.reset_for_test();
    SCHED_MIGRATION_PROMOTIONS.reset_for_test();
    SCHED_MIGRATION_DEMOTIONS.reset_for_test();
    SCHED_MIGRATION_COOLDOWN_SKIPS.reset_for_test();
    SCHED_WORK_STEALS.reset_for_test();
    ONLINE_CPU_MASK.store(0, Ordering::SeqCst);
    ZOMBIE_QUEUE.lock().clear();
    BLOCKED_QUEUE.lock().clear();
    fork_trace_tasks().lock().clear();
    fork_trace_picked_tasks().lock().clear();
    for slot in 0..FORK_TRACE_ATOMIC_SLOTS {
        FORK_TRACE_ATOMIC_CPU_MASKS[slot].store(0, Ordering::Relaxed);
        FORK_TRACE_ATOMIC_TASKS[slot].store(0, Ordering::Relaxed);
    }
    get_task_pool().reset();
}

#[cfg(test)]
pub(crate) fn set_current_task_for_test(cpu_id: usize, task_id: Option<usize>) {
    set_current_task_id(cpu_id, task_id);
}

pub fn make_test_tasks() {
    println!("Making test tasks...");
    let task0 = new_kernel_task("Task0".to_string(), 0, || {
        println!("Task0");
        let mut counter: usize = 0;
        loop {
            if counter % 500000 == 0 {
                print!("\nTask0: ");
            }
            if counter % 10000 == 0 {
                print!(".");
            }
            counter += 1;
            if counter >= 100000000 {
                break;
            }
        }
        println!("");
        println!("Task0: Done");
        idle();
    });
    task0.init();
    add_task(task0, 0);

    let task1 = new_kernel_task("Task1".to_string(), 0, || {
        println!("Task1");
        let mut counter: usize = 0;
        loop {
            if counter % 500000 == 0 {
                print!("\nTask1: {} %", counter / 1000000);
            }
            counter += 1;
            if counter >= 100000000 {
                break;
            }
        }
        println!("\nTask1: 100 %");
        println!("Task1: Completed");
        idle();
    });
    task1.init();
    add_task(task1, 0);

    let task2 = new_kernel_task("Task2".to_string(), 0, || {
        println!("Task2");
        /* Fizz Buzz */
        for i in 1..=1000000 {
            if i % 1000 > 0 {
                continue;
            }
            let c = i / 1000;
            if c % 15 == 0 {
                println!("FizzBuzz");
            } else if c % 3 == 0 {
                println!("Fizz");
            } else if c % 5 == 0 {
                println!("Buzz");
            } else {
                println!("{}", c);
            }
        }
        println!("Task2: Done");
        idle();
    });
    task2.init();
    add_task(task2, 0);
}

// late_initcall!(make_test_tasks);

#[cfg(test)]
mod tests {
    #[test_case]
    fn stale_slice_callback_cannot_expire_a_replacement_with_the_same_task_metadata() {
        reset();
        let old = Arc::new(SliceTimerHandler {
            cpu_id: 0,
            task_id: 12,
            task_generation: 34,
        });
        let current = Arc::new(SliceTimerHandler {
            cpu_id: 0,
            task_id: 12,
            task_generation: 34,
        });
        {
            let mut state = slice_states()[0].lock();
            state.task_id = Some(12);
            state.task_generation = Some(34);
            state.active = Some(ActiveSlice {
                handle: None,
                handler: current.clone(),
            });
        }
        old.on_timer_expired(0);
        assert!(!take_local_slice_reschedule(0));
        current.clone().on_timer_expired(0);
        assert!(take_local_slice_reschedule(0));
        current.on_timer_expired(0);
        assert!(!take_local_slice_reschedule(0));
    }

    use crate::task::{
        TaskCorePreference, TaskType, cleanup_parent_waker, cleanup_task_waker,
        get_parent_waitpid_waker,
    };

    use super::*;

    fn register_synthetic_remote_cpu(cpu_id: usize) {
        assert_ne!(cpu_id, get_cpu().get_cpuid());
        register_online_cpu(cpu_id);
        // Queue-policy tests model remote CPUs without booting their interrupt
        // controllers. Model an in-flight reschedule so further requests are
        // coalesced; hardware IPI delivery is not part of these assertions.
        assert!(reserve_reschedule_ipi(cpu_id));
    }

    fn implicit_deadline_params(runtime_ns: u64, period_ns: u64) -> TaskDeadlineParams {
        TaskDeadlineParams {
            runtime_ns,
            deadline_ns: period_ns,
            period_ns,
        }
    }

    #[test_case]
    fn terminated_tasks_cannot_return_to_userspace() {
        assert!(task_state_requires_exit_reschedule(TaskState::Zombie));
        assert!(task_state_requires_exit_reschedule(TaskState::Terminated));
        assert!(!task_state_requires_exit_reschedule(TaskState::Running));
        assert!(!task_state_requires_exit_reschedule(TaskState::Ready));
        assert!(!task_state_requires_exit_reschedule(TaskState::Blocked(
            crate::task::BlockedType::Interruptible
        )));
    }

    #[test_case]
    fn deadline_params_require_an_implicit_nonzero_deadline() {
        assert!(validate_deadline_params(implicit_deadline_params(1, 4)).is_ok());
        assert!(validate_deadline_params(implicit_deadline_params(0, 4)).is_err());
        assert!(validate_deadline_params(implicit_deadline_params(5, 4)).is_err());
        assert!(
            validate_deadline_params(TaskDeadlineParams {
                runtime_ns: 1,
                deadline_ns: 3,
                period_ns: 4,
            })
            .is_err()
        );
    }

    #[test_case]
    fn deadline_bandwidth_rounds_up_without_losing_capacity() {
        assert_eq!(
            deadline_bandwidth_units(implicit_deadline_params(1, 3)),
            Ok(333_334)
        );
        assert_eq!(
            deadline_bandwidth_units(implicit_deadline_params(1, 1)),
            Ok(DEADLINE_BANDWIDTH_SCALE)
        );
    }

    #[test_case]
    fn deadline_admission_preserves_fair_scheduler_capacity() {
        reset();
        assert!(reserve_deadline_bandwidth(0, 450_000).is_ok());
        assert!(reserve_deadline_bandwidth(0, 450_000).is_ok());
        assert!(reserve_deadline_bandwidth(0, 1).is_err());
        release_deadline_bandwidth(0, 450_000);
        assert_eq!(DEADLINE_ADMISSION[0].load(Ordering::SeqCst), 450_000);
        release_deadline_bandwidth(0, 450_000);
    }

    #[test_case]
    fn fixed_priority_queue_orders_priority_then_fifo_and_preserves_fair_work() {
        reset();
        register_online_cpu(0);
        let mut ids = Vec::new();
        for priority in [0, 5, 5, 8] {
            let id = register_task(Task::new("fixed-order".into(), 0, TaskType::Kernel));
            let task = TaskPool::get_task(id).unwrap();
            task.fixed_priority.configure(priority);
            task.state.store(TaskState::Ready, Ordering::SeqCst);
            push_ready_task_with_mode(0, id, PlaceMode::New);
            ids.push(id);
        }
        assert_eq!(pick_fixed(0), Some(ids[3]));
        assert_eq!(pick_fixed(0), Some(ids[1]));
        assert_eq!(pick_fixed(0), Some(ids[2]));
        assert_eq!(pick_fixed(0), None);
        assert_eq!(pick_fair(0), Some(ids[0]));
        reset();
    }

    #[test_case]
    fn fifo_keeps_equal_priority_preemption_order_and_yields_only_to_peers() {
        reset();
        let cpu = get_cpu().get_cpuid();
        register_online_cpu(cpu);
        let running_id = register_task(Task::new("fifo-running".into(), 0, TaskType::Kernel));
        let running = TaskPool::get_task(running_id).unwrap();
        running.fixed_priority.configure(5);
        let original = running.fixed_priority.enqueue_ticket(true);
        running.state.store(TaskState::Running, Ordering::SeqCst);
        running.running_cpu.store(cpu, Ordering::SeqCst);
        set_current_task_id(cpu, Some(running_id));
        let peer_id = register_task(Task::new("fifo-peer".into(), 0, TaskType::Kernel));
        let peer = TaskPool::get_task(peer_id).unwrap();
        peer.fixed_priority.configure(5);
        peer.state.store(TaskState::Ready, Ordering::SeqCst);
        push_ready_task_with_mode(cpu, peer_id, PlaceMode::New);
        assert!(keep_running_fixed(&running, cpu));
        running.fixed_priority.request_yield();
        assert!(!keep_running_fixed(&running, cpu));
        assert!(running.fixed_priority.enqueue_ticket(false) > original);
        // A normal scheduling boundary does not rotate equal-priority FIFO.
        assert!(keep_running_fixed(&running, cpu));
        peer.fixed_priority.configure(8);
        fixed_priority_changed(&peer, 5);
        assert!(!keep_running_fixed(&running, cpu));
        assert_eq!(pick_next(get_cpu()), (Some(running_id), Some(peer_id)));
        release_deferred_prev(cpu);
        assert!(FIXED_QUEUES[cpu].lock().entries.contains_key(&running_id));
        running.running_cpu.store(NO_CPU, Ordering::SeqCst);
        peer.running_cpu.store(NO_CPU, Ordering::SeqCst);
        drop(running);
        drop(peer);
        reset();
    }

    #[test_case]
    fn fifo_configuration_requires_authority_and_donation_rekeys_a_queued_task() {
        reset();
        register_online_cpu(0);
        let id = register_task(Task::new("fifo-authority".into(), 0, TaskType::Kernel));
        let task = TaskPool::get_task(id).unwrap();
        task.state.store(TaskState::Ready, Ordering::SeqCst);
        push_ready_task_with_mode(0, id, PlaceMode::New);
        let lease = crate::task::fixed_priority::PriorityLease::enter(&task, 7).unwrap();
        assert!(!fair_queue(0).lock().contains(&id));
        assert!(FIXED_QUEUES[0].lock().entries.contains_key(&id));
        drop(lease);
        assert!(fair_queue(0).lock().contains(&id));
        assert!(!FIXED_QUEUES[0].lock().entries.contains_key(&id));
        task.credentials.write().set_authority(0, 0).unwrap();
        assert_eq!(
            apply_scheduler_attributes(
                &task,
                SchedulerAttr {
                    policy: SchedulerPolicy::Fifo { priority: 9 },
                    affinity: SchedulerAffinity::Any,
                    nice: 0,
                    util_min: 0,
                }
            ),
            SchedulerControlResult::PermissionDenied
        );
        assert_eq!(task.fixed_priority.base(), 0);
        drop(task);
        reset();
    }

    #[test_case]
    fn scheduler_attr_admission_failure_keeps_fair_configuration() {
        reset();
        register_online_cpu(0);
        let task = crate::task::new_user_task("attr-admission".to_string(), 0);
        task.set_nice(-5);
        task.set_sched_util_min(320).unwrap();
        task.set_pinned_cpu(None);
        assert!(reserve_deadline_bandwidth(0, DEADLINE_BANDWIDTH_CAP).is_ok());

        let result = apply_scheduler_attributes(
            &task,
            SchedulerAttr {
                policy: SchedulerPolicy::Deadline {
                    params: implicit_deadline_params(1, 2),
                    cpu_id: 0,
                },
                affinity: SchedulerAffinity::Single(0),
                nice: 0,
                util_min: 0,
            },
        );

        assert_eq!(result, SchedulerControlResult::AdmissionFailed);
        assert!(!task.deadline_enabled());
        assert_eq!(task.nice(), -5);
        assert_eq!(task.sched_util_min(), 320);
        assert_eq!(scheduler_affinity_snapshot(&task), SchedulerAffinity::Any);
        assert_eq!(
            DEADLINE_ADMISSION[0].load(Ordering::SeqCst),
            DEADLINE_BANDWIDTH_CAP
        );
        release_deadline_bandwidth(0, DEADLINE_BANDWIDTH_CAP);
    }

    #[test_case]
    fn deadline_reconfiguration_rolls_back_same_cpu_admission_failure() {
        reset();
        register_online_cpu(0);
        let task = crate::task::new_user_task("deadline-delta".to_string(), 0);
        let old_params = implicit_deadline_params(45, 100);
        let old_units = deadline_bandwidth_units(old_params).unwrap();
        assert_eq!(old_units, 450_000);
        assert!(reserve_deadline_bandwidth(0, old_units).is_ok());
        initialize_deadline_state(&task, old_params, 0, old_units, 1);
        assert!(reserve_deadline_bandwidth(0, 450_000).is_ok());

        let result =
            reconfigure_deadline_state(&task, implicit_deadline_params(50, 100), 0, 500_000);

        assert_eq!(result, SchedulerControlResult::AdmissionFailed);
        let snapshot = task.deadline_snapshot().unwrap();
        assert_eq!(snapshot.params, old_params);
        assert_eq!(snapshot.cpu_id, 0);
        assert_eq!(snapshot.admission_units, old_units);
        assert_eq!(DEADLINE_ADMISSION[0].load(Ordering::SeqCst), 900_000);
        release_task_deadline(&task);
        release_deadline_bandwidth(0, 450_000);
    }

    #[test_case]
    fn deadline_migration_reserves_new_cpu_before_publishing() {
        if MAX_NUM_CPUS < 2 {
            return;
        }

        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        let task = crate::task::new_user_task("deadline-migrate".to_string(), 0);
        let old_params = implicit_deadline_params(40, 100);
        let old_units = deadline_bandwidth_units(old_params).unwrap();
        assert!(reserve_deadline_bandwidth(0, old_units).is_ok());
        initialize_deadline_state(&task, old_params, 0, old_units, 1);
        assert!(reserve_deadline_bandwidth(1, 500_001).is_ok());

        let result =
            reconfigure_deadline_state(&task, implicit_deadline_params(40, 100), 1, old_units);

        assert_eq!(result, SchedulerControlResult::AdmissionFailed);
        let snapshot = task.deadline_snapshot().unwrap();
        assert_eq!(snapshot.params, old_params);
        assert_eq!(snapshot.cpu_id, 0);
        assert_eq!(DEADLINE_ADMISSION[0].load(Ordering::SeqCst), old_units);
        assert_eq!(DEADLINE_ADMISSION[1].load(Ordering::SeqCst), 500_001);
        release_task_deadline(&task);
        release_deadline_bandwidth(1, 500_001);
    }

    #[test_case]
    fn deadline_migration_releases_old_cpu_after_commit() {
        if MAX_NUM_CPUS < 2 {
            return;
        }

        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        let task_id = add_task(
            crate::task::new_user_task("deadline-migrate-commit".to_string(), 0),
            0,
        );
        let task = TaskPool::get_task(task_id).expect("registered deadline migration task");
        let old_params = implicit_deadline_params(40, 100);
        let old_units = deadline_bandwidth_units(old_params).unwrap();
        assert!(reserve_deadline_bandwidth(0, old_units).is_ok());
        initialize_deadline_state(&task, old_params, 0, old_units, 1);

        assert_eq!(
            reconfigure_deadline_state(&task, implicit_deadline_params(50, 100), 1, 500_000),
            SchedulerControlResult::Ok
        );
        let snapshot = task.deadline_snapshot().unwrap();
        assert_eq!(snapshot.cpu_id, 1);
        assert_eq!(snapshot.admission_units, 500_000);
        assert_eq!(DEADLINE_ADMISSION[0].load(Ordering::SeqCst), 0);
        assert_eq!(DEADLINE_ADMISSION[1].load(Ordering::SeqCst), 500_000);
        release_task_deadline(&task);
    }

    #[test_case]
    fn deadline_fallback_update_preserves_active_reservation_state() {
        if MAX_NUM_CPUS < 2 {
            return;
        }

        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        let task = crate::task::new_user_task("deadline-fallback".to_string(), 0);
        let params = implicit_deadline_params(40, 100);
        let units = deadline_bandwidth_units(params).unwrap();
        assert!(reserve_deadline_bandwidth(1, units).is_ok());
        initialize_deadline_state(&task, params, 1, units, 1);
        {
            let mut state = task.deadline.lock();
            state.remaining_ns = 17;
            state.absolute_deadline_ns = 123;
            state.next_replenishment_ns = 223;
            state.deadline_misses = 3;
            state.budget_overruns = 4;
            state.generation = 9;
        }

        assert_eq!(
            apply_scheduler_attributes(
                &task,
                SchedulerAttr {
                    policy: SchedulerPolicy::Deadline { params, cpu_id: 1 },
                    affinity: SchedulerAffinity::Mask(1 << 0),
                    nice: -6,
                    util_min: 256,
                },
            ),
            SchedulerControlResult::Ok
        );

        let snapshot = task.deadline_snapshot().unwrap();
        assert_eq!(snapshot.params, params);
        assert_eq!(snapshot.cpu_id, 1);
        assert_eq!(snapshot.remaining_ns, 17);
        assert_eq!(snapshot.absolute_deadline_ns, 123);
        assert_eq!(snapshot.next_replenishment_ns, 223);
        assert_eq!(snapshot.deadline_misses, 3);
        assert_eq!(snapshot.budget_overruns, 4);
        assert_eq!(snapshot.admission_units, units);
        assert_eq!(task.deadline.lock().generation, 9);
        assert_eq!(task.nice(), -6);
        assert_eq!(task.sched_util_min(), 256);
        assert_eq!(
            scheduler_affinity_snapshot(&task),
            SchedulerAffinity::Mask(1 << 0)
        );
        release_task_deadline(&task);
    }

    #[test_case]
    fn deadline_cpu_is_authoritative_over_fair_fallback_affinity() {
        if MAX_NUM_CPUS < 2 {
            return;
        }

        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        let task = crate::task::new_user_task("deadline-placement".to_string(), 0);
        task.set_cpu_affinity_mask(1 << 0);
        let params = implicit_deadline_params(40, 100);
        let units = deadline_bandwidth_units(params).unwrap();
        assert!(reserve_deadline_bandwidth(1, units).is_ok());
        initialize_deadline_state(&task, params, 1, units, 1);

        assert!(!task_can_run_on_cpu(&task, 0, 1));
        assert!(task_can_run_on_cpu(&task, 1, 1));
        assert_eq!(select_enqueue_cpu_for_task(&task, 0, 1), 1);
        assert_eq!(runnable_requeue_target(&task, 0, 1, false), 1);
        release_task_deadline(&task);
    }

    #[test_case]
    fn deadline_queue_orders_by_deadline_then_task_id() {
        let mut queue = DeadlineQueue::new();
        queue.insert(DeadlineKey::new(30, 2));
        queue.insert(DeadlineKey::new(10, 4));
        queue.insert(DeadlineKey::new(10, 3));

        assert_eq!(queue.pop(), Some(DeadlineKey::new(10, 3)));
        assert_eq!(queue.pop(), Some(DeadlineKey::new(10, 4)));
        assert_eq!(queue.pop(), Some(DeadlineKey::new(30, 2)));
        assert!(queue.is_empty());
    }

    #[test_case]
    fn stale_deadline_callback_cannot_replenish_a_replacement_registration() {
        let task = crate::task::new_user_task("deadline-owner".to_string(), 0);
        let old = Arc::new(DeadlineTimerHandler {
            task_id: 12,
            generation: u32::MAX as u64 + 9,
        });
        let current = Arc::new(DeadlineTimerHandler {
            task_id: 12,
            generation: old.generation,
        });
        {
            let mut state = task.deadline.lock();
            state.params = Some(implicit_deadline_params(5, 20));
            state.remaining_ns = 0;
            state.absolute_deadline_ns = 20;
            state.next_replenishment_ns = 20;
            state.throttled = true;
            state.generation = current.generation;
            state.replenishment_handler = Some(current.clone());
        }
        assert!(!advance_deadline_period(&task, 20, Some(&old)));
        assert_eq!(task.deadline_snapshot().unwrap().remaining_ns, 0);
        assert!(advance_deadline_period(&task, 20, Some(&current)));
        assert_eq!(task.deadline_snapshot().unwrap().remaining_ns, 5);
        // Even once the next period is due, this expired registration has no
        // authority to replenish a second time.
        assert!(!advance_deadline_period(&task, 40, Some(&current)));
        assert_eq!(task.deadline_snapshot().unwrap().next_replenishment_ns, 40);
    }

    #[test_case]
    fn deadline_budget_exhaustion_throttles_until_replenishment() {
        let task = crate::task::new_user_task("deadline-budget".to_string(), 0);
        let mut state = task.deadline.lock();
        state.params = Some(implicit_deadline_params(5, 20));
        state.remaining_ns = 5;

        assert!(!consume_deadline_budget(&mut state, 3));
        assert_eq!(state.remaining_ns, 2);
        assert!(consume_deadline_budget(&mut state, 2));
        assert_eq!(state.remaining_ns, 0);
        assert!(state.throttled);
        assert_eq!(state.budget_overruns, 1);
    }

    #[test_case]
    fn deadline_replenishment_catches_up_without_period_drift() {
        let task = crate::task::new_user_task("deadline-period".to_string(), 0);
        let mut state = task.deadline.lock();
        state.params = Some(implicit_deadline_params(5, 20));
        state.remaining_ns = 0;
        state.absolute_deadline_ns = 20;
        state.next_replenishment_ns = 20;
        state.throttled = true;

        assert!(replenish_deadline_state(&mut state, 65));
        assert_eq!(state.remaining_ns, 5);
        assert_eq!(state.absolute_deadline_ns, 80);
        assert_eq!(state.next_replenishment_ns, 80);
        assert!(!state.throttled);
        assert_eq!(state.deadline_misses, 3);
    }

    #[test_case]
    fn deadline_wakeup_cbs_resets_density_overflow_before_deadline() {
        let task = crate::task::new_user_task("deadline-wakeup-overflow".to_string(), 0);
        {
            let mut state = task.deadline.lock();
            state.params = Some(implicit_deadline_params(5, 20));
            state.remaining_ns = 4;
            state.absolute_deadline_ns = 20;
            state.next_replenishment_ns = 20;
            state.cpu_id = 0;
        }

        assert!(prepare_deadline_wakeup(&task, 10));
        let snapshot = task.deadline_snapshot().unwrap();
        assert_eq!(snapshot.remaining_ns, 5);
        assert_eq!(snapshot.absolute_deadline_ns, 30);
        assert_eq!(snapshot.next_replenishment_ns, 30);
        assert_eq!(snapshot.deadline_misses, 0);
    }

    #[test_case]
    fn deadline_wakeup_cbs_preserves_safe_residual_budget() {
        let task = crate::task::new_user_task("deadline-wakeup-safe".to_string(), 0);
        {
            let mut state = task.deadline.lock();
            state.params = Some(implicit_deadline_params(5, 20));
            state.remaining_ns = 2;
            state.absolute_deadline_ns = 20;
            state.next_replenishment_ns = 20;
            state.cpu_id = 0;
        }

        assert!(!prepare_deadline_wakeup(&task, 10));
        let snapshot = task.deadline_snapshot().unwrap();
        assert_eq!(snapshot.remaining_ns, 2);
        assert_eq!(snapshot.absolute_deadline_ns, 20);
        assert_eq!(snapshot.next_replenishment_ns, 20);
        assert_eq!(snapshot.deadline_misses, 0);
    }

    #[test_case]
    fn deadline_wakeup_cbs_restarts_after_missed_periods() {
        let task = crate::task::new_user_task("deadline-wakeup-missed".to_string(), 0);
        {
            let mut state = task.deadline.lock();
            state.params = Some(implicit_deadline_params(5, 20));
            state.remaining_ns = 4;
            state.absolute_deadline_ns = 20;
            state.next_replenishment_ns = 20;
            state.cpu_id = 0;
        }

        assert!(prepare_deadline_wakeup(&task, 65));
        let snapshot = task.deadline_snapshot().unwrap();
        assert_eq!(snapshot.remaining_ns, 5);
        assert_eq!(snapshot.absolute_deadline_ns, 85);
        assert_eq!(snapshot.next_replenishment_ns, 85);
        assert_eq!(snapshot.deadline_misses, 3);
    }

    #[test_case]
    fn deadline_slice_refreshes_period_expired_between_pick_and_arm() {
        let task = crate::task::new_user_task("deadline-arm-boundary".to_string(), 0);
        {
            let mut state = task.deadline.lock();
            state.params = Some(implicit_deadline_params(5, 20));
            state.remaining_ns = 4;
            state.absolute_deadline_ns = 20;
            state.next_replenishment_ns = 20;
            state.cpu_id = 0;
            state.throttled = false;
        }

        let snapshot = deadline_snapshot_for_slice(&task, 21).unwrap();

        assert_eq!(snapshot.remaining_ns, 5);
        assert_eq!(snapshot.absolute_deadline_ns, 40);
        assert_eq!(snapshot.next_replenishment_ns, 40);
        assert_eq!(snapshot.deadline_misses, 1);
        assert!(!snapshot.throttled);
    }

    #[test_case]
    fn deadline_tasks_are_kept_out_of_the_fair_queue() {
        reset();
        register_online_cpu(0);
        let task = crate::task::new_user_task("deadline-queue".to_string(), 0);
        task.init();
        let task_id = register_task(task);
        let task = TaskPool::get_task(task_id).expect("registered deadline task missing");
        {
            let mut state = task.deadline.lock();
            state.params = Some(implicit_deadline_params(5, 20));
            state.remaining_ns = 5;
            state.absolute_deadline_ns = 20;
            state.next_replenishment_ns = 20;
            state.cpu_id = 0;
        }

        push_ready_task(0, task_id);
        assert!(deadline_queue(0).lock().entries.contains_key(&task_id));
        assert!(task.deadline_on_rq.load(Ordering::SeqCst));
        assert!(!fair_queue(0).lock().contains(&task_id));
        assert!(get_all_task_ids().contains(&task_id));

        remove_from_ready_queues(task_id);
        assert!(!deadline_queue(0).lock().entries.contains_key(&task_id));
        assert!(!task.deadline_on_rq.load(Ordering::SeqCst));
        assert!(!get_all_task_ids().contains(&task_id));
        release_task_deadline(&task);
    }

    #[test_case]
    fn deadline_nice_update_does_not_consume_or_reset_deadline_runtime() {
        reset();
        let task_id = register_task(crate::task::new_user_task("deadline-nice".to_string(), 0));
        let task = TaskPool::get_task(task_id).expect("registered deadline task missing");
        {
            let mut state = task.deadline.lock();
            state.params = Some(implicit_deadline_params(5, 20));
            state.remaining_ns = 5;
            state.cpu_id = 0;
        }
        task.exec_clock.start(123);

        update_task_nice(&task, -5);

        assert_eq!(task.nice(), -5);
        assert_eq!(task.exec_clock.started_at(), Some(123));
        assert_eq!(task.deadline.lock().remaining_ns, 5);
        release_task_deadline(&task);
    }

    #[test_case]
    fn test_deferred_reschedule_round_trip() {
        reset();
        assert!(!take_deferred_reschedule(0));
        defer_reschedule(0);
        assert!(take_deferred_reschedule(0));
        assert!(!take_deferred_reschedule(0));
        defer_reschedule(MAX_NUM_CPUS);
        assert!(!take_deferred_reschedule(MAX_NUM_CPUS));
    }

    #[test_case]
    fn test_reschedule_ipi_reservation_coalesces_until_acknowledged() {
        reset();

        assert!(reserve_reschedule_ipi(0));
        assert!(!reserve_reschedule_ipi(0));
        acknowledge_reschedule_ipi(0);
        assert!(reserve_reschedule_ipi(0));
        acknowledge_reschedule_ipi(0);
    }

    #[test_case]
    fn test_guest_timer_reschedule_defers_without_scheduling() {
        reset();
        slice_states()[0].lock().need_resched = true;

        assert!(consume_guest_timer_reschedule(0));
        assert!(take_deferred_reschedule(0));
        assert!(!consume_guest_timer_reschedule(0));
        assert!(!consume_guest_timer_reschedule(MAX_NUM_CPUS));
    }

    #[test_case]
    fn test_fork_trace_first_user_trap_is_tracked_per_task_and_cpu() {
        reset();
        let first_task = 100;
        let colliding_task = first_task + FORK_TRACE_ATOMIC_SLOTS;

        mark_fork_trace_task(first_task);
        mark_fork_trace_task(colliding_task);

        assert!(take_fork_trace_first_user_trap(0, first_task));
        assert!(!take_fork_trace_first_user_trap(0, first_task));
        assert!(take_fork_trace_first_user_trap(0, colliding_task));
        assert!(!take_fork_trace_first_user_trap(0, colliding_task));

        if MAX_NUM_CPUS > 1 {
            assert!(take_fork_trace_first_user_trap(1, first_task));
            assert!(!take_fork_trace_first_user_trap(1, first_task));
        }

        clear_fork_trace_task(first_task);
        clear_fork_trace_task(colliding_task);
        assert!(!take_fork_trace_first_user_trap(0, first_task));
        assert!(!take_fork_trace_first_user_trap(0, colliding_task));
    }

    #[test_case]
    fn test_scheduler_ready_gate_is_per_cpu_and_resettable() {
        reset();
        assert!(!scheduler_ready(0));
        assert!(!may_schedule_from_interrupt(0));
        assert!(!scheduler_ready(MAX_NUM_CPUS));
        assert!(!may_schedule_from_interrupt(MAX_NUM_CPUS));

        set_scheduler_ready(0, true);
        assert!(scheduler_ready(0));
        assert!(may_schedule_from_interrupt(0));

        if MAX_NUM_CPUS > 1 {
            assert!(!scheduler_ready(1));
            assert!(!may_schedule_from_interrupt(1));
        }

        reset();
        assert!(!scheduler_ready(0));
        assert!(!may_schedule_from_interrupt(0));
    }

    #[test_case]
    fn test_interrupt_schedule_gate_honors_preempt_count() {
        reset();
        set_scheduler_ready(0, true);
        assert!(may_schedule_from_interrupt(0));

        let preempt_guard = crate::sync::PreemptGuard::new();
        assert!(!may_schedule_from_interrupt(0));
        drop(preempt_guard);

        assert!(may_schedule_from_interrupt(0));
    }

    #[test_case]
    fn test_add_task() {
        reset();
        let task = Task::new("TestTask".to_string(), 1, TaskType::Kernel);
        add_task(task, 0);
        assert_eq!(FAIR_QUEUES[0].lock().len(), 1);
    }

    #[test_case]
    fn child_completion_event_is_queued_once_and_respects_notification_suppression() {
        use crate::ipc::event::{EventContent, ProcessControlType};
        reset();
        let parent_id = register_task(Task::new("parent".into(), 1, TaskType::User));
        let child_id = register_task(Task::new("child".into(), 1, TaskType::User));
        let parent = get_task_by_id(parent_id).unwrap();
        let child = get_task_by_id(child_id).unwrap();
        assert!(parent.adopt_registered_child(&child));
        child.set_state(TaskState::Zombie);
        finalize_zombie(child_id, Some(parent_id));
        finalize_zombie(child_id, Some(parent_id));
        let event = parent.event_queue.lock().dequeue().unwrap();
        assert!(matches!(
            event.content,
            EventContent::ProcessControl(ProcessControlType::ChildExit)
        ));
        assert!(parent.event_queue.lock().dequeue().is_none());
        let quiet_id = register_task(Task::new("quiet-child".into(), 1, TaskType::User));
        let quiet = get_task_by_id(quiet_id).unwrap();
        assert!(parent.adopt_registered_child(&quiet));
        quiet.parent_exit_event.store(false, Ordering::Release);
        quiet.set_state(TaskState::Zombie);
        finalize_zombie(quiet_id, Some(parent_id));
        assert!(parent.event_queue.lock().dequeue().is_none());
        drop(child);
        drop(quiet);
        drop(parent);
        reset();
    }
    #[test_case]
    fn test_finalize_zombie_wakes_parent_thread_when_parent_is_missing() {
        reset();

        let parent_id = register_task(Task::new("Parent".to_string(), 1, TaskType::Kernel));
        let mut sibling = Task::new("ParentSibling".to_string(), 1, TaskType::Kernel);
        sibling.set_thread_group_id(parent_id);
        let sibling_id = register_task(sibling);
        let child_id = register_task(Task::new("Child".to_string(), 1, TaskType::Kernel));

        let parent = get_task_by_id(parent_id).unwrap();
        let sibling = get_task_by_id(sibling_id).unwrap();
        let child = get_task_by_id(child_id).unwrap();
        assert!(parent.adopt_registered_child(&child));
        assert_eq!(child.get_parent_thread_group_id(), Some(parent_id));

        sibling.state.store(
            TaskState::Blocked(crate::task::BlockedType::Interruptible),
            Ordering::SeqCst,
        );
        mark_blocked(sibling_id);
        assert!(get_all_task_ids().contains(&sibling_id));

        cleanup_parent_waker(sibling_id);
        let sibling_waker = get_parent_waitpid_waker(sibling_id);
        assert_eq!(sibling_waker.pending_wake_count_for_test(), 0);

        parent.state.store(TaskState::Terminated, Ordering::SeqCst);
        drop(parent);
        complete_non_current_task_exit(parent_id);
        assert!(get_task_by_id(parent_id).is_none());
        assert_eq!(child.get_parent_thread_group_id(), Some(parent_id));

        finalize_zombie(child_id, Some(parent_id));

        assert_eq!(sibling_waker.pending_wake_count_for_test(), 1);
        cleanup_task_waker(child_id);
        cleanup_parent_waker(parent_id);
        cleanup_parent_waker(sibling_id);
    }

    #[test_case]
    fn test_current_task_guard_does_not_clone_pool_arc() {
        reset();
        let cpu_id = get_cpu().get_cpuid();
        let task_id = register_task(Task::new(
            "CurrentTaskRefPool".to_string(),
            1,
            TaskType::Kernel,
        ));
        let task = TaskPool::get_task(task_id).unwrap();
        task.state.store(TaskState::Running, Ordering::SeqCst);
        task.running_cpu.store(cpu_id, Ordering::SeqCst);
        set_current_task_id(cpu_id, Some(task_id));
        let strong_count = Arc::strong_count(&task);

        let current_task_ref = current_task(cpu_id).expect("current task must be local");
        assert_eq!(current_task_ref.get_id(), task_id);
        assert_eq!(Arc::strong_count(&task), strong_count);
        // Interrupt/syscall paths may look up their own task while another CPU
        // owns the pool lock. Local lookup must not reacquire that global lock.
        {
            let _pool_guard = get_task_pool().tasks.lock();
            let local = current_task(cpu_id).expect("local lookup must not lock the pool");
            assert_eq!(local.get_id(), task_id);
            assert_eq!(Arc::strong_count(&task), strong_count);
        }
        if MAX_NUM_CPUS > 1 {
            let remote_cpu_id = (cpu_id + 1) % MAX_NUM_CPUS;
            assert!(current_task(remote_cpu_id).is_none());
        }

        drop(current_task_ref);
        assert_eq!(Arc::strong_count(&task), strong_count);
        set_current_task_id(cpu_id, None);
        task.running_cpu.store(NO_CPU, Ordering::SeqCst);
    }

    #[test_case]
    fn unregistered_current_pointer_is_rejected_without_panicking() {
        reset();
        let cpu_id = get_cpu().get_cpuid();
        let task = Task::new("UnregisteredCurrent".to_string(), 1, TaskType::Kernel);
        CURRENT_TASK_PTRS[cpu_id].store(core::ptr::from_ref(&task) as *mut Task, Ordering::SeqCst);
        CURRENT_TASK_IDS[cpu_id].store(encode_task_id(Some(1)), Ordering::SeqCst);
        assert!(current_task(cpu_id).is_none());
        set_current_task_id(cpu_id, None);
        reset();
    }

    #[test_case]
    fn test_register_cpu_topology() {
        reset();
        register_cpu_topology(0, CpuCoreClass::Efficiency, 0).unwrap();
        let topology = cpu_topology(0).unwrap();
        assert_eq!(topology.cpu_id, 0);
        assert_eq!(topology.core_class, CpuCoreClass::Efficiency);
        assert_eq!(
            topology.capacity,
            CpuCoreClass::Efficiency.default_capacity()
        );
        assert_eq!(topology.domain_id, None);
        assert_eq!(topology.domain_cpus_mask, 0);
    }

    #[test_case]
    fn test_register_cpu_topology_domain() {
        reset();
        register_cpu_topology(0, CpuCoreClass::Efficiency, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Performance, 0).unwrap();
        register_cpu_topology(2, CpuCoreClass::Performance, 0).unwrap();
        register_online_cpu(0);
        register_online_cpu(1);
        register_online_cpu(2);

        register_cpu_topology_domain(0, 0xa).unwrap();
        register_cpu_topology_domain(2, 0xa).unwrap();
        register_cpu_topology_domain(1, 0xd).unwrap();

        let topology = cpu_topology(0).unwrap();
        assert_eq!(topology.domain_id, Some(0xa));
        assert_eq!(topology.domain_cpus_mask, 0b101);
        assert_eq!(cpu_topology_domain_online_mask(0xa), 0b101);
        assert_eq!(cpu_topology_domain_online_mask(0xd), 0b010);
        assert_eq!(online_cpu_mask(), 0b111);
    }

    #[test_case]
    fn test_online_cpu_mask_registration_is_idempotent() {
        reset();
        register_online_cpu(3);
        register_online_cpu(1);
        register_online_cpu(3);

        assert_eq!(online_cpu_mask(), 0b1010);
        assert_eq!(num_online_cpus(), 2);
        assert!(is_cpu_online(1));
        assert!(is_cpu_online(3));
        assert!(!is_cpu_online(0));
        assert!(!is_cpu_online(MAX_NUM_CPUS));

        let online_cpus: Vec<_> = online_cpu_ids().collect();
        assert_eq!(online_cpus.as_slice(), &[1, 3]);
    }

    #[test_case]
    fn test_select_cpu_for_performance_task_prefers_big_core() {
        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Efficiency, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Performance, 0).unwrap();

        let task = Task::new("PerfTask".to_string(), 1, TaskType::Kernel);
        task.set_core_preference(TaskCorePreference::Performance);

        assert_eq!(select_cpu_for_task(&task), 1);
    }

    #[test_case]
    fn test_select_cpu_for_efficiency_task_prefers_little_core_on_tie() {
        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Performance, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Efficiency, 0).unwrap();

        let task = Task::new("EffTask".to_string(), 1, TaskType::Kernel);
        task.set_core_preference(TaskCorePreference::Efficiency);

        assert_eq!(select_cpu_for_task(&task), 1);
    }

    #[test_case]
    fn test_select_cpu_for_light_any_task_prefers_efficiency_on_tie() {
        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Performance, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Efficiency, 0).unwrap();

        let task = Task::new("LightTask".to_string(), 1, TaskType::Kernel);

        assert_eq!(select_cpu_for_task(&task), 1);
    }

    #[test_case]
    fn test_select_cpu_for_requested_heavy_task_prefers_capacity() {
        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Efficiency, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Performance, 0).unwrap();

        let task = Task::new("HeavyTask".to_string(), 1, TaskType::Kernel);
        task.set_sched_util_min(SCHED_UTIL_SCALE).unwrap();

        assert_eq!(select_cpu_for_task(&task), 1);
    }

    #[test_case]
    fn test_enqueue_prefers_idle_cpu_over_requested_busy_cpu() {
        reset();
        register_online_cpu(0);
        register_synthetic_remote_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Balanced, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Balanced, 0).unwrap();

        let first_id = register_task(Task::new("FirstTask".to_string(), 1, TaskType::Kernel));
        enqueue_task(first_id, 0);
        assert!(fair_queue(0).lock().contains(&first_id));

        let second_id = register_task(Task::new("SecondTask".to_string(), 1, TaskType::Kernel));
        enqueue_task(second_id, 0);
        assert!(fair_queue(1).lock().contains(&second_id));
    }

    #[test_case]
    fn test_idle_cpu_steals_ready_task_from_busy_queue() {
        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Balanced, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Balanced, 0).unwrap();

        let task_id = register_task(Task::new("StealableTask".to_string(), 1, TaskType::Kernel));
        let task = TaskPool::get_task(task_id).unwrap();
        task.state.store(TaskState::Ready, Ordering::SeqCst);
        push_ready_task(0, task_id);

        assert_eq!(steal_ready_task_for_cpu(1, 20_000_000), Some(task_id));
        assert!(!fair_queue(0).lock().contains(&task_id));
        assert_eq!(task.running_cpu.load(Ordering::SeqCst), 1);
        assert_eq!(task.last_cpu.load(Ordering::SeqCst), 1);
        assert_eq!(task.sched_migration_count(), 1);

        let stats = scheduler_migration_stats();
        assert_eq!(stats.total, 0);
        assert_eq!(stats.work_steals, 1);
    }

    #[test_case]
    fn test_pinned_task_cannot_migrate_or_be_stolen() {
        if MAX_NUM_CPUS < 2 {
            return;
        }

        reset();
        let source_cpu = 0;
        let target_cpu = 1;
        register_online_cpu(source_cpu);
        register_online_cpu(target_cpu);
        register_cpu_topology(source_cpu, CpuCoreClass::Balanced, 0).unwrap();
        register_cpu_topology(target_cpu, CpuCoreClass::Balanced, 0).unwrap();

        let task = Task::new("PinnedTask".to_string(), 1, TaskType::Kernel);
        task.set_pinned_cpu(Some(source_cpu));
        let task_id = register_task(task);
        let task = TaskPool::get_task(task_id).unwrap();
        task.state.store(TaskState::Ready, Ordering::SeqCst);
        push_ready_task(source_cpu, task_id);

        assert_eq!(
            normalize_wake_cpu_for_task(&task, target_cpu, 20_000_000),
            Some(source_cpu)
        );
        assert_eq!(
            migration_target_for_task(&task, source_cpu, 20_000_000, false),
            None
        );
        assert_eq!(steal_ready_task_for_cpu(target_cpu, 20_000_000), None);
        assert!(fair_queue(source_cpu).lock().contains(&task_id));
    }

    #[test_case]
    fn test_new_pin_forces_switch_and_pinned_requeue_target() {
        if MAX_NUM_CPUS < 2 {
            return;
        }

        reset();
        let source_cpu = 0;
        let target_cpu = 1;
        register_online_cpu(source_cpu);
        register_online_cpu(target_cpu);
        let task = Task::new("RepinnedTask".to_string(), 1, TaskType::Kernel);
        task.set_pinned_cpu(Some(target_cpu));

        assert!(current_task_must_switch(&task, source_cpu, 20_000_000));
        assert_eq!(
            runnable_requeue_target(&task, source_cpu, 20_000_000, false),
            target_cpu
        );
    }

    #[test_case]
    fn test_multi_cpu_affinity_constrains_placement_and_requeue() {
        if MAX_NUM_CPUS < 3 {
            return;
        }

        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_online_cpu(2);
        let task = Task::new("MaskedTask".to_string(), 1, TaskType::Kernel);
        task.set_cpu_affinity_mask((1 << 1) | (1 << 2));

        let selected = select_cpu_for_task(&task);
        assert!(selected == 1 || selected == 2);
        assert!(current_task_must_switch(&task, 0, 20_000_000));
        let target = runnable_requeue_target(&task, 0, 20_000_000, false);
        assert!(target == 1 || target == 2);
        assert!(!task_can_run_on_cpu(&task, 0, 20_000_000));
        assert!(task_can_run_on_cpu(&task, target, 20_000_000));
    }

    #[test_case]
    fn test_post_claim_affinity_change_requeues_disallowed_task() {
        if MAX_NUM_CPUS < 2 {
            return;
        }

        reset();
        register_online_cpu(0);
        register_synthetic_remote_cpu(1);
        let task_id = register_task(Task::new("ClaimRaceTask".to_string(), 1, TaskType::Kernel));
        let task = TaskPool::get_task(task_id).unwrap();
        task.state.store(TaskState::Ready, Ordering::SeqCst);
        assert!(try_claim_ready_task(&task, 0));

        task.set_cpu_affinity_mask(1 << 1);
        assert!(reject_disallowed_claim(&task, 0, 20_000_000));
        assert_eq!(task.running_cpu.load(Ordering::SeqCst), NO_CPU);
        assert_eq!(task.state.load(Ordering::SeqCst), TaskState::Ready);
        assert!(fair_queue(1).lock().contains(&task_id));
    }

    #[test_case]
    fn test_wake_target_normalizes_offline_request() {
        reset();
        let local_cpu = get_cpu().get_cpuid();
        register_online_cpu(local_cpu);

        let task_id = register_task(Task::new("WakeTargetTask".to_string(), 1, TaskType::Kernel));
        let task = TaskPool::get_task(task_id).unwrap();
        task.state.store(
            TaskState::Blocked(crate::task::BlockedType::Interruptible),
            Ordering::SeqCst,
        );
        mark_blocked(task_id);

        assert_eq!(
            normalize_wake_cpu_for_task(&task, MAX_NUM_CPUS, 20_000_000),
            Some(local_cpu)
        );
        assert!(wake_task_on(task_id, MAX_NUM_CPUS));
        assert_eq!(task.state.load(Ordering::SeqCst), TaskState::Ready);
        assert!(fair_queue(local_cpu).lock().contains(&task_id));
        assert_eq!(task.last_cpu.load(Ordering::SeqCst), local_cpu);
    }

    #[test_case]
    fn test_wake_publishes_remote_queued_cpu() {
        if MAX_NUM_CPUS < 2 {
            return;
        }

        reset();
        register_online_cpu(0);
        register_synthetic_remote_cpu(1);
        let new_task = Task::new("RemoteWakeTask".to_string(), 1, TaskType::Kernel);
        new_task.set_pinned_cpu(Some(1));
        let task_id = register_task(new_task);
        let task = TaskPool::get_task(task_id).unwrap();
        task.state.store(
            TaskState::Blocked(crate::task::BlockedType::Interruptible),
            Ordering::SeqCst,
        );
        mark_blocked(task_id);

        assert!(wake_task_on(task_id, 1));
        assert!(fair_queue(1).lock().contains(&task_id));
        assert_eq!(task.last_cpu.load(Ordering::SeqCst), 1);
    }

    #[test_case]
    fn test_work_stealing_and_migration_are_enabled() {
        assert!(!DIAGNOSTIC_DISABLE_IDLE_WORK_STEALING);
        assert!(!DIAGNOSTIC_DISABLE_TASK_MIGRATION);
    }

    #[test_case]
    fn test_idle_cpu_does_not_steal_recently_migrated_task() {
        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Balanced, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Balanced, 0).unwrap();

        let task_id = register_task(Task::new("CoolingTask".to_string(), 1, TaskType::Kernel));
        let task = TaskPool::get_task(task_id).unwrap();
        task.state.store(TaskState::Ready, Ordering::SeqCst);
        task.mark_sched_migrated(10_000_000);
        push_ready_task(0, task_id);

        assert_eq!(steal_ready_task_for_cpu(1, 20_000_000), None);
        assert!(fair_queue(0).lock().contains(&task_id));

        let stats = scheduler_migration_stats();
        assert_eq!(stats.total, 0);
        assert_eq!(stats.work_steals, 0);
        assert_eq!(stats.cooldown_skips, 0);
    }

    #[test_case]
    fn test_migration_target_promotes_over_capacity_task() {
        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Efficiency, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Performance, 0).unwrap();

        let task = Task::new("MigratingTask".to_string(), 1, TaskType::Kernel);
        task.set_sched_util_min(SCHED_UTIL_SCALE).unwrap();

        assert_eq!(
            migration_target_for_task(&task, 0, 20_000_000, false),
            Some(1)
        );
    }

    #[test_case]
    fn test_migration_cooldown_skip_counts_when_target_exists() {
        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Efficiency, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Performance, 0).unwrap();

        let task = Task::new("CoolingPromotionTask".to_string(), 1, TaskType::Kernel);
        task.set_sched_util_min(SCHED_UTIL_SCALE).unwrap();
        task.mark_sched_migrated(10_000_000);

        assert_eq!(migration_target_for_task(&task, 0, 20_000_000, true), None);
        assert_eq!(scheduler_migration_stats().cooldown_skips, 1);
    }

    #[test_case]
    fn test_migration_target_demotes_low_util_task() {
        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Performance, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Efficiency, 0).unwrap();

        let task = Task::new("LowUtilTask".to_string(), 1, TaskType::Kernel);

        assert_eq!(migration_target_for_task(&task, 0, 10_000_000, false), None);
        assert_eq!(task.sched_low_util_since_ns(), 10_000_000);
        assert_eq!(
            migration_target_for_task(&task, 0, 10_000_000 + SCHED_DEMOTION_SUSTAIN_NS - 1, false),
            None
        );
        assert_eq!(
            migration_target_for_task(&task, 0, 10_000_000 + SCHED_DEMOTION_SUSTAIN_NS, false),
            Some(1)
        );
    }

    #[test_case]
    fn test_migration_target_balances_within_topology_domain() {
        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Performance, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Performance, 0).unwrap();
        register_cpu_topology_domain(0, 0xd).unwrap();
        register_cpu_topology_domain(1, 0xd).unwrap();

        let resident_id = register_task(Task::new("ResidentTask".to_string(), 1, TaskType::Kernel));
        let resident = TaskPool::get_task(resident_id).unwrap();
        resident.state.store(TaskState::Running, Ordering::SeqCst);
        resident.running_cpu.store(0, Ordering::SeqCst);
        set_current_task_id(0, Some(resident_id));

        let migrating_id = register_task(Task::new("PackedTask".to_string(), 1, TaskType::Kernel));
        let migrating = TaskPool::get_task(migrating_id).unwrap();
        migrating.state.store(TaskState::Ready, Ordering::SeqCst);

        assert_eq!(
            migration_target_for_task(&migrating, 0, 20_000_000, false),
            Some(1)
        );
    }

    #[test_case]
    fn test_migration_target_keeps_single_task_local() {
        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Performance, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Performance, 0).unwrap();
        register_cpu_topology_domain(0, 0xd).unwrap();
        register_cpu_topology_domain(1, 0xd).unwrap();

        let task_id = register_task(Task::new("SingleTask".to_string(), 1, TaskType::Kernel));
        let task = TaskPool::get_task(task_id).unwrap();
        task.state.store(TaskState::Running, Ordering::SeqCst);
        task.running_cpu.store(0, Ordering::SeqCst);
        set_current_task_id(0, Some(task_id));

        assert_eq!(migration_target_for_task(&task, 0, 20_000_000, false), None);
    }

    #[test_case]
    fn test_lateral_balance_stays_inside_topology_domain() {
        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Performance, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Performance, 0).unwrap();
        register_cpu_topology_domain(0, 0xd).unwrap();
        register_cpu_topology_domain(1, 0xe).unwrap();

        let resident_id =
            register_task(Task::new("DomainResident".to_string(), 1, TaskType::Kernel));
        let resident = TaskPool::get_task(resident_id).unwrap();
        resident.state.store(TaskState::Running, Ordering::SeqCst);
        resident.running_cpu.store(0, Ordering::SeqCst);
        set_current_task_id(0, Some(resident_id));

        let migrating_id =
            register_task(Task::new("DomainPinned".to_string(), 1, TaskType::Kernel));
        let migrating = TaskPool::get_task(migrating_id).unwrap();
        migrating.state.store(TaskState::Ready, Ordering::SeqCst);

        assert_eq!(
            migration_target_for_task(&migrating, 0, 20_000_000, false),
            None
        );
    }

    #[test_case]
    fn test_migration_demotion_tracking_resets_without_lower_target() {
        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Performance, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Efficiency, 0).unwrap();

        let task = Task::new("DemotionResetTask".to_string(), 1, TaskType::Kernel);

        assert_eq!(migration_target_for_task(&task, 0, 10_000_000, false), None);
        assert_eq!(task.sched_low_util_since_ns(), 10_000_000);

        task.set_sched_util_min(SCHED_UTIL_SCALE).unwrap();
        assert_eq!(migration_target_for_task(&task, 0, 20_000_000, false), None);
        assert_eq!(task.sched_low_util_since_ns(), 0);

        task.set_sched_util_min(0).unwrap();
        assert_eq!(
            migration_target_for_task(&task, 0, 10_000_000 + SCHED_DEMOTION_SUSTAIN_NS, false),
            None
        );
    }

    #[test_case]
    fn test_migration_cooldown_skip_requires_target_cpu() {
        reset();
        register_online_cpu(0);
        register_online_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Balanced, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Balanced, 0).unwrap();

        let task = Task::new("NoTargetTask".to_string(), 1, TaskType::Kernel);
        task.mark_sched_migrated(10_000_000);

        assert_eq!(migration_target_for_task(&task, 0, 20_000_000, true), None);
        assert_eq!(scheduler_migration_stats().cooldown_skips, 0);
    }

    #[test_case]
    fn test_deferred_release_migrates_ready_task() {
        reset();
        register_online_cpu(0);
        register_synthetic_remote_cpu(1);
        register_cpu_topology(0, CpuCoreClass::Efficiency, 0).unwrap();
        register_cpu_topology(1, CpuCoreClass::Performance, 0).unwrap();

        let task_id = register_task(Task::new(
            "DeferredMigrationTask".to_string(),
            1,
            TaskType::Kernel,
        ));
        let task = TaskPool::get_task(task_id).unwrap();
        task.set_sched_util_min(SCHED_UTIL_SCALE).unwrap();
        task.state.store(TaskState::Ready, Ordering::SeqCst);
        task.running_cpu.store(0, Ordering::SeqCst);
        SCHEDULE_PREV_TASK[0].store(task_id, Ordering::SeqCst);

        release_deferred_prev(0);

        assert_eq!(task.running_cpu.load(Ordering::SeqCst), NO_CPU);
        assert_eq!(task.last_cpu.load(Ordering::SeqCst), 1);
        assert!(fair_queue(1).lock().contains(&task_id));
        assert_eq!(task.sched_migration_count(), 1);
        let stats = scheduler_migration_stats();
        assert_eq!(stats.total, 1);
        assert_eq!(stats.promotions, 1);
    }

    #[test_case]
    fn wake_before_context_save_stays_on_the_owner_cpu() {
        reset();
        let owner = get_cpu().get_cpuid();
        let remote = if owner == 0 { 1 } else { 0 };
        register_online_cpu(owner);
        register_online_cpu(remote);
        let id = register_task(Task::new(
            "WakeBeforeContextSave".to_string(),
            1,
            TaskType::Kernel,
        ));
        let task = TaskPool::get_task(id).unwrap();
        task.state.store(
            TaskState::Blocked(crate::task::BlockedType::Interruptible),
            Ordering::SeqCst,
        );
        task.running_cpu.store(owner, Ordering::SeqCst);
        mark_blocked(id);
        assert!(wake_task_on(id, remote));
        assert!(fair_queue(owner).lock().contains(&id));
        assert!(!fair_queue(remote).lock().contains(&id));
        assert_eq!(task.last_cpu.load(Ordering::SeqCst), owner);
        assert!(!try_claim_ready_task(&task, remote));
        // The saved context becomes claimable only after switch-out completes.
        task.running_cpu.store(NO_CPU, Ordering::SeqCst);
        assert_eq!(context_safe_wake_cpu(&task, remote, get_time_ns()), remote);
        assert!(remove_ready_task_from_cpu(owner, id));
        assert!(try_claim_ready_task(&task, owner));
        task.running_cpu.store(NO_CPU, Ordering::SeqCst);
        drop(task);
        reset();
    }

    #[test_case]
    fn context_owner_wakeup_respects_changed_affinity() {
        reset();
        let owner = get_cpu().get_cpuid();
        let remote = if owner == 0 { 1 } else { 0 };
        register_online_cpu(owner);
        register_online_cpu(remote);
        let task = Task::new("WakeAffinity".to_string(), 1, TaskType::Kernel);
        task.running_cpu.store(owner, Ordering::SeqCst);
        task.set_pinned_cpu(Some(remote));
        assert_eq!(context_safe_wake_cpu(&task, remote, get_time_ns()), remote);
        reset();
    }

    #[test_case]
    fn test_blocked_switch_out_releases_ownership_before_wake_and_reclaim() {
        reset();
        let cpu_id = get_cpu().get_cpuid();
        register_online_cpu(cpu_id);

        let blocked_id = register_task(Task::new(
            "BlockedSwitchOutTask".to_string(),
            1,
            TaskType::Kernel,
        ));
        let blocked = TaskPool::get_task(blocked_id).unwrap();
        blocked.state.store(
            TaskState::Blocked(crate::task::BlockedType::Interruptible),
            Ordering::SeqCst,
        );
        blocked.running_cpu.store(cpu_id, Ordering::SeqCst);
        set_current_task_id(cpu_id, Some(blocked_id));

        let next_id = register_task(Task::new(
            "BlockedSwitchOutNext".to_string(),
            1,
            TaskType::Kernel,
        ));
        let next = TaskPool::get_task(next_id).unwrap();
        next.state.store(TaskState::Ready, Ordering::SeqCst);
        push_ready_task(cpu_id, next_id);

        assert_eq!(pick_next(get_cpu()), (Some(blocked_id), Some(next_id)));
        assert_eq!(
            SCHEDULE_PREV_TASK[cpu_id].load(Ordering::SeqCst),
            blocked_id
        );
        assert_eq!(blocked.running_cpu.load(Ordering::SeqCst), cpu_id);

        release_deferred_prev(cpu_id);
        assert_eq!(blocked.running_cpu.load(Ordering::SeqCst), NO_CPU);
        assert_eq!(
            blocked.state.load(Ordering::SeqCst),
            TaskState::Blocked(crate::task::BlockedType::Interruptible)
        );
        assert!(!fair_queue(cpu_id).lock().contains(&blocked_id));

        assert!(wake_task(blocked_id));
        assert!(remove_ready_task_from_cpu(cpu_id, blocked_id));
        assert!(try_claim_ready_task(&blocked, cpu_id));
        assert_eq!(blocked.running_cpu.load(Ordering::SeqCst), cpu_id);

        set_current_task_id(cpu_id, None);
        blocked.running_cpu.store(NO_CPU, Ordering::SeqCst);
        next.running_cpu.store(NO_CPU, Ordering::SeqCst);
        drop(blocked);
        drop(next);
        reset();
    }

    #[test_case]
    fn test_deferred_release_reaps_terminated_task_after_lookup_drop() {
        reset();
        register_online_cpu(0);

        let task_id = register_task(Task::new(
            "DetachedThreadTask".to_string(),
            1,
            TaskType::Kernel,
        ));
        let task = TaskPool::get_task(task_id).unwrap();
        task.state.store(TaskState::Terminated, Ordering::SeqCst);
        task.running_cpu.store(0, Ordering::SeqCst);
        SCHEDULE_PREV_TASK[0].store(task_id, Ordering::SeqCst);

        release_deferred_prev(0);

        assert!(TaskPool::get_task(task_id).is_none());
        assert_eq!(get_task_pool().retired_tasks.lock().len(), 1);

        drop(task);
        assert_eq!(get_task_pool().reap_retired_tasks_for_test(), 1);
        assert!(get_task_pool().retired_tasks.lock().is_empty());
    }

    #[test_case]
    fn test_unreaped_zombie_releases_vm_without_consuming_exit_status() {
        reset();
        let mut task = crate::task::new_user_task("UnreapedVm".to_string(), 0);
        task.init();
        task.allocate_data_pages(0x4000, 1).unwrap();
        let id = register_task(task);
        let task = TaskPool::get_task(id).unwrap();
        task.set_exit_status(73);
        task.state.store(TaskState::Zombie, Ordering::SeqCst);
        assert!(!get_task_pool().reap_exited_memory_maps());
        assert_eq!(task.vm_manager.memmap_len(), 0);
        assert_eq!(task.get_state(), TaskState::Zombie);
        assert!(TaskPool::get_task(id).is_some());
        assert_eq!(task.get_exit_status(), Some(73));
    }

    #[test_case]
    fn test_unreaped_vm_waits_for_shared_owner_cpu_release() {
        reset();
        let mut leader = crate::task::new_user_task("UnreapedLeader".to_string(), 0);
        leader.init();
        leader.allocate_data_pages(0x4000, 1).unwrap();
        let mut flags = crate::task::CloneFlags::new();
        flags.set(crate::task::CloneFlagsDef::Vm);
        flags.set(crate::task::CloneFlagsDef::Thread);
        let worker = leader.clone_task(flags).unwrap();
        let leader_id = register_task(leader);
        let worker_id = register_task(worker);
        let leader = TaskPool::get_task(leader_id).unwrap();
        let worker = TaskPool::get_task(worker_id).unwrap();
        leader.state.store(TaskState::Zombie, Ordering::SeqCst);
        worker.state.store(TaskState::Terminated, Ordering::SeqCst);
        worker.running_cpu.store(1, Ordering::SeqCst);
        assert!(get_task_pool().reap_exited_memory_maps());
        assert!(leader.vm_manager.memmap_len() > 0);
        worker.running_cpu.store(NO_CPU, Ordering::SeqCst);
        // A retained lookup must not defer VM cleanup until Task destruction.
        assert!(get_task_pool().remove_task(worker_id));
        assert!(!get_task_pool().reap_exited_memory_maps());
        assert_eq!(leader.vm_manager.memmap_len(), 0);
        assert_eq!(worker.vm_manager.memmap_len(), 0);
    }

    #[test_case]
    fn test_unreaped_vm_preserves_live_and_non_task_owners() {
        reset();
        let mut leader = crate::task::new_user_task("SharedVmExit".to_string(), 0);
        leader.init();
        leader.allocate_data_pages(0x4000, 1).unwrap();
        let mut flags = crate::task::CloneFlags::new();
        flags.set(crate::task::CloneFlagsDef::Vm); // Deliberately another TGID.
        let child = leader.clone_task(flags).unwrap();
        let leader_id = register_task(leader);
        let child_id = register_task(child);
        let leader = TaskPool::get_task(leader_id).unwrap();
        let child = TaskPool::get_task(child_id).unwrap();
        leader.state.store(TaskState::Zombie, Ordering::SeqCst);
        child.state.store(TaskState::Ready, Ordering::SeqCst);
        assert!(!get_task_pool().reap_exited_memory_maps());
        assert!(leader.vm_manager.memmap_len() > 0);
        let external = leader.vm_manager.clone();
        child.state.store(TaskState::Zombie, Ordering::SeqCst);
        assert!(get_task_pool().reap_exited_memory_maps());
        assert!(external.memmap_len() > 0);
        drop(external);
        assert!(!get_task_pool().reap_exited_memory_maps());
        assert_eq!(leader.vm_manager.memmap_len(), 0);
        assert_eq!(child.get_state(), TaskState::Zombie);
    }

    #[test_case]
    fn test_failed_ready_claim_retires_concurrently_terminated_task() {
        reset();

        let task_id = register_task(Task::new(
            "ClaimExitRaceTask".to_string(),
            1,
            TaskType::Kernel,
        ));
        let task = TaskPool::get_task(task_id).unwrap();
        task.state.store(TaskState::Terminated, Ordering::SeqCst);

        assert!(!try_claim_ready_task(&task, 0));
        assert_eq!(task.running_cpu.load(Ordering::SeqCst), NO_CPU);
        assert!(TaskPool::get_task(task_id).is_none());
        assert_eq!(get_task_pool().retired_tasks.lock().len(), 1);

        drop(task);
        assert_eq!(get_task_pool().reap_retired_tasks_for_test(), 1);
        assert!(get_task_pool().retired_tasks.lock().is_empty());
    }

    #[test_case]
    fn test_retirement_waits_for_outstanding_lookup_handle() {
        reset();

        let task_id = register_task(Task::new("RetiredTask".to_string(), 1, TaskType::Kernel));
        let lookup_handle = TaskPool::get_task(task_id).unwrap();
        lookup_handle
            .state
            .store(TaskState::Terminated, Ordering::SeqCst);

        let task_pool = get_task_pool();
        assert!(task_pool.remove_task(task_id));
        assert!(TaskPool::get_task(task_id).is_none());
        assert_eq!(task_pool.retired_tasks.lock().len(), 1);
        assert_eq!(task_pool.reap_retired_tasks_for_test(), 0);

        drop(lookup_handle);
        assert_eq!(task_pool.reap_retired_tasks_for_test(), 1);
        assert!(task_pool.retired_tasks.lock().is_empty());
    }

    #[test_case]
    fn test_user_ids_remain_stable_beyond_previous_lifetime_limit() {
        reset();

        let kernel_id = register_task(Task::new(
            "EarlyKernelTask".to_string(),
            1,
            TaskType::Kernel,
        ));
        assert_eq!(kernel_id, usize::MAX - 1);

        let task_pool = get_task_pool();
        let capacity = task_pool.tasks.lock().limits.max_user;
        for expected_id in 1..=(capacity + 1) {
            let task_id = register_task(Task::new(
                "SequentialUserTask".to_string(),
                1,
                TaskType::User,
            ));
            assert_eq!(task_id, expected_id);
            let task = TaskPool::get_task(task_id).unwrap();
            task.state.store(TaskState::Terminated, Ordering::SeqCst);
            drop(task);
            assert!(task_pool.remove_task(task_id));
            assert_eq!(task_pool.reap_retired_tasks_for_test(), 1);
        }

        let kernel_task = TaskPool::get_task(kernel_id).unwrap();
        kernel_task
            .state
            .store(TaskState::Terminated, Ordering::SeqCst);
        drop(kernel_task);
        assert!(task_pool.remove_task(kernel_id));
        assert_eq!(task_pool.reap_retired_tasks_for_test(), 1);
    }

    #[test_case]
    fn test_retired_task_id_never_aliases_new_task_or_namespace_mapping() {
        reset();

        let task_pool = get_task_pool();
        let old_id = register_task(Task::new("OldStableId".to_string(), 1, TaskType::User));
        let old_task = TaskPool::get_task(old_id).unwrap();
        let namespace = old_task.get_namespace();
        let namespace_id = old_task.get_namespace_id();
        old_task
            .state
            .store(TaskState::Terminated, Ordering::SeqCst);
        drop(old_task);
        assert!(task_pool.remove_task(old_id));
        assert_eq!(task_pool.reap_retired_tasks_for_test(), 1);

        let new_id = register_task(Task::new("NewStableId".to_string(), 1, TaskType::User));
        assert_ne!(old_id, new_id);
        assert!(TaskPool::get_task(old_id).is_none());
        assert!(TaskPool::get_task(new_id).is_some());
        assert_eq!(namespace.resolve_global_id(namespace_id), None);
        assert_eq!(namespace.resolve_local_id(old_id), None);
    }

    #[test_case]
    fn test_user_active_capacity_is_reclaimed_without_reusing_ids() {
        reset();

        let task_pool = get_task_pool();
        let mut ids = Vec::new();
        let capacity = task_pool.tasks.lock().limits.max_user;
        for _ in 0..capacity {
            ids.push(register_task(Task::new(
                "CapacityUserTask".to_string(),
                1,
                TaskType::User,
            )));
        }
        assert!(
            try_register_task(Task::new("OverflowUserTask".to_string(), 1, TaskType::User))
                .is_err()
        );

        let removed_id = ids.remove(0);
        let removed_task = TaskPool::get_task(removed_id).unwrap();
        removed_task
            .state
            .store(TaskState::Terminated, Ordering::SeqCst);
        drop(removed_task);
        assert!(task_pool.remove_task(removed_id));
        assert_eq!(task_pool.reap_retired_tasks_for_test(), 1);

        let replacement_id = register_task(Task::new(
            "ReplacementUserTask".to_string(),
            1,
            TaskType::User,
        ));
        assert!(replacement_id > removed_id);
        ids.push(replacement_id);

        for task_id in ids {
            let task = TaskPool::get_task(task_id).unwrap();
            task.state.store(TaskState::Terminated, Ordering::SeqCst);
            drop(task);
            assert!(task_pool.remove_task(task_id));
        }
        assert_eq!(task_pool.reap_retired_tasks_for_test(), capacity);
    }

    #[test_case]
    fn task_capacity_updates_preserve_live_reservations_on_failure() {
        reset();
        let before = task_capacity_snapshot();
        let limits = super::super::task_capacity::TaskLimits {
            max_user: 2,
            max_kernel: 2,
            stack_bytes: (before.used_stack_slots + 5) * crate::environment::TASK_KERNEL_STACK_SIZE,
        };
        configure_task_capacity(limits).unwrap();
        let first = register_task(Task::new("capacity-first".into(), 1, TaskType::User));
        let second = register_task(Task::new("capacity-second".into(), 1, TaskType::User));
        assert!(
            try_register_task(Task::new("capacity-overflow".into(), 1, TaskType::User)).is_err()
        );
        assert!(
            configure_task_capacity(super::super::task_capacity::TaskLimits {
                max_user: 1,
                ..limits
            })
            .is_err()
        );
        assert_eq!(task_capacity_snapshot().limits, limits);
        for id in [first, second] {
            let task = get_task_by_id(id).unwrap();
            task.set_state(TaskState::Terminated);
            drop(task);
            assert!(get_task_pool().remove_task(id));
        }
        get_task_pool().reap_retired_tasks_for_test();
        reset();
        assert_eq!(task_capacity_snapshot().limits, before.limits);
    }
}

#[cfg(test)]
mod fair_tests {
    use super::*;

    fn key(deadline: u64, vruntime: u64, task_id: usize) -> FairKey {
        FairKey::new(deadline, vruntime, task_id)
    }

    fn insert_at(q: &mut FairQueue, task_id: usize, vruntime: u64, deadline: u64, weight: u32) {
        q.insert(task_id, key(deadline, vruntime, task_id), vruntime, weight);
    }

    #[test_case]
    fn sched_period_uses_latency_when_runners_fit() {
        // 5ms / 0.75ms = 6.66, so up to 6 runners stay inside the latency
        // target and the period equals SCHED_LATENCY_NS.
        assert_eq!(sched_period(1), SCHED_LATENCY_NS);
        assert_eq!(sched_period(6), SCHED_LATENCY_NS);
    }

    #[test_case]
    fn sched_period_grows_with_runner_count() {
        // 7 runners at 0.75 ms each exceeds 5 ms, so the period grows to
        // nr_running * SCHED_MIN_GRANULARITY_NS.
        assert_eq!(sched_period(7), 7 * SCHED_MIN_GRANULARITY_NS);
    }

    #[test_case]
    fn calc_delta_fair_scales_by_weight_ratio() {
        // delta * NICE_0_LOAD / weight; heavier weight => slower virtual time.
        assert_eq!(calc_delta_fair(1_000_000, NICE_0_LOAD), 1_000_000);
        // nice -5 weight 3121 vs nice 0 weight 1024: ratio ~3.05x slower
        let heavy = calc_delta_fair(1_000_000, 3121);
        let normal = calc_delta_fair(1_000_000, NICE_0_LOAD);
        assert!(heavy * 3 < normal);
        assert!(heavy * 4 > normal);
    }

    #[test_case]
    fn calc_delta_fair_handles_zero_weight() {
        // A zero weight must not divide by zero; fall back to real time.
        assert_eq!(calc_delta_fair(1_000, 0), 1_000);
    }

    #[test_case]
    fn sched_slice_proportional_to_weight() {
        // Two tasks of weight 1024 each on a queue whose total weight is 2048
        // each get half the period.
        let period = sched_period(2);
        let slice = sched_slice(period, 1024, 2048);
        assert_eq!(slice, period / 2);
    }

    #[test_case]
    fn sched_slice_clamps_to_min_granularity() {
        // A vanishingly-small weight must still receive at least
        // SCHED_MIN_GRANULARITY_NS so it is not starved of runnable time.
        let period = sched_period(2);
        let slice = sched_slice(period, 1, 1_000_000);
        assert_eq!(slice, SCHED_MIN_GRANULARITY_NS);
    }

    #[test_case]
    fn fair_deadline_is_vruntime_plus_virtual_slice() {
        // deadline = vruntime + slice * NICE_0_LOAD / weight.
        let deadline = fair_deadline(1_000, 1_000_000, NICE_0_LOAD);
        assert_eq!(deadline, 1_000 + 1_000_000);
    }

    #[test_case]
    fn partial_request_preserves_virtual_deadline() {
        let deadline = 1_000_000;
        assert_eq!(
            renew_deadline_if_consumed(500_000, deadline, 1_000_000, NICE_0_LOAD),
            deadline
        );
    }

    #[test_case]
    fn consumed_request_renews_virtual_deadline() {
        assert_eq!(
            renew_deadline_if_consumed(1_000_000, 1_000_000, 1_000_000, NICE_0_LOAD),
            2_000_000
        );
    }

    #[test_case]
    fn partial_request_timer_uses_remaining_wall_time() {
        assert_eq!(
            fair_slice_remaining_ns(500_000, 1_000_000, 1_000_000, NICE_0_LOAD),
            500_000
        );
        assert_eq!(fair_slice_remaining_ns(500, 1_500, 5_000, 3072), 3_000);
    }

    #[test_case]
    fn expired_request_timer_falls_back_to_full_slice() {
        assert_eq!(
            fair_slice_remaining_ns(1_000_000, 1_000_000, 750_000, NICE_0_LOAD),
            750_000
        );
    }

    #[test_case]
    fn new_entity_inherits_queue_average_vruntime() {
        let mut q = FairQueue::new();
        insert_at(&mut q, 1, 100, 200, NICE_0_LOAD);
        insert_at(&mut q, 2, 300, 400, NICE_0_LOAD);
        let mut task = Task::new("NewFairTask".to_string(), 1, crate::task::TaskType::Kernel);
        task.set_id(3);

        let expected_avg = q.avg_vruntime();
        let placed = place_entity(&task, &q, PlaceMode::New);

        assert_eq!(placed.vruntime, expected_avg);
        assert_eq!(task.sched_vruntime(), expected_avg);
    }

    #[test_case]
    fn migrating_entity_is_normalized_to_destination_floor() {
        let mut q = FairQueue::new();
        insert_at(&mut q, 1, 500, 600, NICE_0_LOAD);
        let mut task = Task::new(
            "MigratingFairTask".to_string(),
            1,
            crate::task::TaskType::Kernel,
        );
        task.set_id(2);
        task.fair_request.update(|request| request.vruntime = 100);

        let placed = place_entity(&task, &q, PlaceMode::Migrate);

        assert_eq!(placed.vruntime, q.min_vruntime);
        assert_eq!(task.sched_vruntime(), q.min_vruntime);
    }

    #[test_case]
    fn local_preemption_preserves_unconsumed_request() {
        let q = FairQueue::new();
        let mut task = Task::new(
            "PreemptedFairTask".to_string(),
            1,
            crate::task::TaskType::Kernel,
        );
        task.set_id(1);
        task.fair_request.update(|request| request.vruntime = 100);
        task.fair_request.update(|request| {
            request.slice_ns = 1_000;
            request.deadline = 1_100;
        });

        let placed = place_entity(&task, &q, PlaceMode::LocalPreempt);

        assert_eq!(placed.vruntime, 100);
        assert_eq!(placed.deadline, 1_100);
        assert_eq!(task.sched_slice_ns(), 1_000);
    }

    #[test_case]
    fn empty_queue_picks_none() {
        let q = FairQueue::new();
        assert!(q.pick_eligible_min_deadline().is_none());
        assert!(q.is_empty());
        assert_eq!(q.avg_vruntime(), 0);
    }

    #[test_case]
    fn single_entity_is_always_eligible() {
        let mut q = FairQueue::new();
        insert_at(
            &mut q,
            1,
            /* vruntime */ 100,
            /* deadline */ 200,
            NICE_0_LOAD,
        );
        let picked = q
            .pick_eligible_min_deadline()
            .expect("single task eligible");
        assert_eq!(picked.task_id, 1);
    }

    #[test_case]
    fn pick_returns_smallest_deadline_among_eligible() {
        let mut q = FairQueue::new();
        // Two tasks at vruntime 100, eligible by construction. Their
        // deadlines differ; the smaller-deadline one must be picked first.
        insert_at(&mut q, 1, 100, 300, NICE_0_LOAD);
        insert_at(&mut q, 2, 100, 200, NICE_0_LOAD);
        let picked = q.pick_eligible_min_deadline().expect("non-empty queue");
        assert_eq!(picked.task_id, 2);
    }

    #[test_case]
    fn pick_skips_over_served_entity_then_snaps_forward() {
        let mut q = FairQueue::new();
        // Task 1 ran ahead: high vruntime. Task 2 is fresh: vruntime 0.
        // avg_vruntime is somewhere between; task 2 is the only eligible one.
        insert_at(&mut q, 1, 1_000_000, 1_000_500, NICE_0_LOAD);
        insert_at(&mut q, 2, 0, 500, NICE_0_LOAD);
        let picked = q.pick_eligible_min_deadline().expect("non-empty queue");
        assert_eq!(picked.task_id, 2);
    }

    #[test_case]
    fn min_vruntime_never_decreases_on_removal() {
        let mut q = FairQueue::new();
        insert_at(&mut q, 1, 100, 200, NICE_0_LOAD);
        insert_at(&mut q, 2, 500, 600, NICE_0_LOAD);
        let mid_min = q.min_vruntime;
        // Removing the lower-vruntime entity must not pull min backwards.
        q.remove(1);
        assert!(q.min_vruntime >= mid_min);
    }

    #[test_case]
    fn removal_uses_insertion_weight_for_aggregate_balance() {
        let mut q = FairQueue::new();
        insert_at(&mut q, 1, 100, 200, 2048);

        q.remove(1);

        assert_eq!(q.avg_load, 0);
        assert_eq!(q.sum_w_vruntime, 0);
        assert!(q.is_empty());
    }

    #[test_case]
    fn min_vruntime_advances_on_higher_vruntime_insert() {
        let mut q = FairQueue::new();
        insert_at(&mut q, 1, 100, 200, NICE_0_LOAD);
        let prev_min = q.min_vruntime;
        insert_at(&mut q, 2, 50, 60, NICE_0_LOAD);
        // The newly inserted entity has vruntime 50 < prev_min, so the floor
        // candidate is min(50, leftmost.vruntime=50)=50. min_vruntime only
        // advances, never decreases.
        assert!(q.min_vruntime >= prev_min);
    }

    #[test_case]
    fn rekey_advances_weighted_average() {
        let mut q = FairQueue::new();
        insert_at(&mut q, 1, 100, 200, NICE_0_LOAD);
        let avg_before = q.avg_vruntime();
        // Simulate running: vruntime 100 -> 200, deadline 200 -> 300.
        let new_key = key(300, 200, 1);
        q.rekey(1, 200, NICE_0_LOAD, new_key);
        let avg_after = q.avg_vruntime();
        assert!(avg_after > avg_before);
        assert_eq!(avg_after, 200);
    }

    #[test_case]
    fn rekey_key_for_returns_new_key() {
        let mut q = FairQueue::new();
        insert_at(&mut q, 1, 100, 200, NICE_0_LOAD);
        let new_key = key(300, 200, 1);
        q.rekey(1, 200, NICE_0_LOAD, new_key);
        assert_eq!(q.key_for(1), Some(new_key));
    }

    #[test_case]
    fn pick_with_all_eligible_returns_smallest_deadline() {
        let mut q = FairQueue::new();
        // Three entities all at vruntime 0 (all eligible), distinct deadlines.
        insert_at(&mut q, 1, 0, 900, NICE_0_LOAD);
        insert_at(&mut q, 2, 0, 100, NICE_0_LOAD);
        insert_at(&mut q, 3, 0, 500, NICE_0_LOAD);
        let picked = q.pick_eligible_min_deadline().expect("non-empty");
        assert_eq!(picked.task_id, 2);
    }

    #[test_case]
    fn avg_vruntime_uses_weighted_mean() {
        let mut q = FairQueue::new();
        // Task 1: vruntime 0, weight 1024. Task 2: vruntime 1000, weight 1024.
        // avg = (0*1024 + 1000*1024) / 2048 = 500.
        insert_at(&mut q, 1, 0, 100, NICE_0_LOAD);
        insert_at(&mut q, 2, 1000, 1100, NICE_0_LOAD);
        assert_eq!(q.avg_vruntime(), 500);
    }

    #[test_case]
    fn weighted_avg_scales_with_unbalanced_weights() {
        let mut q = FairQueue::new();
        // Task 1 weight 1024 at vruntime 0, task 2 weight 3072 at vruntime 1000.
        // avg = (0*1024 + 1000*3072) / 4096 = 750.
        insert_at(&mut q, 1, 0, 100, 1024);
        insert_at(&mut q, 2, 1000, 1100, 3072);
        assert_eq!(q.avg_vruntime(), 750);
    }

    #[test_case]
    fn repeated_eevdf_picks_do_not_starve_equal_entities() {
        let mut q = FairQueue::new();
        let virtual_slice = 100;
        for task_id in 1..=3 {
            insert_at(&mut q, task_id, 0, virtual_slice, NICE_0_LOAD);
        }

        let mut picks = [0usize; 3];
        for _ in 0..300 {
            let selected = q.pick_eligible_min_deadline().expect("runnable entity");
            q.remove(selected.task_id);
            picks[selected.task_id - 1] += 1;
            let vruntime = selected.vruntime + virtual_slice;
            let deadline = fair_deadline(vruntime, virtual_slice, NICE_0_LOAD);
            insert_at(&mut q, selected.task_id, vruntime, deadline, NICE_0_LOAD);
        }

        assert_eq!(picks, [100, 100, 100]);
    }

    #[test_case]
    fn proportional_slices_produce_weighted_cpu_share() {
        let heavy_weight = 3072;
        let normal_weight = NICE_0_LOAD;
        let total_weight = u64::from(heavy_weight + normal_weight);
        let period = sched_period(2);
        let heavy_slice = sched_slice(period, heavy_weight, total_weight);
        let normal_slice = sched_slice(period, normal_weight, total_weight);

        assert_eq!(heavy_slice, normal_slice * 3);
        assert_eq!(
            calc_delta_fair(heavy_slice, heavy_weight),
            calc_delta_fair(normal_slice, normal_weight)
        );
    }
}
