//! Stage-2 tables for the guests of a guest.
//!
//! A guest that is a hypervisor maps its guests' addresses to its own. The hart
//! needs both steps in one table, a shadow. Each vCPU has shadows of its own, for
//! the tables that it used last. They behave like a TLB: a miss walks the guest's
//! table, and what a shadow holds stays until the guest fences it or the host
//! takes the memory away.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ops::Range;
use core::sync::atomic::{AtomicU64, Ordering};

use hashbrown::{HashMap, HashSet};

use super::mmu::{self, LeafAccess, TranslationOwner, alloc_vmid, free_stage2, init_stage2};
use super::nested::{HGATP_VMID_SHIFT, VMID_MASK};
use crate::hypervisor::types::VmExit;
use crate::hypervisor::vcpu::VcpuId;

const MODE_BARE: u64 = 0;
const MODE_SV39X4: u64 = 8;
const MODE_SV48X4: u64 = 9;

/// What a guest wants to do with a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    Read,
    Write,
    Execute,
}

/// The page that a guest's guest needs.
pub(super) enum NestedPage {
    /// The shadow has it now.
    Mapped,
    /// The guest's table does not allow the access.
    Denied,
    /// The guest maps the page to this address of its own, where the VM has no
    /// memory that allows the access.
    Device(u64),
    /// The guest's table itself is not in memory.
    Unreachable,
    /// The guest has to be left before the page can be there.
    Exit(VmExit),
}

fn mode(hgatp: u64) -> u64 {
    hgatp >> 60
}

fn vmid(hgatp: u64) -> u64 {
    hgatp >> HGATP_VMID_SHIFT & VMID_MASK
}

/// Whether a guest may use the mode in `hgatp`.
pub(super) fn has_mode(hgatp: u64) -> bool {
    matches!(mode(hgatp), MODE_BARE | MODE_SV39X4 | MODE_SV48X4)
}

// The bits of a table's entry.
const V: u64 = 1 << 0;
const R: u64 = 1 << 1;
const W: u64 = 1 << 2;
const X: u64 = 1 << 3;
const U: u64 = 1 << 4;
const A: u64 = 1 << 6;
const D: u64 = 1 << 7;
const RESERVED: u64 = 0x3ff << 54;
const PPN: u64 = (1 << 44) - 1;

/// Where a guest's table maps an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Translation {
    pub address: u64,
    /// The level of the leaf, which tells the size of its page.
    level: usize,
    pub access: LeafAccess,
    /// `None` without a table.
    leaf: Option<Leaf>,
}

/// An entry of a guest's table that points to no other table. It may be invalid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Leaf {
    /// Where it is.
    address: u64,
    value: u64,
    level: usize,
}

/// Find the entry for `address` in the table of a guest, which has to have one.
/// `read` is as for [`translate`]. `None` if no address can have an entry there.
fn find_leaf<E>(
    hgatp: u64,
    address: u64,
    mut read: impl FnMut(u64) -> Result<u64, E>,
) -> Result<Option<Leaf>, E> {
    let levels = if mode(hgatp) == MODE_SV39X4 { 3 } else { 4 };
    // The root is four times as large as the other tables.
    if address >> (12 + 9 * levels + 2) != 0 {
        return Ok(None);
    }
    let mut table = (hgatp & PPN) << 12;
    for level in (0..levels).rev() {
        let entries = if level == levels - 1 { 2048 } else { 512 };
        let shift = 12 + 9 * level;
        let entry_address = table + (address >> shift & (entries - 1)) * 8;
        let entry = read(entry_address)?;
        if entry & (V | R | X) != V {
            return Ok(Some(Leaf {
                address: entry_address,
                value: entry,
                level,
            }));
        }
        if entry & (W | U | A | D | RESERVED) != 0 {
            return Ok(None);
        }
        table = (entry >> 10 & PPN) << 12;
    }
    Ok(None)
}

