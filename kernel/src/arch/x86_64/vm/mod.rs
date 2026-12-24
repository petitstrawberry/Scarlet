//! Virtual memory for x86-64.
//!
//! Each address space has its own root table. The lower half belongs to the
//! user program. The upper half is the kernel's: every root holds the same 256
//! second-level tables there, which the kernel's address space creates before
//! any other exists. A change in the kernel's address space is thus a change in
//! all, and the upper half cannot be changed through any other.
//!
//! The kernel runs on its own root, not on the one of the running task. It
//! reaches user memory through the direct map. See [`shootdown`] for why.

pub mod mmu;
pub(super) mod shootdown;

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

use hashbrown::HashMap;
use mmu::PageTable;

use super::registers::{read_cr3, write_cr3};
use crate::mem::page::{Page, allocate_raw_pages, free_raw_pages};
use crate::sync::{IrqRwSpinLock, IrqSpinLock, IrqSpinLockGuard, Once};
use crate::vm::manager::VirtualMemoryManager;
use crate::vm::vmem::{MemoryAttribute, VirtualMemoryMap};

/// Software identifiers of address spaces. The CPU does not see them.
const NUM_OF_ASID: usize = 1 << 16;

static ASID_BITMAP: Once<IrqRwSpinLock<Box<[u64]>>> = Once::new();
/// All tables of each address space, the root first. The kernel's second-level
/// tables are in the kernel's list only.
static PAGE_TABLES: Once<IrqRwSpinLock<HashMap<u16, Vec<usize>>>> = Once::new();
static PAGE_TABLE_LOCKS: [IrqSpinLock<()>; NUM_OF_ASID] =
    [const { IrqSpinLock::new(()) }; NUM_OF_ASID];

/// The first address space allocated is the kernel's; 0 until then.
static KERNEL_ASID: AtomicU16 = AtomicU16::new(0);
static KERNEL_CR3: AtomicUsize = AtomicUsize::new(0);

/// The last address of the lower canonical half.
const USER_HALF_END: usize = (1 << 47) - 1;

/// Whether `address` is in the kernel's half, or not an address at all.
#[inline]
pub const fn is_kernel_address(address: usize) -> bool {
    address > USER_HALF_END
}

fn is_kernel_asid(asid: u16) -> bool {
    asid == KERNEL_ASID.load(Ordering::Acquire)
}

/// Record the loaded page table as the one the kernel runs on.
pub fn save_kernel_page_table() {
    shootdown::join_kernel_table(super::get_cpu().cpu_id);
    KERNEL_CR3.store(read_cr3(), Ordering::Release);
}

/// Load the kernel's page table on an application processor.
pub fn switch_to_kernel_page_table() {
    shootdown::join_kernel_table(super::get_cpu().cpu_id);
    load_kernel_cr3();
    // The bootloader's translations need not equal the kernel's.
    shootdown::flush_local();
}

#[inline]
fn load_kernel_cr3() {
    let cr3 = KERNEL_CR3.load(Ordering::Acquire);
    debug_assert!(cr3 != 0, "kernel page table not initialized");
    // SAFETY: the kernel's page table maps all kernel code, data and stacks.
    unsafe { write_cr3(cr3) };
}

/// Exclusive access to the page tables of one address space.
///
/// Operations on the kernel's half through another address space than the
/// kernel's succeed without effect: what they would map is there already.
pub struct RootPageTableGuard {
    asid: u16,
    table: *mut PageTable,
    _guard: IrqSpinLockGuard<'static, ()>,
}

impl RootPageTableGuard {
    fn table(&self) -> &PageTable {
        // SAFETY: the registry owns the root, and `_guard` prevents teardown.
        unsafe { &*self.table }
    }

    fn table_mut(&mut self) -> &mut PageTable {
        // SAFETY: `_guard` is the only lock of this hierarchy. Other CPUs only
        // walk it in hardware.
        unsafe { &mut *self.table }
    }

    fn owns(&self, vaddr: usize) -> bool {
        !is_kernel_address(vaddr) || is_kernel_asid(self.asid)
    }

    /// Value of CR3 that selects this address space.
    pub(super) fn cr3(&self) -> usize {
        self.table().cr3()
    }

    pub(crate) fn switch(&self) {
        self.table().switch();
    }

