//! RISC-V H-extension trap information

use core::arch::asm;

use crate::arch::Trapframe;
use crate::arch::hv::csr::{self, read_htinst};
use crate::arch::hv::guest_vcpu::GuestVcpu;
use crate::arch::hv::mmu::TranslationOwner;
use crate::arch::hv::reg_index::reg;
use crate::arch::hv::vm::Riscv64VmObject;
use crate::arch::hv::{nacl, nested};
use crate::hypervisor::types::{MmioExtend, VmExit};

pub(super) const INST_WFI: u32 = 0x1050_0073;

fn read_rdtime() -> u64 {
    let t: u64;
    unsafe { asm!("rdtime {}", out(reg) t, options(nostack)) };
    t
}

/// The time of a guest whose clock is `delta` ahead of the host's.
pub fn guest_time_now(delta: u64) -> u64 {
    read_rdtime().wrapping_add(delta)
}

pub fn time_frequency_hz() -> u64 {
    let cpu_id = crate::arch::get_cpu().get_cpuid() as u32;
    crate::interrupt::InterruptManager::global()
        .get_timer_frequency_hz(cpu_id)
        .unwrap_or(10_000_000)
}

/// Whether the guest's timer has expired since the last call. This disarms it,
/// so the caller has to raise the timer interrupt.
#[must_use]
pub fn take_expired_sbi_timer(vcpu: &mut GuestVcpu, delta: u64) -> bool {
    let next = vcpu.sbi_timer_next_event();
    if next == u64::MAX {
        return false;
    }
    if guest_time_now(delta) >= next {
        vcpu.clear_sbi_timer_next_event();
        return true;
    }

    false
}

pub fn sbi_timer_timeout_ns(vcpu: &GuestVcpu, delta: u64) -> Option<u64> {
    let next = vcpu.sbi_timer_next_event();
    if next == u64::MAX {
        return None;
    }

    let now = guest_time_now(delta);
    if now >= next {
        return Some(0);
    }

    let freq = time_frequency_hz();
    if freq == 0 {
        return Some(1);
    }

    Some(cycles_to_timeout_ns(next - now, freq))
}

#[inline]
fn cycles_to_timeout_ns(delta_cycles: u64, frequency_hz: u64) -> u64 {
    ((delta_cycles as u128)
        .saturating_mul(1_000_000_000)
        .saturating_div(frequency_hz as u128))
    .max(1)
    .min(u64::MAX as u128) as u64
}

const CAUSE_ILLEGAL_INSTRUCTION: usize = 2;
const CAUSE_BREAKPOINT: usize = 3;
const SUPERVISOR_SOFTWARE_INTERRUPT: usize = 1;
const SUPERVISOR_TIMER_INTERRUPT: usize = 5;
const SUPERVISOR_EXTERNAL_INTERRUPT: usize = 9;
const CAUSE_ECALL_FROM_VS: usize = 10;
const CAUSE_INST_GUEST_PAGE_FAULT: usize = 20;
const CAUSE_LOAD_GUEST_PAGE_FAULT: usize = 21;
const CAUSE_VIRTUAL_INSTRUCTION: usize = 22;
const CAUSE_STORE_GUEST_PAGE_FAULT: usize = 23;

pub(super) fn get_gpa() -> u64 {
    let stval = csr::read_stval();
    let htval = csr::read_htval();
    (htval << 2) | (stval & 0x3)
}

/// Whether the guest page fault was on the guest's own table walk, and if so
/// whether the walk was writing. `htinst` then holds a pseudoinstruction.
pub(super) fn implicit_access() -> Option<bool> {
    implicit_access_of(csr::read_htinst())
}

/// The same for a value of `htinst`.
pub(super) fn implicit_access_of(htinst: u64) -> Option<bool> {
    match htinst {
        0x2000 | 0x3000 => Some(false),
        0x2020 | 0x3020 => Some(true),
        _ => None,
    }
}

/// The exit for an access that neither memory nor the VMM can complete.
const FAILED_ACCESS: VmExit = VmExit::FailEntry {
    hardware_entry_failure_reason: 0,
};

