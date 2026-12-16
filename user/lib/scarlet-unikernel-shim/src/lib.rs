//! Minimal function-level libc shim for Scarlet unikernel Linux ABI apps.
//!
//! Each C libc entry (`read`, `write`, `clock_gettime`, `_exit`, `exit`,
//! `exit_group`) calls the matching typed `scarlet_unikernel_linux_*` C symbol
//! directly. It never routes through `__syscall(number, ...)` or
//! `scarlet_unikernel_linux_syscall`, so linking this shim does not make the
//! runtime-number fallback or unrelated syscall handlers reachable.
//!
//! This is not a complete libc: it has no startup code, allocator, stdio
//! buffering, thread-local storage, or `errno` beyond the single-threaded
//! global slot exposed by `__errno_location`. A real C application still needs
//! `_start`, static initialization, and any other libc functions it uses.
//!
//! # Boundary
//!
//! Linking these symbols replaces libc at static link time for an app built
//! for the unikernel target. It does not patch an existing dynamic libc
//! (`musl`/`glibc`/`bionic`) or its internal hidden syscall stubs; changing
//! those requires rebuilding libc or a toolchain-level replacement.

#![no_std]

unsafe extern "C" {
    fn scarlet_unikernel_linux_read(fd: usize, buffer: usize, count: usize) -> isize;
    fn scarlet_unikernel_linux_write(fd: usize, buffer: usize, count: usize) -> isize;
    fn scarlet_unikernel_linux_clock_gettime(clock_id: i32, timespec: usize) -> isize;
    fn scarlet_unikernel_linux_exit_group(status: i32) -> !;
}

static mut ERRNO: i32 = 0;

/// Return the address of the single-threaded `errno` slot.
///
/// # Safety
///
/// The returned pointer is valid for the lifetime of the program. The shim
/// has no thread-local storage because the unikernel baseline is single-task.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __errno_location() -> *mut i32 {
    &raw mut ERRNO
}

fn set_errno(error: i32) {
    // SAFETY: The unikernel baseline is single-threaded; errno is a plain global.
    unsafe {
        ERRNO = error;
    }
}

fn check_negative(result: isize) -> isize {
    if result < 0 {
        let errno = if result < -4095 { 5 } else { -result };
        set_errno(errno as i32);
        -1
    } else {
        result
    }
}

/// POSIX `read(2)`: returns bytes read, or `-1` with `errno` set.
///
/// # Safety
///
/// `buffer` must point to at least `count` writable bytes in the shared
/// unikernel address space.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn read(fd: i32, buffer: *mut u8, count: usize) -> isize {
    let result = unsafe { scarlet_unikernel_linux_read(fd as usize, buffer as usize, count) };
    check_negative(result)
}

/// POSIX `write(2)`: returns bytes written, or `-1` with `errno` set.
///
/// # Safety
///
/// `buffer` must point to at least `count` readable bytes in the shared
/// unikernel address space.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn write(fd: i32, buffer: *const u8, count: usize) -> isize {
    let result = unsafe { scarlet_unikernel_linux_write(fd as usize, buffer as usize, count) };
    check_negative(result)
}

/// POSIX `clock_gettime(2)`: writes a 16-byte timespec and returns 0 or `-1`.
///
/// # Safety
///
/// `timespec` must point to a writable 16-byte `struct timespec` in the shared
/// unikernel address space.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn clock_gettime(clock_id: i32, timespec: *mut u8) -> i32 {
    let result = unsafe { scarlet_unikernel_linux_clock_gettime(clock_id, timespec as usize) };
    let result = check_negative(result);
    if result < 0 { -1 } else { 0 }
}

/// Terminate the single unikernel task (`_exit(2)`).
#[unsafe(no_mangle)]
pub extern "C" fn _exit(status: i32) -> ! {
    // SAFETY: The typed Linux entry never returns; status is passed unchanged.
    unsafe { scarlet_unikernel_linux_exit_group(status) }
}

/// Terminate the single unikernel task.
///
/// This minimal shim has no `atexit`/stdio cleanup; it behaves like `_exit`.
#[unsafe(no_mangle)]
pub extern "C" fn exit(status: i32) -> ! {
    _exit(status)
}

/// Terminate the single unikernel task (`exit_group(2)`).
#[unsafe(no_mangle)]
pub extern "C" fn exit_group(status: i32) -> ! {
    _exit(status)
}