    pub(crate) fn map_memory_area(
        &mut self,
        mmap: VirtualMemoryMap,
        _accessed: bool,
        _dirty: bool,
    ) -> Result<(), &'static str> {
        if !self.owns(mmap.vmarea.start) {
            return Ok(());
        }
        let asid = self.asid;
        self.table_mut().map_memory_area(asid, &mmap)
    }

    /// Change the memory type of an existing mapping.
    pub(crate) fn retag_memory_area(&mut self, mmap: VirtualMemoryMap) -> Result<(), &'static str> {
        if !self.owns(mmap.vmarea.start) {
            return Ok(());
        }
        let asid = self.asid;
        self.table_mut().retag_memory_area(asid, &mmap)
    }

    /// Map a single 4 KiB page. `flags` decide who may access it.
    pub(crate) fn map(
        &mut self,
        vaddr: usize,
        paddr: u64,
        flags: usize,
        memory_attribute: MemoryAttribute,
        _accessed: bool,
        _dirty: bool,
    ) {
        if !self.owns(vaddr) {
            return;
        }
        let asid = self.asid;
        self.table_mut()
            .map(asid, vaddr, paddr, flags, memory_attribute);
    }

    /// The physical address of `vaddr`. A user address space does not answer
    /// for the kernel's half, although its tables lead there.
    pub(crate) fn translate(&mut self, vaddr: usize) -> Option<u64> {
        if !self.owns(vaddr) {
            return None;
        }
        self.table_mut().translate(vaddr)
    }

    /// Unmap `vaddr_start..=vaddr_end`.
    pub(crate) fn unmap_range(&mut self, vaddr_start: usize, vaddr_end: usize) {
        if !self.owns(vaddr_start) {
            return;
        }
        let asid = self.asid;
        let vaddr_end = if is_kernel_asid(asid) {
            vaddr_end
        } else {
            vaddr_end.min(USER_HALF_END)
        };
        self.table_mut().unmap_range(asid, vaddr_start, vaddr_end);
    }

    /// Drop every user mapping.
    pub(crate) fn unmap_all(&mut self) {
        self.unmap_all_no_flush();
        shootdown::synchronize(self.asid);
    }

    /// Drop every user mapping without an invalidation: the caller must call
    /// [`flush_all_tlb`] before the address space runs again.
    pub(crate) fn unmap_all_no_flush(&mut self) {
        self.table_mut().clear_user_half();
    }
}

fn asid_bitmap() -> &'static IrqRwSpinLock<Box<[u64]>> {
    ASID_BITMAP.call_once(|| {
        let mut words = vec![0u64; NUM_OF_ASID / 64].into_boxed_slice();
        words[0] = 1; // 0 means "no address space"
        IrqRwSpinLock::new(words)
    })
}

fn page_tables() -> &'static IrqRwSpinLock<HashMap<u16, Vec<usize>>> {
    PAGE_TABLES.call_once(|| IrqRwSpinLock::new(HashMap::new()))
}

fn new_pagetable() -> *mut PageTable {
    let table = allocate_raw_pages(1) as *mut PageTable;
    assert!(!table.is_null(), "Failed to allocate a new page table");
    table
}

/// Allocate a table that is freed together with `asid`.
///
/// # Safety
/// The caller must hold the [`RootPageTableGuard`] of `asid` until it has
/// linked the table into that hierarchy.
unsafe fn new_raw_pagetable(asid: u16) -> *mut PageTable {
    let table = new_pagetable();
    page_tables()
        .write()
        .get_mut(&asid)
        .unwrap_or_else(|| panic!("ASID {} not found in page tables", asid))
        .push(table as usize);
    table
}

pub fn alloc_virtual_address_space() -> u16 {
    let mut bitmap = asid_bitmap().write();
    let (word, bits) = bitmap
        .iter_mut()
        .enumerate()
        .find(|(_, bits)| **bits != u64::MAX)
        .expect("No available address space");
    let bit = (!*bits).trailing_zeros() as usize;
    *bits |= 1 << bit;
    let asid = (word * 64 + bit) as u16;

    let root = new_pagetable();
    let mut tables = vec![root as usize];
    let mut registry = page_tables().write();
    let kernel = KERNEL_ASID.load(Ordering::Acquire);
    if kernel == 0 {
        // SAFETY: nothing else refers to the new root.
        unsafe { &mut *root }.fill_kernel_half(|| {
            let table = new_pagetable();
            tables.push(table as usize);
            table
        });
        KERNEL_ASID.store(asid, Ordering::Release);
    } else {
        let kernel_root = registry[&kernel][0] as *const PageTable;
        // SAFETY: the root slots of the kernel half never change, and nothing
        // else refers to the new root.
        unsafe { (*root).share_kernel_half(&*kernel_root) };
    }
    registry.insert(asid, tables);
    asid
}

