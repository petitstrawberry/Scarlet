//! VM object management for the hypervisor subsystem.
//!
//! Each VM object owns its guest memory slots and resolves guest physical
//! addresses through an **owner address space** — a `VirtualMemoryManager`
//! captured at creation time from the task that created the VM. This ensures
//! that guest memory resolution is self-contained within the VM object and
//! does not depend on whichever task happens to be running a vCPU at any
//! given moment (Option C design).

extern crate alloc;

use crate::sync::IrqSpinLock;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use super::memory::MemorySlotFlags;
use super::vcpu::VcpuObject;
use crate::object::capability::ControlOps;
use crate::vm::manager::VirtualMemoryManager;
use crate::vm::observer::HostMappingObserver;

pub type VmId = u32;

pub mod vm_ctl {
    pub const SET_MEMORY_REGION: u32 = 0x01;
    pub const GET_VCPU_COUNT: u32 = 0x02;
    pub const SET_FAST_PATH: u32 = 0x03;
}

/// Read a control record that the caller of a native operation points to.
///
/// # Safety
///
/// Every value of the bytes of `T` must be a `T`.
pub(crate) unsafe fn read_record<T: Copy>(arg: usize) -> Result<T, &'static str> {
    let task = crate::task::mytask().ok_or("No current task")?;
    let mut record = core::mem::MaybeUninit::<T>::zeroed();
    // SAFETY: the zeroed record is initialized and borrowed only here.
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(record.as_mut_ptr().cast::<u8>(), size_of::<T>())
    };
    crate::library::std::usercopy::copy_from_user(&task, arg, bytes)
        .map_err(|_| "Invalid control record")?;
    // SAFETY: the caller guarantees that any bytes will do.
    Ok(unsafe { record.assume_init() })
}

/// Scarlet-native memory region descriptor passed to `vm_ctl::SET_MEMORY_REGION`.
///
/// Note: `host_phys_addr` is a misnomer inherited from the original API — it
/// actually holds a **userspace virtual address** in the owner task's address
/// space. The kernel translates it via the VM's owner `VirtualMemoryManager`.
#[repr(C)]
pub struct ScarletVmMemoryRegion {
    pub slot_id: u32,
    pub flags: u32,
    pub guest_phys_addr: u64,
    pub memory_size: u64,
    /// Userspace virtual address in the owner task's address space.
    /// Renamed from `host_phys_addr` — the field is a VA, not a PA.
    pub host_phys_addr: u64,
}

/// Trait for architecture-specific VM operations.
///
/// Implementors store an owner `VirtualMemoryManager` captured at creation
/// time and use it to resolve guest memory mappings independently of the
/// currently-running task.
pub trait VmObject: ControlOps + Send + Sync {
    fn irq_events(&self) -> &Arc<super::irq::InterruptEvents>;

    /// Returns the VM's unique identifier.
    fn id(&self) -> VmId;

    /// Creates a vCPU with the given ID attached to this VM.
    fn create_vcpu(
        self: &Arc<Self>,
        vcpu_id: super::vcpu::VcpuId,
    ) -> Result<Arc<dyn VcpuObject>, &'static str>;

    /// Registers or modifies a memory slot in the guest physical address space.
    ///
    /// `host_userspace_addr` is a virtual address in the VM's owner address
    /// space that backs the guest physical region `[guest_phys_addr,
    /// guest_phys_addr + memory_size)`.
    fn set_memory_region(
        &self,
        slot_id: u32,
        guest_phys_addr: u64,
        memory_size: u64,
        host_userspace_addr: u64,
        flags: MemorySlotFlags,
    ) -> Result<(), &'static str>;

    /// Returns a reference to the owner address space captured at VM creation.
    ///
    /// This is used by the trap handler to translate guest physical addresses
    /// through the correct address space, regardless of which task is running.
    fn owner_mm(&self) -> &VirtualMemoryManager;
}

/// Global VM manager that finds the VMs in the system by ID.
///
/// It does not keep them: a VM lives as long as a handle to it or to one of
/// its vCPUs.
pub struct VirtualMachineManager {
    vms: IrqSpinLock<Vec<(VmId, Weak<crate::arch::hv::Vm>)>>,
    next_id: AtomicU32,
}

impl VirtualMachineManager {
    /// Creates a new, empty `VirtualMachineManager`.
    pub const fn new() -> Self {
        Self {
            vms: IrqSpinLock::new(Vec::new()),
            next_id: AtomicU32::new(1),
        }
    }

    /// Creates a new VM bound to the given owner address space.
    ///
    /// The `owner_mm` is a clone of the creating task's `VirtualMemoryManager`.
    /// Because `VirtualMemoryManager` is `Arc`-backed, the clone is cheap and
    /// shares the same address space as the creator.
    pub fn create_vm(
        &self,
        owner_mm: VirtualMemoryManager,
    ) -> Result<Arc<crate::arch::hv::Vm>, &'static str> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let vm = crate::arch::hv::create_vm(id, owner_mm)?;
        // Before the VM can map any page of its owner.
        let observer: Arc<dyn HostMappingObserver> = vm.clone();
        vm.owner_mm().observe(&observer);
        let mut vms = self.vms.lock();
        vms.retain(|(_, vm)| vm.strong_count() != 0);
        vms.push((id, Arc::downgrade(&vm)));
        drop(vms);
        Ok(vm)
    }

    /// Looks up a VM by its ID.
    pub fn get_vm_by_id(&self, id: VmId) -> Option<Arc<crate::arch::hv::Vm>> {
        let vms = self.vms.lock();
        let (_, vm) = vms.iter().find(|(vm_id, _)| *vm_id == id)?;
        vm.upgrade()
    }
}

/// Singleton global VM manager instance.
pub static GLOBAL_VM_MANAGER: VirtualMachineManager = VirtualMachineManager::new();
