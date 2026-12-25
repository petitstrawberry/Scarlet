//! Scarlet Native ABI definitions.
//!
//! This crate contains raw ABI definitions and byte codecs shared by the kernel,
//! Scarlet userland libraries and the Scarlet Rust `std` integration. It avoids
//! syscall assembly or safe wrappers so it can stay `no_std` and dependency-free.

#![no_std]

pub mod address_space;
pub mod bluetooth;
pub mod data_model;
pub mod environment;
pub mod fs;
pub mod gamepad;
pub mod gpu_timestamp;
pub mod hidraw;
pub mod hypervisor;
pub mod native_scalar;
pub mod network;
pub mod power_supply;
pub mod shared_image;
pub mod shield;
pub mod tls;
pub mod video_image;
pub mod wait;
pub mod wireless;

/// Raw kernel object handle value used at the Scarlet Native ABI boundary.
pub type RawHandle = i32;

/// Raw process identifier exposed by Scarlet Native process syscalls.
pub type Pid = u32;

/// Raw thread identifier exposed by Scarlet Native thread syscalls.
pub type Tid = u32;

/// Native IPv4 configuration request. The interface name is a byte slice in
/// the caller's address space; its pointer and length follow the caller's XLEN.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RawNetworkConfigureIpv4Request {
    pub iface_ptr: usize,
    pub iface_len: usize,
    pub address: [u8; 4],
    pub netmask: [u8; 4],
    pub gateway: [u8; 4],
    pub flags: u32,
    pub metric: u32,
}

#[cfg(target_pointer_width = "64")]
const _: [(); 40] = [(); core::mem::size_of::<RawNetworkConfigureIpv4Request>()];
#[cfg(target_pointer_width = "32")]
const _: [(); 28] = [(); core::mem::size_of::<RawNetworkConfigureIpv4Request>()];

/// Explicit descriptor transfer for an Environment spawn/exec.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RawEnvironmentHandleMapping {
    pub source: u32,
    pub target: u32,
}

/// Arguments for EnvironmentSpawn/EnvironmentExec. Pointers refer to the caller:
/// argv/envp are NUL-terminated arrays of NUL-terminated UTF-8 strings; cwd is
/// absolute in the target view (NULL means "/"). Only mapped handles survive.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RawEnvironmentExec {
    pub size: u32,
    pub flags: u32,
    pub argv: usize,
    pub envp: usize,
    pub cwd: usize,
    pub handles: usize,
    pub handle_count: usize,
}

/// Extended EnvironmentSpawn record. The embedded size covers the entire
/// record. EnvironmentExec continues to accept only RawEnvironmentExec.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RawEnvironmentSpawn {
    pub exec: RawEnvironmentExec,
    pub placement: u32,
    pub process_group: u32,
}

const _: () = assert!(
    core::mem::size_of::<RawEnvironmentSpawn>() == core::mem::size_of::<RawEnvironmentExec>() + 8
);

#[cfg(target_pointer_width = "64")]
const _: [(); 48] = [(); core::mem::size_of::<RawEnvironmentExec>()];
#[cfg(target_pointer_width = "32")]
const _: [(); 28] = [(); core::mem::size_of::<RawEnvironmentExec>()];
#[cfg(target_pointer_width = "32")]
const _: () = {
    use core::mem::{align_of, offset_of};
    assert!(align_of::<RawEnvironmentExec>() == 4);
    assert!(offset_of!(RawEnvironmentExec, size) == 0);
    assert!(offset_of!(RawEnvironmentExec, flags) == 4);
    assert!(offset_of!(RawEnvironmentExec, argv) == 8);
    assert!(offset_of!(RawEnvironmentExec, envp) == 12);
    assert!(offset_of!(RawEnvironmentExec, cwd) == 16);
    assert!(offset_of!(RawEnvironmentExec, handles) == 20);
    assert!(offset_of!(RawEnvironmentExec, handle_count) == 24);
};
const _: [(); 8] = [(); core::mem::size_of::<RawEnvironmentHandleMapping>()];

/// Require `GetRandom` to use a registered entropy source instead of the
/// non-cryptographic emergency fallback.
pub const GET_RANDOM_FLAG_REQUIRE_ENTROPY: usize = 1 << 0;

/// Wall-clock update for [`Syscall::SetSystemTime`]. Fixed-width on every ABI.
/// UTC is valid at `monotonic_ns`; delivery delay is added by the kernel.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RawSystemTimeUpdateV1 {
    /// Must be 1.
    pub version: u32,
    /// Must be zero.
    pub reserved: u32,
    pub unix_ns: u64,
    pub monotonic_ns: u64,
}

const _: [(); 24] = [(); core::mem::size_of::<RawSystemTimeUpdateV1>()];

/// Coherent view of native wake reservations. Flags: bit 0 has a monotonic
/// deadline, bit 1 has unread wake events, bit 2 is software-only, and bit 3
/// has explicit suspend inhibitors. The power
/// manager must remain awake for unread events, and must arrange hardware wake
/// before suspending with a deadline. Reserved is zero; version is one.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct RawWakeDeadlineSnapshotV1 {
    pub version: u32,
    pub flags: u32,
    pub revision: u64,
    pub monotonic_deadline_ns: u64,
    pub pending_events: u32,
    pub reserved: u32,
}
const _: [(); 32] = [(); core::mem::size_of::<RawWakeDeadlineSnapshotV1>()];

/// Running-kernel identity returned by [`Syscall::GetKernelInfo`].
///
/// Every field contains a NUL-terminated UTF-8 string. This record describes
/// the running kernel, not the distribution or its release codename.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawKernelInfo {
    /// Kernel name, such as `Scarlet`.
    pub name: [u8; 32],
    /// Version compiled from the kernel package's Cargo manifest.
    pub version: [u8; 64],
    /// Cargo target used to build the running kernel.
    pub target: [u8; 64],
}

const _: [(); 160] = [(); core::mem::size_of::<RawKernelInfo>()];
const _: [(); 1] = [(); core::mem::align_of::<RawKernelInfo>()];

/// Version of the task-debug snapshot ABI implemented by Scarlet.
pub const TASK_DEBUG_INFO_VERSION_V1: u16 = 1;
/// The snapshot contains a valid last-observed instruction address.
pub const TASK_DEBUG_FLAG_PC_VALID: u32 = 1 << 0;
/// The last-observed instruction address was sampled in privileged mode.
pub const TASK_DEBUG_FLAG_PC_PRIVILEGED: u32 = 1 << 1;
/// The snapshot contains information about an entered system call.
pub const TASK_DEBUG_FLAG_SYSCALL_VALID: u32 = 1 << 2;
/// The task has not yet returned from the reported system call.
pub const TASK_DEBUG_FLAG_SYSCALL_ACTIVE: u32 = 1 << 3;
/// The task is configured for periodic deadline scheduling.
pub const TASK_DEBUG_FLAG_DEADLINE: u32 = 1 << 4;
/// The deadline task has exhausted its current runtime budget.
pub const TASK_DEBUG_FLAG_DEADLINE_THROTTLED: u32 = 1 << 5;
/// At least one task-owned software timer is currently registered.
pub const TASK_DEBUG_FLAG_SOFTWARE_TIMER_ARMED: u32 = 1 << 6;
/// Deadline state could not be sampled without waiting for its lock.
pub const TASK_DEBUG_FLAG_DEADLINE_UNAVAILABLE: u32 = 1 << 7;

