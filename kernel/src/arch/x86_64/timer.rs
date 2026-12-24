//! Time: the time-stamp counter as clock, the local APIC timer for interrupts.

use core::sync::atomic::{AtomicU64, Ordering};

use super::registers::{cpuid, rdtsc};
use super::{acpi, apic};

pub type ArchTimer = ApicTimer;

const NS_PER_SECOND: u64 = 1_000_000_000;
const SCALE_SHIFT: u32 = 40;
/// Shortest delay programmed, so that an expired deadline cannot cause an
/// interrupt storm.
const MINIMUM_DELAY_NS: u64 = 1_000;

/// Frequency of the time-stamp counter; 0 until known.
static TSC_HZ: AtomicU64 = AtomicU64::new(0);
/// Nanoseconds per tick, times 2 to the `SCALE_SHIFT`.
static TSC_SCALE: AtomicU64 = AtomicU64::new(0);
/// Frequency of the local APIC timer, or 0 where it follows the TSC.
static APIC_HZ: AtomicU64 = AtomicU64::new(0);

fn scale(frequency: u64) -> u64 {
    (((NS_PER_SECOND as u128) << SCALE_SHIFT) / frequency as u128) as u64
}

fn ticks_to_ns(ticks: u64, scale: u64) -> u64 {
    (ticks as u128 * scale as u128 >> SCALE_SHIFT) as u64
}

