//! Interrupt dispatch.
//!
//! The local APIC holds back further interrupts of the same priority class
//! until it is told that one has ended. Each handler here does so before it may
//! schedule: the interrupted frame can stay suspended for long, and may
//! continue on another CPU.

use crate::arch::x86_64::apic;
use crate::arch::x86_64::interrupt::{
    VECTOR_APIC_ERROR, VECTOR_LEAVE_USER, VECTOR_PIC, VECTOR_RESCHEDULE, VECTOR_SPURIOUS,
    VECTOR_TIMER, virq_for_vector,
};
use crate::arch::{Trapframe, get_cpu};
use crate::sched::scheduler;

pub fn handle(trapframe: &mut Trapframe) {
    let from_kernel = !trapframe.is_user();
    match trapframe.vector as u8 {
        VECTOR_TIMER => handle_timer(trapframe, from_kernel),
        VECTOR_RESCHEDULE => handle_reschedule(trapframe, from_kernel),
        // Entering the kernel already did what the sender waits for.
        VECTOR_LEAVE_USER => apic::end_of_interrupt(),
        VECTOR_APIC_ERROR => {
            let status = apic::take_error_status();
            apic::end_of_interrupt();
            crate::println!("[apic] error status {:#x}", status);
        }
        // Neither the local APIC nor the masked 8259s expect an end of
        // interrupt for a spurious one.
        VECTOR_SPURIOUS => {}
        vector if (VECTOR_PIC..VECTOR_PIC + 16).contains(&vector) => {}
        vector => handle_device(trapframe, vector),
    }
}

fn can_schedule_from_interrupt(from_kernel: bool) -> bool {
    if !from_kernel {
        return true;
    }
    let cpu_id = get_cpu().get_cpuid();
    scheduler::current_task_is_idle(cpu_id) || crate::task::interrupted_application()
}

fn handle_timer(trapframe: &mut Trapframe, from_kernel: bool) {
    apic::end_of_interrupt();
    let cpu_id = get_cpu().get_cpuid();
    scheduler::record_current_task_pc(cpu_id, trapframe.get_current_pc(), from_kernel);
    crate::timer::handle_local_timer_irq();
    scheduler::handle_timer_reschedule(cpu_id, trapframe, can_schedule_from_interrupt(from_kernel));
}

fn handle_reschedule(trapframe: &mut Trapframe, from_kernel: bool) {
    apic::end_of_interrupt();
    let cpu_id = get_cpu().get_cpuid();
    scheduler::acknowledge_reschedule_ipi(cpu_id);
    let can_schedule =
        can_schedule_from_interrupt(from_kernel) && scheduler::may_schedule_from_interrupt(cpu_id);
    scheduler::debug_log_reschedule_ipi(cpu_id, from_kernel, can_schedule);
    if can_schedule {
        let _ = scheduler::take_deferred_reschedule(cpu_id);
        scheduler::schedule(trapframe);
    } else {
        scheduler::defer_reschedule(cpu_id);
    }
}

fn handle_device(trapframe: &mut Trapframe, vector: u8) {
    let cpu_id = get_cpu().get_cpuid();
    match virq_for_vector(vector) {
        Some(virq) => {
            if let Err(error) = crate::interrupt::InterruptManager::global()
                .handle_external_interrupt(virq, cpu_id as u32)
            {
                crate::println!("[interrupt] IRQ {}: {}", virq, error);
            }
        }
        None => crate::println!("[interrupt] no device owns vector {:#x}", vector),
    }
    // After the handlers: a level-triggered line they have not yet quieted
    // would interrupt again at once.
    apic::end_of_interrupt();

    if scheduler::may_schedule_from_interrupt(cpu_id)
        && scheduler::current_task_is_idle(cpu_id)
        && scheduler::has_ready_tasks(cpu_id)
    {
        scheduler::schedule(trapframe);
    }
}
