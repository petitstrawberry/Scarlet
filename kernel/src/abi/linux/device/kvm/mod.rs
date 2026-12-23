//! Linux KVM ioctl compatibility layer
//!
//! Maps Linux KVM ioctl commands onto Scarlet's ABI-agnostic hypervisor
//! subsystem. All KVM-specific constants, struct layouts, and ioctl
//! dispatch logic live here — the hypervisor module itself knows nothing
//! about KVM.

extern crate alloc;

use crate::sync::{IrqRwSpinLock, IrqSpinLock, Once};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;

use crate::abi::linux::generic::{LinuxAbi, errno};
use crate::device::manager::DeviceManager;
use crate::device::{Device, DeviceType};
use crate::fs::{FileMetadata, FilePermission, FileType};
use crate::hypervisor::irq::{IrqRoute, VmInterruptTarget};
use crate::hypervisor::memory::MemorySlotFlags;
use crate::hypervisor::types::{FirmwareCall, InterruptType, MmioExtend};
use crate::hypervisor::vm::VmObject;
use crate::hypervisor::{VcpuObject, VmRef};
use crate::ipc::counter::CounterObject;
use crate::object::KernelObject;
use crate::object::capability::file::{FileObject, SeekFrom};
use crate::object::capability::selectable::{ReadyInterest, SelectWaitOutcome, Selectable};
use crate::object::capability::stream::{StreamError, StreamOps};
use crate::object::capability::{ControlOps, MemoryMappingOps};
use crate::task::mytask;

// ---------------------------------------------------------------------------
// Arch-specific register module (re-export pattern)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "riscv64")]
pub mod riscv64;
#[cfg(target_arch = "riscv64")]
pub use riscv64 as arch;

#[cfg(target_arch = "aarch64")]
pub mod aarch64;
#[cfg(target_arch = "aarch64")]
pub use aarch64 as arch;

#[cfg(target_arch = "aarch64")]
pub use aarch64::KvmRegs;
#[cfg(target_arch = "riscv64")]
pub use riscv64::KvmRegs;

// ---------------------------------------------------------------------------
// Linux KVM ioctl numbers (include/uapi/linux/kvm.h)
// ---------------------------------------------------------------------------

const KVMIO: u32 = 0xAE;

/// The error number an ioctl fails with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Errno(pub usize);

pub(super) const EINVAL: Errno = Errno(errno::EINVAL);
pub(super) const EFAULT: Errno = Errno(errno::EFAULT);

impl From<()> for Errno {
    fn from(_: ()) -> Self {
        EINVAL
    }
}

/// `None` if the ioctl is unknown.
pub type IoctlResult = Result<Option<usize>, Errno>;

/// Records that userspace passes to an ioctl.
///
/// # Safety
///
/// Every bit pattern is a valid value, and there is no padding.
pub(super) unsafe trait UserRecord: Copy {}

// SAFETY: integers and C records of integers without gaps.
unsafe impl UserRecord for u32 {}
unsafe impl UserRecord for u64 {}
unsafe impl UserRecord for KvmUserspaceMemoryRegion {}
unsafe impl UserRecord for KvmCreateDevice {}
unsafe impl UserRecord for KvmIoEventFd {}
unsafe impl UserRecord for KvmIrqFd {}
unsafe impl UserRecord for KvmDeviceAttr {}
unsafe impl UserRecord for KvmIrqLevel {}
unsafe impl UserRecord for KvmRegs {}
unsafe impl UserRecord for arch::KvmOneReg {}

pub(super) fn read_user_bytes(address: usize, bytes: &mut [u8]) -> Result<(), Errno> {
    let task = mytask().ok_or(EINVAL)?;
    crate::library::std::usercopy::copy_from_user(&task, address, bytes).map_err(|_| EFAULT)
}

pub(super) fn write_user_bytes(address: usize, bytes: &[u8]) -> Result<(), Errno> {
    let task = mytask().ok_or(EINVAL)?;
    crate::library::std::usercopy::copy_to_user(&task, address, bytes).map_err(|_| EFAULT)
}

pub(super) fn read_user<T: UserRecord>(address: usize) -> Result<T, Errno> {
    let mut value = core::mem::MaybeUninit::<T>::zeroed();
    // SAFETY: the bytes are initialized and belong to `value` alone.
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(value.as_mut_ptr().cast(), core::mem::size_of::<T>())
    };
    read_user_bytes(address, bytes)?;
    // SAFETY: any content is valid for a UserRecord.
    Ok(unsafe { value.assume_init() })
}

pub(super) fn write_user<T: UserRecord>(address: usize, value: &T) -> Result<(), Errno> {
    // SAFETY: a UserRecord has no padding, so all its bytes are initialized.
    let bytes = unsafe {
        core::slice::from_raw_parts((value as *const T).cast(), core::mem::size_of::<T>())
    };
    write_user_bytes(address, bytes)
}

const fn io_none(ty: u32, nr: u32) -> u32 {
    (ty << 8) | nr
}

const fn io_write(ty: u32, nr: u32, size: u32) -> u32 {
    (1 << 30) | (size << 16) | (ty << 8) | nr
}

const fn io_read(ty: u32, nr: u32, size: u32) -> u32 {
    (2 << 30) | (size << 16) | (ty << 8) | nr
}

const fn io_read_write(ty: u32, nr: u32, size: u32) -> u32 {
    (3 << 30) | (size << 16) | (ty << 8) | nr
}

// _IO(KVMIO, nr)
pub const KVM_GET_API_VERSION: u32 = io_none(KVMIO, 0x00);
pub const KVM_CREATE_VM: u32 = io_none(KVMIO, 0x01);
pub const KVM_CHECK_EXTENSION: u32 = io_none(KVMIO, 0x03);
pub const KVM_GET_VCPU_MMAP_SIZE: u32 = io_none(KVMIO, 0x04);
pub const KVM_CREATE_VCPU: u32 = io_none(KVMIO, 0x41);
pub const KVM_RUN: u32 = io_none(KVMIO, 0x80);
const KVM_GET_REG_LIST: u32 = io_read_write(KVMIO, 0xb0, 8);
pub const KVM_CREATE_IRQCHIP: u32 = io_none(KVMIO, 0x60);
const KVM_CREATE_DEVICE: u32 =
    io_read_write(KVMIO, 0xe0, core::mem::size_of::<KvmCreateDevice>() as u32);

// _IOW(KVMIO, 0x86, struct kvm_interrupt)
pub const KVM_INTERRUPT: u32 = io_write(KVMIO, 0x86, 4);

const KVM_INTERRUPT_SET: u32 = u32::MAX;
const KVM_INTERRUPT_UNSET: u32 = u32::MAX - 1;

// _IOW(KVMIO, nr, struct)
pub const KVM_SET_USER_MEMORY_REGION: u32 = io_write(KVMIO, 0x46, 32);
pub const KVM_IRQ_LINE: u32 = io_write(KVMIO, 0x61, 8);
const KVM_IRQFD: u32 = io_write(KVMIO, 0x76, core::mem::size_of::<KvmIrqFd>() as u32);
const KVM_IOEVENTFD: u32 = io_write(KVMIO, 0x79, core::mem::size_of::<KvmIoEventFd>() as u32);
const KVM_REGISTER_COALESCED_MMIO: u32 = io_write(
    KVMIO,
    0x67,
    core::mem::size_of::<KvmCoalescedMmioZone>() as u32,
);
const KVM_UNREGISTER_COALESCED_MMIO: u32 = io_write(
    KVMIO,
    0x68,
    core::mem::size_of::<KvmCoalescedMmioZone>() as u32,
);
pub const KVM_SET_MP_STATE: u32 = io_write(KVMIO, 0x99, 4);
pub const KVM_SET_REGS: u32 = io_write(KVMIO, 0x82, 256);
pub const KVM_SET_ONE_REG: u32 = io_write(KVMIO, 0xAC, 16);
const KVM_SET_DEVICE_ATTR: u32 =
    io_write(KVMIO, 0xe1, core::mem::size_of::<KvmDeviceAttr>() as u32);
