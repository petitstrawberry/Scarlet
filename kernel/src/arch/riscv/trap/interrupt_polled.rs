//! RISC-V interrupts without the scheduler component.
//!
//! The only execution context keeps interrupts masked. It looks for pending
//! ones when it has to wait and at system calls, and services them with
//! ordinary calls. An image in which nothing waits links none of this, and the
//! trap entry is unreachable: taking an interrupt means something unmasked
//! them.

use core::arch::asm;

use crate::arch::{Trapframe, get_cpu};

const SOFTWARE: usize = 1 << 1;
const TIMER: usize = 1 << 5;
const EXTERNAL: usize = 1 << 9;

pub fn arch_interrupt_handler(trapframe: &mut Trapframe, cause: usize) {
    panic!(
        "interrupt cause {cause} at {:#x} without the scheduler component",
        trapframe.get_current_pc()
    );
}

/// Stop the hart until an enabled interrupt is pending. WFI ends for one even
/// while interrupts are masked, so one that arrived earlier is not missed.
pub(crate) fn wait_for_interrupt() {
    // SAFETY: WFI does not access Rust-managed memory.
    unsafe { asm!("wfi", options(nostack)) };
}

/// Service the interrupts that are pending now.
pub(crate) fn service_pending_interrupts() {
    let (pending, enabled): (usize, usize);
    // SAFETY: Reading these registers has no side effects.
    unsafe {
        asm!("csrr {0}, sip", "csrr {1}, sie", out(reg) pending, out(reg) enabled,
            options(nostack));
    }
    let pending = pending & enabled;
    if pending & SOFTWARE != 0 {
        // There is no other hart to ask for anything.
        // SAFETY: Clearing SSIP only acknowledges the interrupt.
        unsafe { asm!("csrc sip, {0}", in(reg) SOFTWARE, options(nostack)) };
    }
    if pending & TIMER != 0 {
        crate::timer::handle_local_timer_irq();
    }
    if pending & EXTERNAL != 0 {
        let cpu_id = get_cpu().get_cpuid() as u32;
        if let Err(error) =
            crate::interrupt::InterruptManager::global().claim_and_handle_external_interrupt(cpu_id)
        {
            crate::println!("[interrupt] Failed to handle external interrupt: {}", error);
        }
    }
}
