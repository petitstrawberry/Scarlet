//! Time-related system calls for Linux ABI
//!
//! This module implements Linux time system calls for the Scarlet kernel,
//! providing compatibility with Linux userspace programs that need time information.

use super::{
    errno,
    signal::{LinuxSignal, SignalState},
};
use crate::sync::{IrqSpinLock, IrqSpinLockGuard, Waker};
use crate::{
    abi::linux::generic::LinuxAbi,
    arch::Trapframe,
    object::KernelObject,
    object::timer::Timer,
    task::{Task, mytask},
    time::{current_time, current_time_ns, system_time_ns},
    timer::{
        TimerHandle, TimerHandler, add_timer, cancel_timer, coalesce_periodic_deadline, get_time_ns,
    },
};
use alloc::sync::{Arc, Weak};
const NSEC_PER_SEC_I64: i64 = 1_000_000_000;
const NSEC_PER_SEC_U64: u64 = 1_000_000_000;
/// Linux accounting units per second; native clocks retain nanosecond units.
pub(crate) const USER_HZ: u64 = 100;
const TIMER_ABSTIME: i32 = 1;

/// Linux POSIX timer shared state guarded by a spin mutex for interior mutability.
pub struct PosixTimerShared {
    state: IrqSpinLock<PosixTimerState>,
}

impl PosixTimerShared {
    fn new(
        id: u64,
        clock_id: i32,
        sigev_notify: i32,
        sigev_signo: i32,
        sigev_value: u64,
        owner_task_id: usize,
        signal_state: Arc<IrqSpinLock<SignalState>>,
        thread_target: Option<Weak<crate::task::Task>>,
    ) -> Self {
        Self {
            state: IrqSpinLock::new(PosixTimerState {
                id,
                clock_id,
                sigev_notify,
                sigev_signo,
                sigev_value,
                interval_ns: 0,
                timer_entry_id: None,
                next_deadline_ns: None,
                active: false,
                owner_task_id,
                signal_state,
                thread_target,
                overrun_count: 0,
                generation: 0,
            }),
        }
    }

    fn lock(&self) -> IrqSpinLockGuard<'_, PosixTimerState> {
        self.state.lock()
    }
}

/// Mutable state stored for each POSIX timer.
pub struct PosixTimerState {
    pub id: u64,
    pub clock_id: i32,
    pub sigev_notify: i32,
    pub sigev_signo: i32,
    pub sigev_value: u64,
    pub interval_ns: u64,
    pub timer_entry_id: Option<TimerHandle>,
    pub next_deadline_ns: Option<u64>,
    pub active: bool,
    pub owner_task_id: usize,
    pub signal_state: Arc<IrqSpinLock<SignalState>>,
    thread_target: Option<Weak<crate::task::Task>>,
    pub overrun_count: u32,
    generation: u64,
}

/// Public representation of a POSIX timer stored in the Linux ABI state.
pub struct PosixTimer {
    pub id: u64,
    shared: Arc<PosixTimerShared>,
    handler: Arc<PosixTimerHandler>,
}

impl Drop for PosixTimer {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl PosixTimer {
    pub fn new(
        id: u64,
        clock_id: i32,
        sigev_notify: i32,
        sigev_signo: i32,
        sigev_value: u64,
        owner_task_id: usize,
        signal_state: Arc<IrqSpinLock<SignalState>>,
    ) -> Self {
        Self::new_with_thread_target(
            id,
            clock_id,
            sigev_notify,
            sigev_signo,
            sigev_value,
            owner_task_id,
            signal_state,
            None,
        )
    }

    fn new_with_thread_target(
        id: u64,
        clock_id: i32,
        sigev_notify: i32,
        sigev_signo: i32,
        sigev_value: u64,
        owner_task_id: usize,
        signal_state: Arc<IrqSpinLock<SignalState>>,
        thread_target: Option<Weak<crate::task::Task>>,
    ) -> Self {
        let shared = Arc::new(PosixTimerShared::new(
            id,
            clock_id,
            sigev_notify,
            sigev_signo,
            sigev_value,
            owner_task_id,
            signal_state,
            thread_target,
        ));
        let handler = Arc::new(PosixTimerHandler {
            shared: Arc::downgrade(&shared),
        });
        Self {
            id,
            shared,
            handler,
        }
    }

    /// Schedule (or reschedule) this timer with the specified first expiration and interval.
    ///
    /// A zero `first_ns` disarms the timer.
    pub fn schedule(&self, first_ns: u64, interval_ns: u64) {
        let mut state = self.shared.lock();
        if let Some(entry_id) = state.timer_entry_id.take() {
            cancel_timer(entry_id);
        }
        state.generation = state.generation.wrapping_add(1);
        state.interval_ns = interval_ns;
        state.overrun_count = 0;

        if first_ns == 0 {
            state.active = false;
            state.next_deadline_ns = None;
            return;
        }

        let target_deadline_ns = get_time_ns().saturating_add(first_ns);
        let handler_dyn: Arc<dyn TimerHandler> = self.handler.clone();
        let new_id = add_timer(
            target_deadline_ns,
            crate::timer::TimerPrecision::Exact,
            &handler_dyn,
            state.generation as usize,
        );
        state.timer_entry_id = Some(new_id);
        state.next_deadline_ns = Some(target_deadline_ns);
        state.active = true;
    }

    /// Cancel any outstanding kernel timer and mark this POSIX timer inactive.
    pub fn cancel(&self) {
        let mut state = self.shared.lock();
        if let Some(entry_id) = state.timer_entry_id.take() {
            cancel_timer(entry_id);
        }
        state.generation = state.generation.wrapping_add(1);
        state.active = false;
        state.next_deadline_ns = None;
    }

    /// Snapshot the remaining time (in ns) and current interval (in ns).
    pub fn snapshot(&self) -> (u64, u64) {
        let state = self.shared.lock();
        let interval = state.interval_ns;
        let remaining = match state.next_deadline_ns {
            Some(deadline) => deadline.saturating_sub(get_time_ns()),
            None => 0,
        };
        (remaining, interval)
    }

    pub fn state(&self) -> IrqSpinLockGuard<'_, PosixTimerState> {
        self.shared.lock()
    }
}

struct PosixTimerHandler {
    shared: Weak<PosixTimerShared>,
}

