use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use scarlet_abi::hypervisor::{
    VM_CREATE_IRQ_EVENT, VM_REMOVE_IRQ_EVENT, VM_SET_IRQ_LINE, VmIrqLine,
};

use super::Vcpu;
use crate::hypervisor::irq::InterruptEvents;
use crate::hypervisor::memory::{MemorySlot, MemorySlotFlags, MemorySlotManager};
use crate::hypervisor::vcpu::{VcpuId, VcpuObject};
use crate::hypervisor::vm::{ScarletVmMemoryRegion, VmId, VmObject, read_record, vm_ctl};
use crate::object::capability::ControlOps;
use crate::sync::IrqSpinLock;
use crate::vm::manager::VirtualMemoryManager;
use crate::vm::observer::HostMappingObserver;

pub type Vm = X86_64VmObject;

pub struct X86_64VmObject {
    id: VmId,
    /// The address space of the task that created the VM. It stays outside the
    /// lock so that `owner_mm()` can return a reference.
    owner_mm: VirtualMemoryManager,
    state: IrqSpinLock<VmState>,
    irq_events: Arc<InterruptEvents>,
}

struct VmState {
    /// A vCPU keeps its VM alive, so the VM refers back weakly.
    vcpus: Vec<(VcpuId, Weak<Vcpu>)>,
    memory_slots: MemorySlotManager,
}

pub fn create_vm(
    id: VmId,
    owner_mm: VirtualMemoryManager,
) -> Result<Arc<X86_64VmObject>, &'static str> {
    Ok(Arc::new(X86_64VmObject::new(id, owner_mm)?))
}

impl X86_64VmObject {
    pub fn new(id: VmId, owner_mm: VirtualMemoryManager) -> Result<Self, &'static str> {
        Ok(Self {
            id,
            owner_mm,
            state: IrqSpinLock::new(VmState {
                vcpus: Vec::new(),
                memory_slots: MemorySlotManager::new(),
            }),
            irq_events: InterruptEvents::new(),
        })
    }

    pub fn vcpu_count(&self) -> usize {
        let state = self.state.lock();
        let alive = |vcpu: &&(VcpuId, Weak<Vcpu>)| vcpu.1.strong_count() != 0;
        state.vcpus.iter().filter(alive).count()
    }

    pub(crate) fn find_vcpu(&self, vcpu_id: VcpuId) -> Option<Arc<Vcpu>> {
        let state = self.state.lock();
        let (_, vcpu) = state.vcpus.iter().find(|(id, _)| *id == vcpu_id)?;
        vcpu.upgrade()
    }

    /// Set an interrupt line of a vCPU. `false` if there is no such vCPU.
    pub(crate) fn set_irq_line(&self, vcpu: VcpuId, irq: u32, level: bool) -> bool {
        self.find_vcpu(vcpu)
            .inspect(|vcpu| vcpu.set_irq_line(irq, level))
            .is_some()
    }

    /// Raise an interrupt of a vCPU. `false` as above.
    pub(crate) fn trigger_irq(&self, vcpu: VcpuId, irq: u32) -> bool {
        self.find_vcpu(vcpu)
            .inspect(|vcpu| vcpu.trigger_irq(irq))
            .is_some()
    }

    fn add_vcpu(self: &Arc<Self>, vcpu_id: VcpuId) -> Result<Arc<Vcpu>, &'static str> {
        let vcpu = Vcpu::new(vcpu_id, self)?;
        {
            let mut state = self.state.lock();
            state.vcpus.retain(|(_, vcpu)| vcpu.strong_count() != 0);
            if state.vcpus.iter().any(|(id, _)| *id == vcpu_id) {
                return Err("vCPU ID already exists");
            }
            state.vcpus.push((vcpu_id, Arc::downgrade(&vcpu)));
        }
        self.irq_events.replay_levels(vcpu_id);
        Ok(vcpu)
    }
}

impl VmObject for X86_64VmObject {
    fn irq_events(&self) -> &Arc<InterruptEvents> {
        &self.irq_events
    }

    fn id(&self) -> VmId {
        self.id
    }

    fn create_vcpu(self: &Arc<Self>, vcpu_id: VcpuId) -> Result<Arc<dyn VcpuObject>, &'static str> {
        Ok(self.add_vcpu(vcpu_id)?)
    }

    fn set_memory_region(
        &self,
        slot_id: u32,
        guest_phys_addr: u64,
        memory_size: u64,
        host_userspace_addr: u64,
        flags: MemorySlotFlags,
    ) -> Result<(), &'static str> {
        let mut state = self.state.lock();
        // TODO: unmap the old slot from the EPT before the lock is released. The
        // caller may reuse its memory as soon as this returns.
        let _old = state.memory_slots.set_slot(MemorySlot {
            slot_id,
            guest_phys_addr,
            memory_size,
            userspace_addr: host_userspace_addr,
            flags,
        })?;
        Ok(())
    }

    fn owner_mm(&self) -> &VirtualMemoryManager {
        &self.owner_mm
    }
}

impl HostMappingObserver for X86_64VmObject {
    fn host_range_changed(&self, start: usize, end: usize) {
        let mut state = self.state.lock();
        // TODO: unmap these ranges from the EPT before the lock is released. The
        // owner's address space frees the pages after this returns.
        let _ranges = state
            .memory_slots
            .host_range_changed(start as u64, end as u64);
    }
}

impl ControlOps for X86_64VmObject {
    fn control(&self, command: u32, arg: usize) -> Result<i32, &'static str> {
        match command {
            VM_CREATE_IRQ_EVENT | VM_REMOVE_IRQ_EVENT => {
                crate::hypervisor::irq::native_control(self.id, command, arg)
            }
            vm_ctl::SET_MEMORY_REGION => {
                let target_ptr = self
                    .owner_mm
                    .translate_to_kva(arg)
                    .ok_or("Invalid user pointer")?;
                // SAFETY: caller guarantees arg points to a valid ScarletVmMemoryRegion
                // in the VM's owner address space.
                let region = unsafe { core::ptr::read(target_ptr as *const ScarletVmMemoryRegion) };
                self.set_memory_region(
                    region.slot_id,
                    region.guest_phys_addr,
                    region.memory_size,
                    region.host_phys_addr,
                    MemorySlotFlags {
                        readonly: (region.flags & 1) != 0,
                    },
                )?;
                Ok(0)
            }
            vm_ctl::GET_VCPU_COUNT => Ok(self.vcpu_count() as i32),
            VM_SET_IRQ_LINE => {
                // SAFETY: the record consists of integers.
                let line: VmIrqLine = unsafe { read_record(arg) }?;
                if line.reserved != 0
                    || !self.set_irq_line(line.vcpu, line.interrupt, line.level != 0)
                {
                    return Err("No such interrupt");
                }
                Ok(0)
            }
            _ => Err("Unsupported VM control command"),
        }
    }

    fn supported_control_commands(&self) -> Vec<(u32, &'static str)> {
        alloc::vec![
            (VM_CREATE_IRQ_EVENT, "Create virtual interrupt event"),
            (VM_REMOVE_IRQ_EVENT, "Disconnect virtual interrupt event"),
            (vm_ctl::SET_MEMORY_REGION, "Set memory region"),
            (vm_ctl::GET_VCPU_COUNT, "Get vCPU count"),
            (VM_SET_IRQ_LINE, "Set an interrupt line"),
        ]
    }
}
