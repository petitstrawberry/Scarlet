//! Flattened Device Tree (FDT) management module.
//!
//! This module provides comprehensive functionality for managing the Flattened Device Tree (FDT),
//! which is a data structure used to describe the hardware components of a system in
//! various architectures including RISC-V, ARM, and PowerPC.
//!
//! # Overview
//!
//! The FDT is passed by the bootloader to the kernel and contains critical information about
//! the hardware configuration of the system. This module parses, relocates, and provides
//! access to that information through a unified interface that integrates with the kernel's
//! BootInfo structure.
//!
//! # Core Components
//!
//! - **`FdtManager`**: A singleton that manages access to the parsed FDT with relocation support
//! - **`init_fdt()`**: Function to initialize the FDT subsystem from bootloader-provided address
//! - **`relocate_fdt()`**: Function to safely relocate FDT to kernel-managed memory
//! - **`create_bootinfo_from_fdt()`**: Function to extract BootInfo from FDT data
//!
//! # Boot Integration
//!
//! The module integrates with the kernel boot process through the BootInfo structure:
//!
//! 1. **Initialization**: Architecture code calls `init_fdt()` with bootloader-provided address
//! 2. **Relocation**: FDT is moved to safe memory using `relocate_fdt()`
//! 3. **BootInfo Creation**: `create_bootinfo_from_fdt()` extracts system information
//! 4. **Kernel Handoff**: BootInfo is passed to `start_kernel()` for unified initialization
//!
//! # Memory Management
//!
//! The module provides advanced memory management for FDT data:
//! - **Safe Relocation**: Copies FDT to kernel-controlled memory to prevent corruption
//! - **Initramfs Handling**: Automatically relocates initramfs to prevent memory conflicts
//! - **Memory Area Calculation**: Computes usable memory areas excluding kernel and FDT regions
//!
//! # Architecture Support
//!
//! This module is architecture-agnostic and supports any platform using FDT:
//! - **RISC-V**: Primary device tree platform
//! - **ARM/AArch32**: Standard hardware description method
//! - **AArch64**: Alternative to UEFI for hardware description
//! - **PowerPC**: Traditional FDT usage
//! - **Other FDT platforms**: Any architecture supporting device trees
//!
//! # Usage
//!
//! ## Basic Initialization
//!
//! ```rust
//! // Initialize FDT from bootloader-provided address
//! init_fdt(fdt_addr);
//!
//! // Relocate to safe memory
//! let dest_ptr = safe_memory_area as *mut u8;
//! let relocated_area = relocate_fdt(dest_ptr);
//!
//! // Create BootInfo with FDT data
//! let bootinfo = create_bootinfo_from_fdt(cpu_id, relocated_area.start);
//! ```
//!
//! ## FDT Data Access
//!
//! ```rust
//! let fdt_manager = FdtManager::get_manager();
//! if let Some(fdt) = fdt_manager.get_fdt() {
//!     // Access FDT nodes and properties
//!     let memory_node = fdt.find_node("/memory");
//!     let chosen_node = fdt.find_node("/chosen");
//! }
//! ```
//!
//! # Hardware Information Extraction
//!
//! The module extracts essential hardware information:
//! - **Memory Layout**: Total system memory from `/memory` nodes
//! - **Initramfs Location**: Initial filesystem from `/chosen` node
//! - **Command Line**: Boot arguments from `/chosen/bootargs`
//! - **Device Tree**: Complete hardware description for device enumeration
//!
//! # Safety and Error Handling
//!
//! The module provides robust error handling:
//! - **Validation**: All FDT operations include proper error checking
//! - **Memory Safety**: Relocation prevents use-after-free and corruption
//! - **Graceful Degradation**: Missing optional components (like initramfs) are handled gracefully
//! - **Panic Conditions**: Clear documentation of when functions may panic
//!
//! # Implementation Details
//!
//! The module uses the `fdt` crate for low-level parsing while providing high-level
//! abstractions for kernel integration. It maintains a static global manager instance
//! to provide access throughout the kernel, with careful synchronization to prevent
//! data races during initialization.

use core::panic;
use core::result::Result;

use fdt::{Fdt, FdtError};

use crate::println;
use crate::vm::vmem::{MemoryArea, PhysicalMemoryArea};
use crate::{BootInfo, DeviceSource};

use crate::sync::Once;
use core::cell::UnsafeCell;

struct SyncUnsafeCell<T>(UnsafeCell<T>);

// SAFETY: FDT is initialized during single-threaded boot before SMP is enabled.
// After initialization, only read-only access is used through get_manager().
unsafe impl<T> Sync for SyncUnsafeCell<T> {}

// SAFETY: FDT is initialized during single-threaded boot before SMP is enabled.
// After initialization, only read-only access is used through get_manager().
static MANAGER: SyncUnsafeCell<FdtManager<'static>> =
    SyncUnsafeCell(UnsafeCell::new(FdtManager::new()));
