//! Guest MMU management for RISC-V H-extension

use super::csr::write_hgatp;
use crate::environment::MAX_NUM_CPUS;
use crate::sync::{IrqRwSpinLock, Once};
use alloc::vec::Vec;
use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering, fence};
use hashbrown::HashMap;

use crate::arch::riscv::instruction::sbi::remote_hfence_gvma_all_harts;
use crate::arch::vm::mmu::{PageTable, PageTableEntry};
use crate::mem::page::{allocate_raw_pages, allocate_raw_pages_aligned, free_raw_pages};
use crate::vm::addr::{phys_to_virt, virt_to_phys};

const PAGE_SIZE: usize = 4096;
const STAGE2_ROOT_SIZE: usize = 16384;
const STAGE2_PPN_MASK: u64 = 0x0fff_ffff_ffff;
const HGATP_VMID_SHIFT: u32 = 44;
const HGATP_VMID_MASK: u64 = 0x3fff;
pub const STAGE2_MAX_PAGE_LEVEL: usize = 3;

static STAGE2_ROOTS: Once<IrqRwSpinLock<HashMap<u16, usize>>> = Once::new();
static STAGE2_TABLES: Once<IrqRwSpinLock<HashMap<u16, Vec<usize>>>> = Once::new();

fn get_stage2_roots() -> &'static IrqRwSpinLock<HashMap<u16, usize>> {
    STAGE2_ROOTS.call_once(|| IrqRwSpinLock::new(HashMap::new()))
}

fn get_stage2_tables() -> &'static IrqRwSpinLock<HashMap<u16, Vec<usize>>> {
    STAGE2_TABLES.call_once(|| IrqRwSpinLock::new(HashMap::new()))
}

pub fn alloc_vmid() -> u16 {
    static VMID_COUNTER: core::sync::atomic::AtomicU16 = core::sync::atomic::AtomicU16::new(1);
    // The counter wraps, so skip what a VM still holds.
    loop {
        let vmid = VMID_COUNTER.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        if vmid != 0 && !get_stage2_roots().read().contains_key(&vmid) {
            return vmid;
        }
    }
}

pub fn init_stage2(vmid: u16) -> Result<(), &'static str> {
    let root = allocate_stage2_root();
    if root.is_null() {
        return Err("Failed to allocate Stage2 root");
    }
    get_stage2_roots().write().insert(vmid, root as usize);
    get_stage2_tables().write().insert(vmid, Vec::new());
    Ok(())
}

pub fn free_stage2(vmid: u16) {
    if let Some(tables) = get_stage2_tables().write().remove(&vmid) {
        for addr in tables {
            // SAFETY: Stage-2 teardown has retired this VM's translation context
            // and removed these owned one-page tables from its registry.
            unsafe { free_raw_pages(addr as *mut crate::mem::page::Page, 1) };
        }
    }
    if let Some(root) = get_stage2_roots().write().remove(&vmid) {
        // SAFETY: The retired root is no longer registered; this is its original
        // PMM pointer and the page count used by allocate_stage2_root.
        unsafe {
            free_raw_pages(
                root as *mut crate::mem::page::Page,
                STAGE2_ROOT_SIZE / PAGE_SIZE,
            )
        };
    }
}

pub fn get_stage2_root(vmid: u16) -> Option<*mut Stage2PageTable> {
    get_stage2_roots()
        .read()
        .get(&vmid)
        .map(|&addr| addr as *mut Stage2PageTable)
}

#[repr(align(16384))]
#[derive(Debug)]
pub struct Stage2PageTable {
    pub entries: [PageTableEntry; 2048],
}

impl Stage2PageTable {
    pub const fn new() -> Self {
        Stage2PageTable {
            entries: [PageTableEntry::new(); 2048],
        }
    }
}

impl Default for Stage2PageTable {
    fn default() -> Self {
        Self::new()
    }
}

fn allocate_stage2_root() -> *mut Stage2PageTable {
    let ptr = allocate_raw_pages_aligned(STAGE2_ROOT_SIZE / PAGE_SIZE, STAGE2_ROOT_SIZE);
    if ptr.is_null() {
        return ptr as *mut Stage2PageTable;
    }
    ptr as *mut Stage2PageTable
}

fn allocate_stage2_table(vmid: u16) -> *mut PageTable {
    let ptr = allocate_raw_pages(1) as *mut PageTable;
    if ptr.is_null() {
        return ptr;
    }
    if let Some(vec) = get_stage2_tables().write().get_mut(&vmid) {
        vec.push(ptr as usize);
    }
    ptr
}

