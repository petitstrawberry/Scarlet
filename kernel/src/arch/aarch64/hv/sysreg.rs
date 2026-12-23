use core::arch::asm;
use core::cell::UnsafeCell;

use super::switch::HCR_EL2_VM;
use crate::environment::MAX_NUM_CPUS;

// Pre-shifted system register encoding constants for use with
// read_sysreg / write_sysreg (`.inst`-based accessors).
//
// Verified against Linux arch/arm64/include/asm/sysreg.h:
//   SYS_ESR_EL12    = sys_reg(3, 5, 5, 2, 0)   ← was CRm=0
//   SYS_SP_EL1      = sys_reg(3, 4, 4, 1, 0)   ← was op1=0
//   SYS_SCTLR_EL12  = sys_reg(3, 5, 1, 0, 0)   ← was op2=2
const SYS_VBAR_EL12: u32 = sys_reg(3, 5, 12, 0, 0);
const SYS_SCTLR_EL12: u32 = sys_reg(3, 5, 1, 0, 0);
const SYS_TCR_EL12: u32 = sys_reg(3, 5, 2, 0, 2);
const SYS_TTBR0_EL12: u32 = sys_reg(3, 5, 2, 0, 0);
const SYS_TTBR1_EL12: u32 = sys_reg(3, 5, 2, 0, 1);
const SYS_MAIR_EL12: u32 = sys_reg(3, 5, 10, 2, 0);
const SYS_AMAIR_EL12: u32 = sys_reg(3, 5, 10, 3, 0);
const SYS_SP_EL1: u32 = sys_reg(3, 4, 4, 1, 0);
const SYS_ELR_EL12: u32 = sys_reg(3, 5, 4, 0, 1);
const SYS_SPSR_EL12: u32 = sys_reg(3, 5, 4, 0, 0);
const SYS_ESR_EL12: u32 = sys_reg(3, 5, 5, 2, 0);
const SYS_FAR_EL12: u32 = sys_reg(3, 5, 6, 0, 0);
const SYS_CPACR_EL12: u32 = sys_reg(3, 5, 1, 0, 2);
const SYS_CONTEXTIDR_EL12: u32 = sys_reg(3, 5, 13, 0, 1);
const SYS_CNTKCTL_EL12: u32 = sys_reg(3, 5, 14, 1, 0);
// At EL2 with E2H set, the names without a suffix mean the EL2 virtual timer.
pub(super) const SYS_CNTV_CTL_EL02: u32 = sys_reg(3, 5, 14, 3, 1);
pub(super) const SYS_CNTV_CVAL_EL02: u32 = sys_reg(3, 5, 14, 3, 2);

/// Build a system register encoding in the pre-shifted format used by
/// read_sysreg / write_sysreg.  `value << 5` yields the instruction bits
/// `[20:5]` per ARM DDI 0487 §C5.2.
const fn sys_reg(op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    (op0 << 14) | (op1 << 11) | (crn << 7) | (crm << 3) | op2
}

#[inline(always)]
fn read_sysreg<const SYSREG: u32>() -> u64 {
    let value: u64;
    // SAFETY: the caller selects a valid system register encoding accessible at
    // EL2 for VHE guest context save/restore.
    unsafe {
        asm!(
            ".inst 0xd5200000 | ({sysreg} << 5) | {rt}",
            sysreg = const SYSREG,
            rt = const 0,
            lateout("x0") value,
            options(nostack),
        );
    }
    value
}

#[inline(always)]
fn write_sysreg<const SYSREG: u32>(value: u64) {
    // SAFETY: the caller selects a valid system register encoding accessible at
    // EL2 for VHE guest context save/restore.
    unsafe {
        asm!(
            ".inst 0xd5000000 | ({sysreg} << 5) | {rt}",
            sysreg = const SYSREG,
            rt = const 0,
            in("x0") value,
            options(nostack),
        );
    }
}

/// Per-CPU slot that holds a `GuestSystemRegs` snapshot captured while the
/// CPU is still executing in guest context (before `HCR_EL2.TGE` is
/// re-asserted).  The slot is written by [`capture_guest_sysregs`] and
/// consumed (taken) by [`GuestSystemRegs::save`].
///
/// Using a plain `static` with `UnsafeCell` is intentional: the hypervisor
/// world-switch path is single-threaded per CPU and the capture/consume
/// sequence is always paired within a single guest-exit handling window.
struct PendingSnapshot(UnsafeCell<Option<GuestSystemRegs>>);