impl TimerHandler for PosixTimerHandler {
    fn on_timer_expired(self: Arc<Self>, context: usize) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };

        let generation = context as u64;
        let (notify, signo, owner_task_id, signal_state, thread_target, next_period) = {
            let mut state = shared.lock();
            if !state.active || state.generation != generation {
                return;
            }
            state.timer_entry_id = None;
            let now_ns = get_time_ns();
            let expired_deadline_ns = state.next_deadline_ns.take().unwrap_or(now_ns);
            let next_period = if state.interval_ns > 0 {
                let (target_deadline_ns, overruns) =
                    coalesce_periodic_deadline(expired_deadline_ns, state.interval_ns, now_ns);
                state.overrun_count = overruns.min(u32::MAX as u64) as u32;
                Some(target_deadline_ns)
            } else {
                state.overrun_count = 0;
                state.active = false;
                None
            };
            (
                state.sigev_notify,
                state.sigev_signo,
                state.owner_task_id,
                state.signal_state.clone(),
                state.thread_target.clone(),
                next_period,
            )
        };

        // Deliver notifications outside of the lock
        if notify == SIGEV_SIGNAL {
            if let Some(signal) = LinuxSignal::from_u32(signo as u32) {
                let mut locked = signal_state.lock();
                locked.add_pending(signal);
                drop(locked);
                let _ = crate::sync::park::wake(owner_task_id);
            }
        }

        if notify == SIGEV_THREAD_ID {
            if let Some(target) = thread_target.and_then(|target| target.upgrade())
                && let Some(signal_state) = live_signal_state(&target)
                && let Some(signal) = LinuxSignal::from_u32(signo as u32)
            {
                signal_state.lock().add_pending(signal);
                let _ = crate::sync::park::wake(target.get_id());
            }
        }

        if notify == SIGEV_NONE {
            // No wake required for SIGEV_NONE.
        }

        let Some(target_deadline_ns) = next_period else {
            return;
        };

        let mut state = shared.lock();
        if !state.active || state.generation != generation {
            return;
        }

        let handler_dyn: Arc<dyn TimerHandler> = self.clone();
        let entry_id = add_timer(
            target_deadline_ns,
            crate::timer::TimerPrecision::Exact,
            &handler_dyn,
            generation as usize,
        );
        state.timer_entry_id = Some(entry_id);
        state.next_deadline_ns = Some(target_deadline_ns);
    }
}

/// Linux sigevent notification values (subset).
pub const SIGEV_SIGNAL: i32 = 0;
pub const SIGEV_NONE: i32 = 1;
pub const SIGEV_THREAD: i32 = 2;
pub const SIGEV_THREAD_ID: i32 = 4;

const SIGEVENT_SIZE: usize = 64;
const SIGEVENT_SIGNO_OFFSET: usize = 8;
const SIGEVENT_NOTIFY_OFFSET: usize = 12;
const SIGEVENT_THREAD_ID_OFFSET: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LinuxSigEvent {
    value: u64,
    signo: i32,
    notify: i32,
    thread_id: i32,
}

fn read_sigevent(task: &crate::task::Task, address: usize) -> Result<LinuxSigEvent, usize> {
    let mut bytes = [0u8; SIGEVENT_SIZE];
    crate::library::std::usercopy::copy_from_user(task, address, &mut bytes)
        .map_err(|_| errno::EFAULT)?;
    Ok(LinuxSigEvent {
        value: u64::from_ne_bytes(bytes[..8].try_into().unwrap()),
        signo: i32::from_ne_bytes(
            bytes[SIGEVENT_SIGNO_OFFSET..SIGEVENT_SIGNO_OFFSET + 4]
                .try_into()
                .unwrap(),
        ),
        notify: i32::from_ne_bytes(
            bytes[SIGEVENT_NOTIFY_OFFSET..SIGEVENT_NOTIFY_OFFSET + 4]
                .try_into()
                .unwrap(),
        ),
        thread_id: i32::from_ne_bytes(
            bytes[SIGEVENT_THREAD_ID_OFFSET..SIGEVENT_THREAD_ID_OFFSET + 4]
                .try_into()
                .unwrap(),
        ),
    })
}

fn write_timer_id(task: &crate::task::Task, address: usize, timer_id: i32) -> Result<(), usize> {
    crate::library::std::usercopy::copy_to_user(task, address, &timer_id.to_ne_bytes())
        .map_err(|_| errno::EFAULT)
}

/// Publish a newly registered timer as Linux's 32-bit `timer_t`.
///
/// The table uses a wider native key internally. Any conversion or user-copy
/// failure rolls the registration back so callers cannot leak an unreachable
/// timer.
fn commit_timer_id(
    abi: &LinuxAbi,
    task: &crate::task::Task,
    timer_id: u64,
    address: usize,
) -> Result<(), usize> {
    let result = i32::try_from(timer_id)
        .map_err(|_| errno::EAGAIN)
        .and_then(|timer_id| write_timer_id(task, address, timer_id));
    if result.is_err() {
        abi.remove_posix_timer(timer_id);
    }
    result
}

fn is_live_task(task: &crate::task::Task) -> bool {
    matches!(
        task.get_state(),
        crate::task::TaskState::Ready
            | crate::task::TaskState::Running
            | crate::task::TaskState::Blocked(_)
    )
}

fn live_signal_state(task: &crate::task::Task) -> Option<Arc<IrqSpinLock<SignalState>>> {
    if !is_live_task(task) {
        return None;
    }
    task.linux_signal_state
        .lock()
        .as_ref()
        .and_then(|state| state.upgrade())
}

fn resolve_thread_target<F>(
    caller: &crate::task::Task,
    namespace: &crate::task::namespace::TaskNamespace,
    namespace_tid: i32,
    lookup: F,
) -> Option<Arc<crate::task::Task>>
where
    F: FnOnce(usize) -> Option<Arc<crate::task::Task>>,
{
    if namespace_tid <= 0 {
        return None;
    }
    let namespace_tid = namespace_tid as usize;
    let global_task_id = namespace.resolve_global_id(namespace_tid)?;
    let target = lookup(global_task_id)?;
    if target.get_id() != global_task_id
        || target.try_get_namespace_id() != Some(namespace_tid)
        || !core::ptr::eq(target.get_namespace().as_ref(), namespace)
        || target.get_thread_group_id() != caller.get_thread_group_id()
        || live_signal_state(&target).is_none()
    {
        return None;
    }
    Some(target)
}

fn is_supported_clock(clock_id: i32) -> bool {
    matches!(
        clock_id,
        CLOCK_REALTIME
            | CLOCK_MONOTONIC
            | CLOCK_PROCESS_CPUTIME_ID
            | CLOCK_THREAD_CPUTIME_ID
            | CLOCK_MONOTONIC_RAW
            | CLOCK_REALTIME_COARSE
            | CLOCK_MONOTONIC_COARSE
            | CLOCK_BOOTTIME
    )
}

fn timespec_to_ns(ts: &TimeSpec) -> Result<u64, usize> {
    if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= NSEC_PER_SEC_I64 {
        return Err(errno::EINVAL);
    }
    let sec = ts.tv_sec as u128;
    let nsec = ts.tv_nsec as u128;
    let total = sec
        .saturating_mul(NSEC_PER_SEC_U64 as u128)
        .saturating_add(nsec);
    Ok(total.min(u64::MAX as u128) as u64)
}

fn ns_to_timespec(ns: u64) -> TimeSpec {
    let sec = (ns / NSEC_PER_SEC_U64).min(i64::MAX as u64);
    let nsec = if sec >= i64::MAX as u64 {
        (NSEC_PER_SEC_U64 - 1) as i64
    } else {
        (ns % NSEC_PER_SEC_U64) as i64
    };
    TimeSpec {
        tv_sec: sec as i64,
        tv_nsec: nsec,
    }
}

/// Linux timespec structure (matches Linux userspace)
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TimeSpec {
    pub tv_sec: i64,  // seconds
    pub tv_nsec: i64, // nanoseconds
}

/// Linux itimerspec structure used by timer_settime/gettime.
#[repr(C)]
#[derive(Clone, Copy)]
struct ItimerSpec {
    it_interval: TimeSpec,
    it_value: TimeSpec,
}

