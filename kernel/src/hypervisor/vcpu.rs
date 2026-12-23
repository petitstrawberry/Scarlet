extern crate alloc;

use crate::sync::IrqSpinLock;
use alloc::sync::Arc;
use alloc::sync::Weak;
use core::sync::atomic::{AtomicUsize, Ordering, fence};

#[cfg(feature = "hypervisor")]
use crate::arch::hv::guest_vcpu::GuestVcpu;
use crate::hypervisor::types::{FirmwareCall, InterruptType};
use crate::object::capability::ControlOps;

pub type VcpuId = u32;

/// The CPU a vCPU runs on, for interrupts raised meanwhile.
///
/// The runner publishes its CPU before it looks for pending interrupts, and a
/// producer records its interrupt before it looks for the CPU. So either the
/// runner sees the interrupt, or the producer sees the CPU and interrupts it.
/// The runner keeps host interrupts masked until it enters the guest, so one
/// sent in between makes the guest exit at once.
pub struct RunningCpu(AtomicUsize);

impl RunningCpu {
    const NONE: usize = usize::MAX;

    pub const fn new() -> Self {
        Self(AtomicUsize::new(Self::NONE))
    }

    /// Publish that `cpu` is about to inject interrupts and enter the guest.
    pub fn enter(&self, cpu: usize) {
        self.0.store(cpu, Ordering::Relaxed);
        fence(Ordering::SeqCst);
    }

    /// The vCPU will not enter the guest again without another `enter`.
    pub fn leave(&self) {
        self.0.store(Self::NONE, Ordering::Release);
    }

    /// Whether the vCPU may be in the guest.
    pub fn is_running(&self) -> bool {
        self.0.load(Ordering::Acquire) != Self::NONE
    }

    /// Make the guest exit, after an interrupt has been recorded for it.
    pub fn kick(&self) {
        fence(Ordering::SeqCst);
        let cpu = self.0.load(Ordering::Relaxed);
        if cpu != Self::NONE {
            crate::sched::scheduler::kick_guest_cpu(cpu);
        }
    }
}

const HV_VCPU_TIME_SLICE_NS: u64 = 100_000_000;

pub mod vcpu_ctl {
    pub const RUN: u32 = 0x01;
    pub const GET_ONE_REG: u32 = 0x02;
    pub const SET_ONE_REG: u32 = 0x03;
    pub const INJECT_INTERRUPT: u32 = 0x04;
    pub const CLEAR_INTERRUPT: u32 = 0x05;
}

#[repr(C)]
pub struct VcpuOneReg {
    pub index: u32,
    pub _padding: u32,
    pub value: u64,
}

pub fn mark_current_task_running_hv_vcpu() {
    let cpu_id = crate::arch::get_cpu().get_cpuid();
    if let Some(task) = crate::sched::scheduler::current_task(cpu_id) {
        // Renewing the slice on every entry would reprogram the timer each
        // time and let a vCPU that exits often hold its CPU indefinitely.
        if task.time_slice_duration_ns() == HV_VCPU_TIME_SLICE_NS {
            return;
        }
        task.set_time_slice_duration_ns(HV_VCPU_TIME_SLICE_NS);
        crate::sched::scheduler::refresh_current_task_slice(cpu_id);
    }
}

/// Whether a task that runs a vCPU has to act on a signal first. An entry must
/// check this with host interrupts masked: the signal's sender interrupts the
/// CPU, which has no effect before that.
pub fn is_interrupted(task: &crate::task::Task) -> bool {
    task.has_pending_process_control() || task.termination_signal().is_some()
}

pub trait VcpuObject: ControlOps + Send + Sync {
    fn id(&self) -> VcpuId;

    /// Handle the firmware call that the guest has exited for, if a native VMM
    /// leaves them to the kernel. See
    /// [`scarlet_abi::hypervisor::FAST_PATH_FIRMWARE`].
    fn handle_firmware_call(&self) -> FirmwareCall {
        FirmwareCall::Forward
    }

    /// The vCPU itself, for what only this architecture has.
    fn as_arch(&self) -> Option<&crate::arch::hv::Vcpu> {
        None
    }

    fn inject_interrupt(&self, irq_type: InterruptType);
    fn clear_interrupt(&self, irq_type: InterruptType);
    fn set_irq_line(&self, _irq: u32, level: bool) {
        if level {
            self.inject_interrupt(InterruptType::External);
        } else {
            self.clear_interrupt(InterruptType::External);
        }
    }
    fn trigger_irq(&self, irq: u32) {
        self.set_irq_line(irq, true);
    }
    fn get_reg(&self, index: usize) -> Result<u64, &'static str>;
    fn set_reg(&self, index: usize, value: u64) -> Result<(), &'static str>;
    fn set_virtual_timer_next_event(&self, _next_event: u64) -> Result<(), &'static str> {
        Err("Virtual timer is not supported")
    }
    fn wait_for_interrupt(&self, trapframe: &mut crate::arch::Trapframe) {
        crate::sched::scheduler::schedule(trapframe);
    }
    fn run(&self) -> Result<crate::hypervisor::VmExit, &'static str>;
}
