//! AArch64 virtual memory management
//!
//! Virtual memory management for AArch64 architecture with 4-level page tables.

pub(crate) mod hw_asid;
pub mod mmu;

extern crate alloc;

use crate::sync::{IrqRwSpinLock, IrqSpinLock, IrqSpinLockGuard, Once};
use alloc::vec::Vec;
use alloc::{boxed::Box, vec};
use core::sync::atomic::{AtomicU64, Ordering};
use hashbrown::HashMap;
use mmu::PageTable;
#[cfg(test)]
use mmu::PageTableEntry;

use crate::mem::page::{allocate_raw_pages, free_raw_pages};

use crate::arch::Arch;
use crate::arch::get_cpu;
use crate::arch::get_user_trapvector_paddr;
use crate::environment::{KERNEL_KSTACK_REGION_END, KERNEL_KSTACK_REGION_START, TRAMPOLINE_VA_END};
use crate::println;
use crate::vm::addr::kernel_virt_to_phys;
use crate::vm::manager::VirtualMemoryManager;
use crate::vm::vmem::{MemoryArea, MemoryAttribute, VirtualMemoryMap, VirtualMemoryPermission};

static KERNEL_TTBR0: AtomicU64 = AtomicU64::new(0);
static KERNEL_TTBR1: AtomicU64 = AtomicU64::new(0);

pub fn save_kernel_page_table() {
    let ttbr0: u64;
    let ttbr1: u64;
    unsafe {
        core::arch::asm!(
            "mrs {}, ttbr0_el1",
            "mrs {}, ttbr1_el1",
            out(reg) ttbr0,
            out(reg) ttbr1,
        );
    }
    KERNEL_TTBR0.store(ttbr0, Ordering::Release);
    KERNEL_TTBR1.store(ttbr1, Ordering::Release);
    // The kernel's translation regimes keep their own ASID.
    hw_asid::exclude((ttbr0 >> 48) as u16);
    hw_asid::exclude((ttbr1 >> 48) as u16);
    get_cpu().set_kernel_ttbr0(ttbr0);
}

pub fn sync_saved_kernel_ttbr0_for_current_cpu() {
    let ttbr0 = KERNEL_TTBR0.load(Ordering::Acquire);
    assert!(ttbr0 != 0, "kernel TTBR0 not initialized");
    get_cpu().set_kernel_ttbr0(ttbr0);
}

pub fn switch_to_kernel_page_table() {
    let ttbr0 = KERNEL_TTBR0.load(Ordering::Acquire);
    let ttbr1 = KERNEL_TTBR1.load(Ordering::Acquire);
    assert!(ttbr0 != 0, "kernel page table not initialized");
    assert!(ttbr1 != 0, "kernel TTBR1 not initialized");
    mmu::sync_el1_translation_registers_if_needed();
    unsafe {
        core::arch::asm!(
            "dsb sy",
            "msr ttbr0_el1, {}",
            "msr ttbr1_el1, {}",
            "isb",
            "tlbi vmalle1",
            "dsb sy",
            "isb",
            in(reg) ttbr0,
            in(reg) ttbr1,
        );
    }
}

unsafe extern "C" {
    static __TRAMPOLINE_START: usize;
    static __TRAMPOLINE_END: usize;
}

const NUM_OF_ASID: usize = u16::MAX as usize + 1; // Maximum ASID value
static ASID_BITMAP_TABLES: Once<IrqRwSpinLock<Box<[u64]>>> = Once::new();

static PAGE_TABLE_LOCKS: [IrqSpinLock<()>; NUM_OF_ASID] =
    [const { IrqSpinLock::new(()) }; NUM_OF_ASID];
const NO_LOCK_OWNER: u64 = u64::MAX;
// Slots hold the owner biased by one, so "no owner" is zero and the table
// occupies .bss instead of 512 KiB of the image.
static PAGE_TABLE_LOCK_OWNERS: [AtomicU64; NUM_OF_ASID] =
    [const { AtomicU64::new(lock_owner_slot(NO_LOCK_OWNER)) }; NUM_OF_ASID];

