//! Linux-compatible RISC-V boot protocol.
//!
//! The firmware enters `_sbi_start` on the boot hart in supervisor mode with
//! `satp = 0`, the hart ID in `a0` and the physical FDT address in `a1`. What
//! the protocol asks of the kernel is the same for every XLEN: validate the
//! FDT, copy it into the image, read memory from it and enter the common
//! kernel. How the image reaches its linked addresses depends on XLEN:
//!
//! - RV32 ([`rv32`]) runs at a fixed virtual base under Sv32 and starts the
//!   secondary harts through SBI HSM.
//! - RV64 ([`rv64`]) is linked at its physical load address, so the boot direct
//!   map is the identity. Only the boot hart runs.
//!
//! The BSP's linker script names `_sbi_start` as the image entry and places the
//! image. Everything about the board (its devices and controllers) is the BSP's.

#[cfg(target_arch = "riscv32")]
mod rv32;
#[cfg(target_arch = "riscv64")]
mod rv64;

use core::mem::MaybeUninit;

use crate::boot::fdt_memory::FdtMemory;
use crate::vm::direct_map::DirectMapWindow;
use crate::vm::vmem::PhysicalMemoryArea;
use crate::{BootInfo, DeviceSource};

/// Size of the fixed FDT header read before the blob size is known.
const FDT_HEADER_SIZE: usize = 40;

static mut EARLY_BOOTINFO: MaybeUninit<BootInfo> = MaybeUninit::uninit();

/// The firmware's FDT, copied into the image's reserved storage.
struct BootFdt {
    /// Kernel address of the copy.
    copy: usize,
    size: usize,
    /// Where the firmware left it.
    firmware_area: PhysicalMemoryArea,
}

impl BootFdt {
    /// Validate the firmware FDT and copy it into `__FDT_RESERVED_*`.
    ///
    /// # Safety
    ///
    /// `source` must be a readable alias of the physical address `dtb_pa`
    /// covering the whole blob, and the reserved storage must not be in use.
    unsafe fn copy(source: usize, dtb_pa: usize) -> Self {
        assert!(
            dtb_pa != 0 && dtb_pa & 7 == 0,
            "invalid FDT physical pointer {:#x}",
            dtb_pa
        );
        // SAFETY: The caller guarantees `source` maps at least the header.
        let header = unsafe { core::slice::from_raw_parts(source as *const u8, FDT_HEADER_SIZE) };
        assert_eq!(&header[..4], &[0xd0, 0x0d, 0xfe, 0xed], "invalid FDT magic");
        let size = u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize;
        let copy = (&raw const crate::mem::__FDT_RESERVED_START) as usize;
        let copy_end = (&raw const crate::mem::__FDT_RESERVED_END) as usize;
        assert!(
            (FDT_HEADER_SIZE..=copy_end - copy).contains(&size),
            "FDT size {} exceeds reserved image storage",
            size
        );
        let dtb_end = dtb_pa
            .checked_add(size - 1)
            .expect("FDT physical range exceeds entry address width");
        // SAFETY: The caller guarantees `source` covers the bounded blob; the
        // destination is disjoint, linker-reserved, writable image memory.
        unsafe { core::ptr::copy_nonoverlapping(source as *const u8, copy as *mut u8, size) };
        Self {
            copy,
            size,
            firmware_area: PhysicalMemoryArea::new(dtb_pa as u64, dtb_end as u64),
        }
    }

    /// RAM, reservations and the initramfs, with the image and the firmware's
    /// FDT kept out of usable memory.
    fn memory(&self, image_area: PhysicalMemoryArea) -> FdtMemory {
        assert!(
            self.firmware_area.end < image_area.start || self.firmware_area.start > image_area.end,
            "firmware FDT overlaps the loaded image"
        );
        // SAFETY: `copy` holds `size` bytes written by `BootFdt::copy`.
        let blob = unsafe { core::slice::from_raw_parts(self.copy as *const u8, self.size) };
        FdtMemory::parse(blob, image_area, self.firmware_area).expect("invalid SBI boot memory map")
    }
}

/// Publish the boot description and enter the common kernel.
///
/// The boot addressing (`init_boot_addressing`) must already describe
/// `boot_direct_map`. `fdt_copy_pa` is the physical address of the FDT copy.
fn enter_kernel(
    hart_id: usize,
    fdt: &BootFdt,
    fdt_copy_pa: u64,
    memory: FdtMemory,
    boot_direct_map: DirectMapWindow,
    start_secondary_cpus: Option<fn()>,
) -> ! {
    crate::device::fdt::init_fdt(fdt.copy);
    crate::arch::riscv::cpu::init_from_fdt(hart_id)
        .unwrap_or_else(|error| panic!("invalid SBI CPU inventory: {}", error));
    crate::arch::init_user_context_from_fdt();
    let cmdline = crate::device::fdt::FdtManager::get_manager()
        .get_fdt()
        .expect("boot FDT")
        .chosen()
        .bootargs();
    let bootinfo = BootInfo::new(
        0,
        crate::arch::riscv::cpu::count(),
        memory.primary_usable(),
        memory.direct_map,
        memory.initramfs,
        boot_direct_map,
        cmdline,
        DeviceSource::Fdt(fdt_copy_pa),
        None,
        start_secondary_cpus,
    )
    .with_usable_memory_regions(memory.usable);
    // SAFETY: Sole boot-hart publication. The image mapping survives the
    // page-table handoffs in start_kernel, unlike firmware stacks or a
    // temporary FDT window.
    unsafe {
        (&raw mut EARLY_BOOTINFO).write(MaybeUninit::new(bootinfo));
        crate::start_kernel(&*(&raw const EARLY_BOOTINFO).cast::<BootInfo>())
    }
}
