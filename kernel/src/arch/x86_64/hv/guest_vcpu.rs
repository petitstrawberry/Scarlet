use crate::hypervisor::VmExit;
use crate::hypervisor::types::InterruptType;
use crate::hypervisor::vcpu::{VcpuId, VcpuObject};
use crate::object::capability::ControlOps;

pub struct GuestVcpu {}
pub struct Vcpu {}

impl ControlOps for Vcpu {}

impl VcpuObject for Vcpu {
    fn id(&self) -> VcpuId {
        todo!()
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