/// Discards the G-stage translations of all VMs on this hart.
fn hfence_gvma_all() {
    // SAFETY: the fence only discards cached translations.
    unsafe { asm!("hfence.gvma zero, zero", options(nostack)) };
}

/// Discards the VS-stage translations of the VMID in `hgatp` on this hart.
/// Have the current hart see what other harts stored to instruction memory.
pub(super) fn fence_i() {
    // SAFETY: this only orders instruction fetches after stores.
    unsafe { core::arch::asm!("fence.i", options(nostack)) };
}

pub(super) fn hfence_vvma_all() {
    // SAFETY: the fence only discards cached translations.
    unsafe { asm!("hfence.vvma zero, zero", options(nostack)) };
}

pub fn read_hgatp() -> u64 {
    let val: u64;
    unsafe {
        asm!("csrr {0}, hgatp", out(reg) val);
    }
    val
}

pub fn verify_hgatp_stage2(expected_pagetable: &Stage2PageTable, vmid: u16) {
    let hgatp = read_hgatp();
    let expected_ppn = virt_to_phys(expected_pagetable as *const _ as usize) >> 12;
    let actual_ppn = hgatp & STAGE2_PPN_MASK;
    let actual_vmid = (hgatp >> 44) & 0xffff;

    crate::println!(
        "[verify_hgatp_stage2] expected_ppn={:#x} actual_ppn={:#x} vmid={}",
        expected_ppn,
        actual_ppn,
        actual_vmid
    );
}

/// Where a vCPU ran last, which decides whether a hart may keep what its TLB
/// holds when the vCPU enters again.
///
/// A hart keeps translations only while one vCPU uses it. This makes no demands
/// on VMIDs: they may be reused, and may be wider than what the hart implements.
pub struct TranslationOwner {
    /// Identifies the vCPU; never reused.
    id: u64,
    hart: Option<usize>,
}

impl TranslationOwner {
    pub fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            hart: None,
        }
    }

    /// Makes the vCPU the owner of the TLB of `hart`, which must be the current
    /// one. Returns whether it has been all along: no other vCPU ran on the
    /// hart meanwhile, and this one ran nowhere else, where fences it executed
    /// would not have reached the hart.
    fn claim(&mut self, hart: usize) -> bool {
        static OWNERS: [AtomicU64; MAX_NUM_CPUS] = [const { AtomicU64::new(0) }; MAX_NUM_CPUS];
        let unchanged = OWNERS[hart].swap(self.id, Ordering::Relaxed) == self.id;
        self.hart.replace(hart) == Some(hart) && unchanged
    }
}

/// Loads a VM's stage-2 table into `hgatp` for a vCPU about to run on `hart`,
/// the current one, and discards translations that may not be the vCPU's.
pub fn load_guest_root_stage2(
    pagetable: &Stage2PageTable,
    vmid: u16,
    owner: &mut TranslationOwner,
    hart: usize,
) {
    let ppn = virt_to_phys(pagetable as *const _ as usize) >> 12;
    let vmid = vmid as u64 & HGATP_VMID_MASK;
    write_hgatp((9u64 << 60) | (vmid << HGATP_VMID_SHIFT) | (ppn as u64));
    // With VMID 0, the one hgatp holds while no guest is loaded, the write also
    // changed the translation mode of a VMID. That needs a fence as well.
    let vmid = (read_hgatp() >> HGATP_VMID_SHIFT) & HGATP_VMID_MASK;
    if !owner.claim(hart) || vmid == 0 {
        hfence_gvma_all();
        // Guests may use an ASID differently on each vCPU.
        hfence_vvma_all();
        // It may have run FENCE.I elsewhere.
        fence_i();
    }
}

pub fn walk_stage2(
    pagetable: &mut Stage2PageTable,
    gpa: usize,
    vmid: u16,
) -> Option<*mut PageTableEntry> {
    walk_stage2_to_level(pagetable, gpa, 0, vmid)
}

