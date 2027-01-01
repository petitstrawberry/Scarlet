//! Virtual memory address regions: the tree that says who may use which part
//! of a process's address space.
//!
//! A region records its mappings and child regions; the VM manager has the
//! mappings themselves. Only the calling process's own regions can be changed.

use super::{
    object::{Base, rights},
    status::{Result, Status},
    vmo::{Mapping, Vmo, round_up},
};
use crate::{
    environment::PAGE_SIZE,
    sync::Mutex,
    vm::{
        manager::VirtualMemoryManager,
        vmem::{MemoryArea, PhysicalMemoryArea, VirtualMemoryMap, VirtualMemoryPermission as Perm},
    },
};
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};

/// `zx_vm_option_t` bits.
pub(super) mod option {
    pub const READ: u32 = 1 << 0;
    pub const WRITE: u32 = 1 << 1;
    pub const EXECUTE: u32 = 1 << 2;
    pub const SPECIFIC: u32 = 1 << 4;
    pub const SPECIFIC_OVERWRITE: u32 = 1 << 5;
    pub const CAN_MAP_SPECIFIC: u32 = 1 << 6;
    pub const CAN_MAP_READ: u32 = 1 << 7;
    pub const CAN_MAP_WRITE: u32 = 1 << 8;
    pub const CAN_MAP_EXECUTE: u32 = 1 << 9;
    pub const REQUIRE_NON_RESIZABLE: u32 = 1 << 11;
    pub const ALLOW_FAULTS: u32 = 1 << 12;
    pub const OFFSET_IS_UPPER_LIMIT: u32 = 1 << 13;

    pub const PERMISSIONS: u32 = READ | WRITE | EXECUTE;
    /// From a permission to the option that allows it in a region.
    pub const CAN_MAP_SHIFT: u32 = 7;
    pub const CAN_MAP: u32 = CAN_MAP_SPECIFIC | CAN_MAP_READ | CAN_MAP_WRITE | CAN_MAP_EXECUTE;
}
use option::*;

enum Content {
    Region(Arc<Vmar>),
    Mapping {
        /// The permissions it can ever get.
        maximum: u32,
        /// It stays as it is until the process ends: the vDSO.
        fixed: bool,
    },
}

struct Entry {
    end: usize,
    content: Content,
}

#[derive(Default)]
struct State {
    /// By start address, without overlaps.
    entries: BTreeMap<usize, Entry>,
    destroyed: bool,
}

/// A virtual memory address region.
pub(super) struct Vmar {
    pub base: Base,
    pub start: usize,
    pub size: usize,
    /// Which `CAN_MAP_*` it has.
    allowed: u32,
    /// How many regions it is inside of.
    depth: usize,
    state: Mutex<State>,
}

/// How deep regions can be nested, since work on a region goes through all
/// those inside it.
const MAX_DEPTH: usize = 32;

/// What to map with [`Vmar::map`].
pub(super) struct Request<'a> {
    pub options: u32,
    pub offset: usize,
    pub vmo: &'a Arc<Vmo>,
    /// The rights of the handle to `vmo`.
    pub rights: u32,
    pub vmo_offset: usize,
    pub length: usize,
    pub fixed: bool,
}

impl Vmar {
    pub(super) fn root(start: usize, end: usize) -> Arc<Self> {
        Arc::new(Self::new(start, end - start, CAN_MAP, 0))
    }

    fn new(start: usize, size: usize, allowed: u32, depth: usize) -> Self {
        Self {
            base: Base::new(0),
            start,
            size,
            allowed,
            depth,
            state: Mutex::new(State::default()),
        }
    }

    fn end(&self) -> usize {
        self.start + self.size
    }