const fn lock_owner_slot(owner: u64) -> u64 {
    owner.wrapping_add(1)
}

const fn lock_owner_from_slot(slot: u64) -> u64 {
    slot.wrapping_sub(1)
}

struct PageTableLockGuard {
    asid: u16,
    owner_cpu: u64,
    guard: Option<IrqSpinLockGuard<'static, ()>>,
}

impl Drop for PageTableLockGuard {
    fn drop(&mut self) {
        let owner_after_release = match PAGE_TABLE_LOCK_OWNERS[self.asid as usize].compare_exchange(
            lock_owner_slot(self.owner_cpu),
            lock_owner_slot(NO_LOCK_OWNER),
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => NO_LOCK_OWNER,
            Err(slot) => lock_owner_from_slot(slot),
        };
        drop(self.guard.take());
        crate::breadcrumb::drop(
            crate::breadcrumb::PT_LOCK_RELEASED,
            self.asid as u64,
            owner_after_release,
        );
    }
}

#[inline(always)]
fn page_table_lock_owner(asid: u16) -> u64 {
    lock_owner_from_slot(PAGE_TABLE_LOCK_OWNERS[asid as usize].load(Ordering::SeqCst))
}

#[inline(always)]
fn lock_page_table(asid: u16) -> PageTableLockGuard {
    let owner_cpu = get_cpu().get_cpuid() as u64;
    let lock = &PAGE_TABLE_LOCKS[asid as usize];
    let guard = match lock.try_lock() {
        Some(guard) => guard,
        None => {
            crate::breadcrumb::drop(
                crate::breadcrumb::PT_LOCK_WAIT,
                asid as u64,
                page_table_lock_owner(asid),
            );
            lock.lock()
        }
    };
    PAGE_TABLE_LOCK_OWNERS[asid as usize].store(lock_owner_slot(owner_cpu), Ordering::SeqCst);
    crate::breadcrumb::drop(crate::breadcrumb::PT_LOCK_DONE, asid as u64, owner_cpu);
    PageTableLockGuard {
        asid,
        owner_cpu,
        guard: Some(guard),
    }
}

/// Exclusive access to one ASID's stage-1 page-table hierarchy.
pub struct RootPageTableGuard {
    asid: u16,
    table: *mut PageTable,
    _guard: PageTableLockGuard,
}

impl RootPageTableGuard {
    fn table(&self) -> &PageTable {
        // SAFETY: the ASID registry owns the root while `_guard` prevents teardown.
        unsafe { &*self.table }
    }

    fn table_mut(&mut self) -> &mut PageTable {
        // SAFETY: `_guard` is the unique lock for this ASID's complete hierarchy.
        unsafe { &mut *self.table }
    }

    #[cfg(test)]
    /// Returns the root page-table address for diagnostics.
    ///
    /// # Returns
    ///
    /// The virtual address of the guarded root page table.
    pub(crate) fn root_address(&self) -> usize {
        self.table as usize
    }

    pub(crate) fn switch(&self) {
        self.table().switch(self.asid);
    }

    pub(crate) fn switch_ttbr1(&self) {
        self.table().switch_ttbr1(self.asid);
    }

    pub(crate) fn get_val_for_ttbr(&self) -> u64 {
        self.table().get_val_for_ttbr(self.asid)
    }

