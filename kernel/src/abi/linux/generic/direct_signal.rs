//! Signals in a unikernel.
//!
//! An application calls the kernel as functions, so there is no return to
//! user mode on which the kernel could build a signal frame. A signal the
//! calling thread sends itself (`raise`, `abort`, `kill(getpid(), ...)`) is
//! acted on before the call returns instead: its handler is called as a
//! function, or the default action ends the application. A blocked signal
//! waits until `rt_sigprocmask` unblocks it, which is how libc's `raise` and
//! `abort` deliver.
//!
//! Nothing interrupts a running thread: a signal for another thread is
//! refused, and a timer's signal stays pending.

use super::direct::{exit_with_group, invoke, invoke_synthetic};
use super::errno;
use super::signal::{LinuxSignal, SignalAction};

const SA_SIGINFO: u64 = 0x4;
const SA_NODEFER: u64 = 0x4000_0000;
const SA_RESETHAND: u64 = 0x8000_0000;

/// What the next deliverable signal asks for.
enum Delivery {
    Nothing,
    Skip,
    End(LinuxSignal),
    Call {
        signal: LinuxSignal,
        handler: usize,
        siginfo: bool,
        restore: u64,
    },
}

/// The start of Linux `siginfo_t`; the rest is zero.
#[repr(C, align(8))]
struct SignalInfo {
    signo: i32,
    errno: i32,
    code: i32,
    rest: [u8; 116],
}

/// Act on the calling thread's signals that are pending and not blocked.
fn deliver_pending() {
    loop {
        let mut delivery = Delivery::Nothing;
        invoke(|abi, _task| {
            let mut state = abi.signal_state.lock();
            let Some(signal) = state.next_deliverable_signal() else {
                return 0;
            };
            let action = state.get_handler(signal);
            let sigaction = state.get_sigaction(signal);
            state.remove_pending(signal);
            delivery = match action {
                SignalAction::Terminate | SignalAction::ForceTerminate => Delivery::End(signal),
                // One application: nothing can stop or continue it.
                SignalAction::Ignore | SignalAction::Stop | SignalAction::Continue => {
                    Delivery::Skip
                }
                SignalAction::Custom(handler) => {
                    let restore = state.blocked.raw();
                    let mut blocked = restore | sigaction.mask;
                    if sigaction.flags & SA_NODEFER == 0 {
                        blocked |= 1u64 << (signal as u32 - 1);
                    }
                    let unmaskable = (1u64 << (LinuxSignal::SIGKILL as u32 - 1))
                        | (1u64 << (LinuxSignal::SIGSTOP as u32 - 1));
                    state.blocked.set_raw(blocked & !unmaskable);
                    if sigaction.flags & SA_RESETHAND != 0 {
                        state.set_handler(signal, signal.default_action());
                    }
                    Delivery::Call {
                        signal,
                        handler,
                        siginfo: sigaction.flags & SA_SIGINFO != 0,
                        restore,
                    }
                }
            };
            0
        });
        match delivery {
            Delivery::Nothing => return,
            Delivery::Skip => {}
            Delivery::End(signal) => {
                crate::println!("[unikernel] signal {} ends the application", signal as u32);
                exit_with_group(128 + signal as i32, "exit_group");
            }
            Delivery::Call {
                signal,
                handler,
                siginfo,
                restore,
            } => {
                let mut info = SignalInfo {
                    signo: signal as i32,
                    errno: 0,
                    code: 0,
                    rest: [0; 116],
                };
                // SAFETY: The application installed this address as its
                // handler with `rt_sigaction`. A handler that takes one
                // argument ignores the others. There is no interrupted
                // context to describe, so the third argument is null.
                unsafe {
                    let handler: extern "C" fn(i32, *mut SignalInfo, *mut u8) =
                        core::mem::transmute(handler);
                    handler(
                        signal as i32,
                        if siginfo {
                            &mut info
                        } else {
                            core::ptr::null_mut()
                        },
                        core::ptr::null_mut(),
                    );
                }
                invoke(|abi, _task| {
                    abi.signal_state.lock().blocked.set_raw(restore);
                    0
                });
            }
        }
    }
}

/// Make `signal` pending for the calling thread and act on it.
fn send_to_self(signal: i32) -> isize {
    if !(0..=64).contains(&signal) {
        return errno::to_result(errno::EINVAL) as isize;
    }
    if signal == 0 {
        return 0;
    }
    let Some(signal) = LinuxSignal::from_u32(signal as u32) else {
        return errno::to_result(errno::EINVAL) as isize;
    };
    invoke(|abi, _task| {
        abi.signal_state.lock().add_pending(signal);
        0
    });
    deliver_pending();
    0
}

/// `kill(2)`: the application is the only process.
pub(super) fn kill(pid: i32, signal: i32) -> isize {
    let own = invoke(|abi, task| abi.visible_thread_group_id(task)) as i32;
    if pid != 0 && pid != -1 && pid != own {
        return errno::to_result(errno::ESRCH) as isize;
    }
    send_to_self(signal)
}

/// `tkill(2)` for the calling thread.
pub(super) fn tkill(tid: i32, signal: i32) -> isize {
    let own = invoke(|_abi, task| task.get_namespace_id()) as i32;
    if tid != own {
        return errno::to_result(errno::ENOSYS) as isize;
    }
    send_to_self(signal)
}

/// `tgkill(2)` for the calling thread.
pub(super) fn tgkill(_tgid: i32, tid: i32, signal: i32) -> isize {
    tkill(tid, signal)
}

/// `rt_sigprocmask(2)`, then the signals it unblocked.
pub(super) fn rt_sigprocmask(how: usize, set: usize, oldset: usize, sigsetsize: usize) -> isize {
    let result = invoke_synthetic(
        super::signal::sys_rt_sigprocmask,
        super::Syscall::RtSigprocmask as usize,
        [how, set, oldset, sigsetsize, 0, 0],
    );
    if result == 0 && set != 0 {
        deliver_pending();
    }
    result
}
