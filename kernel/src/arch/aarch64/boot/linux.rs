//! Linux arm64 Image boot protocol entry.
//!
//! The bootloader supplies only the standard register/FDT contract. Scarlet
//! builds its own temporary page table and HHDM before entering common kernel
//! initialization; no Limine response or bootloader-owned direct map is used.

#[cfg(all(feature = "hypervisor", not(feature = "limine")))]
mod el2;
mod framebuffer;
mod page_table;
// Secondary CPUs only run scheduled tasks. Without the scheduler component the
// kernel has one execution context, so only the boot CPU comes up.
#[cfg(scheduler)]
mod smp;

#[cfg(all(feature = "hypervisor", not(feature = "limine")))]
pub use el2::{has_el2_monitor, is_hv_available, is_vhe_enabled};
#[cfg(scheduler)]
pub use smp::secondary_image_entry;

use core::arch::naked_asm;
use core::mem::MaybeUninit;

use crate::boot::fdt_memory::FdtMemory;
use crate::device::fdt::{FdtManager, init_fdt, relocate_fdt};
use crate::environment::{PAGE_SIZE, SCARLET_HHDM_BASE};
use crate::mem::init_bss;
use crate::vm::addr::{PhysAddr, VirtAddr, init_boot_addressing, phys_to_virt};
use crate::vm::direct_map::DirectMapWindow;
use crate::vm::vmem::{MemoryAttribute, PhysicalMemoryArea};
use crate::{BootInfo, DeviceSource, start_kernel};

const FDT_MAGIC: u32 = 0xd00d_feed;
const MAX_FDT_SIZE: usize = 2 * 1024 * 1024;

static mut EARLY_BOOTINFO: MaybeUninit<BootInfo> = MaybeUninit::uninit();

unsafe extern "C" {
    static __KERNEL_SPACE_START: usize;
    static __KERNEL_SPACE_END: usize;
    static __FDT_RESERVED_START: usize;
}

#[repr(C, align(16))]
struct BootStack([u8; 64 * 1024]);

#[unsafe(link_section = ".data.boot_stack")]
#[unsafe(export_name = "BOOT_STACK")]
static mut BOOT_STACK: BootStack = BootStack([0xa5; 64 * 1024]);

/// Linux arm64 Image header and entry branch.
///
/// The linker resolves the effective image size. The flags declare a 4 KiB
/// kernel that may be placed anywhere in RAM. [`image_entry`] moves the image
/// to a 2 MiB boundary if it is not at one, and then maps it at its kernel
/// virtual address. The size includes the room for that move, so the loader
/// keeps the DTB and the initramfs out of it.
#[unsafe(link_section = ".head.text.header")]
#[unsafe(export_name = "_head")]
#[unsafe(naked)]
pub extern "C" fn image_head() -> ! {
    naked_asm!(
        "b _linux_image_entry",
        ".word 0",
        ".quad 0x200000",
        ".quad __KERNEL_IMAGE_SIZE + 0x200000",
        ".quad 0xa",
        ".quad 0",
        ".quad 0",
        ".quad 0",
        ".word 0x644d5241",
        ".word 0",
    );
}

/// Raw Linux arm64 entry stub.
///
/// x0 carries the physical DTB address. x1-x3 are reserved by the protocol.
/// The bootloader has already disabled the MMU and masked all exceptions.
///
/// It runs at the physical load address, which only has to be page aligned.
/// The image is mapped with 2 MiB blocks, so it first moves itself up to the
/// next 2 MiB boundary, by less than the room [`image_head`] asks for.
/// Everything after that, secondary CPUs included, sees only the new place.
///
/// The move copies from the end down. This code stays intact meanwhile, as it
/// is in the first page and the image moves by one page at least; the linker
/// script checks the former.
#[unsafe(link_section = ".head.text.entry")]
#[unsafe(export_name = "_linux_image_entry")]
#[unsafe(naked)]
pub extern "C" fn image_entry() -> ! {
    naked_asm!(
        "movz x1, #:abs_g3:{entry}",
        "movk x1, #:abs_g2_nc:{entry}",
        "movk x1, #:abs_g1_nc:{entry}",
        "movk x1, #:abs_g0_nc:{entry}",
        "b {board_entry}",
        entry = sym linux_image_entry,
        board_entry = sym board_image_entry,
    );
}