/// Raw v1 task execution snapshot returned by `GetTaskDebugInfo`.
///
/// This interface is available only in kernels built with `sync-debug`.
/// IDs use explicit 64-bit slots, preserving the published 64-bit v1 layout.
#[repr(C, align(8))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RawTaskDebugInfoV1 {
    /// Size of this entry in bytes.
    pub size: u32,
    /// ABI version, currently [`TASK_DEBUG_INFO_VERSION_V1`].
    pub version: u16,
    /// Task-state discriminant.
    pub state: u8,
    /// Task type: 0 = kernel, 1 = user.
    pub task_type: u8,
    /// Combination of `TASK_DEBUG_FLAG_*` values.
    pub flags: u32,
    /// Last scheduler CPU, or `u32::MAX` when unknown.
    pub cpu_id: u32,
    /// Namespace-local thread ID in the v1 fixed-width wire slot.
    pub pid: u64,
    /// Namespace-local thread-group ID in the v1 fixed-width wire slot.
    pub tgid: u64,
    /// Most recent timer-sampled instruction address.
    pub observed_pc: u64,
    /// Most recently entered system-call number, or `u64::MAX`.
    pub syscall_number: u64,
    /// User instruction address from which the system call was entered.
    pub syscall_pc: u64,
    /// Cumulative task CPU time in nanoseconds.
    pub cpu_time_ns: u64,
}

const _: [(); 64] = [(); core::mem::size_of::<RawTaskDebugInfoV1>()];
const _: () = {
    use core::mem::offset_of;
    assert!(offset_of!(RawTaskDebugInfoV1, pid) == 16);
    assert!(offset_of!(RawTaskDebugInfoV1, tgid) == 24);
    assert!(offset_of!(RawTaskDebugInfoV1, observed_pc) == 32);
    assert!(offset_of!(RawTaskDebugInfoV1, syscall_number) == 40);
    assert!(offset_of!(RawTaskDebugInfoV1, syscall_pc) == 48);
    assert!(offset_of!(RawTaskDebugInfoV1, cpu_time_ns) == 56);
};

/// Version of the per-CPU debug snapshot ABI implemented by Scarlet.
pub const CPU_DEBUG_INFO_VERSION_V1: u16 = 1;
/// The snapshot contains a namespace-visible current task ID.
pub const CPU_DEBUG_FLAG_CURRENT_TASK_VALID: u16 = 1 << 0;
/// The CPU's published current task is its idle task.
pub const CPU_DEBUG_FLAG_IDLE: u16 = 1 << 1;
/// The CPU has a deferred reschedule request pending.
pub const CPU_DEBUG_FLAG_PENDING_RESCHEDULE: u16 = 1 << 2;
/// The CPU's local hardware timer has a programmed deadline.
pub const CPU_DEBUG_FLAG_TIMER_ARMED: u16 = 1 << 3;

/// Raw v1 lock-free per-CPU snapshot returned by `GetCpuDebugInfo`.
///
/// This interface is available only in kernels built with `sync-debug`.
/// The task ID occupies a 64-bit slot on every data model.
#[repr(C, align(8))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RawCpuDebugInfoV1 {
    /// Size of this entry in bytes.
    pub size: u32,
    /// ABI version, currently [`CPU_DEBUG_INFO_VERSION_V1`].
    pub version: u16,
    /// Combination of `CPU_DEBUG_FLAG_*` values.
    pub flags: u16,
    /// Logical CPU ID represented by this snapshot.
    pub cpu_id: u32,
    /// Low 32 bits of the breadcrumb commit sequence.
    pub reserved: u32,
    /// Namespace-local current task ID in a fixed-width slot, or zero when unavailable.
    pub current_task_id: u64,
    /// Number of local timer interrupts observed by this CPU.
    pub timer_irq_count: u64,
    /// Last lock-free kernel execution breadcrumb phase.
    pub breadcrumb_phase: u64,
    /// First context value associated with `breadcrumb_phase`.
    pub breadcrumb_aux: u64,
    /// Second context value associated with `breadcrumb_phase`.
    pub breadcrumb_aux2: u64,
    /// Last requested local timer deadline, or zero when stopped.
    pub timer_deadline_ns: u64,
}

const _: [(); 64] = [(); core::mem::size_of::<RawCpuDebugInfoV1>()];
const _: () = {
    use core::mem::offset_of;
    assert!(offset_of!(RawCpuDebugInfoV1, current_task_id) == 16);
    assert!(offset_of!(RawCpuDebugInfoV1, timer_irq_count) == 24);
    assert!(offset_of!(RawCpuDebugInfoV1, breadcrumb_phase) == 32);
    assert!(offset_of!(RawCpuDebugInfoV1, breadcrumb_aux) == 40);
    assert!(offset_of!(RawCpuDebugInfoV1, breadcrumb_aux2) == 48);
    assert!(offset_of!(RawCpuDebugInfoV1, timer_deadline_ns) == 56);
};

/// Scheduler utilization scale used by Scarlet Native util-clamp syscalls.
///
/// A task with `util_min == SCHED_UTIL_SCALE` requires a CPU with full
/// scheduler capacity, which excludes lower-capacity efficiency cores on
/// heterogeneous systems.
pub const SCHED_UTIL_SCALE: u32 = 1024;

/// Highest-priority nice value accepted by Scarlet Native scheduler controls.
pub const SCHED_NICE_MIN: i32 = -20;
/// Lowest-priority nice value accepted by Scarlet Native scheduler controls.
pub const SCHED_NICE_MAX: i32 = 19;

/// Fixed-layout periodic deadline reservation parameters.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RawTaskDeadlineParams {
    /// CPU runtime available during each period, in nanoseconds.
    pub runtime_ns: u64,
    /// Relative completion deadline, in nanoseconds.
    pub deadline_ns: u64,
    /// Reservation period, in nanoseconds.
    pub period_ns: u64,
}

const _: [(); 24] = [(); core::mem::size_of::<RawTaskDeadlineParams>()];

/// Scheduler-control ABI version implemented by the v1 raw structures.
pub const SCHEDULER_CONTROL_VERSION_V1: u32 = 1;

/// Fair, weighted EEVDF scheduler policy.
pub const SCHED_POLICY_FAIR: u32 = 0;
/// Periodic deadline-reservation scheduler policy.
pub const SCHED_POLICY_DEADLINE: u32 = 1;
/// Preemptive fixed-priority FIFO scheduling. Priority 1..=255 is in reserved0.
pub const SCHED_POLICY_FIFO: u32 = 2;

