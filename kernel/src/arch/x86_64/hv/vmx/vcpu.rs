use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::arch::descriptors::{KERNEL_CS, KERNEL_SS, TSS_SELECTOR, table_addresses};
use crate::arch::hv::guest_vcpu::GuestVcpu;
use crate::arch::hv::vm::X86_64VmObject;
use crate::arch::hv::vmx::{CR4_VMXE, vmcs::*};
use crate::arch::registers::{
    CR0_CD, CR0_NE, CR0_NW, IA32_EFER, IA32_FS_BASE, IA32_GS_BASE, rdmsr, read_cr0, read_cr3,
    read_cr4,
};
use crate::hypervisor::VmExit;
use crate::hypervisor::types::InterruptType;
use crate::hypervisor::vcpu::{VcpuId, VcpuObject, VcpuOneReg, vcpu_ctl};
use crate::object::capability::ControlOps;
use crate::sync::IrqSpinLock;
use crate::task::mytask;

/// The bits of CR0 and CR4 that the guest cannot change by itself. The VMCS has
/// the host's values of them, and `GuestVcpu` the guest's.
const CR0_HOST_BITS: u64 = (CR0_NE | CR0_CD | CR0_NW) as u64;
const CR4_HOST_BITS: u64 = CR4_VMXE as u64;

struct VcpuState {
    /// `None` while it is loaded on a CPU.
    vmcs: Option<Vmcs>,
    guest: GuestVcpu,
}

pub struct VmxVcpuObject {
    id: VcpuId,
    /// Keeps the VM alive as long as the vCPU; the VM refers back weakly.
    vm: Arc<X86_64VmObject>,
    // The state of the vCPU, including its VMCS. `None` while it is loaded on a CPU.
    state: IrqSpinLock<VcpuState>,
}



impl VmxVcpuObject {
    pub fn new(id: VcpuId, vm: &Arc<X86_64VmObject>) -> Result<Arc<Self>, &'static str> {
        // The slot keeps this task on the CPU, whose VMX state `Vmcs::new` checks.
        let mut slot = slot()?;
        let mut loaded = slot.load(Vmcs::new()?)?;
        let written = (|| {
            loaded.write_controls(
                Controls::PinBased,
                PIN_EXTERNAL_INTERRUPT_EXITING | PIN_NMI_EXITING,
            )?;
            loaded.write_controls(
                Controls::PrimaryProcBased,
                PRIMARY_HLT_EXITING | PRIMARY_UNCONDITIONAL_IO_EXITING | PRIMARY_ACTIVATE_SECONDARY,
            )?;
            loaded.write_controls(
                Controls::SecondaryProcBased,
                SECONDARY_ENABLE_EPT | SECONDARY_UNRESTRICTED_GUEST,
            )?;
            loaded.write_controls(
                Controls::Exit,
                EXIT_HOST_64BIT | EXIT_SAVE_EFER | EXIT_LOAD_EFER,
            )?;
            loaded.write_controls(Controls::Entry, ENTRY_LOAD_EFER)?;

            // Disable the features that SHV does not use.
            loaded.write_controls(Controls::ExceptionBitmap, 0)?;
            loaded.write_controls(Controls::PageFaultErrorCodeMask, 0)?;
            loaded.write_controls(Controls::PageFaultErrorCodeMatch, 0)?;
            loaded.write_controls(Controls::Cr3TargetCount, 0)?;
            loaded.write_controls(Controls::ExitMsrStoreCount, 0)?;
            loaded.write_controls(Controls::ExitMsrLoadCount, 0)?;
            loaded.write_controls(Controls::EntryMsrLoadCount, 0)?;
            loaded.write_controls(Controls::EntryInterruptionInfo, 0)?;

            loaded.write_controls(Controls::Cr0GuestHostMask, CR0_HOST_BITS)?;
            loaded.write_controls(Controls::Cr4GuestHostMask, CR4_HOST_BITS)?;

            // There is no shadow VMCS.
            loaded.write_guest_state(GuestState::VmcsLinkPointer, u64::MAX)?;
            loaded.write_guest_state(GuestState::InterruptibilityState, 0)?;
            loaded.write_guest_state(GuestState::ActivityState, 0)?;
            loaded.write_guest_state(GuestState::PendingDebugExceptions, 0)?;
            loaded.write_guest_state(GuestState::SysenterCs, 0)?;
            loaded.write_guest_state(GuestState::SysenterEsp, 0)?;
            loaded.write_guest_state(GuestState::SysenterEip, 0)
        })();
        // Unload first, so that a failed write does not leave the slot occupied.
        let vmcs = slot.unload()?;
        written?;

        Ok(Arc::new(Self {
            id,
            vm: Arc::clone(vm),
            state: IrqSpinLock::new(VcpuState {
                vmcs: Some(vmcs),
                guest: GuestVcpu::new(),
            }),
        }))
    }
}

impl VcpuObject for VmxVcpuObject {
    fn id(&self) -> VcpuId {
        self.id
    }

