//! Virtual memory objects.
//!
//! A VMO gets a physical page when the page is first written or mapped in, so
//! the large ones that allocators reserve cost nothing. A page belongs to one
//! VMO for as long as that VMO exists.

use super::{
    object::Base,
    status::{Result, Status},
};
use crate::{
    environment::PAGE_SIZE,
    mem::page::{Page, allocate_raw_pages, free_raw_pages},
    object::capability::{
        MemoryMappingInfo, MemoryMappingOps,
        memory_mapping::{AccessKind, ResolveFaultError, ResolveFaultResult},
    },
    sync::IrqSpinLock,
    vm::addr::{phys_to_virt, virt_to_phys},
};
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};

/// The largest size, that of an unbounded VMO.
pub(super) const MAX_SIZE: usize = 1 << 47;
/// How many children of children there can be, since looking a page up goes
/// through all of them.
const MAX_DEPTH: usize = 32;

/// A page of memory, freed with this value.
struct OwnedPage(u64);

impl OwnedPage {
    fn zeroed() -> Result<Self> {
        let page = allocate_raw_pages(1);
        if page.is_null() {
            return Err(Status::NoMemory);
        }
        Ok(Self(virt_to_phys(page as usize)))
    }

    /// The page's bytes. Mapped into processes too, they can change any time.
    fn bytes(&self) -> *mut u8 {
        phys_to_virt(self.0) as *mut u8
    }

    fn copy(&self) -> Result<Self> {
        let page = Self::zeroed()?;
        // SAFETY: two distinct pages, both alive.
        unsafe { core::ptr::copy_nonoverlapping(self.bytes(), page.bytes(), PAGE_SIZE) };
        Ok(page)
    }
}

impl Drop for OwnedPage {
    fn drop(&mut self) {
        // SAFETY: allocated by `zeroed`; every mapping of it held the VMO.
        unsafe { free_raw_pages(self.bytes() as *mut Page, 1) };
    }
}

struct State {
    size: usize,
    /// The size of the content, for users who care about bytes.
    stream_size: usize,
    /// By page number.
    pages: BTreeMap<usize, OwnedPage>,
    /// Pages that were cut off but may still be mapped.
    retired: Vec<OwnedPage>,
}

/// Where the pages come from that a child has not touched yet.
struct Parent {
    vmo: Arc<Vmo>,
    /// The page of the parent at which the child starts.
    first: usize,
}

/// A virtual memory object.
pub(super) struct Vmo {
    pub base: Base,
    pub resizable: bool,
    parent: Option<Parent>,
    depth: usize,
    state: IrqSpinLock<State>,
}

/// `size` in whole pages, if a VMO can be that large.
pub(super) fn round_up(size: usize) -> Result<usize> {
    size.checked_next_multiple_of(PAGE_SIZE)
        .filter(|&size| size <= MAX_SIZE)
        .ok_or(Status::OutOfRange)
}

impl Vmo {
    fn build(size: usize, resizable: bool, parent: Option<Parent>) -> Result<Arc<Self>> {
        let depth = parent.as_ref().map_or(0, |parent| parent.vmo.depth + 1);
        if depth > MAX_DEPTH {
            return Err(Status::NoResources);
        }
        Ok(Arc::new(Self {
            base: Base::new(0),
            resizable,
            parent,
            depth,
            state: IrqSpinLock::new(State {
                size: round_up(size)?,
                stream_size: size,
                pages: BTreeMap::new(),
                retired: Vec::new(),
            }),
        }))
    }

    /// A VMO of zeros.
    pub(super) fn new(size: usize, resizable: bool) -> Result<Arc<Self>> {
        Self::build(size, resizable, None)
    }

    /// A child that shows this VMO's content from `offset` on until either of
    /// them writes: a page is copied when the child first maps or writes it.
    pub(super) fn snapshot_on_write(
        self: &Arc<Self>,
        offset: usize,
        size: usize,
        resizable: bool,
    ) -> Result<Arc<Self>> {
        if !offset.is_multiple_of(PAGE_SIZE) {
            return Err(Status::InvalidArgs);
        }
        let parent = Parent {
            vmo: self.clone(),
            first: offset / PAGE_SIZE,
        };
        Self::build(size, resizable, Some(parent))
    }

