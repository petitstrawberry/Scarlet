//! RV32: the image runs at its linked virtual base under Sv32.
//!
//! `entry.S` runs at the physical load address, maps the image at its linked
//! virtual base and a read-only window over the FDT, and enters [`boot_entry`]
//! there. Secondary harts are started through SBI HSM.

mod page_table;

use core::arch::global_asm;

use super::BootFdt;
use crate::environment::{MAX_NUM_CPUS, STACK_SIZE};
use crate::vm::addr::{PhysAddr, VirtAddr, init_boot_addressing};
use crate::vm::direct_map::DirectMapWindow;
use crate::vm::vmem::PhysicalMemoryArea;

global_asm!(include_str!("entry.S"), stack_size = const STACK_SIZE, max_cpus = const MAX_NUM_CPUS,
    rust_entry = sym boot_entry, secondary_entry = sym secondary_entry);

unsafe extern "C" {
    /// Physical-entry code; the BSP linker supplies its physical ELF entry.
    pub fn _sbi_start() -> !;
    fn _sbi_start_secondary() -> !;
}

/// Enter Rust only after the image and stack have their linked virtual aliases.
extern "C" fn boot_entry(hart_id: usize, dtb_va: usize, dtb_pa: usize, image_pa: usize) -> ! {
    crate::mem::init_bss();
    crate::arch::riscv::boot::init_cpu(0);
    crate::println!(
        "[linux-boot] RV32 hart={} image PA={:#x}; Sv32 image mapping active",
        hart_id,
        image_pa
    );

    let image_start = (&raw const crate::mem::__KERNEL_SPACE_START) as usize;
    let image_end = (&raw const crate::mem::__KERNEL_SPACE_END) as usize;
    let image_size = image_end
        .checked_sub(image_start)
        .expect("invalid linked image");
    let image_area =
        PhysicalMemoryArea::new(image_pa as u64, image_pa as u64 + image_size as u64 - 1);

    // SAFETY: Entry assembly established an 8 MiB read-only window over the
    // FDT at `dtb_va`, and BootFdt bounds the copy by the reserved storage.
    let fdt = unsafe { BootFdt::copy(dtb_va, dtb_pa) };
    let memory = fdt.memory(image_area);
    let window = DirectMapWindow::for_kernel(&memory.direct_map, memory.initramfs)
        .expect("RAM cannot fit the kernel direct-map window");
    init_boot_addressing(
        window,
        PhysAddr::new(image_pa as u64),
        VirtAddr::new(image_start),
        image_size,
    );
    // SAFETY: Ordered SBI boot has released only this hart. The table storage
    // is image-owned and no direct-map reference has been accessed yet.
    unsafe {
        page_table::map_direct_map(window, &memory.direct_map).expect("SBI boot RAM mapping");
    }
    let fdt_copy_pa = image_pa as u64 + (fdt.copy - image_start) as u64;
    super::enter_kernel(
        hart_id,
        &fdt,
        fdt_copy_pa,
        memory,
        window,
        Some(start_secondary_cpus),
    )
}

fn start_secondary_cpus() {
    let entry = PhysAddr::new(crate::vm::addr::virt_to_phys(_sbi_start_secondary as usize));
    // Publish the complete boot root, CPU inventory and global kernel state
    // before the first target hart can enter supervisor mode.
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    for cpu_id in 1..crate::arch::riscv::cpu::count() {
        let hart = crate::arch::riscv::cpu::hart_id(cpu_id).expect("secondary hart ID");
        crate::arch::riscv::instruction::sbi::hart_start(hart, entry, cpu_id).unwrap_or_else(
            |error| panic!("SBI start CPU {} (hart {}): {:?}", cpu_id, hart, error),
        );
    }
}

extern "C" fn secondary_entry(hart_id: usize, cpu_id: usize) -> ! {
    assert_eq!(
        crate::arch::riscv::cpu::hart_id(cpu_id),
        Some(hart_id),
        "SBI secondary identity mismatch"
    );
    crate::start_ap(cpu_id)
}
