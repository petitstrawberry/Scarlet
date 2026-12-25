//! Guest MMU management for RISC-V H-extension

use super::csr::{read_hgatp, vmid_bits, write_hgatp, write_vsatp};
use super::nacl_client;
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
pub(super) const HGATP_VMID_SHIFT: u32 = 44;
pub(super) const HGATP_VMID_MASK: u64 = 0x3fff;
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

/// Removes all mappings of a table that no other hart uses, and frees what it
/// consists of but for the root.
pub(super) fn reset_stage2(vmid: u16) {
    let Some(root) = get_stage2_root(vmid) else {
        return;
    };
    // SAFETY: the caller holds the VM's lock, and the root is registered.
    for pte in unsafe { &mut (*root).entries } {
        // SAFETY: an exclusive, aligned entry. The hart may walk it at any time.
        unsafe { core::ptr::write_volatile(&mut pte.entry, 0) };
    }
    hfence_gvma_all();
    if let Some(tables) = get_stage2_tables().write().get_mut(&vmid) {
        free_tables(core::mem::take(tables));
    }
}

/// The number of tables below the root.
pub(super) fn stage2_table_count(vmid: u16) -> usize {
    get_stage2_tables().read().get(&vmid).map_or(0, Vec::len)
}

/// Frees tables that are no longer linked, nor cached by a hart.
fn free_tables(tables: Vec<usize>) {
    for addr in tables {
        // SAFETY: the caller removed these owned one-page tables from the
        // registry, and no hart walks them any more.
        unsafe { free_raw_pages(addr as *mut crate::mem::page::Page, 1) };
    }
}

