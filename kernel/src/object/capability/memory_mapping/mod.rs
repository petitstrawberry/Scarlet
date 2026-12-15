//! Memory mapping capability module
//!
//! This module provides the MemoryMappingOps trait for objects that support
//! memory mapping operations like mmap and munmap.

pub mod anon_owner;
pub mod private_overlay;
pub mod syscall;

use crate::vm::vmem::MemoryAttribute;
use alloc::sync::Arc;

pub use syscall::{sys_memory_map, sys_memory_protect, sys_memory_query, sys_memory_unmap};

/// Information needed to map a region of an object into virtual memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryMappingInfo {
    /// Physical address backing the mapping.
    pub paddr: u64,
    /// Scarlet virtual-memory permission bits allowed by the object.
    pub permissions: usize,
    /// Whether the mapping is shared with other tasks.
    pub is_shared: bool,
    /// Cacheability/device attribute requested for the mapping.
    pub memory_attribute: MemoryAttribute,
}

impl MemoryMappingInfo {
    /// Creates mapping information for normal cacheable memory.
    ///
    /// # Arguments
    /// * `paddr` - Physical address backing the mapping
    /// * `permissions` - Scarlet virtual-memory permission bits allowed by the object
    /// * `is_shared` - Whether the mapping is shared with other tasks
    ///
    /// # Returns
    /// Mapping information with [`MemoryAttribute::Normal`].
    pub const fn new(paddr: u64, permissions: usize, is_shared: bool) -> Self {
        Self {
            paddr,
            permissions,
            is_shared,
            memory_attribute: MemoryAttribute::Normal,
        }
    }

    /// Returns this mapping information with an explicit memory attribute.
    ///
    /// # Arguments
    /// * `memory_attribute` - Cacheability/device attribute requested for the mapping
    ///
    /// # Returns
    /// The mapping information with the supplied memory attribute.
    pub const fn with_memory_attribute(self, memory_attribute: MemoryAttribute) -> Self {
        Self {
            memory_attribute,
            ..self
        }
    }
}

#[derive(Clone, Copy)]
pub struct MappingRequest {
    pub offset: usize,
    pub length: usize,
    pub is_shared: bool,
    pub permissions: usize,
    /// Explicit private demand mapping. An unspecified sharing mode may
    /// still request initial backing.
    pub private_demand: bool,
    /// Linux device mappings may admit a shorter page-aligned prefix.
    pub allow_shorter: bool,
}