/// [`image_entry`] for a BSP that has work of its own before the kernel's.
///
/// Branch here from the BSP's Image header with x0 as the loader set it and
/// x1 the link address of `entry`, still with the MMU off. `entry` runs in
/// place of [`linux_image_entry`], with the same arguments and at the same
/// stage: at its link address, on the boot stack, with only the image and the
/// DTB mapped. [`map_early`] adds devices. It ends by calling
/// [`linux_image_entry`] with its arguments.
///
/// x1 is kept in x28 up to [`map_image_and_enter`].
#[unsafe(link_section = ".head.text.entry")]
#[unsafe(naked)]
pub extern "C" fn board_image_entry(
    _dtb_paddr: usize,
    _entry: extern "C" fn(usize, u64, usize) -> !,
) -> ! {
    naked_asm!(
        "msr daifset, #0xf",
        "mov x28, x1",
        // x9: where the image is, x10: where it goes, x11: the distance.
        "adrp x9, __KERNEL_SPACE_START",
        "add x10, x9, #0x1ff, lsl #12",
        "add x10, x10, #0xfff",
        "and x10, x10, #~0x1fffff",
        "subs x11, x10, x9",
        "b.eq 3f",
        // x12 and x13: the ends of the loaded bytes and of their copy. .bss is
        // cleared later.
        "adrp x12, __BSS_START",
        "add x12, x12, :lo12:__BSS_START",
        "add x12, x12, #15",
        "and x12, x12, #~0xf",
        "add x13, x12, x11",
        "mov x14, x9",
        "mov x15, x13",
        "bl 4f",
        "mov x16, x13",
        "1:",
        "ldp x14, x15, [x12, #-16]!",
        "stp x14, x15, [x13, #-16]!",
        "cmp x12, x9",
        "b.hi 1b",
        "mov x14, x10",
        "mov x15, x16",
        "bl 4f",
        "ic iallu",
        "dsb sy",
        "isb",
        "adr x12, 3f",
        "add x12, x12, x11",
        "br x12",
        // Drops cache lines of [x14, x15). The copy is made with the caches
        // off: a line left there would hide it, or be written back over it.
        // The loader has cleaned the image. Clobbers x14, x17 and x18.
        "4:",
        "mrs x17, ctr_el0",
        "ubfx x17, x17, #16, #4",
        "mov x18, #4",
        "lsl x18, x18, x17",
        "dsb sy",
        "5:",
        "dc ivac, x14",
        "add x14, x14, x18",
        "cmp x14, x15",
        "b.lo 5b",
        "dsb sy",
        "ret",
        ".globl __IMAGE_MOVE_END",
        "__IMAGE_MOVE_END:",
        "3:",
        "adrp x1, BOOT_STACK",
        "add x1, x1, :lo12:BOOT_STACK",
        "add x1, x1, {boot_stack_size}",
        "adrp x2, {map_image}",
        "add x2, x2, :lo12:{map_image}",
        "b {prepare}",
        boot_stack_size = const 64 * 1024,
        map_image = sym map_image_and_enter,
        prepare = sym prepare_el1_entry,
    );
}

/// Page tables that map the image before anything in Rust runs.
///
/// They are outside .bss, which is cleared while they are in use, and are
/// left once [`page_table::install`] has built the boot tables.
#[repr(C, align(4096))]
struct StubTables([[u64; 512]; STUB_TABLE_COUNT]);

/// A root, and for each of the image, its identity alias and the DTB an L1
/// and up to two L2 tables, as when a range crosses a 1 GiB boundary. The rest
/// is for [`map_early`].
const STUB_TABLE_COUNT: usize = 16;
/// Normal write-back, inner shareable, accessed 2 MiB block. EL0 cannot run it.
const STUB_BLOCK: u64 = (1 << 54) | (1 << 10) | (0b11 << 8) | 0b01;
/// As [`STUB_BLOCK`], and EL1 cannot run it either.
const STUB_DATA_BLOCK: u64 = STUB_BLOCK | (1 << 53);

#[unsafe(link_section = ".boot_stub_tables")]
static mut STUB_TABLES: StubTables = StubTables([[0; 512]; STUB_TABLE_COUNT]);