pub fn free_stage2(vmid: u16) {
    if let Some(tables) = get_stage2_tables().write().remove(&vmid) {
        free_tables(tables);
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

/// Discards the G-stage translations of all VMs on this hart, before it enters a
/// guest again.
pub(super) fn hfence_gvma_all() {
    if let Some(shared) = nacl_client::current() {
        shared.fence_guest_memory();
        return;
    }
    // SAFETY: the fence only discards cached translations.
    unsafe { asm!("hfence.gvma zero, zero", options(nostack)) };
}

/// Have the current hart see what other harts stored to instruction memory.
pub(super) fn fence_i() {
    // SAFETY: this only orders instruction fetches after stores.
    unsafe { core::arch::asm!("fence.i", options(nostack)) };
}

/// Discards the VS-stage translations of the VMID in `hgatp` on this hart, before
/// it enters a guest again.
fn hfence_vvma_all() {
    if let Some(shared) = nacl_client::current() {
        shared.fence_guest();
        return;
    }
    // SAFETY: the fence only discards cached translations.
    unsafe { asm!("hfence.vvma zero, zero", options(nostack)) };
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
/// The tables of one vCPU, which are several if its guest has guests, may even
/// get the same one.
pub struct TranslationOwner {
    /// Identifies the vCPU; never reused.
    id: u64,
    hart: Option<usize>,
    /// The tables whose translations the hart may keep.
    known: [Option<KnownTable>; Self::MAX_KNOWN],
    /// The index in `known` to use next.
    next: usize,
    /// The serial number of the table that `hgatp` has.
    loaded: Option<u64>,
}

#[derive(Clone, Copy)]
struct KnownTable {
    /// As far as the hart implements it.
    vmid: u64,
    serial: u64,
    /// The hart may hold stale translations of the guest's own tables.
    is_stale: bool,
}

/// The serial number of a VM's own table, unlike the shadows of its vCPUs.
pub(super) const OWN_TABLE: u64 = 0;

impl TranslationOwner {
    const MAX_KNOWN: usize = 8;

    pub fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            hart: None,
            known: [None; Self::MAX_KNOWN],
            next: 0,
            loaded: None,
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

    /// Prepares `hart`, the current one, for a run of the vCPU.
    pub(super) fn enter(&mut self, hart: usize) {
        self.loaded = None;
        if !self.claim(hart) {
            self.known = [None; Self::MAX_KNOWN];
            // The vCPU may have run FENCE.I elsewhere.
            fence_i();
        }
    }

    pub(super) fn has_loaded(&self, serial: u64) -> bool {
        self.loaded == Some(serial)
    }

    /// Remembers that the hart holds translations of a table. Returns what it has
    /// to discard before.
    fn remember(&mut self, vmid: u64, serial: u64) -> Stale {
        let table = KnownTable {
            vmid,
            serial,
            is_stale: false,
        };
        let same_vmid = |known: &&mut Option<KnownTable>| {
            known.as_ref().is_some_and(|known| known.vmid == vmid)
        };
        if let Some(known) = self.known.iter_mut().find(same_vmid) {
            let old = known.replace(table);
            return match old {
                // With VMID 0, the one hgatp holds while no guest is loaded, a
                // load also changes the translation mode of a VMID. That needs a
                // fence as well.
                Some(old) if old.serial == serial && vmid != 0 => {
                    if old.is_stale {
                        Stale::Guest
                    } else {
                        Stale::Nothing
                    }
                }
                _ => Stale::All,
            };
        }
        self.known[self.next] = Some(table);
        self.next = (self.next + 1) % Self::MAX_KNOWN;
        Stale::All
    }

    /// Loads a stage-2 table into `hgatp`, and discards translations that may not
    /// be the table's.
    pub(super) fn load(&mut self, pagetable: &Stage2PageTable, vmid: u16, serial: u64) {
        let ppn = virt_to_phys(pagetable as *const _ as usize) >> 12;
        // Reading hgatp to see what became of the VMID may be an exit to a host.
        let vmid = vmid as u64 & vmid_bits();
        // The hart may translate ahead with any combination of the two that it
        // sees. The guest entry loads vsatp.
        write_vsatp(0);
        write_hgatp((9u64 << 60) | (vmid << HGATP_VMID_SHIFT) | (ppn as u64));
        match self.remember(vmid, serial) {
            Stale::Nothing => {}
            Stale::Guest => hfence_vvma_all(),
            Stale::All => {
                hfence_gvma_all();
                // Guests may use an ASID differently on each vCPU.
                hfence_vvma_all();
            }
        }
        self.loaded = Some(serial);
    }

    /// Notes that the shadows' guests changed their tables.
    pub(super) fn expect_stale_guests(&mut self) {
        for known in self.known.iter_mut().flatten() {
            known.is_stale |= known.serial != OWN_TABLE;
        }
    }

    /// Discards what the hart holds of the tables of the guest and its guests.
    pub(super) fn discard_guest_translations(&mut self) {
        for known in self.known.iter_mut().flatten() {
            known.is_stale = self.loaded != Some(known.serial);
        }
        if self.loaded.is_some() {
            hfence_vvma_all();
        }
    }
}

/// What a hart must not use any more.
#[derive(Debug, PartialEq, Eq)]
enum Stale {
    Nothing,
    /// Translations by the guest's own tables.
    Guest,
    All,
}

/// Takes a stage-2 table that is about to be freed out of `hgatp`.
pub(super) fn unload_stage2() {
    write_vsatp(0);
    write_hgatp(0);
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

/// What a guest may do with a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LeafAccess {
    pub read: bool,
    pub write: bool,
    pub execute: bool,
}

impl LeafAccess {
    pub const ALL: Self = Self {
        read: true,
        write: true,
        execute: true,
    };
}

/// How a new leaf relates to the one that was there.
enum Replaced {
    Nothing,
    Same,
    Other,
}

/// The two bits of an entry that are for software hold the size of a shadowed
/// page.
const SHADOWED_LEVEL_SHIFT: u32 = 8;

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
    let access = LeafAccess {
        write: writable,
        ..LeafAccess::ALL
    };
    match set_stage2_leaf(pagetable, gpa, hpa, access, vmid, level, 0)? {
        // Nothing to discard. If the hart cached the invalid entry, the guest
        // faults once more and gets here with an unchanged entry.
        Replaced::Nothing => {}
        Replaced::Same => hfence_gvma_all(),
        Replaced::Other => {
            // Other vCPUs may be running with the old entry.
            fence(Ordering::SeqCst);
            remote_hfence_gvma_all_harts()
                .unwrap_or_else(|error| panic!("SBI remote HFENCE.GVMA failed: {:?}", error));
        }
    }
    Ok(())
}

/// Maps a page in a shadow that only the current hart uses. `shadowed_level` is
/// the level of the leaf in the guest's own table.
pub(super) fn map_shadow_page(
    pagetable: &mut Stage2PageTable,
    gpa: u64,
    hpa: u64,
    access: LeafAccess,
    vmid: u16,
    shadowed_level: usize,
) -> Result<(), &'static str> {
    match set_stage2_leaf(pagetable, gpa, hpa, access, vmid, 0, shadowed_level)? {
        // As above.
        Replaced::Nothing => {}
        Replaced::Same | Replaced::Other => hfence_gvma_all(),
    }
    Ok(())
}

fn set_stage2_leaf(
    pagetable: &mut Stage2PageTable,
    gpa: u64,
    hpa: u64,
    access: LeafAccess,
    vmid: u16,
    level: usize,
    shadowed_level: usize,
) -> Result<Replaced, &'static str> {
    if level > STAGE2_MAX_PAGE_LEVEL {
        return Err("invalid stage2 page level");
    }
    let page_size = 1usize << (12 + 9 * level);
    let gpa = gpa as usize & !(page_size - 1);
    let hpa = hpa as usize & !(page_size - 1);

    let pte = walk_stage2_to_level(pagetable, gpa, level, vmid).ok_or("walk failed")?;

    // A leaf with U set. A and D are set as well, because the hart may fault
    // instead of setting them itself.
    const VALID: u64 = 1 << 0;
    const READABLE: u64 = 1 << 1;
    const WRITABLE_DIRTY: u64 = 1 << 2 | 1 << 7;
    const EXECUTABLE: u64 = 1 << 3;
    const LEAF: u64 = VALID | 1 << 4 | 1 << 6;
    // Keep only the 44-bit PPN field accepted by Sv48x4 Stage-2 PTEs.
    let ppn = ((hpa >> 12) as u64) & STAGE2_PPN_MASK;
    let mut new = ppn << 10 | (shadowed_level as u64) << SHADOWED_LEVEL_SHIFT | LEAF;
    for (allowed, bits) in [
        (access.read, READABLE),
        (access.write, WRITABLE_DIRTY),
        (access.execute, EXECUTABLE),
    ] {
        if allowed {
            new |= bits;
        }
    }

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

    Ok(if old & VALID == 0 {
        Replaced::Nothing
    } else if old == new {
        Replaced::Same
    } else {
        Replaced::Other
    })
}