    pub(crate) fn map_memory_area(
        &mut self,
        mmap: VirtualMemoryMap,
        accessed: bool,
        dirty: bool,
    ) -> Result<(), &'static str> {
        let asid = self.asid;
        self.table_mut()
            .map_memory_area(asid, mmap, accessed, dirty)
    }

    pub(crate) fn map_direct_map_memory_area(
        &mut self,
        mmap: VirtualMemoryMap,
    ) -> Result<(), &'static str> {
        let asid = self.asid;
        self.table_mut().map_direct_map_memory_area(asid, mmap)
    }

    pub(crate) fn retag_memory_area(&mut self, mmap: VirtualMemoryMap) -> Result<(), &'static str> {
        let asid = self.asid;
        self.table_mut().retag_memory_area(asid, mmap)
    }

    /// Maps a single 4 KiB page in this address space.
    ///
    /// # Arguments
    ///
    /// * `vaddr` - Virtual address to map.
    /// * `paddr` - Physical address to map.
    /// * `flags` - Requested virtual-memory permissions.
    /// * `memory_attribute` - Cacheability or device attribute for the leaf descriptor.
    /// * `user` - Whether to set the accessed state for the mapping.
    /// * `write` - Whether to set the dirty state for the mapping.
    pub(crate) fn map(
        &mut self,
        vaddr: usize,
        paddr: u64,
        flags: usize,
        memory_attribute: MemoryAttribute,
        user: bool,
        write: bool,
    ) {
        let asid = self.asid;
        self.table_mut()
            .map(asid, vaddr, paddr, flags, memory_attribute, user, write);
    }

    pub(crate) fn leaf_entry_bits(&mut self, vaddr: usize) -> Option<u64> {
        let asid = self.asid;
        self.table_mut()
            .walk(vaddr, false, asid)
            .map(|entry| entry.entry & 0xfff)
    }

    /// Translates a virtual address through this guarded page-table hierarchy.
    ///
    /// # Arguments
    ///
    /// * `vaddr` - Virtual address to translate.
    ///
    /// # Returns
    ///
    /// The physical address when a valid leaf translation exists, or `None` when
    /// the address is unmapped.
    pub(crate) fn translate(&mut self, vaddr: usize) -> Option<u64> {
        self.table_mut().translate(vaddr)
    }

    pub(crate) fn unmap_range(&mut self, vaddr_start: usize, vaddr_end: usize) {
        let asid = self.asid;
        self.table_mut().unmap_range(asid, vaddr_start, vaddr_end);
    }

    pub(crate) fn unmap_all(&mut self) {
        let asid = self.asid;
        self.table_mut().unmap_all(asid);
    }

    /// Clear all root-level entries without flushing the TLB.
    ///
    /// Intended for batched page-table rebuilds (e.g. `exec`) where the caller
    /// will issue a single broadcast TLBI after all new mappings are installed.
    /// The caller **must** call [`flush_all_tlb`] or equivalent before the
    /// address space becomes visible to any PE.
    pub(crate) fn unmap_all_no_flush(&mut self) {
        self.table_mut().unmap_all_no_flush();
    }

    #[cfg(test)]
    pub(crate) fn walk_to_level(
        &mut self,
        vaddr: usize,
        level: usize,
        alloc: bool,
    ) -> Option<&mut PageTableEntry> {
        let asid = self.asid;
        self.table_mut().walk_to_level(vaddr, level, alloc, asid)
    }
}

fn get_asid_tables() -> &'static IrqRwSpinLock<Box<[u64]>> {
    ASID_BITMAP_TABLES.call_once(|| {
        // Directly allocate on heap to avoid stack overflow
        let mut tables = alloc::vec![0u64; NUM_OF_ASID / 64].into_boxed_slice();
        tables[0] = 1; // Mark the first ASID as used to avoid returning 0, which is reserved
        IrqRwSpinLock::new(tables)
    })
}

static PAGE_TABLES: Once<IrqRwSpinLock<HashMap<u16, Vec<usize>>>> = Once::new();

fn get_page_tables() -> &'static IrqRwSpinLock<HashMap<u16, Vec<usize>>> {
    PAGE_TABLES.call_once(|| IrqRwSpinLock::new(HashMap::new()))
}