/// Allow execution on any online CPU.
pub const SCHED_AFFINITY_ANY: u32 = 0;
/// Allow execution only on the CPU identified by `cpu_id`.
pub const SCHED_AFFINITY_SINGLE: u32 = 1;
/// Allow execution on the CPUs selected by a user-provided bit mask.
pub const SCHED_AFFINITY_MASK: u32 = 2;

/// Sentinel used when a scheduler state has no associated CPU.
pub const SCHED_CPU_ID_NONE: u32 = u32::MAX;

/// The only valid scheduler-attribute flag value in v1.
///
/// Callers must set [`RawSchedulerAttrV1::flags`] to this value. No scheduler
/// attribute flag bits are defined in v1; nonzero values are reserved for a
/// future ABI version and must be rejected. In particular, implicit-deadline
/// validation is a kernel policy and is not selected by a user-visible flag.
pub const SCHED_ATTR_FLAGS_NONE: u32 = 0;

/// Stable result code returned by a scheduler-control syscall.
///
/// This type describes the success or failure of a scheduler-control request.
/// It is intentionally distinct from [`RawSchedulerStatus`], which describes
/// the calling task's runtime scheduler state in [`RawSchedulerStateV1`].
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawSchedulerResult {
    /// The request completed successfully.
    Ok = 0,
    /// A user-provided structure or affinity-mask address was invalid.
    BadAddress = 1,
    /// The supplied structure size was invalid for the requested ABI version.
    BadSize = 2,
    /// The requested scheduler-control ABI version is not implemented.
    UnsupportedVersion = 3,
    /// The request contained one or more undefined scheduler attribute flags.
    InvalidFlags = 4,
    /// The request selected an unsupported scheduler policy.
    InvalidPolicy = 5,
    /// The request contained invalid scheduler parameters.
    InvalidArgument = 6,
    /// A requested CPU is not online.
    CpuOffline = 7,
    /// A requested CPU affinity mask selected no online CPUs.
    EmptyCpuMask = 8,
    /// Deadline admission control rejected the requested reservation.
    AdmissionFailed = 9,
    /// The request cannot complete while the current task is busy.
    Busy = 10,
    /// A user-provided output or affinity-mask buffer was too small.
    BufferTooSmall = 11,
    /// The caller has no scheduling authority.
    PermissionDenied = 12,
}

impl RawSchedulerResult {
    /// Convert a raw ABI result value into a recognized scheduler result.
    ///
    /// # Arguments
    ///
    /// * `value` - Raw `u32` value returned by a scheduler-control syscall.
    ///
    /// # Returns
    ///
    /// The matching result code, or `None` for a value reserved by a newer ABI.
    pub const fn from_raw(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Ok),
            1 => Some(Self::BadAddress),
            2 => Some(Self::BadSize),
            3 => Some(Self::UnsupportedVersion),
            4 => Some(Self::InvalidFlags),
            5 => Some(Self::InvalidPolicy),
            6 => Some(Self::InvalidArgument),
            7 => Some(Self::CpuOffline),
            8 => Some(Self::EmptyCpuMask),
            9 => Some(Self::AdmissionFailed),
            10 => Some(Self::Busy),
            11 => Some(Self::BufferTooSmall),
            12 => Some(Self::PermissionDenied),
            _ => None,
        }
    }

    /// Return the stable raw ABI representation of this result.
    ///
    /// # Returns
    ///
    /// The `u32` value returned by a scheduler-control syscall.
    pub const fn as_raw(self) -> u32 {
        self as u32
    }
}

/// Stable runtime status reported by [`RawSchedulerStateV1`].
///
/// The raw state structure stores this value as `u32` so later ABI revisions
/// can add statuses without making an older user library interpret an unknown
/// discriminant as a known one.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawSchedulerStatus {
    /// The kernel did not report a recognized scheduler status.
    Unknown = 0,
    /// The task is executing on [`RawSchedulerStateV1::current_cpu_id`].
    Running = 1,
    /// The task is runnable on [`RawSchedulerStateV1::queued_cpu_id`].
    Queued = 2,
    /// The task is blocked and not runnable.
    Blocked = 3,
    /// The task is suspended after exhausting a deadline runtime budget.
    Throttled = 4,
}

impl RawSchedulerStatus {
    /// Convert a raw ABI status value into a recognized scheduler status.
    ///
    /// # Arguments
    ///
    /// * `value` - Raw `u32` value supplied by the scheduler state ABI.
    ///
    /// # Returns
    ///
    /// The matching status, or `None` for a value reserved by a newer ABI.
    pub const fn from_raw(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Unknown),
            1 => Some(Self::Running),
            2 => Some(Self::Queued),
            3 => Some(Self::Blocked),
            4 => Some(Self::Throttled),
            _ => None,
        }
    }

    /// Return the stable raw ABI representation of this status.
    ///
    /// # Returns
    ///
    /// The `u32` discriminant stored in [`RawSchedulerStateV1::status`].
    pub const fn as_raw(self) -> u32 {
        self as u32
    }
}

