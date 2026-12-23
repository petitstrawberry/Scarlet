//! Starts every hart, sends each an interrupt, fences them, and stops them.
//!
//! Run it as `ushv -s 4 smp_test`; it prints `SMP test passed` and shuts down.

#![no_std]
#![no_main]

use core::arch::{asm, naked_asm};
use core::sync::atomic::{AtomicUsize, Ordering::SeqCst};

const LEGACY_PUTCHAR: usize = 0x01;
const IPI: usize = 0x735049;
const RFENCE: usize = 0x52464e43;
const HSM: usize = 0x48534d;
const SRST: usize = 0x53525354;

const HART_START: usize = 0;
const HART_STOP: usize = 1;
const HART_STATUS: usize = 2;

const STARTED: usize = 0;
const STOPPED: usize = 1;

const INVALID_PARAM: isize = -3;
const ALREADY_AVAILABLE: isize = -6;

const SOFTWARE_INTERRUPT: usize = 1 << 1;

/// What each hart gets as its opaque value, which is different for each.
const OPAQUE: usize = 0x1000;
const STACK_SIZE: usize = 16 * 1024;
const MAX_HARTS: usize = 32;

/// The harts that run, and those that got their interrupt.
static RUNNING: AtomicUsize = AtomicUsize::new(0);
static INTERRUPTED: AtomicUsize = AtomicUsize::new(0);

#[repr(align(16))]
struct Stacks(#[allow(dead_code)] [[u8; STACK_SIZE]; MAX_HARTS]);

static mut STACKS: Stacks = Stacks([[0; STACK_SIZE]; MAX_HARTS]);

fn sbi(extension: usize, function: usize, arguments: [usize; 3]) -> Result<usize, isize> {
    let error: isize;
    let value: usize;
    // SAFETY: the calls below do not change this hart's memory.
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

fn shut_down() -> ! {
    let _ = sbi(SRST, 0, [0; 3]);
    loop {
        core::hint::spin_loop();
    }
}

fn check(condition: bool, what: &str) {
    if !condition {
        print("SMP test failed: ");
        print(what);
        print("\n");
        shut_down();
    }
}

/// Wait for up to ten seconds or so.
fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let now = || {
        let time: u64;
        // SAFETY: this only reads the clock.
        unsafe { asm!("rdtime {}", out(reg) time) };
        time
    };
    let start = now();
    while !condition() {
        check(now() - start < 100_000_000, what);
        core::hint::spin_loop();
    }
}

/// Each hart starts here, with its ID in a0.
#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.init")]
unsafe extern "C" fn _start() -> ! {
    naked_asm!(
        "la sp, {stacks}",
        "li t0, {stack_size}",
        "addi t1, a0, 1",
        "mul t0, t0, t1",
        "add sp, sp, t0",
        "beqz a0, {main}",
        "j {secondary}",
        stacks = sym STACKS,
        stack_size = const STACK_SIZE,
        main = sym main,
        secondary = sym secondary,
    )
}

extern "C" fn main() -> ! {
    print("SMP test start\n");
    check(
        sbi(HSM, HART_STATUS, [0; 3]) == Ok(STARTED),
        "hart 0 is not started",
    );

    let start = _start as *const () as usize;
    let mut harts = 1;
    while harts < MAX_HARTS {
        match sbi(HSM, HART_START, [harts, start, OPAQUE + harts]) {
            Ok(_) => harts += 1,
            // There is no such hart.
            Err(INVALID_PARAM) => break,
            Err(_) => check(false, "cannot start a hart"),
        }
    }
    let others = (1 << harts) - 2;
    wait_for("not all harts have started", || {
        RUNNING.load(SeqCst) == others
    });
    if harts > 1 {
        check(
            sbi(HSM, HART_START, [1, start, 0]) == Err(ALREADY_AVAILABLE),
            "a hart has started twice",
        );
    }

    check(
        sbi(RFENCE, 0, [others, 0, 0]).is_ok(),
        "cannot fence instructions",
    );
    check(
        sbi(RFENCE, 1, [0, usize::MAX, 0]).is_ok(),
        "cannot fence translations",
    );

    check(
        sbi(IPI, 0, [others, 0, 0]).is_ok(),
        "cannot send interrupts",
    );
    wait_for("not all harts got an interrupt", || {
        INTERRUPTED.load(SeqCst) == others
    });

    for hart in 1..harts {
        wait_for("a hart has not stopped", || {
            sbi(HSM, HART_STATUS, [hart, 0, 0]) == Ok(STOPPED)
        });
    }
    print("Harts: ");
    if harts >= 10 {
        print_digit(harts / 10);
    }
    print_digit(harts % 10);
    print("\nSMP test passed\n");
    shut_down()
}

fn print_digit(digit: usize) {
    let _ = sbi(LEGACY_PUTCHAR, 0, [digit + usize::from(b'0'), 0, 0]);
}

extern "C" fn secondary(hart: usize, opaque: usize) -> ! {
    check(opaque == OPAQUE + hart, "a hart got the wrong opaque value");
    // SAFETY: the interrupt only ends the wait, as sstatus.SIE is off.
    unsafe { asm!("csrw sie, {}", in(reg) SOFTWARE_INTERRUPT) };
    RUNNING.fetch_or(1 << hart, SeqCst);
    loop {
        let pending: usize;
        // SAFETY: as above.
        unsafe { asm!("wfi", "csrr {}, sip", out(reg) pending) };
        if pending & SOFTWARE_INTERRUPT != 0 {
            break;
        }
    }
    // SAFETY: this acknowledges the interrupt.
    unsafe { asm!("csrc sip, {}", in(reg) SOFTWARE_INTERRUPT) };
    INTERRUPTED.fetch_or(1 << hart, SeqCst);
    let _ = sbi(HSM, HART_STOP, [0; 3]);
    check(false, "a stopped hart goes on");
    shut_down()
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    shut_down()
}