/// Maps the image at its link address, turns on the MMU and enters
/// [`linux_image_entry`], or what a BSP named instead, there.
///
/// Runs at the physical load address with the MMU off, so it uses only
/// PC-relative addresses and no stack. Besides the image at its link address
/// it maps the image and the DTB at their physical addresses, the image so
/// that this code goes on after the MMU is on, the DTB for the Rust entry to
/// read it before it builds its own tables.
///
/// x0 carries the DTB's physical address and x1 the mode of EL2 from
/// [`prepare_el1_entry`]. The entry gets both, and the distance from the
/// image's physical address to its link address.
#[unsafe(naked)]
extern "C" fn map_image_and_enter(_dtb_paddr: usize, _el2_mode: u64) -> ! {
    naked_asm!(
        "mov x19, x0",
        "mov x20, x1",
        // x24: physical start of the image, x25: its link address and x21 the
        // distance between them. image_entry put it on a 2 MiB boundary.
        "adrp x24, __KERNEL_SPACE_START",
        "movz x25, #:abs_g3:__KERNEL_SPACE_START",
        "movk x25, #:abs_g2_nc:__KERNEL_SPACE_START",
        "movk x25, #:abs_g1_nc:__KERNEL_SPACE_START",
        "movk x25, #:abs_g0_nc:__KERNEL_SPACE_START",
        "sub x21, x25, x24",
        "movz x26, #:abs_g3:__KERNEL_SPACE_END",
        "movk x26, #:abs_g2_nc:__KERNEL_SPACE_END",
        "movk x26, #:abs_g1_nc:__KERNEL_SPACE_END",
        "movk x26, #:abs_g0_nc:__KERNEL_SPACE_END",
        // x22: the root, x23: the next free table, x27: the end of the pool.
        "adrp x22, {tables}",
        "add x22, x22, :lo12:{tables}",
        "add x27, x22, #({count} * 4096)",
        "mov x9, x22",
        "1:",
        "stp xzr, xzr, [x9], #16",
        "cmp x9, x27",
        "b.lo 1b",
        "add x23, x22, #4096",
        // The image at its link address.
        "mov x0, x25",
        "mov x1, x24",
        "mov x2, x26",
        "movz x3, #(({block}) & 0xffff)",
        "movk x3, #((({block}) >> 48) & 0xffff), lsl #48",
        "bl 5f",
        // The image at its physical address.
        "mov x0, x24",
        "mov x1, x24",
        "sub x2, x26, x21",
        "bl 5f",
        // The DTB, at most 2 MiB, at its physical address.
        "and x0, x19, #~0x1fffff",
        "mov x1, x0",
        "add x2, x0, #0x400000",
        "movz x3, #(({data_block}) & 0xffff)",
        "movk x3, #((({data_block}) >> 48) & 0xffff), lsl #48",
        "bl 5f",
        // The tables were written with the data cache off. Drop any line the
        // loader left for them before the walker reads them through the cache.
        "dsb sy",
        "mrs x9, ctr_el0",
        "ubfx x9, x9, #16, #4",
        "mov x10, #4",
        "lsl x10, x10, x9",
        "mov x9, x22",
        "2:",
        "dc ivac, x9",
        "add x9, x9, x10",
        "cmp x9, x27",
        "b.lo 2b",
        "dsb sy",
        "mov x0, x22",
        "bl {enable}",
        "add sp, sp, x21",
        "mov x0, x19",
        "mov x1, x20",
        "mov x2, x21",
        "br x28",
        // Maps [x0, x2) to x1 onwards with 2 MiB blocks of descriptor bits x3,
        // keeping a block that is already there. Takes tables from x23.
        // Clobbers x0, x1, x4 to x6 and x9.
        "5:",
        "mov x9, #0x1fffff",
        "add x2, x2, x9",
        "bic x2, x2, x9",
        "6:",
        "cmp x0, x2",
        "b.hs 8f",
        "mov x5, x22",
        "ubfx x4, x0, #39, #9",
        "ldr x6, [x5, x4, lsl #3]",
        "tbnz x6, #0, 7f",
        "cmp x23, x27",
        "b.hs 9f",
        "orr x6, x23, #3",
        "add x23, x23, #4096",
        "str x6, [x5, x4, lsl #3]",
        "7:",
        "and x5, x6, #0x0000fffffffff000",
        "ubfx x4, x0, #30, #9",
        "ldr x6, [x5, x4, lsl #3]",
        "tbnz x6, #0, 10f",
        "cmp x23, x27",
        "b.hs 9f",
        "orr x6, x23, #3",
        "add x23, x23, #4096",
        "str x6, [x5, x4, lsl #3]",
        "10:",
        "and x5, x6, #0x0000fffffffff000",
        "ubfx x4, x0, #21, #9",
        "ldr x6, [x5, x4, lsl #3]",
        "cbnz x6, 11f",
        "orr x6, x1, x3",
        "str x6, [x5, x4, lsl #3]",
        "11:",
        "add x0, x0, #0x200000",
        "add x1, x1, #0x200000",
        "b 6b",
        "8:",
        "ret",
        // Too few tables, which STUB_TABLE_COUNT rules out.
        "9:",
        "wfe",
        "b 9b",
        tables = sym STUB_TABLES,
        count = const STUB_TABLE_COUNT,
        block = const STUB_BLOCK,
        data_block = const STUB_DATA_BLOCK,
        enable = sym crate::arch::aarch64::vm::mmu::enable_translation_from_physical,
    );
}

