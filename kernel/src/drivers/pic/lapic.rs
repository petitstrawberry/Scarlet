//! Local APIC of x86-64 as a software interrupt controller.
//!
//! The kernel raises interrupts between CPUs through the architecture code
//! directly. This controller makes the generic code initialize the local APIC
//! of each CPU at the right time.

use alloc::boxed::Box;

use crate::arch::{apic, interrupt::VECTOR_RESCHEDULE};
use crate::early_initcall;
use crate::environment::MAX_NUM_CPUS;
use crate::interrupt::controllers::{InterruptControllerInitMode, SoftwareInterruptController};
use crate::interrupt::{CpuId, InterruptError, InterruptManager, InterruptResult};

struct LocalApic;

impl SoftwareInterruptController for LocalApic {
    fn init(&mut self, cpu_id: CpuId, _mode: InterruptControllerInitMode) -> InterruptResult<()> {
        apic::init_local().map_err(|error| {
            crate::println!("[apic] CPU {}: {}", cpu_id, error);
            InterruptError::HardwareError
        })
    }

    // A software interrupt cannot be masked on its own.
    fn enable_software_interrupt(&self, _cpu_id: CpuId) -> InterruptResult<()> {
        Ok(())
    }

    fn disable_software_interrupt(&self, _cpu_id: CpuId) -> InterruptResult<()> {
        Err(InterruptError::NotSupported)
    }

    fn is_software_interrupt_pending(&self, _cpu_id: CpuId) -> bool {
        false
    }

    // The interrupt handler does this.
    fn clear_software_interrupt(&mut self, _cpu_id: CpuId) -> InterruptResult<()> {
        Ok(())
    }

    fn send_software_interrupt(&self, target_cpu: CpuId) -> InterruptResult<()> {
        if apic::send_ipi(target_cpu as usize, VECTOR_RESCHEDULE) {
            Ok(())
        } else {
            Err(InterruptError::InvalidCpuId)
        }
    }
}

fn register_controller() {
    if let Err(error) = InterruptManager::global().register_software_interrupt_controller_for_range(
        Box::new(LocalApic),
        0..MAX_NUM_CPUS as CpuId,
    ) {
        crate::println!("[apic] failed to register the local APIC: {}", error);
    }
}

early_initcall!(register_controller);
