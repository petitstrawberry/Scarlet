//! Hypervisor support for x86_64.
//!
//! This module provides support for hypervisor features on x86_64 CPUs, including VMX (Virtual Machine Extensions) for Intel processors. It includes functionality for managing virtual machines, handling virtualization-specific instructions, and interfacing with the underlying hardware to enable efficient virtualization.

pub mod guest_vcpu;
pub mod switch;
pub mod vm;
pub mod vmx;

pub use vm::{Vm, create_vm};

pub type Vcpu = vmx::vcpu::VmxVcpuObject;

use crate::arch::hv::vmx::vmcs::{Vmcs, slot};

pub fn arch_init_hv() {}

pub fn init_hv_per_cpu(cpu_id: usize) {
    if let Err(error) = vmx::enable(cpu_id) {
        crate::println!("[shv] CPU {}: {}", cpu_id, error);
    }
    if cpu_id == 0 {
        crate::println!("[shv] Trying to launch VM on CPU 0");

        // Test VMCS creation and launch on CPU 0, but it always fails because the VMCS is empty. This is just to test the VMCS creation and launch process.
        match Vmcs::new() {
            Ok(vmcs) => {
                crate::println!("[shv] VMCS created on CPU 0");

                let mut slot = slot().expect("Failed to borrow VMCS slot on CPU 0");
                let mut loaded = slot.load(vmcs).expect("Failed to load VMCS on CPU 0");

                // SAFETY: the VMCS is empty, so the VM entry fails.
                let result = unsafe { loaded.launch() }; // Always failed
                crate::println!("[shv] VMLAUNCH: {:?}", result);
                slot.unload().expect("Failed to unload VMCS on CPU 0");
            }
            Err(error) => {
                crate::println!("[shv] Failed to create VMCS on CPU 0: {}", error);
            }

        };
    }
}
