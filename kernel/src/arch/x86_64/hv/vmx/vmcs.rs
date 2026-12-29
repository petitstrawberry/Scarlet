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

// The control fields.
const PIN_BASED_CONTROLS: u64 = 0x4000;
const PRIMARY_CONTROLS: u64 = 0x4002;
const EXCEPTION_BITMAP: u64 = 0x4004;
const PAGE_FAULT_ERROR_CODE_MASK: u64 = 0x4006;
const PAGE_FAULT_ERROR_CODE_MATCH: u64 = 0x4008;
const CR3_TARGET_COUNT: u64 = 0x400a;
const EXIT_CONTROLS: u64 = 0x400c;
const EXIT_MSR_STORE_COUNT: u64 = 0x400e;
const EXIT_MSR_LOAD_COUNT: u64 = 0x4010;
const ENTRY_CONTROLS: u64 = 0x4012;
const ENTRY_MSR_LOAD_COUNT: u64 = 0x4014;
const ENTRY_INTERRUPTION_INFO: u64 = 0x4016;
const SECONDARY_CONTROLS: u64 = 0x401e;

pub const PIN_EXTERNAL_INTERRUPT_EXITING: u32 = 1 << 0;
pub const PIN_NMI_EXITING: u32 = 1 << 3;

pub const PRIMARY_HLT_EXITING: u32 = 1 << 7;
pub const PRIMARY_UNCONDITIONAL_IO_EXITING: u32 = 1 << 24;
pub const PRIMARY_ACTIVATE_SECONDARY: u32 = 1 << 31;

pub const SECONDARY_ENABLE_EPT: u32 = 1 << 1;
pub const SECONDARY_UNRESTRICTED_GUEST: u32 = 1 << 7;

pub const EXIT_HOST_64BIT: u32 = 1 << 9;
pub const EXIT_SAVE_EFER: u32 = 1 << 20;
pub const EXIT_LOAD_EFER: u32 = 1 << 21;

pub const ENTRY_LOAD_EFER: u32 = 1 << 15;

const IA32_VMX_PROCBASED_CTLS2: u32 = 0x48b;
const IA32_VMX_TRUE_PINBASED_CTLS: u32 = 0x48d;
const IA32_VMX_TRUE_PROCBASED_CTLS: u32 = 0x48e;
const IA32_VMX_TRUE_EXIT_CTLS: u32 = 0x48f;
const IA32_VMX_TRUE_ENTRY_CTLS: u32 = 0x490;

/// `IA32_VMX_BASIC`: the CPU has the `IA32_VMX_TRUE_*` MSRs.
const BASIC_TRUE_CTLS: u64 = 1 << 55;

/// The control fields whose allowed values depend on the CPU.
#[derive(Clone, Copy)]
pub enum Controls {
    PinBased,
    PrimaryProcBased,
    SecondaryProcBased,
    Exit,
    Entry,
}

pub struct Vmcs {
    region: ContiguousPages,
}

#[derive(CpuBound)]
pub struct VmcsSlot {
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
    fn read(&self, field: u64) -> Result<u64, &'static str> {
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
    fn write(&mut self, field: u64, value: u64) -> Result<(), &'static str> {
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

    /// Writes `wanted` to a control field, together with the bits that the CPU
    /// requires to be 1. Fails if the CPU lacks one of the wanted controls.
    pub fn write_controls(
        &mut self,
        controls: Controls,
        wanted: u32,
    ) -> Result<(), &'static str> {
        // SAFETY: a VMCS is loaded, so this CPU supports VMX and has this MSR.
        if unsafe { rdmsr(IA32_VMX_BASIC) } & BASIC_TRUE_CTLS == 0 {
            return Err("The CPU lacks the IA32_VMX_TRUE_* MSRs");
        }

        let (field, msr) = match controls {
            Controls::PinBased => (PIN_BASED_CONTROLS, IA32_VMX_TRUE_PINBASED_CTLS),
            Controls::PrimaryProcBased => (PRIMARY_CONTROLS, IA32_VMX_TRUE_PROCBASED_CTLS),
            Controls::SecondaryProcBased => {
                // The MSR exists only if the secondary controls can be activated.
                // SAFETY: the CPU has the TRUE MSRs, as checked above.
                let primary = unsafe { rdmsr(IA32_VMX_TRUE_PROCBASED_CTLS) };
                adjust_controls(primary, PRIMARY_ACTIVATE_SECONDARY)?;
                (SECONDARY_CONTROLS, IA32_VMX_PROCBASED_CTLS2)
            }
            Controls::Exit => (EXIT_CONTROLS, IA32_VMX_TRUE_EXIT_CTLS),
            Controls::Entry => (ENTRY_CONTROLS, IA32_VMX_TRUE_ENTRY_CTLS),
        };
        // SAFETY: the CPU has the MSR, as checked above.
        let capability = unsafe { rdmsr(msr) };
        self.write(field, adjust_controls(capability, wanted)?.into())
    }

    /// Writes 0 to the control fields that SHV does not use. VMCLEAR does not
    /// set them to 0.
    pub fn zero_unused_controls(&mut self) -> Result<(), &'static str> {
        for field in [
            EXCEPTION_BITMAP,
            PAGE_FAULT_ERROR_CODE_MASK,
            PAGE_FAULT_ERROR_CODE_MATCH,
            CR3_TARGET_COUNT,
            EXIT_MSR_STORE_COUNT,
            EXIT_MSR_LOAD_COUNT,
            ENTRY_MSR_LOAD_COUNT,
            ENTRY_INTERRUPTION_INFO,
        ] {
            self.write(field, 0)?;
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

        // SAFETY: the caller guarantees that the VMCS is safe to enter. If the entry
        // fails, only the flags change and execution continues here.
        unsafe {
            asm!(
                "vmlaunch",
                "setc {0}",
                out(reg_byte) no_vmcs,
                options(nostack),
            );
        }

        // If `no_vmcs` is set, it means that the CPU does not have a current VMCS loaded,
        // which should not happen because we just loaded one. This indicates a serious
        // error in the VMCS management, so we panic with a message.
        assert!(no_vmcs == 0, "LoadedVmcs exists but this CPU has no current VMCS");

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
}

/// Adds the bits that must be 1 to `wanted`. A capability MSR has them in its
/// lower half, and the bits that may be 1 in its upper half.
fn adjust_controls(capability: u64, wanted: u32) -> Result<u32, &'static str> {
    let required = capability as u32;
    let allowed = (capability >> 32) as u32;
    if wanted & !allowed != 0 {
        return Err("The CPU lacks a VMX control that SHV needs");
    }
    Ok(wanted | required)
}

