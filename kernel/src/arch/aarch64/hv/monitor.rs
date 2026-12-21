//! The part of the hypervisor that stays at EL2 on a CPU without VHE.
//!
//! Such a CPU cannot run the kernel at EL2, so the kernel runs at EL1 and
//! calls this monitor with `hvc` for what only EL2 can do: switch to a guest
//! and back, and invalidate guest translations. `super::nvhe` is the kernel's
//! side of these calls.
//!
//! The monitor is assembly without a stack. Boot code points `VBAR_EL2` at
//! [`el2_monitor_host_vectors`] before it leaves EL2. Until [`CALL_INIT`]
//! turns on the EL2 MMU, the monitor touches no memory but its own code. After
//! that it sees only that code and the [`WorldContext`] of each CPU, at their
//! physical addresses.

use core::arch::global_asm;
use core::mem::offset_of;

use super::switch::{HCR_EL2_E2H, HCR_EL2_GUEST};
use super::sysreg::GuestSystemRegs;

/// Turns on the EL2 MMU of the calling CPU. x1: `TTBR0_EL2`, x2: `TCR_EL2`,
/// x3: `MAIR_EL2`, x4: `SCTLR_EL2`, x5: `VTCR_EL2`.
pub(super) const CALL_INIT: u64 = 1;
/// Lets EL1 use the GICv3 system registers. Returns `ICH_VTR_EL2`.
pub(super) const CALL_ENABLE_GIC: u64 = 2;
/// Runs the guest in the [`WorldContext`] at physical address x1 until it
/// exits.
pub(super) const CALL_RUN: u64 = 3;
/// Invalidates the translations of the VMID in x1, in the format of
/// `VTTBR_EL2`, on the calling CPU.
pub(super) const CALL_FLUSH_VM_LOCAL: u64 = 4;
/// As [`CALL_FLUSH_VM_LOCAL`], on every CPU.
pub(super) const CALL_FLUSH_VM: u64 = 5;
/// Invalidates every EL1 and EL0 translation on the calling CPU.
pub(super) const CALL_FLUSH_ALL_LOCAL: u64 = 6;
/// As [`CALL_FLUSH_ALL_LOCAL`], on every CPU.
pub(super) const CALL_FLUSH_ALL: u64 = 7;

/// The guest exited through a synchronous exception, described by `esr`.
pub(super) const CAUSE_SYNC: u64 = 0;
/// The guest exited for an interrupt of the host.
const CAUSE_IRQ: u64 = 1;

const HCR_EL2_GUEST_NVHE: u64 = HCR_EL2_GUEST & !HCR_EL2_E2H;
/// Without VHE, bits 0 and 1 let EL1 and EL0 use the physical counter and
/// timer. The host does, and a guest's accesses trap.
const CNTHCTL_EL2_HOST: u64 = 0b11;
const CNTHCTL_EL2_GUEST: u64 = 0;

/// One CPU's state on both sides of a world switch.
#[repr(C, align(4096))]
pub(super) struct WorldContext {
    /// Guest x0 to x30. The exit path stores through `SP_EL2`, which points
    /// here, before it has a free register.
    pub gpr: [u64; 31],
    pub elr: u64,
    pub spsr: u64,
    pub vttbr: u64,
    pub sysregs: GuestSystemRegs,
    pub ich_hcr: u64,
    pub ich_vmcr: u64,
    pub ich_lr: [u64; 16],
    pub num_lrs: u64,
    /// Why the guest exited: [`CAUSE_SYNC`], [`CAUSE_IRQ`], 2 for an FIQ
    /// or 3 for an SError.
    pub cause: u64,
    pub esr: u64,
    pub far: u64,
    /// The page of the faulting IPA, in the format of `HPFAR_EL2`.
    pub hpfar: u64,
    /// Host x18 to x30.
    host_gpr: [u64; 13],
    host_elr: u64,
    host_spsr: u64,
    host_hcr: u64,
    host_sysregs: GuestSystemRegs,
}

