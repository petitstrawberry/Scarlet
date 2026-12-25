//! Virtual memory module.
//!
//! This module provides the virtual memory abstraction for the kernel. It
//! includes functions for managing virtual address spaces.

pub mod addr;
#[cfg(not(feature = "hosted"))]
pub mod boot;
pub mod direct_map;
pub mod fault;
pub mod ioremap;
pub mod layout;
pub mod manager;
pub mod observer;
pub mod vmem;

pub use addr::{
    PhysAddr, VirtAddr, boot_phys_to_virt, boot_virt_to_phys, finalize_runtime_memory_layout,
    get_boot_direct_map, get_current_direct_map, get_current_direct_map_phys_range,
    get_heap_phys_layout, phys_to_virt, transition_kernel_memory_layout, virt_to_phys,
};
pub use ioremap::{ioremap, iounmap, memremap_normal};

use direct_map::DirectMapRegions;
use manager::VirtualMemoryManager;
use vmem::{
    MemoryArea, MemoryAttribute, PhysicalMemoryArea, VirtualMemoryMap, VirtualMemoryPermission,
};

use crate::arch::Arch;
use crate::arch::get_kernel_trapvector_paddr;
use crate::arch::set_trapvector;
use crate::arch::vm::alloc_virtual_address_space;
use crate::arch::vm::get_root_pagetable;
use crate::environment::KERNEL_HEAP_BASE;
use crate::environment::KERNEL_VM_STACK_SIZE;
use crate::environment::KERNEL_VM_STACK_START;
use crate::environment::MAX_NUM_CPUS;
use crate::environment::PAGE_SIZE;
use crate::environment::USER_STACK_END;
use crate::environment::{
    KERNEL_HEAP_SIZE, KERNEL_KSTACK_REGION_END, KERNEL_KSTACK_REGION_START,
    KERNEL_KSTACK_SLOT_SIZE, KERNEL_KSTACK_SLOTS, TASK_KERNEL_STACK_SIZE,
};
use crate::println;
use crate::sched::scheduler::current_task;
use crate::sync::{IrqSpinLock, Once};
use crate::task::Task;
use core::sync::atomic::Ordering;

extern crate alloc;

static KERNEL_VM_MANAGER: Once<VirtualMemoryManager> = Once::new();
static KERNEL_HEAP_AREA: Once<MemoryArea> = Once::new();
static KERNEL_HEAP_PHYS_AREA: Once<PhysicalMemoryArea> = Once::new();
static DIRECT_MAP_RETAG_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

fn align_down(addr: usize, align: usize) -> usize {
    addr & !(align - 1)
}

fn align_up(addr: usize, align: usize) -> usize {
    (addr + align - 1) & !(align - 1)
}

pub fn get_kernel_vm_manager() -> &'static VirtualMemoryManager {
    KERNEL_VM_MANAGER.call_once(VirtualMemoryManager::new_kernel)
}

/// Retags one fully covered physical range in the live kernel direct map.
///
/// This is internal plumbing for PMM-owned allocations. It keeps the published
/// sparse-region metadata, kernel VMM metadata, and active HHDM page-table
/// leaves synchronized while serializing concurrent retag transactions. The
/// runtime direct-map metadata lock is held only while planning and publishing
/// the metadata change, never while acquiring the kernel page-table lock.
#[cfg(feature = "hosted")]
pub(crate) fn retag_direct_map_memory_attribute(
    _physical_area: PhysicalMemoryArea,
    _memory_attribute: MemoryAttribute,
) -> Result<MemoryAttribute, &'static str> {
    Err("Hosted RAM uses normal host cacheability")
}

#[cfg(not(feature = "hosted"))]
pub(crate) fn retag_direct_map_memory_attribute(
    physical_area: PhysicalMemoryArea,
    memory_attribute: MemoryAttribute,
) -> Result<MemoryAttribute, &'static str> {
    let _retag_guard = DIRECT_MAP_RETAG_LOCK.lock();

    let (replacement_regions, original_attribute) = {
        let regions = addr::lock_runtime_direct_map_regions()?;
        let mut replacement_regions = *regions;
        let original_attribute = replacement_regions.retag(physical_area, memory_attribute)?;
        (replacement_regions, original_attribute)
    };
    if original_attribute == memory_attribute {
        return Ok(original_attribute);
    }

    let hhdm_area = MemoryArea::new(
        crate::vm::addr::kernel_direct_map_vaddr(physical_area.start),
        crate::vm::addr::kernel_direct_map_vaddr(physical_area.end),
    );
    let hhdm_map = VirtualMemoryMap {
        vmarea: hhdm_area,
        pmarea: physical_area,
        vm_start: hhdm_area.start,
        mapping_origin: crate::vm::vmem::MappingOrigin::new(),
        maximum_permissions: usize::MAX,
        permissions: VirtualMemoryPermission::Read as usize
            | VirtualMemoryPermission::Write as usize,
        is_shared: true,
        memory_attribute,
        owner: None,
    };
    let manager = get_kernel_vm_manager();
    manager.retag_memory_map_range(hhdm_area, original_attribute, memory_attribute)?;

    let page_table_result = manager
        .get_root_page_table()
        .ok_or("kernel HHDM retag has no root page table")
        .and_then(|mut root| root.retag_memory_area(hhdm_map.clone()));
    if let Err(error) = page_table_result {
        if let Some(mut root) = manager.get_root_page_table() {
            let mut rollback_map = hhdm_map;
            rollback_map.memory_attribute = original_attribute;
            root.retag_memory_area(rollback_map)
                .expect("kernel HHDM page-table retag rollback failed");
        }
        manager
            .retag_memory_map_range(hhdm_area, memory_attribute, original_attribute)
            .expect("kernel HHDM metadata retag rollback failed");
        return Err(error);
    }

    {
        let mut regions = addr::lock_runtime_direct_map_regions()?;
        *regions = replacement_regions;
    }
    Ok(original_attribute)
}

