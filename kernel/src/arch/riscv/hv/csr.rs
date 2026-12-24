//! CSR read/write helpers for RISC-V H-extension

use core::arch::asm;

use core::sync::atomic::{AtomicU64, Ordering};

macro_rules! csr_read {
    ($name:ident, $csr:literal) => {
        pub fn $name() -> u64 {
            let val: u64;
            unsafe {
                asm!(
                    concat!("csrr {0}, ", $csr),
                    out(reg) val,
                    options(nostack)
                );
            }
            val
        }
    };
}

macro_rules! csr_write {
    ($name:ident, $csr:literal) => {
        pub fn $name(val: u64) {
            unsafe {
                asm!(
                    concat!("csrw ", $csr, ", {0}"),
                    in(reg) val,
                    options(nostack)
                );
            }
        }
    };
}

// H-extension CSRs

// HS-mode registers
csr_read!(read_hstatus, "hstatus");
csr_write!(write_hstatus, "hstatus");

csr_read!(read_hcounteren, "hcounteren");
csr_write!(write_hcounteren, "hcounteren");

csr_read!(read_htimedelta, "htimedelta");
csr_write!(write_htimedelta, "htimedelta");

csr_read!(read_hgatp, "hgatp");
csr_write!(write_hgatp, "hgatp");

csr_read!(read_hgeie, "hgeie");
csr_write!(write_hgeie, "hgeie");

// hgeip is read-only (Hypervisor Guest External Interrupt Pending)
// Writing to it causes an illegal instruction trap
csr_read!(read_hgeip, "hgeip");

csr_read!(read_hideleg, "hideleg");
csr_write!(write_hideleg, "hideleg");

csr_read!(read_hedeleg, "hedeleg");
csr_write!(write_hedeleg, "hedeleg");

csr_read!(read_hvip, "hvip");
csr_write!(write_hvip, "hvip");

csr_read!(read_hip, "hip");
// csr_write!(write_hip, "hip");

csr_read!(read_hie, "hie");
csr_write!(write_hie, "hie");

csr_read!(read_htval, "htval");
csr_read!(read_htinst, "htinst");

// Virtual supervisor CSRs (for guest state)
csr_read!(read_vsscratch, "vsscratch");
csr_write!(write_vsscratch, "vsscratch");

csr_read!(read_vsepc, "vsepc");
csr_write!(write_vsepc, "vsepc");

csr_read!(read_vscause, "vscause");
csr_write!(write_vscause, "vscause");

csr_read!(read_vstval, "vstval");
csr_write!(write_vstval, "vstval");

csr_read!(read_vstvec, "vstvec");
csr_write!(write_vstvec, "vstvec");

csr_read!(read_vsatp, "vsatp");
csr_write!(write_vsatp, "vsatp");

csr_read!(read_vsstatus, "vsstatus");
csr_write!(write_vsstatus, "vsstatus");

csr_read!(read_vsie, "vsie");
csr_write!(write_vsie, "vsie");

csr_read!(read_vsip, "vsip");
csr_write!(write_vsip, "vsip");

csr_read!(read_vstimecmp, "vstimecmp");
csr_write!(write_vstimecmp, "vstimecmp");

// A guest changes these for the host as well.
csr_read!(read_scounteren, "scounteren");
csr_write!(write_scounteren, "scounteren");
csr_read!(read_senvcfg, "0x10a");
csr_write!(write_senvcfg, "0x10a");

// Non-H-extension CSRs that we need to access in the hypervisor
csr_read!(read_scause, "scause");
csr_read!(read_stval, "stval");
csr_read!(read_sepc, "sepc");

/// Set bits of `sstatus`.
pub(super) fn set_sstatus(bits: u64) {
    // SAFETY: the callers restore bits that `clear_sstatus` cleared.
    unsafe { asm!("csrs sstatus, {0}", in(reg) bits, options(nostack)) };
}

/// Clear bits of `sstatus`. Returns its old value.
pub(super) fn clear_sstatus(bits: u64) -> u64 {
    let old: u64;
    // SAFETY: the callers clear only the state of the FP and vector units, which
    // no one uses until it is restored.
    unsafe { asm!("csrrc {0}, sstatus, {1}", out(reg) old, in(reg) bits, options(nostack)) };
    old
}

/// The modes that `satp` may have, one bit each.
static SATP_MODES: AtomicU64 = AtomicU64::new(0);

/// Find the modes of `satp` that the hart has, by trying them in `vsatp`. No
/// guest may be loaded.
pub(super) fn find_satp_modes() {
    let mut modes = 0;
    for mode in [0u64, 8, 9, 10] {
        write_vsatp(mode << 60);
        if read_vsatp() >> 60 == mode {
            modes |= 1 << mode;
        }
    }
    SATP_MODES.store(modes, Ordering::Relaxed);
}

/// Whether a write of `mode` to `satp` has an effect.
pub(super) fn has_satp_mode(mode: u64) -> bool {
    SATP_MODES.load(Ordering::Relaxed) >> mode & 1 != 0
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct GuestCsrState {
    pub sscratch: u64,
    pub sepc: u64,
    pub scause: u64,
    pub stval: u64,
    pub stvec: u64,
    pub satp: u64,
    pub sstatus: u64,
    pub sie: u64,
}

impl GuestCsrState {
    pub fn save() -> Self {
        Self {
            sscratch: read_vsscratch(),
            sepc: read_vsepc(),
            scause: read_vscause(),
            stval: read_vstval(),
            stvec: read_vstvec(),
            satp: read_vsatp(),
            sstatus: read_vsstatus(),
            sie: read_vsie(),
        }
    }
}
