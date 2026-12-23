//! Hypervisor support for userspace

pub mod arch;
pub mod types;

pub use scarlet_abi::hypervisor::{
    FAST_PATH_FIRMWARE, IRQ_EVENT_NONBLOCK, IRQ_EVENT_RESAMPLE, VmInterruptController, VmIrqEvent,
    VmIrqLine,
};
pub use types::{MmioInfo, VcpuExit, VcpuExitReason};

use scarlet_sys::{Syscall, syscall2, syscall3};

pub fn vm_create() -> Result<u32, ()> {
    // SAFETY: This fixed create operation takes no userspace pointers and returns a new VM handle.
    let ret = unsafe { syscall2(Syscall::ShvVmCreate, 0, 0) };
    if ret == usize::MAX {
        Err(())
    } else {
        Ok(ret as u32)
    }
}

pub fn vcpu_create(vm_handle: u32, vcpu_id: u32) -> Result<u32, ()> {
    // SAFETY: The kernel validates the VM handle and scalar vCPU ID and returns a new handle.
    let ret = unsafe { syscall2(Syscall::ShvVcpuCreate, vm_handle as usize, vcpu_id as usize) };
    if ret == usize::MAX {
        Err(())
    } else {
        Ok(ret as u32)
    }
}

/// Create counter handles connected to a virtual interrupt. `interrupt` is a
/// controller-local ID (AArch64 SPI INTID), independent of any Linux GSI.
///
/// On success the caller owns `trigger` and, in RESAMPLE mode, `resample`.
/// Adopt them with `Handle::from_raw`, write a u64 to trigger, and read/select
/// the resample counter to re-evaluate device state after guest deactivation.
/// Disconnect with `remove_irq_event` before closing the trigger handle.
pub fn create_irq_event(
    vm_handle: u32,
    vcpu: u32,
    interrupt: u32,
    flags: u32,
) -> Result<VmIrqEvent, ()> {
    let mut event = VmIrqEvent {
        vcpu,
        interrupt,
        flags,
        ..Default::default()
    };
    // SAFETY: event is an exclusive, initialized native input/output record.
    unsafe {
        vm_control(
            vm_handle,
            scarlet_abi::hypervisor::VM_CREATE_IRQ_EVENT,
            &mut event as *mut _ as usize,
        )
    }?;
    Ok(event)
}

/// Disconnect the source; ownership of both counter handles stays with the caller.
pub fn remove_irq_event(vm_handle: u32, event: &VmIrqEvent) -> Result<(), ()> {
    // SAFETY: this command only reads the fixed native record.
    unsafe {
        vm_control(
            vm_handle,
            scarlet_abi::hypervisor::VM_REMOVE_IRQ_EVENT,
            event as *const _ as usize,
        )
    }?;
    Ok(())
}

pub fn vcpu_run(vcpu_handle: u32, exit: &mut VcpuExit) -> Result<(), ()> {
    // SAFETY: exit is an exclusively borrowed VcpuExit record for this synchronous execution call.
    let ret = unsafe {
        syscall2(
            Syscall::ShvVcpuRun,
            vcpu_handle as usize,
            exit as *mut VcpuExit as usize,
        )
    };
    if ret == usize::MAX { Err(()) } else { Ok(()) }
}

pub mod vm_ctl {
    pub const SET_MEMORY_REGION: u32 = 0x01;
    pub const GET_VCPU_COUNT: u32 = 0x02;
    pub use scarlet_abi::hypervisor::VM_SET_FAST_PATH as SET_FAST_PATH;
}

pub mod fast_path {
    pub use scarlet_abi::hypervisor::{FAST_PATH_FIRMWARE as FIRMWARE, FAST_PATH_TIMER as TIMER};
}

pub mod vcpu_ctl {
    pub const RUN: u32 = 0x01;
    pub const GET_ONE_REG: u32 = 0x02;
    pub const SET_ONE_REG: u32 = 0x03;
    pub const INJECT_INTERRUPT: u32 = 0x04;
    pub const CLEAR_INTERRUPT: u32 = 0x05;
}

pub mod irq_type {
    pub const SOFTWARE: usize = 0;
    pub const TIMER: usize = 1;
    pub const EXTERNAL: usize = 2;
}