static KERNEL_AREA: Once<MemoryArea> = Once::new();
/// Initialize the kernel virtual memory layout and enable its runtime page table.
///
/// # Arguments
///
/// * `direct_map_regions` - Sparse physical regions represented by the kernel HHDM
/// * `initramfs_paddr` - Optional physical range occupied by the initramfs
/// * `heap_paddr` - Physical range backing the kernel heap
///
/// # Returns
///
/// This function returns after the runtime kernel page table is active.
#[allow(static_mut_refs)]
#[cfg(not(feature = "hosted"))]
pub fn kernel_vm_init(
    direct_map_regions: DirectMapRegions,
    initramfs_paddr: Option<PhysicalMemoryArea>,
    heap_paddr: PhysicalMemoryArea,
) {
    let manager = get_kernel_vm_manager();

    #[cfg(any(debug_assertions, test))]
    println!("[vm] kernel_vm_init: start");

    let asid = alloc_virtual_address_space(); /* Kernel ASID */
    manager.set_asid(asid);

    unsafe extern "C" {
        static __KERNEL_SPACE_START: usize;
        static __KERNEL_SPACE_END: usize;
    }

    let kernel_area = MemoryArea {
        start: unsafe { &__KERNEL_SPACE_START as *const usize as usize },
        end: unsafe { &__KERNEL_SPACE_END as *const usize as usize } - 1,
    };
    let kernel_phys_area = PhysicalMemoryArea {
        start: addr::kernel_virt_to_phys(kernel_area.start),
        end: addr::kernel_virt_to_phys(kernel_area.end),
    };
    let heap_phys_area = PhysicalMemoryArea {
        start: phys_align_down(heap_paddr.start, PAGE_SIZE as u64),
        end: phys_align_up(heap_paddr.end + 1, PAGE_SIZE as u64) - 1,
    };
    let kernel_heap_area = MemoryArea {
        start: KERNEL_HEAP_BASE,
        end: KERNEL_HEAP_BASE + KERNEL_HEAP_SIZE - 1,
    };

    KERNEL_AREA.call_once(|| kernel_area);
    KERNEL_HEAP_AREA.call_once(|| kernel_heap_area);
    KERNEL_HEAP_PHYS_AREA.call_once(|| heap_phys_area);

    let kernel_map = VirtualMemoryMap {
        vmarea: kernel_area,
        pmarea: kernel_phys_area,
        vm_start: kernel_area.start,
        mapping_origin: crate::vm::vmem::MappingOrigin::new(),
        maximum_permissions: usize::MAX,
        permissions: VirtualMemoryPermission::Read as usize
            | VirtualMemoryPermission::Write as usize
            | VirtualMemoryPermission::Execute as usize,
        is_shared: true, // Kernel memory should be shared across all processes
        memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
        owner: None,
    };
    get_kernel_vm_manager()
        .add_memory_map(kernel_map.clone())
        .map_err(|e| panic!("Failed to add kernel memory map: {}", e))
        .unwrap();

    for index in 0..direct_map_regions.len() {
        let region = direct_map_regions
            .get(index)
            .expect("direct-map region index must be valid");
        let physical_area = region.area();
        let hhdm_area = MemoryArea {
            start: crate::vm::addr::kernel_direct_map_vaddr(physical_area.start),
            end: crate::vm::addr::kernel_direct_map_vaddr(physical_area.end),
        };
        let hhdm_map = VirtualMemoryMap {
            vmarea: hhdm_area,
            pmarea: physical_area,
            vm_start: hhdm_area.start,
            mapping_origin: crate::vm::vmem::MappingOrigin::new(),
            maximum_permissions: usize::MAX,
            permissions: VirtualMemoryPermission::Read as usize
                | VirtualMemoryPermission::Write as usize,
            is_shared: true,
            memory_attribute: region.memory_attribute(),
            owner: None,
        };
        manager
            .add_memory_map(hhdm_map)
            .unwrap_or_else(|error| panic!("Failed to add HHDM memory map: {}", error));
    }

    let heap_map = VirtualMemoryMap {
        vmarea: kernel_heap_area,
        pmarea: heap_phys_area,
        vm_start: kernel_heap_area.start,
        mapping_origin: crate::vm::vmem::MappingOrigin::new(),
        maximum_permissions: usize::MAX,
        permissions: VirtualMemoryPermission::Read as usize
            | VirtualMemoryPermission::Write as usize,
        is_shared: true,
        memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
        owner: None,
    };
    get_kernel_vm_manager()
        .add_memory_map(heap_map.clone())
        .map_err(|e| panic!("Failed to add heap memory map: {}", e))
        .unwrap();

    let initramfs_map = initramfs_paddr.and_then(|initramfs_paddr| {
        let initramfs_phys_area = PhysicalMemoryArea {
            start: phys_align_down(initramfs_paddr.start, PAGE_SIZE as u64),
            end: phys_align_up(initramfs_paddr.end + 1, PAGE_SIZE as u64) - 1,
        };
        let initramfs_hhdm_area = MemoryArea {
            start: crate::vm::addr::kernel_direct_map_vaddr(initramfs_phys_area.start),
            end: crate::vm::addr::kernel_direct_map_vaddr(initramfs_phys_area.end),
        };
        let initramfs_map = VirtualMemoryMap {
            vmarea: initramfs_hhdm_area,
            pmarea: initramfs_phys_area,
            vm_start: initramfs_hhdm_area.start,
            mapping_origin: crate::vm::vmem::MappingOrigin::new(),
            maximum_permissions: usize::MAX,
            permissions: VirtualMemoryPermission::Read as usize
                | VirtualMemoryPermission::Write as usize,
            is_shared: true,
            memory_attribute: MemoryAttribute::Normal,
            owner: None,
        };
        if !direct_map_regions
            .contains_area_with_attribute(initramfs_phys_area, MemoryAttribute::Normal)
        {
            get_kernel_vm_manager()
                .add_memory_map(initramfs_map.clone())
                .map_err(|e| panic!("Failed to add initramfs memory map: {}", e))
                .unwrap();
            Some(initramfs_map)
        } else {
            None
        }
    });

    // Publish all VMM metadata before taking the per-ASID page-table lock.
    // Other mapping paths use this same VMM -> page-table lock order.
    let mut root_page_table = get_root_pagetable(asid).unwrap();
    root_page_table
        .map_memory_area(kernel_map, true, true)
        .map_err(|e| panic!("Failed to map kernel memory area: {}", e))
        .unwrap();
    for index in 0..direct_map_regions.len() {
        let region = direct_map_regions
            .get(index)
            .expect("direct-map region index must be valid");
        let physical_area = region.area();
        let hhdm_area = MemoryArea {
            start: crate::vm::addr::kernel_direct_map_vaddr(physical_area.start),
            end: crate::vm::addr::kernel_direct_map_vaddr(physical_area.end),
        };
        let hhdm_map = VirtualMemoryMap {
            vmarea: hhdm_area,
            pmarea: physical_area,
            vm_start: hhdm_area.start,
            mapping_origin: crate::vm::vmem::MappingOrigin::new(),
            maximum_permissions: usize::MAX,
            permissions: VirtualMemoryPermission::Read as usize
                | VirtualMemoryPermission::Write as usize,
            is_shared: true,
            memory_attribute: region.memory_attribute(),
            owner: None,
        };
        #[cfg(target_arch = "aarch64")]
        let result = root_page_table.map_direct_map_memory_area(hhdm_map);
        #[cfg(not(target_arch = "aarch64"))]
        let result = root_page_table.map_memory_area(hhdm_map, true, true);
        result.unwrap_or_else(|error| panic!("Failed to map HHDM memory area: {}", error));
    }
    root_page_table
        .map_memory_area(heap_map, true, true)
        .map_err(|e| panic!("Failed to map heap memory area: {}", e))
        .unwrap();
    if let Some(initramfs_map) = initramfs_map {
        root_page_table
            .map_memory_area(initramfs_map, true, true)
            .map_err(|e| panic!("Failed to map initramfs memory area: {}", e))
            .unwrap();
    }
    drop(root_page_table);

    println!(
        "Kernel space mapped       : {:#018x} - {:#018x}",
        kernel_area.start, kernel_area.end
    );
    for index in 0..direct_map_regions.len() {
        let region = direct_map_regions
            .get(index)
            .expect("direct-map region index must be valid");
        let area = region.area();
        println!(
            "HHDM mapped               : {:#018x} - {:#018x} ({:?})",
            crate::vm::addr::kernel_direct_map_vaddr(area.start),
            crate::vm::addr::kernel_direct_map_vaddr(area.end),
            region.memory_attribute(),
        );
    }
    println!(
        "Kernel heap mapped        : {:#018x} - {:#018x}",
        kernel_heap_area.start, kernel_heap_area.end
    );

    #[cfg(any(debug_assertions, test))]
    println!("[vm] kernel_vm_init: setup_trampoline_for_kernel...");

    crate::arch::vm::setup_trampoline_for_kernel(get_kernel_vm_manager());

    #[cfg(any(debug_assertions, test))]
    println!("[vm] kernel_vm_init: trampoline ok");

    #[cfg(any(debug_assertions, test))]
    println!("[vm] kernel_vm_init: switch (ttbr0/arch-dependent)...");
    get_root_pagetable(asid)
        .expect("Kernel root page table is not set")
        .switch();
    crate::arch::vm::save_kernel_page_table();

    // Initialize the ioremap subsystem now that the kernel VM manager and heap
    // are ready.  Device drivers call ioremap() to map their MMIO regions
    // dynamically instead of relying on a static identity mapping.
    ioremap::ioremap_init();

    println!(
        "IOREMAP region            : {:#018x} - {:#018x}",
        crate::environment::IOREMAP_START,
        crate::environment::IOREMAP_END,
    );

    #[cfg(any(debug_assertions, test))]
    println!("[vm] kernel_vm_init: done");

    finalize_runtime_memory_layout();
}

