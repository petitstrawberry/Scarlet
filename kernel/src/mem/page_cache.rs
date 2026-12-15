//! Global Page Cache Manager
//!
//! Provides a unified page cache for all filesystem operations (read/write/mmap).
//! This cache is shared across all file objects pointing to the same file,
//! ensuring consistency and memory efficiency.
//!
//! # Phase 0 Implementation
//!
//! Current implementation includes:
//! - Page allocation and caching with CacheId-based indexing
//! - Pin-based protection against eviction during active use
//! - Dirty page tracking for write operations
//! - Object-level locking for mmap support
//! - Flush operations for writeback
//! - Bounded reclaim of clean, unpinned, unmapped pages
//!
//! Not yet implemented:
//! - LOADING state coordination for concurrent access
//! - Integration with filesystem read/write operations (Phase 1)
//! - Demand paging for mmap (Phase 2)
//!
//! # Usage
//!
//! ```rust,no_run
//! use crate::mem::page_cache::PageCacheManager;
//!
//! let paddr = PageCacheManager::global().get_or_create_pinned(cache_id, page_index, |paddr| {
//!     // Load page content from disk to paddr
//!     Ok(())
//! })?;
//! // Use the page...
//! PageCacheManager::global().unpin(cache_id, page_index);
//! ```

use crate::sync::{IrqRwSpinLock, IrqSpinLock};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::ops::Bound;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::fs::vfs_v2::cache::CacheId;
use crate::mem::page::ContiguousPages;

/// Page index within a file (0, 1, 2, ...)
pub type PageIndex = u64;

/// Physical address of a page
pub type PhysicalAddress = u64;

const RECLAIM_BATCH_PAGES: usize = 64;
const RECLAIM_SCAN_BUDGET: usize = 256;

/// Entry in the page cache representing a single cached page
pub struct PageCacheEntry {
    /// Page allocation from PMM (owns the memory)
    allocation: ContiguousPages,
    /// Pin count - number of active short-term accesses
    /// Pages with pin_count > 0 cannot be evicted
    pin_count: AtomicUsize,
    /// Dirty flag - true if page has been modified and needs writeback
    is_dirty: AtomicUsize, // Using AtomicUsize as AtomicBool
    /// The owning node has disappeared; reclaim after its final external pin.
    retired: bool,
}

impl PageCacheEntry {
    /// Create a new page cache entry
    fn new(allocation: ContiguousPages) -> Self {
        Self {
            allocation,
            pin_count: AtomicUsize::new(0),
            is_dirty: AtomicUsize::new(0),
            retired: false,
        }
    }

    /// Get the physical address
    #[inline]
    pub fn paddr(&self) -> PhysicalAddress {
        self.allocation.as_paddr()
    }

    /// Increment pin count
    #[inline]
    fn pin(&self) {
        self.pin_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrement pin count
    #[inline]
    fn unpin(&self) {
        self.pin_count.fetch_sub(1, Ordering::Relaxed);
    }

    /// Get current pin count
    #[inline]
    fn pin_count(&self) -> usize {
        self.pin_count.load(Ordering::Relaxed)
    }

    /// Mark page as dirty
    #[inline]
    fn mark_dirty(&self) {
        self.is_dirty.store(1, Ordering::Relaxed);
    }

    /// Check if page is dirty
    #[inline]
    fn is_dirty(&self) -> bool {
        self.is_dirty.load(Ordering::Relaxed) != 0
    }
}

/// Global page cache manager
///
/// Manages all cached pages for filesystem operations. Uses (CacheId, PageIndex)
/// as the key to uniquely identify pages across the entire system.
pub struct PageCacheManager {
    /// Map from (CacheId, PageIndex) to cached page entry
    entries: IrqRwSpinLock<BTreeMap<(CacheId, PageIndex), PageCacheEntry>>,
    /// Live metadata shared by all handles to page-cache-backed files.
    object_metadata: IrqRwSpinLock<BTreeMap<CacheId, CachedObjectMetadata>>,
    /// Object-level lock counts for eviction prevention
    /// Maps CacheId to lock count (>0 means object is unevictable)
    object_locks: IrqRwSpinLock<BTreeMap<CacheId, usize>>,
    /// Last entry examined by clean-page reclamation.
    reclaim_cursor: IrqSpinLock<Option<(CacheId, PageIndex)>>,
}

#[derive(Clone, Copy)]
struct CachedObjectMetadata {
    size: usize,
    modified_time: Option<u64>,
    changed_time: Option<u64>,
}

impl PageCacheManager {
    /// Create a new empty page cache manager
    pub const fn new() -> Self {
        Self {
            entries: IrqRwSpinLock::new(BTreeMap::new()),
            object_metadata: IrqRwSpinLock::new(BTreeMap::new()),
            object_locks: IrqRwSpinLock::new(BTreeMap::new()),
            reclaim_cursor: IrqSpinLock::new(None),
        }
    }