// SAFETY: The snapshot slot is only accessed from the CPU that owns the
// current guest-exit context.  No concurrent access is possible because
// the hypervisor world-switch path runs with interrupts disabled.
unsafe impl Sync for PendingSnapshot {}

static PENDING_GUEST_SYSREGS: [PendingSnapshot; MAX_NUM_CPUS] =
    [const { PendingSnapshot(UnsafeCell::new(None)) }; MAX_NUM_CPUS];

fn current_host_cpu_id_from_mpidr() -> usize {
    let mpidr: u64;

    // SAFETY: MPIDR_EL1 identifies the current physical CPU and is readable at EL2.
    unsafe {
        asm!("mrs {mpidr}, mpidr_el1", mpidr = out(reg) mpidr, options(nostack));
    }

    (mpidr & 0xff) as usize
}

fn pending_guest_sysregs_slot() -> Option<&'static PendingSnapshot> {
    let cpu_id = current_host_cpu_id_from_mpidr();
    PENDING_GUEST_SYSREGS.get(cpu_id)
}

#[inline(always)]
fn guest_context_active() -> bool {
    if !super::super::is_vhe_enabled() {
        return false;
    }

    let hcr_el2: u64;

    // SAFETY: reading HCR_EL2 at EL2 is side-effect free.
    unsafe {
        asm!("mrs {hcr_el2}, hcr_el2", hcr_el2 = out(reg) hcr_el2, options(nostack));
    }

    (hcr_el2 & HCR_EL2_VM) != 0
}

#[inline(always)]
fn read_guest_sysregs() -> GuestSystemRegs {
    let cntvoff_el2: u64;
    let tpidr_el1: u64;
    let tpidr_el0: u64;
    let tpidrro_el0: u64;
    let sp_el0: u64;
    let par_el1: u64;
    let csselr_el1: u64;
    let mdscr_el1: u64;
    let vmpidr_el2: u64;

    let cntv_ctl_el0 = read_sysreg::<{ SYS_CNTV_CTL_EL02 }>();
    // Keep the guest's timer from interrupting the host.
    write_sysreg::<{ SYS_CNTV_CTL_EL02 }>(0);

    // SAFETY: this only reads registers that hold guest state while executing
    // at EL2 in guest context (HCR_EL2.VM=1, TGE=0).
    unsafe {
        asm!(
            "mrs {sp_el0}, sp_el0",
            "mrs {tpidr_el1}, tpidr_el1",
            "mrs {tpidr_el0}, tpidr_el0",
            "mrs {tpidrro_el0}, tpidrro_el0",
            "mrs {cntvoff_el2}, cntvoff_el2",
            "mrs {par_el1}, par_el1",
            "mrs {csselr_el1}, csselr_el1",
            "mrs {mdscr_el1}, mdscr_el1",
            "mrs {vmpidr_el2}, vmpidr_el2",
            sp_el0 = out(reg) sp_el0,
            tpidr_el1 = out(reg) tpidr_el1,
            tpidr_el0 = out(reg) tpidr_el0,
            tpidrro_el0 = out(reg) tpidrro_el0,
            cntvoff_el2 = out(reg) cntvoff_el2,
            par_el1 = out(reg) par_el1,
            csselr_el1 = out(reg) csselr_el1,
            mdscr_el1 = out(reg) mdscr_el1,
            vmpidr_el2 = out(reg) vmpidr_el2,
            options(nostack),
        );
    }

    GuestSystemRegs {
        vbar_el1: read_sysreg::<{ SYS_VBAR_EL12 }>(),
        sctlr_el1: read_sysreg::<{ SYS_SCTLR_EL12 }>(),
        tcr_el1: read_sysreg::<{ SYS_TCR_EL12 }>(),
        tcr2_el1: 0,
        ttbr0_el1: read_sysreg::<{ SYS_TTBR0_EL12 }>(),
        ttbr1_el1: read_sysreg::<{ SYS_TTBR1_EL12 }>(),
        mair_el1: read_sysreg::<{ SYS_MAIR_EL12 }>(),
        amair_el1: read_sysreg::<{ SYS_AMAIR_EL12 }>(),
        pire0_el1: 0,
        pir_el1: 0,
        sp_el1: read_sysreg::<{ SYS_SP_EL1 }>(),
        elr_el1: read_sysreg::<{ SYS_ELR_EL12 }>(),
        spsr_el1: read_sysreg::<{ SYS_SPSR_EL12 }>(),
        esr_el1: read_sysreg::<{ SYS_ESR_EL12 }>(),
        far_el1: read_sysreg::<{ SYS_FAR_EL12 }>(),
        cpacr_el1: read_sysreg::<{ SYS_CPACR_EL12 }>(),
        contextidr_el1: read_sysreg::<{ SYS_CONTEXTIDR_EL12 }>(),
        cntkctl_el1: read_sysreg::<{ SYS_CNTKCTL_EL12 }>(),
        tpidr_el1,
        cntv_ctl_el0,
        cntv_cval_el0: read_sysreg::<{ SYS_CNTV_CVAL_EL02 }>(),
        cntvoff_el2,
        sp_el0,
        tpidr_el0,
        tpidrro_el0,
        par_el1,
        csselr_el1,
        mdscr_el1,
        vmpidr_el2,
    }
}

