//! Notification of users that map an address space's pages outside its own
//! page tables.

use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::sync::IrqSpinLock;

/// Maps pages that it found by translating addresses of an address space.
///
/// Those mappings do not keep the pages. The address space reports a range
/// after the translation of its addresses has changed and before a page they
/// had may be freed. The observer must then have dropped its mappings of the
/// range, and must not add one for a page it found before the report.
pub trait HostMappingObserver: Send + Sync {
    /// The addresses `start..=end` no longer have the pages they had.
    ///
    /// Runs with the mapping transaction of the address space held, so it must
    /// not translate addresses.
    fn host_range_changed(&self, start: usize, end: usize);
}

/// The observers of one address space.
#[derive(Default)]
pub(super) struct HostMappingObservers {
    /// Length of `list`, so that address spaces without observers stay cheap.
    count: AtomicUsize,
    list: IrqSpinLock<Vec<Weak<dyn HostMappingObserver>>>,
}

impl HostMappingObservers {
    /// Must happen before the observer translates any address.
    pub(super) fn add(&self, observer: Weak<dyn HostMappingObserver>) {
        let mut list = self.list.lock();
        list.retain(|observer| observer.strong_count() != 0);
        list.push(observer);
        self.count.store(list.len(), Ordering::Release);
    }

    /// An observer that used an old translation was added before the change:
    /// both take the lock of the mapping, which orders `count` as well.
    pub(super) fn report(&self, start: usize, end: usize) {
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        // Not under the lock, as this may drop the last reference.
        let observers: Vec<Arc<_>> = self.list.lock().iter().filter_map(Weak::upgrade).collect();
        for observer in observers {
            observer.host_range_changed(start, end);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::PAGE_SIZE;
    use crate::mem::page::ContiguousPages;
    use crate::object::capability::memory_mapping::{
        AccessKind, AccessOp, MemoryMappingInfo, MemoryMappingOps, ResolveFaultError,
        ResolveFaultResult,
        private_overlay::{PrivateOverlay, private_anonymous},
    };
    use crate::vm::manager::VirtualMemoryManager;
    use crate::vm::vmem::{MappingOrigin, MemoryArea, PhysicalMemoryArea, VirtualMemoryMap};

    const BASE: usize = 0x5000_0000;

    #[derive(Default)]
    struct Recorder(IrqSpinLock<Vec<(usize, usize)>>);

    impl HostMappingObserver for Recorder {
        fn host_range_changed(&self, start: usize, end: usize) {
            self.0.lock().push((start, end));
        }
    }

    impl Recorder {
        fn take(&self) -> Vec<(usize, usize)> {
            core::mem::take(&mut *self.0.lock())
        }
    }

    fn anonymous(start: usize, pages: usize) -> VirtualMemoryMap {
        let mut map = VirtualMemoryMap::new(
            PhysicalMemoryArea::new(0, 0),
            range(start, pages),
            0xb,
            false,
            Some(private_anonymous()),
        );
        map.mapping_origin = MappingOrigin::new_anonymous();
        map
    }

    fn range(start: usize, pages: usize) -> MemoryArea {
        MemoryArea::new(start, start + pages * PAGE_SIZE - 1)
    }

    fn observed() -> (VirtualMemoryManager, Arc<Recorder>) {
        let vm = VirtualMemoryManager::new();
        vm.set_asid(crate::arch::vm::alloc_virtual_address_space());
        vm.add_memory_map(anonymous(BASE, 4)).unwrap();
        let recorder = Arc::new(Recorder::default());
        let observer: Arc<dyn HostMappingObserver> = recorder.clone();
        vm.observe(&observer);
        (vm, recorder)
    }

    fn store(vm: &VirtualMemoryManager, vaddr: usize) {
        vm.resolve_user_memory_fault(AccessKind {
            op: AccessOp::Store,
            vaddr,
            size: None,
        })
        .unwrap();
    }

    #[test_case]
    fn first_use_of_a_page_is_not_reported() {
        let (vm, recorder) = observed();
        let page = vm.translate_to_phys(BASE).unwrap();
        store(&vm, BASE);
        assert_eq!(vm.translate_to_phys(BASE), Some(page));
        store(&vm, BASE + PAGE_SIZE);
        assert!(recorder.take().is_empty());
    }

    #[test_case]
    fn unmapped_protected_replaced_and_moved_ranges_are_reported() {
        let (vm, recorder) = observed();
        let page = |index: usize| BASE + index * PAGE_SIZE;
        let one = |start: usize| (start, start + PAGE_SIZE - 1);

        vm.remove_memory_map_range(page(0), PAGE_SIZE);
        assert_eq!(recorder.take(), [one(page(0))]);
        vm.protect_linux_memory_map_range(range(page(1), 1), 1)
            .unwrap();
        assert_eq!(recorder.take(), [one(page(1))]);
        vm.add_memory_map_fixed(anonymous(page(2), 1)).unwrap();
        assert_eq!(recorder.take(), [one(page(2))]);
        let moved = page(16);
        vm.relocate_private_memory_map_range(page(3), moved, PAGE_SIZE)
            .unwrap();
        assert_eq!(recorder.take(), [one(page(3)), one(moved)]);
        assert_eq!(vm.remove_all_memory_maps().count(), 3);
        assert_eq!(recorder.take(), [(0, usize::MAX)]);
    }

    #[test_case]
    fn fork_and_the_copies_after_it_are_reported() {
        let (parent, recorder) = observed();
        store(&parent, BASE);
        let shared = parent.translate_to_phys(BASE).unwrap();
        let child = VirtualMemoryManager::new();
        let _maps = parent.fork_snapshot(&child).unwrap();
        let area = range(BASE, 4);
        assert_eq!(recorder.take(), [(area.start, area.end)]);

        // Until the parent writes, both have the same page.
        assert_eq!(parent.translate_to_phys(BASE), Some(shared));
        assert!(recorder.take().is_empty());
        store(&parent, BASE);
        assert_ne!(parent.translate_to_phys(BASE), Some(shared));
        assert_eq!(recorder.take(), [(BASE, BASE + PAGE_SIZE - 1)]);
    }

    /// Has one page, which private readers share if `shared_on_read`.
    struct OnePage {
        page: ContiguousPages,
        shared_on_read: bool,
        stores: AtomicUsize,
    }

    impl MemoryMappingOps for OnePage {
        fn get_mapping_info(&self, _: usize, _: usize) -> Result<MemoryMappingInfo, &'static str> {
            Err("fault-backed test mapping")
        }
        fn supports_mmap(&self) -> bool {
            true
        }
        fn resolve_fault(
            &self,
            access: &AccessKind,
            _: usize,
            _: usize,
        ) -> Result<ResolveFaultResult, ResolveFaultError> {
            if access.op == AccessOp::Store {
                self.stores.fetch_add(1, Ordering::Relaxed);
            }
            Ok(ResolveFaultResult {
                paddr_page_base: self.page.as_paddr(),
                is_tail: false,
            })
        }
        fn private_fault_requires_copy(&self, access: &AccessKind) -> bool {
            !self.shared_on_read || access.op == AccessOp::Store
        }
    }

    #[test_case]
    fn copy_of_an_owners_page_is_reported_if_it_was_shown() {
        for (shared_on_read, overlay) in
            [(true, false), (true, true), (false, false), (false, true)]
        {
            let (vm, recorder) = observed();
            let owner = Arc::new(OnePage {
                page: ContiguousPages::new(1).unwrap(),
                shared_on_read,
                stores: AtomicUsize::new(0),
            });
            let vaddr = BASE + 8 * PAGE_SIZE;
            let mut map = anonymous(vaddr, 1);
            map.mapping_origin = MappingOrigin::new();
            map.owner = Some(if overlay {
                Arc::new(PrivateOverlay::new(Some(owner.clone())))
            } else {
                owner.clone()
            });
            vm.add_memory_map(map).unwrap();

            let shown = vm.translate_to_phys(vaddr).unwrap();
            assert_eq!(shown == owner.page.as_paddr(), shared_on_read);
            assert!(recorder.take().is_empty());
            store(&vm, vaddr);
            let copied = vm.translate_to_phys(vaddr).unwrap() != shown;
            assert_eq!(copied, shared_on_read);
            let reported = recorder.take();
            if copied {
                assert_eq!(reported, [(vaddr, vaddr + PAGE_SIZE - 1)]);
            } else {
                assert!(reported.is_empty());
            }
        }
    }

    #[test_case]
    fn user_page_follows_permissions_and_copies() {
        let (vm, _) = observed();
        // Private memory that nobody shares is writable at once.
        let page = vm.try_user_page(BASE, false).unwrap().unwrap();
        assert!(page.writable);
        assert_eq!(vm.try_user_page(BASE, true), Ok(Some(page)));

        for (permissions, read, write) in [(0, false, false), (1, true, false)] {
            vm.protect_linux_memory_map_range(range(BASE, 1), permissions)
                .unwrap();
            let found = vm.try_user_page(BASE, false).unwrap();
            assert_eq!(found.is_some(), read);
            assert!(found.is_none_or(|page| !page.writable));
            assert_eq!(vm.try_user_page(BASE, true).unwrap().is_some(), write);
        }

        // A read of a page shared after a fork leaves it shared.
        let second = BASE + PAGE_SIZE;
        store(&vm, second);
        let shared = vm.translate_to_phys(second).unwrap();
        let child = VirtualMemoryManager::new();
        let _maps = vm.fork_snapshot(&child).unwrap();
        let page = vm.try_user_page(second, false).unwrap().unwrap();
        assert_eq!((page.paddr, page.writable), (shared, false));
        let copy = vm.try_user_page(second + 8, true).unwrap().unwrap();
        assert_ne!(copy.paddr, shared + 8);
        assert!(copy.writable);
        assert_eq!(vm.try_user_page(second + 8, false), Ok(Some(copy)));
    }

    #[test_case]
    fn user_page_leaves_an_owners_page_to_the_owner() {
        let (vm, _) = observed();
        for (index, (shared, overlay)) in [(false, false), (false, true), (true, false)]
            .into_iter()
            .enumerate()
        {
            let owner = Arc::new(OnePage {
                page: ContiguousPages::new(1).unwrap(),
                shared_on_read: true,
                stores: AtomicUsize::new(0),
            });
            let vaddr = BASE + (8 + 2 * index) * PAGE_SIZE;
            let mut map = anonymous(vaddr, 1);
            map.mapping_origin = MappingOrigin::new();
            map.is_shared = shared;
            map.owner = Some(if overlay {
                Arc::new(PrivateOverlay::new(Some(owner.clone())))
            } else {
                owner.clone()
            });
            vm.add_memory_map(map).unwrap();

            let read = vm.try_user_page(vaddr, false).unwrap().unwrap();
            assert_eq!((read.paddr, read.writable), (owner.page.as_paddr(), false));
            assert_eq!(owner.stores.load(Ordering::Relaxed), 0);
            // A private mapping gets a copy. The owner of a shared one is told.
            let write = vm.try_user_page(vaddr, true).unwrap().unwrap();
            assert!(write.writable);
            assert_eq!(write.paddr == owner.page.as_paddr(), shared);
            assert_eq!(owner.stores.load(Ordering::Relaxed) != 0, shared);
        }
    }

    #[test_case]
    fn growth_is_reported_only_if_it_moves() {
        let (vm, recorder) = observed();
        let len = 4 * PAGE_SIZE;
        let grown = vm.grow_private_anonymous_range(BASE, len, 2 * len, true);
        assert_eq!(grown, Ok(BASE));
        assert!(recorder.take().is_empty());
        vm.add_memory_map(anonymous(BASE + 2 * len, 1)).unwrap();
        let moved = vm.grow_private_anonymous_range(BASE, 2 * len, 3 * len, true);
        assert_ne!(moved.unwrap(), BASE);
        assert_eq!(recorder.take(), [(BASE, BASE + 2 * len - 1)]);
    }

    #[test_case]
    fn observers_are_not_kept_alive() {
        let (vm, recorder) = observed();
        drop(recorder);
        vm.remove_memory_map_range(BASE, PAGE_SIZE);
        let recorder = Arc::new(Recorder::default());
        let observer: Arc<dyn HostMappingObserver> = recorder.clone();
        vm.observe(&observer);
        vm.remove_memory_map_range(BASE + PAGE_SIZE, PAGE_SIZE);
        assert_eq!(recorder.take().len(), 1);
    }

    #[test_case]
    fn busy_address_space_is_told_from_an_unmapped_address() {
        use crate::vm::manager::MappingBusy;
        let (vm, _) = observed();
        let unmapped = BASE + 8 * PAGE_SIZE;
        let transaction = vm.mapping_transaction();
        let _no_sleep = crate::sync::PreemptGuard::new();
        assert_eq!(vm.try_translate_to_phys(BASE), Err(MappingBusy));
        assert_eq!(vm.try_translate_to_phys(unmapped), Ok(None));
        drop(transaction);
        assert!(matches!(vm.try_translate_to_phys(BASE), Ok(Some(_))));
    }
}
