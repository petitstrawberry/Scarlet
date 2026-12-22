//! RV64: the image runs at its linked virtual base under Sv48.
//!
//! `entry.S` runs at the physical load address. It moves the image up to a
//! 2 MiB boundary if it is not at one, maps it at its link address and enters
//! [`boot_entry`] there. The BSP's linker script provides:
//!
//! - `.init.sbi_entry` at the start of the image, with `__IMAGE_MOVE_END` in
//!   its first page;
//! - `.boot_stub_tables` (NOLOAD) outside `.bss`, for the first tables;
//! - 2 MiB after `__KERNEL_SPACE_END` in the last load segment, which keeps the
//!   loader from putting anything where the image may move.
//!
//! Only the boot hart runs.

mod page_table;

use core::arch::global_asm;

use super::BootFdt;
use crate::environment::SCARLET_HHDM_BASE;
use crate::vm::addr::{PhysAddr, VirtAddr, init_boot_addressing};
use crate::vm::direct_map::DirectMapWindow;
use crate::vm::vmem::PhysicalMemoryArea;

const BOOT_STACK_SIZE: usize = 64 * 1024;

#[repr(C, align(16))]
struct BootStack([u8; BOOT_STACK_SIZE]);

// The stack is in .data, not .bss: it is in use while BSS is cleared.
#[unsafe(link_section = ".data.boot_stack")]
static mut BOOT_STACK: BootStack = BootStack([0xa5; BOOT_STACK_SIZE]);

global_asm!(
    include_str!("entry.S"),
    tables = sym page_table::STUB_TABLES,
    tables_size = const page_table::STUB_TABLES_SIZE,
    image_flags = const page_table::IMAGE_FLAGS,
    fdt_flags = const page_table::FDT_FLAGS,
    stack = sym BOOT_STACK,
    stack_size = const BOOT_STACK_SIZE,
    rust_entry = sym boot_entry,
);

unsafe extern "C" {
    /// Physical-entry code; the BSP linker supplies its physical ELF entry.
    pub fn _sbi_start() -> !;
}

/// Enter Rust only after the image and stack have their linked virtual aliases.
extern "C" fn boot_entry(hart_id: usize, dtb_pa: usize, image_pa: usize) -> ! {
    crate::mem::init_bss();
    crate::arch::riscv::boot::init_cpu(0);

    let image_start = (&raw const crate::mem::__KERNEL_SPACE_START) as usize;
    let image_end = (&raw const crate::mem::__KERNEL_SPACE_END) as usize;
    let image_size = image_end
        .checked_sub(image_start)
        .expect("invalid linked image");
    crate::println!(
        "[linux-boot] kernel at {:#x} (physical {:#x}); FDT at {:#x}",
        image_start,
        image_pa,
        dtb_pa
    );
    let image_area =
        PhysicalMemoryArea::new(image_pa as u64, image_pa as u64 + image_size as u64 - 1);

    // SAFETY: The entry mapped at least 2 MiB from the FDT's physical address,
    // and BootFdt bounds the copy by the reserved storage.
    let fdt = unsafe { BootFdt::copy(dtb_pa, dtb_pa) };
    let memory = fdt.memory(image_area);
    let bounds = memory
        .direct_map
        .bounding_area()
        .expect("direct map is nonempty");
    let window = DirectMapWindow::from_offset(SCARLET_HHDM_BASE, bounds)
        .expect("RAM cannot fit the kernel direct-map window");
    // SAFETY: Only this hart runs, on the tables the entry installed, and
    // nothing has used the direct map yet.
    unsafe {
        page_table::map_direct_map(
            window,
            &memory.direct_map,
            image_start.wrapping_sub(image_pa),
        )
        .expect("SBI boot RAM mapping");
    }
    init_boot_addressing(
        window,
        PhysAddr::new(image_pa as u64),
        VirtAddr::new(image_start),
        image_size,
    );
    super::enter_kernel(
        hart_id,
        &fdt,
        image_pa as u64 + (fdt.copy - image_start) as u64,
        memory,
        window,
        None,
    )
}