fn read_timer_spec(task: &crate::task::Task, address: usize) -> Result<ItimerSpec, usize> {
    let mut bytes = [0; 32];
    crate::library::std::usercopy::copy_from_user(task, address, &mut bytes)
        .map_err(|_| errno::EFAULT)?;
    let number = |offset| i64::from_ne_bytes(bytes[offset..offset + 8].try_into().unwrap());
    Ok(ItimerSpec {
        it_interval: TimeSpec {
            tv_sec: number(0),
            tv_nsec: number(8),
        },
        it_value: TimeSpec {
            tv_sec: number(16),
            tv_nsec: number(24),
        },
    })
}
fn write_timer_spec(
    task: &crate::task::Task,
    address: usize,
    spec: &ItimerSpec,
) -> Result<(), usize> {
    let mut bytes = [0; 32];
    for (index, value) in [
        spec.it_interval.tv_sec,
        spec.it_interval.tv_nsec,
        spec.it_value.tv_sec,
        spec.it_value.tv_nsec,
    ]
    .iter()
    .enumerate()
    {
        bytes[index * 8..index * 8 + 8].copy_from_slice(&value.to_ne_bytes());
    }
    crate::library::std::usercopy::copy_to_user(task, address, &bytes).map_err(|_| errno::EFAULT)
}

fn write_clock_timespec(
    task: &crate::task::Task,
    address: usize,
    value: &TimeSpec,
) -> Result<(), usize> {
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&value.tv_sec.to_ne_bytes());
    bytes[8..].copy_from_slice(&value.tv_nsec.to_ne_bytes());
    crate::library::std::usercopy::copy_to_user(task, address, &bytes).map_err(|_| errno::EFAULT)
}

/// Linux clock IDs (subset of commonly used ones)
pub const CLOCK_REALTIME: i32 = 0;
pub const CLOCK_MONOTONIC: i32 = 1;
pub const CLOCK_PROCESS_CPUTIME_ID: i32 = 2;
pub const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
pub const CLOCK_MONOTONIC_RAW: i32 = 4;
pub const CLOCK_REALTIME_COARSE: i32 = 5;
pub const CLOCK_MONOTONIC_COARSE: i32 = 6;
pub const CLOCK_BOOTTIME: i32 = 7;
pub const CLOCK_REALTIME_ALARM: i32 = 8;
pub const CLOCK_BOOTTIME_ALARM: i32 = 9;

const TFD_NONBLOCK: i32 = 0o00004000;
const TFD_CLOEXEC: i32 = 0o02000000;
const TFD_TIMER_CANCEL_ON_SET: i32 = 1 << 1;

/// Linux `timerfd_create` implementation.
pub fn sys_timerfd_create(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EFAULT),
    };

    let clock_id = trapframe.get_arg(0) as i32;
    let flags = trapframe.get_arg(1) as i32;

    trapframe.increment_pc_next(&task);

    let wakeup = matches!(clock_id, CLOCK_REALTIME_ALARM | CLOCK_BOOTTIME_ALARM);
    if !matches!(
        clock_id,
        CLOCK_REALTIME
            | CLOCK_MONOTONIC
            | CLOCK_BOOTTIME
            | CLOCK_REALTIME_ALARM
            | CLOCK_BOOTTIME_ALARM
    ) {
        return errno::to_result(errno::EINVAL);
    }
    if wakeup
        && !task
            .credentials
            .read()
            .permits(crate::shield::identity::RESERVE_WAKE)
    {
        return errno::to_result(errno::EPERM);
    }

    let valid_flags = TFD_NONBLOCK | TFD_CLOEXEC;
    if (flags & !valid_flags) != 0 {
        return errno::to_result(errno::EINVAL);
    }

    let nonblocking = flags & TFD_NONBLOCK != 0;
    let timer = if wakeup {
        match Timer::new_wakeup(clock_id, nonblocking) {
            Ok(timer) => timer,
            Err(_) => return errno::to_result(errno::ENOMEM),
        }
    } else {
        Timer::new(clock_id, nonblocking)
    };
    let timer = Arc::new(timer);
    let kernel_obj = KernelObject::from_timer(timer);
    let handle = match task.handle_table.insert(kernel_obj) {
        Ok(handle) => handle,
        Err(_) => return errno::to_result(errno::EMFILE),
    };

    let linux_fd = match abi.allocate_fd(handle) {
        Ok(linux_fd) => linux_fd,
        Err(_) => {
            let _ = task.handle_table.remove(handle);
            return errno::to_result(errno::EMFILE);
        }
    };

    if (flags & TFD_CLOEXEC) != 0 {
        let _ = abi.set_fd_flags(linux_fd, crate::abi::linux::generic::fs::FD_CLOEXEC);
    }
    if (flags & TFD_NONBLOCK) != 0 {
        let _ =
            abi.set_file_status_flags(linux_fd, crate::abi::linux::generic::fs::O_NONBLOCK as u32);
    }

    linux_fd
}

/// Linux `timerfd_settime` implementation.
pub fn sys_timerfd_settime(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EFAULT),
    };

    let linux_fd = trapframe.get_arg(0);
    let flags = trapframe.get_arg(1) as i32;
    let new_value_ptr = trapframe.get_arg(2);
    let old_value_ptr = trapframe.get_arg(3);

    trapframe.increment_pc_next(&task);

    let valid_flags = TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET;
    if (flags & !valid_flags) != 0 {
        return errno::to_result(errno::EINVAL);
    }
    if new_value_ptr == 0 {
        return errno::to_result(errno::EFAULT);
    }

    let handle = match abi.get_handle(linux_fd) {
        Some(handle) => handle,
        None => return errno::to_result(errno::EBADF),
    };
    let kernel_obj = match task.handle_table.get(handle) {
        Some(kernel_obj) => kernel_obj,
        None => return errno::to_result(errno::EBADF),
    };
    let timer = match kernel_obj.as_timer() {
        Some(timer) => timer,
        None => return errno::to_result(errno::EINVAL),
    };
    if timer.is_wakeup()
        && !task
            .credentials
            .read()
            .permits(crate::shield::identity::RESERVE_WAKE)
    {
        return errno::to_result(errno::EPERM);
    }

    let new_spec = match read_timer_spec(&task, new_value_ptr) {
        Ok(spec) => spec,
        Err(error) => return errno::to_result(error),
    };

    let first_ns = match timespec_to_ns(&new_spec.it_value) {
        Ok(ns) => ns,
        Err(errno_val) => return errno::to_result(errno_val),
    };
    let interval_ns = match timespec_to_ns(&new_spec.it_interval) {
        Ok(ns) => ns,
        Err(errno_val) => return errno::to_result(errno_val),
    };

    if old_value_ptr != 0 {
        let (remaining_ns, previous_interval_ns) = timer.snapshot();
        let snapshot = ItimerSpec {
            it_interval: ns_to_timespec(previous_interval_ns),
            it_value: ns_to_timespec(remaining_ns),
        };
        if let Err(error) = write_timer_spec(&task, old_value_ptr, &snapshot) {
            return errno::to_result(error);
        }
    }

    let absolute = (flags & TIMER_ABSTIME) != 0;
    if absolute && matches!(timer.clock_id(), CLOCK_REALTIME | CLOCK_REALTIME_ALARM) {
        return timer
            .set_wall_time(first_ns, interval_ns, flags & TFD_TIMER_CANCEL_ON_SET != 0)
            .map_or_else(|_| errno::to_result(errno::ENOMEM), |_| 0);
    }

    timer.set_time(first_ns, interval_ns, absolute);
    0
}