pub struct PreparedMapping {
    pub length: usize,
    pub info: Option<MemoryMappingInfo>,
    /// The range owner retains the backing and binds the requested offset.
    /// If absent, the caller retains the original object.
    pub owner: Option<Arc<dyn MemoryMappingOps>>,
    /// Optional target for the initial on_mapped callback. Later lifecycle
    /// callbacks are delivered to the VMA owner.
    pub notification: Option<Arc<dyn MemoryMappingOps>>,
    pub maximum_permissions: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum MappingError {
    PermissionDenied,
    Unsupported,
    InvalidRange(&'static str),
}

/// Memory mapping operations capability
///
/// This trait represents the ability to provide memory mapping information
/// and receive notifications about mapping lifecycle events.
/// Objects that support memory mapping (like files and devices) should implement
/// this trait to provide mmap/munmap functionality.
/// An owner-backed `VirtualMemoryMap` retains a strong `Arc` to its owner, so
/// closing the originating handle does not by itself release that owner. These
/// hooks supply backing/lifecycle behavior; they do not install PTEs themselves.
pub trait MemoryMappingOps: Send + Sync {
    /// Admit a mapping and capture its initial backing, owner and permission
    /// ceiling together. Objects with replaceable backing override this to
    /// obtain both the address and its lease from the same snapshot.
    fn prepare_mapping(&self, request: MappingRequest) -> Result<PreparedMapping, MappingError> {
        let maximum_permissions = self.new_mapping_permissions(request.is_shared);
        if request.permissions & !maximum_permissions != 0 {
            return Err(MappingError::PermissionDenied);
        }
        if !self.supports_mmap() || (request.private_demand && !self.supports_private_mmap()) {
            return Err(MappingError::Unsupported);
        }

        let mut length = request.length;
        let info = if request.private_demand {
            None
        } else {
            loop {
                match self.get_mapping_info_with(request.offset, length, request.is_shared) {
                    Ok(info) => break Some(info),
                    Err(_) if request.allow_shorter && length > crate::environment::PAGE_SIZE => {
                        length -= crate::environment::PAGE_SIZE;
                    }
                    Err(error) => return Err(MappingError::InvalidRange(error)),
                }
            }
        };
        Ok(PreparedMapping {
            length,
            info,
            owner: self.mapping_owner_for_range(request.offset, length),
            notification: None,
            maximum_permissions,
        })
    }

    /// Whether a process fork inherits this mapping. Process-specific receive
    /// buffers can opt out; threads sharing the address space keep the mapping.
    fn inherit_on_fork(&self) -> bool {
        true
    }

    /// Permanent permission ceiling, including subsequent protection changes.
    fn maximum_mapping_permissions(&self) -> usize {
        usize::MAX
    }

    /// Admit a new mapping and capture its permission ceiling. Restrictions
    /// added later must not revoke permissions from an already admitted VMA.
    /// Call once per mmap and retain the result across placement retries,
    /// protection changes, VMA splits, and fork. Private COW mappings may have
    /// a different ceiling from mappings that can modify the shared object.
    fn new_mapping_permissions(&self, _is_shared: bool) -> usize {
        self.maximum_mapping_permissions()
    }

    /// Optional range-specific owner, retaining the object's backing and offset
    /// independently of virtual addresses reused in other processes.
    fn mapping_owner_for_range(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Option<alloc::sync::Arc<dyn MemoryMappingOps>> {
        None
    }

    /// Get mapping information for a region of the object
    ///
    /// Returns the physical address, permissions, sharing information, and
    /// memory attribute for mapping a region of this object into virtual memory.
    ///
    /// # Arguments
    /// * `offset` - Offset within the object to start mapping from
    /// * `length` - Length of the mapping in bytes
    ///
    /// # Returns
    /// * `Result<MemoryMappingInfo, &'static str>` - Mapping information on success
    fn get_mapping_info(
        &self,
        offset: usize,
        length: usize,
    ) -> Result<MemoryMappingInfo, &'static str>;

    /// Get mapping information with sharing intent.
    ///
    /// Default implementation ignores `is_shared` and delegates to
    /// `get_mapping_info` for backward compatibility.
    ///
    /// # Arguments
    /// * `offset` - Offset within the object to start mapping from
    /// * `length` - Length of the mapping in bytes
    /// * `is_shared` - Whether the caller requested a shared mapping
    ///
    /// # Returns
    /// Mapping information on success.
    fn get_mapping_info_with(
        &self,
        offset: usize,
        length: usize,
        _is_shared: bool,
    ) -> Result<MemoryMappingInfo, &'static str> {
        self.get_mapping_info(offset, length)
    }

    /// Notification that a mapping has been created
    ///
    /// Called when a mapping of this object has been successfully created
    /// in the virtual memory manager. The object can use this to track
    /// its active mappings.
    ///
    /// # Arguments
    /// * `vaddr` - Virtual address where the mapping was created
    /// * `paddr` - Physical backing address, or zero for a private mapping whose
    ///   pages will be supplied later through fault resolution.
    /// * `length` - Length of the mapping in bytes
    /// * `offset` - Offset within the object that was mapped
    ///
    /// # Returns
    /// No value. The default does not track mappings. A notification can describe
    /// a reserved VMA whose individual pages have not yet been faulted in.
    fn on_mapped(&self, vaddr: usize, paddr: u64, length: usize, offset: usize) {}

    /// Notify an owner that fork retained an existing shared mapping.
    ///
    /// `vm_start` is the original virtual mapping origin, including after a
    /// partial unmap. It is not an offset in the backing object. Existing
    /// backing bindings remain valid through the retained owner Arc. Owners
    /// that count mapping references may increment that count here; the
    /// default preserves the binding without registering a new mapping.
    fn on_mapping_inherited(&self, vaddr: usize, paddr: u64, length: usize, vm_start: usize) {}

    /// Notification that a mapping has been removed
    ///
    /// Called when a mapping of this object has been removed from
    /// the virtual memory manager. The object should clean up any
    /// tracking of this mapping.
    ///
    /// # Arguments
    /// * `vaddr` - Virtual address where the mapping was removed
    /// * `length` - Length of the mapping that was removed
    ///
    /// # Returns
    /// No value. The default is a no-op; implementations must account for partial
    /// unmaps and other mappings still retaining the owner.
    fn on_unmapped(&self, vaddr: usize, length: usize) {}

    /// Check if memory mapping is supported
    ///
    /// # Arguments
    /// * `self` - Object whose mapping capability is queried.
    ///
    /// # Returns
    /// * `bool` - true if this object advertises memory mapping (the default).
    ///   A particular range can still be rejected by `get_mapping_info`.
    fn supports_mmap(&self) -> bool {
        true
    }

    /// Whether a private normal-memory mapping may gain read/write/execute
    /// permissions after creation. Anonymous and fork-COW backing can opt in;
    /// object/device mappings retain their existing permission ceiling.
    fn supports_permission_changes(&self) -> bool {
        false
    }

    /// Whether shared mappings may regain permissions within the ceiling
    /// captured at admission. Device and other shared owners must opt in.
    fn supports_shared_permission_changes(&self) -> bool {
        false
    }

    /// Whether private normal-memory backing can move while preserving page
    /// indices. Owners opting in must not track the original virtual address.
    fn supports_private_relocation(&self) -> bool {
        false
    }

    /// Return whether this object supports private copy-on-write mappings.
    ///
    /// Objects whose mappings must preserve shared device-memory semantics can
    /// reject `MAP_PRIVATE` without affecting their shared mapping capability.
    ///
    /// # Arguments
    /// * `self` - Object whose private-mapping support is queried.
    ///
    /// # Returns
    /// `true` when private mappings are advertised (the default).
    fn supports_private_mmap(&self) -> bool {
        true
    }

    /// Diagnostic helper: return a short owner name for logging
    ///
    /// Default implementation returns a generic "object" string. Implementers
    /// (e.g. VfsFileObject) should override to provide more meaningful names
    /// such as file paths.
    ///
    /// # Arguments
    /// * `self` - Mapping owner to describe.
    ///
    /// # Returns
    /// A short diagnostic name for this mapping owner.
    fn mmap_owner_name(&self) -> alloc::string::String {
        alloc::string::String::from("object")
    }

    /// Return whether this owner may grow an existing VMA on an out-of-range fault.
    ///
    /// Most mappings have a fixed virtual range determined by mmap. Owners should
    /// only return true when their backing object can grow independently after
    /// the VMA was created, and faults beyond the current VMA should make the
    /// VMA cover the newly valid backing range.
    ///
    /// # Arguments
    /// * `self` - Owner whose growth policy is queried.
    ///
    /// # Returns
    /// `true` when the virtual memory manager may extend the VMA after a
    /// successful out-of-range fault resolution. The default is `false`.
    fn can_extend_vma_on_fault(&self) -> bool {
        false
    }

    /// Inspect backing-page residency without faulting in or allocating a page.
    ///
    /// `page_idx` is relative to the original mapping, as in `resolve_fault`.
    /// Return `None` when the owner cannot answer without side effects.
    fn is_page_resident(&self, _page_idx: usize) -> Option<bool> {
        None
    }

    /// For each of `count` pages from `vaddr`, the page a load there would
    /// map, only if it is already in memory: no I/O, no allocation, no change
    /// to the object. Fault-around maps such pages read-only next to a
    /// faulting one. `vm_start` is as in `resolve_fault`. Empty when the
    /// owner cannot say cheaply.
    fn resident_pages(
        &self,
        _vm_start: usize,
        _vaddr: usize,
        _count: usize,
    ) -> alloc::vec::Vec<Option<u64>> {
        alloc::vec::Vec::new()
    }

    /// Resolve the physical backing page for a fault on an owner-backed mapping.
    ///
    /// # Arguments
    /// * `access` - Access that caused the fault
    /// * `page_idx` - Page index within the original mapping
    /// * `vm_start` - Original virtual start address for the mapping, retained
    ///   across VMA splits rather than replaced with a surviving fragment's start.
    ///
    /// # Returns
    /// The resolved backing page, or an error describing why the fault cannot be
    /// resolved. The default returns `ResolveFaultError::NoResolver`,
    /// permitting a VMA with initial physical backing to use that backing.
    fn resolve_fault(
        &self,
        access: &crate::object::capability::memory_mapping::AccessKind,
        page_idx: usize,
        vm_start: usize,
    ) -> core::result::Result<
        crate::object::capability::memory_mapping::ResolveFaultResult,
        crate::object::capability::memory_mapping::ResolveFaultError,
    > {
        let _ = access;
        let _ = page_idx;
        let _ = vm_start;
        Err(crate::object::capability::memory_mapping::ResolveFaultError::NoResolver)
    }

    /// Choose the actual page-table permissions for a resolved fault.
    ///
    /// The virtual memory map keeps the maximum permissions requested by mmap,
    /// while some owners need to install a stricter PTE temporarily. A
    /// framebuffer compatibility mapping, for example, keeps the VM map
    /// writable but resolves read faults as read-only so a later store still
    /// traps and can mark the legacy framebuffer dirty.
    ///
    /// # Arguments
    /// * `access` - Access that caused the fault
    /// * `default_permissions` - Permissions from the virtual memory map
    ///
    /// # Returns
    /// The permissions to install in the page table for this fault.
    fn fault_page_permissions(
        &self,
        access: &crate::object::capability::memory_mapping::AccessKind,
        default_permissions: usize,
    ) -> usize {
        let _ = access;
        default_permissions
    }

    /// An extent whose physical backing remains contiguous and live while this
    /// mapping retains the owner. Per-access permissions still apply.
    fn stable_physical_extent(&self, _page_index: usize, _pages: usize) -> Option<u64> {
        None
    }

    /// True only when this owner's publication view is fixed for its entire
    /// lifetime. Changes that replace the VMA still invalidate the VM snapshot.
    #[cfg(feature = "hosted")]
    fn has_fixed_publication(&self) -> bool {
        false
    }

    /// Version of the complete hosted publication view: resident extents,
    /// per-access permissions, private-copy policy and instruction intervals.
    /// Return None unless *every* mutation of that view changes the version.
    /// Read the version under the same lock as publication; advance it before
    /// releasing that lock. Versions must never be reused during owner life.
    /// This is a cache key, not a replacement for revocation/quiescence.
    #[cfg(feature = "hosted")]
    fn publication_generation(&self) -> Option<u64> {
        None
    }

    /// The page ranges, owner-relative, whose publication view changed after
    /// `generation` (a value of [`Self::publication_generation`]), when the
    /// owner still knows them; `None` asks for a complete rebuild.
    #[cfg(feature = "hosted")]
    fn publication_changes_since(
        &self,
        _generation: u64,
    ) -> Option<alloc::vec::Vec<(usize, usize)>> {
        None
    }

    /// Visit nonoverlapping resident spans in ascending owner-relative page order.
    /// Sparse owners leave unpopulated spans to the ordinary fault path.
    #[cfg(feature = "hosted")]
    fn visit_resident_extents(
        &self,
        start: usize,
        count: usize,
        visit: &mut dyn FnMut(usize, usize, u64),
    ) {
        if let Some(pa) = self.stable_physical_extent(start, count) {
            visit(start, count, pa);
        }
    }

    /// ELF instruction intervals relative to this mapping's original start.
    #[cfg(feature = "hosted")]
    fn instruction_ranges(&self) -> Option<Arc<[core::ops::Range<usize>]>> {
        None
    }

    /// This owner as a private overlay, which holds an anonymous private
    /// mapping's own pages above its base owner.
    fn as_private_overlay(&self) -> Option<&private_overlay::PrivateOverlay> {
        None
    }

    /// All pages of this owner resolve to immutable zero-filled normal memory.
    fn has_immutable_zero_backing(&self) -> bool {
        false
    }

    /// Decide whether a private mapping fault must copy the resolved backing page.
    ///
    /// Most private object mappings use the owner as immutable backing storage
    /// and therefore copy on every resolved fault. Fork COW mappings override
    /// this so reads can share the backing page and stores perform the copy.
    ///
    /// # Arguments
    /// * `access` - Access that caused the fault.
    ///
    /// # Returns
    /// `true` when the fault handler must allocate a private page.
    fn private_fault_requires_copy(
        &self,
        access: &crate::object::capability::memory_mapping::AccessKind,
    ) -> bool {
        let _ = access;
        true
    }

    /// Release a range of pages owned by this mapping object.
    ///
    /// # Arguments
    /// * `start_page_idx` - First page index to release
    /// * `page_count` - Number of pages to release
    ///
    /// # Returns
    /// No value. The default is a no-op; implementations must preserve pages
    /// still needed by other mappings or owners.
    fn release_pages(&self, _start_page_idx: usize, _page_count: usize) {}

    /// Clone this mapping owner for a forked task.
    ///
    /// # Arguments
    /// * `self` - Existing owner from which to derive child-specific state.
    ///
    /// # Returns
    /// A cloned mapping owner when the object supports fork-specific ownership,
    /// or `None` by default. `None` is not itself a request to drop the parent's owner.
    fn fork_clone(&self) -> Option<alloc::sync::Arc<dyn MemoryMappingOps>> {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessOp {
    Instruction,
    Load,
    Store,
}

#[derive(Clone, Copy, Debug)]
pub struct AccessKind {
    pub op: AccessOp,
    pub vaddr: usize,
    pub size: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
pub struct ResolveFaultResult {
    pub paddr_page_base: u64,
    pub is_tail: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum ResolveFaultError {
    /// The owner only tracks an eager mapping's lifetime. Its VMA supplies
    /// the physical backing directly.
    NoResolver,
    Invalid,
    Unmapped,
    /// Backing could not be allocated. Unlike an invalid address, this may
    /// be retried after reclaiming unused cache pages outside the owner lock.
    NoMemory,
}

#[cfg(test)]
mod tests {
    use crate::sync::IrqRwSpinLock;

    use super::*;

    // Mock object that implements MemoryMappingOps for testing
    struct MockMappableObject {
        should_fail: bool,
        mapped_regions: IrqRwSpinLock<alloc::vec::Vec<(usize, usize)>>, // (vaddr, length)
    }

    impl MockMappableObject {
        fn new(should_fail: bool) -> Self {
            MockMappableObject {
                should_fail,
                mapped_regions: IrqRwSpinLock::new(alloc::vec::Vec::new()),
            }
        }
    }

    impl MemoryMappingOps for MockMappableObject {
        fn get_mapping_info(
            &self,
            offset: usize,
            _length: usize,
        ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
            if self.should_fail {
                Err("Mock get_mapping_info failure")
            } else {
                // Return mock physical address, read/write permissions, not shared
                Ok(MemoryMappingInfo::new(
                    0x80000000 + offset as u64,
                    0x3,
                    false,
                ))
            }
        }

        fn on_mapped(&self, vaddr: usize, _paddr: u64, length: usize, _offset: usize) {
            if !self.should_fail {
                self.mapped_regions.write().push((vaddr, length));
            }
        }

        fn on_unmapped(&self, vaddr: usize, length: usize) {
            if !self.should_fail {
                let mut regions = self.mapped_regions.write();
                if let Some(pos) = regions
                    .iter()
                    .position(|(v, l)| *v == vaddr && *l == length)
                {
                    regions.remove(pos);
                }
            }
        }

        fn supports_mmap(&self) -> bool {
            !self.should_fail
        }

        fn mmap_owner_name(&self) -> alloc::string::String {
            alloc::string::String::from("mock_object")
        }
    }

    #[test_case]
    fn test_memory_mapping_ops_trait() {
        // Test the MemoryMappingOps trait implementation
        let mock_obj = MockMappableObject::new(false);

        // Test supports_mmap
        assert!(mock_obj.supports_mmap());

        // Test successful get_mapping_info
        let result = mock_obj.get_mapping_info(1024, 8192);
        assert!(result.is_ok());
        let info = result.unwrap();
        assert_eq!(info.paddr, 0x80000400); // 0x80000000 + 1024
        assert_eq!(info.permissions, 0x3);
        assert!(!info.is_shared);
        assert_eq!(info.memory_attribute, MemoryAttribute::Normal);

        // Test on_mapped notification
        mock_obj.on_mapped(0x10000000, 0x80000400, 8192, 1024);
        assert_eq!(mock_obj.mapped_regions.read().len(), 1);
        assert_eq!(mock_obj.mapped_regions.read()[0], (0x10000000, 8192));

        // Test on_unmapped notification
        mock_obj.on_unmapped(0x10000000, 8192);
        assert_eq!(mock_obj.mapped_regions.read().len(), 0);
    }

    #[test_case]
    fn only_explicit_private_mapping_skips_initial_backing() {
        let object = MockMappableObject::new(false);
        let request = MappingRequest {
            offset: 0,
            length: crate::environment::PAGE_SIZE,
            is_shared: false,
            permissions: 1,
            private_demand: false,
            allow_shorter: false,
        };
        assert!(object.prepare_mapping(request).unwrap().info.is_some());
        assert!(
            object
                .prepare_mapping(MappingRequest {
                    private_demand: true,
                    ..request
                })
                .unwrap()
                .info
                .is_none()
        );
    }

    #[test_case]
    fn test_memory_mapping_failure_cases() {
        // Test failure cases
        let mock_fail_obj = MockMappableObject::new(true);

        // Test supports_mmap returns false for failing object
        assert!(!mock_fail_obj.supports_mmap());

        // Test failed get_mapping_info
        let result = mock_fail_obj.get_mapping_info(0, 4096);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), "Mock get_mapping_info failure");

        // Test that on_mapped/on_unmapped don't panic for failing object
        mock_fail_obj.on_mapped(0x10000000, 0x80000000, 4096, 0);
        mock_fail_obj.on_unmapped(0x10000000, 4096);
        // Should not crash
    }
}
