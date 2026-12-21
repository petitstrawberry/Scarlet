use core::arch::asm;
use core::sync::atomic::AtomicU64;

use crate::sync::{IrqRwSpinLock, Once};
use alloc::vec::Vec;
use hashbrown::HashMap;

use crate::arch::vm::hw_asid::HardwareIds;
use crate::arch::vm::mmu::{PageTable, PageTableEntry};
use crate::mem::page::{allocate_raw_pages, allocate_raw_pages_aligned, free_raw_pages};
use crate::vm::addr::{phys_to_virt, virt_to_phys};

const PAGE_SIZE: usize = 4096;
const STAGE2_ROOT_SIZE: usize = PAGE_SIZE * 2;
const STAGE2_ROOT_ENTRIES: usize = STAGE2_ROOT_SIZE / core::mem::size_of::<PageTableEntry>();
pub const STAGE2_MAX_PAGE_LEVEL: usize = 2;

/// ARM DDI 0487 stage-2 descriptor bits.
const S2_VALID: u64 = 1 << 0;
const S2_TABLE: u64 = 1 << 1;
const S2_PAGE: u64 = 1 << 1;
const S2_ATTR_SHIFT: u64 = 2;
const S2_AP_SHIFT: u64 = 6;
const S2_SH_SHIFT: u64 = 8;
const S2_AF: u64 = 1 << 10;
const S2_ADDR_SHIFT: u64 = 12;
const S2_PXN: u64 = 1 << 53;
const S2_XN: u64 = 1 << 54;

const S2_ADDR_MASK: u64 = 0x0000_ffff_ffff_f000;
const S2_VTTBR_VMID_SHIFT: u64 = 48;
const S2_VTTBR_VMID_MASK: u64 = 0xff;

const S2_AP_RW: u64 = 0b11 << S2_AP_SHIFT;
const S2_AP_RO: u64 = 0b01 << S2_AP_SHIFT;
const S2_SH_IS: u64 = 0b11 << S2_SH_SHIFT;
const S2_ATTR_NORMAL_WB: u64 = 0b1111 << S2_ATTR_SHIFT;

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

#[repr(align(4096))]
#[derive(Debug)]
pub struct Stage2PageTable {
    pub entries: [PageTableEntry; STAGE2_ROOT_ENTRIES],
}

impl Stage2PageTable {
    pub const fn new() -> Self {
        Stage2PageTable {
            entries: [PageTableEntry::new(); STAGE2_ROOT_ENTRIES],
        }
    }
}

impl Default for Stage2PageTable {
    fn default() -> Self {
        Self::new()
    }
}

fn allocate_stage2_root() -> *mut Stage2PageTable {
    let ptr = allocate_raw_pages_aligned(STAGE2_ROOT_SIZE / PAGE_SIZE, STAGE2_ROOT_SIZE) as *mut u8;
    if !ptr.is_null() {
        // SAFETY: `ptr` points to the freshly allocated stage-2 root pages.
        unsafe {
            core::ptr::write_bytes(ptr, 0, STAGE2_ROOT_SIZE);
        }
        crate::arch::aarch64::clean_dcache_to_poc_range(ptr as usize, STAGE2_ROOT_SIZE);
    }
    ptr as *mut Stage2PageTable
}

fn allocate_stage2_table(vmid: u16) -> *mut PageTable {
    let ptr = allocate_raw_pages(1) as *mut PageTable;
    if ptr.is_null() {
        return ptr;
    }
    // SAFETY: `ptr` points to one freshly allocated page-table page.
    unsafe {
        core::ptr::write_bytes(ptr as *mut u8, 0, PAGE_SIZE);
    }
    crate::arch::aarch64::clean_dcache_to_poc_range(ptr as usize, PAGE_SIZE);
    if let Some(vec) = get_stage2_tables().write().get_mut(&vmid) {
        vec.push(ptr as usize);
    }
    ptr
}

#[inline(always)]
fn table_descriptor(table_pa: u64) -> u64 {
    S2_VALID | S2_TABLE | ((table_pa as u64) & S2_ADDR_MASK)
}

