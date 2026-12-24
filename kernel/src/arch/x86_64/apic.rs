//! The local interrupt controller of each CPU.
//!
//! The registers are model-specific registers in x2APIC mode, and one page of
//! memory at the same address on every CPU otherwise. Firmware or the
//! bootloader chooses the mode; the kernel keeps it.

use core::arch::asm;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::cpu;
use super::interrupt::{
    VECTOR_APIC_ERROR, VECTOR_SPURIOUS, VECTOR_TIMER, with_interrupts_disabled,
};
use super::registers::{IA32_APIC_BASE, IA32_TSC_DEADLINE, cpuid, rdmsr, wrmsr};
use crate::environment::PAGE_SIZE;

const REGISTER_ID: u32 = 0x20;
const REGISTER_TASK_PRIORITY: u32 = 0x80;
const REGISTER_END_OF_INTERRUPT: u32 = 0xb0;
const REGISTER_SPURIOUS: u32 = 0xf0;
const REGISTER_ERROR_STATUS: u32 = 0x280;
const REGISTER_COMMAND: u32 = 0x300;
const REGISTER_COMMAND_HIGH: u32 = 0x310;
const REGISTER_LVT_TIMER: u32 = 0x320;
const REGISTER_LVT_LINT0: u32 = 0x350;
const REGISTER_LVT_LINT1: u32 = 0x360;
const REGISTER_LVT_ERROR: u32 = 0x370;
const REGISTER_TIMER_INITIAL: u32 = 0x380;
const REGISTER_TIMER_CURRENT: u32 = 0x390;
const REGISTER_TIMER_DIVIDE: u32 = 0x3e0;

const X2APIC_MSR_BASE: u32 = 0x800;
const BASE_X2APIC: u64 = 1 << 10;
const BASE_ENABLE: u64 = 1 << 11;
const BASE_ADDRESS: u64 = 0x000f_ffff_ffff_f000;

const SPURIOUS_ENABLE: u32 = 1 << 8;
const LVT_MASKED: u32 = 1 << 16;
const LVT_TSC_DEADLINE: u32 = 2 << 17;
const COMMAND_NMI: u32 = 4 << 8;
const COMMAND_ASSERT: u32 = 1 << 14;
const COMMAND_PENDING: u32 = 1 << 12;
const DIVIDE_BY_16: u32 = 0b0011;

/// [`REGISTERS`] before any CPU has initialized its local APIC.
const NOT_READY: usize = 0;
/// [`REGISTERS`] in x2APIC mode. Page alignment keeps it apart from an address.
const X2APIC: usize = 1;
/// Mapped address of the register page, or one of the two values above.
static REGISTERS: AtomicUsize = AtomicUsize::new(NOT_READY);

fn read(register: u32) -> u32 {
    match REGISTERS.load(Ordering::Acquire) {
        NOT_READY => panic!("local APIC used before its initialization"),
        // SAFETY: the CPU is in x2APIC mode, and the register exists there.
        X2APIC => unsafe { rdmsr(X2APIC_MSR_BASE + (register >> 4)) as u32 },
        // SAFETY: the page is mapped as device memory for good.
        base => unsafe { super::mmio::read32(base + register as usize) },
    }
}

fn write(register: u32, value: u32) {
    match REGISTERS.load(Ordering::Acquire) {
        NOT_READY => panic!("local APIC used before its initialization"),
        // SAFETY: as in `read`.
        X2APIC => unsafe { wrmsr(X2APIC_MSR_BASE + (register >> 4), value as u64) },
        // SAFETY: as in `read`.
        base => unsafe { super::mmio::write32(base + register as usize, value) },
    }
}

/// Enable the local APIC of this CPU with its timer masked.
///
/// The boot CPU must call this first, when the kernel can map device memory.
pub fn init_local() -> Result<(), &'static str> {
    // SAFETY: every x86-64 CPU has this register.
    let base = unsafe { rdmsr(IA32_APIC_BASE) };
    if base & BASE_ENABLE == 0 {
        return Err("firmware disabled the local APIC");
    }
    let x2apic = base & BASE_X2APIC != 0;
    match REGISTERS.load(Ordering::Acquire) {
        NOT_READY => {
            let registers = if x2apic {
                X2APIC
            } else {
                crate::vm::ioremap::ioremap(base & BASE_ADDRESS, PAGE_SIZE)?
            };
            REGISTERS.store(registers, Ordering::Release);
        }
        registers if (registers == X2APIC) != x2apic => {
            return Err("local APIC mode differs from the boot CPU's");
        }
        _ => {}
    }

    write(REGISTER_LVT_TIMER, LVT_MASKED | VECTOR_TIMER as u32);
    // Interrupts of the legacy controllers and external NMIs. The kernel uses
    // the NMI for itself and could not tell the source.
    write(REGISTER_LVT_LINT0, LVT_MASKED);
    write(REGISTER_LVT_LINT1, LVT_MASKED);
    write(REGISTER_LVT_ERROR, VECTOR_APIC_ERROR as u32);
    write(REGISTER_TASK_PRIORITY, 0);
    let _ = take_error_status();
    write(REGISTER_SPURIOUS, SPURIOUS_ENABLE | VECTOR_SPURIOUS as u32);
    super::timer::init_local();
    Ok(())
}

