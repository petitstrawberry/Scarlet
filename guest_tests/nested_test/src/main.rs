//! Is a hypervisor itself: runs a guest, and handles its exits.
//!
//! Run it as `ushv nested_test`; it prints `Nested test passed` and shuts down. It
//! also runs without a hypervisor, on a hart that has the hypervisor extension.

#![no_std]
#![no_main]

use core::arch::{asm, global_asm, naked_asm};
use core::ptr::addr_of_mut;

const LEGACY_PUTCHAR: usize = 0x01;
const BASE: usize = 0x10;
const TIME: usize = 0x54494d45;
const SRST: usize = 0x53525354;
const NACL: usize = 0x4e41434c;

const PROBE_EXTENSION: usize = 3;
const SET_SHARED_MEMORY: usize = 1;
const SYNC_CSR: usize = 2;
const SYNC_HFENCE: usize = 3;
const SYNC_SRET: usize = 4;

const ILLEGAL_INSTRUCTION: usize = 2;
const ECALL_FROM_VS: usize = 10;
const LOAD_GUEST_PAGE_FAULT: usize = 21;
const VIRTUAL_INSTRUCTION: usize = 22;
const STORE_GUEST_PAGE_FAULT: usize = 23;
const INTERRUPT: usize = 1 << 63;
const TIMER_INTERRUPT: usize = INTERRUPT | 5;
const SOFTWARE_INTERRUPT: usize = INTERRUPT | 1;

const SSTATUS_SPP: usize = 1 << 8;
const SSTATUS_FS: usize = 0b11 << 13;
const SSTATUS_FS_CLEAN: usize = 0b10 << 13;
const HSTATUS_SPV: usize = 1 << 7;
const HSTATUS_SPVP: usize = 1 << 8;
const HSTATUS_VTW: usize = 1 << 21;
const SIE_STIE: usize = 1 << 5;
const VSSI: usize = 1 << 2;

const SV39: usize = 8 << 60;

/// The guest has all memory at its own address, and `DATA` at this one, which the
/// host maps when the guest accesses it.
const DATA: usize = 0x1000_0000;
const PAGE: usize = 4096;

/// Where the guest has a device of the host, an NS16550A.
const DEVICE: usize = DATA + PAGE;
const UART: usize = 0x1000_0000;
const UART_LINE_STATUS: usize = 5;
const UART_IDLE: usize = 0x60;

const VALID: usize = 1 << 0;
const READ: usize = 1 << 1;
const WRITE: usize = 1 << 2;
const EXECUTE: usize = 1 << 3;
const USER: usize = 1 << 4;
const ACCESSED: usize = 1 << 6;
const DIRTY: usize = 1 << 7;

const STACK_SIZE: usize = 16 * 1024;