/// Raw v1 requested scheduler attributes for the calling task.
///
/// This is a current-task-only ABI: it deliberately contains no process ID,
/// thread ID, handle, or other cross-task selector. Set and get scheduler
/// attribute syscalls exchange this exact fixed layout. All integer fields are
/// fixed-width so the layout is identical on supported 64-bit architectures.
///
/// Fair fallback affinity, nice, and utilization are present for both active
/// policies. Deadline requests add the reservation fields and a separate
/// [`RawSchedulerAttrV1::deadline_cpu_id`], allowing a complete configuration
/// to be atomically reapplied without losing the Fair fallback.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawSchedulerAttrV1 {
    /// Size of this user-provided structure in bytes.
    ///
    /// Set this to [`RAW_SCHEDULER_ATTR_V1_SIZE`] for v1. The kernel uses it to
    /// verify the available layout before reading or writing the structure.
    pub size: u32,
    /// ABI version, which must be [`SCHEDULER_CONTROL_VERSION_V1`] for v1.
    pub version: u32,
    /// Requested policy: Fair, Deadline, or FIFO.
    pub policy: u32,
    /// Requested flags, which must be [`SCHED_ATTR_FLAGS_NONE`] in v1.
    pub flags: u32,
    /// Fair fallback affinity encoding: [`SCHED_AFFINITY_ANY`],
    /// [`SCHED_AFFINITY_SINGLE`], or [`SCHED_AFFINITY_MASK`].
    pub affinity_kind: u32,
    /// Fair fallback CPU ID for [`SCHED_AFFINITY_SINGLE`].
    ///
    /// Set this to [`SCHED_CPU_ID_NONE`] for any-CPU or mask affinity.
    pub cpu_id: u32,
    /// Requested Fair fallback nice value in the inclusive
    /// [`SCHED_NICE_MIN`]..=[`SCHED_NICE_MAX`] range.
    pub nice: i32,
    /// Requested Fair fallback minimum scheduler utilization in
    /// `0..=[SCHED_UTIL_SCALE]` capacity units.
    pub util_min: u32,
    /// User virtual address of the first byte of a Fair fallback affinity mask.
    ///
    /// This is a `u64` ABI address rather than a Rust pointer. It is used only
    /// with [`SCHED_AFFINITY_MASK`] and must be zero otherwise.
    pub cpu_mask_ptr: u64,
    /// Number of bytes readable at [`RawSchedulerAttrV1::cpu_mask_ptr`].
    ///
    /// This must be sufficient for [`RawSchedulerAttrV1::cpu_mask_nbits`] and
    /// zero for any-CPU or single-CPU affinity.
    pub cpu_mask_bytes: u32,
    /// Number of meaningful bits in the Fair fallback affinity mask.
    ///
    /// Bit `n` is the least-significant bit of byte `n / 8` shifted by
    /// `n % 8`, and permits scheduler CPU `n`. This must be zero for any-CPU
    /// or single-CPU affinity.
    pub cpu_mask_nbits: u32,
    /// Active Deadline runtime budget per period, in nanoseconds.
    ///
    /// This is zero when deadline scheduling is disabled.
    pub runtime_ns: u64,
    /// Active Deadline relative deadline, in nanoseconds.
    ///
    /// This is zero when deadline scheduling is disabled. v1 leaves
    /// implicit-deadline enforcement to the kernel rather than a flag bit.
    pub deadline_ns: u64,
    /// Active Deadline reservation period, in nanoseconds.
    ///
    /// This is zero when deadline scheduling is disabled.
    pub period_ns: u64,
    /// Sole CPU used by the active Deadline reservation.
    ///
    /// Set this to [`SCHED_CPU_ID_NONE`] when [`RawSchedulerAttrV1::policy`]
    /// is [`SCHED_POLICY_FAIR`]. The Fair fallback affinity remains encoded by
    /// [`RawSchedulerAttrV1::affinity_kind`] and related mask fields regardless
    /// of the active policy.
    pub deadline_cpu_id: u32,
    /// FIFO priority 1..=255 when policy is SCHED_POLICY_FIFO; zero otherwise.
    /// This extends v1's policy-specific reserved field without changing layout.
    pub reserved0: u32,
    /// Reserved for future ABI expansion.
    ///
    /// Callers must initialize every element to zero. The kernel must reject a
    /// nonzero input element and must return zero for every output element.
    pub reserved: [u64; 6],
}

/// Wire size of [`RawSchedulerAttrV1`] in bytes.
pub const RAW_SCHEDULER_ATTR_V1_SIZE: u32 = 128;

impl RawSchedulerAttrV1 {
    /// Create zeroed v1 scheduler attributes with the required size and version.
    ///
    /// # Returns
    ///
    /// A fair-policy, any-CPU attribute block with all optional scheduler
    /// controls disabled.
    pub const fn new() -> Self {
        Self {
            size: RAW_SCHEDULER_ATTR_V1_SIZE,
            version: SCHEDULER_CONTROL_VERSION_V1,
            policy: SCHED_POLICY_FAIR,
            flags: SCHED_ATTR_FLAGS_NONE,
            affinity_kind: SCHED_AFFINITY_ANY,
            cpu_id: SCHED_CPU_ID_NONE,
            nice: 0,
            util_min: 0,
            cpu_mask_ptr: 0,
            cpu_mask_bytes: 0,
            cpu_mask_nbits: 0,
            runtime_ns: 0,
            deadline_ns: 0,
            period_ns: 0,
            deadline_cpu_id: SCHED_CPU_ID_NONE,
            reserved0: 0,
            reserved: [0; 6],
        }
    }
}

impl Default for RawSchedulerAttrV1 {
    fn default() -> Self {
        Self::new()
    }
}

const _: [(); 128] = [(); core::mem::size_of::<RawSchedulerAttrV1>()];
const _: [(); 72] = [(); core::mem::offset_of!(RawSchedulerAttrV1, deadline_cpu_id)];
const _: [(); 76] = [(); core::mem::offset_of!(RawSchedulerAttrV1, reserved0)];
const _: [(); 80] = [(); core::mem::offset_of!(RawSchedulerAttrV1, reserved)];

/// Raw v1 runtime scheduler state for the calling task.
///
/// This structure reports scheduler-observed state separately from the
/// requested configuration in [`RawSchedulerAttrV1`]. It contains no
/// cross-task selector and therefore always describes the current task.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawSchedulerStateV1 {
    /// Size of this user-provided structure in bytes.
    ///
    /// Set this to [`RAW_SCHEDULER_STATE_V1_SIZE`] before a state query.
    pub size: u32,
    /// ABI version, which must be [`SCHEDULER_CONTROL_VERSION_V1`] for v1.
    pub version: u32,
    /// Runtime status encoded as a [`RawSchedulerStatus`] discriminant.
    pub status: u32,
    /// Active policy: [`SCHED_POLICY_FAIR`] or [`SCHED_POLICY_DEADLINE`].
    pub policy: u32,
    /// Configured scheduler flags, which are always [`SCHED_ATTR_FLAGS_NONE`]
    /// in v1.
    pub flags: u32,
    /// Active placement encoding.
    ///
    /// This is always single-CPU placement for Deadline. Query
    /// [`RawSchedulerAttrV1`] for the retained Fair fallback affinity.
    pub affinity_kind: u32,
    /// Active single CPU, or [`SCHED_CPU_ID_NONE`] for Fair any-CPU or mask
    /// placement. Query [`RawSchedulerAttrV1`] for the complete Fair fallback.
    pub configured_cpu_id: u32,
    /// CPU currently executing the task, or [`SCHED_CPU_ID_NONE`] when it is
    /// not executing.
    pub current_cpu_id: u32,
    /// CPU whose ready queue owns the task, or [`SCHED_CPU_ID_NONE`] when the
    /// task is not queued.
    pub queued_cpu_id: u32,
    /// Configured Fair fallback nice value.
    pub nice: i32,
    /// Configured Fair fallback minimum utilization in capacity units.
    pub util_min: u32,
    /// Configured FIFO priority for SCHED_POLICY_FIFO; zero for other policies.
    pub reserved0: u32,
    /// Current EEVDF virtual runtime, in scheduler virtual-time units.
    pub fair_vruntime_ns: u64,
    /// Current EEVDF virtual deadline, in scheduler virtual-time units.
    pub fair_vdeadline_ns: u64,
    /// Wall-clock fair slice remaining before the task should be reconsidered,
    /// in nanoseconds.
    pub fair_slice_remaining_ns: u64,
    /// Runtime budget remaining in the active deadline period, in nanoseconds.
    pub deadline_runtime_remaining_ns: u64,
    /// Active deadline's absolute monotonic timestamp, in nanoseconds.
    pub deadline_absolute_ns: u64,
    /// Monotonic timestamp of the next deadline budget replenishment, in
    /// nanoseconds.
    pub deadline_replenishment_ns: u64,
    /// Deadline bandwidth admission currently reserved for this task.
    ///
    /// This is a scheduler-defined fixed-point capacity value, not a duration
    /// or a count. It is zero when deadline scheduling is disabled.
    pub deadline_admission_units: u32,
    /// Reserved for future deadline-state flags or metrics.
    ///
    /// The kernel must return this as zero; callers must ignore it.
    pub reserved1: u32,
    /// Number of deadline periods observed after their absolute deadline.
    pub deadline_miss_count: u64,
    /// Number of deadline runtime-budget overruns observed for this task.
    pub deadline_overrun_count: u64,
    /// Reserved for future ABI expansion.
    ///
    /// The kernel must return every element as zero; callers must ignore all
    /// elements until a later ABI version assigns them meaning.
    pub reserved: [u64; 5],
}