/// Maps a device or framebuffer at its physical address, for a BSP's entry
/// (see [`board_image_entry`]).
///
/// The mapping is made of 2 MiB blocks and ends when [`linux_image_entry`]
/// installs the boot tables. Blocks that are mapped already stay as they are.
///
/// # Safety
///
/// Call only from that entry, with its `load_offset`. The whole of every
/// 2 MiB block touched must be safe to map with `attribute`.
pub unsafe fn map_early(
    paddr: usize,
    size: usize,
    attribute: MemoryAttribute,
    load_offset: usize,
) -> Result<(), &'static str> {
    const BLOCK: usize = 1 << 21;
    const TABLE_ADDRESS: u64 = 0x0000_ffff_ffff_f000;
    let attribute_index = match attribute {
        MemoryAttribute::Normal => 0,
        MemoryAttribute::NonCacheable => 2,
        MemoryAttribute::DeviceBurstable => 3,
        MemoryAttribute::Device => 4,
    };
    let last = size
        .checked_sub(1)
        .and_then(|size| paddr.checked_add(size))
        .filter(|last| last >> 48 == 0)
        .ok_or("early mapping is empty or out of range")?;
    let tables = (&raw mut STUB_TABLES).cast::<[u64; 512]>();
    let first = paddr & !(BLOCK - 1);
    for block in (first..=last).step_by(BLOCK) {
        let mut table = tables;
        for shift in [39, 30] {
            // SAFETY: `table` is one of the stub tables, which only this CPU
            // uses, and the index is below 512.
            let entry = unsafe { (*table).as_mut_ptr().add((block >> shift) & 0x1ff) };
            let mut value = unsafe { entry.read_volatile() };
            if value & 1 == 0 {
                // A table in use has an entry, so an empty one is free.
                let free = (1..STUB_TABLE_COUNT)
                    .map(|index| unsafe { tables.add(index) })
                    .find(|table| unsafe { (**table).iter().all(|entry| *entry == 0) })
                    .ok_or("no table left for an early mapping")?;
                value = (free as usize - load_offset) as u64 | 0b11;
                // SAFETY: as above. The table is empty until the next step.
                unsafe { entry.write_volatile(value) };
            }
            table = ((value & TABLE_ADDRESS) as usize + load_offset) as *mut [u64; 512];
        }
        // SAFETY: as above, for the last level.
        unsafe {
            let entry = (*table).as_mut_ptr().add((block >> 21) & 0x1ff);
            if entry.read_volatile() == 0 {
                entry.write_volatile(block as u64 | STUB_DATA_BLOCK | attribute_index << 2);
            }
        }
    }
    // SAFETY: makes the new entries visible to this CPU's table walks.
    unsafe { core::arch::asm!("dsb ishst", "isb", options(nostack)) };
    Ok(())
}

