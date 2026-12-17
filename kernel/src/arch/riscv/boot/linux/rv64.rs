//! RV64: the image is linked at its physical load address.
//!
//! [`_sbi_start`] installs the boot stack and enters [`boot_entry`] with paging
//! off. The boot direct map is the identity; the common memory path installs
//! the normal HHDM later. Only the boot hart runs.

use core::arch::naked_asm;

use super::BootFdt;
use crate::environment::PAGE_SIZE;
use crate::vm::addr::{PhysAddr, VirtAddr, init_boot_addressing};
use crate::vm::direct_map::DirectMapWindow;
use crate::vm::vmem::PhysicalMemoryArea;

const BOOT_STACK_SIZE: usize = 64 * 1024;

#[repr(C, align(16))]
struct BootStack([u8; BOOT_STACK_SIZE]);

// The stack is in .data, not .bss: it is in use while BSS is cleared.
#[unsafe(link_section = ".data.boot_stack")]
static mut BOOT_STACK: BootStack = BootStack([0xa5; BOOT_STACK_SIZE]);

/// Image entry: install the boot stack and pass the hart ID and FDT address
/// on unchanged.
#[unsafe(link_section = ".init")]
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub extern "C" fn _sbi_start(_hart_id: usize, _dtb_pa: usize) -> ! {
    naked_asm!(
        "la sp, {stack}",
        "li t0, {stack_size}",
        "add sp, sp, t0",
        "tail {entry}",
        stack = sym BOOT_STACK,
        stack_size = const BOOT_STACK_SIZE,
        entry = sym boot_entry,
    );
}

extern "C" fn boot_entry(hart_id: usize, dtb_pa: usize) -> ! {
    crate::mem::init_bss();
    crate::arch::riscv::boot::init_cpu(0);

    let image_start = (&raw const crate::mem::__KERNEL_SPACE_START) as usize;
    let image_end = (&raw const crate::mem::__KERNEL_SPACE_END) as usize;
    let image_size = image_end
        .checked_sub(image_start)
        .expect("invalid linked image");
    assert!(
        image_start % PAGE_SIZE == 0,
        "the image must be page aligned at its physical load address"
    );
    let image_area = PhysicalMemoryArea::new(image_start as u64, image_end as u64 - 1);

    // SAFETY: Paging is off, so the physical FDT address is readable as is.
    let fdt = unsafe { BootFdt::copy(dtb_pa, dtb_pa) };
    let memory = fdt.memory(image_area);
    let bounds = memory
        .direct_map
        .bounding_area()
        .expect("direct map is nonempty");
    let boot_direct_map =
        DirectMapWindow::new(PhysAddr::new(0), VirtAddr::new(0), bounds.end as usize + 1)
            .expect("invalid identity direct-map window");
    init_boot_addressing(
        boot_direct_map,
        PhysAddr::new(image_start as u64),
        VirtAddr::new(image_start),
        image_size,
    );
    super::enter_kernel(
        hart_id,
        &fdt,
        fdt.copy as u64,
        memory,
        boot_direct_map,
        None,
    )
}
