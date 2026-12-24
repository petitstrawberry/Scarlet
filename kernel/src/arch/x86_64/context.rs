//! Kernel context of a task: its kernel stack and callee-saved registers.

use crate::arch::Trapframe;
use crate::environment::{PAGE_SIZE, TASK_KERNEL_STACK_SIZE};
use crate::mem::page::ContiguousPages;
use crate::vm::vmem::PhysicalMemoryArea;

use super::switch::context_start;

#[repr(C, align(16))]
#[derive(Debug)]
pub struct KernelContext {
    pub(super) rsp: u64,
    pub(super) rip: u64,
    /// Holds the entry point until the context first runs.
    pub(super) rbx: u64,
    pub(super) rbp: u64,
    pub(super) r12: u64,
    pub(super) r13: u64,
    pub(super) r14: u64,
    pub(super) r15: u64,
    pub kernel_stack: ContiguousPages,
}

impl KernelContext {
    /// Create a context that starts in the common task entry point, below the
    /// trapframe at the top of a new kernel stack.
    pub fn new() -> Self {
        let kernel_stack = ContiguousPages::new(TASK_KERNEL_STACK_SIZE / PAGE_SIZE)
            .expect("Failed to allocate kernel stack");
        let stack_top = kernel_stack.as_ptr() as usize + kernel_stack.len() * PAGE_SIZE;
        Self {
            rsp: (stack_top - size_of::<Trapframe>()) as u64,
            rip: context_start as *const () as u64,
            rbx: crate::task::task_initial_kernel_entrypoint as *const () as u64,
            rbp: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
            kernel_stack,
        }
    }

    pub fn get_kernel_stack_top(&self) -> usize {
        self.kernel_stack.as_ptr() as usize + self.kernel_stack.len() * PAGE_SIZE
    }

    pub fn get_kernel_stack_memory_area_paddr(&self) -> PhysicalMemoryArea {
        let start = self.kernel_stack.as_paddr();
        PhysicalMemoryArea::new(
            start,
            start + (self.kernel_stack.len() * PAGE_SIZE) as u64 - 1,
        )
    }

    /// Set the function a context starts in. Only valid before it first runs.
    pub fn set_entry_point(&mut self, entry_point: u64) {
        self.rip = context_start as *const () as u64;
        self.rbx = entry_point;
    }

    /// The function set by [`Self::set_entry_point`]. Only valid before the
    /// context first runs.
    pub fn get_entry_point(&self) -> u64 {
        self.rbx
    }

    /// Set the stack pointer. Only valid before the context first runs.
    pub fn set_sp(&mut self, sp_vaddr: u64) {
        debug_assert!(sp_vaddr.is_multiple_of(16));
        self.rsp = sp_vaddr;
    }

    /// The trapframe at the top of this kernel stack.
    pub fn get_trapframe(&mut self) -> &mut Trapframe {
        let address = self.get_kernel_stack_top() - size_of::<Trapframe>();
        // SAFETY: the top of the stack is reserved for the trapframe, whose
        // size is a multiple of its alignment.
        unsafe { &mut *(address as *mut Trapframe) }
    }
}