#[cfg(feature = "hosted")]
pub fn user_kernel_vm_init(_: &Task) {}

#[cfg(feature = "hosted")]
pub fn setup_trampoline_for_task_kstack_window(_: &Task) -> Result<(), &'static str> {
    // Hosted KernelContext allocates its guarded stack when the Task is constructed.
    Ok(())
}

#[cfg(feature = "hosted")]
pub fn teardown_trampoline_for_task_kstack_window(_: &mut Task) {}

pub fn user_vm_init(task: &Task) {
    let asid = alloc_virtual_address_space();
    task.vm_manager.set_asid(asid);

    setup_user_stack(task).expect("Failed to allocate the initial user stack");

    crate::arch::vm::setup_trampoline_for_user(&task.vm_manager);

    // Trampoline-managed high-VA infrastructure also includes per-task kstack windows.
    // Keep this in the VM init flow so callers don't need a separate map_* step.
    setup_trampoline_for_task_kstack_window(task)
        .map_err(|e| panic!("Failed to setup task kstack window: {}", e))
        .unwrap();
}

/// Record the kernel image, direct map and heap in the task's memory maps,
/// without touching its page table.
///
/// # Returns
///
/// The maps of the kernel image and of the heap.
#[cfg(not(feature = "hosted"))]
pub(crate) fn add_kernel_memory_maps(task: &Task) -> (VirtualMemoryMap, VirtualMemoryMap) {
    let kernel_area = *KERNEL_AREA.get().expect("KERNEL_AREA not initialized");
    let direct_map_regions =
        addr::runtime_direct_map_regions().expect("runtime direct-map regions not initialized");
    let kernel_heap_area = *KERNEL_HEAP_AREA
        .get()
        .expect("KERNEL_HEAP_AREA not initialized");
    let kernel_heap_phys_area = *KERNEL_HEAP_PHYS_AREA
        .get()
        .expect("KERNEL_HEAP_PHYS_AREA not initialized");

    let kernel_map = VirtualMemoryMap {
        vmarea: kernel_area,
        pmarea: crate::vm::vmem::PhysicalMemoryArea::new(
            addr::kernel_virt_to_phys(kernel_area.start),
            addr::kernel_virt_to_phys(kernel_area.end),
        ),
        vm_start: kernel_area.start,
        mapping_origin: crate::vm::vmem::MappingOrigin::new(),
        maximum_permissions: usize::MAX,
        permissions: VirtualMemoryPermission::Read as usize
            | VirtualMemoryPermission::Write as usize
            | VirtualMemoryPermission::Execute as usize,
        is_shared: true, // Kernel memory should be shared across all processes
        memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
        owner: None,
    };
    task.vm_manager
        .add_memory_map(kernel_map.clone())
        .map_err(|e| {
            panic!("Failed to add kernel memory map: {}", e);
        })
        .unwrap();

    for index in 0..direct_map_regions.len() {
        let region = direct_map_regions
            .get(index)
            .expect("direct-map region index must be valid");
        let physical_area = region.area();
        let hhdm_area = MemoryArea {
            start: crate::vm::addr::kernel_direct_map_vaddr(physical_area.start),
            end: crate::vm::addr::kernel_direct_map_vaddr(physical_area.end),
        };
        task.vm_manager
            .add_memory_map(VirtualMemoryMap {
                vmarea: hhdm_area,
                pmarea: physical_area,
                vm_start: hhdm_area.start,
                mapping_origin: crate::vm::vmem::MappingOrigin::new(),
                maximum_permissions: usize::MAX,
                permissions: VirtualMemoryPermission::Read as usize
                    | VirtualMemoryPermission::Write as usize,
                is_shared: true,
                memory_attribute: region.memory_attribute(),
                owner: None,
            })
            .unwrap_or_else(|error| panic!("Failed to add HHDM memory map: {}", error));
    }

    let heap_map = VirtualMemoryMap {
        vmarea: kernel_heap_area,
        pmarea: kernel_heap_phys_area,
        vm_start: kernel_heap_area.start,
        mapping_origin: crate::vm::vmem::MappingOrigin::new(),
        maximum_permissions: usize::MAX,
        permissions: VirtualMemoryPermission::Read as usize
            | VirtualMemoryPermission::Write as usize,
        is_shared: true,
        memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
        owner: None,
    };
    task.vm_manager
        .add_memory_map(heap_map.clone())
        .map_err(|e| panic!("Failed to add heap memory map: {}", e))
        .unwrap();
    (kernel_map, heap_map)
}