/// Capture all EL12 guest system registers into a per-CPU snapshot.
///
/// **Must be called while the CPU is still in guest context** (i.e. before
/// `HCR_EL2.TGE` is set and before `HCR_EL2.VM` is cleared).  The captured
/// values are later consumed by [`GuestSystemRegs::save`].
/// # Safety
/// Must be called only while guest context is still active.
pub unsafe extern "C" fn capture_guest_sysregs() {
    publish_guest_sysregs(read_guest_sysregs());
    capture_fault_addresses();
}

/// `HPFAR_EL2` and `FAR_EL2` of the last exit on each CPU, and whether the
/// first is valid.
struct FaultAddresses(UnsafeCell<(u64, u64, bool)>);

// SAFETY: as for `PendingSnapshot`.
unsafe impl Sync for FaultAddresses {}

static FAULT_ADDRESSES: [FaultAddresses; MAX_NUM_CPUS] =
    [const { FaultAddresses(UnsafeCell::new((0, 0, false))) }; MAX_NUM_CPUS];

/// Read the addresses of a stage-2 fault while the guest's stage 1 is loaded.
///
/// The architecture does not define `HPFAR_EL2` for a permission fault outside
/// a stage-1 walk. `FAR_EL2` has to be translated then, which fails if the
/// guest has changed the mapping since.
fn capture_fault_addresses() {
    const S1PTW_AND_FAULT_TYPE: u64 = (1 << 7) | 0x3c;
    const PERMISSION_FAULT: u64 = 0x0c;

    let (esr, far, mut hpfar): (u64, u64, u64);
    // SAFETY: these registers describe the exit at hand and are only read.
    unsafe {
        asm!(
            "mrs {esr}, esr_el2",
            "mrs {far}, far_el2",
            "mrs {hpfar}, hpfar_el2",
            esr = out(reg) esr,
            far = out(reg) far,
            hpfar = out(reg) hpfar,
            options(nomem, nostack),
        );
    }
    let mut valid = true;
    let is_guest_abort = matches!(esr >> 26 & 0x3f, 0x20 | 0x24);
    if is_guest_abort && esr & S1PTW_AND_FAULT_TYPE == PERMISSION_FAULT {
        let par: u64;
        // SAFETY: with TGE clear this uses the guest's translation regime. The
        // guest's PAR_EL1 has been saved already.
        unsafe {
            asm!(
                "at s1e1r, {far}",
                "isb",
                "mrs {par}, par_el1",
                far = in(reg) far,
                par = out(reg) par,
                options(nostack),
            );
        }
        valid = par & 1 == 0;
        hpfar = (par & 0x000f_ffff_ffff_f000) >> 8;
    }
    if let Some(slot) = FAULT_ADDRESSES.get(current_host_cpu_id_from_mpidr()) {
        // SAFETY: only this CPU uses its slot, on its way out of a guest.
        unsafe { *slot.0.get() = (hpfar, far, valid) };
    }
}

/// `HPFAR_EL2` and `FAR_EL2` of this CPU's last guest exit. `None` if the guest
/// has to repeat the access for the first.
pub(super) fn fault_addresses() -> Option<(u64, u64)> {
    let slot = FAULT_ADDRESSES.get(current_host_cpu_id_from_mpidr())?;
    // SAFETY: as in `capture_fault_addresses`.
    let (hpfar, far, valid) = unsafe { *slot.0.get() };
    valid.then_some((hpfar, far))
}

