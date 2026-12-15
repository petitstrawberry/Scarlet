//! Private pages of an anonymous private mapping, kept apart from its VMAs.
//!
//! A private mapping's VMAs keep one [`PrivateOverlay`] as their owner. A page
//! the mapping copies or zero-fills goes into the overlay, indexed like
//! `resolve_fault` (relative to the mapping's original start), instead of
//! into a VMA of its own: the VMAs stay as the mapping created them, as on
//! Linux, however many pages the process touches.
//!
//! Below the overlay's own pages lies its base: the owner the mapping was
//! created with (zero-filled memory, or the pages a fork left behind), or,
//! after a fork, the overlay the parent had until then. Fork freezes the
//! overlay: parent and child each continue with an empty overlay above it,
//! so neither sees the other's later writes. A frozen overlay changes only
//! when a single overlay is left above it, which then takes its pages over
//! ([`PrivateOverlay::absorb_base`]).
//!
//! Pages are freed when the overlay releases them (munmap) or drops. Either
//! happens while the address space's mappings change, never while a thread of
//! it may still reach the page through a stale translation.
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::environment::PAGE_SIZE;
use crate::mem::page::ContiguousPages;
use crate::sync::IrqRwSpinLock;

use super::{AccessKind, MemoryMappingOps, ResolveFaultError, ResolveFaultResult};

/// The owner of a new anonymous private mapping: an empty overlay over
/// zero-filled memory.
pub fn private_anonymous() -> Arc<dyn MemoryMappingOps> {
    Arc::new(PrivateOverlay::new(Some(Arc::new(
        super::anon_owner::AnonymousZeroPageOwner::new(),
    ))))
}

/// Where a page of an overlay comes from.
pub enum Backing {
    /// The overlay's own page: private to this address space, writable.
    Own(u64),
    /// A frozen overlay's page: shared with other address spaces, read-only
    /// until copied.
    Inherited(u64),
    /// No overlay holds the page: the bottom owner resolves it.
    Base(Arc<dyn MemoryMappingOps>),
    /// Nothing backs the page.
    Unbacked,
}

/// One allocation backing own pages, and how many of its pages are still in use.
struct Group {
    pages: ContiguousPages,
    live: usize,
}

struct Layer {
    /// Page index to physical page.
    pages: BTreeMap<usize, u64>,
    /// Allocations by physical start.
    groups: BTreeMap<u64, Group>,
    /// Advances with every change to what the overlay maps.
    generation: u64,
    /// The page ranges changed, by the generation that changed them, for
    /// every generation after `complete_after`.
    changes: VecDeque<(u64, usize, usize)>,
    complete_after: u64,
}

impl Layer {
    const CHANGES: usize = 64;

    fn changed(&mut self, range: Option<(usize, usize)>) {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("Private overlay generation exhausted");
        match range {
            Some((first, count)) => {
                if self.changes.len() == Self::CHANGES {
                    let (generation, _, _) = self.changes.pop_front().unwrap();
                    self.complete_after = generation;
                }
                self.changes.push_back((self.generation, first, count));
            }
            None => {
                self.changes.clear();
                self.complete_after = self.generation;
            }
        }
    }

    /// Drop one use of the group holding `pa`, returning the group once
    /// unused.
    fn unuse(&mut self, pa: u64) -> Option<ContiguousPages> {
        let (&start, group) = self.groups.range_mut(..=pa).next_back()?;
        debug_assert!(pa < start + (group.pages.len() * PAGE_SIZE) as u64);
        group.live -= 1;
        if group.live == 0 {
            return self.groups.remove(&start).map(|group| group.pages);
        }
        None
    }
}

pub struct PrivateOverlay {
    base: IrqRwSpinLock<Option<Arc<dyn MemoryMappingOps>>>,
    layer: IrqRwSpinLock<Layer>,
}

impl PrivateOverlay {
    pub fn new(base: Option<Arc<dyn MemoryMappingOps>>) -> Self {
        Self {
            base: IrqRwSpinLock::new(base),
            layer: IrqRwSpinLock::new(Layer {
                pages: BTreeMap::new(),
                groups: BTreeMap::new(),
                generation: 0,
                changes: VecDeque::new(),
                complete_after: 0,
            }),
        }
    }

    pub fn base(&self) -> Option<Arc<dyn MemoryMappingOps>> {
        self.base.read().clone()
    }

    /// Whether the overlay holds no page of its own.
    pub fn is_empty(&self) -> bool {
        self.layer.read().pages.is_empty()
    }

    /// The first owner below every overlay.
    pub fn bottom(&self) -> Option<Arc<dyn MemoryMappingOps>> {
        let mut next = self.base();
        while let Some(owner) = next {
            match owner.as_private_overlay() {
                Some(overlay) => next = overlay.base(),
                None => return Some(owner),
            }
        }
        None
    }