fn new_pagetable() -> *mut PageTable {
    let ptr = allocate_raw_pages(1) as *mut PageTable;
    if ptr.is_null() {
        panic!("Failed to allocate a new page table");
    }
    unsafe {
        core::ptr::write_bytes(ptr as *mut u8, 0, core::mem::size_of::<PageTable>());
        crate::arch::aarch64::clean_dcache_to_poc_range(
            ptr as usize,
            crate::environment::PAGE_SIZE,
        );
        ptr
    }
}

fn free_pagetable(ptr: *mut PageTable) {
    if !ptr.is_null() {
        // SAFETY: Page-table teardown owns this retired table allocated by
        // new_pagetable as exactly one PMM page.
        unsafe { crate::mem::page::free_raw_pages(ptr as *mut crate::mem::page::Page, 1) };
    }
}

/// Allocates a new raw page table for the given ASID.
///
/// # Arguments
/// * `asid` - The Address Space ID (ASID) for which the page table is allocated.
///
/// # Returns
/// A raw pointer to the newly allocated page table.
///
/// # Safety
///
/// The caller must hold the [`RootPageTableGuard`] for `asid` until the returned
/// table has been published into that guarded hierarchy.
///
#[allow(static_mut_refs)]
unsafe fn new_raw_pagetable(asid: u16) -> *mut PageTable {
    crate::breadcrumb::drop(crate::breadcrumb::PT_ALLOC_BEGIN, asid as u64, 0);
    let ptr = new_pagetable();
    crate::breadcrumb::drop(crate::breadcrumb::PT_ALLOC_DONE, asid as u64, ptr as u64);

    crate::breadcrumb::drop(
        crate::breadcrumb::PT_REGISTRY_WAIT,
        asid as u64,
        get_page_tables().writer_count() as u64,
    );
    let mut page_tables = get_page_tables().write();
    crate::breadcrumb::drop(
        crate::breadcrumb::PT_REGISTRY_HELD,
        asid as u64,
        get_cpu().get_cpuid() as u64,
    );
    match page_tables.get_mut(&asid) {
        Some(vec) => vec.push(ptr as usize),
        None => {
            panic!("ASID {} not found in page tables", asid);
        }
    }
    crate::breadcrumb::drop(crate::breadcrumb::PT_REGISTRY_DONE, asid as u64, ptr as u64);
    drop(page_tables);
    crate::breadcrumb::drop(
        crate::breadcrumb::PT_REGISTRY_RELEASED,
        asid as u64,
        get_cpu().get_cpuid() as u64,
    );

    ptr
}

pub fn alloc_virtual_address_space() -> u16 {
    // Allocate the root page table before taking any registry lock, so PMM
    // contention cannot stall asid_table/PAGE_TABLES readers (same discipline
    // as free_virtual_address_space).
    let root_pagetable_ptr = new_pagetable();
    if root_pagetable_ptr.is_null() {
        panic!("Failed to allocate a new root page table");
    }
    crate::breadcrumb::drop(
        crate::breadcrumb::PT_ASID_WRITE_WAIT,
        NO_LOCK_OWNER,
        get_asid_tables().writer_count() as u64,
    );
    let mut asid_table = get_asid_tables().write();
    let owner_cpu = get_cpu().get_cpuid() as u64;
    crate::breadcrumb::drop(crate::breadcrumb::PT_ASID_WRITE_HELD, owner_cpu, 0);
    for word_idx in 0..(NUM_OF_ASID / 64) {
        let word = asid_table[word_idx];
        if word != u64::MAX {
            let bit_pos = (!word).trailing_zeros() as usize;
            asid_table[word_idx] |= 1 << bit_pos;
            let asid = (word_idx * 64 + bit_pos) as u16;
            crate::breadcrumb::drop(
                crate::breadcrumb::PT_REGISTRY_WAIT,
                asid as u64,
                get_page_tables().writer_count() as u64,
            );
            let mut page_tables = get_page_tables().write();
            crate::breadcrumb::drop(crate::breadcrumb::PT_REGISTRY_HELD, asid as u64, owner_cpu);
            page_tables.insert(asid, vec![root_pagetable_ptr as usize]);
            crate::breadcrumb::drop(
                crate::breadcrumb::PT_REGISTRY_DONE,
                asid as u64,
                root_pagetable_ptr as u64,
            );
            drop(page_tables);
            crate::breadcrumb::drop(
                crate::breadcrumb::PT_REGISTRY_RELEASED,
                asid as u64,
                owner_cpu,
            );
            drop(asid_table);
            crate::breadcrumb::drop(
                crate::breadcrumb::PT_ASID_WRITE_RELEASED,
                asid as u64,
                owner_cpu,
            );
            return asid;
        }
    }
    drop(asid_table);
    crate::breadcrumb::drop(
        crate::breadcrumb::PT_ASID_WRITE_RELEASED,
        NO_LOCK_OWNER,
        owner_cpu,
    );
    // No free ASID: reclaim the wasted page table.
    free_pagetable(root_pagetable_ptr);
    panic!("No available root page table");
}

