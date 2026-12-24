//! Instructions the scheduler and the lock diagnostics need.

use core::arch::asm;

/// Wait for work as this CPU's idle task.
#[cfg(scheduler)]
pub fn idle() -> ! {
    loop {
        super::interrupt::disable_interrupts();
        // Work this CPU queued for itself while switching to idle has no IPI
        // to end a wait: schedule it first.
        let cpu_id = crate::arch::get_cpu().get_cpuid();
        if crate::sched::scheduler::idle_run_local_work(cpu_id) {
            continue;
        }
        // STI takes effect after the next instruction, so an interrupt that
        // became pending since the check ends the HLT instead of preceding it.
        // SAFETY: the idle task may be interrupted here.
        unsafe { asm!("sti", "hlt", options(nostack)) };
    }
}

#[cfg(not(scheduler))]
pub fn idle() -> ! {
    loop {
        // SAFETY: HLT does not access Rust-managed memory.
        unsafe { asm!("hlt", options(nomem, nostack)) };
    }
}

/// The current program counter, and 0 for the return address: it is on the
/// stack, at an offset only the compiler knows.
#[inline(always)]
pub fn capture_execution_site() -> (usize, usize) {
    let pc: usize;
    // SAFETY: LEA only materializes the current code address.
    unsafe { asm!("lea {}, [rip]", out(reg) pc, options(nomem, nostack, preserves_flags)) };
    (pc, 0)
}