    /// Where page `index` comes from.
    pub fn lookup(&self, index: usize) -> Backing {
        if let Some(&pa) = self.layer.read().pages.get(&index) {
            return Backing::Own(pa);
        }
        let mut next = self.base();
        while let Some(owner) = next {
            match owner.as_private_overlay() {
                Some(overlay) => {
                    if let Some(&pa) = overlay.layer.read().pages.get(&index) {
                        return Backing::Inherited(pa);
                    }
                    next = overlay.base();
                }
                None => return Backing::Base(owner),
            }
        }
        Backing::Unbacked
    }

    /// Whether any overlay, this one or one below, holds a page of
    /// `first..first + count`.
    pub fn holds_any(&self, first: usize, count: usize) -> bool {
        let end = first.saturating_add(count);
        if self.layer.read().pages.range(first..end).next().is_some() {
            return true;
        }
        let mut next = self.base();
        while let Some(owner) = next {
            let Some(overlay) = owner.as_private_overlay() else {
                return false;
            };
            if overlay
                .layer
                .read()
                .pages
                .range(first..end)
                .next()
                .is_some()
            {
                return true;
            }
            next = overlay.base();
        }
        false
    }

    /// How many own pages directly precede `index`.
    pub fn own_run_before(&self, index: usize) -> usize {
        let layer = self.layer.read();
        let mut count = 0;
        for (&page, _) in layer.pages.range(..index).rev() {
            if page + count + 1 != index {
                break;
            }
            count += 1;
        }
        count
    }

    /// Take `pages` as the own pages from `first` on. None of them may be
    /// held already.
    pub fn insert(&self, first: usize, pages: ContiguousPages) -> Result<(), ContiguousPages> {
        let count = pages.len();
        let mut layer = self.layer.write();
        if layer.pages.range(first..first + count).next().is_some() {
            return Err(pages);
        }
        let start = pages.as_paddr();
        for offset in 0..count {
            layer
                .pages
                .insert(first + offset, start + (offset * PAGE_SIZE) as u64);
        }
        layer.groups.insert(start, Group { pages, live: count });
        layer.changed(Some((first, count)));
        Ok(())
    }

    /// The frozen overlay below this one when no other overlay rests on it.
    pub fn sole_base(&self) -> Option<Arc<dyn MemoryMappingOps>> {
        let base = self.base.read();
        base.as_ref()
            .filter(|base| base.as_private_overlay().is_some() && Arc::strong_count(base) == 1)
            .cloned()
    }

    /// Take over the pages of the frozen overlay below, which no other
    /// overlay rests on any more, and rest on its base instead. Returns the
    /// allocations no longer needed, those of the pages this overlay had
    /// already replaced: the caller drops them once no thread can reach them
    /// through a stale translation.
    pub fn absorb_base(&self) -> Vec<ContiguousPages> {
        let mut freed = Vec::new();
        let mut base = self.base.write();
        let Some(owner) = base.take() else {
            return freed;
        };
        let Some(below) = owner.as_private_overlay() else {
            *base = Some(owner);
            return freed;
        };
        if Arc::strong_count(&owner) != 1 {
            *base = Some(owner);
            return freed;
        }
        let mut layer = self.layer.write();
        let mut taken = below.layer.write();
        for (start, group) in core::mem::take(&mut taken.groups) {
            layer.groups.insert(start, group);
        }
        for (index, pa) in core::mem::take(&mut taken.pages) {
            if layer.pages.contains_key(&index) {
                freed.extend(layer.unuse(pa));
            } else {
                layer.pages.insert(index, pa);
            }
        }
        drop(taken);
        *base = below.base.write().take();
        layer.changed(None);
        drop(layer);
        drop(base);
        drop(owner);
        freed
    }

    /// The page ranges whose backing changed after `generation`, if known.
    pub fn changes_since(&self, generation: u64) -> Option<Vec<(usize, usize)>> {
        let layer = self.layer.read();
        if generation == layer.generation {
            return Some(Vec::new());
        }
        if generation < layer.complete_after || generation > layer.generation {
            return None;
        }
        Some(
            layer
                .changes
                .iter()
                .filter(|(changed, _, _)| *changed > generation)
                .map(|&(_, first, count)| (first, count))
                .collect(),
        )
    }