#[cfg(not(feature = "hosted"))]
pub fn user_kernel_vm_init(task: &Task) {
    let asid = alloc_virtual_address_space();
    task.vm_manager.set_asid(asid);

    let (kernel_map, heap_map) = add_kernel_memory_maps(task);
    let kernel_area = kernel_map.vmarea;
    let direct_map_regions =
        addr::runtime_direct_map_regions().expect("runtime direct-map regions not initialized");

    // Keep the global lock order consistent with lazy mapping and task setup:
    // mutate VMM metadata first, then acquire the per-ASID page-table lock.
    let mut root_page_table = get_root_pagetable(asid).unwrap();
    root_page_table
        .map_memory_area(kernel_map, true, true)
        .map_err(|e| {
            panic!("Failed to map kernel memory area: {}", e);
        })
        .unwrap();
    for index in 0..direct_map_regions.len() {
        let region = direct_map_regions
            .get(index)
            .expect("direct-map region index must be valid");
        let physical_area = region.area();
        let hhdm_area = MemoryArea {
            start: crate::vm::addr::kernel_direct_map_vaddr(physical_area.start),
            end: crate::vm::addr::kernel_direct_map_vaddr(physical_area.end),
        };
        root_page_table
            .map_memory_area(
                VirtualMemoryMap {
                    vmarea: hhdm_area,
                    pmarea: physical_area,
                    vm_start: hhdm_area.start,
                    mapping_origin: crate::vm::vmem::MappingOrigin::new(),
                    maximum_permissions: usize::MAX,
                    permissions: VirtualMemoryPermission::Read as usize
                        | VirtualMemoryPermission::Write as usize,
                    is_shared: true,
                    memory_attribute: region.memory_attribute(),
                    owner: None,
                },
                true,
                true,
            )
            .unwrap_or_else(|error| panic!("Failed to map HHDM memory area: {}", error));
    }
    root_page_table
        .map_memory_area(heap_map, true, true)
        .map_err(|e| panic!("Failed to map heap memory area: {}", e))
        .unwrap();
    drop(root_page_table);
    task.data_size.store(kernel_area.end + 1, Ordering::SeqCst);

    /* Stack page */
    task.allocate_pages(
        KERNEL_VM_STACK_START,
        KERNEL_VM_STACK_SIZE / PAGE_SIZE,
        VirtualMemoryPermission::Read as usize | VirtualMemoryPermission::Write as usize,
    )
    .unwrap_or_else(|e| panic!("Failed to allocate kernel stack pages: {}", e));
    task.stack_size
        .fetch_add(KERNEL_VM_STACK_SIZE, Ordering::SeqCst);

    crate::arch::vm::setup_trampoline_for_user(&task.vm_manager);

    setup_trampoline_for_task_kstack_window(task)
        .map_err(|e| panic!("Failed to setup task kstack window: {}", e))
        .unwrap();
}