pub fn free_virtual_address_space(asid: u16) {
    let asid = asid as usize;
    if asid >= NUM_OF_ASID {
        panic!("Invalid ASID: {}", asid);
    }
    let _page_table_guard = lock_page_table(asid as u16);
    let bit_pos = asid % 64;
    let word_idx = asid / 64;
    // Invalidate stale translations on every PE before this ASID can return to
    // the allocator. A local `vmalle1` during a later context switch cannot
    // remove entries cached by other CPUs under the recycled ASID.
    crate::breadcrumb::drop(crate::breadcrumb::PT_TLBI_BEGIN, 0, asid as u64);
    mmu::invalidate_stage1_translations_inner_shareable();
    crate::breadcrumb::drop(crate::breadcrumb::PT_TLBI_DONE, 0, asid as u64);
    // No CPU holds its translations any more: its hardware ASID is free.
    hw_asid::release(asid as u16);
    // PMM frees must happen AFTER dropping PAGE_TABLES/asid_table locks:
    // holding PAGE_TABLES.write() across free_pagetable()->PMM blocks every
    // get_root_pagetable() reader (setup_task_cpu_state) when PMM is contended.
    let tables_to_free: Vec<usize> = {
        crate::breadcrumb::drop(
            crate::breadcrumb::PT_ASID_WRITE_WAIT,
            asid as u64,
            get_asid_tables().writer_count() as u64,
        );
        let mut asid_table = get_asid_tables().write();
        let owner_cpu = get_cpu().get_cpuid() as u64;
        crate::breadcrumb::drop(
            crate::breadcrumb::PT_ASID_WRITE_HELD,
            asid as u64,
            owner_cpu,
        );
        if asid_table[word_idx] & (1 << bit_pos) == 0 {
            panic!("ASID {} is already free", asid);
        }
        crate::breadcrumb::drop(
            crate::breadcrumb::PT_REGISTRY_WAIT,
            asid as u64,
            get_page_tables().writer_count() as u64,
        );
        let mut page_tables = get_page_tables().write();
        crate::breadcrumb::drop(crate::breadcrumb::PT_REGISTRY_HELD, asid as u64, owner_cpu);
        let tables = page_tables.remove(&(asid as u16)).unwrap_or_default();
        drop(page_tables);
        crate::breadcrumb::drop(
            crate::breadcrumb::PT_REGISTRY_RELEASED,
            asid as u64,
            owner_cpu,
        );
        asid_table[word_idx] &= !(1 << bit_pos);
        drop(asid_table);
        crate::breadcrumb::drop(
            crate::breadcrumb::PT_ASID_WRITE_RELEASED,
            asid as u64,
            owner_cpu,
        );
        tables
    };
    for addr in tables_to_free {
        free_pagetable(addr as *mut PageTable);
    }
}

