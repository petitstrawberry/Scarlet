use alloc::string::String;
use alloc::vec::Vec;

use crate::sync::IrqSpinLock;
use core::mem;

use crate::environment::PAGE_SIZE;
use crate::lsm::RelocateError;
use crate::lsm::elf::{
    self, SHF_ALLOC, SHF_EXECINSTR, SHF_WRITE, SHN_UNDEF, SHT_NOBITS, SHT_PROGBITS, STB_GLOBAL,
    STB_WEAK,
};
use crate::lsm::symbol;
use crate::mem::page::{Page, allocate_raw_pages, free_raw_pages};
use crate::vm::addr::virt_to_phys;
use crate::vm::get_kernel_vm_manager;
use crate::vm::vmem::{MemoryArea, MemoryAttribute, VirtualMemoryMap, VirtualMemoryPermission};

#[derive(Debug)]
pub enum LsmError {
    InvalidElf(&'static str),
    NoMemory,
    Relocation(&'static str),
    UnresolvedSymbol(String),
    NoInitSymbol,
    InitFailed(&'static str),
    BuildInfoMismatch,
    MissingDependency(String),
    ArchMismatch,
    NotFound,
    PermissionDenied,
}

#[derive(Debug)]
pub struct LoadedModule {
    pub id: u64,
    pub name: String,
    pub section_bases: Vec<(usize, usize)>,
    pub mapped_ranges: Vec<(usize, usize)>,
    pub pages_ptrs: Vec<*mut Page>,
    pub dependencies: Vec<String>,
    pub initialized: bool,
}

unsafe impl Send for LoadedModule {}
unsafe impl Sync for LoadedModule {}

use crate::arch::lsm::MODULE_VA_START;

use crate::arch::lsm::MODULE_ELF_MACHINE;

use crate::environment::KERNEL_MODULE_SIZE as MODULE_VA_SIZE;

struct ModuleVaRegion {
    start: usize,
    size: usize,
}

struct ModuleVaAllocator {
    free_list: Vec<ModuleVaRegion>,
    initialized: bool,
}

impl ModuleVaAllocator {
    const fn new() -> Self {
        Self {
            free_list: Vec::new(),
            initialized: false,
        }
    }

    fn init(&mut self) {
        if self.initialized {
            return;
        }
        self.free_list.push(ModuleVaRegion {
            start: 0,
            size: MODULE_VA_SIZE,
        });
        self.initialized = true;
    }

    fn candidate(region: &ModuleVaRegion, size: usize, alignment: usize) -> Option<(usize, usize)> {
        let address = MODULE_VA_START.checked_add(region.start)?;
        let aligned_address = address.checked_add(alignment - 1)? & !(alignment - 1);
        let aligned = aligned_address.checked_sub(MODULE_VA_START)?;
        let end = aligned.checked_add(size)?;
        (end <= region.start.checked_add(region.size)?).then_some((aligned, end))
    }

    fn allocate(&mut self, size: usize, alignment: usize) -> Option<usize> {
        if size == 0 || !alignment.is_power_of_two() {
            return None;
        }
        let mut best_idx = None;
        let mut best_waste = usize::MAX;

        for (i, region) in self.free_list.iter().enumerate() {
            let Some((aligned, _)) = Self::candidate(region, size, alignment) else {
                continue;
            };
            let waste = aligned - region.start;
            if waste < best_waste {
                best_waste = waste;
                best_idx = Some(i);
                if waste == 0 {
                    break;
                }
            }
        }

        let idx = best_idx?;
        let region = &mut self.free_list[idx];
        let (aligned, end) = Self::candidate(region, size, alignment)?;
        let result = MODULE_VA_START.checked_add(aligned)?;
        let region_end = region.start + region.size;

        if aligned > region.start && end < region_end {
            region.size = aligned - region.start;
            self.free_list.insert(
                idx + 1,
                ModuleVaRegion {
                    start: end,
                    size: region_end - end,
                },
            );
        } else if aligned > region.start {
            region.size = aligned - region.start;
        } else if end < region_end {
            region.start = end;
            region.size = region_end - end;
        } else {
            self.free_list.remove(idx);
        }

        Some(result)
    }

    fn deallocate(&mut self, offset: usize, size: usize) {
        assert!(
            self.initialized
                && size != 0
                && offset
                    .checked_add(size)
                    .is_some_and(|end| end <= MODULE_VA_SIZE)
        );
        let start = offset;
        let end = offset + size;

        let mut merged = false;
        for region in self.free_list.iter_mut() {
            if region.start == end {
                region.start = start;
                region.size += size;
                merged = true;
                break;
            }
            if region.start + region.size == start {
                region.size += size;
                merged = true;
                break;
            }
        }

        if !merged {
            self.free_list.push(ModuleVaRegion { start, size });
        }

        self.free_list.sort_by_key(|r| r.start);

        let mut i = 0;
        while i + 1 < self.free_list.len() {
            let current = &self.free_list[i];
            let next = &self.free_list[i + 1];
            if current.start + current.size == next.start {
                self.free_list[i].size += next.size;
                self.free_list.remove(i + 1);
            } else {
                i += 1;
            }
        }
    }
}

static MODULE_VA_ALLOCATOR: IrqSpinLock<ModuleVaAllocator> =
    IrqSpinLock::new(ModuleVaAllocator::new());
static MODULE_REGISTRY: IrqSpinLock<Vec<LoadedModule>> = IrqSpinLock::new(Vec::new());
static NEXT_MODULE_ID: IrqSpinLock<u64> = IrqSpinLock::new(1);

fn allocate_module_va(size: usize, alignment: usize) -> Option<usize> {
    let mut allocator = MODULE_VA_ALLOCATOR.lock();
    allocator.init();
    allocator.allocate(size, alignment)
}

fn deallocate_module_va(vaddr: usize, size: usize) {
    let offset = vaddr - MODULE_VA_START;
    let mut allocator = MODULE_VA_ALLOCATOR.lock();
    allocator.deallocate(offset, size);
}

fn section_alignment(align: u64) -> usize {
    let raw = usize::try_from(align).ok().unwrap_or(PAGE_SIZE);
    if raw.is_power_of_two() && raw > PAGE_SIZE {
        raw
    } else {
        PAGE_SIZE
    }
}

fn section_permissions(flags: u64) -> usize {
    let mut permissions = VirtualMemoryPermission::Read as usize;
    if (flags & SHF_WRITE) != 0 {
        permissions |= VirtualMemoryPermission::Write as usize;
    }
    if (flags & SHF_EXECINSTR) != 0 {
        permissions |= VirtualMemoryPermission::Execute as usize;
    }
    permissions
}

fn loading_permissions(flags: u64) -> usize {
    section_permissions(flags) | VirtualMemoryPermission::Write as usize
}

fn final_permissions(flags: u64) -> usize {
    let mut permissions = section_permissions(flags);
    if (flags & SHF_EXECINSTR) != 0 {
        permissions &= !(VirtualMemoryPermission::Write as usize);
    }
    permissions
}

fn round_up_to_page(size: usize) -> usize {
    (size + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)
}

#[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
fn flush_icache_all(_mapped_ranges: &[(usize, usize)]) {
    unsafe {
        core::arch::asm!("fence.i", options(nostack));
    }
}

#[cfg(target_arch = "aarch64")]
fn flush_icache_all(mapped_ranges: &[(usize, usize)]) {
    for &(start, size) in mapped_ranges {
        crate::arch::aarch64::clean_dcache_to_pou_range(start, size);
    }
    unsafe {
        core::arch::asm!("ic iallu", "dsb ish", "isb", options(nostack));
    }
}

/// Instruction fetch is coherent with stores, and nothing has executed from
/// these new mappings.
#[cfg(target_arch = "x86_64")]
fn flush_icache_all(_mapped_ranges: &[(usize, usize)]) {}

fn section_base_for(section_bases: &[(usize, usize)], section_index: usize) -> Option<usize> {
    section_bases
        .iter()
        .find_map(|(idx, base)| (*idx == section_index).then_some(*base))
}

const KERNEL_BUILD_INFO: &str = concat!(env!("RUSTC_VERSION"), ";", env!("TARGET"));

fn read_module_string(
    object: &elf::RelocObject,
    section_bases: &[(usize, usize)],
    symbol_name: &str,
    max_len: usize,
) -> Option<String> {
    let sym = object.symbols.iter().find(|s| s.name == symbol_name)?;
    let shndx = sym.shndx as usize;
    let base = section_bases.iter().find(|(idx, _)| *idx == shndx)?.1;
    let section_size = object.sections.get(shndx)?.sh_size as usize;
    let offset = sym.value as usize;
    if offset >= section_size {
        return None;
    }
    let available = section_size - offset;
    let capped_len = max_len.min(available);
    let ptr = (base + offset) as *const u8;
    let mut len = 0usize;
    unsafe {
        while len < capped_len && *ptr.add(len) != 0 {
            len += 1;
        }
    }
    let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
    core::str::from_utf8(bytes).ok().map(String::from)
}

fn resolve_module_name(object: &elf::RelocObject, section_bases: &[(usize, usize)]) -> String {
    read_module_string(object, section_bases, "SCARLET_LSM_NAME", 256)
        .unwrap_or_else(|| String::from("lsm-module"))
}

fn resolve_module_dependencies(
    object: &elf::RelocObject,
    section_bases: &[(usize, usize)],
) -> Vec<String> {
    let deps = read_module_string(object, section_bases, "SCARLET_LSM_DEPENDS", 1024)
        .unwrap_or_else(String::new);
    deps.split(',')
        .map(str::trim)
        .filter(|dep| !dep.is_empty())
        .map(String::from)
        .collect()
}

fn rollback_mappings_and_pages(
    mapped_ranges: &[(usize, usize)],
    pages_ptrs: &[*mut Page],
    pages_counts: &[usize],
) {
    let kernel_vm = get_kernel_vm_manager();
    for &(vaddr, _) in mapped_ranges {
        let _ = kernel_vm.remove_memory_map_by_addr(vaddr);
    }
    for (&ptr, &num_pages) in pages_ptrs.iter().zip(pages_counts.iter()) {
        // SAFETY: Loading rollback removed the mappings above; the unpublished
        // module still owns each allocation with its original page count.
        unsafe { free_raw_pages(ptr, num_pages) };
    }
}

pub fn unload_module(module_id: u64) -> Result<(), LsmError> {
    let module = {
        let mut registry = MODULE_REGISTRY.lock();
        let pos = registry
            .iter()
            .position(|module| module.id == module_id)
            .ok_or(LsmError::NotFound)?;
        let module_name = registry[pos].name.clone();
        if registry.iter().any(|module| {
            module.id != module_id && module.dependencies.iter().any(|dep| dep == &module_name)
        }) {
            return Err(LsmError::PermissionDenied);
        }
        symbol::get_symbol_registry()
            .lock()
            .unregister_module_symbols(module_id);
        registry.remove(pos)
    };

    let kernel_vm = get_kernel_vm_manager();
    for &(vaddr, size) in &module.mapped_ranges {
        let _ = kernel_vm.remove_memory_map_by_addr(vaddr);
        deallocate_module_va(vaddr, size);
    }
    for (&ptr, &(_, size)) in module.pages_ptrs.iter().zip(module.mapped_ranges.iter()) {
        // SAFETY: Module unload owns these section allocations after symbol and
        // mapping removal; the stored mapped size is the original page count.
        unsafe { free_raw_pages(ptr, size / PAGE_SIZE) };
    }

    Ok(())
}

pub fn list_modules() -> Vec<(u64, String)> {
    MODULE_REGISTRY
        .lock()
        .iter()
        .map(|module| (module.id, module.name.clone()))
        .collect()
}

pub fn load_module(data: &[u8]) -> Result<u64, LsmError> {
    // This relocation backend consumes ELF64. It must not install 64-bit
    // machine code into a native ELF32 kernel merely because e_machine matches.
    if usize::BITS != 64 {
        return Err(LsmError::ArchMismatch);
    }
    let object = elf::parse_reloc_object(data).map_err(LsmError::InvalidElf)?;

    if object.e_machine != MODULE_ELF_MACHINE {
        return Err(LsmError::ArchMismatch);
    }

    let kernel_vm = get_kernel_vm_manager();

    let mut section_bases: Vec<(usize, usize)> = Vec::new();
    let mut mapped_ranges: Vec<(usize, usize)> = Vec::new();
    let mut pages_ptrs: Vec<*mut Page> = Vec::new();
    let mut pages_counts: Vec<usize> = Vec::new();
    let mut section_flags: Vec<(usize, u64)> = Vec::new();

    for (section_index, section) in object.sections.iter().enumerate() {
        if (section.sh_flags & SHF_ALLOC) == 0 {
            continue;
        }

        let section_size = match usize::try_from(section.sh_size) {
            Ok(size) => size,
            Err(_) => {
                rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
                return Err(LsmError::NoMemory);
            }
        };
        if section_size == 0 {
            continue;
        }

        let mapped_size = round_up_to_page(section_size);
        let alignment = section_alignment(section.sh_addralign);
        let base_vaddr = match allocate_module_va(mapped_size, alignment) {
            Some(vaddr) => vaddr,
            None => {
                rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
                return Err(LsmError::NoMemory);
            }
        };
        let num_pages = mapped_size / PAGE_SIZE;

        let pages_ptr = allocate_raw_pages(num_pages);
        if pages_ptr.is_null() {
            rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
            return Err(LsmError::NoMemory);
        }

        let base_paddr = virt_to_phys(pages_ptr as usize);
        let permissions = loading_permissions(section.sh_flags);

        let memory_map = VirtualMemoryMap {
            pmarea: crate::vm::vmem::PhysicalMemoryArea {
                start: base_paddr,
                end: base_paddr + mapped_size as u64 - 1,
            },
            vmarea: MemoryArea {
                start: base_vaddr,
                end: base_vaddr + mapped_size - 1,
            },
            vm_start: base_vaddr,
            mapping_origin: crate::vm::vmem::MappingOrigin::new(),
            maximum_permissions: usize::MAX,
            permissions,
            is_shared: true,
            memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
            owner: None,
        };

        let overwritten = kernel_vm
            .add_memory_map_fixed(memory_map.clone())
            .map_err(|_| {
                // SAFETY: This unpublished section allocation was not installed
                // successfully and remains owned by the failed load operation.
                unsafe { free_raw_pages(pages_ptr, num_pages) };
                rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
                LsmError::NoMemory
            })?;
        if !overwritten.is_empty() {
            let _ = kernel_vm.remove_memory_map_by_addr(base_vaddr);
            // SAFETY: This failed, unpublished section mapping was removed;
            // pages_ptr and num_pages describe its owned PMM allocation.
            unsafe { free_raw_pages(pages_ptr, num_pages) };
            rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
            return Err(LsmError::NoMemory);
        }

        let mut root_page_table = match kernel_vm.get_root_page_table() {
            Some(pt) => pt,
            None => {
                let _ = kernel_vm.remove_memory_map_by_addr(base_vaddr);
                // SAFETY: The section was never published and its mapping was
                // removed; this load still owns the exact allocation.
                unsafe { free_raw_pages(pages_ptr, num_pages) };
                rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
                return Err(LsmError::NoMemory);
            }
        };
        let map_result = root_page_table.map_memory_area(memory_map, true, true);
        drop(root_page_table);
        if map_result.is_err() {
            let _ = kernel_vm.remove_memory_map_by_addr(base_vaddr);
            // SAFETY: The failed section mapping was removed before releasing
            // its unpublished allocation with the original page count.
            unsafe { free_raw_pages(pages_ptr, num_pages) };
            rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
            return Err(LsmError::NoMemory);
        }

        let section_dst = base_vaddr as *mut u8;
        match section.sh_type {
            SHT_PROGBITS => {
                let section_data = &object.section_data[section.data_index];
                let copy_len = core::cmp::min(section_data.len(), section_size);
                unsafe {
                    core::ptr::copy_nonoverlapping(section_data.as_ptr(), section_dst, copy_len);
                }
            }
            SHT_NOBITS => unsafe {
                core::ptr::write_bytes(section_dst, 0, section_size);
            },
            _ => {}
        }

        section_bases.push((section_index, base_vaddr));
        mapped_ranges.push((base_vaddr, mapped_size));
        pages_ptrs.push(pages_ptr);
        pages_counts.push(num_pages);
        section_flags.push((section_index, section.sh_flags));
    }

    let module_build_info =
        read_module_string(&object, &section_bases, "SCARLET_LSM_BUILD_INFO", 256);
    if let Some(ref info) = module_build_info {
        if info != KERNEL_BUILD_INFO {
            rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
            return Err(LsmError::BuildInfoMismatch);
        }
    }

    let dependencies = resolve_module_dependencies(&object, &section_bases);
    {
        let registry = MODULE_REGISTRY.lock();
        for dep in &dependencies {
            if !registry.iter().any(|module| module.name == *dep) {
                rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
                return Err(LsmError::MissingDependency(dep.clone()));
            }
        }
    }

    let symbol_resolver = |name: &str| symbol::get_symbol_registry().lock().lookup(name);

    crate::arch::lsm::apply_relocations(&object, &section_bases, &symbol_resolver).map_err(
        |e| {
            rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
            match e {
                RelocateError::UnresolvedSymbol(name) => LsmError::UnresolvedSymbol(name),
                RelocateError::Relocation(msg) => LsmError::Relocation(msg),
            }
        },
    )?;

    flush_icache_all(&mapped_ranges);

    {
        let mut root_page_table = kernel_vm.get_root_page_table().ok_or_else(|| {
            rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
            LsmError::NoMemory
        })?;

        for (((section_index, base_vaddr), &(_, mapped_size)), &pages_ptr) in section_bases
            .iter()
            .zip(mapped_ranges.iter())
            .zip(pages_ptrs.iter())
        {
            let flags = section_flags
                .iter()
                .find_map(|(idx, flags)| (*idx == *section_index).then_some(*flags))
                .unwrap_or(0);
            let permissions = final_permissions(flags);
            let num_pages = mapped_size / PAGE_SIZE;
            for page_index in 0..num_pages {
                let page_vaddr = *base_vaddr + page_index * PAGE_SIZE;
                let page_paddr = virt_to_phys(pages_ptr as usize + page_index * PAGE_SIZE);
                root_page_table.map(
                    page_vaddr,
                    page_paddr,
                    permissions,
                    MemoryAttribute::Normal,
                    true,
                    VirtualMemoryPermission::Write.contained_in(permissions),
                );
            }
        }
    }

    let init_symbol = object
        .symbols
        .iter()
        .find(|sym| sym.name == "scarlet_lsm_init")
        .ok_or_else(|| {
            rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
            LsmError::NoInitSymbol
        })?;

    if init_symbol.shndx == SHN_UNDEF {
        rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
        return Err(LsmError::NoInitSymbol);
    }

    let init_section_index = usize::from(init_symbol.shndx);
    let init_base = section_base_for(&section_bases, init_section_index).ok_or_else(|| {
        rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
        LsmError::NoInitSymbol
    })?;
    let init_offset = usize::try_from(init_symbol.value).map_err(|_| {
        rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
        LsmError::NoInitSymbol
    })?;
    let init_addr = init_base.checked_add(init_offset).ok_or_else(|| {
        rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
        LsmError::NoInitSymbol
    })?;

    let init_fn: fn() -> Result<(), &'static str> = unsafe { mem::transmute(init_addr) };
    init_fn().map_err(|e| {
        rollback_mappings_and_pages(&mapped_ranges, &pages_ptrs, &pages_counts);
        LsmError::InitFailed(e)
    })?;

    let module_id = {
        let mut next_module_id = NEXT_MODULE_ID.lock();
        let id = *next_module_id;
        *next_module_id = next_module_id.saturating_add(1);
        id
    };

    let exported_symbols: Vec<(String, usize)> = object
        .symbols
        .iter()
        .filter_map(|sym| {
            if sym.shndx == SHN_UNDEF || (sym.bind != STB_GLOBAL && sym.bind != STB_WEAK) {
                return None;
            }
            let section_index = usize::from(sym.shndx);
            let base = section_base_for(&section_bases, section_index)?;
            let offset = usize::try_from(sym.value).ok()?;
            let addr = base.checked_add(offset)?;
            Some((sym.name.clone(), addr))
        })
        .collect();

    symbol::get_symbol_registry()
        .lock()
        .register_module_symbols(module_id, &exported_symbols);

    MODULE_REGISTRY.lock().push(LoadedModule {
        id: module_id,
        name: resolve_module_name(&object, &section_bases),
        section_bases,
        mapped_ranges,
        pages_ptrs,
        dependencies,
        initialized: true,
    });

    Ok(module_id)
}

#[cfg(test)]
mod va_tests {
    use super::*;

    #[test_case]
    fn module_window_rejects_overflow_and_does_not_reinitialize_when_exhausted() {
        let mut allocator = ModuleVaAllocator::new();
        allocator.init();
        assert_eq!(allocator.allocate(usize::MAX, PAGE_SIZE), None);
        assert_eq!(allocator.allocate(PAGE_SIZE, 0), None);
        assert_eq!(allocator.allocate(0, PAGE_SIZE), None);
        assert_eq!(
            allocator.allocate(MODULE_VA_SIZE, PAGE_SIZE),
            Some(MODULE_VA_START)
        );
        allocator.init();
        assert_eq!(allocator.allocate(PAGE_SIZE, PAGE_SIZE), None);
        allocator.deallocate(0, MODULE_VA_SIZE);
        assert_eq!(
            allocator.allocate(MODULE_VA_SIZE, PAGE_SIZE),
            Some(MODULE_VA_START)
        );
    }
}