    /// Global singleton accessor
    #[inline]
    pub fn global() -> &'static PageCacheManager {
        &GLOBAL_PAGE_CACHE
    }

    /// Get a page, pinning it to prevent eviction during access
    ///
    /// If the page is not in cache, calls the `loader` callback to load it.
    /// Returns the physical address of the page with pin_count incremented.
    ///
    /// # Arguments
    /// * `id` - Cache identifier (filesystem + file)
    /// * `index` - Page index within the file
    /// * `loader` - Callback to load the page if not cached. Receives the allocated
    ///              physical address and should fill it with page content.
    ///
    /// # Returns
    /// Physical address of the pinned page
    pub fn get_or_create_pinned<F>(
        &self,
        id: CacheId,
        index: PageIndex,
        loader: F,
    ) -> Result<PhysicalAddress, &'static str>
    where
        F: FnOnce(PhysicalAddress) -> Result<(), &'static str>,
    {
        let key = (id, index);

        // Fast path: page already cached (read lock)
        if let Some(entry) = self.entries.read().get(&key) {
            entry.pin();
            return Ok(entry.paddr());
        }

        // Slow path: allocate new page from PMM and load content (may race; acceptable)
        let allocation =
            ContiguousPages::new(1).ok_or("Failed to allocate page from PMM for cache")?;
        let paddr = allocation.as_paddr();

        // Call loader to fill the page with content
        loader(paddr)?;

        // Acquire write lock and insert if still missing
        let mut map = self.entries.write();
        if let Some(existing) = map.get(&key) {
            // Someone else inserted meanwhile; reuse it and drop our allocation
            existing.pin();
            return Ok(existing.paddr());
        }

        // Create cache entry with pin_count = 1 and insert
        let entry = PageCacheEntry::new(allocation);
        entry.pin();
        map.insert(key, entry);

        Ok(paddr)
    }

    /// Try to get a pinned page without triggering I/O
    ///
    /// Returns Some(paddr) if the page is already cached, None otherwise.
    /// If successful, increments pin_count.
    /// The physical addresses of `count` pages from `first` that are cached,
    /// in order, `None` for the others; one lookup under one lock, loading
    /// nothing. Like a pin dropped at once, this keeps no page from eviction.
    pub fn resident_range(
        &self,
        id: CacheId,
        first: PageIndex,
        count: usize,
    ) -> alloc::vec::Vec<Option<PhysicalAddress>> {
        let mut pages = alloc::vec![None; count];
        let end = first.saturating_add(count as PageIndex);
        for (&(_, index), entry) in self.entries.read().range((id, first)..(id, end)) {
            pages[(index - first) as usize] = Some(entry.paddr());
        }
        pages
    }

    pub fn try_get_pinned(&self, id: CacheId, index: PageIndex) -> Option<PhysicalAddress> {
        let key = (id, index);
        self.entries.read().get(&key).map(|entry| {
            entry.pin();
            entry.paddr()
        })
    }

    /// Pin a range, loading all missing pages with one filesystem callback.
    ///
    /// The callback receives ordered `(index, physical address)` pairs for
    /// private, zeroed allocations. It runs without the cache lock and may
    /// combine adjacent pages into block I/O. Pages are published only after
    /// the complete load succeeds. A concurrent insertion wins, preserving
    /// cached writes instead of overwriting them with older disk contents.
    /// Callers should bound the range to limit temporary allocations.
    pub fn pin_or_load_range<F>(
        &self,
        id: CacheId,
        first: PageIndex,
        count: usize,
        loader: F,
    ) -> Result<Vec<PinnedPage>, &'static str>
    where
        F: FnOnce(&[(PageIndex, PhysicalAddress)]) -> Result<(), &'static str>,
    {
        first
            .checked_add(count as u64)
            .ok_or("Page range overflow")?;
        let mut pages = Vec::with_capacity(count);
        let mut pending = Vec::new();
        let mut targets = Vec::new();
        for offset in 0..count {
            let index = first + offset as u64;
            if let Some(paddr) = self.try_get_pinned(id, index) {
                pages.push(Some(PinnedPage { id, index, paddr }));
            } else {
                let allocation = ContiguousPages::new(1).ok_or("Page cache allocation failed")?;
                targets.push((index, allocation.as_paddr()));
                pending.push((offset, index, allocation));
                pages.push(None);
            }
        }

        if !targets.is_empty() {
            loader(&targets)?;
            for (offset, index, allocation) in pending {
                let paddr = {
                    let mut map = self.entries.write();
                    let entry = map
                        .entry((id, index))
                        .or_insert_with(|| PageCacheEntry::new(allocation));
                    entry.pin();
                    entry.paddr()
                };
                pages[offset] = Some(PinnedPage { id, index, paddr });
            }
        }
        Ok(pages
            .into_iter()
            .map(|page| page.expect("loaded page"))
            .collect())
    }

