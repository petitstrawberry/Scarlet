use crate::{
    abi::linux::generic::{
        LinuxAbi,
        errno::{self, to_result},
    },
    arch::Trapframe,
    environment::PAGE_SIZE,
    object::capability::memory_mapping::{
        MappingError, MappingRequest,
        syscall::{physical_area_for_mapping, reclaim_private_removed_mappings},
    },
    task::mytask,
    vm::addr::{is_direct_mapped, virt_to_phys},
    vm::vmem::{MemoryArea, VirtualMemoryMap},
};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

/// The page size chosen on the kernel command line; 0 follows the host.
static PAGE_SIZE_CHOICE: AtomicUsize = AtomicUsize::new(0);

/// Apply `linux.page_size=` from the kernel command line: `4k` (or `4096`)
/// shows Linux programs 4 KiB pages, `host` the host's page size (the
/// default). Programs that assume 4 KiB pages need `4k` on a host with larger
/// pages, where they run slower: partly mapped host pages are emulated.
pub fn configure_page_size(cmdline: &str) {
    for value in cmdline
        .split_whitespace()
        .filter_map(|word| word.strip_prefix("linux.page_size="))
    {
        match value {
            "4k" | "4K" | "4096" => PAGE_SIZE_CHOICE.store(PAGE_SIZE, Ordering::Relaxed),
            "host" => PAGE_SIZE_CHOICE.store(0, Ordering::Relaxed),
            _ => crate::println!("[linux] ignoring linux.page_size={}: use 4k or host", value),
        }
    }
}

/// The page size Linux programs see: AT_PAGESZ and the granule of mappings
/// the kernel places. It is the host's page size on a hosted kernel unless
/// `linux.page_size=4k` was given, and 4 KiB elsewhere.
pub(crate) fn page_size() -> usize {
    match PAGE_SIZE_CHOICE.load(Ordering::Relaxed) {
        0 => crate::vm::execution_page_size(),
        size => size,
    }
}

// Leave low addresses available for fixed executable images and Wine's PE
// reservations. In particular, Wine's large virtual page table must not occupy
// the low address range it subsequently probes in 64 KiB steps.
pub(crate) const LINUX_MMAP_BASE: usize = {
    use crate::environment::{DEFAULT_USER_MMAP_BASE, USER_LOWER_CANONICAL_END};
    let midpoint = USER_LOWER_CANONICAL_END / 2;
    // A hosted address space reserves the lower part of the window for Darwin.
    if midpoint < DEFAULT_USER_MMAP_BASE {
        DEFAULT_USER_MMAP_BASE
    } else {
        midpoint
    }
};

fn mmap_permission_errno(object: &crate::object::KernelObject, prot: usize) -> usize {
    // Linux distinguishes a noexec mount from other mapping permission failures.
    if prot & 4 != 0
        && object
            .as_file()
            .is_some_and(|file| !file.allows_execution())
    {
        errno::EPERM
    } else {
        errno::EACCES
    }
}

fn checked_mmap_address(addr: usize, length: usize, flags: usize) -> Result<usize, usize> {
    const FIXED_FLAGS: usize = 0x10 | 0x100000; // FIXED and FIXED_NOREPLACE
    let fixed = flags & FIXED_FLAGS != 0;
    let page_size = PAGE_SIZE;
    if fixed && !addr.is_multiple_of(page_size) {
        return Err(errno::EINVAL);
    }
    let address = addr & !(page_size - 1);
    let valid = length != 0
        && address
            .checked_add(length)
            .is_some_and(|end| end <= crate::environment::USER_LOWER_CANONICAL_END);
    if valid {
        Ok(address)
    } else if fixed {
        // ENOMEM, not EEXIST: Wine probes the host address-space limit with
        // FIXED_NOREPLACE and interprets EEXIST as a valid, occupied address.
        Err(errno::ENOMEM)
    } else {
        Ok(0) // An unusable non-fixed hint does not constrain placement.
    }
}

/// Create a Linux-compatible virtual memory mapping.
///
/// # Arguments
///
/// * `abi` - Linux ABI state used to resolve file descriptors.
/// * `trapframe` - Register state containing the `mmap` syscall arguments.
///
/// # Returns
///
/// The mapped virtual address on success, or a negated Linux errno on failure.
pub fn sys_mmap(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };
    trapframe.increment_pc_next(&task);
    mmap_for_task(abi, trapframe, &task)
}