/// Where a 4 KiB page of the guest is, and whether the guest may write it. The
/// caller holds the VM's lock.
pub(super) fn look_up_stage2(pagetable: &Stage2PageTable, gpa: u64) -> Option<(u64, bool)> {
    const WRITABLE: u64 = 1 << 2;
    let mut table = pagetable.entries.as_ptr();
    let mut index = usize::try_from(gpa >> 39).ok()?;
    if index >= pagetable.entries.len() {
        return None;
    }
    for level in (0..=STAGE2_MAX_PAGE_LEVEL).rev() {
        // SAFETY: the index is within the table, which the VM's lock protects.
        let pte = unsafe { &*table.add(index) };
        if !pte.is_valid() {
            return None;
        }
        let target = (pte.get_ppn() as u64) << 12;
        if pte.is_leaf() {
            let offset = gpa & ((1 << (12 + 9 * level)) - 1) & !0xfff;
            return Some((target | offset, pte.entry as u64 & WRITABLE != 0));
        }
        if level == 0 {
            return None;
        }
        table = phys_to_virt(target) as *const PageTableEntry;
        index = (gpa >> (12 + 9 * (level - 1)) & 0x1ff) as usize;
    }
    None
}

/// Removes the guest pages of `[gpa, gpa + size)`. Returns whether there were
/// any; every hart then has to discard its translations. The caller holds the
/// VM's lock.
///
/// Tables stay linked, as other CPUs may be walking them.
#[must_use]
pub fn unmap_stage2_range(pagetable: &mut Stage2PageTable, gpa: u64, size: u64) -> bool {
    clear_stage2_range(pagetable, gpa, gpa.saturating_add(size), |_, _| true)
}

