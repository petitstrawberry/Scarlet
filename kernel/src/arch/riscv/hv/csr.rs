//! CSR read/write helpers for RISC-V H-extension

use core::arch::asm;

use core::sync::atomic::{AtomicU64, Ordering};

use super::mmu::{HGATP_VMID_MASK, HGATP_VMID_SHIFT};
use super::nacl_client;
use super::nested::number;
use super::trap::HSTATUS_SPV;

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
    ($name:ident, $csr:literal, $number:expr) => {
        pub fn $name() -> u64 {
            csr_read!(read_hart, $csr);
            match nacl_client::current() {
                Some(shared) => shared.read($number),
                None => read_hart(),
            }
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
    ($name:ident, $csr:literal, $number:expr) => {
        pub fn $name(val: u64) {
            csr_write!(write_hart, $csr);
            match nacl_client::current() {
                Some(shared) => shared.write($number, val),
                None => write_hart(val),
            }
        }
    };
}

// H-extension CSRs. Those with a number are in shared memory if the host has
// nested acceleration: a write then takes effect at the next guest entry.

// HS-mode registers
csr_read!(read_hart_hstatus, "hstatus");
csr_write!(write_hart_hstatus, "hstatus");

/// Read `hstatus` as guests run with it.
pub fn read_hstatus() -> u64 {
    match nacl_client::current() {
        Some(shared) => shared.hstatus(),
        None => read_hart_hstatus(),
    }
}

pub fn write_hstatus(val: u64) {
    match nacl_client::current() {
        Some(shared) => shared.set_hstatus(val),
        None => write_hart_hstatus(val),
    }
}

/// Have the next SRET enter a guest, or not.
pub fn set_guest_mode(is_guest: bool) {
    if let Some(shared) = nacl_client::current() {
        let others = shared.hstatus() & !HSTATUS_SPV;
        shared.set_hstatus(others | if is_guest { HSTATUS_SPV } else { 0 });
        return;
    }
    // SAFETY: this only decides where the next SRET goes.
    unsafe {
        if is_guest {
            asm!("csrs hstatus, {0}", in(reg) HSTATUS_SPV, options(nostack));
        } else {
            asm!("csrc hstatus, {0}", in(reg) HSTATUS_SPV, options(nostack));
        }
    }
}

csr_read!(read_hcounteren, "hcounteren", number::HCOUNTEREN);
csr_write!(write_hcounteren, "hcounteren", number::HCOUNTEREN);

csr_read!(read_htimedelta, "htimedelta", number::HTIMEDELTA);
csr_write!(write_htimedelta, "htimedelta", number::HTIMEDELTA);

csr_read!(read_hgatp, "hgatp", number::HGATP);
csr_write!(write_hgatp, "hgatp", number::HGATP);

csr_read!(read_hgeie, "hgeie", number::HGEIE);
csr_write!(write_hgeie, "hgeie", number::HGEIE);

// hgeip is read-only (Hypervisor Guest External Interrupt Pending)
// Writing to it causes an illegal instruction trap
csr_read!(read_hgeip, "hgeip");

csr_read!(read_hideleg, "hideleg", number::HIDELEG);
csr_write!(write_hideleg, "hideleg", number::HIDELEG);

csr_read!(read_hedeleg, "hedeleg", number::HEDELEG);
csr_write!(write_hedeleg, "hedeleg", number::HEDELEG);

csr_read!(read_hvip, "hvip", number::HVIP);
csr_write!(write_hvip, "hvip", number::HVIP);

csr_read!(read_hip, "hip", number::HIP);
// csr_write!(write_hip, "hip");

csr_read!(read_hie, "hie", number::HIE);
csr_write!(write_hie, "hie", number::HIE);

csr_read!(read_htval, "htval", number::HTVAL);
csr_read!(read_htinst, "htinst", number::HTINST);
// After a trap of our own, which leaves nothing in shared memory.
csr_read!(read_hart_htval, "htval");
csr_read!(read_hart_htinst, "htinst");

// Virtual supervisor CSRs (for guest state)
csr_read!(read_vsscratch, "vsscratch", number::VSSCRATCH);
csr_write!(write_vsscratch, "vsscratch", number::VSSCRATCH);

csr_read!(read_vsepc, "vsepc", number::VSEPC);
csr_write!(write_vsepc, "vsepc", number::VSEPC);

csr_read!(read_vscause, "vscause", number::VSCAUSE);
csr_write!(write_vscause, "vscause", number::VSCAUSE);

csr_read!(read_vstval, "vstval", number::VSTVAL);
csr_write!(write_vstval, "vstval", number::VSTVAL);

csr_read!(read_vstvec, "vstvec", number::VSTVEC);
csr_write!(write_vstvec, "vstvec", number::VSTVEC);

csr_read!(read_vsatp, "vsatp", number::VSATP);
csr_write!(write_vsatp, "vsatp", number::VSATP);

csr_read!(read_vsstatus, "vsstatus", number::VSSTATUS);
csr_write!(write_vsstatus, "vsstatus", number::VSSTATUS);

csr_read!(read_vsie, "vsie", number::VSIE);
csr_write!(write_vsie, "vsie", number::VSIE);

csr_read!(read_vsip, "vsip", number::VSIP);
csr_write!(write_vsip, "vsip", number::VSIP);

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

/// The bits of the VMID in `hgatp` that every hart has.
static VMID_BITS: AtomicU64 = AtomicU64::new(u64::MAX);

/// Find the bits of the VMID that the hart has. No guest may be loaded.
pub(super) fn find_vmid_bits() {
    write_hgatp(9 << 60 | HGATP_VMID_MASK << HGATP_VMID_SHIFT);
    let bits = read_hgatp() >> HGATP_VMID_SHIFT & HGATP_VMID_MASK;
    write_hgatp(0);
    VMID_BITS.fetch_and(bits, Ordering::Relaxed);
}

pub(super) fn vmid_bits() -> u64 {
    VMID_BITS.load(Ordering::Relaxed)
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
    /// Load the CSRs into the hart.
    pub fn load(&self) {
        write_vsscratch(self.sscratch);
        write_vsepc(self.sepc);
        write_vscause(self.scause);
        write_vstval(self.stval);
        write_vstvec(self.stvec);
        write_vsatp(self.satp);
        write_vsstatus(self.sstatus);
        write_vsie(self.sie);
    }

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