/// A load or store that the VMM completes.
#[derive(Debug, PartialEq, Eq)]
struct MemoryAccess {
    inst_len: u8,
    size: u8,
    store: bool,
    /// The register loaded or stored.
    reg: usize,
    /// How a load fills the rest of the register.
    extend: MmioExtend,
}

/// Decodes a load or store: an instruction from memory, or the transformed one
/// of `htinst`, which is a 32-bit one whose bit 1 is clear if the original was
/// compressed.
fn decode_access(inst: u32, transformed: bool) -> Option<MemoryAccess> {
    let field = |low: u32, bits: u32| ((inst >> low) & ((1 << bits) - 1)) as usize;
    let funct3 = field(12, 3);
    if !transformed && inst & 0x3 != 0x3 {
        let inst = field(13, 3) << 2 | field(0, 2);
        let (size, store, reg) = match inst {
            0b010_00 => (4, false, field(2, 3) + 8), // C.LW
            0b011_00 => (8, false, field(2, 3) + 8), // C.LD
            0b110_00 => (4, true, field(2, 3) + 8),  // C.SW
            0b111_00 => (8, true, field(2, 3) + 8),  // C.SD
            0b010_10 => (4, false, field(7, 5)),     // C.LWSP
            0b011_10 => (8, false, field(7, 5)),     // C.LDSP
            0b110_10 => (4, true, field(2, 5)),      // C.SWSP
            0b111_10 => (8, true, field(2, 5)),      // C.SDSP
            _ => return None,
        };
        return Some(MemoryAccess {
            inst_len: 2,
            size,
            store,
            reg,
            extend: load_extension(store, size == 8),
        });
    }
    let (store, reg) = match (inst | 0x2) & 0x7f {
        0x03 if funct3 < 7 => (false, field(7, 5)),
        0x23 if funct3 < 4 => (true, field(20, 5)),
        _ => return None,
    };
    Some(MemoryAccess {
        inst_len: if inst & 0x2 != 0 { 4 } else { 2 },
        size: 1 << (funct3 & 0x3),
        store,
        reg,
        extend: load_extension(store, funct3 >= 3),
    })
}

/// Loads sign-extend, but for LBU, LHU and LWU.
fn load_extension(store: bool, unsigned: bool) -> MmioExtend {
    if store || unsigned {
        MmioExtend::Zero
    } else {
        MmioExtend::Sign64
    }
}

/// Reads the instruction at the guest's virtual address `pc`, as the guest
/// would fetch it. Must run before anything else uses the hart's guest state.
///
/// `None` if the guest cannot fetch it. It just did, so its mapping has changed
/// since. The guest then has to try again, to get the fault itself.
pub(super) fn read_guest_instruction(pc: u64) -> Option<u32> {
    let low = read_guest_halfword(pc)?;
    if low & 0x3 != 0x3 {
        return Some(u32::from(low));
    }
    let high = read_guest_halfword(pc.wrapping_add(2))?;
    Some(u32::from(low) | u32::from(high) << 16)
}

/// A trap of an access that `guest_access` made.
#[derive(Debug, Clone, Copy)]
pub(super) struct AccessTrap {
    pub cause: u64,
    pub value: u64,
    /// `htval`, the address of a guest page fault.
    pub guest_address: u64,
    /// `htinst`.
    pub instruction: u64,
}

