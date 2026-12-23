//! The hypervisor on a CPU without VHE: the kernel runs at EL1 and calls the
//! EL2 monitor (`super::monitor`).
//!
//! Guest and host share the EL1 registers here, so the monitor swaps them on
//! every entry and exit. What the VHE path keeps in EL2 registers between
//! entries, this one keeps in the CPU's [`WorldContext`].

use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};

use super::guest_vcpu::GuestVcpu;
use super::monitor::{self, WorldContext};
use super::sysreg::publish_guest_sysregs;
use super::vgic::VgicCpu;
use crate::arch::Trapframe;
use crate::environment::{MAX_NUM_CPUS, PAGE_SIZE};
use crate::sync::Once;
use crate::vm::addr::kernel_virt_to_phys;

const ENTRIES: usize = PAGE_SIZE / core::mem::size_of::<u64>();
/// The root, and for the code and the contexts a table of each lower level.
/// The contexts may cross into a second last-level table.
const TABLES: usize = 10;

const DESC_VALID_TABLE: u64 = 0b11;
const DESC_PAGE: u64 = 0b11;
/// AP[1] is RES1 in the EL2 regime.
const DESC_AP_RES1: u64 = 1 << 6;
const DESC_READ_ONLY: u64 = 1 << 7;
const DESC_INNER_SHAREABLE: u64 = 0b11 << 8;
const DESC_ACCESSED: u64 = 1 << 10;
const DESC_XN: u64 = 1 << 54;
const DESC_ADDRESS: u64 = 0x0000_ffff_ffff_f000;

/// Attribute 0 is Normal Write-Back memory.
const MAIR_EL2: u64 = 0xff;
/// RES1 bits, 48-bit addresses, 4 KiB pages, Write-Back Inner Shareable
/// walks. The physical address size comes from the CPU.
const TCR_EL2: u64 = (1 << 31) | (1 << 23) | (0b11 << 12) | (0b01 << 10) | (0b01 << 8) | 16;
const TCR_EL2_PS_SHIFT: u64 = 16;
const TCR_EL2_PS_48BIT: u64 = 5;
/// RES1 bits, M, C, SA, I and WXN.
const SCTLR_EL2: u64 = 0x30c5_0830 | 1 | (1 << 2) | (1 << 3) | (1 << 12) | (1 << 19);

#[repr(C, align(4096))]
struct Tables(UnsafeCell<[[u64; ENTRIES]; TABLES]>);

// SAFETY: written once, under `ROOT`, before any CPU walks them.
unsafe impl Sync for Tables {}

static EL2_TABLES: Tables = Tables(UnsafeCell::new([[0; ENTRIES]; TABLES]));
/// Physical address of the EL2 root table.
static ROOT: Once<u64> = Once::new();

#[repr(transparent)]
struct ContextSlot(UnsafeCell<WorldContext>);

// SAFETY: each CPU uses only its own slot, with interrupts disabled, and the
// monitor uses it only during that CPU's call.
unsafe impl Sync for ContextSlot {}

// SAFETY: WorldContext holds only integers, for which zero is valid.
static CONTEXTS: [ContextSlot; MAX_NUM_CPUS] =
    [const { ContextSlot(UnsafeCell::new(unsafe { core::mem::zeroed() })) }; MAX_NUM_CPUS];

/// `ICH_VTR_EL2`, or `NO_VGIC` until a CPU enabled the virtual GIC.
static VGIC_TYPE: AtomicU64 = AtomicU64::new(NO_VGIC);
const NO_VGIC: u64 = u64::MAX;

fn call(function: u64, args: [u64; 5]) -> u64 {
    let mut result = function;
    // SAFETY: the monitor follows the procedure call standard for what it may
    // clobber, and returns here at EL1.
    unsafe {
        asm!(
            "hvc #0",
            inout("x0") result,
            inout("x1") args[0] => _,
            inout("x2") args[1] => _,
            inout("x3") args[2] => _,
            inout("x4") args[3] => _,
            inout("x5") args[4] => _,
            clobber_abi("C"),
            options(nostack),
        );
    }
    result
}