pub fn is_asid_used(asid: u16) -> bool {
    let asid = asid as usize;
    if asid < NUM_OF_ASID {
        let word_idx = asid / 64;
        let bit_pos = asid % 64;
        let asid_table = get_asid_tables().read();
        (asid_table[word_idx] & (1 << bit_pos)) != 0
    } else {
        false
    }
}

fn get_root_pagetable_ptr(asid: u16) -> Option<*mut PageTable> {
    crate::breadcrumb::drop(
        crate::breadcrumb::PT_ASID_READ_WAIT,
        asid as u64,
        get_asid_tables().writer_count() as u64,
    );
    let is_used = is_asid_used(asid);
    crate::breadcrumb::drop(
        crate::breadcrumb::PT_ASID_READ_DONE,
        asid as u64,
        is_used as u64,
    );
    if is_used {
        crate::breadcrumb::drop(
            crate::breadcrumb::PT_REGISTRY_READ_WAIT,
            asid as u64,
            get_page_tables().writer_count() as u64,
        );
        let page_tables = get_page_tables().read();
        let root = page_tables.get(&asid).map(|vec| vec[0] as *mut PageTable);
        drop(page_tables);
        crate::breadcrumb::drop(
            crate::breadcrumb::PT_REGISTRY_READ_DONE,
            asid as u64,
            root.map_or(0, |ptr| ptr as u64),
        );
        root
    } else {
        None
    }
}

pub fn get_root_pagetable(asid: u16) -> Option<RootPageTableGuard> {
    let guard = lock_page_table(asid);
    let addr = get_root_pagetable_ptr(asid)?;
    if addr.is_null() {
        None
    } else {
        Some(RootPageTableGuard {
            asid,
            table: addr,
            _guard: guard,
        })
    }
}