pub fn free_virtual_address_space(asid: u16) {
    assert!(
        !is_kernel_asid(asid),
        "the kernel's address space is permanent"
    );
    let _guard = PAGE_TABLE_LOCKS[asid as usize].lock();
    let mut bitmap = asid_bitmap().write();
    let (word, bit) = (asid as usize / 64, asid as usize % 64);
    assert!(
        bitmap[word] & 1 << bit != 0,
        "ASID {} is already free",
        asid
    );
    // After this, no CPU has the root loaded.
    shootdown::synchronize(asid);
    if let Some(tables) = page_tables().write().remove(&asid) {
        for table in tables {
            // SAFETY: each table is one page from `new_pagetable`, and no CPU
            // walks this hierarchy any more.
            unsafe { free_raw_pages(table as *mut Page, 1) };
        }
    }
    bitmap[word] &= !(1 << bit);
}

pub fn is_asid_used(asid: u16) -> bool {
    let (word, bit) = (asid as usize / 64, asid as usize % 64);
    asid_bitmap().read()[word] & 1 << bit != 0
}

pub fn get_root_pagetable(asid: u16) -> Option<RootPageTableGuard> {
    let guard = PAGE_TABLE_LOCKS[asid as usize].lock();
    let table = *page_tables().read().get(&asid)?.first()? as *mut PageTable;
    Some(RootPageTableGuard {
        asid,
        table,
        _guard: guard,
    })
}

/// Publish the values the scheduler hands back to [`super::set_trapvector`]
/// and [`super::set_arch`]. There is no trampoline: the entry code and the
/// per-CPU state are mapped in every address space.
pub fn setup_trampoline_for_kernel(_manager: &VirtualMemoryManager) {
    crate::vm::set_trampoline_trap_vector(super::get_user_trapvector_paddr());
    register_trampoline_for_ap();
}

pub fn setup_trampoline_for_user(_manager: &VirtualMemoryManager) {}

pub fn register_trampoline_for_ap() {
    let cpu = super::get_cpu();
    crate::vm::set_trampoline_arch(cpu.cpu_id, cpu as *const _ as usize);
}

/// Make sure that no CPU uses an old translation of `asid`.
pub fn flush_all_tlb(asid: u16) {
    shootdown::synchronize(asid);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::vmem::VirtualMemoryPermission;

    #[test_case]
    fn address_spaces_share_the_kernel_half_only() {
        let first = alloc_virtual_address_space();
        let second = alloc_virtual_address_space();
        let kernel_symbol = flush_all_tlb as *const () as usize;
        let permissions =
            VirtualMemoryPermission::Read as usize | VirtualMemoryPermission::User as usize;
        {
            let mut root = get_root_pagetable(first).unwrap();
            root.map(
                0x10000,
                0x1234_5000,
                permissions,
                MemoryAttribute::Normal,
                true,
                true,
            );
            assert_eq!(root.translate(0x10abc), Some(0x1234_5abc));
            assert_eq!(root.translate(kernel_symbol), None);
            let kernel = root.table_mut().translate(kernel_symbol);
            assert_eq!(
                kernel,
                Some(crate::vm::addr::kernel_virt_to_phys(kernel_symbol))
            );
            // Neither remapping nor clearing reaches the kernel's half.
            root.map(
                kernel_symbol,
                0x1234_5000,
                permissions,
                MemoryAttribute::Normal,
                true,
                true,
            );
            root.unmap_range(kernel_symbol, kernel_symbol);
            // This also has to finish soon, and accept any end.
            root.unmap_range(0x1000, kernel_symbol | 0xfff);
            assert_eq!(root.translate(0x10abc), None);
            root.unmap_range(0x7fff_ffff_f000, 0x8000_0000_0fff);
            root.unmap_all();
            assert_eq!(root.translate(0x10abc), None);
            assert_eq!(root.table_mut().translate(kernel_symbol), kernel);
        }
        assert_eq!(get_root_pagetable(second).unwrap().translate(0x10abc), None);
        free_virtual_address_space(first);
        free_virtual_address_space(second);
        assert!(!is_asid_used(first));
    }
}