    /// A copy of this VMO's content from `offset` on.
    pub(super) fn snapshot(
        &self,
        offset: usize,
        size: usize,
        resizable: bool,
    ) -> Result<Arc<Self>> {
        if !offset.is_multiple_of(PAGE_SIZE) {
            return Err(Status::InvalidArgs);
        }
        let child = Self::build(size, resizable, None)?;
        let first = offset / PAGE_SIZE;
        let end = first + round_up(size)? / PAGE_SIZE;
        let mut next = first;
        while let Some(index) = self.next_page(next).filter(|&index| index < end) {
            if let Some(page) = self.copy_page(index)? {
                child.state.lock().pages.insert(index - first, page);
            }
            next = index + 1;
        }
        Ok(child)
    }

    pub(super) fn size(&self) -> usize {
        self.state.lock().size
    }

    pub(super) fn stream_size(&self) -> usize {
        self.state.lock().stream_size
    }

    pub(super) fn set_stream_size(&self, size: usize) -> Result<()> {
        let mut state = self.state.lock();
        if size > state.size {
            return Err(Status::OutOfRange);
        }
        state.stream_size = size;
        Ok(())
    }

    pub(super) fn set_size(&self, size: usize) -> Result<()> {
        let rounded = round_up(size)?;
        let mut state = self.state.lock();
        if rounded < state.size {
            let cut = state.pages.split_off(&(rounded / PAGE_SIZE));
            state.retired.extend(cut.into_values());
        }
        state.size = rounded;
        state.stream_size = size;
        Ok(())
    }

    /// A copy of page `index`, or `None` if it is all zeros.
    fn copy_page(&self, index: usize) -> Result<Option<OwnedPage>> {
        let state = self.state.lock();
        if index >= state.size / PAGE_SIZE {
            return Ok(None);
        }
        if let Some(page) = state.pages.get(&index) {
            return page.copy().map(Some);
        }
        drop(state);
        match &self.parent {
            Some(parent) => parent.vmo.copy_page(parent.first + index),
            None => Ok(None),
        }
    }

    /// The first page from `index` on that may not be all zeros.
    fn next_page(&self, index: usize) -> Option<usize> {
        let state = self.state.lock();
        let own = state.pages.range(index..).next().map(|(&index, _)| index);
        let pages = state.size / PAGE_SIZE;
        drop(state);
        let inherited = self.parent.as_ref().and_then(|parent| {
            parent
                .vmo
                .next_page(parent.first + index)
                .map(|index| index - parent.first)
        });
        own.into_iter()
            .chain(inherited)
            .min()
            .filter(|&index| index < pages)
    }

    /// Run `f` on this VMO's own page `index`, which it gets here if it has
    /// none yet. The page stays the VMO's.
    fn with_page<R>(&self, index: usize, f: impl FnOnce(&OwnedPage) -> R) -> Result<R> {
        if !self.state.lock().pages.contains_key(&index) {
            let page = match self.parent.as_ref() {
                Some(parent) => parent.vmo.copy_page(parent.first + index)?,
                None => None,
            };
            let page = match page {
                Some(page) => page,
                None => OwnedPage::zeroed()?,
            };
            let mut state = self.state.lock();
            // Another thread may have been faster; its page may be in use.
            if index < state.size / PAGE_SIZE && !state.pages.contains_key(&index) {
                state.pages.insert(index, page);
            }
        }
        let state = self.state.lock();
        if index >= state.size / PAGE_SIZE {
            return Err(Status::OutOfRange);
        }
        state.pages.get(&index).map(f).ok_or(Status::OutOfRange)
    }

    /// Whether `length` bytes at `offset` are inside.
    pub(super) fn contains(&self, offset: usize, length: usize) -> bool {
        offset
            .checked_add(length)
            .is_some_and(|end| end <= self.size())
    }