/// Linux `timerfd_gettime` implementation.
pub fn sys_timerfd_gettime(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EFAULT),
    };

    let linux_fd = trapframe.get_arg(0);
    let curr_value_ptr = trapframe.get_arg(1);

    trapframe.increment_pc_next(&task);

    if curr_value_ptr == 0 {
        return errno::to_result(errno::EFAULT);
    }

    let handle = match abi.get_handle(linux_fd) {
        Some(handle) => handle,
        None => return errno::to_result(errno::EBADF),
    };
    let kernel_obj = match task.handle_table.get(handle) {
        Some(kernel_obj) => kernel_obj,
        None => return errno::to_result(errno::EBADF),
    };
    let timer = match kernel_obj.as_timer() {
        Some(timer) => timer,
        None => return errno::to_result(errno::EINVAL),
    };

    let (remaining_ns, interval_ns) = timer.snapshot();
    let snapshot = ItimerSpec {
        it_interval: ns_to_timespec(interval_ns),
        it_value: ns_to_timespec(remaining_ns),
    };
    write_timer_spec(&task, curr_value_ptr, &snapshot).map_or_else(errno::to_result, |_| 0)
}

/// Linux `timer_create` implementation.
///
/// Returns 0 on success or negative errno on failure.
pub fn sys_timer_create(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EFAULT),
    };

    let clock_id = trapframe.get_arg(0) as i32;
    let sevp_ptr = trapframe.get_arg(1);
    let timerid_ptr = trapframe.get_arg(2);

    trapframe.increment_pc_next(&task);

    if !is_supported_clock(clock_id) {
        return errno::to_result(errno::EINVAL);
    }

    if timerid_ptr == 0 {
        return errno::to_result(errno::EFAULT);
    }

    // Defaults if user does not supply struct sigevent
    let mut sigev_notify = SIGEV_SIGNAL;
    let mut sigev_signo = LinuxSignal::SIGALRM as i32;
    let mut sigev_value = 0u64;
    let mut thread_target = None;

    if sevp_ptr != 0 {
        let sigevent = match read_sigevent(&task, sevp_ptr) {
            Ok(sigevent) => sigevent,
            Err(error) => return errno::to_result(error),
        };
        sigev_value = sigevent.value;
        sigev_signo = sigevent.signo;
        sigev_notify = sigevent.notify;

        match sigev_notify {
            SIGEV_SIGNAL => {
                if sigev_signo <= 0 || LinuxSignal::from_u32(sigev_signo as u32).is_none() {
                    return errno::to_result(errno::EINVAL);
                }
            }
            SIGEV_NONE => {
                // No additional validation needed
            }
            SIGEV_THREAD_ID => {
                if sigev_signo <= 0 || LinuxSignal::from_u32(sigev_signo as u32).is_none() {
                    return errno::to_result(errno::EINVAL);
                }
                let namespace = task.get_namespace();
                let target = match resolve_thread_target(
                    &task,
                    &namespace,
                    sigevent.thread_id,
                    crate::sched::scheduler::get_task_by_id,
                ) {
                    Some(target) => target,
                    None => return errno::to_result(errno::EINVAL),
                };
                thread_target = Some(Arc::downgrade(&target));
            }
            SIGEV_THREAD => {
                // SIGEV_THREAD starts a userspace thread through pthreads and
                // is not a kernel timer primitive.
                return errno::to_result(errno::ENOSYS);
            }
            _ => {
                return errno::to_result(errno::EINVAL);
            }
        }
    }

    let signal_state = abi.signal_state.clone();
    let timer_id = match abi.create_posix_timer(|timer_id| {
        Arc::new(PosixTimer::new_with_thread_target(
            timer_id,
            clock_id,
            sigev_notify,
            sigev_signo,
            sigev_value,
            task.get_id(),
            signal_state,
            thread_target,
        ))
    }) {
        Ok(timer_id) => timer_id,
        Err(()) => return errno::to_result(errno::EAGAIN),
    };

    if let Err(error) = commit_timer_id(abi, &task, timer_id, timerid_ptr) {
        return errno::to_result(error);
    }

    trapframe.set_return_value(0);
    0
}

/// Linux `timer_settime` implementation.
pub fn sys_timer_settime(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EFAULT),
    };

    let timer_id = trapframe.get_arg(0) as u64;
    let flags = trapframe.get_arg(1) as i32;
    let new_value_ptr = trapframe.get_arg(2);
    let old_value_ptr = trapframe.get_arg(3);

    trapframe.increment_pc_next(&task);

    if (flags & !TIMER_ABSTIME) != 0 {
        return errno::to_result(errno::EINVAL);
    }
    if (flags & TIMER_ABSTIME) != 0 {
        return errno::to_result(errno::ENOSYS);
    }
    if new_value_ptr == 0 {
        return errno::to_result(errno::EINVAL);
    }

    let timer = match abi.get_posix_timer(timer_id) {
        Some(timer) => timer,
        None => return errno::to_result(errno::EINVAL),
    };

    let new_spec = match read_timer_spec(&task, new_value_ptr) {
        Ok(value) => value,
        Err(error) => return errno::to_result(error),
    };

    let first_ns = match timespec_to_ns(&new_spec.it_value) {
        Ok(ns) => ns,
        Err(errno_val) => return errno::to_result(errno_val),
    };
    let interval_ns = match timespec_to_ns(&new_spec.it_interval) {
        Ok(ns) => ns,
        Err(errno_val) => return errno::to_result(errno_val),
    };

    if old_value_ptr != 0 {
        let (remaining_ns, previous_interval_ns) = timer.snapshot();
        let snapshot = ItimerSpec {
            it_interval: ns_to_timespec(previous_interval_ns),
            it_value: ns_to_timespec(remaining_ns),
        };
        if let Err(error) = write_timer_spec(&task, old_value_ptr, &snapshot) {
            return errno::to_result(error);
        }
    }

    timer.schedule(first_ns, interval_ns);

    trapframe.set_return_value(0);
    0
}

const ITIMER_REAL: usize = 0;

/// A `struct itimerval` as (interval, value) in nanoseconds.
fn read_itimerval(task: &crate::task::Task, address: usize) -> Result<(u64, u64), usize> {
    let mut bytes = [0; 32];
    crate::library::std::usercopy::copy_from_user(task, address, &mut bytes)
        .map_err(|_| errno::EFAULT)?;
    let number = |offset| i64::from_ne_bytes(bytes[offset..offset + 8].try_into().unwrap());
    let duration = |seconds: i64, micros: i64| {
        if seconds < 0 || !(0..1_000_000).contains(&micros) {
            return Err(errno::EINVAL);
        }
        Ok((seconds as u64)
            .saturating_mul(NSEC_PER_SEC_U64)
            .saturating_add(micros as u64 * 1_000))
    };
    Ok((
        duration(number(0), number(8))?,
        duration(number(16), number(24))?,
    ))
}

