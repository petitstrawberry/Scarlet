//! VMX (Virtual Machine Extensions) support for Intel CPUs.
//!
//! This module provides support for Intel's VMX (Virtual Machine Extensions) on x86_64 CPUs. It includes functionality for managing virtual machines, handling virtualization-specific instructions, and interfacing with the underlying hardware to enable efficient virtualization.

pub mod vcpu;
pub mod vmcs;

use core::arch::asm;

use crate::arch::get_cpu;
use crate::arch::x86_64::registers::*;
use crate::environment::MAX_NUM_CPUS;
use crate::mem::page::ContiguousPages;
use crate::println;
use crate::sync::IrqSpinLock;

/// The VMXON region of each CPU, which the CPU owns until VMXOFF.
static VMXON_REGIONS: [IrqSpinLock<Option<ContiguousPages>>; MAX_NUM_CPUS] =
    [const { IrqSpinLock::new(None) }; MAX_NUM_CPUS];

const IA32_FEATURE_CONTROL: u32 = 0x3a;
const IA32_VMX_BASIC: u32 = 0x480;
const IA32_VMX_CR0_FIXED0: u32 = 0x486;
const IA32_VMX_CR0_FIXED1: u32 = 0x487;
const IA32_VMX_CR4_FIXED0: u32 = 0x488;
const IA32_VMX_CR4_FIXED1: u32 = 0x489;

const CR4_VMXE: usize = 1 << 13;

pub fn enable(cpu_id: usize) -> Result<(), &'static str> {
    // Check if VMX is supported
    let cpuid = core::arch::x86_64::__cpuid(0x1);
    if (cpuid.ecx & (1 << 5)) == 0 {
        return Err("VMX not supported on this CPU");
    }

    // Enable VMXON in feature control MSR
    let feature_control = unsafe { rdmsr(IA32_FEATURE_CONTROL) };
    if (feature_control & 0x1) == 0 {
        // If the lock bit is not set, we can enable VMXON and lock the MSR
        unsafe { wrmsr(IA32_FEATURE_CONTROL, feature_control | (1 << 2) | 0x1) }; // Lock and enable VMXON
    } else if (feature_control & (1 << 2)) == 0 {
        // If the lock bit is set but VMXON is not enabled, we cannot enable it
        return Err("VMXON is disabled by firmware");
    }

    // Set CR4.VMXE to enable VMX instructions.
    // CR0 (PE, NE, PG) is already set up by the boot path and the CPU init.
    unsafe { write_cr4(read_cr4() | CR4_VMXE) };

    let cr0 = read_cr0() as u64;
    let cr0_fixed0 = unsafe { rdmsr(IA32_VMX_CR0_FIXED0) };
    let cr0_fixed1 = unsafe { rdmsr(IA32_VMX_CR0_FIXED1) };
    if (cr0 | cr0_fixed0) & cr0_fixed1 != cr0 {
        return Err("CR0 is not valid for VMX");
    }

    let cr4 = read_cr4() as u64;
    let cr4_fixed0 = unsafe { rdmsr(IA32_VMX_CR4_FIXED0) };
    let cr4_fixed1 = unsafe { rdmsr(IA32_VMX_CR4_FIXED1) };
    if (cr4 | cr4_fixed0) & cr4_fixed1 != cr4 {
        return Err("CR4 is not valid for VMX");
    }

    // Allocate a page for the VMXON region and initialize it
    let vmxon_region = ContiguousPages::new(1).ok_or("Failed to allocate VMXON region")?;
    let vmx_basic = unsafe { rdmsr(IA32_VMX_BASIC) };
    // The revision identifier is in the low 31 bits
    let vmxon_revision_id = vmx_basic as u32 & 0x7fffffff;

    // Write the revision identifier to the VMXON region
    unsafe {
        (vmxon_region.as_vaddr() as *mut u32).write_volatile(vmxon_revision_id);
    }

    // Execute VMXON instruction with the physical address of the VMXON region
    let vmxon_phys_addr = vmxon_region.as_paddr();
    let vmxon_failed: u8;
    unsafe {
        asm!(
            "vmxon [{0}]",
            "setbe al", // CF = 1 or ZF = 1: VMfail
            in(reg) &vmxon_phys_addr,
            out("al") vmxon_failed,
            options(nostack),
        );
    }

    if vmxon_failed != 0 {
        return Err("Failed to execute VMXON instruction");
    }

    // Store the VMXON region for this CPU
    VMXON_REGIONS[cpu_id].lock().replace(vmxon_region);

    println!("[shv] CPU {}: VMX enabled successfully", cpu_id);

    Ok(())
}

/// Fails unless this CPU is in VMX operation. The caller stays on the CPU.
fn check_enabled() -> Result<(), &'static str> {
    if VMXON_REGIONS[get_cpu().get_cpuid()].lock().is_none() {
        return Err("VMX is not enabled on this CPU");
    }
    Ok(())
}