fn mmap_for_task(abi: &mut LinuxAbi, trapframe: &Trapframe, task: &crate::task::Task) -> usize {
    // Linux mmap constants
    const MAP_ANONYMOUS: usize = 0x20;
    #[allow(dead_code)]
    const MAP_FIXED: usize = 0x10;
    const MAP_FIXED_NOREPLACE: usize = 0x100000;
    #[allow(dead_code)]
    const MAP_SHARED: usize = 0x01;

    // Linux protection flags
    const PROT_READ: usize = 0x1;
    const PROT_WRITE: usize = 0x2;
    const PROT_EXEC: usize = 0x4;

    let addr = trapframe.get_arg(0);
    let length = trapframe.get_arg(1);
    let prot = trapframe.get_arg(2);
    let flags = trapframe.get_arg(3);
    let fd = trapframe.get_arg(4) as isize;
    let offset = trapframe.get_arg(5);

    // Input validation
    // Reject unaligned byte offsets before changing any mapping, including
    // MAP_FIXED replacements. Wine relies on EINVAL here to load PE sections
    // with sector-aligned raw offsets using anonymous memory and pread instead.
    let alignment = crate::vm::execution_page_size();
    if length == 0 || !offset.is_multiple_of(PAGE_SIZE) {
        return to_result(errno::EINVAL);
    }

    if !crate::vm::vmem::VirtualMemoryPermission::supports_user_protection(prot) {
        return to_result(errno::EACCES);
    }

    // Include the partial final Linux page for both fixed and freely placed
    // VMAs. A mapping the kernel places covers whole pages of the size
    // advertised to Linux userspace in AT_PAGESZ.
    let granule = if flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) == 0 {
        page_size()
    } else {
        PAGE_SIZE
    };
    let Some(aligned_length) = length.checked_next_multiple_of(granule) else {
        return to_result(errno::EINVAL);
    };

    let addr = match checked_mmap_address(addr, aligned_length, flags) {
        Ok(addr) => addr,
        Err(error) => return to_result(error),
    };

    // Handle ANONYMOUS mappings specially
    if (flags & MAP_ANONYMOUS) != 0 {
        // After checking offset alignment, Linux ignores fd and the offset
        // value for anonymous mappings. In particular, raw variadic syscall
        // wrappers on 64-bit architectures
        // can pass an `int` -1 as 0x00000000ffffffff rather than a
        // sign-extended register value.  Requiring one exact representation
        // here rejects otherwise valid Linux binaries.
        return handle_anonymous_mapping(&task, addr, aligned_length, prot, flags);
    }

    // Handle file-backed mappings
    if fd == -1 {
        return to_result(errno::EINVAL);
    }

    // Get handle from Linux fd
    let handle = match abi.get_handle(fd as usize) {
        Some(h) => h,
        None => return to_result(errno::EBADF),
    };

    // Get kernel object from handle
    let kernel_obj = match task.handle_table.get(handle) {
        Some(obj) => obj,
        None => return to_result(errno::EBADF),
    };
    // Preserve the open-file check for ABI extensions that install
    // their own mappings. Generic mappings use the ceiling from preparation.
    let open_ceiling = kernel_obj
        .as_memory_mappable()
        .map_or(usize::MAX, |object| {
            object.new_mapping_permissions(flags & MAP_SHARED != 0)
        });
    if prot & !open_ceiling != 0 {
        return to_result(mmap_permission_errno(&kernel_obj, prot));
    }
    if let Some(result) = abi.extensions.mmap(
        task,
        &kernel_obj,
        crate::abi::linux::extensions::FileMapping {
            address: addr,
            length: aligned_length,
            protection: prot,
            flags,
            offset,
        },
    ) {
        return result;
    }
    // Special case: KVM vCPU mmap (shared kvm_run page).
    // kvmtool calls mmap(vcpu_fd, ...) to map the per-vCPU kvm_run structure.
    // This bypasses the generic MemoryMappingOps path because HypervisorVcpu
    // doesn't implement that trait — the kvm_run page is managed by the KVM
    // compat layer instead.
    #[cfg(feature = "hypervisor")]
    if let Some(vcpu) = kernel_obj.as_hypervisor_vcpu() {
        return handle_kvm_vcpu_mmap(&task, vcpu, addr, aligned_length, prot, flags);
    }

    // Check if object supports MemoryMappingOps
    let memory_mappable = match kernel_obj.as_memory_mappable() {
        Some(mappable) => mappable,
        None => return to_result(errno::ENODEV),
    };

    let is_shared = flags & MAP_SHARED != 0;
    let is_fixed_noreplace = flags & MAP_FIXED_NOREPLACE != 0;
    let is_fixed = flags & MAP_FIXED != 0 && !is_fixed_noreplace;
    const MAP_PRIVATE: usize = 0x02;
    let private_demand = flags & MAP_PRIVATE != 0 && !is_shared;
    let prepared = match memory_mappable.prepare_mapping(MappingRequest {
        offset,
        length: aligned_length,
        is_shared,
        permissions: prot,
        private_demand,
        allow_shorter: true,
    }) {
        Ok(prepared) => prepared,
        Err(MappingError::PermissionDenied) => {
            return to_result(mmap_permission_errno(&kernel_obj, prot));
        }
        Err(MappingError::Unsupported) => return to_result(errno::ENODEV),
        Err(MappingError::InvalidRange(_)) => return to_result(errno::EINVAL),
    };

    // Determine final address
    let final_vaddr = if addr == 0 && !is_fixed && !is_fixed_noreplace {
        match task
            .vm_manager
            .find_unmapped_area(aligned_length, alignment)
        {
            Some(vaddr) => vaddr,
            None => return to_result(errno::ENOMEM),
        }
    } else {
        if addr % PAGE_SIZE != 0 {
            return to_result(errno::EINVAL);
        }

        if !is_fixed && !is_fixed_noreplace {
            let requested_end = addr + aligned_length - 1;
            let has_overlap = task.vm_manager.with_memmaps(|mm| {
                mm.values()
                    .any(|map| !(requested_end < map.vmarea.start || addr > map.vmarea.end))
            });

            if has_overlap {
                match task
                    .vm_manager
                    .find_unmapped_area(aligned_length, alignment)
                {
                    Some(vaddr) => vaddr,
                    None => return to_result(errno::ENOMEM),
                }
            } else {
                addr
            }
        } else {
            addr
        }
    };

    let prot_mask = prot & (PROT_READ | PROT_WRITE | PROT_EXEC);
    let length = prepared.length;
    let (paddr, permissions, memory_attribute) = match prepared.info {
        Some(info) => (
            info.paddr,
            info.permissions & prot_mask,
            info.memory_attribute,
        ),
        None => (0, prot_mask, crate::vm::vmem::MemoryAttribute::Normal),
    };
    let final_permissions = permissions | if prot != 0 { 0x08 } else { 0 };
    let vmarea = MemoryArea::new(final_vaddr, final_vaddr + length - 1);
    let Some(pmarea) = physical_area_for_mapping(paddr, length) else {
        return to_result(errno::EINVAL);
    };
    let owner = prepared
        .owner
        .or_else(|| kernel_obj.as_memory_mappable_arc());
    let vm_map = VirtualMemoryMap {
        pmarea,
        vmarea,
        vm_start: final_vaddr,
        mapping_origin: crate::vm::vmem::MappingOrigin::new(),
        maximum_permissions: prepared.maximum_permissions,
        permissions: final_permissions,
        is_shared,
        memory_attribute,
        owner,
    };

    let map_result = if is_fixed {
        task.vm_manager
            .add_memory_map_fixed(vm_map)
            .map(|removed| (final_vaddr, Some(removed)))
    } else if is_fixed_noreplace {
        task.vm_manager
            .add_memory_map(vm_map)
            .map(|_| (final_vaddr, None))
    } else {
        match task.vm_manager.add_memory_map(vm_map.clone()) {
            Ok(()) => Ok((final_vaddr, None)),
            Err(_) => task
                .vm_manager
                .add_memory_map_at_offset(vm_map, alignment, 0)
                .map(|addr| (addr, None)),
        }
    };

    match map_result {
        Ok((mapped_vaddr, removed_mappings_opt)) => {
            let notify = || {
                prepared
                    .notification
                    .as_deref()
                    .unwrap_or(memory_mappable)
                    .on_mapped(mapped_vaddr, paddr, length, offset);
            };
            if !private_demand {
                notify();
            }
            if let Some(removed_mappings) = removed_mappings_opt {
                for removed in &removed_mappings {
                    if (private_demand || removed.is_shared)
                        && let Some(owner) = &removed.owner
                    {
                        owner.on_unmapped(removed.vmarea.start, removed.vmarea.size());
                    }
                }
                reclaim_private_removed_mappings(task, &removed_mappings);
            }

            if private_demand {
                notify();
            }
            mapped_vaddr
        }
        Err(_) if is_fixed_noreplace => to_result(errno::EEXIST),
        Err(_) => to_result(errno::ENOMEM),
    }
}

