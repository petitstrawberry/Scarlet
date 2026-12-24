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
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::{Bound, Deref};
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::fs::vfs_v2::cache::CacheId;
use crate::mem::page::ContiguousPages;

/// Page index within a file (0, 1, 2, ...)
pub type PageIndex = u64;

/// Physical address of a page
pub type PhysicalAddress = u64;

const RECLAIM_BATCH_PAGES: usize = 64;
const RECLAIM_SCAN_BUDGET: usize = 256;

/// A cached page. Its memory is freed with the last reference: a page that
/// leaves the cache stays for the guards and mappings that still use it.
struct CachedPage {
    /// Page allocation from PMM (owns the memory)
    allocation: ContiguousPages,
    /// Pin count - number of active short-term accesses
    /// Pages with pin_count > 0 cannot be evicted
    pin_count: AtomicUsize,
    /// Dirty flag - true if page has been modified and needs writeback
    is_dirty: AtomicUsize, // Using AtomicUsize as AtomicBool
}

/// Entry in the page cache representing a single cached page
struct PageCacheEntry {
    page: Arc<CachedPage>,
    /// The owning node has disappeared; reclaim after its final external pin.
    retired: bool,
}

impl PageCacheEntry {
    /// Create a new page cache entry
    fn new(allocation: ContiguousPages) -> Self {
        Self {
            page: Arc::new(CachedPage {
                allocation,
                pin_count: AtomicUsize::new(0),
                is_dirty: AtomicUsize::new(0),
            }),
            retired: false,
        }
    }

    /// Pin the page and return the guard for it.
    fn pin_guard(&self, id: CacheId, index: PageIndex) -> PinnedPage {
        self.pin();
        PinnedPage {
            id,
            index,
            page: self.page.clone(),
        }
    }
}

impl Deref for PageCacheEntry {
    type Target = CachedPage;

    fn deref(&self) -> &CachedPage {
        &self.page
    }
}

impl CachedPage {
    /// Get the physical address
    #[inline]
    fn paddr(&self) -> PhysicalAddress {
        self.allocation.as_paddr()
    }