/// First tick at which [`ticks_to_ns`] returns `ns` or more.
fn ns_to_ticks(ns: u64, scale: u64) -> u64 {
    let ticks = ((ns as u128) << SCALE_SHIFT).div_ceil(scale as u128);
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

/// Determine the frequency of the time-stamp counter.
///
/// `bootloader` is the bootloader's measurement, the last resort. Nothing may
/// ask for the time before this.
pub(super) fn init_clock(bootloader: Option<u64>) {
    let (frequency, source) = if let Some(frequency) = cpuid_tsc_frequency() {
        (frequency, "CPUID")
    } else if let Some(frequency) = acpi::info().and_then(measure_tsc) {
        (frequency, "ACPI timer")
    } else {
        let frequency = bootloader
            .filter(|&frequency| frequency != 0)
            .expect("no source for the frequency of the time-stamp counter");
        (frequency, "bootloader")
    };
    TSC_SCALE.store(scale(frequency), Ordering::Relaxed);
    TSC_HZ.store(frequency, Ordering::Release);
    crate::println!(
        "[x86_64] time-stamp counter: {}.{:03} MHz ({})",
        frequency / 1_000_000,
        frequency / 1_000 % 1_000,
        source
    );
}

/// The exact frequency, on CPUs that report their crystal's.
fn cpuid_tsc_frequency() -> Option<u64> {
    let leaf = cpuid(0x15, 0);
    if leaf.eax == 0 || leaf.ebx == 0 || leaf.ecx == 0 {
        return None;
    }
    Some(leaf.ecx as u64 * leaf.ebx as u64 / leaf.eax as u64)
}

/// Measure the time-stamp counter against the ACPI power-management timer.
fn measure_tsc(acpi: &acpi::AcpiInfo) -> Option<u64> {
    const PM_TIMER_HZ: u64 = 3_579_545;
    const WINDOW: u32 = (PM_TIMER_HZ / 20) as u32;
    // Without a counting timer, give up after a few seconds on any CPU.
    const GIVE_UP_AFTER: u64 = 20_000_000_000;
    // The timer has 24 bits at least, and wraps after 4.7 seconds.
    const MASK: u32 = 0x00ff_ffff;

    let port = acpi.pm_timer?;
    // Reading the port can take long under a hypervisor. Keep the sample whose
    // read was the shortest, and date it to the middle.
    let sample = || {
        (0..8)
            .map(|_| {
                let before = rdtsc();
                // SAFETY: ACPI names this port as the timer. Reading it has no
                // side effect.
                let ticks = unsafe { super::port::inl(port) } & MASK;
                let after = rdtsc();
                (after.wrapping_sub(before), before / 2 + after / 2, ticks)
            })
            .min()
            .map(|(_, tsc, ticks)| (tsc, ticks))
    };
    let (start_tsc, start_ticks) = sample()?;
    loop {
        let (tsc, ticks) = sample()?;
        let elapsed = ticks.wrapping_sub(start_ticks) & MASK;
        let cycles = tsc.wrapping_sub(start_tsc);
        if elapsed >= WINDOW {
            return Some((cycles as u128 * PM_TIMER_HZ as u128 / elapsed as u128) as u64);
        }
        if cycles > GIVE_UP_AFTER {
            return None;
        }
    }
}

/// Prepare this CPU's timer. The boot CPU also measures its frequency.
pub(super) fn init_local() {
    if apic::has_tsc_deadline() {
        apic::timer_use_tsc_deadline();
        return;
    }
    if APIC_HZ.load(Ordering::Acquire) == 0 {
        const WINDOW_NS: u64 = 10_000_000;
        let mut elapsed = 0;
        let count = apic::measure_timer(|| {
            let start = read_time();
            let window = ns_to_ticks(WINDOW_NS, TSC_SCALE.load(Ordering::Relaxed));
            while elapsed < window {
                core::hint::spin_loop();
                elapsed = read_time().wrapping_sub(start);
            }
        });
        let frequency =
            count as u128 * TSC_HZ.load(Ordering::Relaxed) as u128 / elapsed.max(1) as u128;
        assert!(frequency != 0, "the local APIC timer does not count");
        APIC_HZ.store(frequency as u64, Ordering::Release);
        crate::println!("[x86_64] local APIC timer: {} kHz", frequency / 1_000);
    }
    apic::timer_use_countdown();
}

/// One CPU's timer interrupt.
pub struct ApicTimer {
    /// Value of the time-stamp counter to interrupt at.
    next_event: u64,
    running: bool,
}

impl ApicTimer {
    pub fn new() -> Self {
        assert!(TSC_HZ.load(Ordering::Acquire) != 0, "clock not initialized");
        Self {
            next_event: 0,
            running: false,
        }
    }

    pub fn set_interval_us(&mut self, interval: u64) {
        self.set_deadline_ns(self.get_time_ns().saturating_add(interval * 1_000));
    }

    /// Set the time-stamp counter value for the next interrupt.
    pub fn set_deadline(&mut self, deadline: u64) {
        self.next_event = deadline;
    }

    /// Set the monotonic time for the next interrupt.
    pub fn set_deadline_ns(&mut self, deadline_ns: u64) {
        let earliest = self.get_time_ns().saturating_add(MINIMUM_DELAY_NS);
        self.next_event = ns_to_ticks(deadline_ns.max(earliest), TSC_SCALE.load(Ordering::Relaxed));
    }

    /// Arm the interrupt. It may come early if the deadline is far away; the
    /// handler finds nothing expired then, and arms it again.
    pub fn start(&mut self) {
        self.running = true;
        if apic::has_tsc_deadline() {
            apic::set_tsc_deadline(self.next_event.max(1));
            return;
        }
        let ticks = self.next_event.saturating_sub(read_time());
        let count = (ticks as u128 * APIC_HZ.load(Ordering::Relaxed) as u128)
            .div_ceil(TSC_HZ.load(Ordering::Relaxed) as u128);
        apic::set_timer_count(count.clamp(1, u32::MAX as u128) as u32);
    }

    pub fn stop(&mut self) {
        self.running = false;
        if apic::has_tsc_deadline() {
            apic::set_tsc_deadline(0);
        } else {
            apic::set_timer_count(0);
        }
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn get_time_us(&self) -> u64 {
        self.get_time_ns() / 1_000
    }

    pub fn get_time_ns(&self) -> u64 {
        read_time_ns()
    }
}

/// Monotonic nanoseconds, or 0 before [`init_clock`].
pub fn read_time_ns() -> u64 {
    ticks_to_ns(read_time(), TSC_SCALE.load(Ordering::Relaxed))
}

/// The time-stamp counter.
#[inline]
pub fn read_time() -> u64 {
    rdtsc()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn a_deadline_is_not_early_in_ticks() {
        for frequency in [999_999_937, 2_100_800_123, 5_300_000_000] {
            let scale = scale(frequency);
            for ns in [0, 1, 999, 1_000_000_007, 86_400 * NS_PER_SECOND * 365] {
                let ticks = ns_to_ticks(ns, scale);
                assert!(ticks_to_ns(ticks, scale) >= ns);
                assert!(ticks == 0 || ticks_to_ns(ticks - 1, scale) < ns);
            }
            let second = ticks_to_ns(frequency, scale);
            assert!(second.abs_diff(NS_PER_SECOND) <= 1);
        }
        assert_eq!(ns_to_ticks(u64::MAX, scale(NS_PER_SECOND)), u64::MAX);
    }

    #[test_case]
    fn the_clock_advances() {
        let start = read_time_ns();
        assert!(start != 0);
        while read_time_ns() - start < 1_000_000 {
            core::hint::spin_loop();
        }
    }
}
