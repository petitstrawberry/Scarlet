//! Early console on the first PC serial port.
//!
//! Port I/O needs no mapping, so this works from the first instruction and
//! across every page-table switch.

use core::sync::atomic::{AtomicBool, Ordering};

use super::port::{inb, outb};

pub const COM1: u16 = 0x3f8;

const DATA: u16 = COM1;
const INTERRUPT_ENABLE: u16 = COM1 + 1;
const FIFO_CONTROL: u16 = COM1 + 2;
const LINE_CONTROL: u16 = COM1 + 3;
const MODEM_CONTROL: u16 = COM1 + 4;
const LINE_STATUS: u16 = COM1 + 5;
const SCRATCH: u16 = COM1 + 7;

const DATA_READY: u8 = 1 << 0;
const TRANSMIT_EMPTY: u8 = 1 << 5;

static PRESENT: AtomicBool = AtomicBool::new(false);

/// Program COM1 for 115200 8N1, if the machine has it.
pub(crate) fn init() {
    // SAFETY: COM1's legacy ports; without a UART there, reads return all ones
    // and writes go nowhere.
    let present = unsafe {
        outb(SCRATCH, 0x5a);
        let present = inb(SCRATCH) == 0x5a && inb(LINE_STATUS) != 0xff;
        if present {
            outb(INTERRUPT_ENABLE, 0);
            outb(LINE_CONTROL, 0x80); // divisor latch
            outb(DATA, 1);
            outb(INTERRUPT_ENABLE, 0);
            outb(LINE_CONTROL, 0x03); // 8N1
            outb(FIFO_CONTROL, 0x07); // enable and clear both FIFOs
            outb(MODEM_CONTROL, 0x0b); // DTR, RTS, and OUT2, which gates the IRQ line
        }
        present
    };
    PRESENT.store(present, Ordering::Release);
}

/// Whether the machine has COM1.
pub(crate) fn has_active_uart() -> bool {
    PRESENT.load(Ordering::Acquire)
}

/// Write one byte. Takes no lock, so that a panic can use it.
pub fn early_putc(c: u8) {
    if !has_active_uart() {
        return;
    }
    // A stuck transmitter must not hang the kernel.
    for _ in 0..1_000_000 {
        // SAFETY: COM1 is present.
        if unsafe { inb(LINE_STATUS) } & TRANSMIT_EMPTY != 0 {
            break;
        }
        core::hint::spin_loop();
    }
    // SAFETY: COM1 is present.
    unsafe { outb(DATA, c) };
}

/// The next received byte, if there is one.
pub fn early_getc() -> Option<u8> {
    // SAFETY: COM1 is present when its registers are read.
    unsafe { (has_active_uart() && inb(LINE_STATUS) & DATA_READY != 0).then(|| inb(DATA)) }
}
