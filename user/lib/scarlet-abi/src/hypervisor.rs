//! Native VM control records (independent of Linux KVM).

pub const VM_CREATE_IRQ_EVENT: u32 = 0x04;
pub const VM_REMOVE_IRQ_EVENT: u32 = 0x05;
/// Hold a level until guest deactivation, then request device re-evaluation.
pub const IRQ_EVENT_RESAMPLE: u32 = 1;
pub const IRQ_EVENT_NONBLOCK: u32 = 2;

/// CREATE inputs: vcpu, interrupt, flags; remaining fields must be zero.
/// Outputs: owning trigger/resample handles (resample is zero for an edge event).
/// REMOVE inputs: vcpu, interrupt, trigger; resample is ignored and stays owned
/// by the caller. Interrupt is a controller-local ID, e.g. an AArch64 SPI INTID.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VmIrqEvent {
    pub vcpu: u32,
    pub interrupt: u32,
    pub flags: u32,
    pub trigger: u32,
    pub resample: u32,
    pub reserved: u32,
}

/// Have the kernel handle what the flags name. Set them before creating a vCPU.
pub const VM_SET_FAST_PATH: u32 = 0x03;
/// Accepted for compatibility: the kernel always handles guest timers that the
/// guest does not set through firmware.
pub const FAST_PATH_TIMER: u32 = 1;
/// Handle firmware calls (PSCI, or SBI without its consoles), and create all
/// vCPUs but the first one off. A VMM only gets the calls for the consoles, and
/// those that shut down or reset the system, after which no vCPU runs.
pub const FAST_PATH_FIRMWARE: u32 = 2;

/// Emulate the interrupt controller of [`VmInterruptController`]. Only AArch64
/// has one, a GICv3.
pub const VM_CREATE_INTERRUPT_CONTROLLER: u32 = 0x06;

/// Where the guest finds a GICv3. Each vCPU has a redistributor of 128 KiB, one
/// after the other.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VmInterruptController {
    pub distributor: u64,
    pub redistributors: u64,
}

/// Set the level of the interrupt in a [`VmIrqLine`].
pub const VM_SET_IRQ_LINE: u32 = 0x07;

/// The interrupt is a GIC INTID, whose vCPU matters if each has its own (below
/// 32). On RISC-V it is the external interrupt of the vCPU, whatever its ID.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VmIrqLine {
    pub vcpu: u32,
    pub interrupt: u32,
    pub level: u32,
    pub reserved: u32,
}

/// Return the frequency of the guest's timer in Hz, which has to be described to
/// a RISC-V guest. The argument is ignored.
pub const VM_GET_TIMER_FREQUENCY: u32 = 0x08;

const _: () = {
    assert!(core::mem::size_of::<VmInterruptController>() == 16);
    assert!(core::mem::size_of::<VmIrqLine>() == 16);
    assert!(core::mem::size_of::<VmIrqEvent>() == 24);
    assert!(core::mem::align_of::<VmIrqEvent>() == 4);
};
