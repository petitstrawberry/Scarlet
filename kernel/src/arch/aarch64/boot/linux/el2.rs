//! What a kernel with the hypervisor does with EL2 when it starts there.
//!
//! A CPU with VHE keeps running the kernel at EL2. One without it leaves the
//! hypervisor's monitor at EL2 and continues at EL1.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::aarch64::hv::nvhe;

/// The entry code's `x1`: EL2 is absent or not ours.
pub(super) const MODE_EL1: u64 = 0;
/// The kernel runs at EL1 and the monitor at EL2.
pub(super) const MODE_MONITOR: u64 = 1;
/// The kernel runs at EL2.
pub(super) const MODE_VHE: u64 = 2;

static MODE: AtomicU64 = AtomicU64::new(MODE_EL1);

/// Record how the boot CPU was entered. Call it before anything that depends
/// on the mode, such as the choice of the host's timer.
pub(super) fn set_mode(mode: u64) {
    MODE.store(mode, Ordering::Relaxed);
}

/// Check that a secondary CPU was entered as the boot CPU was.
pub(super) fn check_mode(mode: u64) {
    assert_eq!(
        mode,
        MODE.load(Ordering::Relaxed),
        "CPUs start in different modes"
    );
}

/// Prepare this CPU's EL2 for a GICv3, if the machine has one.
pub(super) fn init_gic(fdt: &fdt::Fdt<'_>) {
    if has_el2_monitor() && fdt.find_compatible(&["arm,gic-v3"]).is_some() {
        nvhe::enable_gic();
    }
}

/// As `init_gic`, on a secondary CPU.
pub(super) fn init_secondary_gic() {
    if has_el2_monitor() && nvhe::is_available() {
        nvhe::enable_gic();
    }
}

pub fn is_vhe_enabled() -> bool {
    MODE.load(Ordering::Relaxed) == MODE_VHE
}

/// Whether the kernel runs at EL1 above its own EL2 monitor.
pub fn has_el2_monitor() -> bool {
    MODE.load(Ordering::Relaxed) == MODE_MONITOR
}

pub fn is_hv_available() -> bool {
    is_vhe_enabled() || (has_el2_monitor() && nvhe::is_available())
}