static MANAGER_INITIALIZED: Once = Once::new();

pub struct FdtManager<'a> {
    fdt: Option<Fdt<'a>>,
    relocated: bool,
    original_addr: Option<usize>,
}

impl<'a> FdtManager<'a> {
    const fn new() -> Self {
        FdtManager {
            fdt: None,
            relocated: false,
            original_addr: None,
        }
    }

    pub fn init(&mut self, ptr: *const u8) -> Result<(), FdtError> {
        match unsafe { Fdt::from_ptr(ptr) } {
            Ok(fdt) => {
                self.fdt = Some(fdt);
                self.original_addr = Some(ptr as usize);
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }

    pub fn get_fdt(&self) -> Option<&Fdt<'a>> {
        self.fdt.as_ref()
    }

    /// Returns a mutable reference to the FdtManager for initialization.
    ///
    /// # Safety
    /// This function is only safe to call during single-threaded boot initialization.
    /// After SMP is enabled, this should not be called.
    pub unsafe fn get_mut_manager() -> &'static mut FdtManager<'static> {
        // SAFETY: We're in single-threaded boot context
        &mut *MANAGER.0.get()
    }

    /// Returns a reference to the FdtManager.
    ///
    /// # Returns
    /// A reference to the static FdtManager instance.
    ///
    /// # Panics
    /// Panics if called before FdtManager is initialized via `init_fdt()`.
    pub fn get_manager() -> &'static FdtManager<'static> {
        // Wait for initialization to complete
        if !MANAGER_INITIALIZED.is_completed() {
            panic!("FdtManager::get_manager() called before init_fdt()");
        }
        // SAFETY: After initialization, only read-only access occurs.
        // The Once guarantees happens-before relationship with init_fdt().
        unsafe { &*MANAGER.0.get() }
    }

    /// Relocates the FDT to a new address.
    ///
    /// # Safety
    /// This function modifies the static FDT address and reinitializes the FdtManager.
    /// Ensure that the new address is valid
    /// and does not cause memory corruption.
    ///
    /// # Parameters
    /// - `ptr`: The pointer to the new FDT address.
    ///
    /// # Panics
    ///
    /// This function will panic if the FDT has already been relocated.
    ///
    unsafe fn relocate_fdt(&mut self, ptr: *mut u8) {
        if self.relocated {
            panic!("FDT already relocated");
        }
        // Copy the FDT to the new address
        let fdt = self.get_fdt().unwrap();
        let size = fdt.total_size();
        let old_ptr = self
            .original_addr
            .expect("Original FDT address not recorded") as *const u8;
        unsafe { core::ptr::copy_nonoverlapping(old_ptr, ptr, size) };

        // Reinitialize the FDT with the new address
        match self.init(ptr) {
            Ok(_) => {
                self.relocated = true;
                println!("FDT relocated to address: {:#x}", ptr as usize);
            }
            Err(e) => {
                panic!("Failed to relocate FDT: {:?}", e);
            }
        }
    }

    /// Get the initramfs memory area from the device tree
    ///
    /// This function searches for the initramfs memory region in the device tree.
    /// It looks for the initrd-start/end or linux,initrd-start/end properties
    /// in the /chosen node.
    ///
    /// # Returns
    /// `Option<MemoryArea>`: If the initramfs region is found, returns `Some(MemoryArea)`,
    /// otherwise returns `None`.
    pub fn get_initramfs(&self) -> Option<PhysicalMemoryArea> {
        let fdt = self.get_fdt()?;

        // Find the /chosen node which contains initramfs information
        let chosen_node = fdt.find_node("/chosen")?;

        // Try to find initramfs start address
        // First check for "linux,initrd-start" property
        let start_addr = if let Some(prop) = chosen_node.property("linux,initrd-start") {
            if prop.value.len() == 8 {
                let val = u64::from_be_bytes([
                    prop.value[0],
                    prop.value[1],
                    prop.value[2],
                    prop.value[3],
                    prop.value[4],
                    prop.value[5],
                    prop.value[6],
                    prop.value[7],
                ]);
                Some(val as u64)
            } else if prop.value.len() == 4 {
                let val = u32::from_be_bytes([
                    prop.value[0],
                    prop.value[1],
                    prop.value[2],
                    prop.value[3],
                ]);
                Some(val as u64)
            } else {
                None
            }
        // Then check for "initrd-start" property
        } else if let Some(prop) = chosen_node.property("initrd-start") {
            if prop.value.len() >= 4 {
                let val = u32::from_be_bytes([
                    prop.value[0],
                    prop.value[1],
                    prop.value[2],
                    prop.value[3],
                ]);
                Some(val as u64)
            } else {
                None
            }
        } else {
            None
        };

        // Try to find initramfs end address
        // First check for "linux,initrd-end" property
        let end_addr = if let Some(prop) = chosen_node.property("linux,initrd-end") {
            if prop.value.len() == 8 {
                let val = u64::from_be_bytes([
                    prop.value[0],
                    prop.value[1],
                    prop.value[2],
                    prop.value[3],
                    prop.value[4],
                    prop.value[5],
                    prop.value[6],
                    prop.value[7],
                ]);
                Some(val as u64)
            } else if prop.value.len() == 4 {
                let val = u32::from_be_bytes([
                    prop.value[0],
                    prop.value[1],
                    prop.value[2],
                    prop.value[3],
                ]);
                Some(val as u64)
            } else {
                None
            }
        // Then check for "initrd-end" property
        } else if let Some(prop) = chosen_node.property("initrd-end") {
            if prop.value.len() >= 4 {
                let val = u32::from_be_bytes([
                    prop.value[0],
                    prop.value[1],
                    prop.value[2],
                    prop.value[3],
                ]);
                Some(val as u64)
            } else {
                None
            }
        } else {
            None
        };

        // If we have both start and end addresses, create a memory area
        if let (Some(start), Some(end)) = (start_addr, end_addr) {
            if end <= start {
                return None;
            }

            let memory_area = PhysicalMemoryArea::new(start, end - 1);
            return Some(memory_area);
        }

        None
    }

    pub fn get_dram_memoryarea(&self) -> Option<PhysicalMemoryArea> {
        let fdt = self.get_fdt()?;
        let memory = fdt
            .all_nodes()
            .find(|node| node.property("device_type").and_then(|p| p.as_str()) == Some("memory"))?;
        physical_reg(memory.raw_reg()?.next()?)
    }

    pub fn get_cpu_count(&self) -> Option<usize> {
        let fdt = self.get_fdt()?;
        let cpus = fdt.find_node("/cpus")?;

        let mut count = 0usize;
        for cpu in cpus.children() {
            // Only count nodes that explicitly declare `device_type = "cpu"`.
            let dev_type = match cpu.property("device_type") {
                Some(dev_type) => dev_type,
                None => continue,
            };

            let is_cpu = bytes_to_cstr(dev_type.value)
                .map(|s| s == "cpu")
                .unwrap_or(false);

            if !is_cpu {
                continue;
            }
            count += 1;
        }

        if count == 0 { None } else { Some(count) }
    }
}

/// Initializes the FDT subsystem with the given address.
///
/// # Arguments
///
/// * `addr`: The address of the FDT.
///
/// # Safety
///
/// This function modifies a static variable that holds the FDT address.
/// Ensure that this function is called before any other FDT-related functions
/// to avoid undefined behavior.
pub fn init_fdt(addr: usize) {
    let fdt_manager = unsafe { FdtManager::get_mut_manager() };
    let fdt_ptr = addr as *const u8;
    match fdt_manager.init(fdt_ptr) {
        Ok(_) => {
            println!("FDT initialized");
            let fdt = fdt_manager.get_fdt().unwrap();

            match fdt.chosen().bootargs() {
                Some(bootargs) => println!("Bootargs: {}", bootargs),
                None => println!("No bootargs found"),
            }
            let model = fdt.root().model();
            println!("Model: {}", model);

            // Mark initialization as complete to establish happens-before relationship
            MANAGER_INITIALIZED.call_once(|| {});
        }
        Err(e) => {
            println!("FDT error: {:?}", e);
        }
    }
}

/// Record that this machine boots without a device tree.
///
/// [`FdtManager::get_manager`] then works, and its manager has no tree.
pub fn mark_fdt_absent() {
    MANAGER_INITIALIZED.call_once(|| {});
}

/// Relocates the FDT to safe memory.
///
/// This function allocates memory for the FDT and relocates it to that address.
///
/// # Panic
///
/// This function will panic if the FDT has already been relocated or if
/// the memory allocation fails.
///
pub fn relocate_fdt(dest_ptr: *mut u8) -> MemoryArea {
    let fdt_manager = unsafe { FdtManager::get_mut_manager() };
    if fdt_manager.relocated {
        panic!("FDT already relocated");
    }
    let size = fdt_manager.get_fdt().unwrap().total_size();
    unsafe { fdt_manager.relocate_fdt(dest_ptr) };
    MemoryArea::new(dest_ptr as usize, dest_ptr as usize + size - 1) // return the memory area
}

/// Create BootInfo from FDT data
///
/// This function creates a comprehensive BootInfo structure by extracting essential
/// system information from the Flattened Device Tree (FDT). It serves as the bridge
/// between FDT-based boot protocols and the kernel's unified boot interface.
///
/// # Architecture Compatibility
///
/// This function is architecture-agnostic and can be used by any architecture that
/// uses FDT for hardware description:
/// - **RISC-V**: Primary boot protocol
/// - **ARM/AArch32**: Standard boot method  
/// - **AArch64**: Alternative to UEFI
/// - **PowerPC**: Traditional FDT usage
/// - **Other architectures**: Any FDT-capable platform
///
/// # Boot Information Extraction
///
/// The function extracts the following information from FDT:
/// - **Memory Layout**: DRAM size and location from `/memory` node
/// - **Usable Memory**: Calculates available memory excluding kernel image
/// - **Initramfs**: Relocates and provides access to initial filesystem
/// - **Command Line**: Extracts bootargs from `/chosen` node
/// - **Device Source**: Creates FDT-based device source reference
///
/// # Memory Management
///
/// The function performs automatic memory management:
/// 1. **DRAM Discovery**: Parses memory nodes to find total system memory
/// 2. **Kernel Exclusion**: Calculates usable memory starting after kernel image
/// 3. **Initramfs Relocation**: Moves initramfs to safe memory location
/// 4. **Memory Area Updates**: Adjusts usable memory to account for relocations
///
/// # Initramfs Handling
///
/// If initramfs is present in the FDT `/chosen` node:
/// - Automatically relocates to prevent overlap with kernel heap
/// - Updates usable memory area to exclude relocated initramfs
/// - Provides relocated address in BootInfo for VFS initialization
///
/// # Arguments
///
/// * `cpu_id` - ID of the current CPU/Hart performing boot
/// * `relocated_fdt_addr` - Physical address of the relocated FDT in memory
///
/// # Returns
///
/// A complete BootInfo structure containing all essential boot parameters
/// extracted from the FDT, ready for use by `start_kernel()`.
///
/// # Panics
///
/// This function will panic if:
/// - FDT manager is not properly initialized
/// - Required memory nodes are missing from FDT
/// - Memory layout is invalid or corrupted
///
/// # Example
///
/// ```rust
/// // Called from architecture-specific boot code
/// let bootinfo = create_bootinfo_from_fdt(hartid, relocated_fdt_area.start);
/// start_kernel(&bootinfo);
/// ```
///
pub fn create_bootinfo_from_fdt(cpu_id: usize, relocated_fdt_addr: u64) -> BootInfo {
    let fdt_manager = FdtManager::get_manager();

    // Get DRAM area
    let dram_area = fdt_manager
        .get_dram_memoryarea()
        .expect("Memory area not found");

    // Calculate usable memory area (simplified for now)
    let kernel_end = crate::vm::addr::kernel_virt_to_phys(unsafe {
        &crate::mem::__KERNEL_SPACE_END as *const usize as usize
    });
    let mut usable_memory = PhysicalMemoryArea::new(kernel_end, dram_area.end);

    // Relocate initramfs
    crate::println!("Relocating initramfs...");

    let relocated_initramfs =
        match crate::fs::vfs_v2::drivers::initramfs::relocate_initramfs(&mut usable_memory) {
            Ok(area) => Some(area),
            Err(_e) => None,
        };

    // Get command line
    let cmdline = fdt_manager
        .get_fdt()
        .and_then(|fdt| fdt.chosen().bootargs());

    let cpu_count = fdt_manager.get_cpu_count().unwrap_or(1);

    let boot_direct_map = crate::vm::addr::get_boot_direct_map();
    let mut direct_map_regions = crate::vm::direct_map::DirectMapRegions::new();
    direct_map_regions
        .insert(dram_area, crate::vm::vmem::MemoryAttribute::Normal)
        .expect("FDT DRAM direct-map region is invalid");

    BootInfo::new(
        cpu_id,
        cpu_count,
        usable_memory,
        direct_map_regions,
        relocated_initramfs,
        boot_direct_map,
        cmdline,
        DeviceSource::Fdt(relocated_fdt_addr),
        None,
        None,
    )
}

fn bytes_to_cstr(bytes: &[u8]) -> Option<&str> {
    let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    core::str::from_utf8(&bytes[..len]).ok()
}

/// Decode one or two big-endian FDT address cells without pointer-width truncation.
pub fn decode_address(bytes: &[u8]) -> Option<u64> {
    match bytes.len() {
        4 => Some(u32::from_be_bytes(bytes.try_into().ok()?) as u64),
        8 => Some(u64::from_be_bytes(bytes.try_into().ok()?)),
        _ => None,
    }
}

/// Decode a nonempty physical `reg` range. The end is inclusive.
pub fn physical_reg(reg: fdt::node::RawReg<'_>) -> Option<PhysicalMemoryArea> {
    let start = decode_address(reg.address)?;
    let size = decode_address(reg.size)?;
    Some(PhysicalMemoryArea::new(
        start,
        start.checked_add(size.checked_sub(1)?)?,
    ))
}