/// Discards the stage-2 translations on every hart, after entries were cleared.
pub(super) fn fence_all_harts() {
    fence(Ordering::SeqCst);
    remote_hfence_gvma_all_harts()
        .unwrap_or_else(|error| panic!("SBI remote HFENCE.GVMA failed: {:?}", error));
}

/// Clears the leaves for `[start, end)` that `is_selected`, given their address
/// and the level of the page that they shadow. Returns whether there were any.
pub(super) fn clear_stage2_range(
    pagetable: &mut Stage2PageTable,
    start: u64,
    end: u64,
    is_selected: impl Fn(u64, usize) -> bool,
) -> bool {
    let root = pagetable.entries.as_mut_ptr();
    clear_stage2_leaves(root, STAGE2_MAX_PAGE_LEVEL, 0, start, end, &is_selected)
}

/// Does the same for one table, which starts at guest address `base`.
fn clear_stage2_leaves(
    table: *mut PageTableEntry,
    level: usize,
    base: u64,
    start: u64,
    end: u64,
    is_selected: &impl Fn(u64, usize) -> bool,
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
        let base = base + (index << shift);
        if pte.is_leaf() {
            let shadowed_level = (pte.entry >> SHADOWED_LEVEL_SHIFT & 0x3) as usize;
            if !is_selected(base, shadowed_level) {
                continue;
            }
            // SAFETY: an exclusive, aligned entry. Harts may walk it at any
            // time, so it changes in one store.
            unsafe { core::ptr::write_volatile(&mut pte.entry, 0) };
            cleared = true;
        } else {
            let next = phys_to_virt(pte.get_ppn() << 12) as *mut PageTableEntry;
            cleared |= clear_stage2_leaves(next, level - 1, base, start, end, is_selected);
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

        let mut clear = |start, end| clear_stage2_range(root, start, end, |_, _| true);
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
    #[test_case]
    fn test_translation_owner_notices_shared_vmids() {
        let mut owner = TranslationOwner::new();
        assert_eq!(owner.remember(1, OWN_TABLE), Stale::All);
        assert_eq!(owner.remember(2, 7), Stale::All);
        assert_eq!(owner.remember(1, OWN_TABLE), Stale::Nothing);
        owner.expect_stale_guests();
        assert_eq!(owner.remember(1, OWN_TABLE), Stale::Nothing);
        assert_eq!(owner.remember(2, 7), Stale::Guest);
        assert_eq!(owner.remember(2, 7), Stale::Nothing);
        // A hart that implements fewer bits gives two tables the same VMID.
        assert_eq!(owner.remember(2, 8), Stale::All);
        assert_eq!(owner.remember(2, 7), Stale::All);
        assert_eq!(owner.remember(0, 9), Stale::All);
        assert_eq!(owner.remember(0, 9), Stale::All);
    }

    #[test_case]
    fn test_look_up_stage2_finds_the_host_page() {
        let vmid = alloc_vmid();
        init_stage2(vmid).unwrap();
        // SAFETY: this test owns the tables, and no vCPU uses them.
        let root = unsafe { &mut *get_stage2_root(vmid).unwrap() };
        map_stage2_page_new(root, 0x4000_1000, 0x8000_2000, false, vmid).unwrap();
        assert_eq!(
            look_up_stage2(root, 0x4000_1678),
            Some((0x8000_2000, false))
        );
        assert_eq!(look_up_stage2(root, 0x4000_2000), None);
        assert_eq!(look_up_stage2(root, 1 << 50), None);
        free_stage2(vmid);
    }
}
