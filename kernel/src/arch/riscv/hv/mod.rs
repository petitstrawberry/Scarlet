//! RISC-V H-extension hypervisor support

pub mod csr;
pub mod guest_vcpu;
pub mod mmu;
pub(crate) mod nacl;
mod nacl_client;
mod nested;
pub mod reg_index;
pub(crate) mod sbi;
mod shadow;
pub mod switch;
pub mod trap;
pub mod vm;

use core::sync::atomic::{compiler_fence, fence};

use alloc::sync::Arc;
pub use guest_vcpu::GuestVcpu;
pub use switch::{arch_guest_trap_exit, arch_run_guest_loop};
pub use trap::{arch_guest_trap_handler, clear_guest_mode, is_from_guest};
pub use vm::{Riscv64VmObject, Vcpu, Vm};

use crate::{
    arch::hv::csr::{
        write_hcounteren, write_hedeleg, write_hgatp, write_hgeie, write_hideleg, write_hie,
        write_hstatus, write_htimedelta, write_hvip, write_vsatp, write_vsepc, write_vsie,
        write_vsip, write_vsscratch, write_vstval, write_vstvec,
    },
    hypervisor::vm::VmId,
    vm::manager::VirtualMemoryManager,
};

/// hstatus.VTW: an idle guest gives the hart back.
const HSTATUS_VTW: u64 = 1 << 21;

/// The exceptions that guests handle themselves, unless SHV has to see them.
const HEDELEG: u64 = {
    use crate::arch::riscv::trap::cause::*;

    1 << EXCEPTION_INSTRUCTION_ADDRESS_MISALIGNED
        | 1 << EXCEPTION_ILLEGAL_INSTRUCTION
        | 1 << EXCEPTION_BREAKPOINT
        | 1 << EXCEPTION_ENVIRONMENT_CALL_FROM_UMODE_OR_VUMODE
        | 1 << EXCEPTION_INSTRUCTION_PAGE_FAULT
        | 1 << EXCEPTION_LOAD_PAGE_FAULT
        | 1 << EXCEPTION_STORE_AMO_PAGE_FAULT
};

/// The interrupts that guests handle themselves: the virtual software, timer and
/// external ones, which SHV raises in `hvip`.
const HIDELEG: u64 = {
    use crate::arch::riscv::trap::cause::*;

    1 << INTERRUPT_VIRTUAL_SUPERVISOR_SOFTWARE
        | 1 << INTERRUPT_VIRTUAL_SUPERVISOR_TIMER
        | 1 << INTERRUPT_VIRTUAL_SUPERVISOR_EXTERNAL
};

pub fn create_vm(id: VmId, owner_mm: VirtualMemoryManager) -> Result<Arc<Vm>, &'static str> {
    Ok(Arc::new(Riscv64VmObject::new(id, owner_mm)?))
}

pub fn arch_init_hv() {
    crate::println!("[shv] Initializing RISC-V H-extension support");
}

pub fn init_hv_per_cpu(cpu_id: usize) {
    crate::println!(
        "[shv] Initializing RISC-V H-extension CSRs for CPU {}",
        cpu_id
    );

    // HS-mode CSRs
    write_hstatus(HSTATUS_VTW);
    write_hcounteren(0x2); // Enable guest access to the time register (rdtime)
    write_hgatp(0); // Start with no guest page tables mapped
    write_htimedelta(0); // Each guest entry sets it

    write_hideleg(HIDELEG);
    write_hedeleg(HEDELEG);

    write_hgeie(0); // Disable all guest external interrupts by default (When Scarlet supports AIA, we can enable specific interrupts here)

    // Disable all hypervisor interrupts for now
    write_hie(0);
    write_hvip(0); // Clear any pending virtual interrupts

    // VS-mode CSRs
    csr::find_satp_modes();
    csr::find_vmid_bits();
    write_vsatp(0);
    write_vsscratch(0);
    write_vsip(0);
    write_vsie(0);
    write_vstval(0);
    write_vstvec(0);
    write_vsepc(0);

    // From here on, the CSRs may be in memory.
    nacl_client::init(cpu_id);
}
