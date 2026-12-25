//! World switch for guest execution

use core::arch::naked_asm;

use super::{nacl, nacl_client};
use crate::arch::{Arch, Trapframe, hv::guest_vcpu::GuestVcpu};

mod offset {
    pub const IREGS: usize = 0;
    pub const CSRS: usize = 256;
    pub const CSRS_SSCRATCH: usize = CSRS + 0;
    pub const CSRS_SEPC: usize = CSRS + 8;
    pub const CSRS_SCAUSE: usize = CSRS + 16;
    pub const CSRS_STVAL: usize = CSRS + 24;
    pub const CSRS_STVEC: usize = CSRS + 32;
    pub const CSRS_SATP: usize = CSRS + 40;
    pub const CSRS_SSTATUS: usize = CSRS + 48;
    pub const CSRS_SIE: usize = CSRS + 56;
    pub const PC: usize = CSRS + 64;
    pub const RISCV64_KERNEL_STACK: usize = 24;
    pub const GUEST_TRAPFRAME_PTR: usize = 40;
}

mod tf_offset {
    pub const X1: usize = 8;
    pub const X2: usize = 16;
    pub const X3: usize = 24;
    pub const X31: usize = 248;
    pub const EPC: usize = 256;
}

/// Saves what `arch_guest_trap_exit` restores, with the arguments of
/// [`arch_run_guest_loop`].
macro_rules! save_host {
    () => {
        concat!(
            "addi sp, sp, -112\n",
            "sd ra, 0(sp)\n",
            "sd s0, 8(sp)\n",
            "sd s1, 16(sp)\n",
            "sd s2, 24(sp)\n",
            "sd s3, 32(sp)\n",
            "sd s4, 40(sp)\n",
            "sd s5, 48(sp)\n",
            "sd s6, 56(sp)\n",
            "sd s7, 64(sp)\n",
            "sd s8, 72(sp)\n",
            "sd s9, 80(sp)\n",
            "sd s10, 88(sp)\n",
            "sd s11, 96(sp)\n",
            "ld t0, {kernel_stack}(a2)\n",
            "sd t0, 104(sp)\n",
            "sd sp, {kernel_stack}(a2)\n",
            "sd a0, {guest_trapframe_ptr}(a2)\n",
        )
    };
}

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn arch_run_guest_loop(
    _trapframe: *const Trapframe,
    _vcpu: *const GuestVcpu,
    _arch: *const Arch,
) {
    naked_asm!(
        save_host!(),
        "mv t2, a1",
        "ld t0, {csrs_sscratch}(t2)",
        "csrw vsscratch, t0",
        "ld t0, {csrs_sepc}(t2)",
        "csrw vsepc, t0",
        "ld t0, {csrs_scause}(t2)",
        "csrw vscause, t0",
        "ld t0, {csrs_stval}(t2)",
        "csrw vstval, t0",
        "ld t0, {csrs_stvec}(t2)",
        "csrw vstvec, t0",
        "ld t0, {csrs_satp}(t2)",
        "csrw vsatp, t0",
        "ld t0, {csrs_sstatus}(t2)",
        "csrw vsstatus, t0",
        "ld t0, {csrs_sie}(t2)",
        "csrw vsie, t0",

        "ld x1, 8(t2)",
        "ld x2, 16(t2)",
        "ld x3, 24(t2)",
        "ld x4, 32(t2)",
        "ld x6, 48(t2)",
        "ld x8, 64(t2)",
        "ld x9, 72(t2)",
        "ld x10, 80(t2)",
        "ld x11, 88(t2)",
        "ld x12, 96(t2)",
        "ld x13, 104(t2)",
        "ld x14, 112(t2)",
        "ld x15, 120(t2)",
        "ld x16, 128(t2)",
        "ld x17, 136(t2)",
        "ld x18, 144(t2)",
        "ld x19, 152(t2)",
        "ld x20, 160(t2)",
        "ld x21, 168(t2)",
        "ld x22, 176(t2)",
        "ld x23, 184(t2)",
        "ld x24, 192(t2)",
        "ld x25, 200(t2)",
        "ld x26, 208(t2)",
        "ld x27, 216(t2)",
        "ld x28, 224(t2)",
        "ld x29, 232(t2)",
        "ld x30, 240(t2)",
        "ld x31, 248(t2)",

        "ld t0, {pc}(t2)",
        "csrw sepc, t0",

        "li t0, 0x80",
        "csrs hstatus, t0",

        "ld x5, 40(t2)",
        "ld x7, 56(t2)",

        "sret",

        kernel_stack = const offset::RISCV64_KERNEL_STACK,
        guest_trapframe_ptr = const offset::GUEST_TRAPFRAME_PTR,
        csrs_sscratch = const offset::CSRS_SSCRATCH,
        csrs_sepc = const offset::CSRS_SEPC,
        csrs_scause = const offset::CSRS_SCAUSE,
        csrs_stval = const offset::CSRS_STVAL,
        csrs_stvec = const offset::CSRS_STVEC,
        csrs_satp = const offset::CSRS_SATP,
        csrs_sstatus = const offset::CSRS_SSTATUS,
        csrs_sie = const offset::CSRS_SIE,
        pc = const offset::PC,
    );
}

