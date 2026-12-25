//! Kernel context switching.

use core::arch::naked_asm;
use core::mem::offset_of;

use super::context::KernelContext;

/// Save the running kernel context in `prev_ctx` and continue `next_ctx`.
///
/// This changes neither the interrupt mask, nor the address space, nor any
/// per-CPU register. The caller may continue on another CPU.
///
/// # Safety
/// Both pointers must name live contexts, and `next_ctx` must hold a context
/// that no CPU is running.
#[unsafe(naked)]
pub unsafe extern "C" fn switch_to(prev_ctx: *mut KernelContext, next_ctx: *const KernelContext) {
    naked_asm!(
        "mov rax, [rsp]",
        "lea rdx, [rsp + 8]",
        "mov [rdi + {rsp}], rdx",
        "mov [rdi + {rip}], rax",
        "mov [rdi + {rbx}], rbx",
        "mov [rdi + {rbp}], rbp",
        "mov [rdi + {r12}], r12",
        "mov [rdi + {r13}], r13",
        "mov [rdi + {r14}], r14",
        "mov [rdi + {r15}], r15",
        "mov rbx, [rsi + {rbx}]",
        "mov rbp, [rsi + {rbp}]",
        "mov r12, [rsi + {r12}]",
        "mov r13, [rsi + {r13}]",
        "mov r14, [rsi + {r14}]",
        "mov r15, [rsi + {r15}]",
        "mov rsp, [rsi + {rsp}]",
        "jmp qword ptr [rsi + {rip}]",
        rsp = const offset_of!(KernelContext, rsp),
        rip = const offset_of!(KernelContext, rip),
        rbx = const offset_of!(KernelContext, rbx),
        rbp = const offset_of!(KernelContext, rbp),
        r12 = const offset_of!(KernelContext, r12),
        r13 = const offset_of!(KernelContext, r13),
        r14 = const offset_of!(KernelContext, r14),
        r15 = const offset_of!(KernelContext, r15),
    );
}

/// First code of every new context: call the function in RBX.
///
/// A context starts with a 16-byte aligned stack, but a function expects its
/// return address on top of one. The zero RBP ends the frame chain.
#[unsafe(naked)]
pub(super) unsafe extern "C" fn context_start() -> ! {
    naked_asm!("xor ebp, ebp", "call rbx", "ud2");
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

    static CONTEXTS: [AtomicPtr<KernelContext>; 2] =
        [const { AtomicPtr::new(core::ptr::null_mut()) }; 2];
    static ENTERED: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn other_side() -> ! {
        let stack: usize;
        // SAFETY: reads RSP only.
        unsafe { core::arch::asm!("mov {}, rsp", out(reg) stack, options(nomem, nostack)) };
        assert!(stack != 0);
        loop {
            ENTERED.fetch_add(1, Ordering::SeqCst);
            // SAFETY: the test published both contexts and waits in the first.
            unsafe {
                switch_to(
                    CONTEXTS[1].load(Ordering::SeqCst),
                    CONTEXTS[0].load(Ordering::SeqCst),
                )
            };
        }
    }

    #[test_case]
    fn contexts_alternate_and_keep_their_locals() {
        let mut here = alloc::boxed::Box::new(KernelContext::new());
        let mut there = alloc::boxed::Box::new(KernelContext::new());
        there.set_entry_point(other_side as *const () as u64);
        assert_eq!(there.get_entry_point(), other_side as *const () as u64);
        CONTEXTS[0].store(&raw mut *here, Ordering::SeqCst);
        CONTEXTS[1].store(&raw mut *there, Ordering::SeqCst);
        let sentinel = core::hint::black_box([1usize, 2, 3, 4, 5, 6]);
        for round in 1..=3 {
            // SAFETY: the other context only switches back to this one.
            unsafe { switch_to(&raw mut *here, &raw const *there) };
            assert_eq!(ENTERED.load(Ordering::SeqCst), round);
            assert_eq!(core::hint::black_box(sentinel), [1, 2, 3, 4, 5, 6]);
        }
    }
}