/// Handle anonymous memory mapping based on scarlet's implementation
fn handle_anonymous_mapping(
    task: &crate::task::Task,
    vaddr: usize,
    aligned_length: usize,
    prot: usize,
    flags: usize,
) -> usize {
    let vaddr = match checked_mmap_address(vaddr, aligned_length, flags) {
        Ok(addr) => addr,
        Err(error) => return to_result(error),
    };
    // Linux protection flags
    const PROT_READ: usize = 0x1;
    const PROT_WRITE: usize = 0x2;
    const PROT_EXEC: usize = 0x4;
    const MAP_FIXED: usize = 0x10;
    const MAP_FIXED_NOREPLACE: usize = 0x100000;

    // For anonymous mappings, decide shareable based on flags
    const MAP_SHARED: usize = 0x01;
    let is_shared = (flags & MAP_SHARED) != 0;
    let is_map_fixed = (flags & MAP_FIXED) != 0;
    let is_map_fixed_noreplace = (flags & MAP_FIXED_NOREPLACE) != 0;

    // The direct-call unikernel task runs in the kernel address space without
    // a per-task hardware page table, so VMA-backed demand faults never run.
    // Back anonymous mappings with eagerly allocated physical pages mapped
    // into the kernel page table at a normal user-range virtual address.
    #[cfg(feature = "unikernel")]
    if task.uses_direct_kernel_buffers() {
        if is_map_fixed || is_map_fixed_noreplace {
            return to_result(errno::ENOMEM);
        }
        let pages = aligned_length / PAGE_SIZE;
        let Some(paddr) = crate::mem::pmm::alloc_contiguous_pages(pages) else {
            return to_result(errno::ENOMEM);
        };
        let allocated_pages = pages.next_power_of_two();
        let vaddr = match task
            .vm_manager
            .find_unmapped_area(aligned_length, crate::vm::execution_page_size())
        {
            Some(addr) => addr,
            None => {
                crate::mem::pmm::free_contiguous_pages(paddr, allocated_pages);
                return to_result(errno::ENOMEM);
            }
        };
        // SAFETY: the newly allocated physical pages are reachable through the
        // kernel direct map; clear them before exposing the mapping.
        unsafe {
            core::ptr::write_bytes(
                crate::vm::addr::phys_to_virt(paddr) as *mut u8,
                0,
                aligned_length,
            );
        }
        let permissions = prot & (PROT_READ | PROT_WRITE | PROT_EXEC);
        let map = VirtualMemoryMap {
            pmarea: crate::vm::vmem::PhysicalMemoryArea::new(
                paddr,
                paddr + aligned_length as u64 - 1,
            ),
            vmarea: MemoryArea::new(vaddr, vaddr + aligned_length - 1),
            vm_start: vaddr,
            mapping_origin: crate::vm::vmem::MappingOrigin::new_anonymous(),
            maximum_permissions: usize::MAX,
            permissions,
            is_shared: true,
            memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
            owner: None,
        };
        let kernel_vm = crate::vm::get_kernel_vm_manager();
        if kernel_vm.add_memory_map(map.clone()).is_err() {
            crate::mem::pmm::free_contiguous_pages(paddr, allocated_pages);
            return to_result(errno::ENOMEM);
        }
        let mapped = match kernel_vm.get_root_page_table() {
            Some(mut root) => root.map_memory_area(map.clone(), true, true),
            None => Err("kernel root page table unavailable"),
        };
        if mapped.is_err() {
            kernel_vm.remove_memory_map_by_addr(vaddr);
            crate::mem::pmm::free_contiguous_pages(paddr, allocated_pages);
            return to_result(errno::ENOMEM);
        }
        // Record the mapping in the task VM as well so later mmap calls do not
        // reuse the address range.
        if task.vm_manager.add_memory_map(map).is_err() {
            if let Some(mut root) = kernel_vm.get_root_page_table() {
                root.unmap_range(vaddr, vaddr + aligned_length - 1);
            }
            kernel_vm.remove_memory_map_by_addr(vaddr);
            crate::mem::pmm::free_contiguous_pages(paddr, allocated_pages);
            return to_result(errno::ENOMEM);
        }
        return vaddr;
    }

    // Determine the final address. MAP_FIXED is authoritative; otherwise a
    // null address asks the kernel to choose a free range.
    let alignment = crate::vm::execution_page_size();
    let final_vaddr = if is_map_fixed || is_map_fixed_noreplace {
        if vaddr % PAGE_SIZE != 0 {
            return to_result(errno::EINVAL);
        }
        vaddr
    } else if vaddr == 0 {
        match task
            .vm_manager
            .find_unmapped_area(aligned_length, alignment)
        {
            Some(addr) => addr,
            None => return to_result(errno::ENOMEM),
        }
    } else {
        // A non-fixed address is only a hint.  Linux rounds it to a page
        // boundary and is free to choose another non-overlapping range.
        let hint_vaddr = vaddr & !(PAGE_SIZE - 1);
        if hint_vaddr == 0 {
            match task
                .vm_manager
                .find_unmapped_area(aligned_length, alignment)
            {
                Some(addr) => addr,
                None => return to_result(errno::ENOMEM),
            }
        } else {
            let requested_end = match hint_vaddr.checked_add(aligned_length - 1) {
                Some(end) => end,
                None => return to_result(errno::EINVAL),
            };
            let has_overlap = task.vm_manager.with_memmaps(|mm| {
                mm.values()
                    .any(|map| !(requested_end < map.vmarea.start || hint_vaddr > map.vmarea.end))
            });

            if has_overlap {
                match task
                    .vm_manager
                    .find_unmapped_area(aligned_length, alignment)
                {
                    Some(addr) => addr,
                    None => return to_result(errno::ENOMEM),
                }
            } else {
                hint_vaddr
            }
        }
    };

    // Convert protection flags to kernel permissions
    let mut permissions = 0;
    if prot != 0 {
        permissions |= 0x08;
        if (prot & PROT_READ) != 0 {
            permissions |= 0x1;
        }
        if (prot & PROT_WRITE) != 0 {
            permissions |= 0x2;
        }
        if (prot & PROT_EXEC) != 0 {
            permissions |= 0x4;
        }
    }

    use crate::object::capability::memory_mapping::anon_owner::{
        AnonymousPageOwner, AnonymousZeroPageOwner,
    };
    // Match native mmap: private faults already acquire their own physical
    // page in the VM. Retaining a second mutable source page also makes fork
    // clone that whole source owner once per fragmented VMA.
    let owner: alloc::sync::Arc<dyn crate::object::capability::memory_mapping::MemoryMappingOps> =
        if is_shared {
            alloc::sync::Arc::new(AnonymousPageOwner::new())
        } else {
            crate::object::capability::memory_mapping::private_overlay::private_anonymous()
        };

    let vmarea = MemoryArea::new(final_vaddr, final_vaddr + aligned_length - 1);
    let vm_map = VirtualMemoryMap {
        pmarea: crate::vm::vmem::PhysicalMemoryArea { start: 0, end: 0 },
        vmarea,
        vm_start: final_vaddr,
        mapping_origin: crate::vm::vmem::MappingOrigin::new_anonymous(),
        maximum_permissions: usize::MAX,
        permissions,
        is_shared,
        memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
        owner: Some(owner),
    };

    let (mapped_vaddr, removed_mappings) = if is_map_fixed_noreplace {
        match task.vm_manager.add_memory_map(vm_map) {
            Ok(()) => (final_vaddr, Vec::new()),
            Err(_) => return to_result(errno::EEXIST),
        }
    } else if is_map_fixed {
        match task.vm_manager.add_memory_map_fixed(vm_map) {
            Ok(removed) => (final_vaddr, removed),
            Err(_) => return to_result(errno::ENOMEM),
        }
    } else {
        match task.vm_manager.add_memory_map(vm_map.clone()) {
            Ok(()) => (final_vaddr, Vec::new()),
            Err(_) => {
                // First-fit search and insertion can race another thread.
                // Retry the selection and insertion atomically.
                match task
                    .vm_manager
                    .add_memory_map_at_offset(vm_map, alignment, 0)
                {
                    Ok(addr) => (addr, Vec::new()),
                    Err(_) => return to_result(errno::ENOMEM),
                }
            }
        }
    };

    for removed_map in &removed_mappings {
        if removed_map.is_shared {
            if let Some(owner) = &removed_map.owner {
                owner.on_unmapped(removed_map.vmarea.start, removed_map.vmarea.size());
            }
        }
    }
    reclaim_private_removed_mappings(task, &removed_mappings);
    mapped_vaddr
}