/// Wire size of [`RawSchedulerStateV1`] in bytes.
pub const RAW_SCHEDULER_STATE_V1_SIZE: u32 = 160;

impl RawSchedulerStateV1 {
    /// Create a v1 state-query buffer with the required size and version.
    ///
    /// # Returns
    ///
    /// A zeroed state buffer whose header is ready to pass to the kernel.
    pub const fn new() -> Self {
        Self {
            size: RAW_SCHEDULER_STATE_V1_SIZE,
            version: SCHEDULER_CONTROL_VERSION_V1,
            status: RawSchedulerStatus::Unknown.as_raw(),
            policy: SCHED_POLICY_FAIR,
            flags: SCHED_ATTR_FLAGS_NONE,
            affinity_kind: SCHED_AFFINITY_ANY,
            configured_cpu_id: SCHED_CPU_ID_NONE,
            current_cpu_id: SCHED_CPU_ID_NONE,
            queued_cpu_id: SCHED_CPU_ID_NONE,
            nice: 0,
            util_min: 0,
            reserved0: 0,
            fair_vruntime_ns: 0,
            fair_vdeadline_ns: 0,
            fair_slice_remaining_ns: 0,
            deadline_runtime_remaining_ns: 0,
            deadline_absolute_ns: 0,
            deadline_replenishment_ns: 0,
            deadline_admission_units: 0,
            reserved1: 0,
            deadline_miss_count: 0,
            deadline_overrun_count: 0,
            reserved: [0; 5],
        }
    }

    /// Decode the stable scheduler status reported by this state snapshot.
    ///
    /// # Returns
    ///
    /// The recognized status, or `None` if a newer kernel returned an unknown
    /// raw value.
    pub const fn scheduler_status(&self) -> Option<RawSchedulerStatus> {
        RawSchedulerStatus::from_raw(self.status)
    }
}

impl Default for RawSchedulerStateV1 {
    fn default() -> Self {
        Self::new()
    }
}

const _: [(); 160] = [(); core::mem::size_of::<RawSchedulerStateV1>()];

/// Raw regular file type value used in [`RawFileMetadata::file_type`].
pub const FILE_TYPE_REGULAR: u32 = 0;
/// Raw directory file type value used in [`RawFileMetadata::file_type`].
pub const FILE_TYPE_DIRECTORY: u32 = 1;
/// Raw symbolic link file type value used in [`RawFileMetadata::file_type`].
pub const FILE_TYPE_SYMLINK: u32 = 2;
/// Raw character device file type value used in [`RawFileMetadata::file_type`].
pub const FILE_TYPE_CHAR_DEVICE: u32 = 3;
/// Raw block device file type value used in [`RawFileMetadata::file_type`].
pub const FILE_TYPE_BLOCK_DEVICE: u32 = 4;
/// Raw pipe file type value used in [`RawFileMetadata::file_type`].
pub const FILE_TYPE_PIPE: u32 = 5;
/// Raw socket file type value used in [`RawFileMetadata::file_type`].
pub const FILE_TYPE_SOCKET: u32 = 6;
/// Raw unknown file type value used in [`RawFileMetadata::file_type`].
pub const FILE_TYPE_UNKNOWN: u32 = 7;

/// Raw read permission bit used in [`RawFileMetadata::permissions`].
pub const FILE_PERMISSION_READ: u32 = 1 << 0;
/// Raw write permission bit used in [`RawFileMetadata::permissions`].
pub const FILE_PERMISSION_WRITE: u32 = 1 << 1;
/// Raw execute permission bit used in [`RawFileMetadata::permissions`].
pub const FILE_PERMISSION_EXECUTE: u32 = 1 << 2;

/// Scarlet-private control opcode for setting non-blocking mode.
pub const SCTL_SOCKET_SET_NONBLOCK: u32 = 0x5353_0007;
/// Scarlet-private socket control opcode for querying non-blocking mode.
pub const SCTL_SOCKET_GET_NONBLOCK: u32 = 0x5353_000B;
/// Scarlet-private socket control opcode for setting read timeout in milliseconds.
pub const SCTL_SOCKET_SET_READ_TIMEOUT_MS: u32 = 0x5353_000C;
/// Scarlet-private socket control opcode for setting write timeout in milliseconds.
pub const SCTL_SOCKET_SET_WRITE_TIMEOUT_MS: u32 = 0x5353_000D;
/// Scarlet-private socket control opcode for querying read timeout in milliseconds.
pub const SCTL_SOCKET_GET_READ_TIMEOUT_MS: u32 = 0x5353_000E;
/// Scarlet-private socket control opcode for querying write timeout in milliseconds.
pub const SCTL_SOCKET_GET_WRITE_TIMEOUT_MS: u32 = 0x5353_000F;
/// Scarlet-private socket control opcode for taking the pending socket error.
///
/// The return value is zero when no error is pending, or a positive `ERRNO_*`
/// value. Reading the value clears it.
pub const SCTL_SOCKET_TAKE_ERROR: u32 = 0x5353_0010;

/// Connected local stream peer snapshot at connect/listen. Output is eight bytes:
/// effective principal (u32 LE), then flags (u32 LE). No handle or authority is transferred.
pub const SCTL_LOCAL_PEER_CREDENTIALS: u32 = 0x5353_0011;
/// The peer has a Shield security subject.
pub const LOCAL_PEER_CONFINED: u32 = 1;
/// The peer held MANAGE_DEVICES. Its Shield subject may further restrict its use.
pub const LOCAL_PEER_MANAGE_DEVICES: u32 = 2;