    /// Visit the resident pages of `first..first + count` in index order, as
    /// runs of consecutive pages backed by consecutive physical pages:
    /// `visit(first, count, pa, own)`, where `own` says the run is this
    /// overlay's own (writable) pages.
    pub fn visit_runs(
        &self,
        first: usize,
        count: usize,
        visit: &mut dyn FnMut(usize, usize, u64, bool),
    ) {
        let end = first.saturating_add(count);
        // Collect from the bottom up, each layer covering those below.
        let mut layers: Vec<Arc<dyn MemoryMappingOps>> = Vec::new();
        let mut bottom = None;
        let mut next = self.base();
        while let Some(owner) = next {
            match owner.as_private_overlay() {
                Some(overlay) => {
                    next = overlay.base();
                    layers.push(owner);
                }
                None => {
                    bottom = Some(owner);
                    break;
                }
            }
        }
        let mut pages: BTreeMap<usize, (u64, bool)> = BTreeMap::new();
        #[cfg(feature = "hosted")]
        if let Some(bottom) = &bottom {
            bottom.visit_resident_extents(first, count, &mut |page, run, pa| {
                for offset in 0..run {
                    pages.insert(page + offset, (pa + (offset * PAGE_SIZE) as u64, false));
                }
            });
        }
        #[cfg(not(feature = "hosted"))]
        let _ = bottom;
        for owner in layers.iter().rev() {
            let layer = owner.as_private_overlay().unwrap().layer.read();
            for (&page, &pa) in layer.pages.range(first..end) {
                pages.insert(page, (pa, false));
            }
        }
        for (&page, &pa) in self.layer.read().pages.range(first..end) {
            pages.insert(page, (pa, true));
        }
        let mut run: Option<(usize, usize, u64, bool)> = None;
        for (page, (pa, own)) in pages {
            if let Some((start, length, base, kind)) = run.as_mut()
                && page == *start + *length
                && pa == *base + (*length * PAGE_SIZE) as u64
                && own == *kind
            {
                *length += 1;
                continue;
            }
            if let Some((start, length, base, kind)) = run {
                visit(start, length, base, kind);
            }
            run = Some((page, 1, pa, own));
        }
        if let Some((start, length, base, kind)) = run {
            visit(start, length, base, kind);
        }
    }
}

impl MemoryMappingOps for PrivateOverlay {
    fn as_private_overlay(&self) -> Option<&PrivateOverlay> {
        Some(self)
    }

    #[cfg(feature = "hosted")]
    fn publication_generation(&self) -> Option<u64> {
        Some(self.layer.read().generation)
    }

    #[cfg(feature = "hosted")]
    fn publication_changes_since(&self, generation: u64) -> Option<Vec<(usize, usize)>> {
        self.changes_since(generation)
    }

    fn supports_private_relocation(&self) -> bool {
        true
    }

    fn supports_permission_changes(&self) -> bool {
        true
    }