pub fn sys_mprotect(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return to_result(errno::EIO),
    };

    let addr = trapframe.get_arg(0);
    let length = trapframe.get_arg(1);
    let prot = trapframe.get_arg(2);

    trapframe.increment_pc_next(&task);

    if length == 0 || !addr.is_multiple_of(PAGE_SIZE) || prot & !0x7 != 0 {
        return to_result(errno::EINVAL);
    }
    let Some(aligned_length) = length
        .checked_add(PAGE_SIZE - 1)
        .map(|rounded| rounded & !(PAGE_SIZE - 1))
    else {
        return to_result(errno::ENOMEM);
    };
    let Some(end) = addr.checked_add(aligned_length - 1) else {
        return to_result(errno::ENOMEM);
    };

    match task
        .vm_manager
        .protect_linux_memory_map_range(MemoryArea::new(addr, end), prot)
    {
        Ok(()) => 0,
        Err(
            "Mapping does not support increasing permissions"
            | "Mapping permission ceiling exceeded"
            | "Unsupported user memory protection",
        ) => to_result(errno::EACCES),
        Err(_) => to_result(errno::ENOMEM),
    }
}

pub fn sys_madvise(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return to_result(errno::EIO),
    };

    let addr = trapframe.get_arg(0);
    let length = trapframe.get_arg(1);
    let advice = trapframe.get_arg(2);

    trapframe.increment_pc_next(&task);
    madvise_for_task(&task, addr, length, advice)
}

fn madvise_for_task(task: &crate::task::Task, addr: usize, length: usize, advice: usize) -> usize {
    if length == 0 {
        return 0;
    }
    if !addr.is_multiple_of(PAGE_SIZE) {
        return to_result(errno::EINVAL);
    }
    let Some(end) = length
        .checked_add(PAGE_SIZE - 1)
        .map(|rounded| rounded & !(PAGE_SIZE - 1))
        .and_then(|rounded| addr.checked_add(rounded))
    else {
        return to_result(errno::EINVAL);
    };
    for page in (addr..end).step_by(PAGE_SIZE) {
        if task.vm_manager.search_memory_map(page).is_none() {
            return to_result(errno::ENOMEM);
        }
    }

    // PartitionAlloc decommits anonymous pages with MADV_DONTNEED. Returning
    // success without clearing them leaves stale freelist pointers behind.
    // Zero writable private pages in place; untouched pages fault in as zero.
    const MADV_DONTNEED: usize = 4;
    const MADV_FREE: usize = 8;
    if advice == MADV_DONTNEED || advice == MADV_FREE {
        let mapping = task.vm_manager.mapping_transaction();
        for page in (addr..end).step_by(PAGE_SIZE) {
            let Some(map) = task.vm_manager.search_memory_map(page) else {
                return to_result(errno::ENOMEM);
            };
            if map.is_shared || map.permissions & 0x2 == 0 {
                continue;
            }
            if let Some(owner) = &map.owner {
                let name = owner.mmap_owner_name();
                if !matches!(name.as_str(), "anonymous" | "fork-cow") {
                    continue;
                }
                // Untouched anonymous pages already read as zero. glibc
                // discards the unused portion of exiting threads' stacks.
                let page_idx = (page - map.vm_start) / PAGE_SIZE;
                if name == "anonymous"
                    && map.pmarea.start == 0
                    && owner.is_page_resident(page_idx) == Some(false)
                {
                    continue;
                }
            }
            let Some(kva) = mapping.write_alias(page) else {
                return to_result(errno::EFAULT);
            };
            unsafe { core::ptr::write_bytes(kva as *mut u8, 0, PAGE_SIZE) };
        }
        return 0;
    }
    0
}

fn user_range_is_mapped(task: &crate::task::Task, addr: usize, length: usize) -> bool {
    if length == 0 {
        return true;
    }

    let Some(end) = addr.checked_add(length - 1) else {
        return false;
    };
    if end >= crate::environment::USER_LOWER_CANONICAL_END {
        return false;
    }

    let mut page = addr & !(PAGE_SIZE - 1);
    let last_page = end & !(PAGE_SIZE - 1);
    loop {
        // A reserved VMA is mapped even when its PTE has not faulted in, or
        // when PROT_NONE prevents access. Range queries must not require RAM
        // backing or inspect the page immediately after the requested range.
        if task.vm_manager.search_memory_map(page).is_none() {
            return false;
        }
        if page == last_page {
            break;
        }
        let Some(next) = page.checked_add(PAGE_SIZE) else {
            return false;
        };
        page = next;
    }

    true
}

/// Linux `msync` implementation.
///
/// Scarlet does not currently expose dirty-page writeback controls for Linux
/// mappings, so this validates the requested mapped range and treats the sync
/// request as already complete.
pub fn sys_msync(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let addr = trapframe.get_arg(0);
    let length = trapframe.get_arg(1);
    let _flags = trapframe.get_arg(2);

    trapframe.increment_pc_next(&task);

    if length != 0 && !user_range_is_mapped(&task, addr, length) {
        return to_result(errno::ENOMEM);
    }

    0
}

/// Linux `mlock` implementation.
///
/// TODO: Track pinned user pages if Scarlet adds swapping or pageable memory.
/// For now, locking is a no-op after range validation because user mappings are
/// not swapped out.
pub fn sys_mlock(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let addr = trapframe.get_arg(0);
    let length = trapframe.get_arg(1);

    trapframe.increment_pc_next(&task);

    if length != 0 && !user_range_is_mapped(&task, addr, length) {
        return to_result(errno::ENOMEM);
    }

    0
}

/// Linux `munlock` implementation.
///
/// This mirrors `mlock`: there is no page pin state to release yet, but the
/// syscall succeeds for mapped ranges.
pub fn sys_munlock(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let addr = trapframe.get_arg(0);
    let length = trapframe.get_arg(1);

    trapframe.increment_pc_next(&task);

    if length != 0 && !user_range_is_mapped(&task, addr, length) {
        return to_result(errno::ENOMEM);
    }

    0
}

/// Linux `mlockall` implementation.
///
/// TODO: Implement process-wide page pin accounting if Scarlet gains pageable
/// anonymous memory. Current mappings are effectively resident, so this is a
/// compatibility no-op.
pub fn sys_mlockall(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let _flags = trapframe.get_arg(0);

    trapframe.increment_pc_next(&task);

    0
}

/// Linux `munlockall` implementation.
pub fn sys_munlockall(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    trapframe.increment_pc_next(&task);

    0
}

/// Linux `mincore` implementation.
///
/// Reports mapped pages as resident. Scarlet does not track eviction state for
/// Linux mappings, so residency is equivalent to being mapped.
pub fn sys_mincore(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let addr = trapframe.get_arg(0);
    let length = trapframe.get_arg(1);
    let vec_ptr = trapframe.get_arg(2);

    trapframe.increment_pc_next(&task);

    if addr % PAGE_SIZE != 0 {
        return to_result(errno::EINVAL);
    }
    if length == 0 {
        return 0;
    }
    if !user_range_is_mapped(&task, addr, length) {
        return to_result(errno::ENOMEM);
    }

    let pages = (length + PAGE_SIZE - 1) / PAGE_SIZE;
    let resident = alloc::vec![1u8; pages];
    match crate::library::std::usercopy::copy_to_user(&task, vec_ptr, &resident) {
        Ok(()) => 0,
        Err(_) => to_result(errno::EFAULT),
    }
}

/// Linux `mlock2` implementation.
///
/// `MLOCK_ONFAULT` has no observable difference without page eviction support,
/// so this shares the same compatibility behavior as `mlock`.
pub fn sys_mlock2(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let _flags = trapframe.get_arg(2);
    sys_mlock(abi, trapframe)
}