/// Interrupted system call.
pub const ERRNO_EINTR: i32 = 4;
pub const ERRNO_ECANCELED: i32 = 125;
/// Input/output error.
pub const ERRNO_EIO: i32 = 5;
/// Bad handle.
pub const ERRNO_EBADF: i32 = 9;
/// Operation would block.
pub const ERRNO_EAGAIN: i32 = 11;
/// Invalid argument.
pub const ERRNO_EINVAL: i32 = 22;
/// Message too large.
pub const ERRNO_EMSGSIZE: i32 = 90;
/// Protocol not supported.
pub const ERRNO_EPROTONOSUPPORT: i32 = 93;
/// Operation not supported.
pub const ERRNO_EOPNOTSUPP: i32 = 95;
/// Address already in use.
pub const ERRNO_EADDRINUSE: i32 = 98;
/// Address not available.
pub const ERRNO_EADDRNOTAVAIL: i32 = 99;
/// Network is unreachable.
pub const ERRNO_ENETUNREACH: i32 = 101;
/// Connection aborted.
pub const ERRNO_ECONNABORTED: i32 = 103;
/// Connection reset.
pub const ERRNO_ECONNRESET: i32 = 104;
/// Socket is already connected.
pub const ERRNO_EISCONN: i32 = 106;
/// Socket is not connected.
pub const ERRNO_ENOTCONN: i32 = 107;
/// Connection timed out.
pub const ERRNO_ETIMEDOUT: i32 = 110;
/// Connection refused.
pub const ERRNO_ECONNREFUSED: i32 = 111;

/// Fixed-layout file metadata returned by Scarlet Native metadata syscalls.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RawFileMetadata {
    /// File size in bytes.
    pub size: u64,
    /// File type encoded as one of the `FILE_TYPE_*` constants.
    pub file_type: u32,
    /// Permission bits encoded as `FILE_PERMISSION_*` flags.
    pub permissions: u32,
    /// Creation timestamp in seconds.
    pub created: u64,
    /// Last modification timestamp in seconds.
    pub modified: u64,
    /// Last access timestamp in seconds.
    pub accessed: u64,
    /// Filesystem-local stable file identifier.
    pub file_id: u64,
    /// Number of hard links to this file.
    pub link_count: u32,
    /// Reserved for future ABI expansion.
    pub _reserved: u32,
}

/// Explicit native object API calls from a process using another ABI.
///
/// The lower 16 bits retain the native operation number and native return
/// convention. This namespace never changes the process's default ABI or
/// converts a native object handle into a Linux file descriptor.
pub const NATIVE_CALL_BASE: usize = 0x5343_0000;

/// Linux-ABI extension: duplicate an owned native handle into a Linux file
/// descriptor for ordinary SCM_RIGHTS transport. Arguments are (handle,
/// O_CLOEXEC or zero); returns an fd or Linux -errno. The source stays owned.
/// Separate from native calls, whose results are never Linux descriptors.
pub const LINUX_DUP_NATIVE_HANDLE: usize = 0x5344_0000;

/// Recognize only the complete native-call namespace.
pub const fn decode_native_call(number: usize) -> Option<usize> {
    if number & !0xffff == NATIVE_CALL_BASE {
        Some(number & 0xffff)
    } else {
        None
    }
}

/// Select the native SDK transport without changing its argument convention.
pub const fn syscall_transport_number(syscall: Syscall) -> usize {
    if cfg!(any(target_os = "linux", target_os = "android")) {
        NATIVE_CALL_BASE | syscall as usize
    } else {
        syscall as usize
    }
}

/// Snapshot of physical pages managed by the kernel allocator. Reserved RAM,
/// MMIO and reclaimable filesystem caches are not counted as free memory.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RawMemoryInfo {
    pub page_size: u64,
    pub total_pages: u64,
    pub free_pages: u64,
}

const _: [(); 24] = [(); core::mem::size_of::<RawMemoryInfo>()];

/// Version 1 task-capacity limits accepted by `TaskCapacityControl`.
#[repr(C, align(8))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RawTaskCapacityLimitsV1 {
    /// Size of this record in bytes.
    pub size: u32,
    /// ABI version, currently one.
    pub version: u32,
    /// Maximum number of user tasks, including pending admissions.
    pub max_user_tasks: u64,
    /// Maximum number of kernel tasks, including pending admissions.
    pub max_kernel_tasks: u64,
    /// Maximum physical bytes reserved for task kernel stacks.
    pub max_stack_bytes: u64,
}
const _: [(); 32] = [(); core::mem::size_of::<RawTaskCapacityLimitsV1>()];

/// Version 1 task-capacity snapshot returned by `TaskCapacityControl`.
#[repr(C, align(8))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RawTaskCapacitySnapshotV1 {
    /// Size of this record in bytes.
    pub size: u32,
    /// ABI version, currently one.
    pub version: u32,
    pub max_user_tasks: u64,
    pub max_kernel_tasks: u64,
    pub max_stack_bytes: u64,
    pub active_user_tasks: u64,
    pub active_kernel_tasks: u64,
    pub pending_user_tasks: u64,
    pub pending_kernel_tasks: u64,
    pub stack_slots: u64,
    pub used_stack_slots: u64,
}
const _: [(); 80] = [(); core::mem::size_of::<RawTaskCapacitySnapshotV1>()];

/// AArch64 native synchronous-fault context, version 1 (304 bytes).
/// The handler may change integer registers, SP, PC and NZCV before returning
/// through NativeFaultReturn. FP/SIMD and TLS state are preserved by the kernel.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct RawNativeFaultContext {
    pub version: u64,
    pub size: u64,
    pub fault_address: u64,
    pub syndrome: u64,
    pub registers: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub nzcv: u64,
}