/// Let this CPU's EL1 use the GICv3 system registers, which the monitor
/// shares with guests. Call it on every CPU before the GIC driver starts.
pub(crate) fn enable_gic() {
    let vtr = call(monitor::CALL_ENABLE_GIC, [0; 5]);
    VGIC_TYPE.store(vtr, Ordering::Release);
}

/// Whether guests can run: they need the GICv3 virtual interface.
pub(crate) fn is_available() -> bool {
    VGIC_TYPE.load(Ordering::Acquire) != NO_VGIC
}

/// `ICH_VTR_EL2`.
pub(super) fn vgic_type() -> u64 {
    VGIC_TYPE.load(Ordering::Acquire)
}

/// Turn on the EL2 MMU of this CPU, after which it can run guests.
pub(super) fn init_cpu(vtcr_el2: u64) {
    let root = *ROOT.call_once(build_tables);
    let features: u64;
    // SAFETY: reading an ID register has no side effects.
    unsafe { asm!("mrs {}, id_aa64mmfr0_el1", out(reg) features, options(nomem, nostack)) };
    let address_size = (features & 0xf).min(TCR_EL2_PS_48BIT);
    let tcr = TCR_EL2 | (address_size << TCR_EL2_PS_SHIFT);
    let result = call(
        monitor::CALL_INIT,
        [root, tcr, MAIR_EL2, SCTLR_EL2, vtcr_el2],
    );
    assert_eq!(result, 0, "the EL2 monitor did not start");
}

/// Map the monitor's code and the contexts at their physical addresses.
fn build_tables() -> u64 {
    // SAFETY: `ROOT` runs this once, and no CPU uses the tables yet.
    let tables = unsafe { &mut *EL2_TABLES.0.get() };
    let base = kernel_virt_to_phys(EL2_TABLES.0.get() as usize);
    let mut used = 1;
    let attributes = DESC_PAGE | DESC_AP_RES1 | DESC_INNER_SHAREABLE | DESC_ACCESSED;
    let mut map = |start: usize, end: usize, permissions: u64| {
        for page in (start..end).step_by(PAGE_SIZE) {
            let paddr = kernel_virt_to_phys(page);
            let mut table = 0;
            for shift in [39, 30, 21] {
                let index = (paddr >> shift) as usize % ENTRIES;
                if tables[table][index] == 0 {
                    assert!(used < TABLES, "EL2 page tables are full");
                    tables[table][index] = (base + (used * PAGE_SIZE) as u64) | DESC_VALID_TABLE;
                    used += 1;
                }
                table = ((tables[table][index] & DESC_ADDRESS) - base) as usize / PAGE_SIZE;
            }
            tables[table][(paddr >> 12) as usize % ENTRIES] = paddr | attributes | permissions;
        }
    };
    let (start, end) = monitor::code_range();
    map(start, end, DESC_READ_ONLY);
    let contexts = CONTEXTS.as_ptr() as usize;
    map(
        contexts,
        contexts + core::mem::size_of_val(&CONTEXTS),
        DESC_XN,
    );
    // The tables must be complete before this CPU or another walks them.
    // SAFETY: a barrier has no other effect.
    unsafe { asm!("dsb ish", options(nostack)) };
    base
}

/// This CPU's context. The caller keeps interrupts disabled while it uses it.
fn context() -> *mut WorldContext {
    CONTEXTS[crate::arch::get_cpu().get_cpuid()].0.get()
}

/// The stage-2 tables and VMID the next entry on this CPU uses.
pub(super) fn set_vttbr(vttbr: u64) {
    // SAFETY: this CPU's own slot, outside a call to the monitor.
    unsafe { (*context()).vttbr = vttbr };
}