pub fn sys_munmap(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let vaddr = trapframe.get_arg(0);
    let length = trapframe.get_arg(1);

    trapframe.increment_pc_next(&task);

    // Input validation
    if length == 0 || !vaddr.is_multiple_of(PAGE_SIZE) {
        return usize::MAX; // -EINVAL
    }

    if vaddr == 0 {
        return usize::MAX; // -EINVAL
    }

    // Remove the mapping range, splitting existing mappings if necessary
    let Some(length) = length.checked_next_multiple_of(PAGE_SIZE) else {
        return to_result(errno::EINVAL);
    };
    let removed_maps = task.vm_manager.remove_memory_map_range(vaddr, length);

    // Notify the object owners and clean up page allocations
    for removed_map in &removed_maps {
        if let Some(owner) = &removed_map.owner {
            owner.on_unmapped(removed_map.vmarea.start, removed_map.vmarea.size());
        }
    }
    reclaim_private_removed_mappings(&task, &removed_maps);

    0
}

/// Linux in-place shrink and fixed same-size private mapping relocation.
/// never report success while leaving the original range unchanged.
pub fn sys_mremap(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };
    let address = trapframe.get_arg(0);
    let old_size = trapframe.get_arg(1);
    let new_size = trapframe.get_arg(2);
    let flags = trapframe.get_arg(3);
    let destination = trapframe.get_arg(4);
    trapframe.increment_pc_next(&task);

    const MREMAP_MAYMOVE: usize = 1;
    const MREMAP_FIXED: usize = 2;
    const MREMAP_DONTUNMAP: usize = 4;
    if !address.is_multiple_of(PAGE_SIZE)
        || old_size == 0
        || new_size == 0
        || flags & !(MREMAP_MAYMOVE | MREMAP_FIXED | MREMAP_DONTUNMAP) != 0
        || (flags & (MREMAP_FIXED | MREMAP_DONTUNMAP) != 0 && flags & MREMAP_MAYMOVE == 0)
    {
        return to_result(errno::EINVAL);
    }
    let Some(old_len) = old_size
        .checked_add(PAGE_SIZE - 1)
        .map(|n| n & !(PAGE_SIZE - 1))
    else {
        return to_result(errno::EINVAL);
    };
    let Some(new_len) = new_size
        .checked_add(PAGE_SIZE - 1)
        .map(|n| n & !(PAGE_SIZE - 1))
    else {
        return to_result(errno::EINVAL);
    };
    if address
        .checked_add(old_len - 1)
        .is_none_or(|end| end > crate::environment::USER_LOWER_CANONICAL_END)
    {
        return to_result(errno::EINVAL);
    }
    if flags == (MREMAP_MAYMOVE | MREMAP_FIXED) && new_len == old_len {
        if destination == 0
            || !destination.is_multiple_of(PAGE_SIZE)
            || destination
                .checked_add(new_len - 1)
                .is_none_or(|end| end > crate::environment::USER_LOWER_CANONICAL_END)
            || (address <= destination + new_len - 1 && destination <= address + old_len - 1)
        {
            return to_result(errno::EINVAL);
        }
        let replaced =
            match task
                .vm_manager
                .relocate_private_memory_map_range(address, destination, old_len)
            {
                Ok(replaced) => replaced,
                Err(error) => {
                    use crate::vm::manager::RelocationError;
                    return to_result(match error {
                        RelocationError::InvalidRange => errno::EINVAL,
                        RelocationError::UnmappedSource => errno::EFAULT,
                        RelocationError::UnsupportedMapping => errno::EOPNOTSUPP,
                        RelocationError::MissingPageTable | RelocationError::NoSpace => {
                            errno::ENOMEM
                        }
                    });
                }
            };
        // Only the overwritten destination is unmapped. The source ownership
        // moved intact; releasing it here would free the new mapping's pages.
        reclaim_private_removed_mappings(&task, &replaced);
        return destination;
    }
    if flags & (MREMAP_FIXED | MREMAP_DONTUNMAP) != 0 {
        return to_result(errno::EOPNOTSUPP);
    }
    if new_len > old_len {
        return task
            .vm_manager
            .grow_private_anonymous_range(address, old_len, new_len, flags & MREMAP_MAYMOVE != 0)
            .unwrap_or_else(|error| {
                use crate::vm::manager::RelocationError;
                to_result(match error {
                    RelocationError::InvalidRange => errno::EINVAL,
                    RelocationError::UnmappedSource => errno::EFAULT,
                    RelocationError::UnsupportedMapping => errno::EOPNOTSUPP,
                    RelocationError::MissingPageTable | RelocationError::NoSpace => errno::ENOMEM,
                })
            });
    }
    if new_len == old_len {
        // Linux keeps the existing mapping when the requested size matches;
        // MREMAP_MAYMOVE is only permission to relocate, not a requirement.
        return if task.vm_manager.search_memory_map(address).is_some() {
            address
        } else {
            to_result(errno::EFAULT)
        };
    }
    let removed = match task
        .vm_manager
        .shrink_memory_map_range(address, old_len, new_len)
    {
        Ok(removed) => removed,
        Err(_) => return to_result(errno::EFAULT),
    };
    for map in &removed {
        if let Some(owner) = &map.owner {
            owner.on_unmapped(map.vmarea.start, map.vmarea.size());
        }
    }
    reclaim_private_removed_mappings(&task, &removed);
    address
}