/// Executes one HLV, HLVX or HSV instruction, given by all but the first two
/// operands of a `.insn r`. Evaluates to the value loaded, or an [`AccessTrap`].
/// Interrupts have to be masked.
macro_rules! guest_access {
    ($operands:literal, $address:expr, $value:expr) => {{
        let mut value: u64 = $value;
        let done: u64;
        // SAFETY: the access uses the guest's tables and the privilege in
        // hstatus.SPVP, so it reaches only memory that the guest may access that
        // way. Interrupts are masked, so only a fault of the access reaches the
        // temporary trap vector. It changes just the CSRs restored here and those
        // about the trap, which the caller has read.
        unsafe {
            core::arch::asm!(
                "csrr {sstatus}, sstatus",
                "csrr {hstatus}, hstatus",
                "csrr {sepc}, sepc",
                "li {done}, 0",
                "lla {tmp}, 2f",
                "csrrw {stvec}, stvec, {tmp}",
                concat!(".insn r 0x73, 0x4, ", $operands),
                "li {done}, 1",
                ".balign 4",
                "2:",
                "csrw stvec, {stvec}",
                "csrw sepc, {sepc}",
                "csrw hstatus, {hstatus}",
                "csrw sstatus, {sstatus}",
                sstatus = out(reg) _,
                hstatus = out(reg) _,
                sepc = out(reg) _,
                stvec = out(reg) _,
                tmp = out(reg) _,
                done = out(reg) done,
                value = inout(reg) value,
                address = in(reg) $address,
                options(nostack),
            );
        }
        if done != 0 {
            Ok(value)
        } else {
            use $crate::arch::hv::csr;
            Err($crate::arch::hv::trap::AccessTrap {
                cause: csr::read_scause(),
                value: csr::read_stval(),
                guest_address: csr::read_htval(),
                instruction: csr::read_htinst(),
            })
        }
    }};
}
pub(super) use guest_access;

fn read_guest_halfword(address: u64) -> Option<u16> {
    // HLVX.HU, which reads only what the guest may execute. hstatus.SPVP has the
    // guest's privilege since its trap.
    let value = guest_access!("0x32, {value}, {address}, x3", address, 0);
    value.ok().map(|value: u64| value as u16)
}

use core::sync::atomic::{AtomicU64, Ordering};

static PF_COUNT: AtomicU64 = AtomicU64::new(0);

/// The exit that has the VMM complete the guest's load or store at `gpa`. `None`
/// if the guest has to try again.
pub(super) fn access_device(trapframe: &mut Trapframe, gpa: u64, is_write: bool) -> Option<VmExit> {
    let epc = csr::read_sepc();
    let htinst = csr::read_htinst() as u32;
    let access = if htinst != 0 {
        decode_access(htinst, true)
    } else {
        decode_access(read_guest_instruction(epc)?, false)
    };
    // Atomic and floating-point accesses are not supported.
    let Some(access) = access.filter(|access| access.store == is_write) else {
        return Some(FAILED_ACCESS);
    };
    trapframe.set_pc(epc.wrapping_add(u64::from(access.inst_len)));

    Some(if is_write {
        VmExit::MmioWrite {
            epc,
            addr: gpa,
            size: access.size,
            reg: 0,
            data: match access.reg {
                0 => 0,
                reg => trapframe.regs.reg[reg] as u64,
            },
        }
    } else {
        VmExit::MmioRead {
            epc,
            addr: gpa,
            size: access.size,
            reg: access.reg,
            extend: access.extend,
        }
    })
}

