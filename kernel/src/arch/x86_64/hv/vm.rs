use alloc::sync::Arc;

use crate::hypervisor::irq::InterruptEvents;
use crate::hypervisor::memory::MemorySlotFlags;
use crate::hypervisor::vcpu::{VcpuId, VcpuObject};
use crate::hypervisor::vm::{VmId, VmObject};
use crate::object::capability::ControlOps;
use crate::vm::manager::VirtualMemoryManager;
use crate::vm::observer::HostMappingObserver;

pub struct Vm {}

pub fn create_vm(_id: VmId, _owner_mm: VirtualMemoryManager) -> Result<Arc<Vm>, &'static str> {
    Err("VMs are not supported on x86_64 yet")
}

impl Vm {
    pub fn set_irq_line(&self, _vcpu: u32, _irq: u32, _level: bool) {
        todo!()
    }

    pub fn trigger_irq(&self, _vcpu: u32, _irq: u32) -> bool {
        todo!()
    }
}

impl ControlOps for Vm {}

impl VmObject for Vm {
    fn irq_events(&self) -> &Arc<InterruptEvents> {
        todo!()
    }

    fn id(&self) -> VmId {
        todo!()
    }

    fn create_vcpu(
        self: &Arc<Self>,
        _vcpu_id: VcpuId,
    ) -> Result<Arc<dyn VcpuObject>, &'static str> {
        todo!()
    }

    fn set_memory_region(
        &self,
        _slot_id: u32,
        _guest_phys_addr: u64,
        _memory_size: u64,
        _host_userspace_addr: u64,
        _flags: MemorySlotFlags,
    ) -> Result<(), &'static str> {
        todo!()
    }

    fn owner_mm(&self) -> &VirtualMemoryManager {
        todo!()
    }
}

impl HostMappingObserver for Vm {
    fn host_range_changed(&self, _start: usize, _end: usize) {
        todo!()
    }
}