/// The vCPU this CPU ran is leaving it.
pub(super) fn retire_guest() {
    set_vttbr(0);
}

/// Have the next entry on this CPU load the virtual CPU interface.
pub(super) fn load_vgic(interface: &VgicCpu) {
    // SAFETY: this CPU's own slot, outside a call to the monitor.
    let context = unsafe { &mut *context() };
    context.ich_hcr = interface.hcr;
    context.ich_vmcr = interface.vmcr;
    context.ich_lr = interface.lrs;
    context.num_lrs = interface.num_lrs as u64;
    context.ich_ap0r = interface.ap0r;
    context.ich_ap1r = interface.ap1r;
    context.num_aprs = interface.num_aprs as u64;
}

/// The virtual CPU interface as this CPU's last guest left it.
pub(super) fn store_vgic(interface: &mut VgicCpu) {
    // SAFETY: this CPU's own slot, outside a call to the monitor.
    let context = unsafe { &*context() };
    interface.hcr = context.ich_hcr;
    interface.vmcr = context.ich_vmcr;
    let count = context.num_lrs as usize;
    interface.lrs[..count].copy_from_slice(&context.ich_lr[..count]);
    interface.ap0r = context.ich_ap0r;
    interface.ap1r = context.ich_ap1r;
}

/// `HPFAR_EL2` and `FAR_EL2` of the last exit on this CPU.
pub(super) fn fault_addresses() -> (u64, u64) {
    // SAFETY: this CPU's own slot, outside a call to the monitor.
    let context = unsafe { &*context() };
    (context.hpfar, context.far)
}

/// Run the guest until it exits, as `arch_run_guest_loop` does with VHE.
pub(super) fn run(trapframe: &mut Trapframe, vcpu: &GuestVcpu) {
    let slot = context();
    {
        // SAFETY: this CPU's own slot, outside a call to the monitor.
        let context = unsafe { &mut *slot };
        let (gpr, pc, pstate) = vcpu.entry_state();
        context.gpr = *gpr;
        context.elr = pc;
        context.spsr = pstate;
        context.sysregs = vcpu.sysregs.clone();
    }
    call(
        monitor::CALL_RUN,
        [kernel_virt_to_phys(slot as usize), 0, 0, 0, 0],
    );
    // SAFETY: the monitor has returned, so the slot is this CPU's again.
    let context = unsafe { &*slot };
    for (register, value) in trapframe.regs.reg.iter_mut().zip(context.gpr) {
        *register = value as usize;
    }
    trapframe.sp = context.sysregs.sp_el1;
    trapframe.elr = context.elr;
    trapframe.spsr = context.spsr;
    trapframe.esr_el1 = if context.cause == monitor::CAUSE_SYNC {
        context.esr
    } else {
        context.cause
    };
    publish_guest_sysregs(context.sysregs.clone());
}

/// Invalidate the translations of the VM installed on this CPU, on this CPU.
pub(super) fn flush_vm_local() {
    // SAFETY: this CPU's own slot, outside a call to the monitor.
    let vttbr = unsafe { (*context()).vttbr };
    call(monitor::CALL_FLUSH_VM_LOCAL, [vttbr, 0, 0, 0, 0]);
}

/// Invalidate the translations of the VM installed on this CPU, on every CPU.
pub(super) fn flush_vm() {
    // SAFETY: this CPU's own slot, outside a call to the monitor.
    let vttbr = unsafe { (*context()).vttbr };
    call(monitor::CALL_FLUSH_VM, [vttbr, 0, 0, 0, 0]);
}

/// Invalidate the translations of every VM, and the host's, on this CPU.
pub(super) fn flush_all_local() {
    call(monitor::CALL_FLUSH_ALL_LOCAL, [0; 5]);
}

/// Invalidate the translations of every VM, and the host's, on every CPU.
pub(super) fn flush_all() {
    call(monitor::CALL_FLUSH_ALL, [0; 5]);
}
