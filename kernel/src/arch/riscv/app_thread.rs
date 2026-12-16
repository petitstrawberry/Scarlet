//! Stacks and threads of a linked unikernel application.

use core::arch::{asm, naked_asm};

/// The application's thread pointer. The kernel itself never uses `tp`.
#[cfg(scheduler)]
#[inline(always)]
pub(crate) fn thread_pointer() -> usize {
    let value: usize;
    // SAFETY: Reading `tp` has no side effects.
    unsafe { asm!("mv {0}, tp", out(reg) value, options(nomem, nostack, preserves_flags)) };
    value
}

/// Set the application's thread pointer.
#[cfg(scheduler)]
#[inline(always)]
pub(crate) fn set_thread_pointer(value: usize) {
    // SAFETY: Only application code uses `tp`.
    unsafe { asm!("mv tp, {0}", in(reg) value, options(nomem, nostack, preserves_flags)) };
}

/// Call `function(argument)` on `stack`, and `finish` with its result.
///
/// # Safety
///
/// `stack` must be the 16-byte aligned top of a mapped stack that nothing else
/// uses, and `finish` must not return.
#[cfg(scheduler)]
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn enter(
    function: usize,
    argument: usize,
    stack: usize,
    finish: extern "C" fn(i32) -> !,
) -> ! {
    naked_asm!(
        "mv sp, a2",
        "mv s0, a3",
        "mv t0, a0",
        "mv a0, a1",
        "jalr t0",
        "jr s0",
    )
}

/// Leave the current stack for good and call `function(a, b)` on `stack`.
///
/// # Safety
///
/// As for [`enter`]; `function` must not return.
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn leave(
    a: usize,
    b: usize,
    stack: usize,
    function: extern "C" fn(usize, usize) -> !,
) -> ! {
    naked_asm!("mv sp, a2", "jr a3")
}