fn write_itimerval(
    task: &crate::task::Task,
    address: usize,
    interval_ns: u64,
    value_ns: u64,
) -> Result<(), usize> {
    let mut bytes = [0u8; 32];
    // A pending expiry never reads as zero, which would mean disarmed.
    let micros = |ns: u64| ns.div_ceil(1_000);
    for (offset, ns) in [(0, interval_ns), (16, value_ns)] {
        let total = micros(ns);
        bytes[offset..offset + 8].copy_from_slice(&((total / 1_000_000) as i64).to_ne_bytes());
        bytes[offset + 8..offset + 16].copy_from_slice(&((total % 1_000_000) as i64).to_ne_bytes());
    }
    crate::library::std::usercopy::copy_to_user(task, address, &bytes).map_err(|_| errno::EFAULT)
}

/// Linux `setitimer`: `ITIMER_REAL` only, which also backs libc's `alarm`.
pub fn sys_setitimer(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EFAULT),
    };
    let which = trapframe.get_arg(0);
    let new_value_ptr = trapframe.get_arg(1);
    let old_value_ptr = trapframe.get_arg(2);
    trapframe.increment_pc_next(&task);
    if which != ITIMER_REAL {
        return errno::to_result(errno::EINVAL);
    }
    let new_value = if new_value_ptr == 0 {
        None
    } else {
        match read_itimerval(&task, new_value_ptr) {
            Ok(value) => Some(value),
            Err(error) => return errno::to_result(error),
        }
    };
    let timer = abi.itimer_real(task.get_id());
    if old_value_ptr != 0 {
        let (remaining_ns, interval_ns) = timer.snapshot();
        if let Err(error) = write_itimerval(&task, old_value_ptr, interval_ns, remaining_ns) {
            return errno::to_result(error);
        }
    }
    if let Some((interval_ns, value_ns)) = new_value {
        timer.schedule(value_ns, interval_ns);
    }
    0
}

/// Linux `getitimer`: `ITIMER_REAL` only.
pub fn sys_getitimer(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EFAULT),
    };
    let which = trapframe.get_arg(0);
    let value_ptr = trapframe.get_arg(1);
    trapframe.increment_pc_next(&task);
    if which != ITIMER_REAL {
        return errno::to_result(errno::EINVAL);
    }
    let (remaining_ns, interval_ns) = abi.itimer_real(task.get_id()).snapshot();
    match write_itimerval(&task, value_ptr, interval_ns, remaining_ns) {
        Ok(()) => 0,
        Err(error) => errno::to_result(error),
    }
}

/// Linux `timer_gettime` implementation.
pub fn sys_timer_gettime(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EFAULT),
    };

    let timer_id = trapframe.get_arg(0) as u64;
    let setting_ptr = trapframe.get_arg(1);

    trapframe.increment_pc_next(&task);

    if setting_ptr == 0 {
        return errno::to_result(errno::EFAULT);
    }

    let timer = match abi.get_posix_timer(timer_id) {
        Some(timer) => timer,
        None => return errno::to_result(errno::EINVAL),
    };

    let (remaining_ns, interval_ns) = timer.snapshot();
    let current = ItimerSpec {
        it_interval: ns_to_timespec(interval_ns),
        it_value: ns_to_timespec(remaining_ns),
    };

    if let Err(error) = write_timer_spec(&task, setting_ptr, &current) {
        return errno::to_result(error);
    }

    trapframe.set_return_value(0);
    0
}

/// Linux `timer_getoverrun` implementation (simple stub returning 0).
pub fn sys_timer_getoverrun(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EFAULT),
    };

    let timer_id = trapframe.get_arg(0) as u64;

    trapframe.increment_pc_next(&task);

    let timer = match abi.get_posix_timer(timer_id) {
        Some(timer) => timer,
        None => return errno::to_result(errno::EINVAL),
    };

    let overrun = {
        let state = timer.state();
        state.overrun_count as usize
    };

    trapframe.set_return_value(overrun);
    overrun
}

/// Linux `timer_delete` implementation.
pub fn sys_timer_delete(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EFAULT),
    };

    let timer_id = trapframe.get_arg(0) as u64;

    trapframe.increment_pc_next(&task);

    let timer = match abi.remove_posix_timer(timer_id) {
        Some(timer) => timer,
        None => return errno::to_result(errno::EINVAL),
    };

    timer.cancel();

    trapframe.set_return_value(0);
    0
}

/// Linux gettimeofday uses two signed 64-bit fields on our LP64 ABIs.
/// Unlike clock_gettime, its fractional field is in microseconds.
pub fn sys_gettimeofday(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().expect("No current task found");
    let timeval_ptr = trapframe.get_arg(0);
    let timezone_ptr = trapframe.get_arg(1);
    trapframe.increment_pc_next(&task);
    let now = system_time_ns().unwrap_or_else(current_time_ns);
    write_gettimeofday(&task, timeval_ptr, timezone_ptr, now)
        .map(|()| 0)
        .unwrap_or_else(errno::to_result)
}

fn write_gettimeofday(
    task: &crate::task::Task,
    timeval_ptr: usize,
    timezone_ptr: usize,
    now_ns: u64,
) -> Result<(), usize> {
    use crate::library::std::usercopy::copy_to_user;

    if timeval_ptr != 0 {
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&((now_ns / NSEC_PER_SEC_U64) as i64).to_ne_bytes());
        bytes[8..].copy_from_slice(&(((now_ns % NSEC_PER_SEC_U64) / 1000) as i64).to_ne_bytes());
        copy_to_user(task, timeval_ptr, &bytes).map_err(|_| errno::EFAULT)?;
    }
    if timezone_ptr != 0 {
        // Scarlet keeps wall time in UTC; no legacy timezone/DST adjustment.
        copy_to_user(task, timezone_ptr, &[0u8; 8]).map_err(|_| errno::EFAULT)?;
    }
    Ok(())
}

/// sys_clock_gettime - Get time from specified clock
///
/// Arguments:
/// - a0 (x10): clock_id - which clock to read from
/// - a1 (x11): timespec - pointer to timespec structure to fill
///
/// Returns:
/// - 0 on success
/// - -EINVAL (-22) for invalid clock_id
/// - -EFAULT (-14) for invalid timespec pointer
/// Trapframe-free core of Linux `clock_gettime(2)`.
pub(crate) fn clock_gettime_args(task: &Task, clock_id: i32, timespec_ptr: usize) -> usize {
    // Get the current time based on the clock type
    let timespec = match clock_id {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE | CLOCK_REALTIME_ALARM => {
            // Wall clock (Unix epoch). Falls back to monotonic if no RTC has
            // initialized the wall clock yet (e.g. RTC-less hardware), so that
            // clock_gettime never fails for REALTIME.
            let ns = crate::time::system_time_ns().unwrap_or_else(current_time_ns);
            ns_to_timespec(ns)
        }
        CLOCK_MONOTONIC | CLOCK_MONOTONIC_RAW | CLOCK_MONOTONIC_COARSE => {
            // Monotonic time since boot
            let time_us = current_time();
            TimeSpec {
                tv_sec: (time_us / 1_000_000) as i64,
                tv_nsec: ((time_us % 1_000_000) * 1000) as i64,
            }
        }
        CLOCK_BOOTTIME | CLOCK_BOOTTIME_ALARM => {
            // Boot time (same as monotonic for now)
            let time_us = current_time();
            TimeSpec {
                tv_sec: (time_us / 1_000_000) as i64,
                tv_nsec: ((time_us % 1_000_000) * 1000) as i64,
            }
        }
        CLOCK_PROCESS_CPUTIME_ID | CLOCK_THREAD_CPUTIME_ID => {
            // CPU time for process/thread (simplified implementation)
            // In a full implementation, this would track actual CPU time
            let time_us = current_time();
            TimeSpec {
                tv_sec: (time_us / 1_000_000) as i64,
                tv_nsec: ((time_us % 1_000_000) * 1000) as i64,
            }
        }
        _ => {
            return (-22_isize) as usize; // -EINVAL
        }
    };

    write_clock_timespec(task, timespec_ptr, &timespec).map_or_else(errno::to_result, |_| 0)
}