// --------------------
// Kernel stack window allocator (shared kernel PT)
// --------------------

struct KernelKstackAllocator {
    slots: alloc::vec::Vec<bool>,
    used_slots: usize,
    limit: usize,
}

impl KernelKstackAllocator {
    fn new() -> Self {
        Self {
            slots: alloc::vec::Vec::new(),
            used_slots: 0,
            limit: crate::sched::task_capacity::default_limits(crate::mem::pmm::stats().0)
                .stack_bytes
                / TASK_KERNEL_STACK_SIZE,
        }
    }

    fn alloc_slot(&mut self) -> Option<(usize, usize, usize)> {
        if self.used_slots >= self.limit {
            return None;
        }
        let idx = match self.slots.iter().position(|used| !*used) {
            Some(idx) => idx,
            None => {
                let idx = self.slots.len();
                let growth = (KERNEL_KSTACK_SLOTS - idx).min(64);
                if growth == 0 || self.slots.try_reserve(growth).is_err() {
                    return None;
                }
                self.slots.resize(idx + growth, false);
                idx
            }
        };
        self.slots[idx] = true;
        self.used_slots += 1;
        let base = KERNEL_KSTACK_REGION_START + idx * KERNEL_KSTACK_SLOT_SIZE;
        Some((idx, base, base + KERNEL_KSTACK_SLOT_SIZE))
    }

    fn free_slot(&mut self, idx: usize) {
        if self.slots.get(idx) == Some(&true) {
            self.slots[idx] = false;
            self.used_slots -= 1;
        }
    }

    fn slot_index_for_base(&self, base: usize) -> Option<usize> {
        if base < KERNEL_KSTACK_REGION_START || base > KERNEL_KSTACK_REGION_END {
            return None;
        }
        let off = base - KERNEL_KSTACK_REGION_START;
        if off % KERNEL_KSTACK_SLOT_SIZE != 0 {
            return None;
        }
        Some(off / KERNEL_KSTACK_SLOT_SIZE)
    }
}

static KSTACK_ALLOC_ONCE: Once<IrqSpinLock<KernelKstackAllocator>> = Once::new();