    /// Unpin a page, allowing it to be evicted
    ///
    /// Decrements the pin count. When pin_count reaches 0, the page
    /// becomes eligible for eviction (if not locked).
    pub fn unpin(&self, id: CacheId, index: PageIndex) {
        let should_reclaim = self.entries.read().get(&(id, index)).is_some_and(|entry| {
            entry.unpin();
            entry.retired && entry.pin_count() == 0
        });
        if should_reclaim {
            let mut entries = self.entries.write();
            if entries
                .get(&(id, index))
                .is_some_and(|entry| entry.retired && entry.pin_count() == 0)
            {
                entries.remove(&(id, index));
            }
        }
    }

    /// Mark a page as dirty (modified)
    ///
    /// Dirty pages will be written back to storage during flush or eviction.
    pub fn mark_dirty(&self, id: CacheId, index: PageIndex) {
        if let Some(entry) = self.entries.read().get(&(id, index)) {
            entry.mark_dirty();
        }
    }

    /// Record the current cached size for an object.
    pub fn record_object_size(&self, id: CacheId, size: usize) {
        self.object_metadata
            .write()
            .entry(id)
            .or_insert(CachedObjectMetadata {
                size,
                modified_time: None,
                changed_time: None,
            })
            .size = size;
    }

    /// Return the current cached size for an object if one has been recorded.
    pub fn cached_object_size(&self, id: CacheId) -> Option<usize> {
        self.object_metadata.read().get(&id).map(|meta| meta.size)
    }

    /// Record a completed write without shrinking the file on an overwrite.
    ///
    /// `write_end` is the first byte after the written range. `stored_size` is
    /// used only when no live size has been recorded, so stale on-disk metadata
    /// cannot undo a cached truncation. `modified_time` is Unix time in seconds;
    /// `None` preserves the previous timestamp when the wall clock is unavailable.
    pub fn record_object_write(
        &self,
        id: CacheId,
        write_end: usize,
        stored_size: usize,
        modified_time: Option<u64>,
    ) {
        let mut objects = self.object_metadata.write();
        let metadata = objects.entry(id).or_insert(CachedObjectMetadata {
            size: stored_size,
            modified_time: None,
            changed_time: None,
        });
        metadata.size = metadata.size.max(write_end);
        if let Some(time) = modified_time {
            metadata.modified_time = Some(time);
            metadata.changed_time = Some(time);
        }
    }

    /// Return the last cached write time in seconds since the Unix epoch.
    pub fn cached_object_modified_time(&self, id: CacheId) -> Option<u64> {
        self.object_metadata
            .read()
            .get(&id)
            .and_then(|metadata| metadata.modified_time)
    }

    /// Return the last inode change time independently of user-selected mtime.
    pub fn cached_object_changed_time(&self, id: CacheId) -> Option<u64> {
        self.object_metadata
            .read()
            .get(&id)
            .and_then(|metadata| metadata.changed_time)
    }

    /// Publish explicit timestamps for a page-cache-backed file without
    /// replacing its live size or changing an omitted mtime.
    pub fn set_object_times(
        &self,
        id: CacheId,
        stored_size: usize,
        modified_time: Option<u64>,
        changed_time: u64,
    ) {
        let mut objects = self.object_metadata.write();
        let metadata = objects.entry(id).or_insert(CachedObjectMetadata {
            size: stored_size,
            modified_time: None,
            changed_time: None,
        });
        if let Some(time) = modified_time {
            metadata.modified_time = Some(time);
        }
        metadata.changed_time = Some(changed_time);
    }