const KVM_GET_DEVICE_ATTR: u32 =
    io_write(KVMIO, 0xe2, core::mem::size_of::<KvmDeviceAttr>() as u32);
const KVM_HAS_DEVICE_ATTR: u32 =
    io_write(KVMIO, 0xe3, core::mem::size_of::<KvmDeviceAttr>() as u32);

// _IOR(KVMIO, nr, struct)
pub const KVM_GET_MP_STATE: u32 = io_read(KVMIO, 0x98, 4);
pub const KVM_GET_REGS: u32 = io_read(KVMIO, 0x81, 256);

// _IOW(KVMIO, nr, struct) — both GET/SET_ONE_REG use _IOW in Linux
pub const KVM_GET_ONE_REG: u32 = io_write(KVMIO, 0xAB, 16);

pub const KVM_MP_STATE_RUNNABLE: u32 = 0;
pub const KVM_MP_STATE_STOPPED: u32 = 5;

const KVM_API_VERSION: usize = 12;

// ---------------------------------------------------------------------------
// KVM exit reasons (include/uapi/linux/kvm.h)
// ---------------------------------------------------------------------------

#[allow(dead_code)]
pub const KVM_EXIT_UNKNOWN: u32 = 0;
#[allow(dead_code)]
pub const KVM_EXIT_DEBUG: u32 = 4;
#[allow(dead_code)]
pub const KVM_EXIT_HLT: u32 = 5;
pub const KVM_EXIT_MMIO: u32 = 6;
pub const KVM_EXIT_SHUTDOWN: u32 = 8;
pub const KVM_EXIT_FAIL_ENTRY: u32 = 9;
pub const KVM_EXIT_INTR: u32 = 10;
pub const KVM_EXIT_INTERNAL_ERROR: u32 = 17;
pub const KVM_EXIT_SYSTEM_EVENT: u32 = 24;
#[allow(dead_code)]
pub const KVM_EXIT_RISCV_SBI: u32 = 35;

pub const KVM_MEM_READONLY: u32 = 1 << 1;