fn arch_guest_trap_handler_inner(
    trapframe: &mut Trapframe,
    vm: &Riscv64VmObject,
    guest: &mut GuestVcpu,
    translations: &mut TranslationOwner,
) -> Option<VmExit> {
    let scause = csr::read_scause();
    let is_interrupt = (scause & 0x8000_0000_0000_0000) != 0;
    let cause = (scause & 0x7fff_ffff_ffff_ffff) as usize;

    if is_interrupt {
        if cause == SUPERVISOR_SOFTWARE_INTERRUPT {
            // SAFETY: HS-mode owns SSIP after the guest trap exits. Clearing
            // the pending bit acknowledges the host reschedule IPI before the
            // VCPU run loop returns to host scheduling.
            unsafe {
                asm!("csrc sip, {0}", in(reg) 1usize << 1, options(nostack));
            }
            let cpu_id = crate::arch::get_cpu().get_cpuid();
            crate::sched::scheduler::acknowledge_reschedule_ipi(cpu_id);
            crate::sched::scheduler::debug_log_reschedule_ipi(cpu_id, false, false);
            crate::sched::scheduler::defer_reschedule(cpu_id);
            return Some(VmExit::HostInterrupt);
        }
        if cause == SUPERVISOR_TIMER_INTERRUPT {
            crate::timer::handle_local_timer_irq();
            let host_reschedule = crate::sched::scheduler::consume_guest_timer_reschedule(
                crate::arch::get_cpu().get_cpuid(),
            );
            return host_reschedule.then_some(VmExit::HostInterrupt);
        }
        if cause == SUPERVISOR_EXTERNAL_INTERRUPT {
            let cpu_id = crate::arch::get_cpu().get_cpuid();
            if let Err(error) = crate::interrupt::InterruptManager::global()
                .claim_and_handle_external_interrupt(cpu_id as u32)
            {
                crate::println!("[interrupt] Failed to handle external interrupt: {}", error);
            }
            // The device may have woken a thread that waits for this hart.
            return crate::sched::scheduler::consume_guest_timer_reschedule(cpu_id)
                .then_some(VmExit::HostInterrupt);
        }
        return Some(VmExit::Unknown(scause));
    }

    let is_delegated = super::HEDELEG >> cause & 1 != 0;
    if guest.nested.virt {
        return nested::handle_guest_exception(vm, guest, trapframe, cause as u64);
    }
    match cause {
        CAUSE_ILLEGAL_INSTRUCTION => {
            let epc = csr::read_sepc();
            let inst = read_guest_instruction(epc)?;
            guest.take_exception(trapframe, cause as u64, inst.into());
            None
        }
        CAUSE_BREAKPOINT if !is_delegated => {
            let epc = csr::read_sepc();
            Some(VmExit::Breakpoint { epc })
        }
        CAUSE_INST_GUEST_PAGE_FAULT
        | CAUSE_LOAD_GUEST_PAGE_FAULT
        | CAUSE_STORE_GUEST_PAGE_FAULT => {
            let gpa = get_gpa();
            let walk = implicit_access();
            let is_write = match walk {
                Some(write) => write,
                None => cause == CAUSE_STORE_GUEST_PAGE_FAULT,
            };

            if let Some((slot, generation)) = vm.memory_slot_for_mapping(gpa)
                && !(is_write && slot.flags.readonly)
            {
                let page = match vm.resolve_slot_page(&slot, gpa, is_write, generation) {
                    Ok(page) => page,
                    Err(exit) => return Some(exit),
                };
                if vm.map_stage2_page(gpa, page, generation).is_err() {
                    return Some(FAILED_ACCESS);
                }
                let c = PF_COUNT.fetch_add(1, Ordering::Relaxed);
                if c % 10000 == 0 {
                    let sepc = csr::read_sepc();
                    crate::println!("[PF] #{} gpa={:#x} sepc={:#x}", c, gpa, sepc);
                }
                return None;
            }
            // The VMM completes loads and stores outside of slots and stores to
            // read-only ones, but no fetches or table walks.
            if walk.is_some() || cause == CAUSE_INST_GUEST_PAGE_FAULT {
                return Some(FAILED_ACCESS);
            }

            access_device(trapframe, gpa, is_write)
        }
        CAUSE_ECALL_FROM_VS => {
            let epc = csr::read_sepc();
            trapframe.set_pc(epc.wrapping_add(4));
            if guest.nested.enabled && trapframe.regs.reg[reg::A7] as u64 == nacl::NACL {
                nacl::handle_call(vm, guest, translations, trapframe);
                return None;
            }
            Some(VmExit::FirmwareCall { epc })
        }
        CAUSE_VIRTUAL_INSTRUCTION => {
            let htinst = read_htinst();
            let epc = csr::read_sepc();
            let inst = if htinst != 0 {
                htinst as u32
            } else {
                read_guest_instruction(epc)?
            };

            if inst == INST_WFI {
                trapframe.set_pc(epc.wrapping_add(4));
                // An enabled pending interrupt completes WFI, even while the
                // guest masks interrupts in sstatus.SIE. vsip and vsie use the
                // same bit positions, unlike hvip.
                if csr::read_vsip() & csr::read_vsie() != 0 {
                    return None;
                }
                return Some(VmExit::Wfi);
            }

            if let Some(exit) = nested::emulate(vm, guest, translations, trapframe, inst) {
                return exit;
            }
            // The hart has it, but guests cannot use it: most often a counter.
            guest.take_exception(trapframe, CAUSE_ILLEGAL_INSTRUCTION as u64, inst.into());
            None
        }
        // Usually the guest takes it without us, but not if it is about to enter a
        // guest of its own.
        _ if is_delegated => {
            guest.take_exception(trapframe, cause as u64, csr::read_stval());
            None
        }
        _ => Some(VmExit::Unknown(cause as u64)),
    }
}