    /// The address for `size` bytes, as `options` and `offset` ask for it.
    fn place(&self, state: &State, options: u32, offset: usize, size: usize) -> Result<usize> {
        let alignment = match options >> 24 {
            0 => PAGE_SIZE,
            log2 @ 10..=32 => (1 << log2).max(PAGE_SIZE),
            _ => return Err(Status::InvalidArgs),
        };
        if options & (SPECIFIC | SPECIFIC_OVERWRITE) != 0 {
            if self.allowed & CAN_MAP_SPECIFIC == 0 {
                return Err(Status::AccessDenied);
            }
            if offset.checked_add(size).is_none_or(|end| end > self.size) {
                return Err(Status::InvalidArgs);
            }
            let address = self.start + offset;
            if !address.is_multiple_of(alignment) {
                return Err(Status::InvalidArgs);
            }
            if options & SPECIFIC_OVERWRITE == 0
                && state.overlapping(address, address + size).next().is_some()
            {
                return Err(Status::AlreadyExists);
            }
            return Ok(address);
        }
        let limit = if options & OFFSET_IS_UPPER_LIMIT != 0 {
            if self.allowed & CAN_MAP_SPECIFIC == 0 || offset > self.size {
                return Err(Status::InvalidArgs);
            }
            self.start + offset
        } else if offset != 0 {
            return Err(Status::InvalidArgs);
        } else {
            self.end()
        };
        // The lowest gap that is large enough.
        let mut address = self.start.next_multiple_of(alignment);
        for (&start, entry) in &state.entries {
            if address.checked_add(size).is_none_or(|end| end <= start) {
                break;
            }
            address = address.max(entry.end.next_multiple_of(alignment));
        }
        address
            .checked_add(size)
            .filter(|&end| end <= limit)
            .map(|_| address)
            .ok_or(Status::NoResources)
    }

    /// Make a region inside this one.
    pub(super) fn allocate(&self, options: u32, offset: usize, size: usize) -> Result<Arc<Self>> {
        if size == 0 || options & (PERMISSIONS | SPECIFIC_OVERWRITE) != 0 {
            return Err(Status::InvalidArgs);
        }
        let size = round_up(size)?;
        let allowed = options & CAN_MAP;
        if allowed & !self.allowed & !CAN_MAP_SPECIFIC != 0 {
            return Err(Status::AccessDenied);
        }
        if self.depth == MAX_DEPTH {
            return Err(Status::NoResources);
        }
        let mut state = self.live()?;
        let start = self.place(&state, options, offset, size)?;
        let region = Arc::new(Self::new(start, size, allowed, self.depth + 1));
        state.entries.insert(
            start,
            Entry {
                end: start + size,
                content: Content::Region(region.clone()),
            },
        );
        Ok(region)
    }

    /// Map a VMO inside this region.
    pub(super) fn map(&self, vm: &VirtualMemoryManager, request: Request) -> Result<usize> {
        let Request {
            options,
            vmo,
            vmo_offset,
            ..
        } = request;
        let permissions = options & PERMISSIONS;
        if request.length == 0
            || !vmo_offset.is_multiple_of(PAGE_SIZE)
            || permissions & (READ | WRITE) == WRITE
            || options & CAN_MAP != 0
        {
            return Err(Status::InvalidArgs);
        }
        let mut maximum = self.allowed >> CAN_MAP_SHIFT & PERMISSIONS;
        for (right, permission) in [
            (rights::READ, READ),
            (rights::WRITE, WRITE),
            (rights::EXECUTE, EXECUTE),
        ] {
            if request.rights & right == 0 {
                maximum &= !permission;
            }
        }
        if permissions & !maximum != 0 {
            return Err(Status::AccessDenied);
        }
        let length = round_up(request.length)?;
        if options & REQUIRE_NON_RESIZABLE != 0 && vmo.resizable {
            return Err(Status::NotSupported);
        }
        if options & ALLOW_FAULTS == 0 {
            if vmo.resizable {
                return Err(Status::NotSupported);
            }
            if !vmo.contains(vmo_offset, length) {
                return Err(Status::BufferTooSmall);
            }
        }
        vmo_offset.checked_add(length).ok_or(Status::InvalidArgs)?;

        let mut state = self.live()?;
        let start = self.place(&state, options, request.offset, length)?;
        let end = start + length;
        for (_, entry) in state.overlapping(start, end) {
            match entry.content {
                Content::Region(_) => return Err(Status::InvalidArgs),
                Content::Mapping { fixed: true, .. } => return Err(Status::AccessDenied),
                Content::Mapping { .. } => {}
            }
        }
        let mut map = VirtualMemoryMap::new(
            PhysicalMemoryArea::new(0, 0),
            MemoryArea::new(start, end - 1),
            hardware(permissions),
            true,
            Some(Arc::new(Mapping {
                vmo: vmo.clone(),
                offset: vmo_offset,
            })),
        );
        map.maximum_permissions = hardware(maximum);
        let replaced = vm
            .add_memory_map_fixed(map)
            .map_err(|_| Status::NoResources)?;
        state.cut(start, end);
        state.entries.insert(
            start,
            Entry {
                end,
                content: Content::Mapping {
                    maximum,
                    fixed: request.fixed,
                },
            },
        );
        drop(state);
        drop(replaced);
        Ok(start)
    }