/// This CPU's local APIC ID.
pub fn local_id() -> u32 {
    let id = read(REGISTER_ID);
    if REGISTERS.load(Ordering::Acquire) == X2APIC {
        id
    } else {
        id >> 24
    }
}

/// Tell the local APIC that the handler of the current interrupt is done.
#[inline]
pub fn end_of_interrupt() {
    write(REGISTER_END_OF_INTERRUPT, 0);
}

/// Read and clear the error status.
pub fn take_error_status() -> u32 {
    // The register shows the errors since the write before the last read.
    write(REGISTER_ERROR_STATUS, 0);
    read(REGISTER_ERROR_STATUS)
}

fn send(cpu_id: usize, command: u32) -> bool {
    let Some(apic_id) = cpu::apic_id(cpu_id) else {
        return false;
    };
    let registers = REGISTERS.load(Ordering::Acquire);
    if registers == NOT_READY {
        return false;
    }
    if registers == X2APIC {
        // The write is not ordered after earlier stores by itself.
        // SAFETY: x2APIC mode has this register.
        unsafe {
            asm!("mfence", "lfence", options(nostack, preserves_flags));
            wrmsr(
                X2APIC_MSR_BASE + (REGISTER_COMMAND >> 4),
                (apic_id as u64) << 32 | command as u64,
            );
        }
        return true;
    }
    // An interrupt handler that sends must not get between the two halves.
    with_interrupts_disabled(|| {
        while read(REGISTER_COMMAND) & COMMAND_PENDING != 0 {
            core::hint::spin_loop();
        }
        write(REGISTER_COMMAND_HIGH, apic_id << 24);
        write(REGISTER_COMMAND, command);
    });
    true
}

/// Raise `vector` on a CPU. Returns whether that was possible.
pub fn send_ipi(cpu_id: usize, vector: u8) -> bool {
    send(cpu_id, COMMAND_ASSERT | vector as u32)
}

/// Raise a non-maskable interrupt on a CPU. Returns whether that was possible.
pub fn send_nmi(cpu_id: usize) -> bool {
    send(cpu_id, COMMAND_ASSERT | COMMAND_NMI)
}

/// Whether the timer can take an absolute time-stamp counter value.
pub(super) fn has_tsc_deadline() -> bool {
    cpuid(1, 0).ecx & 1 << 24 != 0
}

/// Make the timer interrupt when the time-stamp counter reaches the value
/// given to [`set_tsc_deadline`].
pub(super) fn timer_use_tsc_deadline() {
    write(REGISTER_LVT_TIMER, LVT_TSC_DEADLINE | VECTOR_TIMER as u32);
    // Orders the write to the memory-mapped register before later deadlines.
    super::mb();
}

/// Arm the timer, or stop it with 0.
pub(super) fn set_tsc_deadline(deadline: u64) {
    // SAFETY: only called where `has_tsc_deadline` holds.
    unsafe { wrmsr(IA32_TSC_DEADLINE, deadline) };
}

/// Make the timer count down once from the value given to [`set_timer_count`].
pub(super) fn timer_use_countdown() {
    write(REGISTER_TIMER_DIVIDE, DIVIDE_BY_16);
    write(REGISTER_LVT_TIMER, VECTOR_TIMER as u32);
}

/// Start counting down from `count`, or stop with 0.
pub(super) fn set_timer_count(count: u32) {
    write(REGISTER_TIMER_INITIAL, count);
}

/// Count how far the masked timer gets while `wait` runs.
pub(super) fn measure_timer(wait: impl FnOnce()) -> u32 {
    write(REGISTER_TIMER_DIVIDE, DIVIDE_BY_16);
    write(REGISTER_LVT_TIMER, LVT_MASKED | VECTOR_TIMER as u32);
    write(REGISTER_TIMER_INITIAL, u32::MAX);
    wait();
    let count = u32::MAX - read(REGISTER_TIMER_CURRENT);
    write(REGISTER_TIMER_INITIAL, 0);
    count
}
