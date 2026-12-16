//! Early console driver for RISC-V64 architecture.
//!
//! The backend is selected by the boot BSP before the first kernel print. The
//! default is the SBI debug console. BSPs that own an NS16550-compatible UART
//! (for example QEMU `virt` UART0 at `0x10000000`) can call
//! [`select_ns16550`] after initializing the UART registers. After the runtime
//! direct map is installed, [`relocate_direct_map`] moves the MMIO base to the
//! high direct-map alias.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::arch::instruction::sbi::sbi_debug_console_write_byte;
use crate::mem::address::PhysAddr;
use crate::vm::direct_map::DirectMapWindow;

#[repr(usize)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum EarlyBackend {
    SbiDebugConsole = 0,
    Ns16550 = 1,
}

impl EarlyBackend {
    fn from_raw(value: usize) -> Self {
        match value {
            1 => Self::Ns16550,
            _ => Self::SbiDebugConsole,
        }
    }
}

static BACKEND: AtomicUsize = AtomicUsize::new(EarlyBackend::SbiDebugConsole as usize);
static UART_PADDR: AtomicUsize = AtomicUsize::new(0);
static UART_VADDR: AtomicUsize = AtomicUsize::new(0);

const UART_THR: usize = 0;
const UART_LSR: usize = 5;
const UART_LSR_THRE: u8 = 0x20;

/// Select the SBI debug-console backend.
///
/// This is the default and remains available when no MMIO UART is described
/// by the BSP.
pub fn select_sbi_debug_console() {
    BACKEND.store(
        EarlyBackend::SbiDebugConsole as usize,
        Ordering::Release,
    );
}

/// Select an NS16550-compatible MMIO UART as the early console backend.
///
/// The BSP is responsible for initializing the UART registers first. The
/// address must be directly accessible at the time of the call (typically a
/// physical identity address before the page-table switch).
pub fn select_ns16550(paddr: usize) {
    assert!(paddr != 0, "NS16550 UART physical base must be nonzero");
    UART_PADDR.store(paddr, Ordering::Relaxed);
    UART_VADDR.store(paddr, Ordering::Release);
    BACKEND.store(EarlyBackend::Ns16550 as usize, Ordering::Release);
    crate::log::select_emergency_putc(emergency_putc);
}

/// Move an active MMIO early console to its runtime direct-map alias.
///
/// Called once by `start_kernel` immediately after the runtime boot page
/// table becomes active, before any further printing.
pub fn relocate_direct_map(direct_map: DirectMapWindow) {
    if EarlyBackend::from_raw(BACKEND.load(Ordering::Acquire)) != EarlyBackend::Ns16550 {
        return;
    }
    let paddr = UART_PADDR.load(Ordering::Relaxed);
    if paddr == 0 {
        return;
    }
    let vaddr = direct_map
        .phys_to_virt(PhysAddr::new(paddr as u64))
        .expect("NS16550 early console is outside the runtime direct map");
    UART_VADDR.store(vaddr.as_usize(), Ordering::Release);
}

fn write_ns16550(c: u8) {
    let base = UART_VADDR.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // Bound the poll so a missing UART cannot wedge the kernel forever.
    for _ in 0..1_000_000 {
        let lsr = unsafe { core::ptr::read_volatile((base + UART_LSR) as *const u8) };
        if lsr & UART_LSR_THRE != 0 {
            unsafe { core::ptr::write_volatile((base + UART_THR) as *mut u8, c) };
            return;
        }
        core::hint::spin_loop();
    }
}

fn emergency_putc(c: u8) {
    match EarlyBackend::from_raw(BACKEND.load(Ordering::Acquire)) {
        EarlyBackend::Ns16550 => write_ns16550(c),
        EarlyBackend::SbiDebugConsole => sbi_debug_console_write_byte(c as char),
    }
}

/// SBI debug output is firmware-backed rather than a registered UART device.
pub(crate) const fn has_active_uart() -> bool {
    false
}

pub fn early_putc(c: u8) {
    match EarlyBackend::from_raw(BACKEND.load(Ordering::Acquire)) {
        EarlyBackend::Ns16550 => write_ns16550(c),
        EarlyBackend::SbiDebugConsole => sbi_debug_console_write_byte(c as char),
    }
}
