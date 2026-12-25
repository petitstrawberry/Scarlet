//! Traps from user mode, and the return to it.

use super::{
    PAGE_FAULT_RESERVED, VECTOR_BREAKPOINT, VECTOR_DEBUG, VECTOR_DIVIDE_ERROR,
    VECTOR_FIRST_INTERRUPT, VECTOR_GENERAL_PROTECTION, VECTOR_INVALID_OPCODE, VECTOR_PAGE_FAULT,
    VECTOR_SIMD_ERROR, VECTOR_X87_ERROR, entry, exception_name, page_fault_access, print_traplog,
};
use crate::arch::x86_64::registers::{IA32_FS_BASE, wrmsr};
use crate::arch::x86_64::vm::shootdown;
use crate::arch::{Trapframe, UserEntryOptions, UserReturnIrqPolicy, get_cpu};
use crate::println;
use crate::sched::scheduler::{self, current_task, schedule};

// 128 plus the number of the POSIX signal that names the cause.
const EXIT_ILLEGAL_INSTRUCTION: i32 = 128 + 4;
const EXIT_BREAKPOINT: i32 = 128 + 5;
const EXIT_ARITHMETIC: i32 = 128 + 8;
const EXIT_SEGMENTATION: i32 = 128 + 11;

/// Handle a trap from user mode and return to it.
///
/// This never returns to its caller: the task may have been switched, moved to
/// another CPU, or replaced its program meanwhile.
pub(super) extern "C" fn user_trap(trapframe: &mut Trapframe) -> ! {
    shootdown::leave_user_address_space(get_cpu().cpu_id);

    match trapframe.vector {
        entry::VECTOR_SYSCALL => handle_syscall(trapframe),
        vector if vector >= VECTOR_FIRST_INTERRUPT => super::interrupt::handle(trapframe),
        _ => handle_exception(trapframe),
    }

    let cpu_id = get_cpu().get_cpuid();
    if scheduler::may_schedule_from_interrupt(cpu_id) && scheduler::take_deferred_reschedule(cpu_id)
    {
        schedule(trapframe);
    }
    arch_switch_to_user(trapframe)
}

#[cfg(not(feature = "unikernel"))]
fn handle_syscall(trapframe: &mut Trapframe) {
    match crate::abi::syscall_dispatcher(trapframe) {
        Ok(value) => trapframe.set_return_value(value),
        Err(_) => {
            trapframe.set_return_value(usize::MAX);
            trapframe.increment_pc_next(&crate::task::mytask().unwrap());
        }
    }
}

#[cfg(feature = "unikernel")]
fn handle_syscall(_trapframe: &mut Trapframe) {
    panic!("system calls are disabled in unikernel mode; call the linked entry points instead");
}

fn handle_exception(trapframe: &mut Trapframe) {
    match trapframe.vector {
        VECTOR_PAGE_FAULT => handle_page_fault(trapframe),
        VECTOR_DIVIDE_ERROR | VECTOR_X87_ERROR | VECTOR_SIMD_ERROR => {
            terminate(trapframe, trapframe.rip, EXIT_ARITHMETIC)
        }
        VECTOR_BREAKPOINT | VECTOR_DEBUG => terminate(trapframe, trapframe.rip, EXIT_BREAKPOINT),
        VECTOR_INVALID_OPCODE => terminate(trapframe, trapframe.rip, EXIT_ILLEGAL_INSTRUCTION),
        _ => terminate(trapframe, trapframe.rip, EXIT_SEGMENTATION),
    }
}

fn handle_page_fault(trapframe: &mut Trapframe) {
    use crate::vm::fault::UserFaultResolutionError;

    let access = page_fault_access(trapframe);
    let address = access.vaddr;
    if trapframe.error_code & PAGE_FAULT_RESERVED != 0 {
        print_traplog(trapframe);
        panic!("reserved bit set in the translation of {:#x}", address);
    }
    // The other half of the address space is never the task's, whatever its
    // memory map says.
    if !crate::arch::x86_64::vm::is_kernel_address(address) {
        let task = current_task(get_cpu().get_cpuid()).expect("user page fault without a task");
        match task.vm_manager.resolve_user_memory_fault(access) {
            Ok(()) => return,
            Err(UserFaultResolutionError::User(_fault)) => {
                #[cfg(not(feature = "unikernel"))]
                if matches!(
                    crate::abi::dispatch_user_memory_fault(_fault, trapframe),
                    Ok(true)
                ) {
                    return;
                }
            }
            Err(UserFaultResolutionError::Internal(reason)) => {
                println!("[Trap] cannot map {:#x}: {}", address, reason);
            }
        }
    }
    terminate(trapframe, address, EXIT_SEGMENTATION);
}

/// Offer the exception to the task's ABI, and end the task if it declines.
fn terminate(trapframe: &mut Trapframe, address: usize, exit_status: i32) {
    #[cfg(not(feature = "unikernel"))]
    if crate::abi::user_exception_dispatcher(trapframe, address, trapframe.vector as u64) {
        return;
    }
    print_traplog(trapframe);
    {
        let task =
            current_task(get_cpu().get_cpuid()).expect("exception from user mode without a task");
        println!(
            "Task {} (PID {}) caused {} at vaddr: {:#x} from PC: {:#x}",
            task.name.read(),
            task.get_id(),
            exception_name(trapframe.vector),
            address,
            trapframe.rip
        );
        crate::arch::log_user_backtrace(&task, trapframe);
        task.vcpu.lock().store(trapframe);
        task.exit_group(exit_status);
    }
    // The stack of a dead task is never unwound, so hold nothing here.
    schedule(trapframe);
}

/// Continue the task in the mode its trapframe names.
pub fn arch_switch_to_user(trapframe: &mut Trapframe) -> ! {
    if trapframe.is_user() {
        // This is the actual return boundary: every kernel frame of the task
        // has been unwound, so a fatal event may be consumed here.
        scheduler::process_pending_events_before_user_return(trapframe);
        // IRETQ to such an address would fault in kernel mode.
        while crate::arch::x86_64::vm::is_kernel_address(trapframe.rip) {
            trapframe.vector = VECTOR_GENERAL_PROTECTION;
            terminate(trapframe, trapframe.rip, EXIT_SEGMENTATION);
            scheduler::process_pending_events_before_user_return(trapframe);
        }
    }

    // From here to the return nothing may sleep, schedule or take a lock.
    crate::arch::interrupt::disable_interrupts();
    crate::arch::configure_user_entry(
        trapframe,
        UserEntryOptions {
            irq_policy: UserReturnIrqPolicy::Enable,
        },
    );
    if trapframe.is_user() {
        let cpu = get_cpu();
        cpu.user_fs_base = trapframe.fs_base;
        // SAFETY: every path that sets the base keeps it canonical.
        unsafe { wrmsr(IA32_FS_BASE, trapframe.fs_base as u64) };
        // SAFETY: interrupts are masked, and the scheduler recorded the
        // running task's address space.
        unsafe { shootdown::enter_user_address_space(cpu.cpu_id, cpu.user_asid, cpu.user_cr3) };
    }
    // SAFETY: `configure_user_entry` sanitized the frame, and the kernel half
    // of the loaded address space maps this code and stack.
    unsafe { entry::return_to(trapframe) }
}