pub fn sys_clock_gettime(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().expect("No current task found");
    let clock_id = trapframe.get_arg(0) as i32;
    trapframe.increment_pc_next(&task);
    let timespec_ptr = trapframe.get_arg(1);
    clock_gettime_args(&task, clock_id, timespec_ptr)
}

/// Sleep relative to monotonic time, validating the Linux timespec and writing
/// the unslept interval when an interruptible wake wins.
pub fn sys_nanosleep(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let requested = trapframe.get_arg(0);
    let remaining = trapframe.get_arg(1);
    clock_sleep(abi, trapframe, CLOCK_MONOTONIC, 0, requested, remaining)
}

/// Linux clock_nanosleep. Absolute realtime waits recheck the wall clock at
/// least once per second so an RTC correction does not become a permanently
/// stale monotonic deadline. CPU clocks do not yet have scheduler accounting.
pub fn sys_clock_nanosleep(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let clock_id = trapframe.get_arg(0) as i32;
    let flags = trapframe.get_arg(1) as i32;
    let requested = trapframe.get_arg(2);
    let remaining = trapframe.get_arg(3);
    clock_sleep(abi, trapframe, clock_id, flags, requested, remaining)
}

fn sleep_clock_now(clock_id: i32) -> u64 {
    if clock_id == CLOCK_REALTIME {
        system_time_ns().unwrap_or_else(current_time_ns)
    } else {
        current_time_ns()
    }
}

fn clock_sleep(
    abi: &LinuxAbi,
    trapframe: &mut Trapframe,
    clock_id: i32,
    flags: i32,
    requested_ptr: usize,
    remaining_ptr: usize,
) -> usize {
    use crate::library::std::usercopy::{copy_from_user, copy_to_user};

    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EFAULT),
    };
    trapframe.increment_pc_next(&task);
    if flags & !TIMER_ABSTIME != 0 {
        return errno::to_result(errno::EINVAL);
    }
    match clock_id {
        CLOCK_REALTIME | CLOCK_MONOTONIC | CLOCK_BOOTTIME => {}
        CLOCK_PROCESS_CPUTIME_ID => return errno::to_result(errno::EOPNOTSUPP),
        _ => return errno::to_result(errno::EINVAL),
    }
    let mut bytes = [0; 16];
    if copy_from_user(&task, requested_ptr, &mut bytes).is_err() {
        return errno::to_result(errno::EFAULT);
    }
    let requested = TimeSpec {
        tv_sec: i64::from_ne_bytes(bytes[..8].try_into().unwrap()),
        tv_nsec: i64::from_ne_bytes(bytes[8..].try_into().unwrap()),
    };
    let requested_ns = match timespec_to_ns(&requested) {
        Ok(ns) => ns,
        Err(error) => return errno::to_result(error),
    };
    let absolute = flags & TIMER_ABSTIME != 0;
    // A relative CLOCK_REALTIME sleep is unaffected by wall-clock changes.
    let deadline_clock = if absolute { clock_id } else { CLOCK_MONOTONIC };
    let deadline = if absolute {
        requested_ns
    } else {
        current_time_ns().saturating_add(requested_ns)
    };
    loop {
        let remaining_ns = deadline.saturating_sub(sleep_clock_now(deadline_clock));
        if remaining_ns == 0 {
            return 0;
        }
        let interrupted = if abi.has_pending_signals() {
            true
        } else {
            let interval = if deadline_clock == CLOCK_REALTIME {
                remaining_ns.min(NSEC_PER_SEC_U64)
            } else {
                remaining_ns
            };
            // No event producer owns this private queue; only its timeout or
            // an interruptible task wake can end the wait.
            Arc::new(Waker::new_interruptible("linux_clock_nanosleep")).wait_with_timeout_owned(
                task.get_id(),
                trapframe,
                interval,
            )
        };
        if interrupted {
            if !absolute && remaining_ptr != 0 {
                let remaining = ns_to_timespec(deadline.saturating_sub(current_time_ns()));
                bytes[..8].copy_from_slice(&remaining.tv_sec.to_ne_bytes());
                bytes[8..].copy_from_slice(&remaining.tv_nsec.to_ne_bytes());
                if copy_to_user(&task, remaining_ptr, &bytes).is_err() {
                    return errno::to_result(errno::EFAULT);
                }
            }
            return errno::to_result(errno::EINTR);
        }
    }
}

