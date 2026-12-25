//! Power-off and reset.

use super::acpi;
use super::port::{inb, inw, outb, outw};
use super::registers::cpuid;
use crate::system_power::{Action, PowerResult};

const SCI_ENABLE: u16 = 1 << 0;
const SLEEP_TYPE_SHIFT: u32 = 10;
const SLEEP_TYPE_MASK: u16 = 7 << SLEEP_TYPE_SHIFT;
const SLEEP_ENABLE: u16 = 1 << 13;

/// Port of QEMU's `isa-debug-exit` device, as the test runner configures it.
const DEBUG_EXIT: u16 = 0xf4;

pub(crate) fn transition(action: Action) -> PowerResult {
    match action {
        Action::PowerOff => power_off(),
        Action::Restart => restart(),
    }
}

/// Give a requested transition time to happen.
fn settle() {
    let start = super::timer::read_time_ns();
    while super::timer::read_time_ns() - start < 1_000_000_000 {
        core::hint::spin_loop();
    }
}

fn power_off() -> PowerResult {
    let power = acpi::info().ok_or("no ACPI tables")?.power;
    let (type_a, type_b) = power
        .soft_off
        .ok_or("ACPI does not describe the soft-off state")?;
    if power.pm1a_control == 0 {
        return Err("ACPI does not describe the power-management control register");
    }
    // SAFETY: ACPI assigns these ports to power management, and nothing else in
    // the kernel uses them.
    unsafe {
        if let Some((port, value)) = power.enable
            && inw(power.pm1a_control) & SCI_ENABLE == 0
        {
            outb(port, value);
            for _ in 0..1_000_000 {
                if inw(power.pm1a_control) & SCI_ENABLE != 0 {
                    break;
                }
                core::hint::spin_loop();
            }
        }
        for (port, sleep_type) in [(power.pm1a_control, type_a), (power.pm1b_control, type_b)] {
            if port != 0 {
                let kept = inw(port) & !(SLEEP_TYPE_MASK | SLEEP_ENABLE);
                outw(
                    port,
                    kept | (sleep_type as u16 & 7) << SLEEP_TYPE_SHIFT | SLEEP_ENABLE,
                );
            }
        }
    }
    settle();
    Err("the machine did not power off")
}

fn restart() -> PowerResult {
    if let Some((port, value)) = acpi::info().and_then(|info| info.power.reset) {
        // SAFETY: ACPI names this port and value for a reset.
        unsafe { outb(port, value) };
        settle();
    }
    // The keyboard controller can pulse the reset line.
    // SAFETY: the 8042's own ports.
    unsafe {
        for _ in 0..100_000 {
            if inb(0x64) & 2 == 0 {
                break;
            }
            core::hint::spin_loop();
        }
        outb(0x64, 0xfe);
    }
    settle();
    Err("the machine did not reset")
}

/// End an emulator that has the debug exit device, with `exit_code`.
///
/// QEMU exits with `exit_code * 2 + 1`. Without the device nothing happens.
pub(super) fn exit_emulator(exit_code: u32) {
    let hypervisor_present = cpuid(1, 0).ecx & 1 << 31 != 0;
    if hypervisor_present {
        // SAFETY: virtual machines have nothing else at this port.
        unsafe { super::port::outl(DEBUG_EXIT, exit_code) };
    }
}
