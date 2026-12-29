use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::arch::descriptors::{KERNEL_CS, KERNEL_SS, TSS_SELECTOR, table_addresses};
use crate::arch::hv::vm::X86_64VmObject;
use crate::arch::hv::vmx::vmcs::*;
use crate::arch::registers::{
    IA32_EFER, IA32_FS_BASE, IA32_GS_BASE, rdmsr, read_cr0, read_cr3, read_cr4,
};
use crate::hypervisor::VmExit;
use crate::hypervisor::types::InterruptType;
use crate::hypervisor::vcpu::{VcpuId, VcpuObject, VcpuOneReg, vcpu_ctl};
use crate::object::capability::ControlOps;
use crate::sync::IrqSpinLock;
use crate::task::mytask;

struct VcpuState {
    /// `None` while it is loaded on a CPU.
    vmcs: Option<Vmcs>,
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
            loaded.write_controls(Controls::EntryInterruptionInfo, 0)
        })();
        // Unload first, so that a failed write does not leave the slot occupied.
        let vmcs = slot.unload()?;
        written?;

        Ok(Arc::new(Self {
            id,
            vm: Arc::clone(vm),
            state: IrqSpinLock::new(VcpuState { vmcs: Some(vmcs) }),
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
    // Save the host state in the VMCS, which a VM exit restores.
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