/// Look `address` up in the table of a guest. `read` reads an entry at an address
/// of the guest. `None` if the table does not map it.
pub(super) fn translate<E>(
    hgatp: u64,
    address: u64,
    read: impl FnMut(u64) -> Result<u64, E>,
) -> Result<Option<Translation>, E> {
    if !matches!(mode(hgatp), MODE_SV39X4 | MODE_SV48X4) {
        return Ok(Some(Translation {
            address,
            level: 0,
            access: LeafAccess::ALL,
            leaf: None,
        }));
    }
    let leaf = find_leaf(hgatp, address, read)?;
    Ok(leaf.and_then(|leaf| Translation::from_leaf(leaf, address)))
}

impl Translation {
    /// What `leaf` says about `address`. `None` if it does not map it.
    fn from_leaf(leaf: Leaf, address: u64) -> Option<Self> {
        let Leaf {
            value: entry,
            level,
            ..
        } = leaf;
        let target = (entry >> 10 & PPN) << 12;
        let offset = (1 << (12 + 9 * level)) - 1;
        // The hart may leave A and D to software, and so do we.
        let is_valid = entry & (V | U | A | RESERVED) == V | U | A
            && entry & (R | W) != W
            && target & offset == 0;
        is_valid.then(|| Self {
            address: target | address & offset,
            level,
            access: LeafAccess {
                read: entry & R != 0,
                write: entry & (W | D) == W | D,
                execute: entry & X != 0,
            },
            leaf: Some(leaf),
        })
    }

    /// The pages near that of `address`, which this is the translation of, with their
    /// translations if they have one. `read` is as for [`translate`], and is used
    /// only for the page of the table that this one is from.
    pub fn neighbors(
        self,
        address: u64,
        read: impl Fn(u64) -> Option<u64> + Clone,
    ) -> impl Iterator<Item = (u64, Self)> + Clone {
        /// Has to be within one table.
        const PAGES: u64 = 64;
        let index = address >> 12 & (PAGES - 1);
        (0..PAGES)
            .filter(move |other| *other != index)
            .filter_map(move |other| {
                let move_page = |address: u64| (address & !0xfff) - (index << 12) + (other << 12);
                let neighbor = move_page(address);
                let translation = match self.leaf {
                    Some(leaf) if self.level == 0 => {
                        let address = leaf.address - index * 8 + other * 8;
                        let value = read(address)?;
                        let leaf = Leaf {
                            address,
                            value,
                            level: 0,
                        };
                        Self::from_leaf(leaf, neighbor)?
                    }
                    // The page is a part of the same larger one.
                    _ => Self {
                        address: move_page(self.address),
                        ..self
                    },
                };
                Some((neighbor, translation))
            })
    }

    pub fn allows(&self, access: Access) -> bool {
        match access {
            Access::Read => self.access.read,
            Access::Write => self.access.write,
            Access::Execute => self.access.execute,
        }
    }
}

struct Shadow {
    vcpu: VcpuId,
    /// The guest's table, with its mode and VMID.
    hgatp: u64,
    /// Ours, which the MMU code knows the table by.
    vmid: u16,
    /// Never reused, unlike the VMID.
    serial: u64,
    last_use: u64,
    /// The level of the largest page seen in the guest's table.
    largest: usize,
    /// What the shadow was made from, by region. `None` if that is not known for
    /// all of it.
    sources: Option<HashMap<u64, Source>>,
}

/// A region is what one table of a shadow's pages covers.
const REGION_SHIFT: usize = 12 + 9;
const ENTRIES: usize = 512;

/// The entries of the guest's table that the pages of a region are from.
struct Source {
    /// The first of them, or the only one if the guest has a larger page there.
    first: u64,
    level: usize,
    /// Their values when the shadow got the pages. Has the only one, or
    /// [`ENTRIES`], of which those that the shadow has no page for mean nothing.
    values: Box<[u64]>,
}

impl Source {
    fn new(leaf: Leaf) -> Self {
        let count = if leaf.level == 0 { ENTRIES } else { 1 };
        Self {
            first: leaf.address & !(count as u64 * 8 - 1),
            level: leaf.level,
            values: alloc::vec![0; count].into_boxed_slice(),
        }
    }

