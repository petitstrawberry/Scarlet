//! Signals turned into a stream of numbers a thread reads.
//!
//! Handlers catch the signals whatever a thread's mask is, and even when the
//! process started with them ignored (as a shell starts a background job);
//! each handler only writes the signal's number to a pipe.

use std::{
    io,
    sync::atomic::{AtomicI32, Ordering},
};

static PIPE: [AtomicI32; 2] = [AtomicI32::new(-1), AtomicI32::new(-1)];

extern "C" fn on_signal(signal: libc::c_int) {
    let fd = PIPE[1].load(Ordering::Relaxed);
    let byte = signal as u8;
    // A full pipe drops the signal; it is one of many pending.
    unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
}

/// Catch `signals`. Call once, first thing in `main`.
pub fn catch(signals: &[libc::c_int]) {
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    for fd in fds {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    unsafe { libc::fcntl(fds[1], libc::F_SETFL, libc::O_NONBLOCK) };
    PIPE[0].store(fds[0], Ordering::Relaxed);
    PIPE[1].store(fds[1], Ordering::Relaxed);
    for &signal in signals {
        unsafe {
            let mut action = std::mem::zeroed::<libc::sigaction>();
            action.sa_sigaction = on_signal as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// The next caught signal; None when none are caught.
pub fn next() -> Option<libc::c_int> {
    let fd = PIPE[0].load(Ordering::Relaxed);
    if fd < 0 {
        return None;
    }
    let mut byte = 0u8;
    loop {
        match unsafe { libc::read(fd, (&mut byte as *mut u8).cast(), 1) } {
            1 => return Some(libc::c_int::from(byte)),
            _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            _ => return None,
        }
    }
}