#[repr(C)]
pub struct VmMemoryRegion {
    pub slot_id: u32,
    pub flags: u32,
    pub guest_phys_addr: u64,
    pub memory_size: u64,
    pub userspace_addr: u64,
}

#[repr(C)]
pub struct VcpuOneReg {
    pub index: u32,
    pub _padding: u32,
    pub value: u64,
}

/// Invoke a raw VM control operation.
///
/// # Arguments
///
/// * `vm_handle` - Live VM capability.
/// * `command` - Operation from the VM control ABI.
/// * `arg` - Untyped scalar or pointer required by that operation.
///
/// # Returns
///
/// The kernel result, or `Err(())` on rejection.
///
/// # Safety
///
/// The caller must satisfy the command's record layout, pointer validity and
/// ownership rules. Guest-memory backing must remain valid and exclusively
/// coordinated with guest accesses for the entire installed region lifetime.
pub unsafe fn vm_control(vm_handle: u32, command: u32, arg: usize) -> Result<i32, ()> {
    // SAFETY: The caller supplies this raw control's pointer, ABI and resource-lifetime safety contract.
    let ret = unsafe {
        syscall3(
            Syscall::HandleControl,
            vm_handle as usize,
            command as usize,
            arg,
        )
    };
    if ret == usize::MAX {
        Err(())
    } else {
        Ok(ret as i32)
    }
}

/// Invoke a raw vCPU control operation.
///
/// # Arguments
///
/// * `vcpu_handle` - Live vCPU capability.
/// * `command` - Operation from the vCPU control ABI.
/// * `arg` - Untyped scalar or pointer required by that operation.
///
/// # Returns
///
/// The kernel result, or `Err(())` on rejection.
///
/// # Safety
///
/// All command records and nested pointers must have the required layout,
/// access permissions and lifetime. Output records require exclusive access.
pub unsafe fn vcpu_control(vcpu_handle: u32, command: u32, arg: usize) -> Result<i32, ()> {
    // SAFETY: The caller supplies this raw control's pointer, ABI and resource-lifetime safety contract.
    let ret = unsafe {
        syscall3(
            Syscall::HandleControl,
            vcpu_handle as usize,
            command as usize,
            arg,
        )
    };
    if ret == usize::MAX {
        Err(())
    } else {
        Ok(ret as i32)
    }
}

pub struct Vm {
    handle: u32,
}

impl Vm {
    pub fn create() -> Result<Self, ()> {
        let handle = vm_create()?;
        Ok(Self { handle })
    }

    pub fn create_vcpu(&self, vcpu_id: u32) -> Result<Vcpu, ()> {
        let handle = vcpu_create(self.handle, vcpu_id)?;
        Ok(Vcpu {
            handle,
            vm_handle: self.handle,
        })
    }

    /// Install host memory as guest-accessible backing.
    ///
    /// # Arguments
    ///
    /// * `slot_id` - Guest region slot to configure.
    /// * `guest_phys_addr` - Guest physical base address.
    /// * `size` - Region size in bytes.
    /// * `host_addr` - Address of the host backing allocation.
    ///
    /// # Returns
    ///
    /// `Ok(())` when the region is installed, or `Err(())` on rejection.
    ///
    /// # Safety
    ///
    /// The caller must own the host range and keep it mapped for every guest
    /// access, including accesses through other VM/vCPU handles. Guest writes
    /// must not alias live Rust references or race unsynchronized host accesses.
    pub unsafe fn add_memory_region(
        &self,
        slot_id: u32,
        guest_phys_addr: u64,
        size: u64,
        host_addr: u64,
    ) -> Result<(), ()> {
        let region = VmMemoryRegion {
            slot_id,
            flags: 0,
            guest_phys_addr,
            memory_size: size,
            userspace_addr: host_addr,
        };
        // SAFETY: region is a live ABI record; the caller guarantees backing lifetime and guest/host access coordination.
        unsafe {
            vm_control(
                self.handle,
                vm_ctl::SET_MEMORY_REGION,
                &region as *const VmMemoryRegion as usize,
            )
        }?;
        Ok(())
    }

    pub fn handle(&self) -> u32 {
        self.handle
    }

    pub fn set_fast_path(&self, flags: u32) -> Result<(), ()> {
        // SAFETY: This fixed VM control takes only a scalar feature mask validated by the kernel.
        unsafe { vm_control(self.handle, vm_ctl::SET_FAST_PATH, flags as usize) }?;
        Ok(())
    }

