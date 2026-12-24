//! Four-level page tables.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::{is_kernel_address, new_raw_pagetable, shootdown};
use crate::arch::x86_64::registers::{cpuid, write_cr3};
use crate::environment::PAGE_SIZE;
use crate::vm::addr::{boot_phys_to_virt, kernel_virt_to_phys, phys_to_virt};
use crate::vm::vmem::{MemoryAttribute, VirtualMemoryMap, VirtualMemoryPermission};

pub const TABLE_ENTRIES: usize = 512;
const INDEX_BITS: usize = 9;
/// Level of the root table; level 0 holds the 4 KiB leaves.
const ROOT_LEVEL: usize = 3;

const PRESENT: u64 = 1 << 0;
const WRITABLE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
const WRITE_THROUGH: u64 = 1 << 3;
const CACHE_DISABLE: u64 = 1 << 4;
const ACCESSED: u64 = 1 << 5;
const DIRTY: u64 = 1 << 6;
/// Marks a leaf above level 0. In a level 0 entry the same bit is PAT.
const LARGE: u64 = 1 << 7;
const GLOBAL: u64 = 1 << 8;
const PAT_SMALL: u64 = 1 << 7;
const PAT_LARGE: u64 = 1 << 12;
const NO_EXECUTE: u64 = 1 << 63;
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;

/// Memory types by PAT index: write-back, write-through, UC-, uncacheable,
/// write-protected, write-combining, UC-, uncacheable. The first six are what
/// Limine programs, so its mappings keep their meaning.
pub const PAT: u64 = 0x00_07_01_05_00_07_04_06;

const fn index(vaddr: usize, level: usize) -> usize {
    vaddr >> (12 + INDEX_BITS * level) & (TABLE_ENTRIES - 1)
}

const fn page_size_for_level(level: usize) -> usize {
    1 << (12 + INDEX_BITS * level)
}

pub const fn is_canonical(address: usize) -> bool {
    ((address as isize) << 16 >> 16) as usize == address
}

/// Largest leaf level: 2 MiB always, 1 GiB if the CPU has it.
fn largest_leaf_level() -> usize {
    static LEVEL: AtomicUsize = AtomicUsize::new(0);
    match LEVEL.load(Ordering::Relaxed) {
        0 => {
            let level = if cpuid(0x8000_0001, 0).edx & 1 << 26 != 0 {
                2
            } else {
                1
            };
            LEVEL.store(level, Ordering::Relaxed);
            level
        }
        level => level,
    }
}

fn best_leaf_level(vaddr: usize, paddr: u64, size: usize) -> usize {
    (1..=largest_leaf_level())
        .rev()
        .find(|&level| {
            let page_size = page_size_for_level(level);
            size >= page_size
                && vaddr.is_multiple_of(page_size)
                && paddr.is_multiple_of(page_size as u64)
        })
        .unwrap_or(0)
}

/// Bits that select the memory type of `attribute` in a leaf.
const fn memory_type(attribute: MemoryAttribute, level: usize) -> u64 {
    let pat = if level == 0 { PAT_SMALL } else { PAT_LARGE };
    match attribute {
        MemoryAttribute::Normal => 0,
        // Index 5, write-combining: not cached, and writes may be gathered.
        MemoryAttribute::NonCacheable | MemoryAttribute::DeviceBurstable => pat | WRITE_THROUGH,
        // Index 3, uncacheable whatever the MTRRs say.
        MemoryAttribute::Device => CACHE_DISABLE | WRITE_THROUGH,
    }
}

