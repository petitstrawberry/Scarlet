use core::arch::asm;

use scarlet_abi::Syscall;

/// Scarlet Native x86-64 system calls take the number in RAX and arguments in
/// RDI, RSI, RDX, R10, R8 and R9, and return through RAX. SYSCALL itself
/// overwrites RCX and R11; the kernel preserves all other registers.
///
/// The stack is not touched. Kernel memory and ownership effects are covered
/// by the raw system call contract of the callers below.
macro_rules! invoke {
    ($syscall:expr $(, $register:tt = $argument:expr)*) => {{
        let ret: usize;
        // SAFETY: see above.
        unsafe {
            asm!(
                "syscall",
                inlateout("rax") scarlet_abi::syscall_transport_number($syscall) => ret,
                $(in($register) $argument,)*
                lateout("rcx") _,
                lateout("r11") _,
                options(nostack)
            );
        }
        ret
    }};
}

pub(super) unsafe fn syscall0(syscall: Syscall) -> usize {
    invoke!(syscall)
}

pub(super) unsafe fn syscall1(syscall: Syscall, arg1: usize) -> usize {
    invoke!(syscall, "rdi" = arg1)
}

pub(super) unsafe fn syscall2(syscall: Syscall, arg1: usize, arg2: usize) -> usize {
    invoke!(syscall, "rdi" = arg1, "rsi" = arg2)
}

pub(super) unsafe fn syscall3(syscall: Syscall, arg1: usize, arg2: usize, arg3: usize) -> usize {
    invoke!(syscall, "rdi" = arg1, "rsi" = arg2, "rdx" = arg3)
}

pub(super) unsafe fn syscall4(
    syscall: Syscall,
    arg1: usize,
    arg2: usize,
    arg3: usize,
    arg4: usize,
) -> usize {
    invoke!(
        syscall,
        "rdi" = arg1,
        "rsi" = arg2,
        "rdx" = arg3,
        "r10" = arg4
    )
}

pub(super) unsafe fn syscall5(
    syscall: Syscall,
    arg1: usize,
    arg2: usize,
    arg3: usize,
    arg4: usize,
    arg5: usize,
) -> usize {
    invoke!(
        syscall,
        "rdi" = arg1,
        "rsi" = arg2,
        "rdx" = arg3,
        "r10" = arg4,
        "r8" = arg5
    )
}

pub(super) unsafe fn syscall6(
    syscall: Syscall,
    arg1: usize,
    arg2: usize,
    arg3: usize,
    arg4: usize,
    arg5: usize,
    arg6: usize,
) -> usize {
    invoke!(
        syscall,
        "rdi" = arg1,
        "rsi" = arg2,
        "rdx" = arg3,
        "r10" = arg4,
        "r8" = arg5,
        "r9" = arg6
    )
}