/// Turns on the MMU with the boot tables [`page_table::install`] published and
/// enters `entry` at its link address, on the stack in sp moved there too.
///
/// Secondary CPUs come here from CPU_ON, at the physical load address with the
/// MMU off. x0 and x1 pass through to the entry.
#[cfg(scheduler)]
macro_rules! enter_with_boot_tables {
    ($entry:path) => {
        core::arch::naked_asm!(
            "adrp x24, __KERNEL_SPACE_START",
            "movz x25, #:abs_g3:__KERNEL_SPACE_START",
            "movk x25, #:abs_g2_nc:__KERNEL_SPACE_START",
            "movk x25, #:abs_g1_nc:__KERNEL_SPACE_START",
            "movk x25, #:abs_g0_nc:__KERNEL_SPACE_START",
            "sub x21, x25, x24",
            "mov x19, x0",
            "mov x20, x1",
            "adrp x9, {root}",
            "add x9, x9, :lo12:{root}",
            "ldr x0, [x9]",
            "bl {enable}",
            "add sp, sp, x21",
            "mov x0, x19",
            "mov x1, x20",
            "movz x9, #:abs_g3:{entry}",
            "movk x9, #:abs_g2_nc:{entry}",
            "movk x9, #:abs_g1_nc:{entry}",
            "movk x9, #:abs_g0_nc:{entry}",
            "br x9",
            root = sym crate::arch::aarch64::boot::linux::page_table::EARLY_ROOT,
            enable = sym crate::arch::aarch64::vm::mmu::enable_translation_from_physical,
            entry = sym $entry,
        )
    };
}
#[cfg(scheduler)]
use enter_with_boot_tables;

/// What an entry at EL2 does before it drops to EL1 for good.
#[cfg(not(all(feature = "hypervisor", not(feature = "limine"))))]
macro_rules! select_el2_mode {
    () => {
        ""
    };
}

/// With the hypervisor, EL2 is not given up. A CPU with VHE stays there (label
/// 5). Any other gets the EL2 monitor, at first with its MMU off, and goes on
/// to the drop to EL1. ID_AA64MMFR1_EL1 decides: HCR_EL2.E2H may read back as
/// written on a CPU that does not have it.
#[cfg(all(feature = "hypervisor", not(feature = "limine")))]
macro_rules! select_el2_mode {
    () => {
        "
        // Pointer authentication traps to EL2 unless HCR_EL2.{{API, APK}} are
        // set. It is identified by ID_AA64ISAR1_EL1.{{APA, API}} or
        // ID_AA64ISAR2_EL1.APA3.
        mov x23, #(1 << 31)
        mrs x3, id_aa64isar1_el1
        tst x3, #0xff0
        mrs x3, S3_0_C0_C6_2
        and x3, x3, #0xf000
        ccmp x3, #0, #0, eq
        b.eq 4f
        orr x23, x23, #(0b11 << 40)
        4:
        msr vttbr_el2, xzr
        mrs x3, midr_el1
        msr vpidr_el2, x3
        mrs x3, mpidr_el1
        msr vmpidr_el2, x3
        mrs x3, id_aa64mmfr1_el1
        ubfx x3, x3, #8, #4
        cbnz x3, 5f
        mov x22, #1
        movz x3, #0x0830
        movk x3, #0x30c5, lsl #16
        msr sctlr_el2, x3
        adrp x3, el2_monitor_host_vectors
        add x3, x3, :lo12:el2_monitor_host_vectors
        msr vbar_el2, x3
        isb
        b 6f
        // E2H, TGE, RW and the routing of interrupts to EL2. The EL1 names
        // below then address the EL2 registers, so EL1's own timers are
        // masked under their EL02 names here.
        5:
        mov x22, #2
        movz x3, #0x0038
        movk x3, #0x0800, lsl #16
        movk x3, #0x0004, lsl #32
        orr x23, x23, x3
        msr hcr_el2, x23
        isb
        mov x3, #2
        msr S3_5_C14_C2_1, x3
        msr S3_5_C14_C3_1, x3
        msr cntp_ctl_el0, x3
        mov x3, #3
        msr cnthctl_el2, x3
        msr cntvoff_el2, xzr
        msr hstr_el2, xzr
        msr mdcr_el2, xzr
        b 1f
        6:
        "
    };
}