/// The same as [`arch_run_guest_loop`], but the host loads the guest's state from
/// the memory that this hart shares with it.
#[unsafe(naked)]
unsafe extern "C" fn run_guest_by_call(
    _trapframe: *const Trapframe,
    _vcpu: *const GuestVcpu,
    _arch: *const Arch,
) {
    naked_asm!(
        save_host!(),
        "ld t0, {pc}(a1)",
        "csrw sepc, t0",
        "li a7, {extension}",
        "li a6, {function}",
        "ecall",
        "tail {failed}",
        kernel_stack = const offset::RISCV64_KERNEL_STACK,
        guest_trapframe_ptr = const offset::GUEST_TRAPFRAME_PTR,
        pc = const offset::PC,
        extension = const nacl::NACL,
        function = const nacl_client::ENTER_FUNCTION,
        failed = sym nacl_client::entry_failed,
    );
}

/// Runs the guest until its next exit.
///
/// # Safety
///
/// Interrupts are masked, the trap vector is the one for guests, and everything
/// but `vcpu` that the guest depends on is loaded. `trapframe` gets the guest's
/// registers.
pub(super) unsafe fn run_guest(trapframe: &mut Trapframe, vcpu: &GuestVcpu, arch: &Arch) {
    match nacl_client::current() {
        Some(shared) => {
            shared.prepare_entry(vcpu);
            // SAFETY: as the caller promises.
            unsafe { run_guest_by_call(trapframe, vcpu, arch) };
            // A trap does this on a hart, unless it is from a guest.
            super::csr::set_guest_mode(false);
        }
        // SAFETY: as the caller promises.
        None => unsafe { arch_run_guest_loop(trapframe, vcpu, arch) },
    }
}

#[unsafe(naked)]
pub unsafe extern "C" fn arch_guest_trap_exit() {
    naked_asm!(
        "csrr a0, sscratch",
        "ld sp, {kernel_stack}(a0)",
        "ld ra, 0(sp)",
        "ld s0, 8(sp)",
        "ld s1, 16(sp)",
        "ld s2, 24(sp)",
        "ld s3, 32(sp)",
        "ld s4, 40(sp)",
        "ld s5, 48(sp)",
        "ld s6, 56(sp)",
        "ld s7, 64(sp)",
        "ld s8, 72(sp)",
        "ld s9, 80(sp)",
        "ld s10, 88(sp)",
        "ld s11, 96(sp)",
        "ld t0, 104(sp)",
        "sd t0, {kernel_stack}(a0)",
        "addi sp, sp, 112",
        "ret",
        kernel_stack = const offset::RISCV64_KERNEL_STACK,
    );
}

/// Nothing: a task never loses its hart while it runs a guest, and every guest
/// entry loads all CSRs a guest depends on.
pub struct VcpuSwitchData;

/// Nothing, for the same reason as [`VcpuSwitchData`].
pub struct HypervisorSwitchData;

impl HypervisorSwitchData {
    pub fn save() -> Self {
        Self
    }

    pub fn restore(&self) {}
}

impl VcpuSwitchData {
    pub fn save() -> Self {
        Self
    }

    pub fn restore(&self) {}
}
