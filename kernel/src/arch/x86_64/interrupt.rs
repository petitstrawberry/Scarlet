//! Interrupt masking and vector assignment.

use core::arch::asm;
use core::sync::atomic::{AtomicU32, Ordering};

use super::registers::RFLAGS_IF;

/// First vector for devices: 0 to 31 are exceptions, and the masked 8259s
/// answer in the sixteen after them.
pub const VECTOR_PIC: u8 = 0x20;
pub const VECTOR_DEVICE_FIRST: u8 = 0x30;
pub const VECTOR_DEVICE_LAST: u8 = 0xef;
pub const VECTOR_TIMER: u8 = 0xf0;
pub const VECTOR_RESCHEDULE: u8 = 0xf1;
/// Makes a CPU leave user mode; see [`super::vm::shootdown`].
pub const VECTOR_LEAVE_USER: u8 = 0xf2;
pub const VECTOR_APIC_ERROR: u8 = 0xfe;
pub const VECTOR_SPURIOUS: u8 = 0xff;

/// `virq + 1` for each vector a device has; 0 for a free one.
static VECTOR_VIRQS: [AtomicU32; 256] = [const { AtomicU32::new(0) }; 256];

/// Assign a vector to `virq`, or return the one it has.
pub(crate) fn assign_vector(virq: u32) -> Option<u8> {
    let owner = virq.checked_add(1)?;
    for vector in VECTOR_DEVICE_FIRST..=VECTOR_DEVICE_LAST {
        match VECTOR_VIRQS[vector as usize].compare_exchange(
            0,
            owner,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(vector),
            Err(current) if current == owner => return Some(vector),
            Err(_) => {}
        }
    }
    None
}

/// The virtual IRQ a device vector stands for.
pub(crate) fn virq_for_vector(vector: u8) -> Option<u32> {
    VECTOR_VIRQS[vector as usize]
        .load(Ordering::Acquire)
        .checked_sub(1)
}

/// Unmask interrupts on this CPU.
#[inline(always)]
pub fn enable_interrupts() {
    // SAFETY: the caller is ready to take interrupts. Not `nomem`: a handler
    // may observe and change memory from here on.
    unsafe { asm!("sti", options(nostack)) };
}

/// Mask interrupts on this CPU.
#[inline(always)]
pub fn disable_interrupts() {
    // SAFETY: masking interrupts is always sound.
    unsafe { asm!("cli", options(nostack)) };
}

fn read_flags() -> usize {
    let flags: usize;
    // SAFETY: the kernel is built without a red zone, so pushing is sound.
    unsafe { asm!("pushfq", "pop {}", out(reg) flags, options(preserves_flags)) };
    flags
}

/// Mask interrupts and return the previous state for [`restore_interrupts`].
#[inline]
pub fn save_and_disable_interrupts() -> usize {
    let saved = read_flags() & RFLAGS_IF;
    disable_interrupts();
    saved
}

/// Restore the state [`save_and_disable_interrupts`] returned.
#[inline]
pub fn restore_interrupts(saved: usize) {
    if saved & RFLAGS_IF != 0 {
        enable_interrupts();
    } else {
        disable_interrupts();
    }
}

pub fn are_interrupts_enabled() -> bool {
    read_flags() & RFLAGS_IF != 0
}

pub fn with_interrupts_disabled<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    let saved = save_and_disable_interrupts();
    let result = f();
    restore_interrupts(saved);
    result
}

/// Nothing to do: each source is unmasked at its APIC, not at the CPU. This
/// must not set RFLAGS.IF, which only idle, kernel tasks and the return to
/// user mode do.
pub fn enable_external_interrupts() {}

/// See [`enable_external_interrupts`].
pub fn enable_software_interrupts() {}

/// Move the legacy interrupt controllers off the exception vectors and mask
/// them. The IOAPIC replaces them.
pub(crate) fn disable_legacy_pic() {
    use super::port::{inb, outb};
    const COMMAND: [u16; 2] = [0x20, 0xa0];
    const DATA: [u16; 2] = [0x21, 0xa1];
    // SAFETY: the 8259s' own ports, with interrupts still masked. Port 0x80
    // only delays, which the initialization sequence of old parts needs.
    unsafe {
        for (chip, cascade) in [(0, 1 << 2), (1, 2)] {
            for (port, value) in [
                (DATA[chip], 0xff),
                (COMMAND[chip], 0x11),
                (DATA[chip], VECTOR_PIC + 8 * chip as u8),
                (DATA[chip], cascade),
                (DATA[chip], 0x01),
                (DATA[chip], 0xff),
            ] {
                outb(port, value);
                let _ = inb(0x80);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn saved_interrupt_state_round_trips_both_ways() {
        let original = save_and_disable_interrupts();
        assert!(!are_interrupts_enabled());
        // Tests run with interrupts masked, and restoring must keep that.
        let masked = save_and_disable_interrupts();
        restore_interrupts(masked);
        assert!(!are_interrupts_enabled());
        restore_interrupts(original);
        assert_eq!(are_interrupts_enabled(), original != 0);
    }

    #[test_case]
    fn a_virq_keeps_one_vector() {
        const VIRQ: u32 = 0xffff_fff0;
        let vector = assign_vector(VIRQ).unwrap();
        assert_eq!(assign_vector(VIRQ), Some(vector));
        assert_eq!(virq_for_vector(vector), Some(VIRQ));
        VECTOR_VIRQS[vector as usize].store(0, Ordering::Release);
        assert_eq!(virq_for_vector(vector), None);
    }
}