/// Establish the same EL1 runtime for the Image entry and PSCI CPU_ON entry.
///
/// No memory is accessed until the caller's CPU-private stack is installed.
/// x0 carries the continuation argument, x1 its stack top, and x2 its address.
/// The continuation gets the mode of `select_el2_mode` as its second argument.
#[unsafe(naked)]
extern "C" fn prepare_el1_entry(_argument: usize, _stack: usize, _continuation: usize) -> ! {
    naked_asm!(
        "msr daifset, #0xf",
        "mov x19, x0",
        "mov x20, x1",
        "mov x21, x2",
        "mov x22, #0",
        "mov x23, #(1 << 31)",
        "mrs x3, CurrentEL",
        "lsr x3, x3, #2",
        "cmp x3, #1",
        "b.eq 1f",
        "cmp x3, #2",
        "b.ne 2f",
        select_el2_mode!(),
        "msr hcr_el2, x23",
        "isb",
        "mov x3, #3",
        "msr cnthctl_el2, x3",
        "msr cntvoff_el2, xzr",
        "mov x3, #2",
        "msr cntp_ctl_el0, x3",
        "mov x3, #0x33ff",
        "msr cptr_el2, x3",
        "msr hstr_el2, xzr",
        "msr mdcr_el2, xzr",
        "msr vttbr_el2, xzr",
        "movz x3, #0x0800",
        "movk x3, #0x30d0, lsl #16",
        "msr sctlr_el1, x3",
        "mov x3, #0x3c5",
        "msr spsr_el2, x3",
        "adr x3, 1f",
        "msr elr_el2, x3",
        "eret",
        "1:",
        // Establish SCTLR_EL1's architectural RES1 baseline without enabling
        // the MMU or caches; do not inherit unknown firmware policy bits.
        "movz x3, #0x0800",
        "movk x3, #0x30d0, lsl #16",
        "msr sctlr_el1, x3",
        "isb",
        "msr spsel, #1",
        "and sp, x20, #~0xf",
        "movz x3, #0x30, lsl #16",
        "msr cpacr_el1, x3",
        "msr tpidr_el1, xzr",
        // Firmware timer compares must not fire while the AP installs its
        // translation regime, vectors and banked GIC interrupt state.
        "mov x3, #2",
        "msr cntv_ctl_el0, x3",
        "isb",
        "mov x0, x19",
        "mov x1, x22",
        "br x21",
        "2:",
        "wfe",
        "b 2b",
    );
}