/// Scarlet Native syscall numbers.
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Syscall {
    VfsViewCreate = 520,
    VfsViewCurrent = 521,
    VfsViewClone = 522,
    VfsViewOpen = 523,
    VfsViewMount = 524,
    VfsViewBind = 525,
    VfsViewOverlay = 526,
    VfsViewUnmount = 527,
    VfsViewCreateDirectory = 528,
    VfsViewRoot = 529,
    /// Root a new view at an open directory handle
    /// (builder View, directory handle, restrictions added to the root mount).
    VfsViewRootDirectory = 538,
    /// Bind adding mount restrictions to every mount made visible
    /// (target View, target path, source View, source path, restrictions,
    /// recursive 0 or 1).
    VfsViewBindRestricted = 539,
    /// Root a new view at an overlay of open directories (builder View, upper
    /// View or -1, upper path, `u32` array of lower directory handles topmost
    /// first, count of at most 128).
    VfsViewOverlayDirectories = 540,
    MountNamespaceCurrent = 533,
    MountNamespaceJoin = 534,
    MountNamespaceIdentity = 535,
    /// Retain a live, visible descendant's mount namespace. Requires mount
    /// management authority; capture does not change the caller's Environment.
    MountNamespaceCaptureDescendant = 537,
    VfsViewSetPropagation = 531,
    VfsViewBindRecursive = 532,
    /// Publish immutable named file capabilities under an existing directory.
    /// (administrative View, target C string, RawFilePublication array, count).
    /// At most 64 entries; access is 1=read, 2=write. Opens share source cursors.
    /// Direct native mapping and execution are unsupported; names are immutable.
    VfsViewPublishFiles = 536,
    VfsViewMountRestricted = 530,
    ResourceGroupCreate = 1330,
    ResourceGroupCurrent = 1331,
    ResourceGroupEnter = 1332,
    ResourceGroupStatus = 1333,
    ResourceGroupRemove = 1334,
    ResourceGroupCpus = 1335,
    ResourceGroupLeave = 1336,
    ProcessScopeCreate = 1320,
    ProcessScopeEnter = 1321,
    ProcessScopeSetReaper = 1322,
    ProcessScopeTerminate = 1323,
    ProcessScopeStatus = 1324,
    ShieldPolicyCreateExec = 1325,
    ShieldBindFile = 1326,
    ShieldFilePolicy = 1340,
    ShieldCreationLabel = 1341,
    ShieldSocketCreationLabel = 1343,
    ShieldRelabelFile = 1342,
    ShieldPolicyExtend = 1344,
    ShieldPolicyGeneration = 1345,
    /// Derive a fresh policy handle using a stable 16-byte file-label domain.
    /// Arguments: management policy handle, pointer to `[u8; 16]`.
    ShieldFilePersistence = 1346,
    /// Return a close-on-exec capability to construct new Shield policies.
    /// Requires bootstrap, existing policy administration, or factory authority.
    /// The returned handle grants no access to any existing policy. No arguments.
    ShieldPolicyFactory = 1347,
    ShieldFileAcl = 1348,
    ShieldEnterUserSession = 1349,
    ShieldInodeAccess = 1352,
    /// As `ShieldEnterUserSession`, keeping the authority in a fifth argument.
    /// The caller must hold every authority it leaves to the session.
    ShieldEnterGrantedSession = 1353,
    VmLayoutConfigure = 1350,
    VmLayoutQuery = 1351,
    ShieldPolicyCreate = 1310,
    ShieldPolicyCurrent = 1311,
    ShieldApply = 1312,
    ShieldPolicyCreateWithTransitions = 1313,
    ShieldTransition = 1314,
    ShieldReserveExec = 1315,
    ShieldClearExec = 1316,
    ShieldConstrainInformation = 1318,
    ShieldInformation = 1319,
    EnvironmentCreate = 1300,
    EnvironmentSetRoot = 1301,
    EnvironmentRemoveRoot = 1302,
    EnvironmentSeal = 1303,
    EnvironmentCurrent = 1304,
    EnvironmentGetRoot = 1305,
    EnvironmentSpawn = 1306,
    EnvironmentExec = 1307,
    EnvironmentIsolateNetwork = 1308,
    EnvironmentCreateVeth = 1309,
    /// Configure an interface in an Environment's own network.
    EnvironmentConfigureIpv4 = 1360,
    /// Run processes placed in an Environment as an unprivileged user.
    EnvironmentSetIdentity = 1361,
    /// Let processes placed in an Environment keep some authority.
    EnvironmentSetAuthority = 1362,
    Invalid = 0,
    Exit = 1,
    Clone = 2,
    Execve = 3,
    ExecveABI = 4,
    Waitpid = 5,
    WaitChild = 9,
    Kill = 6,
    Getpid = 7,
    Getppid = 8,
    Brk = 12,
    Sbrk = 13,

    // Basic I/O
    Putchar = 16,
    Getchar = 17,

    Sleep = 20,
    Yield = 21,
    GetRandom = 22,
    ExitGroup = 23,
    MonotonicTime = 35,
    GetCpuUsageInfo = 36,
    SystemTime = 37,
    SetTaskUtilMin = 38,
    GetTaskUtilMin = 39,
    SetTaskNice = 40,
    GetTaskNice = 41,
    SetTaskCpuAffinity = 42,
    GetTaskCpuAffinity = 43,
    SetTaskDeadline = 44,
    GetTaskDeadline = 45,
    SetSchedulerAttr = 46,
    GetSchedulerAttr = 47,
    GetSchedulerState = 48,
    FutexWait = 49,
    FutexWake = 50,
    /// Copy [`RawKernelInfo`] to the writable buffer in argument 0.
    /// Argument 1 is its capacity in bytes. Returns the record size on success,
    /// or `usize::MAX` for a null, undersized, or unwritable buffer. The kernel
    /// does not retain the pointer; output must be ignored on failure.
    GetKernelInfo = 51,
    /// Init-thread-group-only wall-clock adjustment. Argument 0 points to a
    /// readable [`RawSystemTimeUpdateV1`], argument 1 must equal 24. Returns 0
    /// on success or `usize::MAX` for denied/invalid requests. Future monotonic
    /// references and UTC overflow (including the unavailable sentinel) fail.
    /// Does not change monotonic time or persist to hardware RTC.
    SetSystemTime = 52,
    /// Query pending native wake deadlines. Arguments: writable
    /// RawWakeDeadlineSnapshotV1 pointer and size (32). Requires resource
    /// management authority. A software-only snapshot cannot authorize suspend.
    WakeDeadlineQuery = 54,
    /// Copy a 24-byte RawMemoryInfo snapshot to (output, capacity).
    /// Returns 24, or usize::MAX; ignore the output on failure.
    GetMemoryInfo = 53,
    /// Query or atomically configure bounded native task capacity. Arguments
    /// are operation (0=query, 1=configure), record pointer, and record size
    /// (80 for `RawTaskCapacitySnapshotV1`, 32 for `RawTaskCapacityLimitsV1`).
    /// Configuration requires resource-management authority. Returns zero on
    /// success or `usize::MAX` on failure.
    TaskCapacityControl = 55,

    // Process information
    GetTaskInfoCount = 24,
    GetTaskInfoList = 25,
    CreateSession = 26,
    GetSessionId = 27,
    GetProcessGroupId = 28,
    SetProcessGroup = 29,

    // TLS management
    SetTls = 30,
    GetTls = 31,
    SetTidAddress = 32,
    ThreadDetach = 33,
    ThreadExitCleanup = 34,

    // ABI zone management
    RegisterAbiZone = 90,
    UnregisterAbiZone = 91,

    // Namespace management
    CreateNamespace = 92,

    // Handle management
    HandleQuery = 100,
    HandleSetRole = 101,
    HandleClose = 102,
    HandleDuplicate = 103,
    /// Descriptor access mode and shared append flag, or -errno.
    HandleGetFlags = 104,
    /// Set shared append flag; access mode must match. Returns zero or -errno.
    HandleSetFlags = 105,
    HandleCloseWithStatus = 106,
    HandleDuplicateWithStatus = 107,
    /// Return descriptor close-on-exec bit (0 or 1), or -errno.
    HandleGetDescriptorFlags = 108,
    /// Set descriptor close-on-exec bit (0 or 1), returning zero or -errno.
    HandleSetDescriptorFlags = 109,
    HandleControl = 110,

    // Core capabilities
    StreamRead = 200,
    StreamWrite = 201,
    Poll = 202,
    StreamReadWithStatus = 203,
    StreamWriteWithStatus = 204,

    // FileObject capability
    FileSeek = 300,
    FileTruncate = 301,
    FileMetadata = 302,
    /// Update selected file timestamps. Returns zero or a negated errno.
    FileSetTimes = 303,
    /// Flush file data and metadata. Returns zero or a negated errno.
    FileSync = 304,
    /// (fd, Native i64 offset, whence, u64* output): zero or -errno.
    FileSeekWithStatus = 305,
    /// (fd, Native i64 length): zero or -errno; preserves the open-file cursor.
    FileTruncateWithStatus = 306,
    // 307 is reserved for a future metadata operation.
    /// (fd, buffer, count, Native i64 offset): byte count or -errno; preserves cursor.
    FileReadAtWithStatus = 308,
    /// Positioned write ignores append status and preserves the open-file cursor.
    FileWriteAtWithStatus = 309,
    /// (fd, operation): nonblocking whole-file advisory lock, zero or -errno.
    FileLock = 310,
    /// Set rwx permissions on the inode referenced by a native file descriptor.
    FileSetMode = 311,

    // VFS operations
    VfsOpen = 400,
    VfsRemove = 401,
    VfsCreateFile = 402,
    VfsCreateDirectory = 403,
    VfsChangeDirectory = 404,
    VfsTruncate = 405,
    VfsCreateSymlink = 406,
    VfsReadlink = 407,
    VfsGetCwdPath = 408,
    VfsRename = 409,
    VfsMetadata = 410,
    VfsCreateHardlink = 411,
    /// Query path metadata without following the final symbolic link.
    VfsSymlinkMetadata = 412,
    /// Resolve an existing path. Returns byte count (without NUL) or -errno.
    VfsCanonicalize = 413,
    /// Update timestamps by path, optionally without following the final link.
    VfsSetTimes = 414,
    /// Metadata(path, output, nofollow): returns zero or -errno.
    VfsMetadataWithStatus = 415,
    /// CreateDirectory(path): returns zero or -errno.
    VfsCreateDirectoryWithStatus = 416,
    /// (base, path, flags, mode): descriptor or -errno.
    VfsOpenAt = 417,
    /// (path, flags): remove a file or directory, returning zero or -errno.
    VfsRemoveWithStatus = 418,
    /// (old_path, new_path, flags): atomic rename, returning zero or -errno.
    /// See `fs::VFS_RENAME_NOREPLACE`; syscall 409 keeps its legacy contract.
    VfsRenameWithStatus = 419,

    // Filesystem operations
    FsMount = 500,
    FsUmount = 501,
    FsPivotRoot = 502,

    // IPC operations
    Pipe = 600,
    EventSendDirect = 615,
    EventSendGroup = 616,

    // Shared memory
    SharedMemoryCreate = 620,
    SharedMemoryResize = 621,
    /// Create anonymous input endpoints: (kind, width, height, output:*mut [i32;2]).
    /// Kind 1 is keyboard (zero dimensions); kind 4 is direct touch (2..=65536).
    /// Returns 0 and [producer, receiver], or usize::MAX without leaking handles.
    InputChannelCreate = 625,

    // Socket handle transfer
    SocketSendHandle = 630,
    SocketRecvHandle = 631,
    SocketSendHandleAndData = 632,
    SocketRecvHandleAndData = 633,

    // Scarlet Native event handling
    EventHandlerRegister = 640,
    EventHandlerUnregister = 641,
    EventMask = 642,
    EventReturn = 643,
    /// Register a native event handler with an executable event-return restorer.
    EventHandlerRegisterWithRestorer = 644,
    /// AArch64: register (handler, alternate_stack_base, stack_size) for the
    /// current thread's synchronous faults. All zeros unregister. Returns 0
    /// or usize::MAX. Registrations are not inherited by cloned threads.
    NativeFaultRegister = 645,
    /// AArch64: resume the active synchronous fault using a context pointer
    /// supplied to the handler. Invalid contexts fail without resuming.
    NativeFaultReturn = 646,

    // Memory mapping operations
    MemoryMap = 700,
    MemoryUnmap = 701,
    /// Change page protections: (address, length, RWX bits 1/2/4), 0 or usize::MAX.
    MemoryProtect = 702,
    /// Return caller virtual mapping start/end_exclusive into output: *mut [usize; 2].
    MemoryQuery = 703,
    /// Read an aligned 4-byte or native-word value from normal user memory.
    /// Arguments: (address, width, fallback). Returns the zero-extended value,
    /// or fallback for an unreadable, unaligned, or unsupported address/width.
    /// The kernel keeps the mapping alive through the single scalar load.
    MemoryReadWord = 704,

    // Socket operations
    SocketCreate = 900,
    SocketBind = 901,
    SocketListen = 902,
    SocketConnect = 903,
    SocketAccept = 904,
    Socketpair = 905,
    SocketShutdown = 906,

    // Datagram operations
    SocketRecvFrom = 907,
    SocketSendTo = 908,
    SocketBindInterface = 909,

    // Network configuration
    NetworkSetIpv4 = 910,
    NetworkSetGateway = 911,
    NetworkSetNetmask = 913,
    NetworkListInterfaces = 914,
    NetworkConfigureIpv4 = 915,
    NetworkListInterfacesV2 = 916,
    NetworkClearIpv4 = 917,
    NetworkListLinksV1 = 920,
    NetworkUpdateIpv4V1 = 921,
    NetworkTrafficConfigureV1 = 922,
    /// Read one link's counters using its `(id, generation)` from native 920.
    NetworkReadLinkStatisticsV1 = 923,
    /// Configure IPv4 forwarding and masquerade in the caller's network.
    NetworkForwardingConfigureV1 = 924,
    /// Write the socket's local IPv4 address to an eight-byte native address buffer.
    SocketGetLocalAddress = 918,
    /// Write the socket's peer IPv4 address to an eight-byte native address buffer.
    SocketGetPeerAddress = 919,

    // Debug/profiler operations
    GetCpuDebugInfo = 997,
    GetTaskDebugInfo = 998,
    ProfilerDump = 999,

    // System control operations
    Shutdown = 1000,

    // Hypervisor operations
    ShvVmCreate = 1100,
    ShvVcpuCreate = 1101,
    ShvVcpuRun = 1102,

    // Address spaces a thread can enter (see `address_space`)
    AddressSpaceCreate = 1110,
    AddressSpaceMap = 1111,
    AddressSpaceUnmap = 1112,
    AddressSpaceEnter = 1113,
    AddressSpaceLeave = 1114,

    // Loadable module operations
    LsmLoad = 1200,
    LsmUnload = 1201,
    LsmList = 1202,
}

/// Native 64-bit record for VfsViewPublishFiles. No ownership transfers: the
/// kernel retains each source on success. Name is a bounded NUL-terminated string.
/// Handle `u32::MAX` with access 0 publishes an empty directory instead.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RawFilePublication {
    pub name: u64,
    pub handle: u32,
    pub access: u32,
}