#[inline(always)]
fn stage2_leaf_descriptor(hpa: u64, writable: bool, page_level: usize) -> u64 {
    let block_or_page = if page_level == 0 { S2_PAGE } else { 0 };

    S2_VALID
        | block_or_page
        | S2_ATTR_NORMAL_WB
        | if writable { S2_AP_RW } else { S2_AP_RO }
        | S2_SH_IS
        | S2_AF
        | (hpa & S2_ADDR_MASK)
}

#[inline(always)]
fn stage2_index(gpa: usize, level: usize) -> usize {
    match level {
        1 => (gpa >> 30) & 0x3ff,
        2 => (gpa >> 21) & 0x1ff,
        3 => (gpa >> 12) & 0x1ff,
        _ => unreachable!("invalid stage-2 level"),
    }
}

#[inline(always)]
fn descriptor_output_pa(entry: u64) -> u64 {
    entry & S2_ADDR_MASK
}

static VMIDS: HardwareIds = HardwareIds::new();

/// Install a VM's stage-2 tables on CPU `cpu`. `context` is the VM's place in
/// the hardware VMID space. Its translations stay valid in the TLB from one
/// entry to the next, so nothing is invalidated unless VMIDs are being reused.
pub fn set_guest_root_stage2(pagetable: &Stage2PageTable, cpu: usize, context: &AtomicU64) {
    let vmid = VMIDS.activate(cpu, context, flush_local_all_guests);
    let root_pa = (virt_to_phys(pagetable as *const _ as usize) as u64) & S2_ADDR_MASK;
    let vttbr_el2 = (((vmid as u64) & S2_VTTBR_VMID_MASK) << S2_VTTBR_VMID_SHIFT) | root_pa;

    if super::super::has_el2_monitor() {
        super::nvhe::set_vttbr(vttbr_el2);
        return;
    }

    // SAFETY: writing VTTBR_EL2 is valid while the host kernel executes at EL2
    // in VHE mode, where HCR_EL2.VM is clear.
    unsafe {
        asm!(
            "msr vttbr_el2, {vttbr_el2}",
            "isb",
            vttbr_el2 = in(reg) vttbr_el2,
            options(nostack),
        );
    }
}

/// Invalidate every guest's translations on this CPU.
fn flush_local_all_guests() {
    if super::super::has_el2_monitor() {
        super::nvhe::flush_all_local();
        return;
    }
    // SAFETY: EL1&0 translations belong to guests only; the host runs in the
    // EL2&0 regime.
    unsafe {
        asm!(
            "dsb nshst",
            "tlbi alle1",
            "dsb nsh",
            "isb",
            options(nostack)
        );
    }
}

/// Invalidate the installed VM's translations on this CPU.
pub fn flush_local_stage2_tlb() {
    if super::super::has_el2_monitor() {
        super::nvhe::flush_vm_local();
        return;
    }
    // SAFETY: only drops cached translations of the VMID in VTTBR_EL2.
    unsafe {
        asm!(
            "dsb nshst",
            "tlbi vmalls12e1",
            "dsb nsh",
            "isb",
            options(nostack)
        );
    }
}

pub fn walk_stage2(
    pagetable: &mut Stage2PageTable,
    gpa: usize,
    vmid: u16,
) -> Option<*mut PageTableEntry> {
    walk_stage2_to_level(pagetable, gpa, 0, vmid)
}

fn walk_stage2_to_level(
    pagetable: &mut Stage2PageTable,
    gpa: usize,
    target_page_level: usize,
    vmid: u16,
) -> Option<*mut PageTableEntry> {
    if target_page_level > STAGE2_MAX_PAGE_LEVEL {
        return None;
    }

    let target_table_level = 3 - target_page_level;
    let mut current_table = pagetable as *mut Stage2PageTable as *mut PageTableEntry;

    for level in 1..target_table_level {
        let index = stage2_index(gpa, level);

        // SAFETY: current_table always points to a valid stage-2 page-table page
        // allocated by this module, and index is constrained to 0..512.
        let pte = unsafe { &mut *current_table.add(index) };

        if pte.is_valid() {
            if (pte.entry & (S2_VALID | S2_TABLE)) != (S2_VALID | S2_TABLE) {
                return None;
            }
        } else {
            let new_table = allocate_stage2_table(vmid);
            if new_table.is_null() {
                return None;
            }
            let new_table_pa = virt_to_phys(new_table as usize);
            pte.entry = table_descriptor(new_table_pa);
            crate::arch::aarch64::clean_dcache_to_poc_range(
                (pte as *const PageTableEntry) as usize,
                core::mem::size_of::<PageTableEntry>(),
            );
        }

        current_table = phys_to_virt(descriptor_output_pa(pte.entry)) as *mut PageTableEntry;
    }

    let index = stage2_index(gpa, 3);
    if target_table_level != 3 {
        let index = stage2_index(gpa, target_table_level);
        // SAFETY: current_table points to the requested target table level and
        // index is within the architected range for that level.
        return Some(unsafe { current_table.add(index) });
    }

    // SAFETY: current_table points to the final L3 table and index is within range.
    Some(unsafe { current_table.add(index) })
}

