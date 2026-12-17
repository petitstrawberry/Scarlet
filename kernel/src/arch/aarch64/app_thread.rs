//! Stacks and threads of a linked unikernel application.

use core::arch::{asm, naked_asm};

/// The application's thread pointer. The kernel itself never uses `TPIDR_EL0`.
#[cfg(scheduler)]
#[inline(always)]
pub(crate) fn thread_pointer() -> usize {
    let value: usize;
    // SAFETY: Reading TPIDR_EL0 has no side effects.
    unsafe { asm!("mrs {0}, tpidr_el0", out(reg) value, options(nomem, nostack, preserves_flags)) };
    value
}

/// Set the application's thread pointer.
#[cfg(scheduler)]
#[inline(always)]
pub(crate) fn set_thread_pointer(value: usize) {
    // SAFETY: Only application code uses TPIDR_EL0.
    unsafe { asm!("msr tpidr_el0, {0}", in(reg) value, options(nomem, nostack, preserves_flags)) };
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
        "mov sp, x2",
        "mov x19, x3",
        "mov x9, x0",
        "mov x0, x1",
        "mov x29, xzr",
        "blr x9",
        "br x19",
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
    naked_asm!("mov sp, x2", "br x3")
}