fn kstack_alloc() -> &'static IrqSpinLock<KernelKstackAllocator> {
    KSTACK_ALLOC_ONCE.call_once(|| IrqSpinLock::new(KernelKstackAllocator::new()))
}

// Both capacity control and stack allocation take the stack lock before the
// task-pool lock. Publication never drops Task handles under the pool lock.
pub(crate) fn with_kstack_capacity<R>(snapshot: impl FnOnce(usize, usize) -> R) -> R {
    let allocator = kstack_alloc().lock();
    snapshot(allocator.limit, allocator.used_slots)
}

pub(crate) fn configure_kstack_capacity(
    limit: usize,
    commit: impl FnOnce() -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let mut allocator = kstack_alloc().lock();
    if limit == 0 || limit > KERNEL_KSTACK_SLOTS || limit < allocator.used_slots {
        return Err("kernel stack capacity is below live usage or outside virtual space");
    }
    commit()?;
    allocator.limit = limit;
    Ok(())
}

/// Map the task's kernel stack physical pages into the shared kernel PT at a unique high VA window.
/// Adds an unmapped guard page at the bottom of the window.
#[allow(static_mut_refs)]
#[cfg(not(feature = "hosted"))]
pub fn setup_trampoline_for_task_kstack_window(task: &Task) -> Result<(), &'static str> {
    // Hold this lock through the shared page-table update so concurrent slots
    // cannot allocate competing intermediate tables for the same parent PTE.
    let mut allocator = kstack_alloc().lock();
    let (slot_idx, base, _top) = match allocator.alloc_slot() {
        Some(slot) => slot,
        None => {
            // Do not fail a clone while a retired task is the sole owner of a
            // reclaimable stack slot. Drop the allocator lock before reaping:
            // Task::drop tears down its kstack window and takes this lock.
            drop(allocator);
            let _ = crate::sched::scheduler::get_task_pool().reclaim_retired_tasks_now();
            allocator = kstack_alloc().lock();
            allocator
                .alloc_slot()
                .ok_or("No free kernel stack window slots")?
        }
    };

    // Virtual window (skip guard page at the bottom)
    let vaddr_start = base + crate::environment::PAGE_SIZE;
    let vaddr_end = vaddr_start + TASK_KERNEL_STACK_SIZE - 1;

    let result = (|| {
        // Physical (identity) address range of the task's kernel stack.
        let km_area = task.get_kernel_stack_memory_area_paddr();
        let paddr_start = km_area.start;
        let paddr_end = km_area.end;
        let stack_size = paddr_end
            .checked_add(1)
            .and_then(|end| end.checked_sub(paddr_start))
            .ok_or("Kernel stack memory area is invalid")?;
        if paddr_start % PAGE_SIZE as u64 != 0 || stack_size % PAGE_SIZE as u64 != 0 {
            return Err("Kernel stack memory area is not page-aligned");
        }

        let mmap = VirtualMemoryMap {
            vmarea: MemoryArea {
                start: vaddr_start,
                end: vaddr_end,
            },
            pmarea: crate::vm::vmem::PhysicalMemoryArea {
                start: paddr_start,
                end: paddr_end,
            },
            vm_start: vaddr_start,
            mapping_origin: crate::vm::vmem::MappingOrigin::new(),
            maximum_permissions: usize::MAX,
            permissions: VirtualMemoryPermission::Read as usize
                | VirtualMemoryPermission::Write as usize,
            is_shared: true,
            memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
            owner: None,
        };

        let kman = get_kernel_vm_manager();
        kman.add_memory_map(mmap.clone())
            .map_err(|_| "Failed to add kernel stack mmap")?;
        let mut root = kman
            .get_root_page_table()
            .ok_or("Kernel root page table not set")?;
        root.map_memory_area(mmap, true, true)
            .map_err(|_| "Failed to map kernel stack window")
    })();

    if let Err(error) = result {
        // Every fallible step after allocation rolls back both VMA/MMU state
        // and the allocator slot. The best-effort cleanup also covers a page
        // table mapper that made a partial mapping before returning an error.
        let kman = get_kernel_vm_manager();
        if let Some(mut root) = kman.get_root_page_table() {
            root.unmap_range(vaddr_start, vaddr_end);
        }
        let mut vaddr = vaddr_start;
        while vaddr <= vaddr_end {
            let _ = kman.remove_memory_map_by_addr(vaddr);
            vaddr += PAGE_SIZE;
        }
        allocator.free_slot(slot_idx);
        return Err(error);
    }

    // Record base for later SP and teardown
    task.set_kernel_stack_window_base(Some((slot_idx, base)));
    drop(allocator);

    // Update the task's kernel context SP to point into the high-VA window.
    // After boot, tasks are scheduled via `switch_to` which restores KernelContext.sp.
    // If we keep SP pointing to the raw allocated stack pointer, AArch64 can fault at
    // exception entry (SP_EL1) and the kernel may also miss the intended trampoline-managed
    // stack window. The window top is page-aligned, so stack alignment is also guaranteed.
    let stack_top = (base + crate::environment::PAGE_SIZE + TASK_KERNEL_STACK_SIZE) as u64;
    let tf_size = core::mem::size_of::<crate::arch::Trapframe>() as u64;
    let tf_align = core::mem::align_of::<crate::arch::Trapframe>() as u64;
    debug_assert!(tf_align.is_power_of_two());
    let sp = (stack_top - tf_size) & !(tf_align - 1);
    task.with_kernel_context(|kctx| {
        kctx.set_sp(sp);
    });

    #[cfg(any(debug_assertions, test))]
    crate::println!(
        "Mapped kernel stack window for Task (allocating): slot {} {:#x} - {:#x}",
        slot_idx,
        base,
        base + KERNEL_KSTACK_SLOT_SIZE - 1
    );

    // NOTE: vcpu.sp (user sp) is set separately; this is kernel SP for `switch_to`/traps.

    // Debug verification in test / debug builds: ensure guard page is unmapped
    #[cfg(any(debug_assertions, test))]
    {
        if verify_task_kernel_stack_guard(task) {
            println!("Kernel stack guard OK (slot {})", slot_idx);
        } else {
            println!(
                "WARN: Kernel stack guard mapping anomaly (slot {})",
                slot_idx
            );
        }
    }
    Ok(())
}