    /// Have the kernel emulate a GICv3 at these addresses. AArch64 only.
    pub fn create_interrupt_controller(
        &self,
        controller: &VmInterruptController,
    ) -> Result<(), ()> {
        // SAFETY: the kernel only reads the record, which has the layout of its ABI.
        unsafe {
            vm_control(
                self.handle,
                scarlet_abi::hypervisor::VM_CREATE_INTERRUPT_CONTROLLER,
                controller as *const _ as usize,
            )
        }?;
        Ok(())
    }

    /// Set the level of an interrupt. See [`VmIrqLine`].
    pub fn set_irq_line(&self, vcpu: u32, interrupt: u32, level: bool) -> Result<(), ()> {
        let line = VmIrqLine {
            vcpu,
            interrupt,
            level: level.into(),
            reserved: 0,
        };
        // SAFETY: as above.
        unsafe {
            vm_control(
                self.handle,
                scarlet_abi::hypervisor::VM_SET_IRQ_LINE,
                &line as *const _ as usize,
            )
        }?;
        Ok(())
    }

    /// The frequency of the guest's timer in Hz.
    pub fn timer_frequency(&self) -> Result<u32, ()> {
        // SAFETY: this command takes no argument.
        unsafe {
            vm_control(
                self.handle,
                scarlet_abi::hypervisor::VM_GET_TIMER_FREQUENCY,
                0,
            )
        }
        .map(|frequency| frequency as u32)
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        // Handle will be closed by kernel when all references are dropped
    }
}

pub struct Vcpu {
    handle: u32,
    vm_handle: u32,
}

// Vcpu is safe to send between threads and share because:
// - Internal state is just u32 handles
// - Kernel provides thread-safe access to vCPU operations
// - All methods use &self (immutable borrows)
unsafe impl Send for Vcpu {}
unsafe impl Sync for Vcpu {}

impl Clone for Vcpu {
    fn clone(&self) -> Self {
        Self {
            handle: self.handle,
            vm_handle: self.vm_handle,
        }
    }
}

impl Vcpu {
    pub fn run(&self) -> Result<VcpuExit, ()> {
        let mut exit = VcpuExit::default();
        vcpu_run(self.handle, &mut exit)?;
        Ok(exit)
    }

    pub fn get_reg(&self, index: u32) -> Result<u64, ()> {
        let mut one_reg = VcpuOneReg {
            index,
            _padding: 0,
            value: 0,
        };
        // SAFETY: one_reg is an exclusive, initialized output record with the vCPU register ABI layout.
        unsafe {
            vcpu_control(
                self.handle,
                vcpu_ctl::GET_ONE_REG,
                &mut one_reg as *mut VcpuOneReg as usize,
            )
        }?;
        Ok(one_reg.value)
    }

    pub fn set_reg(&self, index: u32, value: u64) -> Result<(), ()> {
        let one_reg = VcpuOneReg {
            index,
            _padding: 0,
            value,
        };
        // SAFETY: one_reg is an initialized input record borrowed for the synchronous vCPU register update.
        unsafe {
            vcpu_control(
                self.handle,
                vcpu_ctl::SET_ONE_REG,
                &one_reg as *const VcpuOneReg as usize,
            )
        }?;
        Ok(())
    }

    pub fn handle(&self) -> u32 {
        self.handle
    }

    pub fn vm_handle(&self) -> u32 {
        self.vm_handle
    }

    pub fn inject_interrupt(&self, irq_type: usize) -> Result<(), ()> {
        // SAFETY: This fixed vCPU interrupt control takes a scalar interrupt kind and no pointer.
        unsafe { vcpu_control(self.handle, vcpu_ctl::INJECT_INTERRUPT, irq_type) }?;
        Ok(())
    }

    pub fn clear_interrupt(&self, irq_type: usize) -> Result<(), ()> {
        // SAFETY: This fixed vCPU interrupt control takes a scalar interrupt kind and no pointer.
        unsafe { vcpu_control(self.handle, vcpu_ctl::CLEAR_INTERRUPT, irq_type) }?;
        Ok(())
    }
}

impl Drop for Vcpu {
    fn drop(&mut self) {
        // Handle will be closed by kernel
    }
}