pub fn create_stage2_page_mapping(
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
/// Level 0 maps a 4 KiB page, level 1 maps a 2 MiB block, and level 2 maps a
/// 1 GiB block. Intermediate tables are allocated as needed.
///
/// The VM's tables must be installed on this CPU: replacing a valid entry
/// invalidates the translations of the VMID in VTTBR_EL2 on every CPU. The
/// TLB never holds an invalid entry, so filling one invalidates nothing.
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

    let page_size = 1u64 << (S2_ADDR_SHIFT + 9 * level as u64);
    let page_mask = page_size - 1;
    let gpa = gpa & !page_mask;
    let hpa = hpa & !page_mask;
    let pte = walk_stage2_to_level(pagetable, gpa as usize, level, vmid).ok_or("walk failed")?;

    // SAFETY: walk_stage2_to_level returns a valid pointer to the requested
    // target entry. Bit 1 is a table bit at L1/L2 but a page bit at L3.
    unsafe {
        if level > 0 && ((*pte).entry & (S2_VALID | S2_TABLE)) == (S2_VALID | S2_TABLE) {
            return Err("Cannot replace existing stage2 page table with a leaf");
        }
    }
    // SAFETY: as above; the caller holds the VM lock, which serializes updates.
    let pte = unsafe { &mut *pte };
    let old = pte.entry;
    let new = stage2_leaf_descriptor(hpa, writable, level);
    if old == new {
        // Another vCPU faulted on the same page first.
        return Ok(());
    }
    let replaces = old & S2_VALID != 0;
    if replaces && descriptor_output_pa(old) != descriptor_output_pa(new) {
        // Break before make: no CPU may see both output addresses.
        write_stage2_entry(pte, 0);
        flush_stage2_tlb();
        write_stage2_entry(pte, new);
    } else {
        write_stage2_entry(pte, new);
        if replaces {
            flush_stage2_tlb();
        }
    }
    Ok(())
}

/// Store an entry and make it visible to the table walkers of every CPU; the
/// clean ends with the barrier that orders it before later walks and TLBIs.
fn write_stage2_entry(pte: &mut PageTableEntry, entry: u64) {
    // SAFETY: an exclusive, aligned entry; hardware walkers read it whole.
    unsafe { core::ptr::write_volatile(&mut pte.entry, entry) };
    crate::arch::aarch64::clean_dcache_to_poc_range(
        pte as *const PageTableEntry as usize,
        core::mem::size_of::<PageTableEntry>(),
    );
}

pub fn flush_stage2_tlb() {
    if super::super::has_el2_monitor() {
        super::nvhe::flush_vm();
        return;
    }
    // SAFETY: the updated stage-2 mappings must be made visible before reuse.
    unsafe {
        asm!(
            "dsb ish",
            "tlbi vmalls12e1is",
            "dsb ish",
            "isb",
            options(nostack)
        );
    }
}

/// Removes the guest pages of `[gpa, gpa + size)` and discards their cached
/// translations on every CPU. The caller holds the VM's lock.
///
/// Tables stay linked, as other CPUs may be walking them.
pub fn unmap_stage2_range(pagetable: &mut Stage2PageTable, gpa: u64, size: u64) {
    let end = gpa.saturating_add(size);
    let root = pagetable.entries.as_mut_ptr();
    if clear_stage2_leaves(root, STAGE2_MAX_PAGE_LEVEL, 0, gpa, end) {
        flush_all_guests();
    }
}