/// Leave the registers of a guest that just exited for the next
/// [`GuestSystemRegs::take_pending`] or [`GuestSystemRegs::save`].
pub(super) fn publish_guest_sysregs(snapshot: GuestSystemRegs) {
    // SAFETY: we are the sole writer; the slot is consumed before the next
    // guest entry so there is no aliasing with a concurrent reader.
    unsafe {
        if let Some(slot) = pending_guest_sysregs_slot() {
            *slot.0.get() = Some(snapshot);
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Default)]
pub struct GuestSystemRegs {
    pub vbar_el1: u64,
    pub sctlr_el1: u64,
    pub tcr_el1: u64,
    pub tcr2_el1: u64,
    pub ttbr0_el1: u64,
    pub ttbr1_el1: u64,
    pub mair_el1: u64,
    pub amair_el1: u64,
    pub pire0_el1: u64,
    pub pir_el1: u64,
    pub sp_el1: u64,
    pub elr_el1: u64,
    pub spsr_el1: u64,
    pub esr_el1: u64,
    pub far_el1: u64,
    pub cpacr_el1: u64,
    pub contextidr_el1: u64,
    pub tpidr_el1: u64,
    pub cntv_ctl_el0: u64,
    pub cntv_cval_el0: u64,
    pub cntvoff_el2: u64,
    pub sp_el0: u64,
    pub tpidr_el0: u64,
    pub tpidrro_el0: u64,
    pub cntkctl_el1: u64,
    pub par_el1: u64,
    pub csselr_el1: u64,
    pub mdscr_el1: u64,
    /// What the guest reads from `MPIDR_EL1`.
    pub vmpidr_el2: u64,
}

impl GuestSystemRegs {
    /// Consume the snapshot previously deposited by [`capture_guest_sysregs`].
    /// If no snapshot is pending, fall back to a live read only while guest
    /// context is still active. Returns `Default` when neither source exists.
    pub fn save() -> Self {
        // SAFETY: we are the sole reader; `capture_guest_sysregs` is always
        // called before this function in the guest-exit path, and the slot is
        // cleared here so it cannot be double-consumed.
        unsafe {
            pending_guest_sysregs_slot()
                .and_then(|slot| (*slot.0.get()).take())
                .unwrap_or_else(|| {
                    if guest_context_active() {
                        read_guest_sysregs()
                    } else {
                        Self::default()
                    }
                })
        }
    }

    pub fn take_pending() -> Option<Self> {
        // SAFETY: this is the same single-consumer slot used by `save`; callers
        // use it in the guest-exit path before the next guest entry.
        unsafe { pending_guest_sysregs_slot().and_then(|slot| (*slot.0.get()).take()) }
    }

    pub fn merge_hardware_snapshot(&mut self, snapshot: Self) {
        let tcr2_el1 = self.tcr2_el1;
        let pire0_el1 = self.pire0_el1;
        let pir_el1 = self.pir_el1;

        *self = snapshot;
        self.tcr2_el1 = tcr2_el1;
        self.pire0_el1 = pire0_el1;
        self.pir_el1 = pir_el1;
    }

    pub fn take_pending_into(&mut self) {
        if let Some(snapshot) = Self::take_pending() {
            self.merge_hardware_snapshot(snapshot);
        }
    }

    pub fn restore(&self) {
        write_sysreg::<{ SYS_VBAR_EL12 }>(self.vbar_el1);
        write_sysreg::<{ SYS_SCTLR_EL12 }>(self.sctlr_el1);
        write_sysreg::<{ SYS_TCR_EL12 }>(self.tcr_el1);
        write_sysreg::<{ SYS_TTBR0_EL12 }>(self.ttbr0_el1);
        write_sysreg::<{ SYS_TTBR1_EL12 }>(self.ttbr1_el1);
        write_sysreg::<{ SYS_MAIR_EL12 }>(self.mair_el1);
        write_sysreg::<{ SYS_AMAIR_EL12 }>(self.amair_el1);
        write_sysreg::<{ SYS_SP_EL1 }>(self.sp_el1);
        write_sysreg::<{ SYS_ELR_EL12 }>(self.elr_el1);
        write_sysreg::<{ SYS_SPSR_EL12 }>(self.spsr_el1);
        write_sysreg::<{ SYS_ESR_EL12 }>(self.esr_el1);
        write_sysreg::<{ SYS_FAR_EL12 }>(self.far_el1);
        write_sysreg::<{ SYS_CPACR_EL12 }>(self.cpacr_el1);
        write_sysreg::<{ SYS_CONTEXTIDR_EL12 }>(self.contextidr_el1);
        write_sysreg::<{ SYS_CNTKCTL_EL12 }>(self.cntkctl_el1);

        write_sysreg::<{ SYS_CNTV_CVAL_EL02 }>(self.cntv_cval_el0);
        write_sysreg::<{ SYS_CNTV_CTL_EL02 }>(self.cntv_ctl_el0);

        // SAFETY: these registers hold guest state while a guest is loaded, and
        // the kernel executes at EL2.
        unsafe {
            asm!(
                "msr tpidr_el1, {tpidr_el1}",
                "msr cntvoff_el2, {cntvoff_el2}",
                "msr sp_el0, {sp_el0}",
                "msr tpidr_el0, {tpidr_el0}",
                "msr tpidrro_el0, {tpidrro_el0}",
                "msr par_el1, {par_el1}",
                "msr csselr_el1, {csselr_el1}",
                "msr mdscr_el1, {mdscr_el1}",
                "msr vmpidr_el2, {vmpidr_el2}",
                tpidr_el1 = in(reg) self.tpidr_el1,
                cntvoff_el2 = in(reg) self.cntvoff_el2,
                sp_el0 = in(reg) self.sp_el0,
                tpidr_el0 = in(reg) self.tpidr_el0,
                tpidrro_el0 = in(reg) self.tpidrro_el0,
                par_el1 = in(reg) self.par_el1,
                csselr_el1 = in(reg) self.csselr_el1,
                mdscr_el1 = in(reg) self.mdscr_el1,
                vmpidr_el2 = in(reg) self.vmpidr_el2,
                options(nostack),
            );
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct HypervisorSystemRegs {
    pub hcr_el2: u64,
    pub vttbr_el2: u64,
    pub vtcr_el2: u64,
    pub sctlr_el2: u64,
    pub tcr_el2: u64,
    pub ttbr0_el2: u64,
    pub cptr_el2: u64,
    pub cnthctl_el2: u64,
}

impl HypervisorSystemRegs {
    pub fn save() -> Self {
        let hcr_el2: u64;
        let vttbr_el2: u64;
        let vtcr_el2: u64;
        let sctlr_el2: u64;
        let tcr_el2: u64;
        let ttbr0_el2: u64;
        let cptr_el2: u64;
        let cnthctl_el2: u64;

        // SAFETY: host EL2 register state is captured while the kernel is
        // executing at EL2 in VHE mode.
        unsafe {
            asm!(
                "mrs {hcr_el2}, hcr_el2",
                "mrs {vttbr_el2}, vttbr_el2",
                "mrs {vtcr_el2}, vtcr_el2",
                "mrs {sctlr_el2}, sctlr_el2",
                "mrs {tcr_el2}, tcr_el2",
                "mrs {ttbr0_el2}, ttbr0_el2",
                "mrs {cptr_el2}, cptr_el2",
                "mrs {cnthctl_el2}, cnthctl_el2",
                hcr_el2 = out(reg) hcr_el2,
                vttbr_el2 = out(reg) vttbr_el2,
                vtcr_el2 = out(reg) vtcr_el2,
                sctlr_el2 = out(reg) sctlr_el2,
                tcr_el2 = out(reg) tcr_el2,
                ttbr0_el2 = out(reg) ttbr0_el2,
                cptr_el2 = out(reg) cptr_el2,
                cnthctl_el2 = out(reg) cnthctl_el2,
                options(nostack),
            );
        }

        Self {
            hcr_el2,
            vttbr_el2,
            vtcr_el2,
            sctlr_el2,
            tcr_el2,
            ttbr0_el2,
            cptr_el2,
            cnthctl_el2,
        }
    }

    pub fn restore(&self) {
        // SAFETY: host EL2 register state is restored before resuming host EL2
        // execution in the hypervisor world-switch path.
        unsafe {
            asm!(
                "msr hcr_el2, {hcr_el2}",
                "msr vttbr_el2, {vttbr_el2}",
                "msr vtcr_el2, {vtcr_el2}",
                "msr sctlr_el2, {sctlr_el2}",
                "msr tcr_el2, {tcr_el2}",
                "msr ttbr0_el2, {ttbr0_el2}",
                "msr cptr_el2, {cptr_el2}",
                "msr cnthctl_el2, {cnthctl_el2}",
                "isb",
                hcr_el2 = in(reg) self.hcr_el2,
                vttbr_el2 = in(reg) self.vttbr_el2,
                vtcr_el2 = in(reg) self.vtcr_el2,
                sctlr_el2 = in(reg) self.sctlr_el2,
                tcr_el2 = in(reg) self.tcr_el2,
                ttbr0_el2 = in(reg) self.ttbr0_el2,
                cptr_el2 = in(reg) self.cptr_el2,
                cnthctl_el2 = in(reg) self.cnthctl_el2,
                options(nostack),
            );
        }
    }
}