fn setup_trampoline_at_end(manager: &VirtualMemoryManager, trampoline_vaddr_end: usize) {
    let trampoline_start =
        kernel_virt_to_phys(unsafe { &__TRAMPOLINE_START as *const usize as usize });
    let trampoline_end =
        kernel_virt_to_phys(unsafe { &__TRAMPOLINE_END as *const usize as usize }) - 1;
    let trampoline_size = usize::try_from(trampoline_end - trampoline_start)
        .expect("trampoline offset exceeds address width");

    let arch = get_cpu().as_paddr_cpu();
    let trampoline_vaddr_start = trampoline_vaddr_end - trampoline_size;

    let trap_entry_paddr = kernel_virt_to_phys(get_user_trapvector_paddr());
    let arch_paddr = kernel_virt_to_phys(arch as *const Arch as usize);
    let trap_entry_offset = usize::try_from(trap_entry_paddr - trampoline_start)
        .expect("trampoline offset exceeds address width");
    let arch_offset = usize::try_from(arch_paddr - trampoline_start)
        .expect("trampoline offset exceeds address width");

    let trap_entry_vaddr = trampoline_vaddr_start + trap_entry_offset;
    let arch_vaddr = trampoline_vaddr_start + arch_offset;

    #[cfg(any(debug_assertions, test))]
    {
        println!(
            "Trampoline space planned  : {:#x} - {:#x}",
            trampoline_vaddr_start, trampoline_vaddr_end
        );
        println!(
            "  Trampoline paddr        : {:#x} - {:#x}",
            trampoline_start, trampoline_end
        );
        println!("  Trap entry paddr        : {:#x}", trap_entry_paddr);
        println!("  Arch paddr              : {:#x}", arch_paddr);
        println!("  Trap entry vaddr        : {:#x}", trap_entry_vaddr);
        println!("  Arch vaddr              : {:#x}", arch_vaddr);
    }

    let trampoline_map = VirtualMemoryMap {
        vmarea: MemoryArea {
            start: trampoline_vaddr_start,
            end: trampoline_vaddr_end,
        },
        pmarea: crate::vm::vmem::PhysicalMemoryArea {
            start: trampoline_start,
            end: trampoline_end,
        },
        vm_start: trampoline_vaddr_start,
        mapping_origin: crate::vm::vmem::MappingOrigin::new(),
        maximum_permissions: usize::MAX,
        permissions: VirtualMemoryPermission::Read as usize
            | VirtualMemoryPermission::Write as usize
            | VirtualMemoryPermission::Execute as usize,
        is_shared: true,
        memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
        owner: None,
    };

    if let Err(e) = manager.add_memory_map(trampoline_map.clone()) {
        #[cfg(any(debug_assertions, test))]
        {
            println!("[vm] add trampoline map failed: {}", e);
            if let Some(m) = manager.search_memory_map(trampoline_vaddr_start) {
                println!(
                    "[vm] map@trampoline_start: {:#x}-{:#x}",
                    m.vmarea.start, m.vmarea.end
                );
            } else {
                println!("[vm] map@trampoline_start: <none>");
            }
            if let Some(m) = manager.search_memory_map(trampoline_vaddr_end) {
                println!(
                    "[vm] map@trampoline_end  : {:#x}-{:#x}",
                    m.vmarea.start, m.vmarea.end
                );
            } else {
                println!("[vm] map@trampoline_end  : <none>");
            }
            manager.with_memmaps(|mm| {
                println!("[vm] current VMA count   : {}", mm.len());
                for (_k, m) in mm.iter() {
                    println!("[vm]   VMA {:#x}-{:#x}", m.vmarea.start, m.vmarea.end);
                }
            });
        }
        panic!("Failed to add trampoline memory map: {}", e);
    }

    manager
        .get_root_page_table()
        .unwrap()
        .map_memory_area(trampoline_map, true, true)
        .map_err(|e| panic!("Failed to map trampoline memory area: {}", e))
        .unwrap();

    crate::vm::set_trampoline_trap_vector(trap_entry_vaddr);
    crate::vm::set_trampoline_arch(arch.get_cpuid(), arch_vaddr);
}

pub fn setup_trampoline_for_kernel(manager: &VirtualMemoryManager) {
    #[cfg(any(debug_assertions, test))]
    fn log_early_console_pte(stage: &str, manager: &VirtualMemoryManager) {
        let console_vaddr = crate::earlyfb::console_lock_addr();
        let leaf = manager
            .get_root_page_table()
            .and_then(|mut root| root.leaf_entry_bits(console_vaddr));

        match leaf {
            Some(bits) => crate::println!(
                "[vm] {} EARLY_CONSOLE leaf bits: {:#x} (va={:#x})",
                stage,
                bits,
                console_vaddr
            ),
            None => crate::println!(
                "[vm] {} EARLY_CONSOLE leaf missing (va={:#x})",
                stage,
                console_vaddr
            ),
        }
    }

    setup_trampoline_at_end(manager, TRAMPOLINE_VA_END);

    // Sanity check: the per-task kernel stack windows are part of the same high-VA
    // (trampoline-managed) TTBR1 address space.
    #[cfg(any(debug_assertions, test))]
    {
        crate::println!(
            "[vm] aarch64 high-va(kstack) region: {:#x}-{:#x}",
            KERNEL_KSTACK_REGION_START,
            KERNEL_KSTACK_REGION_END
        );
        debug_assert!(KERNEL_KSTACK_REGION_START <= KERNEL_KSTACK_REGION_END);
        debug_assert!(KERNEL_KSTACK_REGION_END < TRAMPOLINE_VA_END);
    }

    // Keep TTBR1 fixed to the kernel page table (trampoline/high-VA live there).
    #[cfg(any(debug_assertions, test))]
    crate::println!("[vm] setup_trampoline_for_kernel: switch_ttbr1...");
    #[cfg(any(debug_assertions, test))]
    log_early_console_pte("pre-switch", manager);
    mmu::sync_el1_translation_registers_if_needed();
    manager
        .get_root_page_table()
        .expect("Kernel root page table not set")
        .switch_ttbr1();
    #[cfg(any(debug_assertions, test))]
    log_early_console_pte("post-switch", manager);
    #[cfg(any(debug_assertions, test))]
    crate::println!("[vm] setup_trampoline_for_kernel: switch_ttbr1 ok");
}