/// Linux sys_clock_getres implementation (stub)
///
/// Get clock resolution. This is a stub implementation that
/// returns a reasonable resolution for the specified clock.
///
/// Arguments:
/// - abi: LinuxAbi context
/// - trapframe: Trapframe containing syscall arguments
///   - arg0: clk_id (clock ID)
///   - arg1: res (pointer to timespec structure for resolution)
///
/// Returns:
/// - 0 on success
/// - usize::MAX on error
pub fn sys_clock_getres(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return usize::MAX,
    };

    let clock_id = trapframe.get_arg(0) as i32;
    let res_ptr = trapframe.get_arg(1);

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);

    let tv_nsec = match clock_id {
        // Clocks are read from the hardware counter and timers are
        // programmed in nanoseconds. Only the coarse clocks promise less.
        CLOCK_REALTIME
        | CLOCK_MONOTONIC
        | CLOCK_PROCESS_CPUTIME_ID
        | CLOCK_THREAD_CPUTIME_ID
        | CLOCK_MONOTONIC_RAW
        | CLOCK_BOOTTIME
        | CLOCK_REALTIME_ALARM
        | CLOCK_BOOTTIME_ALARM => 1,
        CLOCK_REALTIME_COARSE | CLOCK_MONOTONIC_COARSE => 4_000_000,
        _ => return errno::to_result(errno::EINVAL),
    };
    if res_ptr == 0 {
        return 0;
    }
    let resolution = TimeSpec { tv_sec: 0, tv_nsec };
    write_clock_timespec(&task, res_ptr, &resolution).map_or_else(errno::to_result, |_| 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task_in_namespace(
        name: &str,
        global_id: usize,
        thread_group_id: usize,
        namespace: &Arc<crate::task::namespace::TaskNamespace>,
    ) -> Arc<crate::task::Task> {
        let mut task = crate::task::Task::new_with_namespace(
            name.into(),
            0,
            crate::task::TaskType::User,
            namespace.clone(),
        );
        task.set_id(global_id);
        task.set_namespace_id(global_id);
        task.set_thread_group_id(thread_group_id);
        task.set_state(crate::task::TaskState::Running);
        namespace.register_mapping(global_id, global_id);
        Arc::new(task)
    }

    #[test_case]
    fn timerfd_specs_cross_user_pages_and_reject_an_unmapped_tail() {
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::task::{Task, TaskType};
        let task = Task::new("timerfd-usercopy".into(), 0, TaskType::User);
        let base = USER_STACK_END - 2 * PAGE_SIZE;
        task.allocate_stack_pages(base, 2).unwrap();
        let spec = ItimerSpec {
            it_interval: TimeSpec {
                tv_sec: 2,
                tv_nsec: 3,
            },
            it_value: TimeSpec {
                tv_sec: 4,
                tv_nsec: 5,
            },
        };
        write_timer_spec(&task, base + PAGE_SIZE - 16, &spec).unwrap();
        let read = read_timer_spec(&task, base + PAGE_SIZE - 16).unwrap();
        assert_eq!(
            (
                read.it_interval.tv_sec,
                read.it_interval.tv_nsec,
                read.it_value.tv_sec,
                read.it_value.tv_nsec
            ),
            (2, 3, 4, 5)
        );
        assert!(matches!(
            read_timer_spec(&task, USER_STACK_END - 16),
            Err(errno::EFAULT)
        ));
        assert_eq!(
            write_timer_spec(&task, USER_STACK_END - 16, &spec),
            Err(errno::EFAULT)
        );
    }

    #[test_case]
    fn timer_create_reads_64_byte_sigevent_across_user_pages() {
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::library::std::usercopy::copy_to_user;
        use crate::task::{Task, TaskType};

        let task = Task::new("timer-create-sigevent".into(), 0, TaskType::User);
        let base = USER_STACK_END - 2 * PAGE_SIZE;
        task.allocate_stack_pages(base, 2).unwrap();
        let address = base + PAGE_SIZE - 40;
        let mut bytes = [0xa5; SIGEVENT_SIZE];
        bytes[..8].copy_from_slice(&0x1122_3344_5566_7788u64.to_ne_bytes());
        bytes[SIGEVENT_SIGNO_OFFSET..SIGEVENT_SIGNO_OFFSET + 4]
            .copy_from_slice(&(LinuxSignal::SIGUSR1 as i32).to_ne_bytes());
        bytes[SIGEVENT_NOTIFY_OFFSET..SIGEVENT_NOTIFY_OFFSET + 4]
            .copy_from_slice(&SIGEV_THREAD_ID.to_ne_bytes());
        bytes[SIGEVENT_THREAD_ID_OFFSET..SIGEVENT_THREAD_ID_OFFSET + 4]
            .copy_from_slice(&73i32.to_ne_bytes());
        copy_to_user(&task, address, &bytes).unwrap();

        assert_eq!(
            read_sigevent(&task, address),
            Ok(LinuxSigEvent {
                value: 0x1122_3344_5566_7788,
                signo: LinuxSignal::SIGUSR1 as i32,
                notify: SIGEV_THREAD_ID,
                thread_id: 73,
            })
        );
        assert_eq!(
            read_sigevent(&task, USER_STACK_END - 40),
            Err(errno::EFAULT)
        );
    }

    #[test_case]
    fn timer_create_writes_4_byte_timer_id_across_cow_page() {
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::library::std::usercopy::{copy_from_user, copy_to_user};
        use crate::task::{CloneFlags, Task, TaskType};

        let parent = Task::new("timer-create-id-cow".into(), 0, TaskType::User);
        parent
            .vm_manager
            .set_asid(crate::arch::vm::alloc_virtual_address_space());
        let base = USER_STACK_END - 2 * PAGE_SIZE;
        parent.allocate_stack_pages(base, 2).unwrap();
        let address = base + PAGE_SIZE - 2;
        copy_to_user(&parent, address - 6, &[0xa5; 12]).unwrap();
        let child = parent.clone_task(CloneFlags::default()).unwrap();

        write_timer_id(&child, address, 0x1020_3040).unwrap();
        let mut child_bytes = [0; 12];
        copy_from_user(&child, address - 6, &mut child_bytes).unwrap();
        assert_eq!(&child_bytes[..6], &[0xa5; 6]);
        assert_eq!(
            i32::from_ne_bytes(child_bytes[6..10].try_into().unwrap()),
            0x1020_3040
        );
        assert_eq!(&child_bytes[10..], &[0xa5; 2]);

        let mut parent_bytes = [0; 12];
        copy_from_user(&parent, address - 6, &mut parent_bytes).unwrap();
        assert_eq!(parent_bytes, [0xa5; 12]);
        assert_eq!(
            write_timer_id(&parent, USER_STACK_END - 2, 7),
            Err(errno::EFAULT)
        );
    }

    #[test_case]
    fn timer_create_output_failure_rolls_back_timer_registration() {
        use crate::environment::USER_STACK_END;
        use crate::task::{Task, TaskType};

        let task = Task::new("timer-create-rollback".into(), 0, TaskType::User);
        let abi = LinuxAbi::default();
        let signal_state = abi.signal_state.clone();
        let timer_id = abi
            .create_posix_timer(|timer_id| {
                Arc::new(PosixTimer::new(
                    timer_id,
                    CLOCK_MONOTONIC,
                    SIGEV_SIGNAL,
                    LinuxSignal::SIGALRM as i32,
                    0,
                    10,
                    signal_state,
                ))
            })
            .unwrap();

        assert_eq!(
            commit_timer_id(&abi, &task, timer_id, USER_STACK_END),
            Err(errno::EFAULT)
        );
        assert!(abi.get_posix_timer(timer_id).is_none());
    }

    #[test_case]
    fn posix_timer_gettime_preserves_fork_cow_and_settime_failure_preserves_timer() {
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::library::std::usercopy::{copy_from_user, copy_to_user};
        use crate::task::{
            CloneFlags, Task, TaskType, clear_mock_current_task, set_mock_current_task,
        };
        let parent = Task::new("posix-timer-cow".into(), 0, TaskType::User);
        parent
            .vm_manager
            .set_asid(crate::arch::vm::alloc_virtual_address_space());
        let base = USER_STACK_END - 2 * PAGE_SIZE;
        parent.allocate_stack_pages(base, 2).unwrap();
        let address = base + PAGE_SIZE - 16;
        copy_to_user(&parent, address - 8, &[0xa5; 48]).unwrap();
        let mut child = parent.clone_task(CloneFlags::default()).unwrap();
        child.set_id(1);
        let child = Arc::new(child);
        set_mock_current_task(child.clone());
        let mut abi = LinuxAbi::default();
        let id = abi
            .create_posix_timer(|id| {
                Arc::new(PosixTimer::new(
                    id,
                    CLOCK_MONOTONIC,
                    SIGEV_NONE,
                    0,
                    0,
                    child.get_id(),
                    abi.signal_state.clone(),
                ))
            })
            .unwrap();
        let mut frame = crate::abi::linux::generic::test_support::syscall_frame(&child);
        frame.set_arg(0, id as usize);
        frame.set_arg(1, address);
        assert_eq!(sys_timer_gettime(&mut abi, &mut frame), 0);
        let mut output = [0; 48];
        copy_from_user(&child, address - 8, &mut output).unwrap();
        assert_eq!(&output[..8], &[0xa5; 8]);
        assert_eq!(&output[8..40], &[0; 32]);
        assert_eq!(&output[40..], &[0xa5; 8]);
        copy_from_user(&parent, address - 8, &mut output).unwrap();
        assert_eq!(output, [0xa5; 48]);
        write_timer_spec(
            &child,
            address,
            &ItimerSpec {
                it_interval: TimeSpec {
                    tv_sec: 60,
                    tv_nsec: 0,
                },
                it_value: TimeSpec {
                    tv_sec: 3600,
                    tv_nsec: 0,
                },
            },
        )
        .unwrap();
        frame.set_arg(0, id as usize);
        frame.set_arg(1, 0);
        frame.set_arg(2, address);
        frame.set_arg(3, USER_STACK_END - 16);
        assert_eq!(
            sys_timer_settime(&mut abi, &mut frame),
            errno::to_result(errno::EFAULT)
        );
        assert_eq!(abi.get_posix_timer(id).unwrap().snapshot(), (0, 0));
        clear_mock_current_task();
    }

    #[test_case]
    fn sigev_thread_id_requires_live_same_process_namespace_target() {
        let namespace = crate::task::namespace::TaskNamespace::new_root("timer-target".into());
        let caller = task_in_namespace("timer-caller", 10, 10, &namespace);
        let target = task_in_namespace("timer-target", 11, 10, &namespace);
        let target_abi = LinuxAbi::default();
        target_abi.bind_task_signals(&target);
        assert_eq!(
            resolve_thread_target(&caller, &namespace, 11, |_| Some(target.clone()))
                .map(|task| task.get_id()),
            Some(11)
        );

        let other_process = task_in_namespace("timer-other-process", 12, 12, &namespace);
        other_process.set_state(crate::task::TaskState::Running);
        let other_abi = LinuxAbi::default();
        other_abi.bind_task_signals(&other_process);
        assert!(
            resolve_thread_target(&caller, &namespace, 12, |_| { Some(other_process.clone()) })
                .is_none()
        );

        let dead = task_in_namespace("timer-dead-thread", 13, 10, &namespace);
        let dead_abi = LinuxAbi::default();
        dead_abi.bind_task_signals(&dead);
        dead.set_state(crate::task::TaskState::Zombie);
        assert!(resolve_thread_target(&caller, &namespace, 13, |_| Some(dead.clone())).is_none());
    }

    #[test_case]
    fn sigev_thread_id_expiration_targets_only_named_thread() {
        let namespace = crate::task::namespace::TaskNamespace::new_root("timer-expire".into());
        let caller = task_in_namespace("timer-expire-caller", 20, 20, &namespace);
        let target = task_in_namespace("timer-expire-target", 21, 20, &namespace);
        let caller_abi = LinuxAbi::default();
        caller_abi.bind_task_signals(&caller);
        let target_abi = LinuxAbi::default();
        target_abi.bind_task_signals(&target);
        let timer = PosixTimer::new_with_thread_target(
            1,
            CLOCK_MONOTONIC,
            SIGEV_THREAD_ID,
            LinuxSignal::SIGUSR2 as i32,
            0,
            caller.get_id(),
            caller_abi.signal_state.clone(),
            Some(Arc::downgrade(&target)),
        );
        {
            let mut state = timer.state();
            state.active = true;
            state.generation = 1;
            state.interval_ns = 0;
            state.next_deadline_ns = Some(get_time_ns());
        }

        timer.handler.clone().on_timer_expired(1);

        assert!(
            target_abi
                .signal_state
                .lock()
                .is_pending(LinuxSignal::SIGUSR2)
        );
        assert!(
            !caller_abi
                .signal_state
                .lock()
                .is_pending(LinuxSignal::SIGUSR2)
        );
    }

    #[test_case]
    fn clock_timespec_is_page_split_and_fork_cow_isolated() {
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::library::std::usercopy::{copy_from_user, copy_to_user};
        use crate::task::{CloneFlags, Task, TaskType};

        let parent = Task::new("linux-clock-cow".into(), 0, TaskType::User);
        parent
            .vm_manager
            .set_asid(crate::arch::vm::alloc_virtual_address_space());
        let base = USER_STACK_END - 2 * PAGE_SIZE;
        parent.allocate_stack_pages(base, 2).unwrap();
        copy_to_user(&parent, base + PAGE_SIZE - 8, &[0xa5; 24]).unwrap();
        let child = parent.clone_task(CloneFlags::default()).unwrap();
        let value = TimeSpec {
            tv_sec: 123,
            tv_nsec: 456,
        };
        write_clock_timespec(&child, base + PAGE_SIZE - 8, &value).unwrap();

        let mut child_bytes = [0; 24];
        copy_from_user(&child, base + PAGE_SIZE - 8, &mut child_bytes).unwrap();
        assert_eq!(
            i64::from_ne_bytes(child_bytes[..8].try_into().unwrap()),
            123
        );
        assert_eq!(
            i64::from_ne_bytes(child_bytes[8..16].try_into().unwrap()),
            456
        );
        assert_eq!(&child_bytes[16..], &[0xa5; 8]);
        let mut parent_bytes = [0; 24];
        copy_from_user(&parent, base + PAGE_SIZE - 8, &mut parent_bytes).unwrap();
        assert_eq!(parent_bytes, [0xa5; 24]);
        assert_eq!(
            write_clock_timespec(&parent, USER_STACK_END - 8, &value),
            Err(errno::EFAULT)
        );
    }

    #[test_case]
    fn gettimeofday_writes_microseconds_across_user_pages() {
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::library::std::usercopy::{copy_from_user, copy_to_user};
        use crate::task::{Task, TaskType};

        let task = Task::new("linux-gettimeofday".into(), 0, TaskType::User);
        let base = USER_STACK_END - 2 * PAGE_SIZE;
        task.allocate_stack_pages(base, 2).unwrap();
        let timeval = base + PAGE_SIZE - 8;
        let timezone = base + 32;
        copy_to_user(&task, timeval - 8, &[0xa5; 32]).unwrap();
        copy_to_user(&task, timezone, &[0xa5; 8]).unwrap();
        assert_eq!(
            write_gettimeofday(&task, timeval, timezone, 12_987_654_999),
            Ok(())
        );
        let mut bytes = [0; 32];
        copy_from_user(&task, timeval - 8, &mut bytes).unwrap();
        assert_eq!(&bytes[..8], &[0xa5; 8]);
        assert_eq!(i64::from_ne_bytes(bytes[8..16].try_into().unwrap()), 12);
        assert_eq!(
            i64::from_ne_bytes(bytes[16..24].try_into().unwrap()),
            987_654
        );
        assert_eq!(&bytes[24..], &[0xa5; 8]);
        let mut tz = [0xa5; 8];
        copy_from_user(&task, timezone, &mut tz).unwrap();
        assert_eq!(tz, [0; 8]);
        assert_eq!(write_gettimeofday(&task, 0, 0, 0), Ok(()));
        assert_eq!(
            write_gettimeofday(&task, USER_STACK_END, 0, 0),
            Err(errno::EFAULT)
        );
        assert_eq!(
            write_gettimeofday(&task, 0, USER_STACK_END, 0),
            Err(errno::EFAULT)
        );
    }

    #[test_case]
    fn test_timespec_size() {
        // Ensure TimeSpec matches Linux ABI
        assert_eq!(core::mem::size_of::<TimeSpec>(), 16);
        assert_eq!(core::mem::align_of::<TimeSpec>(), 8);
    }

    #[test_case]
    fn test_clock_constants() {
        // Verify clock constants match Linux values
        assert_eq!(CLOCK_REALTIME, 0);
        assert_eq!(CLOCK_MONOTONIC, 1);
        assert_eq!(CLOCK_PROCESS_CPUTIME_ID, 2);
        assert_eq!(CLOCK_THREAD_CPUTIME_ID, 3);
    }
}