/// Enters Scarlet from the standard Linux arm64 Image register contract.
///
/// # Arguments
///
/// * `dtb_paddr` - Physical address passed in x0 by the bootloader.
/// * `el2_mode` - What became of EL2, from `prepare_el1_entry`.
/// * `load_offset` - The image's link address less its physical address.
///
/// # Returns
///
/// This function never returns.
pub extern "C" fn linux_image_entry(dtb_paddr: usize, el2_mode: u64, load_offset: usize) -> ! {
    init_bss();
    #[cfg(all(feature = "hypervisor", not(feature = "limine")))]
    el2::set_mode(el2_mode);
    #[cfg(not(all(feature = "hypervisor", not(feature = "limine"))))]
    let _ = el2_mode;
    validate_dtb(dtb_paddr);

    // SAFETY: validate_dtb checked the fixed header and total size. The Linux
    // boot contract keeps the DTB in accessible system RAM.
    let early_fdt = unsafe { fdt::Fdt::from_ptr(dtb_paddr as *const u8) }
        .unwrap_or_else(|error| panic!("Linux boot FDT parse failed: {:?}", error));
    let kernel_link_start = unsafe { &__KERNEL_SPACE_START as *const usize as usize };
    let kernel_area = kernel_physical_area(load_offset);
    let dtb_area = PhysicalMemoryArea::new(
        dtb_paddr as u64,
        (dtb_paddr as u64)
            .checked_add(early_fdt.total_size() as u64 - 1)
            .expect("Linux boot FDT range overflows"),
    );
    // The validated blob and all boot objects remain reserved until PMM setup.
    let blob =
        unsafe { core::slice::from_raw_parts(dtb_paddr as *const u8, early_fdt.total_size()) };
    let mut memory = FdtMemory::parse(blob, kernel_area, dtb_area)
        .unwrap_or_else(|error| panic!("Linux boot memory map: {}", error));
    let original_initramfs = memory.initramfs;
    let early_framebuffer =
        framebuffer::BootFramebuffer::parse(&early_fdt, kernel_area, dtb_area, original_initramfs);
    let early_uart = prepare_boot_mappings(&early_fdt, &mut memory, early_framebuffer.as_ref())
        .unwrap_or_else(|error| panic!("Linux boot memory map: {}", error));
    let direct_map_regions = memory.direct_map;
    let direct_map_bounds = direct_map_regions
        .bounding_area()
        .expect("Linux boot direct map must not be empty");

    let boot_direct_map = DirectMapWindow::from_offset(SCARLET_HHDM_BASE, direct_map_bounds)
        .expect("invalid Linux boot direct-map window");
    page_table::install(
        boot_direct_map,
        &direct_map_regions,
        kernel_area,
        kernel_link_start,
        dtb_area,
        original_initramfs,
    )
    .unwrap_or_else(|error| panic!("Linux boot page-table setup: {}", error));
    if let Some(uart_paddr) = early_uart {
        crate::arch::aarch64::earlycon::register_linux_boot_pl011(uart_paddr, boot_direct_map);
    }

    init_boot_addressing(
        boot_direct_map,
        PhysAddr::new(kernel_area.start),
        VirtAddr::new(kernel_link_start),
        kernel_area.size(),
    );

    // Formatting and FDT initialization both acquire IRQ/preemption guards.
    // Publish the boot CPU's per-CPU identity before either path can log.
    crate::arch::aarch64::init_arch(0);
    if let Some(fb) = early_framebuffer {
        let vaddr = boot_direct_map
            .phys_to_virt(PhysAddr::new(fb.paddr))
            .expect("early framebuffer is outside the direct map")
            .as_usize();
        crate::earlyfb::init_linux_framebuffer(
            vaddr, fb.width, fb.height, fb.stride, fb.red_low, fb.rotated,
        );
        crate::println!(
            "[linux-boot] framebuffer console active; {}x{} stride={} rotation={}",
            fb.width,
            fb.height,
            fb.stride,
            if fb.rotated { 3 } else { 0 }
        );
    }
    crate::println!(
        "[linux-boot] kernel at {:#x} (physical {:#x}); DTB at {:#x}",
        kernel_link_start,
        kernel_area.start,
        dtb_paddr
    );
    init_fdt(dtb_paddr);
    #[cfg(all(feature = "hypervisor", not(feature = "limine")))]
    el2::init_gic(&early_fdt);

    let fdt_destination_paddr = crate::vm::addr::kernel_virt_to_phys(unsafe {
        &__FDT_RESERVED_START as *const usize as usize
    });
    let relocated_fdt = relocate_fdt(phys_to_virt(fdt_destination_paddr) as *mut u8);
    let relocated_fdt_end = align_up(
        fdt_destination_paddr
            .checked_add(relocated_fdt.size() as u64)
            .expect("relocated FDT range overflows"),
        PAGE_SIZE as u64,
    );
    assert!(
        relocated_fdt_end <= kernel_area.end + 1,
        "relocated FDT exceeds the linker-reserved kernel buffer"
    );
    // FdtMemory excludes the initramfs from every usable region. Keep it in
    // place rather than consuming a second copy in the largest RAM bank.
    let fdt_manager = FdtManager::get_manager();
    let cmdline = fdt_manager
        .get_fdt()
        .and_then(|fdt| fdt.chosen().bootargs());

    #[cfg(scheduler)]
    let cpu_count = smp::initialize(
        fdt_manager
            .get_fdt()
            .expect("relocated FDT must be available"),
        cmdline.unwrap_or(""),
    );
    #[cfg(not(scheduler))]
    let cpu_count = 1;
    let bootinfo = BootInfo::new(
        0,
        cpu_count,
        memory.primary_usable(),
        direct_map_regions,
        memory.initramfs,
        boot_direct_map,
        cmdline,
        DeviceSource::Fdt(fdt_destination_paddr),
        None,
        start_secondary_cpus(cpu_count),
    )
    .with_usable_memory_regions(memory.usable);
    #[cfg(scheduler)]
    let bootinfo = bootinfo.with_probe_secondary_cpus_hook(smp::probe_secondary_cpus);
    crate::arch::init_user_context_from_fdt();

    // SAFETY: The boot CPU owns this static handoff slot. Its stack and the
    // referenced BootInfo remain mapped until start_kernel installs Scarlet's
    // allocator-backed page table.
    unsafe {
        (&raw mut EARLY_BOOTINFO).write(MaybeUninit::new(bootinfo));
        let bootinfo_ptr = (&raw const EARLY_BOOTINFO).cast::<BootInfo>();
        start_kernel(&*bootinfo_ptr)
    }
}