/// Handle an exit of the guest, whose state has been saved in `guest`; only
/// `trapframe` has its general registers. `None` if the guest can continue.
pub fn arch_guest_trap_handler(
    trapframe: &mut Trapframe,
    vm: &Riscv64VmObject,
    guest: &mut GuestVcpu,
    translations: &mut TranslationOwner,
) -> Option<VmExit> {
    arch_guest_trap_handler_inner(trapframe, vm, guest, translations)
}

pub const HSTATUS_SPV: u64 = 1 << 7;

pub fn is_from_guest() -> bool {
    let hstatus: u64;
    // SAFETY: reading a RISC-V CSR (hstatus) has no side effects.
    unsafe {
        asm!("csrr {0}, hstatus", out(reg) hstatus);
    }
    (hstatus & HSTATUS_SPV) != 0
}

pub fn clear_guest_mode() {
    let hstatus: u64;
    // SAFETY: reading then writing hstatus.SPv to 0 is a valid privilege
    // mode transition operation in HS-mode.
    unsafe {
        asm!("csrr {0}, hstatus", out(reg) hstatus);
    }
    let hstatus = hstatus & !HSTATUS_SPV;
    unsafe {
        asm!("csrw hstatus, {0}", in(reg) hstatus);
    }
}

#[cfg(test)]
mod tests {
    use super::{MemoryAccess, MmioExtend, cycles_to_timeout_ns, decode_access};

    #[test_case]
    fn test_decode_access() {
        let access = |inst_len, size, store, reg| {
            Some(MemoryAccess {
                inst_len,
                size,
                store,
                reg,
                extend: MmioExtend::Zero,
            })
        };
        let signed = |inst_len, size, reg| {
            Some(MemoryAccess {
                inst_len,
                size,
                store: false,
                reg,
                extend: MmioExtend::Sign64,
            })
        };
        for (inst, expected) in [
            (0x0005_4703, access(4, 1, false, 14)), // lbu a4, 0(a0)
            (0x0005_a603, signed(4, 4, 12)),        // lw a2, 0(a1)
            (0x0005_8603, signed(4, 1, 12)),        // lb a2, 0(a1)
            (0x0005_e603, access(4, 4, false, 12)), // lwu a2, 0(a1)
            (0x00c5_b023, access(4, 8, true, 12)),  // sd a2, 0(a1)
            (0x4190, signed(2, 4, 12)),             // c.lw a2, 0(a1)
            (0x6190, access(2, 8, false, 12)),      // c.ld a2, 0(a1)
            (0xc190, access(2, 4, true, 12)),       // c.sw a2, 0(a1)
            (0xe190, access(2, 8, true, 12)),       // c.sd a2, 0(a1)
            (0x4082, signed(2, 4, 1)),              // c.lwsp ra, 0(sp)
            (0x6082, access(2, 8, false, 1)),       // c.ldsp ra, 0(sp)
            (0xc006, access(2, 4, true, 1)),        // c.swsp ra, 0(sp)
            (0xe006, access(2, 8, true, 1)),        // c.sdsp ra, 0(sp)
            (0x00c5_a52f, None),                    // amoadd.w a0, a2, (a1)
            (0x0005_b507 | 0x0000_0000, None),      // fld fa0, 0(a1)
            (0x1050_0073, None),                    // wfi
            (0x0001, None),                         // c.nop
        ] {
            assert_eq!(decode_access(inst, false), expected, "{inst:#x}");
        }
        // The transformed c.lw a2, 0(a1) and sd a2, 0(a1).
        assert_eq!(decode_access(0x0000_2601, true), signed(2, 4, 12));
        assert_eq!(decode_access(0x00c0_3023, true), access(4, 8, true, 12));
    }

    #[test_case]
    fn test_guest_timer_timeout_saturates() {
        assert_eq!(cycles_to_timeout_ns(1, 1), 1_000_000_000);
        assert_eq!(cycles_to_timeout_ns(u64::MAX, 1), u64::MAX);
    }
}
