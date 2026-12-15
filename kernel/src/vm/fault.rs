//! ABI-neutral failures of a userspace memory access.
use crate::object::capability::memory_mapping::{AccessKind, AccessOp};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserMemoryFaultReason {
    Unmapped,
    Protection,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::capability::{MemoryMappingInfo, MemoryMappingOps};
    use crate::vm::{
        manager::VirtualMemoryManager,
        vmem::{MemoryArea, PhysicalMemoryArea, VirtualMemoryMap},
    };
    use alloc::sync::Arc;
    struct FailingBacking;
    impl MemoryMappingOps for FailingBacking {
        fn get_mapping_info(&self, _: usize, _: usize) -> Result<MemoryMappingInfo, &'static str> {
            Err("backing unavailable")
        }
        fn supports_mmap(&self) -> bool {
            true
        }
    }
    #[test_case]
    fn user_fault_classification_preserves_internal_backing_errors() {
        let vm = VirtualMemoryManager::new();
        let access = AccessKind {
            op: AccessOp::Load,
            vaddr: 0x20000000,
            size: None,
        };
        assert!(matches!(
            vm.resolve_user_memory_fault(access),
            Err(UserFaultResolutionError::User(UserMemoryFault {
                reason: UserMemoryFaultReason::Unmapped,
                ..
            }))
        ));
        vm.add_memory_map(VirtualMemoryMap::new(
            PhysicalMemoryArea::new(0, 0),
            MemoryArea::new(access.vaddr, access.vaddr + 4095),
            9,
            false,
            Some(Arc::new(FailingBacking)),
        ))
        .unwrap();
        for op in [AccessOp::Store, AccessOp::Instruction] {
            assert!(matches!(
                vm.resolve_user_memory_fault(AccessKind { op, ..access }),
                Err(UserFaultResolutionError::User(UserMemoryFault {
                    reason: UserMemoryFaultReason::Protection,
                    ..
                }))
            ));
        }
        assert!(matches!(
            vm.resolve_user_memory_fault(access),
            Err(UserFaultResolutionError::Internal(_))
        ));
    }

    struct AllocationShortage {
        attempts: core::sync::atomic::AtomicUsize,
        always_fails: bool,
        page: crate::mem::page::ContiguousPages,
    }
    impl MemoryMappingOps for AllocationShortage {
        fn get_mapping_info(&self, _: usize, _: usize) -> Result<MemoryMappingInfo, &'static str> {
            Err("fault-backed test mapping")
        }
        fn supports_mmap(&self) -> bool {
            true
        }
        fn resolve_fault(
            &self,
            _: &AccessKind,
            _: usize,
            _: usize,
        ) -> Result<
            crate::object::capability::memory_mapping::ResolveFaultResult,
            crate::object::capability::memory_mapping::ResolveFaultError,
        > {
            use crate::object::capability::memory_mapping::{
                ResolveFaultError, ResolveFaultResult,
            };
            let attempt = self
                .attempts
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            if self.always_fails || attempt == 0 {
                return Err(ResolveFaultError::NoMemory);
            }
            Ok(ResolveFaultResult {
                paddr_page_base: self.page.as_paddr(),
                is_tail: false,
            })
        }
    }

    /// Shares its page with private readers, as a file's page cache does.
    struct SharedOnRead {
        page: crate::mem::page::ContiguousPages,
    }
    impl MemoryMappingOps for SharedOnRead {
        fn get_mapping_info(&self, _: usize, _: usize) -> Result<MemoryMappingInfo, &'static str> {
            Err("fault-backed test mapping")
        }
        fn supports_mmap(&self) -> bool {
            true
        }
        fn resolve_fault(
            &self,
            _: &AccessKind,
            _: usize,
            _: usize,
        ) -> Result<
            crate::object::capability::memory_mapping::ResolveFaultResult,
            crate::object::capability::memory_mapping::ResolveFaultError,
        > {
            Ok(
                crate::object::capability::memory_mapping::ResolveFaultResult {
                    paddr_page_base: self.page.as_paddr(),
                    is_tail: false,
                },
            )
        }
        fn private_fault_requires_copy(&self, access: &AccessKind) -> bool {
            access.op == AccessOp::Store
        }
    }

    #[test_case]
    fn user_copy_into_a_private_mapping_never_writes_the_owners_page() {
        let vm = VirtualMemoryManager::new();
        vm.set_asid(crate::arch::vm::alloc_virtual_address_space());
        let owner = Arc::new(SharedOnRead {
            page: crate::mem::page::ContiguousPages::new(1).unwrap(),
        });
        let owner_page = crate::vm::addr::phys_to_virt(owner.page.as_paddr()) as *mut u8;
        // SAFETY: the test's own page.
        unsafe { core::ptr::write_bytes(owner_page, 0x5a, 4096) };
        let vaddr = 0x4000_0000;
        vm.add_memory_map(VirtualMemoryMap::new(
            PhysicalMemoryArea::new(0, 0),
            MemoryArea::new(vaddr, vaddr + 4095),
            0xb,
            false,
            Some(owner.clone()),
        ))
        .unwrap();
        // A read shares the owner's page, as a file's page cache.
        vm.lazy_map_page_with(AccessKind {
            op: AccessOp::Load,
            vaddr,
            size: None,
        })
        .unwrap();
        assert_eq!(vm.translate_to_phys(vaddr), Some(owner.page.as_paddr()));
        // A kernel copy out to user memory writes the mapping's own copy.
        let written =
            crate::library::std::usercopy::copy_to_user_prefix(&vm, vaddr + 8, &[1, 2, 3]);
        assert_eq!(written, 3);
        // SAFETY: the test's own page.
        assert_eq!(unsafe { *owner_page.add(8) }, 0x5a);
        let copy = vm.translate_to_phys(vaddr + 8).unwrap();
        assert_ne!(copy & !0xfff, owner.page.as_paddr());
        // SAFETY: the copy is a live page of this address space.
        assert_eq!(
            unsafe { *(crate::vm::addr::phys_to_virt(copy) as *const u8) },
            1
        );
    }

    #[test_case]
    fn memory_shortage_retries_once_and_keeps_exhaustion_an_internal_fault() {
        use core::sync::atomic::{AtomicUsize, Ordering};
        for always_fails in [false, true] {
            let vm = VirtualMemoryManager::new();
            vm.set_asid(crate::arch::vm::alloc_virtual_address_space());
            let owner = Arc::new(AllocationShortage {
                attempts: AtomicUsize::new(0),
                always_fails,
                page: crate::mem::page::ContiguousPages::new(1).unwrap(),
            });
            let access = AccessKind {
                op: AccessOp::Load,
                vaddr: 0x30000000,
                size: None,
            };
            vm.add_memory_map(VirtualMemoryMap::new(
                PhysicalMemoryArea::new(0, 0),
                MemoryArea::new(access.vaddr, access.vaddr + 4095),
                9,
                true,
                Some(owner.clone()),
            ))
            .unwrap();
            let result = vm.resolve_user_memory_fault(access);
            if always_fails {
                assert!(matches!(result, Err(UserFaultResolutionError::Internal(_))));
            } else {
                assert!(result.is_ok(), "{result:?}");
                assert_eq!(
                    vm.get_root_page_table().unwrap().translate(access.vaddr),
                    Some(owner.page.as_paddr())
                );
            }
            assert_eq!(owner.attempts.load(Ordering::Relaxed), 2);
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct UserMemoryFault {
    pub access: AccessKind,
    pub reason: UserMemoryFaultReason,
}

#[derive(Clone, Copy, Debug)]
pub enum UserFaultResolutionError {
    User(UserMemoryFault),
    Internal(&'static str),
}

impl super::manager::VirtualMemoryManager {
    /// Resolve demand paging first, distinguishing user access violations from
    /// allocation/backing failures. Internal failures must not become catchable
    /// address errors merely because an allocation failed.
    pub fn resolve_user_memory_fault(
        &self,
        access: AccessKind,
    ) -> Result<(), UserFaultResolutionError> {
        // Most faults only give a private overlay a page: threads of one
        // address space resolve those together.
        if self.mapping_transaction_shared().fault(access).is_ok() {
            return Ok(());
        }
        let mapping = self.mapping_transaction();
        let violation = || {
            self.search_memory_map(access.vaddr).and_then(|map| {
                let required = 8 | match access.op {
                    AccessOp::Load => 1,
                    AccessOp::Store => 2,
                    AccessOp::Instruction => 4,
                };
                (map.permissions & required != required).then_some(UserMemoryFault {
                    access,
                    reason: UserMemoryFaultReason::Protection,
                })
            })
        };
        if let Some(fault) = violation() {
            return Err(UserFaultResolutionError::User(fault));
        }
        match mapping.fault(access) {
            Ok(()) => Ok(()),
            Err(reason) => {
                if let Some(fault) = violation() {
                    return Err(UserFaultResolutionError::User(fault));
                }
                if self.search_memory_map(access.vaddr).is_none() {
                    Err(UserFaultResolutionError::User(UserMemoryFault {
                        access,
                        reason: UserMemoryFaultReason::Unmapped,
                    }))
                } else {
                    Err(UserFaultResolutionError::Internal(reason))
                }
            }
        }
    }
}
