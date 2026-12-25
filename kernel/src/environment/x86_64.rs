// x86-64 environment constants

use super::common::PAGE_SIZE;

// Kernel code addresses its own symbols and those of modules with signed
// 32-bit values, so both are in the top 2 GiB. The image starts at the bottom
// of that range.
pub const KERNEL_MODULE_BASE: usize = 0xffff_ffff_9000_0000;
pub const KERNEL_MODULE_SIZE: usize = 256 * 1024 * 1024;

// Virtual memory maximum address (inclusive)
// Four-level paging: the end of the lower canonical half, which is the user's.
pub const VMMAX: usize = 0x0000_7fff_ffff_ffff;

// The entry code is part of the kernel image, which every address space maps,
// so there is no trampoline. The names below only anchor the kernel stacks at
// the top of the address space.
pub const TRAMPOLINE_VA_END: usize = usize::MAX;
pub const TRAMPOLINE_VA_RESERVE: usize = 0x0001_0000; // 64KiB

// User stack end address (exclusive)
pub const USER_STACK_END: usize =
    (super::layout::USER_LOWER_CANONICAL_END - TRAMPOLINE_VA_RESERVE) & !(PAGE_SIZE - 1);

// Kernel VM stack end address (inclusive)
pub const KERNEL_VM_STACK_END: usize =
    ((TRAMPOLINE_VA_END - TRAMPOLINE_VA_RESERVE) & !(PAGE_SIZE - 1)) - 1;