const fn memory_type_mask(level: usize) -> u64 {
    WRITE_THROUGH | CACHE_DISABLE | if level == 0 { PAT_SMALL } else { PAT_LARGE }
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageTableEntry {
    pub entry: u64,
}

impl PageTableEntry {
    pub const fn new() -> Self {
        Self { entry: 0 }
    }

    pub fn is_valid(&self) -> bool {
        self.entry & PRESENT != 0
    }

    fn is_leaf(&self, level: usize) -> bool {
        self.is_valid() && (level == 0 || self.entry & LARGE != 0)
    }

    /// Physical address of the page or table.
    fn address(&self, level: usize) -> u64 {
        // The PAT bit of a large leaf is the lowest address bit.
        self.entry & ADDRESS & !(page_size_for_level(level) as u64 - 1)
    }

    /// An entry that points to a lower table. The CPU combines the permissions
    /// of all levels, so the leaf decides, except that no entry of the kernel
    /// half ever gives user code access.
    fn table(paddr: u64, vaddr: usize) -> Self {
        debug_assert_eq!(paddr & !ADDRESS, 0);
        let user = if is_kernel_address(vaddr) { 0 } else { USER };
        Self {
            entry: paddr | PRESENT | WRITABLE | ACCESSED | user,
        }
    }

    /// A leaf, or an empty entry if `permissions` allow no access at all.
    fn leaf(
        vaddr: usize,
        paddr: u64,
        permissions: usize,
        attribute: MemoryAttribute,
        level: usize,
    ) -> Self {
        let write = VirtualMemoryPermission::Write.contained_in(permissions);
        let execute = VirtualMemoryPermission::Execute.contained_in(permissions);
        if !write && !execute && !VirtualMemoryPermission::Read.contained_in(permissions) {
            return Self::new();
        }
        assert_eq!(paddr & !ADDRESS, 0, "physical address exceeds 52 bits");
        // Nothing reads the accessed and dirty bits. Setting them saves the
        // CPU the locked update on first use.
        let mut entry = paddr | PRESENT | ACCESSED | DIRTY | memory_type(attribute, level);
        if write {
            entry |= WRITABLE;
        }
        if !execute {
            entry |= NO_EXECUTE;
        }
        if VirtualMemoryPermission::needs_unprivileged_entry(permissions) {
            entry |= USER;
        }
        // Kernel translations are the same in every address space.
        if is_kernel_address(vaddr) {
            entry |= GLOBAL;
        }
        if level != 0 {
            entry |= LARGE;
        }
        Self { entry }
    }

    /// Entry `position` of the lower table that replaces this leaf.
    fn split(self, level: usize, position: usize) -> Self {
        debug_assert!(level != 0 && self.is_leaf(level));
        let child = level - 1;
        let mut entry = self.entry & !ADDRESS | self.address(level);
        if child == 0 {
            entry &= !LARGE;
            if self.entry & PAT_LARGE != 0 {
                entry |= PAT_SMALL;
            }
        } else {
            entry |= self.entry & PAT_LARGE;
        }
        Self {
            entry: entry + (position * page_size_for_level(child)) as u64,
        }
    }

    /// Publish `new` in this slot. Other CPUs may walk the table meanwhile.
    fn publish(&mut self, new: Self) {
        // SAFETY: the slot is aligned, and `&mut self` excludes other writers
        // but the CPU's own updates of the accessed and dirty bits.
        unsafe { AtomicU64::from_ptr(&raw mut self.entry) }.store(new.entry, Ordering::Release);
    }
}

impl Default for PageTableEntry {
    fn default() -> Self {
        Self::new()
    }
}

#[repr(C, align(4096))]
#[derive(Debug)]
pub struct PageTable {
    pub entries: [PageTableEntry; TABLE_ENTRIES],
}

const _: () = assert!(size_of::<PageTable>() == PAGE_SIZE);

impl PageTable {
    pub(super) fn cr3(&self) -> usize {
        kernel_virt_to_phys(self as *const Self as usize) as usize
    }

    /// Load this table, which must map the kernel, and drop every translation.
    pub(super) fn switch(&self) {
        // SAFETY: the caller passes a table that maps the running code.
        unsafe { write_cr3(self.cr3()) };
        shootdown::flush_local();
    }

    /// Load this table as the first one of the kernel's own.
    pub fn switch_for_boot(&self, _asid: u16) {
        self.switch();
    }

    /// Map one page of a table that is under construction during early boot.
    ///
    /// `allocate` returns the physical address of a zeroed page.
    pub(crate) fn boot_map_page(
        &mut self,
        vaddr: usize,
        paddr: u64,
        permissions: usize,
        attribute: MemoryAttribute,
        mut allocate: impl FnMut() -> u64,
    ) {
        assert!(is_canonical(vaddr), "non-canonical address {vaddr:#x}");
        let mut table = self;
        for level in (1..=ROOT_LEVEL).rev() {
            let slot = &mut table.entries[index(vaddr, level)];
            if !slot.is_valid() {
                *slot = PageTableEntry::table(allocate(), vaddr);
            }
            assert!(!slot.is_leaf(level), "boot mappings use small pages only");
            let next = boot_phys_to_virt(slot.address(0)) as *mut PageTable;
            // SAFETY: only this function links tables, each from `allocate`,
            // and nothing else refers to them yet.
            table = unsafe { &mut *next };
        }
        table.entries[index(vaddr, 0)] =
            PageTableEntry::leaf(vaddr, paddr, permissions, attribute, 0);
    }

    /// The slot for `vaddr` at `target`, linking missing tables for `allocate`.
    ///
    /// Returns `None` if a table is missing, or a larger leaf is in the way.
    fn walk(
        &mut self,
        vaddr: usize,
        target: usize,
        allocate: Option<u16>,
    ) -> Option<&mut PageTableEntry> {
        let mut table = self;
        for level in (target + 1..=ROOT_LEVEL).rev() {
            let slot = &mut table.entries[index(vaddr, level)];
            if slot.is_leaf(level) {
                return None;
            }
            if !slot.is_valid() {
                // SAFETY: the caller holds the lock of this address space, and
                // the table is linked into it at once.
                let new = unsafe { new_raw_pagetable(allocate?) };
                slot.publish(PageTableEntry::table(
                    kernel_virt_to_phys(new as usize),
                    vaddr,
                ));
            }
            let next = phys_to_virt(slot.address(0)) as *mut PageTable;
            // SAFETY: a valid entry above the leaves points to a table that
            // belongs to this hierarchy, which `&mut self` covers.
            table = unsafe { &mut *next };
        }
        Some(&mut table.entries[index(vaddr, target)])
    }

    /// The leaf that translates `vaddr`, and its level.
    fn walk_leaf(&mut self, vaddr: usize) -> Option<(&mut PageTableEntry, usize)> {
        self.walk_leaf_or_gap(vaddr).ok()
    }

    /// Like [`Self::walk_leaf`]. If there is no leaf, the error is the level of
    /// the empty entry: nothing in the range that it covers is mapped.
    fn walk_leaf_or_gap(&mut self, vaddr: usize) -> Result<(&mut PageTableEntry, usize), usize> {
        if !is_canonical(vaddr) {
            return Err(0);
        }
        let mut table = self;
        for level in (0..=ROOT_LEVEL).rev() {
            let slot = &mut table.entries[index(vaddr, level)];
            if !slot.is_valid() {
                return Err(level);
            }
            if slot.is_leaf(level) {
                return Ok((slot, level));
            }
            let next = phys_to_virt(slot.address(0)) as *mut PageTable;
            // SAFETY: as in `walk`.
            table = unsafe { &mut *next };
        }
        unreachable!("an entry at level 0 is a leaf")
    }

    /// Enter a leaf. Returns whether a translation that a CPU may have cached
    /// has changed; the CPU does not cache the absence of one.
    fn map_at_level(
        &mut self,
        asid: u16,
        vaddr: usize,
        paddr: u64,
        permissions: usize,
        attribute: MemoryAttribute,
        level: usize,
    ) -> Result<bool, &'static str> {
        let slot = self
            .walk(vaddr, level, Some(asid))
            .ok_or("a larger mapping is in the way")?;
        if slot.is_valid() && !slot.is_leaf(level) {
            return Err("smaller mappings are in the way");
        }
        let old = *slot;
        let new = PageTableEntry::leaf(vaddr, paddr, permissions, attribute, level);
        slot.publish(new);
        Ok(old.is_valid() && old != new)
    }

    pub(super) fn map_memory_area(
        &mut self,
        asid: u16,
        mmap: &VirtualMemoryMap,
    ) -> Result<(), &'static str> {
        if !mmap.vmarea.start.is_multiple_of(PAGE_SIZE)
            || !mmap.pmarea.start.is_multiple_of(PAGE_SIZE as u64)
            || !mmap.vmarea.size().is_multiple_of(PAGE_SIZE)
            || !mmap.pmarea.size().is_multiple_of(PAGE_SIZE)
        {
            return Err("Address is not aligned to PAGE_SIZE");
        }
        if !is_canonical(mmap.vmarea.start) || !is_canonical(mmap.vmarea.end) {
            return Err("Address is not canonical");
        }

        let mut vaddr = mmap.vmarea.start;
        let mut paddr = mmap.pmarea.start;
        let mut stale = false;
        let result = loop {
            // The end is inclusive and may be the last address there is.
            let remaining = mmap.vmarea.end - vaddr + 1;
            let mut level = best_leaf_level(vaddr, paddr, remaining);
            let mapped = loop {
                match self.map_at_level(
                    asid,
                    vaddr,
                    paddr,
                    mmap.permissions,
                    mmap.memory_attribute,
                    level,
                ) {
                    Err(_) if level > 0 => level -= 1,
                    result => break result,
                }
            };
            match mapped {
                Ok(changed) => stale |= changed,
                Err(error) => break Err(error),
            }
            let page_size = page_size_for_level(level);
            if remaining <= page_size {
                break Ok(());
            }
            vaddr += page_size;
            paddr += page_size as u64;
        };
        if stale {
            shootdown::synchronize(asid);
        }
        result
    }

    /// Change the memory type of an existing mapping.
    pub(super) fn retag_memory_area(
        &mut self,
        asid: u16,
        mmap: &VirtualMemoryMap,
    ) -> Result<(), &'static str> {
        let (start, end) = (mmap.vmarea.start, mmap.vmarea.end);
        if !start.is_multiple_of(PAGE_SIZE)
            || !mmap.pmarea.start.is_multiple_of(PAGE_SIZE as u64)
            || !mmap.vmarea.size().is_multiple_of(PAGE_SIZE)
            || mmap.vmarea.size() != mmap.pmarea.size()
        {
            return Err("retag memory area is not page-aligned");
        }

        // Check all of it first, so that a failure leaves nothing changed.
        let mut vaddr = start;
        loop {
            let expected = mmap.pmarea.start + (vaddr - start) as u64;
            if self.translate(vaddr) != Some(expected) {
                return Err("retag memory area does not match the existing physical mapping");
            }
            let (_, level) = self.walk_leaf(vaddr).ok_or("retag of an unmapped page")?;
            let leaf_end = vaddr | (page_size_for_level(level) - 1);
            if leaf_end >= end {
                break;
            }
            vaddr = leaf_end + 1;
        }

        vaddr = start;
        loop {
            let level = self.isolate_leaf(asid, vaddr, start, end);
            let (slot, _) = self.walk_leaf(vaddr).expect("checked above");
            let entry =
                slot.entry & !memory_type_mask(level) | memory_type(mmap.memory_attribute, level);
            slot.publish(PageTableEntry { entry });
            let leaf_end = vaddr | (page_size_for_level(level) - 1);
            if leaf_end >= end {
                break;
            }
            vaddr = leaf_end + 1;
        }
        shootdown::synchronize(asid);
        Ok(())
    }

    /// Map one 4 KiB page, splitting a larger leaf that covers it.
    pub(super) fn map(
        &mut self,
        asid: u16,
        vaddr: usize,
        paddr: u64,
        permissions: usize,
        attribute: MemoryAttribute,
    ) {
        assert!(is_canonical(vaddr), "non-canonical address {vaddr:#x}");
        let vaddr = vaddr & !(PAGE_SIZE - 1);
        let paddr = paddr & !(PAGE_SIZE as u64 - 1);
        if self.walk_leaf(vaddr).is_some_and(|(_, level)| level > 0) {
            self.isolate_leaf(asid, vaddr, vaddr, vaddr | (PAGE_SIZE - 1));
        }
        let stale = self
            .map_at_level(asid, vaddr, paddr, permissions, attribute, 0)
            .expect("map: couldn't install a 4 KiB leaf mapping");
        if stale {
            shootdown::synchronize(asid);
        }
    }

    pub(super) fn translate(&mut self, vaddr: usize) -> Option<u64> {
        let (slot, level) = self.walk_leaf(vaddr)?;
        Some(slot.address(level) + (vaddr & (page_size_for_level(level) - 1)) as u64)
    }

    /// Split the leaf at `vaddr` until it lies within `start..=end`, and
    /// return its level.
    fn isolate_leaf(&mut self, asid: u16, vaddr: usize, start: usize, end: usize) -> usize {
        loop {
            let (slot, level) = self.walk_leaf(vaddr).expect("isolate_leaf: not mapped");
            let mask = page_size_for_level(level) - 1;
            if level == 0 || (vaddr & !mask >= start && vaddr | mask <= end) {
                return level;
            }
            // SAFETY: the caller holds the lock of this address space, and the
            // table is linked into it below.
            let child = unsafe { &mut *new_raw_pagetable(asid) };
            for (position, entry) in child.entries.iter_mut().enumerate() {
                *entry = slot.split(level, position);
            }
            // One store replaces the leaf by a table with the same meaning.
            slot.publish(PageTableEntry::table(
                kernel_virt_to_phys(&raw const *child as usize),
                vaddr,
            ));
        }
    }

    /// Unmap `start..=end`, splitting larger leaves at the edges.
    pub(super) fn unmap_range(&mut self, asid: u16, start: usize, end: usize) {
        if start > end {
            return;
        }
        assert!(is_canonical(start) && is_canonical(end));
        let start = start & !(PAGE_SIZE - 1);
        let end = end | (PAGE_SIZE - 1);
        let mut vaddr = start;
        let mut changed = false;
        loop {
            let level = match self.walk_leaf_or_gap(vaddr).map(|(_, level)| level) {
                Ok(_) => {
                    let level = self.isolate_leaf(asid, vaddr, start, end);
                    let (slot, _) = self.walk_leaf(vaddr).expect("just isolated");
                    slot.publish(PageTableEntry::new());
                    changed = true;
                    level
                }
                Err(level) => level,
            };
            let last = vaddr | (page_size_for_level(level) - 1);
            if last >= end {
                break;
            }
            vaddr = last + 1;
        }
        if changed {
            shootdown::synchronize(asid);
        }
    }

    /// Drop every user mapping, without telling any CPU.
    pub(super) fn clear_user_half(&mut self) {
        for slot in &mut self.entries[..TABLE_ENTRIES / 2] {
            slot.publish(PageTableEntry::new());
        }
    }

    /// Give the kernel half of this root a table for every slot. Address
    /// spaces copy these slots, so none may appear later.
    pub(super) fn fill_kernel_half(&mut self, mut allocate: impl FnMut() -> *mut PageTable) {
        for slot in &mut self.entries[TABLE_ENTRIES / 2..] {
            debug_assert!(!slot.is_valid());
            let table = kernel_virt_to_phys(allocate() as usize);
            slot.publish(PageTableEntry::table(table, usize::MAX));
        }
    }

    pub(super) fn share_kernel_half(&mut self, kernel: &PageTable) {
        self.entries[TABLE_ENTRIES / 2..].copy_from_slice(&kernel.entries[TABLE_ENTRIES / 2..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::vm::{
        alloc_virtual_address_space, free_virtual_address_space, get_root_pagetable,
    };
    use crate::vm::vmem::{MappingOrigin, MemoryArea, PhysicalMemoryArea};

    const READ: usize = VirtualMemoryPermission::Read as usize;
    const WRITE: usize = VirtualMemoryPermission::Write as usize;
    const EXECUTE: usize = VirtualMemoryPermission::Execute as usize;
    const USER_PERMISSION: usize = VirtualMemoryPermission::User as usize;

    fn area(vaddr: usize, paddr: u64, size: usize, permissions: usize) -> VirtualMemoryMap {
        VirtualMemoryMap {
            vmarea: MemoryArea {
                start: vaddr,
                end: vaddr + size - 1,
            },
            pmarea: PhysicalMemoryArea {
                start: paddr,
                end: paddr + size as u64 - 1,
            },
            vm_start: vaddr,
            mapping_origin: MappingOrigin::new(),
            maximum_permissions: usize::MAX,
            permissions,
            is_shared: true,
            memory_attribute: MemoryAttribute::Normal,
            owner: None,
        }
    }

    #[test_case]
    fn leaves_encode_permissions() {
        let leaf = |vaddr, permissions| {
            PageTableEntry::leaf(vaddr, 0x1000, permissions, MemoryAttribute::Normal, 0).entry
        };
        let user_code = leaf(0x1000, READ | EXECUTE | USER_PERMISSION);
        assert_eq!(user_code & (PRESENT | USER), PRESENT | USER);
        assert_eq!(user_code & (WRITABLE | NO_EXECUTE | GLOBAL), 0);
        let kernel_data = leaf(0xffff_8000_0000_0000, READ | WRITE);
        assert_eq!(kernel_data & USER, 0);
        assert_eq!(
            kernel_data & (WRITABLE | NO_EXECUTE | GLOBAL),
            WRITABLE | NO_EXECUTE | GLOBAL
        );
        assert_eq!(leaf(0x1000, USER_PERMISSION), 0);
    }

    #[test_case]
    fn memory_types_select_the_programmed_pat_entries() {
        let pat_type = |attribute, level| {
            let bits = memory_type(attribute, level);
            let high = if level == 0 { PAT_SMALL } else { PAT_LARGE };
            let index = (bits & WRITE_THROUGH != 0) as u32
                | ((bits & CACHE_DISABLE != 0) as u32) << 1
                | ((bits & high != 0) as u32) << 2;
            PAT >> (8 * index) & 0xff
        };
        for level in 0..3 {
            assert_eq!(pat_type(MemoryAttribute::Normal, level), 6);
            assert_eq!(pat_type(MemoryAttribute::NonCacheable, level), 1);
            assert_eq!(pat_type(MemoryAttribute::DeviceBurstable, level), 1);
            assert_eq!(pat_type(MemoryAttribute::Device, level), 0);
        }
    }

    #[test_case]
    fn splitting_a_leaf_keeps_its_meaning() {
        let base = 0x40_0000_0000;
        for level in 1..=2 {
            let leaf = PageTableEntry::leaf(
                0x4000_0000,
                base,
                READ | WRITE,
                MemoryAttribute::NonCacheable,
                level,
            );
            assert_eq!(leaf.address(level), base);
            for position in [0, 1, 511] {
                let child = leaf.split(level, position);
                let paddr = base + (position * page_size_for_level(level - 1)) as u64;
                let expected = PageTableEntry::leaf(
                    0x4000_0000,
                    paddr,
                    READ | WRITE,
                    MemoryAttribute::NonCacheable,
                    level - 1,
                );
                assert_eq!(child, expected);
            }
        }
    }

    #[test_case]
    fn unmapping_part_of_a_large_page_keeps_the_rest() {
        const LARGE_PAGE: usize = 2 * 1024 * 1024;
        let asid = alloc_virtual_address_space();
        let (vaddr, paddr) = (0x4000_0000, 0x8000_0000);
        {
            let mut root = get_root_pagetable(asid).unwrap();
            root.map_memory_area(
                area(vaddr, paddr, LARGE_PAGE, READ | USER_PERMISSION),
                true,
                true,
            )
            .unwrap();
            root.unmap_range(vaddr + 0x3000, vaddr + 0x4fff);
            assert_eq!(root.translate(vaddr + 0x2fff), Some(paddr + 0x2fff));
            assert_eq!(root.translate(vaddr + 0x3000), None);
            assert_eq!(root.translate(vaddr + 0x4fff), None);
            assert_eq!(root.translate(vaddr + 0x5000), Some(paddr + 0x5000));
            assert_eq!(
                root.translate(vaddr + LARGE_PAGE - 1),
                Some(paddr + LARGE_PAGE as u64 - 1)
            );
            root.unmap_all();
            assert_eq!(root.translate(vaddr), None);
        }
        free_virtual_address_space(asid);
    }

    #[test_case]
    fn retagging_part_of_a_large_page_changes_only_that_part() {
        const LARGE_PAGE: usize = 2 * 1024 * 1024;
        let asid = alloc_virtual_address_space();
        let (vaddr, paddr) = (0x4000_0000, 0x8000_0000);
        {
            let mut root = get_root_pagetable(asid).unwrap();
            root.map_memory_area(area(vaddr, paddr, LARGE_PAGE, READ), true, true)
                .unwrap();
            let mut part = area(vaddr + 0x1000, paddr + 0x1000, 0x1000, READ);
            part.memory_attribute = MemoryAttribute::NonCacheable;
            root.retag_memory_area(part.clone()).unwrap();
            let mut entry = |vaddr| root.table_mut().walk_leaf(vaddr).unwrap().0.entry;
            let mask = memory_type_mask(0);
            assert_eq!(entry(vaddr) & mask, 0);
            assert_eq!(entry(vaddr + 0x1000) & mask, PAT_SMALL | WRITE_THROUGH);
            assert_eq!(entry(vaddr + 0x2000) & mask, 0);
            part.pmarea = PhysicalMemoryArea {
                start: paddr,
                end: paddr + 0xfff,
            };
            assert!(root.retag_memory_area(part).is_err());
        }
        free_virtual_address_space(asid);
    }
}
