//! The Linux vDSO for AArch64 processes.
//!
//! Where the platform lets user code read a counter, every process maps the
//! kernel's time data page ([`crate::time::user_clock`]) and, right above
//! it, this vDSO: an ELF shared object whose `__kernel_clock_gettime` reads
//! the counter and answers the monotonic and real-time clocks without a
//! system call, as Go and musl look it up (`AT_SYSINFO_EHDR`, version
//! `LINUX_2.6.39`). Other clocks, and the other entry points, make the system
//! call.

use crate::{
    abi::vdso::SharedObject,
    environment::PAGE_SIZE,
    mem::page::ContiguousPages,
    sync::Once,
    time::user_clock::{self, offset},
    vm::vmem::VirtualMemoryPermission as Perm,
};
use alloc::vec::Vec;

// The code addresses the time data page one page below its own page.
const _: () = assert!(offset::SEQUENCE == 0 && offset::COUNTER == 8);
const _: () = assert!(offset::MULTIPLIER == 16 && offset::NANOSECONDS == 24);
const _: () = assert!(offset::WALL_OFFSET == 32 && offset::WALL_VALID == 40);

// One block under one global label: Mach-O's linker treats each global label
// as the start of an atom it may move, so the block's end cannot be one. The
// block starts with its code's length (assembler-local labels), then the code
// at +16, whose entry points sit at fixed offsets, the two short ones first.
const CLOCK_GETRES: usize = 0;
const GETTIMEOFDAY: usize = 16;
const CLOCK_GETTIME: usize = 32;

macro_rules! vdso_text {
    ($prefix:literal) => {
        core::arch::global_asm!(concat!(
            ".p2align 4\n",
            ".globl ",
            $prefix,
            "scarlet_vdso_text_start\n",
            $prefix,
            "scarlet_vdso_text_start:\n",
            "    .word 71f - 70f\n",
            ".p2align 4\n",
            "70:\n",
            // +0: int __kernel_clock_getres(clockid_t clock, struct timespec *res)
            "    mov x8, #114\n",
            "    svc #0\n",
            "    ret\n",
            ".p2align 4\n",
            // +16: int __kernel_gettimeofday(struct timeval *tv, struct timezone *tz)
            "    mov x8, #169\n",
            "    svc #0\n",
            "    ret\n",
            ".p2align 4\n",
            // +32: int __kernel_clock_gettime(clockid_t clock, struct timespec *ts)
            "    cmp w0, #1\n", // CLOCK_MONOTONIC
            "    b.eq 1f\n",
            "    cmp w0, #4\n", // CLOCK_MONOTONIC_RAW
            "    b.eq 1f\n",
            "    cmp w0, #6\n", // CLOCK_MONOTONIC_COARSE
            "    b.eq 1f\n",
            "    cmp w0, #7\n", // CLOCK_BOOTTIME
            "    b.eq 1f\n",
            "    cmp w0, #0\n", // CLOCK_REALTIME
            "    b.eq 2f\n",
            "    cmp w0, #5\n", // CLOCK_REALTIME_COARSE
            "    b.eq 2f\n",
            "9:  mov x8, #113\n", // clock_gettime
            "    svc #0\n",
            "    ret\n",
            "1:  mov x5, #0\n",
            "    b 3f\n",
            "2:  mov x5, #1\n",
            "3:  adr x9, .\n",
            "    and x9, x9, #0xfffffffffffff000\n",
            "    sub x9, x9, #0x1000\n",
            "4:  ldar w10, [x9]\n",
            "    tbnz w10, #0, 4b\n",
            "    isb\n",
            "    mrs x11, cntvct_el0\n",
            "    ldp x12, x13, [x9, #8]\n",  // counter, multiplier
            "    ldp x14, x15, [x9, #24]\n", // nanoseconds, wall offset
            "    ldr w16, [x9, #40]\n",      // wall valid
            "    dmb ishld\n",
            "    ldr w17, [x9]\n",
            "    cmp w17, w10\n",
            "    b.ne 4b\n",
            // Without a wall clock the kernel answers REALTIME itself.
            "    cbz x5, 5f\n",
            "    cbz w16, 9b\n",
            "5:  sub x11, x11, x12\n",
            "    mul x2, x11, x13\n",
            "    umulh x3, x11, x13\n",
            "    extr x2, x3, x2, #32\n",
            "    add x2, x2, x14\n",
            // The kernel's clock counts whole microseconds.
            "    mov x3, #1000\n",
            "    udiv x4, x2, x3\n",
            "    mul x2, x4, x3\n",
            "    cbz x5, 6f\n",
            "    add x2, x2, x15\n",
            "6:  mov x3, #0xca00\n",
            "    movk x3, #0x3b9a, lsl #16\n",
            "    udiv x4, x2, x3\n",
            "    msub x6, x4, x3, x2\n",
            "    stp x4, x6, [x1]\n",
            "    mov x0, #0\n",
            "    ret\n",
            "71:\n",
        ));
    };
}

#[cfg(target_vendor = "apple")]
vdso_text!("_");
#[cfg(not(target_vendor = "apple"))]
vdso_text!("");

unsafe extern "C" {
    static scarlet_vdso_text_start: u8;
}

/// The vDSO image's page, shared by every process.
struct Image(ContiguousPages);

// Written once, before it is shared.
unsafe impl Send for Image {}
unsafe impl Sync for Image {}

static IMAGE: Once<Option<Image>> = Once::new();

/// Map the time data page and the vDSO into `vm`, and return the address of
/// the vDSO's ELF header, where the platform offers a user-readable counter.
pub(super) fn map_into(
    vm: &crate::vm::manager::VirtualMemoryManager,
) -> Result<Option<usize>, &'static str> {
    let Some(data) = user_clock::data_page() else {
        return Ok(None);
    };
    let Some(image) = IMAGE
        .call_once(|| {
            let image = build_image();
            if image.len() > PAGE_SIZE {
                return None;
            }
            let page = ContiguousPages::new(1)?;
            let alias = crate::vm::addr::phys_to_virt(page.as_paddr());
            // SAFETY: a fresh page, not yet shared.
            unsafe {
                core::ptr::copy_nonoverlapping(image.as_ptr(), alias as *mut u8, image.len())
            };
            crate::arch::sync_icache_for_execution(alias, image.len());
            Some(Image(page))
        })
        .as_ref()
    else {
        return Ok(None);
    };
    let user = Perm::User as usize;
    let base = vm.map_shared_physical_pages(&[
        (data, Perm::Read as usize | user),
        (
            image.0.as_paddr(),
            Perm::Read as usize | Perm::Execute as usize | user,
        ),
    ])?;
    Ok(Some(base + PAGE_SIZE))
}

/// The vDSO as an ELF shared object linked at 0.
fn build_image() -> Vec<u8> {
    // SAFETY: the block above: its code's length, then the code at +16.
    let text = unsafe {
        let start = &raw const scarlet_vdso_text_start;
        let length = start.cast::<u32>().read_unaligned() as usize;
        core::slice::from_raw_parts(start.add(16), length)
    };
    const EM_AARCH64: u16 = 183;
    SharedObject {
        soname: "linux-vdso.so.1",
        version: Some("LINUX_2.6.39"),
        functions: &[
            ("__kernel_clock_gettime", CLOCK_GETTIME),
            ("__kernel_gettimeofday", GETTIMEOFDAY),
            ("__kernel_clock_getres", CLOCK_GETRES),
        ],
        text,
        separate_text: false,
    }
    .build(EM_AARCH64)
    .bytes
}
