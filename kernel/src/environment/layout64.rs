// Scarlet-owned HHDM base address.
//
// After boot, Scarlet builds its own page tables and direct-maps the selected
// sparse physical regions at this fixed offset, decoupled from the bootloader's
// (Limine's) original offset. Holes in the region set are not mapped.
//
// Layout (upper canonical half):
//   0xffff_8000_0000_0000  SCARLET_HHDM_BASE   (direct map)
//   0xffff_c000_0000_0000  IOREMAP              (1 GiB)
//   0xffff_d000_0000_0000  KERNEL_HEAP_BASE     (512 MiB)
//   0xffff_ffff_8000_0000  Kernel image         (linker-placed)
//   top of VA space        Trampoline / kstack slots
pub const SCARLET_HHDM_BASE: usize = 0xffff_8000_0000_0000;

// Kernel heap virtual address base.
//
// The heap is mapped at a fixed VA independent of the HHDM, so it survives
// the HHDM offset change during the boot page-table switch.
pub const KERNEL_HEAP_BASE: usize = 0xffff_d000_0000_0000;

// Initial kernel heap size (512 MiB).
pub const KERNEL_HEAP_SIZE: usize = 512 * 1024 * 1024;

// IOREMAP virtual address region for dynamic device MMIO mapping.
//
// Located in the gap between HHDM end (0xFFFF_BFFF_FFFF_FFFF) and the kernel
// image (0xFFFF_FFFF_8000_0000), providing 1 GiB of virtual address space for
// on-demand device memory mappings (Linux-style ioremap).
pub const IOREMAP_START: usize = 0xFFFF_C000_0000_0000;
pub const IOREMAP_END: usize = 0xFFFF_C000_3FFF_FFFF; // 1 GiB

/// Capacity of the kernel's direct-map virtual window (64 TiB).
pub const KERNEL_DIRECT_MAP_SIZE: usize = IOREMAP_START - SCARLET_HHDM_BASE;

// A kernel hosted by Scarlet gives its guests whole address spaces too, so
// that the same layout fits at any depth.
#[cfg(any(not(feature = "hosted"), target_os = "scarlet"))]
pub const DEFAULT_USER_MMAP_BASE: usize = 0x1_0000_0000;
#[cfg(all(
    any(not(feature = "hosted"), target_os = "scarlet"),
    not(target_arch = "x86_64")
))]
pub const USER_LOWER_CANONICAL_END: usize = 0x0000_8000_0000_0000;
// Without the last page: after an instruction that ends there, RIP is not
// canonical, and returning to such an address faults in kernel mode.
#[cfg(all(
    any(not(feature = "hosted"), target_os = "scarlet"),
    target_arch = "x86_64"
))]
pub const USER_LOWER_CANONICAL_END: usize = 0x0000_7fff_ffff_f000;

// Leave room for the worker Mach-O, dyld shared region, and host thread stacks.
#[cfg(all(feature = "hosted", not(target_os = "scarlet")))]
pub const DEFAULT_USER_MMAP_BASE: usize = 0x7b_0000_0000;
#[cfg(all(feature = "hosted", not(target_os = "scarlet")))]
pub const USER_LOWER_CANONICAL_END: usize = 0x80_0000_0000;
// Darwin reserves the range below 0x70_0000_0000. On macOS its first 4 MiB
// above hold the hosted runtime's trampolines for the main executable
// (scarlet_hosted_runtime::trampoline::ZONES); position-independent
// executables load after them.
#[cfg(all(feature = "hosted", target_os = "macos"))]
pub(crate) const HOSTED_PIE_BASE: u64 = 0x70_0040_0000;
#[cfg(all(
    feature = "hosted",
    not(any(target_os = "macos", target_os = "scarlet"))
))]
pub(crate) const HOSTED_PIE_BASE: u64 = 0x70_0000_0000;