    /// Change the permissions of `length` bytes at `address`, all of which have
    /// to be mapped.
    pub(super) fn protect(
        &self,
        vm: &VirtualMemoryManager,
        options: u32,
        address: usize,
        length: usize,
    ) -> Result<()> {
        if options & !PERMISSIONS != 0 || options & (READ | WRITE) == WRITE {
            return Err(Status::InvalidArgs);
        }
        let (start, end) = self.range(address, length)?;
        let state = self.live()?;
        let mut parts = Vec::new();
        let mut at = start;
        for (&first, entry) in state.overlapping(start, end) {
            if first > at {
                return Err(Status::NotFound);
            }
            let stop = entry.end.min(end);
            match entry.content {
                Content::Region(ref region) => parts.push((region.clone(), at, stop)),
                Content::Mapping { fixed: true, .. } => return Err(Status::AccessDenied),
                Content::Mapping { maximum, .. } => {
                    if options & !maximum != 0 {
                        return Err(Status::AccessDenied);
                    }
                }
            }
            at = stop;
        }
        if at != end {
            return Err(Status::NotFound);
        }
        for (region, start, end) in &parts {
            region.protect(vm, options, *start, end - start)?;
        }
        // What is left between the child regions is this region's own.
        let mut at = start;
        for (from, to) in parts
            .iter()
            .map(|(_, from, to)| (*from, *to))
            .chain([(end, end)])
        {
            if at < from {
                let permissions = hardware(options) & !(Perm::User as usize);
                vm.protect_memory_map_range(MemoryArea::new(at, from - 1), permissions)
                    .map_err(|_| Status::AccessDenied)?;
            }
            at = to;
        }
        Ok(())
    }

    /// Remove every mapping and child region in `length` bytes at `address`.
    /// A child region that is only partly inside stays, without its mappings
    /// there.
    pub(super) fn unmap(
        &self,
        vm: &VirtualMemoryManager,
        address: usize,
        length: usize,
    ) -> Result<()> {
        let (start, end) = self.range(address, length)?;
        let mut state = self.live()?;
        if state.has_fixed(start, end) {
            return Err(Status::AccessDenied);
        }
        self.remove(&mut state, start, end);
        let removed = vm.remove_memory_map_range(start, end - start);
        drop(state);
        drop(removed);
        Ok(())
    }

    /// Unmap everything in this region and make it unusable.
    pub(super) fn destroy(&self, vm: &VirtualMemoryManager) -> Result<()> {
        let mut state = self.live()?;
        if state.has_fixed(self.start, self.end()) {
            return Err(Status::AccessDenied);
        }
        self.remove(&mut state, self.start, self.end());
        state.destroyed = true;
        let removed = vm.remove_memory_map_range(self.start, self.size);
        drop(state);
        drop(removed);
        Ok(())
    }