    fn supports_mmap(&self) -> bool {
        false
    }

    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        Err("PrivateOverlay does not support get_mapping_info")
    }

    fn mmap_owner_name(&self) -> String {
        String::from("anonymous")
    }

    fn is_page_resident(&self, page_idx: usize) -> Option<bool> {
        match self.lookup(page_idx) {
            Backing::Own(_) | Backing::Inherited(_) => Some(true),
            Backing::Base(owner) => match owner.is_page_resident(page_idx) {
                Some(resident) => Some(resident),
                None => Some(owner.stable_physical_extent(page_idx, 1).is_some()),
            },
            Backing::Unbacked => Some(false),
        }
    }

    fn resolve_fault(
        &self,
        access: &AccessKind,
        page_idx: usize,
        vm_start: usize,
    ) -> Result<ResolveFaultResult, ResolveFaultError> {
        match self.lookup(page_idx) {
            Backing::Own(pa) | Backing::Inherited(pa) => Ok(ResolveFaultResult {
                paddr_page_base: pa,
                is_tail: false,
            }),
            Backing::Base(owner) => owner.resolve_fault(access, page_idx, vm_start),
            Backing::Unbacked => Err(ResolveFaultError::Unmapped),
        }
    }

    fn release_pages(&self, start_page_idx: usize, page_count: usize) {
        let mut layer = self.layer.write();
        let end = start_page_idx.saturating_add(page_count);
        let released: Vec<(usize, u64)> = layer
            .pages
            .range(start_page_idx..end)
            .map(|(&index, &pa)| (index, pa))
            .collect();
        if released.is_empty() {
            return;
        }
        let mut freed = Vec::new();
        for (index, pa) in released {
            layer.pages.remove(&index);
            freed.extend(layer.unuse(pa));
        }
        layer.changed(Some((start_page_idx, page_count)));
        drop(layer);
        drop(freed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::capability::memory_mapping::anon_owner::AnonymousZeroPageOwner;

    fn overlay() -> Arc<PrivateOverlay> {
        Arc::new(PrivateOverlay::new(Some(Arc::new(
            AnonymousZeroPageOwner::new(),
        ))))
    }

    fn own(overlay: &PrivateOverlay, index: usize) -> Option<u64> {
        match overlay.lookup(index) {
            Backing::Own(pa) => Some(pa),
            _ => None,
        }
    }

    #[test_case]
    fn own_pages_cover_the_base() {
        let overlay = overlay();
        assert!(matches!(overlay.lookup(3), Backing::Base(_)));
        let pages = ContiguousPages::new(2).unwrap();
        let start = pages.as_paddr();
        assert!(overlay.insert(3, pages).is_ok());
        assert_eq!(own(&overlay, 3), Some(start));
        assert_eq!(own(&overlay, 4), Some(start + PAGE_SIZE as u64));
        assert!(matches!(overlay.lookup(5), Backing::Base(_)));
        assert!(overlay.insert(4, ContiguousPages::new(1).unwrap()).is_err());
        assert_eq!(overlay.own_run_before(5), 2);
        assert!(overlay.holds_any(0, 4));
        assert!(!overlay.holds_any(5, 10));
    }

    #[test_case]
    fn release_frees_a_group_once_all_its_pages_go() {
        let overlay = overlay();
        overlay
            .insert(0, ContiguousPages::new(2).unwrap())
            .ok()
            .unwrap();
        overlay.release_pages(0, 1);
        assert!(matches!(overlay.lookup(0), Backing::Base(_)));
        assert_eq!(overlay.layer.read().groups.len(), 1);
        overlay.release_pages(1, 1);
        assert_eq!(overlay.layer.read().groups.len(), 0);
        assert!(overlay.is_empty());
    }

    #[test_case]
    fn a_frozen_overlay_is_shared_until_one_rests_on_it() {
        let frozen = overlay();
        frozen
            .insert(0, ContiguousPages::new(2).unwrap())
            .ok()
            .unwrap();
        let shared: Arc<dyn MemoryMappingOps> = frozen.clone();
        drop(frozen);
        let parent = PrivateOverlay::new(Some(shared.clone()));
        let child = PrivateOverlay::new(Some(shared.clone()));
        drop(shared);
        assert!(matches!(parent.lookup(1), Backing::Inherited(_)));
        // The parent replaces page 1; both still share the frozen pages.
        parent
            .insert(1, ContiguousPages::new(1).unwrap())
            .ok()
            .unwrap();
        assert!(parent.sole_base().is_none());
        assert!(parent.absorb_base().is_empty());
        assert!(matches!(child.lookup(1), Backing::Inherited(_)));
        // The child goes: the parent takes page 0 over and frees the frozen
        // page 1 it had replaced.
        drop(child);
        assert!(parent.sole_base().is_some());
        let freed = parent.absorb_base();
        assert_eq!(freed.len(), 0, "page 0 keeps the frozen group alive");
        assert!(matches!(parent.lookup(0), Backing::Own(_)));
        assert!(matches!(parent.lookup(1), Backing::Own(_)));
        assert!(matches!(parent.lookup(2), Backing::Base(_)));
        assert!(parent.sole_base().is_none());
        // Releasing page 0 now frees the frozen group.
        parent.release_pages(0, 1);
        assert_eq!(parent.layer.read().groups.len(), 1);
    }

    #[test_case]
    fn changes_are_known_until_the_log_overflows() {
        let overlay = overlay();
        let start = overlay.layer.read().generation;
        overlay
            .insert(5, ContiguousPages::new(1).unwrap())
            .ok()
            .unwrap();
        overlay.release_pages(5, 1);
        assert_eq!(
            overlay.changes_since(start),
            Some(alloc::vec![(5, 1), (5, 1)])
        );
        let now = overlay.layer.read().generation;
        assert_eq!(overlay.changes_since(now), Some(Vec::new()));
        for index in 0..Layer::CHANGES {
            overlay
                .insert(100 + index, ContiguousPages::new(1).unwrap())
                .ok()
                .unwrap();
        }
        assert_eq!(overlay.changes_since(start), None);
    }

    #[test_case]
    fn runs_join_consecutive_pages_of_one_kind() {
        let frozen = overlay();
        frozen
            .insert(0, ContiguousPages::new(4).unwrap())
            .ok()
            .unwrap();
        let below: Arc<dyn MemoryMappingOps> = frozen;
        let top = PrivateOverlay::new(Some(below));
        top.insert(2, ContiguousPages::new(1).unwrap())
            .ok()
            .unwrap();
        let mut runs = Vec::new();
        top.visit_runs(0, 8, &mut |first, count, _, own| {
            runs.push((first, count, own))
        });
        assert_eq!(runs, [(0, 2, false), (2, 1, true), (3, 1, false)]);
    }
}