    fn is_of(&self, leaf: Leaf) -> bool {
        self.level == leaf.level && self.first == leaf.address & !(self.values.len() as u64 * 8 - 1)
    }

    /// Notes the value of `leaf`, which is one of the entries.
    fn set(&mut self, leaf: Leaf) {
        self.values[(leaf.address - self.first) as usize / 8] = leaf.value;
    }

    /// Takes over the current values. Returns where they changed.
    fn update(&mut self, read: impl Fn(u64) -> Option<u64>) -> Vec<Range<usize>> {
        let mut changed: Vec<Range<usize>> = Vec::new();
        for (index, value) in self.values.iter_mut().enumerate() {
            let current = read(self.first + index as u64 * 8).unwrap_or(0);
            if core::mem::replace(value, current) == current {
                continue;
            }
            match changed.last_mut() {
                Some(last) if last.end == index => last.end += 1,
                _ => changed.push(index..index + 1),
            }
        }
        changed
    }
}

impl Shadow {
    fn root(&self) -> &'static mut mmu::Stage2PageTable {
        let root = mmu::get_stage2_root(self.vmid).expect("a shadow has a root");
        // SAFETY: the root lives as long as the shadow, and the VM's lock, which
        // protects both, is held.
        unsafe { &mut *root }
    }

    /// As many regions as a fence checks. The shadow of a guest that uses more
    /// memory between fences starts again instead.
    const MAX_SOURCES: usize = 128;

    /// Remove all pages. No other hart uses the shadow.
    fn reset(&mut self) {
        mmu::reset_stage2(self.vmid);
        self.sources = Some(HashMap::new());
    }

    /// Notes where the page of `address` is from. If the region had pages from
    /// elsewhere, they go.
    fn remember_source(&mut self, address: u64, leaf: Option<Leaf>) {
        // Without either, `sources` stays `None`.
        let (Some(mut sources), Some(leaf)) = (self.sources.take(), leaf) else {
            return;
        };
        let region = address >> REGION_SHIFT;
        if let Some(source) = sources.get_mut(&region)
            && source.is_of(leaf)
        {
            source.set(leaf);
        } else {
            if !sources.contains_key(&region) && sources.len() >= Self::MAX_SOURCES {
                return;
            }
            if self.clear_region(region) {
                mmu::hfence_gvma_all();
            }
            let mut source = Source::new(leaf);
            source.set(leaf);
            sources.insert(region, source);
        }
        self.sources = Some(sources);
    }

    fn clear_region(&self, region: u64) -> bool {
        let start = region << REGION_SHIFT;
        let end = start + (1 << REGION_SHIFT);
        mmu::clear_stage2_range(self.root(), start, end, |_, _| true)
    }

    /// Remove the pages that the guest's table no longer has as they are here. No
    /// other hart uses the shadow. `read` reads an entry at an address of the
    /// guest, if it is in memory.
    fn refresh(&mut self, read: impl Fn(u64) -> Option<u64>) {
        let Some(mut sources) = self.sources.take() else {
            self.reset();
            return;
        };
        sources.retain(|&region, source| {
            let address = region << REGION_SHIFT;
            let leaf = find_leaf(self.hgatp, address, |entry| read(entry).ok_or(()));
            let is_same = matches!(leaf, Ok(Some(leaf)) if source.is_of(leaf));
            if !is_same || source.level != 0 && read(source.first) != Some(source.values[0]) {
                self.clear_region(region);
                return false;
            }
            if source.level == 0 {
                for changed in source.update(&read) {
                    let page = |index: usize| address + ((index as u64) << 12);
                    let (start, end) = (page(changed.start), page(changed.end));
                    mmu::clear_stage2_range(self.root(), start, end, |_, _| true);
                }
            }
            true
        });
        self.sources = Some(sources);
        // Even if nothing changed: a hypervisor may count on it to discard what the
        // hart has from the guest's guest's own tables as well.
        mmu::hfence_gvma_all();
    }

    /// Map the page of `address` in `root`, which is this shadow's.
    fn map(
        &mut self,
        root: &mut mmu::Stage2PageTable,
        address: u64,
        translation: &Translation,
        page: u64,
        writable: bool,
    ) -> Result<(), &'static str> {
        let access = LeafAccess {
            write: translation.access.write && writable,
            ..translation.access
        };
        self.remember_source(address, translation.leaf);
        mmu::map_shadow_page(root, address, page, access, self.vmid, translation.level)
    }

    fn is_selected(&self, is_vcpu: impl Fn(VcpuId) -> bool, guest_vmid: Option<u64>) -> bool {
        is_vcpu(self.vcpu) && guest_vmid.is_none_or(|vmid| vmid == self::vmid(self.hgatp))
    }

    /// Remove what a fence of `[start, end)` may cover. Returns whether there was
    /// anything.
    fn clear(&self, start: u64, end: u64) -> bool {
        // A fence for one address of a page is for the whole page.
        let size = 1u64 << (12 + 9 * self.largest);
        let widened = (
            start & !(size - 1),
            end.checked_next_multiple_of(size).unwrap_or(u64::MAX),
        );
        mmu::clear_stage2_range(self.root(), widened.0, widened.1, |address, level| {
            let size = 1u64 << (12 + 9 * level);
            let page = address & !(size - 1);
            page < end && start < page.saturating_add(size)
        })
    }
}

