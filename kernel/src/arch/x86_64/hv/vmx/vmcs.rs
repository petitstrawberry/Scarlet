//! VMCS (Virtual Machine Control Structure) support for Intel VMX.
//!
//! This module provides support for the VMCS (Virtual Machine Control Structure) used in Intel's VMX (Virtual Machine Extensions). It includes functionality for managing the VMCS, handling virtualization-specific instructions, and interfacing with the underlying hardware to enable efficient virtualization.

use core::arch::asm;

use crate::{
    arch::{
        get_cpu,
        hv::vmx::{IA32_VMX_BASIC, VMXON_REGIONS},
        registers::rdmsr,
    },
    mem::page::ContiguousPages,
    sync::{IrqSpinLockGuard, PreemptGuard},
};

/// Exclusive use of VMX on the current CPU.
type CpuGuard = IrqSpinLockGuard<'static, Option<ContiguousPages>>;
fn acquire_cpu() -> Result<CpuGuard, &'static str> {
    // Stay on this CPU until the lock is held
    let _preempt = PreemptGuard::new();
    let region = VMXON_REGIONS[get_cpu().get_cpuid()]
        .try_lock()
        .ok_or("Another VMCS is loaded on this CPU")?;
    if region.is_none() {
        return Err("VMX is not enabled on this CPU");
    }
    Ok(region)
}

pub struct Vmcs {
    region: ContiguousPages,
}

/// A loaded VMCS, which is active on the current CPU.
pub struct LoadedVmcs<'a> {
    vmcs: &'a mut Vmcs,
    _guard: CpuGuard,
}

impl Vmcs {
    /// Creates a new VMCS and initializes it with the revision ID. (Allocate, set revision ID, and `VMCLEAR`.)
    pub fn new() -> Result<Self, &'static str> {
        let region = ContiguousPages::new(1).ok_or("Failed to allocate VMCS region")?;
        let revision_id = unsafe { rdmsr(IA32_VMX_BASIC) } as u32 & 0x7fffffff;

        // Initialize the VMCS with the revision ID
        unsafe {
            (region.as_ptr() as *mut u32).write_volatile(revision_id);
        }

        // VMCLEAR
        let mut vmcs = Self { region };
        vmcs.clear()?;

        Ok(vmcs)
    }

    /// Loads the VMCS into the current CPU's VMCS pointer and returns a guard that ensures the VMCS remains loaded. (`VMPTRLD`)
    pub fn load(&mut self) -> Result<LoadedVmcs<'_>, &'static str> {
        // Acquire exclusive access to the CPU's VMX region
        let guard = acquire_cpu()?;
        let vmcs_paddr = self.region.as_paddr();
        let vmptrld_failed: u8;
        unsafe {
            asm!(
                "vmptrld [{0}]",
                "setna {1}",
                in(reg) &vmcs_paddr,
                out(reg_byte) vmptrld_failed,
                options(nostack),
            );
        }
        if vmptrld_failed != 0 {
            return Err("Failed to load VMCS");
        }

        Ok(LoadedVmcs {
            vmcs: self,
            _guard: guard,
        })
    }

    fn clear(&mut self) -> Result<(), &'static str> {
        let vmcs_paddr = self.region.as_paddr();
        let vmclear_failed: u8;
        unsafe {
            asm!(
                "vmclear [{}]",
                "setna {}",
                in(reg) &vmcs_paddr,
                out(reg_byte) vmclear_failed,
                options(nostack),
            );
        }
        if vmclear_failed != 0 {
            return Err("Failed to clear VMCS");
        }
        Ok(())
    }
}

impl Drop for LoadedVmcs<'_> {
    fn drop(&mut self) {
        // Clear the VMCS when the guard is dropped
        let _ = self.vmcs.clear();
    }
}

impl LoadedVmcs<'_> {
    /// Reads a field from the VMCS. (`VMREAD`)
    pub fn read(&self, field: u64) -> Result<u64, &'static str> {
        let mut value: u64 = 0;
        let vmread_failed: u8;
        unsafe {
            asm!(
                "vmread {0}, {1}",
                "setna {2}",
                out(reg) value,
                in(reg) field,
                out(reg_byte) vmread_failed,
                options(nostack),
            );
        }
        if vmread_failed != 0 {
            return Err("Failed to read VMCS field");
        }
        Ok(value)
    }

    /// Writes a value to a field in the VMCS. (`VMWRITE`)
    pub fn write(&mut self, field: u64, value: u64) -> Result<(), &'static str> {
        let vmwrite_failed: u8;
        unsafe {
            asm!(
                "vmwrite {0}, {1}",
                "setna {2}",
                in(reg) field,
                in(reg) value,
                out(reg_byte) vmwrite_failed,
                options(nostack),
            );
        }
        if vmwrite_failed != 0 {
            return Err("Failed to write VMCS field");
        }
        Ok(())
    }
}