// ---------------------------------------------------------------------------
// Linux KVM userspace struct layouts (C-compatible repr)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmUserspaceMemoryRegion {
    pub slot: u32,
    pub flags: u32,
    pub guest_phys_addr: u64,
    pub memory_size: u64,
    pub userspace_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmCreateDevice {
    pub type_: u32,
    pub fd: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KvmCoalescedMmioZone {
    addr: u64,
    size: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KvmIoEventFd {
    datamatch: u64,
    addr: u64,
    len: u32,
    fd: i32,
    flags: u32,
    pad: [u8; 36],
}

struct KvmIoEvent {
    vm_key: usize,
    addr: u64,
    len: u32,
    datamatch: u64,
    flags: u32,
    counter: Arc<dyn CounterObject>,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KvmIrqFd {
    fd: u32,
    gsi: u32,
    flags: u32,
    resamplefd: u32,
    pad: [u8; 16],
}

fn irqfd_route(gsi: u32) -> Result<IrqRoute, ()> {
    #[cfg(target_arch = "aarch64")]
    let interrupt = gsi.checked_add(32).filter(|irq| *irq < 1020).ok_or(())?;
    #[cfg(target_arch = "riscv64")]
    let interrupt = arch::irqfd_route_to_vcpu_irq(gsi);
    Ok(IrqRoute { vcpu: 0, interrupt })
}

fn configure_irqfd(vm: &VmRef, abi: &LinuxAbi, irqfd: &KvmIrqFd) -> Result<(), ()> {
    const DEASSIGN: u32 = 1;
    const RESAMPLE: u32 = 2;
    if irqfd.flags & !(DEASSIGN | RESAMPLE) != 0 {
        return Err(());
    }
    let route = irqfd_route(irqfd.gsi)?;
    let task = mytask().ok_or(())?;
    let counter = |fd: u32| -> Result<Arc<dyn CounterObject>, ()> {
        let handle = abi.get_handle(fd as usize).ok_or(())?;
        match task.handle_table.get_arc_clone(handle).ok_or(())? {
            KernelObject::Counter(counter) => Ok(counter),
            _ => Err(()),
        }
    };
    let trigger = counter(irqfd.fd)?;
    if irqfd.flags & DEASSIGN != 0 {
        // Linux identifies removal by the trigger eventfd and GSI, not by
        // resamplefd (which may already have been closed).
        vm.irq_events().unbind(route, trigger.as_ref());
        return Ok(());
    }
    let resample = if irqfd.flags & RESAMPLE != 0 {
        if !cfg!(target_arch = "aarch64") {
            return Err(());
        }
        Some(counter(irqfd.resamplefd)?)
    } else {
        None
    };
    vm.irq_events()
        .bind(
            route,
            Arc::new(VmInterruptTarget(Arc::downgrade(vm))),
            trigger,
            resample,
        )
        .map_err(|_| ())
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmDeviceAttr {
    pub flags: u32,
    pub group: u32,
    pub attr: u64,
    pub addr: u64,
}

pub struct KvmCreatedDevice {
    pub(super) vm: VmRef,
    device_type: u32,
    state: arch::DeviceState,
}

impl StreamOps for KvmCreatedDevice {
    fn read(&self, _buffer: &mut [u8]) -> Result<usize, StreamError> {
        Err(StreamError::NotSupported)
    }

    fn write(&self, _buffer: &[u8]) -> Result<usize, StreamError> {
        Err(StreamError::NotSupported)
    }
}

impl ControlOps for KvmCreatedDevice {
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("Use ioctl dispatch, not ControlOps")
    }
}

impl MemoryMappingOps for KvmCreatedDevice {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        Err("KVM device does not support mmap")
    }

    fn supports_mmap(&self) -> bool {
        false
    }
}

impl Selectable for KvmCreatedDevice {
    fn wait_until_ready(
        &self,
        _interest: ReadyInterest,
        _trapframe: &mut crate::arch::Trapframe,
        _timeout_ticks: Option<u64>,
        _min_wait_ticks: u64,
    ) -> SelectWaitOutcome {
        SelectWaitOutcome::Ready
    }
}

impl FileObject for KvmCreatedDevice {
    fn seek(&self, _whence: SeekFrom) -> Result<u64, StreamError> {
        Err(StreamError::NotSupported)
    }

    fn metadata(&self) -> Result<FileMetadata, StreamError> {
        Ok(FileMetadata {
            file_type: FileType::Unknown,
            size: 0,
            permissions: FilePermission::Capabilities {
                read: false,
                write: true,
                execute: false,
            },
            created_time: 0,
            modified_time: 0,
            accessed_time: 0,
            file_id: 0,
            link_count: 1,
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmIrqLevel {
    pub irq: u32,
    pub level: u32,
}

#[repr(C)]
pub struct KvmRun {
    pub request_interrupt_window: u8,
    pub immediate_exit: u8,
    pub _padding1: [u8; 6],
    pub exit_reason: u32,
    pub ready_for_interrupt_injection: u8,
    pub if_flag: u8,
    pub flags: u16,
    pub cr8: u64,
    pub apic_base: u64,
    pub exit_data: KvmRunExitData,
    pub kvm_valid_regs: u64,
    pub kvm_dirty_regs: u64,
    pub sync_regs: [u8; 2048],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union KvmRunExitData {
    pub mmio: KvmRunMmio,
    pub system_event: KvmRunSystemEvent,
    pub fail_entry: KvmRunFailEntry,
    pub riscv_sbi: KvmRunRiscvSbi,
    pub _padding: [u8; 256],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmRunRiscvSbi {
    pub extension_id: u64,
    pub function_id: u64,
    pub args: [u64; 6],
    pub ret: [u64; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmRunMmio {
    pub phys_addr: u64,
    pub data: [u8; 8],
    pub len: u32,
    pub is_write: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmRunSystemEvent {
    pub event_type: u32,
    pub ndata: u32,
    pub data: [u64; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmRunFailEntry {
    pub hardware_entry_failure_reason: u64,
}

// ---------------------------------------------------------------------------
// Per-vCPU shared kvm_run page management
// ---------------------------------------------------------------------------

/// A vCPU's kvm_run page. User mappings hold it too, as they may outlive the
/// vCPU; it must not refer to the vCPU, whose VM holds the address space.
pub struct KvmRunPage {
    vaddr: usize,
    paddr: u64,
}

impl KvmRunPage {
    pub fn paddr(&self) -> u64 {
        self.paddr
    }
}

impl Drop for KvmRunPage {
    fn drop(&mut self) {
        use crate::mem::page::{Page, free_raw_pages};
        // SAFETY: neither the vCPU nor a mapping refers to this page any more,
        // and it was allocated as one raw page.
        unsafe { free_raw_pages(self.vaddr as *mut Page, 1) };
    }
}

impl MemoryMappingOps for KvmRunPage {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        Err("kvm_run is mapped through its vCPU")
    }
}

struct KvmRunPageEntry {
    vcpu_key: usize,
    vm_key: usize,
    page: Arc<KvmRunPage>,
    /// What userspace still has to complete.
    pending: IrqSpinLock<Option<PendingExit>>,
}

/// An exit whose result the guest gets with the next `KVM_RUN`.
#[derive(Clone, Copy)]
enum PendingExit {
    /// The register that an MMIO read loads.
    MmioRead {
        reg: usize,
        extend: MmioExtend,
    },
    FirmwareCall,
}

static KVM_RUN_PAGES: Once<IrqRwSpinLock<Vec<KvmRunPageEntry>>> = Once::new();
static KVM_IOEVENTS: Once<IrqRwSpinLock<Vec<KvmIoEvent>>> = Once::new();

pub(super) fn vcpu_key(vcpu: &dyn VcpuObject) -> usize {
    vcpu as *const dyn VcpuObject as *const () as usize
}

fn vm_key(vm: &VmRef) -> usize {
    Arc::as_ptr(vm) as *const () as usize
}

fn get_run_pages() -> &'static IrqRwSpinLock<Vec<KvmRunPageEntry>> {
    KVM_RUN_PAGES.call_once(|| IrqRwSpinLock::new(Vec::new()))
}

fn get_ioevents() -> &'static IrqRwSpinLock<Vec<KvmIoEvent>> {
    KVM_IOEVENTS.call_once(|| IrqRwSpinLock::new(Vec::new()))
}

/// Allocate a shared kvm_run page for the given vCPU and register it.
pub fn register_vcpu_run_page(vcpu: &dyn VcpuObject, vm: &VmRef) -> Result<(), ()> {
    use crate::mem::page::allocate_raw_pages;
    use crate::vm::addr::virt_to_phys;

    let page = allocate_raw_pages(1);
    if page.is_null() {
        return Err(());
    }
    let vaddr = page as usize;
    let paddr = virt_to_phys(vaddr);

    get_run_pages().write().push(KvmRunPageEntry {
        vcpu_key: vcpu_key(vcpu),
        vm_key: vm_key(vm),
        page: Arc::new(KvmRunPage { vaddr, paddr }),
        pending: IrqSpinLock::new(None),
    });
    Ok(())
}

fn set_pending_exit(vcpu: &dyn VcpuObject, exit: PendingExit) -> Result<(), Errno> {
    let key = vcpu_key(vcpu);
    let pages = get_run_pages().read();
    let entry = pages.iter().find(|entry| entry.vcpu_key == key).ok_or(())?;
    *entry.pending.lock() = Some(exit);
    Ok(())
}

fn take_pending_exit(vcpu: &dyn VcpuObject) -> Option<PendingExit> {
    let key = vcpu_key(vcpu);
    let pages = get_run_pages().read();
    let entry = pages.iter().find(|entry| entry.vcpu_key == key)?;
    entry.pending.lock().take()
}

/// Give the guest what userspace has put into the run page.
fn complete_exit(vcpu: &dyn VcpuObject, exit: PendingExit, run: &KvmRun) {
    match exit {
        PendingExit::MmioRead { reg, extend } => {
            // SAFETY: all fields of the union are integers.
            let mmio = unsafe { &run.exit_data.mmio };
            if run.exit_reason == KVM_EXIT_MMIO
                && let Some((size, value)) = decode_mmio_read_data(mmio)
                && arch::is_general_register(reg)
            {
                let _ = vcpu.set_reg(reg, extend.apply(value, size));
            }
        }
        PendingExit::FirmwareCall => arch::complete_firmware_call(vcpu, run),
    }
}

fn get_vcpu_vm_key(vcpu: &dyn VcpuObject) -> Option<usize> {
    let key = vcpu_key(vcpu);
    let pages = get_run_pages().read();
    for entry in pages.iter() {
        if entry.vcpu_key == key {
            return Some(entry.vm_key);
        }
    }
    None
}

/// Look up a vCPU's shared kvm_run page.
/// Returns `None` if the vCPU was not created through the KVM compat layer
/// (e.g., U-SHV vcpus created via sys_shv_vcpu_create).
pub fn get_vcpu_run_page(vcpu: &dyn VcpuObject) -> Option<Arc<KvmRunPage>> {
    let key = vcpu_key(vcpu);
    let pages = get_run_pages().read();
    for entry in pages.iter() {
        if entry.vcpu_key == key {
            return Some(entry.page.clone());
        }
    }
    None
}

fn decode_mmio_read_data(mmio: &KvmRunMmio) -> Option<(u8, u64)> {
    if mmio.is_write != 0 {
        return None;
    }

    let len = mmio.len as usize;
    let value = match len {
        1 => mmio.data[0] as u64,
        2 => u16::from_le_bytes([mmio.data[0], mmio.data[1]]) as u64,
        4 => u32::from_le_bytes([mmio.data[0], mmio.data[1], mmio.data[2], mmio.data[3]]) as u64,
        8 => u64::from_le_bytes([
            mmio.data[0],
            mmio.data[1],
            mmio.data[2],
            mmio.data[3],
            mmio.data[4],
            mmio.data[5],
            mmio.data[6],
            mmio.data[7],
        ]),
        _ => return None,
    };
    Some((len as u8, value))
}

/// Read the userspace-owned flag without taking a Rust reference to shared data.
fn run_immediate_exit(vcpu: &dyn VcpuObject, arg: usize) -> Result<bool, ()> {
    if arg != 0 {
        let task = mytask().ok_or(())?;
        let flag = arg
            .checked_add(core::mem::offset_of!(KvmRun, immediate_exit))
            .ok_or(())?;
        let address = task.vm_manager.translate_to_kva(flag).ok_or(())?;
        // SAFETY: translation validates this single byte in the caller's image.
        return Ok(unsafe { core::ptr::read_volatile(address as *const u8) } != 0);
    }
    let pages = get_run_pages().read();
    let Some(entry) = pages.iter().find(|entry| entry.vcpu_key == vcpu_key(vcpu)) else {
        return Err(());
    };
    refresh_run_page_from_poc(entry.page.vaddr);
    let flag = entry.page.vaddr + core::mem::offset_of!(KvmRun, immediate_exit);
    // SAFETY: the registry read guard keeps the mapped run page alive.
    Ok(unsafe { core::ptr::read_volatile(flag as *const u8) } != 0)
}

fn mmio_data_mask(size: u8) -> u64 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        _ => u64::MAX,
    }
}

fn signal_counter(counter: &dyn CounterObject) -> Result<(), ()> {
    let value = 1u64.to_ne_bytes();
    counter.write(&value).map(|_| ()).map_err(|_| ())
}

const KVM_IOEVENTFD_FLAG_DATAMATCH: u32 = 1 << 0;
const KVM_IOEVENTFD_FLAG_PIO: u32 = 1 << 1;
const KVM_IOEVENTFD_FLAG_DEASSIGN: u32 = 1 << 2;

fn handle_ioeventfd_mmio(
    vcpu: &dyn VcpuObject,
    addr: u64,
    size: u8,
    data: u64,
) -> Result<bool, ()> {
    let Some(vm_key) = get_vcpu_vm_key(vcpu) else {
        return Ok(false);
    };

    let matches = |event: &&KvmIoEvent| {
        let mask = mmio_data_mask(size);
        event.vm_key == vm_key
            && event.addr == addr
            // No guest has an I/O port to write to, but kvmtool also registers
            // the notifications of its virtio devices there.
            && event.flags & KVM_IOEVENTFD_FLAG_PIO == 0
            && (event.len == 0 || event.len == size as u32)
            && (event.flags & KVM_IOEVENTFD_FLAG_DATAMATCH == 0
                || (event.datamatch & mask) == (data & mask))
    };
    let events = get_ioevents().read();
    let counter = events
        .iter()
        .find(matches)
        .map(|event| event.counter.clone());
    // Observers run inside the notification and may drop a VM, which takes
    // the registry lock.
    drop(events);
    if let Some(counter) = counter {
        signal_counter(counter.as_ref())?;
        return Ok(true);
    }

    Ok(false)
}

/// Write VmExit information into a vCPU's shared kvm_run page.
/// Does nothing if the vCPU has no registered run page (backward compat
/// with the old pointer-based KVM_RUN path).
pub fn write_vcpu_run_exit(vcpu: &dyn VcpuObject, exit: &crate::hypervisor::VmExit) -> bool {
    let key = vcpu_key(vcpu);
    let pages = get_run_pages().read();
    for entry in pages.iter() {
        if entry.vcpu_key == key {
            // SAFETY: vaddr points to a page-aligned, zero-initialized allocation
            // that is exclusively owned by this kvm_run page management code.
            let kvm_run = unsafe { &mut *(entry.page.vaddr as *mut KvmRun) };
            kvm_run.exit_data = KvmRunExitData {
                _padding: [0u8; 256],
            };
            write_vm_exit(kvm_run, exit, vcpu);
            clean_run_page_to_poc(entry.page.vaddr);
            return true;
        }
    }
    false
}

/// Forget what is registered for a VM. Called when the VM is dropped, as a
/// later VM may get the same address and with it the same key.
pub fn free_vm_state(vm: &crate::arch::hv::Vm) {
    let key = vm as *const crate::arch::hv::Vm as *const () as usize;
    get_ioevents().write().retain(|event| event.vm_key != key);
}

/// Give up a vCPU's shared kvm_run page. Called when the vCPU kernel object
/// is dropped.
pub fn free_vcpu_run_page(vcpu: &dyn VcpuObject) {
    arch::free_vcpu_state(vcpu);
    let key = vcpu_key(vcpu);
    get_run_pages()
        .write()
        .retain(|entry| entry.vcpu_key != key);
}

// ---------------------------------------------------------------------------
// System-level (/dev/kvm) ioctl dispatcher
// ---------------------------------------------------------------------------

pub fn handle_system_ioctl(request: u32, arg: usize, abi: &mut LinuxAbi) -> IoctlResult {
    match request {
        KVM_GET_API_VERSION => Ok(Some(KVM_API_VERSION)),

        KVM_CREATE_VM => {
            arch::validate_vm_type(arg)?;
            let task = mytask().ok_or(())?;
            let owner_mm = task.vm_manager.clone();
            let vm = crate::hypervisor::vm::GLOBAL_VM_MANAGER
                .create_vm(owner_mm)
                .map_err(|_| Errno(errno::ENOMEM))?;
            let kernel_obj = KernelObject::HypervisorVm(vm);
            let handle = task.handle_table.insert(kernel_obj).map_err(|_| ())?;
            let fd = abi.allocate_fd(handle).map_err(|_| Errno(errno::EMFILE))?;
            Ok(Some(fd))
        }

        KVM_CHECK_EXTENSION => {
            const KVM_CAP_USER_MEMORY: usize = 3;
            const KVM_CAP_NR_VCPUS: usize = 9;
            const KVM_CAP_MP_STATE: usize = 14;
            const KVM_CAP_SYNC_MMU: usize = 16;
            const KVM_CAP_DESTROY_MEMORY_REGION_WORKS: usize = 21;
            const KVM_CAP_JOIN_MEMORY_REGIONS_WORKS: usize = 30;
            const KVM_CAP_IRQFD: usize = 32;
            const KVM_CAP_IOEVENTFD: usize = 36;
            const KVM_CAP_INTERNAL_ERROR_DATA: usize = 40;
            const KVM_CAP_MAX_VCPUS: usize = 66;
            const KVM_CAP_ONE_REG: usize = 70;
            const KVM_CAP_READONLY_MEM: usize = 81;
            const KVM_CAP_IRQFD_RESAMPLE: usize = 82;
            const KVM_CAP_IOEVENTFD_NO_LENGTH: usize = 100;
            const KVM_CAP_CHECK_EXTENSION_VM: usize = 105;
            const KVM_CAP_IOEVENTFD_ANY_LENGTH: usize = 122;
            const KVM_CAP_MAX_VCPU_ID: usize = 128;
            const KVM_CAP_IMMEDIATE_EXIT: usize = 136;
            Ok(Some(match arg {
                KVM_CAP_USER_MEMORY
                | KVM_CAP_MP_STATE
                | KVM_CAP_SYNC_MMU
                | KVM_CAP_DESTROY_MEMORY_REGION_WORKS
                | KVM_CAP_JOIN_MEMORY_REGIONS_WORKS
                | KVM_CAP_IRQFD
                | KVM_CAP_IOEVENTFD
                | KVM_CAP_INTERNAL_ERROR_DATA
                | KVM_CAP_ONE_REG
                | KVM_CAP_READONLY_MEM
                | KVM_CAP_IOEVENTFD_NO_LENGTH
                | KVM_CAP_CHECK_EXTENSION_VM
                | KVM_CAP_IOEVENTFD_ANY_LENGTH
                | KVM_CAP_IMMEDIATE_EXIT => 1,
                KVM_CAP_NR_VCPUS => {
                    crate::sched::scheduler::num_online_cpus().clamp(1, arch::MAX_VCPUS)
                }
                KVM_CAP_MAX_VCPUS | KVM_CAP_MAX_VCPU_ID => arch::MAX_VCPUS,
                KVM_CAP_IRQFD_RESAMPLE => usize::from(cfg!(target_arch = "aarch64")),
                _ => arch::check_extension(arg).unwrap_or(0),
            }))
        }

        KVM_GET_VCPU_MMAP_SIZE => Ok(Some(core::mem::size_of::<KvmRun>())),

        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// VM-level ioctl dispatcher
// ---------------------------------------------------------------------------

pub fn handle_vm_ioctl(request: u32, arg: usize, vm: &VmRef, abi: &mut LinuxAbi) -> IoctlResult {
    match request {
        KVM_CHECK_EXTENSION => handle_system_ioctl(request, arg, abi),
        KVM_CREATE_VCPU => {
            if arg >= arch::MAX_VCPUS {
                return Err(EINVAL);
            }
            let vcpu_id = arg as u32;
            let task = mytask().ok_or(())?;
            if vm.get_vcpu(vcpu_id).is_some() {
                return Err(Errno(errno::EEXIST));
            }
            let vcpu = vm.create_vcpu(vcpu_id).map_err(|_| ())?;
            register_vcpu_run_page(vcpu.as_ref(), vm).map_err(|_| ())?;
            arch::prepare_vcpu(vm, vcpu.as_ref());
            let kernel_obj = KernelObject::HypervisorVcpu(vcpu);
            let handle = task.handle_table.insert(kernel_obj).map_err(|_| ())?;
            let fd = abi.allocate_fd(handle).map_err(|_| ())?;
            Ok(Some(fd))
        }

        KVM_SET_USER_MEMORY_REGION => {
            let region: KvmUserspaceMemoryRegion = read_user(arg)?;
            let flags = MemorySlotFlags {
                readonly: (region.flags & KVM_MEM_READONLY) != 0,
            };

            match vm.set_memory_region(
                region.slot,
                region.guest_phys_addr,
                region.memory_size,
                region.userspace_addr,
                flags,
            ) {
                Ok(()) => Ok(Some(0)),
                Err(e) => {
                    crate::println!("[KVM] SET_MEM: set_memory_region err: {}", e);
                    Err(EINVAL)
                }
            }
        }

        KVM_IRQ_LINE => {
            let request: KvmIrqLevel = read_user(arg)?;
            arch::set_irq_line(vm, request.irq, request.level != 0)?;
            Ok(Some(0))
        }

        KVM_CREATE_IRQCHIP => arch::create_irqchip().map(|()| Some(0)),

        KVM_REGISTER_COALESCED_MMIO | KVM_UNREGISTER_COALESCED_MMIO => Ok(Some(0)),

        KVM_IRQFD => {
            let irqfd: KvmIrqFd = read_user(arg)?;
            configure_irqfd(vm, abi, &irqfd)?;
            Ok(Some(0))
        }

        KVM_IOEVENTFD => {
            const SUPPORTED_FLAGS: u32 =
                KVM_IOEVENTFD_FLAG_DATAMATCH | KVM_IOEVENTFD_FLAG_PIO | KVM_IOEVENTFD_FLAG_DEASSIGN;

            let event: KvmIoEventFd = read_user(arg)?;
            if event.flags & !SUPPORTED_FLAGS != 0 {
                return Err(EINVAL);
            }
            if event.flags & KVM_IOEVENTFD_FLAG_DEASSIGN != 0 {
                let mut events = get_ioevents().write();
                let key = vm_key(vm);
                events.retain(|registered| {
                    !(registered.vm_key == key
                        && registered.addr == event.addr
                        && registered.len == event.len
                        && registered.datamatch == event.datamatch
                        && registered.flags & !KVM_IOEVENTFD_FLAG_DEASSIGN
                            == event.flags & !KVM_IOEVENTFD_FLAG_DEASSIGN)
                });
                return Ok(Some(0));
            }

            let task = mytask().ok_or(())?;
            let handle = abi.get_handle(event.fd as usize).ok_or(())?;
            let object = task.handle_table.get_arc_clone(handle).ok_or(())?;
            let counter = match object {
                KernelObject::Counter(counter) => counter,
                _ => return Err(EINVAL),
            };
            get_ioevents().write().push(KvmIoEvent {
                vm_key: vm_key(vm),
                addr: event.addr,
                len: event.len,
                datamatch: event.datamatch,
                flags: event.flags,
                counter,
            });
            Ok(Some(0))
        }

        KVM_CREATE_DEVICE => {
            const KVM_CREATE_DEVICE_TEST: u32 = 1;
            let mut create: KvmCreateDevice = read_user(arg)?;
            arch::validate_device_type(create.type_)?;
            if create.flags & KVM_CREATE_DEVICE_TEST != 0 {
                return Ok(Some(0));
            }
            let device = Arc::new(KvmCreatedDevice {
                vm: Arc::clone(vm),
                device_type: create.type_,
                state: arch::DeviceState::default(),
            });
            let kernel_obj = KernelObject::from_file_object(device as Arc<dyn FileObject>);
            let task = mytask().ok_or(())?;
            let handle = task.handle_table.insert(kernel_obj).map_err(|_| ())?;
            let fd = abi.allocate_fd(handle).map_err(|_| Errno(errno::EMFILE))?;
            create.fd = fd as u32;
            write_user(arg, &create)?;
            Ok(Some(0))
        }

        _ => arch::handle_vm_ioctl(request, arg, vm, abi),
    }
}

/// Handle an ioctl on a device of a VM. `None` if `object` is no such device.
pub fn handle_device_ioctl(object: &KernelObject, request: u32, arg: usize) -> Option<IoctlResult> {
    let file = object.as_file()?;
    let device = file.as_any().downcast_ref::<KvmCreatedDevice>()?;
    Some(device.ioctl(request, arg))
}

impl KvmCreatedDevice {
    fn ioctl(&self, request: u32, arg: usize) -> IoctlResult {
        let handler = match request {
            KVM_SET_DEVICE_ATTR => arch::set_device_attr,
            KVM_GET_DEVICE_ATTR => arch::get_device_attr,
            KVM_HAS_DEVICE_ATTR => arch::has_device_attr,
            _ => return Ok(None),
        };
        handler(self, &read_user(arg)?).map(|()| Some(0))
    }
}

// ---------------------------------------------------------------------------
// VCPU-level ioctl dispatcher
// ---------------------------------------------------------------------------

#[inline(always)]
fn clean_run_page_to_poc(vaddr: usize) {
    #[cfg(target_arch = "aarch64")]
    crate::arch::aarch64::clean_dcache_to_poc_range(vaddr, core::mem::size_of::<KvmRun>());
}

#[inline(always)]
fn refresh_run_page_from_poc(vaddr: usize) {
    #[cfg(target_arch = "aarch64")]
    crate::arch::aarch64::clean_invalidate_dcache_to_poc_range(
        vaddr,
        core::mem::size_of::<KvmRun>(),
    );
}

/// Whether the calling task has a signal or another event to act on.
fn run_interrupted(abi: &LinuxAbi) -> bool {
    abi.has_pending_signals()
        || mytask().is_some_and(|task| {
            task.has_pending_process_control() || task.termination_signal().is_some()
        })
}

fn write_interrupted_exit(vcpu: &dyn VcpuObject, arg: usize) -> Result<(), ()> {
    let vaddr = if arg != 0 {
        let task = mytask().ok_or(())?;
        task.vm_manager.translate_to_kva(arg).ok_or(())?
    } else {
        let key = vcpu_key(vcpu);
        let pages = get_run_pages().read();
        let entry = pages.iter().find(|entry| entry.vcpu_key == key);
        entry.ok_or(())?.page.vaddr
    };
    let reason = vaddr + core::mem::offset_of!(KvmRun, exit_reason);
    // SAFETY: vaddr is this vCPU's run page, which outlives the running vCPU,
    // or the caller's translated image.
    unsafe { core::ptr::write_volatile(reason as *mut u32, KVM_EXIT_INTR) };
    clean_run_page_to_poc(vaddr);
    Ok(())
}

/// The size in bytes that the ID of a register carries.
fn one_reg_size(id: u64) -> Result<usize, Errno> {
    const KVM_REG_SIZE_SHIFT: u64 = 52;
    let size = 1usize << ((id >> KVM_REG_SIZE_SHIFT) & 0xf);
    if matches!(size, 4 | 8 | 16) {
        Ok(size)
    } else {
        Err(EINVAL)
    }
}

pub fn handle_vcpu_ioctl(
    request: u32,
    arg: usize,
    vcpu: &dyn VcpuObject,
    abi: &LinuxAbi,
    trapframe: &mut crate::arch::Trapframe,
) -> IoctlResult {
    match request {
        KVM_RUN => {
            crate::hypervisor::vcpu::mark_current_task_running_hv_vcpu();

            if let Some(exit) = take_pending_exit(vcpu) {
                if arg != 0 {
                    let task = mytask().ok_or(())?;
                    let kva = task.vm_manager.translate_to_kva(arg).ok_or(())?;
                    refresh_run_page_from_poc(kva);
                    // SAFETY: caller guarantees arg points to a valid KvmRun
                    complete_exit(vcpu, exit, unsafe { &*(kva as *const KvmRun) });
                } else if let Some(page) = get_vcpu_run_page(vcpu) {
                    refresh_run_page_from_poc(page.vaddr);
                    // SAFETY: the page is a KvmRun for as long as it exists, and
                    // userspace may only store integers to it.
                    complete_exit(vcpu, exit, unsafe { &*(page.vaddr as *const KvmRun) });
                }
            }

            // An outstanding exit has been completed before honoring the
            // entry flag, as Linux does when userspace drains a pending exit.
            if run_immediate_exit(vcpu, arg)? {
                return Ok(Some(errno::to_result(errno::EINTR)));
            }
            loop {
                // Exits handled below re-enter the guest without passing
                // through signal delivery, which only a return can reach.
                if run_interrupted(abi) {
                    write_interrupted_exit(vcpu, arg)?;
                    return Ok(Some(errno::to_result(errno::EINTR)));
                }

                let exit = vcpu.run().map_err(|_| ())?;

                if matches!(exit, crate::hypervisor::VmExit::Wfi) {
                    vcpu.wait_for_interrupt(trapframe);
                    continue;
                }

                if matches!(exit, crate::hypervisor::VmExit::HostInterrupt) {
                    crate::sched::scheduler::schedule(trapframe);
                    continue;
                }

                if let crate::hypervisor::VmExit::FirmwareCall { .. } = &exit {
                    match arch::handle_firmware_call_in_kernel(vcpu) {
                        FirmwareCall::Done => continue,
                        FirmwareCall::Suspend => {
                            vcpu.wait_for_interrupt(trapframe);
                            continue;
                        }
                        FirmwareCall::SystemOff | FirmwareCall::SystemReset => {}
                        FirmwareCall::Forward => {
                            set_pending_exit(vcpu, PendingExit::FirmwareCall)?;
                        }
                    }
                }

                if let crate::hypervisor::VmExit::MmioRead { reg, extend, .. } = exit {
                    set_pending_exit(vcpu, PendingExit::MmioRead { reg, extend })?;
                }

                if let crate::hypervisor::VmExit::MmioWrite {
                    addr, size, data, ..
                } = &exit
                    && handle_ioeventfd_mmio(vcpu, *addr, *size, *data)?
                {
                    continue;
                }

                if !write_vcpu_run_exit(vcpu, &exit) && arg != 0 {
                    let task = mytask().ok_or(())?;
                    let kva = task.vm_manager.translate_to_kva(arg).ok_or(())?;
                    // SAFETY: caller guarantees arg points to a valid KvmRun
                    let kvm_run = unsafe { &mut *(kva as *mut KvmRun) };
                    write_vm_exit(kvm_run, &exit, vcpu);
                    clean_run_page_to_poc(kva);
                }

                break;
            }

            Ok(Some(0))
        }

        KVM_INTERRUPT => {
            if read_user::<u32>(arg)? == KVM_INTERRUPT_SET {
                vcpu.inject_interrupt(InterruptType::External);
            } else {
                vcpu.clear_interrupt(InterruptType::External);
            }
            Ok(Some(0))
        }

        KVM_GET_REGS => {
            write_user(arg, &arch::read_regs_to_kvm(vcpu))?;
            Ok(Some(0))
        }

        KVM_SET_REGS => {
            arch::write_kvm_to_regs(vcpu, &read_user(arg)?);
            Ok(Some(0))
        }

        KVM_GET_ONE_REG => {
            let request: arch::KvmOneReg = read_user(arg)?;
            let size = one_reg_size(request.id)?;
            let value = arch::get_one_reg(vcpu, request.id)?;
            write_user_bytes(request.addr as usize, &value.to_le_bytes()[..size])?;
            Ok(Some(0))
        }

        KVM_SET_ONE_REG => {
            let request: arch::KvmOneReg = read_user(arg)?;
            let size = one_reg_size(request.id)?;
            let mut value = [0; 16];
            read_user_bytes(request.addr as usize, &mut value[..size])?;
            arch::set_one_reg(vcpu, request.id, u128::from_le_bytes(value))?;
            Ok(Some(0))
        }

        KVM_GET_REG_LIST => {
            // A count, followed by room for as many IDs.
            let ids = arch::register_ids(vcpu)?;
            let room: u64 = read_user(arg)?;
            write_user(arg, &(ids.len() as u64))?;
            if room < ids.len() as u64 {
                return Err(Errno(errno::E2BIG));
            }
            let bytes: Vec<u8> = ids.iter().flat_map(|id| id.to_ne_bytes()).collect();
            write_user_bytes(arg + 8, &bytes)?;
            Ok(Some(0))
        }

        KVM_GET_MP_STATE => {
            write_user(arg, &arch::mp_state(vcpu))?;
            Ok(Some(0))
        }

        KVM_SET_MP_STATE => {
            arch::set_mp_state(vcpu, read_user(arg)?)?;
            Ok(Some(0))
        }

        _ => arch::handle_vcpu_ioctl(request, arg, vcpu),
    }
}

// ---------------------------------------------------------------------------
// VmExit → kvm_run conversion
// ---------------------------------------------------------------------------

fn write_vm_exit(kvm_run: &mut KvmRun, exit: &crate::hypervisor::VmExit, vcpu: &dyn VcpuObject) {
    use crate::hypervisor::VmExit;

    kvm_run.exit_data = KvmRunExitData {
        _padding: [0u8; 256],
    };

    match exit {
        VmExit::MmioRead {
            epc: _, addr, size, ..
        } => {
            kvm_run.exit_reason = KVM_EXIT_MMIO;
            let mmio = unsafe { &mut kvm_run.exit_data.mmio };
            mmio.phys_addr = *addr;
            mmio.len = *size as u32;
            mmio.is_write = 0;
        }
        VmExit::MmioWrite {
            epc: _,
            addr,
            size,
            reg: _,
            data,
        } => {
            kvm_run.exit_reason = KVM_EXIT_MMIO;
            let mmio = unsafe { &mut kvm_run.exit_data.mmio };
            mmio.phys_addr = *addr;
            mmio.len = *size as u32;
            mmio.is_write = 1;
            mmio.data[..core::mem::size_of::<u64>()].copy_from_slice(&data.to_le_bytes());
        }
        VmExit::Hlt => {
            kvm_run.exit_reason = KVM_EXIT_HLT;
        }
        VmExit::Wfi => {
            kvm_run.exit_reason = KVM_EXIT_HLT;
        }
        VmExit::FirmwareCall { epc: _ } => {
            arch::write_firmware_exit(kvm_run, exit, vcpu);
        }
        VmExit::Shutdown => {
            kvm_run.exit_reason = KVM_EXIT_SHUTDOWN;
        }
        VmExit::FailEntry {
            hardware_entry_failure_reason,
        } => {
            kvm_run.exit_reason = KVM_EXIT_FAIL_ENTRY;
            let fe = unsafe { &mut kvm_run.exit_data.fail_entry };
            fe.hardware_entry_failure_reason = *hardware_entry_failure_reason;
        }
        VmExit::InternalError => {
            kvm_run.exit_reason = KVM_EXIT_INTERNAL_ERROR;
        }
        VmExit::HostInterrupt => {
            kvm_run.exit_reason = KVM_EXIT_UNKNOWN;
        }
        VmExit::Unknown(_) => {
            kvm_run.exit_reason = KVM_EXIT_UNKNOWN;
        }
        VmExit::VirtualInstruction {
            epc: _,
            inst: _,
            inst_len: _,
        } => {
            kvm_run.exit_reason = KVM_EXIT_INTERNAL_ERROR;
        }
        VmExit::IllegalInstruction {
            epc: _,
            inst: _,
            inst_len: _,
        } => {
            kvm_run.exit_reason = KVM_EXIT_INTERNAL_ERROR;
        }
        VmExit::Breakpoint { epc: _ } => {
            kvm_run.exit_reason = KVM_EXIT_DEBUG;
        }
    }
}

// ---------------------------------------------------------------------------
// /dev/kvm device (registered via driver_initcall)
// ---------------------------------------------------------------------------

pub const KVM_DEVICE_NAME: &str = "kvm";

struct KvmSystemDevice;

impl Device for KvmSystemDevice {
    fn device_type(&self) -> DeviceType {
        DeviceType::Char
    }

    fn name(&self) -> &'static str {
        KVM_DEVICE_NAME
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

impl Selectable for KvmSystemDevice {
    fn wait_until_ready(
        &self,
        _interest: crate::object::capability::selectable::ReadyInterest,
        _trapframe: &mut crate::arch::Trapframe,
        _timeout_ticks: Option<u64>,
        _min_wait_ticks: u64,
    ) -> SelectWaitOutcome {
        SelectWaitOutcome::Ready
    }
}

impl ControlOps for KvmSystemDevice {
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("Use ioctl dispatch, not ControlOps")
    }
}

impl MemoryMappingOps for KvmSystemDevice {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        Err("Memory mapping not supported by KVM system device")
    }

    fn supports_mmap(&self) -> bool {
        false
    }
}

fn register_kvm_device() {
    let dm = DeviceManager::get_manager();
    let dev: Arc<dyn Device> = Arc::new(KvmSystemDevice);
    let _id = dm.register_device_with_name(String::from(KVM_DEVICE_NAME), dev);
}

crate::driver_initcall!(register_kvm_device);

#[cfg(test)]
mod irqfd_tests {
    use super::*;
    #[cfg(target_arch = "aarch64")]
    use crate::ipc::counter::Counter;
    #[cfg(target_arch = "aarch64")]
    use crate::task::{Task, TaskType, clear_mock_current_task, set_mock_current_task};

    #[cfg(target_arch = "aarch64")]
    #[test_case]
    fn immediate_exit_returns_eintr_without_entering_guest() {
        struct NoEntryVcpu;
        impl ControlOps for NoEntryVcpu {}
        impl VcpuObject for NoEntryVcpu {
            fn id(&self) -> u32 {
                0
            }
            fn inject_interrupt(&self, _: InterruptType) {}
            fn clear_interrupt(&self, _: InterruptType) {}
            fn get_reg(&self, _: usize) -> Result<u64, &'static str> {
                Ok(0)
            }
            fn set_reg(&self, _: usize, _: u64) -> Result<(), &'static str> {
                Ok(())
            }
            fn run(&self) -> Result<crate::hypervisor::VmExit, &'static str> {
                panic!("immediate_exit must not enter the guest")
            }
        }
        let task = Arc::new(Task::new("kvm-immediate-exit".into(), 1, TaskType::Kernel));
        set_mock_current_task(task.clone());
        let vm = Arc::new(crate::arch::hv::Vm::new(0, task.vm_manager.clone()).unwrap());
        let vcpu = Arc::new(NoEntryVcpu);
        let vm_ref: VmRef = vm;
        register_vcpu_run_page(vcpu.as_ref(), &vm_ref).unwrap();
        let mut abi = LinuxAbi::default();
        assert_eq!(
            handle_system_ioctl(KVM_CHECK_EXTENSION, 136, &mut abi),
            Ok(Some(1))
        );
        assert!(!run_immediate_exit(vcpu.as_ref(), 0).unwrap());
        let address = get_vcpu_run_page(vcpu.as_ref()).unwrap().vaddr;
        // SAFETY: the registered run page is owned by this test vCPU.
        unsafe {
            core::ptr::write_volatile((address + 1) as *mut u8, 1);
        }
        clean_run_page_to_poc(address);
        let mut tf = crate::arch::Trapframe::new();
        assert_eq!(
            handle_vcpu_ioctl(KVM_RUN, 0, vcpu.as_ref(), &abi, &mut tf),
            Ok(Some(crate::abi::linux::generic::errno::to_result(
                crate::abi::linux::generic::errno::EINTR
            )))
        );
        assert!(run_immediate_exit(vcpu.as_ref(), 0).unwrap());
        free_vcpu_run_page(vcpu.as_ref());
        clear_mock_current_task();
    }

    /// Replays a list of exits and records what is written to its registers.
    #[cfg(target_arch = "aarch64")]
    struct ScriptedVcpu {
        id: u32,
        exits: crate::sync::IrqSpinLock<Vec<crate::hypervisor::VmExit>>,
        writes: crate::sync::IrqSpinLock<Vec<(usize, u64)>>,
        on_run: fn(),
    }

    #[cfg(target_arch = "aarch64")]
    impl ScriptedVcpu {
        fn new(id: u32, exit: crate::hypervisor::VmExit, on_run: fn()) -> Arc<Self> {
            Arc::new(Self {
                id,
                exits: crate::sync::IrqSpinLock::new(alloc::vec![exit]),
                writes: crate::sync::IrqSpinLock::new(Vec::new()),
                on_run,
            })
        }
    }

    #[cfg(target_arch = "aarch64")]
    impl ControlOps for ScriptedVcpu {}
    #[cfg(target_arch = "aarch64")]
    impl VcpuObject for ScriptedVcpu {
        fn id(&self) -> u32 {
            self.id
        }
        fn inject_interrupt(&self, _: InterruptType) {}
        fn clear_interrupt(&self, _: InterruptType) {}
        fn get_reg(&self, _: usize) -> Result<u64, &'static str> {
            Ok(0)
        }
        fn set_reg(&self, index: usize, value: u64) -> Result<(), &'static str> {
            self.writes.lock().push((index, value));
            Ok(())
        }
        fn wait_for_interrupt(&self, _: &mut crate::arch::Trapframe) {}
        fn run(&self) -> Result<crate::hypervisor::VmExit, &'static str> {
            (self.on_run)();
            Ok(self.exits.lock().pop().expect("unexpected guest entry"))
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn run_page(vcpu: &dyn VcpuObject) -> *mut KvmRun {
        get_vcpu_run_page(vcpu).unwrap().vaddr as *mut KvmRun
    }

    #[cfg(target_arch = "aarch64")]
    #[test_case]
    fn pending_mmio_reads_belong_to_their_vcpu() {
        let task = Arc::new(Task::new("kvm-mmio-read".into(), 1, TaskType::Kernel));
        set_mock_current_task(task.clone());
        let vm: VmRef = Arc::new(crate::arch::hv::Vm::new(0, task.vm_manager.clone()).unwrap());
        let abi = LinuxAbi::default();
        let mut tf = crate::arch::Trapframe::new();
        let vcpus = [1usize, 5].map(|reg| {
            let exit = crate::hypervisor::VmExit::MmioRead {
                epc: 0,
                addr: 0x900_0000,
                size: 4,
                reg,
                extend: MmioExtend::Zero,
            };
            let vcpu = ScriptedVcpu::new(reg as u32, exit, || {});
            register_vcpu_run_page(vcpu.as_ref(), &vm).unwrap();
            vcpu
        });

        // Both reads are outstanding before either one is completed.
        for vcpu in &vcpus {
            let result = handle_vcpu_ioctl(KVM_RUN, 0, vcpu.as_ref(), &abi, &mut tf);
            assert_eq!(result, Ok(Some(0)));
        }
        for (vcpu, value) in vcpus.iter().zip([0x11u8, 0x55]) {
            let run = run_page(vcpu.as_ref());
            // SAFETY: the registered run page is owned by this test vCPU.
            unsafe {
                (*run).exit_data.mmio.data[0] = value;
                (*run).immediate_exit = 1;
            }
            clean_run_page_to_poc(run as usize);
            let _ = handle_vcpu_ioctl(KVM_RUN, 0, vcpu.as_ref(), &abi, &mut tf);
        }
        assert_eq!(*vcpus[0].writes.lock(), [(1, 0x11)]);
        assert_eq!(*vcpus[1].writes.lock(), [(5, 0x55)]);

        for vcpu in &vcpus {
            free_vcpu_run_page(vcpu.as_ref());
        }
        clear_mock_current_task();
    }

    #[cfg(target_arch = "aarch64")]
    #[test_case]
    fn dropping_a_vm_forgets_it_but_keeps_mapped_run_pages() {
        use crate::hypervisor::vm::GLOBAL_VM_MANAGER;

        let task = Task::new("kvm-vm-lifetime".into(), 1, TaskType::Kernel);
        let vm = GLOBAL_VM_MANAGER
            .create_vm(task.vm_manager.clone())
            .unwrap();
        let id = vm.id();
        let key = vm_key(&vm);
        let registered = || {
            get_ioevents()
                .read()
                .iter()
                .any(|event| event.vm_key == key)
        };
        get_ioevents().write().push(KvmIoEvent {
            vm_key: key,
            addr: 0,
            len: 0,
            datamatch: 0,
            flags: 0,
            counter: Arc::new(Counter::new(0, false)),
        });
        let vcpu = ScriptedVcpu::new(0, crate::hypervisor::VmExit::Wfi, || {});
        register_vcpu_run_page(vcpu.as_ref(), &vm).unwrap();

        // As user mappings do, keep the run page beyond its vCPU.
        let page = get_vcpu_run_page(vcpu.as_ref()).unwrap();
        free_vcpu_run_page(vcpu.as_ref());
        assert!(get_vcpu_run_page(vcpu.as_ref()).is_none());
        assert_eq!(Arc::strong_count(&page), 1);

        assert!(registered());
        assert!(GLOBAL_VM_MANAGER.get_vm_by_id(id).is_some());
        let alive = Arc::downgrade(&vm);
        drop(vm);
        assert!(alive.upgrade().is_none());
        assert!(GLOBAL_VM_MANAGER.get_vm_by_id(id).is_none());
        assert!(!registered());
    }

    #[cfg(target_arch = "aarch64")]
    #[test_case]
    fn signal_during_kernel_handled_exit_ends_kvm_run() {
        let task = Arc::new(Task::new("kvm-signal".into(), 1, TaskType::Kernel));
        set_mock_current_task(task.clone());
        let vm: VmRef = Arc::new(crate::arch::hv::Vm::new(0, task.vm_manager.clone()).unwrap());
        // The only scripted exit stays in the kernel, so another entry panics.
        let vcpu = ScriptedVcpu::new(0, crate::hypervisor::VmExit::Wfi, || {
            let task = mytask().unwrap();
            let event = crate::ipc::event::Event::immediate_process_control(
                1,
                crate::ipc::event::ProcessControlType::User(0),
            );
            task.event_queue.lock().enqueue(event);
        });
        register_vcpu_run_page(vcpu.as_ref(), &vm).unwrap();
        let mut tf = crate::arch::Trapframe::new();
        assert_eq!(
            handle_vcpu_ioctl(KVM_RUN, 0, vcpu.as_ref(), &LinuxAbi::default(), &mut tf),
            Ok(Some(crate::abi::linux::generic::errno::to_result(
                crate::abi::linux::generic::errno::EINTR
            )))
        );
        // SAFETY: the registered run page is owned by this test vCPU.
        let reason = unsafe { (*run_page(vcpu.as_ref())).exit_reason };
        assert_eq!(reason, KVM_EXIT_INTR);
        free_vcpu_run_page(vcpu.as_ref());
        clear_mock_current_task();
    }

    #[test_case]
    fn irqfd_resample_capability_is_architecture_specific() {
        let mut abi = LinuxAbi::default();
        assert_eq!(
            handle_system_ioctl(KVM_CHECK_EXTENSION, 82, &mut abi),
            Ok(Some(usize::from(cfg!(target_arch = "aarch64"))))
        );
        #[cfg(target_arch = "aarch64")]
        {
            assert_eq!(irqfd_route(0).unwrap().interrupt, 32);
            assert_eq!(irqfd_route(987).unwrap().interrupt, 1019);
            assert!(irqfd_route(988).is_err());
            assert!(irqfd_route(u32::MAX).is_err());
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test_case]
    fn irqfd_resample_registration_validation_and_real_deassign() {
        let task = Arc::new(Task::new("irqfd-test".into(), 1, TaskType::Kernel));
        set_mock_current_task(task.clone());
        let vm = Arc::new(crate::arch::hv::Vm::new(0, task.vm_manager.clone()).unwrap());
        let mut abi = LinuxAbi::default();
        let trigger = Arc::new(Counter::new(0, false));
        let resample = Arc::new(Counter::new(0, false));
        let trigger_handle = task
            .handle_table
            .insert(KernelObject::from_counter(trigger.clone()))
            .unwrap();
        let resample_handle = task
            .handle_table
            .insert(KernelObject::from_counter(resample.clone()))
            .unwrap();
        let fd = abi.allocate_fd(trigger_handle).unwrap() as u32;
        let resamplefd = abi.allocate_fd(resample_handle).unwrap() as u32;
        let mut request = KvmIrqFd {
            fd,
            gsi: 8,
            flags: 2,
            resamplefd,
            pad: [0; 16],
        };
        assert!(configure_irqfd(&vm, &abi, &request).is_ok());
        assert!(configure_irqfd(&vm, &abi, &request).is_err());
        trigger.write(&1u64.to_ne_bytes()).unwrap();
        let route = irqfd_route(8).unwrap();
        let generation = vm.irq_events().delivery_generation(route);
        assert_ne!(generation, 0);
        vm.irq_events().complete(route, generation);
        assert_eq!(resample.take_notifications(), 1);
        assert_eq!(
            handle_vm_ioctl(KVM_CHECK_EXTENSION, 82, &vm, &mut abi),
            Ok(Some(1))
        );

        // DEASSIGN accepts the RESAMPLE bit but ignores the resample descriptor.
        request.flags = 3;
        request.resamplefd = u32::MAX;
        assert!(configure_irqfd(&vm, &abi, &request).is_ok());
        trigger.write(&1u64.to_ne_bytes()).unwrap();
        assert_eq!(trigger.take_notifications(), 1);
        assert_eq!(vm.irq_events().delivery_generation(route), 0);
        assert_eq!(resample.take_notifications(), 0);
        request.flags = 2;
        assert!(configure_irqfd(&vm, &abi, &request).is_err());
        request.resamplefd = fd;
        assert!(configure_irqfd(&vm, &abi, &request).is_err());
        request.resamplefd = resamplefd;
        request.flags = 4;
        assert!(configure_irqfd(&vm, &abi, &request).is_err());
        request.flags = 2;
        assert!(configure_irqfd(&vm, &abi, &request).is_ok());
        drop(vm);
        trigger.write(&1u64.to_ne_bytes()).unwrap();
        assert_eq!(trigger.take_notifications(), 1);
        clear_mock_current_task();
    }
}