unsafe extern "C" {
    static el2_monitor_start: u8;
    static el2_monitor_end: u8;
}

/// The page-aligned bounds of the monitor's code, as kernel addresses.
pub(super) fn code_range() -> (usize, usize) {
    (
        (&raw const el2_monitor_start) as usize,
        (&raw const el2_monitor_end) as usize,
    )
}

global_asm!(
    // Moves the EL1 state that guest and host share between the registers and
    // the GuestSystemRegs at \base + \offset. Clobbers x9 and x10.
    // TCR2_EL1 and the permission indirection registers are left out, as no CPU
    // without VHE has them.
    ".macro el2_sysreg_pair op, base, offset, first, rega, second, regb",
    ".ifc \\op, save",
    "mrs x9, \\rega",
    "mrs x10, \\regb",
    "str x9, [\\base, #(\\offset + \\first)]",
    "str x10, [\\base, #(\\offset + \\second)]",
    ".else",
    "ldr x9, [\\base, #(\\offset + \\first)]",
    "ldr x10, [\\base, #(\\offset + \\second)]",
    "msr \\rega, x9",
    "msr \\regb, x10",
    ".endif",
    ".endm",
    ".macro el2_sysregs op, base, offset",
    "el2_sysreg_pair \\op, \\base, \\offset, {sctlr}, sctlr_el1, {tcr}, tcr_el1",
    "el2_sysreg_pair \\op, \\base, \\offset, {ttbr0}, ttbr0_el1, {ttbr1}, ttbr1_el1",
    "el2_sysreg_pair \\op, \\base, \\offset, {mair}, mair_el1, {amair}, amair_el1",
    "el2_sysreg_pair \\op, \\base, \\offset, {vbar}, vbar_el1, {sp_el1}, sp_el1",
    "el2_sysreg_pair \\op, \\base, \\offset, {elr}, elr_el1, {spsr}, spsr_el1",
    "el2_sysreg_pair \\op, \\base, \\offset, {esr}, esr_el1, {far}, far_el1",
    "el2_sysreg_pair \\op, \\base, \\offset, {cpacr}, cpacr_el1, {contextidr}, contextidr_el1",
    "el2_sysreg_pair \\op, \\base, \\offset, {tpidr_el1}, tpidr_el1, {sp_el0}, sp_el0",
    "el2_sysreg_pair \\op, \\base, \\offset, {tpidr_el0}, tpidr_el0, {tpidrro}, tpidrro_el0",
    "el2_sysreg_pair \\op, \\base, \\offset, {cntkctl}, cntkctl_el1, {cntvoff}, cntvoff_el2",
    "el2_sysreg_pair \\op, \\base, \\offset, {cntv_cval}, cntv_cval_el0, {cntv_ctl}, cntv_ctl_el0",
    ".endm",
    // Saves or restores the list registers the CPU has. Clobbers x9 and x10.
    ".macro el2_list_register op, base, index",
    "cmp x10, #\\index",
    "b.ls 9f",
    ".ifc \\op, save",
    "mrs x9, ich_lr\\index\\()_el2",
    "str x9, [\\base, #({ich_lr} + 8 * \\index)]",
    ".else",
    "ldr x9, [\\base, #({ich_lr} + 8 * \\index)]",
    "msr ich_lr\\index\\()_el2, x9",
    ".endif",
    ".endm",
    ".macro el2_list_registers op, base",
    "ldr x10, [\\base, #{num_lrs}]",
    ".irp index, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15",
    "el2_list_register \\op, \\base, \\index",
    ".endr",
    "9:",
    ".endm",
    ".macro el2_vector target",
    ".balign 0x80",
    "b \\target",
    ".endm",
    ".macro el2_guest_vector cause",
    ".balign 0x80",
    "stp x0, x1, [sp]",
    "mov x0, #\\cause",
    "b el2_monitor_guest_exit",
    ".endm",
    //
    ".pushsection .text.el2_monitor, \"ax\", %progbits",
    ".balign 4096",
    ".global el2_monitor_start",
    "el2_monitor_start:",
    // While the host runs.
    ".global el2_monitor_host_vectors",
    "el2_monitor_host_vectors:",
    ".rept 8",
    "el2_vector el2_monitor_fault",
    ".endr",
    "el2_vector el2_monitor_host_call",
    ".rept 7",
    "el2_vector el2_monitor_fault",
    ".endr",
    // While a guest runs. SP_EL2 is this CPU's WorldContext.
    ".balign 2048",
    "el2_monitor_guest_vectors:",
    ".rept 8",
    "el2_vector el2_monitor_fault",
    ".endr",
    "el2_guest_vector 0",
    "el2_guest_vector 1",
    "el2_guest_vector 2",
    "el2_guest_vector 3",
    ".rept 4",
    "el2_vector el2_monitor_fault",
    ".endr",
    ".balign 0x80",
    // An exception the monitor does not expect: there is nobody to tell.
    "el2_monitor_fault:",
    "wfe",
    "b el2_monitor_fault",
    //
    // A synchronous exception from the host. Only hvc may use more registers
    // than TPIDR_EL2 can keep.
    "el2_monitor_host_call:",
    "msr tpidr_el2, x0",
    "mrs x0, esr_el2",
    "lsr x0, x0, #26",
    "cmp x0, #0x16",
    "mrs x0, tpidr_el2",
    "b.ne el2_monitor_reflect",
    "cmp x0, #{call_run}",
    "b.eq el2_monitor_run",
    "cmp x0, #{call_flush_vm_local}",
    "b.eq 4f",
    "cmp x0, #{call_flush_vm}",
    "b.eq 5f",
    "cmp x0, #{call_flush_all_local}",
    "b.eq 6f",
    "cmp x0, #{call_flush_all}",
    "b.eq 7f",
    "cmp x0, #{call_enable_gic}",
    "b.eq 2f",
    "cmp x0, #{call_init}",
    "b.eq 1f",
    "mov x0, #-1",
    "eret",
    // CALL_INIT
    "1:",
    "msr ttbr0_el2, x1",
    "msr tcr_el2, x2",
    "msr mair_el2, x3",
    "msr vtcr_el2, x5",
    "isb",
    "tlbi alle2",
    "dsb nsh",
    "ic iallu",
    "dsb nsh",
    "isb",
    "msr sctlr_el2, x4",
    "isb",
    "mov x0, #0",
    "eret",
    // CALL_ENABLE_GIC
    "2:",
    // ICC_SRE_EL2.{{SRE, Enable}}
    "mrs x1, S3_4_C12_C9_5",
    "mov x2, #0x9",
    "orr x1, x1, x2",
    "msr S3_4_C12_C9_5, x1",
    "isb",
    "msr ich_hcr_el2, xzr",
    "mrs x0, ich_vtr_el2",
    "isb",
    "eret",
    // CALL_FLUSH_VM_LOCAL and CALL_FLUSH_VM: the VMID to invalidate is the one
    // in VTTBR_EL2, which is 0 whenever the host runs.
    "4:",
    "msr vttbr_el2, x1",
    "isb",
    "dsb nshst",
    "tlbi vmalls12e1",
    "dsb nsh",
    "b 8f",
    "5:",
    "msr vttbr_el2, x1",
    "isb",
    "dsb ish",
    "tlbi vmalls12e1is",
    "dsb ish",
    "8:",
    "msr vttbr_el2, xzr",
    "isb",
    "mov x0, #0",
    "eret",
    // CALL_FLUSH_ALL_LOCAL and CALL_FLUSH_ALL
    "6:",
    "dsb nshst",
    "tlbi alle1",
    "dsb nsh",
    "isb",
    "mov x0, #0",
    "eret",
    "7:",
    "dsb ish",
    "tlbi alle1is",
    "dsb ish",
    "isb",
    "mov x0, #0",
    "eret",
    //
    // Something the host did trapped to EL2. Give it to the kernel's own
    // handler as if it had been taken to EL1, which reports it.
    "el2_monitor_reflect:",
    "mrs x0, esr_el2",
    "msr esr_el1, x0",
    "mrs x0, far_el2",
    "msr far_el1, x0",
    "mrs x0, elr_el2",
    "msr elr_el1, x0",
    "mrs x0, spsr_el2",
    "msr spsr_el1, x0",
    "tst x0, #0xf",
    "mrs x0, vbar_el1",
    "b.eq 1f",
    "add x0, x0, #0x200",
    "b 2f",
    "1:",
    "add x0, x0, #0x400",
    "2:",
    "msr elr_el2, x0",
    "mov x0, #0x3c5",
    "msr spsr_el2, x0",
    "mrs x0, tpidr_el2",
    "eret",
    //
    // CALL_RUN. A procedure call for the host: x0 to x17 are free.
    "el2_monitor_run:",
    "mov sp, x1",
    "add x2, x1, #{host_gpr}",
    "stp x18, x19, [x2, #0]",
    "stp x20, x21, [x2, #16]",
    "stp x22, x23, [x2, #32]",
    "stp x24, x25, [x2, #48]",
    "stp x26, x27, [x2, #64]",
    "stp x28, x29, [x2, #80]",
    "str x30, [x2, #96]",
    "mrs x9, elr_el2",
    "mrs x10, spsr_el2",
    "str x9, [x1, #{host_elr}]",
    "str x10, [x1, #{host_spsr}]",
    "mrs x9, hcr_el2",
    "str x9, [x1, #{host_hcr}]",
    "el2_sysregs save, x1, {host_sysregs}",
    // From here until the host's registers are back, EL1 belongs to the guest.
    "ldr x9, [x1, #{vttbr}]",
    "msr vttbr_el2, x9",
    "el2_sysregs load, x1, {sysregs}",
    "ldr x9, [x1, #{ich_vmcr}]",
    "msr ich_vmcr_el2, x9",
    "el2_list_registers load, x1",
    "ldr x9, [x1, #{ich_hcr}]",
    "msr ich_hcr_el2, x9",
    "mov x9, #{cnthctl_guest}",
    "msr cnthctl_el2, x9",
    "ldr x9, ={hcr_guest}",
    "msr hcr_el2, x9",
    "adr x9, el2_monitor_guest_vectors",
    "msr vbar_el2, x9",
    "ldr x9, [x1, #{elr_el2}]",
    "ldr x10, [x1, #{spsr_el2}]",
    "msr elr_el2, x9",
    "msr spsr_el2, x10",
    "ldp x2, x3, [x1, #16]",
    "ldp x4, x5, [x1, #32]",
    "ldp x6, x7, [x1, #48]",
    "ldp x8, x9, [x1, #64]",
    "ldp x10, x11, [x1, #80]",
    "ldp x12, x13, [x1, #96]",
    "ldp x14, x15, [x1, #112]",
    "ldp x16, x17, [x1, #128]",
    "ldp x18, x19, [x1, #144]",
    "ldp x20, x21, [x1, #160]",
    "ldp x22, x23, [x1, #176]",
    "ldp x24, x25, [x1, #192]",
    "ldp x26, x27, [x1, #208]",
    "ldp x28, x29, [x1, #224]",
    "ldr x30, [x1, #240]",
    "ldp x0, x1, [x1]",
    "eret",
    //
    // x0 is the cause; the guest's x0 and x1 are stored already.
    "el2_monitor_guest_exit:",
    "mov x1, sp",
    "stp x2, x3, [x1, #16]",
    "stp x4, x5, [x1, #32]",
    "stp x6, x7, [x1, #48]",
    "stp x8, x9, [x1, #64]",
    "stp x10, x11, [x1, #80]",
    "stp x12, x13, [x1, #96]",
    "stp x14, x15, [x1, #112]",
    "stp x16, x17, [x1, #128]",
    "stp x18, x19, [x1, #144]",
    "stp x20, x21, [x1, #160]",
    "stp x22, x23, [x1, #176]",
    "stp x24, x25, [x1, #192]",
    "stp x26, x27, [x1, #208]",
    "stp x28, x29, [x1, #224]",
    "str x30, [x1, #240]",
    "str x0, [x1, #{cause}]",
    "mrs x9, elr_el2",
    "mrs x10, spsr_el2",
    "str x9, [x1, #{elr_el2}]",
    "str x10, [x1, #{spsr_el2}]",
    "mrs x9, esr_el2",
    "mrs x10, far_el2",
    "str x9, [x1, #{esr_el2}]",
    "str x10, [x1, #{far_el2}]",
    "mrs x9, hpfar_el2",
    "str x9, [x1, #{hpfar_el2}]",
    // For a permission fault outside a stage-1 walk the architecture does not
    // define HPFAR_EL2. Translate FAR_EL2 instead, while the guest's stage 1
    // is still loaded.
    "cbnz x0, 2f",
    "mrs x9, esr_el2",
    "ubfx x10, x9, #26, #6",
    "bic x10, x10, #4",
    "cmp x10, #0x20",
    "b.ne 2f",
    // S1PTW and the type of fault, without its level.
    "mov x10, #0xbc",
    "and x10, x9, x10",
    "cmp x10, #0x0c",
    "b.ne 2f",
    "mrs x10, par_el1",
    "mrs x9, far_el2",
    "at s1e1r, x9",
    "isb",
    "mrs x9, par_el1",
    "msr par_el1, x10",
    "tbnz x9, #0, 1f",
    "ubfx x9, x9, #12, #36",
    "lsl x9, x9, #4",
    "str x9, [x1, #{hpfar_el2}]",
    "b 2f",
    // The guest has changed the mapping since. Pass this off as an interrupt,
    // after which the host has the guest try again.
    "1:",
    "mov x9, #{cause_irq}",
    "str x9, [x1, #{cause}]",
    "2:",
    "el2_sysregs save, x1, {sysregs}",
    "mrs x9, ich_hcr_el2",
    "mrs x10, ich_vmcr_el2",
    "str x9, [x1, #{ich_hcr}]",
    "str x10, [x1, #{ich_vmcr}]",
    "el2_list_registers save, x1",
    "msr ich_hcr_el2, xzr",
    // The host's own translations carry VMID 0.
    "msr vttbr_el2, xzr",
    "ldr x9, [x1, #{host_hcr}]",
    "msr hcr_el2, x9",
    "mov x9, #{cnthctl_host}",
    "msr cnthctl_el2, x9",
    "adr x9, el2_monitor_host_vectors",
    "msr vbar_el2, x9",
    // This also stops the guest's timer, as the host leaves CNTV off.
    "el2_sysregs load, x1, {host_sysregs}",
    "ldr x9, [x1, #{host_elr}]",
    "ldr x10, [x1, #{host_spsr}]",
    "msr elr_el2, x9",
    "msr spsr_el2, x10",
    "add x2, x1, #{host_gpr}",
    "ldp x18, x19, [x2, #0]",
    "ldp x20, x21, [x2, #16]",
    "ldp x22, x23, [x2, #32]",
    "ldp x24, x25, [x2, #48]",
    "ldp x26, x27, [x2, #64]",
    "ldp x28, x29, [x2, #80]",
    "ldr x30, [x2, #96]",
    "mov x0, #0",
    "eret",
    ".ltorg",
    ".balign 4096",
    ".global el2_monitor_end",
    "el2_monitor_end:",
    ".popsection",
    ".purgem el2_sysreg_pair",
    ".purgem el2_sysregs",
    ".purgem el2_list_register",
    ".purgem el2_list_registers",
    ".purgem el2_vector",
    ".purgem el2_guest_vector",
    call_init = const CALL_INIT,
    call_enable_gic = const CALL_ENABLE_GIC,
    call_run = const CALL_RUN,
    call_flush_vm_local = const CALL_FLUSH_VM_LOCAL,
    call_flush_vm = const CALL_FLUSH_VM,
    call_flush_all_local = const CALL_FLUSH_ALL_LOCAL,
    call_flush_all = const CALL_FLUSH_ALL,
    cause_irq = const CAUSE_IRQ,
    hcr_guest = const HCR_EL2_GUEST_NVHE,
    cnthctl_host = const CNTHCTL_EL2_HOST,
    cnthctl_guest = const CNTHCTL_EL2_GUEST,
    elr_el2 = const offset_of!(WorldContext, elr),
    spsr_el2 = const offset_of!(WorldContext, spsr),
    vttbr = const offset_of!(WorldContext, vttbr),
    sysregs = const offset_of!(WorldContext, sysregs),
    ich_hcr = const offset_of!(WorldContext, ich_hcr),
    ich_vmcr = const offset_of!(WorldContext, ich_vmcr),
    ich_lr = const offset_of!(WorldContext, ich_lr),
    num_lrs = const offset_of!(WorldContext, num_lrs),
    cause = const offset_of!(WorldContext, cause),
    esr_el2 = const offset_of!(WorldContext, esr),
    far_el2 = const offset_of!(WorldContext, far),
    hpfar_el2 = const offset_of!(WorldContext, hpfar),
    host_gpr = const offset_of!(WorldContext, host_gpr),
    host_elr = const offset_of!(WorldContext, host_elr),
    host_spsr = const offset_of!(WorldContext, host_spsr),
    host_hcr = const offset_of!(WorldContext, host_hcr),
    host_sysregs = const offset_of!(WorldContext, host_sysregs),
    vbar = const offset_of!(GuestSystemRegs, vbar_el1),
    sctlr = const offset_of!(GuestSystemRegs, sctlr_el1),
    tcr = const offset_of!(GuestSystemRegs, tcr_el1),
    ttbr0 = const offset_of!(GuestSystemRegs, ttbr0_el1),
    ttbr1 = const offset_of!(GuestSystemRegs, ttbr1_el1),
    mair = const offset_of!(GuestSystemRegs, mair_el1),
    amair = const offset_of!(GuestSystemRegs, amair_el1),
    sp_el1 = const offset_of!(GuestSystemRegs, sp_el1),
    elr = const offset_of!(GuestSystemRegs, elr_el1),
    spsr = const offset_of!(GuestSystemRegs, spsr_el1),
    esr = const offset_of!(GuestSystemRegs, esr_el1),
    far = const offset_of!(GuestSystemRegs, far_el1),
    cpacr = const offset_of!(GuestSystemRegs, cpacr_el1),
    contextidr = const offset_of!(GuestSystemRegs, contextidr_el1),
    tpidr_el1 = const offset_of!(GuestSystemRegs, tpidr_el1),
    cntv_ctl = const offset_of!(GuestSystemRegs, cntv_ctl_el0),
    cntv_cval = const offset_of!(GuestSystemRegs, cntv_cval_el0),
    cntvoff = const offset_of!(GuestSystemRegs, cntvoff_el2),
    sp_el0 = const offset_of!(GuestSystemRegs, sp_el0),
    tpidr_el0 = const offset_of!(GuestSystemRegs, tpidr_el0),
    tpidrro = const offset_of!(GuestSystemRegs, tpidrro_el0),
    cntkctl = const offset_of!(GuestSystemRegs, cntkctl_el1),
);