    /// Increment pin count
    #[inline]
    fn pin(&self) {
        self.pin_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrement pin count. What was done to the page under the pin, marking it
    /// dirty included, is visible to whoever then finds it unpinned.
    #[inline]
    fn unpin(&self) {
        self.pin_count.fetch_sub(1, Ordering::Release);
    }

    /// Get current pin count
    #[inline]
    fn pin_count(&self) -> usize {
        self.pin_count.load(Ordering::Acquire)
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

/// Mappings of an object, whose page tables the cache cannot see.
#[derive(Default)]
struct ObjectLock {
    /// While this is not zero, no page of the object may be freed.
    count: usize,
    /// Pages that left the cache since, and that a mapping may still show.
    detached: Vec<Arc<CachedPage>>,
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
    /// Object-level locks: the pages of an object in this map are not freed.
    object_locks: IrqRwSpinLock<BTreeMap<CacheId, ObjectLock>>,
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
        let guard = self.pin_or_load(id, index, loader)?;
        // The pin stays, for the caller to release by key.
        guard.page.pin();
        Ok(guard.paddr())
    }

    /// Get or load a page and return an RAII guard that unpins on drop.
    pub fn pin_or_load<F>(
        &self,
        id: CacheId,
        index: PageIndex,
        loader: F,
    ) -> Result<PinnedPage, &'static str>
    where
        F: FnOnce(PhysicalAddress) -> Result<(), &'static str>,
    {
        self.pin_or_load_if(id, index, loader, || true)?
            .ok_or("Cache object is not current")
    }

    /// As [`Self::pin_or_load`], but take or publish a page only while
    /// `is_current` holds. It is asked under the entries lock. An object that
    /// is about to change its id with [`Self::rename_object`] has to make it
    /// false first: then no late loader leaves a page under the old id.
    pub fn pin_or_load_if<F>(
        &self,
        id: CacheId,
        index: PageIndex,
        loader: F,
        is_current: impl Fn() -> bool,
    ) -> Result<Option<PinnedPage>, &'static str>
    where
        F: FnOnce(PhysicalAddress) -> Result<(), &'static str>,
    {
        let key = (id, index);

        // Fast path: page already cached (read lock)
        {
            let entries = self.entries.read();
            if !is_current() {
                return Ok(None);
            }
            if let Some(entry) = entries.get(&key) {
                return Ok(Some(entry.pin_guard(id, index)));
            }
        }

        // Slow path: allocate new page from PMM and load content (may race; acceptable)
        let allocation =
            ContiguousPages::new(1).ok_or("Failed to allocate page from PMM for cache")?;
        let paddr = allocation.as_paddr();

        // Call loader to fill the page with content
        loader(paddr)?;

        // Acquire write lock and insert if still missing
        let mut map = self.entries.write();
        if !is_current() {
            return Ok(None);
        }
        if let Some(existing) = map.get(&key) {
            // Someone else inserted meanwhile; reuse it and drop our allocation
            return Ok(Some(existing.pin_guard(id, index)));
        }

        // Create cache entry with pin_count = 1 and insert
        let entry = PageCacheEntry::new(allocation);
        let guard = entry.pin_guard(id, index);
        map.insert(key, entry);

        Ok(Some(guard))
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
            if let Some(page) = self.try_pin(id, index) {
                pages.push(Some(page));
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
                let mut map = self.entries.write();
                let entry = map
                    .entry((id, index))
                    .or_insert_with(|| PageCacheEntry::new(allocation));
                pages[offset] = Some(entry.pin_guard(id, index));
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
        if let Some(entry) = self.entries.read().get(&(id, index)) {
            entry.unpin();
        }
        self.drop_retired(id, index);
    }

    /// Remove a page of a destroyed node after its final unpin.
    fn drop_retired(&self, id: CacheId, index: PageIndex) {
        let unused = |entry: &PageCacheEntry| entry.retired && entry.pin_count() == 0;
        if self
            .entries
            .read()
            .get(&(id, index))
            .is_some_and(|entry| unused(entry))
        {
            let mut entries = self.entries.write();
            if entries.get(&(id, index)).is_some_and(|entry| unused(entry)) {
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

    /// Set object-level lock (keeps every page of this object from being freed)
    ///
    /// Used during mmap to keep all mapped pages resident: page tables refer to
    /// them without a pin. Lock before the mapping resolves its first page, and
    /// unlock when no page table can hold one any more.
    /// Phase 0: Simple implementation - lock entire object during mmap.
    pub fn set_object_locked(&self, id: CacheId, locked: bool) {
        // Exclusive acquisition waits for reclaim's object-locks read guard,
        // then publishes the mapping exclusion before the caller pins pages.
        let mut locks = self.object_locks.write();
        if locked {
            locks.entry(id).or_default().count += 1;
        } else if let Some(lock) = locks.get_mut(&id) {
            lock.count = lock.count.saturating_sub(1);
            if lock.count == 0 {
                let unlocked = locks.remove(&id);
                // Return detached pages to the PMM without the lock.
                drop(locks);
                drop(unlocked);
            }
        }
    }

    /// Check if an object is locked (unevictable)
    fn is_object_locked(&self, id: CacheId) -> bool {
        self.object_locks
            .read()
            .get(&id)
            .is_some_and(|lock| lock.count > 0)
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
        let pages = self.take_dirty_unpinned(id);
        for (done, page) in pages.iter().enumerate() {
            if let Err(error) = writer(page.index(), page.paddr()) {
                pages[done..].iter().for_each(PinnedPage::mark_dirty);
                return Err(error);
            }
        }
        Ok(())
    }

    /// Pin the unpinned dirty pages of an object and clear their dirty flags.
    /// Clearing comes before the writeback copies a page, so that a store
    /// which marks it during the writeback is not forgotten. The pin keeps the
    /// page meanwhile. The caller marks again what it could not write.
    fn take_dirty_unpinned(&self, id: CacheId) -> Vec<PinnedPage> {
        self.entries
            .read()
            .range((id, 0)..=(id, PageIndex::MAX))
            .filter(|(_, entry)| entry.is_dirty() && entry.pin_count() == 0)
            .map(|(&(_, index), entry)| {
                let page = entry.pin_guard(id, index);
                entry.is_dirty.store(0, Ordering::SeqCst);
                page
            })
            .collect()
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
        let pages = self.take_dirty_unpinned(id);
        if pages.is_empty() {
            return Ok(());
        }
        let targets: Vec<_> = pages
            .iter()
            .map(|page| (page.index(), page.paddr()))
            .collect();
        let result = writer(&targets);
        if result.is_err() {
            pages.iter().for_each(PinnedPage::mark_dirty);
        }
        result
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
    /// object, or waits until eviction leaves the entries map. Pin, retire, and
    /// reload operations take an `entries` read/write guard, which the
    /// exclusive eviction guard excludes. A page is marked dirty under a pin,
    /// whose release publishes the mark. Evicted allocations are dropped only
    /// after all three guards are released.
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
                        let mapped = object_locks.get(&key.0).is_some_and(|lock| lock.count > 0);
                        // The pin count first: a guard may mark its page dirty
                        // and go without the entries lock, but no new pin comes.
                        if !entry.retired && entry.pin_count() == 0 && !entry.is_dirty() && !mapped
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
                        // As in `take_dirty_unpinned`, before the copy.
                        entry.is_dirty.store(0, Ordering::SeqCst);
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
                        if result.is_err() {
                            entry.mark_dirty();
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

    /// Try to pin an already cached page and return an RAII guard.
    #[inline]
    pub fn try_pin(&self, id: CacheId, index: PageIndex) -> Option<PinnedPage> {
        self.entries
            .read()
            .get(&(id, index))
            .map(|entry| entry.pin_guard(id, index))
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
    /// belonged to the old incarnation of the file. The memory of a page that
    /// is pinned, or that a mapping may show, is freed only after that use.
    pub fn invalidate(&self, id: CacheId) {
        // Collect keys first under read lock to minimize time with write lock
        let keys: Vec<(CacheId, PageIndex)> = self
            .entries
            .read()
            .range((id, 0)..=(id, PageIndex::MAX))
            .map(|(&key, _)| key)
            .collect();
        if !keys.is_empty() {
            let mut removed = Vec::with_capacity(keys.len());
            {
                let mut locks = self.object_locks.write();
                let mut entries = self.entries.write();
                removed.extend(keys.iter().filter_map(|key| entries.remove(key)));
                if let Some(lock) = locks.get_mut(&id) {
                    lock.detached
                        .extend(removed.iter().map(|entry| entry.page.clone()));
                }
            }
            // Return the unused pages to the PMM without the locks.
            drop(removed);
        }
        self.object_metadata.write().remove(&id);
    }

    /// Give an object's pages another id, by which its file is known after its
    /// contents were written to another place: the pages now are clean. What
    /// the cache has under the new id is of a file that had the place before.
    ///
    /// Object locks do not move along. Users of the pages have to hold pins.
    pub fn rename_object(&self, old: CacheId, new: CacheId) {
        if old == new {
            return;
        }
        self.invalidate(new);
        {
            let mut entries = self.entries.write();
            let mut next = 0;
            while let Some((&(_, index), _)) =
                entries.range((old, next)..=(old, PageIndex::MAX)).next()
            {
                let entry = entries.remove(&(old, index)).expect("entry just found");
                entry.is_dirty.store(0, Ordering::SeqCst);
                entries.insert((new, index), entry);
                let Some(following) = index.checked_add(1) else {
                    break;
                };
                next = following;
            }
        }
        let mut metadata = self.object_metadata.write();
        if let Some(moved) = metadata.remove(&old) {
            metadata.insert(new, moved);
        }
    }
}

/// RAII guard for a pinned page.
///
/// Unpins the page on Drop. Provides helpers to access the page and mark it dirty.
/// The page stays valid for the guard's life, even if it leaves the cache.
pub struct PinnedPage {
    id: CacheId,
    index: PageIndex,
    page: Arc<CachedPage>,
}

impl PinnedPage {
    /// Physical address of the pinned page
    #[inline]
    pub fn paddr(&self) -> PhysicalAddress {
        self.page.paddr()
    }

    /// Cache identifier under which the page was pinned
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
        self.page.mark_dirty();
    }
}

impl Drop for PinnedPage {
    fn drop(&mut self) {
        self.page.unpin();
        PageCacheManager::global().drop_retired(self.id, self.index);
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
    use core::sync::atomic::AtomicBool;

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
        assert_eq!(
            cache.flush(target, |_, _| Err("injected write error")),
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
    fn a_page_marked_during_its_writeback_stays_dirty() {
        let cache = PageCacheManager::new();
        let id = CacheId::new(1);
        let load = || {
            cache.get_or_create_pinned(id, 3, |_| Ok(())).unwrap();
            cache.mark_dirty(id, 3);
        };
        load();
        cache
            .flush_dirty_range(id, 8, |_| {
                cache.mark_dirty(id, 3);
                Ok(())
            })
            .unwrap();
        assert!(cache.has_dirty_pages(id));
        cache.unpin(id, 3);
        cache
            .flush_batch(id, |_| {
                assert_eq!(cache.reclaim_clean_pages(8), 0);
                cache.mark_dirty(id, 3);
                Ok(())
            })
            .unwrap();
        assert!(cache.has_dirty_pages(id));
        cache.flush_batch(id, |_| Ok(())).unwrap();
        assert!(!cache.has_dirty_pages(id));
        assert_eq!(cache.entries.read().get(&(id, 3)).unwrap().pin_count(), 0);
    }

    #[test_case]
    fn a_load_that_a_rename_overtakes_is_not_published() {
        let cache = PageCacheManager::new();
        let (old, new) = (CacheId::new(1), CacheId::new(2));
        let current = AtomicBool::new(true);
        let is_current = || current.load(Ordering::Acquire);
        let loaded = cache
            .pin_or_load_if(
                old,
                0,
                |_| {
                    current.store(false, Ordering::Release);
                    cache.rename_object(old, new);
                    Ok(())
                },
                is_current,
            )
            .unwrap();
        assert!(loaded.is_none());
        assert!(cache.entries.read().is_empty());
        cache.pin_or_load(old, 0, |_| Ok(())).unwrap();
        let cached = cache.pin_or_load_if(old, 0, |_| Ok(()), is_current);
        assert!(cached.unwrap().is_none());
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
    fn invalidated_pages_live_until_their_last_pin_and_object_lock_go() {
        let cache = PageCacheManager::new();
        let id = CacheId::new(1);
        cache.set_object_locked(id, true);
        cache.set_object_locked(id, true);
        drop(cache.pin_or_load(id, 0, |_| Ok(())).unwrap());
        let mapped = Arc::downgrade(&cache.entries.read().get(&(id, 0)).unwrap().page);
        cache.invalidate(id);
        assert_eq!(cache.resident_range(id, 0, 1), [None]);
        cache.set_object_locked(id, false);
        assert!(mapped.upgrade().is_some());
        cache.set_object_locked(id, false);
        assert!(mapped.upgrade().is_none());

        let old = cache.pin_or_load(id, 0, |_| Ok(())).unwrap();
        let page = Arc::downgrade(&old.page);
        cache.invalidate(id);
        // The guard speaks for its own page, not for the one now at its key.
        let new = cache.pin_or_load(id, 0, |_| Ok(())).unwrap();
        assert_ne!(old.paddr(), new.paddr());
        old.mark_dirty();
        assert!(!cache.has_dirty_pages(id));
        drop(old);
        assert!(page.upgrade().is_none());
        assert_eq!(cache.entries.read().get(&(id, 0)).unwrap().pin_count(), 1);
    }

    #[test_case]
    fn renamed_object_keeps_its_pages_and_drops_those_in_its_way() {
        let cache = PageCacheManager::new();
        let (old, new, next) = (CacheId::new(1), CacheId::new(2), CacheId::new(3));
        let mapped = cache.pin_or_load(old, 1, |_| Ok(())).unwrap();
        mapped.mark_dirty();
        let last = cache.pin_or_load(old, PageIndex::MAX, |_| Ok(())).unwrap();
        cache.record_object_size(old, 10);
        drop(cache.pin_or_load(new, 1, |_| Ok(())).unwrap());
        drop(cache.pin_or_load(new, 2, |_| Ok(())).unwrap());
        let other = cache.pin_or_load(next, 1, |_| Ok(())).unwrap();

        cache.rename_object(old, new);
        assert_eq!(cache.resident_range(old, 0, 3), [None; 3]);
        assert_eq!(
            cache.resident_range(new, 0, 3),
            [None, Some(mapped.paddr()), None]
        );
        let entries = cache.entries.read();
        let moved = entries.get(&(new, PageIndex::MAX)).unwrap();
        assert_eq!((moved.paddr(), moved.pin_count()), (last.paddr(), 1));
        drop(entries);
        assert!(!cache.has_dirty_pages(new));
        assert_eq!(cache.cached_object_size(old), None);
        assert_eq!(cache.cached_object_size(new), Some(10));
        assert_eq!(cache.resident_range(next, 1, 1), [Some(other.paddr())]);

        cache.rename_object(new, new);
        assert_eq!(cache.resident_range(new, 1, 1), [Some(mapped.paddr())]);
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