#[repr(align(16))]
struct Stacks(#[allow(dead_code)] [[u8; STACK_SIZE]; 2]);

static mut STACKS: Stacks = Stacks([[0; STACK_SIZE]; 2]);

#[repr(align(16384))]
struct Table<const N: usize>([usize; N]);

static mut ROOT: Table<2048> = Table([0; 2048]);
static mut MIDDLE: Table<512> = Table([0; 512]);
static mut LEAVES: Table<512> = Table([0; 512]);
static mut GUEST_ROOT: Table<512> = Table([0; 512]);
static mut PAGES: Table<1024> = Table([0; 1024]);
static mut SHARED: Table<1536> = Table([0; 1536]);

macro_rules! read {
    ($csr:literal) => {{
        let value: usize;
        // SAFETY: reading the CSRs below has no side effects.
        unsafe { asm!(concat!("csrr {}, ", $csr), out(reg) value) };
        value
    }};
}

macro_rules! write {
    ($csr:literal, $value:expr) => {{
        let value: usize = $value;
        // SAFETY: the values are for a guest that this program contains.
        unsafe { asm!(concat!("csrw ", $csr, ", {}"), in(reg) value) }
    }};
}

fn sbi(extension: usize, function: usize, arguments: [usize; 3]) -> Result<usize, isize> {
    let error: isize;
    let value: usize;
    // SAFETY: the calls below change no memory but SHARED, which is only accessed
    // through volatile accesses.
    unsafe {
        asm!(
            "ecall",
            in("a7") extension,
            in("a6") function,
            inlateout("a0") arguments[0] => error,
            inlateout("a1") arguments[1] => value,
            in("a2") arguments[2],
        );
    }
    if error == 0 { Ok(value) } else { Err(error) }
}

fn print(text: &str) {
    for byte in text.bytes() {
        let _ = sbi(LEGACY_PUTCHAR, 0, [byte.into(), 0, 0]);
    }
}

fn print_hex(value: usize) {
    print("0x");
    for shift in (0..16).rev() {
        let digit = (value >> (shift * 4) & 0xf) as u32;
        let digit = char::from_digit(digit, 16).unwrap_or('?');
        print(digit.encode_utf8(&mut [0; 4]));
    }
}

fn shut_down() -> ! {
    let _ = sbi(SRST, 0, [0; 3]);
    loop {
        core::hint::spin_loop();
    }
}

fn check_equal(actual: usize, expected: usize, what: &str) {
    if actual != expected {
        print("Nested test failed: ");
        print(what);
        print(" is ");
        print_hex(actual);
        print(", not ");
        print_hex(expected);
        print("\n");
        shut_down();
    }
}

/// The registers of the guest, and what the host keeps while it runs. The assembly
/// below knows the layout.
#[repr(C)]
struct Guest {
    registers: [usize; 32],
    host: [usize; 14],
    pc: usize,
    sstatus: usize,
    /// Enter it with the nested acceleration extension.
    accelerated: usize,
}

global_asm!(
    r#"
    .globl enter
    .align 2
enter:
    sd ra, 256(a0)
    sd sp, 264(a0)
    sd s0, 272(a0)
    sd s1, 280(a0)
    sd s2, 288(a0)
    sd s3, 296(a0)
    sd s4, 304(a0)
    sd s5, 312(a0)
    sd s6, 320(a0)
    sd s7, 328(a0)
    sd s8, 336(a0)
    sd s9, 344(a0)
    sd s10, 352(a0)
    sd s11, 360(a0)
    csrw sscratch, a0
    lla t0, 1f
    csrw stvec, t0
    ld t0, 368(a0)
    csrw sepc, t0
    ld t0, 376(a0)
    csrrw t0, sstatus, t0
    sd t0, 376(a0)
    ld t0, 384(a0)
    bnez t0, 2f
    .irp n, 1,2,3,4,5,6,7,8,9,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    ld x\n, \n*8(a0)
    .endr
    ld a0, 80(a0)
    sret
2:
    li a7, {nacl}
    li a6, {sync_sret}
    ecall
    // It does not return if it succeeds.
    unimp
    .align 2
unexpected_trap:
    j {report_trap}
    .align 2
1:
    csrrw a0, sscratch, a0
    .irp n, 1,2,3,4,5,6,7,8,9,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    sd x\n, \n*8(a0)
    .endr
    csrr t0, sscratch
    sd t0, 80(a0)
    ld t0, 376(a0)
    csrrw t0, sstatus, t0
    sd t0, 376(a0)
    csrr t0, sepc
    sd t0, 368(a0)
    lla t0, unexpected_trap
    csrw stvec, t0
    ld ra, 256(a0)
    ld sp, 264(a0)
    ld s0, 272(a0)
    ld s1, 280(a0)
    ld s2, 288(a0)
    ld s3, 296(a0)
    ld s4, 304(a0)
    ld s5, 312(a0)
    ld s6, 320(a0)
    ld s7, 328(a0)
    ld s8, 336(a0)
    ld s9, 344(a0)
    ld s10, 352(a0)
    ld s11, 360(a0)
    ret
"#,
    nacl = const NACL,
    sync_sret = const SYNC_SRET,
    report_trap = sym report_trap,
);

unsafe extern "C" {
    fn enter(guest: *mut Guest);
}

const HSTATUS_IN_GUEST: usize = HSTATUS_SPV | HSTATUS_SPVP | HSTATUS_VTW;

impl Guest {
    /// Run the guest until its next exit, and return the cause.
    fn run(&mut self) -> usize {
        let accelerated = self.accelerated != 0;
        self.sstatus = read!("sstatus") & !SSTATUS_FS | SSTATUS_SPP | SSTATUS_FS_CLEAN;
        if accelerated {
            shared::write(shared::AUTOSWAP_FLAGS, 1);
            shared::write(shared::AUTOSWAP_HSTATUS, HSTATUS_IN_GUEST);
            for (index, register) in self.registers.iter().enumerate() {
                shared::write(shared::REGISTERS + index, *register);
            }
        } else {
            write!("hstatus", HSTATUS_IN_GUEST);
        }
        // SAFETY: the guest has its own stack, and shares only what is meant to be.
        unsafe { enter(self) };
        let hstatus = if accelerated {
            let hstatus = shared::read(shared::AUTOSWAP_HSTATUS);
            check_equal(read!("hstatus") & HSTATUS_SPV, 0, "the host's hstatus.SPV");
            hstatus
        } else {
            read!("hstatus")
        };
        check_equal(hstatus & HSTATUS_SPV, HSTATUS_SPV, "hstatus.SPV");
        read!("scause")
    }

    /// Run the guest until it calls, and check the call. It goes on after that.
    fn run_to_call(&mut self, expected: usize) {
        let cause = self.run();
        self.expect_call(cause, expected);
    }

    fn expect_call(&mut self, cause: usize, expected: usize) {
        if cause != ECALL_FROM_VS {
            print("stval ");
            print_hex(read!("stval"));
            print(" sepc ");
            print_hex(self.pc);
            print("\n");
        }
        check_equal(cause, ECALL_FROM_VS, "the cause of a call");
        check_equal(self.registers[10], expected, "the argument of a call");
        self.pc += 4;
    }
}

/// The memory shared with the nested acceleration extension.
mod shared {
    pub const REGISTERS: usize = 0;
    pub const AUTOSWAP_FLAGS: usize = 0x200 / 8;
    pub const AUTOSWAP_HSTATUS: usize = 0x208 / 8;
    pub const FENCES: usize = 0x800 / 8;
    pub const DIRTY: usize = 0xf80 / 8;

    pub fn address() -> usize {
        &raw const super::SHARED as usize
    }

    pub fn read(index: usize) -> usize {
        // SAFETY: the callers use indices within the memory.
        unsafe { (address() as *const usize).add(index).read_volatile() }
    }

    pub fn write(index: usize, value: usize) {
        // SAFETY: as above.
        unsafe { (address() as *mut usize).add(index).write_volatile(value) }
    }

    fn csr_index(csr: usize) -> usize {
        (csr & 0xc00) >> 2 | csr & 0xff
    }

    pub fn read_csr(csr: usize) -> usize {
        read(0x1000 / 8 + csr_index(csr))
    }

    /// Have a CSR change at the next synchronization.
    pub fn write_csr(csr: usize, value: usize) {
        let index = csr_index(csr);
        write(0x1000 / 8 + index, value);
        let dirty = DIRTY + index / 64;
        write(dirty, read(dirty) | 1 << (index % 64));
    }
}

fn leaf(address: usize, flags: usize) -> usize {
    address >> 2 | VALID | READ | ACCESSED | flags
}

fn page(index: usize) -> *mut usize {
    // SAFETY: the callers use indices of the two pages.
    unsafe { addr_of_mut!(PAGES).cast::<usize>().add(index * PAGE / 8) }
}

/// Set the entry for the guest's page at `DATA` or a later one. The caller has to
/// fence.
fn set_entry(index: usize, entry: usize) {
    // SAFETY: only the hart accesses the table besides.
    unsafe {
        let entries = addr_of_mut!(LEAVES).cast::<usize>();
        entries.add(index).write_volatile(entry);
    }
}

/// Map the guest's page at `DATA`. The caller has to fence.
fn map_data(page: *mut usize, flags: usize) {
    set_entry(0, leaf(page as usize, USER | flags));
}

fn build_tables() {
    let gigapage = 1 << 30;
    // SAFETY: as above.
    unsafe {
        let root = addr_of_mut!(ROOT).cast::<usize>();
        root.write_volatile(addr_of_mut!(MIDDLE) as usize >> 2 | VALID);
        root.add(2)
            .write_volatile(leaf(2 * gigapage, USER | WRITE | EXECUTE | DIRTY));
        addr_of_mut!(MIDDLE)
            .cast::<usize>()
            .add(DATA >> 21)
            .write_volatile(addr_of_mut!(LEAVES) as usize >> 2 | VALID);
        let guest_root = addr_of_mut!(GUEST_ROOT).cast::<usize>();
        guest_root.write_volatile(leaf(0, WRITE | DIRTY));
        guest_root
            .add(2)
            .write_volatile(leaf(2 * gigapage, WRITE | EXECUTE | DIRTY));
    }
}

/// `hfence.gvma` for one guest-physical address.
fn fence_address(address: usize) {
    // SAFETY: a fence is always sound.
    unsafe { asm!(".insn r 0x73, 0, 0x31, x0, {}, x0", in(reg) address >> 2) };
}

fn fence_everything() {
    // SAFETY: a fence is always sound.
    unsafe {
        asm!(".insn r 0x73, 0, 0x31, x0, x0, x0"); // hfence.gvma
        asm!(".insn r 0x73, 0, 0x11, x0, x0, x0"); // hfence.vvma
    }
}

/// Load a value of the guest with `hlv.d`. `Err` is the cause of the trap.
fn load_from_guest(address: usize) -> Result<usize, usize> {
    let value;
    let failed: usize;
    // As the guest's supervisor.
    let hstatus = read!("hstatus");
    write!("hstatus", hstatus | HSTATUS_SPVP);
    // SAFETY: a fault goes to the label, and nothing else can happen: interrupts
    // are off.
    unsafe {
        asm!(
            "li {failed}, 1",
            "lla {old}, 2f",
            "csrrw {old}, stvec, {old}",
            ".insn r 0x73, 0x4, 0x36, {value}, {address}, x0",
            "li {failed}, 0",
            ".align 2",
            "2: csrw stvec, {old}",
            failed = out(reg) failed,
            old = out(reg) _,
            value = out(reg) value,
            address = in(reg) address,
        );
    }
    write!("hstatus", hstatus);
    if failed == 0 {
        Ok(value)
    } else {
        Err(read!("scause"))
    }
}

/// Starts with the hart's ID in a0.
#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.init")]
unsafe extern "C" fn _start() -> ! {
    naked_asm!(
        "la sp, {stacks}",
        "li t0, {stack_size}",
        "add sp, sp, t0",
        "la t0, unexpected_trap",
        "csrw stvec, t0",
        "j {main}",
        stacks = sym STACKS,
        stack_size = const STACK_SIZE,
        main = sym main,
    )
}

extern "C" fn report_trap() -> ! {
    print("Nested test failed: unexpected trap ");
    print_hex(read!("scause"));
    print(" at ");
    print_hex(read!("sepc"));
    print("\n");
    shut_down();
}

extern "C" fn main() -> ! {
    print("Nested test start\n");
    build_tables();
    run_guest(false);
    print("The guest works\n");
    if sbi(BASE, PROBE_EXTENSION, [NACL, 0, 0]).is_ok_and(|value| value != 0) {
        let address = shared::address();
        check_equal(
            sbi(NACL, SET_SHARED_MEMORY, [address + 8, 0, 0]).unwrap_err() as usize,
            -3isize as usize,
            "the error for a wrong address",
        );
        check_equal(
            sbi(NACL, SYNC_CSR, [usize::MAX, 0, 0]).unwrap_err() as usize,
            -9isize as usize,
            "the error without shared memory",
        );
        for feature in 0..4 {
            check_equal(
                sbi(NACL, 0, [feature, 0, 0]).unwrap_or(0),
                1,
                "a feature of the acceleration",
            );
        }
        let result = sbi(NACL, SET_SHARED_MEMORY, [address, 0, 0]);
        check_equal(result.is_ok().into(), 1, "sharing memory");
        run_guest(true);
        print("The guest works with acceleration\n");
    }
    print("Nested test passed\n");
    shut_down();
}

/// Have the guest see new values in `hvip` and the like.
fn write_hvip(accelerated: bool, value: usize) {
    if accelerated {
        shared::write_csr(0x645, value);
    } else {
        write!("hvip", value);
    }
}

fn run_guest(accelerated: bool) {
    // SAFETY: the guest is not running.
    let stack = unsafe { addr_of_mut!(STACKS).cast::<u8>().add(2 * STACK_SIZE) };
    let mut registers = [0; 32];
    registers[2] = stack as usize;
    let mut guest = Guest {
        registers,
        host: [0; 14],
        pc: guest_main as *const () as usize,
        sstatus: 0,
        accelerated: accelerated.into(),
    };

    set_entry(0, 0);
    set_entry(1, leaf(UART, USER | WRITE | DIRTY));
    write!("hstatus", 0);
    write!("hgatp", SV39 | 1 << 44 | &raw const ROOT as usize >> 12);
    check_equal(read!("hgatp") >> 60, 8, "the mode of hgatp");
    write!("hedeleg", 1 << ILLEGAL_INSTRUCTION);
    check_equal(read!("hedeleg"), 1 << ILLEGAL_INSTRUCTION, "hedeleg");
    write!("hideleg", VSSI);
    write!("hvip", 0);
    write!("vsatp", 0);
    write!("vsstatus", 0);
    write!("vsie", 0);
    write!("hcounteren", 0b10);
    const AHEAD: usize = 1 << 50;
    write!("htimedelta", AHEAD);
    fence_everything();

    guest.run_to_call(1);
    if accelerated {
        let vstvec = shared::read_csr(0x205);
        check_equal(vstvec, guest_trap as *const () as usize, "vstvec");
        check_equal(vstvec, read!("vstvec"), "vstvec");
    }

    // The page is not there yet.
    let place = DATA + 8;
    check_equal(guest.run(), LOAD_GUEST_PAGE_FAULT, "the cause of a load");
    check_equal(read!("htval") << 2, place, "the address of a load");
    check_equal(read!("stval"), place, "stval of a load");
    check_equal(
        load_from_guest(place).unwrap_err(),
        LOAD_GUEST_PAGE_FAULT,
        "the cause of hlv.d",
    );
    check_equal(read!("htval") << 2, place, "the address of hlv.d");
    for (index, value) in [(0, 0x1111), (1, 0x2222)] {
        // SAFETY: the pages are only accessed here and by the guest.
        unsafe { page(index).add(1).write_volatile(value) };
    }
    map_data(page(0), 0);
    fence_address(DATA);
    guest.run_to_call(0x1111);
    check_equal(load_from_guest(place).unwrap_or(0), 0x1111, "hlv.d");

    // It is read-only.
    check_equal(guest.run(), STORE_GUEST_PAGE_FAULT, "the cause of a store");
    check_equal(read!("htval") << 2, place, "the address of a store");
    map_data(page(0), WRITE | DIRTY);
    fence_address(DATA);
    guest.run_to_call(2);
    // SAFETY: as above.
    let value = unsafe { page(0).add(1).read_volatile() };
    check_equal(value, 0x3333, "the value that the guest stored");

    // Another page takes its place.
    map_data(page(1), 0);
    if accelerated {
        // One 4 KiB page, for all VMIDs.
        shared::write(shared::FENCES + 4, 1 << 63);
        shared::write(shared::FENCES + 5, DATA >> 12);
        shared::write(shared::FENCES + 7, 1);
        check_equal(
            sbi(NACL, SYNC_HFENCE, [1, 0, 0]).is_ok().into(),
            1,
            "fencing",
        );
        check_equal(shared::read(shared::FENCES + 4) >> 63, 0, "a pending fence");
    } else {
        fence_address(DATA);
    }
    guest.run_to_call(0x2222);

    guest.run_to_call(UART_IDLE);

    // Which registers the host has to save.
    guest.run_to_call(7);
    check_equal(guest.sstatus & SSTATUS_FS, SSTATUS_FS, "sstatus.FS");

    // The guest handles what is delegated to it.
    guest.run_to_call(ILLEGAL_INSTRUCTION);
    guest.run_to_call(3);
    write_hvip(accelerated, VSSI);
    guest.run_to_call(SOFTWARE_INTERRUPT);
    check_equal(
        guest.run(),
        VIRTUAL_INSTRUCTION,
        "the cause of reading hgatp",
    );
    check_equal(read!("stval") >> 20, 0x680, "the instruction reading hgatp");
    check_equal(read!("hvip"), 0, "hvip after the guest cleared it");
    if accelerated {
        check_equal(shared::read_csr(0x645), 0, "the shared hvip");
    }
    guest.pc += 4;
    check_equal(guest.run(), VIRTUAL_INSTRUCTION, "the cause of waiting");
    check_equal(read!("stval"), 0x1050_0073, "the instruction that waits");
    guest.pc += 4;

    // The clocks differ.
    let cause = guest.run();
    let time = guest.registers[11];
    guest.expect_call(cause, 4);
    let difference = read!("time").wrapping_add(AHEAD).wrapping_sub(time);
    check_equal(
        difference >> 32,
        0,
        "the high part of the clock's difference",
    );

    // Get the hart back from a guest that does not call.
    let deadline = read!("time") + 100_000;
    let _ = sbi(TIME, 0, [deadline, 0, 0]);
    write!("sie", SIE_STIE);
    check_equal(guest.run(), TIMER_INTERRUPT, "the cause of the timer");
    write!("sie", 0);
    let _ = sbi(TIME, 0, [usize::MAX, 0, 0]);
    guest.registers[10] = 0;

    // With the guest's own translation.
    guest.run_to_call(5);
    check_equal(read!("vsatp") >> 60, 8, "the mode of vsatp");
    guest.run_to_call(0x2222);
    check_equal(
        load_from_guest(place).unwrap_or(0),
        0x2222,
        "hlv.d with vsatp",
    );

    const ROUNDS: usize = 10_000;
    let start = read!("time");
    for _ in 0..ROUNDS {
        guest.run_to_call(6);
    }
    print("Time for 10000 exits: ");
    print_hex(read!("time") - start);
    print("\n");
}

fn call(argument: usize, other: usize) -> usize {
    let result;
    // SAFETY: the host changes nothing but the result.
    unsafe { asm!("ecall", inlateout("a0") argument => result, in("a1") other) };
    result
}

// The guest's handler: tells the host about the cause, and continues after the
// instruction. Uses only registers that its code gives up.
global_asm!(
    r#"
    .globl guest_trap
    .align 2
guest_trap:
    csrr a0, scause
    ecall
    bltz a0, 1f
    csrr t0, sepc
    addi t0, t0, 4
    csrw sepc, t0
    sret
1:
    csrci sip, 2
    sret
"#
);

unsafe extern "C" {
    fn guest_trap();
}

extern "C" fn guest_main() -> ! {
    write!("stvec", guest_trap as *const () as usize);
    call(1, 0);

    let place = (DATA + 8) as *mut usize;
    // SAFETY: the host maps the page.
    call(unsafe { place.read_volatile() }, 0);
    unsafe {
        place.write_volatile(0x3333);
        call(2, 0);
        call(place.read_volatile(), 0);
        let status = (DEVICE + UART_LINE_STATUS) as *const u8;
        call(usize::from(status.read_volatile()) & UART_IDLE, 0);
        // Use a floating-point register, and tell only the host.
        asm!(
            "csrs sstatus, {dirty}",
            "fmv.d.x f0, zero",
            "csrc sstatus, {initial}",
            dirty = in(reg) SSTATUS_FS,
            initial = in(reg) SSTATUS_FS ^ SSTATUS_FS_CLEAN,
            out("f0") _,
        );
        call(7, 0);
        asm!(".4byte 0", out("a0") _, out("t0") _);
    }
    write!("sie", 1 << 1);
    write!("sstatus", 1 << 1);
    // SAFETY: the trap handler gives everything back but these registers.
    unsafe {
        // The interrupt comes when this returns.
        asm!("ecall", "nop", inlateout("a0") 3usize => _, out("t0") _);
        // hgatp is not the guest's.
        asm!("csrr {}, 0x680", out(reg) _);
        asm!("wfi");
    }
    call(4, read!("time"));
    // SAFETY: the host changes the register to end this.
    unsafe { asm!("1: bnez a0, 1b", inlateout("a0") 1usize => _) };

    write!("satp", SV39 | &raw const GUEST_ROOT as usize >> 12);
    // SAFETY: the table has all memory at its own address.
    unsafe {
        asm!("sfence.vma");
        call(5, 0);
        call(place.read_volatile(), 0);
    }
    loop {
        call(6, 0);
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    print("Nested test failed: panic\n");
    shut_down();
}
