//! AArch64 interrupts without the scheduler component.
//!
//! The only execution context keeps interrupts masked. It looks for pending
//! ones when it has to wait and at system calls, and services them with
//! ordinary calls. An image in which nothing waits links none of this, and the
//! trap entry is unreachable: taking an interrupt means something unmasked
//! them.

use core::arch::asm;

use crate::arch::interrupt::{TimerInterruptRoute, is_arch_timer_pending, timer_interrupt_route};
use crate::arch::{Trapframe, get_cpu};
use crate::interrupt::InterruptManager;

/// ISR_EL1.I and ISR_EL1.F.
const IRQ_OR_FIQ_PENDING: u64 = 0b11 << 6;

pub fn arch_irq_handler(trapframe: &mut Trapframe, trap_kind: usize) {
    panic!(
        "interrupt kind {trap_kind} at {:#x} without the scheduler component",
        trapframe.elr
    );
}

/// Stop the CPU until an interrupt is pending. WFI ends for one even while
/// interrupts are masked, so one that arrived earlier is not missed.
pub(crate) fn wait_for_interrupt() {
    // SAFETY: These instructions do not access Rust-managed memory. The DSB
    // completes prior memory accesses before waiting.
    unsafe { asm!("dsb sy", "wfi", options(nostack, preserves_flags)) };
}

/// Service the interrupts that are pending now.
pub(crate) fn service_pending_interrupts() {
    let pending: u64;
    // SAFETY: Reading ISR_EL1 has no side effects.
    unsafe { asm!("mrs {0}, isr_el1", out(reg) pending, options(nostack, preserves_flags)) };
    if pending & IRQ_OR_FIQ_PENDING == 0 {
        return;
    }
    let cpu_id = get_cpu().get_cpuid() as u32;
    let manager = InterruptManager::global();
    if timer_interrupt_route() == TimerInterruptRoute::FastInterrupt
        && let Err(error) = manager.claim_fast_interrupt(cpu_id)
    {
        crate::println!("[interrupt] Failed to claim fast interrupt: {}", error);
    }
    if let Err(error) = manager.claim_and_handle_external_interrupt(cpu_id) {
        crate::println!("[interrupt] Failed to handle external interrupt: {}", error);
    }
    // The timer holds its line until it is programmed again, whichever way the
    // controller delivered it.
    if is_arch_timer_pending() {
        crate::timer::handle_local_timer_irq();
    }
}