    fn as_arch(&self) -> Option<&Self> {
        Some(self)
    }

    fn inject_interrupt(&self, _irq_type: InterruptType) {
        todo!()
    }

    fn clear_interrupt(&self, _irq_type: InterruptType) {
        todo!()
    }

    fn get_reg(&self, _index: usize) -> Result<u64, &'static str> {
        todo!()
    }

    fn set_reg(&self, _index: usize, _value: u64) -> Result<(), &'static str> {
        todo!()
    }

    fn run(&self) -> Result<VmExit, &'static str> {
        todo!()
    }
}

/// Saves the state of this CPU, except RSP and RIP, in the VMCS. A VM exit
/// restores it.
fn save_host_state(loaded: &mut LoadedVmcs, cpu_id: usize) -> Result<(), &'static str> {
    loaded.write_host_state(HostState::Cr0, read_cr0() as u64)?;
    loaded.write_host_state(HostState::Cr3, read_cr3() as u64)?;
    loaded.write_host_state(HostState::Cr4, read_cr4() as u64)?;

    loaded.write_host_state(HostState::CsSelector, KERNEL_CS.into())?;
    loaded.write_host_state(HostState::SsSelector, KERNEL_SS.into())?;
    loaded.write_host_state(HostState::DsSelector, 0)?;
    loaded.write_host_state(HostState::EsSelector, 0)?;
    loaded.write_host_state(HostState::FsSelector, 0)?;
    loaded.write_host_state(HostState::GsSelector, 0)?;
    loaded.write_host_state(HostState::TrSelector, TSS_SELECTOR.into())?;

    // SAFETY: every x86-64 CPU has these MSRs.
    let (fs_base, gs_base, efer) =
        unsafe { (rdmsr(IA32_FS_BASE), rdmsr(IA32_GS_BASE), rdmsr(IA32_EFER)) };
    loaded.write_host_state(HostState::FsBase, fs_base)?;
    loaded.write_host_state(HostState::GsBase, gs_base)?;
    loaded.write_host_state(HostState::Efer, efer)?;

    let (gdt, tss, idt) = table_addresses(cpu_id);
    loaded.write_host_state(HostState::GdtrBase, gdt)?;
    loaded.write_host_state(HostState::TrBase, tss)?;
    loaded.write_host_state(HostState::IdtrBase, idt)?;

    // The kernel does not use SYSENTER.
    loaded.write_host_state(HostState::SysenterCs, 0)?;
    loaded.write_host_state(HostState::SysenterEsp, 0)?;
    loaded.write_host_state(HostState::SysenterEip, 0)
}

/// Saves the guest's registers from the VMCS, except the general-purpose ones,
/// which are not in it.
fn save_guest_state(loaded: &LoadedVmcs, guest: &mut GuestVcpu) -> Result<(), &'static str> {
    use GuestState::*;

    guest.rip = loaded.read_guest_state(Rip)?;
    guest.rsp = loaded.read_guest_state(Rsp)?;
    guest.rflags = loaded.read_guest_state(Rflags)?;

    let cr0 = loaded.read_guest_state(Cr0)?;
    guest.cr0 = cr0 & !CR0_HOST_BITS | guest.cr0 & CR0_HOST_BITS;
    let cr4 = loaded.read_guest_state(Cr4)?;
    guest.cr4 = cr4 & !CR4_HOST_BITS | guest.cr4 & CR4_HOST_BITS;
    guest.cr3 = loaded.read_guest_state(Cr3)?;
    guest.efer = loaded.read_guest_state(Efer)?;

    for (segment, selector, base, limit, access_rights) in [
        (&mut guest.es, EsSelector, EsBase, EsLimit, EsAccessRights),
        (&mut guest.cs, CsSelector, CsBase, CsLimit, CsAccessRights),
        (&mut guest.ss, SsSelector, SsBase, SsLimit, SsAccessRights),
        (&mut guest.ds, DsSelector, DsBase, DsLimit, DsAccessRights),
        (&mut guest.fs, FsSelector, FsBase, FsLimit, FsAccessRights),
        (&mut guest.gs, GsSelector, GsBase, GsLimit, GsAccessRights),
        (&mut guest.ldtr, LdtrSelector, LdtrBase, LdtrLimit, LdtrAccessRights),
        (&mut guest.tr, TrSelector, TrBase, TrLimit, TrAccessRights),
    ] {
        segment.selector = loaded.read_guest_state(selector)? as u16;
        segment.base = loaded.read_guest_state(base)?;
        segment.limit = loaded.read_guest_state(limit)? as u32;
        segment.access_rights = loaded.read_guest_state(access_rights)? as u32;
    }

    guest.gdtr.base = loaded.read_guest_state(GdtrBase)?;
    guest.gdtr.limit = loaded.read_guest_state(GdtrLimit)? as u32;
    guest.idtr.base = loaded.read_guest_state(IdtrBase)?;
    guest.idtr.limit = loaded.read_guest_state(IdtrLimit)? as u32;
    Ok(())
}