    /// Copy content out. The range has to be inside.
    pub(super) fn read(&self, offset: usize, buffer: &mut [u8]) -> Result<()> {
        if !self.contains(offset, buffer.len()) {
            return Err(Status::OutOfRange);
        }
        for (offset, part) in parts_mut(offset, buffer) {
            let (index, within) = (offset / PAGE_SIZE, offset % PAGE_SIZE);
            let state = self.state.lock();
            // SAFETY: a part stays inside one page.
            let copy = |page: &OwnedPage, part: &mut [u8]| unsafe {
                core::ptr::copy_nonoverlapping(
                    page.bytes().add(within),
                    part.as_mut_ptr(),
                    part.len(),
                )
            };
            if let Some(page) = state.pages.get(&index) {
                copy(page, part);
                continue;
            }
            drop(state);
            match self.copy_page(index)? {
                Some(page) => copy(&page, part),
                None => part.fill(0),
            }
        }
        Ok(())
    }

    /// Copy content in. The range has to be inside.
    pub(super) fn write(&self, offset: usize, bytes: &[u8]) -> Result<()> {
        if !self.contains(offset, bytes.len()) {
            return Err(Status::OutOfRange);
        }
        let mut done = 0;
        while done < bytes.len() {
            let at = offset + done;
            let within = at % PAGE_SIZE;
            let count = (PAGE_SIZE - within).min(bytes.len() - done);
            // SAFETY: `count` bytes at `within` stay inside the page.
            self.with_page(at / PAGE_SIZE, |page| unsafe {
                core::ptr::copy_nonoverlapping(
                    bytes[done..].as_ptr(),
                    page.bytes().add(within),
                    count,
                )
            })?;
            done += count;
        }
        Ok(())
    }

    /// Make a range zero. Its pages stay, because they may be mapped.
    pub(super) fn zero(&self, offset: usize, length: usize) -> Result<()> {
        if !self.contains(offset, length) {
            return Err(Status::OutOfRange);
        }
        let end = offset + length;
        let mut next = offset / PAGE_SIZE;
        while let Some(index) = self.next_page(next) {
            let page = index * PAGE_SIZE;
            if page >= end {
                break;
            }
            let (from, to) = (offset.max(page), end.min(page + PAGE_SIZE));
            // SAFETY: the bytes stay inside the page.
            self.with_page(index, |page| unsafe {
                core::ptr::write_bytes(page.bytes().add(from % PAGE_SIZE), 0, to - from)
            })?;
            next = index + 1;
        }
        Ok(())
    }

    #[cfg(test)]
    fn resident(&self) -> usize {
        self.state.lock().pages.len()
    }
}

/// `buffer`, which stands for content at `offset`, cut at page boundaries.
fn parts_mut(offset: usize, buffer: &mut [u8]) -> impl Iterator<Item = (usize, &mut [u8])> {
    let head = (offset.next_multiple_of(PAGE_SIZE) - offset).min(buffer.len());
    let (head, rest) = buffer.split_at_mut(head);
    let start = offset + head.len();
    core::iter::once((offset, head))
        .filter(|(_, part)| !part.is_empty())
        .chain(
            rest.chunks_mut(PAGE_SIZE)
                .enumerate()
                .map(move |(index, part)| (start + index * PAGE_SIZE, part)),
        )
}

/// A VMO's content from `offset` on, as the VM manager maps it in.
pub(super) struct Mapping {
    pub vmo: Arc<Vmo>,
    pub offset: usize,
}