    /// Forget what is in a range that is about to be unmapped.
    fn remove(&self, state: &mut State, start: usize, end: usize) {
        let children: Vec<_> = state
            .overlapping(start, end)
            .filter_map(|(_, entry)| match &entry.content {
                Content::Region(region) => Some(region.clone()),
                Content::Mapping { .. } => None,
            })
            .collect();
        for child in children {
            let mut inside = child.state.lock();
            let (from, to) = (start.max(child.start), end.min(child.end()));
            child.remove(&mut inside, from, to);
            if from == child.start && to == child.end() {
                inside.destroyed = true;
                state.entries.remove(&child.start);
            }
        }
        state.cut(start, end);
    }

    fn live(&self) -> Result<crate::sync::MutexGuard<'_, State>> {
        let state = self.state.lock();
        if state.destroyed {
            return Err(Status::BadState);
        }
        Ok(state)
    }

    /// The bounds of a page-aligned range in this region.
    fn range(&self, address: usize, length: usize) -> Result<(usize, usize)> {
        if length == 0 || !address.is_multiple_of(PAGE_SIZE) {
            return Err(Status::InvalidArgs);
        }
        let end = address
            .checked_add(round_up(length)?)
            .ok_or(Status::InvalidArgs)?;
        if address < self.start || end > self.end() {
            return Err(Status::InvalidArgs);
        }
        Ok((address, end))
    }
}

/// `permissions` as the VM manager writes them, for a user mapping. Memory
/// that can be executed can always be read.
fn hardware(permissions: u32) -> usize {
    [
        (READ | EXECUTE, Perm::Read),
        (WRITE, Perm::Write),
        (EXECUTE, Perm::Execute),
    ]
    .into_iter()
    .filter(|(option, _)| permissions & option != 0)
    .fold(Perm::User as usize, |all, (_, permission)| {
        all | permission as usize
    })
}

impl State {
    fn overlapping(&self, start: usize, end: usize) -> impl Iterator<Item = (&usize, &Entry)> {
        let first = self
            .entries
            .range(..=start)
            .next_back()
            .map_or(start, |(&first, _)| first);
        self.entries
            .range(first..end)
            .filter(move |(_, entry)| entry.end > start)
    }

    fn has_fixed(&self, start: usize, end: usize) -> bool {
        self.overlapping(start, end)
            .any(|(_, entry)| match &entry.content {
                Content::Region(region) => region.state.lock().has_fixed(start, end),
                Content::Mapping { fixed, .. } => *fixed,
            })
    }