/// Unmap and free the task's kernel stack window from the shared kernel PT.
#[allow(static_mut_refs)]
#[cfg(not(feature = "hosted"))]
pub fn teardown_trampoline_for_task_kstack_window(task: &mut Task) {
    if let Some((slot_idx, base)) = task.get_kernel_stack_window_base() {
        let mut allocator = kstack_alloc().lock();
        let vstart = base + crate::environment::PAGE_SIZE;
        let vend = vstart + TASK_KERNEL_STACK_SIZE - 1;

        // Remove from kernel VM manager and unmap pages
        let kman = get_kernel_vm_manager();
        if let Some(mut root) = kman.get_root_page_table() {
            root.unmap_range(vstart, vend);
        }
        // Best-effort remove VMA entries
        let mut v = vstart;
        while v <= vend {
            let _ = kman.remove_memory_map_by_addr(v);
            v += PAGE_SIZE;
        }
        // Free slot
        allocator.free_slot(slot_idx);
        task.set_kernel_stack_window_base(None);
    }
}

/// Verify that a task's kernel stack guard page is unmapped and stack pages are mapped.
/// Returns true if the guard page has no associated memory map and a sample stack address is mapped.
#[cfg(not(feature = "hosted"))]
pub fn verify_task_kernel_stack_guard(task: &Task) -> bool {
    let (slot_idx, base) = match task.get_kernel_stack_window_base() {
        Some(v) => v,
        None => return false,
    };
    let guard_start = base;
    let guard_sample = guard_start; // Any address in guard page
    let stack_first = base + PAGE_SIZE; // First mapped byte of stack window
    let stack_sample = stack_first + (PAGE_SIZE / 2); // Sample inside first page

    let kman = get_kernel_vm_manager();
    let guard_map = kman.search_memory_map(guard_sample);
    let stack_map = kman.search_memory_map(stack_sample);

    let guard_ok = guard_map.is_none();
    let stack_ok = stack_map
        .map(|m| m.vmarea.start <= stack_sample && stack_sample <= m.vmarea.end)
        .unwrap_or(false);

    if !(guard_ok && stack_ok) {
        println!(
            "[verify_kstack_guard] slot {} guard_ok={} stack_ok={} guard_map_start={:?}",
            slot_idx,
            guard_ok,
            stack_ok,
            guard_map.map(|m| m.vmarea.start)
        );
    }
    guard_ok && stack_ok
}

pub(crate) const DEFAULT_USER_STACK_BYTES: usize = 1024 * 1024;

#[cfg(feature = "hosted")]
pub(crate) use crate::hosted::executable_page_size as execution_page_size;

#[cfg(not(feature = "hosted"))]
pub(crate) const fn execution_page_size() -> usize {
    PAGE_SIZE
}

pub fn setup_user_stack(task: &Task) -> Result<(usize, usize), &'static str> {
    setup_user_stack_with_size(task, DEFAULT_USER_STACK_BYTES)
}

pub(crate) fn setup_user_stack_with_size(
    task: &Task,
    minimum_bytes: usize,
) -> Result<(usize, usize), &'static str> {
    let page_size = execution_page_size();
    let size = minimum_bytes
        .max(DEFAULT_USER_STACK_BYTES)
        .checked_next_multiple_of(page_size)
        .ok_or("User stack size overflow")?;
    let stack_base = USER_STACK_END
        .checked_sub(size)
        .ok_or("User stack base underflow")?;
    let guard_base = stack_base
        .checked_sub(page_size)
        .ok_or("User stack guard underflow")?;
    let num_of_stack_page = size / PAGE_SIZE;
    task.allocate_stack_pages(stack_base, num_of_stack_page)
        .map_err(|_| "Failed to allocate user stack pages")?;
    /* Guard page */
    task.allocate_guard_pages(guard_base, page_size / PAGE_SIZE)
        .map_err(|_| "Failed to allocate guard page")?;

    Ok((stack_base, USER_STACK_END))
}

