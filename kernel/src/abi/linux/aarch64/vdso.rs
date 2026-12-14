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

/// The System V hash of `name`.
fn elf_hash(name: &[u8]) -> u32 {
    let mut hash: u32 = 0;
    for &byte in name {
        hash = (hash << 4).wrapping_add(u32::from(byte));
        let high = hash & 0xf000_0000;
        if high != 0 {
            hash ^= high >> 24;
        }
        hash &= !high;
    }
    hash
}

/// The vDSO as an ELF shared object linked at 0.
fn build_image() -> Vec<u8> {
    // SAFETY: the block above: its code's length, then the code at +16.
    let text = unsafe {
        let start = &raw const scarlet_vdso_text_start;
        let length = start.cast::<u32>().read_unaligned() as usize;
        core::slice::from_raw_parts(start.add(16), length)
    };
    let functions = [
        ("__kernel_clock_gettime", CLOCK_GETTIME),
        ("__kernel_gettimeofday", GETTIMEOFDAY),
        ("__kernel_clock_getres", CLOCK_GETRES),
    ];
    const SONAME: &str = "linux-vdso.so.1";
    const VERSION: &str = "LINUX_2.6.39";
    debug_assert_eq!(elf_hash(VERSION.as_bytes()), 0x075f_cb89);

    let mut strings = Vec::from([0u8]);
    let mut string = |name: &str| {
        let at = strings.len() as u32;
        strings.extend_from_slice(name.as_bytes());
        strings.push(0);
        at
    };
    let soname = string(SONAME);
    let version = string(VERSION);
    let names: Vec<u32> = functions.iter().map(|(name, _)| string(name)).collect();
    let symbols = functions.len() + 1;

    let align = |offset: usize, to: usize| offset.next_multiple_of(to);
    let hash = align(64 + 2 * 56, 8);
    let dynsym = align(hash + (2 + 1 + symbols) * 4, 8);
    let dynstr = dynsym + symbols * 24;
    let versym = align(dynstr + strings.len(), 2);
    let verdef = align(versym + symbols * 2, 4);
    let dynamic = align(verdef + 2 * 28, 8);
    let entries: [(u64, u64); 10] = [
        (4, hash as u64),             // DT_HASH
        (5, dynstr as u64),           // DT_STRTAB
        (6, dynsym as u64),           // DT_SYMTAB
        (10, strings.len() as u64),   // DT_STRSZ
        (11, 24),                     // DT_SYMENT
        (14, u64::from(soname)),      // DT_SONAME
        (0x6fff_fff0, versym as u64), // DT_VERSYM
        (0x6fff_fffc, verdef as u64), // DT_VERDEF
        (0x6fff_fffd, 2),             // DT_VERDEFNUM
        (0, 0),                       // DT_NULL
    ];
    let code = align(dynamic + entries.len() * 16, 16);
    let size = code + text.len();

    let mut image = Vec::new();
    image.resize(size, 0u8);
    let put = |image: &mut Vec<u8>, at: usize, bytes: &[u8]| {
        image[at..at + bytes.len()].copy_from_slice(bytes)
    };
    let put16 = |image: &mut Vec<u8>, at: usize, value: u16| put(image, at, &value.to_le_bytes());
    let put32 = |image: &mut Vec<u8>, at: usize, value: u32| put(image, at, &value.to_le_bytes());
    let put64 = |image: &mut Vec<u8>, at: usize, value: u64| put(image, at, &value.to_le_bytes());

    // ELF header: 64-bit, little-endian, ET_DYN, AArch64.
    put(&mut image, 0, &[0x7f, b'E', b'L', b'F', 2, 1, 1]);
    put16(&mut image, 16, 3);
    put16(&mut image, 18, 183);
    put32(&mut image, 20, 1);
    put64(&mut image, 32, 64); // e_phoff
    put16(&mut image, 52, 64); // e_ehsize
    put16(&mut image, 54, 56); // e_phentsize
    put16(&mut image, 56, 2); // e_phnum
    put16(&mut image, 58, 64); // e_shentsize

    // PT_LOAD of the whole image (read, execute), then PT_DYNAMIC.
    for (index, (kind, flags, offset, length, alignment)) in [
        (1u32, 5u32, 0usize, size, PAGE_SIZE),
        (2, 4, dynamic, entries.len() * 16, 8),
    ]
    .into_iter()
    .enumerate()
    {
        let at = 64 + index * 56;
        put32(&mut image, at, kind);
        put32(&mut image, at + 4, flags);
        put64(&mut image, at + 8, offset as u64);
        put64(&mut image, at + 16, offset as u64); // p_vaddr
        put64(&mut image, at + 24, offset as u64); // p_paddr
        put64(&mut image, at + 32, length as u64);
        put64(&mut image, at + 40, length as u64);
        put64(&mut image, at + 48, alignment as u64);
    }

    // One bucket chaining every symbol.
    put32(&mut image, hash, 1);
    put32(&mut image, hash + 4, symbols as u32);
    put32(&mut image, hash + 8, symbols as u32 - 1);
    for index in 1..symbols {
        put32(&mut image, hash + 12 + index * 4, index as u32 - 1);
    }

    // Global functions, defined (any section index but SHN_UNDEF).
    for (index, ((_, offset), name)) in functions.iter().zip(&names).enumerate() {
        let at = dynsym + (index + 1) * 24;
        put32(&mut image, at, *name);
        image[at + 4] = 0x12; // STB_GLOBAL, STT_FUNC
        put16(&mut image, at + 6, 1);
        put64(&mut image, at + 8, (code + offset) as u64);
    }
    put(&mut image, dynstr, &strings);

    // Every symbol is of version 2, LINUX_2.6.39; version 1 names the object.
    for index in 1..symbols {
        put16(&mut image, versym + index * 2, 2);
    }
    for (index, (flags, name, text_name)) in [(1u16, soname, SONAME), (0, version, VERSION)]
        .into_iter()
        .enumerate()
    {
        let at = verdef + index * 28;
        put16(&mut image, at, 1); // vd_version
        put16(&mut image, at + 2, flags);
        put16(&mut image, at + 4, index as u16 + 1); // vd_ndx
        put16(&mut image, at + 6, 1); // vd_cnt
        put32(&mut image, at + 8, elf_hash(text_name.as_bytes()));
        put32(&mut image, at + 12, 20); // vd_aux
        put32(&mut image, at + 16, if index == 0 { 28 } else { 0 }); // vd_next
        put32(&mut image, at + 20, name); // vda_name
    }

    for (index, (tag, value)) in entries.iter().enumerate() {
        put64(&mut image, dynamic + index * 16, *tag);
        put64(&mut image, dynamic + index * 16 + 8, *value);
    }
    put(&mut image, code, text);
    image
}
