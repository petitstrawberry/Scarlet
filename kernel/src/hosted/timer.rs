//! Monotonic host clock and the logical CPU's absolute timer deadline.

use std::sync::LazyLock;
#[cfg(not(target_os = "scarlet"))]
use std::time::Instant;

#[cfg(not(target_os = "scarlet"))]
static CLOCK_START: LazyLock<Instant> = LazyLock::new(Instant::now);

#[cfg(not(target_os = "scarlet"))]
pub fn get_time() -> u64 {
    CLOCK_START.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

/// The counter at the start, and nanoseconds per tick in 32.32 fixed point.
#[cfg(target_os = "scarlet")]
static CLOCK_START: LazyLock<(u64, u64)> = LazyLock::new(|| {
    let frequency: u64;
    // SAFETY: the host lets user code read the counter's frequency.
    unsafe {
        core::arch::asm!("mrs {}, cntfrq_el0", out(reg) frequency, options(nomem, nostack));
    }
    let multiplier = (1_000_000_000u128 << 32) / u128::from(frequency);
    (read_counter(), multiplier as u64)
});

/// Every guest entry reads the time, so this must not cost a system call: at
/// each level of nesting that call is several guest entries of the level below.
#[cfg(target_os = "scarlet")]
pub fn get_time() -> u64 {
    let (start, multiplier) = *CLOCK_START;
    let ticks = read_counter().saturating_sub(start);
    ((u128::from(ticks) * u128::from(multiplier)) >> 32) as u64
}

/// The counter guests read too, and what a tick is as in [`CLOCK_START`].
#[cfg(target_os = "scarlet")]
pub(crate) fn host_counter() -> (u64, u64) {
    (read_counter(), CLOCK_START.1)
}

#[cfg(target_os = "scarlet")]
fn read_counter() -> u64 {
    let counter: u64;
    // SAFETY: the host lets user code read the virtual counter.
    unsafe {
        core::arch::asm!("isb", "mrs {}, cntvct_el0", out(reg) counter, options(nomem, nostack));
    }
    counter
}

/// Read monotonic nanoseconds from the host clock.
pub fn read_time_ns() -> u64 {
    get_time()
}

pub struct ArchTimer {
    deadline: u64,
}

impl ArchTimer {
    pub fn new() -> Self {
        Self { deadline: u64::MAX }
    }

    pub fn init(&self) {
        LazyLock::force(&CLOCK_START);
    }

    pub fn start(&mut self) {
        self.publish(Some(self.deadline));
    }

    pub fn stop(&mut self) {
        self.publish(None);
    }

    pub fn set_deadline_ns(&mut self, deadline: u64) {
        self.deadline = deadline.max(get_time().saturating_add(1));
    }

    pub fn get_time_ns(&self) -> u64 {
        get_time()
    }

    fn publish(&self, deadline: Option<u64>) {
        if let Some(cpu) = crate::arch::try_get_cpuid() {
            crate::hosted::interrupts::program_timer(cpu, deadline);
        }
    }
}

pub(crate) fn diagnostic_snapshot(
    return_spsr: u64,
    return_pc: u64,
) -> crate::timer::ArchTimerDiagnosticSnapshot {
    let cpu = crate::arch::get_cpu().get_cpuid();
    crate::timer::ArchTimerDiagnosticSnapshot {
        control: 0,
        counter: get_time(),
        compare: crate::timer::timer_programmed_deadline_ns(cpu).unwrap_or(u64::MAX),
        return_spsr,
        return_pc,
    }
}