/// Clears the leaves of one table, which starts at guest address `base`, that
/// map part of `[start, end)`. Returns whether there were any.
fn clear_stage2_leaves(
    table: *mut PageTableEntry,
    page_level: usize,
    base: u64,
    start: u64,
    end: u64,
) -> bool {
    let shift = S2_ADDR_SHIFT as usize + 9 * page_level;
    let entries = if page_level == STAGE2_MAX_PAGE_LEVEL {
        STAGE2_ROOT_ENTRIES
    } else {
        PAGE_SIZE / core::mem::size_of::<PageTableEntry>()
    };
    let first = start.saturating_sub(base) >> shift;
    let last = end
        .saturating_sub(base)
        .div_ceil(1 << shift)
        .min(entries as u64);
    let mut cleared = false;
    let mut dirty = false;
    for index in first..last {
        // SAFETY: the index is within the table, which the VM's lock protects.
        let pte = unsafe { &mut *table.add(index as usize) };
        if pte.entry & S2_VALID == 0 {
            continue;
        }
        if page_level == 0 || pte.entry & S2_TABLE == 0 {
            // SAFETY: an exclusive, aligned entry; hardware walkers read it
            // whole.
            unsafe { core::ptr::write_volatile(&mut pte.entry, 0) };
            dirty = true;
        } else {
            let next = phys_to_virt(descriptor_output_pa(pte.entry)) as *mut PageTableEntry;
            let base = base + (index << shift);
            cleared |= clear_stage2_leaves(next, page_level - 1, base, start, end);
        }
    }
    if dirty {
        let size = core::mem::size_of::<PageTableEntry>();
        crate::arch::aarch64::clean_dcache_to_poc_range(
            table as usize + first as usize * size,
            (last - first) as usize * size,
        );
    }
    cleared | dirty
}

/// Invalidate every guest's translations on every CPU. Unlike
/// `flush_stage2_tlb`, this does not need the VM's tables to be installed.
fn flush_all_guests() {
    if super::super::has_el2_monitor() {
        super::nvhe::flush_all();
        return;
    }
    // SAFETY: EL1&0 translations belong to guests only; the host runs in the
    // EL2&0 regime.
    unsafe {
        asm!(
            "dsb ish",
            "tlbi alle1is",
            "dsb ish",
            "isb",
            options(nostack)
        );
    }
}

pub fn map_stage2_page_new(
    pagetable: &mut Stage2PageTable,
    gpa: u64,
    hpa: u64,
    writable: bool,
    vmid: u16,
) -> Result<(), &'static str> {
    create_stage2_page_mapping(pagetable, gpa, hpa, writable, vmid)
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
    fn test_stage2_page_descriptor_bits() {
        let descriptor = stage2_leaf_descriptor(0x1234_5000, true, 0);

        assert_eq!(descriptor & S2_VALID, S2_VALID);
        assert_eq!(descriptor & S2_PAGE, S2_PAGE);
        assert_eq!(descriptor & (0b1111 << S2_ATTR_SHIFT), S2_ATTR_NORMAL_WB);
        assert_eq!(descriptor & (0b11 << S2_AP_SHIFT), S2_AP_RW);
        assert_eq!(descriptor & (0b11 << S2_SH_SHIFT), S2_SH_IS);
        assert_eq!(descriptor & S2_AF, S2_AF);
        assert_eq!(descriptor & S2_ADDR_MASK, 0x1234_5000);
        assert_eq!(descriptor & S2_XN, 0);
        assert_eq!(descriptor & S2_PXN, 0);
    }

    #[test_case]
    fn test_stage2_block_descriptor_bits() {
        let descriptor = stage2_leaf_descriptor(0x4000_0000, true, 2);

        assert_eq!(descriptor & S2_VALID, S2_VALID);
        assert_eq!(descriptor & S2_PAGE, 0);
        assert_eq!(descriptor & (0b1111 << S2_ATTR_SHIFT), S2_ATTR_NORMAL_WB);
        assert_eq!(descriptor & (0b11 << S2_AP_SHIFT), S2_AP_RW);
        assert_eq!(descriptor & (0b11 << S2_SH_SHIFT), S2_SH_IS);
        assert_eq!(descriptor & S2_AF, S2_AF);
        assert_eq!(descriptor & S2_ADDR_MASK, 0x4000_0000);
    }

    #[test_case]
    fn test_stage2_root_uses_40bit_ipa_top_bit() {
        assert_eq!(stage2_index(0, 1), 0);
        assert_eq!(stage2_index(1usize << 39, 1), 512);
    }
}