/// Walks the Stage-2 page-table hierarchy to `target_level`.
///
/// Intermediate tables are allocated when missing. This allows callers to
/// request either a base-page PTE or a higher-level huge-page PTE.
fn walk_stage2_to_level(
    pagetable: &mut Stage2PageTable,
    gpa: usize,
    target_level: usize,
    vmid: u16,
) -> Option<*mut PageTableEntry> {
    let mut current_table = pagetable.entries.as_mut_ptr();

    let vpn3 = (gpa >> 39) & 0x7ff;
    let pte = unsafe { &mut *current_table.add(vpn3) };

    // crate::println!(
    //     "[walk_stage2] L3 vpn={} pte={:#x} valid={}",
    //     vpn3,
    //     pte.entry,
    //     pte.is_valid()
    // );

    if target_level == 3 {
        return Some(pte as *mut PageTableEntry);
    }

    if pte.is_valid() {
        if pte.is_leaf() {
            return None;
        }
    } else {
        let new_table = allocate_stage2_table(vmid);
        if new_table.is_null() {
            return None;
        }
        pte.set_ppn(virt_to_phys(new_table as usize) >> 12);
        // Other harts may walk the table as soon as it is linked.
        fence(Ordering::Release);
        pte.validate();
    }
    current_table = phys_to_virt(pte.get_ppn() << 12) as *mut PageTableEntry;

    for level in ((target_level + 1)..=2).rev() {
        let vpn = (gpa >> (12 + 9 * level)) & 0x1ff;
        let pte = unsafe { &mut *current_table.add(vpn) };

        // crate::println!(
        //     "[walk_stage2] L{} vpn={} pte={:#x} valid={}",
        //     level,
        //     vpn,
        //     pte.entry,
        //     pte.is_valid()
        // );

        if pte.is_valid() {
            if pte.is_leaf() {
                return None;
            }
        } else {
            let new_table = allocate_stage2_table(vmid);
            if new_table.is_null() {
                return None;
            }
            pte.set_ppn(virt_to_phys(new_table as usize) >> 12);
            // Other harts may walk the table as soon as it is linked.
            fence(Ordering::Release);
            pte.validate();
        }
        current_table = phys_to_virt(pte.get_ppn() << 12) as *mut PageTableEntry;
    }

    let vpn = (gpa >> (12 + 9 * target_level)) & 0x1ff;
    let final_pte = unsafe { current_table.add(vpn) };
    // crate::println!(
    //     "[walk_stage2] L0 vpn={} pte={:#x}",
    //     vpn,
    //     unsafe { *final_pte }.entry
    // );
    Some(final_pte)
}

pub fn map_stage2_page_new(
    pagetable: &mut Stage2PageTable,
    gpa: u64,
    hpa: u64,
    writable: bool,
    vmid: u16,
) -> Result<(), &'static str> {
    map_stage2_page_at_level(pagetable, gpa, hpa, writable, vmid, 0)
}

/// Maps a Stage-2 guest physical address to a host physical address at `level`.
///
/// Higher levels create huge-page mappings while level 0 preserves the existing
/// 4 KiB mapping behavior. Intermediate tables are allocated as needed.
pub fn map_stage2_page_at_level(
    pagetable: &mut Stage2PageTable,
    gpa: u64,
    hpa: u64,
    writable: bool,
    vmid: u16,
    level: usize,
) -> Result<(), &'static str> {
    if level > STAGE2_MAX_PAGE_LEVEL {
        return Err("invalid stage2 page level");
    }
    let page_size = 1usize << (12 + 9 * level);
    let gpa = gpa as usize & !(page_size - 1);
    let hpa = hpa as usize & !(page_size - 1);

    let pte = walk_stage2_to_level(pagetable, gpa, level, vmid).ok_or("walk failed")?;

    // A leaf with R, X and U set. A and D are set as well, because the hart may
    // fault instead of setting them itself.
    const VALID: u64 = 1 << 0;
    const WRITABLE_DIRTY: u64 = 1 << 2 | 1 << 7;
    const LEAF: u64 = VALID | 1 << 1 | 1 << 3 | 1 << 4 | 1 << 6;
    // Keep only the 44-bit PPN field accepted by Sv48x4 Stage-2 PTEs.
    let ppn = ((hpa >> 12) as u64) & STAGE2_PPN_MASK;
    let new = ppn << 10 | LEAF | if writable { WRITABLE_DIRTY } else { 0 };

    // SAFETY: the walk returned an entry of this VM's table, and the caller
    // holds the VM's lock. Harts may walk the table at any time, so the entry
    // changes in one store.
    let old = unsafe {
        if (*pte).is_valid() && !(*pte).is_leaf() {
            return Err("Cannot replace existing stage2 page table with a leaf");
        }
        let entry = core::ptr::addr_of_mut!((*pte).entry) as *mut u64;
        let old = core::ptr::read_volatile(entry);
        core::ptr::write_volatile(entry, new);
        old
    };

    if old & VALID == 0 {
        // Nothing to discard. If the hart cached the invalid entry, the guest
        // faults once more and gets here with an unchanged entry.
    } else if old == new {
        hfence_gvma_all();
    } else {
        // Other vCPUs may be running with the old entry.
        fence(Ordering::SeqCst);
        remote_hfence_gvma_all_harts()
            .unwrap_or_else(|error| panic!("SBI remote HFENCE.GVMA failed: {:?}", error));
    }
    Ok(())
}