/// The shadows of a VM's vCPUs.
pub(super) struct Shadows {
    list: Vec<Shadow>,
    /// Pages of the VM that some shadow may map.
    pages: HashSet<u64>,
    clock: u64,
}

impl Shadows {
    /// As many tables as a vCPU's guests are likely to have in turn: one each, and
    /// Xvisor and others give one guest several.
    const PER_VCPU: usize = 4;
    /// The pages that one shadow may use for tables, enough for 8 GiB of memory
    /// without gaps. A guest decides how many it needs.
    const MAX_TABLES: usize = 4096;

    pub fn new() -> Self {
        Self {
            list: Vec::new(),
            pages: HashSet::new(),
            clock: 0,
        }
    }

    /// Load the shadow of `hgatp` into the current hart, on which `vcpu` runs.
    pub fn load(
        &mut self,
        vcpu: VcpuId,
        hgatp: u64,
        owner: &mut TranslationOwner,
    ) -> Result<(), &'static str> {
        self.clock += 1;
        let index = match self.find(vcpu, hgatp) {
            Some(index) => index,
            None => self.create(vcpu, hgatp)?,
        };
        let shadow = &mut self.list[index];
        shadow.last_use = self.clock;
        owner.load(shadow.root(), shadow.vmid, shadow.serial);
        Ok(())
    }

    fn find(&self, vcpu: VcpuId, hgatp: u64) -> Option<usize> {
        self.list
            .iter()
            .position(|shadow| shadow.vcpu == vcpu && shadow.hgatp == hgatp)
    }

    fn create(&mut self, vcpu: VcpuId, hgatp: u64) -> Result<usize, &'static str> {
        static NEXT_SERIAL: AtomicU64 = AtomicU64::new(1);
        let own = self.list.iter().enumerate();
        let own = own.filter(|(_, shadow)| shadow.vcpu == vcpu);
        if own.clone().count() >= Self::PER_VCPU
            && let Some((oldest, _)) = own.min_by_key(|(_, shadow)| shadow.last_use)
        {
            let shadow = self.list.swap_remove(oldest);
            // The hart may still have it loaded.
            mmu::unload_stage2();
            mmu::reset_stage2(shadow.vmid);
            free_stage2(shadow.vmid);
        }
        let vmid = alloc_vmid();
        init_stage2(vmid)?;
        self.list.push(Shadow {
            vcpu,
            hgatp,
            vmid,
            serial: NEXT_SERIAL.fetch_add(1, Ordering::Relaxed),
            last_use: self.clock,
            largest: 0,
            sources: Some(HashMap::new()),
        });
        Ok(self.list.len() - 1)
    }

    /// Map the page of `address` as `translation` says, to the host page `page`.
    /// The hart that calls this runs `vcpu`.
    pub fn map(
        &mut self,
        vcpu: VcpuId,
        hgatp: u64,
        address: u64,
        translation: &Translation,
        page: u64,
        writable: bool,
    ) -> Result<(), &'static str> {
        let index = self.find(vcpu, hgatp).ok_or("No shadow")?;
        let shadow = &mut self.list[index];
        if mmu::stage2_table_count(shadow.vmid) >= Self::MAX_TABLES {
            shadow.reset();
        }
        shadow.largest = shadow.largest.max(translation.level);
        self.pages.insert(translation.address >> 12);
        shadow.map(shadow.root(), address, translation, page, writable)
    }

    /// Map pages next to one that was just mapped, where the shadow has none yet.
    /// They are given by their address, the guest's translation, the host page and
    /// whether that is writable, and the guest's guest may never use them.
    pub fn map_ahead(
        &mut self,
        vcpu: VcpuId,
        hgatp: u64,
        pages: impl Iterator<Item = (u64, Translation, u64, bool)>,
    ) {
        let Some(index) = self.find(vcpu, hgatp) else {
            return;
        };
        // The page that was mapped is in the same table, so this needs no more of
        // them. Looking the root up for each page would take most of the time.
        let shadow = &mut self.list[index];
        let root = shadow.root();
        for (address, translation, page, writable) in pages {
            if mmu::look_up_stage2(root, address).is_some() {
                continue;
            }
            self.pages.insert(translation.address >> 12);
            // It can fail later, when the guest does need the page.
            let _ = shadow.map(root, address, &translation, page, writable);
        }
    }

    /// Do what an HFENCE.GVMA of `vcpu` asks for, on the hart that it runs on.
    /// `read` reads an entry at an address of the guest, if it is in memory.
    ///
    /// A fence for everything keeps what is still right. Linux 6.12 has one for
    /// each page that it gives a guest while a hart of that sleeps, and to lose all
    /// pages each time could keep the guest from getting anywhere.
    pub fn fence_own(
        &mut self,
        vcpu: VcpuId,
        guest_vmid: Option<u64>,
        range: Option<(u64, u64)>,
        read: impl Fn(u64) -> Option<u64>,
    ) {
        for shadow in &mut self.list {
            if !shadow.is_selected(|id| id == vcpu, guest_vmid) {
                continue;
            }
            match range {
                None => shadow.refresh(&read),
                Some((start, end)) => {
                    if shadow.clear(start, end) {
                        mmu::hfence_gvma_all();
                    }
                }
            }
        }
    }

    /// Do the same for other vCPUs, which may be running. Returns whether harts
    /// have to discard translations.
    #[must_use]
    pub fn clear(
        &mut self,
        vcpus: &[VcpuId],
        guest_vmid: Option<u64>,
        (start, end): (u64, u64),
    ) -> bool {
        // Tables stay linked, as harts may be walking them.
        self.list
            .iter()
            .filter(|shadow| shadow.is_selected(|id| vcpus.contains(&id), guest_vmid))
            .fold(false, |cleared, shadow| shadow.clear(start, end) || cleared)
    }

    /// Remove all mappings if one may be to `[address, address + size)` of the VM,
    /// which is about to change. Returns whether harts have to discard
    /// translations.
    #[must_use]
    pub fn memory_changed(&mut self, address: u64, size: u64) -> bool {
        let mut range = address >> 12..address.saturating_add(size).div_ceil(1 << 12);
        let is_mapped = if range.end - range.start < self.pages.len() as u64 {
            range.any(|page| self.pages.contains(&page))
        } else {
            self.pages.iter().any(|page| range.contains(page))
        };
        if !is_mapped {
            return false;
        }
        self.pages.clear();
        for shadow in &self.list {
            mmu::clear_stage2_range(shadow.root(), 0, u64::MAX, |_, _| true);
        }
        true
    }

    /// Free the shadows of a vCPU that no longer runs.
    pub fn forget(&mut self, vcpu: VcpuId) {
        self.list.retain(|shadow| {
            let keep = shadow.vcpu != vcpu;
            if !keep {
                free_stage2(shadow.vmid);
            }
            keep
        });
    }
}