/// AArch64: trampoline/high-VA live in the fixed TTBR1 kernel mapping.
/// Per-task TTBR0 page tables should not pre-map the trampoline.
pub fn setup_trampoline_for_user(_manager: &VirtualMemoryManager) {}

/// Issue a single inner-shareable broadcast TLB invalidation for the current
/// EL1 stage-1 translations.
///
/// This is the counterpart to `RootPageTableGuard::unmap_all_no_flush`:
/// batched page-table rebuild callers (e.g. `exec`) clear the old address
/// space without flushing, install fresh mappings, then call this once to
/// publish the entire set of changes to all PEs.
pub fn flush_all_tlb() {
    mmu::invalidate_stage1_translations_inner_shareable();
}

pub fn register_trampoline_for_ap() {
    let trampoline_start =
        kernel_virt_to_phys(unsafe { &__TRAMPOLINE_START as *const usize as usize });
    let trampoline_end =
        kernel_virt_to_phys(unsafe { &__TRAMPOLINE_END as *const usize as usize }) - 1;
    let trampoline_size = usize::try_from(trampoline_end - trampoline_start)
        .expect("trampoline offset exceeds address width");

    let arch = get_cpu().as_paddr_cpu();
    let trampoline_vaddr_start = TRAMPOLINE_VA_END - trampoline_size;
    let arch_paddr = kernel_virt_to_phys(arch as *const Arch as usize);
    let arch_offset = usize::try_from(arch_paddr - trampoline_start)
        .expect("trampoline offset exceeds address width");
    let arch_vaddr = trampoline_vaddr_start + arch_offset;

    crate::vm::set_trampoline_arch(arch.get_cpuid(), arch_vaddr);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn test_get_page_table() {
        let asid = alloc_virtual_address_space();
        let root = get_root_pagetable(asid).expect("root page table not found");
        assert_ne!(root.root_address(), 0);
        drop(root);
        free_virtual_address_space(asid);
    }

    #[test_case]
    fn test_page_table_lock_owner_tracks_guard_lifetime() {
        let asid = alloc_virtual_address_space();
        assert_eq!(page_table_lock_owner(asid), NO_LOCK_OWNER);

        let guard = lock_page_table(asid);
        assert_eq!(page_table_lock_owner(asid), get_cpu().get_cpuid() as u64);
        drop(guard);

        assert_eq!(page_table_lock_owner(asid), NO_LOCK_OWNER);
        free_virtual_address_space(asid);
    }

    #[test_case]
    fn test_get_root_page_table_idx() {
        let asid = alloc_virtual_address_space();
        let root_page_table_idx = get_root_pagetable(asid as u16);
        assert!(root_page_table_idx.is_some());
        drop(root_page_table_idx);
        free_virtual_address_space(asid);
    }

    #[test_case]
    fn test_alloc_virtual_address_space() {
        let asid_0 = alloc_virtual_address_space();
        crate::println!("Allocated ASID: {}", asid_0);
        assert!(is_asid_used(asid_0));
        let asid_1 = alloc_virtual_address_space();
        crate::println!("Allocated ASID: {}", asid_1);
        assert_eq!(asid_1, asid_0 + 1);
        assert!(is_asid_used(asid_1));
        free_virtual_address_space(asid_1);
        assert!(!is_asid_used(asid_1));

        free_virtual_address_space(asid_0);
        assert!(!is_asid_used(asid_0));
    }
}