/// Handle mmap for a KVM vCPU fd — maps the shared kvm_run page.
#[cfg(feature = "hypervisor")]
fn handle_kvm_vcpu_mmap(
    task: &crate::task::Task,
    vcpu: &dyn crate::hypervisor::VcpuObject,
    addr: usize,
    aligned_length: usize,
    prot: usize,
    flags: usize,
) -> usize {
    // crate::println!(
    //     "[KVM-VCPU-MMAP] addr={:#x} len={:#x} prot={:#x} flags={:#x}",
    //     addr,
    //     aligned_length,
    //     prot,
    //     flags
    // );
    const PROT_READ: usize = 0x1;
    const PROT_WRITE: usize = 0x2;
    const MAP_SHARED: usize = 0x01;
    const MAP_FIXED: usize = 0x10;

    let paddr = match crate::abi::linux::device::kvm::get_vcpu_run_paddr(vcpu) {
        Some(p) => p,
        None => return to_result(errno::ENODEV),
    };

    // The kvm_run backing is exactly one page. Clamp the mapping length to
    // PAGE_SIZE regardless of what the caller requested to avoid mapping
    // beyond the allocated page.
    let map_length = PAGE_SIZE;

    let is_fixed = (flags & MAP_FIXED) != 0;
    let is_shared = (flags & MAP_SHARED) != 0;

    let final_vaddr = if addr == 0 {
        match task.vm_manager.find_unmapped_area(map_length, PAGE_SIZE) {
            Some(vaddr) => vaddr,
            None => return to_result(errno::ENOMEM),
        }
    } else if is_fixed {
        addr
    } else {
        addr
    };

    let mut prot_mask = 0;
    if (prot & PROT_READ) != 0 {
        prot_mask |= 0x1;
    }
    if (prot & PROT_WRITE) != 0 {
        prot_mask |= 0x2;
    }
    if prot != 0 {
        prot_mask |= 0x08;
    }

    let pmarea = crate::vm::vmem::PhysicalMemoryArea::new(paddr, paddr + map_length as u64 - 1);
    let vmarea = MemoryArea::new(final_vaddr, final_vaddr + map_length - 1);
    let vm_map = VirtualMemoryMap::new(pmarea, vmarea, prot_mask, is_shared, None);

    let map_result = if is_fixed {
        task.vm_manager
            .add_memory_map_fixed(vm_map)
            .map(|removed| Some(removed))
    } else {
        task.vm_manager.add_memory_map(vm_map).map(|_| None)
    };

    match map_result {
        Ok(_removed_mappings_opt) => final_vaddr,
        Err(_) => to_result(errno::ENOMEM),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::std::usercopy::{copy_from_user, copy_to_user};
    use crate::task::{Task, TaskType};

    #[test_case]
    fn memfd_offsets_survive_fork_split_and_child_address_reuse() {
        use crate::object::{KernelObject, capability::FileObject};
        let task = crate::task::new_user_task("memfd-offsets".into(), 0);
        task.vm_manager
            .set_asid(crate::arch::vm::alloc_virtual_address_space());
        let file = alloc::sync::Arc::new(super::super::memfd::MemfdFile::new(true).unwrap());
        for page in 0..4 {
            file.write_at(
                (page * PAGE_SIZE) as u64,
                &alloc::vec![page as u8 + 1; PAGE_SIZE],
            )
            .unwrap();
        }
        let handle = task
            .handle_table
            .insert(KernelObject::File(file.clone()))
            .unwrap();
        let mut abi = LinuxAbi::default();
        let fd = abi.allocate_fd(handle).unwrap();
        let base = 0x4000_0000;
        let mut frame = Trapframe::new();
        frame.set_arg(0, base);
        frame.set_arg(1, 2 * PAGE_SIZE);
        frame.set_arg(2, 3);
        frame.set_arg(3, 0x11);
        frame.set_arg(4, fd);
        frame.set_arg(5, PAGE_SIZE);
        assert_eq!(mmap_for_task(&mut abi, &frame, &task), base);
        let child = task.clone_task(crate::task::CloneFlags::default()).unwrap();
        let mut byte = [0];
        for process in [&task, &child] {
            copy_from_user(process, base, &mut byte).unwrap();
            assert_eq!(byte, [2]);
            copy_from_user(process, base + PAGE_SIZE, &mut byte).unwrap();
            assert_eq!(byte, [3]);
        }
        // Map another offset at the same address in the child; its owner
        // must not change the parent's fault resolution.
        let child_handle = child
            .handle_table
            .insert(KernelObject::File(file.clone()))
            .unwrap();
        let mut child_abi = LinuxAbi::default();
        frame.set_arg(4, child_abi.allocate_fd(child_handle).unwrap());
        frame.set_arg(5, 2 * PAGE_SIZE);
        assert_eq!(mmap_for_task(&mut child_abi, &frame, &child), base);
        copy_from_user(&child, base, &mut byte).unwrap();
        assert_eq!(byte, [3]);
        copy_from_user(&task, base, &mut byte).unwrap();
        assert_eq!(byte, [2]);
        let removed = child.vm_manager.remove_memory_map_range(base, PAGE_SIZE);
        for map in &removed {
            map.owner
                .as_ref()
                .unwrap()
                .on_unmapped(map.vmarea.start, map.vmarea.size());
        }
        let grandchild = child
            .clone_task(crate::task::CloneFlags::default())
            .unwrap();
        copy_to_user(&grandchild, base + PAGE_SIZE, &[0x55]).unwrap();
        file.read_at((3 * PAGE_SIZE) as u64, &mut byte).unwrap();
        assert_eq!(byte, [0x55]);
    }

    #[test_case]
    fn memfd_future_write_seal_preserves_old_maps_and_blocks_new_shared_writers() {
        use crate::object::{KernelObject, capability::FileObject};
        let task = crate::task::new_user_task("memfd-future-write".into(), 0);
        task.vm_manager
            .set_asid(crate::arch::vm::alloc_virtual_address_space());
        let file = alloc::sync::Arc::new(super::super::memfd::MemfdFile::new(true).unwrap());
        file.truncate((3 * PAGE_SIZE) as u64).unwrap();
        let handle = task
            .handle_table
            .insert(KernelObject::File(file.clone()))
            .unwrap();
        let mut abi = LinuxAbi::default();
        let fd = abi.allocate_fd(handle).unwrap();
        let base = 0x4000_0000;
        let mut frame = Trapframe::new();
        frame.set_arg(0, base);
        frame.set_arg(1, 3 * PAGE_SIZE);
        frame.set_arg(2, 3);
        frame.set_arg(3, 0x11); // shared, fixed
        frame.set_arg(4, fd);
        assert_eq!(mmap_for_task(&mut abi, &frame, &task), base);
        copy_to_user(&task, base, &[0x5a]).unwrap();
        file.add_seals(0x10).unwrap();
        assert!(file.write_at(0, &[0xff]).is_err());
        // The original mapping and its fork inherit their captured ceiling.
        let child = task.clone_task(crate::task::CloneFlags::default()).unwrap();
        let middle = MemoryArea::new(base + PAGE_SIZE, base + 2 * PAGE_SIZE - 1);
        for process in [&task, &child] {
            process
                .vm_manager
                .protect_linux_memory_map_range(middle, 1)
                .unwrap();
            process
                .vm_manager
                .protect_linux_memory_map_range(middle, 3)
                .unwrap();
            copy_to_user(process, base + PAGE_SIZE, &[0xa5]).unwrap();
        }
        let reader = base + 4 * PAGE_SIZE;
        frame.set_arg(0, reader);
        assert_eq!(
            mmap_for_task(&mut abi, &frame, &task),
            to_result(errno::EACCES)
        );
        assert!(task.vm_manager.search_memory_map(reader).is_none());
        frame.set_arg(2, 5); // executable read-only JIT alias
        assert_eq!(mmap_for_task(&mut abi, &frame, &task), reader);
        assert_eq!(
            task.vm_manager
                .search_memory_map(reader)
                .unwrap()
                .permissions
                & 7,
            5
        );
        assert!(
            task.vm_manager
                .protect_linux_memory_map_range(MemoryArea::new(reader, reader + PAGE_SIZE - 1), 3)
                .is_err()
        );
        let mut byte = [0];
        copy_from_user(&task, reader + PAGE_SIZE, &mut byte).unwrap();
        assert_eq!(byte, [0xa5]);
        // Private COW writes remain allowed, without changing shared bytes.
        let private = base + 8 * PAGE_SIZE;
        frame.set_arg(0, private);
        frame.set_arg(2, 3);
        frame.set_arg(3, 0x12);
        assert_eq!(mmap_for_task(&mut abi, &frame, &task), private);
        copy_to_user(&task, private, &[0xcc]).unwrap();
        copy_from_user(&task, reader, &mut byte).unwrap();
        assert_eq!(byte, [0x5a]);
        task.handle_table.remove(handle);
        let grandchild = task.clone_task(crate::task::CloneFlags::default()).unwrap();
        assert!(
            grandchild
                .vm_manager
                .protect_linux_memory_map_range(MemoryArea::new(reader, reader + PAGE_SIZE - 1), 3)
                .is_err()
        );
        copy_to_user(&grandchild, base, &[0x77]).unwrap();
        copy_from_user(&task, reader, &mut byte).unwrap();
        assert_eq!(byte, [0x77]);
    }

    #[test_case]
    fn noexec_file_mapping_ceiling_survives_fault_close_fork_and_split() {
        use crate::fs::{FileType, drivers::tmpfs::TmpFS};
        let task = crate::task::new_user_task("mmap-noexec".into(), 0);
        task.vm_manager
            .set_asid(crate::arch::vm::alloc_virtual_address_space());
        let fs = alloc::sync::Arc::new(crate::fs::VfsManager::new());
        task.set_vfs(fs.clone());
        fs.create_dir("/noexec").unwrap();
        fs.mount(TmpFS::new(0), "/noexec", 8).unwrap();
        fs.create_file("/noexec/image", FileType::RegularFile)
            .unwrap();
        let object = fs.open("/noexec/image", 2).unwrap();
        object
            .as_stream()
            .unwrap()
            .write(&alloc::vec![0x5a; 3 * PAGE_SIZE])
            .unwrap();
        let handle = task.handle_table.insert(object).unwrap();
        let mut abi = LinuxAbi::default();
        let fd = abi.allocate_fd(handle).unwrap();
        let base = 0x40000000;
        let mut frame = Trapframe::new();
        frame.set_arg(0, base);
        frame.set_arg(1, 3 * PAGE_SIZE);
        frame.set_arg(2, 5);
        frame.set_arg(3, 0x12);
        frame.set_arg(4, fd);
        assert_eq!(
            mmap_for_task(&mut abi, &frame, &task),
            to_result(errno::EPERM)
        );
        assert_eq!(task.vm_manager.memmap_len(), 0);
        frame.set_arg(2, 3);
        assert_eq!(mmap_for_task(&mut abi, &frame, &task), base);
        copy_to_user(&task, base, &[0xa5]).unwrap(); // private COW
        task.handle_table.remove(handle);
        let child = task.clone_task(crate::task::CloneFlags::default()).unwrap();
        let middle = MemoryArea::new(base + PAGE_SIZE, base + 2 * PAGE_SIZE - 1);
        for process in [&task, &child] {
            process
                .vm_manager
                .protect_linux_memory_map_range(middle, 1)
                .unwrap();
            assert!(
                process
                    .vm_manager
                    .protect_linux_memory_map_range(middle, 5)
                    .is_err()
            );
            for page in 0..3 {
                assert_eq!(
                    process
                        .vm_manager
                        .search_memory_map(base + page * PAGE_SIZE)
                        .unwrap()
                        .maximum_permissions
                        & 4,
                    0
                );
            }
            let mut byte = [0];
            copy_from_user(process, base, &mut byte).unwrap();
            assert_eq!(byte, [0xa5]);
        }
        let adjacent = base + 3 * PAGE_SIZE;
        assert_eq!(
            handle_anonymous_mapping(&task, adjacent, PAGE_SIZE, 3, 0x32),
            adjacent
        );
        let mixed = MemoryArea::new(base + 2 * PAGE_SIZE, adjacent + PAGE_SIZE - 1);
        assert!(
            task.vm_manager
                .protect_linux_memory_map_range(mixed, 5)
                .is_err()
        );
        assert_eq!(
            task.vm_manager
                .search_memory_map(adjacent)
                .unwrap()
                .permissions
                & 7,
            3
        );
        assert!(
            task.vm_manager
                .protect_linux_memory_map_range(
                    MemoryArea::new(adjacent, adjacent + PAGE_SIZE - 1),
                    5
                )
                .is_ok()
        );
    }

    #[test_case]
    fn shared_file_fork_preserves_nonzero_backing_offset_and_split_origin() {
        let task = crate::task::new_user_task("shared-file-offset-fork".into(), 0);
        task.vm_manager
            .set_asid(crate::arch::vm::alloc_virtual_address_space());
        let vfs = alloc::sync::Arc::new(crate::fs::VfsManager::new());
        task.set_vfs(vfs.clone());
        vfs.create_file("/shared-image", crate::fs::FileType::RegularFile)
            .unwrap();
        let object = vfs.open("/shared-image", 2).unwrap();
        let mut contents = alloc::vec![0u8; 4 * PAGE_SIZE];
        for (index, page) in contents.chunks_exact_mut(PAGE_SIZE).enumerate() {
            page.fill(0x11 * (index as u8 + 1));
        }
        object.as_stream().unwrap().write(&contents).unwrap();
        let handle = task.handle_table.insert(object).unwrap();
        let mut abi = LinuxAbi::default();
        let fd = abi.allocate_fd(handle).unwrap();
        let base = 0x4000_0000;
        let mut frame = Trapframe::new();
        frame.set_arg(0, base);
        frame.set_arg(1, 3 * PAGE_SIZE);
        frame.set_arg(2, 3);
        frame.set_arg(3, 0x11); // MAP_SHARED | MAP_FIXED
        frame.set_arg(4, fd);
        frame.set_arg(5, PAGE_SIZE);
        assert_eq!(mmap_for_task(&mut abi, &frame, &task), base);
        let mut bytes = [0; 16];
        copy_from_user(&task, base, &mut bytes).unwrap();
        assert_eq!(bytes, [0x22; 16]);
        let child = task.clone_task(crate::task::CloneFlags::default()).unwrap();
        for process in [&task, &child] {
            // The second page has not been faulted in before fork.
            copy_from_user(process, base + PAGE_SIZE, &mut bytes).unwrap();
            assert_eq!(bytes, [0x33; 16]);
        }
        copy_to_user(&child, base + PAGE_SIZE, &[0xa5; 16]).unwrap();
        copy_from_user(&task, base + PAGE_SIZE, &mut bytes).unwrap();
        assert_eq!(bytes, [0xa5; 16]);
        // Remove the leading fragment, then inherit the original file binding
        // into another child while its VMA starts after the mapping origin.
        let removed = child.vm_manager.remove_memory_map_range(base, PAGE_SIZE);
        reclaim_private_removed_mappings(&child, &removed);
        let grandchild = child
            .clone_task(crate::task::CloneFlags::default())
            .unwrap();
        drop(child);
        task.handle_table.remove(handle);
        for process in [&task, &grandchild] {
            copy_from_user(process, base + 2 * PAGE_SIZE, &mut bytes).unwrap();
            assert_eq!(bytes, [0x44; 16]);
        }
    }

    #[test_case]
    fn mmap_unaligned_offset_preserves_fixed_mapping_and_aligned_offset_reads_file_page() {
        let task = Task::new("mmap-file-offset".into(), 0, TaskType::User);
        task.vm_manager
            .set_asid(crate::arch::vm::alloc_virtual_address_space());
        let vfs = alloc::sync::Arc::new(crate::fs::VfsManager::new());
        *task.vfs.write() = Some(vfs.clone());
        vfs.create_file("/image", crate::fs::FileType::RegularFile)
            .unwrap();
        let file = vfs.open("/image", 2).unwrap(); // O_RDWR
        let mut contents = alloc::vec![0x11; 2 * PAGE_SIZE];
        contents[PAGE_SIZE..].fill(0x22);
        assert_eq!(
            file.as_stream().unwrap().write(&contents).unwrap(),
            contents.len()
        );
        let handle = task.handle_table.insert(file).unwrap();
        let mut abi = LinuxAbi::default();
        let fd = abi.allocate_fd(handle).unwrap();

        let base = 0x4000_0000;
        assert_eq!(
            handle_anonymous_mapping(&task, base, PAGE_SIZE, 3, 0x32),
            base
        );
        copy_to_user(&task, base, &[0xa5; 32]).unwrap();
        let mut frame = Trapframe::new();
        frame.set_arg(0, base);
        frame.set_arg(1, PAGE_SIZE);
        frame.set_arg(2, 3);
        frame.set_arg(4, fd);
        // File-backed and anonymous mappings both validate byte alignment.
        // In particular a rejected MAP_FIXED must not discard existing data.
        for flags in [0x12, 0x32] {
            frame.set_arg(3, flags);
            for offset in [1, 0x400, 0x21800, PAGE_SIZE - 1] {
                frame.set_arg(5, offset);
                assert_eq!(
                    mmap_for_task(&mut abi, &frame, &task),
                    to_result(errno::EINVAL)
                );
                let mut bytes = [0; 32];
                copy_from_user(&task, base, &mut bytes).unwrap();
                assert_eq!(bytes, [0xa5; 32]);
            }
        }
        // A valid nonzero offset must map the requested file page, not page 0.
        frame.set_arg(3, 0x12);
        frame.set_arg(5, PAGE_SIZE);
        assert_eq!(mmap_for_task(&mut abi, &frame, &task), base);
        let mut bytes = [0; 32];
        copy_from_user(&task, base, &mut bytes).unwrap();
        assert_eq!(bytes, [0x22; 32]);
    }

    #[test_case]
    fn mmap_rejects_out_of_range_fixed_reservations_before_insertion() {
        let task = Task::new("mmap-user-limit".into(), 0, TaskType::User);
        let limit = crate::environment::USER_LOWER_CANONICAL_END;
        for flags in [0x32, 0x100022] {
            for (address, length) in [
                (1usize << (usize::BITS - 1), PAGE_SIZE),
                (limit, PAGE_SIZE),
                (limit - PAGE_SIZE, 2 * PAGE_SIZE),
                (usize::MAX & !(PAGE_SIZE - 1), 2 * PAGE_SIZE),
            ] {
                assert_eq!(
                    handle_anonymous_mapping(&task, address, length, 0, flags),
                    to_result(errno::ENOMEM)
                );
                assert!(task.vm_manager.search_memory_map(address).is_none());
            }
        }
        assert_eq!(checked_mmap_address(limit, PAGE_SIZE, 0x22), Ok(0));
        assert_eq!(checked_mmap_address(0x12345, PAGE_SIZE, 0x22), Ok(0x12000));
        assert_eq!(
            checked_mmap_address(0x12345, PAGE_SIZE, 0x100022),
            Err(errno::EINVAL)
        );
        assert_eq!(
            handle_anonymous_mapping(&task, limit - PAGE_SIZE, PAGE_SIZE, 0, 0x100022),
            limit - PAGE_SIZE
        );
    }

    #[cfg(target_pointer_width = "64")]
    #[test_case]
    fn linux_large_mapping_leaves_wine_pe_base_available() {
        let task = Task::new("mmap-wine-layout".into(), 0, TaskType::User);
        task.vm_manager
            .set_asid(crate::arch::vm::alloc_virtual_address_space());
        task.vm_manager.set_mmap_base(LINUX_MMAP_BASE);
        let size = 0x8_0020_0000;
        assert_eq!(
            handle_anonymous_mapping(&task, 0, size, 3, 0x22),
            LINUX_MMAP_BASE
        );
        let pe_base = 0x1_4000_0000;
        assert_eq!(
            handle_anonymous_mapping(&task, pe_base, 0x89000, 7, 0x100022),
            pe_base
        );
        // NOREPLACE must continue to reject real overlaps, preserving data.
        copy_to_user(&task, pe_base, &[0xa5]).unwrap();
        assert_eq!(
            handle_anonymous_mapping(&task, pe_base, 0x89000, 7, 0x100022),
            to_result(errno::EEXIST)
        );
        let mut byte = [0];
        copy_from_user(&task, pe_base, &mut byte).unwrap();
        assert_eq!(byte, [0xa5]);
    }

    #[test_case]
    fn linux_private_anonymous_pages_stay_in_one_mapping_across_fork() {
        let task = crate::task::new_user_task("linux-sparse-private".into(), 0);
        task.vm_manager
            .set_asid(crate::arch::vm::alloc_virtual_address_space());
        let base = 0x2000_0000;
        assert_eq!(
            handle_anonymous_mapping(&task, base, 16 * PAGE_SIZE, 3, 0x32),
            base
        );
        let source = task
            .vm_manager
            .search_memory_map(base)
            .unwrap()
            .owner
            .unwrap();
        for index in (0..16).step_by(2) {
            copy_to_user(&task, base + index * PAGE_SIZE, &[index as u8 + 1]).unwrap();
            // The mapping's overlay holds the page; its holes stay demand-zero.
            assert_eq!(source.is_page_resident(index), Some(true));
            assert_eq!(source.is_page_resident(index + 1), Some(false));
        }
        // Private pages do not split the mapping.
        let map = task.vm_manager.search_memory_map(base).unwrap();
        assert_eq!(
            (map.vmarea.start, map.vmarea.end),
            (base, base + 16 * PAGE_SIZE - 1)
        );
        let child = task.clone_task(crate::task::CloneFlags::default()).unwrap();
        let mut byte = [0];
        for index in 0..16 {
            copy_from_user(&child, base + index * PAGE_SIZE, &mut byte).unwrap();
            assert_eq!(byte, [if index % 2 == 0 { index as u8 + 1 } else { 0 }]);
        }
        copy_to_user(&child, base, &[0xee]).unwrap();
        copy_from_user(&task, base, &mut byte).unwrap();
        assert_eq!(byte, [1]);
        copy_to_user(&child, base + PAGE_SIZE, &[0xdd]).unwrap();
        copy_from_user(&task, base + PAGE_SIZE, &mut byte).unwrap();
        assert_eq!(byte, [0]);
        // The overlay the fork froze keeps neither side's later writes.
        assert_eq!(source.is_page_resident(1), Some(false));
    }
    #[test_case]
    fn madvise_discards_dirty_pages_without_populating_unused_stack_pages() {
        let task = Task::new("madvise-sparse-stack".into(), 0, TaskType::User);
        task.vm_manager
            .set_asid(crate::arch::vm::alloc_virtual_address_space());
        let base = 0x4000_0000;
        assert_eq!(
            handle_anonymous_mapping(&task, base, 4 * PAGE_SIZE, 3, 0x32),
            base
        );
        let original_owner = task
            .vm_manager
            .search_memory_map(base)
            .unwrap()
            .owner
            .unwrap();
        // One dirty page within the discard range and one live stack page
        // immediately above it. Other pages must remain demand-zero mappings.
        copy_to_user(&task, base + PAGE_SIZE, &[0xa5; 32]).unwrap();
        copy_to_user(&task, base + 3 * PAGE_SIZE, &[0x5a; 32]).unwrap();
        for advice in [4, 8] {
            assert_eq!(madvise_for_task(&task, base, 3 * PAGE_SIZE, advice), 0);
            for index in [0, 2] {
                let map = task
                    .vm_manager
                    .search_memory_map(base + index * PAGE_SIZE)
                    .unwrap();
                assert_eq!(map.pmarea.start, 0);
                assert_eq!(original_owner.is_page_resident(index), Some(false));
            }
            let mut bytes = [0xff; 32];
            copy_from_user(&task, base + PAGE_SIZE, &mut bytes).unwrap();
            assert_eq!(bytes, [0; 32]);
            copy_from_user(&task, base + 3 * PAGE_SIZE, &mut bytes).unwrap();
            assert_eq!(bytes, [0x5a; 32]);
        }
        // First access to an untouched discarded page must still return zero.
        let mut bytes = [0xff; 32];
        copy_from_user(&task, base, &mut bytes).unwrap();
        assert_eq!(bytes, [0; 32]);
    }
}

// TODO: Migrate object-backed MAP_PRIVATE mappings to delayed Copy-On-Write (COW).
// (omitted for brevity)