impl Drop for Shadows {
    fn drop(&mut self) {
        for shadow in &self.list {
            free_stage2(shadow.vmid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEAF: u64 = 0xdf;
    const POINTER: u64 = 0x1;

    /// Look `address` up in Sv39x4 tables at 0x1000_0000, which have only the
    /// given entries.
    fn look_up(address: u64, entries: &[(u64, u64)]) -> Option<Translation> {
        let hgatp = MODE_SV39X4 << 60 | 0x1000_0000 >> 12;
        let read = |wanted: u64| {
            let entry = entries.iter().find(|(address, _)| *address == wanted);
            Ok::<_, ()>(entry.map_or(0, |(_, entry)| *entry))
        };
        translate(hgatp, address, read).unwrap()
    }

    #[test_case]
    fn guest_tables_are_walked_as_the_hart_would() {
        const ADDRESS: u64 = 0x100_8040_3123;
        let root = 0x1000_0000 + (ADDRESS >> 30) * 8;
        let page = |flags| {
            look_up(
                ADDRESS,
                &[
                    (root, 0x2_0000 << 10 | POINTER),
                    (0x2000_0000 + 2 * 8, 0x3_0000 << 10 | POINTER),
                    (0x3000_0000 + 3 * 8, 0x9_1234 << 10 | flags),
                ],
            )
        };
        let found = page(LEAF).unwrap();
        assert_eq!((found.address, found.level), (0x9123_4123, 0));
        assert_eq!(found.access, LeafAccess::ALL);
        // Without D, A, U and R.
        let clean = page(LEAF & !(1 << 7)).unwrap();
        assert!(clean.allows(Access::Read) && !clean.allows(Access::Write));
        assert_eq!(page(LEAF & !(1 << 6)), None);
        assert_eq!(page(LEAF & !(1 << 4)), None);
        assert_eq!(page(LEAF & !(1 << 1)), None);
        let fetch_only = page(0x59).unwrap();
        assert!(fetch_only.allows(Access::Execute) && !fetch_only.allows(Access::Read));

        let block = |ppn: u64| look_up(ADDRESS, &[(root, ppn << 10 | LEAF)]);
        let found = block(0x8_0000).unwrap();
        assert_eq!((found.address, found.level), (0x8040_3123, 2));
        assert_eq!(block(0x8_0001), None);
        assert_eq!(look_up(1 << 41, &[(0x1000_0000, LEAF)]), None);
    }

    #[test_case]
    fn neighbors_come_from_the_same_table() {
        const ADDRESS: u64 = 0x8004_3123;
        let page = Translation {
            address: 0x9123_4123,
            level: 0,
            access: LeafAccess::ALL,
            leaf: Some(Leaf {
                address: 0x3000_0000 + 0x43 * 8,
                value: 0x9_1234 << 10 | LEAF,
                level: 0,
            }),
        };
        // Only the pages after and before it, one of them not accessed yet.
        let read = |entry: u64| match (entry - 0x3000_0000) / 8 {
            0x44 => Some(0x5555 << 10 | LEAF),
            0x42 => Some(0x6666 << 10 | LEAF & !(1 << 6)),
            0x40..0x80 => Some(0),
            _ => panic!("{entry:#x}"),
        };
        let mut found = page.neighbors(ADDRESS, read);
        let (address, translation) = found.next().unwrap();
        assert_eq!((address, translation.address), (0x8004_4000, 0x555_5000));
        assert!(found.next().is_none());

        let block = Translation {
            address: 0x4004_3123,
            level: 1,
            ..page
        };
        let found = block.neighbors(ADDRESS, |_| panic!());
        assert_eq!(found.clone().count(), 63);
        for (address, translation) in found {
            assert_eq!(address - translation.address, 0x4000_0000);
        }
    }

    #[test_case]
    fn fences_clear_the_pages_they_name() {
        const PAGE: u64 = 4096;
        const HGATP: u64 = MODE_SV39X4 << 60 | 5 << HGATP_VMID_SHIFT;
        let mut shadows = Shadows::new();
        shadows.create(0, HGATP).unwrap();
        let leaf = |address, level| Translation {
            address,
            level,
            access: LeafAccess::ALL,
            leaf: None,
        };
        let small = 0x8000_0000;
        let large = 0x4000_0000;
        let map = |shadows: &mut Shadows, address, level| {
            let translation = leaf(address, level);
            let mapped = shadows.map(0, HGATP, address, &translation, 0x9000_0000, true);
            mapped.unwrap();
        };
        let has = |shadows: &Shadows, address| {
            mmu::look_up_stage2(shadows.list[0].root(), address).is_some()
        };
        map(&mut shadows, small, 0);
        map(&mut shadows, small + PAGE, 0);
        map(&mut shadows, large + PAGE, 1);

        // Another VMID, and another vCPU.
        assert!(!shadows.clear(&[0], Some(6), (0, u64::MAX)));
        assert!(!shadows.clear(&[1], None, (0, u64::MAX)));
        assert!(shadows.clear(&[0], Some(5), (small, small + PAGE)));
        assert!(!has(&shadows, small));
        assert!(has(&shadows, small + PAGE));
        // Any address of a block stands for all of it.
        assert!(shadows.clear(&[0], None, (large, large + PAGE)));
        assert!(!has(&shadows, large + PAGE));

        assert!(!shadows.memory_changed(small - PAGE, PAGE));
        assert!(shadows.memory_changed(small + PAGE, PAGE));
        assert!(!has(&shadows, small + PAGE));
    }

    #[test_case]
    fn a_fence_for_everything_keeps_what_did_not_change() {
        const HGATP: u64 = MODE_SV39X4 << 60 | 5 << HGATP_VMID_SHIFT | 0x1000_0000 >> 12;
        // One table for the pages from 0x8000_0000, and a large page after them.
        const PAGES: u64 = 0x8000_0000;
        const LARGE: u64 = 0x8020_0000;
        let entry = |ppn: u64| ppn << 10 | LEAF;
        let mut entries = HashMap::from([
            (0x1000_0010, 0x1_0010 << 10 | POINTER),
            (0x1001_0000, 0x1_0020 << 10 | POINTER),
            (0x1001_0008, entry(0x8_0200)),
            (0x1002_0000, entry(0x9_0000)),
            (0x1002_0008, entry(0x9_0001)),
            (0x1002_0018, entry(0x9_0003)),
        ]);
        let read = |entries: &HashMap<u64, u64>, address: u64| {
            Some(entries.get(&address).copied().unwrap_or(0))
        };
        let mut shadows = Shadows::new();
        shadows.create(0, HGATP).unwrap();
        for address in [PAGES, PAGES + 0x1000, PAGES + 0x3000, LARGE, LARGE + 0x5000] {
            let found = translate(HGATP, address, |at| read(&entries, at).ok_or(()));
            let translation = found.unwrap().unwrap();
            let mapped = shadows.map(0, HGATP, address, &translation, 0xa000_0000, true);
            mapped.unwrap();
        }
        let fence = |shadows: &mut Shadows, entries: &HashMap<u64, u64>| {
            shadows.fence_own(0, Some(5), None, |at| read(entries, at));
            [PAGES, PAGES + 0x1000, PAGES + 0x3000, LARGE, LARGE + 0x5000]
                .map(|address| mmu::look_up_stage2(shadows.list[0].root(), address).is_some())
        };
        assert_eq!(fence(&mut shadows, &entries), [true; 5]);

        // Another page, and no write any more.
        entries.insert(0x1002_0000, entry(0x9_0007));
        entries.insert(0x1002_0018, entry(0x9_0003) & !W);
        let kept = [false, true, false, true, true];
        assert_eq!(fence(&mut shadows, &entries), kept);
        assert_eq!(fence(&mut shadows, &entries), kept);
        entries.insert(0x1001_0008, 0);
        let kept = [false, true, false, false, false];
        assert_eq!(fence(&mut shadows, &entries), kept);

        // The same pages in another table.
        entries.insert(0x1003_0008, entry(0x9_0001));
        entries.insert(0x1001_0000, 0x1_0030 << 10 | POINTER);
        assert_eq!(fence(&mut shadows, &entries), [false; 5]);
    }
}