/// The hook that starts the other CPUs, if there are any to start.
fn start_secondary_cpus(cpu_count: usize) -> Option<fn()> {
    #[cfg(scheduler)]
    {
        (cpu_count > 1).then_some(smp::start_secondary_cpus as fn())
    }
    #[cfg(not(scheduler))]
    {
        debug_assert_eq!(cpu_count, 1);
        None
    }
}

fn validate_dtb(dtb_paddr: usize) {
    if dtb_paddr == 0 {
        panic!("Linux arm64 boot protocol supplied a null DTB pointer");
    }
    if dtb_paddr & 7 != 0 {
        panic!("Linux arm64 DTB pointer is not 8-byte aligned");
    }

    // SAFETY: The boot contract guarantees that x0 references an accessible
    // FDT header. Only the fixed header words are read before full parsing.
    let magic = unsafe { (dtb_paddr as *const u32).read_volatile() };
    if u32::from_be(magic) != FDT_MAGIC {
        panic!("Linux arm64 DTB has an invalid magic value");
    }
    let raw_size = unsafe { ((dtb_paddr + 4) as *const u32).read_volatile() };
    let size = u32::from_be(raw_size) as usize;
    if size < 40 || size > MAX_FDT_SIZE {
        panic!("Linux arm64 DTB size is outside the protocol bounds");
    }
}

fn prepare_boot_mappings(
    fdt: &fdt::Fdt<'_>,
    memory: &mut FdtMemory,
    framebuffer: Option<&framebuffer::BootFramebuffer>,
) -> Result<Option<usize>, &'static str> {
    if let Some(fb) = framebuffer {
        memory.reserve(fb.area)?;
        if memory
            .direct_map
            .contains_area_with_attribute(fb.area, MemoryAttribute::Normal)
        {
            memory
                .direct_map
                .retag(fb.area, MemoryAttribute::NonCacheable)?;
        } else {
            memory
                .direct_map
                .insert(fb.area, MemoryAttribute::NonCacheable)?;
        }
    }
    let early_uart = fdt
        .chosen()
        .stdout()
        .filter(is_pl011)
        .and_then(|node| node.reg())
        .and_then(|mut regs| regs.next())
        .map(|region| region.starting_address as usize)
        .or_else(|| {
            fdt.all_nodes()
                .find(is_pl011)
                .and_then(|node| node.reg())
                .and_then(|mut regs| regs.next())
                .map(|region| region.starting_address as usize)
        });
    if let Some(paddr) = early_uart {
        memory.direct_map.insert(
            PhysicalMemoryArea::new(paddr as u64, paddr as u64 + PAGE_SIZE as u64 - 1),
            MemoryAttribute::Device,
        )?;
    }

    Ok(early_uart)
}

/// Where the loader put the image: its link range less `load_offset`.
fn kernel_physical_area(load_offset: usize) -> PhysicalMemoryArea {
    let start = unsafe { &__KERNEL_SPACE_START as *const usize as usize } - load_offset;
    let end_exclusive = unsafe { &__KERNEL_SPACE_END as *const usize as usize } - load_offset;
    PhysicalMemoryArea::new(
        start as u64,
        (end_exclusive as u64)
            .checked_sub(1)
            .expect("linked kernel range is empty"),
    )
}

fn is_pl011(node: &fdt::node::FdtNode<'_, '_>) -> bool {
    node.compatible()
        .map(|compatible| compatible.all().any(|value| value == "arm,pl011"))
        .unwrap_or(false)
}

const fn align_up(value: u64, alignment: u64) -> u64 {
    (value + alignment - 1) & !(alignment - 1)
}