impl MemoryMappingOps for Mapping {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> core::result::Result<MemoryMappingInfo, &'static str> {
        // No physical address: every page is resolved when it is touched.
        Ok(MemoryMappingInfo::new(0, 0x7, true))
    }

    fn supports_permission_changes(&self) -> bool {
        true
    }

    fn supports_shared_permission_changes(&self) -> bool {
        true
    }

    fn resolve_fault(
        &self,
        _access: &AccessKind,
        page: usize,
        _start: usize,
    ) -> core::result::Result<ResolveFaultResult, ResolveFaultError> {
        self.vmo
            .with_page(self.offset / PAGE_SIZE + page, |page| page.0)
            .map(|paddr_page_base| ResolveFaultResult {
                paddr_page_base,
                is_tail: false,
            })
            .map_err(|status| match status {
                Status::OutOfRange => ResolveFaultError::Unmapped,
                _ => ResolveFaultError::Invalid,
            })
    }

    fn mmap_owner_name(&self) -> alloc::string::String {
        "zircon-vmo".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn a_vmo_is_sparse_and_zero() {
        let vmo = Vmo::new(11 << 30, false).unwrap();
        assert_eq!(vmo.size(), 11 << 30);
        let mut bytes = [1; 8];
        vmo.read((11 << 30) - 8, &mut bytes).unwrap();
        assert_eq!((bytes, vmo.resident()), ([0; 8], 0));
        vmo.write(PAGE_SIZE - 2, b"abcd").unwrap();
        vmo.read(PAGE_SIZE - 4, &mut bytes).unwrap();
        assert_eq!((&bytes, vmo.resident()), (b"\0\0abcd\0\0", 2));
        assert_eq!(
            vmo.read((11 << 30) - 7, &mut bytes),
            Err(Status::OutOfRange)
        );
        vmo.zero(PAGE_SIZE - 1, 1).unwrap();
        vmo.read(PAGE_SIZE - 4, &mut bytes).unwrap();
        assert_eq!(&bytes, b"\0\0a\0cd\0\0");
        // Work on the largest VMO goes by its pages, not by its size.
        let vmo = Vmo::new(MAX_SIZE, false).unwrap();
        vmo.write(MAX_SIZE - 2, b"xy").unwrap();
        let copy = vmo.snapshot(0, MAX_SIZE, false).unwrap();
        vmo.zero(0, MAX_SIZE - 1).unwrap();
        for (vmo, expected) in [(&vmo, b"\0y"), (&copy, b"xy")] {
            let mut bytes = [1; 2];
            vmo.read(MAX_SIZE - 2, &mut bytes).unwrap();
            assert_eq!((&bytes, vmo.resident()), (expected, 1));
        }
        assert_eq!(
            Vmo::new(MAX_SIZE + 1, false).err(),
            Some(Status::OutOfRange)
        );
    }

    #[test_case]
    fn children_do_not_write_to_their_parent() {
        let read = |vmo: &Vmo, offset| {
            let mut byte = [0];
            vmo.read(offset, &mut byte).map(|()| byte[0])
        };
        let parent = Vmo::new(3 * PAGE_SIZE, false).unwrap();
        parent.write(PAGE_SIZE, b"1").unwrap();
        parent.write(2 * PAGE_SIZE, b"2").unwrap();
        for child in [
            parent.snapshot(PAGE_SIZE, 3 * PAGE_SIZE, false).unwrap(),
            parent
                .snapshot_on_write(PAGE_SIZE, 3 * PAGE_SIZE, false)
                .unwrap(),
        ] {
            child.write(1, b"x").unwrap();
            assert_eq!(read(&child, 0), Ok(b'1'));
            assert_eq!(read(&child, 1), Ok(b'x'));
            assert_eq!(read(&child, PAGE_SIZE), Ok(b'2'));
            assert_eq!(read(&child, 2 * PAGE_SIZE), Ok(0));
            assert_eq!(read(&parent, PAGE_SIZE + 1), Ok(0));
            assert_eq!(
                child
                    .snapshot_on_write(0, PAGE_SIZE, false)
                    .and_then(|grandchild| read(&grandchild, 1)),
                Ok(b'x')
            );
        }
        let copy = parent.snapshot(0, 2 * PAGE_SIZE, false).unwrap();
        parent.write(PAGE_SIZE, b"3").unwrap();
        assert_eq!(read(&copy, PAGE_SIZE), Ok(b'1'));
    }

    #[test_case]
    fn shrinking_keeps_pages_that_may_be_mapped() {
        let vmo = Vmo::new(2 * PAGE_SIZE, true).unwrap();
        vmo.write(PAGE_SIZE, b"1").unwrap();
        vmo.set_size(PAGE_SIZE).unwrap();
        assert_eq!(vmo.state.lock().retired.len(), 1);
        vmo.set_size(2 * PAGE_SIZE).unwrap();
        let mut byte = [9];
        vmo.read(PAGE_SIZE, &mut byte).unwrap();
        assert_eq!(byte, [0]);
    }
}