    /// Set object-level lock (prevents eviction of all pages for this object)
    ///
    /// Used during mmap to keep all mapped pages resident.
    /// Phase 0: Simple implementation - lock entire object during mmap.
    pub fn set_object_locked(&self, id: CacheId, locked: bool) {
        // Exclusive acquisition waits for reclaim's object-locks read guard,
        // then publishes the mapping exclusion before the caller pins pages.
        let mut locks = self.object_locks.write();
        if locked {
            *locks.entry(id).or_insert(0) += 1;
        } else if let Some(count) = locks.get_mut(&id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                locks.remove(&id);
            }
        }
    }

    /// Check if an object is locked (unevictable)
    fn is_object_locked(&self, id: CacheId) -> bool {
        self.object_locks
            .read()
            .get(&id)
            .map_or(false, |&count| count > 0)
    }

    /// Flush dirty pages for a specific cache object
    ///
    /// Writes all dirty pages back to storage using the provided writer callback.
    /// Only flushes pages with pin_count == 0 to avoid writing pages being modified.
    ///
    /// # Arguments
    /// * `id` - Cache identifier
    /// * `writer` - Callback to write a page. Receives (page_index, paddr)
    pub fn flush<F>(&self, id: CacheId, mut writer: F) -> Result<(), &'static str>
    where
        F: FnMut(PageIndex, PhysicalAddress) -> Result<(), &'static str>,
    {
        // Collect targets under read lock to minimize lock contention
        let mut targets: alloc::vec::Vec<(PageIndex, PhysicalAddress)> = alloc::vec::Vec::new();
        {
            let map = self.entries.read();
            for (&(_, page_index), entry) in map.range((id, 0)..=(id, PageIndex::MAX)) {
                if entry.is_dirty() && entry.pin_count() == 0 {
                    targets.push((page_index, entry.paddr()));
                }
            }
        }

        // Perform writes without holding the map lock; then clear dirty flags
        for (page_index, paddr) in targets.into_iter() {
            writer(page_index, paddr)?;
            if let Some(entry) = self.entries.read().get(&(id, page_index)) {
                entry.is_dirty.store(0, Ordering::SeqCst);
            }
        }
        Ok(())
    }

    /// Flush all currently unpinned dirty pages for one object in a single
    /// filesystem transaction.
    ///
    /// Filesystems that need to allocate block maps or update inode metadata
    /// should prefer this over [`Self::flush`]. The batch callback can retain a
    /// bounded write buffer and commit the inode once instead of rebuilding
    /// whole-file state for every page.
    pub fn flush_batch<F>(&self, id: CacheId, writer: F) -> Result<(), &'static str>
    where
        F: FnOnce(&[(PageIndex, PhysicalAddress)]) -> Result<(), &'static str>,
    {
        let targets = {
            let map = self.entries.read();
            map.range((id, 0)..=(id, PageIndex::MAX))
                .filter_map(|(&(_, page_index), entry)| {
                    (entry.is_dirty() && entry.pin_count() == 0)
                        .then_some((page_index, entry.paddr()))
                })
                .collect::<alloc::vec::Vec<_>>()
        };

        if targets.is_empty() {
            return Ok(());
        }
        writer(&targets)?;
        let map = self.entries.read();
        for (page_index, _) in targets {
            if let Some(entry) = map.get(&(id, page_index)) {
                entry.is_dirty.store(0, Ordering::SeqCst);
            }
        }
        Ok(())
    }

    /// Return whether an object still owns any dirty cache page.
    pub fn has_dirty_pages(&self, id: CacheId) -> bool {
        // Closing one file must not scan every cached page with IRQs disabled.
        // Prefix initialization can leave hundreds of thousands of unrelated
        // pages in this global tree. Include the last index without incrementing
        // CacheId, which would overflow for the maximum ID.
        self.entries
            .read()
            .range((id, 0)..=(id, PageIndex::MAX))
            .any(|(_, entry)| entry.is_dirty())
    }

    /// Evict up to `max_pages` clean, unpinned pages from unlocked objects.
    ///
    /// This path may run from a VM fault retry while unrelated IRQ-safe locks
    /// are held, so both cache-map locks are acquired nonblockingly and
    /// contention returns zero reclaimed pages. It performs no heap allocation
    /// and examines at most 256 entries per call. A persisted cursor resumes
    /// after the last examined key and wraps once, preventing a large dirty or
    /// pinned prefix from consuming every retry. Retired entries remain under
    /// the existing retire/unpin protocol.
    ///
    /// Lock order is `object_locks` (read), `entries` (write), then the reclaim
    /// cursor. The cursor is acquired after both maps and is used only here, so
    /// it cannot form a cycle. An mmap lock acquisition takes `object_locks`
    /// exclusively, so it either completes before this scan and excludes the
    /// object, or waits until eviction leaves the entries map. Pin, dirty,
    /// retire, and reload operations take an `entries` read/write guard, which
    /// the exclusive eviction guard excludes. Evicted allocations are dropped
    /// only after all three guards are released.
    pub fn reclaim_clean_pages(&self, max_pages: usize) -> usize {
        let limit = max_pages.min(RECLAIM_BATCH_PAGES);
        if limit == 0 {
            return 0;
        }

        let mut keys = [None; RECLAIM_BATCH_PAGES];
        let mut evicted: [Option<PageCacheEntry>; RECLAIM_BATCH_PAGES] =
            core::array::from_fn(|_| None);
        let reclaimed;
        {
            let Some(object_locks) = self.object_locks.try_read() else {
                return 0;
            };
            let Some(mut entries) = self.entries.try_write() else {
                return 0;
            };
            let Some(mut cursor) = self.reclaim_cursor.try_lock() else {
                return 0;
            };

            let resume = *cursor;
            let mut candidates = 0;
            {
                let mut scanned = 0;
                macro_rules! consider {
                    ($key:expr, $entry:expr) => {{
                        if scanned == RECLAIM_SCAN_BUDGET || candidates == limit {
                            break;
                        }
                        let key = $key;
                        let entry: &PageCacheEntry = $entry;
                        scanned += 1;
                        *cursor = Some(key);
                        let mapped = object_locks.get(&key.0).is_some_and(|&count| count > 0);
                        if !entry.retired && !entry.is_dirty() && entry.pin_count() == 0 && !mapped
                        {
                            keys[candidates] = Some(key);
                            candidates += 1;
                        }
                    }};
                };

                let start = resume.map_or(Bound::Unbounded, Bound::Excluded);
                for (&key, entry) in entries.range((start, Bound::Unbounded)) {
                    consider!(key, entry);
                }
                if scanned < RECLAIM_SCAN_BUDGET && candidates < limit {
                    if let Some(resume_key) = resume {
                        for (&key, entry) in entries.iter() {
                            if key > resume_key {
                                break;
                            }
                            consider!(key, entry);
                        }
                    }
                }
            }

            let mut removed = 0;
            for candidate in &keys[..candidates] {
                let Some(key) = *candidate else {
                    continue;
                };
                if let Some(entry) = entries.remove(&key) {
                    evicted[removed] = Some(entry);
                    removed += 1;
                }
            }
            reclaimed = removed;
        }

        // ContiguousPages::drop returns pages to PMM and must run unlocked.
        drop(evicted);
        reclaimed
    }

    /// Persist retained dirty pages during a serialized truncate, including
    /// pages already pinned by readers or mappings. The caller must exclude
    /// concurrent data modifications and cache invalidation for this object.
    /// Pins protect each bounded batch while the writer runs without cache locks.
    pub fn flush_dirty_range<F>(
        &self,
        id: CacheId,
        end_page: PageIndex,
        mut writer: F,
    ) -> Result<(), &'static str>
    where
        F: FnMut(&[(PageIndex, PhysicalAddress)]) -> Result<(), &'static str>,
    {
        const BATCH_PAGES: usize = 64;
        let mut targets = Vec::new();
        targets
            .try_reserve_exact(BATCH_PAGES)
            .map_err(|_| "Cannot allocate truncate page batch")?;
        let mut first = 0;
        while first < end_page {
            targets.clear();
            {
                let entries = self.entries.read();
                for (&(_, index), entry) in entries.range((id, first)..(id, end_page)) {
                    if entry.is_dirty() {
                        entry.pin();
                        targets.push((index, entry.paddr()));
                        if targets.len() == BATCH_PAGES {
                            break;
                        }
                    }
                }
            }
            let Some(&(last, _)) = targets.last() else {
                break;
            };
            let result = writer(&targets);
            // Release our pins on both success and error; external pins remain.
            {
                let entries = self.entries.read();
                for &(index, _) in &targets {
                    if let Some(entry) = entries.get(&(id, index)) {
                        if result.is_ok() {
                            entry.is_dirty.store(0, Ordering::SeqCst);
                        }
                        entry.unpin();
                    }
                }
            }
            result?;
            first = last + 1;
        }
        Ok(())
    }

    /// Get or load a page and return an RAII guard that unpins on drop.
    #[inline]
    pub fn pin_or_load<F>(
        &self,
        id: CacheId,
        index: PageIndex,
        loader: F,
    ) -> Result<PinnedPage, &'static str>
    where
        F: FnOnce(PhysicalAddress) -> Result<(), &'static str>,
    {
        let paddr = self.get_or_create_pinned(id, index, loader)?;
        Ok(PinnedPage { id, index, paddr })
    }

    /// Try to pin an already cached page and return an RAII guard.
    #[inline]
    pub fn try_pin(&self, id: CacheId, index: PageIndex) -> Option<PinnedPage> {
        self.try_get_pinned(id, index)
            .map(|paddr| PinnedPage { id, index, paddr })
    }

    /// Zero cached bytes removed by a truncate without allocating sparse holes.
    ///
    /// The caller must serialize the object's data operations. Keep the pages
    /// themselves alive: existing pins and mmap mappings may still refer to
    /// their physical addresses. The work is bounded by cached pages, rather
    /// than by the previous logical length, and cannot fail after zeroing starts.
    /// Metadata/size publication remains the caller's responsibility.
    pub fn zero_cached_tail(&self, id: CacheId, size: usize) {
        use crate::environment::PAGE_SIZE;
        use crate::vm::addr::phys_to_virt;

        let first_page = (size / PAGE_SIZE) as PageIndex;
        let tail_offset = size % PAGE_SIZE;
        let entries = self.entries.write();
        for (&(_, index), entry) in entries.range((id, first_page)..=(id, PageIndex::MAX)) {
            let offset = if index == first_page { tail_offset } else { 0 };
            // SAFETY: the cache owns this full page while the entries lock is
            // held, and the caller holds its file's data-operation lock.
            unsafe {
                core::ptr::write_bytes(
                    (phys_to_virt(entry.paddr()) as *mut u8).add(offset),
                    0,
                    PAGE_SIZE - offset,
                );
            }
            entry.mark_dirty();
        }
    }

    /// Retire the data of a permanently destroyed node. Its CacheId must not
    /// be reused. Existing page guards may outlive the node, so release pinned
    /// pages on final unpin instead of invalidating their physical addresses.
    /// Unlike invalidation, this operation neither allocates nor frees a pin.
    pub fn retire_object(&self, id: CacheId) {
        self.entries.write().retain(|&(cache_id, _), entry| {
            if cache_id != id {
                return true;
            }
            entry.retired = true;
            entry.pin_count() != 0
        });
        self.object_metadata.write().remove(&id);
    }

    /// Invalidate (drop) all cached pages belonging to the given CacheId.
    ///
    /// This is used when a file is removed (unlink) so that subsequent
    /// lookups / recreations do not observe stale cached content that
    /// belonged to the old incarnation of the file.
    pub fn invalidate(&self, id: CacheId) {
        // Collect keys first under read lock to minimize time with write lock
        let mut to_remove: alloc::vec::Vec<(CacheId, PageIndex)> = alloc::vec::Vec::new();
        {
            let map = self.entries.read();
            for (&key, _) in map.range((id, 0)..=(id, PageIndex::MAX)) {
                to_remove.push(key);
            }
        }
        if !to_remove.is_empty() {
            let mut map = self.entries.write();
            for key in to_remove.into_iter() {
                map.remove(&key);
            }
        }
        self.object_metadata.write().remove(&id);
    }
}