static TRAMPOLINE_TRAP_VECTOR: Once<usize> = Once::new();
// Per-CPU trampoline Arch address. Written once at CPU bring-up and read on
// every context switch, so it is a plain per-CPU atomic rather than a shared
// IRQ spin lock. A shared IRQ spin lock here serialized every context switch across all CPUs
// and could deadlock the whole machine if a holder panicked or stalled.
static TRAMPOLINE_ARCH: [core::sync::atomic::AtomicUsize; MAX_NUM_CPUS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; MAX_NUM_CPUS];

pub fn set_trampoline_trap_vector(trap_vector: usize) {
    TRAMPOLINE_TRAP_VECTOR.call_once(|| trap_vector);
}

pub fn get_trampoline_trap_vector() -> usize {
    *TRAMPOLINE_TRAP_VECTOR
        .get()
        .expect("Trampoline is not initialized")
}

pub fn get_guest_trapvector_trampoline() -> usize {
    let trampoline_base = get_trampoline_trap_vector();
    let user_entry = crate::arch::get_user_trapvector_paddr();
    let guest_entry = crate::arch::get_guest_trapvector_paddr();
    let offset = guest_entry.wrapping_sub(user_entry);
    trampoline_base.wrapping_add(offset)
}

pub fn set_trampoline_arch(cpu_id: usize, arch: usize) {
    TRAMPOLINE_ARCH[cpu_id].store(arch, core::sync::atomic::Ordering::Release);
}

pub fn get_trampoline_arch(cpu_id: usize) -> usize {
    let arch = TRAMPOLINE_ARCH[cpu_id].load(core::sync::atomic::Ordering::Acquire);
    if arch == 0 {
        panic!("Trampoline is not initialized for cpu {}", cpu_id);
    }
    arch
}

#[cfg(not(feature = "hosted"))]
pub fn switch_to_kernel_vm() {
    let manager = get_kernel_vm_manager();
    let root_page_table = manager
        .get_root_page_table()
        .expect("Root page table is not set");
    set_trapvector(get_kernel_trapvector_paddr());
    root_page_table.switch();
}

#[cfg(not(feature = "hosted"))]
pub fn switch_to_user_vm(cpu: &mut Arch) {
    let cpu_id = cpu.get_cpuid();
    let task = current_task(cpu_id).expect("No current task found");
    let manager = &task.vm_manager;
    let root_page_table = manager
        .get_root_page_table()
        .expect("Root page table is not set");
    set_trapvector(get_trampoline_trap_vector());
    root_page_table.switch();
}

fn phys_align_down(addr: u64, align: u64) -> u64 {
    addr & !(align - 1)
}
fn phys_align_up(addr: u64, align: u64) -> u64 {
    addr.checked_add(align - 1)
        .expect("physical alignment overflows")
        & !(align - 1)
}

#[cfg(test)]
mod stack_capacity_tests {
    use super::*;

    #[test_case]
    fn stack_windows_grow_lazily_and_reuse_slots_within_the_live_budget() {
        let limit = KERNEL_KSTACK_SLOTS.min(1500);
        let mut allocator = KernelKstackAllocator {
            slots: alloc::vec::Vec::new(),
            used_slots: 0,
            limit,
        };
        assert!(allocator.slots.is_empty());
        for expected in 0..limit {
            let (slot, base, top) = allocator.alloc_slot().unwrap();
            assert_eq!(slot, expected);
            assert_eq!(allocator.slot_index_for_base(base), Some(slot));
            assert!(base >= KERNEL_KSTACK_REGION_START);
            assert!(top - 1 <= KERNEL_KSTACK_REGION_END);
            assert_eq!(top - base, KERNEL_KSTACK_SLOT_SIZE);
        }
        assert!(allocator.alloc_slot().is_none());
        assert_eq!(allocator.used_slots, limit);
        allocator.free_slot(0);
        allocator.free_slot(0);
        assert_eq!(allocator.used_slots, limit - 1);
        assert_eq!(allocator.alloc_slot().unwrap().0, 0);
        assert!(allocator.alloc_slot().is_none());
    }
}

/// Map the page a linked application access faulted on.
///
/// A linked application has no separate address space, so its demand faults reach
/// the kernel trap handler. Returns `false` when the address is not covered by
/// an application mapping that permits `op`.
#[cfg(feature = "unikernel")]
pub(crate) fn resolve_linked_application_fault(
    vaddr: usize,
    op: crate::object::capability::memory_mapping::AccessOp,
) -> bool {
    let Some(task) = crate::task::mytask() else {
        return false;
    };
    if !task.uses_direct_kernel_buffers() || vaddr >= crate::environment::USER_LOWER_CANONICAL_END {
        return false;
    }
    task.vm_manager.search_memory_map(vaddr).is_some()
        && task
            .vm_manager
            .lazy_map_page_with(crate::object::capability::memory_mapping::AccessKind {
                op,
                vaddr,
                size: None,
            })
            .is_ok()
}
