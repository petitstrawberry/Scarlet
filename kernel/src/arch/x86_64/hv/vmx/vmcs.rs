//! VMCS (Virtual Machine Control Structure) support for Intel VMX.
//!
//! This module provides support for the VMCS (Virtual Machine Control Structure) used in Intel's VMX (Virtual Machine Extensions). It includes functionality for managing the VMCS, handling virtualization-specific instructions, and interfacing with the underlying hardware to enable efficient virtualization.

use core::arch::asm;

use crate::{
    arch::{
        hv::vmx::{IA32_VMX_BASIC, check_enabled},
        registers::rdmsr,
    },
    mem::page::ContiguousPages,
    sync::{CpuBound, CpuRefCell, CpuRefMut, PreemptGuard},
};

pub struct Vmcs {
    region: ContiguousPages,
}

#[derive(CpuBound)]
struct VmcsSlot {
    current: Option<Vmcs>,
}

static SLOT: CpuRefCell<VmcsSlot> =
    CpuRefCell::new([const { VmcsSlot { current: None } }; crate::environment::MAX_NUM_CPUS]);

/// Borrows this CPU's VMCS slot.
pub fn slot() -> Result<CpuRefMut<'static, VmcsSlot>, &'static str> {
    SLOT.try_borrow_mut()
        .ok_or("The VMCS slot is in use on this CPU")
}

/// A loaded VMCS, which is active on the current CPU.
pub struct LoadedVmcs<'a> {
    _slot: &'a mut VmcsSlot,
}

impl Vmcs {
    /// Creates a new VMCS and initializes it with the revision ID. (Allocate, set revision ID, and `VMCLEAR`.)
    pub fn new() -> Result<Self, &'static str> {
        let _preempt = PreemptGuard::new();
        check_enabled()?;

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

    /// Loads the VMCS into the current CPU's VMCS pointer.
    fn load(&mut self) -> Result<(), &'static str> {
        // Acquire exclusive access to the CPU's VMX region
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

        Ok(())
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

impl VmcsSlot {
    /// Returns the currently loaded VMCS on this CPU, if any.
    pub fn current(&mut self) -> Option<LoadedVmcs<'_>> {
        self.current.is_some().then_some(LoadedVmcs { _slot: self })
    }

    /// Loads a VMCS into the current CPU's VMCS pointer and marks it as the current VMCS.
    pub fn load(&mut self, mut vmcs: Vmcs) -> Result<LoadedVmcs<'_>, &'static str> {
        if self.current.is_some() {
            return Err("Another VMCS is loaded on this CPU");
        }
        vmcs.load()?;
        self.current = Some(vmcs);
        Ok(LoadedVmcs { _slot: self })
    }

    /// Unloads the currently loaded VMCS from the current CPU's VMCS pointer and returns it.
    pub fn unload(&mut self) -> Result<Vmcs, &'static str> {
        self.current.as_mut().ok_or("No VMCS loaded")?.clear()?;
        self.current.take().ok_or("No VMCS loaded")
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

    /// Enters the guest for the first time since the VMCS was cleared. (`VMLAUNCH`)
    ///
    /// This returns only if the VM entry fails. After a successful entry, the next
    /// VM exit continues at the host `RIP` and `RSP` in the VMCS.
    ///
    /// # Safety
    ///
    /// If the VMCS is complete enough for the VM entry to succeed:
    ///
    /// - Its host state must be valid for the kernel to continue from.
    /// - Its guest state and controls must not let the guest access memory or
    ///   devices that it does not own.
    pub unsafe fn launch(&mut self) -> Result<(), &'static str> {
        let no_vmcs: u8;
        let vmlaunch_failed: u8;

        // SAFETY: the caller guarantees that the VMCS is safe to enter. If the entry
        // fails, only the flags change and execution continues here.
        unsafe {
            asm!(
                "vmlaunch",
                "setc {0}",
                "setna {1}",
                out(reg_byte) no_vmcs,
                out(reg_byte) vmlaunch_failed,
                options(nostack),
            );
        }

        // If `no_vmcs` is set, it means that the CPU does not have a current VMCS loaded,
        // which should not happen because we just loaded one. This indicates a serious
        // error in the VMCS management, so we panic with a message.
        assert!(no_vmcs == 0, "LoadedVmcs exists but this CPU has no current VMCS");

        if vmlaunch_failed != 0 {
            let error_code = self.read(0x4400)?; // VM-instruction error field
            crate::println!("[vmx] VM-instruction error {}", error_code);

            return Err(match error_code {
                4 => "VMLAUNCH with non-clear VMCS",
                7 => "VM entry with invalid control field(s)",
                8 => "VM entry with invalid host-state field(s)",
                26 => "VM entry with events blocked by MOV SS",
                _ => "VMLAUNCH failed with another VM-instruction error",
            });
        }
        Ok(())
    }
}
