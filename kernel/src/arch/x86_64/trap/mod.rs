//! Exceptions, interrupts and system calls.

use crate::arch::{Trapframe, get_cpu};
use crate::object::capability::memory_mapping::{AccessKind, AccessOp};

use super::descriptors;

pub mod entry;
pub mod interrupt;
pub mod user;

pub const VECTOR_DIVIDE_ERROR: usize = 0;
pub const VECTOR_DEBUG: usize = 1;
pub const VECTOR_BREAKPOINT: usize = 3;
pub const VECTOR_INVALID_OPCODE: usize = 6;
pub const VECTOR_GENERAL_PROTECTION: usize = 13;
pub const VECTOR_PAGE_FAULT: usize = 14;
pub const VECTOR_X87_ERROR: usize = 16;
pub const VECTOR_SIMD_ERROR: usize = 19;
/// Vectors from here on are interrupts.
pub const VECTOR_FIRST_INTERRUPT: usize = 32;

pub const PAGE_FAULT_PRESENT: usize = 1 << 0;
pub const PAGE_FAULT_WRITE: usize = 1 << 1;
pub const PAGE_FAULT_RESERVED: usize = 1 << 3;
pub const PAGE_FAULT_INSTRUCTION: usize = 1 << 4;

fn exception_name(vector: usize) -> &'static str {
    match vector {
        VECTOR_DIVIDE_ERROR => "divide error",
        VECTOR_DEBUG => "debug exception",
        descriptors::VECTOR_NMI => "non-maskable interrupt",
        VECTOR_BREAKPOINT => "breakpoint",
        4 => "overflow",
        5 => "bound range exceeded",
        VECTOR_INVALID_OPCODE => "invalid opcode",
        7 => "device not available",
        descriptors::VECTOR_DOUBLE_FAULT => "double fault",
        10 => "invalid TSS",
        11 => "segment not present",
        12 => "stack-segment fault",
        VECTOR_GENERAL_PROTECTION => "general protection fault",
        VECTOR_PAGE_FAULT => "page fault",
        VECTOR_X87_ERROR => "x87 floating-point error",
        17 => "alignment check",
        descriptors::VECTOR_MACHINE_CHECK => "machine check",
        VECTOR_SIMD_ERROR => "SIMD floating-point error",
        20 => "virtualization exception",
        21 => "control protection exception",
        _ => "unknown exception",
    }
}

pub fn print_traplog(tf: &Trapframe) {
    crate::println!("trapframe:\n{:#x?}", tf);
    crate::println!("vector: {} ({})", tf.vector, exception_name(tf.vector));
    crate::println!("cr3: {:#x}", super::registers::read_cr3());
}

/// The access a page fault reports.
fn page_fault_access(tf: &Trapframe) -> AccessKind {
    let op = if tf.error_code & PAGE_FAULT_INSTRUCTION != 0 {
        AccessOp::Instruction
    } else if tf.error_code & PAGE_FAULT_WRITE != 0 {
        AccessOp::Store
    } else {
        AccessOp::Load
    };
    AccessKind {
        op,
        vaddr: tf.fault_address,
        size: None,
    }
}

/// A trap taken in kernel mode, on the current stack.
extern "C" fn kernel_trap(trapframe: &mut Trapframe) {
    if trapframe.vector >= VECTOR_FIRST_INTERRUPT {
        interrupt::handle(trapframe);
        return;
    }
    match trapframe.vector {
        VECTOR_PAGE_FAULT => kernel_page_fault(trapframe),
        VECTOR_DEBUG => {
            crate::println!("[x86_64] debug exception at {:#x}", trapframe.rip);
            // SAFETY: DR6 only reports the cause of debug exceptions.
            unsafe { core::arch::asm!("mov dr6, {}", in(reg) 0xffff_0ff0usize, options(nostack)) };
        }
        _ => {
            print_traplog(trapframe);
            panic!(
                "Unhandled kernel {} at {:#x}, error code {:#x}",
                exception_name(trapframe.vector),
                trapframe.rip,
                trapframe.error_code
            );
        }
    }
}

/// Panic if `address` is in the guard page below the running task's kernel stack.
fn check_kernel_stack_guard(address: usize) {
    let Some(cpu_id) = crate::arch::try_get_cpuid() else {
        return;
    };
    let Some(task) = crate::sched::scheduler::current_task(cpu_id) else {
        return;
    };
    if let Some((_slot, base)) = task.get_kernel_stack_window_base()
        && (base..base + crate::environment::PAGE_SIZE).contains(&address)
    {
        panic!(
            "Kernel stack overflow detected: guard page hit at vaddr={:#x} (base={:#x})",
            address, base
        );
    }
}

fn kernel_page_fault(trapframe: &mut Trapframe) {
    let address = trapframe.fault_address;
    let access = page_fault_access(trapframe);
    check_kernel_stack_guard(address);
    // The kernel does not touch user addresses directly, and maps everything
    // of its own that a lock or an interrupt handler may need in advance. What
    // is left is a mapping recorded in the kernel's map but not yet entered.
    let missing = trapframe.error_code & (PAGE_FAULT_PRESENT | PAGE_FAULT_RESERVED) == 0;
    if missing
        && super::vm::is_kernel_address(address)
        && crate::vm::get_kernel_vm_manager()
            .lazy_map_page_with(access)
            .is_ok()
    {
        return;
    }
    print_traplog(trapframe);
    panic!(
        "Kernel page fault at {:#x}: {:?} of {:#x}, error code {:#x}",
        trapframe.rip, access.op, address, trapframe.error_code
    );
}

/// A trap that has its own stack: it may have arrived anywhere.
extern "C" fn ist_trap(trapframe: &mut Trapframe) {
    match trapframe.vector {
        // Takes no lock and touches only atomics, whatever it interrupted.
        descriptors::VECTOR_NMI => {
            super::vm::shootdown::service_kernel_flush(get_cpu().cpu_id);
            // The IRETQ that follows would fault in kernel mode if this is not
            // canonical. User code cannot run at the last address it could have
            // reached this from, so that is a second line of defense.
            if trapframe.is_user() && super::vm::is_kernel_address(trapframe.rip) {
                trapframe.rip = crate::environment::USER_LOWER_CANONICAL_END;
            }
        }
        descriptors::VECTOR_DOUBLE_FAULT => {
            crate::emergency_println!(
                "[x86_64] double fault on CPU {}: rip={:#x} rsp={:#x} cr2={:#x}",
                get_cpu().cpu_id,
                trapframe.rip,
                trapframe.rsp,
                trapframe.fault_address
            );
            // Pushing the frame of a page fault onto an overflowed stack
            // faults again. CR2 still holds the address of the first fault.
            check_kernel_stack_guard(trapframe.fault_address);
            panic!("Double fault at {:#x}", trapframe.rip);
        }
        _ => panic!(
            "{} at {:#x}",
            exception_name(trapframe.vector),
            trapframe.rip
        ),
    }
}