    /// Take a range out of the mappings that overlap it.
    fn cut(&mut self, start: usize, end: usize) {
        let mappings: Vec<_> = self
            .overlapping(start, end)
            .filter_map(|(&first, entry)| match entry.content {
                Content::Mapping { maximum, fixed } => Some((first, entry.end, maximum, fixed)),
                Content::Region(_) => None,
            })
            .collect();
        for (first, last, maximum, fixed) in mappings {
            self.entries.remove(&first);
            for (first, last) in [(first, start), (end, last)] {
                if first < last {
                    self.entries.insert(
                        first,
                        Entry {
                            end: last,
                            content: Content::Mapping { maximum, fixed },
                        },
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: usize = PAGE_SIZE;
    const START: usize = 0x20_0000;

    fn request(vmo: &Arc<Vmo>, options: u32, offset: usize, length: usize) -> Request<'_> {
        Request {
            options,
            offset,
            vmo,
            rights: rights::VMO,
            vmo_offset: 0,
            length,
            fixed: false,
        }
    }

    #[test_case]
    fn regions_are_placed_in_gaps_and_limit_their_children() {
        let root = Vmar::root(START, START + 16 * PAGE);
        let first = root
            .allocate(CAN_MAP_READ | CAN_MAP_SPECIFIC, 0, PAGE + 1)
            .unwrap();
        assert_eq!((first.start, first.size), (START, 2 * PAGE));
        let fixed = root.allocate(SPECIFIC, 4 * PAGE, PAGE).unwrap();
        assert_eq!(fixed.start, START + 4 * PAGE);
        assert_eq!(
            root.allocate(SPECIFIC, 3 * PAGE, 2 * PAGE).err(),
            Some(Status::AlreadyExists)
        );
        // The gap before `fixed` is too small.
        assert_eq!(
            root.allocate(0, 0, 3 * PAGE).unwrap().start,
            START + 5 * PAGE
        );
        assert_eq!(root.allocate(0, 0, PAGE).unwrap().start, START + 2 * PAGE);
        assert_eq!(
            root.allocate(14 << 24, 0, PAGE).unwrap().start,
            START + 8 * PAGE
        );
        assert_eq!(
            root.allocate(0, 0, 16 * PAGE).err(),
            Some(Status::NoResources)
        );
        assert_eq!(
            first.allocate(CAN_MAP_WRITE, 0, PAGE).err(),
            Some(Status::AccessDenied)
        );
        assert_eq!(
            fixed.allocate(SPECIFIC, 0, PAGE).err(),
            Some(Status::AccessDenied)
        );
    }

    #[test_case]
    fn mappings_follow_rights_overwrite_and_unmap() {
        let vm = VirtualMemoryManager::new();
        let root = Vmar::root(START, START + 16 * PAGE);
        let vmo = Vmo::new(4 * PAGE, false).unwrap();
        let mapped = |address| vm.search_memory_map(address).map(|map| map.permissions & 7);

        assert_eq!(
            root.map(&vm, request(&vmo, READ | EXECUTE, 0, PAGE)).err(),
            Some(Status::AccessDenied)
        );
        assert_eq!(
            root.map(&vm, request(&vmo, READ, 0, 5 * PAGE)).err(),
            Some(Status::BufferTooSmall)
        );
        assert_eq!(root.map(&vm, request(&vmo, READ, 0, 4 * PAGE)), Ok(START));
        root.map(
            &vm,
            request(&vmo, READ | WRITE | SPECIFIC_OVERWRITE, PAGE, PAGE),
        )
        .unwrap();
        assert_eq!(mapped(START), Some(1));
        assert_eq!(mapped(START + PAGE), Some(3));
        assert_eq!(mapped(START + 2 * PAGE), Some(1));
        root.protect(&vm, READ | WRITE, START, 4 * PAGE).unwrap();
        assert_eq!(mapped(START + 3 * PAGE), Some(3));
        assert_eq!(
            root.protect(&vm, READ, START, 5 * PAGE),
            Err(Status::NotFound)
        );
        assert_eq!(
            root.protect(&vm, READ | EXECUTE, START, PAGE),
            Err(Status::AccessDenied)
        );
        root.unmap(&vm, START + PAGE, 2 * PAGE).unwrap();
        assert_eq!(mapped(START + PAGE), None);
        assert_eq!(mapped(START + 3 * PAGE), Some(3));

        // A child region goes with the range that covers it.
        let child = root.allocate(CAN_MAP, 0, 2 * PAGE).unwrap();
        assert_eq!(child.start, START + PAGE);
        child.map(&vm, request(&vmo, READ, 0, PAGE)).unwrap();
        root.protect(&vm, READ | WRITE, START, 2 * PAGE).unwrap();
        assert_eq!(mapped(START + PAGE), Some(3));
        root.unmap(&vm, START, 4 * PAGE).unwrap();
        assert_eq!(mapped(START + PAGE), None);
        assert_eq!(
            child.map(&vm, request(&vmo, READ, 0, PAGE)).err(),
            Some(Status::BadState)
        );

        // The vDSO cannot be replaced.
        let vdso = Request {
            fixed: true,
            ..request(&vmo, READ, 0, PAGE)
        };
        assert_eq!(root.map(&vm, vdso), Ok(START));
        assert_eq!(root.unmap(&vm, START, PAGE), Err(Status::AccessDenied));
        assert_eq!(
            root.map(&vm, request(&vmo, READ | SPECIFIC_OVERWRITE, 0, PAGE))
                .err(),
            Some(Status::AccessDenied)
        );
        assert_eq!(root.destroy(&vm), Err(Status::AccessDenied));
    }
}
