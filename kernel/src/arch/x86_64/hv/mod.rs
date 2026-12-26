//! Hypervisor support for x86_64.
//!
//! This module provides support for hypervisor features on x86_64 CPUs, including VMX (Virtual Machine Extensions) for Intel processors. It includes functionality for managing virtual machines, handling virtualization-specific instructions, and interfacing with the underlying hardware to enable efficient virtualization.

pub mod guest_vcpu;
pub mod switch;
pub mod vm;
pub mod vmx;

pub use guest_vcpu::Vcpu;
pub use vm::{Vm, create_vm};

pub fn arch_init_hv() {}

pub fn init_hv_per_cpu(cpu_id: usize) {
    if let Err(error) = vmx::enable(cpu_id) {
        crate::println!("[shv] CPU {}: {}", cpu_id, error);
    }
}