/// RAII guard for a pinned page.
///
/// Unpins the page on Drop. Provides helpers to access the page and mark it dirty.
pub struct PinnedPage {
    id: CacheId,
    index: PageIndex,
    paddr: PhysicalAddress,
}

impl PinnedPage {
    /// Physical address of the pinned page
    #[inline]
    pub fn paddr(&self) -> PhysicalAddress {
        self.paddr
    }

    /// Cache identifier
    #[inline]
    pub fn id(&self) -> CacheId {
        self.id
    }

    /// Page index within the object
    #[inline]
    pub fn index(&self) -> PageIndex {
        self.index
    }

    /// Mark this page dirty
    #[inline]
    pub fn mark_dirty(&self) {
        PageCacheManager::global().mark_dirty(self.id, self.index);
    }
}

impl Drop for PinnedPage {
    fn drop(&mut self) {
        PageCacheManager::global().unpin(self.id, self.index);
    }
}

/// Global page cache instance
///
pub static GLOBAL_PAGE_CACHE: PageCacheManager = PageCacheManager::new();

// Note: Callers should access the cache via `PageCacheManager::global()`.

// TODO (Phase 2): Replace single global structure with sharded structure:
// - Hash (CacheId, PageIndex) -> shard index (e.g. 16 or 32 shards)
// - Each shard: IrqSpinLock/PageCacheShard { entries }
// - object_locks separated or distributed
// Instance methods remain the stable API; callers use PageCacheManager::global().

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn object_flush_and_invalidate_preserve_neighboring_cached_files() {
        let cache = PageCacheManager::new();
        let before = CacheId::new(u64::MAX - 2);
        let target = CacheId::new(u64::MAX - 1);
        let after = CacheId::new(u64::MAX);
        // Boundary indexes and the maximum ID must not escape the object's
        // range. A dirty page held by a reader must survive ordinary flushes.
        for (id, index, pinned) in [
            (before, 0, false),
            (target, 0, false),
            (target, 1, true),
            (target, PageIndex::MAX, false),
            (after, PageIndex::MAX, false),
        ] {
            cache.get_or_create_pinned(id, index, |_| Ok(())).unwrap();
            cache.mark_dirty(id, index);
            if !pinned {
                cache.unpin(id, index);
            }
        }
        assert!(!cache.has_dirty_pages(CacheId::new(0)));
        assert_eq!(
            cache.flush_batch(target, |pages| {
                assert_eq!(
                    pages.iter().map(|page| page.0).collect::<Vec<_>>(),
                    [0, PageIndex::MAX]
                );
                Err("injected write error")
            }),
            Err("injected write error")
        );
        let mut written = Vec::new();
        cache
            .flush(target, |index, _| {
                written.push(index);
                Ok(())
            })
            .unwrap();
        assert_eq!(written, [0, PageIndex::MAX]);
        assert!(cache.has_dirty_pages(target));
        cache.unpin(target, 1);
        cache
            .flush_batch(target, |pages| {
                assert_eq!(pages.len(), 1);
                assert_eq!(pages[0].0, 1);
                Ok(())
            })
            .unwrap();
        assert!(!cache.has_dirty_pages(target));
        cache.invalidate(target);
        assert!(cache.entries.read().get(&(target, 0)).is_none());
        assert!(
            cache
                .entries
                .read()
                .get(&(target, PageIndex::MAX))
                .is_none()
        );
        assert!(cache.has_dirty_pages(before));
        assert!(cache.has_dirty_pages(after));
        cache
            .flush_batch(after, |pages| {
                assert_eq!(pages.len(), 1);
                assert_eq!(pages[0].0, PageIndex::MAX);
                Ok(())
            })
            .unwrap();
        assert!(!cache.has_dirty_pages(after));
        cache.invalidate(after);
        assert!(cache.has_dirty_pages(before));
    }

    #[test_case]
    fn retained_dirty_flush_releases_only_its_pins_on_error() {
        let cache = PageCacheManager::new();
        let id = CacheId::new(1);
        let paddr = cache.get_or_create_pinned(id, 7, |_| Ok(())).unwrap();
        cache.mark_dirty(id, 7);
        let result = cache.flush_dirty_range(id, 8, |pages| {
            assert_eq!(pages, &[(7, paddr)]);
            assert_eq!(cache.entries.read().get(&(id, 7)).unwrap().pin_count(), 2);
            Err("injected write error")
        });
        assert_eq!(result, Err("injected write error"));
        assert!(cache.has_dirty_pages(id));
        assert_eq!(cache.entries.read().get(&(id, 7)).unwrap().pin_count(), 1);
        cache.flush_dirty_range(id, 8, |_| Ok(())).unwrap();
        assert!(!cache.has_dirty_pages(id));
        assert_eq!(cache.entries.read().get(&(id, 7)).unwrap().pin_count(), 1);
        cache.unpin(id, 7);
    }

    #[test_case]
    fn overwrite_preserves_size_and_updates_timestamp() {
        let cache = PageCacheManager::new();
        let id = CacheId::new(1);
        cache.record_object_write(id, 20, 100, Some(123));
        assert_eq!(cache.cached_object_size(id), Some(100));
        assert_eq!(cache.cached_object_modified_time(id), Some(123));
        assert_eq!(cache.cached_object_changed_time(id), Some(123));

        cache.record_object_write(id, 200, 100, Some(124));
        cache.record_object_write(id, 50, 100, None);
        assert_eq!(cache.cached_object_size(id), Some(200));
        assert_eq!(cache.cached_object_modified_time(id), Some(124));
        assert_eq!(cache.cached_object_changed_time(id), Some(124));
    }

    #[test_case]
    fn write_after_truncate_ignores_stale_stored_size() {
        let cache = PageCacheManager::new();
        let id = CacheId::new(1);
        cache.record_object_write(id, 200, 100, Some(123));
        cache.record_object_size(id, 10);
        cache.record_object_write(id, 20, 200, Some(124));
        assert_eq!(cache.cached_object_size(id), Some(20));
        assert_eq!(cache.cached_object_modified_time(id), Some(124));
    }

    #[test_case]
    fn invalidate_removes_metadata_without_cached_pages() {
        let cache = PageCacheManager::new();
        let id = CacheId::new(1);
        cache.record_object_write(id, 20, 100, Some(123));
        cache.invalidate(id);
        assert_eq!(cache.cached_object_size(id), None);
        assert_eq!(cache.cached_object_modified_time(id), None);
        assert_eq!(cache.cached_object_changed_time(id), None);
    }

    #[test_case]
    fn explicit_mtime_keeps_change_time_and_live_size_separate() {
        let cache = PageCacheManager::new();
        let id = CacheId::new(1);
        cache.record_object_write(id, 200, 100, Some(123));
        cache.set_object_times(id, 100, Some(5), 124);
        assert_eq!(cache.cached_object_size(id), Some(200));
        assert_eq!(cache.cached_object_modified_time(id), Some(5));
        assert_eq!(cache.cached_object_changed_time(id), Some(124));

        // An access-time-only update changes ctime without changing mtime.
        cache.set_object_times(id, 100, None, 125);
        assert_eq!(cache.cached_object_modified_time(id), Some(5));
        assert_eq!(cache.cached_object_changed_time(id), Some(125));

        // A subsequent data write updates both timestamps again.
        cache.record_object_write(id, 20, 100, Some(126));
        assert_eq!(cache.cached_object_size(id), Some(200));
        assert_eq!(cache.cached_object_modified_time(id), Some(126));
        assert_eq!(cache.cached_object_changed_time(id), Some(126));
    }

    #[test_case]
    fn access_time_only_update_does_not_invent_an_mtime() {
        let cache = PageCacheManager::new();
        let id = CacheId::new(1);
        cache.set_object_times(id, 100, None, 124);
        assert_eq!(cache.cached_object_size(id), Some(100));
        assert_eq!(cache.cached_object_modified_time(id), None);
        assert_eq!(cache.cached_object_changed_time(id), Some(124));
    }

    #[test_case]
    fn reclaim_evicts_only_clean_unpinned_unmapped_pages_and_reloads() {
        let cache = PageCacheManager::new();
        let file = CacheId::new(1);
        let mapped_file = CacheId::new(2);

        cache.get_or_create_pinned(file, 0, |_| Ok(())).unwrap();
        cache.unpin(file, 0);

        cache.get_or_create_pinned(file, 1, |_| Ok(())).unwrap();

        cache.get_or_create_pinned(file, 2, |_| Ok(())).unwrap();
        cache.mark_dirty(file, 2);
        cache.unpin(file, 2);

        cache
            .get_or_create_pinned(mapped_file, 0, |_| Ok(()))
            .unwrap();
        cache.unpin(mapped_file, 0);
        cache.set_object_locked(mapped_file, true);

        assert_eq!(cache.reclaim_clean_pages(8), 1);
        assert!(cache.entries.read().get(&(file, 0)).is_none());
        assert!(cache.entries.read().get(&(file, 1)).is_some());
        assert!(cache.entries.read().get(&(file, 2)).is_some());
        assert!(cache.entries.read().get(&(mapped_file, 0)).is_some());

        let mut reloads = 0;
        cache
            .get_or_create_pinned(file, 0, |_| {
                reloads += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(reloads, 1);

        cache.set_object_locked(mapped_file, false);
        assert_eq!(cache.reclaim_clean_pages(8), 1);
        assert!(cache.entries.read().get(&(mapped_file, 0)).is_none());

        cache.unpin(file, 0);
        cache.unpin(file, 1);
    }

    #[test_case]
    fn reclaim_is_bounded_and_backs_off_from_held_cache_locks() {
        let cache = PageCacheManager::new();
        let id = CacheId::new(3);
        for index in 0..4 {
            cache.get_or_create_pinned(id, index, |_| Ok(())).unwrap();
            cache.unpin(id, index);
        }

        {
            let _entries = cache.entries.read();
            assert_eq!(cache.reclaim_clean_pages(4), 0);
        }
        assert_eq!(cache.reclaim_clean_pages(2), 2);
        assert_eq!(cache.reclaim_clean_pages(2), 2);
        assert!(cache.entries.read().is_empty());

        cache.get_or_create_pinned(id, 0, |_| Ok(())).unwrap();
        cache.unpin(id, 0);
        {
            let _object_locks = cache.object_locks.write();
            assert_eq!(cache.reclaim_clean_pages(1), 0);
        }
        assert_eq!(cache.reclaim_clean_pages(1), 1);

        cache.get_or_create_pinned(id, 1, |_| Ok(())).unwrap();
        cache.unpin(id, 1);
        {
            let _cursor = cache.reclaim_cursor.lock();
            assert_eq!(cache.reclaim_clean_pages(1), 0);
        }
        assert_eq!(cache.reclaim_clean_pages(1), 1);
    }

    #[test_case]
    fn reclaim_cursor_advances_past_an_unreclaimable_prefix() {
        let cache = PageCacheManager::new();
        let id = CacheId::new(5);
        let dirty_pages = RECLAIM_SCAN_BUDGET as PageIndex + 1;
        for index in 0..dirty_pages {
            cache.get_or_create_pinned(id, index, |_| Ok(())).unwrap();
            cache.mark_dirty(id, index);
            cache.unpin(id, index);
        }
        let first_clean = dirty_pages;
        for index in first_clean..first_clean + 2 {
            cache.get_or_create_pinned(id, index, |_| Ok(())).unwrap();
            cache.unpin(id, index);
        }

        // The first bounded pass only sees the unreclaimable prefix.
        assert_eq!(cache.reclaim_clean_pages(2), 0);
        assert_eq!(
            *cache.reclaim_cursor.lock(),
            Some((id, (RECLAIM_SCAN_BUDGET - 1) as PageIndex))
        );

        // The persisted cursor lets the next pass reach the clean suffix.
        assert_eq!(cache.reclaim_clean_pages(2), 2);
        assert!(cache.entries.read().get(&(id, first_clean)).is_none());
        assert!(cache.entries.read().get(&(id, first_clean + 1)).is_none());
    }

    #[test_case]
    fn reclaim_skips_retired_pages_until_the_final_unpin() {
        let cache = PageCacheManager::new();
        let id = CacheId::new(4);
        cache.get_or_create_pinned(id, 0, |_| Ok(())).unwrap();
        cache.retire_object(id);

        assert_eq!(cache.reclaim_clean_pages(1), 0);
        assert!(
            cache
                .entries
                .read()
                .get(&(id, 0))
                .is_some_and(|entry| entry.retired)
        );

        cache.unpin(id, 0);
        assert!(cache.entries.read().get(&(id, 0)).is_none());
    }
}