/// Removes the guest pages of `[gpa, gpa + size)` and discards their cached
/// translations on every CPU. The caller holds the VM's lock.
///
/// Tables stay linked, as other CPUs may be walking them.
pub fn unmap_stage2_range(pagetable: &mut Stage2PageTable, gpa: u64, size: u64) {
    let end = gpa.saturating_add(size);
    let root = pagetable.entries.as_mut_ptr();
    if clear_stage2_leaves(root, STAGE2_MAX_PAGE_LEVEL, 0, gpa, end) {
        fence(Ordering::SeqCst);
        remote_hfence_gvma_all_harts()
            .unwrap_or_else(|error| panic!("SBI remote HFENCE.GVMA failed: {:?}", error));
    }
}

/// Clears the leaves of one table, which starts at guest address `base`, that
/// map part of `[start, end)`. Returns whether there were any.
fn clear_stage2_leaves(
    table: *mut PageTableEntry,
    level: usize,
    base: u64,
    start: u64,
    end: u64,
) -> bool {
    let shift = 12 + 9 * level;
    let entries = if level == STAGE2_MAX_PAGE_LEVEL {
        2048
    } else {
        512
    };
    let first = start.saturating_sub(base) >> shift;
    let last = end
        .saturating_sub(base)
        .div_ceil(1 << shift)
        .min(entries as u64);
    let mut cleared = false;
    for index in first..last {
        // SAFETY: the index is within the table, which the VM's lock protects.
        let pte = unsafe { &mut *table.add(index as usize) };
        if !pte.is_valid() {
            continue;
        }
        if pte.is_leaf() {
            // SAFETY: an exclusive, aligned entry. Harts may walk it at any
            // time, so it changes in one store.
            unsafe { core::ptr::write_volatile(&mut pte.entry, 0) };
            cleared = true;
        } else {
            let next = phys_to_virt(pte.get_ppn() << 12) as *mut PageTableEntry;
            let base = base + (index << shift);
            cleared |= clear_stage2_leaves(next, level - 1, base, start, end);
        }
    }
    cleared
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn test_clear_stage2_leaves_clears_only_the_range() {
        const PAGE: u64 = PAGE_SIZE as u64;
        let vmid = alloc_vmid();
        init_stage2(vmid).unwrap();
        // SAFETY: this test owns the tables, and no vCPU uses them.
        let root = unsafe { &mut *get_stage2_root(vmid).unwrap() };
        // The pages cross into another last-level table.
        let start = 0x4000_0000 + 510 * PAGE;
        let pages = [0, 1, 2, 3, 4].map(|page| start + page * PAGE);
        let far = start + (1 << 32);
        for gpa in pages.into_iter().chain([far]) {
            map_stage2_page_new(root, gpa, gpa + 0x1000_0000, true, vmid).unwrap();
        }
        let tables = || get_stage2_tables().read()[&vmid].len();
        let before = tables();

        let table = root.entries.as_mut_ptr();
        let clear = |start, end| clear_stage2_leaves(table, STAGE2_MAX_PAGE_LEVEL, 0, start, end);
        assert!(clear(pages[1], pages[4]));
        assert!(!clear(pages[1], pages[4]));
        assert!(!clear(1 << 34, 1 << 35));
        assert!(clear(far, u64::MAX));
        assert_eq!(tables(), before);

        let mut valid = |gpa: u64| {
            // SAFETY: the walk returns an entry of the live tables above.
            unsafe { (*walk_stage2(root, gpa as usize, vmid).unwrap()).is_valid() }
        };
        assert_eq!(pages.map(&mut valid), [true, false, false, false, true]);
        assert!(!valid(far));
        free_stage2(vmid);
    }

    #[test_case]
    fn test_translation_owner_notices_other_vcpus_and_harts() {
        // Harts past the test machine's, which no vCPU claims.
        let (a, b) = (MAX_NUM_CPUS - 1, MAX_NUM_CPUS - 2);
        let mut first = TranslationOwner::new();
        let mut second = TranslationOwner::new();

        assert!(!first.claim(a));
        assert!(first.claim(a));
        // Another vCPU used the hart meanwhile.
        assert!(!second.claim(a));
        assert!(!first.claim(a));
        // The vCPU itself ran elsewhere meanwhile.
        assert!(!first.claim(b));
        assert!(!first.claim(a));
        assert!(first.claim(a));
    }
}
