//! QEMU `virt` machine direct boot adapter for RISC-V 64 unikernels.
//!
//! OpenSBI enters the image in supervisor mode with `satp = 0`, hart ID in
//! `a0`, and the physical FDT address in `a1`. The BSP linker script places
//! the image at a physical identity address. This adapter parses the FDT,
//! installs the boot identity direct-map description, and enters the common
//! bare-metal kernel path. Driver selection and console backend selection
//! remain in the BSP: the BSP passes an `early_init` hook that runs after BSS
//! is cleared and before the first kernel print.

use core::mem::MaybeUninit;

use crate::boot::fdt_memory::FdtMemory;
use crate::device::fdt::{FdtManager, init_fdt};
use crate::environment::PAGE_SIZE;
use crate::mem::init_bss;
use crate::vm::addr::{PhysAddr, VirtAddr, init_boot_addressing};
use crate::vm::direct_map::DirectMapWindow;
use crate::vm::vmem::{MemoryAttribute, PhysicalMemoryArea};
use crate::{BootInfo, DeviceSource};

const FDT_MAGIC: u32 = 0xd00d_feed;
const MAX_FDT_SIZE: usize = 256 * 1024;

/// QEMU `virt` standard MMIO windows needed by the minimal unikernel platform:
/// PLIC and the NS16550 UART0. Timer/software interrupts use SBI TIME/IPI
/// because OpenSBI's PMP reserves the ACLINT/CLINT region for M-mode. Only
/// these pages are added to the Device direct map; the rest is FDT-described RAM.
const QEMU_VIRT_PLIC_BASE: u64 = 0x0c00_0000;
const QEMU_VIRT_PLIC_SIZE: u64 = 0x40_0000;
const QEMU_VIRT_UART0_BASE: u64 = 0x1000_0000;
const QEMU_VIRT_UART0_SIZE: u64 = 0x1_000;

static mut EARLY_BOOTINFO: MaybeUninit<BootInfo> = MaybeUninit::uninit();

unsafe extern "C" {
    static __KERNEL_SPACE_START: usize;
    static __KERNEL_SPACE_END: usize;
    static __FDT_RESERVED_START: usize;
    static __FDT_RESERVED_END: usize;
}

/// Enter the common kernel from the QEMU `virt` OpenSBI boot contract.
///
/// `early_init` is supplied by the BSP and must initialize the selected
/// console/driver backend before the first kernel print. It runs after BSS is
/// cleared, so console-backend state stored in kernel memory survives.
pub fn qemu_virt_entry(hart_id: usize, dtb_pa: usize, early_init: fn()) -> ! {
    init_bss();
    early_init();
    super::init_cpu(0);

    assert!(
        dtb_pa != 0 && dtb_pa & 7 == 0,
        "invalid FDT physical pointer {:#x}",
        dtb_pa
    );
    // SAFETY: OpenSBI passes an aligned, accessible FDT header in RAM while
    // paging is disabled. Only the fixed-size header is read first.
    let header = unsafe { core::slice::from_raw_parts(dtb_pa as *const u8, 40) };
    let magic = u32::from_be_bytes(header[..4].try_into().unwrap());
    assert_eq!(magic, FDT_MAGIC, "invalid FDT magic");
    let size = u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize;
    let destination = (&raw const __FDT_RESERVED_START) as usize;
    let destination_end = (&raw const __FDT_RESERVED_END) as usize;
    assert!(
        (40..=destination_end - destination).contains(&size) && size <= MAX_FDT_SIZE,
        "FDT size {} exceeds reserved image storage",
        size
    );
    // SAFETY: The source is covered by the OpenSBI-provided FDT and the
    // destination is linker-reserved writable kernel memory.
    unsafe {
        core::ptr::copy_nonoverlapping(dtb_pa as *const u8, destination as *mut u8, size);
    }

    let image_start = (&raw const __KERNEL_SPACE_START) as usize;
    let image_end = (&raw const __KERNEL_SPACE_END) as usize;
    let image_size = image_end
        .checked_sub(image_start)
        .expect("invalid linked image bounds");
    assert!(
        image_start < image_end && image_start % PAGE_SIZE == 0,
        "QEMU virt unikernel image must be page aligned at a physical identity address"
    );
    let image_area = PhysicalMemoryArea::new(image_start as u64, image_end as u64 - 1);
    let dtb_area = PhysicalMemoryArea::new(dtb_pa as u64, dtb_pa as u64 + size as u64 - 1);
    assert!(
        dtb_area.end < image_area.start || dtb_area.start > image_area.end,
        "firmware FDT overlaps the loaded image"
    );

    let blob = unsafe { core::slice::from_raw_parts(destination as *const u8, size) };
    let mut memory =
        FdtMemory::parse(blob, image_area, dtb_area).expect("invalid QEMU virt boot FDT");

    // Boot description of the QEMU virt MMIO windows used by the minimal
    // platform drivers. The BSP selects and initializes those drivers; these
    // regions only make their registers reachable through the kernel direct
    // map after the page-table switch.
    for (start, size) in [
        (QEMU_VIRT_PLIC_BASE, QEMU_VIRT_PLIC_SIZE),
        (QEMU_VIRT_UART0_BASE, QEMU_VIRT_UART0_SIZE),
    ] {
        memory
            .direct_map
            .insert(
                PhysicalMemoryArea::new(start, start + size - 1),
                MemoryAttribute::Device,
            )
            .expect("QEMU virt MMIO region conflicts with direct map");
    }

    // The image is linked and loaded at its physical identity address, so the
    // pre-page-table direct map is identity. The common memory path later
    // installs the normal sparse HHDM at SCARLET_HHDM_BASE.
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

    init_fdt(destination);
    crate::arch::riscv::cpu::init_from_fdt(hart_id)
        .unwrap_or_else(|error| panic!("invalid QEMU virt CPU inventory: {}", error));
    crate::arch::init_user_context_from_fdt();

    let fdt = FdtManager::get_manager()
        .get_fdt()
        .expect("boot FDT");
    let cmdline = fdt.chosen().bootargs();
    let bootinfo = BootInfo::new(
        0,
        crate::arch::riscv::cpu::count(),
        memory.primary_usable(),
        memory.direct_map,
        memory.initramfs,
        boot_direct_map,
        cmdline,
        DeviceSource::Fdt(destination as u64),
        None,
        None,
    )
    .with_usable_memory_regions(memory.usable);

    // SAFETY: Sole BSP publication before entering the common kernel path. The
    // image identity mapping survives the page-table switch in start_kernel.
    unsafe {
        (&raw mut EARLY_BOOTINFO).write(MaybeUninit::new(bootinfo));
        crate::start_kernel(&*(&raw const EARLY_BOOTINFO).cast::<BootInfo>())
    }
}