/// Loads the guest's registers into the VMCS, except the general-purpose ones,
/// which are not in it.
fn load_guest_state(loaded: &mut LoadedVmcs, guest: &GuestVcpu) -> Result<(), &'static str> {
    loaded.write_guest_state(GuestState::Rip, guest.rip)?;
    loaded.write_guest_state(GuestState::Rsp, guest.rsp)?;
    loaded.write_guest_state(GuestState::Rflags, guest.rflags)?;

    // VMX needs NE and VMXE to be 1. The guest sees its own values.
    loaded.write_guest_state(GuestState::Cr0, guest.cr0 | CR0_NE as u64)?;
    loaded.write_controls(Controls::Cr0ReadShadow, guest.cr0)?;
    loaded.write_guest_state(GuestState::Cr4, guest.cr4 | CR4_VMXE as u64)?;
    loaded.write_controls(Controls::Cr4ReadShadow, guest.cr4)?;
    loaded.write_guest_state(GuestState::Cr3, guest.cr3)?;
    loaded.write_guest_state(GuestState::Efer, guest.efer)?;

    use GuestState::*;
    for (segment, selector, base, limit, access_rights) in [
        (guest.es, EsSelector, EsBase, EsLimit, EsAccessRights),
        (guest.cs, CsSelector, CsBase, CsLimit, CsAccessRights),
        (guest.ss, SsSelector, SsBase, SsLimit, SsAccessRights),
        (guest.ds, DsSelector, DsBase, DsLimit, DsAccessRights),
        (guest.fs, FsSelector, FsBase, FsLimit, FsAccessRights),
        (guest.gs, GsSelector, GsBase, GsLimit, GsAccessRights),
        (guest.ldtr, LdtrSelector, LdtrBase, LdtrLimit, LdtrAccessRights),
        (guest.tr, TrSelector, TrBase, TrLimit, TrAccessRights),
    ] {
        loaded.write_guest_state(selector, segment.selector.into())?;
        loaded.write_guest_state(base, segment.base)?;
        loaded.write_guest_state(limit, segment.limit.into())?;
        loaded.write_guest_state(access_rights, segment.access_rights.into())?;
    }

    loaded.write_guest_state(GdtrBase, guest.gdtr.base)?;
    loaded.write_guest_state(GdtrLimit, guest.gdtr.limit.into())?;
    loaded.write_guest_state(IdtrBase, guest.idtr.base)?;
    loaded.write_guest_state(IdtrLimit, guest.idtr.limit.into())
}

fn translate_user_ptr(arg: usize) -> Result<usize, &'static str> {
    if arg == 0 {
        return Err("Invalid argument pointer");
    }
    mytask()
        .ok_or("No current task")?
        .vm_manager
        .translate_to_kva(arg)
        .ok_or("Invalid user pointer")
}

fn interrupt_type(arg: usize) -> Result<InterruptType, &'static str> {
    match arg {
        0 => Ok(InterruptType::Software),
        1 => Ok(InterruptType::Timer),
        2 => Ok(InterruptType::External),
        _ => Err("Invalid interrupt type"),
    }
}

impl ControlOps for VmxVcpuObject {
    fn control(&self, command: u32, arg: usize) -> Result<i32, &'static str> {
        match command {
            vcpu_ctl::RUN => Err("Use sys_shv_vcpu_run"),
            vcpu_ctl::GET_ONE_REG => {
                let target_ptr = translate_user_ptr(arg)?;
                // SAFETY: translate_user_ptr validated the address; caller
                // guarantees it points to a writable VcpuOneReg.
                let one_reg = unsafe { &mut *(target_ptr as *mut VcpuOneReg) };
                one_reg.value = self.get_reg(one_reg.index as usize)?;
                Ok(0)
            }
            vcpu_ctl::SET_ONE_REG => {
                let target_ptr = translate_user_ptr(arg)?;
                // SAFETY: translate_user_ptr validated the address; caller
                // guarantees it points to a valid VcpuOneReg.
                let one_reg = unsafe { core::ptr::read(target_ptr as *const VcpuOneReg) };
                self.set_reg(one_reg.index as usize, one_reg.value)?;
                Ok(0)
            }
            vcpu_ctl::INJECT_INTERRUPT => {
                self.inject_interrupt(interrupt_type(arg)?);
                Ok(0)
            }
            vcpu_ctl::CLEAR_INTERRUPT => {
                self.clear_interrupt(interrupt_type(arg)?);
                Ok(0)
            }
            _ => Err("Unsupported vCPU control command"),
        }
    }

    fn supported_control_commands(&self) -> Vec<(u32, &'static str)> {
        alloc::vec![
            (vcpu_ctl::RUN, "Run vCPU"),
            (vcpu_ctl::GET_ONE_REG, "Get one register"),
            (vcpu_ctl::SET_ONE_REG, "Set one register"),
            (vcpu_ctl::INJECT_INTERRUPT, "Inject interrupt"),
            (vcpu_ctl::CLEAR_INTERRUPT, "Clear interrupt"),
        ]
    }
}
